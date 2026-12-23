//! Reader-owned contents, location indexes and sidebar coordination.

use super::{Document, ReaderView};
use crate::shell::sidebar::model::ChapterGroups;
use book_content::BookToc;
use book_model::BookLocation;
use gpui::Context;
use library_backend::client::persistence::ReadingPositionUpdate;
use skrift_column_paginator::SourcePosition;
use skrift_column_paginator::cfi::PublicationCfi;
use std::time::Duration;

#[derive(Default)]
pub(crate) struct TocState {
    pub(crate) toc: BookToc,
    pub(crate) active: Option<usize>,
    pub(crate) loaded: bool,
    pub(crate) cfi: PublicationCfi,
    pub(crate) position: Option<SourcePosition>,
    pub(crate) chapter_pages: Vec<(usize, usize)>,
    pub(crate) page_entries: Vec<(usize, usize, usize)>,
}

impl TocState {
    pub(crate) fn has_entries(&self) -> bool {
        !self.toc.entries.is_empty()
    }

    pub(crate) fn active_link(&self) -> Option<BookLocation> {
        Some(self.toc.entry(self.active?)?.target.clone())
    }

    pub(crate) fn active_title(&self) -> Option<&str> {
        Some(&self.toc.entry(self.active?)?.title)
    }

    pub(crate) fn chapter_groups(&self, ordinals: impl IntoIterator<Item = Option<usize>>) -> ChapterGroups {
        ChapterGroups::new(book_content::toc_entries(&self.toc.entries).count(), ordinals)
    }
}

impl ReaderView {
    pub(crate) fn load_table_of_contents(&mut self, cx: &mut Context<Self>) {
        let library = self.library.clone();
        let book_id = self.locator.book_id();
        let durable = self.document.is_durable();
        let book = match &self.document {
            Document::Epub(document) => Some(document.book.clone()),
            Document::Pdf(_) | Document::Comic(_) => None,
        };
        // Replacing the document or closing the reader cancels pending delivery.
        self.toc_load = Some(cx.spawn(async move |this, cx| {
            let mut entries = if let Some(book) = &book
                && !durable
            {
                book.toc().to_vec()
            } else {
                let mut delay = Duration::from_secs(1);
                loop {
                    match library.book_detail(book_id).await {
                        Ok(detail) => break detail.toc,
                        Err(error) => {
                            log::warn!("could not load reader table of contents: {error}");
                            if let Some(book) = &book {
                                break book.toc().to_vec();
                            }
                            cx.background_executor().timer(delay).await;
                            delay = (delay * 2).min(Duration::from_secs(30));
                        }
                    }
                }
            };
            if let Some(book) = book {
                if entries.is_empty() {
                    entries = book.toc().to_vec();
                }
                let (entries, resolutions, positions) = cx
                    .background_executor()
                    .spawn(async move {
                        let resolutions = BookToc::resolve(&entries, |href| BookToc::resolve_publication_href(href, book.document_uris(), |path| book.provider.resolve("", path)));
                        let positions = TocState::source_positions(&resolutions, book.document_uris(), book.provider.as_ref());
                        (entries, resolutions, positions)
                    })
                    .await;
                let _ = this.update(cx, |reader, cx| {
                    let document = reader.document.epub_mut();
                    reader.toc.set(entries, resolutions);
                    reader.toc.install_source_positions(positions, document.book.document_uris().len());
                    reader.refresh_toc(cx);
                    let document = reader.document.epub();
                    if let Some(position) = &document.reading_position
                        && let Some(cfi) = document.book.cfi.source_position_cfi(&position.source)
                    {
                        reader.save_reading_position(ReadingPositionUpdate::epub(document.book.location_for_cfi(cfi), position.fraction, reader.toc.active_link()));
                    }
                });
            } else {
                let _ = this.update(cx, |reader, cx| {
                    reader.toc.replace_entries(entries);
                    reader.refresh_toc(cx);
                });
            }
        }));
    }

    fn refresh_toc(&mut self, cx: &mut Context<Self>) {
        self.rebuild_search_results(cx);
        self.project_annotations(true, cx);
        match &self.document {
            Document::Epub(document) => {
                if let Some(position) = &document.reading_position {
                    self.toc.update_position(&position.source);
                }
            }
            Document::Pdf(document) => {
                self.toc.active = self.toc.ordinal_at(document.read(cx).current_page());
            }
            Document::Comic(_) => {}
        }
        #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
        self.update_tts_chapter_limit(cx);
        cx.notify();
    }
}
