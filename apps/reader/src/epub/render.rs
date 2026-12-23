use crate::epub::EpubDocument;
use crate::epub::settings::FONT_SIZE;
use crate::settings::ReaderSettings;
use crate::shell::input as shell_input;
use crate::shell::layout::DocumentFrame;
use crate::shell::reader::{Document, ReaderView};
use crate::{DecreaseColumnWidth, DecreaseFont, IncreaseColumnWidth, IncreaseFont, NextSection, PreviousSection};
use book_model::layout_fraction_progress;
use fixed_page::PageScroll;
use gpui::div;
use gpui::prelude::*;
use gpui::{App, ClipboardItem, Context, Div, IntoElement, KeyDownEvent, MouseDownEvent, PinchEvent, Pixels, Point, Stateful, TouchEvent, TouchPhase, Window, px};
use html_view_gpui::HtmlPageSnapshot;
use skrift_column_paginator::RendererCommand;
use ui_components as components;
use ui_components::PageTurn;
use ui_components::scroll::page_wheel_ready;
use ui_text::text;
use web_time::Instant;

pub(crate) mod annotation_projection;
mod document;
mod overlays;
pub(super) mod touch_selection;

impl ReaderView {
    pub(crate) fn epub_render_document(reader: &mut ReaderView, sidebar_visible: bool, theme: components::BrowserTheme, window: &mut Window, cx: &mut Context<ReaderView>) -> DocumentFrame {
        components::ensure_text_fonts(&reader.title, cx);
        let Document::Epub(document) = &mut reader.document else { unreachable!("EPUB rendering requires an EPUB document") };
        if !document.image_viewer_open() {
            document.image_backdrop = None;
        }
        document.apply_appearance(cx);
        let renderer = document.renderer.clone();
        let entity = cx.entity();
        let mobile = components::uses_mobile_reader_controls(window);
        let preferences = ReaderSettings::preferences(cx);
        let ruler_style = preferences.reading_ruler;
        let ruler_lines = preferences.reading_ruler_lines;
        let (_, horizontal_margin, available_width) = EpubDocument::horizontal_layout(window, cx, sidebar_visible);
        let vertical_margin = preferences.synchronized.vertical_margin_px().min(((f32::from(window.viewport_size().height) - 100.0) / 2.0).max(0.0));
        let (max_columns, fitted_column_width) = EpubDocument::column_layout(f64::from(available_width), cx);
        let column_gap = f64::from(preferences.synchronized.min_column_gap_px()) / preferences.synchronized.zoom().max(0.1);
        renderer.update(cx, |view, cx| {
            view.set_reading_ruler_accent(theme.accent, cx);
            view.set_reading_ruler(ruler_style, ruler_lines, cx);
        });
        let plan = (renderer.entity_id(), f64::from(available_width), fitted_column_width, max_columns, column_gap);
        if !document.image_viewer_open() && document.last_column_viewport_plan != Some(plan) {
            renderer.update(cx, |renderer, cx| {
                renderer.queue_appearance(RendererCommand::SetColumnViewportPlan { available_width: plan.1, column_width: plan.2, column_count: plan.3, column_gap: plan.4 }, cx);
            });
            document.last_column_viewport_plan = Some(plan);
        }
        let page_size = document.page_bounds.map_or(window.viewport_size(), |bounds| bounds.size);
        let page_ready = document.renderer.read(cx).reading_document().is_some();
        let turn_frame = document.page_turn.as_mut().and_then(|turn| turn.frame(page_size, page_ready, window, cx));
        if turn_frame.is_none() {
            document.page_turn = None;
        }
        let drag_offset = turn_frame.as_ref().map_or_else(|| document.swipe_preview.offset(window, cx), |frame| frame.incoming);
        let content = if let Some(backdrop) = &document.image_backdrop {
            components::reader_content().px(px(horizontal_margin)).py(px(vertical_margin)).overflow_hidden().child(backdrop.clone()).into_any_element()
        } else {
            document.render_document(entity.clone(), horizontal_margin, vertical_margin, mobile, cx)
        };
        let surface = swipe_document(content, drag_offset).bg(theme.page_bg).when(turn_frame.as_ref().is_some_and(|frame| !frame.ready), |document| document.invisible());

        let mut document_body = components::reader_document_body().id("epub-reader-document-surface");
        if let Some(frame) = &turn_frame
            && let Some(turn) = &document.page_turn
        {
            let outgoing = components::reader_content().px(gpui::px(horizontal_margin)).py(gpui::px(vertical_margin)).child(turn.outgoing.clone());
            document_body = document_body.child(div().absolute().inset_0().flex().flex_col().bg(theme.page_bg).transform(gpui::ElementTransform::default().translate(frame.outgoing)).child(outgoing));
        }
        let measured = entity.clone();
        document_body = document_body
            .child(surface)
            .child(
                gpui::canvas(
                    move |bounds, _, cx| {
                        measured.update(cx, |reader, cx| {
                            let Document::Epub(document) = &mut reader.document else { return };
                            if document.page_bounds != Some(bounds) {
                                document.page_bounds = Some(bounds);
                                cx.notify();
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .on_scroll_wheel(cx.listener(|reader, event, window, cx| {
                reader.document.epub_mut().cancel_pending_image();
                let ruler_enabled = reader.reading_ruler_enabled(cx);
                if let Some((forward, vertical)) = reader.document.epub_mut().scroll(event, ruler_enabled, window, cx) {
                    reader.advance_from_gesture(forward, vertical, window, cx);
                }
            }));
        let percent = layout_fraction_progress(document.progress_fraction()).round() as u8;
        let chapter = reader.toc.active_title().unwrap_or(if document.document_title == reader.title { "" } else { &document.document_title }).to_owned();
        DocumentFrame { document: document_body, chapter, progress_fraction: f32::from(percent) / 100.0, page_label: None }
    }

    pub(crate) fn epub_decorate_page(page: Stateful<Div>, cx: &mut Context<ReaderView>) -> Stateful<Div> {
        page.capture_key_down(cx.listener(|reader, event: &KeyDownEvent, window, cx| {
            let Document::Epub(document) = &mut reader.document else { return };
            document.cancel_pending_image();
            if event.keystroke.key == "escape" && document.close_image() {
                reader.focus_document(window, cx);
                cx.notify();
                window.prevent_default();
                cx.stop_propagation();
                return;
            }
            let Some(image) = &document.image_preview else { return };
            let modifiers = event.keystroke.modifiers;
            if event.keystroke.key == "c" && (modifiers.control || modifiers.platform) && !modifiers.alt && !modifiers.shift {
                cx.write_to_clipboard(ClipboardItem::new_image(image));
                window.prevent_default();
                cx.stop_propagation();
                return;
            }
            #[cfg(feature = "image-zoom")]
            if (modifiers.control || modifiers.platform) && !modifiers.alt && matches!(event.keystroke.key.as_str(), "+" | "=" | "-" | "0") {
                document.image_canvas.update(cx, |canvas, cx| {
                    match event.keystroke.key.as_str() {
                        "+" | "=" => canvas.zoom_by(components::IMAGE_ZOOM_STEP),
                        "-" => canvas.zoom_by(1.0 / components::IMAGE_ZOOM_STEP),
                        "0" => canvas.camera = Default::default(),
                        _ => unreachable!(),
                    }
                    cx.notify();
                });
                window.prevent_default();
                cx.stop_propagation();
            }
        }))
        // Only presses cancel a pending image, never the release of the click
        // that opened it.
        .capture_any_mouse_down(cx.listener(|reader, _: &MouseDownEvent, _, _| {
            if let Document::Epub(document) = &mut reader.document {
                document.cancel_pending_image();
            }
        }))
        .capture_any_touch(cx.listener(|reader, event: &TouchEvent, window, cx| {
            if event.phase == TouchPhase::Started
                && let Document::Epub(document) = &mut reader.document
            {
                document.cancel_pending_image();
            }
            if reader.dictionary.is_none() && reader.context_sheet.is_none() && reader.document.epub_mut().handle_selection_touch(event, window, cx) {
                reader.dismiss_selection(cx);
            }
        }))
        .on_action(cx.listener(|reader, _: &PreviousSection, window, cx| reader.turn_section(false, window, cx)))
        .on_action(cx.listener(|reader, _: &NextSection, window, cx| reader.turn_section(true, window, cx)))
        // Pinching scales the font once the fingers lift, so the book reflows
        // a single time; on e-ink, intermediate layouts would only lag.
        .on_pinch(cx.listener(|reader, event: &PinchEvent, _, cx| {
            let Document::Epub(document) = &mut reader.document else { return };
            if document.image_viewer_open() {
                return;
            }
            match event.phase {
                TouchPhase::Started => document.pinch_scale = Some(1.0),
                TouchPhase::Moved => *document.pinch_scale.get_or_insert(1.0) *= 1.0 + event.delta,
                TouchPhase::Ended => {
                    if let Some(scale) = document.pinch_scale.take() {
                        let size = ReaderSettings::preferences(cx).synchronized.font_size_px();
                        FONT_SIZE.set((size * scale).round(), cx);
                    }
                }
                TouchPhase::Cancelled => document.pinch_scale = None,
            }
        }))
        .on_action(cx.listener(|_, _: &IncreaseFont, _, cx| {
            FONT_SIZE.adjust(1.0, cx);
        }))
        .on_action(cx.listener(|_, _: &DecreaseFont, _, cx| {
            FONT_SIZE.adjust(-1.0, cx);
        }))
        .on_action(cx.listener(|reader, _: &IncreaseColumnWidth, _, cx| reader.adjust_column_width(40.0, cx)))
        .on_action(cx.listener(|reader, _: &DecreaseColumnWidth, _, cx| reader.adjust_column_width(-40.0, cx)))
    }
}

fn swipe_document(document: impl IntoElement, offset: Point<Pixels>) -> Div {
    // The document uses flex_1; a block wrapper leaves its percentage-height
    // HTML viewport without a definite height and clips all text away.
    div().size_full().flex().flex_col().transform(gpui::ElementTransform::default().translate(offset)).child(document)
}

impl EpubDocument {
    /// Vertical scrolling advances the ruler when enabled. Horizontal gestures
    /// and scrolling with the ruler disabled turn whole pages.
    ///
    /// Android touch swipes commit on their end event. Physical wheel events
    /// turn immediately when the shared paging throttle permits; touchpads advance
    /// after sufficient movement.
    /// Scrolling down goes forward, the same direction as vertical touch swipes.
    fn scroll(&mut self, event: &gpui::ScrollWheelEvent, ruler_enabled: bool, window: &mut Window, cx: &mut Context<ReaderView>) -> Option<(bool, bool)> {
        if self.touch_selection.active {
            cx.stop_propagation();
            return None;
        }
        cx.stop_propagation();
        match self.gestures.scroll(event, window, false) {
            PageScroll::Turn(motion) => {
                self.gestures.cancel_gesture();
                if motion.is_none() {
                    self.swipe_preview.settle();
                }
                cx.notify();
                motion
            }
            PageScroll::Touch(travel) => {
                if event.touch_phase == TouchPhase::Started {
                    self.page_turn = None;
                }
                let from_edge = components::in_bottom_gesture_edge(event.position, window);
                let (travel, motion) = self.gestures.touch_scroll(travel, event.touch_phase, from_edge, false);
                match event.touch_phase {
                    TouchPhase::Started | TouchPhase::Moved => {
                        if let Some(travel) = travel {
                            let preview = if ruler_enabled && travel.y.abs() >= travel.x.abs() { gpui::point(0.0, 0.0) } else { travel };
                            if self.swipe_preview.drag_in_viewport(preview, self.page_bounds.map_or(window.viewport_size(), |bounds| bounds.size)) {
                                cx.notify();
                            }
                        }
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        if motion.is_none() {
                            self.swipe_preview.settle();
                        }
                        cx.notify();
                    }
                }
                motion
            }
            PageScroll::Trackpad(_) => self.gestures.trackpad_turn(event, false),
            PageScroll::Wheel(travel) => {
                if travel.y == 0.0 {
                    return None;
                }
                if !ruler_enabled {
                    let now = Instant::now();
                    if !page_wheel_ready(self.last_wheel_turn, self.page_turn.is_some(), now) {
                        return None;
                    }
                    self.last_wheel_turn = Some(now);
                }
                Some((travel.y < 0.0, true))
            }
        }
    }
}

/// The key context the HTML document element establishes while it holds focus.
///
/// Navigation binds here rather than to `Reader` so that page keys — `space`
/// above all — never fire while the search input has focus.
const DOCUMENT_CONTEXT: &str = "ReaderDocument";

pub(crate) fn bind_keys(cx: &mut App) {
    shell_input::bind_document_keys(cx, DOCUMENT_CONTEXT);
    use ui_components::{ShortcutPage::Reader, bind_shortcut};
    bind_shortcut(cx, Reader, "reader.previous_section", text!(reader::previous_section), &["secondary-left"], PreviousSection, DOCUMENT_CONTEXT);
    bind_shortcut(cx, Reader, "reader.next_section", text!(reader::next_section), &["secondary-right"], NextSection, DOCUMENT_CONTEXT);
    bind_shortcut(cx, Reader, "reader.font_decrease", text!(reader::decrease_book_font_size), &["secondary--"], DecreaseFont, DOCUMENT_CONTEXT);
    bind_shortcut(cx, Reader, "reader.font_increase", text!(reader::increase_book_font_size), &["secondary-+", "secondary-=", "secondary-shift-="], IncreaseFont, DOCUMENT_CONTEXT);
}

impl EpubDocument {
    fn apply_appearance(&mut self, cx: &mut App) {
        let renderer = &self.renderer;
        let selected = cx.try_global::<components::theme::SelectedPalette>().copied();
        let renderer_changed = self.last_column_viewport_plan.is_none_or(|plan| plan.0 != renderer.entity_id());
        let font_size = ReaderSettings::preferences(cx).synchronized.font_size_px();
        if renderer_changed || self.applied_font_size != Some(font_size) {
            // Preferences can change while the book is still preparing.
            self.applied_font_size = Some(font_size);
            renderer.update(cx, |view, cx| view.queue_appearance(RendererCommand::SetFontSize(font_size), cx));
        }
        let scale = ReaderSettings::preferences(cx).synchronized.zoom();
        if renderer_changed || self.applied_scale != Some(scale) {
            self.applied_scale = Some(scale);
            renderer.update(cx, |view, cx| view.queue_appearance(RendererCommand::SetScale(scale), cx));
        }
        let appearance = crate::settings::library_theme_adaptation(cx);
        let overrides = ReaderSettings::preferences(cx).style_overrides_for_book(self.cjk_sample, Some(appearance), crate::settings::library_link_foreground(cx));
        if renderer_changed || self.applied_palette != selected || self.applied_style_overrides.as_ref() != Some(&overrides) {
            self.applied_palette = selected;
            self.applied_style_overrides = Some(overrides.clone());
            let paint = crate::settings::library_paint_palette(cx);
            let interaction = crate::settings::library_interaction_palette(cx);
            renderer.update(cx, |renderer, cx| {
                renderer.queue_appearance(RendererCommand::SetReaderStyleOverrides(overrides), cx);
                renderer.queue_appearance(RendererCommand::SetReaderPaintPalette(paint), cx);
                renderer.set_interaction_palette(interaction, cx);
            });
        }
    }

    /// Every page navigation source shares one transition, including taps,
    /// keys, wheel events and completed Android swipes.
    pub(crate) fn turn_page(&mut self, forward: bool, window: &mut Window, cx: &mut App) {
        let renderer = self.renderer.clone();
        let outgoing = PageTurn::<HtmlPageSnapshot>::enabled(cx).then(|| renderer.update(cx, |view, _| view.page_snapshot())).flatten();
        let moved = renderer.update(cx, |renderer, cx| if forward { renderer.next_page(cx) } else { renderer.previous_page(cx) });
        if moved {
            let drag = self.swipe_preview.take_offset();
            self.page_turn = outgoing.and_then(|outgoing| PageTurn::new(outgoing, forward, drag, self.page_bounds.map_or(window.viewport_size(), |bounds| bounds.size), cx));
        } else {
            // The first/last page is a rejected turn, just like a short drag.
            self.swipe_preview.settle();
        }
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use gpui::{TestAppContext, point, px};
    use html_view_gpui::HtmlView;
    use skrift_column_paginator::{RendererInitialConfig, ResourceProvider};
    use std::{io, sync::Arc};

    struct PageTurnBook;

    impl ResourceProvider for PageTurnBook {
        fn read_bytes(&self, uri: &str) -> io::Result<Vec<u8>> {
            if uri != "book.html" {
                return Err(io::ErrorKind::NotFound.into());
            }
            let paragraphs = (0..24).map(|index| format!("<p>Paragraph {index} for page navigation.</p>")).collect::<String>();
            Ok(format!("<html><head><style>body {{ margin: 0 }} p {{ height: 180px; margin: 0 }}</style></head><body>{paragraphs}</body></html>").into_bytes())
        }
        fn exists(&self, uri: &str) -> bool {
            uri == "book.html"
        }
        fn resolve(&self, _: &str, href: &str) -> String {
            href.to_owned()
        }
        fn list_html_candidates(&self, _: &str) -> io::Result<Vec<String>> {
            Ok(vec!["book.html".into()])
        }
    }

    #[gpui::test]
    fn epub_turns_prepare_each_destination_and_preserve_the_outgoing_page(cx: &mut TestAppContext) {
        let (document, visual) = cx.add_window_view(|window, cx| {
            HtmlView::from_provider(Arc::new(PageTurnBook), vec!["book.html".into()], 0, None, RendererInitialConfig { max_column_count: Some(1), ..Default::default() }, window, cx).expect("fixture document must load")
        });
        visual.simulate_resize(gpui::size(px(600.0), px(800.0)));
        visual.run_until_parked();
        document.update(visual, |document, cx| {
            let first = document.current_cfi().expect("initial reading position");
            let outgoing = document.page_snapshot().expect("retained displayed page");
            let before = document.paint_stats();
            let _another_snapshot = document.page_snapshot().unwrap();
            assert_eq!(document.paint_stats(), before, "capturing the outgoing page must not run layout or build paint commands");
            assert!(!document.previous_page(cx), "the first page must reject a backward turn");
            assert!(document.next_page(cx));
            let second = document.current_cfi();
            assert_ne!(second.as_deref(), Some(first.as_str()));
            assert!(document.next_page(cx), "a second request before a frame still advances to the next page");
            assert_ne!(document.current_cfi(), second);
            assert!(document.previous_page(cx));
            assert_eq!(document.current_cfi(), second);
            assert!(document.previous_page(cx));
            assert_eq!(document.current_cfi().as_deref(), Some(first.as_str()));
            drop(outgoing);
        });
    }
}
