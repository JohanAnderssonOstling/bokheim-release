//! Builds the snapshot clients attach, and the files they download.
use crate::{covers::CoverAssets, curation};
use book_model::{AUTHOR_MARC_RELATOR_CODE, AuthorId, BookDetails, BookRecord, BookSubject, base_language, browse_text};
use metadata_contract::catalog::{SCHEMA, source_evidence, source_priority};
use metadata_contract::matching::author_match_keys;
use reqwest::Url;
use rusqlite::{Connection, OpenFlags, params, types::ValueRef};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use subject_projection::{CATALOG_CONCEPT_SOURCE, UNIFIED_PROJECTION_VERSION, UNIFIED_SYSTEM_ID, project_subject_codes, project_subject_concepts, unified_taxonomy_revision_id};

mod compression;

pub use metadata_contract::catalog::FORMAT_VERSION;
const PAGE_SIZE: u32 = 8192;

/// Adds transfer encodings without changing an immutable snapshot's bytes,
/// release ID, or signed digest.
pub fn compress_snapshot(path: &Path) -> Result<(), String> {
    let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|error| error.to_string())?;
    source.query_row("SELECT release_id,format_version FROM snapshot WHERE singleton=1", [], |_| Ok(())).map_err(|error| error.to_string())?;
    drop(source);
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    compression::write_sidecars(path, &bytes)
}

/// Publication is the only writer; this temporary lookup avoids retaining a
/// second copy of every description in a SQLite uniqueness index.
#[derive(Default)]
struct Descriptions {
    by_text: HashMap<String, i64>,
}

impl Descriptions {
    fn store(&mut self, db: &Connection, text: &str) -> Result<i64, String> {
        if let Some(id) = self.by_text.get(text) {
            return Ok(*id);
        }
        let encoded = description_storage::encode(ValueRef::Text(text.as_bytes())).map_err(|error| error.to_string())?;
        let id = db.prepare_cached("INSERT INTO description(text) VALUES(?1) RETURNING row_id").map_err(|error| error.to_string())?.query_row([encoded], |row| row.get(0)).map_err(|error| error.to_string())?;
        self.by_text.insert(text.to_owned(), id);
        Ok(id)
    }
}

fn key_bytes(key: &str) -> Result<Vec<u8>, String> {
    Ok(blake3::Hash::from_hex(key).map_err(|error| error.to_string())?.as_bytes().to_vec())
}

fn book_id(db: &Connection, key: &str) -> Result<i64, String> {
    db.query_row("SELECT row_id FROM book WHERE content_hash=?1", [key_bytes(key)?], |row| row.get(0)).map_err(|error| error.to_string())
}

fn source_id(db: &Connection, sources: &mut BTreeMap<String, i64>, name: &str) -> Result<i64, String> {
    if let Some(id) = sources.get(name) {
        return Ok(*id);
    }
    let id = sources.values().max().copied().unwrap_or(0) + 1;
    db.execute("INSERT INTO source(id,name) VALUES(?1,?2)", params![id, name]).map_err(|error| error.to_string())?;
    sources.insert(name.to_owned(), id);
    Ok(id)
}

fn store_evidence(db: &Connection, sources: &mut BTreeMap<String, i64>, source: &str, entry_id: i64, hosted: Option<&str>, external: Option<&str>, metadata: &str) -> Result<(), String> {
    let metadata = serde_json::from_str(metadata).map_err(|error| error.to_string())?;
    let evidence = source_evidence(source, &metadata)?;
    let id = source_id(db, sources, source)?;
    let hosted_id = hosted.map(|key| book_id(db, key)).transpose()?;
    let external_id = external.map(|key| book_id(db, key)).transpose()?;
    db.execute("INSERT INTO source_entry(source_id,entry_id,hosted_row_id,external_row_id) VALUES(?1,?2,?3,?4)", params![id, entry_id, hosted_id, external_id]).map_err(|error| error.to_string())?;
    for name in evidence.sources {
        let original = source_id(db, sources, &name)?;
        db.execute("INSERT OR IGNORE INTO source_entry_source(source_id,entry_id,original_source_id) VALUES(?1,?2,?3)", params![id, entry_id, original]).map_err(|error| error.to_string())?;
    }
    if evidence.external_audio {
        if let Some(key) = external {
            db.execute("UPDATE book SET format=16 WHERE row_id=?1 AND external=1 AND format=1", [book_id(db, key)?]).map_err(|error| error.to_string())?;
        }
    }
    if let (Some(duration), Some(book)) = (evidence.audiobook_duration_ms, external_id) {
        let duration = i64::try_from(duration).map_err(|error| error.to_string())?;
        db.execute("UPDATE book SET duration_ms=?2 WHERE row_id=?1 AND format IN(8,16)", params![book, duration]).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn store_metadata(db: &Connection, key: &str, metadata: &BookDetails) -> Result<(), String> {
    let key = book_id(db, key)?;
    let codes = project_subject_codes(&metadata.book.subjects);
    let concepts = project_subject_concepts(&codes).into_iter().map(|(_, concept)| concept).collect::<BTreeSet<_>>();
    // Source headings and their provenance stay in curation; the record
    // carries only concept references, labelled from the client taxonomy.
    let mut metadata = metadata.clone();
    metadata.book.subjects = concepts
        .iter()
        .map(|concept| {
            let code = format!("concept:{concept}");
            BookSubject::new(None, &code, CATALOG_CONCEPT_SOURCE, Some(UNIFIED_SYSTEM_ID.into()), Some(code.clone()))
        })
        .collect::<Result<_, _>>()
        .map_err(|error| error.to_string())?;
    db.execute("INSERT INTO book_metadata(book_row_id,metadata) VALUES(?1,?2)", params![key, metadata_contract::record_transport::encode_details_bytes(&metadata).map_err(|error| error.to_string())?]).map_err(|error| error.to_string())?;
    for language in &metadata.book.languages {
        db.prepare_cached("INSERT OR IGNORE INTO book_language(book_row_id,language) VALUES(?1,?2)").map_err(|error| error.to_string())?.execute(params![key, base_language(language.as_str())]).map_err(|error| error.to_string())?;
    }
    for concept in concepts {
        db.prepare_cached("INSERT OR IGNORE INTO book_concept(book_row_id,concept_id) VALUES(?1,?2)").map_err(|error| error.to_string())?.execute(params![key, concept]).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[derive(Default)]
struct Authors {
    by_identity: HashMap<AuthorId, AuthorId>,
    by_name: HashMap<String, AuthorId>,
}

impl Authors {
    /// Only author credits enter the catalog's author index.
    fn store(&mut self, db: &Connection, key: &str, record: &BookRecord) -> Result<(), String> {
        let key = book_id(db, key)?;
        for (position, credit) in record.authors().enumerate() {
            let keys = author_match_keys(credit.name());
            let id = self.by_identity.get(&credit.agent_id()).or_else(|| keys.iter().find_map(|key| self.by_name.get(key))).copied().unwrap_or(credit.agent_id());
            self.by_identity.insert(credit.agent_id(), id);
            for key in keys {
                self.by_name.entry(key).or_insert(id);
            }
            let author: i64 = db
                .prepare_cached("INSERT INTO author_identity(stable_id,name,is_provisional) VALUES(?1,?2,0) ON CONFLICT(stable_id) DO UPDATE SET name=min(name,excluded.name) RETURNING id")
                .map_err(|error| error.to_string())?
                .query_row(params![id.to_string(), credit.name()], |row| row.get(0))
                .map_err(|error| error.to_string())?;
            db.execute(
                "INSERT INTO book_contributor(book_row_id,position,author_identity_id,name,role) SELECT ?1,?2,?3,?4,?5 WHERE NOT EXISTS(SELECT 1 FROM book_contributor WHERE book_row_id=?1 AND author_identity_id=?3)",
                params![key, position as i64, author, credit.name(), &credit.role_code().0[..]],
            )
            .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

fn store_browse_fields(db: &Connection) -> Result<(), String> {
    db.execute("UPDATE book_contributor SET name=(SELECT name FROM author_identity WHERE id=author_identity_id)", []).map_err(|error| error.to_string())?;
    let mut books = db.prepare("SELECT row_id,title,subtitle FROM book").map_err(|error| error.to_string())?;
    let rows = books.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?))).map_err(|error| error.to_string())?;
    for row in rows {
        let (id, title, subtitle) = row.map_err(|error| error.to_string())?;
        let contributors = book_storage::contributors(db, id, AUTHOR_MARC_RELATOR_CODE, true).map_err(|error| error.to_string())?;
        let (author, search_title, search_author) = browse_text(Some(&title), subtitle.as_deref(), contributors.iter());
        let mut credits = db
            .prepare_cached(
                "SELECT source.name FROM book_source credit JOIN source ON source.id=credit.source_id WHERE credit.book_row_id=?1
            UNION SELECT source.name FROM book JOIN source ON source.id=book.source_id WHERE book.row_id=?1
            UNION SELECT source.name FROM source_entry entry JOIN source_entry_source credit USING(source_id,entry_id) JOIN source ON source.id=credit.original_source_id WHERE entry.hosted_row_id=?1 OR entry.external_row_id=?1",
            )
            .map_err(|error| error.to_string())?;
        let mut priority = source_priority("");
        for name in credits.query_map([id], |row| row.get::<_, String>(0)).map_err(|error| error.to_string())? {
            let name = name.map_err(|error| error.to_string())?;
            priority = priority.min(source_priority(if name == "gutenberg.org" { "loyalbooks.com" } else { &name }));
        }
        db.execute("UPDATE book SET author=?2,search_title=?3,search_author=?4,source_priority=?5 WHERE row_id=?1", params![id, author, search_title, search_author, priority]).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn finish_snapshot(db: &Connection) -> Result<(), String> {
    db.execute_batch("VACUUM").map_err(|error| error.to_string())
}

pub fn publish(dir: &Path, db: &Connection, out: &Path, release_id: u64) -> Result<(), String> {
    if release_id == 0 {
        return Err("RELEASE_ID must be a positive integer".into());
    }
    let path = out.join(format!("releases/{release_id}/catalog.sqlite3"));
    if path.exists() {
        return Err(format!("{} already exists; releases are immutable", path.display()));
    }
    std::fs::create_dir_all(out.join(format!("releases/{release_id}"))).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(out.join("books")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(out.join("covers")).map_err(|e| e.to_string())?;
    let books = curation::books(db)?;
    let snapshot = Connection::open_in_memory().map_err(|e| e.to_string())?;
    snapshot.pragma_update(None, "page_size", PAGE_SIZE).map_err(|e| e.to_string())?;
    snapshot.pragma_update(None, "temp_store", "MEMORY").map_err(|e| e.to_string())?;
    snapshot.set_prepared_statement_cache_capacity(128);
    snapshot.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    snapshot.execute("INSERT INTO snapshot VALUES(1,?1,?2)", params![FORMAT_VERSION, release_id as i64]).map_err(|e| e.to_string())?;
    snapshot.execute("INSERT INTO subject_projection VALUES(1,?1)", [format!("{}:{UNIFIED_PROJECTION_VERSION}", unified_taxonomy_revision_id())]).map_err(|e| e.to_string())?;
    snapshot.execute("INSERT INTO taxonomy_requirement VALUES(1,?1)", [i64::try_from(subject_projection::installed::selected_release().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?]).map_err(|e| e.to_string())?;
    let mut sources = BTreeMap::new();
    let mut authors = Authors::default();
    let mut descriptions = Descriptions::default();
    let mut total_file_bytes = 0;
    for (hash, record, book_sources) in &books {
        CoverAssets::new(dir, hash).publish(out)?;
        let file = format!("books/{hash}.epub");
        let (from, to) = (dir.join(&file), out.join(&file));
        if from.exists() && !to.exists() {
            // Content-addressed EPUBs are immutable; share their blocks
            // with local publication when both trees use one filesystem.
            std::fs::hard_link(&from, &to).or_else(|_| std::fs::copy(&from, &to).map(|_| ())).map_err(|e| format!("{}: {e}", from.display()))?;
        }
        let file_bytes = std::fs::metadata(dir.join(format!("books/{hash}.epub"))).map_err(|e| e.to_string())?.len();
        let description = descriptions.store(&snapshot, &record.description)?;
        snapshot
            .execute(
                "INSERT INTO book(content_hash,external,title,subtitle,description_id,year,size_bytes,format) VALUES(?1,0,?2,?3,?4,?5,?6,1)",
                params![key_bytes(hash)?, record.title, record.subtitle, description, record.book.year, file_bytes as i64],
            )
            .map_err(|e| e.to_string())?;
        authors.store(&snapshot, hash, record)?;
        store_metadata(&snapshot, hash, &record.metadata)?;
        for name in book_sources {
            let next = sources.len() as i64 + 1;
            let id = *sources.entry(name.clone()).or_insert(next);
            snapshot.execute("INSERT OR IGNORE INTO source(id,name) VALUES(?1,?2)", params![id, name]).map_err(|e| e.to_string())?;
            snapshot.execute("INSERT INTO book_source(book_row_id,source_id) VALUES(?1,?2)", params![book_id(&snapshot, hash)?, id]).map_err(|e| e.to_string())?;
        }
        total_file_bytes += file_bytes;
    }
    let mut links = db.prepare("SELECT entry_key,source,entry_url,title,subtitle,record,CASE WHEN format<>16 OR EXISTS(SELECT 1 FROM source_entry WHERE external_entry_key=external_book.entry_key AND json_extract(metadata,'$.audiobook_delivery')='external_download') THEN file_url END,format FROM external_book ORDER BY entry_key").map_err(|e| e.to_string())?;
    let rows = links
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, String>(5)?, row.get::<_, Option<String>>(6)?, row.get::<_, i64>(7)?))
        })
        .map_err(|e| e.to_string())?;
    let mut external_count = 0;
    for row in rows {
        let (key, source, url, title, subtitle, record, download_url, format) = row.map_err(|e| e.to_string())?;
        // Older crawlers and stored source evidence can still contain the
        // malformed Archive.org links. Correct the offered acquisition URL
        // independently of when its source page was ingested.
        let download_url = download_url
            .map(|raw| {
                let parsed = Url::parse(&raw).map_err(|e| e.to_string())?;
                crate::loyalbooks::canonical_archive_download(parsed).map(|url| url.to_string())
            })
            .transpose()?;
        let next = sources.len() as i64 + 1;
        let id = *sources.entry(source.clone()).or_insert(next);
        snapshot.execute("INSERT OR IGNORE INTO source(id,name) VALUES(?1,?2)", params![id, source]).map_err(|e| e.to_string())?;
        let mut record: BookRecord = serde_json::from_str(&record).map_err(|error| error.to_string())?;
        record.metadata.title = title.clone();
        record.metadata.subtitle = subtitle.clone();
        let description = descriptions.store(&snapshot, &record.description)?;
        snapshot
            .execute(
                "INSERT INTO book(content_hash,external,source_id,entry_url,title,subtitle,description_id,year,download_url,format) VALUES(?1,1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![key_bytes(&key)?, id, url, title, subtitle, description, record.book.year, download_url, format],
            )
            .map_err(|e| e.to_string())?;
        authors.store(&snapshot, &key, &record)?;
        store_metadata(&snapshot, &key, &record.metadata)?;
        // External identities address cover assets only, never hosted book files.
        CoverAssets::new(dir, &key).publish(out)?;
        external_count += 1;
    }
    // Native source identities and audit URLs stay in curation. Clients only
    // need a compact identity joining each ranking observation to its credits.
    let mut evidence = db.prepare("SELECT source,book_hash,external_entry_key,metadata FROM source_entry WHERE book_hash IS NOT NULL OR external_entry_key IS NOT NULL ORDER BY source,entry_id").map_err(|e| e.to_string())?;
    let rows = evidence.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, String>(3)?))).map_err(|e| e.to_string())?;
    for (index, row) in rows.enumerate() {
        let (source, book_hash, external_key, metadata) = row.map_err(|e| e.to_string())?;
        store_evidence(&snapshot, &mut sources, &source, index as i64 + 1, book_hash.as_deref(), external_key.as_deref(), &metadata)?;
    }
    store_browse_fields(&snapshot)?;
    finish_snapshot(&snapshot)?;
    let bytes = snapshot.serialize("main").map_err(|e| e.to_string())?.to_vec();
    drop(snapshot);
    // Assemble the database in memory and expose the release only after a
    // complete write. A failed write must not leave an immutable half-release.
    let temporary = path.with_extension("sqlite3.partial");
    std::fs::write(&temporary, &bytes).map_err(|error| error.to_string())?;
    if let Err(error) = compression::write_sidecars(&path, &bytes) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        compression::remove_sidecars(&path);
        return Err(error.to_string());
    }
    let size = bytes.len() as u64;
    eprintln!("{external_count} external catalog entries");
    eprintln!("{}: {} books, {} bytes ({} per book); {} bytes of books", path.display(), books.len(), size, size / books.len().max(1) as u64, total_file_bytes);
    // The manifest's catalog entry, for the release that publishes OUT_DIR at
    // the catalog origin.
    let origin = std::env::var("BOKHEIM_CATALOG_ORIGIN").unwrap_or_else(|_| "https://catalogs.bokheim.se".into());
    let sha256 = ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    let artifact = update_protocol::Artifact { url: format!("{origin}/releases/{release_id}/catalog.sqlite3"), bytes: size, sha256 };
    let release = update_protocol::CatalogRelease { release_id, format_version: FORMAT_VERSION, artifact };
    println!("{}", serde_json::to_string_pretty(&release).map_err(|e| e.to_string())?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use book_model::BookMetadata;

    #[test]
    fn complete_descriptions_preserve_every_byte_and_share_only_identical_text() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let mut descriptions = Descriptions::default();
        let values = ["", "\n", "雪と café\r\nShared line\n\n", "Another\nShared line\n", "Shared line", "Embedded\0NUL\n"];
        for value in values {
            let id = descriptions.store(&db, value).unwrap();
            assert_eq!(descriptions.store(&db, value).unwrap(), id);
            let restored = db.query_row("SELECT text FROM description WHERE row_id=?1", [id], |row| description_storage::decode(row.get_ref(0)?)).unwrap();
            assert_eq!(restored.as_bytes(), value.as_bytes());
        }
        let record_count: i64 = db.query_row("SELECT count(*) FROM description", [], |row| row.get(0)).unwrap();
        assert_eq!(record_count, values.len() as i64);
        let line_tables: i64 = db.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('description_record','description_line','description_line_order')", [], |row| row.get(0)).unwrap();
        assert_eq!(line_tables, 0);
    }

    pub(super) fn assert_no_subject_evidence(db: &Connection) {
        let tables: i64 = db.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('subject','book_subject','subject_source','subject_authority')", [], |row| row.get(0)).unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn stored_categories_keep_descendants_and_separate_branches_with_source_evidence() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        Descriptions::default().store(&db, "").unwrap();
        let key = "0".repeat(64);
        db.execute("INSERT INTO book(content_hash,external,title,description_id,format) VALUES(?1,0,'Example',1,1)", [key_bytes(&key).unwrap()]).unwrap();
        let metadata = BookMetadata {
            subjects: vec![
                BookSubject::new(None, "PZ3", "metadata:work", Some("lcc".into()), Some("PZ3".into())).unwrap(),
                BookSubject::new(None, "PR4550", "metadata:work", Some("lcc".into()), Some("PR4550".into())).unwrap(),
                BookSubject::new(None, "Mystery", "manual:subject", Some("unified".into()), Some("Literature / Genres / Mystery & Thrillers / Mystery & Detective".into())).unwrap(),
            ],
            ..Default::default()
        };
        store_metadata(&db, &key, &BookDetails { book: metadata, ..Default::default() }).unwrap();
        let ids = db.prepare("SELECT concept_id FROM book_concept ORDER BY concept_id").unwrap().query_map([], |r| r.get::<_, i64>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(ids, [3915, 4034]);
        assert_no_subject_evidence(&db);
        assert_eq!(metadata.subjects[0].code(), Some("PZ3"));
    }

    #[test]
    fn stored_categories_apply_curated_exclusions_before_omitting_raw_evidence() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        Descriptions::default().store(&db, "").unwrap();
        let key = "0".repeat(64);
        db.execute("INSERT INTO book(content_hash,external,title,description_id,format) VALUES(?1,0,'Example',1,1)", [key_bytes(&key).unwrap()]).unwrap();
        let metadata = BookMetadata {
            subjects: vec![
                BookSubject::new(None, "PR6003", "metadata:work", Some("lcc".into()), Some("PR6003".into())).unwrap(),
                BookSubject::new(None, "Satire", "manual:subject", Some("unified".into()), Some("Literature / Genres / Humorous Writing / Humorous Fiction / Satire".into())).unwrap(),
                BookSubject::new(None, "English", subject_projection::MANUAL_SUBJECT_EXCLUSION_SOURCE, Some("unified".into()), Some("Literature / By Language / English".into())).unwrap(),
                BookSubject::new(None, "Language", subject_projection::MANUAL_SUBJECT_EXCLUSION_SOURCE, Some("unified".into()), Some("Language".into())).unwrap(),
            ],
            ..Default::default()
        };
        store_metadata(&db, &key, &BookDetails { book: metadata, ..Default::default() }).unwrap();
        let ids = db.prepare("SELECT concept_id FROM book_concept ORDER BY concept_id").unwrap().query_map([], |row| row.get::<_, i64>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(ids, [4107, 4179]);
        assert_no_subject_evidence(&db);
        assert_eq!(metadata.subjects[0].code(), Some("PR6003"));
    }
    use crate::links::{Entry, store_entry};
    use book_model::{AUTHOR_MARC_RELATOR_CODE, BookDetails, BookFormat, BookRecord, BookSubject, BookTocEntry, Contributor, MarcRelatorCode};

    const EPUB: &[u8] = include_bytes!("../../../client/library-backend/crates/book-inspection/tests/fixtures/ocr-image-priority.epub");

    fn fixture(dir: &Path, db: &Connection) -> (String, BookRecord) {
        let hash = content_address::hash_reader(&mut EPUB).unwrap().to_hex();
        std::fs::write(dir.join(format!("books/{hash}.epub")), EPUB).unwrap();
        let record = BookRecord { metadata: BookDetails { title: "Curated title".into(), ..Default::default() }, description: "Curated description".into() };
        curation::set_record(db, &hash, &record).unwrap();
        curation::add_source(db, &hash, "test", "entry", None, None).unwrap();
        (hash, record)
    }

    #[test]
    fn publication_keeps_external_codes_in_curation_and_only_ids_in_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db = curation::open(dir.path()).unwrap();
        let (hash, mut record) = fixture(dir.path(), &db);
        record.book.subjects = vec![BookSubject::new(None, "English literature", "metadata:work", Some("lcc".into()), Some("PR4550".into())).unwrap()];
        curation::set_record(&db, &hash, &record).unwrap();
        let out = dir.path().join("published");
        publish(dir.path(), &db, &out, 1).unwrap();
        assert_eq!(curation::record(&db, &hash).unwrap().unwrap().book.subjects, record.book.subjects);
        let snapshot = Connection::open(out.join("releases/1/catalog.sqlite3")).unwrap();
        assert_no_subject_evidence(&snapshot);
        assert_eq!(snapshot.query_row("SELECT count(*) FROM book_concept", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn publication_indexes_only_authors_for_hosted_and_external_epubs() {
        let dir = tempfile::tempdir().unwrap();
        let db = curation::open(dir.path()).unwrap();
        let (hash, mut record) = fixture(dir.path(), &db);
        record.contributors = vec![
            Contributor::new("An Editor", MarcRelatorCode(*b"edt")).unwrap(),
            Contributor::new("An Author", AUTHOR_MARC_RELATOR_CODE).unwrap(),
            Contributor::new("A Translator", MarcRelatorCode(*b"trl")).unwrap(),
            Contributor::new("An Illustrator", MarcRelatorCode(*b"ill")).unwrap(),
            Contributor::new("A Contributor", MarcRelatorCode(*b"ctb")).unwrap(),
        ];
        curation::set_record(&db, &hash, &record).unwrap();
        for (entry_id, include_author) in [("with-author", true), ("without-author", false)] {
            let mut external = record.clone();
            if !include_author {
                external.contributors.retain(|credit| credit.role_code() != AUTHOR_MARC_RELATOR_CODE);
            }
            store_entry(
                &db,
                &Entry {
                    source: "test".into(),
                    entry_id: entry_id.into(),
                    entry_url: format!("https://source.example/{entry_id}"),
                    license: "source-only".into(),
                    record: external,
                    file_url: None,
                    format: BookFormat::Epub,
                    toc: Vec::new(),
                    source_evidence: None,
                    enriched: false,
                },
            )
            .unwrap();
        }
        let out = dir.path().join("published");
        publish(dir.path(), &db, &out, 1).unwrap();
        let snapshot = Connection::open(out.join("releases/1/catalog.sqlite3")).unwrap();
        let names = snapshot.prepare("SELECT name FROM author_identity").unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(names, ["An Author"]);
        let counts = snapshot
            .prepare("SELECT external,count(author_identity_id) FROM book LEFT JOIN book_contributor ON book.row_id=book_contributor.book_row_id GROUP BY book.row_id ORDER BY external,count(author_identity_id)")
            .unwrap()
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(counts, [(0, 1), (1, 0), (1, 1)]);
        assert_eq!(curation::record(&db, &hash).unwrap().unwrap().contributors, record.contributors);
    }

    #[test]
    fn publication_omits_navigation_and_preserves_curated_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let db = curation::open(dir.path()).unwrap();
        let (hash, record) = fixture(dir.path(), &db);
        let toc = vec![BookTocEntry { title: "Part one".into(), target: "text/part.xhtml".into(), children: vec![BookTocEntry { title: "Chapter one".into(), target: "text/part.xhtml#chapter-1".into(), children: Vec::new() }] }];
        curation::set_toc(&db, &hash, &toc).unwrap();
        let manifest = dir.path().join("links.json");
        let entry = serde_json::json!([{"source": "litteraturbanken.se", "entry_id": "lb-test", "entry_url": "https://litteraturbanken.se/book/info", "file_url": "https://litteraturbanken.se/book.epub", "license": "lb-assv", "format": "Epub", "record": record, "toc": toc}]);
        std::fs::write(&manifest, serde_json::to_vec(&entry).unwrap()).unwrap();
        crate::links::import(&db, &http_response::blocking_client_builder().build().unwrap(), &manifest, false).unwrap();
        curation::set_record(&db, &hash, &record).unwrap();
        let out = dir.path().join("published");
        publish(dir.path(), &db, &out, 1).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(dir.path().join(format!("books/{hash}.epub"))).unwrap().ino(), std::fs::metadata(out.join(format!("books/{hash}.epub"))).unwrap().ino());
        }
        let snapshot = Connection::open(out.join("releases/1/catalog.sqlite3")).unwrap();
        let (title, year, description): (String, Option<i32>, String) = snapshot
            .query_row("SELECT title,year,description.text FROM book JOIN description ON description.row_id=book.description_id WHERE content_hash=?1 AND external=0", [key_bytes(&hash).unwrap()], |row| {
                Ok((row.get(0)?, row.get(1)?, description_storage::decode(row.get_ref(2)?)?))
            })
            .unwrap();
        assert_eq!(title, record.title);
        assert_eq!(year, record.book.year);
        assert_eq!(description, record.description);
        assert_eq!(curation::toc(&db, &hash).unwrap(), toc);
        for table in ["book", "external_book"] {
            let count: i64 = snapshot.query_row("SELECT count(*) FROM pragma_table_info(?1) WHERE name='toc'", [table], |row| row.get(0)).unwrap();
            assert_eq!(count, 0);
        }
        let format: u32 = snapshot.query_row("SELECT format_version FROM snapshot", [], |row| row.get(0)).unwrap();
        assert_eq!(format, FORMAT_VERSION);
        let (url, title, description): (String, String, String) = snapshot.query_row("SELECT entry_url,title,description FROM external_book", [], |row| Ok((row.get(0)?, row.get(1)?, description_storage::decode(row.get_ref(2)?)?))).unwrap();
        assert_eq!(url, "https://litteraturbanken.se/book/info");
        let (format, download): (i64, Option<String>) = snapshot.query_row("SELECT format,download_url FROM external_book", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(format, BookFormat::Epub as i64);
        assert_eq!(download.as_deref(), Some("https://litteraturbanken.se/book.epub"));
        assert_eq!(title, record.title);
        assert_eq!(description, record.description);
        assert_eq!(std::fs::read_dir(out.join("books")).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(out.join("covers")).unwrap().count(), 0);
        assert!(publish(dir.path(), &db, &out, 1).unwrap_err().contains("immutable"));
    }

    #[test]
    fn failed_snapshot_write_can_be_retried_without_a_half_release() {
        let dir = tempfile::tempdir().unwrap();
        let db = curation::open(dir.path()).unwrap();
        fixture(dir.path(), &db);
        let out = dir.path().join("published");
        let blocked = out.join("releases/1/catalog.sqlite3.partial");
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(publish(dir.path(), &db, &out, 1).is_err());
        assert!(!out.join("releases/1/catalog.sqlite3").exists());
        std::fs::remove_dir(blocked).unwrap();
        publish(dir.path(), &db, &out, 1).unwrap();
        assert!(out.join("releases/1/catalog.sqlite3").exists());
    }

    #[test]
    fn publication_preserves_source_evidence_and_external_audio_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let db = curation::open(dir.path()).unwrap();
        let record = BookRecord { metadata: BookDetails { title: "Audio book".into(), ..Default::default() }, description: "Source description".into() };
        let page = "https://www.loyalbooks.com/book/book";
        let download = "https://archive.org/download/book/audio.zip";
        let key = store_entry(
            &db,
            &Entry {
                source: "loyalbooks.com".into(),
                entry_id: "book".into(),
                entry_url: page.into(),
                license: "source-declares-free".into(),
                record: record.clone(),
                file_url: Some("http://www.archive.org/download//book/audio.zip".into()),
                format: BookFormat::Mp3Folder,
                toc: Vec::new(),
                source_evidence: None,
                enriched: false,
            },
        )
        .unwrap();
        let metadata = r#"{"rating":5,"rating_count":2,"audiobook_delivery":"external_download","audiobook_duration_ms":27789000}"#;
        db.execute("INSERT INTO source_entry(source,entry_id,entry_url,external_entry_key,metadata) VALUES('loyalbooks.com','book',?1,?2,?3)", params![page, key, metadata]).unwrap();
        for size in ["cover"] {
            image::RgbImage::from_pixel(20, 30, image::Rgb([80, 100, 120])).save(dir.path().join(format!("covers/{key}.jpg"))).unwrap();
        }
        let out = dir.path().join("published");
        publish(dir.path(), &db, &out, 1).unwrap();
        let snapshot = Connection::open(out.join("releases/1/catalog.sqlite3")).unwrap();
        let (source, stored_page, stored_download, stored_title): (String, String, String, String) = snapshot.query_row("SELECT source.name,external_book.entry_url,external_book.download_url,external_book.title FROM source_entry JOIN source ON source.id=source_entry.source_id JOIN external_book ON external_book.row_id=source_entry.external_row_id", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).unwrap();
        assert_eq!(source, "loyalbooks.com");
        assert_eq!(stored_page, page);
        assert_eq!(stored_download, download);
        let format: i64 = snapshot.query_row("SELECT format FROM external_book", [], |row| row.get(0)).unwrap();
        assert_eq!(format, BookFormat::Mp3Folder as i64);
        assert_eq!(db.query_row("SELECT metadata FROM source_entry", [], |row| row.get::<_, String>(0)).unwrap(), metadata);
        let native: (String, String) = db.query_row("SELECT entry_id,entry_url FROM source_entry", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(native, ("book".into(), page.into()));
        assert_eq!(snapshot.query_row("SELECT typeof(entry_id) FROM source_entry", [], |row| row.get::<_, String>(0)).unwrap(), "integer");
        assert_eq!(snapshot.query_row("SELECT count(*) FROM pragma_table_info('source_entry') WHERE name='entry_url'", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
        let duration: i64 = snapshot.query_row("SELECT duration_ms FROM book WHERE external=1", [], |row| row.get(0)).unwrap();
        assert_eq!(duration, 27_789_000);
        for size in ["cover"] {
            let file = format!("covers/{key}.jpg");
            assert_eq!(std::fs::read(out.join(&file)).unwrap(), std::fs::read(dir.path().join(file)).unwrap());
        }
        assert_eq!(stored_title, record.title);
        assert_eq!(std::fs::read_dir(out.join("books")).unwrap().count(), 0);
    }

    #[test]
    fn audio_format_is_preserved_without_permission_to_offer_a_download() {
        let dir = tempfile::tempdir().unwrap();
        let db = curation::open(dir.path()).unwrap();
        let record = BookRecord { metadata: BookDetails { title: "Source-only audio".into(), ..Default::default() }, description: String::new() };
        store_entry(
            &db,
            &Entry {
                source: "source.example".into(),
                entry_id: "audio".into(),
                entry_url: "https://source.example/audio".into(),
                license: "source-only".into(),
                record,
                file_url: None,
                format: BookFormat::Mp3Folder,
                toc: Vec::new(),
                source_evidence: None,
                enriched: false,
            },
        )
        .unwrap();
        let out = dir.path().join("published");
        publish(dir.path(), &db, &out, 1).unwrap();
        let snapshot = Connection::open(out.join("releases/1/catalog.sqlite3")).unwrap();
        let (format, download): (i64, Option<String>) = snapshot.query_row("SELECT format,download_url FROM external_book", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(format, BookFormat::Mp3Folder as i64);
        assert!(download.is_none());
        assert_eq!(std::fs::read_dir(out.join("books")).unwrap().count(), 0);
    }
}
