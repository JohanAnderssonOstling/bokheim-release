//! Read snapshots, write transactions, and pending sync state.
use crate::contributors::ContributorCache;
use crate::sync::SyncApplySql;
use crate::{Database, DatabaseError};
use content_address::BookId;
use rusqlite::{Connection, Transaction};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ops::Deref,
};
use sync_common::StateKey;
use library_model::DirId;

/// Facts exposed only after the transaction commits. File work means new intent.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommittedChange {
    Removed(BookId),
    #[cfg(target_arch = "wasm32")]
    UnreferencedFile(String),
    Contents,
    Annotations,
    Publication,
    FileBook(BookId),
    FileDirectory(DirId),
    Cover(BookId),
    SyncStatus,
}

pub(crate) type ProjectionChanges = BTreeMap<(String, StateKey, String), Option<BookId>>;

/// Canonical edits and their disposable projections share this transaction.
/// Dropping it rolls back SQLite and discards its pending projection changes.
pub(crate) struct WriteTransaction<'a> {
    transaction: Transaction<'a>,
    changes: RefCell<ProjectionChanges>,
    pub(crate) contributors: RefCell<ContributorCache>,
    report: RefCell<BTreeSet<CommittedChange>>,
}

impl<'a> WriteTransaction<'a> {
    pub(crate) fn new(connection: &'a Connection) -> Result<Self, DatabaseError> {
        let transaction = connection.unchecked_transaction()?;
        transaction.reserve_write_lock()?;
        Ok(Self { transaction, changes: RefCell::default(), contributors: RefCell::default(), report: RefCell::default() })
    }

    pub(crate) fn changed(&self, change: CommittedChange) {
        self.report.borrow_mut().insert(change);
    }

    pub(crate) fn mark_projection(&self, kind: &str, key: &StateKey, subkey: &str, book: Option<BookId>) {
        self.changes.borrow_mut().insert((kind.to_owned(), key.clone(), subkey.to_owned()), book);
    }

    pub(crate) fn mark_book(&self, book: BookId) {
        self.mark_projection("book_projection", &StateKey::Book(book), "", Some(book));
        self.changed(CommittedChange::Contents);
    }

    pub(crate) fn project(&self) -> Result<(), DatabaseError> {
        let mut changes = self.changes.borrow_mut();
        crate::projection::project(self, &changes)?;
        changes.clear();
        Ok(())
    }

    /// Optional writes keep their SQL and projection changes inside one savepoint.
    pub(crate) fn savepoint<T>(&self, operation: impl FnOnce(&Self) -> Result<T, DatabaseError>) -> Result<Result<T, DatabaseError>, DatabaseError> {
        self.project()?;
        let report = self.report.borrow().clone();
        self.execute_batch("SAVEPOINT optional_import")?;
        let result = operation(self).and_then(|value| {
            self.project()?;
            Ok(value)
        });
        if result.is_err() {
            self.execute_batch("ROLLBACK TO optional_import")?;
            self.changes.borrow_mut().clear();
            self.contributors.borrow_mut().clear();
            self.report.replace(report);
        }
        self.execute_batch("RELEASE optional_import")?;
        Ok(result)
    }

    pub(crate) fn commit(self) -> Result<BTreeSet<CommittedChange>, DatabaseError> {
        self.project()?;
        self.transaction.commit()?;
        Ok(self.report.into_inner())
    }
}

impl Deref for WriteTransaction<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.transaction
    }
}
impl Database {
    /// Share one read snapshot across related queries, including reads within
    /// an active transaction. Only the owner commits or rolls it back.
    pub fn with_read_snapshot<T>(&self, read: impl FnOnce() -> Result<T, DatabaseError>) -> Result<T, DatabaseError> {
        let snapshot = self.connection.is_autocommit().then(|| self.connection.unchecked_transaction()).transpose()?;
        let result = read()?;
        if let Some(snapshot) = snapshot {
            snapshot.commit()?;
        }
        Ok(result)
    }

    pub fn take_committed_changes(&self) -> BTreeSet<CommittedChange> {
        self.committed.take()
    }

    /// Reserve only main: BEGIN IMMEDIATE also involves the attached read-only
    /// taxonomy. Errors and panics drop the transaction without committing.
    pub(crate) fn write<T>(&self, operation: impl FnOnce(&WriteTransaction<'_>) -> Result<T, DatabaseError>) -> Result<T, DatabaseError> {
        let tx = WriteTransaction::new(&self.connection)?;
        let value = operation(&tx)?;
        self.committed.borrow_mut().extend(tx.commit()?);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Database {
        let db = Database::open(":memory:").unwrap();
        db.initialize_library().unwrap();
        db.connection.fixtures_create_transaction_probe().unwrap();
        db
    }

    #[test]
    fn write_boundary_commits_or_rolls_back_errors() {
        let db = database();
        db.write(|tx| {
            tx.fixtures_insert_transaction_probe()?;
            Ok(())
        })
        .unwrap();
        let failed: Result<(), _> = db.write(|tx| {
            tx.fixtures_insert_transaction_probe_3()?;
            Err(DatabaseError::from("injected error"))
        });
        assert!(failed.is_err());
        assert_eq!(db.connection.fixtures_read_transaction_probe_value(|r| r.get::<_, i64>(0)).unwrap(), 1);
        assert!(db.connection.is_autocommit());
    }

    #[test]
    fn reservation_blocks_other_main_writers_but_allows_wal_readers() {
        let path = std::env::temp_dir().join(format!("library-writer-{}.sqlite3", uuid::Uuid::new_v4()));
        let db = Database::open(&path).unwrap();
        db.initialize_library().unwrap();
        db.connection.fixtures_create_transaction_probe().unwrap();
        let other = rusqlite::Connection::open(&path).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        db.write(|_| {
            assert_eq!(other.fixtures_read_transaction_probe(|r| r.get::<_, i64>(0))?, 0);
            let error = other.fixtures_insert_transaction_probe().unwrap_err();
            assert!(matches!(error, rusqlite::Error::SqliteFailure(ref code, _) if code.code == rusqlite::ErrorCode::DatabaseBusy));
            Ok(())
        })
        .unwrap();
        other.fixtures_insert_transaction_probe_2().unwrap();
        drop(other);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
use crate::sql_fixtures::FixturesSql;
