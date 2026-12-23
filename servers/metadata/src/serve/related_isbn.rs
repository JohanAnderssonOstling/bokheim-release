//! Pure verification policy; callers perform ISBN requests without uploading book bytes.
use metadata_contract::{
    matching::{author_match_keys, matching_author_count, matching_edition_author_count, NormalizedTitle},
    Classification, ClassificationEvidence, ClassificationMethod, ClassificationScheme, EditionIdentityMatch, EditionIdentityQuery, EvidenceScope, RichWorkMetadataMatch,
};

/// All checksum-valid ISBN references identified as a candidate edition of this
/// book at ingestion time (see `book_inspection::evidence::apply_evidence`).
/// These can identify another format of the book; they are not edition identities.
pub fn lookup_candidates(identifiers: &[book_model::Identifier]) -> Vec<String> {
    identifiers.iter().filter(|identifier| identifier.scheme() == &book_model::Scheme::Isbn && identifier.scope() == book_model::Scope::Edition).filter_map(book_model::Identifier::canonical_value).collect()
}

/// Transfer the LCC codes from the exact publication selected by `work_editions::exact`.
/// A verified printed ISBN and a title/author fallback keep different provenance.
pub fn edition_classifications(query: &EditionIdentityQuery, printed: &[String], matched: &EditionIdentityMatch) -> Vec<Classification> {
    let title = NormalizedTitle::new(&query.title);
    let verified = title.full.len() >= 5 && !query.authors.is_empty()
        && query.authors.iter().all(|a| author_match_keys(a).iter().any(|k| k.split_whitespace().count() >= 2))
        && title.matches(&NormalizedTitle::new(&matched.full_title())) && matching_author_count(&query.authors, &matched.authors) > 0
        && printed.contains(&matched.canonical_isbn13);
    if !verified && matching_edition_author_count(query, matched) == 0 {
        return Vec::new();
    }
    let evidence = ClassificationEvidence {
        method: if verified { ClassificationMethod::LocalPrintIsbnVerifiedTitleAuthor } else { ClassificationMethod::LocalTitleAuthorAfterIsbnMiss },
        isbn13: matched.canonical_isbn13.clone(),
        open_library_work_id: if verified { String::new() } else { matched.open_library_work_id.clone().unwrap_or_default() },
        open_library_edition_id: if verified { String::new() } else { matched.open_library_edition_id.clone() },
    };
    let mut codes = classifications(std::iter::once((matched.classifications.as_slice(), evidence)));
    if verified {
        codes.sort();
        codes.dedup();
    }
    codes
}

/// Collect valid classifications from verified records. Transfer classifications only,
/// never a print edition's identifiers, work identity, description or entities.
pub fn classifications<'a>(records: impl IntoIterator<Item = (&'a [Classification], ClassificationEvidence)>) -> Vec<Classification> {
    let mut accepted = Vec::new();
    for (codes, evidence) in records {
        for code in codes.iter().filter(|c| c.scheme == ClassificationScheme::LibraryOfCongress && metadata_contract::classification_consensus_notation(c.scheme, &c.notation).is_some()) {
            let mut code = code.clone();
            code.source = EvidenceScope::Work;
            code.evidence.push(evidence.clone());
            accepted.push(code);
        }
    }
    accepted
}

pub fn classification_record(classifications: Vec<Classification>) -> RichWorkMetadataMatch {
    RichWorkMetadataMatch { open_library_work_id: None, exact_edition_ids: Vec::new(), classifications, authors: Vec::new(), description: None, subjects: Vec::new() }
}

/// Keep the supporting print ISBN in the persisted subject's provenance.
pub fn subject(code: &Classification) -> Option<book_model::BookSubject> {
    if let Some(evidence) = code.evidence.iter().find(|e| e.method == ClassificationMethod::LocalIsbnReference) {
        return book_model::BookSubject::new(None, &code.notation, format!("inspection:isbn-reference:{}", evidence.isbn13), Some("lcc".into()), Some(code.notation.clone())).ok();
    }
    let evidence = code.evidence.iter().find(|e| e.method == ClassificationMethod::LocalPrintIsbnVerifiedTitleAuthor)?;
    book_model::BookSubject::new(None, &code.notation, format!("inspection:verified-print-isbn:{}", evidence.isbn13), Some("lcc".into()), Some(code.notation.clone())).ok()
}
