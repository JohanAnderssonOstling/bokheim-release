//! Reader shortcuts and document interactions.

use crate::epub::DocumentNavigation;
use crate::pdf::render::ZOOM_STEP;
use crate::settings::{ReaderSettings, SidebarTab};
use crate::shell::chrome::page_tap_direction;
use crate::shell::context_sheet::ContextCommand;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, DispatchPhase, FocusHandle, Focusable, HitboxBehavior, KeyBinding, Keystroke, MouseButton, MouseDownEvent, MouseEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollWheelEvent, Window, canvas, px,
};
use library_backend::client::persistence::ReadingPositionUpdate;
use reader_types::ReadingRulerStyle;
use skrift_column_paginator::RendererCommand;
use ui_components as components;
use ui_text::text;

use super::{
    reader::{Document, DocumentPosition, ReaderView},
    screenshot::{self, Drag, Screenshot},
};
#[cfg(target_os = "android")]
use crate::RevealReaderChrome;
use crate::{CloseSearch, FocusReaderSearch, NavigateBack, NavigateForward, NextLine, NextPage, OpenReaderSettings, PreviousLine, PreviousPage, ToggleFullscreen, ToggleNotes, ToggleToc};

impl ReaderView {
    pub(crate) fn toggle_sidebar_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let visible = self.sidebar_visible(window);
        self.controls.set_sidebar_open(!visible, cx);
        self.controls.set_chrome_visible(!visible, cx);
        if visible {
            self.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }
}

/// Binds shortcuts for the reader shell.
pub(crate) fn bind_reader_keys(cx: &mut App) {
    use ui_components::{ShortcutPage::Reader, bind_shortcut};
    bind_shortcut(cx, Reader, "reader.back", text!(reader::back_in_reading_history), &["alt-left"], NavigateBack, "Reader");
    bind_shortcut(cx, Reader, "reader.forward", text!(reader::forward_in_reading_history), &["alt-right"], NavigateForward, "Reader");
    bind_shortcut(cx, Reader, "reader.settings", text!(reader::open_reader_settings), &["secondary-s"], OpenReaderSettings, "Reader");
    bind_shortcut(cx, Reader, "reader.contents", text!(reader::toggle_contents), &["ctrl-t"], ToggleToc, "Reader");
    bind_shortcut(cx, Reader, "reader.notes", text!(reader::toggle_notes), &["ctrl-n"], ToggleNotes, "Reader");
    bind_shortcut(cx, Reader, "reader.search", text!(reader::search_in_book), &["secondary-f"], FocusReaderSearch, "Reader");
    bind_shortcut(cx, Reader, "reader.close_search", text!(common::back), &["escape"], CloseSearch, "Reader");
    bind_shortcut(cx, Reader, "reader.library", text!(common::back), &["backspace"], CloseSearch, "Reader");
    #[cfg(not(target_os = "macos"))]
    bind_shortcut(cx, Reader, "reader.fullscreen", text!(reader::toggle_fullscreen), &["f11"], ToggleFullscreen, "Reader");
    #[cfg(target_os = "macos")]
    bind_shortcut(cx, Reader, "reader.fullscreen", text!(reader::toggle_fullscreen), &["ctrl-cmd-f"], ToggleFullscreen, "Reader");
    cx.bind_keys([
        #[cfg(not(target_os = "android"))]
        KeyBinding::new("back", CloseSearch, Some("Reader")),
        #[cfg(target_os = "android")]
        KeyBinding::new("f24", RevealReaderChrome, Some("Reader")),
    ]);
}

/// Binds navigation shared by reflowable and fixed-layout documents.
pub(crate) fn bind_document_keys(cx: &mut App, context: &'static str) {
    use ui_components::{ShortcutPage::Reader, bind_shortcut};
    bind_shortcut(cx, Reader, "reader.previous_line", text!(reader::previous_line), &["up"], PreviousLine, context);
    bind_shortcut(cx, Reader, "reader.next_line", text!(reader::next_line), &["down"], NextLine, context);
    bind_shortcut(cx, Reader, "reader.previous_page", text!(reader::previous_page), &["left", "pageup"], PreviousPage, context);
    bind_shortcut(cx, Reader, "reader.next_page", text!(reader::next_page), &["right", "pagedown", "space"], NextPage, context);
}

pub(super) fn document_pointer_input(cx: &Context<ReaderView>) -> AnyElement {
    let owner = cx.weak_entity();
    canvas(
        |bounds, window, _| (bounds, window.insert_hitbox(bounds, HitboxBehavior::Normal)),
        move |_, (bounds, hitbox), window, _| {
            let Some(owner) = owner.upgrade() else { return };
            window.on_mouse_event(capture_mouse(window.listener_for(&owner, move |reader, event: &MouseDownEvent, window, cx| {
                if !hitbox.is_hovered(window) || event.button != MouseButton::Left || !(event.modifiers.control || event.modifiers.platform) {
                    return;
                }
                if window.supports_region_capture() {
                    reader.screenshot = Screenshot::Dragging(Drag { start: event.position, viewport: bounds });
                    cx.notify();
                } else if !reader.open_link_at_in_new_window(event.position, window, cx) {
                    return;
                }
                window.prevent_default();
                cx.stop_propagation();
            })));
            window.on_mouse_event(capture_mouse(window.listener_for(&owner, |reader, _: &MouseMoveEvent, _, cx| {
                if matches!(reader.screenshot, Screenshot::Dragging(_)) {
                    cx.notify();
                }
                if !matches!(reader.screenshot, Screenshot::Idle) {
                    cx.stop_propagation();
                }
            })));
            window.on_mouse_event(capture_mouse(window.listener_for(&owner, |reader, _: &ScrollWheelEvent, _, cx| {
                if !matches!(reader.screenshot, Screenshot::Idle) {
                    cx.stop_propagation();
                }
            })));
            window.on_mouse_event(capture_mouse(window.listener_for(&owner, |reader, event: &MouseUpEvent, window, cx| {
                if event.button == MouseButton::Left {
                    reader.finish_control_press(event.position, window, cx);
                }
            })));
        },
    )
    .absolute()
    .size_full()
    .into_any_element()
}

pub(super) fn capture_mouse<E: MouseEvent>(listener: impl Fn(&E, &mut Window, &mut App) + 'static) -> impl FnMut(&E, DispatchPhase, &mut Window, &mut App) {
    move |event, phase, window, cx| {
        if phase.capture() {
            listener(event, window, cx);
        }
    }
}

impl ReaderView {
    /// Coordinate reader state around a renderer navigation request.
    pub(crate) fn navigate_epub(&mut self, command: RendererCommand, cx: &mut Context<Self>) {
        let Document::Epub(document) = &self.document else { return };
        let renderer = document.renderer.clone();
        self.prepare_navigation(cx);
        renderer.update(cx, |renderer, cx| renderer.apply(command, cx));
        #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
        self.tts_navigation_changed(cx);
    }

    pub(crate) fn navigate_from_footnote(&mut self, cx: &mut Context<Self>) {
        let Some((preview, _)) = self.document.epub_mut().footnote.take() else { return };
        self.navigate_epub(RendererCommand::NavigateToHref(preview.href), cx);
        cx.notify();
    }

    pub(crate) fn advance_from_gesture(&mut self, forward: bool, vertical: bool, window: &mut Window, cx: &mut Context<Self>) {
        if vertical && self.reading_ruler_enabled(cx) {
            self.step_line(forward, window, cx);
        } else {
            self.turn_page(forward, window, cx);
        }
    }

    /// Jumps clear overlays and transitions; page turns retain their swipe preview.
    /// Annotation editors stay open when their own cards navigate to a passage.
    pub(crate) fn prepare_navigation(&mut self, cx: &mut Context<Self>) {
        self.dismiss_selection(cx);
        if let Document::Epub(document) = &mut self.document {
            document.clear_navigation_overlays();
        }
    }

    pub(crate) fn turn_page(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_selection(cx);
        self.controls.hide_chrome_for_motion(window, cx);
        match &mut self.document {
            Document::Epub(document) => document.turn_page(forward, window, cx),
            Document::Pdf(document) => document.update(cx, |pdf, cx| pdf.turn_page(forward, cx)),
            Document::Comic(document) => document.update(cx, |comic, cx| comic.turn_page(forward, cx)),
        }
        cx.notify();
    }

    /// Side zones turn pages; the middle toggles the controls, including over
    /// images. Long press → Open image opens any image.
    pub(crate) fn handle_document_tap(&mut self, position: Point<Pixels>, image_coverage: Option<f64>, window: &mut Window, cx: &mut Context<Self>) {
        let mobile = components::uses_mobile_reader_controls(window);
        let comic = matches!(self.document, Document::Comic(_));
        if mobile && self.controls.sidebar_open && self.controls.chrome_visible {
            return;
        }
        let open_image = |reader: &mut Self, cx: &mut Context<Self>| {
            if let Document::Epub(document) = &reader.document {
                document.renderer.update(cx, |view, cx| view.open_image_at(position, cx));
            }
        };
        // Layouts without tap zones keep their toolbar; any image tap opens it.
        if !mobile && !comic {
            if image_coverage.is_some() {
                open_image(self, cx);
            }
            return;
        }
        let (x, width) = match &self.document {
            Document::Comic(document) => {
                let viewport = document.read(cx).viewport.bounds;
                (position.x - viewport.origin.x, viewport.size.width)
            }
            _ => (position.x, window.viewport_size().width),
        };
        if let Some(towards_right) = page_tap_direction(x, width) {
            self.turn_page(towards_right != self.document.right_to_left(cx), window, cx);
        } else if mobile {
            let visible = !self.controls.chrome_visible;
            self.controls.set_sidebar_open(false, cx);
            self.controls.set_chrome_visible(visible, cx);
            self.focus_document(window, cx);
        }
    }

    /// Handle reader keys before nested inputs or sidebar navigation consume them.
    pub(crate) fn install_reader_keyboard(window: &mut Window, cx: &mut Context<Self>) {
        let target = cx.entity().downgrade();
        let window_handle = window.window_handle();
        window.use_keyed_state(("reader-keyboard", cx.entity_id()), cx, move |_, cx| {
            cx.intercept_keystrokes(move |event, window, cx| {
                if window.window_handle() != window_handle {
                    return;
                }
                let Some(target) = target.upgrade() else { return };
                let handled = target.update(cx, |reader, cx| {
                    if reader.article.is_some() {
                        return false;
                    }
                    if !matches!(reader.screenshot, Screenshot::Idle) {
                        if event.keystroke.key == "escape" {
                            reader.screenshot = Screenshot::Cancelled;
                            cx.notify();
                        }
                        window.prevent_default();
                        return true;
                    }
                    let key = &event.keystroke;
                    if reader.focus_handle(cx).is_focused(window) {
                        // Android sends captured volume buttons as Page Up/Down.
                        let modifiers = key.modifiers;
                        if cfg!(target_os = "android") && reader.reading_ruler_enabled(cx) && !modifiers.control && !modifiers.alt && !modifiers.platform && !modifiers.shift && matches!(key.key.as_str(), "pageup" | "pagedown") {
                            if !reader.page_sheet(key.key == "pagedown", window, cx) {
                                reader.step_line(key.key == "pagedown", window, cx);
                            }
                            return true;
                        }
                        if let Some(towards_right) = horizontal_page_key(key, cx)
                            && reader.document.right_to_left(cx)
                        {
                            if !reader.page_sheet(towards_right, window, cx) {
                                reader.turn_page(!towards_right, window, cx);
                            }
                            return true;
                        }
                    }
                    if !event.context_stack.iter().any(|context| context.contains("Reader")) || event.context_stack.iter().any(|context| context.contains("ShortcutSettings") || context.contains("TtsVoicePicker")) {
                        return false;
                    }
                    let shortcut = ["reader.back", "reader.forward", "reader.contents", "reader.search", "reader.settings", "reader.notes", "reader.fullscreen"]
                        .into_iter()
                        .find(|id| components::matches_shortcut(id, key, cx))
                        .or_else(|| {
                            (event.context_stack.iter().any(|context| context.contains("ReaderSidebar"))
                                && !event.context_stack.iter().any(|context| context.contains("ReaderFontPicker") || context.contains("ReaderDeviceControls"))
                                && components::matches_shortcut("reader.close_search", key, cx))
                            .then_some("reader.close_search")
                        });
                    let Some(action) = shortcut.and_then(|id| components::shortcut_action(id, cx)) else { return false };
                    window.dispatch_action(action, cx);
                    true
                });
                if handled {
                    cx.stop_propagation();
                }
            })
        });
    }

    pub(crate) fn reading_ruler_enabled(&self, cx: &App) -> bool {
        let preferences = ReaderSettings::preferences(cx);
        match self.document {
            Document::Epub(_) => preferences.reading_ruler != ReadingRulerStyle::Off,
            Document::Pdf(_) => preferences.pdf_reading_ruler != ReadingRulerStyle::Off,
            Document::Comic(_) => false,
        }
    }

    pub(crate) fn restore_document_position(&mut self, position: DocumentPosition, window: &mut Window, cx: &mut Context<Self>) {
        self.close_annotation_editor(cx);
        self.prepare_navigation(cx);
        match (&self.document, position) {
            (Document::Epub(document), DocumentPosition::Epub(cfi)) => {
                document.renderer.update(cx, |renderer, cx| renderer.apply(RendererCommand::SetCfiPosition(Some(cfi)), cx));
            }
            (Document::Pdf(document), DocumentPosition::Page(page)) => document.update(cx, |pdf, cx| pdf.restore_page(page, cx)),
            (Document::Comic(document), DocumentPosition::Page(page)) => document.update(cx, |comic, cx| comic.restore_page(page, cx)),
            _ => return,
        }
        self.focus_document(window, cx);
    }
}

impl Focusable for ReaderView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if let Some(article) = &self.article {
            return article.focus_handle(cx);
        }
        match &self.document {
            Document::Epub(document) => document.renderer.read(cx).focus_handle(),
            Document::Pdf(document) => document.read(cx).focus_handle(),
            Document::Comic(document) => document.read(cx).focus_handle(cx),
        }
    }
}

impl ReaderView {
    fn finish_control_press(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let screenshot = std::mem::take(&mut self.screenshot);
        if matches!(screenshot, Screenshot::Idle) {
            return;
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
        let Screenshot::Dragging(drag) = screenshot else { return };
        let rectangle = drag.rectangle(position);
        if rectangle.size.width >= px(2.0) && rectangle.size.height >= px(2.0) {
            screenshot::copy_region(rectangle, window, cx);
        } else if rectangle.size.width < px(2.0) && rectangle.size.height < px(2.0) {
            self.open_link_at_in_new_window(position, window, cx);
        }
    }

    fn open_link_at_in_new_window(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !crate::windows::native_windows_available() || !matches!(self.document, Document::Epub(_)) {
            return false;
        }
        let renderer = &self.document.epub().renderer;
        let Some(href) = renderer.read(cx).link_href_at(position) else { return false };
        self.open_link_in_new_window(href, window, cx);
        true
    }

    pub(crate) fn close_label(&self) -> &'static str {
        if !self.document.is_durable() { text!(common::back) } else { text!(common::library) }
    }

    pub(crate) fn available_tabs(&self) -> &'static [SidebarTab] {
        use crate::settings::{ListTab::*, SidebarTab::*};
        match self.document {
            Document::Comic(_) => &[List(Contents), Description, Settings],
            _ if !self.document.is_durable() => &[List(Contents), List(Search), Settings],
            Document::Pdf(_) if !self.toc.has_entries() => &[List(Notes), List(Bookmarks), List(Search), Description, Settings],
            _ => &[List(Contents), List(Notes), List(Bookmarks), List(Search), Description, Settings],
        }
    }

    pub(crate) fn source_url(&self) -> Option<&str> {
        match &self.document {
            Document::Epub(document) if !self.document.is_durable() => document.book.document_uris().first().map(String::as_str),
            _ => None,
        }
    }

    pub(crate) fn history_availability(&self) -> (bool, bool) {
        if let Document::Epub(document) = &self.document
            && let Some(availability) = document.document_history
        {
            return availability;
        }
        self.history.availability()
    }

    pub(crate) fn navigate_history(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let current = match &self.document {
            Document::Epub(document) => {
                if document.document_history.is_some() {
                    cx.emit(DocumentNavigation::History(forward));
                    return;
                }
                let Some(cfi) = document.renderer.read(cx).current_cfi() else { return };
                DocumentPosition::Epub(cfi)
            }
            Document::Pdf(document) => DocumentPosition::Page(document.read(cx).current_page()),
            Document::Comic(document) => DocumentPosition::Page(document.read(cx).current_page()),
        };
        if let Some(target) = self.history.navigate(current, forward) {
            self.restore_document_position(target, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn close_reader(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
        self.close_tts_dock(cx);
        if let Document::Comic(document) = &self.document {
            let document = document.read(cx);
            self.save_reading_position(ReadingPositionUpdate::page(document.current_page(), document.reader.pages.len(), document.visible_page_range().1));
        }
        (self.close_reader)(window, cx);
    }

    #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
    pub(crate) fn tts_available(&self) -> bool {
        !matches!(self.document, Document::Comic(_))
    }
}

impl ReaderView {
    pub(crate) fn step_line(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_navigation(cx);
        self.controls.hide_chrome_for_motion(window, cx);
        match &self.document {
            Document::Epub(document) => document.renderer.update(cx, |renderer, cx| {
                if !renderer.step_reading_ruler(forward, cx) {
                    if forward {
                        renderer.next_line(cx);
                    } else {
                        renderer.previous_line(cx);
                    }
                }
            }),
            Document::Comic(document) => document.update(cx, |comic, cx| {
                comic.scroll(0.0, if forward { -32.0 } else { 32.0 }, cx);
            }),
            Document::Pdf(document) => document.update(cx, |pdf, cx| {
                if !pdf.step_reading_ruler(forward, cx) {
                    pdf.step_item(forward, cx);
                }
            }),
        }
    }

    pub(crate) fn turn_section(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.document, Document::Epub(_)) {
            return;
        }
        self.prepare_navigation(cx);
        self.controls.hide_chrome_for_motion(window, cx);
        self.document.epub().renderer.update(cx, |renderer, cx| if forward { renderer.next_section(cx) } else { renderer.previous_section(cx) });
    }

    pub(crate) fn adjust_scale(&mut self, increase: bool, cx: &mut Context<Self>) {
        match &self.document {
            Document::Comic(document) => document.update(cx, |comic, cx| comic.adjust_zoom(if increase { 1.2 } else { 1.0 / 1.2 }, cx)),
            Document::Pdf(_) => self.adjust_zoom(if increase { ZOOM_STEP } else { -ZOOM_STEP }, cx),
            Document::Epub(_) => {}
        }
    }

    pub(crate) fn return_to_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dismiss_selection(cx) {
            return;
        }
        self.close_reader(window, cx);
    }
}

impl ReaderView {
    pub(crate) fn run_context_action(&mut self, command: ContextCommand, window: &mut Window, cx: &mut Context<Self>) {
        if let Document::Epub(document) = &mut self.document {
            document.reset_selection_interaction();
        }
        self.dismiss_context_actions(cx);
        match command {
            ContextCommand::OpenLinkInNewWindow(href) => self.open_link_in_new_window(href, window, cx),
            ContextCommand::CopySelectionPlainText => {
                self.document.epub().renderer.update(cx, |view, cx| view.copy_selection_as_plain_text(cx));
                self.dismiss_selection(cx);
            }
            ContextCommand::CopySelection => self.copy_selection(cx),
            ContextCommand::CopySelectionWithSource => self.copy_selection_with_source(cx),
            ContextCommand::AnnotateSelection => self.annotate_selection(window, cx),
            ContextCommand::LookupSelection | ContextCommand::TranslateSelection => self.open_selection_popup(matches!(command, ContextCommand::TranslateSelection), window, cx),
            ContextCommand::CopyTable { position, format } => {
                self.document.epub().renderer.update(cx, |view, cx| view.copy_table_at(position, format, cx));
            }
            ContextCommand::SaveImage(position) => {
                let document = self.document.epub_mut();
                document.save_opened_image = true;
                if !document.renderer.update(cx, |view, cx| view.open_image_at(position, cx)) {
                    document.save_opened_image = false;
                }
            }
            ContextCommand::OpenImage(position) => {
                self.document.epub().renderer.update(cx, |view, cx| view.open_image_at(position, cx));
            }
            ContextCommand::CopyImage(position) => {
                self.document.epub().renderer.update(cx, |view, cx| view.copy_image_at(position, cx));
            }
            ContextCommand::CopyEquationLatex(position) => {
                self.document.epub().renderer.update(cx, |view, cx| view.copy_equation_latex_at(position, cx));
            }
        }
    }

    pub(crate) fn dismiss_context_actions(&mut self, cx: &mut Context<Self>) {
        if self.context_sheet.take().is_some() {
            cx.notify();
        }
    }
}

/// Only physical arrows assigned to page navigation change with direction.
/// Page Up/Down, Space and custom next/previous commands keep document order.
fn horizontal_page_key(key: &Keystroke, cx: &App) -> Option<bool> {
    let modifiers = key.modifiers;
    if modifiers.control || modifiers.alt || modifiers.platform || modifiers.shift || !matches!(key.key.as_str(), "left" | "right") {
        return None;
    }
    (components::matches_shortcut("reader.previous_page", key, cx) || components::matches_shortcut("reader.next_page", key, cx)).then_some(key.key == "right")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn directional_keys_respect_shortcut_overrides_and_leave_semantic_commands_alone(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::shell::input::bind_document_keys(cx, "PdfReaderDocument");
            assert_eq!(horizontal_page_key(&Keystroke::parse("left").unwrap(), cx), Some(false));
            assert_eq!(horizontal_page_key(&Keystroke::parse("right").unwrap(), cx), Some(true));
            for key in ["pagedown", "pageup", "space", "ctrl-left", "shift-right"] {
                assert_eq!(horizontal_page_key(&Keystroke::parse(key).unwrap(), cx), None);
            }
            components::apply_keyboard_shortcuts(&app_preferences::KeyboardShortcuts::from([("reader.previous_page".into(), vec!["p".into()]), ("reader.next_page".into(), vec!["n".into()])]), cx);
            assert_eq!(horizontal_page_key(&Keystroke::parse("left").unwrap(), cx), None);
            assert_eq!(horizontal_page_key(&Keystroke::parse("right").unwrap(), cx), None);
        });
    }
}

impl Document {
    fn right_to_left(&self, cx: &App) -> bool {
        match self {
            Self::Epub(_) => false,
            Self::Pdf(document) => document.read(cx).right_to_left(),
            Self::Comic(document) => document.read(cx).right_to_left,
        }
    }
}
