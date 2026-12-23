//! Catalog, reader-library, filesystem, and selected-file imports.

use super::{LibraryHandle, LibraryResources};
use crate::{executor, BookFormat, BookId, DirId, LibraryError};
use client_platform_runtime::executor::BackendSend;
use library_model::{BookSource, CardKey, ImportProgress, LibraryBusyReason};
use std::{
    future::Future,
    io::{Cursor, Read},
    sync::Arc,
};

pub(crate) mod operation;
pub use operation::{ImportOperation, ImportReport, ImportState};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod browser;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod filesystem_scan;
pub(crate) mod queue;
#[cfg(all(feature = "watcher", not(target_arch = "wasm32")))]
pub(super) mod watcher;

impl LibraryHandle {
    /// Import within the caller's accepted task, retaining storage access and
    /// activity reporting until the operation completes.
    pub(super) async fn run_import<T, F: Future<Output = Result<T, LibraryError>>>(&self, operation: impl FnOnce(Arc<LibraryResources>) -> F) -> Result<T, LibraryError> {
        executor::with_io_context(async {
            let library = self.owner.resources.clone();
            let _activity = library.events.start_activity(Some(LibraryBusyReason::Importing));
            let _storage = self.storage().await?;
            operation(library).await
        })
        .await
    }

    /// Add a card's source to this library, or return its existing local book.
    pub(crate) async fn import_book_source(&self, parent_id: DirId, source: BookSource, progress: impl Fn(ImportProgress) + BackendSend + Sync + 'static) -> Result<BookId, LibraryError> {
        let (entry, external) = match source {
            BookSource::Library { book_id } => return Ok(book_id),
            BookSource::Catalog { book_id } => (CardKey::from(book_id), false),
            BookSource::ExternalCatalog { entry, downloadable: true } => (entry, true),
            BookSource::ExternalCatalog { downloadable: false, .. } => return Err(LibraryError::from("this book is read on its source website")),
        };
        if external {
            let remote = executor::with_io_context(library_catalog::remote::book(entry)).await?;
            if let Some(book) = remote {
                return self
                    .run_import(move |library| async move {
                        let format = book.format.ok_or("this entry has no supported download")?;
                        let url = book.download_url.as_deref().ok_or("this entry is not offered for download")?;
                        let reader = download_external_reader(&library, url, false, &progress).await?;
                        let name = format!("{}.{}", book.title.replace(['/', '\\', ':'], " ").trim(), format.canonical_extension());
                        let import = library.validate_import(&parent_id, &name).await?;
                        let staged = crate::placement::stage_import(&library.storage, &library.database, parent_id, &import.file_name, reader).await?;
                        // Feed metadata is display information. Inspect the downloaded file normally.
                        Ok(library.finish_import(import, staged, None, None).await?.book_id)
                    })
                    .await;
            }
        }
        self.run_import(move |library| async move {
            let book = crate::executor::run_blocking(move || library_database::catalog::entry(entry))
                .await??
                .filter(|book| book.hash.is_none() == external)
                .ok_or_else(|| LibraryError::from(operation_failure::OperationError::classified(operation_failure::Failure::NotFound, "the book is not in the catalog")))?;
            let reader: Box<dyn Read + Send> = match book.hash {
                Some(_) => {
                    let bytes = library_catalog::download_book_with_progress(&book, &progress).await?;
                    Box::new(Cursor::new(bytes))
                }
                None => {
                    let url = book.download_url.as_deref().ok_or_else(|| LibraryError::from(operation_failure::OperationError::classified(operation_failure::Failure::NotFound, "the book is not offered for download")))?;
                    download_external_reader(&library, url, book.file_format == BookFormat::Mp3Folder, &progress).await?
                }
            };
            library.import_catalog_reader(parent_id, book, reader).await
        })
        .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn import_paths(&self, parent_id: DirId, paths: Vec<std::path::PathBuf>, moving: bool) -> Result<Vec<crate::ImportFailure>, LibraryError> {
        self.run_import(move |library| async move { library.import_paths(parent_id, paths, moving).await }).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn import_stored_book(&self, parent_id: DirId, file_name: String, location: std::path::PathBuf) -> Result<crate::BookId, LibraryError> {
        self.run_import(move |library| async move { Ok(library.import_stored_book(parent_id, file_name, location).await?.book_id) }).await
    }
}

/// Direct books and audiobook archives share staging and storage access.
async fn download_external_reader(library: &LibraryResources, url: &str, audiobook: bool, progress: &(impl Fn(ImportProgress) + Sync)) -> Result<Box<dyn Read + Send>, LibraryError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let assets = &library.storage;
        let _root = assets.lock_root_shared().await;
        let root = assets.native_library_root();
        let staging_root = if client_platform_runtime::filesystem::is_document_path(root) { library.database.path().parent().ok_or("library database has no parent directory")? } else { root };
        let file = if audiobook { library_catalog::download_audiobook_file_with_progress(url, staging_root, progress).await? } else { library_catalog::download_file_with_progress(url, staging_root, progress).await? };
        // Unlink while the library root is pinned. The open file remains readable.
        Ok(Box::new(file.into_file()))
    }
    #[cfg(target_arch = "wasm32")]
    {
        if audiobook {
            let name = format!("assets/{}/book/catalog-download", library.id);
            Ok(Box::new(library_catalog::download_audiobook_reader_with_progress(url, &name, progress).await?))
        } else {
            Ok(Box::new(Cursor::new(library_catalog::download_remote_book(url, progress).await?)))
        }
    }
}
