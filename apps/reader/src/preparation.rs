//! Resolve book content and prepare the format-specific reader inputs.

use std::{error::Error, fmt, io, sync::Arc};

use book_content::comic::{ComicBook, ComicReader};
use book_model::{AnnotationAnchor, BookLocation};
use gpui::{App, AppContext, AsyncApp, BackgroundExecutor, Entity, Window};
use html::ParsedDocumentSource;
use html::style::StylesheetCache;
use html_pipeline_tools::BookSource;
use html_view_gpui::ChapterPreparationWorker;
use library_backend::{AudiobookBook, LibraryClient, LibraryError, ReaderBook};
use library_model::{BookLocator, ReaderDestination};
use operation_failure::{Classified, Failure};
use pdf_view_gpui::PdfPreparation;
use skrift_column_paginator::{RendererInitialConfig, RendererPreparation};
use ui_text::text;

use crate::CloseReader;
use crate::comic::ComicDocument;
use crate::epub::EpubDocument;
use crate::settings::ReaderPreferences;
use crate::settings::cjk::preview_for_languages;
use crate::settings::{ReaderSettings, SaveReaderSettings};
use crate::shell::reader::{Document, ReaderView};
use html_view_gpui::HtmlView;

/// Reader opening diagnostics and optional recovery advice.
#[derive(Debug)]
pub struct ReaderOpenError {
    pub source: LibraryError,
    stage: Option<&'static str>,
    recovery: Option<&'static str>,
    fallback: Option<Failure>,
}
impl ReaderOpenError {
    fn at(source: LibraryError, stage: &'static str, recovery: &'static str) -> Self {
        Self { source, stage: Some(stage), recovery: Some(recovery), fallback: None }
    }
    fn preparation(source: impl Into<LibraryError>, stage: &'static str, recovery: &'static str) -> Self {
        Self::at(source.into(), stage, recovery)
    }
    fn location(message: impl Into<String>) -> Self {
        LibraryError::from(message.into()).into()
    }
    pub fn user_message(&self, fallback: &'static str) -> &'static str {
        let fallback = if self.failure().is_none() { self.recovery.unwrap_or(fallback) } else { fallback };
        ui_components::user_facing_error(self, fallback)
    }
}
impl fmt::Display for ReaderOpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(stage) = self.stage {
            write!(formatter, "stage={stage}: ")?;
        }
        self.source.fmt(formatter)
    }
}
impl Error for ReaderOpenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}
impl Classified for ReaderOpenError {
    fn failure(&self) -> Option<Failure> {
        self.source.failure().or_else(|| self.source.downcast_ref::<library_backend::BookPreparationError>().and_then(Classified::failure)).or(self.fallback)
    }
}
impl From<LibraryError> for ReaderOpenError {
    fn from(source: LibraryError) -> Self {
        Self { source, stage: None, recovery: None, fallback: None }
    }
}

pub enum PreparedBook {
    Document(PreparedReader),
    Audiobook(AudiobookBook),
}

/// Format-specific data ready to attach to the UI thread.
pub struct PreparedReader(PreparedDocument);

enum PreparedDocument {
    Book(Box<PreparedText>),
    Pdf { preparation: PdfPreparation, initial_page: usize, initial_annotation: Option<AnnotationAnchor> },
    Comic { reader: ComicReader, initial_page: usize },
}

/// How far before a text hit's excerpt the page opens.
const TEXT_HIT_LEAD_IN_CHARACTERS: usize = 300;

/// Shared HTML inputs for a publication chapter or a standalone document.
pub(crate) struct PreparedText {
    pub(crate) book: Arc<BookSource>,
    pub(crate) cjk_sample: Option<&'static str>,
    pub(crate) renderer: RendererPreparation,
    /// Publication CFI range and text of the library text hit opened at.
    pub(crate) search_hit: Option<(String, String)>,
}

impl PreparedText {
    pub(crate) fn resume(mut self, nav_state: Option<&str>, target: Option<&str>, mut config: RendererInitialConfig, preferences: &ReaderPreferences) -> Result<Self, html::Error> {
        self.cjk_sample = configure_text(&self.book, &mut config, preferences);
        self.renderer = self.renderer.resume(nav_state, target, config)?;
        Ok(self)
    }
}

impl From<PreparedText> for PreparedReader {
    fn from(prepared: PreparedText) -> Self {
        Self(PreparedDocument::Book(Box::new(prepared)))
    }
}

pub fn configure(preferences: ReaderPreferences, save: SaveReaderSettings, cx: &mut App) {
    html_view_gpui::configure_font_loader(ui_html_components::bundled_font_loader(cx), cx);
    cx.set_global(ReaderSettings { preferences, save });
}

/// Capture window settings before background preparation, without owning its lifetime.
pub struct ReaderPreparation {
    executor: BackgroundExecutor,
    chapters: ChapterPreparationWorker,
    config: RendererInitialConfig,
    preferences: ReaderPreferences,
}

impl ReaderPreparation {
    pub fn new(window: &Window, cx: &mut App) -> Self {
        Self::with_config(crate::epub::state::renderer_initial_config(window, cx), cx)
    }

    pub(crate) fn with_config(config: RendererInitialConfig, cx: &mut App) -> Self {
        Self { executor: cx.background_executor().clone(), chapters: ChapterPreparationWorker::for_app(cx), config, preferences: ReaderSettings::preferences(cx).clone() }
    }

    pub async fn load(self, locator: BookLocator, title: String, library: &LibraryClient, destination: Option<ReaderDestination>, cx: &mut AsyncApp) -> Result<(BookLocator, PreparedBook), ReaderOpenError> {
        load_book(&locator, &title, library, &self, destination, cx).await
    }

    pub(crate) async fn prepare_text(
        &self, book: Arc<BookSource>, destination: Option<ReaderDestination>, source: Option<ParsedDocumentSource>, stylesheet_cache: StylesheetCache, cx: &mut AsyncApp,
    ) -> Result<PreparedText, ReaderOpenError> {
        let fonts_ready = cx.update(|cx| cx.try_global::<gpui::SystemFontsLoading>().map(|loading| loading.0.clone()));
        let image_executor = self.executor.clone();
        let mut config = self.config.clone();
        let preferences = self.preferences.clone();
        let prepared = self
            .chapters
            .prepare(move || {
                let cjk_sample = configure_text(&book, &mut config, &preferences);
                let mut search_hit = None;
                let (nav_state, target) = match destination {
                    Some(ReaderDestination::Text(target)) => {
                        // Open a little before the excerpt, so the page edge does not cut it.
                        let hit = book.text_hit(&target, TEXT_HIT_LEAD_IN_CHARACTERS).ok_or_else(|| ReaderOpenError::location("text search location could not be resolved"))?;
                        search_hit = hit.passage;
                        (Some(hit.open_at), None)
                    }
                    Some(ReaderDestination::Annotation(anchor)) => (Some(book.annotation_cfi(&anchor).ok_or_else(|| ReaderOpenError::location("annotation location could not be resolved"))?), None),
                    Some(ReaderDestination::Target(BookLocation::Document(target))) => (None, Some(target)),
                    Some(ReaderDestination::Target(location)) => (book.resolve_cfi(&location), None),
                    None => (None, None),
                };
                // Standalone HTML can reuse an inspected DOM and its shared stylesheets.
                let source = match source {
                    Some(source) => Some(source),
                    None if book.is_transient() => {
                        let uri = book.document_uris().first().ok_or_else(|| ReaderOpenError::location("document URI is unavailable"))?;
                        Some(ParsedDocumentSource::html(book.provider.read_string(uri).map_err(document_error)?))
                    }
                    None => None,
                };
                let renderer = match source {
                    Some(source) => {
                        let uri = book.document_uris().first().ok_or_else(|| ReaderOpenError::location("document URI is unavailable"))?;
                        RendererPreparation::from_parsed_document(book.provider.clone(), uri.clone(), source, stylesheet_cache, nav_state.as_deref(), target.as_deref(), config)
                    }
                    None => RendererPreparation::from_provider_with_nav_and_target(book.provider.clone(), book.document_uris().to_vec(), 0, nav_state.as_deref(), target.as_deref(), config),
                }
                .map_err(document_error)?;
                let renderer = renderer.with_image_loader(book.image_loader(move |task| {
                    image_executor.spawn(task).detach();
                }));
                Ok::<_, ReaderOpenError>(PreparedText { book, cjk_sample, renderer, search_hit })
            })
            .recv()
            .await
            .map_err(document_error)??;
        // Font registration can run while the document is prepared.
        if let Some(fonts_ready) = fonts_ready {
            let _ = fonts_ready.recv().await;
        }
        #[cfg(target_arch = "wasm32")]
        if let Err(error) = ui_components::ensure_cjk_fonts(cx).await {
            log::error!("failed to install CJK glyph fallback: {error}");
        }
        Ok(prepared)
    }
}

impl PreparedReader {
    pub fn create(
        self, locator: BookLocator, title: String, library: library_backend::LibraryClient, close_reader: CloseReader, #[cfg(feature = "kobo")] device_controls: Option<gpui::AnyView>, window: &mut Window, cx: &mut App,
    ) -> Result<Entity<ReaderView>, ReaderOpenError> {
        let mut search_hit = None;
        let (document, initial_annotation) = match self.0 {
            PreparedDocument::Pdf { preparation, initial_page, initial_annotation } => (Document::Pdf(crate::pdf::state::create_document(preparation, initial_page, window, cx)), initial_annotation),
            PreparedDocument::Book(prepared) => {
                let PreparedText { book, cjk_sample, renderer, search_hit: hit } = *prepared;
                search_hit = hit;
                let renderer =
                    HtmlView::create_from_preparation(renderer, window, cx).map_err(|error| ReaderOpenError::preparation(error, "renderer_initialize", text!(common::the_reader_couldn_t_display_the_prepared_book_reopen_the_app_if)))?;
                (Document::Epub(EpubDocument::new(&title, book, cjk_sample, renderer, window, cx)), None)
            }
            PreparedDocument::Comic { reader, initial_page } => (Document::Comic(cx.new(|cx| ComicDocument::new(reader, initial_page, cx))), None),
        };
        window.set_window_title(&title);
        let reader = cx.new(|cx| {
            ReaderView::new(
                document,
                locator,
                title,
                library,
                close_reader,
                #[cfg(feature = "kobo")]
                device_controls,
                window,
                cx,
            )
        });
        if let Some((cfi_range, text)) = search_hit {
            reader.update(cx, |reader, cx| reader.show_text_hit(cfi_range, text, cx));
        }
        if let Some(anchor) = initial_annotation {
            reader.update(cx, |reader, cx| reader.navigate_annotation_anchor(&anchor, cx)).map_err(ReaderOpenError::location)?;
        }
        Ok(reader)
    }
}

fn opening_error(error: io::Error, stage: &'static str, fallback: Failure) -> ReaderOpenError {
    ReaderOpenError { source: error.into(), stage: Some(stage), recovery: None, fallback: Some(fallback) }
}

fn document_error(error: impl Into<Box<dyn Error + Send + Sync>>) -> ReaderOpenError {
    ReaderOpenError::preparation(error, "document_prepare", text!(common::a_chapter_couldn_t_be_prepared_for_display_try_another_chapter_or))
}

fn configure_text(book: &BookSource, config: &mut RendererInitialConfig, preferences: &ReaderPreferences) -> Option<&'static str> {
    let cjk_sample = preview_for_languages(book.languages());
    preferences.apply_cjk_font(&mut config.style_overrides, cjk_sample);
    config.publication_cfi_bases = book.publication_cfi_bases();
    let defaults = RendererInitialConfig::default();
    if !config.font_size.is_finite() {
        config.font_size = defaults.font_size;
    }
    if !config.column_width.is_finite() {
        config.column_width = defaults.column_width;
    }
    if !config.scale.is_finite() {
        config.scale = defaults.scale;
    }
    cjk_sample
}

async fn load_book(locator: &BookLocator, title: &str, library: &LibraryClient, preparation: &ReaderPreparation, destination: Option<ReaderDestination>, cx: &mut AsyncApp) -> Result<(BookLocator, PreparedBook), ReaderOpenError> {
    let executor = &preparation.executor;
    let opening = library
        .open_reader(locator.book_id(), |book| executor.spawn(book.prepare_reading()))
        .await
        .map_err(|error| ReaderOpenError::at(error, "book_resolve", text!(common::couldn_t_access_this_book_s_file_check_the_library_folder_and)))?;
    let locator = BookLocator::new(*locator.library_id(), opening.book_id);
    let initial_page = ReaderDestination::initial_page(destination.as_ref(), opening.position.as_ref());
    let prepared = match opening.content {
        ReaderBook::Pdf(content) => {
            let initial_annotation = match destination {
                Some(ReaderDestination::Annotation(anchor)) if anchor.pdf_anchor().is_some() => Some(anchor),
                _ => None,
            };
            let preparation = PdfPreparation::from_reader(title.to_owned(), content.reader, content.metadata).await.map_err(document_error)?;
            Ok(PreparedDocument::Pdf { preparation, initial_page, initial_annotation })
        }
        ReaderBook::Audiobook(book) => return Ok((locator, PreparedBook::Audiobook(book))),
        ReaderBook::Text(content) => {
            let book = Arc::new(BookSource::from_shared(content));
            let destination = destination.or_else(|| opening.position.map(ReaderDestination::Target));
            preparation.prepare_text(book, destination, None, StylesheetCache::default(), cx).await.map(|prepared| PreparedDocument::Book(Box::new(prepared)))
        }
        ReaderBook::Comic(content) => {
            let source = content.source;
            let reader = executor
                .spawn(async move {
                    let book = if source.supports_prefetch() {
                        let prefetch = source.clone();
                        ComicBook::open_with_prefetch(
                            move || source.reader(),
                            initial_page,
                            move |ranges| {
                                let source = prefetch.clone();
                                async move { source.prefetch(ranges).await }
                            },
                        )
                        .await
                    } else {
                        ComicBook::open(move || source.reader()).await
                    }
                    .map_err(|error| opening_error(error, "comic_open", Failure::InvalidBookContainer))?;
                    book.into_reader().await.map_err(|error| opening_error(error, "comic_prepare", Failure::InvalidBookContent))
                })
                .await?;
            Ok(PreparedDocument::Comic { reader, initial_page })
        }
    }?;
    Ok((locator, PreparedBook::Document(PreparedReader(prepared))))
}
