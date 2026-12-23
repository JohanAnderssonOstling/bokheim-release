//! Annotation data supplied to the common sidebar controller.

use std::borrow::Cow;

use super::annotations::annotation_matches;
use super::model::{ChapterGroups, RowKey, SidebarData, SidebarRow};
use crate::settings::ListTab;
use book_model::RecurringScope;
use library_backend::Annotation;
use ui_text::text;

pub(crate) fn annotation_data(mut groups: ChapterGroups, annotations: &[Annotation], tab: ListTab, query: &str, selected: Option<&str>) -> SidebarData<'static> {
    let mut items = Vec::with_capacity(annotations.len());
    let (mut book, mut library) = (Vec::new(), Vec::new());
    for (index, annotation) in annotations.iter().enumerate() {
        let row = annotation_matches(annotation, query).then(|| SidebarRow::card(index, 0, annotation));
        items.push(match annotation.recurring_scope() {
            Some(RecurringScope::Book) => {
                book.extend(row);
                None
            }
            Some(RecurringScope::Library) => {
                library.extend(row);
                None
            }
            _ => row,
        });
    }
    let mut leading = Vec::new();
    for (heading, rows) in [(text!(reader::recurring_book_notes), book), (text!(reader::recurring_library_notes), library)] {
        if !rows.is_empty() {
            leading.push(SidebarRow::Heading(heading.into()));
            leading.extend(rows);
        }
    }
    for indices in groups.items.values_mut().chain(std::iter::once(&mut groups.other)) {
        indices.sort_by_key(|&index| annotations[index].recurring_scope() != Some(RecurringScope::Chapter));
    }
    SidebarData {
        groups: Cow::Owned(groups),
        items,
        leading,
        other_heading: Some(if tab == ListTab::Bookmarks { text!(reader::other_bookmarks) } else { text!(reader::other_notes) }.into()),
        selected: selected.filter(|id| annotations.iter().any(|annotation| annotation.id == *id)).map(|id| RowKey::Annotation(id.to_owned().into())),
        contents: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::sidebar::model::{GroupId, SidebarState};
    use book_model::{AnnotationAnchor, AnnotationStyle, BookTocEntry};
    use content_address::BookId;
    use ui_components as components;

    fn annotation(id: &str) -> Annotation {
        Annotation {
            kind: book_model::AnnotationKind::Passage,
            source: book_model::AnnotationSource::User,
            recurrence: None,
            id: id.into(),
            book_id: BookId::from_bytes([0; 32]),
            anchor: AnnotationAnchor::epub_cfi("epubcfi(/6/2!/4/2/1:0)".to_owned()),
            exact_text: "A passage with enough text to occupy several lines in the annotation sidebar.".into(),
            style: AnnotationStyle::Highlight,
            color: components::READER_ANNOTATION_DEFAULT_COLOR,
            note: "The reader's note".into(),
            created_at: 0,
            toc_ordinal: None,
            progress: None,
            modified_at: 0,
            deleted: false,
        }
    }

    #[test]
    fn selecting_an_annotation_reveals_only_its_ancestors_and_preserves_manual_collapse() {
        let entries = vec![BookTocEntry { title: "Part".into(), children: vec![BookTocEntry { title: "Chapter".into(), ..Default::default() }], ..Default::default() }, BookTocEntry { title: "Another part".into(), ..Default::default() }];
        let annotations = [annotation("first"), annotation("second")];
        let groups = ChapterGroups::new(3, [Some(1), Some(2)]);
        let mut state = SidebarState::default();
        for id in 0..3 {
            state.set_expanded(GroupId::TocEntry(id), false);
        }
        state.replace(&entries, annotation_data(groups.clone(), &annotations, ListTab::Notes, "", Some("first")));
        assert!(state.expanded(GroupId::TocEntry(0)));
        assert!(state.expanded(GroupId::TocEntry(1)));
        assert!(!state.expanded(GroupId::TocEntry(2)));
        state.set_expanded(GroupId::TocEntry(0), false);
        state.replace(&entries, annotation_data(groups.clone(), &annotations, ListTab::Notes, "", Some("first")));
        assert!(!state.expanded(GroupId::TocEntry(0)));
        state.replace(&entries, annotation_data(groups.clone(), &annotations, ListTab::Notes, "", None));
        state.replace(&entries, annotation_data(groups, &annotations, ListTab::Notes, "", Some("first")));
        assert!(state.expanded(GroupId::TocEntry(0)));
    }

    #[test]
    fn filtering_matches_quotes_and_notes_and_preserves_original_indices() {
        let annotations = vec![
            Annotation { exact_text: "Unrelated passage".into(), note: String::new(), ..annotation("first") },
            Annotation { exact_text: "CAFÉ society".into(), note: String::new(), ..annotation("quote") },
            Annotation { exact_text: "Another passage".into(), note: "Visit the café".into(), ..annotation("note") },
        ];
        let entries =
            vec![BookTocEntry { title: "Part".into(), children: vec![BookTocEntry { title: "Chapter".into(), ..Default::default() }], ..Default::default() }, BookTocEntry { title: "Unmatched chapter".into(), ..Default::default() }];
        let make_tree = || ChapterGroups::new(3, [Some(2), Some(1), None]);
        let mut state = SidebarState::default();
        state.set_filter("  Café  ");
        state.replace(&entries, annotation_data(make_tree(), &annotations, ListTab::Notes, &state.filter, None));
        assert!(matches!(&state.rows[0], SidebarRow::Group { id: GroupId::TocEntry(0), .. }));
        assert!(matches!(&state.rows[1], SidebarRow::Group { id: GroupId::TocEntry(1), .. }));
        assert!(matches!(&state.rows[2], SidebarRow::Card { index: 1, .. }));
        assert!(matches!(&state.rows[4], SidebarRow::Card { index: 2, .. }));
        state.set_filter("missing");
        state.replace(&entries, annotation_data(make_tree(), &annotations, ListTab::Notes, &state.filter, None));
        assert!(state.rows.is_empty());
        state.set_filter("   ");
        state.replace(&entries, annotation_data(make_tree(), &annotations, ListTab::Notes, &state.filter, None));
        assert_eq!(state.rows.iter().filter(|row| matches!(row, SidebarRow::Card { .. })).count(), 3);
    }

    #[test]
    fn filtering_reveals_matches_and_restores_unfiltered_disclosure_state() {
        let mut state = SidebarState::default();
        state.set_expanded(GroupId::TocEntry(1), false);
        state.set_filter("passage");
        assert!(state.expanded(GroupId::TocEntry(1)));
        state.set_expanded(GroupId::TocEntry(2), false);
        state.set_filter(" PASSAGE ");
        assert!(state.expanded(GroupId::TocEntry(2)));
        state.set_filter("another");
        assert!(state.expanded(GroupId::TocEntry(2)));
        state.set_filter("");
        assert!(!state.expanded(GroupId::TocEntry(1)));
        assert!(state.expanded(GroupId::TocEntry(2)));
    }
    #[test]
    fn recurring_sidebar_groups_scopes_once_without_changing_export_locations() {
        let mut annotations = vec![annotation("ordinary"), annotation("library"), annotation("chapter"), annotation("book")];
        for (index, scope) in [(1, RecurringScope::Library), (2, RecurringScope::Chapter), (3, RecurringScope::Book)] {
            annotations[index].recurrence = Some(book_model::AnnotationRecurrence::new(scope));
            annotations[index].toc_ordinal = Some(7);
        }
        let entries = vec![BookTocEntry { title: "Chapter".into(), ..Default::default() }];
        let mut state = SidebarState::default();
        state.replace(&entries, annotation_data(ChapterGroups::new(1, [Some(0); 4]), &annotations, ListTab::Notes, "", None));
        let ids = state
            .rows
            .iter()
            .filter_map(|row| match row {
                SidebarRow::Card { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, ["book", "library", "chapter", "ordinary"]);
        assert!(matches!(&state.rows[0], SidebarRow::Heading(title) if title == "Recurring book notes"));
        assert!(matches!(&state.rows[2], SidebarRow::Heading(title) if title == "Recurring library notes"));
        assert!(annotations.iter().skip(1).all(|annotation| annotation.toc_ordinal == Some(7)));
        state.set_filter("not in these notes");
        state.replace(&entries, annotation_data(ChapterGroups::new(1, [Some(0); 4]), &annotations, ListTab::Notes, &state.filter, None));
        assert!(state.rows.is_empty());
    }
}

#[cfg(test)]
mod bookmark_tests {
    use super::*;
    use crate::shell::sidebar::model::{ChapterGroups, GroupId, SidebarRow, SidebarState};
    use book_model::{AnnotationAnchor, BookTocEntry};
    use content_address::BookId;

    use crate::shell::annotations::session::new_bookmark;

    fn bookmarks() -> Vec<Annotation> {
        ["First place", "Second place"]
            .into_iter()
            .enumerate()
            .map(|(ordinal, name)| {
                let mut bookmark = new_bookmark(BookId::from_bytes([1; 32]), AnnotationAnchor::epub_publication_cfi("epubcfi(/6/2!/4/2/1:0)"), ordinal, 0.0);
                bookmark.set_bookmark_name(name.into());
                bookmark
            })
            .collect()
    }

    fn hierarchy() -> Vec<BookTocEntry> {
        vec![BookTocEntry { title: "Part".into(), children: vec![BookTocEntry { title: "One".into(), ..Default::default() }, BookTocEntry { title: "Two".into(), ..Default::default() }], ..Default::default() }]
    }

    fn cards(tree: &SidebarState) -> Vec<&str> {
        tree.rows
            .iter()
            .filter_map(|row| match row {
                SidebarRow::Card { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn tree_filter_preserves_indices_and_folds_and_selection_reveals_ancestors() {
        let bookmarks = bookmarks();
        let first = bookmarks[0].id.as_str();
        let second = bookmarks[1].id.as_str();
        let mut tree = SidebarState::default();
        tree.set_filter("");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, None));
        tree.set_expanded(GroupId::TocEntry(1), false);
        tree.set_filter("");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, None));
        assert_eq!(cards(&tree), vec![second]);
        tree.set_filter(" FIRST ");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, None));
        assert_eq!(cards(&tree), vec![first]);
        assert!(!tree.rows.iter().any(|row| matches!(row, SidebarRow::Group { id: GroupId::TocEntry(2), .. })));
        tree.set_expanded(GroupId::TocEntry(1), false);
        tree.set_filter(" FIRST ");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, None));
        assert!(cards(&tree).is_empty());
        tree.set_filter("");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, None));
        assert_eq!(cards(&tree), vec![second]);
        tree.set_filter("");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, Some(first)));
        assert_eq!(cards(&tree), vec![first, second]);
        tree.set_expanded(GroupId::TocEntry(1), false);
        tree.set_filter("");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, Some(first)));
        assert_eq!(cards(&tree), vec![second], "reselecting must respect a manual fold");
        tree.set_filter("absent");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, None));
        assert!(tree.rows.is_empty());
    }

    #[test]
    fn tree_rebuilds_from_current_bookmarks_after_deletion() {
        let mut bookmarks = bookmarks();
        let surviving_id = bookmarks[1].id.clone();
        let mut tree = SidebarState::default();
        tree.set_filter("");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::new(3, [Some(1), Some(2)]), &bookmarks, ListTab::Bookmarks, &tree.filter, None));
        bookmarks.remove(0);
        let groups = ChapterGroups::new(3, [Some(2)]);
        tree.set_filter("second");
        tree.replace(&hierarchy(), annotation_data(groups, &bookmarks, ListTab::Bookmarks, &tree.filter, Some(&surviving_id)));
        assert_eq!(cards(&tree), vec![surviving_id.as_str()]);
        assert!(tree.rows.iter().any(|row| matches!(row, SidebarRow::Card { index: 0, .. })));
        bookmarks.clear();
        tree.set_filter("");
        tree.replace(&hierarchy(), annotation_data(ChapterGroups::default(), &bookmarks, ListTab::Bookmarks, "", None));
        assert!(tree.rows.is_empty());
    }
}
