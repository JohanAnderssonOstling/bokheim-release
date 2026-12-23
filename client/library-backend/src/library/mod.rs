//! API and shared resources scoped to one concrete library.
//!
//! Resources and finite background operations live here. Concrete operations
//! live in the book, browse, downloads, import, storage, and sync modules.

pub(crate) use library_services::events;

// Shared infrastructure for every library operation.
mod background;
pub mod library_handle;
mod library_resources;
mod lifecycle;
pub(crate) mod requests;
pub mod subscriptions;

// Concrete library features.
pub(crate) mod book;
mod browse;
pub mod catalog;
mod downloads;
pub(crate) mod import;
mod storage;
mod sync;

#[cfg(not(target_arch = "wasm32"))]
pub use book_access::remote_file::AudioStreamControl;
pub use book_access::remote_file::RemoteFile;
pub use downloads::LibraryDownloadReview;
#[cfg(target_arch = "wasm32")]
#[path = "../browser_audiobook.rs"]
pub mod browser_audiobook;

pub use crate::book::{PlaybackLocation, PlaybackSource};
pub use crate::ingestion::{DirectoryImport, DirectoryImportFile, DirectoryImportReader, DirectoryImportReaderFuture, ImportSource};
pub use book::{AudiobookBook, DocumentBook, DocumentFormat, PdfBook, PlaybackOpening, ReaderBook, ReaderOpening, ResolvedBook};
pub use book_access::{BookReader, BoxedBookReader};
#[cfg(target_arch = "wasm32")]
pub use browser_audiobook::BrowserAudiobook;
pub use import::queue::ImportSelection;
pub use import::{ImportOperation, ImportReport, ImportState};
pub use library_database::LibraryBrowseData;
pub use library_database::sync_status::{LibrarySyncState, LibrarySyncStatus};
pub use library_handle::LibraryHandle;
pub use library_model::{BookDownloadStatus, DownloadProgress, DownloadState};
pub use library_resources::LibraryOpenOptions;
pub(crate) use library_resources::LibraryResources;
pub use remote_book_access::DirectPlayback;

#[cfg(target_arch = "wasm32")]
pub use book::web_reader;
