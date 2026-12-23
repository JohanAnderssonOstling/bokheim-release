//! Build the immutable work edition index.
use super::*;
use crate::source::{editions::INDEX, identity};

/// Build beside the source. Requests never construct indexes or mutate imports.
pub fn index_work_editions(source: &Path) -> Result<serde_json::Value, MetadataError> {
    let started = Instant::now();
    let source = source.canonicalize().map_err(error)?;
    let output = INDEX.path(&source);
    if output.try_exists().map_err(error)? {
        return Err(MetadataError::from(format!("{} already exists; remove the obsolete index before rebuilding", output.display())));
    }
    let before = identity(&source)?;
    let publication = OutputFile::reserve(&output, "building")?;
    let temporary = publication.path();
    let c = Connection::open(&temporary).map_err(error)?;
    c.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA temp_store=FILE; PRAGMA cache_size=-65536;").map_err(error)?;
    c.execute("ATTACH DATABASE ?1 AS source", [crate::snapshot::immutable_uri(&source)?]).map_err(error)?;
    c.execute_batch(
        "PRAGMA source.cache_size=-16384;
        CREATE TABLE index_source(singleton INTEGER PRIMARY KEY CHECK(singleton=1),version INTEGER NOT NULL,source_bytes INTEGER NOT NULL,source_modified_ns TEXT NOT NULL);
        CREATE TABLE edition_lcc(work_id INTEGER NOT NULL,edition_id INTEGER NOT NULL,evidence BLOB NOT NULL,PRIMARY KEY(work_id,edition_id)) WITHOUT ROWID;
        CREATE TABLE edition_year(work_id INTEGER NOT NULL,book_year INTEGER NOT NULL,edition_id INTEGER NOT NULL,PRIMARY KEY(work_id,book_year,edition_id)) WITHOUT ROWID;
        BEGIN;",
    )
    .map_err(error)?;
    let classified = c
        .execute(
            "INSERT INTO edition_lcc
        SELECT e.work_id,e.edition_id,CAST(json_object(
            'edition_id',e.edition_id,'work_id',e.work_id,'title',b.title,
            'subtitle',COALESCE(s.subtitle,CASE WHEN b.title IS NULL OR b.normalized_title=w.normalized_title THEN ws.subtitle END),
            'book_year',b.book_year,
            'authors',json((SELECT json_group_array(name) FROM (
                SELECT a.name FROM source.edition_author ea JOIN source.author a USING(author_id)
                WHERE ea.edition_id=e.edition_id AND a.name IS NOT NULL ORDER BY ea.position))),
            'isbn13',COALESCE((SELECT CAST(isbn13 AS TEXT) FROM source.edition_isbn i WHERE i.edition_id=e.edition_id ORDER BY isbn13 LIMIT 1),''),
            'codes',json((SELECT json_group_array(notation) FROM (
                SELECT notation FROM source.edition_classification ec WHERE ec.edition_id=e.edition_id AND ec.scheme=2 ORDER BY notation)))
        ) AS BLOB)
        FROM (SELECT DISTINCT edition_id FROM source.edition_classification WHERE scheme=2) code
        CROSS JOIN source.edition e
        LEFT JOIN source.edition_bibliography b USING(edition_id)
        LEFT JOIN source.edition_subtitle s USING(edition_id)
        LEFT JOIN source.work_bibliography w USING(work_id)
        LEFT JOIN source.work_subtitle ws USING(work_id)
        WHERE e.edition_id=code.edition_id AND e.work_id>0 AND e.edition_id>0
        ORDER BY e.work_id,e.edition_id",
            [],
        )
        .map_err(error)?;
    let publications = c.execute("INSERT INTO edition_year SELECT e.work_id,b.book_year,b.edition_id FROM source.edition_bibliography b CROSS JOIN source.edition e WHERE e.edition_id=b.edition_id AND b.book_year IS NOT NULL AND e.work_id>0 AND e.edition_id>0 ORDER BY e.work_id,b.book_year,b.edition_id", []).map_err(error)?;
    if identity(&source)? != before {
        return Err(MetadataError::from("work source changed while building its edition index"));
    }
    c.execute("INSERT INTO index_source VALUES(1,?1,?2,?3)", params![INDEX.version, before.0, before.1]).map_err(error)?;
    c.execute_batch("COMMIT; DETACH DATABASE source; ANALYZE main; PRAGMA main.optimize;").map_err(error)?;
    let bytes = publication.publish(c)?;
    Ok(serde_json::json!({"output":output,"classified_editions":classified,"publication_editions":publications,"bytes":bytes,"elapsed_seconds":started.elapsed().as_secs_f64()}))
}
