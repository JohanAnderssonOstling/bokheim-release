//! Appearance functions for the native GPUI button.

use gpui::prelude::*;
use gpui::{App, Div, ElementId, FontWeight, Refineable, Stateful, Window, px, rems, transparent_black};
pub use gpui_component::button::Button;
use gpui_component::button::{ButtonVariant, ButtonVariants};
use gpui_component::{Disableable, Selectable, StyledExt};

use crate::tokens::selected_surface;
use crate::{RADIUS_SM, SPACE_MD, TEXT_SM, BrowserTheme, browser_theme, settings_control_size_rem, topbar_action_height_rem};

pub fn normal_button(id: impl Into<ElementId>) -> Button {
    Button::new(id).cursor_pointer().appearance(|button, window, cx| button_appearance(button, true, selected_surface, window, cx))
}

pub fn primary_button(id: impl Into<ElementId>) -> Button {
    normal_button(id).primary()
}

/// An interaction host whose content supplies its own surface.
pub fn content_button(id: impl Into<ElementId>) -> Button {
    normal_button(id).appearance(|button, window, cx| button_appearance(button, false, selected_surface, window, cx))
}

/// Toolbar and navigation controls share a transparent, borderless surface.
/// Selection is applied by the renderer after these resting styles.
pub fn toolbar_button(id: impl Into<ElementId>) -> Button {
    normal_button(id).border_0().bg(transparent_black())
}

/// Settings segments retain the shared choice palette and Kobo underline.
pub fn choice_button(id: impl Into<ElementId>, selected: bool) -> Button {
    toolbar_button(id).selected(selected).appearance(|button, window, cx| {
        button_appearance(button, true, |surface, theme| crate::settings_choice_surface(surface, true, theme), window, cx)
    })
}

type SelectionPaint = fn(Stateful<Div>, BrowserTheme) -> Stateful<Div>;

fn button_appearance(mut button: Button, fill: bool, selection: SelectionPaint, window: &mut Window, cx: &mut App) -> Stateful<Div> {
    let theme = browser_theme(cx);
    let unavailable = button.is_unavailable();
    let style = button.style().clone();
    let selected = button.is_selected();
    let icon_only = button.is_icon_only();
    let variant = button.button_variant();
    let hover_style = button.take_appearance_hover();
    let focused = !unavailable && button.focus_handle(window, cx).is_focused(window);
    let primary = variant == ButtonVariant::Primary;
    let filled = fill && primary && !cfg!(feature = "kobo");
    let background = match (fill, filled) {
        (false, _) => transparent_black(),
        (_, true) => theme.accent,
        _ if icon_only => transparent_black(),
        _ => theme.page_bg,
    };
    let foreground = if filled { theme.accent_text } else { theme.text };
    let hover = if !fill {
        transparent_black()
    } else if selected || filled {
        theme.accent_hover
    } else {
        theme.hover
    };
    let height = window.rem_size() * if icon_only { topbar_action_height_rem() } else { settings_control_size_rem() };
    button
        .disabled(unavailable)
        .render_unstyled(window, cx)
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(rems(0.5))
        .when(style.size.height.is_none(), |button| button.min_h(height))
        .px(px(SPACE_MD))
        .text_size(rems(TEXT_SM))
        .font_weight(FontWeight::NORMAL)
        .rounded(px(RADIUS_SM))
        .line_height_auto()
        .bg(background)
        .when(fill, |button| button.text_color(foreground))
        .when(icon_only, |button| button.w(height).p_0())
        .when(fill && ((!icon_only && variant == ButtonVariant::Default) || (primary && cfg!(feature = "kobo"))), |button| button.border_1().border_color(if primary { theme.accent } else { theme.rule }))
        .refine_style(&style)
        .when(selected && fill, |button| selection(button, theme))
        .when(!unavailable && !cfg!(feature = "kobo"), |button| {
            button.hover(move |style| {
                let mut style = style.bg(hover);
                style.refine(&hover_style);
                style
            })
        })
        .when(unavailable, |button| {
            // Dim the resolved variant and caller styling together, preserving
            // transparency and the foreground chosen for the surrounding surface.
            button.cursor_default().opacity(style.opacity.unwrap_or(1.0) * 0.5)
        })
        .when(focused && window.last_input_was_keyboard(), |button| {
            button.child(crate::focus_ring((filled || (selected && fill)) && !cfg!(feature = "kobo"), theme))
        })
}
