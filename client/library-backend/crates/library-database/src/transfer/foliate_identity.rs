//! Recover Foliate identity after its CFI changes and custom fields disappear.
use book_model::{Annotation, AnnotationAnchor};
use std::collections::{HashMap, HashSet};

/// Match a complete Foliate annotation list to one book's history, including
/// tombstones. Creation times are evidence only when the old location vanished
/// and the match is unique on both sides. Quotes are never used as identity.
pub(super) fn match_foliate_annotations(incoming: &mut Vec<Annotation>, history: &[Annotation]) -> Vec<Option<usize>> {
    let locations = incoming.iter().filter_map(|a| a.anchor.epub_cfi_value().map(|cfi| (a.book_id, cfi))).collect::<HashSet<_>>();
    let mut ids = HashMap::new();
    let mut anchors = HashMap::<_, Vec<_>>::new();
    for (index, annotation) in history.iter().enumerate() {
        if !matches!(&annotation.anchor, AnnotationAnchor::EpubCfi { .. }) {
            continue;
        }
        ids.insert((annotation.book_id, annotation.id.as_str()), index);
        if let Some(cfi) = annotation.anchor.epub_cfi_value() {
            anchors.entry((annotation.book_id, cfi)).or_default().push(index);
        }
    }
    let mut used = HashSet::new();
    let mut matched = vec![Ok(None); incoming.len()];
    let mut incoming_times = HashMap::<_, usize>::new();
    // Reserve every explicit identity/location before considering creation time.
    // A later record may still carry the ID of an earlier record's candidate.
    for (slot, annotation) in matched.iter_mut().zip(incoming.iter()) {
        *incoming_times.entry((annotation.book_id, annotation.created_at)).or_default() += 1;
        let candidate = if let Some(index) = ids.get(&(annotation.book_id, annotation.id.as_str())) {
            Some(*index)
        } else {
            match annotation.anchor.epub_cfi_value().and_then(|cfi| anchors.get(&(annotation.book_id, cfi))).map(Vec::as_slice) {
                None | Some([]) => None,
                Some([index]) => Some(*index),
                _ => {
                    *slot = Err(());
                    continue;
                }
            }
        };
        if let Some(index) = candidate {
            if !used.insert(index) {
                *slot = Err(());
                continue;
            }
            *slot = Ok(Some(index));
        }
    }
    let mut created = HashMap::<_, Vec<_>>::new();
    for (index, annotation) in history.iter().enumerate() {
        if !used.contains(&index)
            && annotation.created_at > 0
            && matches!(&annotation.anchor, AnnotationAnchor::EpubCfi { .. })
            && let Some(cfi) = annotation.anchor.epub_cfi_value()
            && !locations.contains(&(annotation.book_id, cfi))
        {
            created.entry((annotation.book_id, annotation.created_at)).or_default().push(index);
        }
    }
    for (slot, annotation) in matched.iter_mut().zip(incoming.iter()) {
        if *slot != Ok(None) || annotation.created_at == 0 {
            continue;
        }
        match created.get(&(annotation.book_id, annotation.created_at)).map(Vec::as_slice) {
            None | Some([]) => {}
            Some([index]) if incoming_times[&(annotation.book_id, annotation.created_at)] == 1 => *slot = Ok(Some(*index)),
            _ => *slot = Err(()),
        }
    }
    let mut slots = matched.iter();
    incoming.retain(|_| slots.next().unwrap().is_ok());
    matched.into_iter().filter_map(Result::ok).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use book_model::AnnotationStyle;
    use content_address::BookId;

    fn note(id: &str, location: &str, created_at: u64) -> Annotation {
        Annotation {
            kind: book_model::AnnotationKind::Passage,
            source: book_model::AnnotationSource::User,
            recurrence: None,
            id: id.into(),
            book_id: BookId::from_initial_content((blake3::hash(b"book")).into()),
            anchor: AnnotationAnchor::epub_publication_cfi(location),
            exact_text: "Repeated quote".into(),
            note: String::new(),
            style: AnnotationStyle::Highlight,
            color: 0xffff00,
            created_at,
            modified_at: created_at,
            deleted: false,
            toc_ordinal: None,
            progress: None,
        }
    }
    #[test]
    fn moves_and_tombstones_keep_identity_without_using_the_quote() {
        let mut saved = note("saved", "old", 7);
        saved.deleted = true;
        assert_eq!(match_foliate_annotations(&mut vec![note("new-cfi-id", "moved", 7)], &[saved.clone()]), vec![Some(0)]);
        assert_eq!(match_foliate_annotations(&mut vec![note("another", "other", 8)], &[saved]), vec![None]);
    }
    #[test]
    fn existing_location_prevents_a_new_highlight_being_treated_as_a_move() {
        let saved = note("saved", "old", 7);
        assert_eq!(match_foliate_annotations(&mut vec![note("new", "new", 7), note("old-cfi-id", "old", 7)], &[saved]), vec![None, Some(0)]);
    }
    #[test]
    fn explicit_identity_is_reserved_before_creation_fallback() {
        let saved = note("saved", "old", 7);
        assert_eq!(match_foliate_annotations(&mut vec![note("new", "new", 7), note("saved", "moved", 7)], &[saved]), vec![None, Some(0)]);
    }
    #[test]
    fn ambiguous_moves_are_skipped_in_both_directions() {
        assert!(match_foliate_annotations(&mut vec![note("moved", "new", 7)], &[note("a", "old-a", 7), note("b", "old-b", 7)]).is_empty());
        assert!(match_foliate_annotations(&mut vec![note("a", "new-a", 7), note("b", "new-b", 7)], &[note("old", "old", 7)]).is_empty());
    }
    #[test]
    fn missing_dates_and_other_books_are_not_matched() {
        assert_eq!(match_foliate_annotations(&mut vec![note("new", "new", 0)], &[note("old", "old", 0)]), vec![None]);
        let mut other = note("old", "old", 7);
        other.book_id = BookId::from_initial_content((blake3::hash(b"other")).into());
        assert_eq!(match_foliate_annotations(&mut vec![note("new", "new", 7)], &[other]), vec![None]);
    }
}
