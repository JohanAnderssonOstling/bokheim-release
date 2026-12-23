//! Search scheduling, worker lifetime and result presentation shared by document readers.
use super::{Document, ReaderView};
use crate::settings::{ListTab, SidebarTab};
use crate::shell::sidebar::model::ChapterGroups;
use async_channel::Receiver;
use gpui::{App, Context, Task, Window};
use pdf_reader_core::PdfSearchOptions;
use skrift_column_paginator::{BookSearchResults, BookSearchTarget, RendererCommand, SearchOptions, SearchScope, search_publication_with_cfi};
use std::time::Duration;

const MIN_SEARCH_CHARACTERS: usize = 3;
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);
// PDFium supports case-insensitive substring search, with accents distinguished.
const SEARCH_OPTIONS: SearchOptions = SearchOptions { match_case: false, whole_word: false, match_diacritics: true, scope: SearchScope::WholeBook };

/// A submitted request stays with its results. The panel owns the live input.
struct SearchRequest {
    query: String,
    options: SearchOptions,
}

#[derive(Default)]
pub(crate) struct SearchState {
    request: Option<SearchRequest>,
    pub(crate) matches: BookSearchResults,
    pub(crate) total: usize,
    pending: bool,
    pub(crate) current: Option<usize>,
    task: Option<Task<()>>,
    pub(crate) groups: ChapterGroups,
    pub(crate) generation: u64,
}

impl SearchState {
    pub(crate) fn is_active(&self) -> bool {
        self.request.is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.task.take();
        self.matches.clear();
        self.total = 0;
        self.current = None;
        self.generation = self.generation.wrapping_add(1);
        self.groups = ChapterGroups::default();
    }

    pub(crate) fn contains(&self, generation: u64, index: usize) -> bool {
        self.generation == generation && index < self.total
    }

    /// Streaming appends preserve row identities and the current scroll anchor.
    pub(crate) fn regroup(&mut self, tree: ChapterGroups, total: usize) {
        self.total = total;
        self.groups = tree;
        self.current = self.current.and_then(|index| self.total.checked_sub(1).map(|last| index.min(last)));
    }

    fn ready_query(&self) -> Option<&str> {
        self.request.as_ref().map(|request| request.query.as_str()).filter(|query| query.chars().filter(|character| !character.is_whitespace()).take(MIN_SEARCH_CHARACTERS).count() >= MIN_SEARCH_CHARACTERS)
    }
}

impl ReaderView {
    pub(crate) fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = SidebarTab::List(ListTab::Search);
        if self.available_tabs().contains(&search) {
            self.select_sidebar_tab(search, window, cx);
            self.search_panel.update(cx, |panel, cx| panel.focus_query(window, cx));
        }
    }

    fn search_options(&self) -> SearchOptions {
        // Keep Kobo HTML scanning bounded to its loaded document.
        let scope = if cfg!(feature = "kobo") && matches!(self.document, Document::Epub(_)) { SearchScope::CurrentDocument } else { SearchScope::WholeBook };
        SearchOptions { scope, ..SEARCH_OPTIONS }
    }

    /// Whole-book results arrive directly from our worker; only local scans report through the renderer.
    pub(crate) fn accepts_local_search_results(&self) -> bool {
        self.search.request.as_ref().is_some_and(|request| request.options.scope == SearchScope::CurrentDocument) && !self.search.pending && self.search.ready_query().is_some()
    }

    /// Local occurrence indices expire when the displayed chapter changes.
    pub(crate) fn refresh_chapter_search(&mut self, cx: &mut Context<Self>) {
        if let Some(request) = &self.search.request
            && request.options.scope == SearchScope::CurrentDocument
        {
            self.queue_search(request.query.clone(), cx);
        }
    }

    pub(crate) fn open_search(&mut self, cx: &mut Context<Self>) {
        if self.search.is_active() {
            return;
        }
        let query = self.search_panel.read(cx).query(cx).to_string();
        self.search.request = Some(SearchRequest { query, options: self.search_options() });
        if let Document::Epub(document) = &self.document {
            document.renderer.update(cx, |renderer, cx| renderer.apply(RendererCommand::ActivateSearch, cx));
        }
        self.schedule_search(cx);
    }

    pub(crate) fn queue_search(&mut self, query: String, cx: &mut Context<Self>) {
        if !self.search.is_active() {
            return;
        }
        self.search.request = Some(SearchRequest { query, options: self.search_options() });
        self.schedule_search(cx);
    }

    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        self.search.pending = true;
        if self.search.ready_query().is_none() {
            self.reset_search_results(cx);
            self.search.pending = false;
            return;
        }
        // Keep the previous results listed until the new search finds its first,
        // but stop the old search from adding to them.
        self.search.task = None;
        let timer = cx.background_executor().timer(SEARCH_DEBOUNCE);
        self.search.task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |reader, cx| reader.apply_pending_search(cx));
        }));
    }

    pub(crate) fn apply_pending_search(&mut self, cx: &mut Context<Self>) -> bool {
        if !std::mem::take(&mut self.search.pending) {
            return false;
        }
        self.search.task.take();
        let Some(request) = &self.search.request else { return false };
        let query = request.query.clone();
        let options = request.options;
        match &self.document {
            Document::Epub(document) if options.scope == SearchScope::CurrentDocument => {
                document.renderer.update(cx, |renderer, cx| renderer.apply(RendererCommand::SetSearch { query, options }, cx));
            }
            Document::Epub(document) => {
                document.renderer.update(cx, |renderer, cx| renderer.apply(RendererCommand::SetSearchResults { query: query.clone(), options, results: Vec::new() }, cx));
                let book = document.book.clone();
                let (sender, batches) = async_channel::unbounded();
                let worker = cx.background_executor().spawn(async move {
                    let _ = search_publication_with_cfi(
                        book.provider.as_ref(),
                        book.document_uris(),
                        &book.cfi,
                        &query,
                        options,
                        || sender.is_closed(),
                        |batch| {
                            let _ = sender.try_send(batch.to_vec());
                        },
                    );
                });
                self.collect_search(batches, worker, |reader, results, _| reader.search.matches.append(results.into()), cx);
            }
            Document::Comic(_) => return false,
            Document::Pdf(document) => {
                let options = PdfSearchOptions::new().match_case(options.match_case).match_whole_word(options.whole_word);
                let (batches, worker) = document.update(cx, |pdf, cx| pdf.search_batches(query, options, cx));
                self.collect_search(batches, worker, |reader, batch, cx| reader.document.pdf().update(cx, |pdf, cx| pdf.append_search_page(batch, cx)), cx);
            }
        }
        cx.notify();
        true
    }

    fn collect_search<T: 'static>(&mut self, batches: Receiver<T>, worker: Task<()>, append: fn(&mut Self, T, &mut Context<Self>), cx: &mut Context<Self>) {
        // While earlier results are listed, the new ones wait and replace them in
        // one step, so the count never drops and climbs again. Otherwise they stream in.
        let replacing = self.search.total > 0;
        self.search.task = Some(cx.spawn(async move |this, cx| {
            let mut held = Vec::new();
            while let Ok(batch) = batches.recv().await {
                if replacing {
                    held.push(batch);
                } else if this
                    .update(cx, |reader, cx| {
                        append(reader, batch, cx);
                        reader.rebuild_search_results(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
            drop(batches);
            worker.await;
            // A search that found nothing still replaces the previous results.
            if replacing {
                let _ = this.update(cx, |reader, cx| {
                    reader.discard_old_results(cx);
                    for batch in held {
                        append(reader, batch, cx);
                    }
                    reader.rebuild_search_results(cx);
                });
            }
        }));
    }

    fn discard_old_results(&mut self, cx: &mut Context<Self>) {
        // Not `clear`, which would also drop the running search this is called from.
        let search = &mut self.search;
        search.matches.clear();
        search.total = 0;
        search.current = None;
        search.generation = search.generation.wrapping_add(1);
        search.groups = ChapterGroups::default();
        if let Document::Pdf(document) = &self.document {
            document.update(cx, |pdf, cx| pdf.clear_search(cx));
        }
    }

    pub(crate) fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search.request = None;
        self.search.pending = false;
        self.reset_search_results(cx);
    }

    fn reset_search_results(&mut self, cx: &mut Context<Self>) {
        // Dropping the task stops delivery for either format. Closing the HTML
        // receiver also cancels its CPU scan between matches/documents.
        self.search.clear();
        let options = self.search_options();
        match &self.document {
            Document::Epub(document) => document.renderer.update(cx, |renderer, cx| renderer.apply(RendererCommand::SetSearchResults { query: String::new(), options, results: Vec::new() }, cx)),
            Document::Pdf(document) => document.update(cx, |pdf, cx| pdf.clear_search(cx)),
            Document::Comic(_) => {}
        }
        cx.notify();
    }

    pub(crate) fn rebuild_search_results(&mut self, cx: &mut Context<Self>) {
        let (groups, total) = match &self.document {
            Document::Epub(_) => {
                let matches = &self.search.matches;
                let groups = self.toc.epub_chapter_groups(matches.iter().map(|hit| match &hit.target {
                    BookSearchTarget::SourceCfi(cfi) => self.toc.ordinal_for_cfi(cfi),
                    BookSearchTarget::LocalOccurrence(_) => self.toc.ordinal_for_document(hit.doc),
                }));
                (groups, matches.len())
            }
            Document::Pdf(document) => {
                let matches = document.read(cx).search_results();
                let groups = self.toc.pdf_chapter_groups(matches.iter().map(|hit| hit.page_index())).with_page_fallback(|index| Some(matches[index].page_index()));
                (groups, matches.len())
            }
            Document::Comic(_) => (Default::default(), 0),
        };
        self.search.regroup(groups, total);
        cx.notify();
    }

    pub(crate) fn search_excerpt(&self, index: usize, cx: &App) -> Option<(String, &str, SearchOptions)> {
        let excerpt = match &self.document {
            Document::Epub(_) => self.search.matches.get(index)?.excerpt.clone(),
            Document::Pdf(document) => document.read(cx).search_results().get(index)?.excerpt().to_owned(),
            Document::Comic(_) => return None,
        };
        let request = self.search.request.as_ref()?;
        Some((excerpt, &request.query, request.options))
    }

    pub(crate) fn open_search_result(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.search.total {
            return;
        }
        let Some(request) = &self.search.request else { return };
        let query = request.query.clone();
        let options = request.options;
        self.prepare_navigation(cx);
        self.search.current = Some(index);
        match &self.document {
            Document::Epub(document) => {
                document.renderer.update(cx, |renderer, cx| {
                    let index = if options.scope == SearchScope::WholeBook {
                        let Some(hit) = self.search.matches.get(index).cloned() else { return };
                        renderer.apply(RendererCommand::SetSearchResults { query, options, results: vec![hit] }, cx);
                        0
                    } else {
                        index
                    };
                    renderer.apply(RendererCommand::NavigateSearchTo(index), cx);
                });
                #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
                self.tts_navigation_changed(cx);
            }
            Document::Pdf(document) => document.update(cx, |pdf, cx| pdf.go_to_search_hit(index, cx)),
            Document::Comic(_) => {}
        }
        cx.notify();
    }
}

impl ReaderView {
    pub(crate) fn search_position(&self) -> (usize, usize) {
        (self.search.current.map_or(0, |index| index + 1), self.search.total)
    }

    pub(crate) fn search_navigate(&mut self, direction: i8, cx: &mut Context<Self>) {
        if self.apply_pending_search(cx) {
            return;
        }
        let total = self.search.total;
        if total == 0 {
            return;
        }
        let index = match (self.search.current, direction < 0) {
            (None, true) => total - 1,
            (None, false) => 0,
            (Some(index), true) => (index + total - 1) % total,
            (Some(index), false) => (index + 1) % total,
        };
        self.open_search_result(index, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skrift_column_paginator::BookSearchMatch;
    use std::cell::Cell;

    use gpui::prelude::*;
    use gpui::{Context, Render, TestAppContext, Window, div, px};
    use skrift_column_paginator::SearchOptions;
    use ui_components as components;

    use crate::shell::reader::toc::TocState;
    use crate::shell::sidebar::model::{SidebarData, SidebarRow, SidebarState};
    use crate::shell::sidebar::search;

    #[gpui::test]
    fn streamed_results_without_an_outline_keep_original_indices_in_a_flat_list(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        cx.add_window_view(|window, cx| {
            let mut search = SearchState::default();
            search.matches = [0, 0, 2].into_iter().map(|document| BookSearchMatch { doc: document, target: BookSearchTarget::LocalOccurrence(0), excerpt: String::new() }).collect::<Vec<_>>().into();
            search.regroup(TocState::default().pdf_chapter_groups(search.matches.iter().map(|hit| hit.doc)), search.matches.len());
            search.matches.append([2, 3].into_iter().map(|document| BookSearchMatch { doc: document, target: BookSearchTarget::LocalOccurrence(0), excerpt: String::new() }).collect::<Vec<_>>().into());
            search.regroup(TocState::default().pdf_chapter_groups(search.matches.iter().map(|hit| hit.doc)), search.matches.len());
            assert_eq!(search.groups.other, [0, 1, 2, 3, 4]);
            let generation = search.generation;
            search.clear();
            search.matches.append(vec![BookSearchMatch { doc: 7, target: BookSearchTarget::LocalOccurrence(0), excerpt: String::new() }].into());
            search.regroup(TocState::default().pdf_chapter_groups([7]), search.matches.len());
            assert_ne!(search.generation, generation);
            assert_eq!(search.matches.len(), 1);
            assert_eq!(search.groups.other, [0]);
            SearchTest { search, state: SidebarState::default(), rendered: Cell::new(0), clicked: None }
        });
    }

    struct SearchTest {
        search: SearchState,
        state: SidebarState,
        rendered: Cell<usize>,
        clicked: Option<usize>,
    }

    impl Render for SearchTest {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.state.replace(&[], SidebarData::search(&self.search.groups, self.search.generation, self.search.total, self.search.current));
            let target = cx.entity().downgrade();
            let theme = components::browser_theme(cx);
            let rows = gpui::list(self.state.list.clone(), move |row, _, cx| {
                let Some(target) = target.upgrade() else { return div().into_any_element() };
                let this = target.read(cx);
                this.rendered.set(this.rendered.get() + 1);
                match this.state.rows.get(row) {
                    Some(SidebarRow::Group { title, .. }) => components::reader_annotation_group_heading(title.clone(), theme).into_any_element(),
                    Some(SidebarRow::SearchMatch { index, .. }) => {
                        let index = *index;
                        let target = target.downgrade();
                        search::result_row(index, 0, "An excerpt containing the search term, spanning several lines at sidebar width.".into(), "search", SearchOptions::default(), false, theme)
                            .debug_selector(move || format!("test-search-hit-{index}"))
                            .on_click(move |_, _, cx| {
                                let _ = target.update(cx, |this, _| this.clicked = Some(index));
                            })
                            .into_any_element()
                    }
                    _ => div().into_any_element(),
                }
            });
            div().relative().w(px(320.0)).h(px(300.0)).child(rows.size_full().pr(px(components::READER_SCROLLBAR_GUTTER_PX))).child(components::list_resize_hints(self.state.list.clone(), px(80.0)))
        }
    }

    #[gpui::test]
    fn large_search_renders_a_bounded_window_and_navigates_to_distant_hits(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut search = SearchState::default();
            search.matches = (0..10_000).map(|index| BookSearchMatch { doc: index / 10, target: BookSearchTarget::LocalOccurrence(0), excerpt: String::new() }).collect::<Vec<_>>().into();
            search.regroup(TocState::default().pdf_chapter_groups(search.matches.iter().map(|hit| hit.doc)), search.matches.len());
            SearchTest { search, state: SidebarState::default(), rendered: Cell::new(0), clicked: None }
        });
        assert!(cx.debug_bounds("test-search-hit-0").is_some());
        assert!(cx.debug_bounds("test-search-hit-9999").is_none());
        view.read_with(cx, |view, _| assert!(view.rendered.get() < 100, "must not build the full result set"));
        view.read_with(cx, |view, _| assert!(view.state.list.max_offset_for_scrollbar().y > px(100_000.0), "the scrollbar must include unvisited results"));
        view.update(cx, |view, cx| {
            view.rendered.set(0);
            view.search.current = Some(9_999);
            cx.notify();
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let last = cx.debug_bounds("test-search-hit-9999").unwrap();
        assert!(cx.debug_bounds("test-search-hit-0").is_none());
        view.read_with(cx, |view, _| assert!(view.rendered.get() < 100, "jumping must not measure every intervening result"));
        cx.simulate_click(last.center(), Default::default());
        view.read_with(cx, |view, _| assert_eq!(view.clicked, Some(9_999)));
        view.update(cx, |view, cx| {
            let before = view.state.list.logical_scroll_top();
            view.search.matches.append((10_000..10_002).map(|index| BookSearchMatch { doc: index / 10, target: BookSearchTarget::LocalOccurrence(0), excerpt: String::new() }).collect::<Vec<_>>().into());
            view.search.regroup(TocState::default().pdf_chapter_groups(view.search.matches.iter().map(|hit| hit.doc)), view.search.matches.len());
            assert_eq!(view.state.list.logical_scroll_top().item_ix, before.item_ix);
            cx.notify();
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(cx.debug_bounds("test-search-hit-9999").is_some(), "streamed results must preserve the scroll position");
        view.update(cx, |view, cx| {
            view.search.clear();
            view.search.matches.append(vec![BookSearchMatch { doc: 5, target: BookSearchTarget::LocalOccurrence(0), excerpt: String::new() }].into());
            view.search.regroup(TocState::default().pdf_chapter_groups([5]), view.search.matches.len());
            cx.notify();
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(cx.debug_bounds("test-search-hit-0").is_some());
        assert!(cx.debug_bounds("test-search-hit-9999").is_none());
    }
}
