// SPDX-License-Identifier: MIT

use cosmic::widget;

/// Solid fill for popup *content*. The Wayland surface itself must stay
/// transparent so rounded `popup_container` corners can composite; painting
/// an opaque rectangular clear color shows as black ears outside the border
/// and recolors the panel chip.
pub(crate) fn opaque_popup_style(theme: &cosmic::Theme) -> widget::container::Style {
    let cosmic = theme.cosmic();
    let colors = cosmic.background(false);
    let mut background_color: cosmic::iced::Color = colors.base.into();
    background_color.a = 1.0;

    widget::container::Style {
        text_color: Some(colors.on.into()),
        background: Some(cosmic::iced::Background::Color(background_color)),
        border: cosmic::iced::Border {
            radius: cosmic.corner_radii.radius_m.into(),
            width: 0.0,
            color: cosmic::iced::Color::TRANSPARENT,
        },
        shadow: cosmic::iced::Shadow::default(),
        icon_color: Some(colors.on.into()),
        snap: true,
    }
}

#[cfg(test)]
mod tests {
    use super::opaque_popup_style;

    #[test]
    fn popup_content_is_fully_opaque_without_a_second_border() {
        let themes = [
            cosmic::Theme::light(),
            cosmic::Theme::dark(),
            cosmic::Theme::light_hc(),
            cosmic::Theme::dark_hc(),
        ];

        for theme in themes {
            let style = opaque_popup_style(&theme);
            let Some(cosmic::iced::Background::Color(color)) = style.background else {
                panic!("popup content must have a solid color background");
            };

            assert_eq!(color.a, 1.0);
            assert_eq!(style.border.width, 0.0);
        }
    }
}
