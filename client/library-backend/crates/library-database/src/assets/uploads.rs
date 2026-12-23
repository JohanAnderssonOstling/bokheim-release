pub(crate) use super::TransfersSql;
use crate::query_methods::{query_last, query_rows};
pub(crate) use crate::*;
pub(crate) use content_address::BookId;
use library_model::{BookContent, BookUploadIntent, CloudQuotaBook, RelativeBookPath};

/// Current upload intent and validated candidate paths for one book.
#[derive(Clone, Debug)]
pub struct BookUploadSnapshot {
    pub intent: Option<BookUploadIntent>,
    pub paths: Vec<RelativeBookPath>,
    pub content: BookContent,
}

impl Database {
    /// Replace only an unchanged, never-published local upload. Canonical or
    /// recovered server revisions must never adopt arbitrary local edits.
    pub fn refresh_book_upload(&self, previous: BookUploadIntent, replacement: BookUploadIntent) -> Result<bool, DatabaseError> {
        let Some(checksum) = replacement.byte_checksum else { return Ok(false) };
        if previous.book_id != replacement.book_id || replacement.size_bytes == 0 {
            return Ok(false);
        }
        self.write(|tx| {
            let updated = tx.execute(
                "UPDATE book_transfer SET upload_id=(SELECT upload_seq+1 FROM sync_metadata WHERE singleton=1),
                    upload_size=?3,upload_checksum=?4
                 WHERE content_hash=?1 AND upload_id=?2 AND upload_size=?5 AND upload_checksum IS ?6 AND server_has_book=0
                   AND NOT EXISTS(SELECT 1 FROM book_content WHERE book_id=?1)
                   AND EXISTS(SELECT 1 FROM book WHERE content_hash=?1 AND deleted_at IS NULL AND origin_checksum IS NULL)",
                rusqlite::params![previous.book_id, previous.id, i64::try_from(replacement.size_bytes)?, replacement.byte_checksum, i64::try_from(previous.size_bytes)?, previous.byte_checksum],
            )?;
            if updated != 0 {
                crate::content_identity::record_alias(tx, previous.book_id, checksum)?;
            }
            Ok(updated != 0)
        })
    }

    pub fn book_upload_snapshot(&self, hash: &BookId) -> Result<BookUploadSnapshot, DatabaseError> {
        self.with_read_snapshot(|| {
            let intent = query_last(|read| self.connection.transfer_upload_snapshot_intent(hash, read), |row| Ok(BookUploadIntent { byte_checksum: row.get(2)?, id: row.get(0)?, book_id: *hash, size_bytes: row.get::<_, i64>(1)? as u64 }))?;
            let paths = crate::placements::book_paths_in(&self.connection, hash)?;
            let content = crate::content_identity::book_content(&self.connection, *hash)?;
            Ok(BookUploadSnapshot { intent, paths, content })
        })
    }

    /// Distinct local books, including books awaiting file replay.
    /// Remote presence lets the account avoid charging shared books twice.
    pub fn cloud_quota_books(&self) -> Result<Vec<CloudQuotaBook>, DatabaseError> {
        let mut query = self.connection.prepare_cached(
            "SELECT b.content_hash, COALESCE(c.size_bytes,MAX(bd.size_bytes),0), COALESCE(t.server_has_book,0), COALESCE(c.canonical_hash,b.origin_checksum,t.upload_checksum,MAX(f.byte_hash),CASE WHEN length(b.content_hash)=32 THEN b.content_hash END)
             FROM book b JOIN book_dir bd ON bd.book_row_id=b.row_id
             LEFT JOIN book_transfer t ON t.content_hash=b.content_hash
             LEFT JOIN book_content c ON c.book_id=b.content_hash
             LEFT JOIN local_file_content f ON f.book_id=b.content_hash AND f.dir_id=bd.dir_id AND bd.is_downloaded=1
             WHERE b.deleted_at IS NULL AND bd.deleted_at IS NULL AND (bd.is_downloaded=1 OR t.server_has_book)
             GROUP BY b.content_hash",
        )?;
        Ok(query
            .query_map([], |row| Ok(CloudQuotaBook { book_id: row.get(0)?, size_bytes: crate::sync::nonnegative_u64(row.get(1)?, 1, "book size")?, server_has_book: row.get(2)?, byte_checksum: row.get(3)? }))?
            .collect::<Result<_, _>>()?)
    }

    /// One page of upload intents. Sending verifies the selected source bytes.
    pub fn pending_book_uploads(&self, after: i64, limit: i64) -> Result<Vec<BookUploadIntent>, DatabaseError> {
        query_rows(|read| self.connection.transfer_pending_book_uploads(after, limit, read), |row| Ok(BookUploadIntent { byte_checksum: row.get(3)?, id: row.get(0)?, book_id: row.get(1)?, size_bytes: row.get::<_, i64>(2)? as u64 }))
            .map_err(Into::into)
    }

    /// One page of eligible covers by content hash.
    pub fn pending_cover_uploads(&self, after: Option<&BookId>, limit: i64) -> Result<Vec<BookId>, DatabaseError> {
        Ok(query_rows(|read| self.connection.transfer_pending_cover_uploads(after, limit, read), |row| row.get(0))?)
    }
}
