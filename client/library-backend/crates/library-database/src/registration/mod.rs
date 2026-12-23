//! Register a verified book after its file operations are complete.

use crate::placements::{directory_relative_path, has_live_membership};
use crate::shared_sql::SharedSql;
use crate::sync::apply::registers::{has_canonical_value, record_local};
use crate::transactions::WriteTransaction;
use crate::transfer::{ReaderImportState, apply_reader_state};
use crate::{CommittedChange, Database, DatabaseError, SqlParam};
use book_inspection_contract::PdfSourceIdentity;
use book_model::{BookFormat, BookRecord};
use content_address::BookId;
use include_sqlite_sql::include_sql;
use library_model::{DirId, ObservedBookContent, PublishedStagedBook};
use library_replica::{BookAddition, BookLifecycleState, LibraryStateEntry};
use sync_common::StateKey;

include_sql!("src/registration/sql/book_registration.sql");

/// A verified book, prepared metadata and local file facts.
/// The caller completes all file operations before the database write.
#[derive(Clone, Debug)]
pub struct BookRegistration {
    pub source_identity: Option<PdfSourceIdentity>,
    pub content: ObservedBookContent,
    pub parent_id: DirId,
    pub format: BookFormat,
    pub book_id: BookId,
    pub size_bytes: u64,
    pub metadata: Option<BookAddition>,
    pub published: PublishedStagedBook,
}

impl Database {
    /// Apply reader state after the file and book have been registered.
    pub fn apply_import_reader_state(&self, book_id: BookId, reader: ReaderImportState) -> Result<Option<DatabaseError>, DatabaseError> {
        self.write(|tx| tx.savepoint(|tx| apply_reader_state(tx, book_id, reader)).map(Result::err))
    }

    /// Register a placed book and save catalog metadata before enrichment starts.
    pub fn register_book(&self, registration: BookRegistration, match_names: bool, catalog_record: Option<BookRecord>) -> Result<bool, DatabaseError> {
        let book_id = registration.book_id;
        self.write(|tx| {
            tx.shared_advance_scanner_sequence(|row| row.get::<_, i64>(0))?;
            let created = tx.register_book(registration, |book_id, metadata| tx.prepare_inspected_metadata(book_id, metadata, match_names))?;
            if let Some(record) = catalog_record {
                crate::enrichment::facts::record_catalog_answer(tx, &book_id, record)?;
            }
            Ok(created)
        })
    }
}

impl WriteTransaction<'_> {
    /// Register one book. Scans batch the same admission and file-record steps.
    pub(crate) fn register_book(&self, mut registration: BookRegistration, prepare: impl FnOnce(BookId, BookAddition) -> Result<BookAddition, DatabaseError>) -> Result<bool, DatabaseError> {
        self.pragma_update(None, "defer_foreign_keys", "ON")?;
        if directory_relative_path(self, &registration.parent_id)?.is_none() {
            return Err(DatabaseError::from(format!("library folder does not exist: {}", registration.parent_id)));
        }
        let created = !has_live_membership(self, &registration.parent_id, &registration.book_id)?;
        self.admit_book(&mut registration, prepare)?;
        let book_id = registration.book_id;
        self.record_book_files([registration].into_iter())?;
        self.changed(CommittedChange::Contents);
        self.changed(CommittedChange::FileBook(book_id));
        Ok(created)
    }

    /// Match contributors only when admission needs the inspected metadata.
    pub(crate) fn prepare_inspected_metadata(&self, book_id: BookId, mut addition: BookAddition, match_names: bool) -> Result<BookAddition, DatabaseError> {
        let added_at: i64 = self.ingestion_added_at(&book_id, &i64::try_from(addition.facts.added_at)?, |row| row.get(0))?;
        addition.facts.added_at = u64::try_from(added_at)?;
        addition.record.contributors = self.resolve_credits(&addition.record.contributors, match_names)?.into_iter().map(|(_, credit)| credit).collect();
        Ok(addition)
    }

    /// Register prepared shared facts and membership, regardless of their source.
    pub(crate) fn admit_book(&self, registration: &mut BookRegistration, prepare: impl FnOnce(BookId, BookAddition) -> Result<BookAddition, DatabaseError>) -> Result<(), DatabaseError> {
        let BookRegistration { content, parent_id, format, book_id, metadata, .. } = registration;
        if matches!(content, ObservedBookContent::Audiobook { .. }) && *format != BookFormat::Mp3Folder {
            return Err(DatabaseError::from("a recording fingerprint requires an MP3 audiobook"));
        }
        if !has_canonical_value(self, "book_add", &StateKey::Book(*book_id), "")? {
            let addition = metadata.take().ok_or_else(|| DatabaseError::from("book metadata is unavailable"))?;
            if addition.facts.format != *format {
                return Err(DatabaseError::from("book metadata format does not match the file"));
            }
            let addition = prepare(*book_id, addition)?;
            self.ingestion_ensure_book(book_id)?;
            record_local(self, LibraryStateEntry::BookAdd { book_id: *book_id, value: addition })?;
        }
        if let Some(inspected) = metadata.take() {
            crate::books::inspection::apply_file_collections(self, *book_id, inspected.record.metadata.book.collections)?;
        }
        record_local(self, LibraryStateEntry::BookLifecycle { book_id: *book_id, value: BookLifecycleState::Present })?;
        crate::projection::add_book_membership(self, parent_id, book_id)
    }

    /// Project admitted books together, then record their local files.
    pub(crate) fn record_book_files(&self, registrations: impl ExactSizeIterator<Item = BookRegistration>) -> Result<(), DatabaseError> {
        if registrations.len() == 0 {
            return Ok(());
        }
        self.project()?;
        for registration in registrations {
            self.record_book_file(registration)?;
        }
        Ok(())
    }

    /// Record local content and file facts after their membership rows exist.
    fn record_book_file(&self, registration: BookRegistration) -> Result<(), DatabaseError> {
        let BookRegistration { book_id, parent_id, source_identity, content, size_bytes, published, .. } = registration;
        #[cfg(target_arch = "wasm32")]
        if !published.relative_path.is_empty() {
            Database::record_browser_book_file(self, book_id, &published)?;
        }
        if self.execute("UPDATE book SET size_bytes=?2 WHERE content_hash=?1 AND size_bytes IS NULL AND ?2>0", (book_id, i64::try_from(size_bytes)?))? > 0 {
            self.changed(CommittedChange::Contents);
        }
        crate::content_identity::record_origin(self, book_id, source_identity)?;
        if let ObservedBookContent::Audiobook { content_hash: checksum, archive_checksum } = content {
            self.execute("INSERT OR IGNORE INTO local_audiobook_content(content_hash,book_id) VALUES(?1,?2)", rusqlite::params![checksum, book_id])?;
            if archive_checksum.is_none() {
                // A folder fingerprint does not prove any particular ZIP revision.
                self.execute("DELETE FROM local_file_content WHERE book_id=?1 AND dir_id=?2", rusqlite::params![book_id, parent_id.to_string()])?;
            }
        }
        let checksum = content.byte_checksum();
        if let Some(checksum) = checksum {
            crate::content_identity::observe_content(self, book_id, parent_id, checksum)?;
        }
        let revision = if published.published {
            crate::native::observations::Revision::Local { size: i64::try_from(size_bytes).map_err(|_| DatabaseError::from("book size exceeds SQLite range"))? }
        } else {
            crate::native::observations::Revision::Retained
        };
        crate::native::observations::record_file(self, &parent_id.to_string(), &book_id, &published, revision)?;
        if checksum.is_some() && crate::content_identity::expected_hash(self, book_id)?.is_none() {
            self.execute("UPDATE book_transfer SET upload_checksum=?2 WHERE content_hash=?1 AND upload_id IS NOT NULL", rusqlite::params![book_id, checksum])?;
        }
        self.shared_request_thumbnail(&book_id)?;
        Ok(())
    }
}

include_sqlite_sql::include_sql!("src/registration/sql/ingestion.sql");
