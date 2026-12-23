//! SQLite queries, transactions, and projections for one library.
//!
//! `library-backend` owns connection access and submits complete library operations.

use crate::annotations::{IndexSql as AnnotationsIndexSql, TablesSql as AnnotationsTablesSql};
use crate::assets::TablesSql as AssetsTablesSql;
use crate::native::{IndexSql as NativeIndexSql, TablesSql as NativeTablesSql};
use crate::placements::{IndexSql as PlacementsIndexSql, TablesSql as PlacementsTablesSql};
use crate::query_methods::{first_column, parse_uuid_column, query_rows, text_column};
use crate::shared_sql::SharedSql;
use crate::sync::IndexSql as SyncIndexSql;
use book_model::BookFormat;
use content_address::BookId;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::error::Error;
#[macro_use]
mod query_methods;
mod annotation_export;
mod content_identity;
pub(crate) mod contributors;
pub(crate) mod purge;
pub mod shared_sql;
mod taxonomy_update;
mod transactions;
pub use transactions::CommittedChange;
pub mod transfer;

pub use taxonomy_update::TaxonomySnapshot;

pub const LIBRARY_SCHEMA_VERSION: i64 = 102;

pub use client_platform_runtime::executor;
pub use rusqlite;

#[cfg(target_arch = "wasm32")]
pub use client_platform_web::sqlite;
#[cfg(not(target_arch = "wasm32"))]
pub use device_sqlite as sqlite;

// Connection ownership for one concrete library session.
use std::fmt;
use std::path::{Path, PathBuf};

use include_sqlite_sql::include_sql;

/// Durable settings/status data captured in one database read snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibrarySyncDetails {
    pub has_unsynced_changes: bool,
    pub last_synced_at: Option<u64>,
}

pub type DatabaseError = Box<dyn Error + Send + Sync>;

/// Connection policy owned by the database crate: busy handler, pragmas,
/// sync functions, and the read-only taxonomy attach. Callers open a path
/// and get a configured connection; no external setup function is needed.
fn configure_library_connection(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    // A scan/import touches more statements than rusqlite's default cache can
    // hold. Keep its write and reconciliation statements hot between books.
    connection.set_prepared_statement_cache_capacity(128);
    text_search::register(connection)?;
    description_storage::register(connection)?;
    connection.busy_timeout(std::time::Duration::from_secs(30))?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    use rusqlite::functions::FunctionFlags;
    connection.create_scalar_function("normalize_search_text", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |context| Ok(book_model::normalize_search_text(&context.get::<String>(0)?)))?;
    connection.create_scalar_function("portable_name_key", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |context| Ok(context.get::<Option<String>>(0)?.map(|value| library_model::portable_name_key(&value))))?;
    attach_taxonomy(connection).map_err(rusqlite::Error::ToSqlConversionFailure)?;
    connection.pragma_update(Some("main"), "cache_size", -subject_projection::installed::PAGE_CACHE_KIB)?;
    Ok(())
}

fn attach_taxonomy(connection: &rusqlite::Connection) -> Result<(), DatabaseError> {
    let mut attached = false;
    connection.taxonomy_attached(|row| {
        attached = row.get(0)?;
        Ok(())
    })?;
    if !attached {
        let path = subject_projection::installed::path()?;
        let uri = subject_projection::installed::read_only_uri(&path)?;
        connection.taxonomy_attach(&uri)?;
    }
    // The immutable taxonomy is shared by all library and catalog connections.
    // Map its pages instead of retaining a private heap copy in each page cache.
    connection.pragma_update(Some("curated"), "cache_size", -subject_projection::installed::PAGE_CACHE_KIB)?;
    #[cfg(not(target_arch = "wasm32"))]
    connection.pragma_update(Some("curated"), "mmap_size", subject_projection::installed::READ_ONLY_MMAP_BYTES)?;
    Ok(())
}

pub struct Database {
    pub(crate) connection: rusqlite::Connection,
    path: PathBuf,
    committed: RefCell<BTreeSet<CommittedChange>>,
}

impl fmt::Debug for Database {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Database").finish_non_exhaustive()
    }
}

impl Database {
    /// Identify full storage without assuming that database and temporary files
    /// use the same drive. SQLite's VFS selects the temporary file location.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn full_scan_storage_path(&self, library_root: &Path) -> Option<PathBuf> {
        use rusqlite::ffi::{SQLITE_FCNTL_TEMPFILENAME, SQLITE_OK, sqlite3_file_control, sqlite3_free};
        use std::{
            ffi::{CStr, c_char},
            ptr,
        };

        let mut filename: *mut c_char = ptr::null_mut();
        // SAFETY: The connection is held for this call. This file control takes
        // a char** and returns a SQLite allocation that must use sqlite3_free.
        let result = unsafe { sqlite3_file_control(self.connection.handle(), c"main".as_ptr(), SQLITE_FCNTL_TEMPFILENAME, ptr::from_mut(&mut filename).cast()) };
        let temporary = if filename.is_null() {
            None
        } else {
            // SAFETY: A non-null result is a NUL-terminated SQLite allocation.
            let path = unsafe { CStr::from_ptr(filename) }.to_string_lossy().into_owned();
            unsafe { sqlite3_free(filename.cast()) };
            (result == SQLITE_OK).then(|| PathBuf::from(path).parent().map(Path::to_path_buf)).flatten()
        };
        [temporary, self.path.parent().map(Path::to_path_buf), Some(library_root.to_owned())].into_iter().flatten().find(|path| fs2::available_space(path).is_ok_and(|bytes| bytes == 0))
    }

    pub fn initialize_library(&self) -> Result<sync_common::ReplicaId, DatabaseError> {
        self.initialize_library_with_taxonomy(true)
    }

    /// Open a serving session without recomputing its subject projection.
    /// Its maintenance worker refreshes assignments after the UI is ready.
    pub fn initialize_library_deferred_taxonomy(&self) -> Result<sync_common::ReplicaId, DatabaseError> {
        self.initialize_library_with_taxonomy(false)
    }

    fn initialize_library_with_taxonomy(&self, refresh_taxonomy: bool) -> Result<sync_common::ReplicaId, DatabaseError> {
        // Database::open configured this connection before initialization.
        // Each committed schema and replica identity becomes visible with its
        // matching version; failed transactions roll back.
        let transaction = self.connection.unchecked_transaction()?;
        const VERSION: i64 = LIBRARY_SCHEMA_VERSION;
        let mut version: i64 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 99 {
            transaction.execute_batch(metadata_contract::METADATA_SCHEMA)?;
            transaction.execute_batch(
                "CREATE TABLE collection_inspection_pending(content_hash BLOB PRIMARY KEY REFERENCES book(content_hash) ON DELETE CASCADE) STRICT, WITHOUT ROWID;
                INSERT INTO collection_inspection_pending SELECT content_hash FROM book WHERE deleted_at IS NULL AND format IS NOT NULL;
                UPDATE book_transfer SET enrichment_retry_at=0;
                UPDATE local_scan_clock SET revision=revision+1,tree_revision=tree_revision+1 WHERE singleton=1;
                INSERT INTO local_scan_changed_book SELECT content_hash,revision FROM book CROSS JOIN local_scan_clock WHERE singleton=1 ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;",
            )?;
            transaction.pragma_update(None, "user_version", 100)?;
            version = 100;
        }
        if matches!(version, 100 | 101) {
            transaction.execute("UPDATE book_transfer SET enrichment_retry_at=0", [])?;
            transaction.pragma_update(None, "user_version", VERSION)?;
            version = VERSION;
        }
        if version == VERSION {
            let replica_id = transaction.initialization_replica_id(|row| parse_uuid_column(text_column(row, 0)?, 0))?;
            transaction.commit()?;
            if refresh_taxonomy {
                self.refresh_taxonomy_assignments()?;
            }
            return Ok(replica_id);
        }
        let empty: bool = transaction.query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%')", [], |row| row.get(0))?;
        if version != 0 || !empty {
            return Err(DatabaseError::from(format!("unsupported library schema version {version}; expected an empty library or version {VERSION}")));
        }
        // WAL persists in the database header. Establish it only for a new
        // local database, including libraries populated by import or sync.
        // SQLite requires changing journal mode outside a transaction.
        transaction.rollback()?;
        self.connection.pragma_update(Some("main"), "journal_mode", "WAL")?;
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute_batch(&format!("CREATE TABLE IF NOT EXISTS book({}{}", metadata_contract::BOOK_COLUMNS, include_str!("sync/sql/schema/tables.sql")))?;
        transaction.execute_batch(metadata_contract::METADATA_SCHEMA)?;
        transaction.execute_batch(include_str!("sync/sql/schema/contributor_names.sql"))?;
        transaction.execute_batch(include_str!("sync/sql/schema/mutation_issues.sql"))?;
        transaction.schema_native_tables()?;
        transaction.schema_placements_tables()?;
        transaction.schema_placements_views()?;
        transaction.schema_assets_tables()?;
        transaction.execute_batch(include_str!("content_identity.sql"))?;
        transaction.execute_batch(include_str!("audiobook_content.sql"))?;
        transaction.schema_assets_views()?;
        transaction.schema_annotations_tables()?;
        // Initial singleton rows and the root directory belong to a new library.
        transaction.initialization_seed_library()?;

        transaction.schema_sync_index()?;
        transaction.schema_native_index()?;
        transaction.schema_placements_index()?;
        transaction.execute_batch(include_str!("placements/sql/schema/path_indexes.sql"))?;
        transaction.schema_annotations_index()?;
        transaction.execute_batch(include_str!("sql/local_schema.sql"))?;
        transaction.execute_batch(include_str!("text_search/schema.sql"))?;
        let replica_id = sync_common::ReplicaId::new_v4();
        transaction.owner_set_replica_id(&replica_id.to_string())?;
        transaction.pragma_update(None, "user_version", VERSION)?;
        transaction.commit()?;
        if refresh_taxonomy {
            self.refresh_taxonomy_assignments()?;
        }
        Ok(replica_id)
    }

    /// Fails unless SQLite's quick check passes and every foreign key holds,
    /// then moves the write-ahead log into the database file.
    pub fn check_migrated(&self) -> Result<(), DatabaseError> {
        let integrity: String = self.connection.initialization_quick_check(|row| row.get(0))?;
        if integrity != "ok" {
            return Err(DatabaseError::from(integrity));
        }
        let violations: i64 = self.connection.initialization_foreign_key_violations(|row| row.get(0))?;
        if violations != 0 {
            return Err(DatabaseError::from("migrated library has invalid relationships"));
        }
        self.connection.initialization_checkpoint()?;
        Ok(())
    }

    pub fn stored_sync_status(&self) -> Result<LibrarySyncDetails, DatabaseError> {
        self.with_read_snapshot(|| {
            if !self.connection.owner_sync_initialized(|row| row.get(0))? {
                return Ok(LibrarySyncDetails::default());
            }
            let last_synced_at = first_column::<Option<i64>>(|read| self.connection.shared_owner_last_successful_sync_at(read))?.flatten().map(|value| sync::nonnegative_u64(value, 0, "last sync timestamp")).transpose()?;
            Ok(LibrarySyncDetails { has_unsynced_changes: self.connection.owner_has_unsynced_changes(|row| row.get(0))?, last_synced_at })
        })
    }

    /// `reset_remote` starts over against a new, empty server library: no
    /// book is on the server, every book uploads, and every record republishes.
    pub fn set_asset_storage_policy(&self, enabled: bool, reset_remote: bool) -> Result<(), DatabaseError> {
        use rusqlite::OptionalExtension;
        self.write(|transaction| {
            // A device library never talks to a server library.
            if reset_remote || !enabled {
                transaction.owner_clear_server_library_created()?;
            }
            if reset_remote {
                transaction.sync_begin_cursor_recovery()?;
                transaction.owner_reset_remote_books()?;
                let candidates = query_rows(|read| transaction.owner_cloud_storage_candidates(read), |row| Ok((row.get::<_, BookId>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?)))?;
                let mut folders = placements::FolderPaths::for_directories(transaction, candidates.iter().map(|(_, id, _)| id.as_str()))?;
                let mut queued = std::collections::HashSet::new();
                for (book_id, dir_id, size_bytes) in candidates {
                    if !queued.contains(&book_id) && folders.folder(&dir_id)?.is_some() {
                        transaction.owner_queue_book_upload(&book_id, size_bytes)?;
                        let checksum = content_identity::expected_hash(transaction, book_id)?
                            .or(transaction.query_row("SELECT byte_hash FROM local_file_content WHERE book_id=?1 AND dir_id=?2", rusqlite::params![book_id, dir_id], |row| row.get::<_, content_address::ContentHash>(0)).optional()?);
                        transaction.execute("UPDATE book_transfer SET upload_checksum=?2 WHERE content_hash=?1 AND upload_id IS NOT NULL", rusqlite::params![book_id, checksum])?;
                        queued.insert(book_id);
                    }
                }
                transaction.owner_refresh_book_uploads()?;
            }
            transaction.owner_cloud_storage_policy(enabled)?;
            Ok(())
        })
    }

    pub fn book_format(&self, hash: &BookId) -> Result<Option<BookFormat>, DatabaseError> {
        let format = first_column::<Option<i64>>(|read| self.connection.shared_book_format(hash, read))?;
        format.map(|format| format.and_then(BookFormat::from_code).ok_or_else(|| DatabaseError::from("book has no known format"))).transpose()
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, DatabaseError> {
        let path = path.as_ref().to_path_buf();
        let connection = device_sqlite::open(&path, None)?;
        configure_library_connection(&connection)?;
        Ok(Self { connection, path, committed: RefCell::default() })
    }

    /// Filesystem location of this library, so detached transfer drivers can
    /// open their own commit connection to the same file. SQLite serializes
    /// the writers; every commit replays guarded, idempotent writes.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

include_sql!("src/sql/owner.sql");

mod annotations;
pub mod assets;
pub(crate) mod books;
pub mod browse;
pub mod catalog;
pub mod enrichment;
pub mod native;
mod notebook;
pub(crate) mod placements;
mod projection;
mod registration;
mod stored_document;
pub(crate) mod sync;
pub mod sync_status;

pub use assets::*;
pub use books::inspection::{BookInspectionPlan, BookObservation, prepare_book_addition};
pub use browse::*;
pub use enrichment::*;
pub use native::*;
pub use placements::*;
pub use registration::*;
pub use sync::*;

#[cfg(test)]
extern crate self as library_database;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod bundled_taxonomy_tests {
    use super::configure_library_connection;
    use rusqlite::Connection;
    use std::path::Path;
    use std::sync::Barrier;
    use std::thread;

    #[test]
    fn connections_share_a_read_only_disk_taxonomy_with_bounded_caches() {
        let barrier = Barrier::new(8);
        thread::scope(|scope| {
            for _ in 0..8 {
                let barrier = &barrier;
                scope.spawn(move || {
                    let connection = Connection::open_in_memory().unwrap();
                    barrier.wait();
                    configure_library_connection(&connection).unwrap();
                    let expected = subject_projection::bundled::path().unwrap().canonicalize().unwrap();
                    let path: String = connection.query_row("SELECT file FROM pragma_database_list WHERE name='curated'", [], |row| row.get(0)).unwrap();
                    assert_eq!(Path::new(&path).canonicalize().unwrap(), expected);
                    let count: i64 = connection.query_row("SELECT count(*) FROM curated.concept", [], |row| row.get(0)).unwrap();
                    assert!(count > 0);
                    assert!(connection.execute("DELETE FROM curated.concept", []).is_err());
                    let cache: i64 = connection.pragma_query_value(Some("curated"), "cache_size", |row| row.get(0)).unwrap();
                    assert_eq!(cache, -512);
                });
            }
        });
    }
}

// These files need the owner's configured connection for in-memory fixtures.
#[cfg(test)]
#[path = "../tests/folder_facets_validation.rs"]
mod folder_facets_validation_tests;
#[cfg(test)]
#[path = "../tests/local_evict_guard.rs"]
mod local_evict_guard_tests;
#[cfg(test)]
#[path = "../tests/regressions.rs"]
mod regression_tests;

pub use books::audiobook::{AudiobookSql, chapters_from_navigation};
pub use books::toc::{TocSql, entry_title};

include_sqlite_sql::include_sql!("src/sql/initialization.sql");

#[cfg(test)]
mod sql_fixtures {
    use crate::SqlParam;
    include_sqlite_sql::include_sql!("tests/sql/fixtures.sql");
}

pub use query_methods::SqlParam;

pub mod text_search;
