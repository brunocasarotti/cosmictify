// SPDX-License-Identifier: MIT

use crate::config::Config;
use crate::marquee::Marquee;
use crate::mpris::{
    self, MprisCommand, MprisFailure, MprisFailureKind, MprisPollOutcome, TrackSnapshot,
    format_duration,
};
use crate::spotify::{
    self, KeyringError, LoopbackError, OAuthState, SecretServiceTokenStore, SpotifyApiError,
    SpotifyClient, TokenStore,
};
use crate::update::{
    self, CheckError, InstallAction, InstallError, InstallKind, InstallOutcome, ReleaseInfo,
};
use crate::{art, fl};
use cosmic::cosmic_config::{self, CosmicConfigEntry};
use cosmic::iced::alignment::{Horizontal, Vertical};
use cosmic::iced::mouse::ScrollDelta;
use cosmic::iced::widget::image::Handle;
use cosmic::iced::widget::text::Wrapping;
use cosmic::iced::window::Id;
use cosmic::iced::{self, Length, Limits, Subscription, event, time, window};
use cosmic::prelude::*;
use cosmic::surface::{action, surface_task};
use cosmic::widget::{self, space};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(750);
/// Fast tick for smooth marquee + progress bar.
const TICK_INTERVAL: Duration = Duration::from_millis(33);
const POPUP_ART: u16 = 180;
const POPUP_SURFACE_WIDTH: u32 = 360;
// Minimum viewport that keeps the complete player (including like/error states)
// visible without making the main page scrollable.
const POPUP_HEIGHT: f32 = 520.0;
const PANEL_PROGRESS_WIDTH: f32 = crate::marquee::VIEWPORT_WIDTH;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupPage {
    Player,
    SpotifySettings,
}

impl PopupPage {
    fn allows_vertical_scroll(self) -> bool {
        matches!(self, Self::SpotifySettings)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PopupNavigation {
    pages: Vec<PopupPage>,
}

impl Default for PopupNavigation {
    fn default() -> Self {
        Self {
            pages: vec![PopupPage::Player],
        }
    }
}

impl PopupNavigation {
    fn current(&self) -> PopupPage {
        self.pages.last().copied().unwrap_or(PopupPage::Player)
    }

    fn open_settings(&mut self) {
        if self.current() != PopupPage::SpotifySettings {
            self.pages.push(PopupPage::SpotifySettings);
        }
    }

    fn back(&mut self) {
        if self.pages.len() > 1 {
            self.pages.pop();
        }
    }

    fn reset(&mut self) {
        self.pages.clear();
        self.pages.push(PopupPage::Player);
    }
}

#[derive(Debug, Clone, PartialEq)]
struct PanelDiagnosticSnapshot {
    output_name: String,
    panel_type: String,
    anchor: String,
    configured_size: String,
    suggested_bounds: Option<(f32, f32)>,
    scale_factor: f32,
    suggested_icon_size: (u16, u16),
    suggested_padding: (u16, u16),
}

impl PanelDiagnosticSnapshot {
    fn capture(core: &cosmic::Core) -> Self {
        Self {
            output_name: core.applet.output_name.clone(),
            panel_type: core.applet.panel_type.to_string(),
            anchor: format!("{:?}", core.applet.anchor),
            configured_size: format!("{:?}", core.applet.size),
            suggested_bounds: core
                .applet
                .suggested_bounds
                .map(|bounds| (bounds.width, bounds.height)),
            scale_factor: core.scale_factor(),
            suggested_icon_size: core.applet.suggested_size(true),
            suggested_padding: core.applet.suggested_padding(true),
        }
    }

    #[cfg(test)]
    fn for_test(
        output_name: &str,
        scale_factor: f32,
        suggested_bounds: Option<(f32, f32)>,
    ) -> Self {
        Self {
            output_name: output_name.to_string(),
            panel_type: "Panel".to_string(),
            anchor: "Top".to_string(),
            configured_size: "PanelSize(S)".to_string(),
            suggested_bounds,
            scale_factor,
            suggested_icon_size: (16, 16),
            suggested_padding: (4, 4),
        }
    }
}

fn diagnostics_changed(
    previous: &PanelDiagnosticSnapshot,
    current: &PanelDiagnosticSnapshot,
) -> bool {
    previous != current
}

fn should_log_resize(previous: Option<(f32, f32)>, current: (f32, f32)) -> bool {
    previous != Some(current)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WindowDiagnosticEvent {
    Opened { width: f32, height: f32 },
    Closed,
    Resized { width: f32, height: f32 },
    Rescaled(f32),
    CloseRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MprisDiagnosticState {
    Connected,
    Unavailable,
    Failed(MprisFailureKind),
}

fn mpris_transition_changed(
    previous: Option<MprisDiagnosticState>,
    current: MprisDiagnosticState,
) -> bool {
    previous != Some(current)
}

/// Authentication state with the Spotify Web API.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthState {
    /// No Client ID configured yet.
    Unconfigured,
    /// Client ID is set but no OAuth tokens have been exchanged.
    Disconnected,
    /// OAuth flow is in progress (browser open, waiting for callback).
    Connecting,
    /// Tokens are valid and the API is usable.
    Connected,
    /// Refresh failed — user needs to re-authorize.
    ReconnectRequired,
}

/// Like state for the current track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LikeState {
    /// No track ID available, or user not authenticated.
    Unavailable,
    /// Checking the library for this track.
    Loading,
    /// Track is saved in the user's library.
    Saved,
    /// Track is not saved in the user's library.
    Unsaved,
    /// Save or remove is in progress.
    Mutating,
    /// The last operation failed.
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LikeIcon {
    Outline,
    Filled,
    Loading,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LikeButtonPresentation {
    icon: LikeIcon,
    label: &'static str,
    selected: bool,
    enabled: bool,
}

fn like_button_presentation(state: LikeState) -> Option<LikeButtonPresentation> {
    Some(match state {
        LikeState::Saved => LikeButtonPresentation {
            icon: LikeIcon::Filled,
            label: "spotify-like-remove",
            selected: true,
            enabled: true,
        },
        LikeState::Unsaved => LikeButtonPresentation {
            icon: LikeIcon::Outline,
            label: "spotify-like-add",
            selected: false,
            enabled: true,
        },
        LikeState::Loading => LikeButtonPresentation {
            icon: LikeIcon::Loading,
            label: "spotify-like-loading",
            selected: false,
            enabled: false,
        },
        LikeState::Mutating => LikeButtonPresentation {
            icon: LikeIcon::Loading,
            label: "spotify-like-updating",
            selected: false,
            enabled: false,
        },
        LikeState::Error => LikeButtonPresentation {
            icon: LikeIcon::Error,
            label: "spotify-like-error",
            selected: false,
            enabled: true,
        },
        LikeState::Unavailable => return None,
    })
}

fn localized_like_label(key: &str) -> String {
    match key {
        "spotify-like-add" => fl!("spotify-like-add"),
        "spotify-like-remove" => fl!("spotify-like-remove"),
        "spotify-like-loading" => fl!("spotify-like-loading"),
        "spotify-like-updating" => fl!("spotify-like-updating"),
        "spotify-like-error" => fl!("spotify-like-error"),
        _ => unreachable!("unknown like button localization key"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateState {
    Idle,
    Checking {
        operation_id: u64,
    },
    UpToDate,
    Available {
        release: ReleaseInfo,
        install_kind: InstallKind,
    },
    NetworkError,
    CheckError,
    Installing {
        operation_id: u64,
        release: ReleaseInfo,
        install_kind: InstallKind,
    },
    Installed(InstallOutcome),
    InstallError {
        release: ReleaseInfo,
        install_kind: InstallKind,
    },
    Development {
        release: ReleaseInfo,
    },
}

impl UpdateState {
    fn is_busy(&self) -> bool {
        matches!(self, Self::Checking { .. } | Self::Installing { .. })
    }

    fn release(&self) -> Option<(&ReleaseInfo, InstallKind)> {
        match self {
            Self::Available {
                release,
                install_kind,
            }
            | Self::Installing {
                release,
                install_kind,
                ..
            }
            | Self::InstallError {
                release,
                install_kind,
            } => Some((release, *install_kind)),
            Self::Development { release } => Some((release, InstallKind::Development)),
            _ => None,
        }
    }
}

pub struct AppModel {
    core: cosmic::Core,
    /// Cosmic config handle for reading/writing app settings.
    cosmic_config: Option<cosmic_config::Config>,
    popup: Option<Id>,
    /// Navigation stack for the mutually exclusive popup pages.
    popup_navigation: PopupNavigation,
    config: Config,
    track: TrackSnapshot,
    position_sampled_at: Instant,
    album_art: Option<Handle>,
    current_art_url: Option<String>,
    volume_override: Option<(f64, Instant)>,
    marquee: Marquee,
    frame: u64,
    spotify_auth: AuthState,
    spotify_like: LikeState,
    /// Safe, localized category for the last Spotify Web API error.
    spotify_error: Option<String>,
    spotify_like_track: Option<String>,
    spotify_client: Option<SpotifyClient<SecretServiceTokenStore>>,
    /// Buffer for the Client ID text input field.
    spotify_client_id_input: String,
    update_state: UpdateState,
    next_update_operation_id: u64,
    panel_diagnostics: Option<PanelDiagnosticSnapshot>,
    window_sizes: HashMap<Id, (f32, f32)>,
    mpris_diagnostic_state: Option<MprisDiagnosticState>,
}

impl Default for AppModel {
    fn default() -> Self {
        Self {
            core: cosmic::Core::default(),
            cosmic_config: None,
            popup: None,
            popup_navigation: PopupNavigation::default(),
            config: Config::default(),
            track: TrackSnapshot::default(),
            position_sampled_at: Instant::now(),
            album_art: None,
            current_art_url: None,
            volume_override: None,
            marquee: Marquee::default(),
            frame: 0,
            spotify_auth: AuthState::Unconfigured,
            spotify_like: LikeState::Unavailable,
            spotify_error: None,
            spotify_like_track: None,
            spotify_client: None,
            spotify_client_id_input: String::new(),
            update_state: UpdateState::Idle,
            next_update_operation_id: 0,
            panel_diagnostics: None,
            window_sizes: HashMap::new(),
            mpris_diagnostic_state: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    TogglePopup,
    PopupClosed(Id),
    OpenSpotifySettings,
    PopupBack,
    WindowDiagnostic {
        id: Id,
        event: WindowDiagnosticEvent,
    },
    UpdateConfig(Config),
    MprisUpdate(MprisPollOutcome),
    PollMpris,
    Tick,
    PlayPause,
    Next,
    Previous,
    Seek(f64),
    #[allow(dead_code)]
    Volume(f64),
    OpenInSpotify,
    ArtLoaded {
        url: String,
        result: Result<Handle, art::ArtLoadError>,
    },
    CommandDone {
        command: MprisCommand,
        result: Result<(), MprisFailure>,
    },
    Scroll(ScrollDelta),
    /// Spotify Web API: begin OAuth PKCE flow (also persists Client ID from the field).
    SpotifyConnect,
    /// Spotify Web API: disconnect and clear credentials.
    SpotifyDisconnect,
    /// Spotify Web API: PKCE callback completed (authorization code or error).
    SpotifyCallbackDone(Result<(), SpotifyApiError>),
    /// Spotify Web API: toggle the like state for the current track.
    SpotifyLikeToggle,
    /// Spotify Web API: result of a library contains check for one track.
    SpotifyLikeCheckResult {
        track_id: String,
        result: Result<bool, SpotifyApiError>,
    },
    /// Spotify Web API: result of a library save/remove. `saved` is the
    /// confirmed target state, retained so we do not immediately overwrite a
    /// successful mutation with an eventually-consistent follow-up read.
    SpotifyLikeDone {
        track_id: String,
        saved: bool,
        result: Result<(), SpotifyApiError>,
    },
    /// Spotify Web API: text input for Client ID field.
    SpotifyClientIdInput(String),
    CheckForUpdates,
    UpdateCheckDone {
        operation_id: u64,
        result: Result<(ReleaseInfo, InstallKind), CheckError>,
    },
    InstallUpdate,
    UpdateInstallDone {
        operation_id: u64,
        result: Result<InstallOutcome, InstallError>,
    },
    OpenUpdateRelease,
    OpenUpdateReleaseDone {
        release: ReleaseInfo,
        install_kind: InstallKind,
        result: Result<(), InstallError>,
    },
}

impl cosmic::Application for AppModel {
    type Executor = cosmic::executor::Default;
    type Flags = ();
    type Message = Message;

    const APP_ID: &'static str = "com.brunocasarotti.Cosmictify";

    fn core(&self) -> &cosmic::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::Core {
        &mut self.core
    }

    fn init(
        core: cosmic::Core,
        _flags: Self::Flags,
    ) -> (Self, Task<cosmic::Action<Self::Message>>) {
        let cosmic_cfg = match cosmic_config::Config::new(Self::APP_ID, Config::VERSION) {
            Ok(context) => Some(context),
            Err(_) => {
                tracing::warn!("cosmic-config context unavailable; using defaults");
                None
            }
        };
        let config = cosmic_cfg
            .as_ref()
            .map(|context| match Config::get_entry(context) {
                Ok(config) => config,
                Err((errors, config)) => {
                    tracing::warn!(
                        error_count = errors.len(),
                        "cosmic-config contained invalid entries; using recovered values"
                    );
                    config
                }
            })
            .unwrap_or_default();

        let panel_diagnostics = PanelDiagnosticSnapshot::capture(&core);
        let mut app = AppModel {
            core,
            cosmic_config: cosmic_cfg,
            config: config.clone(),
            spotify_client_id_input: config.spotify_client_id.clone(),
            panel_diagnostics: Some(panel_diagnostics),
            ..Default::default()
        };
        app.init_spotify();
        app.log_applet_initialized();

        (
            app,
            Task::perform(poll_mpris(), |snap| {
                cosmic::Action::App(Message::MprisUpdate(snap))
            }),
        )
    }

    fn on_close_requested(&self, id: Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    fn view(&self) -> Element<'_, Self::Message> {
        let _ = self.frame;

        let inner = if self.track.connected {
            self.panel_playing()
        } else {
            self.panel_offline()
        };

        // Match official applets (e.g. time): force vertical size to icon+padding,
        // let autosize grow width only. Do NOT lock height with auto_height(false) —
        // that crushed the marquee on XS panels.
        let (icon_w, icon_h) = self.core.applet.suggested_size(true);
        let (_h_pad_sym, v_pad) = self.core.applet.suggested_padding(true);
        let (h_pad, _) = self.core.applet.suggested_padding(true);
        let force_h = f32::from(icon_h.saturating_add(v_pad.saturating_mul(2)));

        let body = widget::row::with_capacity(2)
            .align_y(Vertical::Center)
            .push(inner)
            .push(
                widget::container(space::vertical())
                    .height(Length::Fixed(force_h))
                    .width(Length::Fixed(0.0)),
            );

        let button = widget::button::custom(body)
            .padding([0, h_pad])
            .class(cosmic::theme::Button::AppletIcon);

        let interactive = widget::mouse_area(button)
            .on_press(Message::TogglePopup)
            .on_middle_press(Message::PlayPause)
            .on_scroll(Message::Scroll);

        // Panel already supplies height via suggested_bounds inside autosize_window.
        let _ = icon_w;
        self.core.applet.autosize_window(interactive).into()
    }

    fn view_window(&self, _id: Id) -> Element<'_, Self::Message> {
        self.view_popup()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        Subscription::batch(vec![
            time::every(POLL_INTERVAL).map(|_| Message::PollMpris),
            time::every(TICK_INTERVAL).map(|_| Message::Tick),
            self.core()
                .watch_config::<Config>(Self::APP_ID)
                .map(|update| Message::UpdateConfig(update.config)),
            event::listen_with(|event, _, id| {
                let iced::Event::Window(window_event) = event else {
                    return None;
                };
                let event = match window_event {
                    window::Event::Opened { size, .. } => WindowDiagnosticEvent::Opened {
                        width: size.width,
                        height: size.height,
                    },
                    window::Event::Closed => WindowDiagnosticEvent::Closed,
                    window::Event::Resized(size) => WindowDiagnosticEvent::Resized {
                        width: size.width,
                        height: size.height,
                    },
                    window::Event::Rescaled(factor) => WindowDiagnosticEvent::Rescaled(factor),
                    window::Event::CloseRequested => WindowDiagnosticEvent::CloseRequested,
                    _ => return None,
                };
                Some(Message::WindowDiagnostic { id, event })
            }),
        ])
    }

    fn update(&mut self, message: Self::Message) -> Task<cosmic::Action<Self::Message>> {
        match message {
            Message::TogglePopup => {
                return if let Some(p) = self.popup.take() {
                    tracing::info!(popup_id = ?p, "popup close requested");
                    self.popup_navigation.reset();
                    surface_task(action::destroy_popup(p))
                } else {
                    self.popup_navigation.reset();
                    let new_id = Id::unique();
                    self.popup.replace(new_id);
                    tracing::info!(
                        popup_id = ?new_id,
                        parent_id = ?self.core.main_window_id(),
                        min_width = POPUP_SURFACE_WIDTH,
                        max_width = POPUP_SURFACE_WIDTH,
                        min_height = POPUP_HEIGHT,
                        max_height = POPUP_HEIGHT,
                        "popup open requested"
                    );
                    // Register the popup with libcosmic so it follows the live blur settings.
                    surface_task(action::app_popup::<Self>(
                        |_| action::LiveSettings::default(),
                        move |app| {
                            let mut settings = app.core.applet.get_popup_settings(
                                app.core.main_window_id().unwrap(),
                                new_id,
                                Some((POPUP_SURFACE_WIDTH, POPUP_HEIGHT as u32)),
                                None,
                                None,
                            );
                            // Both pages share one stable viewport. Only Settings may scroll.
                            settings.positioner.size_limits = Limits::NONE
                                .min_width(POPUP_SURFACE_WIDTH as f32)
                                .max_width(POPUP_SURFACE_WIDTH as f32)
                                .min_height(POPUP_HEIGHT)
                                .max_height(POPUP_HEIGHT);
                            settings
                        },
                        None,
                    ))
                };
            }
            Message::PopupClosed(id) => {
                if is_popup_id(self.popup, id) {
                    tracing::info!(popup_id = ?id, "popup closed");
                    self.popup = None;
                    self.popup_navigation.reset();
                }
            }
            Message::OpenSpotifySettings => {
                self.popup_navigation.open_settings();
                tracing::debug!(popup_id = ?self.popup, "Spotify settings page opened");
            }
            Message::PopupBack => {
                self.popup_navigation.back();
                tracing::debug!(popup_id = ?self.popup, "popup navigated back");
            }
            Message::WindowDiagnostic { id, event } => {
                let role = self.surface_role(id);
                match event {
                    WindowDiagnosticEvent::Opened { width, height } => {
                        self.window_sizes.insert(id, (width, height));
                        tracing::info!(window_id = ?id, role, width, height, "window opened");
                    }
                    WindowDiagnosticEvent::Closed => {
                        self.window_sizes.remove(&id);
                        tracing::info!(window_id = ?id, role, "window closed");
                    }
                    WindowDiagnosticEvent::Resized { width, height } => {
                        let previous = self.window_sizes.get(&id).copied();
                        if should_log_resize(previous, (width, height)) {
                            self.window_sizes.insert(id, (width, height));
                            tracing::debug!(window_id = ?id, role, width, height, "window resized");
                        }
                    }
                    WindowDiagnosticEvent::Rescaled(factor) => {
                        tracing::info!(window_id = ?id, role, factor, "window scale factor changed");
                    }
                    WindowDiagnosticEvent::CloseRequested => {
                        tracing::debug!(window_id = ?id, role, "window close requested by compositor");
                    }
                }
            }
            Message::PollMpris => {
                self.log_panel_diagnostics_if_changed();
                return Task::perform(poll_mpris(), |snap| {
                    cosmic::Action::App(Message::MprisUpdate(snap))
                });
            }
            Message::MprisUpdate(snap) => {
                return self.apply_mpris_outcome(snap);
            }
            Message::Tick => {
                // Time-based marquee/progress need a state bump to repaint.
                self.frame = self.frame.wrapping_add(1);
            }
            Message::PlayPause => {
                return run_command(MprisCommand::PlayPause);
            }
            Message::Next => {
                return run_command(MprisCommand::Next);
            }
            Message::Previous => {
                return run_command(MprisCommand::Previous);
            }
            Message::Scroll(delta) => {
                let y = match delta {
                    ScrollDelta::Lines { y, .. } | ScrollDelta::Pixels { y, .. } => y,
                };
                if y > 0.0 {
                    return run_command(MprisCommand::Next);
                } else if y < 0.0 {
                    return run_command(MprisCommand::Previous);
                }
            }
            Message::Seek(frac) => {
                if let Some(len) = self.track.length {
                    self.track.position =
                        Duration::from_secs_f64(len.as_secs_f64() * frac.clamp(0.0, 1.0));
                    self.position_sampled_at = Instant::now();
                }
                return run_command(MprisCommand::SeekFraction(frac));
            }
            Message::Volume(v) => {
                let v = v.clamp(0.0, 1.0);
                self.track.volume = v;
                self.volume_override = Some((v, Instant::now()));
                return run_command(MprisCommand::SetVolume(v));
            }
            Message::OpenInSpotify => {
                let result = if let Some(url) = self.track.url.clone() {
                    std::process::Command::new("xdg-open").arg(url).spawn()
                } else {
                    std::process::Command::new("xdg-open")
                        .arg("spotify:")
                        .spawn()
                };
                match result {
                    Ok(_) => tracing::debug!("Spotify URI opener spawned"),
                    Err(error) => tracing::warn!(%error, "failed to open Spotify URI"),
                }
            }
            Message::ArtLoaded { url, result } => {
                if self.current_art_url.as_deref() == Some(url.as_str()) {
                    match result {
                        Ok(handle) => {
                            self.album_art = Some(handle);
                            tracing::debug!("album artwork loaded");
                        }
                        Err(error) => {
                            self.album_art = None;
                            tracing::debug!(%error, "album artwork load failed");
                        }
                    }
                } else {
                    tracing::debug!("stale album artwork result ignored");
                }
            }
            Message::CommandDone { command, result } => {
                match result {
                    Ok(()) => tracing::debug!(?command, "MPRIS command completed"),
                    Err(error) => tracing::warn!(?command, %error, "MPRIS command failed"),
                }
                return Task::perform(poll_mpris(), |snap| {
                    cosmic::Action::App(Message::MprisUpdate(snap))
                });
            }
            // --- Spotify Web API ---
            Message::UpdateConfig(config) => {
                let client_id_changed = self.config.spotify_client_id != config.spotify_client_id;
                self.config = config;
                self.spotify_client_id_input = self.config.spotify_client_id.clone();
                if client_id_changed {
                    tracing::info!("Spotify configuration changed");
                    self.init_spotify();
                }
            }
            Message::SpotifyClientIdInput(s) => {
                self.spotify_client_id_input = s;
            }
            Message::SpotifyConnect => {
                // Persist Client ID from the field (if valid), then start OAuth.
                // One button covers both "save" and "connect".
                if !self.client_id_input_is_valid() {
                    return Task::none();
                }
                self.save_client_id_from_input();
                let Some(client) = self.spotify_client.as_ref() else {
                    return Task::none();
                };
                let client_id = client.client_id().to_owned();
                self.spotify_auth = AuthState::Connecting;
                tracing::info!("Spotify OAuth flow started");
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || run_oauth_flow(&client_id))
                            .await
                            .unwrap_or(Err(SpotifyApiError::Transport("oauth_task_failed")))
                    },
                    |result| cosmic::Action::App(Message::SpotifyCallbackDone(result)),
                );
            }
            Message::SpotifyCallbackDone(result) => match result {
                Ok(()) => {
                    tracing::info!("Spotify OAuth flow completed");
                    self.spotify_auth = AuthState::Connected;
                    return self.start_like_check();
                }
                Err(error) => {
                    tracing::warn!(%error, "Spotify OAuth flow failed");
                    self.spotify_auth = AuthState::ReconnectRequired;
                }
            },
            Message::SpotifyDisconnect => {
                if let Some(client) = self.spotify_client.as_ref() {
                    match client.store().delete() {
                        Ok(()) => tracing::info!("Spotify credentials deleted"),
                        Err(error) => {
                            tracing::warn!(%error, "failed to delete Spotify credentials");
                        }
                    }
                }
                self.spotify_auth = if self.spotify_client.is_some() {
                    AuthState::Disconnected
                } else {
                    AuthState::Unconfigured
                };
                self.spotify_like = LikeState::Unavailable;
                self.spotify_like_track = None;
            }
            Message::SpotifyLikeCheckResult { track_id, result } => {
                if !result_matches_current_track(self.track.track_id.as_deref(), &track_id) {
                    tracing::debug!("stale Spotify library check ignored");
                    return Task::none();
                }
                match result {
                    Ok(saved) => {
                        tracing::debug!(saved, "Spotify library check completed");
                        self.spotify_error = None;
                        self.spotify_like = if saved {
                            LikeState::Saved
                        } else {
                            LikeState::Unsaved
                        };
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Spotify library check failed");
                        self.spotify_error = Some(spotify_error_message(&error));
                        self.spotify_like = LikeState::Error;
                    }
                }
            }
            Message::SpotifyLikeToggle => {
                let Some(track_id) = self.track.track_id.clone() else {
                    return Task::none();
                };
                let Some(client) = self.spotify_client.as_ref() else {
                    return Task::none();
                };
                let should_save = self.spotify_like != LikeState::Saved;
                let client_id = client.client_id().to_owned();
                let result_track_id = track_id.clone();
                self.spotify_like = LikeState::Mutating;
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let store = SecretServiceTokenStore::new();
                            let tokens = store
                                .load()
                                .map_err(|_| SpotifyApiError::Refresh("keyring_load_failed"))?;
                            let client = SpotifyClient::new(client_id, store).with_tokens(tokens);
                            if should_save {
                                client.library_save(&track_id)
                            } else {
                                client.library_remove(&track_id)
                            }
                        })
                        .await
                        .unwrap_or(Err(SpotifyApiError::Transport("library_task_failed")))
                    },
                    move |result| {
                        cosmic::Action::App(Message::SpotifyLikeDone {
                            track_id: result_track_id,
                            saved: should_save,
                            result,
                        })
                    },
                );
            }
            Message::SpotifyLikeDone {
                track_id,
                saved,
                result,
            } => {
                if !result_matches_current_track(self.track.track_id.as_deref(), &track_id) {
                    tracing::debug!("stale Spotify library mutation ignored");
                    return Task::none();
                }
                match result {
                    Ok(()) => {
                        tracing::debug!(saved, "Spotify library mutation completed");
                        self.spotify_error = None;
                        self.spotify_like = if saved {
                            LikeState::Saved
                        } else {
                            LikeState::Unsaved
                        };
                    }
                    Err(error) => {
                        tracing::warn!(saved, %error, "Spotify library mutation failed");
                        self.spotify_error = Some(spotify_error_message(&error));
                        self.spotify_like = LikeState::Error;
                    }
                }
            }
            Message::CheckForUpdates => {
                let Some(operation_id) =
                    begin_check(&mut self.update_state, &mut self.next_update_operation_id)
                else {
                    return Task::none();
                };
                tracing::info!(operation_id, "update check started");
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(|| {
                            update::check_latest_release()
                                .map(|release| (release, update::current_install_kind()))
                        })
                        .await
                        .unwrap_or(Err(CheckError::Network))
                    },
                    move |result| {
                        cosmic::Action::App(Message::UpdateCheckDone {
                            operation_id,
                            result,
                        })
                    },
                );
            }
            Message::UpdateCheckDone {
                operation_id,
                result,
            } => {
                match &result {
                    Ok((release, install_kind)) => tracing::info!(
                        operation_id,
                        latest_version = %release.version,
                        ?install_kind,
                        "update check completed"
                    ),
                    Err(error) => {
                        tracing::warn!(operation_id, %error, "update check failed");
                    }
                }
                let install_kind = result
                    .as_ref()
                    .map_or(InstallKind::Unsupported, |(_, install_kind)| *install_kind);
                apply_check_result(
                    &mut self.update_state,
                    operation_id,
                    result.map(|(release, _)| release),
                    &update::installed_version(),
                    install_kind,
                );
            }
            Message::InstallUpdate => {
                let Some((operation_id, release, install_kind)) =
                    begin_install(&mut self.update_state, &mut self.next_update_operation_id)
                else {
                    return Task::none();
                };
                tracing::info!(
                    operation_id,
                    version = %release.version,
                    ?install_kind,
                    "update installation started"
                );
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            update::install_release(install_kind, &release)
                        })
                        .await
                        .unwrap_or(Err(InstallError::InstallerFailed))
                    },
                    move |result| {
                        cosmic::Action::App(Message::UpdateInstallDone {
                            operation_id,
                            result,
                        })
                    },
                );
            }
            Message::UpdateInstallDone {
                operation_id,
                result,
            } => {
                match &result {
                    Ok(outcome) => tracing::info!(
                        operation_id,
                        ?outcome,
                        "update installation action completed"
                    ),
                    Err(error) => {
                        tracing::warn!(operation_id, %error, "update installation failed");
                    }
                }
                apply_install_result(&mut self.update_state, operation_id, result);
            }
            Message::OpenUpdateRelease => {
                let Some((release, install_kind)) = self.update_state.release() else {
                    return Task::none();
                };
                let release = release.clone();
                let url = release.html_url.clone();
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || update::open_release(&url))
                            .await
                            .unwrap_or(Err(InstallError::OpenFailed))
                    },
                    move |result| {
                        cosmic::Action::App(Message::OpenUpdateReleaseDone {
                            release,
                            install_kind,
                            result,
                        })
                    },
                );
            }
            Message::OpenUpdateReleaseDone {
                release,
                install_kind,
                result,
            } => {
                if let Err(error) = result {
                    tracing::warn!(%error, "failed to open update release page");
                    if self
                        .update_state
                        .release()
                        .is_some_and(|(current, _)| current.version == release.version)
                    {
                        self.update_state = UpdateState::InstallError {
                            release,
                            install_kind,
                        };
                    }
                }
            }
        }
        Task::none()
    }

}

impl AppModel {
    fn log_applet_initialized(&self) {
        if let Some(snapshot) = self.panel_diagnostics.as_ref() {
            self.log_panel_snapshot("applet model initialized", snapshot);
        }
    }

    fn log_panel_diagnostics_if_changed(&mut self) {
        let current = PanelDiagnosticSnapshot::capture(&self.core);
        let changed = self
            .panel_diagnostics
            .as_ref()
            .is_none_or(|previous| diagnostics_changed(previous, &current));

        if changed {
            self.log_panel_snapshot("panel context changed", &current);
            self.panel_diagnostics = Some(current);
        }
    }

    fn log_panel_snapshot(&self, message: &'static str, snapshot: &PanelDiagnosticSnapshot) {
        tracing::info!(
            pid = std::process::id(),
            version = env!("CARGO_PKG_VERSION"),
            main_window_id = ?self.core.main_window_id(),
            output = %snapshot.output_name,
            panel_type = %snapshot.panel_type,
            anchor = %snapshot.anchor,
            configured_size = %snapshot.configured_size,
            suggested_bounds = ?snapshot.suggested_bounds,
            scale_factor = snapshot.scale_factor,
            suggested_icon_size = ?snapshot.suggested_icon_size,
            suggested_padding = ?snapshot.suggested_padding,
            "{message}"
        );
    }

    fn surface_role(&self, id: Id) -> &'static str {
        if self.core.main_window_id() == Some(id) {
            "main"
        } else if self.popup == Some(id) {
            "popup"
        } else {
            "unknown"
        }
    }

    fn client_id_input_is_valid(&self) -> bool {
        let id = self.spotify_client_id_input.trim();
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
    }

    /// Persist the Client ID field into cosmic-config and re-init the API client.
    /// Clears keyring tokens when the Client ID changes (tokens are app-bound).
    fn save_client_id_from_input(&mut self) {
        let id = self.spotify_client_id_input.trim().to_string();
        let credential_delete_error = if id != self.config.spotify_client_id {
            self.spotify_client
                .as_ref()
                .and_then(|client| client.store().delete().err())
        } else {
            None
        };
        if let Some(error) = credential_delete_error {
            tracing::warn!(%error, "failed to delete credentials for previous Spotify configuration");
        }
        if let Some(ctx) = &self.cosmic_config {
            let mut new_config = self.config.clone();
            new_config.spotify_client_id = id.clone();
            match new_config.write_entry(ctx) {
                Ok(()) => tracing::info!("Spotify configuration saved"),
                Err(_) => tracing::warn!("failed to write Spotify configuration"),
            }
        } else {
            tracing::warn!(
                "Spotify configuration was not persisted because cosmic-config is unavailable"
            );
        }
        self.config.spotify_client_id = id;
        self.init_spotify();
    }

    /// Initialize or reinitialize the Spotify client from the current config.
    fn init_spotify(&mut self) {
        let client_id = self.config.spotify_client_id.trim().to_string();
        if client_id.is_empty() {
            self.spotify_auth = AuthState::Unconfigured;
            self.spotify_client = None;
            self.spotify_like = LikeState::Unavailable;
            return;
        }
        if spotify::validate_client_id(&client_id).is_err() {
            tracing::warn!("configured Spotify Client ID is invalid");
            self.spotify_auth = AuthState::Unconfigured;
            self.spotify_client = None;
            self.spotify_like = LikeState::Unavailable;
            return;
        }

        let store = SecretServiceTokenStore::new();
        match store.load() {
            Ok(tokens) => {
                tracing::info!("Spotify credentials loaded from Secret Service");
                self.spotify_client =
                    Some(SpotifyClient::new(client_id, store).with_tokens(tokens));
                self.spotify_auth = AuthState::Connected;
            }
            Err(KeyringError::Missing) => {
                tracing::debug!("no Spotify credentials found in Secret Service");
                self.spotify_client = Some(SpotifyClient::new(client_id, store));
                self.spotify_auth = AuthState::Disconnected;
            }
            Err(error) => {
                tracing::warn!(%error, "failed to load Spotify credentials from Secret Service");
                self.spotify_client = Some(SpotifyClient::new(client_id, store));
                self.spotify_auth = AuthState::Disconnected;
            }
        }
        self.spotify_like = LikeState::Unavailable;
    }

    fn estimated_position(&self) -> Duration {
        let base = self.track.position;
        if self.track.status.is_playing() {
            base + self.position_sampled_at.elapsed()
        } else {
            base
        }
    }

    fn estimated_progress(&self) -> f64 {
        let Some(len) = self.track.length.filter(|d| !d.is_zero()) else {
            return 0.0;
        };
        (self.estimated_position().as_secs_f64() / len.as_secs_f64()).clamp(0.0, 1.0)
    }

    fn apply_mpris_outcome(&mut self, outcome: MprisPollOutcome) -> Task<cosmic::Action<Message>> {
        let state = match &outcome {
            MprisPollOutcome::Connected(_) => MprisDiagnosticState::Connected,
            MprisPollOutcome::Unavailable => MprisDiagnosticState::Unavailable,
            MprisPollOutcome::Failed(error) => MprisDiagnosticState::Failed(error.kind()),
        };

        if mpris_transition_changed(self.mpris_diagnostic_state, state) {
            match &outcome {
                MprisPollOutcome::Connected(_) => {
                    tracing::info!("Spotify MPRIS connected");
                }
                MprisPollOutcome::Unavailable => {
                    tracing::info!("Spotify MPRIS unavailable");
                }
                MprisPollOutcome::Failed(error) => {
                    tracing::warn!(kind = ?error.kind(), %error, "MPRIS polling failed");
                }
            }
            self.mpris_diagnostic_state = Some(state);
        }

        match outcome {
            MprisPollOutcome::Connected(snapshot) => self.apply_snapshot(*snapshot),
            MprisPollOutcome::Unavailable => self.apply_snapshot(TrackSnapshot::default()),
            MprisPollOutcome::Failed(_) => Task::none(),
        }
    }

    fn apply_snapshot(&mut self, mut snap: TrackSnapshot) -> Task<cosmic::Action<Message>> {
        if let Some((v, at)) = self.volume_override {
            if at.elapsed() < Duration::from_millis(800) {
                snap.volume = v;
            } else {
                self.volume_override = None;
            }
        }

        let art_changed = match (&self.current_art_url, &snap.art_url) {
            (None, Some(_)) => true,
            (Some(old), Some(new)) => old != new,
            (Some(_), None) => {
                self.album_art = None;
                self.current_art_url = None;
                false
            }
            (None, None) => false,
        };

        let position_jump = snap
            .position
            .as_millis()
            .abs_diff(self.track.position.as_millis())
            > 1500
            || snap.track_id != self.track.track_id
            || snap.title != self.track.title;

        if position_jump || !self.track.connected {
            self.position_sampled_at = Instant::now();
        } else if snap.status.is_playing() && self.track.status.is_playing() {
            let estimated = self.estimated_position();
            let drift = snap.position.as_millis().abs_diff(estimated.as_millis());
            if drift > 2000 {
                self.position_sampled_at = Instant::now();
            } else {
                // Re-base sample clock so estimated matches MPRIS without a visible jump.
                self.position_sampled_at = Instant::now();
            }
        } else {
            self.position_sampled_at = Instant::now();
        }

        let track_changed = self.track.track_id != snap.track_id;
        self.track = snap;

        if track_changed {
            self.spotify_error = None;
            self.spotify_like = LikeState::Unavailable;
            self.spotify_like_track = None;
        }

        if self.track.connected {
            self.marquee.set_text(self.track.display_line());
        } else {
            self.marquee.clear();
        }

        // Start the library lookup before loading album art. Both tasks are
        // asynchronous, but `Task::perform` returns immediately; returning
        // from the artwork branch first used to skip this lookup permanently
        // for the first snapshot of every track.
        if track_changed && self.spotify_auth == AuthState::Connected {
            return self.start_like_check();
        }

        let changed_art_url = art_changed.then(|| self.track.art_url.clone()).flatten();
        if let Some(url) = changed_art_url {
            self.current_art_url = Some(url.clone());
            return Task::perform(art::load_art(url.clone()), move |result| {
                cosmic::Action::App(Message::ArtLoaded { url, result })
            });
        }

        Task::none()
    }

    /// Query the saved-library state for the currently playing Spotify track.
    /// The task uses a new client populated from the Secret Service token so it
    /// never moves the app model's non-cloneable HTTP client onto a worker.
    fn start_like_check(&mut self) -> Task<cosmic::Action<Message>> {
        let Some(track_id) = self.track.track_id.clone() else {
            self.spotify_like = LikeState::Unavailable;
            self.spotify_like_track = None;
            return Task::none();
        };
        let Some(client) = self.spotify_client.as_ref() else {
            self.spotify_like = LikeState::Unavailable;
            return Task::none();
        };

        let client_id = client.client_id().to_owned();
        let result_track_id = track_id.clone();
        self.spotify_like = LikeState::Loading;
        self.spotify_like_track = Some(track_id.clone());
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let store = SecretServiceTokenStore::new();
                    let tokens = store
                        .load()
                        .map_err(|_| SpotifyApiError::Refresh("keyring_load_failed"))?;
                    SpotifyClient::new(client_id, store)
                        .with_tokens(tokens)
                        .library_contains(&track_id)
                })
                .await
                .unwrap_or(Err(SpotifyApiError::Transport("library_task_failed")))
            },
            move |result| {
                cosmic::Action::App(Message::SpotifyLikeCheckResult {
                    track_id: result_track_id,
                    result,
                })
            },
        )
    }

    fn panel_offline(&self) -> Element<'_, Message> {
        let (w, h) = self.core.applet.suggested_size(true);
        widget::icon::from_svg_bytes(
            &include_bytes!("../resources/icons/music-note-symbolic.svg")[..],
        )
        .symbolic(true)
        .icon()
        .size(w.min(h))
        .into()
    }

    /// Popup content: one stable viewport with mutually exclusive pages.
    fn view_popup(&self) -> Element<'_, Message> {
        let page = match self.popup_navigation.current() {
            PopupPage::Player => self.player_page(),
            PopupPage::SpotifySettings => self.spotify_settings_page(),
        };

        // Paint the native background across the same width as the compositor blur.
        // Move the former 10px side gaps inside the viewport to preserve content width.
        let viewport = widget::container(page)
            .padding([12, 22])
            .width(Length::Fixed(POPUP_SURFACE_WIDTH as f32))
            // `popup_container` autosizes to its child. A fixed child height is
            // therefore required; positioner limits alone do not stop the
            // surface from shrinking to the current page's content.
            .height(Length::Fixed(POPUP_HEIGHT))
            .style(popup_viewport_style);

        self.core.applet.popup_container(viewport).into()
    }

    fn player_page(&self) -> Element<'_, Message> {
        let gear =
            widget::button::icon(widget::icon::from_name("preferences-system-symbolic").size(16))
                .on_press(Message::OpenSpotifySettings)
                .tooltip(fl!("spotify-settings-open"));

        let header: Element<'_, Message> = widget::row::with_capacity(3)
            .align_y(Vertical::Center)
            .width(Length::Fill)
            .push(widget::container(space::horizontal()).width(Length::Fixed(32.0)))
            .push(
                widget::text::title4(fl!("app-title"))
                    .width(Length::Fill)
                    .align_x(Horizontal::Center),
            )
            .push(gear)
            .into();

        let body: Element<'_, Message> = if self.track.connected {
            self.popup_playing()
        } else {
            let mut offline = widget::column::with_capacity(4)
                .spacing(8)
                .width(Length::Fill)
                .align_x(Horizontal::Center)
                .push(widget::text::title4(fl!("offline")))
                .push(widget::text::body(fl!("nothing-playing")).wrapping(Wrapping::Word));

            if self.spotify_auth == AuthState::Unconfigured {
                offline = offline.push(
                    widget::text::caption(fl!("spotify-settings-hint")).wrapping(Wrapping::Word),
                );
            }

            offline.into()
        };

        widget::column::with_capacity(2)
            .spacing(12)
            .push(header)
            .push(popup_page_body(PopupPage::Player, body))
            .height(Length::Fill)
            .into()
    }

    fn spotify_settings_page(&self) -> Element<'_, Message> {
        let back = widget::button::icon(widget::icon::from_name("go-previous-symbolic").size(16))
            .on_press(Message::PopupBack)
            .tooltip(fl!("back"));

        let header: Element<'_, Message> = widget::row::with_capacity(2)
            .spacing(8)
            .align_y(Vertical::Center)
            .push(back)
            .push(widget::text::title4(fl!("spotify-settings-title")))
            .into();

        widget::column::with_capacity(2)
            .spacing(12)
            .push(header)
            .push(popup_page_body(
                PopupPage::SpotifySettings,
                self.spotify_setup_section(),
            ))
            .height(Length::Fill)
            .into()
    }

    fn panel_playing(&self) -> Element<'_, Message> {
        // Album art: use non-symbolic applet size (XS=24, S=32, …) so cover isn't tiny.
        let (art_px, _) = self.core.applet.suggested_size(false);
        let art_size = f32::from(art_px);

        let art: Element<'_, Message> = if let Some(handle) = &self.album_art {
            rounded_cover(handle.clone(), art_size)
        } else {
            widget::icon::from_name("multimedia-player-symbolic")
                .size(art_px)
                .symbolic(true)
                .icon()
                .into()
        };

        let marquee = self.marquee.view(|s| {
            self.core
                .applet
                .text(s.to_owned())
                .wrapping(Wrapping::None)
                .into()
        });

        // Thin progress under the marquee (still one visual "line" next to the cover).
        let progress = self.estimated_progress();
        let bar = progress_bar(progress, PANEL_PROGRESS_WIDTH, 2.0);

        let text_col = widget::column::with_capacity(2)
            .spacing(4)
            .push(marquee)
            .push(bar);

        widget::row::with_capacity(2)
            .spacing(8)
            .align_y(Vertical::Center)
            .push(art)
            .push(text_col)
            .into()
    }

    fn popup_playing(&self) -> Element<'_, Message> {
        let art_size = f32::from(POPUP_ART);
        let art_inner: Element<'_, Message> = if let Some(handle) = &self.album_art {
            rounded_cover(handle.clone(), art_size)
        } else {
            widget::icon::from_name("multimedia-player-symbolic")
                .size(64)
                .icon()
                .into()
        };
        let art_cover: Element<'_, Message> = widget::mouse_area(art_inner)
            .on_press(Message::OpenInSpotify)
            .into();

        let art: Element<'_, Message> = if let Some(like_button) = self.like_button() {
            let overlay = widget::container(like_button)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Horizontal::Right)
                .align_y(Vertical::Bottom)
                .padding(2);
            cosmic::iced::widget::Stack::with_capacity(2)
                .width(Length::Fixed(art_size))
                .height(Length::Fixed(art_size))
                .clip(true)
                .push(art_cover)
                .push(overlay)
                .into()
        } else {
            art_cover
        };

        let title_text = if self.track.title.is_empty() {
            "\u{2014}"
        } else {
            self.track.title.as_str()
        };
        let artist_text = if self.track.artist.is_empty() {
            "\u{2014}"
        } else {
            self.track.artist.as_str()
        };

        let pos = self.estimated_position();
        let progress = self.estimated_progress();
        let seek = widget::slider(0.0..=1.0, progress, Message::Seek)
            .step(0.001)
            .width(Length::Fill);
        let time_label = format!(
            "{} / {}",
            format_duration(pos),
            self.track.length_label()
        );

        let play_icon = if self.track.status.is_playing() {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        };

        let controls: Element<'_, Message> = widget::row::with_capacity(3)
            .spacing(16)
            .align_y(Vertical::Center)
            .push(
                widget::button::icon(widget::icon::from_name("media-skip-backward-symbolic"))
                    .on_press_maybe(self.track.can_go_previous.then_some(Message::Previous)),
            )
            .push(
                widget::button::icon(widget::icon::from_name(play_icon))
                    .on_press(Message::PlayPause),
            )
            .push(
                widget::button::icon(widget::icon::from_name("media-skip-forward-symbolic"))
                    .on_press_maybe(self.track.can_go_next.then_some(Message::Next)),
            )
            .into();

        let mut player = widget::column::with_capacity(7)
            .spacing(12)
            .width(Length::Fill)
            .align_x(Horizontal::Center)
            .push(art)
            .push(
                widget::text::title4(title_text)
                    .wrapping(Wrapping::Word)
                    .width(Length::Fill)
                    .align_x(Horizontal::Center),
            )
            .push(
                widget::text::body(artist_text)
                    .wrapping(Wrapping::Word)
                    .width(Length::Fill)
                    .align_x(Horizontal::Center),
            )
            .push(seek)
            .push(widget::text::caption(time_label))
            .push(controls);

        if let Some(error) = &self.spotify_error {
            player = player.push(
                widget::text::caption(error.clone())
                    .wrapping(Wrapping::Word)
                    .width(Length::Fill)
                    .align_x(Horizontal::Center),
            );
        }

        player.into()
    }

    /// Build the body of the Spotify Settings page.
    fn spotify_setup_section(&self) -> Element<'_, Message> {
        let mut section = widget::column::with_capacity(8).spacing(8);

        let show_howto = matches!(
            self.spotify_auth,
            AuthState::Unconfigured | AuthState::Disconnected
        );
        if show_howto {
            section = section
                .push(widget::text::body(fl!("spotify-setup-intro")).wrapping(Wrapping::Word))
                .push(widget::text::caption(fl!("spotify-howto-1")).wrapping(Wrapping::Word))
                .push(widget::text::caption(fl!("spotify-howto-2")).wrapping(Wrapping::Word))
                .push(widget::text::caption(fl!("spotify-howto-3")).wrapping(Wrapping::Word))
                .push(widget::text::caption(fl!("spotify-howto-4")).wrapping(Wrapping::Word))
                .push(
                    widget::text::caption(fl!("spotify-redirect-uri-label"))
                        .wrapping(Wrapping::Word),
                )
                .push(
                    widget::text::caption("http://127.0.0.1:43821/callback")
                        .wrapping(Wrapping::Word),
                )
                .push(widget::text::caption(fl!("spotify-howto-5")).wrapping(Wrapping::Word))
                .push(widget::text::caption(fl!("spotify-howto-6")).wrapping(Wrapping::Word))
                .push(space::vertical().height(Length::Fixed(8.0)));
        }

        // Client ID field + single Connect action for setup/disconnected states.
        if matches!(
            self.spotify_auth,
            AuthState::Unconfigured | AuthState::Disconnected
        ) {
            // Placeholder-only: no separate label (avoids duplicated "Spotify Client ID").
            let input = widget::text_input(
                fl!("spotify-client-id-placeholder"),
                &self.spotify_client_id_input,
            )
            .on_input(Message::SpotifyClientIdInput);

            section = section.push(input).push(
                widget::button::suggested(fl!("connect-spotify")).on_press_maybe(
                    self.client_id_input_is_valid()
                        .then_some(Message::SpotifyConnect),
                ),
            );
        }

        if self.spotify_auth == AuthState::Connecting {
            section = section
                .push(space::vertical().height(Length::Fixed(8.0)))
                .push(widget::text::body(fl!("spotify-connecting")));
        }

        if self.spotify_auth == AuthState::ReconnectRequired {
            section = section
                .push(space::vertical().height(Length::Fixed(8.0)))
                .push(
                    widget::button::suggested(fl!("spotify-reconnect"))
                        .on_press(Message::SpotifyConnect),
                );
        }

        if self.spotify_auth == AuthState::Connected {
            section = section
                .push(widget::text::body(fl!("spotify-connected")))
                .push(
                    widget::button::standard(fl!("spotify-disconnect"))
                        .on_press(Message::SpotifyDisconnect),
                );
        }

        if let Some(error) = &self.spotify_error {
            section = section.push(widget::text::caption(error.clone()).wrapping(Wrapping::Word));
        }

        section
            .push(space::vertical().height(Length::Fixed(18.0)))
            .push(self.update_section())
            .into()
    }

    fn update_section(&self) -> Element<'_, Message> {
        let mut section = widget::column::with_capacity(10)
            .spacing(6)
            .push(widget::text::title4(fl!("updates-title")))
            .push(widget::text::caption(format!(
                "{} {}",
                fl!("updates-installed-version"),
                env!("CARGO_PKG_VERSION")
            )));

        let release = self.update_state.release().map(|(release, _)| release);
        if let Some(release) = release {
            section = section.push(widget::text::body(format!(
                "{} {}",
                fl!("updates-available-version"),
                release.version
            )));
            if let Some(notes) = release.notes.as_deref() {
                section = section
                    .push(widget::text::caption(fl!("updates-release-notes")))
                    .push(
                        widget::text::body(update::summarize_notes(notes)).wrapping(Wrapping::Word),
                    );
            }
        }

        section = match &self.update_state {
            UpdateState::Idle => section,
            UpdateState::Checking { .. } => {
                section.push(widget::text::body(fl!("updates-checking")))
            }
            UpdateState::UpToDate => section.push(widget::text::body(fl!("updates-up-to-date"))),
            UpdateState::Available {
                release,
                install_kind,
            } => {
                let action = update::action_for_install(*install_kind, release);
                let explanation = match action {
                    InstallAction::InstallLocal => fl!("updates-local-explanation"),
                    InstallAction::OpenPackageInstaller => fl!("updates-deb-explanation"),
                    InstallAction::OpenRelease => fl!("updates-unsupported"),
                };
                section
                    .push(widget::text::body(explanation).wrapping(Wrapping::Word))
                    .push(update_action_button(action))
            }
            UpdateState::NetworkError => {
                section.push(widget::text::body(fl!("updates-network-error")))
            }
            UpdateState::CheckError => section.push(widget::text::body(fl!("updates-check-error"))),
            UpdateState::Installing { install_kind, .. } => {
                let text = if *install_kind == InstallKind::Debian {
                    fl!("updates-opening-installer")
                } else {
                    fl!("updates-installing")
                };
                section.push(widget::text::body(text))
            }
            UpdateState::Installed(InstallOutcome::LocalInstalled) => {
                section.push(widget::text::body(fl!("updates-installed")))
            }
            UpdateState::Installed(InstallOutcome::PackageInstallerOpened) => {
                section.push(widget::text::body(fl!("updates-installer-opened")))
            }
            UpdateState::InstallError {
                release,
                install_kind,
            } => {
                let action = update::action_for_install(*install_kind, release);
                let section = section
                    .push(widget::text::body(fl!("updates-install-error")))
                    .push(update_action_button(action));
                if action == InstallAction::OpenRelease {
                    section
                } else {
                    section.push(
                        widget::button::standard(fl!("updates-open-release"))
                            .on_press(Message::OpenUpdateRelease),
                    )
                }
            }
            UpdateState::Development { .. } => section
                .push(widget::text::body(fl!("updates-development")))
                .push(
                    widget::button::standard(fl!("updates-open-release"))
                        .on_press(Message::OpenUpdateRelease),
                ),
        };

        let check_button = widget::button::standard(fl!("updates-check"))
            .on_press_maybe((!self.update_state.is_busy()).then_some(Message::CheckForUpdates));
        section.push(check_button).into()
    }

    /// Build the like button for the current track, if applicable.
    fn like_button(&self) -> Option<Element<'_, Message>> {
        if self.spotify_auth != AuthState::Connected {
            return None;
        }
        let has_track_id = self.track.track_id.is_some();
        if !has_track_id {
            return None;
        }

        let presentation = like_button_presentation(self.spotify_like)?;
        let icon = match presentation.icon {
            LikeIcon::Outline => widget::icon::icon(
                widget::icon::from_svg_bytes(
                    &include_bytes!("../resources/icons/heart-outline-symbolic.svg")[..],
                )
                .symbolic(true),
            )
            .size(14),
            LikeIcon::Filled => widget::icon::icon(
                widget::icon::from_svg_bytes(
                    &include_bytes!("../resources/icons/heart-filled-symbolic.svg")[..],
                )
                .symbolic(true),
            )
            .size(14),
            LikeIcon::Loading => widget::icon::from_name("view-refresh-symbolic")
                .size(14)
                .symbolic(true)
                .icon(),
            LikeIcon::Error => widget::icon::from_name("dialog-warning-symbolic")
                .size(14)
                .symbolic(true)
                .icon(),
        };
        let label = localized_like_label(presentation.label);
        let badge = widget::container(icon)
            .width(Length::Fixed(22.0))
            .height(Length::Fixed(22.0))
            .align_x(Horizontal::Center)
            .align_y(Vertical::Center)
            .style(like_on_art_style);
        let mut hit = widget::mouse_area(badge);
        if presentation.enabled {
            hit = hit.on_press(Message::SpotifyLikeToggle);
        }

        Some(
            widget::tooltip::tooltip(hit, widget::text::caption(label), widget::tooltip::Position::Top)
                .into(),
        )
    }
}

fn popup_page_body<'a>(page: PopupPage, content: Element<'a, Message>) -> Element<'a, Message> {
    if page.allows_vertical_scroll() {
        widget::scrollable::vertical(content)
            .height(Length::Fill)
            .into()
    } else {
        widget::container(content).height(Length::Fill).into()
    }
}

fn rounded_cover(handle: Handle, size: f32) -> Element<'static, Message> {
    let radius = (size * 0.14).clamp(3.0, 16.0);
    widget::image(handle)
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .border_radius(radius)
        .into()
}

fn like_on_art_style(_theme: &cosmic::Theme) -> widget::container::Style {
    widget::container::Style {
        background: Some(cosmic::iced::Background::Color(cosmic::iced::Color::from_rgba(
            0.0, 0.0, 0.0, 0.7,
        ))),
        border: cosmic::iced::Border {
            radius: 11.0.into(),
            width: 0.0,
            color: cosmic::iced::Color::TRANSPARENT,
        },
        ..widget::container::Style::default()
    }
}

fn update_action_button(action: InstallAction) -> Element<'static, Message> {
    match action {
        InstallAction::InstallLocal => widget::button::suggested(fl!("updates-install"))
            .on_press(Message::InstallUpdate)
            .into(),
        InstallAction::OpenPackageInstaller => {
            widget::button::suggested(fl!("updates-open-installer"))
                .on_press(Message::InstallUpdate)
                .into()
        }
        InstallAction::OpenRelease => widget::button::standard(fl!("updates-open-release"))
            .on_press(Message::OpenUpdateRelease)
            .into(),
    }
}

fn begin_check(state: &mut UpdateState, next_operation_id: &mut u64) -> Option<u64> {
    if state.is_busy() {
        return None;
    }
    *next_operation_id = next_operation_id.wrapping_add(1);
    let operation_id = *next_operation_id;
    *state = UpdateState::Checking { operation_id };
    Some(operation_id)
}

fn apply_check_result(
    state: &mut UpdateState,
    operation_id: u64,
    result: Result<ReleaseInfo, CheckError>,
    installed_version: &semver::Version,
    install_kind: InstallKind,
) {
    if !matches!(
        state,
        UpdateState::Checking {
            operation_id: current
        } if *current == operation_id
    ) {
        tracing::debug!(operation_id, "stale update check result ignored");
        return;
    }

    *state = match result {
        Ok(release) if !update::release_is_newer(installed_version, &release.version) => {
            UpdateState::UpToDate
        }
        Ok(release) if install_kind == InstallKind::Development => {
            UpdateState::Development { release }
        }
        Ok(release) => UpdateState::Available {
            release,
            install_kind,
        },
        Err(CheckError::Network) => UpdateState::NetworkError,
        Err(CheckError::InvalidRelease) => UpdateState::CheckError,
    };
}

fn begin_install(
    state: &mut UpdateState,
    next_operation_id: &mut u64,
) -> Option<(u64, ReleaseInfo, InstallKind)> {
    let (release, install_kind) = match state {
        UpdateState::Available {
            release,
            install_kind,
        }
        | UpdateState::InstallError {
            release,
            install_kind,
        } if update::action_for_install(*install_kind, release) != InstallAction::OpenRelease => {
            (release.clone(), *install_kind)
        }
        _ => return None,
    };
    *next_operation_id = next_operation_id.wrapping_add(1);
    let operation_id = *next_operation_id;
    *state = UpdateState::Installing {
        operation_id,
        release: release.clone(),
        install_kind,
    };
    Some((operation_id, release, install_kind))
}

fn apply_install_result(
    state: &mut UpdateState,
    operation_id: u64,
    result: Result<InstallOutcome, InstallError>,
) {
    let (release, install_kind) = match state {
        UpdateState::Installing {
            operation_id: current,
            release,
            install_kind,
        } if *current == operation_id => (release.clone(), *install_kind),
        _ => {
            tracing::debug!(operation_id, "stale update installation result ignored");
            return;
        }
    };
    *state = match result {
        Ok(outcome) => UpdateState::Installed(outcome),
        Err(_) => UpdateState::InstallError {
            release,
            install_kind,
        },
    };
}

/// True only if an asynchronous library result still belongs to the track
/// currently displayed by the popup.
fn result_matches_current_track(current_track_id: Option<&str>, result_track_id: &str) -> bool {
    current_track_id == Some(result_track_id)
}

fn is_popup_id(popup: Option<Id>, closed: Id) -> bool {
    popup == Some(closed)
}

fn popup_viewport_style(_theme: &cosmic::Theme) -> widget::container::Style {
    // Let the native popup supply the background, border, and foreground colors.
    widget::container::Style::default()
}

fn progress_bar<'a>(fraction: f64, width: f32, height: f32) -> Element<'a, Message> {
    let fraction = fraction.clamp(0.0, 1.0) as f32;
    let filled = (width * fraction).max(if fraction > 0.0 { 1.0 } else { 0.0 });

    let fill = widget::container(space::horizontal())
        .width(Length::Fixed(filled))
        .height(Length::Fixed(height))
        .style(move |theme: &cosmic::Theme| {
            let mut style = widget::container::Style {
                background: Some(cosmic::iced::Background::Color(
                    theme.cosmic().accent_color().into(),
                )),
                ..Default::default()
            };
            style.border.radius = height.into();
            style
        });

    widget::container(
        widget::row::with_capacity(2)
            .push(fill)
            .push(space::horizontal()),
    )
    .width(Length::Fixed(width))
    .height(Length::Fixed(height))
    .class(cosmic::style::Container::Background)
    .into()
}

async fn poll_mpris() -> MprisPollOutcome {
    match tokio::task::spawn_blocking(mpris::fetch_snapshot).await {
        Ok(outcome) => outcome,
        Err(_) => MprisPollOutcome::Failed(MprisFailure::worker()),
    }
}

fn run_command(cmd: MprisCommand) -> Task<cosmic::Action<Message>> {
    let completed_command = cmd.clone();
    Task::perform(
        async move {
            match tokio::task::spawn_blocking(move || mpris::apply_command(cmd)).await {
                Ok(result) => result,
                Err(_) => Err(MprisFailure::worker()),
            }
        },
        move |result| {
            cosmic::Action::App(Message::CommandDone {
                command: completed_command,
                result,
            })
        },
    )
}

/// Convert a token-safe API error into a localized user-facing category.
fn spotify_error_message(error: &SpotifyApiError) -> String {
    match error {
        SpotifyApiError::Refresh(_) => fl!("spotify-error-auth"),
        SpotifyApiError::Allowlist(_) => fl!("spotify-error-allowlist"),
        SpotifyApiError::RateLimited { .. } => fl!("spotify-error-rate-limited"),
        SpotifyApiError::Transport(_) => fl!("spotify-error-network"),
        SpotifyApiError::Http { status, .. } => {
            format!("{} (HTTP {status})", fl!("spotify-error-api"))
        }
        SpotifyApiError::Malformed(_) => fl!("spotify-error-api"),
    }
}

/// Run the OAuth PKCE authorization flow: bind loopback listener, open browser,
/// wait for callback, exchange code for tokens, and persist via keyring.
fn run_oauth_flow(client_id: &str) -> Result<(), SpotifyApiError> {
    let verifier = spotify::generate_pkce_verifier();
    let state = OAuthState::generate();
    let challenge = verifier.challenge_s256();

    let params = spotify::AuthorizeUrlParams::builder()
        .client_id(client_id)
        .state(state.clone())
        .code_challenge(challenge)
        .build();
    let url = spotify::build_authorize_url(params);

    // Bind listener before opening the browser.
    let listener = spotify::LoopbackListener::bind(
        spotify::DEFAULT_LOOPBACK_ADDR
            .parse()
            .map_err(|_| SpotifyApiError::Transport("bind_failed"))?,
    )
    .map_err(|_| SpotifyApiError::Transport("bind_failed"))?;

    // Open the authorization URL in the system browser.
    std::process::Command::new("xdg-open")
        .arg(&url)
        .spawn()
        .map_err(|_| SpotifyApiError::Transport("browser_open_failed"))?;

    // Wait for the callback (60-second timeout).
    let auth_code = listener
        .wait_for_callback(state.as_str(), Duration::from_secs(60))
        .map_err(|e| match e {
            LoopbackError::Timeout => SpotifyApiError::Transport("auth_timeout"),
            LoopbackError::UserDenied => SpotifyApiError::Allowlist("denied"),
            LoopbackError::StateMismatch => SpotifyApiError::Transport("state_mismatch"),
            _ => SpotifyApiError::Transport("callback_error"),
        })?;

    // Exchange the authorization code for tokens.
    let store = SecretServiceTokenStore::new();
    let client = SpotifyClient::new(client_id.to_string(), store);
    let tokens = client.exchange_code(&auth_code, &verifier)?;

    // Tokens are persisted by `exchange_code` via `set_tokens`.
    let _ = tokens;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AppModel, LikeIcon, LikeState, Message, MprisDiagnosticState, POPUP_HEIGHT,
        POPUP_SURFACE_WIDTH, PanelDiagnosticSnapshot, PopupNavigation, PopupPage, UpdateState,
        apply_check_result, apply_install_result, begin_check, begin_install, diagnostics_changed,
        is_popup_id, like_button_presentation, mpris_transition_changed, popup_viewport_style,
        result_matches_current_track, should_log_resize,
    };
    use crate::mpris::MprisFailureKind;
    use crate::update::{CheckError, InstallKind, InstallOutcome, ReleaseInfo};
    use cosmic::Application;
    use cosmic::iced::advanced::{renderer::Headless, widget::Tree};
    use cosmic::iced::futures::{StreamExt, executor::block_on};
    use cosmic::iced::runtime::{Action as IcedAction, task};
    use cosmic::iced::window::Id;
    use cosmic::iced::{Font, Length, Limits, Pixels, Rectangle, Size};
    use semver::Version;

    #[test]
    fn offline_icon_uses_the_panels_symbolic_size() {
        use cosmic::applet::{Size as AppletSize, cosmic_panel_config::PanelSize};

        let mut app = AppModel::default();
        for preset in [PanelSize::XS, PanelSize::S] {
            app.core.applet.size = AppletSize::PanelSize(preset);
            let (width, height) = app.core.applet.suggested_size(true);
            let icon = app.panel_offline();
            assert_eq!(
                icon.as_widget().size(),
                Size::new(
                    Length::Fixed(f32::from(width)),
                    Length::Fixed(f32::from(height)),
                )
            );
        }
    }

    #[test]
    fn native_popup_background_covers_the_surface_on_both_pages() {
        let renderer = block_on(<cosmic::Renderer as Headless>::new(
            Font::DEFAULT,
            Pixels(16.0),
            Some("tiny-skia"),
        ))
        .expect("headless renderer");
        let surface = Size::new(POPUP_SURFACE_WIDTH as f32, POPUP_HEIGHT);
        let limits = Limits::new(Size::ZERO, surface);
        let mut app = AppModel::default();

        for page in [PopupPage::Player, PopupPage::SpotifySettings] {
            if page == PopupPage::SpotifySettings {
                app.popup_navigation.open_settings();
            }
            let mut popup = app.view_popup();
            let mut tree = Tree::new(&popup);
            let layout = popup.as_widget_mut().layout(&mut tree, &renderer, &limits);
            // libcosmic nests its painted container inside an alignment container and Autosize.
            let background = layout.children()[0].children()[0].bounds();
            assert_eq!(background, Rectangle::with_size(surface), "{page:?}");
        }
    }

    #[test]
    fn popup_is_registered_for_cosmic_frosted_settings() {
        let mut app = AppModel::default();
        let parent = Id::unique();
        app.core.set_main_window_id(Some(parent));
        app.core.set_app_type(cosmic::core::AppType::Applet);
        let mut runtime = cosmic::app::cosmic::Cosmic::new(app);

        let open = runtime.update(cosmic::Action::App(Message::TogglePopup));
        let mut actions = task::into_stream(open).expect("opening the popup must emit a task");
        let Some(IcedAction::Output(action)) = block_on(actions.next()) else {
            panic!("the popup must be opened through libcosmic, not directly through iced");
        };
        let _wayland_task = runtime.update(action);

        let id = runtime.app.popup.expect("popup must have an id");
        let (registered_parent, surface, live_settings, _) = &runtime.surface_views[&id];
        assert_eq!(*registered_parent, Some(parent));
        assert_eq!(live_settings(&runtime.app).blur, None);
        let mut theme = cosmic::Theme::dark().cosmic().clone();
        for enabled in [false, true] {
            theme.frosted_applets = enabled;
            let theme = cosmic::Theme::custom(std::sync::Arc::new(theme.clone()));
            assert_eq!(runtime.app.core.blur(&theme, Some(*surface)), enabled);
        }
    }

    #[test]
    fn popup_viewport_leaves_the_native_popup_style_visible() {
        let themes = [
            cosmic::Theme::light(),
            cosmic::Theme::dark(),
            cosmic::Theme::light_hc(),
            cosmic::Theme::dark_hc(),
        ];

        for theme in themes {
            let style = popup_viewport_style(&theme);
            assert!(
                style.background.is_none(),
                "viewport must not paint a background"
            );
            assert_eq!(style.border.width, 0.0);
            assert_eq!(style.text_color, None);
            assert_eq!(style.icon_color, None);
        }
    }

    fn update_release() -> ReleaseInfo {
        ReleaseInfo {
            version: Version::new(0, 4, 0),
            tag: "v0.4.0".to_string(),
            notes: Some("Notes".to_string()),
            html_url: "https://github.com/brunocasarotti/cosmictify/releases/tag/v0.4.0"
                .to_string(),
            deb_url: None,
        }
    }

    #[test]
    fn busy_update_state_rejects_duplicate_actions() {
        let mut state = UpdateState::Idle;
        let mut next_operation_id = 0;
        let first = begin_check(&mut state, &mut next_operation_id);
        let duplicate = begin_check(&mut state, &mut next_operation_id);

        assert_eq!(first, Some(1));
        assert_eq!(duplicate, None);
        assert!(state.is_busy());

        state = UpdateState::Available {
            release: update_release(),
            install_kind: InstallKind::Local,
        };
        let install = begin_install(&mut state, &mut next_operation_id);
        let duplicate_install = begin_install(&mut state, &mut next_operation_id);
        assert_eq!(install.map(|(id, _, _)| id), Some(2));
        assert_eq!(duplicate_install, None);
    }

    #[test]
    fn stale_update_results_do_not_replace_current_state() {
        let mut state = UpdateState::Checking { operation_id: 2 };
        apply_check_result(
            &mut state,
            1,
            Ok(update_release()),
            &Version::new(0, 3, 0),
            InstallKind::Local,
        );
        assert!(matches!(state, UpdateState::Checking { operation_id: 2 }));

        apply_check_result(
            &mut state,
            2,
            Err(CheckError::Network),
            &Version::new(0, 3, 0),
            InstallKind::Local,
        );
        assert!(matches!(state, UpdateState::NetworkError));

        state = UpdateState::Installing {
            operation_id: 4,
            release: update_release(),
            install_kind: InstallKind::Local,
        };
        apply_install_result(&mut state, 3, Ok(InstallOutcome::LocalInstalled));
        assert!(matches!(
            state,
            UpdateState::Installing {
                operation_id: 4,
                ..
            }
        ));
    }

    #[test]
    fn check_result_selects_user_facing_state() {
        let mut state = UpdateState::Checking { operation_id: 1 };
        apply_check_result(
            &mut state,
            1,
            Ok(update_release()),
            &Version::new(0, 4, 0),
            InstallKind::Local,
        );
        assert!(matches!(state, UpdateState::UpToDate));

        state = UpdateState::Checking { operation_id: 2 };
        apply_check_result(
            &mut state,
            2,
            Ok(update_release()),
            &Version::new(0, 3, 0),
            InstallKind::Development,
        );
        assert!(matches!(state, UpdateState::Development { .. }));
    }

    #[test]
    fn library_result_only_applies_to_the_current_track() {
        assert!(result_matches_current_track(Some("current"), "current"));
        assert!(!result_matches_current_track(Some("current"), "stale"));
        assert!(!result_matches_current_track(None, "stale"));
    }

    #[test]
    fn like_button_states_are_distinct_and_accessibly_named() {
        let unsaved = like_button_presentation(LikeState::Unsaved).unwrap();
        assert_eq!(unsaved.icon, LikeIcon::Outline);
        assert!(!unsaved.selected);
        assert!(unsaved.enabled);
        assert_eq!(unsaved.label, "spotify-like-add");

        let saved = like_button_presentation(LikeState::Saved).unwrap();
        assert_eq!(saved.icon, LikeIcon::Filled);
        assert!(saved.selected);
        assert!(saved.enabled);
        assert_eq!(saved.label, "spotify-like-remove");

        let loading = like_button_presentation(LikeState::Loading).unwrap();
        assert_eq!(loading.icon, LikeIcon::Loading);
        assert!(!loading.enabled);
        assert_eq!(loading.label, "spotify-like-loading");

        let mutating = like_button_presentation(LikeState::Mutating).unwrap();
        assert_eq!(mutating.icon, LikeIcon::Loading);
        assert!(!mutating.enabled);
        assert_eq!(mutating.label, "spotify-like-updating");

        let error = like_button_presentation(LikeState::Error).unwrap();
        assert_eq!(error.icon, LikeIcon::Error);
        assert!(error.enabled);
        assert_eq!(error.label, "spotify-like-error");

        assert!(like_button_presentation(LikeState::Unavailable).is_none());
    }

    #[test]
    fn popup_id_match_is_exact() {
        let popup = Id::unique();
        let other = Id::unique();
        assert!(is_popup_id(Some(popup), popup));
        assert!(!is_popup_id(Some(popup), other));
        assert!(!is_popup_id(None, popup));
    }

    #[test]
    fn popup_navigation_is_bounded_and_repeatable() {
        let mut navigation = PopupNavigation::default();
        assert_eq!(navigation.current(), PopupPage::Player);

        navigation.back();
        assert_eq!(navigation.pages, vec![PopupPage::Player]);

        navigation.open_settings();
        navigation.open_settings();
        assert_eq!(
            navigation.pages,
            vec![PopupPage::Player, PopupPage::SpotifySettings]
        );

        navigation.back();
        assert_eq!(navigation.current(), PopupPage::Player);
        navigation.open_settings();
        navigation.reset();
        assert_eq!(navigation.pages, vec![PopupPage::Player]);
    }

    #[test]
    fn only_settings_page_allows_vertical_scroll() {
        assert!(!PopupPage::Player.allows_vertical_scroll());
        assert!(PopupPage::SpotifySettings.allows_vertical_scroll());
    }

    #[test]
    fn popup_navigation_preserves_settings_state() {
        let persisted_client_id = "e117d2b248334356b28cdf56be6eba18";
        let edited_client_id = "0123456789abcdef0123456789abcdef";
        let mut app = AppModel::default();
        app.config.spotify_client_id = persisted_client_id.to_string();

        // Exercise the same message emitted by the Settings text input so the
        // test covers user-edited state rather than seeding the field directly.
        drop(app.update(Message::SpotifyClientIdInput(edited_client_id.to_string())));

        for _ in 0..8 {
            drop(app.update(Message::OpenSpotifySettings));
            drop(app.update(Message::PopupBack));
        }
        // Closing and reopening the popup resets only navigation state.
        let popup = Id::unique();
        app.popup = Some(popup);
        drop(app.update(Message::OpenSpotifySettings));
        drop(app.update(Message::PopupClosed(popup)));

        assert_eq!(app.popup_navigation.current(), PopupPage::Player);
        assert_eq!(app.popup, None);
        assert_eq!(app.config.spotify_client_id, persisted_client_id);
        assert_eq!(app.spotify_client_id_input, edited_client_id);
    }

    #[test]
    fn panel_diagnostics_only_report_real_changes() {
        let first = PanelDiagnosticSnapshot::for_test("DP-1", 1.0, Some((320.0, 32.0)));
        let same = first.clone();
        let other_output = PanelDiagnosticSnapshot::for_test("HDMI-A-1", 1.0, Some((320.0, 32.0)));
        let other_scale = PanelDiagnosticSnapshot::for_test("DP-1", 1.5, Some((320.0, 32.0)));
        let other_bounds = PanelDiagnosticSnapshot::for_test("DP-1", 1.0, Some((420.0, 48.0)));

        assert!(!diagnostics_changed(&first, &same));
        assert!(diagnostics_changed(&first, &other_output));
        assert!(diagnostics_changed(&first, &other_scale));
        assert!(diagnostics_changed(&first, &other_bounds));
    }

    #[test]
    fn identical_resize_is_suppressed() {
        assert!(should_log_resize(None, (320.0, 32.0)));
        assert!(!should_log_resize(Some((320.0, 32.0)), (320.0, 32.0)));
        assert!(should_log_resize(Some((320.0, 32.0)), (420.0, 48.0)));
    }

    #[test]
    fn mpris_diagnostics_only_report_state_or_category_changes() {
        let connected = MprisDiagnosticState::Connected;
        let unavailable = MprisDiagnosticState::Unavailable;
        let finder_failed = MprisDiagnosticState::Failed(MprisFailureKind::Finder);
        let enumerate_failed = MprisDiagnosticState::Failed(MprisFailureKind::Enumeration);

        assert!(mpris_transition_changed(None, connected));
        assert!(!mpris_transition_changed(Some(connected), connected));
        assert!(mpris_transition_changed(Some(connected), unavailable));
        assert!(!mpris_transition_changed(
            Some(finder_failed),
            finder_failed
        ));
        assert!(mpris_transition_changed(
            Some(finder_failed),
            enumerate_failed
        ));
    }
}
