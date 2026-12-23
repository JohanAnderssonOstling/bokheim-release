//! Annotation sizing, note inputs and passage presentation.
use crate as components;
use book_model::{Annotation, RecurringScope};
use components::{Button, SPACE_XS};
use gpui::prelude::*;
use gpui::{Context, Div, Window, div, rems};
use gpui_component::input::{Input, InputState};
use ui_text::text;

/// Width shared by reader popups and notebook annotation overlays.
pub const ANNOTATION_EDITOR_WIDTH_REM: f32 = 22.5;

/// The growing note field used in both reader and notebook editors.
pub fn annotation_note_input(window: &mut Window, cx: &mut Context<InputState>) -> InputState {
    InputState::new(window, cx).placeholder(text!(common::add_a_note)).auto_grow(components::READER_NOTE_MIN_ROWS, components::READER_NOTE_MAX_ROWS)
}

/// The complete highlighted passage when its context is outside the reader.
pub fn annotation_editor_passage(annotation: &Annotation, theme: components::BrowserTheme) -> Div {
    div()
        .relative()
        .w_full()
        .min_w_0()
        .flex_none()
        .pl(rems(1.0))
        .child(components::reader_annotation_color_bar(annotation.color).left_0().top_0().bottom_0())
        .child(components::reader_state_full_quote(format!("“{}”", annotation.exact_text), theme))
}

/// The alias field takes the row's remaining width beside its add action.
pub fn annotation_alias_input_row(input: Input, add: Button) -> Div {
    components::row(SPACE_XS).w_full().min_w_0().child(div().flex_1().min_w_0().child(input)).child(add)
}

/// Localized annotation scope names belong to presentation, not stored values.
pub fn recurring_scope_label(scope: RecurringScope) -> &'static str {
    match scope {
        RecurringScope::Chapter => text!(audiobook::chapter),
        RecurringScope::Book => text!(reader::book),
        RecurringScope::Library => text!(common::library),
    }
}
