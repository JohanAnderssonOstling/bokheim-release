//! Resolve classification fallbacks for one verified edition.
use crate::source::{
    batch::{self, load_work_codes},
    evidence::*,
};
use crate::*;
use metadata_contract::matching::author_match_keys;
use rusqlite::params_from_iter;

pub(crate) fn edition_classifications(source: &Connection, edition_id: i64) -> Result<Option<Vec<Classification>>, MetadataError> {
    let (work_id, edition_title, work_title, subtitle) = source
        .query_row(
            "SELECT e.work_id,b.title,w.title,COALESCE(s.subtitle,CASE WHEN b.normalized_title=w.normalized_title OR b.title IS NULL THEN ws.subtitle END)
         FROM edition e LEFT JOIN edition_bibliography b USING(edition_id) LEFT JOIN work_bibliography w USING(work_id)
         LEFT JOIN edition_subtitle s USING(edition_id) LEFT JOIN work_subtitle ws USING(work_id) WHERE e.edition_id=?1",
            [edition_id],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)),
        )
        .map_err(error)?;
    let editions = BTreeSet::from([edition_id]);
    let ec = load_classifications_by_ids(source, "edition_classification", "edition_id", &editions)?;
    let works = work_id.filter(|_| !ec.contains_key(&edition_id)).into_iter().collect();
    let wc = load_work_codes(source, &works)?;
    let ea = load_edition_authors(source, &editions)?;
    let wa = load_work_authors(source, &work_id.into_iter().collect())?;
    let authors = ea.get(&edition_id).filter(|a| !a.is_empty()).or_else(|| work_id.and_then(|id| wa.get(&id))).map(Vec::as_slice).unwrap_or_default();
    let has_author_keys = authors.iter().any(|author| !author_match_keys(author).is_empty());
    if has_author_keys && metadata_contract::matching::matching_author_count(authors, authors) == 0 {
        return Ok(None);
    }
    let mut classifications = batch::edition_or_work_codes(ec.get(&edition_id).into_iter().flatten().cloned(), work_id.and_then(|id| wc.get(&id)).into_iter().flatten().cloned());
    if classifications.is_empty() {
        for (scheme, notation) in load_title_author_classifications(source, authors, edition_title.as_deref().or(work_title.as_deref()).unwrap_or_default(), subtitle.as_deref())? {
            classifications.insert((scheme, notation), EvidenceScope::ExactEdition);
        }
    }
    let classifications = metadata_contract::filter_classification_outliers(batch::classifications(classifications, work_id), classification_similarity_keys);
    // Candidate generation requires a usable LCC code. DDC-only records
    // cannot supply subjects through the ISBN-to-LCC enrichment path.
    if !classifications.iter().any(|c| c.scheme == ClassificationScheme::LibraryOfCongress && metadata_contract::classification_consensus_notation(c.scheme, &c.notation).is_some()) {
        return Ok(None);
    }
    Ok(Some(classifications))
}

fn load_title_author_classifications(connection: &Connection, authors: &[String], title: &str, subtitle: Option<&str>) -> Result<Vec<(ClassificationScheme, String)>, MetadataError> {
    if authors.iter().all(|author| author_match_keys(author).is_empty()) {
        return Ok(Vec::new());
    }
    let sql = "SELECT normalized_author,scheme,notation FROM title_author_classification WHERE normalized_title=?1 AND normalized_subtitle=?2 ORDER BY scheme,notation LIMIT 129";
    let values: [rusqlite::types::Value; 2] = [metadata_contract::matching::bibliographic_title_match_key(title).into(), subtitle.map(|value| value.trim().to_lowercase()).unwrap_or_default().into()];
    let mut statement = connection.prepare_cached(sql).map_err(error)?;
    let rows = statement.query_map(params_from_iter(values), |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))).map_err(error)?.collect::<Result<Vec<_>, _>>().map_err(error)?;
    if rows.len() > 128 {
        return Ok(Vec::new());
    }
    let mut classifications = BTreeSet::new();
    for row in rows {
        let (author, scheme, notation) = row;
        if !authors.iter().any(|local| metadata_contract::matching::author_names_compatible(local, &author)) {
            continue;
        }
        let scheme = match scheme {
            1 => ClassificationScheme::DeweyDecimal,
            LCC_SCHEME => ClassificationScheme::LibraryOfCongress,
            _ => continue,
        };
        classifications.insert((scheme, notation));
    }
    Ok(classifications.into_iter().collect())
}
