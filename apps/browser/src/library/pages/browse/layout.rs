//! Conversion from a listing to paginator groups.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::discriminant;
use std::ops::Range;
use std::rc::Rc;
use std::task::Poll;

use app_preferences::CoverText;
use gpui::prelude::*;
use gpui::{AnyElement, App, Bounds, Div, Entity, MouseButton, Pixels, Point, SharedString, Stateful, Window, div};
use gpui_component::ElementExt as _;
use gpui_component::menu::OpenContextMenu;
use library_model::{BookCardRow, BrowseEntry, BrowseLocation, BrowseRow};
use ui_components as components;

use super::clipboard::FocusedBookClipboard;
use super::drag_drop::{DragSource, folder_drag_source, folder_drop_target};
use super::events::{BrowseEvent, BrowseEvents};
use super::listing::{BrowseItems, BrowseKind, BrowseSection, book_id, chip_id, resolve_items, shows_download_mark};
use super::page::BrowseSplitSide;
use super::section_card::SectionCard;
use super::selection::BrowseSelection;
use crate::library::operations::BookCommands;
use crate::library::widgets::CursorMove;
use crate::library::widgets::{
    BookCardElement, BookCardInteraction, BookCardPresentation, BookCardView, PaginatorChild, PaginatorContent, PaginatorGroup, PaginatorPosition, PaginatorState, book_card_policy, browse_author_card_policy, browse_container_card_sizing,
    browse_container_item_policy, browse_section_card_policy,
};
use crate::{CopyBooks, CutBooks, NavigationKey};

fn download_mark(row: &BrowseRow, events: BrowseEvents, theme: components::BrowserTheme) -> Option<AnyElement> {
    shows_download_mark(row).then(|| {
        let location = row.id;
        components::browse_download_mark(format!("chip-download-{location}"), theme)
            .debug_selector(move || format!("chip-download-{location}"))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                events(BrowseEvent::Download(location), window, cx);
            })
            .into_any_element()
    })
}

/// Independently focusable contents use the same activation and menu as the pointer.
pub(super) fn keyboard_item(frame: Stateful<Div>, menu: impl Fn(Point<Pixels>, &mut Window, &mut App) + 'static, cx: &App) -> Stateful<Div> {
    let bounds = Rc::new(Cell::new(Bounds::default()));
    let menu_bounds = bounds.clone();
    let theme = components::browser_theme(cx);
    components::browse_keyboard_item(frame, theme).on_prepaint(move |laid_out, _, _| bounds.set(laid_out)).on_action(move |_: &OpenContextMenu, window, cx| menu(menu_bounds.get().bottom_left(), window, cx)).on_action(
        move |key: &NavigationKey, window, cx| match key {
            NavigationKey::Move(CursorMove::Left | CursorMove::Up) => window.focus_prev(cx),
            NavigationKey::Move(CursorMove::Right | CursorMove::Down) => window.focus_next(cx),
            _ => cx.propagate(),
        },
    )
}

/// One installed result snapshot and its currently retained card views.
pub(super) struct BrowseContent {
    events: BrowseEvents,
    kind: BrowseKind,
    items: Rc<BrowseItems>,
    range: Range<usize>,
    commands: BookCommands,
    selection: Entity<BrowseSelection>,
    positions: Rc<RefCell<HashMap<BrowseLocation, PaginatorPosition>>>,
    presentation: BookCardPresentation,
    books: RefCell<HashMap<usize, (Entity<BookCardView>, Entity<BookCardElement>)>>,
    sections: RefCell<HashMap<usize, Entity<SectionCard>>>,
}

impl BrowseContent {
    pub(super) fn new(
        events: BrowseEvents, kind: BrowseKind, items: Rc<BrowseItems>, commands: BookCommands, selection: Entity<BrowseSelection>, positions: Rc<RefCell<HashMap<BrowseLocation, PaginatorPosition>>>, section: bool, books_only: bool,
    ) -> Rc<Self> {
        // Keep custom catalogs reachable in the catalog graph's book panel.
        let catalog_panel = books_only && !section && kind == BrowseKind::Catalog;
        let items = if catalog_panel {
            BrowseItems::new(items.entries.iter().filter(|entry| entry.book().is_some() || matches!(entry, BrowseEntry::Link(row) if matches!(row.id, BrowseLocation::RemoteCatalog(_)))).cloned().collect::<Vec<_>>().into(), items.scope)
        } else {
            items
        };
        let start = if books_only && !section && !catalog_panel { items.entries.partition_point(|entry| entry.book().is_none()) } else { 0 };
        let range = start..items.entries.len();
        let presentation = if section { BookCardPresentation::Section } else { BookCardPresentation::Grid };
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        let presentation = if books_only && !section { BookCardPresentation::GraphCover } else { presentation };
        Rc::new(Self { events, kind, items, range, commands, selection, positions, presentation, books: RefCell::default(), sections: RefCell::default() })
    }

    fn entry(&self, index: usize) -> &BrowseEntry {
        &self.items.entries[self.range.start + index]
    }

    pub(super) fn groups(self: Rc<Self>, cx: &App) -> (Vec<PaginatorGroup>, PaginatorContent) {
        let cover_text = crate::preferences::current_cover_text(cx);
        let mut groups = Vec::new();
        let mut start = 0;
        for chunk in self.items.entries[self.range.clone()]
            .chunk_by(|a, b| discriminant(a) == discriminant(b) && a.row().is_some_and(|row| matches!(row.id, BrowseLocation::RemoteCatalog(_))) == b.row().is_some_and(|row| matches!(row.id, BrowseLocation::RemoteCatalog(_))))
        {
            let entry = &chunk[0];
            let end = start + chunk.len();
            let policy = match entry {
                // The graph's narrow panel packs bare covers.
                BrowseEntry::Book(_) if self.presentation == BookCardPresentation::GraphCover => book_card_policy(CoverText::CoverOnly, false),
                BrowseEntry::Book(_) => book_card_policy(cover_text, self.presentation == BookCardPresentation::Section),
                _ if self.presentation == BookCardPresentation::Section => browse_container_item_policy(),
                BrowseEntry::Link(_) | BrowseEntry::Container(_) => browse_section_card_policy(),
                BrowseEntry::Shelf(_) => browse_author_card_policy(cover_text),
            };
            groups.push(PaginatorGroup::new(policy, (start..end).map(|index| self.item(index))));
            start = end;
        }
        let measure_height = self.clone();
        let activate = self.clone();
        let retain = self.clone();
        let content = PaginatorContent::new(move |index, state, window, cx| self.render(index, state, window, cx))
            .with_measure_height(move |index, width, state, window, cx| {
                let Some(row) = measure_height.entry(index).book().filter(|_| measure_height.presentation == BookCardPresentation::Grid) else {
                    return Poll::Ready(None);
                };
                measure_height.book(index, row, cx).0.update(cx, |card, cx| card.measure_height(width, state.owner.clone(), index, window, cx).map(Some))
            })
            .on_activate(move |index, window, cx| activate.activate(index, window, cx))
            .on_retain(move |range, window, cx| retain.retain(range, window, cx));
        (groups, content)
    }

    fn book(&self, index: usize, row: &BookCardRow, cx: &mut App) -> (Entity<BookCardView>, Entity<BookCardElement>) {
        self.books
            .borrow_mut()
            .entry(index)
            .or_insert_with(|| {
                let commands = &self.commands;
                let book = BookCardView::create_in_grid(row.clone(), commands.ui.clone(), commands.events.clone(), commands.folder_commands, commands.copy_from_library, cx);
                let view = BookCardView::presentation(book.clone(), self.presentation, cx);
                (book, view)
            })
            .clone()
    }

    fn render_book(&self, index: usize, row: &BookCardRow, state: &PaginatorState, window: &mut Window, cx: &mut App) -> AnyElement {
        // A retained drag snapshot must not repopulate an evicted live cache.
        let transient = state.preview && !self.books.borrow().contains_key(&index);
        let (book, view) = self.book(index, row, cx);
        if transient {
            self.books.borrow_mut().remove(&index);
        }
        let id = book_id(row.key(), row.source_directory);
        let presentation = self.presentation;
        let interaction = BookCardInteraction { focused: state.is_focused(&id), selected: state.is_selected(&id), marquee: state.marquee };
        if state.preview {
            return components::book_card_viewport(presentation == BookCardPresentation::Grid, true).child(BookCardView::preview(&book, presentation, interaction, window, cx)).into_any_element();
        }
        let drag = DragSource::new(state, id.clone(), self.items.clone(), self.commands.ui.clone());
        let painted_bounds = state.hit_bounds(&id);
        view.update(cx, |view, _| {
            view.frame = Some(Rc::new(move |card, cx| {
                let mut frame = div().w_full().min_w_0().relative().flex_none().id(id.clone()).child(card);
                if presentation != BookCardPresentation::Grid {
                    let activate = book.clone();
                    let menu = book.clone();
                    frame = keyboard_item(frame, move |position, window, cx| BookCardView::open_menu(&menu, position, window, cx), cx).on_click(move |event, window, cx| {
                        if event.is_keyboard() {
                            BookCardView::activate(&activate, event.position(), window, cx);
                            cx.stop_propagation();
                        }
                    });
                    let copy = book.clone();
                    let cut = book.clone();
                    frame = frame.on_action(move |_: &CopyBooks, window, cx| dispatch_book_clipboard(&copy, false, window, cx)).on_action(move |_: &CutBooks, window, cx| dispatch_book_clipboard(&cut, true, window, cx));
                }
                if presentation == BookCardPresentation::Section && !interaction.selected {
                    frame = frame.on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
                }
                if let Some(source) = &drag {
                    frame = folder_drag_source(frame, source.clone());
                }
                let painted_bounds = painted_bounds.clone();
                frame
                    .on_prepaint(move |bounds, _, _| {
                        if let Some(painted) = &painted_bounds {
                            painted.set(bounds);
                        }
                    })
                    .into_any_element()
            }));
        });
        components::book_card_viewport(presentation == BookCardPresentation::Grid, false).child(BookCardView::present(view, interaction, window, cx)).into_any_element()
    }

    fn menu(&self, ids: &[SharedString], position: Point<Pixels>, window: &mut Window, cx: &mut App) {
        (self.events)(BrowseEvent::ItemsMenu(resolve_items(ids, &self.items), position), window, cx);
    }

    fn interactions(self: &Rc<Self>, frame: Stateful<Div>, row: &BrowseRow, state: &PaginatorState, drag: Option<DragSource>, theme: components::BrowserTheme) -> Stateful<Div> {
        let location = row.id;
        let selected = state.is_selected(&chip_id(location));
        let marquee = state.marquee;
        let events = self.events.clone();
        let menu = self.clone();
        let hold = self.clone();
        let ids: Rc<[SharedString]> = state.target_ids(&chip_id(location)).into();
        let hold_ids = ids.clone();
        let mut frame = frame
            // Claim an unselected child's press before the page opens its menu.
            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                if !selected || (event.modifiers.control && crate::split_panes_available(window)) {
                    cx.stop_propagation();
                }
            })
            .on_click(move |event, window, cx| {
                if !marquee {
                    let event = if event.modifiers().control && crate::split_panes_available(window) { BrowseEvent::SplitChild(location, BrowseSplitSide::Left) } else { BrowseEvent::OpenChild(location) };
                    events(event, window, cx);
                }
                cx.stop_propagation();
            })
            .on_aux_click(move |event, window, cx| {
                if !event.is_secondary() {
                    return;
                }
                if event.modifiers().control && crate::split_panes_available(window) {
                    (menu.events)(BrowseEvent::SplitChild(location, BrowseSplitSide::Right), window, cx);
                } else if selected {
                    return;
                } else {
                    menu.menu(&ids, event.position(), window, cx);
                }
                cx.stop_propagation();
            })
            .on_long_press(move |event, window, cx| {
                if !selected {
                    hold.menu(&hold_ids, event.position, window, cx);
                    cx.stop_propagation();
                }
            });
        if self.items.source().is_some() {
            if let BrowseLocation::Folder(destination) = row.id {
                frame = folder_drop_target(frame, *self.commands.ui.backend().id(), destination, row.name.clone().into(), true, self.events.clone(), theme);
            }
            if let Some(drag) = drag {
                frame = folder_drag_source(frame, drag);
            }
        }
        frame
    }

    fn render_navigation(self: &Rc<Self>, index: usize, row: &BrowseRow, state: &PaginatorState, cx: &mut App) -> AnyElement {
        let entry = self.entry(index);
        let id = chip_id(row.id);
        let selected = state.is_selected(&id);
        let focused = state.is_focused(&id);
        let theme = components::browser_theme(cx);
        let drag = (!state.preview && (self.presentation != BookCardPresentation::Section || selected)).then(|| DragSource::new(state, id.clone(), self.items.clone(), self.commands.ui.clone())).flatten();
        if self.presentation == BookCardPresentation::Section {
            let item = components::section_card_subject(format!("{id}-row"), row.name.clone(), row.book_count, download_mark(row, self.events.clone(), theme), selected, theme).debug_selector(|| format!("browse-section-subject-{}", row.id));
            let item = self.interactions(item, row, state, drag, theme);
            let menu = self.clone();
            let ids = state.target_ids(&id);
            let item = keyboard_item(item, move |position, window, cx| menu.menu(&ids, position, window, cx), cx);
            let painted_bounds = state.hit_bounds(&id);
            return div()
                .size_full()
                .child(item)
                .on_children_prepainted(move |children, _, _| {
                    if let (Some(painted), Some(bounds)) = (&painted_bounds, children.first()) {
                        painted.set(*bounds);
                    }
                })
                .into_any_element();
        }
        let section = match entry {
            BrowseEntry::Container(section) | BrowseEntry::Shelf(section) => section.clone(),
            _ => BrowseSection { parent: row.clone(), entries: Default::default() },
        };
        let catalog = matches!(row.id, BrowseLocation::RemoteCatalog(_)) && matches!(self.items.scope, BrowseLocation::Catalog(_) | BrowseLocation::CatalogAuthor(_));
        let transient = state.preview && !self.sections.borrow().contains_key(&index);
        let card = self
            .sections
            .borrow_mut()
            .entry(index)
            .or_insert_with(|| cx.new(|cx| SectionCard::new(self.events.clone(), section, self.kind, catalog, self.commands.clone(), self.selection.clone(), self.positions.borrow().get(&row.id).cloned(), cx)))
            .clone();
        if transient {
            self.sections.borrow_mut().remove(&index);
        }
        let item = SectionCard::present(card, focused, selected, state.marquee, drag, state.preview);
        if state.preview {
            return div().relative().size_full().child(item).into_any_element();
        }
        self.interactions(div().id(format!("browse-card-frame-{}", row.id)).relative().size_full().child(item), row, state, None, theme).into_any_element()
    }

    fn item(&self, index: usize) -> PaginatorChild {
        let entry = self.entry(index);
        let mut item = PaginatorChild::new();
        if let Some(book) = entry.book() {
            item = item.with_id(book_id(book.key(), book.source_directory)).with_hit_bounds(Rc::default()).prevent_selection_start();
            if self.presentation == BookCardPresentation::Grid {
                item = item.with_own_cell();
            }
        } else if let Some(row) = entry.row() {
            item = item.with_id(chip_id(row.id));
            if self.presentation == BookCardPresentation::Section {
                item = item.with_hit_bounds(Rc::default());
            } else if let BrowseEntry::Container(section) = entry {
                item = item.with_sizing(browse_container_card_sizing(section.entries.len())).with_own_cell();
            } else if let BrowseEntry::Link(_) = entry {
                item = item.with_sizing(browse_container_card_sizing(0)).with_own_cell();
            } else if let BrowseEntry::Shelf(_) = entry {
                item = item.with_own_cell();
            }
        }
        item
    }

    fn render(self: &Rc<Self>, index: usize, state: &PaginatorState, window: &mut Window, cx: &mut App) -> AnyElement {
        let entry = self.entry(index);
        match (entry.book(), entry.row()) {
            (Some(row), _) => self.render_book(index, row, state, window, cx),
            (None, Some(row)) => self.render_navigation(index, row, state, cx),
            (None, None) => div().into_any_element(),
        }
    }

    fn activate(&self, index: usize, window: &mut Window, cx: &mut App) {
        if let Some(row) = self.entry(index).book() {
            BookCardView::activate(&self.book(index, row, cx).0, Point::default(), window, cx);
        } else if let Some(row) = self.entry(index).row() {
            (self.events)(BrowseEvent::OpenChild(row.id), window, cx);
        }
    }

    fn retain(&self, range: Range<usize>, window: Option<&Window>, cx: &mut App) {
        self.books.borrow_mut().retain(|index, _| range.contains(index));
        self.sections.borrow_mut().retain(|index, card| {
            if range.contains(index) {
                return true;
            }
            if let Some(row) = self.entry(*index).row() {
                self.positions.borrow_mut().insert(row.id, card.read(cx).position(cx));
            }
            false
        });
        if let Some(window) = window {
            for index in range {
                if let Some(row) = self.entry(index).book() {
                    BookCardView::prefetch_for_window(&self.book(index, row, cx).0, window, cx);
                }
            }
        }
    }
}

fn dispatch_book_clipboard(book: &Entity<BookCardView>, cut: bool, window: &mut Window, cx: &mut App) {
    let book = book.read(cx);
    if book.can_copy()
        && (!cut || book.can_drag())
        && let Some(id) = book.book_id()
    {
        window.dispatch_action(Box::new(FocusedBookClipboard { book: id, source: book.source_directory(), cut }), cx);
    }
}
