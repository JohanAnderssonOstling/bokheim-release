//! Catalog source operations shared by browsing, details, and imports.
use crate::{executor, BookId, LibraryClient, LibraryError};
use library_catalog::remote;
use library_model::{BookSource, BrowseEntry, CardKey};
pub use remote::SavedCatalog;

pub async fn saved() -> Result<Vec<SavedCatalog>, LibraryError> {
    executor::with_io_context(remote::saved()).await
}

pub async fn add(address: String) -> Result<SavedCatalog, LibraryError> {
    executor::with_io_context(remote::add(&address)).await
}

pub async fn remove(source: CardKey) -> Result<(), LibraryError> {
    executor::with_io_context(remote::remove(source)).await
}

impl LibraryClient {
    pub async fn browse_remote_catalog(&self, location: CardKey) -> Result<crate::LibraryBrowseData, LibraryError> {
        executor::with_io_context(async {
            let contents = remote::browse(location).await?;
            let mut entries = contents.iter().collect::<Vec<_>>();
            while let Some(entry) = entries.pop() {
                match entry {
                    BrowseEntry::Book(book) => {
                        let held = self.catalog_existing_book(book.source).await?.is_some();
                        self.owner.resources.events.set_catalog_book_held(book.key(), held);
                    }
                    BrowseEntry::Container(section) | BrowseEntry::Shelf(section) => entries.extend(section.entries.iter()),
                    BrowseEntry::Link(_) => {}
                }
            }
            Ok(crate::LibraryBrowseData { entries: contents.into(), ..Default::default() })
        })
        .await
    }

    /// Confirm the saved association still has a live library placement.
    pub async fn catalog_existing_book(&self, source: BookSource) -> Result<Option<BookId>, LibraryError> {
        if let BookSource::Library { book_id } = source {
            return Ok(Some(book_id));
        }
        executor::with_io_context(async {
            let saved = remote::imported(*self.id(), source.key()).await?;
            let known = match source {
                BookSource::Catalog { book_id } => Some(book_id),
                _ => None,
            };
            self.database()
                .query(move |db| {
                    for candidate in [saved, known].into_iter().flatten() {
                        if let Some(book) = db.catalog_library_book(candidate)? {
                            return Ok(Some(book));
                        }
                    }
                    Ok(None)
                })
                .await
        })
        .await
    }
}
