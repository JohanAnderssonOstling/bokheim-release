//! Keyboard shortcuts follow the reader's appearance controls.

use gpui::{Context, Div, Window, div, prelude::*};
use ui_components::{self as components, KeyboardShortcutEditor, ShortcutPage};

pub(crate) fn section<C: 'static>(window: &mut Window, cx: &mut Context<C>) -> Option<Div> {
    if components::uses_mobile_reader_controls(window) || cfg!(feature = "kobo") {
        return None;
    }
    let editor = window.use_keyed_state(("reader-shortcuts", cx.entity_id()), cx, |_, cx| KeyboardShortcutEditor::new(ShortcutPage::Reader, cx));
    Some(div().w_full().min_w_0().child(editor))
}
