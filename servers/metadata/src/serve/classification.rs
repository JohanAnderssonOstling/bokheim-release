//! One internal evidence result for ISBN and title/author subject lookup.
use super::{
    related_isbn,
    resolution::{merge_rich_matches, rich_subjects, sibling_consensus_subjects},
};
use crate::MetadataError;
use book_model::{BookSubject, Identifier, Scheme};
use metadata_contract::{
    AuthoritySubjectMatch, Classification, ClassificationEvidence, ClassificationMethod, ClassificationScheme, EditionClassificationConsensus, EditionIdentityMatch, EditionIdentityQuery, LookupStatus, RichIsbnMetadataResult, RichWorkMetadataMatch,
    SiblingSubjectConsensus,
};
use std::collections::{BTreeSet, HashMap};
use subject_projection::{has_unified_subjects, BISAC_SYSTEM_ID, LCC_SYSTEM_ID};

const MAX_DIRECT_CLASSIFICATIONS_WITHOUT_CONSENSUS: usize = 12;
const REPLACEABLE_SUBJECT_SOURCES: [&str; 3] = ["dc:subject", "openlibrary:metadata:sibling-edition", "openlibrary:metadata:work"];
const BORROWED_CLASSIFICATION_SOURCES: &[&str] =
    &["metadata:work", "metadata:shared-edition-classification", "metadata:year-only-edition-consensus", "metadata:edition-subject-consensus", "openlibrary:metadata:sibling-edition", "openlibrary:metadata:work"];
pub(super) type Lookups = HashMap<String, RichIsbnMetadataResult>;

#[derive(Default)]
pub(super) struct SubjectEvidence {
    matched: RichWorkMetadataMatch,
    consensus: Option<SiblingSubjectConsensus>,
    replace_union: bool,
    pub(super) supported: bool,
    pub(super) found: bool,
    pub(super) isbn: Option<String>,
}

impl SubjectEvidence {
    pub(super) fn isbns(identifiers: &[Identifier], isbns: &[String], lookups: &Lookups) -> Option<Self> {
        let exact_isbns = identifiers.iter().filter(|id| id.scheme() == &Scheme::Isbn).filter_map(|id| book_model::from_metadata_value(id.value())).collect::<BTreeSet<_>>();
        let reference_isbns = related_isbn::lookup_candidates(identifiers).into_iter().collect::<BTreeSet<_>>();
        let mut consensus = EditionClassificationConsensus::default();
        let mut matched_records = Vec::new();
        for isbn in isbns {
            let Some(result) = lookups.get(isbn) else { continue };
            if result.matches.is_empty() || !matches!(result.status, LookupStatus::Matched | LookupStatus::Ambiguous) {
                continue;
            }
            let matches = if reference_isbns.contains(isbn) && !exact_isbns.contains(isbn) {
                vec![related_isbn::classification_record({
                    let mut codes = related_isbn::classifications(result.matches.iter().map(|record| (record.classifications.as_slice(), ClassificationEvidence {
                        method: ClassificationMethod::LocalPrintIsbnVerifiedTitleAuthor,
                        isbn13: isbn.clone(),
                        open_library_work_id: record.open_library_work_id.clone().unwrap_or_default(),
                        open_library_edition_id: record.exact_edition_ids.first().cloned().unwrap_or_default(),
                    })));
                    codes.sort();
                    codes.dedup();
                    for code in &mut codes {
                        for evidence in &mut code.evidence {
                            if evidence.method == ClassificationMethod::LocalPrintIsbnVerifiedTitleAuthor {
                                evidence.method = ClassificationMethod::LocalIsbnReference;
                            }
                        }
                    }
                    codes
                })]
            } else {
                let mut matches = result.matches.clone();
                if !exact_isbns.contains(isbn) {
                    consensus.record_alternative_matches(&mut matches, isbn);
                }
                matches
            };
            matched_records.extend(matches);
        }
        let alternative = consensus.classifications();
        if matched_records.is_empty() {
            return None;
        }
        let has_classifications = !alternative.is_empty() || matched_records.iter().any(|matched| !matched.classifications.is_empty());
        let mut matched = merge_rich_matches(&matched_records);
        matched.classifications.extend(alternative);
        matched.classifications.sort();
        matched.classifications.dedup();
        Some(Self { matched, replace_union: has_classifications, found: true, ..Default::default() })
    }

    /// Exact publication evidence keeps its own ISBN and author checks.
    pub(super) fn edition(query: &EditionIdentityQuery, isbns: &[String], matched: EditionIdentityMatch) -> Self {
        let codes = related_isbn::edition_classifications(query, isbns, &matched);
        let mut selected = Self::classified(codes, None);
        selected.isbn = (!selected.found).then_some(matched.canonical_isbn13);
        selected
    }

    pub(super) fn authority(query: &EditionIdentityQuery, matched: Option<&AuthoritySubjectMatch>) -> Self {
        let codes = matched.and_then(|matched| metadata_contract::authority_subjects::classification_record(query, matched)).map(|record| record.classifications).unwrap_or_default();
        Self::classified(codes, None)
    }

    pub(super) fn consensus(consensus: SiblingSubjectConsensus) -> Self {
        Self::classified(consensus.classifications.clone(), Some(consensus))
    }

    fn classified(codes: Vec<Classification>, consensus: Option<SiblingSubjectConsensus>) -> Self {
        let consensus = consensus.filter(|consensus| !consensus.subjects.is_empty());
        let supported = consensus.is_some()
            || codes.iter().any(|code| match code.scheme {
                ClassificationScheme::LibraryOfCongress => has_unified_subjects(LCC_SYSTEM_ID, &code.notation),
                ClassificationScheme::Bisac => has_unified_subjects(BISAC_SYSTEM_ID, &code.notation),
                _ => false,
            });
        let found = !codes.is_empty() || consensus.is_some();
        let consensus = codes.is_empty().then_some(consensus).flatten();
        Self { matched: related_isbn::classification_record(codes), consensus, supported, found, ..Default::default() }
    }

    pub(super) fn apply(self, subjects: &mut Vec<BookSubject>) -> Result<bool, MetadataError> {
        if self.replace_union && subjects.len() > MAX_DIRECT_CLASSIFICATIONS_WITHOUT_CONSENSUS && self.matched.classifications.len() < subjects.len() {
            let replaceable =
                subjects.iter().filter(|subject| subject.authority().is_some_and(|authority| authority.eq_ignore_ascii_case("lcc")) && REPLACEABLE_SUBJECT_SOURCES.contains(&subject.source())).map(subject_key).collect::<BTreeSet<_>>();
            subjects.retain(|subject| !replaceable.contains(&subject_key(subject)));
        }
        let additions = match self.consensus {
            Some(consensus) => sibling_consensus_subjects(&consensus)?,
            None => rich_subjects(&self.matched)?,
        };
        for subject in additions {
            if !subjects.contains(&subject) {
                subjects.push(subject);
            }
        }
        Ok(self.found)
    }
}

pub(super) fn clear_borrowed(subjects: &mut Vec<BookSubject>) {
    subjects.retain(|subject| {
        subject.source() != subject_projection::EDITION_SUBTREE_CONSENSUS_SOURCE
            && !(subject.authority().is_some_and(|authority| matches!(authority.to_ascii_lowercase().as_str(), "lcc" | "bisac" | "ddc" | "unified")) && BORROWED_CLASSIFICATION_SOURCES.contains(&subject.source()))
    });
}

pub(super) fn has_specific_lcc(subjects: &[BookSubject]) -> bool {
    subjects.iter().any(|subject| subject.authority().is_some_and(|authority| authority.eq_ignore_ascii_case("lcc")) && subject.code().is_some_and(subject_projection::is_specific_lcc_code))
}

fn subject_key(subject: &BookSubject) -> (String, String) {
    (subject.authority().unwrap_or_default().to_ascii_lowercase(), subject.code().unwrap_or_else(|| subject.name()).to_owned())
}
