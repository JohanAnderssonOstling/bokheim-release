//! Shared description reads and agreement rules for catalogue sources.
use crate::*;
use rusqlite::{params_from_iter, ToSql};
pub(crate) const VERSION: i64 = 1;
#[cfg(feature = "builder")]
pub(crate) const SCHEMA: &str = "
CREATE TABLE description_import_setting(singleton INTEGER PRIMARY KEY CHECK(singleton=1),builder_version INTEGER NOT NULL,record_limit INTEGER,dump_date TEXT NOT NULL) STRICT;
CREATE TABLE description_import_input(singleton INTEGER PRIMARY KEY CHECK(singleton=1),path TEXT NOT NULL,size_bytes INTEGER NOT NULL,modified_ms INTEGER NOT NULL) STRICT;
CREATE TABLE import_checkpoint(phase TEXT PRIMARY KEY,records_read INTEGER NOT NULL,completed INTEGER NOT NULL DEFAULT 0 CHECK(completed IN (0,1))) WITHOUT ROWID;
CREATE TABLE index_source(singleton INTEGER PRIMARY KEY CHECK(singleton=1),version INTEGER NOT NULL,source_bytes INTEGER NOT NULL,source_modified_ns TEXT NOT NULL) STRICT;
CREATE TABLE edition_description(edition_id INTEGER PRIMARY KEY,description TEXT NOT NULL) STRICT;
CREATE TABLE edition_description_work(work_id INTEGER NOT NULL,edition_id INTEGER NOT NULL,PRIMARY KEY(work_id,edition_id)) WITHOUT ROWID;
CREATE TABLE edition_description_isbn(isbn13 INTEGER NOT NULL,edition_id INTEGER NOT NULL,PRIMARY KEY(isbn13,edition_id)) WITHOUT ROWID;
";

pub(crate) const INDEX: super::Index = super::Index {
    suffix: ".edition-descriptions.sqlite3",
    version: VERSION,
    name: "edition descriptions",
    tables: &["SELECT edition_id,description FROM edition_description LIMIT 0", "SELECT work_id,edition_id FROM edition_description_work LIMIT 0", "SELECT isbn13,edition_id FROM edition_description_isbn LIMIT 0"],
};

/// Keep the original text. Callers apply their source-specific trim rules.
pub(crate) fn unique<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let values = values.into_iter().collect::<BTreeSet<_>>();
    (values.len() == 1).then(|| (*values.first().expect("one description")).to_owned())
}

pub(crate) fn load(connection: &Connection, ids: &BTreeSet<i64>, table: &str, column: &str) -> Result<BTreeMap<i64, String>, MetadataError> {
    let mut descriptions = BTreeMap::new();
    for chunk in ids.iter().copied().collect::<Vec<_>>().chunks(500) {
        let sql = format!("SELECT {column},description FROM {table} WHERE {column} IN ({})", sql_placeholders(chunk.len()));
        let mut statement = connection.prepare(&sql).map_err(error)?;
        let rows = statement.query_map(params_from_iter(chunk.iter()), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))).map_err(error)?;
        for row in rows {
            let (id, description) = row.map_err(error)?;
            descriptions.insert(id, description);
        }
    }
    Ok(descriptions)
}

/// Verified main-catalogue works take precedence, then exact ISBNs, then siblings.
/// Conflicts at a higher priority must not select a lower-priority source.
pub(crate) fn description(c: &Connection, isbns: &[String], works: &BTreeSet<i64>) -> Result<Option<String>, MetadataError> {
    let descriptions = load(c, works, "main.work_description", "work_id")?.into_values().map(|text| text.trim().to_owned()).filter(|text| !text.is_empty()).collect::<BTreeSet<_>>();
    if !descriptions.is_empty() {
        return Ok(unique(descriptions.iter().map(String::as_str)));
    }
    let isbns = isbns.iter().filter_map(|isbn| Isbn13::parse(isbn)).collect::<BTreeSet<_>>();
    let values = select(c, &isbns, "edition_descriptions.edition_description_isbn i JOIN edition_descriptions.edition_description d USING(edition_id)", "i.isbn13")?;
    if !values.is_empty() {
        return Ok(unique(values.iter().map(String::as_str)));
    }
    let values = select(c, works, "edition_descriptions.edition_description_work e JOIN edition_descriptions.edition_description d USING(edition_id)", "e.work_id")?;
    Ok(unique(values.iter().map(String::as_str)))
}

fn select<T: ToSql>(c: &Connection, ids: &BTreeSet<T>, source: &str, column: &str) -> Result<Vec<String>, MetadataError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT DISTINCT trim(d.description) FROM {source} WHERE {column} IN ({}) AND trim(d.description)!='' LIMIT 2", sql_placeholders(ids.len()));
    let mut statement = c.prepare_cached(&sql).map_err(error)?;
    let values = statement.query_map(params_from_iter(ids), |r| r.get::<_, String>(0)).map_err(error)?.collect::<Result<Vec<_>, _>>().map_err(error)?;
    Ok(values)
}
