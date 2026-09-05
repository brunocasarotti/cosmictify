// SPDX-License-Identifier: MIT

use cosmic::widget;

/// Use the theme's solid background as the renderer clear color.
///
/// Wayland applet surfaces retain alpha support for rounded corners, but every
/// drawable pixel starts opaque so the desktop cannot flash through between
/// popup page frames.
pub(crate) fn opaque_application_style() -> cosmic::iced::theme::Style {
    let theme = cosmic::theme::active();
    let colors = theme.cosmic().background(false);
    let mut background_color: cosmic::iced::Color = colors.base.into();
    background_color.a = 1.0;

    cosmic::iced::theme::Style {
        background_color,
        text_color: colors.on.into(),
        icon_color: colors.on.into(),
    }
}

/// Paint the complete popup root with the non-glass theme palette.
pub(crate) fn opaque_popup_style(theme: &cosmic::Theme) -> widget::container::Style {
    let cosmic = theme.cosmic();
    let colors = cosmic.background(false);
    let mut background_color: cosmic::iced::Color = colors.base.into();
    let mut border_color: cosmic::iced::Color = colors.divider.into();
    background_color.a = 1.0;
    border_color.a = 1.0;

    widget::container::Style {
        text_color: Some(colors.on.into()),
        background: Some(cosmic::iced::Background::Color(background_color)),
        border: cosmic::iced::Border {
            radius: cosmic.corner_radii.radius_m.into(),
            width: 1.0,
            color: border_color,
        },
        shadow: cosmic::iced::Shadow::default(),
        icon_color: Some(colors.on.into()),
        snap: true,
    }
}

#[cfg(test)]
mod tests {
    use super::{opaque_application_style, opaque_popup_style};

    #[test]
    fn application_surface_clear_color_is_fully_opaque() {
        assert_eq!(opaque_application_style().background_color.a, 1.0);
    }

    #[test]
    fn popup_root_is_fully_opaque_in_every_supported_theme_variant() {
        let themes = [
            cosmic::Theme::light(),
            cosmic::Theme::dark(),
            cosmic::Theme::light_hc(),
            cosmic::Theme::dark_hc(),
        ];

        for theme in themes {
            let style = opaque_popup_style(&theme);
            let Some(cosmic::iced::Background::Color(color)) = style.background else {
                panic!("popup root must have a solid color background");
            };

            assert_eq!(color.a, 1.0);
            assert_eq!(style.border.color.a, 1.0);
        }
    }
}
