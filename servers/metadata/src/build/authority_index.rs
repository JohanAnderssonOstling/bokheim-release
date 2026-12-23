//! Build the independent LC/Wikidata title index. No ISBN answers are stored.
use super::*;
use crate::source::{authorities::INDEX, identity};

pub fn index_authorities(source: &Path) -> Result<serde_json::Value, MetadataError> {
    let started = Instant::now();
    let source = source.canonicalize().map_err(error)?;
    let before = identity(&source)?;
    let output = INDEX.path(&source);
    let publication = OutputFile::reserve(&output, "building")?;
    let resolver = Resolver::open(&source, None)?;
    let input = resolver.connection()?;
    let out = Connection::open(publication.path()).map_err(error)?;
    out.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
        CREATE TABLE index_source(singleton INTEGER PRIMARY KEY CHECK(singleton=1),version INTEGER NOT NULL,source_bytes INTEGER NOT NULL,source_modified_ns TEXT NOT NULL);
        CREATE TABLE authority_title(key TEXT NOT NULL,author_keys TEXT NOT NULL,source TEXT NOT NULL,control_number TEXT NOT NULL,codes BLOB NOT NULL,PRIMARY KEY(key,source,control_number)) WITHOUT ROWID;
        BEGIN;",
    )
    .map_err(error)?;
    build_authorities(&input, &out)?;
    if identity(&source)? != before {
        return Err(MetadataError::from("source changed while building authority index"));
    }
    out.execute("INSERT INTO index_source VALUES(1,?1,?2,?3)", params![INDEX.version, before.0, before.1]).map_err(error)?;
    out.execute_batch("COMMIT; ANALYZE main; PRAGMA main.optimize;").map_err(error)?;
    let bytes = publication.publish(out)?;
    Ok(serde_json::json!({"output":output,"bytes":bytes,"elapsed_seconds":started.elapsed().as_secs_f64()}))
}

fn put_authority(out: &Connection, m: metadata_contract::AuthoritySubjectMatch, keys: Vec<String>) -> Result<(), MetadataError> {
    let json = serde_json::to_vec(&m).map_err(error)?;
    let authors = serde_json::to_string(&m.authors).map_err(error)?;
    for key in keys {
        out.execute("INSERT OR IGNORE INTO authority_title VALUES(?1,?2,?3,?4,?5)", params![key, authors, m.provider_id, m.record_ids[0], json]).map_err(error)?;
    }
    Ok(())
}
fn build_authorities(source: &Connection, out: &Connection) -> Result<(), MetadataError> {
    use metadata_contract::matching::NormalizedTitle;
    use metadata_contract::{AuthoritySubjectMatch, ClassificationEvidence, ClassificationMethod, ClassificationProvider};
    if has_table(source, "lc_title")? {
        #[derive(Deserialize)]
        struct Record {
            title: String,
            main_title: String,
            authors: Vec<String>,
        }
        let mut q = source.prepare("SELECT lc_record_id,metadata FROM lc_record ORDER BY lc_record_id").map_err(error)?;
        for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(error)? {
            let (id, json) = row.map_err(error)?;
            let record: Record = serde_json::from_str(&json).map_err(error)?;
            let codes = source
                .prepare_cached("SELECT notation FROM lc_record_lcc WHERE lc_record_id=?1 ORDER BY notation")
                .map_err(error)?
                .query_map([&id], |r| r.get::<_, String>(0))
                .map_err(error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(error)?;
            let classifications = authority_codes(&codes, ClassificationMethod::TitleAuthor { provider: ClassificationProvider::LibraryOfCongress, record_id: id.clone() });
            if classifications.is_empty() {
                continue;
            }
            let keys = source.prepare_cached("SELECT title_key FROM lc_title WHERE lc_record_id=?1").map_err(error)?.query_map([&id], |r| r.get::<_, String>(0)).map_err(error)?.collect::<Result<Vec<_>, _>>().map_err(error)?;
            put_authority(out, AuthoritySubjectMatch { title: record.title, main_title: record.main_title, authors: record.authors, provider_id: "library_of_congress".into(), record_ids: vec![id], classifications }, keys)?;
        }
    }
    let mut q=source.prepare("SELECT b.edition_id,b.title,s.subtitle FROM edition_bibliography b LEFT JOIN edition_subtitle s USING(edition_id) WHERE b.edition_id<0 AND NOT EXISTS(SELECT 1 FROM edition_isbn i WHERE i.edition_id=b.edition_id) ORDER BY b.edition_id").map_err(error)?;
    for row in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))).map_err(error)? {
        let (id, title, subtitle) = row.map_err(error)?;
        let authors = source
            .prepare_cached("SELECT a.name FROM edition_author e JOIN author a USING(author_id) WHERE e.edition_id=?1 AND a.name IS NOT NULL ORDER BY e.position")
            .map_err(error)?
            .query_map([id], |r| r.get::<_, String>(0))
            .map_err(error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(error)?;
        let codes = source
            .prepare_cached("SELECT notation FROM edition_classification WHERE edition_id=?1 AND scheme=2 ORDER BY notation")
            .map_err(error)?
            .query_map([id], |r| r.get::<_, String>(0))
            .map_err(error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(error)?;
        let classifications = authority_codes(&codes, ClassificationMethod::TitleAuthor { provider: ClassificationProvider::Wikidata, record_id: format!("Q{}", -id) });
        if classifications.is_empty() {
            continue;
        }
        let full = subtitle.map(|s| format!("{title}: {s}")).unwrap_or_else(|| title.clone());
        let keys = NormalizedTitle::new(&full).lookup_keys();
        put_authority(out, AuthoritySubjectMatch { main_title: title, title: full, authors, provider_id: "wikidata".into(), record_ids: vec![format!("Q{}", -id)], classifications }, keys)?;
    }
    fn authority_codes(codes: &[String], method: ClassificationMethod) -> Vec<Classification> {
        codes
            .iter()
            .filter_map(|n| metadata_contract::classification_consensus_notation(ClassificationScheme::LibraryOfCongress, n))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|notation| Classification {
                scheme: ClassificationScheme::LibraryOfCongress,
                notation,
                source: EvidenceScope::Work,
                evidence: vec![ClassificationEvidence { method: method.clone(), isbn13: String::new(), open_library_work_id: String::new(), open_library_edition_id: String::new() }],
            })
            .collect()
    }
    Ok(())
}
