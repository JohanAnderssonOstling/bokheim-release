//! Edition memberships and liberal sibling reads, bounded by work identity.
use crate::*;
use book_model::{BookCollection, BookMetadata, Scope, merge_collections};
use rusqlite::{OptionalExtension, params_from_iter};

pub(crate) const INDEX: super::Index = super::Index {
    suffix: ".collections.sqlite3",
    version: 3,
    name: "collections",
    tables: &[
        "SELECT edition_id,work_id,memberships FROM edition_collection LIMIT 0",
        "SELECT isbn13,edition_id FROM collection_isbn LIMIT 0",
        "SELECT work_id,memberships,first_publication_year FROM work_collection LIMIT 0",
        "SELECT kind,record_id,scheme,value FROM metadata_identifier LIMIT 0",
        "SELECT edition_id,language_key FROM edition_language LIMIT 0",
        "SELECT language_key,tag FROM language_tag LIMIT 0",
    ],
};

#[cfg(feature = "builder")]
pub(crate) const SCHEMA: &str = "
CREATE TABLE collection_import_setting(singleton INTEGER PRIMARY KEY CHECK(singleton=1),builder_version INTEGER NOT NULL,record_limit INTEGER,dump_date TEXT NOT NULL) STRICT;
CREATE TABLE collection_import_input(singleton INTEGER PRIMARY KEY CHECK(singleton=1),path TEXT NOT NULL,size_bytes INTEGER NOT NULL,modified_ms INTEGER NOT NULL) STRICT;
CREATE TABLE import_checkpoint(phase TEXT PRIMARY KEY,records_read INTEGER NOT NULL,completed INTEGER NOT NULL DEFAULT 0 CHECK(completed IN (0,1))) WITHOUT ROWID;
CREATE TABLE index_source(singleton INTEGER PRIMARY KEY CHECK(singleton=1),version INTEGER NOT NULL,source_bytes INTEGER NOT NULL,source_modified_ns TEXT NOT NULL) STRICT;
CREATE TABLE edition_collection(edition_id INTEGER PRIMARY KEY,work_id INTEGER,memberships TEXT NOT NULL) STRICT;
CREATE INDEX collection_work ON edition_collection(work_id,edition_id);
CREATE TABLE collection_isbn(isbn13 INTEGER NOT NULL,edition_id INTEGER NOT NULL,PRIMARY KEY(isbn13,edition_id)) WITHOUT ROWID;
CREATE TABLE collection_evidence_input(name TEXT PRIMARY KEY,path TEXT NOT NULL,size_bytes INTEGER NOT NULL,modified_ms INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE collection_name(series_key TEXT PRIMARY KEY,name TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE work_series(work_id INTEGER NOT NULL,series_key TEXT NOT NULL,position TEXT,raw TEXT NOT NULL,PRIMARY KEY(work_id,series_key)) WITHOUT ROWID;
CREATE TABLE work_collection(work_id INTEGER PRIMARY KEY,memberships TEXT NOT NULL,first_publication_year INTEGER) STRICT;
CREATE TABLE metadata_identifier(kind TEXT NOT NULL,record_id INTEGER NOT NULL,scheme TEXT NOT NULL,value TEXT NOT NULL,PRIMARY KEY(kind,record_id,scheme,value)) WITHOUT ROWID;
CREATE TABLE edition_language(edition_id INTEGER NOT NULL,language_key TEXT NOT NULL,PRIMARY KEY(edition_id,language_key)) WITHOUT ROWID;
CREATE TABLE language_tag(language_key TEXT PRIMARY KEY,tag TEXT NOT NULL) WITHOUT ROWID;
";

pub(crate) fn load(c: &Connection, isbns: &[String], edition_isbns: &[String], works: &BTreeSet<i64>) -> Result<BookMetadata, MetadataError> {
    let isbns = isbns.iter().filter_map(|s| Isbn13::parse(s)).collect::<BTreeSet<_>>();
    let edition_isbns = edition_isbns.iter().filter_map(|s| Isbn13::parse(s)).collect::<BTreeSet<_>>();
    let mut exact = BTreeSet::new();
    let mut editions = BTreeSet::new();
    let mut isbn_works = BTreeSet::new();
    if !isbns.is_empty() {
        let sql = format!("SELECT DISTINCT e.edition_id,e.work_id,i.isbn13 FROM collections.edition_collection e JOIN collections.collection_isbn i USING(edition_id) WHERE i.isbn13 IN ({})", sql_placeholders(isbns.len()));
        let mut statement = c.prepare_cached(&sql).map_err(error)?;
        for row in statement.query_map(params_from_iter(&isbns), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Isbn13>(2)?))).map_err(error)? {
            let (edition, work, isbn) = row.map_err(error)?;
            exact.insert(edition);
            if edition_isbns.contains(&isbn) {
                editions.insert(edition);
            }
            isbn_works.extend(work);
        }
    }
    let mut works = works.clone();
    // Both identity routes must agree before reading sibling editions.
    let conflict = isbn_works.len() > 1 || !works.is_empty() && !isbn_works.is_empty() && works != isbn_works;
    if conflict {
        works.clear();
    } else if isbn_works.len() == 1 {
        works.extend(isbn_works);
    }
    let mut metadata = if editions.len() == 1 && !conflict { super::bibliography::edition(c, *editions.first().unwrap())? } else { BookMetadata::default() };
    let mut memberships = Vec::new();
    for (column, ids) in [("edition_id", &exact), ("work_id", &works)] {
        for chunk in ids.iter().copied().collect::<Vec<_>>().chunks(500) {
            let sql = format!("SELECT memberships FROM collections.edition_collection WHERE {column} IN ({}) ORDER BY edition_id", sql_placeholders(chunk.len()));
            let mut statement = c.prepare_cached(&sql).map_err(error)?;
            for row in statement.query_map(params_from_iter(chunk), |r| r.get::<_, String>(0)).map_err(error)? {
                let values: Vec<BookCollection> = serde_json::from_str(&row.map_err(error)?).map_err(error)?;
                memberships.extend(values);
            }
        }
    }
    let mut years = BTreeSet::new();
    for work in works {
        metadata.identifiers.extend(super::bibliography::identifiers(c, work, Scope::Work)?);
        let value: Option<(String, Option<i32>)> = c.query_row("SELECT memberships,first_publication_year FROM collections.work_collection WHERE work_id=?1", [work], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(error)?;
        if let Some((raw, year)) = value {
            let values: Vec<BookCollection> = serde_json::from_str(&raw).map_err(error)?;
            memberships.extend(values);
            years.extend(year);
        }
    }
    metadata.collections = merge_collections(memberships);
    metadata.first_publication_year = (years.len() == 1).then(|| *years.first().unwrap());
    Ok(metadata)
}
