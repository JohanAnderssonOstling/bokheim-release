//! Resource-bearing backend for one concrete library.
//!
//! Hosts supply account capabilities and opening policy. This crate owns
//! library resources, synchronization, imports, book access, and workers.

pub use client_platform_runtime::executor;

pub use library_files::asset_store;
pub mod book;
pub use library::catalog;
pub mod client;
pub use book_model::{AgentId, Annotation, AnnotationAnchor, AnnotationStyle, AuthorId, BookFormat, EpubCfi, ReadProgress};
pub use client::LibraryClient;
pub use library::LibraryDownloadReview;
pub use library::{AudiobookBook, DocumentBook, DocumentFormat, PdfBook, PlaybackOpening, ReaderBook, ReaderOpening, ResolvedBook};
pub use library::{ImportOperation, ImportReport, ImportState};
pub mod database;
mod enrichment;
mod ingestion;
pub mod library;
mod placement;
mod replication;
mod transfers;

#[cfg(not(target_arch = "wasm32"))]
pub use crate::ingestion::reader_import::reader_import_summary;
#[cfg(not(target_arch = "wasm32"))]
pub use crate::ingestion::reader_import::{ImportMode as ReaderImportMode, ReaderBookCounts, ReaderGroup, ReaderImportOptions, ReaderImportSource, ReaderLibrarySummary};
pub use crate::ingestion::{ImportFailure, ImportFailureKind};
pub use account_client::Url;
pub use library_database::FailedFile;
pub type LibraryError = Box<dyn std::error::Error + Send + Sync>;
pub use library::{
    BookDownloadStatus, BookReader, BoxedBookReader, DirectoryImport, DirectoryImportFile, DirectoryImportReader, DirectoryImportReaderFuture, DownloadProgress, DownloadState, ImportSelection, ImportSource, LibraryBrowseData,
    LibrarySyncState, LibrarySyncStatus,
};

pub use content_address::BookId;
pub use library::subscriptions::LibraryUpdates;
pub use library_model::{DirId, LibraryBrowseQuery, LibraryId, LibraryUpdate, ROOT_DIR_ID};

pub use library::LibraryHandle;

pub use library_annotation_export::library_destination as annotation_export_destination;

pub use library::book::BookPreparationError;
