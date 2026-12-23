//! Read-only source contracts shared by the server and data builders.
use crate::*;

pub(crate) mod bibliography;
pub(crate) mod collections;
pub(crate) mod descriptions;
pub(crate) mod editions;
pub(crate) mod evidence;
pub(crate) mod search;

pub(crate) fn configure_read_only(connection: &mut Connection) -> rusqlite::Result<()> {
    connection.execute_batch(&format!("PRAGMA query_only=ON; PRAGMA cache_size=-{READ_CACHE_KIB}; PRAGMA mmap_size={READ_MMAP_BYTES};"))
}

pub(crate) fn open_library_id(value: &str, suffix: char) -> Option<i64> {
    let digits = value
        .strip_prefix(if suffix == 'M' {
            "/books/OL"
        } else if suffix == 'W' {
            "/works/OL"
        } else if suffix == 'A' {
            "/authors/OL"
        } else {
            return None;
        })
        .or_else(|| value.strip_prefix("OL"))?
        .strip_suffix(suffix)?;
    digits.parse().ok()
}

pub(crate) fn authority_edition_id(value: &str) -> Option<i64> {
    value.strip_prefix("wikidata:Q").and_then(|q| q.parse::<i64>().ok()).filter(|q| *q > 0).map(|q| -q).or_else(|| open_library_id(value, 'M'))
}
pub(crate) fn authority_edition_key(id: i64) -> String {
    if id < 0 { format!("wikidata:Q{}", -id) } else { format!("OL{id}M") }
}

pub(crate) fn classification_similarity_keys(scheme: ClassificationScheme, notation: &str) -> Vec<String> {
    let system_id = match scheme {
        ClassificationScheme::LibraryOfCongress => subject_projection::LCC_SYSTEM_ID,
        ClassificationScheme::DeweyDecimal => return Vec::new(),
        ClassificationScheme::Bisac => subject_projection::BISAC_SYSTEM_ID,
    };
    subject_projection::unified_subject_similarity_keys(system_id, notation)
}

pub(crate) fn sql_placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count).collect::<Vec<_>>().join(",")
}

pub(crate) fn identity(source: &Path) -> Result<(i64, String), MetadataError> {
    let metadata = fs::metadata(source).map_err(error)?;
    Ok((i64::try_from(metadata.len()).map_err(error)?, metadata.modified().map_err(error)?.duration_since(UNIX_EPOCH).map_err(error)?.as_nanos().to_string()))
}

pub(crate) struct Index {
    pub suffix: &'static str,
    pub version: i64,
    pub name: &'static str,
    pub tables: &'static [&'static str],
}

impl Index {
    pub fn path(&self, source: &Path) -> PathBuf {
        let mut path = source.as_os_str().to_os_string();
        path.push(self.suffix);
        PathBuf::from(path)
    }

    pub fn existing(&self, source: &Path) -> Result<Option<PathBuf>, MetadataError> {
        let path = self.path(source);
        if !path.try_exists().map_err(error)? {
            return Ok(None);
        }
        let c = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(error)?;
        let (version, bytes, modified): (i64, i64, String) = c.query_row("SELECT version,source_bytes,source_modified_ns FROM index_source WHERE singleton=1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(error)?;
        if version != self.version || (bytes, modified) != identity(source)? {
            return Err(MetadataError::from(format!("{} index is stale; rebuild it from the configured work source", self.name)));
        }
        for table in self.tables {
            c.prepare(table).map_err(error)?;
        }
        Ok(Some(path))
    }

    pub fn require(&self, source: &Path) -> Result<PathBuf, MetadataError> {
        self.existing(source)?.ok_or_else(|| MetadataError::from(format!("{} index is required beside {}; build it before serving", self.name, source.display())))
    }
}

pub(crate) mod authorities;
pub(crate) mod batch;
pub(crate) mod enrichment;
pub(crate) mod identity;
pub(crate) mod loc_dump;
pub(crate) mod openlibrary;
pub(crate) mod providers;
pub(crate) mod service;
pub(crate) const MAX_DESCRIPTION_BYTES: usize = 16 * 1024;
pub(crate) const DESCRIPTION_SCHEMA_VERSION: i64 = 1;

pub(crate) fn has_lcc(answer: &RichIsbnMetadataResult) -> bool {
    answer.matches.iter().flat_map(|m| &m.classifications).any(|c| c.scheme == ClassificationScheme::LibraryOfCongress && metadata_contract::classification_consensus_notation(c.scheme, &c.notation).is_some())
}

pub(crate) fn validate_source(c: &Connection) -> Result<(), MetadataError> {
    let version: i64 = c.query_row("SELECT value FROM metadata_metric WHERE name='builder_schema_version'", [], |r| r.get(0)).map_err(error)?;
    if ![9, 10, 11, 12, 13].contains(&version) {
        return Err(MetadataError::from(format!("unsupported input builder schema {version}; reimport the dumps")));
    }
    c.prepare("SELECT b.book_year,s.subtitle,w.subtitle FROM edition_bibliography b LEFT JOIN edition_subtitle s USING(edition_id) LEFT JOIN edition e USING(edition_id) LEFT JOIN work_subtitle w USING(work_id) LIMIT 0").map_err(error)?;
    for sql in [
        "SELECT b.work_id,b.title,s.subtitle,b.normalized_title,s.normalized_title FROM work_bibliography b LEFT JOIN work_subtitle s USING(work_id) LIMIT 0",
        "SELECT w.work_id,a.name FROM work_author w JOIN author a USING(author_id) LIMIT 0",
        "SELECT work_id,scheme,notation FROM work_classification LIMIT 0",
    ] {
        c.prepare(sql).map_err(error)?;
    }
    Ok(())
}
