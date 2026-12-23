//! Build collection evidence without copying or rebuilding the base catalogue.
use super::core::import_input_identity;
use super::pipeline::{JsonBatchSizes, read_json_resumable_mapped, read_open_library_resumable};
use super::sidecar::{SidecarBuilder, SidecarSpec};
use crate::build::*;
use crate::source::bibliography::import_identifiers;
use crate::source::{collections::INDEX, identity};
use book_model::{BookCollection, LanguageTag, merge_collections, parse_collection_values, unique_book_year};
use serde_json::Value;

#[derive(Deserialize)]
struct CollectionRecord {
    key: String,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    series: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_key_references")]
    works: Vec<KeyReference>,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    isbn_10: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_array")]
    isbn_13: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_key_references")]
    languages: Vec<KeyReference>,
    #[serde(default)]
    identifiers: Value,
    #[serde(default)]
    oclc_numbers: Value,
    #[serde(default)]
    lccn: Value,
}

pub fn import_collections(editions: &Path, works: &Path, series: Option<&Path>, source: &Path, limit: Option<usize>, output: Option<&Path>) -> Result<serde_json::Value, MetadataError> {
    let source = source.canonicalize().map_err(error)?;
    let before = identity(&source)?;
    let imported = crate::build::read_connection(&source)?;
    crate::build::validate_source(&imported)?;
    let date: String = imported.query_row("SELECT dump_date FROM snapshot WHERE singleton=1", [], |r| r.get(0)).map_err(error)?;
    let input = import_input_identity(editions)?;
    for (name, path) in [("editions", editions), ("works", works)] {
        let identity = import_input_identity(path)?;
        let pinned: (i64, i64) = imported.query_row("SELECT size_bytes,modified_ms FROM import_input WHERE name=?1", [name], |r| Ok((r.get(0)?, r.get(1)?))).map_err(error)?;
        if pinned != (identity.1, identity.2) {
            return Err(MetadataError::from(format!("collection {name} dump does not match the catalogue's pinned input")));
        }
    }
    if series.and_then(dump_date).is_some_and(|value| value != date) {
        return Err(MetadataError::from("series dump date does not match the catalogue"));
    }
    drop(imported);
    let output = output.map(Path::to_path_buf).unwrap_or_else(|| INDEX.path(&source));
    let mut builder = SidecarBuilder::open(editions, &output, &date, limit, SidecarSpec::collections())?;
    let c = builder.connection_mut();
    let mut inputs = Vec::new();
    for (name, path) in [("works", Some(works)), ("series", series)] {
        let identity = path.map(import_input_identity).transpose()?.unwrap_or_default();
        let saved: Option<(String, i64, i64)> = c.query_row("SELECT path,size_bytes,modified_ms FROM collection_evidence_input WHERE name=?1", [name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().map_err(error)?;
        if saved.as_ref().is_some_and(|saved| saved != &identity) {
            return Err(MetadataError::from(format!("collection {name} input changed; cannot resume")));
        }
        if path.is_some() {
            c.execute("INSERT OR IGNORE INTO collection_evidence_input VALUES(?1,?2,?3,?4)", params![name, identity.0, identity.1, identity.2]).map_err(error)?;
        }
        inputs.push((path, identity));
    }
    let saved: Option<(i64, i64, String)> = c.query_row("SELECT version,source_bytes,source_modified_ns FROM index_source WHERE singleton=1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().map_err(error)?;
    if let Some(saved) = saved {
        if saved != (INDEX.version, before.0, before.1.clone()) {
            return Err(MetadataError::from("collection source changed; cannot resume"));
        }
    } else {
        c.execute("INSERT INTO index_source VALUES(1,?1,?2,?3)", params![INDEX.version, before.0, before.1]).map_err(error)?;
    }
    let records = read_json_resumable_mapped(
        c,
        editions,
        limit,
        "collections",
        JsonBatchSizes { checkpoint: OPEN_LIBRARY_CHECKPOINT_RECORDS, parse: PIPELINE_PARSE_RECORDS },
        &|r: CollectionRecord| {
            let edition = open_library_id(&r.key, 'M').filter(|id| *id > 0)?;
            let works = r.works.iter().filter_map(|w| open_library_id(&w.key, 'W')).collect::<BTreeSet<_>>();
            let work = (works.len() == 1).then(|| *works.first().unwrap());
            let memberships = parse_collection_values(&r.series, &format!("openlibrary:{}", r.key));
            let isbns = r.isbn_10.iter().chain(&r.isbn_13).filter_map(|s| Isbn13::parse(s)).collect::<BTreeSet<_>>();
            // Keep ISBN/work links even when this edition has no series of its own.
            if memberships.is_empty() && isbns.is_empty() {
                return None;
            }
            Some((edition, work, serde_json::to_string(&memberships).ok()?, isbns, r.languages, r.identifiers, r.oclc_numbers, r.lccn))
        },
        &mut |tx, rows| {
            let mut insert = tx.prepare_cached("INSERT INTO edition_collection VALUES(?1,?2,?3)").map_err(error)?;
            let mut isbn = tx.prepare_cached("INSERT INTO collection_isbn VALUES(?1,?2)").map_err(error)?;
            let mut language = tx.prepare_cached("INSERT OR IGNORE INTO edition_language VALUES(?1,?2)").map_err(error)?;
            let mut identifier = tx.prepare_cached("INSERT OR IGNORE INTO metadata_identifier VALUES(?1,?2,?3,?4)").map_err(error)?;
            for (edition, work, memberships, isbns, languages, external, oclc, lccn) in rows {
                insert.execute(params![edition, work, memberships]).map_err(error)?;
                import_identifiers(&mut identifier, "edition", edition, &external, &oclc, &lccn)?;
                for value in languages.into_iter().take(128).filter(|value| value.key.strip_prefix("/languages/").is_some_and(|code| code.len() <= 32 && code.bytes().all(|c| c.is_ascii_alphabetic() || c == b'-'))) {
                    language.execute(params![edition, value.key]).map_err(error)?;
                }
                for value in isbns {
                    isbn.execute(params![value, edition]).map_err(error)?;
                }
            }
            Ok(())
        },
    )?;
    let series_records = if let Some(series) = series {
        read_open_library_resumable::<SeriesRecord>(c, series, None, "collection_names", |tx, rows| {
            let mut insert = tx.prepare_cached("INSERT INTO collection_name VALUES(?1,?2)").map_err(error)?;
            let mut language = tx.prepare_cached("INSERT OR IGNORE INTO language_tag VALUES(?1,?2)").map_err(error)?;
            for row in rows {
                if row.key.starts_with("/languages/") {
                    if let Some(tag) = row.identifiers["iso_639_1"].as_array().filter(|values| values.len() == 1).and_then(|values| values[0].as_str()).and_then(|value| LanguageTag::parse(value).ok()) {
                        language.execute(params![row.key, tag.as_str()]).map_err(error)?;
                    }
                }
                if valid_series_key(&row.key) {
                    if let Some(name) = row.title.or(row.name).filter(|name| !parse_collection_values(&[name.clone()], "openlibrary:series").is_empty()) {
                        insert.execute(params![row.key, name]).map_err(error)?;
                    }
                }
            }
            Ok(())
        })?
    } else {
        0
    };
    let work_records = read_open_library_resumable::<CollectionWorkRecord>(c, works, limit, "work_collections", |tx, rows| {
        let mut insert = tx.prepare_cached("INSERT INTO work_collection VALUES(?1,?2,?3)").map_err(error)?;
        let mut edge = tx.prepare_cached("INSERT OR IGNORE INTO work_series VALUES(?1,?2,?3,?4)").map_err(error)?;
        let mut identifier = tx.prepare_cached("INSERT OR IGNORE INTO metadata_identifier VALUES(?1,?2,?3,?4)").map_err(error)?;
        for row in rows {
            let Some(work) = open_library_id(&row.key, 'W').filter(|id| *id > 0) else { continue };
            import_identifiers(&mut identifier, "work", work, &row.identifiers, &row.oclc_numbers, &row.lccn)?;
            let entries = match row.series {
                Value::Array(values) => values,
                Value::Null => Vec::new(),
                value => vec![value],
            };
            let raw = entries.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect::<Vec<_>>();
            let memberships = parse_collection_values(&raw, &format!("openlibrary:{}", row.key));
            let year = row.first_publish_date.as_deref().and_then(first_year);
            for entry in entries.iter().take(256) {
                let Some(key) = entry.get("series").and_then(|series| series.get("key")).and_then(Value::as_str).filter(|key| valid_series_key(key)) else { continue };
                let position = entry.get("position").and_then(|value| value.as_str().map(ToOwned::to_owned).or_else(|| value.as_number().map(ToString::to_string)));
                edge.execute(params![work, key, position, entry.to_string()]).map_err(error)?;
            }
            if !memberships.is_empty() || year.is_some() {
                insert.execute(params![work, serde_json::to_string(&memberships).map_err(error)?, year]).map_err(error)?;
            }
        }
        Ok(())
    })?;
    let missing: i64 = c.query_row("SELECT COUNT(*) FROM work_series e LEFT JOIN collection_name n USING(series_key) WHERE n.series_key IS NULL", [], |r| r.get(0)).map_err(error)?;
    if missing != 0 && series.is_none() {
        return Err(MetadataError::from(format!("{missing} work series references have no name; supply the matching other/all-types dump with --series")));
    }
    if identity(&source)? != before || import_input_identity(editions)? != input || inputs.iter().any(|(path, saved)| path.is_some_and(|path| import_input_identity(path).ok().as_ref() != Some(saved))) {
        return Err(MetadataError::from("collection input changed during import"));
    }
    builder.finalize_once("collections_finalize", |c| {
        let tx = c.unchecked_transaction().map_err(error)?;
        let mut read = tx.prepare("SELECT e.work_id,n.series_key,n.name,e.position,e.raw,w.memberships,w.first_publication_year FROM work_series e JOIN collection_name n USING(series_key) LEFT JOIN work_collection w USING(work_id) ORDER BY e.work_id,n.series_key").map_err(error)?;
        let mut rows = read.query([]).map_err(error)?;
        let mut previous = None;
        let mut memberships: Vec<BookCollection> = Vec::new();
        let mut year = None;
        let mut insert = tx.prepare_cached("INSERT OR REPLACE INTO work_collection VALUES(?1,?2,?3)").map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let work: i64 = row.get(0).map_err(error)?;
            if previous != Some(work) {
                if let Some(previous) = previous {
                    insert.execute(params![previous, serde_json::to_string(&merge_collections(std::mem::take(&mut memberships))).map_err(error)?, year]).map_err(error)?;
                }
                previous = Some(work);
                memberships = row.get::<_, Option<String>>(5).map_err(error)?.map(|raw| serde_json::from_str(&raw)).transpose().map_err(error)?.unwrap_or_default();
                year = row.get::<_, Option<i32>>(6).map_err(error)?;
            }
            let key: String = row.get(1).map_err(error)?;
            let name: String = row.get(2).map_err(error)?;
            let position: Option<String> = row.get(3).map_err(error)?;
            let raw: String = row.get(4).map_err(error)?;
            for mut membership in parse_collection_values(&[name], &format!("openlibrary:{key}")) {
                membership.position = position.clone().filter(|value| !value.trim().is_empty() && value.len() <= 64 && !value.chars().any(char::is_control));
                membership.sources.push(format!("openlibrary:/works/OL{work}W"));
                if raw.len() <= 4096 {
                    membership.raw.push(raw.clone());
                }
                memberships.push(membership);
            }
        }
        if let Some(work) = previous {
            insert.execute(params![work, serde_json::to_string(&merge_collections(memberships)).map_err(error)?, year]).map_err(error)?;
        }
        drop(rows);
        drop(read);
        drop(insert);
        tx.commit().map_err(error)
    })?;
    builder.publish()?;
    Ok(serde_json::json!({"output":output,"edition_records":records,"work_records":work_records,"series_records":series_records,"unresolved_series_references":missing}))
}

#[derive(Deserialize)]
struct SeriesRecord {
    key: String,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    title: Option<String>,
    #[serde(default)]
    identifiers: Value,
}

#[derive(Deserialize)]
struct CollectionWorkRecord {
    key: String,
    #[serde(default)]
    series: Value,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    first_publish_date: Option<String>,
    #[serde(default)]
    identifiers: Value,
    #[serde(default)]
    oclc_numbers: Value,
    #[serde(default)]
    lccn: Value,
}

fn valid_series_key(key: &str) -> bool {
    key.strip_prefix("/series/OL").and_then(|key| key.strip_suffix('L')).and_then(|id| id.parse::<i64>().ok()).is_some_and(|id| id > 0)
}

fn first_year(value: &str) -> Option<i32> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if let Some(year) = ["bce", "bc", "b.c.e.", "b.c."].into_iter().find_map(|suffix| lower.strip_suffix(suffix)) {
        return year.trim().parse::<i32>().ok().filter(|year| (1..=10000).contains(year)).map(|year| -year);
    }
    if let Ok(year) = value.parse::<i32>() {
        return ((-10000..=2100).contains(&year) && year != 0).then_some(year);
    }
    if value.starts_with('-') || lower.contains("bc") || lower.contains("b.c.") {
        return None;
    }
    unique_book_year(std::iter::once(value))
}
