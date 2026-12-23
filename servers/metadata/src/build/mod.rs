//! Import the source catalogue and build its search indexes.

pub(crate) use self::openlibrary::{
    building_path, deserialize_key_references, deserialize_optional_description, deserialize_optional_string, deserialize_string_array, deserialize_work_author_references, dump_date, valid_dump_date, valid_open_library_description,
};
use crate::source::service::Resolver;
use crate::*;
use flate2::read::MultiGzDecoder;
use rayon::prelude::*;
use serde::de::DeserializeOwned;
use std::{
    fs::File,
    io::{BufRead, BufReader},
    sync::mpsc,
    thread,
};
const BUILDER_SCHEMA_VERSION: i64 = 13;
use crate::source::DESCRIPTION_SCHEMA_VERSION;
const DESCRIPTION_BUILDER_VERSION: i64 = 3;
const MAX_NOTATION_BYTES: usize = 256;
const OPEN_LIBRARY_CHECKPOINT_RECORDS: usize = 250_000;
const IMPORT_CACHE_KIB: usize = 1_048_576;
const DESCRIPTION_IMPORT_CACHE_KIB: usize = 131_072;
const PIPELINE_PARSE_RECORDS: usize = 25_000;
const PIPELINE_BUFFERED_BATCHES: usize = 1;

#[derive(Default, Deserialize)]
struct EditionRecord {
    key: String,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    subtitle: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    publish_date: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    publishers: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_key_references")]
    works: Vec<KeyReference>,
    #[serde(default, deserialize_with = "deserialize_key_references")]
    authors: Vec<KeyReference>,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    isbn_10: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    isbn_13: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    lc_classifications: Vec<String>,
}

#[derive(Default, Deserialize)]
struct WorkRecord {
    key: String,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    subtitle: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_description")]
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_work_author_references")]
    authors: Vec<KeyReference>,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    lc_classifications: Vec<String>,
}

#[derive(Default, Deserialize)]
struct DescriptionWorkRecord {
    key: String,
    #[serde(default, deserialize_with = "deserialize_optional_description")]
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    subjects: Vec<String>,
}

#[derive(Default, Deserialize)]
struct AuthorRecord {
    key: String,
    name: Option<String>,
    #[serde(default)]
    remote_ids: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
pub(crate) struct KeyReference {
    pub(crate) key: String,
}

pub(crate) mod authority_ingestion;
pub(crate) use crate::source::{enrichment, openlibrary, validate_source};
pub(crate) mod import;
pub(crate) mod output;
use output::OutputFile;
mod authority_index;
pub(crate) mod wikidata_books;
pub(crate) mod work_edition_index;
pub(crate) mod work_search_index;
pub use authority_index::index_authorities;
pub use work_edition_index::index_work_editions;
pub use work_search_index::index_work_search;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) fn read_connection(path: &Path) -> Result<Connection, MetadataError> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(error)
}
fn has_table(c: &Connection, table: &str) -> Result<bool, MetadataError> {
    c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)", [table], |r| r.get(0)).map_err(error)
}

/// Fold extracted Wikidata evidence into a copied current-schema dump before building indexes.
pub fn import_authorities(snapshot: &Path, evidence: &Path, target: &Path) -> Result<(), MetadataError> {
    crate::build::authority_ingestion::ingest_wikidata_authorities(&Resolver::open(snapshot, None)?, evidence, target)
}
