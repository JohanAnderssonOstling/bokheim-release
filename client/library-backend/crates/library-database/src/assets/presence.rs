use super::TransfersSql;
use crate::*;
use content_address::BookId;

impl Database {
    /// Records that the server already holds this book's bytes.
    pub fn record_remote_book(&self, hash: &BookId) -> Result<(), DatabaseError> {
        self.connection.record_remote_book(hash)?;
        Ok(())
    }

    /// Forgets that the server holds this book's bytes, e.g. after a local edit.
    pub fn forget_remote_book(&self, hash: &BookId) -> Result<(), DatabaseError> {
        self.connection.forget_remote_book(hash)?;
        Ok(())
    }

    /// Whether this library's remote storage still holds one book.
    pub(crate) fn remote_book_available(&self, hash: &BookId) -> Result<bool, DatabaseError> {
        let sql = { "SELECT EXISTS(SELECT 1 FROM book_transfer WHERE content_hash=?1 AND server_has_book)" };
        Ok(self.connection.prepare_cached(sql)?.query_row([hash], |row| row.get(0))?)
    }
}
