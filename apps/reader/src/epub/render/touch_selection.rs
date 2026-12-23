//! HTML renderer adaptation for long presses, selection drags, and touch handles.

use crate::epub::EpubDocument;
use crate::shell::context_sheet::selection_toolbar_bounds;
use crate::shell::reader::ReaderView;
use gpui::prelude::*;
use gpui::{App, Bounds, Context, Div, LongPressEvent, Pixels, Point, Size, TouchEvent, TouchId, TouchPhase, Window, div};
use ui_components as components;

#[derive(Default)]
pub(crate) struct TouchSelectionState {
    pub(crate) active: bool,
    drag: Option<SelectionDrag>,
    pub(crate) toolbar_bounds: Option<Bounds<Pixels>>,
}

struct SelectionDrag {
    id: TouchId,
    offset: Point<Pixels>,
}

impl EpubDocument {
    pub(crate) fn begin_touch_selection(&mut self, event: &LongPressEvent, cx: &mut App) -> bool {
        if !self.renderer.update(cx, |view, cx| view.select_word_at(event.position, cx)) {
            return false;
        }
        self.touch_selection.active = true;
        self.touch_selection.drag = Some(SelectionDrag { id: event.id, offset: Point::default() });
        self.gestures.cancel_gesture();
        true
    }

    /// Report an outside tap so the reader can dismiss its selection UI.
    pub(crate) fn handle_selection_touch(&mut self, event: &TouchEvent, window: &mut Window, cx: &mut Context<ReaderView>) -> bool {
        if !self.touch_selection.active || (self.touch_selection.toolbar_bounds.is_some_and(|bounds| bounds.contains(&event.position)) && self.touch_selection.drag.is_none()) {
            return false;
        }
        let renderer = self.renderer.clone();
        if let Some(drag) = &self.touch_selection.drag {
            if event.id != drag.id {
                return false;
            }
            let position = event.position - drag.offset;
            match event.phase {
                TouchPhase::Moved => renderer.update(cx, |view, cx| view.update_touch_selection(position, cx)),
                TouchPhase::Ended | TouchPhase::Cancelled => {
                    renderer.update(cx, |view, cx| {
                        if matches!(event.phase, TouchPhase::Ended) {
                            view.update_touch_selection(position, cx);
                        }
                        view.end_touch_selection(cx);
                    });
                    self.touch_selection.drag = None;
                    cx.notify();
                }
                TouchPhase::Started => {}
            }
            window.prevent_default();
            cx.stop_propagation();
            return false;
        }
        if event.phase != TouchPhase::Started {
            return false;
        }
        let (start, end) = renderer.read(cx).selection_endpoints();
        if let Some((start, offset)) = components::reader_selection_handle_at(event.position, [start, end], window) {
            if renderer.update(cx, |view, cx| view.begin_selection_handle(start, cx)) {
                // Touches land on the knob below the text. Preserve the grab
                // offset, and hit-test slightly above the line's lower edge.
                self.touch_selection.drag = Some(SelectionDrag { id: event.id, offset });
                cx.notify();
            }
        } else if !renderer.read(cx).selection_contains(event.position) {
            return true;
        }
        window.prevent_default();
        cx.stop_propagation();
        false
    }

    pub(crate) fn render_selection_handles(&mut self, visible: bool, toolbar_size: Size<Pixels>, window: &Window, cx: &mut App) -> Option<Div> {
        self.touch_selection.toolbar_bounds = None;
        if !visible || !self.touch_selection.active {
            return None;
        }
        let renderer = &self.renderer;
        let view = renderer.read(cx);
        let (start, end) = view.selection_endpoints();
        let theme = components::browser_theme(cx);
        let mut overlay = div().absolute().inset_0();
        for (name, endpoint) in [("start", start), ("end", end)] {
            if !components::uses_mobile_reader_controls(window) {
                break;
            }
            let Some(endpoint) = endpoint else { continue };
            overlay = overlay.child(components::reader_selection_handle(format!("epub-selection-{name}-handle"), endpoint, window, theme));
        }
        if self.touch_selection.drag.is_none()
            && let Some(selection) = view.selection_bounds()
        {
            self.touch_selection.toolbar_bounds = Some(selection_toolbar_bounds(selection, toolbar_size, window));
        }
        Some(overlay)
    }
}
