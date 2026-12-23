//! SQLite ownership and the persisted browse projection of a catalog snapshot.
use super::{CatalogBook, release};
use crate::{DatabaseError, attach_taxonomy, taxonomy_update};
use book_model::{BookFormat, BookRecord, BookSubject, normalize_search_text};
use content_address::ContentHash;
use description_storage::{Source as DescriptionSource, read as read_description};
use library_model::CardKey;
use rusqlite::{
    Connection, Error as SqlError, OptionalExtension, Row,
    backup::{Backup, StepResult},
    functions::FunctionFlags,
    params,
    types::Type,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use subject_projection::{CATALOG_CONCEPT_SOURCE, UNIFIED_SYSTEM_ID};

struct ActiveCatalog {
    connection: Connection,
    path: PathBuf,
}
static ACTIVE: OnceLock<Mutex<ActiveCatalog>> = OnceLock::new();
// One update owns staging through publication. Catalog reads use only ACTIVE.
pub(super) static UPDATES: Mutex<()> = Mutex::new(());
static EMPTY: Mutex<Option<Connection>> = Mutex::new(None);
const PROJECTION_VERSION: i64 = 24;
const SCHEMA: &str = metadata_contract::catalog::SCHEMA;

fn subject_from_row(row: &Row<'_>) -> rusqlite::Result<BookSubject> {
    let concept = row.get::<_, i64>(0)?;
    let code = format!("concept:{concept}");
    let label = row.get::<_, Option<String>>(1)?.unwrap_or_else(|| code.clone());
    BookSubject::new(None, label, CATALOG_CONCEPT_SOURCE, Some(UNIFIED_SYSTEM_ID.into()), Some(code)).map_err(|error| SqlError::FromSqlConversionFailure(0, Type::Integer, Box::new(error)))
}

/// Hold the catalog lock for selection, metadata and card loading together.
pub(crate) fn read<T>(query: impl FnOnce(&Connection) -> Result<T, DatabaseError>) -> Result<T, DatabaseError> {
    match ACTIVE.get() {
        Some(active) => {
            let database = active.lock().map_err(|_| DatabaseError::from("catalog database lock is poisoned"))?;
            let snapshot = database.connection.unchecked_transaction()?;
            let result = query(&snapshot)?;
            snapshot.commit()?;
            Ok(result)
        }
        None => {
            let mut empty = EMPTY.lock().map_err(|_| DatabaseError::from("catalog database lock is poisoned"))?;
            if empty.is_none() {
                let connection = Connection::open_in_memory()?;
                connection.execute_batch(SCHEMA)?;
                attach_taxonomy(&connection)?;
                configure_title_matching(&connection)?;
                *empty = Some(connection);
            }
            query(empty.as_ref().expect("empty catalog is initialized"))
        }
    }
}

fn configure_title_matching(connection: &Connection) -> Result<(), DatabaseError> {
    connection.create_scalar_function("normalize_search_text", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |context| Ok(normalize_search_text(&context.get::<String>(0)?)))?;
    Ok(())
}

fn activate_connection(connection: Connection, path: PathBuf) -> Result<(), DatabaseError> {
    configure_title_matching(&connection)?;
    connection.set_prepared_statement_cache_capacity(128);
    connection.pragma_update(None, "query_only", true)?;
    connection.pragma_update(None, "cache_size", -2048)?;
    ACTIVE.set(Mutex::new(ActiveCatalog { connection, path })).map_err(|_| DatabaseError::from("the catalog can only be activated once per process"))
}

/// Reads and indexes one catalog database; records and navigation have one
/// on-disk copy. Browse tables are rebuilt only for a changed schema or taxonomy.
/// An unreadable snapshot is reported; the caller fetches the current release.
pub fn activate_path(path: &Path) -> Result<Option<u64>, DatabaseError> {
    let _update = UPDATES.lock().map_err(|_| DatabaseError::from("catalog update lock is poisoned"))?;
    if ACTIVE.get().is_some() {
        return Err(DatabaseError::from("the catalog can only be activated once per process"));
    }
    let Some(mut connection) = open_existing_catalog(path)? else { return Ok(None) };
    if !compatible(&connection)? {
        return Ok(None);
    }
    let (release_id, format) = release(&connection)?;
    connection.pragma_update(None, "cache_size", -2048)?;
    attach_taxonomy(&connection)?;
    let revision = taxonomy_update::revision(&connection)?;
    let cached = connection
        .query_row("SELECT version,release_id,format_version,taxonomy_revision FROM catalog_browse_revision WHERE singleton=1", [], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? as u64, row.get::<_, u32>(2)?, row.get::<_, String>(3)?))
        })
        .optional();
    let current = matches!(cached, Ok(Some((version, source_release, source_format, ref taxonomy))) if version == PROJECTION_VERSION && source_release == release_id && source_format == format && *taxonomy == revision);
    if !current {
        let tx = connection.transaction()?;
        build_projection_in(&tx, &revision)?;
        tx.commit()?;
    }
    activate_connection(connection, path.to_owned())?;
    Ok(Some(release_id))
}

/// Catalog reads may first need rollback recovery. Detach a published hard link
/// before opening it writable, then let SQLite recover before probing its schema.
fn open_existing_catalog(path: &Path) -> Result<Option<Connection>, DatabaseError> {
    #[cfg(unix)]
    {
        if !path.try_exists()? {
            return Ok(None);
        }
        make_private(path)?;
    }
    crate::sqlite::open_existing_writable(path).map_err(Into::into)
}

/// Published snapshots can be hard-linked into the app-data directory. Detach
/// that link before adding local tables so published release bytes stay intact.
#[cfg(unix)]
fn make_private(path: &Path) -> Result<(), DatabaseError> {
    use std::os::unix::fs::MetadataExt;
    if std::fs::metadata(path)?.nlink() > 1 {
        let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        std::fs::copy(path, &temporary)?;
        std::fs::rename(&temporary, path)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_private(_path: &Path) -> Result<(), DatabaseError> {
    Ok(())
}

pub(super) fn store_snapshot(source: &mut Connection, path: &Path) -> Result<(), DatabaseError> {
    prepare_snapshot(source)?;

    if let Some(active) = ACTIVE.get() {
        let mut active = active.lock().map_err(|_| DatabaseError::from("catalog database lock is poisoned"))?;
        if active.path == path {
            let connection = &mut active.connection;
            connection.pragma_update(None, "query_only", false)?;
            let result = publish_snapshot(source, connection);
            let restore = connection.pragma_update(None, "query_only", true);
            restore?;
            return result;
        }
    }
    let mut destination = match open_existing_catalog(path) {
        Ok(Some(connection)) => connection,
        _ => Connection::open(path)?,
    };
    destination.pragma_update(None, "cache_size", -2048)?;
    publish_snapshot(source, &mut destination)
}

/// SQLite publishes the prepared pages as one transaction into the existing
/// file, so library connections that attached it also see the new snapshot.
/// Replacing pages avoids dropping old parent tables with live foreign-key
/// relationships, which can otherwise perform quadratic constraint work.
fn publish_snapshot(source: &Connection, destination: &mut Connection) -> Result<(), DatabaseError> {
    destination.flush_prepared_statement_cache();
    let backup = Backup::new(source, destination)?;
    match backup.step(-1)? {
        StepResult::Done => Ok(()),
        _ => Err(DatabaseError::from("catalog is busy; its update was not published")),
    }
}

/// Add browse tables to the staged database before publishing it to readers.
/// The signed manifest already verified the snapshot's bytes.
fn prepare_snapshot(source: &mut Connection) -> Result<(), DatabaseError> {
    if !compatible(source)? {
        return Err(DatabaseError::from("catalog requires a newer selected taxonomy"));
    }
    attach_taxonomy(source)?;
    let revision = taxonomy_update::revision(source)?;
    let tx = source.transaction()?;
    build_projection_in(&tx, &revision)?;
    tx.commit()?;
    source.execute_batch("VACUUM")?;
    Ok(())
}

/// Whether this process can use the snapshot: its format, and the runtime
/// taxonomy release it requires.
fn compatible(source: &Connection) -> Result<bool, DatabaseError> {
    if !metadata_contract::catalog::supported_format(release(source)?.1) {
        return Ok(false);
    }
    let required: i64 = source.query_row("SELECT minimum_release FROM taxonomy_requirement WHERE singleton=1", [], |r| r.get(0))?;
    Ok(required as u64 <= subject_projection::installed::selected_release()?)
}

pub(super) fn stage_snapshot(source: &Connection, path: &Path) -> Result<(), DatabaseError> {
    let incoming_release = release(source)?.0;
    let pending = path.with_extension("pending.sqlite3");
    if let Some(existing) = open_existing_catalog(&pending)?
        && release(&existing).ok().is_some_and(|(release_id, _)| release_id > incoming_release)
    {
        return Ok(());
    }
    publish_snapshot(source, &mut Connection::open(&pending)?)
}

fn remove_pending(path: &Path) -> Result<(), DatabaseError> {
    let pending = path.with_extension("pending.sqlite3");
    #[cfg(not(target_arch = "wasm32"))]
    if pending.exists() {
        std::fs::remove_file(&pending)?;
    }
    #[cfg(target_arch = "wasm32")]
    client_platform_web::web_storage::remove_reference_database(pending.to_str().ok_or_else(|| DatabaseError::from("catalog locator is not UTF-8"))?)?;
    Ok(())
}

/// An unreadable current snapshot is replaced like an older one.
pub(super) fn apply_pending(path: &Path) -> Result<bool, DatabaseError> {
    let Some(mut source) = open_existing_catalog(&path.with_extension("pending.sqlite3"))? else {
        return Ok(false);
    };
    if !compatible(&source)? {
        return Ok(false);
    }
    let installed = open_existing_catalog(path).ok().flatten().and_then(|current| release(&current).ok()).map_or(0, |(release_id, _)| release_id);
    let newer = installed < release(&source)?.0;
    if newer {
        store_snapshot(&mut source, path)?;
    }
    drop(source);
    if let Err(error) = remove_pending(path) {
        log::warn!("completed catalog cache cleanup will retry: {error}");
    }
    Ok(newer)
}

#[cfg(test)]
mod published_concept_tests {
    use super::*;

    #[test]
    fn compact_assignments_retain_identities_across_taxonomy_revisions() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE snapshot(singleton INTEGER PRIMARY KEY,format_version INTEGER,release_id INTEGER); INSERT INTO snapshot VALUES(1,16,1);
             CREATE TABLE book(row_id INTEGER PRIMARY KEY,content_hash BLOB); CREATE TABLE book_concept(book_row_id INTEGER,concept_id INTEGER); CREATE TABLE book_unified_concept(book_row_id INTEGER,concept_id INTEGER,mapper_version INTEGER,PRIMARY KEY(book_row_id,concept_id));
             INSERT INTO book VALUES(1,zeroblob(32)),(2,randomblob(32)); INSERT INTO book_concept VALUES(1,3915);",
        )
        .unwrap();
        attach_taxonomy(&db).unwrap();
        build_projection_in(&db, "selected").unwrap();
        assert_eq!(db.query_row("SELECT book_row_id,concept_id FROM book_unified_concept", [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))).unwrap(), (1, 3915));
    }
}

fn build_projection_in(db: &Connection, taxonomy_revision: &str) -> Result<(), DatabaseError> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS catalog_browse_revision(singleton INTEGER PRIMARY KEY CHECK(singleton=1),version INTEGER NOT NULL,release_id INTEGER NOT NULL,format_version INTEGER NOT NULL,taxonomy_revision TEXT NOT NULL) STRICT;
        DELETE FROM catalog_browse_revision; DELETE FROM book_unified_concept;",
    )?;
    let mut subjects = db.prepare(
        "SELECT assignment.concept_id,concept.preferred_label,assignment.book_row_id FROM book_concept assignment JOIN book ON book.row_id=assignment.book_row_id LEFT JOIN curated.concept ON concept.concept_id=assignment.concept_id",
    )?;
    let mut insert = db.prepare("INSERT OR IGNORE INTO book_unified_concept(book_row_id,concept_id,mapper_version) VALUES(?1,?2,0)")?;
    let mut resolved = HashMap::new();
    let mut rows = subjects.query([])?;
    while let Some(row) = rows.next()? {
        subject_from_row(row)?;
        let book = row.get::<_, i64>(2)?;
        let concept = row.get::<_, i64>(0)?;
        if let Some(concept) = *resolved.entry(concept).or_insert_with(|| subject_projection::resolve_concept_identity(concept)) {
            insert.execute(params![book, concept])?;
        }
    }
    let (release, format) = release(db)?;
    db.execute("INSERT INTO catalog_browse_revision VALUES(1,?1,?2,?3,?4)", params![PROJECTION_VERSION, i64::try_from(release)?, format, taxonomy_revision])?;
    Ok(())
}

/// Loads one catalog record. Chapters come from the added book's own files.
pub fn entry(key: CardKey) -> Result<Option<CatalogBook>, DatabaseError> {
    read(|db| load_entry(db, key))
}

pub(crate) fn load_entry(db: &Connection, key: CardKey) -> Result<Option<CatalogBook>, DatabaseError> {
    let found = db
        .query_row("SELECT row_id,external,format,description_id,download_url FROM book WHERE content_hash=?1", [&key.0[..]], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?, row.get::<_, i64>(2)?, row.get::<_, i64>(3)?, row.get::<_, Option<String>>(4)?))
        })
        .optional()?;
    let Some((id, external, format, description_id, download_url)) = found else { return Ok(None) };
    let file_format = BookFormat::from_code(format).ok_or_else(|| DatabaseError::from("catalog entry has an unsupported file format"))?;
    let metadata = book_storage::metadata(db, id)?.ok_or(SqlError::QueryReturnedNoRows)?;
    let description = read_description(db, DescriptionSource::Catalog, description_id)?.ok_or(SqlError::QueryReturnedNoRows)?;
    Ok(Some(CatalogBook {
        hash: (!external).then(|| ContentHash::from_bytes(key.0)),
        download_url: if external { download_url } else { None },
        key,
        file_format,
        record: BookRecord { metadata, description },
    }))
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use book_model::{BookDetails, BookMetadata, Contributor, Identifier, LanguageTag, Scheme, Scope};
    use uuid::Uuid;

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        attach_taxonomy(&db).unwrap();
        db.execute_batch("INSERT INTO snapshot VALUES(1,16,1); INSERT INTO source VALUES(1,'example.org'); INSERT INTO description VALUES(1,'Shared description');").unwrap();
        for index in 1..=2 {
            let key = CardKey([index as u8; 32]);
            let external = index == 2;
            let format = if external { BookFormat::Mp3Folder } else { BookFormat::Epub };
            db.execute(
                "INSERT INTO book(row_id,content_hash,external,title,subtitle,description_id,year,format,entry_url,download_url) VALUES(?1,?2,?3,?4,'Subtitle',1,1984,?5,'https://example.org/book','https://example.org/audio.zip')",
                params![index, &key.0[..], external, format!("Book {index}"), format as i64],
            )
            .unwrap();
            db.execute("UPDATE book SET search_title=?2,source_priority=0 WHERE row_id=?1", params![index, format!("book {index}")]).unwrap();
            for author in [2, 1] {
                let author_id = index * 10 + author;
                db.execute("INSERT INTO author_identity(id,stable_id,name) VALUES(?1,?2,?3)", params![author_id, Uuid::from_u128(author_id as u128).to_string(), format!("Writer {index}-{author}")]).unwrap();
                db.execute("INSERT INTO book_contributor(book_row_id,position,author_identity_id,name,role) VALUES(?1,?2,?3,?4,?5)", params![index, author, author_id, format!("Writer {index}-{author}"), &AUTHOR_MARC_RELATOR_CODE.0[..]])
                    .unwrap();
            }
            let metadata = BookDetails {
                title: format!("Book {index}"),
                subtitle: Some("Subtitle".into()),
                contributors: book_storage::contributors(&db, index, AUTHOR_MARC_RELATOR_CODE, true).unwrap(),
                book: BookMetadata {
                    year: Some(1984),
                    languages: ["en-US", "sv-SE"].map(|tag| LanguageTag::parse(tag).unwrap()).into(),
                    identifiers: vec![
                        Identifier::new("9780306406157", Scheme::Isbn, Scope::Book).unwrap(),
                        Identifier::new("42", Scheme::Other("local".into()), Scope::Edition).unwrap(),
                        Identifier::new("value", Scheme::Other("serial".into()), Scope::Work).unwrap(),
                    ],
                    subjects: vec![BookSubject::new(None, "Subject", CATALOG_CONCEPT_SOURCE, Some(UNIFIED_SYSTEM_ID.into()), Some("concept:3915".into())).unwrap()],
                    ..Default::default()
                },
            };
            db.execute("UPDATE book SET author=?2 WHERE row_id=?1", params![index, format!("Writer {index}-1, Writer {index}-2")]).unwrap();
            db.execute("INSERT INTO book_metadata VALUES(?1,?2)", params![index, metadata_contract::record_transport::encode_details_bytes(&metadata).unwrap()]).unwrap();
            db.execute("INSERT INTO book_concept VALUES(?1,3915)", [index]).unwrap();
        }
        db
    }

    #[test]
    fn catalog_records_preserve_metadata_order_and_nullable_source_urls() {
        let db = fixture();
        for index in 1..=2 {
            let key = CardKey([index; 32]);
            let book = load_entry(&db, key).unwrap().unwrap();
            let external = index == 2;
            assert_eq!(book.hash, (!external).then(|| ContentHash::from_bytes(key.0)));
            assert_eq!(book.record.title, format!("Book {index}"));
            assert_eq!(book.record.subtitle.as_deref(), Some("Subtitle"));
            assert_eq!(book.record.description, "Shared description");
            assert_eq!(book.record.contributors, [1, 2].map(|author| Contributor::with_id(Uuid::from_u128(u128::from(index) * 10 + author), format!("Writer {index}-{author}"), AUTHOR_MARC_RELATOR_CODE).unwrap()));
            assert_eq!(book.record.book.year, Some(1984));
            assert_eq!(
                book.record.book.identifiers,
                [
                    Identifier::new("9780306406157", Scheme::Isbn, Scope::Book).unwrap(),
                    Identifier::new("42", Scheme::Other("local".into()), Scope::Edition).unwrap(),
                    Identifier::new("value", Scheme::Other("serial".into()), Scope::Work).unwrap(),
                ]
            );
            assert_eq!(book.record.book.languages.iter().map(|language| language.as_str()).collect::<Vec<_>>(), ["en-US", "sv-SE"]);
            assert_eq!(book.record.book.subjects.len(), 1);
            assert_eq!(book.record.book.subjects[0].source(), CATALOG_CONCEPT_SOURCE);
            assert_eq!(book.record.book.subjects[0].code(), Some("concept:3915"));
            assert_eq!(book.file_format, if external { BookFormat::Mp3Folder } else { BookFormat::Epub });
        }
        assert!(load_entry(&db, CardKey([9; 32])).unwrap().is_none());
    }

    #[test]
    fn corrupt_catalog_metadata_is_rejected_and_cached_reads_can_recover() {
        for corruption in ["UPDATE book_metadata SET metadata=X'ff'", "UPDATE book_metadata SET metadata=NULL"] {
            let db = fixture();
            let original: Vec<u8> = db.query_row("SELECT metadata FROM book_metadata WHERE book_row_id=1", [], |row| row.get(0)).unwrap();
            db.execute_batch(corruption).unwrap();
            assert!(load_entry(&db, CardKey([1; 32])).is_err(), "{corruption}");
            db.execute("UPDATE book_metadata SET metadata=?1", [original]).unwrap();
            let book = load_entry(&db, CardKey([1; 32])).unwrap().unwrap();
            assert_eq!(book.record.title, "Book 1");
        }
    }
}
