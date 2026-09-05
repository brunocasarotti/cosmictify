// SPDX-License-Identifier: MIT

use semver::Version;
use serde::Deserialize;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/brunocasarotti/cosmictify/releases/latest";
const RAW_REPOSITORY_URL: &str = "https://raw.githubusercontent.com/brunocasarotti/cosmictify";
const USER_AGENT: &str = concat!("cosmictify/", env!("CARGO_PKG_VERSION"));
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RELEASE_RESPONSE_BYTES: u64 = 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 1024 * 1024;
const MAX_NOTES_CHARS: usize = 800;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: Version,
    pub tag: String,
    pub notes: Option<String>,
    pub html_url: String,
    pub deb_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    Local,
    Debian,
    Development,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallAction {
    InstallLocal,
    OpenPackageInstaller,
    OpenRelease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOutcome {
    LocalInstalled,
    PackageInstallerOpened,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckError {
    Network,
    InvalidRelease,
}

impl fmt::Display for CheckError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network => formatter.write_str("release service unavailable"),
            Self::InvalidRelease => formatter.write_str("release response was not usable"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallError {
    Network,
    MissingAsset,
    File,
    InstallerFailed,
    OpenFailed,
    Unsupported,
}

impl fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network => formatter.write_str("update download failed"),
            Self::MissingAsset => formatter.write_str("release package is missing"),
            Self::File => formatter.write_str("temporary update file could not be written"),
            Self::InstallerFailed => formatter.write_str("update installer failed"),
            Self::OpenFailed => formatter.write_str("system installer could not be opened"),
            Self::Unsupported => formatter.write_str("installation type is not supported"),
        }
    }
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
}

pub fn installed_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo package version must be valid SemVer")
}

pub fn check_latest_release() -> Result<ReleaseInfo, CheckError> {
    fetch_release_from(LATEST_RELEASE_API)
}

fn fetch_release_from(url: &str) -> Result<ReleaseInfo, CheckError> {
    let agent = http_agent();
    let response = agent
        .get(url)
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28")
        .call()
        .map_err(classify_request_error)?;
    let mut body = String::new();
    response
        .into_reader()
        .take(MAX_RELEASE_RESPONSE_BYTES)
        .read_to_string(&mut body)
        .map_err(|_| CheckError::Network)?;
    parse_release(&body)
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(REQUEST_TIMEOUT)
        .timeout_read(REQUEST_TIMEOUT)
        .timeout_write(REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
}

fn classify_request_error(error: ureq::Error) -> CheckError {
    match error {
        ureq::Error::Transport(_) => CheckError::Network,
        ureq::Error::Status(_, _) => CheckError::InvalidRelease,
    }
}

pub fn parse_release(json: &str) -> Result<ReleaseInfo, CheckError> {
    let raw: ApiRelease = serde_json::from_str(json).map_err(|_| CheckError::InvalidRelease)?;
    let version_text = raw.tag_name.strip_prefix('v').unwrap_or(&raw.tag_name);
    let version = Version::parse(version_text).map_err(|_| CheckError::InvalidRelease)?;
    if version.to_string() != version_text || !is_official_release_url(&raw.html_url) {
        return Err(CheckError::InvalidRelease);
    }

    let expected_deb = format!("cosmictify_{}_amd64.deb", version);
    let expected_deb_url = format!(
        "https://github.com/brunocasarotti/cosmictify/releases/download/{}/{expected_deb}",
        raw.tag_name
    );
    let deb_url = raw
        .assets
        .into_iter()
        .find(|asset| asset.name == expected_deb)
        .map(|asset| asset.browser_download_url)
        .filter(|url| url == &expected_deb_url);
    let notes = raw.body.and_then(|body| {
        let trimmed = body.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });

    Ok(ReleaseInfo {
        version,
        tag: raw.tag_name,
        notes,
        html_url: raw.html_url,
        deb_url,
    })
}

fn is_official_release_url(url: &str) -> bool {
    url.starts_with("https://github.com/brunocasarotti/cosmictify/releases/")
}

pub fn release_is_newer(installed: &Version, latest: &Version) -> bool {
    latest > installed
}

pub fn summarize_notes(notes: &str) -> String {
    let mut chars = notes.chars();
    let summary: String = chars.by_ref().take(MAX_NOTES_CHARS).collect();
    if chars.next().is_some() {
        format!("{summary}…")
    } else {
        summary
    }
}

pub fn current_install_kind() -> InstallKind {
    let Ok(executable) = std::env::current_exe() else {
        return InstallKind::Unsupported;
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let debian_owned =
        executable == Path::new("/usr/bin/cosmictify") && debian_package_owns_binary();
    detect_install_kind(&executable, home.as_deref(), debian_owned)
}

pub fn detect_install_kind(
    executable: &Path,
    home: Option<&Path>,
    debian_package_owns_executable: bool,
) -> InstallKind {
    if is_cargo_build_path(executable) {
        return InstallKind::Development;
    }
    if home.is_some_and(|home| executable == home.join(".local/bin/cosmictify")) {
        return InstallKind::Local;
    }
    if executable == Path::new("/usr/bin/cosmictify") && debian_package_owns_executable {
        return InstallKind::Debian;
    }
    InstallKind::Unsupported
}

fn is_cargo_build_path(executable: &Path) -> bool {
    executable
        .components()
        .map(|component| component.as_os_str())
        .any(|component| component == "target")
}

fn debian_package_owns_binary() -> bool {
    Command::new("dpkg-query")
        .args(["-S", "/usr/bin/cosmictify"])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.starts_with("cosmictify:"))
        })
}

pub fn action_for_install(kind: InstallKind, release: &ReleaseInfo) -> InstallAction {
    match kind {
        InstallKind::Local => InstallAction::InstallLocal,
        InstallKind::Debian if release.deb_url.is_some() => InstallAction::OpenPackageInstaller,
        InstallKind::Debian | InstallKind::Development | InstallKind::Unsupported => {
            InstallAction::OpenRelease
        }
    }
}

pub fn install_release(
    kind: InstallKind,
    release: &ReleaseInfo,
) -> Result<InstallOutcome, InstallError> {
    match kind {
        InstallKind::Local => install_local(release),
        InstallKind::Debian => open_debian_installer(release),
        InstallKind::Development | InstallKind::Unsupported => Err(InstallError::Unsupported),
    }
}

pub fn open_release(release_url: &str) -> Result<(), InstallError> {
    if !is_official_release_url(release_url) {
        return Err(InstallError::OpenFailed);
    }
    Command::new("xdg-open")
        .arg(release_url)
        .spawn()
        .map(|_| ())
        .map_err(|_| InstallError::OpenFailed)
}

fn install_local(release: &ReleaseInfo) -> Result<InstallOutcome, InstallError> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or(InstallError::Unsupported)?;
    let prefix = home.join(".local");
    let script_url = format!("{RAW_REPOSITORY_URL}/{}/install.sh", release.tag);
    let script_path = unique_temp_path("install.sh");
    let result = (|| {
        download_to(&script_url, &script_path, Some(MAX_INSTALLER_BYTES))?;
        let status = Command::new("bash")
            .arg(&script_path)
            .arg("--version")
            .arg(release.version.to_string())
            .arg("--prefix")
            .arg(&prefix)
            .status()
            .map_err(|_| InstallError::InstallerFailed)?;
        status
            .success()
            .then_some(InstallOutcome::LocalInstalled)
            .ok_or(InstallError::InstallerFailed)
    })();
    let _ = fs::remove_file(script_path);
    result
}

fn open_debian_installer(release: &ReleaseInfo) -> Result<InstallOutcome, InstallError> {
    let url = release
        .deb_url
        .as_deref()
        .ok_or(InstallError::MissingAsset)?;
    let package_path = unique_temp_path(&format!("cosmictify_{}_amd64.deb", release.version));
    download_to(url, &package_path, None)?;
    let opened = Command::new("xdg-open")
        .arg(&package_path)
        .spawn()
        .map_err(|_| InstallError::OpenFailed);
    if opened.is_err() {
        let _ = fs::remove_file(package_path);
        return Err(InstallError::OpenFailed);
    }
    Ok(InstallOutcome::PackageInstallerOpened)
}

fn download_to(url: &str, destination: &Path, max_bytes: Option<u64>) -> Result<(), InstallError> {
    let response = http_agent()
        .get(url)
        .call()
        .map_err(|_| InstallError::Network)?;
    let mut source = response.into_reader();
    let mut destination_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(destination)
        .map_err(|_| InstallError::File)?;
    let result = (|| {
        if let Some(limit) = max_bytes {
            let mut bytes = Vec::new();
            source
                .by_ref()
                .take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|_| InstallError::Network)?;
            if bytes.len() as u64 > limit {
                return Err(InstallError::File);
            }
            destination_file
                .write_all(&bytes)
                .map_err(|_| InstallError::File)?;
        } else {
            io::copy(&mut source, &mut destination_file).map_err(|_| InstallError::Network)?;
        }
        destination_file.flush().map_err(|_| InstallError::File)?;
        Ok(())
    })();
    if result.is_err() {
        drop(destination_file);
        let _ = fs::remove_file(destination);
    }
    result
}

fn unique_temp_path(suffix: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    std::env::temp_dir().join(format!(
        "cosmictify-{}-{nonce}-{suffix}",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        CheckError, InstallAction, InstallKind, action_for_install, detect_install_kind,
        fetch_release_from, parse_release, release_is_newer, summarize_notes,
    };
    use semver::Version;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::thread;

    const RELEASE_JSON: &str = r#"{
        "tag_name": "v0.4.0",
        "body": "First line\n\nSecond line",
        "html_url": "https://github.com/brunocasarotti/cosmictify/releases/tag/v0.4.0",
        "assets": [
            {
                "name": "cosmictify_0.4.0_amd64.deb",
                "browser_download_url": "https://github.com/brunocasarotti/cosmictify/releases/download/v0.4.0/cosmictify_0.4.0_amd64.deb"
            }
        ]
    }"#;

    fn serve_once(status: u16, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("test server should bind");
        let address = listener
            .local_addr()
            .expect("test server should have an address");
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("test server should accept");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let reason = if status == 200 { "OK" } else { "Error" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("test server should respond");
        });
        format!("http://{address}/release")
    }

    #[test]
    fn release_fetch_distinguishes_network_and_response_errors() {
        let release = fetch_release_from(&serve_once(200, RELEASE_JSON))
            .expect("valid HTTP response should parse");
        assert_eq!(release.version, Version::new(0, 4, 0));

        let response_error = fetch_release_from(&serve_once(500, "server error"));
        assert_eq!(response_error, Err(CheckError::InvalidRelease));

        let unavailable = TcpListener::bind("127.0.0.1:0").expect("port should bind");
        let address = unavailable.local_addr().expect("port should have address");
        drop(unavailable);
        let network_error = fetch_release_from(&format!("http://{address}/release"));
        assert_eq!(network_error, Err(CheckError::Network));
    }

    #[test]
    fn normalizes_supported_release_tags() {
        let with_prefix = parse_release(RELEASE_JSON).expect("v-prefixed tag should parse");
        let without_prefix = parse_release(&RELEASE_JSON.replace("v0.4.0", "0.4.0"))
            .expect("plain semantic version should parse");

        assert_eq!(with_prefix.version, Version::new(0, 4, 0));
        assert_eq!(without_prefix.version, Version::new(0, 4, 0));
        assert!(parse_release(&RELEASE_JSON.replace("v0.4.0", "latest")).is_err());
    }

    #[test]
    fn compares_installed_and_latest_semantic_versions() {
        let latest = Version::new(0, 4, 0);
        assert!(release_is_newer(&Version::new(0, 3, 0), &latest));
        assert!(!release_is_newer(&latest, &latest));
        assert!(!release_is_newer(&Version::new(0, 5, 0), &latest));
    }

    #[test]
    fn parses_release_metadata_and_assets() {
        let release = parse_release(RELEASE_JSON).expect("fixture should parse");

        assert_eq!(release.tag, "v0.4.0");
        assert_eq!(release.notes.as_deref(), Some("First line\n\nSecond line"));
        assert_eq!(
            release.html_url,
            "https://github.com/brunocasarotti/cosmictify/releases/tag/v0.4.0"
        );
        assert_eq!(
            release.deb_url.as_deref(),
            Some(
                "https://github.com/brunocasarotti/cosmictify/releases/download/v0.4.0/cosmictify_0.4.0_amd64.deb"
            )
        );
    }

    #[test]
    fn rejects_missing_required_release_fields_and_missing_deb_action() {
        assert!(matches!(
            parse_release("{}"),
            Err(CheckError::InvalidRelease)
        ));
        assert!(parse_release(&RELEASE_JSON.replace("\"html_url\"", "\"missing_url\"")).is_err());

        let release_without_assets = parse_release(&RELEASE_JSON.replace(
            r#"[
            {
                "name": "cosmictify_0.4.0_amd64.deb",
                "browser_download_url": "https://github.com/brunocasarotti/cosmictify/releases/download/v0.4.0/cosmictify_0.4.0_amd64.deb"
            }
        ]"#,
            "[]",
        ))
        .expect("assets are optional for local installs");
        assert_eq!(
            action_for_install(InstallKind::Debian, &release_without_assets),
            InstallAction::OpenRelease
        );
    }

    #[test]
    fn detects_supported_and_safe_install_kinds() {
        let home = Path::new("/home/tester");
        assert_eq!(
            detect_install_kind(
                Path::new("/home/tester/.local/bin/cosmictify"),
                Some(home),
                false
            ),
            InstallKind::Local
        );
        assert_eq!(
            detect_install_kind(Path::new("/usr/bin/cosmictify"), Some(home), true),
            InstallKind::Debian
        );
        assert_eq!(
            detect_install_kind(
                Path::new("/work/cosmictify/target/debug/cosmictify"),
                Some(home),
                false
            ),
            InstallKind::Development
        );
        assert_eq!(
            detect_install_kind(
                Path::new("/work/cosmictify/target/custom-profile/cosmictify"),
                Some(home),
                false
            ),
            InstallKind::Development
        );
        assert_eq!(
            detect_install_kind(
                Path::new("/opt/cosmictify/bin/cosmictify"),
                Some(home),
                false
            ),
            InstallKind::Unsupported
        );
    }

    #[test]
    fn chooses_only_safe_actions_for_each_install_kind() {
        let release = parse_release(RELEASE_JSON).expect("fixture should parse");
        assert_eq!(
            action_for_install(InstallKind::Local, &release),
            InstallAction::InstallLocal
        );
        assert_eq!(
            action_for_install(InstallKind::Debian, &release),
            InstallAction::OpenPackageInstaller
        );
        assert_eq!(
            action_for_install(InstallKind::Development, &release),
            InstallAction::OpenRelease
        );
        assert_eq!(
            action_for_install(InstallKind::Unsupported, &release),
            InstallAction::OpenRelease
        );
    }

    #[test]
    fn release_notes_are_bounded_for_settings() {
        let notes = "x".repeat(2_000);
        let summary = summarize_notes(&notes);
        assert!(summary.chars().count() <= 801);
        assert!(summary.ends_with('…'));
    }
}
