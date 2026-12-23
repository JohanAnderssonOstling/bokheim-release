//! A book cover beside a paginator of annotations or text excerpts.
use super::super::pagination::missing_range;
use crate::library::services::LibraryContext;
use crate::library::widgets::{BookCardElement, BookCardInteraction, BookCardPresentation, BookCardView, Paginator, PaginatorAxis, PaginatorChild, PaginatorChildren, PaginatorContent, PaginatorEvent, PaginatorGroup, new_paginator};
use book_model::Annotation;
use gpui::prelude::*;
use gpui::{AnyElement, App, AvailableSpace, Context, Div, Entity, Pixels, SharedString, Task, WeakEntity, Window, px, size};
use gpui_component::{Disableable, IconName};
use std::task::Poll;
use library_model::{BookCardRow, BookTextMatch, NotebookContents, NotebookQuery};
use std::{collections::BTreeMap, ops::Range, rc::Rc};
use ui_components as components;
use ui_text::text;

pub(super) struct NotebookRow {
    library: LibraryContext,
    notebook: WeakEntity<super::NotebookPage>,
    query: NotebookQuery,
    text: bool,
    pub(super) book: Entity<BookCardView>,
    cover: Entity<BookCardElement>,
    pub(super) flow: Entity<Paginator>,
    items: BTreeMap<usize, Rc<NotebookResult>>,
    total: usize,
    /// Excerpt cell width in the window's font; measured on render.
    cell_width: Pixels,
    request: Option<Task<()>>,
    pub(super) error: Option<SharedString>,
    /// The first window of excerpts has loaded, or has nothing to load.
    pub(super) settled: bool,
}

/// Excerpts requested ahead of display, enough for a book's first page.
const PREFETCH_EXCERPTS: usize = 12;

impl NotebookRow {
    pub(super) fn new(row: BookCardRow, library: LibraryContext, notebook: WeakEntity<super::NotebookPage>, query: NotebookQuery, contents: Option<NotebookContents>, text: bool, cx: &mut Context<Self>) -> Self {
        let book = BookCardView::create_in_grid(row, library.clone(), Rc::new(|_, _, _| {}), false, false, cx);
        let cover = BookCardView::presentation(book.clone(), BookCardPresentation::Grid, cx);
        cover.update(cx, |cover, _| cover.top_aligned = true);
        let flow = cx.new(|_| new_paginator("notebook-annotations").flow_axis(PaginatorAxis::Horizontal).horizontal_only().next_page_preview(false));
        // The pager column shows which page of hits is visible.
        cx.subscribe(&flow, |_, _, _: &PaginatorEvent, cx| cx.notify()).detach();
        let mut row = Self { library, notebook, query, text, book, cover, flow, items: BTreeMap::new(), total: 1, cell_width: px(0.0), request: None, error: None, settled: false };
        if let Some(contents) = contents {
            row.append(contents, cx);
        } else {
            row.install(cx);
        }
        row
    }

    fn append(&mut self, contents: NotebookContents, cx: &mut Context<Self>) {
        match contents {
            NotebookContents::Annotations(page) => {
                let total = page.offset + page.annotations.len() + usize::from(page.has_more);
                self.total = if page.has_more { self.total.max(total) } else { total };
                self.items.extend((page.offset..).zip(page.annotations.into_iter().map(|note| Rc::new(NotebookResult::Annotation(note)))));
            }
            NotebookContents::Matches(page) => {
                self.total = page.total;
                self.items.extend((page.offset..).zip(page.matches.into_iter().map(|hit| Rc::new(NotebookResult::Match(hit)))));
            }
        }
        self.items.retain(|index, _| *index < self.total);
        self.install(cx);
    }

    pub(super) fn retry(&mut self, cx: &mut Context<Self>) {
        if self.error.take().is_some() {
            self.install(cx);
        }
    }

    fn install(&self, cx: &mut Context<Self>) {
        let placeholder = PaginatorChild::new().with_own_cell();
        let children = self
            .items
            .iter()
            .map(|(&index, result)| {
                let id = match result.as_ref() {
                    NotebookResult::Annotation(note) => note.id.clone(),
                    NotebookResult::Match(_) => format!("book-text-match-{index}"),
                };
                (index, placeholder.clone().with_id(id))
            })
            .collect();
        let policy = if self.text { components::notebook_text_result_policy(self.cell_width) } else { components::notebook_result_policy() };
        let group = PaginatorGroup::from_slots(policy, PaginatorChildren::sparse(self.total, placeholder, children));
        let items = self.items.clone();
        let book = self.book.read(cx).row().clone();
        let library = self.library.clone();
        let notebook = self.notebook.clone();
        let target = cx.weak_entity();
        let measured = self.text.then(|| (items.clone(), book.clone(), library.clone()));
        let content = PaginatorContent::new(move |index, _, _, cx| match items.get(&index).map(Rc::as_ref) {
            Some(NotebookResult::Annotation(note)) => annotation(note, &book.title, notebook.clone(), cx),
            Some(NotebookResult::Match(hit)) => text_match(hit, index, &book, library.clone(), cx),
            None => components::notebook_result_placeholder(components::browser_theme(cx)).into_any_element(),
        })
        .on_retain(move |range, _, cx| {
            if !range.is_empty() {
                let _ = target.update(cx, |row, cx| row.load_range(range, cx));
            }
        });
        // Excerpts take the height their lines need; unloaded cells keep the policy's.
        let content = match measured {
            Some((items, book, library)) => content.with_measure_height(move |index, width, _, window, cx| {
                let Some(NotebookResult::Match(hit)) = items.get(&index).map(Rc::as_ref) else { return Poll::Ready(None) };
                let size = text_match(hit, index, &book, library.clone(), cx).layout_as_root(size(AvailableSpace::Definite(width), AvailableSpace::MaxContent), window, cx);
                Poll::Ready(Some(size.height))
            }),
            None => content,
        };
        self.flow.update(cx, |flow, cx| flow.refresh_groups([group], content, cx));
    }

    /// Load the first excerpts before the row is shown, so it appears filled.
    pub(super) fn prefetch(&mut self, cx: &mut Context<Self>) {
        self.load_range(0..PREFETCH_EXCERPTS, cx);
        self.settled = self.request.is_none();
    }

    fn load_range(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        if self.request.is_some() || self.error.is_some() {
            return;
        }
        let Some(range) = missing_range(range, self.total, |index| self.items.contains_key(&index)) else { return };
        let Some(id) = self.book.read(cx).row().library_file() else { return };
        let (library, query, text) = (self.library.clone(), self.query.clone(), self.text);
        self.request = Some(cx.spawn(async move |row, cx| {
            let result = if text {
                library
                    .backend()
                    .text_search_matches(query, id, range.start, range.len())
                    .await
                    .map(|page| NotebookContents::Matches(page.unwrap_or_default()))
                    .map_err(|error| components::user_facing_error(&error, text!(browse::could_not_load_this_page_please_try_again)))
            } else {
                library.backend().notebook_annotations(query, id, range.start).await.map(NotebookContents::Annotations).map_err(|error| components::user_facing_error(&error, text!(browse::could_not_load_this_page_please_try_again)))
            };
            let _ = row.update(cx, |row, cx| {
                row.request = None;
                row.settled = true;
                match result {
                    Ok(contents) => row.append(contents, cx),
                    Err(message) => row.error = Some(message.into()),
                }
                cx.notify();
            });
        }));
    }
}

impl NotebookRow {
    /// Drawn by the book paginator, which knows whether its cursor is on this row.
    pub(super) fn element(&mut self, interaction: BookCardInteraction, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let compact = components::WindowWidthClass::for_window(window).is_compact();
        let width = components::notebook_text_cell_width(window);
        if self.text && self.cell_width != width {
            self.cell_width = width;
            self.install(cx);
        }
        let pager = self.text.then(|| self.pager(cx));
        components::notebook_row(compact, BookCardView::present(self.cover.clone(), interaction, window, cx), self.flow.clone(), pager)
            .id(format!("notebook-book-{}", self.book.read(cx).key()))
            .debug_selector(|| "notebook-row-viewport".into())
            .into_any_element()
    }

    /// The visible hits out of the book's total, with a button each way.
    fn pager(&self, cx: &App) -> Div {
        let theme = components::browser_theme(cx);
        let flow = self.flow.read(cx);
        let (has_previous, has_next) = (flow.has_previous(), flow.has_next());
        // Cells are equally wide, so the visible count approximates the page size.
        let (page, pages) = flow.page_child_range().map_or((1, 1), |range| {
            let size = range.len().max(1);
            (range.start / size + 1, self.total.div_ceil(size))
        });
        let key = self.book.read(cx).key();
        let step = |id: &str, label: &'static str, icon: IconName, forward: bool| {
            let flow = self.flow.clone();
            components::icon_button(format!("{id}-{key}"), label, icon).disabled(!if forward { has_next } else { has_previous }).on_click(move |_, _, cx| {
                flow.update(cx, |flow, cx| if forward { flow.next_with_axis(PaginatorAxis::Horizontal, cx) } else { flow.previous_with_axis(PaginatorAxis::Horizontal, cx) });
            })
        };
        components::notebook_pager(format!("{page}/{pages}"), step("notebook-hits-back", text!(reader::previous_page), IconName::ArrowLeft, false), step("notebook-hits-forward", text!(reader::next_page), IconName::ArrowRight, true), theme)
    }
}

pub(super) fn hit_count(count: usize) -> String {
    format!(text!(browse::item_count), if count == 1 { text!(browse::hit_noun) } else { text!(browse::hits_plural) }, count = count)
}

enum NotebookResult {
    Annotation(Annotation),
    Match(BookTextMatch),
}

fn annotation(note: &Annotation, title: &str, notebook: WeakEntity<super::NotebookPage>, cx: &mut App) -> AnyElement {
    let theme = components::browser_theme(cx);
    let title = title.to_owned();
    let open = note.clone();
    components::notebook_result_card(format!("notebook-annotation-{}", note.id), Some(note.color), theme)
        .debug_selector({
            let id = note.id.clone();
            move || format!("notebook-annotation-{id}")
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let _ = notebook.update(cx, |page, cx| page.open_annotation_editor(title.clone(), open.clone(), window, cx));
        })
        .when(!note.exact_text.is_empty(), |card| card.child(components::reader_state_quote(format!("“{}”", note.exact_text), theme)))
        .when(!note.note.is_empty(), |card| card.child(components::notebook_result_note(note.note.clone(), true, theme)))
        .into_any_element()
}

fn text_match(hit: &BookTextMatch, index: usize, book: &BookCardRow, library: LibraryContext, cx: &mut App) -> AnyElement {
    let theme = components::browser_theme(cx);
    let id = book.library_file();
    let title = book.title.clone();
    let target = hit.target.clone();
    let excerpt = components::notebook_excerpt(if hit.excerpt.is_empty() { text!(browse::preview_unavailable).to_owned() } else { hit.excerpt.clone() }, hit.excerpt_matches.iter().cloned(), theme);
    components::notebook_result_card(("book-text-match", index), None, theme)
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            if let (Some(id), Some(target)) = (id, target.clone()) {
                library.open_book_at(id, title.clone(), Some(target), cx);
            }
        })
        .child(components::notebook_result_note(excerpt, false, theme))
        .into_any_element()
}
