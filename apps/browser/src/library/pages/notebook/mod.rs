//! Notebook book rows over the shared browse-result loader.
use super::browse::{BrowseNavigator, Loaded};
use super::search::SearchField;
use super::with_retry_banner;
use crate::NavigationKey;
use crate::library::services::LibraryContext;
use crate::library::widgets::{BookCardInteraction, BookCardView, CursorMove, Paginator, PaginatorAxis, PaginatorChild, PaginatorContent, PaginatorGroup, new_paginator};
use crate::navigation::LibraryRoute;
use gpui::prelude::*;
use gpui::{App, Context, Entity, FocusHandle, Focusable, KeyDownEvent, Render, SharedString, Window};
use gpui_component::IconName;
use gpui_component::input::InputState;
use library_model::{BrowseEntry, CardKey, NotebookContents, NotebookQuery};
use row::NotebookRow;
use std::{collections::HashMap, mem::take, rc::Rc};
use ui_components as components;
use ui_text::text;

mod overlay;
mod row;

/// Results built and loading their first excerpts, not yet shown.
struct PendingInstall {
    rows: HashMap<CardKey, Entity<NotebookRow>>,
    order: Vec<CardKey>,
    group: PaginatorGroup,
    content: PaginatorContent,
    hits: usize,
    refresh: bool,
    awaiting: Vec<Entity<NotebookRow>>,
}

/// Fewest rows that load their excerpts before a new result set replaces the old one.
const PREFETCH_ROWS: usize = 4;

pub(crate) struct NotebookPage {
    content_search: bool,
    navigator: Entity<BrowseNavigator>,
    flow: Entity<Paginator>,
    /// The rows being shown, in display order.
    rows: HashMap<CardKey, Entity<NotebookRow>>,
    order: Vec<CardKey>,
    pending: Option<PendingInstall>,
    annotation_editor: Option<overlay::EditorPopover>,
    /// Text hits across every listed book.
    hits: usize,
    search: SearchField,
    focus: FocusHandle,
}

impl NotebookPage {
    pub(crate) fn new(library: LibraryContext, cx: &mut Context<Self>) -> Self {
        Self::new_kind(library, false, cx)
    }
    pub(crate) fn text_search(library: LibraryContext, cx: &mut Context<Self>) -> Self {
        Self::new_kind(library, true, cx)
    }
    fn new_kind(library: LibraryContext, content_search: bool, cx: &mut Context<Self>) -> Self {
        let navigator = cx.new(|cx| BrowseNavigator::notebook(library.clone(), content_search, cx));
        cx.observe(&navigator, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&navigator, |page, _, loaded: &Loaded, cx| page.install(loaded.refresh, cx)).detach();
        let flow = cx.new(|_| new_paginator("notebook-books").flow_axis(PaginatorAxis::Vertical));
        Self { content_search, navigator, flow, rows: HashMap::new(), order: Vec::new(), pending: None, annotation_editor: None, hits: 0, search: SearchField::default(), focus: cx.focus_handle() }
    }

    pub(super) fn open_annotation_editor(&mut self, title: String, annotation: book_model::Annotation, window: &mut Window, cx: &mut Context<Self>) {
        if self.annotation_editor.is_some() {
            self.focus.focus(window, cx);
            return;
        }
        let library = self.navigator.read(cx).library().clone();
        self.annotation_editor = Some(overlay::show(library, title, annotation, window, cx));
        cx.notify();
    }

    fn search_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        self.search.input(if self.content_search { text!(browse::search_book_text) } else { text!(browse::search_notes) }, window, cx, |page, query, _, cx| {
            page.navigator.update(cx, |navigator, cx| navigator.search(query, cx));
        })
    }

    pub(crate) fn navigate_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.search.clear(window, cx)
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        for row in self.rows.values() {
            row.update(cx, |row, cx| row.retry(cx));
        }
        self.navigator.update(cx, |navigator, cx| navigator.refresh(cx));
    }

    /// Up and down walk the book rows; left and right turn the current row's results by a page.
    fn move_cursor(&mut self, movement: CursorMove, cx: &mut Context<Self>) -> bool {
        let cursor = self.flow.read(cx).cursor();
        let row = cursor.and_then(|index| self.rows.get(self.order.get(index)?)).cloned();
        let moved = match (movement, row) {
            (CursorMove::Left | CursorMove::Right, Some(row)) => row.update(cx, |row, cx| {
                let axis = PaginatorAxis::Horizontal;
                row.flow.update(cx, |flow, cx| if movement == CursorMove::Left { flow.previous_with_axis(axis, cx) } else { flow.next_with_axis(axis, cx) })
            }),
            _ => self.flow.update(cx, |flow, cx| flow.move_cursor(movement, cx)),
        };
        moved
    }

    /// Build the new results off-screen. The old ones stay painted until the
    /// first rows have their excerpts, so a new query never flashes empty cells.
    fn install(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let mut contents = self.navigator.update(cx, |navigator, _| take(&mut navigator.listing.notebook));
        let hits = contents.values().map(|contents| if let NotebookContents::Matches(page) = contents { page.total } else { 0 }).sum();
        let navigator = self.navigator.read(cx);
        let Some(query) = navigator.listing.installed_query.as_ref() else { return };
        let query = NotebookQuery { search: query.search.clone() };
        let library = navigator.library().clone();
        let notebook = cx.weak_entity();
        let books = navigator.listing.items.entries.iter().filter_map(BrowseEntry::book).cloned().collect::<Vec<_>>();
        let mut children = Vec::new();
        let mut rows = Vec::new();
        let mut ids = Vec::new();
        let mut keyed = HashMap::new();
        let mut order = Vec::new();
        for book in books {
            let initial = book.library_file().and_then(|id| contents.remove(&id));
            let id = SharedString::from(format!("notebook-book-{}", book.key()));
            children.push(PaginatorChild::new().with_id(id.clone()).with_own_cell());
            ids.push(id);
            let key = book.key();
            let row = cx.new(|cx| NotebookRow::new(book, library.clone(), notebook.clone(), query.clone(), initial, self.content_search, cx));
            // Rows are drawn by the paginator, so a changed row must redraw it.
            cx.observe(&row, |page, _, cx| {
                page.flow.update(cx, |_, cx| cx.notify());
                page.commit_if_ready(cx);
            })
            .detach();
            keyed.insert(key, row.clone());
            order.push(key);
            rows.push(row.clone());
        }
        let group = PaginatorGroup::new(components::notebook_book_policy(), children);
        // Only text search rows load excerpts that the first frame would otherwise lack.
        // As many as the old view showed, including its partly visible last row.
        let shown = self.flow.read(cx).visible_child_range().map_or(0, |range| range.len());
        let awaiting = if self.content_search { rows.iter().take(shown.max(PREFETCH_ROWS)).cloned().collect() } else { Vec::new() };
        let rows = Rc::new(rows);
        let rendered = rows.clone();
        let measured = rows.clone();
        let content = PaginatorContent::new(move |index, state, window, cx| {
            let interaction = BookCardInteraction { focused: state.is_focused(&ids[index]), ..Default::default() };
            rendered[index].update(cx, |row, cx| row.element(interaction, window, cx))
        });
        // Text search rows are as tall as their book card, not a policy height.
        let content = if self.content_search {
            content.with_measure_height(move |index, _, state, window, cx| {
                let cover = window.rem_size() * components::notebook_cover_width_rems(components::WindowWidthClass::for_window(window).is_compact());
                let book = measured[index].read(cx).book.clone();
                book.update(cx, |card, cx| card.measure_height(cover, state.owner.clone(), index, window, cx).map(Some))
            })
        } else {
            content
        }
        .on_retain(move |range, window, cx| {
            if let Some(window) = window {
                for index in range {
                    let book = rows[index].read(cx).book.clone();
                    BookCardView::prefetch_for_window(&book, window, cx);
                }
            }
        });
        for row in &awaiting {
            row.update(cx, |row, cx| row.prefetch(cx));
        }
        self.pending = Some(PendingInstall { rows: keyed, order, group, content, hits, refresh, awaiting });
        self.commit_if_ready(cx);
    }

    /// Replace the painted results once the new ones can fill the first screen.
    fn commit_if_ready(&mut self, cx: &mut Context<Self>) {
        if !self.pending.as_ref().is_some_and(|pending| pending.awaiting.iter().all(|row| row.read(cx).settled)) {
            return;
        }
        let Some(PendingInstall { rows, order, group, content, hits, refresh, .. }) = self.pending.take() else { return };
        (self.rows, self.order, self.hits) = (rows, order, hits);
        self.flow.update(cx, |flow, cx| {
            flow.refresh_groups([group], content, cx);
            if !refresh {
                flow.show_first_page(cx);
            }
        });
        cx.notify();
    }
}

impl Focusable for NotebookPage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for NotebookPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.navigator.update(cx, |navigator, cx| navigator.refresh_if_needed(cx));
        let navigator = self.navigator.read(cx);
        let query = navigator.notebook_query();
        let loading = navigator.is_loading();
        let books = navigator.listing.book_count();
        let empty = books == 0;
        let error = navigator.error().cloned().or_else(|| navigator.listing.items.entries.iter().filter_map(BrowseEntry::book).find_map(|book| self.rows.get(&book.key())?.read(cx).error.clone()));
        let flow = self.flow.clone();
        let keyboard = flow.clone();
        let theme = components::browser_theme(cx);
        let input = self.search_input(window, cx);
        let heading = components::uses_mobile_navigation(window).then(|| crate::navigation::library_root_heading(if self.content_search { LibraryRoute::Search } else { LibraryRoute::Notebook }, theme));
        let summary = (self.content_search && self.hits > 0).then(|| {
            let books = format!(text!(browse::item_count), if books == 1 { text!(browse::book_noun) } else { text!(browse::books_plural) }, count = books);
            let (first, last) = (self.flow.clone(), self.flow.clone());
            [
                components::supporting_text(format!(text!(browse::hits_in_books), row::hit_count(self.hits), books), theme).flex_none().into_any_element(),
                components::icon_button("search-first-result", text!(browse::first_result), IconName::ArrowUp).on_click(move |_, _, cx| first.update(cx, |flow, cx| flow.show_first_page(cx))).into_any_element(),
                components::icon_button("search-last-result", text!(browse::last_result), IconName::ArrowDown).on_click(move |_, _, cx| last.update(cx, |flow, cx| flow.show_last_page(cx))).into_any_element(),
            ]
        });
        let topbar = components::topbar(theme).children(heading).child(components::browser_search_control(&input)).children(summary.into_iter().flatten());
        let body = components::full_size_column()
            .relative()
            .track_focus(&self.focus)
            .key_context("NavigationKeys")
            .on_action(cx.listener(move |page, key: &NavigationKey, window, cx| match key {
                NavigationKey::PreviousPage => {
                    keyboard.update(cx, |flow, cx| flow.previous_with_axis(PaginatorAxis::Vertical, cx));
                }
                NavigationKey::NextPage => {
                    keyboard.update(cx, |flow, cx| flow.next_with_axis(PaginatorAxis::Vertical, cx));
                }
                NavigationKey::Move(movement) if page.content_search => {
                    // Up from the first row returns to the search field.
                    if !page.move_cursor(*movement, cx) {
                        match (movement, page.search.cached()) {
                            (CursorMove::Up, Some(input)) => input.read(cx).focus_handle(cx).focus(window, cx),
                            _ => cx.propagate(),
                        }
                    }
                }
                _ => cx.propagate(),
            }))
            // A single-line input swallows up and down, so take them before it does.
            .capture_key_down(cx.listener(|page, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "down" && page.content_search && !event.keystroke.modifiers.modified() && page.search.focused(window, cx) {
                    // Hand the keyboard to the results, so left and right no longer edit the query.
                    page.focus.focus(window, cx);
                    page.move_cursor(CursorMove::Down, cx);
                    cx.stop_propagation();
                }
            }))
            .child(topbar)
            .child(components::notebook_listing().child(flow.clone()).when(!loading && error.is_none() && empty, |body| {
                let message = if self.content_search && query.search.trim().chars().take(3).count() < 3 {
                    text!(browse::search_minimum_characters)
                } else if self.content_search || !query.search.is_empty() {
                    text!(browse::no_matches)
                } else {
                    text!(browse::no_annotations_yet)
                };
                body.child(components::browser_state_overlay(components::supporting_text(message, theme), false, theme))
            }));
        let body = if let Some(editor) = &self.annotation_editor { body.child(annotation_editor::editor_overlay(&editor.view, None, window, cx)) } else { body };
        with_retry_banner(body.into_any_element(), error, "notebook-retry", cx.listener(|page, _, _, cx| page.refresh(cx)))
    }
}
