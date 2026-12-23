//! `/v4/books`: collect enrichment evidence, then merge the returned book.
//! Lookup dependencies remain explicit; subject selection is in `classification`.
use super::classification::{self, Lookups, SubjectEvidence, has_specific_lcc};
use crate::query::run_database;
use crate::serve::resolution::{authoritative_author_resolutions, match_author_resolutions, merge_rich_matches};
use crate::serve::{alternatives, related_isbn, works::ResolvedWork};
use crate::{MetadataError, MetadataService};
use book_model::{AUTHOR_MARC_RELATOR_CODE, AgentId, BookDetails, BookLocation, BookMetadata, BookRecord, BookSubject, BookTocEntry, Contributor, Identifier, Scheme, Scope};
use metadata_contract::audible::{Candidate, LookupResponse, LookupStatus as AudibleStatus};
use metadata_contract::books::{BookEnrichment, BookEnrichmentFailure, BookEnrichmentRequest, BookEnrichmentResponse, BookEnrichmentStatus, BookFacts, MAX_BOOKS_PER_REQUEST, TitleReading};
use metadata_contract::{EditionIdentityQuery, LookupStatus, MAX_ISBNS_PER_REQUEST};
use std::collections::BTreeSet;

/// Bump whenever a lookup or merge rule below changes; clients ask again.
pub const POLICY: &str = "books_v47";

/// Collected facts and the subject/identifier projections needed by later lookups.
/// The returned book is written once, after all stages have completed.
struct BookEvidence {
    identifiers: Vec<Identifier>,
    subjects: Vec<BookSubject>,
    metadata: BookMetadata,
    contributors: Option<Vec<Contributor>>,
    description: Option<String>,
    recording: Option<AudibleEnrichment>,
}

struct AudibleEnrichment {
    toc: Option<Vec<BookTocEntry>>,
    candidate: Candidate,
}

impl BookEvidence {
    fn identifiers(&self) -> Vec<Identifier> {
        let mut identifiers = book_model::merge_identifiers(self.identifiers.iter().chain(&self.metadata.identifiers).cloned());
        if let Some(recording) = &self.recording {
            let candidate = &recording.candidate;
            for (scheme, value) in std::iter::once((Scheme::Asin, &candidate.asin)).chain(candidate.isbns.iter().map(|isbn| (Scheme::Isbn, isbn))) {
                if !identifiers.iter().any(|identifier| identifier.scheme() == &scheme) {
                    if let Ok(identifier) = Identifier::new(value, scheme, Scope::Edition) {
                        identifiers.push(identifier);
                    }
                }
            }
        }
        identifiers
    }

    fn merge(self, mut record: BookRecord, needs_description: bool) -> (BookRecord, Option<Vec<BookTocEntry>>) {
        record.book.identifiers = self.identifiers();
        record.book.subjects = self.subjects;
        record.book.collections = book_model::merge_collections(std::mem::take(&mut record.book.collections).into_iter().chain(self.metadata.collections));
        if record.book.languages.is_empty() {
            record.book.languages = self.metadata.languages;
        }
        if record.book.publishers.is_empty() {
            record.book.publishers = self.metadata.publishers;
        }
        record.book.year = record.book.year.or(self.metadata.year);
        record.book.first_publication_year = record.book.first_publication_year.or(self.metadata.first_publication_year.filter(|year| record.book.year.is_none_or(|edition| *year <= edition)));
        if let Some(contributors) = self.contributors {
            record.contributors = contributors;
        }
        record.description = self.description.unwrap_or_default();
        let mut toc = None;
        if let Some(recording) = self.recording {
            let candidate = recording.candidate;
            if record.book.publishers.is_empty() {
                if let Some(name) = candidate.publisher.filter(|name| !name.trim().is_empty()) {
                    record.book.publishers.push(name.trim().to_owned());
                }
            }
            if needs_description && record.description.is_empty() {
                record.description = candidate.description.filter(|text| !text.trim().is_empty()).unwrap_or_default();
            }
            toc = recording.toc;
        }
        (record, toc)
    }
}

#[derive(Default)]
struct LookupFailures(Vec<(BookEnrichmentFailure, String)>);

impl LookupFailures {
    fn keep<T>(&mut self, stage: BookEnrichmentFailure, result: Result<T, MetadataError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::warn!(?stage, %error, "book enrichment stage failed; retaining other results");
                self.0.push((stage, error.to_string()));
                None
            }
        }
    }
}

impl MetadataService {
    pub(crate) async fn enrich_books(&self, request: BookEnrichmentRequest) -> Result<BookEnrichmentResponse, MetadataError> {
        if request.books.is_empty() || request.books.len() > MAX_BOOKS_PER_REQUEST {
            return Err(MetadataError::from(format!("between 1 and {MAX_BOOKS_PER_REQUEST} books are required")));
        }
        // Books wait on independent network fallbacks; database work is
        // already bounded by the query slots.
        let results = futures_util::future::join_all(request.books.into_iter().map(|facts| self.enrich_book(facts))).await;
        Ok(BookEnrichmentResponse { policy: POLICY.to_owned(), results })
    }

    async fn enrich_book(&self, facts: BookFacts) -> BookEnrichment {
        use BookEnrichmentFailure::{Cover, Lookup};

        let mut failures = LookupFailures::default();
        let original = BookRecord { metadata: facts.record, description: String::new() };
        let mut embedded = BookMetadata { identifiers: original.book.identifiers.clone(), subjects: original.book.subjects.clone(), ..Default::default() };
        failures.keep(Lookup, embedded.infer_embedded_subject_isbns().map_err(|error| MetadataError::from(error.to_string())));
        let mut evidence = BookEvidence { metadata: BookMetadata::default(), identifiers: embedded.identifiers, subjects: embedded.subjects, contributors: None, description: None, recording: None };
        let mut lookups = Lookups::new();
        let mut works = Vec::new();
        let mut found = false;
        let base = identity_query(&original);

        if !evidence.subjects.iter().any(|subject| subject.source().starts_with("manual:")) {
            let previous_count = evidence.subjects.len();
            classification::clear_borrowed(&mut evidence.subjects);
            found |= evidence.subjects.len() != previous_count;
            if !has_specific_lcc(&evidence.subjects) {
                let isbns = classification_isbns(&evidence.identifiers);
                if let Some(selected) = failures.keep(Lookup, self.isbn_subjects(&evidence.identifiers, &isbns, &mut lookups, facts.needs_description).await).flatten() {
                    found |= failures.keep(Lookup, selected.apply(&mut evidence.subjects)).unwrap_or(false);
                }
            }
            if !has_specific_lcc(&evidence.subjects) && !original.title.trim().is_empty() {
                let isbns = canonical_isbns(&evidence.identifiers);
                if let Some((selected, isbn)) = failures.keep(Lookup, self.identity_subjects(&base, &isbns, &facts.readings, &mut works).await) {
                    found |= failures.keep(Lookup, selected.apply(&mut evidence.subjects)).unwrap_or(false);
                    if let Some(isbn) = isbn.filter(|_| !gutenberg_identifier(&original)) {
                        if failures.keep(Lookup, add_isbn(&mut evidence.identifiers, &isbn)).unwrap_or(false) {
                            found = true;
                            let isbns = canonical_isbns(&evidence.identifiers);
                            if let Some(selected) = failures.keep(Lookup, self.isbn_subjects(&evidence.identifiers, &isbns, &mut lookups, facts.needs_description).await).flatten() {
                                found |= failures.keep(Lookup, selected.apply(&mut evidence.subjects)).unwrap_or(false);
                            }
                        }
                    }
                }
            }
            found |= super::source_subjects::recover(&mut evidence.subjects);
        }

        let isbns = canonical_isbns(&evidence.identifiers);
        if !isbns.is_empty() {
            failures.keep(Lookup, self.lookup_isbns(&isbns, &mut lookups, facts.needs_description).await);
            evidence.contributors = failures.keep(Lookup, resolve_authors(&original, &isbns, &lookups)).flatten();
            found |= evidence.contributors.is_some();
            if facts.needs_description {
                evidence.description = unique_description(&isbns, &lookups);
                found |= evidence.description.is_some();
            }
        }
        if facts.needs_description && evidence.description.is_none() {
            let mut query = base.clone();
            if let Some(contributors) = &evidence.contributors {
                query.authors = contributors.iter().filter(|credit| credit.role_code() == AUTHOR_MARC_RELATOR_CODE).map(|credit| credit.name().to_owned()).collect();
            }
            evidence.description = failures.keep(Lookup, self.work_description(query, isbns, &facts.readings, &works).await).flatten();
            found |= evidence.description.is_some();
        }

        let mut metadata_queries = vec![base.clone()];
        metadata_queries.extend(alternatives::queries(&base, &facts.readings));
        let metadata_isbns = canonical_isbns(&evidence.identifiers);
        // Related print ISBNs can supply work evidence, but not this file's edition details.
        let edition_isbns = if gutenberg_identifier(&original) { Vec::new() } else { canonical_isbns(&original.book.identifiers.iter().filter(|id| id.scope() == Scope::Book).cloned().collect::<Vec<_>>()) };
        if let Some(metadata) = failures.keep(
            Lookup,
            run_database(self.clone(), move |service| service.state.works.metadata(&metadata_queries, &metadata_isbns, &edition_isbns, &works))
                .await
                .map_err(|error| MetadataError::from(format!("book metadata lookup worker failed: {error}")))
                .and_then(|result| result),
        ) {
            evidence.metadata = metadata;
        }

        let mut cover = None;
        if let Some(request) = facts.recording.filter(|_| facts.audiobook) {
            let response = self.state.audible.lookup(request).await;
            match response.status {
                AudibleStatus::Supported => {
                    if let Some(recording) = failures.keep(Lookup, recording_evidence(response)) {
                        found = true;
                        if facts.needs_cover {
                            cover = failures.keep(Cover, self.resolve_audible_cover(&recording.candidate.asin, &recording.candidate.region).await).flatten();
                        }
                        evidence.recording = Some(recording);
                    }
                }
                AudibleStatus::Unavailable => {
                    failures.keep::<()>(Lookup, Err(MetadataError::from(format!("audiobook lookup unavailable: {}", response.detail))));
                }
                AudibleStatus::NoMatch | AudibleStatus::Ambiguous => {}
            }
        }
        if facts.needs_cover && cover.is_none() {
            let isbns = canonical_isbns(&evidence.identifiers());
            if !isbns.is_empty() {
                cover = failures.keep(Cover, self.resolve_isbn_cover(&isbns).await).flatten();
            }
        }
        let (record, toc) = evidence.merge(original.clone(), facts.needs_description);
        found |= cover.is_some() || record != original;
        let status = if found {
            BookEnrichmentStatus::Found
        } else if failures.0.is_empty() {
            BookEnrichmentStatus::NoMatch
        } else {
            BookEnrichmentStatus::Failed
        };
        let failure = failures.0.iter().find(|(stage, _)| *stage == Lookup).or_else(|| failures.0.first()).map(|(stage, _)| *stage);
        let detail = failures.0.into_iter().map(|(_, detail)| detail).collect::<Vec<_>>().join("; ");
        BookEnrichment { key: facts.key, status, record: found.then_some(record), toc, cover, failure, detail }
    }

    /// Looks up every ISBN not already in `lookups`. Retains completed batches
    /// even when a later batch fails; other enrichment stages can use them.
    async fn lookup_isbns(&self, isbns: &[String], lookups: &mut Lookups, needs_description: bool) -> Result<(), MetadataError> {
        let missing = isbns.iter().filter(|isbn| !lookups.contains_key(*isbn)).cloned().collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        for chunk in missing.chunks(MAX_ISBNS_PER_REQUEST) {
            let request = chunk.to_vec();
            let response = run_database(self.clone(), move |service| service.enrich_rich(request, needs_description)).await.map_err(|error| MetadataError::from(format!("lookup worker failed: {error}")))??;
            for result in response {
                let requested = book_model::canonical_isbn(&result.requested_isbn).unwrap_or_else(|| result.requested_isbn.clone());
                if let Some(isbn13) = result.canonical_isbn13.as_ref().filter(|isbn13| isbn13.as_str() != requested.as_str()) {
                    lookups.insert(isbn13.clone(), result.clone());
                }
                lookups.insert(requested, result);
            }
        }
        if let Some(omitted) = isbns.iter().find(|isbn| !lookups.contains_key(*isbn)) {
            return Err(MetadataError::from(format!("metadata lookup omitted ISBN {omitted}")));
        }
        Ok(())
    }

    async fn isbn_subjects(&self, identifiers: &[Identifier], isbns: &[String], lookups: &mut Lookups, needs_description: bool) -> Result<Option<SubjectEvidence>, MetadataError> {
        self.lookup_isbns(isbns, lookups, needs_description).await?;
        Ok(SubjectEvidence::isbns(identifiers, isbns, lookups))
    }

    /// Author names selected from ISBN evidence also apply to this later query.
    async fn work_description(&self, query: EditionIdentityQuery, isbns: Vec<String>, readings: &[TitleReading], works: &[ResolvedWork]) -> Result<Option<String>, MetadataError> {
        let mut queries = vec![query.clone()];
        queries.extend(alternatives::queries(&query, readings));
        let works = works.to_vec();
        run_database(self.clone(), move |service| service.state.works.description(&queries, &isbns, &works)).await.map_err(|error| MetadataError::from(format!("description worker failed: {error}")))?
    }

    async fn resolve_identity_query(&self, query: &EditionIdentityQuery, isbns: &[String], works: &mut Vec<ResolvedWork>) -> Result<SubjectEvidence, MetadataError> {
        let query = query.clone();
        let isbns = isbns.to_vec();
        let (result, work) = run_database(self.clone(), move |service| service.state.works.resolve_subjects(&query, &isbns, service)).await.map_err(|error| MetadataError::from(format!("lookup worker failed: {error}")))??;
        works.push(work);
        Ok(result)
    }

    /// Select subject evidence once for each reading. An exact identity can
    /// supply an ISBN only when it supplied no classifications or consensus.
    async fn identity_subjects(&self, base: &EditionIdentityQuery, isbns: &[String], readings: &[TitleReading], works: &mut Vec<ResolvedWork>) -> Result<(SubjectEvidence, Option<String>), MetadataError> {
        let mut selected = self.resolve_identity_query(base, isbns, works).await?;
        if !selected.supported {
            for query in alternatives::queries(base, readings) {
                let mut subjects = self.resolve_identity_query(&query, isbns, works).await?;
                if subjects.supported {
                    subjects.isbn = None;
                    selected = subjects;
                    break;
                }
            }
        }
        let isbn = selected.isbn.take();
        Ok((selected, isbn))
    }
}

/// Gutenberg's package date is frequently an ebook release date. Keep the
/// displayed year, but do not use it to select a print edition or its ISBN.
fn gutenberg_identifier(record: &BookDetails) -> bool {
    record.book.identifiers.iter().any(|identifier| {
        reqwest::Url::parse(identifier.value()).ok().is_some_and(|url| {
            let path = url.path().trim_matches('/');
            let id = path.strip_prefix("ebooks/").unwrap_or(path);
            matches!(url.host_str(), Some("gutenberg.org" | "www.gutenberg.org")) && !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
        })
    })
}

fn identity_query(record: &BookDetails) -> EditionIdentityQuery {
    let title = record.subtitle.as_deref().filter(|subtitle| !subtitle.trim().is_empty()).map_or_else(|| record.title.clone(), |subtitle| format!("{}: {subtitle}", record.title));
    EditionIdentityQuery {
        query_id: "0".to_owned(),
        title,
        authors: record.authors().map(|author| author.name().to_owned()).collect(),
        author_surname: None,
        publishers: record.book.publishers.clone(),
        book_year: if gutenberg_identifier(record) { None } else { record.book.year },
    }
}

/// Retain the selected recording as evidence; the final merge applies its fields.
fn recording_evidence(response: LookupResponse) -> Result<AudibleEnrichment, MetadataError> {
    let candidate = response
        .candidates
        .into_iter()
        .find(|candidate| Some(&candidate.asin) == response.selected_asin.as_ref() && Some(&candidate.region) == response.selected_region.as_ref())
        .ok_or_else(|| MetadataError::from("supported audiobook response has no selected recording".to_owned()))?;
    let toc = response.chapter_plan.map(|plan| plan.chapters.into_iter().map(|chapter| BookTocEntry { title: chapter.title, target: BookLocation::Audiobook(chapter.start_ms), children: Vec::new() }).collect());
    Ok(AudibleEnrichment { toc, candidate })
}

/// Authority identities for the book's author credits. When every ISBN
/// record agrees on one authoritative author list it replaces the author
/// credits; otherwise credits whose names match uniquely gain an identity.
fn resolve_authors(record: &BookDetails, isbns: &[String], lookups: &Lookups) -> Result<Option<Vec<Contributor>>, MetadataError> {
    let available = isbns.iter().filter_map(|isbn| lookups.get(isbn)).collect::<Vec<_>>();
    let authoritative = available.iter().filter_map(|result| authoritative_author_resolutions(result)).collect::<Vec<_>>();
    if let Some(authors) = authoritative.first() {
        if authoritative.iter().any(|other| other != authors) {
            return Ok(None);
        }
        let mut contributors = Vec::with_capacity(record.contributors.len());
        for author in authors {
            contributors.push(Contributor::with_id(author_id(&author.external_id), &author.name, AUTHOR_MARC_RELATOR_CODE).map_err(|error| MetadataError::from(error.to_string()))?);
        }
        contributors.extend(record.contributors.iter().filter(|contributor| contributor.role_code() != AUTHOR_MARC_RELATOR_CODE).cloned());
        return Ok((contributors != record.contributors).then_some(contributors));
    }
    let Some(result) = available.iter().copied().find(|result| !result.matches.is_empty()) else { return Ok(None) };
    if matches!(result.status, LookupStatus::NoMatch | LookupStatus::InvalidIsbn) {
        return Ok(None);
    }
    let merged = merge_rich_matches(&result.matches);
    let credits = record.contributors.iter().enumerate().filter(|(_, contributor)| contributor.role_code() == AUTHOR_MARC_RELATOR_CODE).map(|(position, contributor)| (position, contributor.name())).collect::<Vec<_>>();
    let resolutions = match_author_resolutions(&credits, &merged.authors);
    let mut contributors = record.contributors.clone();
    for resolution in resolutions {
        let credit = &record.contributors[resolution.position];
        let resolved = Contributor::with_id(author_id(&resolution.external_id), credit.name(), credit.role_code()).map_err(|error| MetadataError::from(error.to_string()))?;
        contributors[resolution.position] = resolved;
    }
    Ok((contributors != record.contributors).then_some(contributors))
}

/// Every device derives the same identity for an authority-resolved author,
/// from the key `external_author_identity` produced.
fn author_id(external_id: &str) -> AgentId {
    book_model::agent_id_from_migration_seed(format!("external-author:{external_id}").as_bytes())
}

/// A description only when every record for the book's ISBNs agrees.
fn unique_description(isbns: &[String], lookups: &Lookups) -> Option<String> {
    crate::source::descriptions::unique(isbns.iter().filter_map(|isbn| lookups.get(isbn)).flat_map(|result| &result.matches).filter_map(|matched| matched.description.as_deref()).map(str::trim).filter(|text| !text.is_empty()))
}

/// Every ISBN as its ISBN-13, so both forms of one edition compare equal.
fn isbn_key(value: &str) -> Option<String> {
    let isbn = book_model::from_metadata_value(value)?;
    if isbn.len() == 13 {
        return Some(isbn);
    }
    let mut isbn13 = format!("978{}", &isbn[..9]);
    let sum: u32 = isbn13.bytes().enumerate().map(|(i, c)| u32::from(c - b'0') * if i % 2 == 0 { 1 } else { 3 }).sum();
    isbn13.push(char::from(b'0' + ((10 - sum % 10) % 10) as u8));
    Some(isbn13)
}

fn canonical_isbns(identifiers: &[Identifier]) -> Vec<String> {
    identifiers.iter().filter(|id| id.scheme() == &Scheme::Isbn).filter_map(|id| id.canonical_value()).collect::<BTreeSet<_>>().into_iter().collect()
}

/// Records an edition ISBN unless the book already has one.
fn add_isbn(identifiers: &mut Vec<Identifier>, isbn: &str) -> Result<bool, MetadataError> {
    if isbn_key(isbn).is_none() {
        return Ok(false);
    }
    if identifiers.iter().any(|id| id.scheme() == &Scheme::Isbn && id.canonical_value().is_some()) {
        return Ok(false);
    }
    identifiers.push(Identifier::new(isbn, Scheme::Isbn, Scope::Edition).map_err(|error| MetadataError::from(error.to_string()))?);
    Ok(true)
}

/// Reference ISBNs retain their lookup order. Both forms of one ISBN share a query.
fn classification_isbns(identifiers: &[Identifier]) -> Vec<String> {
    let mut isbns = related_isbn::lookup_candidates(identifiers);
    isbns.extend(identifiers.iter().filter(|id| id.scheme() == &Scheme::Isbn).filter_map(|id| id.canonical_value().as_deref().and_then(book_model::from_metadata_value)));
    let mut checked = BTreeSet::new();
    isbns.retain(|isbn| isbn_key(isbn).is_some_and(|key| checked.insert(key)));
    isbns
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::tests::snapshot_from;
    use subject_projection::{BISAC_SYSTEM_ID, LCC_SYSTEM_ID, project_subject_codes, project_subject_concepts, unified_concept_id, unified_subject_paths};

    #[test]
    fn ebook_release_year_does_not_rank_print_editions_or_rewrite_the_year() {
        let mut facts = facts("Peter Pan", None);
        facts.record.book.year = Some(2008);
        assert_eq!(identity_query(&facts.record).book_year, Some(2008));
        facts.record.book.identifiers.push(Identifier::new("http://www.gutenberg.org/ebooks/16", Scheme::Other("URI".into()), Scope::Book).unwrap());
        assert_eq!(identity_query(&facts.record).book_year, None);
        assert_eq!(facts.record.book.year, Some(2008));
    }

    #[tokio::test]
    async fn unindexed_book_with_an_exact_source_heading_gets_subjects() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        let mut request = facts("The Thing in the Attic", None);
        request.needs_cover = false;
        request.record.book.subjects.push(BookSubject::new(None, "Science fiction", "dc:subject", None, None).unwrap());
        let result = enrich(&service, request).await;
        assert_eq!(result.status, BookEnrichmentStatus::Found);
        let record = result.record.unwrap();
        let expected = unified_subject_paths(BISAC_SYSTEM_ID, "FIC028000").iter().filter_map(|path| unified_concept_id(path)).collect::<BTreeSet<_>>();
        let actual = project_subject_concepts(&project_subject_codes(&record.book.subjects)).into_iter().map(|(_, concept)| concept).collect::<BTreeSet<_>>();
        assert!(!expected.is_empty());
        assert!(expected.is_subset(&actual), "expected classifications {expected:?}, got {actual:?}");
    }

    #[test]
    fn broad_and_unsupported_lcc_codes_do_not_end_subject_lookup() {
        for (code, expected) in [("B", false), ("DA", false), ("BF", false), ("JC", false), ("E3002", false), ("JC99999", false), ("E757 .A37 1985", true), ("JC143", true)] {
            let mut metadata = BookMetadata::default();
            metadata.subjects.push(BookSubject::new(None, code, "catalog:gutenberg.org", Some("lcc".into()), Some(code.into())).unwrap());
            assert_eq!(has_specific_lcc(&metadata.subjects), expected, "{code}");
        }
    }

    #[tokio::test]
    async fn broad_source_lcc_is_preserved_while_isbn_supplies_specific_classification() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        let mut request = facts("Example LCC Book", Some("9780306406157"));
        request.needs_cover = false;
        let broad = BookSubject::new(None, "E: History of America", "catalog:gutenberg.org", Some("lcc".into()), Some("E".into())).unwrap();
        let heading = BookSubject::new(None, "United States -- History", "catalog:gutenberg.org", Some("lcsh".into()), None).unwrap();
        request.record.book.subjects.extend([broad.clone(), heading.clone()]);
        let result = enrich(&service, request).await;
        assert_eq!(result.status, BookEnrichmentStatus::Found, "{}", result.detail);
        let record = result.record.unwrap();
        assert!(record.book.subjects.contains(&broad));
        assert!(record.book.subjects.contains(&heading));
        assert!(record.book.subjects.iter().any(|subject| subject.code().is_some_and(|code| code.starts_with("E757"))));
    }

    #[tokio::test]
    async fn broad_source_lcc_does_not_block_title_author_classification() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        let mut request = facts("Example LCC Book", None);
        request.needs_cover = false;
        let broad = BookSubject::new(None, "E", "catalog:gutenberg.org", Some("lcc".into()), Some("E".into())).unwrap();
        request.record.book.subjects.push(broad.clone());
        let result = enrich(&service, request).await;
        assert_eq!(result.status, BookEnrichmentStatus::Found, "{}", result.detail);
        let record = result.record.unwrap();
        assert!(record.book.subjects.contains(&broad));
        let expected = unified_subject_paths(LCC_SYSTEM_ID, "E757 .A37 1985").iter().filter_map(|path| unified_concept_id(path)).collect::<BTreeSet<_>>();
        let actual = project_subject_concepts(&project_subject_codes(&record.book.subjects)).into_iter().map(|(_, concept)| concept).collect::<BTreeSet<_>>();
        assert!(!expected.is_empty());
        assert!(expected.is_subset(&actual), "expected classifications {expected:?}, got {actual:?}");
    }

    fn facts(title: &str, isbn: Option<&str>) -> BookFacts {
        let author = Contributor::with_id(book_model::agent_id_from_migration_seed(b"local author"), "Alex Smith", AUTHOR_MARC_RELATOR_CODE).unwrap();
        let mut book = book_model::BookMetadata::default();
        if let Some(isbn) = isbn {
            book.identifiers.push(Identifier::new(isbn, Scheme::Isbn, Scope::Book).unwrap());
        }
        let record = BookRecord { metadata: book_model::BookDetails { title: title.to_owned(), subtitle: None, contributors: vec![author], book: book }, description: "File description.".to_owned() };
        BookFacts { key: "0".to_owned(), record: record.metadata, needs_description: true, audiobook: false, needs_cover: true, readings: Vec::new(), recording: None }
    }

    fn service(directory: &std::path::Path) -> MetadataService {
        let database = snapshot_from(
            directory,
            &[serde_json::json!({
                "key": "/books/OL1M", "title": "Example LCC Book", "works": [{"key": "/works/OL10W"}],
                "authors": [{"key": "/authors/OL20A"}], "isbn_13": ["9780306406157"], "lc_classifications": ["E757 .A37 1985"]
            })],
            &[serde_json::json!({
                "key": "/works/OL10W", "title": "Example LCC Book", "authors": [{"author": {"key": "/authors/OL20A"}}],
                "description": {"type": "/type/text", "value": "Open Library summary."}
            })],
            &[serde_json::json!({"key": "/authors/OL20A", "name": "Alex Smith"})],
        );
        {
            let service = MetadataService::open(&database, &directory.join("demand.sqlite")).unwrap();
            service.state.cache.lock().unwrap().execute("INSERT INTO resolved_cover VALUES('isbn-9780306406157',?1)", [b"cached art".as_slice()]).unwrap();
            service
        }
    }

    async fn enrich(service: &MetadataService, facts: BookFacts) -> BookEnrichment {
        let mut response = service.enrich_books(BookEnrichmentRequest { books: vec![facts] }).await.unwrap();
        assert_eq!(response.policy, POLICY);
        response.results.pop().unwrap()
    }

    #[tokio::test]
    async fn resolved_cover_skips_missing_isbn_and_survives_restart() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        service.state.cache.lock().unwrap().execute("DELETE FROM resolved_cover", []).unwrap();
        let provider = axum::Router::new().route(
            "/b/isbn/:file",
            axum::routing::get(|axum::extract::Path(file): axum::extract::Path<String>| async move {
                if file == "9780306406157-L.jpg" { (axum::http::StatusCode::OK, b"resolved artwork".to_vec()) } else { (axum::http::StatusCode::NOT_FOUND, Vec::new()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, provider).await.unwrap();
        });
        let isbns = vec!["9780131103627".to_owned(), "9780306406157".to_owned()];
        assert!(service.resolve_isbn_cover_at(&isbns[..1], &origin).await.unwrap().is_none());
        let cover = service.resolve_isbn_cover_at(&isbns, &origin).await.unwrap().unwrap();
        assert_eq!(cover.id, "isbn-9780306406157");
        task.abort();
        let reopened = MetadataService::open(&temporary.path().join("snapshot.sqlite"), &temporary.path().join("demand.sqlite")).unwrap();
        assert_eq!(reopened.resolve_isbn_cover_at(&isbns[1..], &origin).await.unwrap(), Some(cover.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, crate::app(reopened)).await.unwrap();
        });
        let http = http_response::client();
        let response = http.get(format!("{origin}/v3/covers/{}", cover.id)).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"resolved artwork");
        assert_eq!(http.get(format!("{origin}/v3/covers/missing")).send().await.unwrap().status(), reqwest::StatusCode::NOT_FOUND);
        task.abort();
    }

    #[tokio::test]
    async fn isbn_book_gains_subjects_author_identity_and_description() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        let result = enrich(&service, facts("Example LCC Book", Some("9780306406157"))).await;

        assert_eq!(result.status, BookEnrichmentStatus::Found, "{}", result.detail);
        let record = result.record.unwrap();
        let expected = unified_subject_paths(LCC_SYSTEM_ID, "E757 .A37 1985").iter().filter_map(|path| unified_concept_id(path)).collect::<BTreeSet<_>>();
        let actual = project_subject_concepts(&project_subject_codes(&record.book.subjects)).into_iter().map(|(_, concept)| concept).collect::<BTreeSet<_>>();
        assert!(!expected.is_empty());
        assert!(expected.is_subset(&actual), "expected classifications {expected:?}, got {actual:?}");
        let expected = author_id("open_library:OL20A");
        assert_eq!(record.contributors[0].agent_id(), expected, "an authority-resolved author gets the same id on every device");
        assert_eq!(record.description, "Open Library summary.", "the server reports its own description, never the file's");
        assert_eq!(result.cover.unwrap().id, "isbn-9780306406157");
    }

    #[tokio::test]
    async fn callers_with_covers_keep_full_metadata_without_artwork_lookup() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        // With no cached cover, requesting one would attempt an external GET.
        service.state.cache.lock().unwrap().execute("DELETE FROM resolved_cover", []).unwrap();
        let mut request = facts("Example LCC Book", Some("9780306406157"));
        request.needs_cover = false;
        let result = enrich(&service, request).await;
        assert_eq!(result.status, BookEnrichmentStatus::Found, "{}", result.detail);
        assert!(result.cover.is_none());
        let record = result.record.unwrap();
        assert_eq!(record.contributors[0].agent_id(), author_id("open_library:OL20A"));
        assert!(record.book.subjects.iter().any(|subject| subject.authority() == Some("lcc")));
        assert_eq!(record.description, "Open Library summary.");
        assert_eq!(service.state.cache.lock().unwrap().query_row("SELECT count(*) FROM resolved_cover", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn old_requests_keep_cover_enrichment_and_new_requests_can_skip_it() {
        let value = serde_json::to_value(facts("Example LCC Book", None)).unwrap();
        let mut old = value.clone();
        old.as_object_mut().unwrap().remove("needs_cover");
        assert!(serde_json::from_value::<BookFacts>(old).unwrap().needs_cover);
        let mut new = value;
        new["needs_cover"] = serde_json::json!(false);
        assert!(!serde_json::from_value::<BookFacts>(new).unwrap().needs_cover);
    }

    #[tokio::test]
    async fn title_only_book_is_classified_through_edition_identity() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        let result = enrich(&service, facts("Example LCC Book", None)).await;

        assert_eq!(result.status, BookEnrichmentStatus::Found, "{}", result.detail);
        let record = result.record.unwrap();
        let expected = unified_subject_paths(LCC_SYSTEM_ID, "E757 .A37 1985").iter().filter_map(|path| unified_concept_id(path)).collect::<BTreeSet<_>>();
        let actual = project_subject_concepts(&project_subject_codes(&record.book.subjects)).into_iter().map(|(_, concept)| concept).collect::<BTreeSet<_>>();
        assert!(!expected.is_empty());
        assert!(expected.is_subset(&actual), "expected classifications {expected:?}, got {actual:?}");
    }

    #[tokio::test]
    async fn unknown_book_is_no_match_and_repeats_identically() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        let first = enrich(&service, facts("A Book Nobody Catalogued", None)).await;
        let second = enrich(&service, facts("A Book Nobody Catalogued", None)).await;

        assert_eq!(first.status, BookEnrichmentStatus::NoMatch, "{}", first.detail);
        assert!(first.record.is_none());
        assert_eq!(serde_json::to_string(&first).unwrap(), serde_json::to_string(&second).unwrap(), "the same facts get the same answer");
    }

    #[tokio::test]
    async fn empty_and_oversized_requests_are_rejected() {
        let temporary = tempfile::tempdir().unwrap();
        let service = service(temporary.path());
        assert!(service.enrich_books(BookEnrichmentRequest { books: Vec::new() }).await.is_err());
        let books = (0..=MAX_BOOKS_PER_REQUEST).map(|_| facts("Example LCC Book", None)).collect();
        assert!(service.enrich_books(BookEnrichmentRequest { books }).await.is_err());
    }
}
