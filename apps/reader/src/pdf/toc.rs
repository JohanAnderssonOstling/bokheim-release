//! PDF page-location indexes for the reader's shared table of contents.

#[cfg(any(test, all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32"))))]
use book_content::is_navigation_section_title;

use book_content::{BookToc, toc_entries};
use book_model::{BookLocation, BookTocEntry};

use crate::shell::reader::toc::TocState;
use crate::shell::sidebar::model::ChapterGroups;

impl TocState {
    pub(crate) fn pdf_chapter_groups(&self, pages: impl IntoIterator<Item = usize>) -> ChapterGroups {
        self.chapter_groups(pages.into_iter().map(|page| self.ordinal_at(page)))
    }

    pub(crate) fn replace_entries(&mut self, entries: Vec<BookTocEntry>) {
        self.loaded = true;
        self.toc = BookToc::new(entries, Vec::new());
        self.chapter_pages.clear();
        let mut chapter_depth = None;
        self.page_entries = toc_entries(&self.toc.entries)
            .enumerate()
            .filter_map(|(order, (depth, entry))| {
                let page = entry.target.page_index().map(|page| page as usize);
                if chapter_depth.is_none_or(|parent| depth <= parent) {
                    chapter_depth = page.map(|page| {
                        self.chapter_pages.push((page, order));
                        depth
                    });
                }
                Some((page?, depth, order))
            })
            .collect();
        self.chapter_pages.sort_unstable();
        self.chapter_pages.dedup_by_key(|entry| entry.0);
        self.page_entries.sort_unstable();
    }

    #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn narration_chapter_label(&self, page: usize) -> String {
        use ui_text::text;
        let index = self.chapter_pages.partition_point(|(start, _)| *start <= page).checked_sub(1);
        let number = index.unwrap_or(0) + 1;
        let title = index.and_then(|index| self.toc.entry(self.chapter_pages[index].1).map(|entry| entry.title.as_str())).filter(|title| !title.trim().is_empty());
        title.map_or_else(|| format!(text!(reader::chapter), number = number), |title| format!(text!(reader::chapter_with_title), number = number, title = title))
    }

    pub(crate) fn chapter_at(&self, page: usize) -> usize {
        self.chapter_pages.partition_point(|(start, _)| *start <= page).checked_sub(1).map_or(0, |index| self.chapter_pages[index].0)
    }

    pub(crate) fn chapter_title_at(&self, page: usize) -> Option<&str> {
        self.ordinal_at(self.chapter_at(page)).and_then(|ordinal| self.toc.entry(ordinal)).map(|entry| entry.title.as_str())
    }

    #[cfg(any(test, all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32"))))]
    pub(crate) fn narration_start_page(&self, page: usize, page_count: usize) -> Option<usize> {
        (page..page_count).find(|page| {
            let entry = self.ordinal_at(*page).and_then(|ordinal| self.toc.entry(ordinal));
            entry.is_none_or(|entry| !is_navigation_section_title(&entry.title))
        })
    }

    /// Depth-first ordinal of the entry covering `page_index`, for reading
    /// position. Matches the sidebar identity, so stored ordinals agree with
    /// what the contents panel shows. Flat page lists use the target index.
    pub(crate) fn ordinal_at(&self, page_index: usize) -> Option<usize> {
        let ordinal = self.page_entries.partition_point(|(page, _, _)| *page <= page_index).checked_sub(1).map(|index| self.page_entries[index].2);
        ordinal.or_else(|| self.toc.ordinal_for_target(&BookLocation::Page(page_index as u32)))
    }

    /// Before the outline starts, use its earliest destination. Zero denotes
    /// the implicit whole-book entry when the publication has no outline.
    pub(crate) fn bookmark_ordinal_at(&self, page: usize) -> usize {
        self.ordinal_at(page).or_else(|| self.page_entries.iter().map(|(page, _, ordinal)| (*page, *ordinal)).min().map(|(_, ordinal)| ordinal)).unwrap_or(0)
    }
}

#[cfg(test)]
mod tts_tests {
    use super::*;
    use book_model::BookLocation;

    #[test]
    fn narration_skips_contents_pages_and_resumes_at_the_next_section() {
        let mut toc = TocState::default();
        toc.replace_entries(vec![
            BookTocEntry { title: "Contents".into(), target: BookLocation::Page(1), children: vec![] },
            BookTocEntry { title: "List of Figures".into(), target: BookLocation::Page(3), children: vec![] },
            BookTocEntry { title: "Chapter One".into(), target: BookLocation::Page(4), children: vec![] },
        ]);
        assert_eq!(toc.narration_start_page(0, 8), Some(0));
        assert_eq!(toc.narration_start_page(1, 8), Some(4));
        assert_eq!(toc.narration_start_page(2, 8), Some(4));
        assert_eq!(toc.narration_start_page(4, 8), Some(4));
        assert_eq!(toc.narration_start_page(1, 4), None);
    }

    #[test]
    fn bookmark_ordinals_group_stored_sections_and_support_books_without_an_outline() {
        let mut toc = TocState::default();
        assert!(!toc.loaded);
        toc.replace_entries(vec![
            BookTocEntry { title: "One".into(), target: BookLocation::Page(2), children: vec![BookTocEntry { title: "Section".into(), target: BookLocation::Page(5), children: vec![] }] },
            BookTocEntry { title: "Two".into(), target: BookLocation::Page(10), children: vec![] },
        ]);
        assert!(toc.loaded);
        assert_eq!(toc.bookmark_ordinal_at(0), 0);
        assert_eq!(toc.bookmark_ordinal_at(8), 1);
        toc.replace_entries(vec![]);
        assert!(toc.loaded);
        assert_eq!(toc.bookmark_ordinal_at(8), 0);
    }

    #[test]
    fn sleep_chapters_group_outline_subsections() {
        let mut toc = TocState::default();
        toc.replace_entries(vec![
            BookTocEntry { title: "One".into(), target: BookLocation::Page(0), children: vec![BookTocEntry { title: "Section".into(), target: BookLocation::Page(3), children: vec![] }] },
            BookTocEntry { title: "Two".into(), target: BookLocation::Page(10), children: vec![] },
        ]);
        assert_eq!(toc.chapter_at(8), 0);
        assert_eq!(toc.chapter_at(12), 10);
        assert_eq!(TocState::default().chapter_at(3), 0);
    }

    #[test]
    fn chapter_index_preserves_outline_ties_and_refreshes_on_replacement() {
        let mut toc = TocState::default();
        toc.replace_entries(vec![
            BookTocEntry { title: "Later".into(), target: BookLocation::Page(10), children: vec![] },
            BookTocEntry {
                title: "One".into(),
                target: BookLocation::Page(2),
                children: vec![
                    BookTocEntry { title: "Opening".into(), target: BookLocation::Page(2), children: vec![] },
                    BookTocEntry { title: "Opening again".into(), target: BookLocation::Page(2), children: vec![] },
                    BookTocEntry { title: "Section".into(), target: BookLocation::Page(5), children: vec![] },
                ],
            },
        ]);
        assert_eq!(toc.chapter_at(1), 0);
        assert_eq!(toc.chapter_title_at(1), None);
        assert_eq!(toc.chapter_at(8), 2);
        assert_eq!(toc.chapter_title_at(8), Some("Opening again"));
        assert_eq!(toc.chapter_title_at(10), Some("Later"));

        toc.replace_entries(vec![BookTocEntry { title: "Replacement".into(), target: BookLocation::Page(4), children: vec![] }]);
        assert_eq!(toc.chapter_at(8), 4);
        assert_eq!(toc.chapter_title_at(8), Some("Replacement"));
        assert_eq!(toc.chapter_title_at(2), None);
        toc.replace_entries(vec![]);
        assert_eq!(toc.chapter_at(8), 0);
        assert_eq!(toc.chapter_title_at(8), None);
    }

    #[test]
    fn chapter_walk_delegates_non_navigation_groups() {
        let mut toc = TocState::default();
        toc.replace_entries(vec![BookTocEntry {
            title: "Part".into(),
            target: (String::new()).into(),
            children: vec![
                BookTocEntry { title: "One".into(), target: BookLocation::Page(0), children: vec![BookTocEntry { title: "Section".into(), target: BookLocation::Page(3), children: vec![] }] },
                BookTocEntry { title: "Two".into(), target: BookLocation::Page(10), children: vec![] },
            ],
        }]);
        assert_eq!(toc.chapter_at(8), 0);
        assert_eq!(toc.chapter_title_at(8), Some("One"));
        assert_eq!(toc.chapter_at(12), 10);
        assert_eq!(toc.chapter_title_at(12), Some("Two"));
    }
}
