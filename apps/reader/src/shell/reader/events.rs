//! Renderer events coordinate the reader's shared navigation and annotation state.

use super::{Document, DocumentPosition, ReaderView};
use crate::epub::{DocumentNavigation, IMAGE_LOADING_DELAY};
use crate::pdf::state::store_zoom_mode;
use crate::settings::{ListTab, SidebarTab};
use fixed_page::PageEvent;
use gpui::{Context, EventEmitter, Window};
use library_backend::client::persistence::ReadingPositionUpdate;
use pdf_view_gpui::PdfViewEvent;
use skrift_column_paginator::RendererEvent;
use ui_components as components;

impl EventEmitter<DocumentNavigation> for ReaderView {}

impl ReaderView {
    pub(crate) fn handle_renderer_event(&mut self, event: &RendererEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            RendererEvent::ExternalLink(href) => {
                if self.document.epub().document_history.is_some() {
                    cx.emit(DocumentNavigation::Link(href.clone()));
                } else if let Some((article, fragment)) = super::articles::wikipedia::article_link(href) {
                    self.open_article(article, fragment, window, cx);
                } else if let Ok(url) = url::Url::parse(href)
                    && matches!(url.scheme(), "https" | "http" | "mailto" | "tel")
                {
                    cx.open_url(url.as_str());
                }
            }
            RendererEvent::VisiblePageChanged => {
                if self.annotations.session.recurring_annotations().next().is_some() {
                    self.project_annotations(false, cx);
                }
            }
            RendererEvent::NavigationJump { from } => {
                if self.document.epub().document_history.is_some() {
                    cx.emit(DocumentNavigation::BeginJump(from.clone()));
                } else {
                    self.history.begin_jump(DocumentPosition::Epub(from.clone()));
                }
            }
            #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
            RendererEvent::ReadingReady => self.tts_source_ready(cx),
            RendererEvent::ReadingPositionChanged(position) => {
                let cfi = self.document.epub().book.cfi.source_position_cfi(&position.source);
                let history_changed = cfi.as_ref().is_some_and(|cfi| self.settle_position(DocumentPosition::Epub(cfi.clone()), cx));
                if self.document.epub().reading_position.as_ref() == Some(position) {
                    if history_changed {
                        cx.notify();
                    }
                    return;
                }
                let document_changed = self.document.epub().reading_position.as_ref().is_none_or(|previous| previous.source.document != position.source.document);
                let update = cfi.map(|cfi| ReadingPositionUpdate::epub(self.document.epub().book.location_for_cfi(cfi), position.fraction, None));
                self.document.epub_mut().reading_position = Some(position.clone());
                if document_changed {
                    self.refresh_chapter_search(cx);
                }
                self.toc.update_position(&position.source);
                self.position_changed(update, cx);
            }
            RendererEvent::TitleChanged(title) => {
                let title = title.clone().unwrap_or_else(|| self.title.clone());
                if self.document.epub().document_title != title {
                    self.document.epub_mut().document_title = title;
                    cx.notify();
                }
            }
            RendererEvent::SearchActiveChanged(active) => {
                if self.search.is_active() != *active {
                    if *active {
                        self.open_search(cx);
                    } else {
                        self.clear_search(cx);
                    }
                }
            }
            // Controls persist requests before reflow. Delayed acknowledgements
            // must not revert them, and viewport-derived column widths belong
            // to each window rather than to the shared preferences.
            RendererEvent::FontSizeChanged(_) | RendererEvent::ColumnWidthChanged(_) | RendererEvent::ScaleChanged(_) => {}
            RendererEvent::SelectionFinished { cfi_range, .. } => {
                // A released handle can queue several ranges. Ignore snapshots
                // that were superseded or dismissed before they reach the shell.
                if self.document.epub().renderer.read(cx).selection_cfi().as_deref() != Some(cfi_range.as_str()) {
                    return;
                }
                if !components::uses_mobile_reader_controls(window) {
                    self.document.epub_mut().touch_selection.active = true;
                }
                cx.notify();
            }
            RendererEvent::AnnotationActivated { id } => {
                let preferred = self.preferred_annotation_overlay(id, None, cx).unwrap_or_else(|| id.clone());
                self.select_annotation(preferred, window, cx);
            }
            RendererEvent::FootnoteOpened(preview) => {
                let prepared = self.document.epub().renderer.update(cx, |view, _| view.prepare_note());
                self.document.epub_mut().footnote = prepared.map(|prepared| (preview.clone(), prepared));
                cx.notify();
            }
            RendererEvent::ImageLoading => {
                if self.document.epub_mut().begin_image_load() {
                    let timer = cx.background_executor().timer(IMAGE_LOADING_DELAY);
                    cx.spawn(async move |this, cx| {
                        timer.await;
                        let _ = this.update(cx, |reader, cx| {
                            if let Document::Epub(document) = &mut reader.document
                                && document.show_image_loading(cx)
                            {
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
            RendererEvent::ImageOpened { image, .. } => {
                self.document.epub_mut().open_image(image, window, cx);
                cx.notify();
            }
            RendererEvent::SearchResults(results) if self.accepts_local_search_results() => {
                self.search.generation = self.search.generation.wrapping_add(1);
                self.search.matches = results.clone();
                self.rebuild_search_results(cx);
            }
            RendererEvent::OperationFailed { operation, message } => {
                log::warn!("renderer failed to {operation}: {message}");
                if *operation == skrift_column_paginator::RendererOperation::OpenImage {
                    let document = self.document.epub_mut();
                    document.image_load = Default::default();
                    document.save_opened_image = false;
                    cx.notify();
                }
                if *operation == skrift_column_paginator::RendererOperation::UpdateDocument {
                    self.document.epub_mut().cancel_page_transition();
                    cx.notify();
                    #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
                    self.tts_document_failed(message.as_ref(), cx);
                }
            }
            _ => {}
        }
    }

    /// Article history belongs to its reader host; other readers settle locally.
    fn settle_position(&mut self, position: DocumentPosition, cx: &mut Context<Self>) -> bool {
        if let DocumentPosition::Epub(cfi) = &position
            && self.document.epub().document_history.is_some()
        {
            cx.emit(DocumentNavigation::Settled(cfi.clone()));
            false
        } else {
            self.history.settle(&position)
        }
    }

    pub(crate) fn position_changed(&mut self, update: Option<ReadingPositionUpdate>, cx: &mut Context<Self>) {
        #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
        self.tts_navigation_changed(cx);
        if let Some(mut update) = update {
            if matches!(self.document, Document::Epub(_)) {
                update.entry = self.toc.active_link();
            }
            self.save_reading_position(update);
        }
        cx.notify();
    }

    pub(crate) fn save_reading_position(&self, update: ReadingPositionUpdate) {
        if self.document.is_durable() {
            self.library.save("save reading position", self.library.update_reading_position(self.locator.book_id(), update));
        }
    }
}

impl ReaderView {
    pub(crate) fn handle_pdf_event(&mut self, event: &PdfViewEvent, cx: &mut Context<Self>) {
        match event {
            PdfViewEvent::ZoomChanged { mode } => {
                store_zoom_mode(*mode, cx);
                cx.notify();
            }
            PdfViewEvent::TextLayersChanged => self.project_annotations(false, cx),
            // Show the selection actions beside the passage, as EPUB does.
            PdfViewEvent::SelectionFinished => {
                self.context_sheet = Some(self.selection_context_actions(false, cx));
                cx.notify();
            }
            PdfViewEvent::EmbeddedAnnotations(annotations) => {
                let book_id = self.locator.book_id();
                self.annotations.session.set_embedded(annotations.iter().filter_map(|value| value.to_annotation(book_id)).collect());
                self.project_annotations(false, cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn handle_page_event(&mut self, event: &PageEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            PageEvent::NavigationJump { from } => self.history.begin_jump(DocumentPosition::Page(*from)),
            PageEvent::PositionChanged { page, total, last_visible_page } => {
                if *total == 0 {
                    return;
                }
                self.settle_position(DocumentPosition::Page(*page), cx);
                self.toc.active = self.toc.ordinal_at(*page);
                let update = ReadingPositionUpdate::page(*page, *total, *last_visible_page);
                self.position_changed(Some(update), cx);
            }
            PageEvent::Motion => self.controls.hide_chrome_for_motion(window, cx),
            PageEvent::SelectionAdjustmentStarted => self.dismiss_context_actions(cx),
            PageEvent::PageTapped { position } => {
                self.dismiss_context_actions(cx);
                self.handle_document_tap(*position, None, window, cx);
            }
            PageEvent::WordSelected => {
                self.open_selection_context_sheet(cx);
            }
            PageEvent::PassageBoundsChanged { .. } => {
                if self.context_sheet.is_some() {
                    cx.notify();
                }
            }
            PageEvent::AnnotationActivated { id } => {
                let preferred = self.preferred_annotation_overlay(id, None, cx).unwrap_or_else(|| id.clone());
                self.select_annotation(preferred, window, cx);
                if self.annotations.selected.as_deref().and_then(|id| self.annotations.session.annotation(id)).is_some_and(|annotation| annotation.book_id == self.locator.book_id()) {
                    self.controls.select_sidebar_tab(SidebarTab::List(ListTab::Notes), cx);
                }
            }
        }
    }
}
