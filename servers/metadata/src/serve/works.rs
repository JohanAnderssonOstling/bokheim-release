//! Resolve work identities directly, with indexed edition-description fallback.
use super::{
    classification::SubjectEvidence,
    subject_identity::{authors, conflicting_credits},
    work_editions,
};
use crate::source::descriptions;
use crate::source::evidence::{load_classifications_by_ids, load_names_by_ids};
use crate::source::search::{self as work_search_index, MAX_AUTHOR_KEYS};
use crate::*;
use metadata_contract::authority_subjects::classification_record;
use metadata_contract::matching::{NormalizedTitle, matching_author_count_with_title};
use metadata_contract::subject_consensus::titles_compatible;
use metadata_contract::works::{MAX_WORK_QUERIES, WorkIdentityMatch, WorkIdentityQuery, WorkIdentityResult};
use metadata_contract::{AuthoritySubjectMatch, ClassificationEvidence, ClassificationMethod, ClassificationProvider, authority_subjects::OPEN_LIBRARY_WORK_PROVIDER};
use rusqlite::{params_from_iter, types::Value};

const REVIEW_LIMIT: usize = 64;
const WORK_LIMIT: usize = 4096;

#[derive(Clone)]
pub struct WorkLookup {
    pool: Pool<SqliteConnectionManager>,
}

/// Completed work lookup for one book. Keep misses and ambiguity decisions too.
#[derive(Clone)]
pub(super) struct ResolvedWork {
    query: WorkIdentityQuery,
    result: WorkIdentityResult,
    matches: Vec<AuthoritySubjectMatch>,
}

impl WorkLookup {
    pub fn open(path: &Path) -> Result<Self, MetadataError> {
        let resolver = crate::source::service::Resolver::open_with_inputs(path, None, None, &Self::indexes())?;
        Ok(Self::with_pool(resolver.state.pool.clone()))
    }

    pub(super) fn with_pool(pool: Pool<SqliteConnectionManager>) -> Self {
        Self { pool }
    }

    pub(super) fn indexes() -> [(&'static str, &'static crate::source::Index); 3] {
        [("work_search_index", &work_search_index::INDEX), ("work_editions", &crate::source::editions::INDEX), ("edition_descriptions", &crate::source::descriptions::INDEX)]
    }

    pub fn resolve(&self, queries: Vec<WorkIdentityQuery>) -> Result<Vec<WorkIdentityResult>, MetadataError> {
        if queries.is_empty() || queries.len() > MAX_WORK_QUERIES {
            return Err(MetadataError::from(format!("between 1 and {MAX_WORK_QUERIES} work queries are required")));
        }
        let c = self.pool.get().map_err(error)?;
        queries.into_iter().map(|query| self.lookup(&c, &query).map(|work| work.result)).collect()
    }

    /// Duplicate work IDs may share one description. Missing descriptions do
    /// not conflict, but conflicting credits or nonempty texts must abstain.
    pub(super) fn description(&self, queries: &[EditionIdentityQuery], isbns: &[String], resolved: &[ResolvedWork]) -> Result<Option<String>, MetadataError> {
        let c = self.pool.get().map_err(error)?;
        let works = self.collection_work_ids(&c, queries, resolved)?;
        descriptions::description(&c, isbns, &works)
    }

    pub(super) fn metadata(&self, queries: &[EditionIdentityQuery], isbns: &[String], edition_isbns: &[String], resolved: &[ResolvedWork]) -> Result<book_model::BookMetadata, MetadataError> {
        let c = self.pool.get().map_err(error)?;
        let mut works = self.collection_work_ids(&c, queries, resolved)?;
        if works.len() != 1 {
            works.clear();
        }
        crate::source::collections::load(&c, isbns, edition_isbns, &works)
    }

    fn collection_work_ids(&self, c: &Connection, queries: &[EditionIdentityQuery], resolved: &[ResolvedWork]) -> Result<BTreeSet<i64>, MetadataError> {
        let mut works = BTreeSet::new();
        for query in queries {
            let query = WorkIdentityQuery { query_id: query.query_id.clone(), title: query.title.clone(), authors: query.authors.clone() };
            let found;
            let work = if let Some(work) = resolved.iter().find(|work| work.query.query_id == query.query_id && work.query.title == query.title && work.query.authors == query.authors) {
                work
            } else {
                found = self.lookup(c, &query)?;
                &found
            };
            if work.result.candidates_truncated || work.result.status == IdentityStatus::Ambiguous && work.matches.is_empty() {
                break;
            }
            if work.matches.is_empty() {
                continue;
            }
            works = work.matches.iter().flat_map(|matched| &matched.record_ids).filter_map(|id| open_library_id(id, 'W')).collect();
            break;
        }
        Ok(works)
    }

    pub(super) fn require_separate(&self, cache: &Path) -> Result<(), MetadataError> {
        crate::snapshot::require_separate(&*self.pool.get().map_err(error)?, cache, "cache")
    }

    fn lookup(&self, c: &Connection, query: &WorkIdentityQuery) -> Result<ResolvedWork, MetadataError> {
        if query.query_id.is_empty() || query.query_id.len() > 256 || query.title.len() > 4096 || query.authors.len() > 32 || query.authors.iter().any(|a| a.len() > 4096) {
            return Err(MetadataError::from("work query contains too many or oversized fields"));
        }
        let title = NormalizedTitle::new(&query.title);
        let local_authors = authors(&query.authors);
        let mut result = WorkIdentityResult { query_id: query.query_id.clone(), status: IdentityStatus::NoMatch, matched: None, candidates: vec![], candidates_truncated: false };
        if title.full.is_empty() || metadata_contract::matching::matching_author_count(&local_authors, &local_authors) == 0 {
            result.status = IdentityStatus::InsufficientMetadata;
            return Ok(ResolvedWork { query: query.clone(), result, matches: vec![] });
        }
        let author_keys = work_search_index::author_keys(&local_authors);
        if author_keys.len() > MAX_AUTHOR_KEYS {
            result.status = IdentityStatus::Ambiguous;
            result.candidates_truncated = true;
            return Ok(ResolvedWork { query: query.clone(), result, matches: vec![] });
        }
        if author_keys.is_empty() {
            result.status = IdentityStatus::InsufficientMetadata;
            return Ok(ResolvedWork { query: query.clone(), result, matches: vec![] });
        }
        let sql = format!("SELECT DISTINCT work_id FROM work_search_index.work_search WHERE key IN ({}) ORDER BY work_id LIMIT {}", sql_placeholders(author_keys.len()), WORK_LIMIT + 1);
        let mut statement = c.prepare_cached(&sql).map_err(error)?;
        for (key, _) in title.candidate_keys(MAX_TITLE_SUBSTRINGS_PER_QUERY) {
            let search_keys = author_keys.iter().map(|author| work_search_index::search_key(&key, author)).collect::<Vec<_>>();
            let ids = statement.query_map(params_from_iter(search_keys.iter().map(|key| key.as_slice())), |r| r.get::<_, i64>(0)).map_err(error)?.collect::<Result<BTreeSet<_>, _>>().map_err(error)?;
            if ids.len() > WORK_LIMIT {
                result.status = IdentityStatus::Ambiguous;
                result.candidates_truncated = true;
                return Ok(ResolvedWork { query: query.clone(), result, matches: vec![] });
            }
            if ids.is_empty() {
                continue;
            }
            // Hashes only retrieve candidates. Recheck the original title key
            // before the existing full-title and author compatibility checks.
            let sql = format!(
                "SELECT b.work_id,b.title,s.subtitle FROM work_bibliography b LEFT JOIN work_subtitle s USING(work_id) WHERE b.work_id IN ({}) AND (b.normalized_title=? OR s.normalized_title=?) ORDER BY b.work_id",
                sql_placeholders(ids.len())
            );
            let mut values = ids.iter().copied().map(Value::Integer).collect::<Vec<_>>();
            values.extend([Value::Text(key.clone()), Value::Text(key)]);
            let mut metadata = c.prepare_cached(&sql).map_err(error)?;
            let rows = metadata.query_map(params_from_iter(values), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))).map_err(error)?.collect::<Result<Vec<_>, _>>().map_err(error)?;
            let mut matches = Vec::new();
            let mut best = 0;
            let ids = rows.iter().map(|r| r.0).collect::<BTreeSet<_>>();
            let credits = load_names_by_ids(c, &ids, "work_author", "work_id")?;
            for (id, main_title, subtitle) in rows {
                let title = subtitle.as_deref().filter(|s| !s.trim().is_empty()).map_or_else(|| main_title.clone(), |s| format!("{main_title}: {s}"));
                let record = AuthoritySubjectMatch { main_title, title, authors: credits.get(&id).cloned().unwrap_or_default(), provider_id: OPEN_LIBRARY_WORK_PROVIDER.into(), record_ids: vec![format!("OL{id}W")], classifications: vec![] };
                if !titles_compatible(&query.title, &record.title) {
                    continue;
                }
                let count = matching_author_count_with_title(&local_authors, &authors(&record.authors), &query.title, &record.title);
                if count == 0 || count < best {
                    continue;
                }
                if count > best {
                    matches.clear();
                    best = count;
                }
                matches.push(record);
            }
            if matches.is_empty() {
                continue;
            }
            let conflict = conflicting_credits(&query.authors, matches.iter().map(|record| record.authors.as_slice()));
            let identity = |record: &AuthoritySubjectMatch| WorkIdentityMatch { open_library_work_id: record.record_ids[0].clone(), title: record.title.clone(), authors: record.authors.clone() };
            if matches.len() == 1 && !conflict {
                result.status = IdentityStatus::Matched;
                result.matched = Some(identity(&matches[0]));
            } else {
                result.status = IdentityStatus::Ambiguous;
                result.candidates_truncated = matches.len() > REVIEW_LIMIT;
                result.candidates = matches.iter().take(REVIEW_LIMIT).map(identity).collect();
            }
            // Explicitly conflicting full names must not be hidden by pooling
            // classifications, even when the local credit contains an initial.
            return Ok(ResolvedWork { query: query.clone(), result, matches: if conflict { vec![] } else { matches } });
        }
        Ok(ResolvedWork { query: query.clone(), result, matches: vec![] })
    }

    /// Keep the verified works for later stages of the same book request.
    pub(super) fn resolve_subjects(&self, query: &EditionIdentityQuery, isbns: &[String], service: &MetadataService) -> Result<(SubjectEvidence, ResolvedWork), MetadataError> {
        super::identity::validate_query(query)?;
        let work_query = WorkIdentityQuery { query_id: query.query_id.clone(), title: query.title.clone(), authors: query.authors.clone() };
        let c = self.pool.get().map_err(error)?;
        let mut work = self.lookup(&c, &work_query)?;
        let result = self.subjects(&c, query, isbns, service, &work)?;
        if work.result.candidates_truncated {
            work.matches = Vec::new();
        }
        Ok((result, work))
    }

    fn subjects(&self, c: &Connection, query: &EditionIdentityQuery, isbns: &[String], service: &MetadataService, work: &ResolvedWork) -> Result<SubjectEvidence, MetadataError> {
        let matches = &work.matches;
        if matches.is_empty() {
            return Ok(SubjectEvidence::authority(query, super::identity::authority(c, query)?.as_ref()));
        }
        if matches.len() > work_editions::MAX_WORKS {
            return Ok(SubjectEvidence::default());
        }
        if let Some(exact) = work_editions::exact(c, query, matches, service)? {
            return Ok(SubjectEvidence::edition(query, isbns, exact));
        }
        if work.result.status == IdentityStatus::Matched {
            if let Some(work) = Self::declared_subjects(c, query, matches)? {
                return Ok(SubjectEvidence::authority(query, Some(&work)));
            }
        }
        let consensus = work_editions::resolve(c, query, matches)?;
        if consensus.subjects.is_empty() {
            // Keep independent authority recovery when bounded work evidence abstains.
            let authority = SubjectEvidence::authority(query, super::identity::authority(c, query)?.as_ref());
            if authority.found {
                return Ok(authority);
            }
        }
        Ok(SubjectEvidence::consensus(consensus))
    }

    fn declared_subjects(c: &Connection, query: &EditionIdentityQuery, matches: &[AuthoritySubjectMatch]) -> Result<Option<AuthoritySubjectMatch>, MetadataError> {
        let Some(mut matched) = matches.first().cloned() else { return Ok(None) };
        let work = matched.record_ids[0].clone();
        let id = open_library_id(&work, 'W').ok_or_else(|| MetadataError::from("invalid work lookup identity"))?;
        let codes = load_classifications_by_ids(c, "work_classification", "work_id", &BTreeSet::from([id]))?;
        matched.classifications = codes
            .get(&id)
            .into_iter()
            .flatten()
            .map(|(scheme, notation)| Classification {
                scheme: *scheme,
                notation: notation.clone(),
                source: EvidenceScope::Work,
                evidence: vec![ClassificationEvidence {
                    method: ClassificationMethod::TitleAuthor { provider: ClassificationProvider::OpenLibraryWork, record_id: work.clone() },
                    isbn13: String::new(),
                    open_library_work_id: work.clone(),
                    open_library_edition_id: String::new(),
                }],
            })
            .collect();
        Ok(classification_record(query, &matched).map(|record| {
            matched.classifications = record.classifications;
            matched
        }))
    }
}
