//! Build the immutable work search index.
use super::*;
use crate::source::{
    identity,
    search::{author_keys, hash_key, INDEX},
};

pub fn index_work_search(source: &Path) -> Result<serde_json::Value, MetadataError> {
    let started = Instant::now();
    let source = source.canonicalize().map_err(error)?;
    let output = INDEX.path(&source);
    if output.try_exists().map_err(error)? {
        return Err(MetadataError::from(format!("{} already exists; build from a new source or remove the obsolete index", output.display())));
    }
    let before = identity(&source)?;
    let publication = OutputFile::reserve(&output, "building")?;
    let temporary = publication.path();
    let input = super::read_connection(&source)?;
    super::validate_source(&input)?;
    input.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-16384;").map_err(error)?;
    let c = Connection::open(&temporary).map_err(error)?;
    c.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA temp_store=FILE; PRAGMA cache_size=-65536;
        CREATE TABLE index_source(singleton INTEGER PRIMARY KEY CHECK(singleton=1),version INTEGER NOT NULL,source_bytes INTEGER NOT NULL,source_modified_ns TEXT NOT NULL);
        CREATE TABLE author_key(author_id INTEGER NOT NULL,key BLOB NOT NULL,PRIMARY KEY(author_id,key)) WITHOUT ROWID;
        CREATE TABLE title_key(work_id INTEGER NOT NULL,key BLOB NOT NULL,PRIMARY KEY(work_id,key)) WITHOUT ROWID;
        CREATE TABLE work_search(key BLOB NOT NULL,work_id INTEGER NOT NULL,PRIMARY KEY(key,work_id)) WITHOUT ROWID;
        BEGIN;",
    )
    .map_err(error)?;
    let mut authors = 0_u64;
    {
        let mut query = input.prepare("SELECT author_id,name FROM author WHERE name IS NOT NULL ORDER BY author_id").map_err(error)?;
        let mut insert = c.prepare("INSERT OR IGNORE INTO author_key VALUES(?1,?2)").map_err(error)?;
        let mut rows = query.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let id: i64 = row.get(0).map_err(error)?;
            let name: String = row.get(1).map_err(error)?;
            for key in author_keys(&[name]) {
                insert.execute(params![id, key.as_slice()]).map_err(error)?;
            }
            authors += 1;
        }
    }
    {
        let mut query = input.prepare("SELECT work_id,normalized_title FROM work_bibliography WHERE work_id>0 UNION ALL SELECT work_id,normalized_title FROM work_subtitle WHERE work_id>0 ORDER BY work_id").map_err(error)?;
        let mut insert = c.prepare("INSERT OR IGNORE INTO title_key VALUES(?1,?2)").map_err(error)?;
        let mut rows = query.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let id: i64 = row.get(0).map_err(error)?;
            let title: String = row.get(1).map_err(error)?;
            insert.execute(params![id, hash_key(&title).as_slice()]).map_err(error)?;
        }
    }
    drop(input);
    c.execute("ATTACH DATABASE ?1 AS source", [crate::snapshot::immutable_uri(&source)?]).map_err(error)?;
    c.execute_batch("PRAGMA source.cache_size=-16384;").map_err(error)?;
    let keys = c
        .execute(
            "INSERT INTO work_search SELECT DISTINCT CAST(t.key || a.key AS BLOB),w.work_id FROM source.work_author w CROSS JOIN title_key t CROSS JOIN author_key a WHERE t.work_id=w.work_id AND a.author_id=w.author_id ORDER BY 1,2",
            [],
        )
        .map_err(error)?;
    if identity(&source)? != before {
        return Err(MetadataError::from("work source changed while building title/author indexes"));
    }
    c.execute("INSERT INTO index_source VALUES(1,?1,?2,?3)", params![INDEX.version, before.0, before.1]).map_err(error)?;
    c.execute_batch("DROP TABLE author_key; DROP TABLE title_key; COMMIT; DETACH DATABASE source; VACUUM main; ANALYZE main; PRAGMA main.optimize;").map_err(error)?;
    let bytes = publication.publish(c)?;
    Ok(serde_json::json!({"output":output,"authors":authors,"search_keys":keys,"bytes":bytes,"elapsed_seconds":started.elapsed().as_secs_f64()}))
}
