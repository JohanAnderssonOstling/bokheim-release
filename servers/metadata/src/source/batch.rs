//! Read ISBN evidence in bounded batches.
use super::loc_dump::merge_lcc;
use crate::source::authority_edition_key;
use crate::sql_placeholders;
use crate::{error, Classification, ClassificationScheme, EvidenceScope, Isbn13, LookupStatus, MetadataError, RichIsbnMetadataResult, RichWorkMetadataMatch, LCC_SCHEME};
use metadata_contract::{ClassificationEvidence, ClassificationMethod};
use rusqlite::{
    params_from_iter,
    types::{FromSql, ToSql},
    Connection,
};
use std::collections::{BTreeMap, BTreeSet};

const QUERY_IDS: usize = 500;
pub(crate) type Codes = BTreeSet<(ClassificationScheme, String)>;

pub(crate) fn lookup_many(connection: &Connection, requested: Vec<String>) -> Result<Vec<RichIsbnMetadataResult>, MetadataError> {
    let parsed = requested.iter().map(|isbn| Isbn13::parse(isbn)).collect::<Vec<_>>();
    let isbns = parsed.iter().flatten().copied().collect::<BTreeSet<_>>();
    let mut editions = BTreeMap::<Isbn13, Vec<(i64, Option<i64>)>>::new();
    let mut edition_ids = BTreeSet::new();
    for chunk in isbns.iter().copied().collect::<Vec<_>>().chunks(QUERY_IDS) {
        let sql = format!("SELECT i.isbn13,e.edition_id,e.work_id FROM edition_isbn i JOIN edition e USING(edition_id) WHERE i.isbn13 IN ({}) ORDER BY i.isbn13,e.work_id,e.edition_id", sql_placeholders(chunk.len()));
        let mut q = connection.prepare_cached(&sql).map_err(error)?;
        for row in q.query_map(params_from_iter(chunk), |r| Ok((r.get::<_, Isbn13>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?))).map_err(error)? {
            let (isbn, edition, work) = row.map_err(error)?;
            editions.entry(isbn).or_default().push((edition, work));
            edition_ids.insert(edition);
        }
    }
    let exact = load_codes(connection, "edition_classification", "edition_id", &edition_ids, false)?;
    // Store only exact-edition codes and the work's own declared codes.
    let fallback_works = editions
        .values()
        .flatten()
        .filter_map(|(edition, work)| {
            let work = (*work)?;
            exact.get(edition).is_none_or(BTreeSet::is_empty).then_some(work)
        })
        .collect::<BTreeSet<_>>();
    let works = load_work_codes(connection, &fallback_works)?;
    let direct = load_codes(connection, "isbn_classification", "isbn13", &isbns, true)?;
    let mut lc = BTreeMap::<Isbn13, BTreeSet<String>>::new();
    for chunk in isbns.iter().copied().collect::<Vec<_>>().chunks(QUERY_IDS) {
        let sql = format!("SELECT DISTINCT isbn13,notation FROM isbn_lcc WHERE isbn13 IN ({}) ORDER BY isbn13,notation", sql_placeholders(chunk.len()));
        let mut q = connection.prepare_cached(&sql).map_err(error)?;
        for row in q.query_map(params_from_iter(chunk), |r| Ok((r.get(0)?, r.get(1)?))).map_err(error)? {
            let (isbn, notation) = row.map_err(error)?;
            lc.entry(isbn).or_default().insert(notation);
        }
    }
    requested
        .into_iter()
        .zip(parsed)
        .map(|(requested_isbn, isbn)| {
            let Some(isbn) = isbn else {
                return Ok(RichIsbnMetadataResult { requested_isbn, canonical_isbn13: None, status: LookupStatus::InvalidIsbn, matches: vec![] });
            };
            let mut by_work = BTreeMap::<(Option<i64>, i64), Vec<i64>>::new();
            for &(edition, work) in editions.get(&isbn).into_iter().flatten() {
                by_work.entry((work, work.unwrap_or(edition))).or_default().push(edition);
            }
            let mut matches = Vec::with_capacity(by_work.len());
            for ((work_id, _), edition_ids) in by_work {
                let codes = edition_or_work_codes(edition_ids.iter().flat_map(|id| exact.get(id).into_iter().flatten()).cloned(), work_id.and_then(|id| works.get(&id)).into_iter().flatten().cloned());
                matches.push(RichWorkMetadataMatch {
                    open_library_work_id: work_id.map(|work| format!("OL{work}W")),
                    exact_edition_ids: edition_ids.into_iter().map(authority_edition_key).collect(),
                    classifications: classifications(codes, work_id),
                    ..Default::default()
                });
            }
            if let Some(direct) = direct.get(&isbn).filter(|codes| !codes.is_empty()) {
                if matches.is_empty() {
                    matches.push(RichWorkMetadataMatch {
                        open_library_work_id: None,
                        exact_edition_ids: vec![],
                        classifications: direct.iter().map(|(scheme, notation)| Classification { evidence: vec![], scheme: *scheme, notation: notation.clone(), source: EvidenceScope::ExactEdition }).collect(),
                        ..Default::default()
                    });
                } else {
                    for matched in &mut matches {
                        for (scheme, notation) in direct {
                            if let Some(code) = matched.classifications.iter_mut().find(|code| code.scheme == *scheme && code.notation == *notation) {
                                code.source = EvidenceScope::ExactEdition;
                                code.evidence.clear();
                            } else {
                                matched.classifications.push(Classification { evidence: vec![], scheme: *scheme, notation: notation.clone(), source: EvidenceScope::ExactEdition });
                            }
                        }
                    }
                }
            }
            merge_lcc(&mut matches, lc.get(&isbn).cloned().unwrap_or_default());
            for matched in &mut matches {
                if matched
                    .classifications
                    .iter()
                    .any(|code| code.scheme == ClassificationScheme::LibraryOfCongress && code.source == EvidenceScope::ExactEdition && metadata_contract::classification_consensus_notation(code.scheme, &code.notation).is_some())
                {
                    matched.classifications.retain(|code| code.scheme != ClassificationScheme::LibraryOfCongress || code.source == EvidenceScope::ExactEdition);
                }
                matched.classifications.sort();
            }
            let status = match matches.len() {
                0 => LookupStatus::NoMatch,
                1 => LookupStatus::Matched,
                _ => LookupStatus::Ambiguous,
            };
            Ok(RichIsbnMetadataResult { requested_isbn, canonical_isbn13: Some(isbn.to_string()), status, matches })
        })
        .collect()
}

/// Exact edition evidence takes precedence over declared work evidence by scheme.
pub(crate) fn edition_or_work_codes(exact: impl IntoIterator<Item = (ClassificationScheme, String)>, declared: impl IntoIterator<Item = (ClassificationScheme, String)>) -> BTreeMap<(ClassificationScheme, String), EvidenceScope> {
    let mut codes = exact.into_iter().map(|code| (code, EvidenceScope::ExactEdition)).collect::<BTreeMap<_, _>>();
    let schemes = codes.keys().map(|(scheme, _)| *scheme).collect::<BTreeSet<_>>();
    codes.extend(declared.into_iter().filter(|(scheme, _)| !schemes.contains(scheme)).map(|code| (code, EvidenceScope::Work)));
    codes
}

pub(super) fn classifications(codes: BTreeMap<(ClassificationScheme, String), EvidenceScope>, work: Option<i64>) -> Vec<Classification> {
    codes
        .into_iter()
        .map(|((scheme, notation), source)| Classification {
            evidence: work
                .filter(|_| source == EvidenceScope::Work)
                .map(|id| ClassificationEvidence { method: ClassificationMethod::OpenLibraryDeclaredWorkLcc, isbn13: String::new(), open_library_work_id: format!("OL{id}W"), open_library_edition_id: String::new() })
                .into_iter()
                .collect(),
            scheme,
            notation,
            source,
        })
        .collect()
}

pub(crate) fn load_codes<K: Ord + Copy + ToSql + FromSql>(connection: &Connection, table: &str, column: &str, ids: &BTreeSet<K>, include_dewey: bool) -> Result<BTreeMap<K, Codes>, MetadataError> {
    let mut codes = BTreeMap::<K, Codes>::new();
    for chunk in ids.iter().copied().collect::<Vec<_>>().chunks(QUERY_IDS) {
        let sql = format!("SELECT {column},scheme,notation FROM {table} WHERE {column} IN ({}) ORDER BY {column},scheme,notation", sql_placeholders(chunk.len()));
        let mut q = connection.prepare_cached(&sql).map_err(error)?;
        for row in q.query_map(params_from_iter(chunk), |r| Ok((r.get::<_, K>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))).map_err(error)? {
            let (id, scheme, notation) = row.map_err(error)?;
            let scheme = match scheme {
                LCC_SCHEME => ClassificationScheme::LibraryOfCongress,
                1 if include_dewey => ClassificationScheme::DeweyDecimal,
                _ => continue,
            };
            codes.entry(id).or_default().insert((scheme, notation));
        }
    }
    Ok(codes)
}

pub(super) fn load_work_codes(connection: &Connection, works: &BTreeSet<i64>) -> Result<BTreeMap<i64, Codes>, MetadataError> {
    let mut imported = load_codes(connection, "work_classification", "work_id", works, false)?;
    for codes in imported.values_mut() {
        *codes = codes.iter().filter_map(|(scheme, notation)| metadata_contract::classification_consensus_notation(*scheme, notation).map(|notation| (*scheme, notation))).collect();
    }
    Ok(imported)
}
