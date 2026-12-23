//! Library browse pages, hierarchy projections, home, and authors.

use crate::DatabaseError;
use content_address::BookId;
use library_model::NotebookContents;
use std::{collections::HashMap, sync::Arc};
mod author_query;
mod books;
mod cards;
mod catalog;
mod collections;
pub(crate) mod facets;
pub(crate) mod options;
mod ordering;
pub(crate) mod result;
pub mod rows;
mod source;
use options::BrowseOptions;
use rows::{invalid_integer_column, parse_uuid_column};
pub(crate) mod home;
pub(crate) mod library;
mod tree;

use include_sqlite_sql::include_sql;

use library_model::{BrowseEntry, BrowseHierarchy, BrowseLocation, BrowseRow, LibraryBrowseQuery};

/// Library-owned browse page returned to any UI transport.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct LibraryBrowseData {
    pub entries: Arc<[BrowseEntry]>,
    pub path: Vec<library_model::BrowsePathSegment>,
    pub language_counts: Vec<library_model::LibraryLanguageCount>,
    pub format_counts: Vec<library_model::LibraryFormatCount>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub notebook: HashMap<BookId, NotebookContents>,
}

impl crate::Database {
    /// Complete packed navigation, without preparing or hydrating book cards.
    pub fn browse_hierarchy(&self, query: &LibraryBrowseQuery) -> Result<BrowseHierarchy, DatabaseError> {
        let mut options = BrowseOptions::from_query(query);
        options.search.clear();
        let root = query.location;
        if matches!(root, BrowseLocation::Catalog(_)) {
            crate::catalog::read(|catalog| self.with_read_snapshot(|| Ok(self.book_query(Some(catalog), &options)?.tree(root)?.hierarchy(&options))))
        } else {
            self.with_read_snapshot(|| Ok(self.book_query(None, &options)?.tree(root)?.hierarchy(&options)))
        }
    }
}

include_sql!("src/browse/sql/home.sql");
include_sql!("src/browse/sql/detail.sql");
include_sql!("src/browse/sql/counts.sql");
include_sql!("src/browse/sql/books.sql");

impl crate::Database {
    /// Books with a live placement, as the carousels display them.
    pub fn book_count(&self) -> Result<usize, DatabaseError> {
        let count = self.connection.count_all_books(|row| row.get::<_, i64>(0))?;
        usize::try_from(count).map_err(|_| DatabaseError::from("library book count must not be negative"))
    }
}

// Browse requests execute inside one database owner.
