//! The reader entity owns the shell and its format-specific document.

use self::toc::TocState;
use super::annotations::controller::AnnotationController;
use super::annotations::session::AnnotationSession;
use super::chrome::ReaderControls;
use super::lookups::dictionary::DictionaryPopup;
use super::screenshot::Screenshot;
use super::sidebar::panel::{SidebarPanel, SidebarQueryChanged};
use crate::comic::ComicDocument;
use crate::epub::EpubDocument;
use crate::settings::{ListTab, ReaderSettings, SidebarTab};
use book_content::BookToc;
use book_model::{AnnotationAnchor, BookLocation, BookTocEntry};
use gpui::prelude::*;
use gpui::{Context, Div, Entity, Focusable, Stateful, Subscription, Task, Window};
use gpui_component::Theme;
use html_view_gpui::DocumentTap;
use library_model::BookLocator;
use pdf_reader_core::FitWidthAnchor;
use pdf_view_gpui::PdfView;
use skrift_column_paginator::RendererCommand;
use ui_components as components;
use ui_components::ScrollableElement as _;
use ui_html_components::BookDescription;
use ui_text::text;

#[cfg(feature = "kobo")]
use gpui::AnyView;

mod annotations;
pub(crate) mod articles;
mod events;
mod search;
mod selection;
pub(crate) mod toc;
#[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
mod tts;
#[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
pub(crate) use tts::ReadingSource;

pub(crate) enum Document {
    Epub(EpubDocument),
    Pdf(Entity<PdfView>),
    Comic(Entity<ComicDocument>),
}

impl Document {
    pub(crate) fn is_durable(&self) -> bool {
        !matches!(self, Self::Epub(document) if document.book.is_transient())
    }

    // Format handlers run after document dispatch; the document kind stays fixed
    // for the lifetime of this reader, including EPUB article replacement.
    pub(crate) fn epub(&self) -> &EpubDocument {
        let Self::Epub(document) = self else { unreachable!("EPUB operation requires an EPUB document") };
        document
    }
    pub(crate) fn epub_mut(&mut self) -> &mut EpubDocument {
        let Self::Epub(document) = self else { unreachable!("EPUB operation requires an EPUB document") };
        document
    }
    pub(crate) fn pdf(&self) -> &Entity<PdfView> {
        let Self::Pdf(document) = self else { unreachable!("PDF operation requires a PDF document") };
        document
    }
}

#[derive(Clone, PartialEq)]
pub(crate) enum DocumentPosition {
    Epub(String),
    Page(usize),
}

pub struct ReaderView {
    pub(crate) annotations: AnnotationController,
    pub(crate) history: super::history::NavigationHistory<DocumentPosition>,
    pub(crate) dictionary: Option<Entity<DictionaryPopup>>,
    pub(super) article: Option<Entity<articles::ArticleReader>>,
    #[cfg(feature = "kobo")]
    pub(crate) device_controls: Option<AnyView>,
    pub(crate) locator: BookLocator,
    pub(crate) library: library_backend::LibraryClient,
    pub(crate) title: String,
    pub(crate) controls: ReaderControls,
    pub(crate) toc: TocState,
    pub(crate) contents: Entity<SidebarPanel>,
    toc_load: Option<Task<()>>,
    description: Option<Result<Option<BookDescription>, String>>,
    pub(crate) notes_panel: Entity<SidebarPanel>,
    pub(crate) bookmark_panel: Entity<SidebarPanel>,
    pub(crate) search: search::SearchState,
    pub(crate) search_panel: Entity<SidebarPanel>,
    #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
    pub(crate) tts: audiobook_player::Playback<super::tts::Narration>,
    pub(crate) close_reader: crate::CloseReader,
    _subscriptions: Vec<Subscription>,
    pub(crate) document: Document,
    pub(crate) context_sheet: Option<super::context_sheet::ContextActions>,
    pub(super) screenshot: super::screenshot::Screenshot,
}

impl Render for ReaderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(article) = &self.article {
            return article.clone().into_any_element();
        }
        Self::install_reader_keyboard(window, cx);
        window.set_rem_size(Theme::global(cx).font_size);
        let theme = components::browser_theme(cx);
        let active_tab = self.sidebar_visible(window).then(|| self.sidebar_tab());
        let sidebar_visible = active_tab.is_some();
        // Reopening a saved Search tab initializes the engine before drawing.
        if active_tab == Some(SidebarTab::List(ListTab::Search)) {
            self.open_search(cx);
        }
        let mut document = match self.document {
            Document::Epub(_) => Self::epub_render_document(self, sidebar_visible, theme, window, cx),
            Document::Pdf(_) => self.render_pdf_document(sidebar_visible, theme, window, cx),
            Document::Comic(_) => self.comic_render_document(sidebar_visible, window, cx),
        };
        document.document = self.document_overlays(document.document, window, cx);
        #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
        let dock = self.controls.narration_dock_open.then(|| super::tts::dock::render(&self.tts, components::uses_mobile_reader_controls(window), theme, cx));
        #[cfg(not(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32"))))]
        let dock = None;
        let sidebar = active_tab.map(|active| {
            let body = match active {
                SidebarTab::List(tab) => self.sidebar_panel(tab).clone().into_any_element(),
                SidebarTab::Description => {
                    let content = match &self.description {
                        Some(Ok(Some(description))) => description.render(theme, cx).into_any_element(),
                        Some(Ok(None)) => components::muted_line(text!(browse::no_description_available), theme).into_any_element(),
                        Some(Err(error)) => components::full_width_column(components::SPACE_SM)
                            .child(components::muted_line(error.clone(), theme))
                            .child(components::action_button("retry-reader-description", text!(common::retry)).on_click(cx.listener(|reader, _, _, cx| reader.load_description(cx))))
                            .into_any_element(),
                        None => components::browser_loading_message(text!(common::loading_book), theme).into_any_element(),
                    };
                    components::full_width_column(0.0).min_h_0().p(gpui::px(components::SPACE_MD)).child(content).overflow_y_scrollbar().into_any_element()
                }
                SidebarTab::Settings => match &self.document {
                    Document::Epub(_) => self.render_settings_panel(window, cx),
                    Document::Pdf(_) => self.render_settings(window, cx),
                    Document::Comic(comic) => comic.update(cx, |document, cx| document.render_settings(window, cx)),
                },
            };
            self.render_sidebar(body, theme, window, cx)
        });
        let page = self.render_page(document, dock, sidebar, theme, window, cx).id(match self.document {
            Document::Epub(_) => "epub-reader-page",
            Document::Pdf(_) => "pdf-reader-page",
            Document::Comic(_) => "comic-reader-page",
        });
        let page = match self.document {
            Document::Epub(_) => Self::epub_decorate_page(page, cx),
            Document::Pdf(_) | Document::Comic(_) => page,
        };
        self.page_overlays(page, theme, window, cx).into_any_element()
    }
}

impl ReaderView {
    pub(crate) fn sidebar_panel(&self, tab: ListTab) -> &Entity<SidebarPanel> {
        match tab {
            ListTab::Contents => &self.contents,
            ListTab::Notes => &self.notes_panel,
            ListTab::Bookmarks => &self.bookmark_panel,
            ListTab::Search => &self.search_panel,
        }
    }

    fn document_overlays(&mut self, mut body: Stateful<Div>, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let selection_visible = self.dictionary.is_none() && self.context_sheet.is_none();
        let actions = if selection_visible && matches!(&self.document, Document::Epub(document) if document.touch_selection.active) { self.selection_context_actions(components::uses_mobile_reader_controls(window), cx) } else { super::context_sheet::ContextActions::default() };
        let toolbar_size = actions.toolbar_layout(window, cx).0;
        if let Document::Epub(document) = &mut self.document
            && let Some(mut handles) = document.render_selection_handles(selection_visible, toolbar_size, window, cx)
        {
            if let Some(bounds) = document.touch_selection.toolbar_bounds {
                handles = handles.child(actions.toolbar(bounds, components::browser_theme(cx), &cx.entity(), window, cx));
            }
            body = body.child(handles);
        }
        body = body.children(self.render_annotation_popup(window, cx));
        if let Document::Epub(document) = &self.document {
            body = body.children(document.render_footnote(cx)).children(document.render_image_preview(&cx.entity(), window, cx));
        }
        body
    }

    fn page_overlays(&self, page: Stateful<Div>, theme: components::BrowserTheme, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut page = page.children(self.dictionary.clone());
        if let Some(actions) = &self.context_sheet {
            let overlay = match &self.document {
                Document::Comic(_) => None,
                Document::Epub(_) => Some(actions.sheet(theme, &cx.entity(), window)),
                Document::Pdf(document) => {
                    document.read(cx).passage_bounds().map(|bounds| actions.toolbar(super::context_sheet::selection_toolbar_bounds(bounds, actions.toolbar_layout(window, cx).0, window), theme, &cx.entity(), window, cx))
                }
            };
            page = page.children(overlay);
        }
        page
    }

    /// The renderer replacement already cleared its source selection.
    pub(crate) fn reset_replaced_document_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dictionary = None;
        self.close_annotation_editor(cx);
        self.dismiss_context_actions(cx);
        if let Document::Epub(document) = &mut self.document {
            document.reset_view_state();
        }
        self.annotations.occurrences.clear();
        self.annotations.recurring_page = Default::default();
        self.history = Default::default();
        self.toc_load = None;
        self.clear_search(cx);
        self.toc = TocState::default();
        for panel in [&self.contents, &self.notes_panel, &self.bookmark_panel, &self.search_panel] {
            panel.update(cx, |panel, cx| panel.reset(window, cx));
        }
    }

    pub(crate) fn new(
        document: Document, locator: BookLocator, title: String, library: library_backend::LibraryClient, close_reader: crate::CloseReader, #[cfg(feature = "kobo")] device_controls: Option<gpui::AnyView>, window: &mut Window, cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe_window_activation(window, |reader, window, cx| {
            if !window.is_window_active() {
                reader.screenshot = Default::default();
                cx.notify();
            }
        }));
        match &document {
            Document::Epub(document) => {
                #[cfg(feature = "image-zoom")]
                cx.observe(&document.image_canvas, |_, _, cx| cx.notify()).detach();
                subscriptions.push(cx.subscribe_in(&document.renderer, window, |reader, _, event, window, cx| reader.handle_renderer_event(event, window, cx)));
                subscriptions.push(cx.subscribe_in(&document.renderer, window, |reader, _, event: &DocumentTap, window, cx| reader.handle_document_tap(event.position, event.image_coverage, window, cx)));
            }
            Document::Pdf(document) => {
                subscriptions.push(cx.subscribe_in(document, window, |reader, _, event, _, cx| reader.handle_pdf_event(event, cx)));
                subscriptions.push(cx.subscribe_in(document, window, |reader, _, event, window, cx| reader.handle_page_event(event, window, cx)));
            }
            Document::Comic(document) => subscriptions.push(cx.subscribe_in(document, window, |reader, _, event, window, cx| reader.handle_page_event(event, window, cx))),
        }
        // Every open reader follows local changes and synchronized preferences.
        cx.observe_global::<ReaderSettings>(|reader: &mut Self, cx| {
            if let Document::Pdf(document) = &reader.document {
                document.update(cx, crate::pdf::state::apply_preferences);
            }
            #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
            if reader.tts.is_active() {
                reader.refresh_tts_voice(cx);
            }
            cx.notify();
        })
        .detach();
        // The PDF renderer keeps its own copy of the theme's highlight colours.
        cx.observe_global::<components::BrowserTheme>(|reader: &mut Self, cx| {
            if let Document::Pdf(document) = &reader.document {
                let style = crate::settings::library_interaction_style(cx);
                document.update(cx, |pdf, cx| pdf.set_interaction_style(style, cx));
            }
        })
        .detach();
        #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
        let tts =Self::document_narration(
            match &document {
                Document::Epub(document) => document.book.languages(),
                Document::Pdf(_) | Document::Comic(_) => &[],
            },
            cx,
        );
        let annotations = AnnotationController::new(AnnotationSession::new(library.clone(), locator.book_id()));
        let contents = SidebarPanel::new(ListTab::Contents, window, cx);
        let mut toc = TocState::default();
        match &document {
            Document::Epub(document) => toc.cfi = document.book.cfi.clone(),
            Document::Comic(document) => {
                let comic = document.read(cx);
                let entries = comic
                    .reader
                    .pages
                    .iter()
                    .enumerate()
                    .map(|(index, page)| BookTocEntry {
                        title: page.bookmark.as_ref().map(|name| format!(text!(reader::page_with_bookmark), index + 1, name = name)).unwrap_or_else(|| format!(text!(reader::page), index + 1)),
                        target: BookLocation::Page(index as u32),
                        ..Default::default()
                    })
                    .collect();
                toc.toc = BookToc::new(entries, Vec::new());
                toc.loaded = true;
                toc.active = toc.ordinal_at(comic.current_page());
            }
            Document::Pdf(_) => {}
        }
        let search_panel = SidebarPanel::new(ListTab::Search, window, cx);
        subscriptions.push(cx.subscribe(&search_panel, |reader, _, event: &SidebarQueryChanged, cx| reader.queue_search(event.0.clone(), cx)));
        if cfg!(feature = "kobo") && matches!(document, Document::Epub(_)) {
            search_panel.update(cx, |panel, cx| panel.set_placeholder(text!(reader::search_current_chapter), window, cx));
        }
        let mut reader = Self {
            annotations,
            history: Default::default(),
            document,
            context_sheet: None,
            screenshot: Default::default(),
            dictionary: None,
            article: None,
            #[cfg(feature = "kobo")]
            device_controls,
            locator,
            library,
            title,
            controls: ReaderControls::new(window, cx),
            toc,
            contents,
            toc_load: None,
            description: None,
            notes_panel: SidebarPanel::new(ListTab::Notes, window, cx),
            bookmark_panel: SidebarPanel::new(ListTab::Bookmarks, window, cx),
            search: Default::default(),
            search_panel,
            #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
            tts,
            close_reader,
            _subscriptions: subscriptions,
        };
        match &reader.document {
            Document::Epub(document) => {
                document.install_progress_weights(cx);
            }
            Document::Pdf(_) => reader.project_annotations(false, cx),
            Document::Comic(_) => {}
        }
        if reader.document.is_durable() {
            reader.load_description(cx);
        }
        reader.focus_document(window, cx);
        if !matches!(reader.document, Document::Comic(_)) {
            if reader.document.is_durable() {
                reader.annotations.session.watch_updates(window, cx);
            }
            reader.load_table_of_contents(cx);
        }
        reader
    }

    fn load_description(&mut self, cx: &mut Context<Self>) {
        self.description = None;
        let library = self.library.clone();
        let book_id = self.locator.book_id();
        cx.spawn(async move |reader, cx| {
            let result = library.book_detail(book_id).await.map(|detail| BookDescription::new(detail.description)).map_err(|error| {
                log::warn!("could not load book description: {error}");
                text!(browse::could_not_load_book_details_please_try_again).to_owned()
            });
            let _ = reader.update(cx, |reader, cx| {
                reader.description = Some(result);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn focus_document(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle(cx).focus(window, cx);
    }

    pub(crate) fn navigate_annotation_anchor(&mut self, anchor: &AnnotationAnchor, cx: &mut Context<Self>) -> Result<(), String> {
        match &self.document {
            Document::Comic(_) => return Err(text!(reader::this_reader_cannot_open_the_linked_passage).to_owned()),
            Document::Epub(document) => {
                let cfi = document.book.annotation_cfi(anchor).ok_or_else(|| text!(reader::the_linked_passage_could_not_be_located_in_this_book).to_owned())?;
                self.navigate_epub(RendererCommand::NavigateToCfi(cfi), cx);
            }
            Document::Pdf(_) => {
                let anchor = anchor.pdf_anchor().ok_or_else(|| text!(reader::the_linked_passage_does_not_refer_to_a_pdf_location).to_owned())?;
                self.prepare_navigation(cx);
                self.document.pdf().update(cx, |pdf, cx| match anchor.rects.first() {
                    Some(rect) if rect.width == 0.0 && rect.height == 0.0 => {
                        // A bookmark restores the viewport rather than centring a passage.
                        pdf.set_source_position(FitWidthAnchor::new(anchor.page_index as usize, rect.top), cx);
                    }
                    Some(rect) => pdf.reveal_annotation(anchor.page_index as usize, *rect, cx),
                    None => pdf.set_page(anchor.page_index as usize, cx),
                });
            }
        }
        Ok(())
    }

    pub fn open_annotation_anchor(&mut self, anchor: &AnnotationAnchor, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        self.navigate_annotation_anchor(anchor, cx)?;
        self.focus_document(window, cx);
        Ok(())
    }

    #[cfg(not(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32"))))]
    pub fn toggle_narration(&mut self, _: &mut Context<Self>) -> bool {
        false
    }

    #[cfg(target_os = "android")]
    pub fn uses_media_volume(&self, _cx: &gpui::App) -> bool {
        #[cfg(all(feature = "native-tts", not(feature = "kobo")))]
        if self.tts.is_active() {
            return !self.reading_ruler_enabled(_cx);
        }
        false
    }

    /// Consume one transient reader context before navigating away.
    fn back_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !matches!(self.screenshot, Screenshot::Idle) {
            self.screenshot = Screenshot::Cancelled;
            cx.notify();
            return true;
        }
        if self.back_from_lookup(window, cx) {
            return true;
        }
        if self.context_sheet.take().is_some()
            || match &mut self.document {
                Document::Epub(document) => document.dismiss_overlay(),
                Document::Pdf(_) | Document::Comic(_) => false,
            }
        {
            cx.notify();
            return true;
        }
        if self.annotations.selected.is_some() {
            self.dismiss_annotation_editor(window, cx);
            return true;
        }
        if self.dismiss_selection(cx) {
            return true;
        }
        if self.sidebar_visible(window) {
            let cleared = match self.sidebar_tab() {
                SidebarTab::List(tab) => self.sidebar_panel(tab).update(cx, |panel, cx| panel.clear_filter(window, cx)),
                SidebarTab::Description | SidebarTab::Settings => false,
            };
            if cleared {
                return true;
            }
            self.hide_sidebar(window, cx);
            return true;
        }
        false
    }

    pub fn back(&mut self, origin: components::BackOrigin, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(article) = self.article.clone() {
            window.defer(cx, move |window, cx| article.update(cx, |article, cx| article.back(origin, window, cx)));
            return;
        }
        if self.back_from_context(window, cx) {
            return;
        }
        if origin == components::BackOrigin::Native && (!self.document.is_durable() || !components::has_native_back_button()) && self.history_availability().0 {
            self.navigate_history(false, window, cx);
        } else {
            self.close_reader(window, cx);
        }
    }

    pub fn native_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !components::dismiss_back_overlay(window, cx) {
            self.back(components::BackOrigin::Native, window, cx);
        }
    }
}
