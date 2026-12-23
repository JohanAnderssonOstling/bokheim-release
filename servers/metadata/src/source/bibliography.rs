//! Edition details and identifiers from their own source records.
use crate::{Connection, MetadataError, error};
use book_model::{BookMetadata, Identifier, LanguageTag, Scheme, Scope};
use rusqlite::OptionalExtension;

pub(crate) fn identifiers(c: &Connection, id: i64, scope: Scope) -> Result<Vec<Identifier>, MetadataError> {
    let (kind, suffix) = if scope == Scope::Edition { ("edition", 'M') } else { ("work", 'W') };
    let mut result = vec![Identifier::new(format!("OL{id}{suffix}"), Scheme::Other("openlibrary".into()), scope).map_err(error)?];
    let mut statement = c.prepare_cached("SELECT scheme,value FROM collections.metadata_identifier WHERE kind=?1 AND record_id=?2 ORDER BY scheme,value LIMIT 512").map_err(error)?;
    for row in statement.query_map((kind, id), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(error)? {
        let (scheme, value) = row.map_err(error)?;
        result.push(Identifier::new(value, Scheme::from_label(Some(&scheme)), scope).map_err(error)?);
    }
    Ok(result)
}

pub(crate) fn edition(c: &Connection, id: i64) -> Result<BookMetadata, MetadataError> {
    let year = c.query_row("SELECT book_year FROM main.edition_bibliography WHERE edition_id=?1", [id], |r| r.get(0)).optional().map_err(error)?.flatten();
    let mut statement = c.prepare_cached("SELECT name FROM main.edition_publisher WHERE edition_id=?1 ORDER BY position LIMIT 128").map_err(error)?;
    let publishers = statement.query_map([id], |r| r.get::<_, String>(0)).map_err(error)?.collect::<Result<Vec<_>, _>>().map_err(error)?;
    let mut statement =
        c.prepare_cached("SELECT COALESCE(t.tag,substr(l.language_key,12)) FROM collections.edition_language l LEFT JOIN collections.language_tag t USING(language_key) WHERE edition_id=?1 ORDER BY language_key LIMIT 128").map_err(error)?;
    let mut languages = Vec::new();
    for row in statement.query_map([id], |r| r.get::<_, String>(0)).map_err(error)? {
        if let Ok(language) = LanguageTag::parse(row.map_err(error)?) {
            if !languages.contains(&language) {
                languages.push(language);
            }
        }
    }
    Ok(BookMetadata { identifiers: identifiers(c, id, Scope::Edition)?, languages, publishers, year, ..Default::default() })
}

#[cfg(feature = "builder")]
pub(crate) fn import_identifiers(statement: &mut rusqlite::CachedStatement<'_>, kind: &str, id: i64, external: &serde_json::Value, oclc: &serde_json::Value, lccn: &serde_json::Value) -> Result<(), MetadataError> {
    use serde_json::Value;
    for (scheme, values) in [("wikidata", &external["wikidata"]), ("google", &external["google"]), ("goodreads", &external["goodreads"]), ("oclc", &external["oclc"]), ("oclc", oclc), ("lccn", &external["lccn"]), ("lccn", lccn)] {
        for value in values.as_array().map(Vec::as_slice).unwrap_or(std::slice::from_ref(values)).iter().take(64) {
            let value = match value {
                Value::String(value) => value.clone(),
                Value::Number(value) => value.to_string(),
                _ => continue,
            };
            let Ok(identifier) = Identifier::new(value, Scheme::from_label(Some(scheme)), Scope::Book) else { continue };
            statement.execute((kind, id, scheme, identifier.value())).map_err(error)?;
        }
    }
    Ok(())
}
