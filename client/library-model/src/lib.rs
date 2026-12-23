//! Portable library values and validation rules.
//!
//! This crate deliberately has no filesystem, synchronization, networking, UI,
//! or runtime dependencies.
//!
//! Its book vocabulary re-export is `BookTocEntry`, defined once in
//! `book-model` and passed through here so existing paths keep working.
//! A crate that needs any other part of a book's vocabulary depends
//! on `book-model`, a taxonomy's on `subject-projection`: passing those
//! through here made every dependant look like it needed a library when
//! it needed a book, and hid which layer a type actually belongs to.

/// A configured library, whether local or synchronized.
pub type LibraryId = uuid::Uuid;
/// A directory within a library.
pub type DirId = uuid::Uuid;
/// A user-visible file name.
pub type FileName = String;
/// The canonical root directory. Generated directories never use the nil UUID.
pub const ROOT_DIR_ID: DirId = uuid::Uuid::nil();

mod placement;
pub use placement::{BookContent, BookPlacement, BookUploadIntent, CloudQuotaBook, CopiedFileContent, ObservedBookContent, PublishedStagedBook, RelativeBookPath, RelativeDirPath};


mod download;
mod hierarchy;
mod playback;
mod view;
pub use hierarchy::{BrowseHierarchy, BrowseHierarchyNode};

pub use download::{BookDownloadStatus, BrowserDownloadPhase, BrowserDownloadUpdate, DownloadProgress, DownloadState};
pub use playback::PlaybackMetadata;
pub use view::*;

pub use book_model::BookTocEntry;

mod folder_import;
pub use folder_import::{FailedFileReason, FolderImportEstimate};

mod annotation_export;
pub use annotation_export::*;
mod recurring_annotation;
pub use recurring_annotation::RecurringAnnotation;
mod reader_link;
pub use reader_link::ReaderLink;
mod notebook;
mod text_search;
pub use notebook::{NOTEBOOK_ANNOTATION_PAGE_SIZE, NotebookAnnotationPage, NotebookContents, NotebookQuery};
pub use text_search::{BookTextMatch, BookTextMatchPage};

pub use book_model::ReaderDestination;

pub mod filenames;
mod folder_management;
mod folder_names;
pub use filenames::portable_name_key;
pub use folder_management::{file_name_candidates, folder_name_candidates, numbered_file_name, numbered_folder_name, unique_file_name, unique_folder_name};
pub use folder_names::project_folder_name;
