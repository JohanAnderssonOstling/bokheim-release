//! One stepper shape for browsing and reading preferences.

use crate::{Button, ContentLayout};
use gpui::prelude::*;
use gpui::{Div, ElementId, SharedString, div, px, rems};
use gpui_component::Disableable;

use crate::{BrowserTheme, SPACE_SM, SPACE_XS, SPACE_XXS, TEXT_SM, settings_control_size_rem, toolbar_button};

/// A borderless nudge button inside the stepper's single outer outline.
pub fn settings_stepper_button(id: impl Into<ElementId>, label: impl Into<SharedString>, disabled: bool) -> Button {
    toolbar_button(id).label(label).disabled(disabled).w(rems(settings_control_size_rem())).h_full().min_h_0().min_w_auto().flex_shrink(1.0).px(px(SPACE_SM))
}

/// A full-width stepper with a single outline and square nudge buttons.
pub fn settings_stepper(decrement: Button, value: impl IntoElement, increment: Button, theme: BrowserTheme) -> Div {
    crate::settings_control_frame(theme)
        .flex_none()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .px(px(SPACE_XXS))
        .child(decrement)
        .child(div().flex_auto().min_w_auto().px(px(SPACE_XS)).h_full().centered().whitespace_nowrap().text_align(gpui::TextAlign::Center).text_size(rems(TEXT_SM)).text_color(theme.text_muted).child(value))
        .child(increment)
}

/// Move the custom-value stepper below its presets when both do not fit.
pub fn settings_custom_control(choices: impl IntoElement + Styled, stepper: impl IntoElement + Styled) -> Div {
    crate::settings_control_row().flex_wrap().gap(px(SPACE_XS)).child(choices.w_auto().flex_auto().min_w_0().max_w_full()).child(stepper.w_auto().flex_auto().max_w_full())
}
