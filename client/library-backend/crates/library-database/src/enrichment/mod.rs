//! Thumbnail jobs and the metadata server's answers.

use crate::CommittedChange;
use crate::query_methods::{first_column, query_rows};
pub(crate) use crate::shared_sql::SharedSql;
use book_model::BookFormat;
// ---- enrichment ----
// Typed thumbnail-work queue operations.

pub(crate) use crate::{Database, DatabaseError};
pub(crate) use content_address::BookId;
pub(crate) use include_sqlite_sql::include_sql;

pub mod facts;
pub use facts::EnrichmentCandidate;

impl Database {
    /// The format of a placed book whose local thumbnail generation is pending.
    pub fn pending_thumbnail_format(&self, hash: BookId) -> Result<Option<BookFormat>, DatabaseError> {
        let format = first_column::<Option<i64>>(|read| self.connection.pending_thumbnail_format(&hash, read))?;
        format.map(|format| format.and_then(BookFormat::from_code).ok_or_else(|| DatabaseError::from("book format is missing"))).transpose()
    }

    /// Covers now stored here, whatever produced them.
    pub fn record_covers_ready(&self, hashes: &[BookId]) -> Result<(), DatabaseError> {
        let json = serde_json::to_string(hashes)?;
        self.write(|tx| {
            tx.shared_record_covers_ready(json.as_str())?;
            for hash in hashes {
                tx.changed(CommittedChange::Cover(*hash));
            }
            Ok(())
        })
    }

    /// Local generation found no cover in the book; providers are asked next.
    pub fn thumbnail_without_cover(&self, hash: &BookId) -> Result<(), DatabaseError> {
        self.connection.thumbnail_without_cover(hash)?;
        Ok(())
    }

    /// Ends cover work without a cover made here.
    pub fn discard_thumbnail_work(&self, hash: &BookId) -> Result<(), DatabaseError> {
        self.connection.shared_discard_thumbnail(hash)?;
        Ok(())
    }

    /// Queues cover work: an existing thumbnail is confirmed, otherwise one is made.
    pub fn shared_request_thumbnail(&self, hash: &BookId) -> Result<(), DatabaseError> {
        self.connection.shared_request_thumbnail(hash)?;
        Ok(())
    }

    /// Select pending artwork without waiting for file reconciliation.
    /// A missing source leaves its job pending for a later batch.
    pub fn pending_thumbnail_preparation(&self) -> Result<Vec<BookId>, DatabaseError> {
        Ok(query_rows(|read| self.connection.pending_thumbnail_preparation(read), |row| row.get(0))?)
    }

    /// Current thumbnail work state, if any row exists.
    pub fn thumbnail_work_state(&self, hash: &BookId) -> Result<Option<String>, DatabaseError> {
        Ok(first_column(|read| self.connection.thumbnail_work_state(hash, read))?)
    }
}

include_sql!("src/enrichment/sql/enrichment.sql");
