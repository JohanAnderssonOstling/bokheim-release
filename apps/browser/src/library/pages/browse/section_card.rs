//! Container cards show nested entries without book previews.
//! Container cards use compact rem sizing, independent of book shelves.
//! Home shelves and author cards show books in a horizontal strip.
//! Tab reaches each child and book; Enter opens it and Ctrl+Enter opens its menu.

use ui_text::text;

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, EntityId, IntoElement, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, View, ViewElement, Window, div};
use gpui_component::IconName;
use library_model::{BrowseLocation, BrowseRow};
use ui_components as components;

use super::drag_drop::{DragSource, folder_drag_source};
use super::events::{BrowseEvent, BrowseEvents};
use super::layout::BrowseContent;
use super::listing::{BrowseItems, BrowseKind, BrowseSection, is_author_heading, is_book_shelf, resolve_items};
use super::page::BrowseSplitSide;
use super::selection::BrowseSelection;
use crate::library::operations::BookCommands;
use crate::library::widgets::{Paginator, PaginatorAxis, PaginatorPosition, new_paginator};

pub(super) struct SectionCard {
    events: BrowseEvents,
    id: String,
    child_icon: components::NavigationIcon,
    catalog: bool,
    parent: BrowseRow,
    flow: Entity<Paginator>,
    items: Rc<BrowseItems>,
}

impl SectionCard {
    pub(super) fn new(events: BrowseEvents, section: BrowseSection, kind: BrowseKind, catalog: bool, commands: BookCommands, selection: Entity<BrowseSelection>, position: Option<PaginatorPosition>, cx: &mut Context<Self>) -> Self {
        let BrowseSection { parent, entries } = section;
        let id = format!("{}-section-{}", kind.list_prefix(), parent.id);
        let child_icon = if catalog { components::NavigationIcon::Building2 } else { kind.child_icon() };
        let items = BrowseItems::new(entries, parent.id);
        let owner = cx.weak_entity();
        let menu_events = events.clone();
        let paginator = new_paginator(format!("{id}-contents")).flow_axis(PaginatorAxis::Horizontal).horizontal_only().select_on_drag().next_page_preview_in_remaining_space().on_context_menu(move |id, position, window, cx| {
            let Some(card) = owner.upgrade() else { return };
            let card = card.read(cx);
            if id.is_none()
                && let Some(folder) = card.parent.id.folder()
            {
                menu_events(BrowseEvent::FolderContentsMenu(folder, position), window, cx);
                cx.stop_propagation();
                return;
            }
            let flow = card.flow.read(cx);
            let ids = id.map(|id| flow.target_ids(&id)).unwrap_or_else(|| flow.selection().iter().filter_map(|&index| flow.child_id(index).cloned()).collect());
            let items = resolve_items(&ids, &card.items);
            if !items.is_empty() {
                menu_events(BrowseEvent::ItemsMenu(items, position), window, cx);
                cx.stop_propagation();
            }
        });
        let (groups, content) = BrowseContent::new(events.clone(), kind, items.clone(), commands, selection.clone(), Rc::default(), true, false).groups(cx);
        let flow = cx.new(|cx| {
            let mut paginator = paginator;
            paginator.install_groups(groups, content, false, position.as_ref(), cx);
            paginator
        });
        selection.update(cx, |selection, cx| selection.restore_paginator(flow.clone(), &items, cx));
        BrowseSelection::track_paginator(&selection, &flow, cx, |card, _| card.items.clone()).detach();
        Self { events, id, child_icon, catalog, parent, flow, items }
    }

    pub(super) fn position(&self, cx: &App) -> PaginatorPosition {
        self.flow.read(cx).position().without_selection()
    }

    fn band_index(&self) -> usize {
        let parent = &self.parent;
        let key = match parent.id {
            BrowseLocation::Folder(_) => parent.name.clone(),
            BrowseLocation::Subject(route) | BrowseLocation::Catalog(route) => route.to_string(),
            BrowseLocation::Author(author) | BrowseLocation::CatalogAuthor(author) => author.map(|id| id.to_string()).unwrap_or_default(),
            _ => parent.id.to_string(),
        };
        components::section_card_band_index(self.child_icon, &key)
    }

    pub(super) fn present(card: Entity<Self>, focused: bool, selected: bool, marquee: bool, header_drag: Option<DragSource>, preview: bool) -> ViewElement<SectionCardElement> {
        ViewElement::new(SectionCardElement { card, focused, selected, marquee, header_drag, preview })
    }
}

pub(super) struct SectionCardElement {
    card: Entity<SectionCard>,
    focused: bool,
    selected: bool,
    marquee: bool,
    header_drag: Option<DragSource>,
    preview: bool,
}

impl View for SectionCardElement {
    fn entity_id(&self) -> Option<EntityId> {
        Some(self.card.entity_id())
    }
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        self.card.update(cx, |card, cx| card.render_card(self.focused, self.selected, self.marquee, self.header_drag, self.preview, window, cx))
    }
}

impl SectionCard {
    fn open_body_menu(&self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let flow = self.flow.read(cx);
        if flow.visible_child_range().into_iter().flatten().any(|index| flow.child_bounds(index).is_some_and(|bounds| bounds.contains(&position))) {
            return;
        }
        if let Some(folder) = self.parent.id.folder() {
            (self.events)(BrowseEvent::FolderContentsMenu(folder, position), window, cx);
            cx.stop_propagation();
        }
    }

    fn render_card(&mut self, focused: bool, selected: bool, marquee: bool, header_drag: Option<DragSource>, preview: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = components::browser_theme(cx);
        let empty_container = self.items.entries.is_empty();
        let container = empty_container || (!is_book_shelf(self.parent.id) && !self.items.entries.iter().any(|entry| entry.book().is_some()));
        let flow = self.flow.read(cx);
        let arrow = |id: &str, label: &str, icon: IconName, enabled: bool, forward: bool| {
            components::section_card_cover_arrow(format!("{}-{id}", self.id), label.to_owned(), icon, enabled, theme).on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).on_click(cx.listener(move |card, _, _, cx| {
                cx.stop_propagation();
                card.flow.update(cx, |flow, cx| if forward { flow.next_with_axis(PaginatorAxis::Horizontal, cx) } else { flow.previous_with_axis(PaginatorAxis::Horizontal, cx) });
            }))
        };
        let arrows = [arrow("previous-contents", text!(browse::previous_entries), IconName::ChevronLeft, flow.has_previous(), false), arrow("next-contents", text!(browse::next_entries), IconName::ChevronRight, flow.has_next(), true)];
        let parent = &self.parent;
        let author = is_author_heading(parent.id);
        let remote = matches!(parent.id, BrowseLocation::RemoteCatalog(_));
        let count = (!remote && !empty_container).then_some(parent.book_count);
        let pager = (!remote && !empty_container && !components::uses_mobile_navigation(window)).then_some(arrows);
        let location = parent.id;
        let events = self.events.clone();
        let title = components::row(components::SPACE_SM)
            .min_w_0()
            .when(self.catalog, |title| title.child(components::navigation_icon(self.child_icon)))
            .child(components::single_line(components::browse_location_label(parent.id, &parent.name).to_owned()).flex_1())
            .id("title")
            .when(!marquee, |title| {
                title.cursor_pointer().hover(|style| style.underline()).on_click(move |event, window, cx| {
                    cx.stop_propagation();
                    let event = if event.modifiers().control && crate::split_panes_available(window) { BrowseEvent::SplitChild(location, BrowseSplitSide::Left) } else { BrowseEvent::OpenChild(location) };
                    events(event, window, cx);
                })
            });
        let heading = div().id(format!("browse-card-title-{}", parent.id)).debug_selector(|| format!("browse-card-title-{}", parent.id));
        let band = components::section_card_band(self.band_index(), heading, title, container, author, components::BookCardInteraction { focused, selected, marquee }, count, pager, theme)
            .id(format!("{}-drag-header", self.id))
            .on_click(|_, _, cx| cx.stop_propagation());
        let band = match header_drag {
            Some(source) => folder_drag_source(band, source),
            None => band,
        };
        components::section_card_frame(focused || selected, theme)
            .child(band)
            .when(!empty_container, |frame| {
                let contents = if preview { Paginator::preview(self.flow.clone(), window, cx).into_any_element() } else { self.flow.clone().into_any_element() };
                frame.child(components::section_card_body(
                    div()
                        .id(format!("{}-body", self.id))
                        .child(contents)
                        .when(!preview, |body| {
                            body.on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|card, event: &MouseDownEvent, window, cx| {
                                    if !components::uses_mobile_navigation(window) {
                                        card.open_body_menu(event.position, window, cx);
                                    }
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Right,
                                cx.listener(|card, event: &MouseUpEvent, window, cx| {
                                    if components::uses_mobile_navigation(window) {
                                        card.open_body_menu(event.position, window, cx);
                                    }
                                }),
                            )
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, _, cx| cx.stop_propagation()),
                    container,
                    author,
                    theme,
                ))
            })
            .into_any_element()
    }
}
