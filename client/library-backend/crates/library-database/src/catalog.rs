//! The catalog of hosted books and external source entries. The host stores the snapshot the signed update
//! manifest names and activates it once per process. A changed snapshot or
//! taxonomy rebuilds its browse projection one record at a time.
//! Browse queries read a persisted SQLite projection. Full records are assembled
//! only for a requested book. Chapters come from the added book's own files.
use crate::DatabaseError;
use book_model::{BookFormat, BookRecord};
use content_address::ContentHash;
use library_model::CardKey;
use rusqlite::Connection;
use std::path::Path;

mod storage;
pub(crate) use storage::read;
pub use storage::{activate_path, entry};

/// The latest catalog snapshot layout.
pub use metadata_contract::catalog::{FORMAT_VERSION, supported_format};

/// One catalog book, as adding it to a library needs it: the file to fetch
/// and the record the library keeps as its enrichment answer.
pub struct CatalogBook {
    pub hash: Option<ContentHash>,
    pub download_url: Option<String>,
    pub key: CardKey,
    /// Source media format, independent of hosting or download permissions.
    pub file_format: BookFormat,
    pub record: BookRecord,
}

/// A catalog may arrive before its required taxonomy. Retain it without changing live rows.
pub fn stage(image: &[u8], path: &Path, expected: (u64, u32)) -> Result<bool, DatabaseError> {
    let _update = storage::UPDATES.lock().map_err(|_| DatabaseError::from("catalog update lock is poisoned"))?;
    let mut source = Connection::open_in_memory()?;
    source.deserialize_read_exact("main", image, image.len(), true)?;
    if release(&source)? != expected {
        return Err(DatabaseError::from("catalog differs from the signed release"));
    }
    storage::stage_snapshot(&source, path)?;
    drop(source);
    storage::apply_pending(path)
}

pub fn apply_pending(path: &Path) -> Result<bool, DatabaseError> {
    let _update = storage::UPDATES.lock().map_err(|_| DatabaseError::from("catalog update lock is poisoned"))?;
    storage::apply_pending(path)
}

fn release(db: &Connection) -> rusqlite::Result<(u64, u32)> {
    db.query_row("SELECT release_id, format_version FROM snapshot WHERE singleton=1", [], |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)))
}
