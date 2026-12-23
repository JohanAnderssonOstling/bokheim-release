//! Reader preparation, book identity, playback metadata, and thumbnail access.

use crate::asset_store::AssetStore;
use crate::executor::{self, BackendFuture};
use crate::library::LibraryHandle;
use crate::{BookId, LibraryError};
use futures_util::TryFutureExt;
use library_model::BookSource;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::{AudiobookBook, PlaybackOpening, ResolvedBook};

impl LibraryHandle {
    pub fn book_format(&self, book_id: BookId) -> impl BackendFuture<Result<Option<book_model::BookFormat>, LibraryError>> + use<> {
        self.database().query(move |database| database.book_format(&book_id)).map_err(LibraryError::from)
    }

    /// Select the resume position, cached metadata and native MP3 track before opening audio.
    pub async fn open_playback(&self, book_id: BookId, requested_position: Option<u64>, resolved: Option<AudiobookBook>) -> Result<PlaybackOpening, LibraryError> {
        let (saved_position, metadata) = self
            .database()
            .query(move |database| {
                let position = database.reading_position(&book_id)?;
                let metadata = if cfg!(target_arch = "wasm32") {
                    None
                } else {
                    catch_unwind(AssertUnwindSafe(|| database.audiobook_playback_metadata(&book_id)))
                        .unwrap_or_else(|_| {
                            log::warn!("cached audiobook metadata lookup panicked");
                            Ok(None)
                        })
                        .unwrap_or_else(|error| {
                            log::warn!("cached audiobook metadata unavailable: {error}");
                            None
                        })
                };
                Ok((position, metadata))
            })
            .await?;
        let position_ms = requested_position.or_else(|| saved_position.as_ref().and_then(book_model::BookLocation::audiobook_position)).unwrap_or(0);
        let track = metadata.as_ref().filter(|metadata| metadata.format == book_model::BookFormat::Mp3Folder).and_then(|metadata| {
            metadata
                .tracks
                .iter()
                .enumerate()
                .find(|(_, track)| position_ms >= track.start_ms && position_ms < track.end_ms)
                .or_else(|| metadata.tracks.last().map(|track| (metadata.tracks.len() - 1, track)))
                .map(|(index, track)| (index, track.clone()))
        });
        #[cfg(not(target_arch = "wasm32"))]
        let resolved = if let Some((index, _)) = &track { Some(self.resolve_audiobook_track(book_id, *index).await?) } else { resolved };
        let content = match resolved {
            Some(book) => book,
            None => match self.resolve_book(book_id).await? {
                ResolvedBook::Audiobook(book) => book,
                _ => return Err(LibraryError::from("expected an audiobook")),
            },
        };
        Ok(PlaybackOpening { content, position_ms, metadata, track: track.map(|(_, track)| track) })
    }

    /// Select stored library thumbnails or external catalog art for this source.
    pub async fn book_source_cover(self, source: BookSource) -> Result<Option<Vec<u8>>, LibraryError> {
        match source {
            BookSource::Library { book_id } | BookSource::Catalog { book_id } => self.thumbnail(book_id).await,
            BookSource::ExternalCatalog { entry, .. } => {
                executor::with_io_context(async {
                    if let Some(book) = library_catalog::remote::book(entry).await? {
                        let bytes = library_catalog::remote_cover(entry, book.cover_url.as_deref()).await?;
                        return match bytes {
                            Some(bytes) => Ok(Some(cpu_contract::cover(&*self.owner.resources.cpu, bytes).await?)),
                            None => Ok(None),
                        };
                    }
                    Ok(library_catalog::cover(entry).await)
                })
                .await
            }
        }
    }

    pub fn thumbnail(&self, book_id: BookId) -> impl Future<Output = Result<Option<Vec<u8>>, LibraryError>> + '_ {
        executor::with_io_context(async move {
            let storage = self.storage().await?;
            thumbnail(&storage, book_id).await
        })
    }

    pub fn resolve_book(&self, book_id: BookId) -> impl Future<Output = Result<ResolvedBook, LibraryError>> + '_ {
        let opening = async move {
            let storage = self.storage().await?;
            self.prepare_book_for_reader(&storage, book_id).await
        };
        #[cfg(target_arch = "wasm32")]
        let opening = async move {
            executor::timeout(std::time::Duration::from_secs(65), opening).await.map_err(|_| LibraryError::from(operation_failure::OperationError::classified(operation_failure::Failure::TimedOut, "opening the book source timed out")))?
        };
        executor::with_io_context(opening)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn resolve_audiobook_track(&self, book_id: BookId, index: usize) -> impl Future<Output = Result<AudiobookBook, LibraryError>> + '_ {
        executor::with_io_context(async move {
            let library = &self.owner.resources;
            let storage = self.storage().await?;
            library.prepare_audiobook_track(&storage, book_id, index).await
        })
    }
}

pub(in crate::library) async fn thumbnail(assets: &AssetStore, book_id: BookId) -> Result<Option<Vec<u8>>, LibraryError> {
    if let Some(bytes) = assets.read_thumbnail(&book_id).await? {
        return Ok(Some(bytes));
    }
    Ok(library_catalog::cover(book_id).await)
}
