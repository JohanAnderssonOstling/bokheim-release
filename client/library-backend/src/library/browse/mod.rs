//! Library browsing, details, and text search.

use crate::executor::BackendFuture;
use crate::library::LibraryHandle;
use crate::{BookId, LibraryBrowseData};
use library_database::DatabaseError;
use library_model::{BookCardRow, BookDetail, BookSource, BrowseHierarchy, BrowseLocation, LibraryBrowseQuery, LibraryFolderDestination, LibraryLanguageCount};

pub(super) mod text_search;

impl LibraryHandle {
    pub async fn catalog_selection_books(&self, queries: Vec<LibraryBrowseQuery>) -> Result<Vec<BookCardRow>, DatabaseError> {
        self.database().query(move |database| database.catalog_selection_books(&queries)).await
    }

    pub async fn browse_hierarchy(&self, query: LibraryBrowseQuery) -> Result<BrowseHierarchy, DatabaseError> {
        self.database().query(move |database| database.browse_hierarchy(&query)).await
    }

    /// Library files that could not be imported, by path.
    pub async fn failed_files(&self) -> Result<Vec<crate::FailedFile>, DatabaseError> {
        self.database()
            .query(|database| {
                let mut files = database.failed_files()?.into_values().collect::<Vec<_>>();
                files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
                Ok(files)
            })
            .await
    }

    pub async fn book_count(&self) -> Result<usize, DatabaseError> {
        self.database().query(|database| database.book_count()).await
    }

    pub async fn library_language_counts(&self) -> Result<Vec<LibraryLanguageCount>, DatabaseError> {
        self.database().query(|database| database.library_language_counts()).await
    }

    pub async fn folder_destinations(&self) -> Result<Vec<LibraryFolderDestination>, DatabaseError> {
        self.database().query(|database| database.folder_destinations()).await
    }

    /// Server-only books cannot open while signed out, so only local books are shown.
    pub async fn browse(&self, query: LibraryBrowseQuery) -> Result<LibraryBrowseData, DatabaseError> {
        if let BrowseLocation::RemoteCatalog(location) = query.location {
            return self.browse_remote_catalog(location).await;
        }
        let signed_in = matches!(self.owner.resources.account.current(), Ok(Some(_)));
        self.database().query(move |database| if signed_in { database.browse(&query) } else { database.browse_local(&query) }).await
    }

    pub async fn book_detail(&self, book_id: BookId) -> Result<BookDetail, DatabaseError> {
        self.database().query(move |database| database.browse_book_detail(&book_id)).await
    }

    /// Submit the lookup to storage without blocking the UI.
    pub fn book_source_detail(&self, source: BookSource) -> impl BackendFuture<Result<BookDetail, DatabaseError>> + use<> {
        let library = self.clone();
        async move {
            if let BookSource::ExternalCatalog { entry, .. } = source {
                if let Some(book) = crate::executor::with_io_context(library_catalog::remote::book(entry)).await? {
                    return Ok(book.detail());
                }
            }
            library
                .database()
                .query(move |database| match source {
                    BookSource::Library { book_id } | BookSource::Catalog { book_id } => database.browse_book_detail(&book_id),
                    BookSource::ExternalCatalog { entry, .. } => database.external_catalog_detail(entry),
                })
                .await
        }
    }
}
