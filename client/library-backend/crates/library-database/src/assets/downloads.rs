pub(crate) use super::TransfersSql;
use crate::CommittedChange;
#[cfg(target_arch = "wasm32")]
use crate::content_identity::freeze_content;
#[cfg(target_arch = "wasm32")]
use crate::shared_sql::SharedSql;
use crate::transactions::WriteTransaction;
pub(crate) use crate::*;
pub(crate) use content_address::BookId;
#[cfg(target_arch = "wasm32")]
use content_address::ContentHash;
#[cfg(not(target_arch = "wasm32"))]
use library_model::RelativeBookPath;
use rusqlite::OptionalExtension;

impl Database {
    /// A shared book object belongs to the identity, regardless of where its
    /// live placements moved while the bytes were being downloaded.
    #[cfg(target_arch = "wasm32")]
    pub fn complete_stored_book_download(&self, hash: BookId, checksum: ContentHash, size_bytes: u64, file: library_model::PublishedStagedBook) -> Result<(), DatabaseError> {
        self.write(|transaction| {
            let stored_size = i64::try_from(size_bytes)?;
            if transaction.transfer_mark_stored_book(&hash, stored_size)? == 0 {
                return Err(DatabaseError::from("book no longer has a live placement"));
            }
            Self::record_browser_book_file(transaction, hash, &file)?;
            freeze_content(transaction, hash, checksum, Some(size_bytes))?;
            transaction.transfer_observe_stored_book(&hash, &checksum)?;
            transaction.record_remote_book(&hash)?;
            transaction.shared_request_thumbnail(&hash)?;
            Ok(())
        })
    }

    #[cfg(target_arch = "wasm32")]
    pub fn browser_book_file(&self, book: BookId) -> Result<Option<String>, DatabaseError> {
        Ok(self.connection.query_row("SELECT physical_name FROM local_book_file WHERE book_id=?1", [book], |row| row.get(0)).optional()?)
    }

    #[cfg(target_arch = "wasm32")]
    pub fn browser_book_file_is_referenced(&self, physical: &str) -> Result<bool, DatabaseError> {
        Ok(self.connection.query_row("SELECT EXISTS(SELECT 1 FROM local_book_file WHERE physical_name=?1)", [physical], |row| row.get(0))?)
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn record_browser_book_file(connection: &WriteTransaction<'_>, book: BookId, file: &library_model::PublishedStagedBook) -> Result<(), DatabaseError> {
        let previous = connection.query_row("SELECT physical_name FROM local_book_file WHERE book_id=?1", [book], |row| row.get::<_, String>(0)).optional()?;
        connection.execute(
            "INSERT INTO local_book_file VALUES(?1,?2,?3) ON CONFLICT(book_id) DO UPDATE SET physical_name=excluded.physical_name,byte_length=excluded.byte_length",
            rusqlite::params![book, file.relative_path, i64::try_from(file.physical_size_bytes.ok_or("browser book size is missing")?)?],
        )?;
        if let Some(previous) = previous.filter(|previous| previous != &file.relative_path) {
            connection.changed(CommittedChange::UnreferencedFile(previous));
        }
        Ok(())
    }

    pub fn is_book_downloaded(&self, hash: &BookId) -> Result<bool, DatabaseError> {
        Ok(self.connection.is_book_downloaded(hash, |row| row.get(0))?)
    }

    /// Check eligibility inside the transaction that records removal intent.
    pub fn check_local_book_eviction(&self, hash: &BookId) -> Result<bool, DatabaseError> {
        if !self.is_book_downloaded(hash)? {
            return Ok(false);
        }
        // Eviction keeps the entry but drops its bytes. Without a server copy
        // those bytes are the only copy, so refusing keeps the entry recoverable.
        if !self.remote_book_available(hash)? {
            return Err(DatabaseError::from("this book is only stored on this device; upload it before removing the download"));
        }
        Ok(true)
    }

    pub fn evict_local_book(&self, hash: &BookId) -> Result<bool, DatabaseError> {
        self.write(|transaction| {
            if !self.check_local_book_eviction(hash)? {
                return Ok(false);
            }
            transaction.asset_clear_downloaded_placements(&(&hash))?;
            #[cfg(not(target_arch = "wasm32"))]
            transaction.execute("INSERT INTO local_book_cleanup VALUES(?1,0) ON CONFLICT(content_hash) DO UPDATE SET purge=0", [hash])?;
            #[cfg(target_arch = "wasm32")]
            transaction.finish_book_cleanup(*hash, false)?;
            transaction.changed(CommittedChange::Contents);
            transaction.changed(CommittedChange::Removed(*hash));
            transaction.changed(CommittedChange::FileBook(*hash));
            Ok(true)
        })
    }

    /// Durable cleanup is shared by explicit eviction and logical book purge.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn pending_book_cleanup(&self, books: Option<&[BookId]>) -> Result<Vec<BookId>, DatabaseError> {
        let books = books.map(serde_json::to_string).transpose()?;
        Ok(self
            .connection
            .prepare_cached("SELECT content_hash FROM local_book_cleanup WHERE ?1 IS NULL OR content_hash IN (SELECT unhex(value) FROM json_each(?1)) ORDER BY content_hash")?
            .query_map([books], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn book_cleanup_paths(&self, book: BookId) -> Result<Option<(bool, Vec<RelativeBookPath>)>, DatabaseError> {
        let purge: Option<bool> = self.connection.query_row("SELECT purge FROM local_book_cleanup WHERE content_hash=?1", [book], |row| row.get(0)).optional()?;
        let Some(purge) = purge else { return Ok(None) };
        let paths = crate::placements::book_paths_in(&self.connection, &book)?;
        Ok(Some((purge, paths)))
    }

    /// Recheck intent, detach prepared native files, and acknowledge in one transaction.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn complete_book_cleanup(&self, book: BookId, planned: (bool, Vec<RelativeBookPath>), detach: impl FnOnce() -> Result<(), DatabaseError>) -> Result<(), DatabaseError> {
        self.write(|tx| {
            if self.book_cleanup_paths(book)?.as_ref() != Some(&planned) {
                return Ok(());
            }
            detach()?;
            tx.finish_book_cleanup(book, planned.0)
        })
    }
}

impl WriteTransaction<'_> {
    pub(crate) fn finish_book_cleanup(&self, book: BookId, purge: bool) -> Result<(), DatabaseError> {
        #[cfg(target_arch = "wasm32")]
        if let Some(physical) = self.query_row("DELETE FROM local_book_file WHERE book_id=?1 RETURNING physical_name", [book], |row| row.get(0)).optional()? {
            self.changed(CommittedChange::UnreferencedFile(physical));
        }
        self.asset_clear_downloaded_placements(&(&book))?;
        self.asset_clear_book_paths(&(&book))?;
        if purge {
            self.execute("UPDATE book_dir SET file_name=NULL WHERE book_row_id=(SELECT row_id FROM book WHERE content_hash=?1)", [book])?;
            self.execute("DELETE FROM local_content_alias WHERE book_id=?1", [book])?;
            self.execute("DELETE FROM local_audiobook_content WHERE book_id=?1", [book])?;
        }
        self.execute("DELETE FROM local_book_cleanup WHERE content_hash=?1", [book])?;
        self.changed(CommittedChange::Contents);
        Ok(())
    }
}
