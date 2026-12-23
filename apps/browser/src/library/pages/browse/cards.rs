//! The cards view of a browse page: the navigator's listing as chips, section
//! cards and book cards in one paginated grid. What a card asks for — to open
//! a child, a menu, a drop — goes to the page through [`BrowseEvents`], since
//! only the page knows what its kind does with it.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use gpui::prelude::*;
use gpui::{App, Context, Entity, IntoElement, Render, Subscription, Window, point};
use gpui_component::{Disableable, IconName};
use library_model::BrowseLocation;
use ui_components as components;

use super::events::{BrowseEvent, BrowseEvents};
use super::input::BrowseInput;
use super::layout::BrowseContent;
use super::listing::{BrowseItem, resolve_items};
use super::navigator::{BrowseNavigator, Loaded};
use super::selection::BrowseSelection;
use crate::NavigationKey;
use crate::library::widgets::{Paginator, PaginatorAxis, PaginatorContent, PaginatorEvent, PaginatorGroup, PaginatorPosition, activate_paginator, new_paginator};

pub(super) struct PagedCards {
    navigator: Entity<BrowseNavigator>,
    selection: Entity<BrowseSelection>,
    events: BrowseEvents,
    books_only: bool,
    paginator: Entity<Paginator>,
    section_positions: Rc<RefCell<HashMap<BrowseLocation, PaginatorPosition>>>,
    pending_install: Option<Loaded>,
    positions: HashMap<(BrowseLocation, bool), PaginatorPosition>,
    _subscriptions: [Subscription; 5],
}

impl PagedCards {
    pub(super) fn new(navigator: Entity<BrowseNavigator>, selection: Entity<BrowseSelection>, events: BrowseEvents, cx: &mut Context<Self>) -> Self {
        let prefix = navigator.read(cx).kind.list_prefix();
        let menu_navigator = navigator.downgrade();
        let menu_events = events.clone();
        let paginator = cx.new(|cx: &mut Context<Paginator>| {
            let paginator = new_paginator(format!("{prefix}-browse-paginator")).flow_axis(PaginatorAxis::Vertical);
            let this = cx.entity().downgrade();
            paginator.selectable().on_context_menu(move |id, position, window, cx| {
                let event = match id {
                    Some(id) => {
                        let (Some(navigator), Some(paginator)) = (menu_navigator.upgrade(), this.upgrade()) else { return };
                        let listing = &navigator.read(cx).listing;
                        // Control-click on a child splits instead, from its own handler.
                        if window.modifiers().control && crate::split_panes_available(window) && listing.item(&id).is_some_and(|item| item.child().is_some()) {
                            return;
                        }
                        BrowseEvent::ItemsMenu(resolve_items(&paginator.read(cx).target_ids(&id), &listing.items), position)
                    }
                    None => BrowseEvent::SpaceMenu(position),
                };
                menu_events(event, window, cx);
            })
        });
        let subscriptions = [
            cx.subscribe(&navigator, |cards, _, loaded: &Loaded, cx| {
                let previous = cards.pending_install.take();
                cards.pending_install = Some(Loaded { left: previous.as_ref().and_then(|loaded| loaded.left).or(loaded.left), refresh: previous.is_none_or(|previous| previous.refresh) && loaded.refresh });
                cx.notify();
            }),
            BrowseSelection::track_paginator(&selection, &paginator, cx, |cards, cx| cards.navigator.read(cx).listing.items.clone()),
            cx.observe_global::<crate::preferences::CoverTextSetting>(|cards, cx| cards.refresh_layout(cx)),
            cx.observe(&navigator, |_, _, cx| cx.notify()),
            cx.subscribe(&paginator, |cards, _, event: &PaginatorEvent, cx| {
                if let PaginatorEvent::MoreItemsNeeded = event {
                    cards.navigator.update(cx, |navigator, cx| navigator.load_more_catalog(cx));
                }
                cx.notify();
            }),
        ];
        Self { navigator, selection, events, books_only: false, paginator, section_positions: Rc::default(), positions: HashMap::new(), pending_install: None, _subscriptions: subscriptions }
    }

    fn install(&mut self, loaded: &Loaded, cx: &mut Context<Self>) {
        if let Some(left) = loaded.left {
            self.positions.insert((left, self.books_only), self.paginator.read(cx).position());
        }
        let (groups, content) = self.groups(cx);
        let location = self.navigator.read(cx).destination.location;
        let restored = loaded.left.and_then(|_| self.positions.get(&(location, self.books_only)).cloned());
        self.paginator.update(cx, |paginator, cx| {
            paginator.install_groups(groups, content, loaded.refresh, restored.as_ref(), cx);
        });
        if self.selection.read(cx).owns_paginator(&self.paginator) {
            let items = self.navigator.read(cx).listing.items.clone();
            self.selection.update(cx, |selection, cx| selection.select_paginator(self.paginator.clone(), &items, cx));
        }
        cx.notify();
    }

    pub(super) fn configure(&mut self, books_only: bool, cx: &mut Context<Self>) {
        if self.books_only != books_only
            && let Some(loaded) = self.pending_install.take()
        {
            self.install(&loaded, cx);
        }
        if self.books_only == books_only {
            return;
        }
        let location = self.navigator.read(cx).destination.location;
        self.positions.insert((location, self.books_only), self.paginator.read(cx).position());
        self.books_only = books_only;
        let restored = self.positions.get(&(location, books_only)).cloned();
        let (groups, content) = self.groups(cx);
        self.paginator.update(cx, |paginator, cx| {
            paginator.install_groups(groups, content, false, restored.as_ref(), cx);
            paginator.clear_selection(cx);
        });
        cx.notify();
    }

    /// Rebuilds row heights when the cover text setting changes.
    ///
    /// The cards themselves pick the change up on their own — see
    /// `BookCardView`'s own global observer — but the row height the
    /// paginator reserves for them is decided here, and has to be recomputed
    /// alongside them or the grid keeps the old gap under a card that no
    /// longer has anything in it.
    fn refresh_layout(&mut self, cx: &mut Context<Self>) {
        if self.pending_install.is_some() || self.paginator.read(cx).is_empty() {
            return;
        }
        let (groups, content) = self.groups(cx);
        self.paginator.update(cx, |paginator, cx| paginator.refresh_groups(groups, content, cx));
        cx.notify();
    }

    fn groups(&mut self, cx: &mut Context<Self>) -> (Vec<PaginatorGroup>, PaginatorContent) {
        let navigator = self.navigator.read(cx);
        BrowseContent::new(self.events.clone(), navigator.kind, navigator.listing.items.clone(), navigator.listing.commands(), self.selection.clone(), self.section_positions.clone(), false, self.books_only).groups(cx)
    }
}

impl BrowseInput for PagedCards {
    fn handle_key(&mut self, key: NavigationKey, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // Arrows move the cursor; the page turns as a consequence of the cursor
        // walking off it. PageUp and PageDown remain the explicit whole-page
        // jump, and are the only way to page without moving the cursor.
        match key {
            NavigationKey::Move(movement) => self.paginator.update(cx, |paginator, cx| paginator.move_cursor(movement, cx)),
            NavigationKey::Activate => {
                activate_paginator(&self.paginator, window, cx);
                true
            }
            NavigationKey::PreviousPage => self.paginator.update(cx, |paginator, cx| paginator.previous_with_axis(PaginatorAxis::Vertical, cx)),
            NavigationKey::NextPage => self.paginator.update(cx, |paginator, cx| paginator.next_with_axis(PaginatorAxis::Vertical, cx)),
        }
    }

    fn cursor_item(&self, cx: &App) -> Option<BrowseItem> {
        let paginator = self.paginator.read(cx);
        let id = paginator.child_id(paginator.context_menu_index()?)?;
        self.navigator.read(cx).listing.item(id)
    }

    /// The selection, or the item under the keyboard cursor, with its menu
    /// anchored below the first target rather than under the pointer.
    fn cursor_menu(&self, _: &Window, cx: &App) -> Option<BrowseEvent> {
        let paginator = self.paginator.read(cx);
        let cursor = paginator.context_menu_index()?;
        // A keyboard selection can span pages; anchor to the visible cursor
        // when its first selected item is on another page.
        let bounds = paginator.child_bounds(cursor).or_else(|| paginator.cursor().and_then(|index| paginator.child_bounds(index)))?;
        let id = paginator.child_id(cursor)?;
        let items = resolve_items(&paginator.target_ids(id), &self.navigator.read(cx).listing.items);
        Some(BrowseEvent::ItemsMenu(items, point(bounds.left(), bounds.bottom())))
    }
}

impl Render for PagedCards {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(loaded) = self.pending_install.take() {
            self.install(&loaded, cx);
        }
        let navigator = self.navigator.read(cx);
        let remote = matches!(navigator.destination.location, BrowseLocation::RemoteCatalog(_));
        let loading = navigator.is_loading();
        let has_more = navigator.catalog_has_more() && !loading && navigator.error().is_none();
        self.paginator.update(cx, |paginator, cx| paginator.set_has_more(has_more, cx));
        let paginator = self.paginator.read(cx);
        let ready = paginator.page_turn_ready() || paginator.is_empty();
        let previous = paginator.has_previous() && ready;
        let next = paginator.has_next() && ready;
        let controls = remote.then(|| {
            components::action_row().justify_end().children([(false, previous, IconName::ChevronLeft, "Previous page"), (true, next, IconName::ChevronRight, "Next page")].map(|(next, enabled, icon, label)| {
                components::icon_button(("catalog-page", usize::from(next)), label, icon).disabled(!enabled).on_click(cx.listener(move |cards, _, _, cx| {
                    cards.paginator.update(cx, |paginator, cx| if next { paginator.next_with_axis(PaginatorAxis::Vertical, cx) } else { paginator.previous_with_axis(PaginatorAxis::Vertical, cx) });
                }))
            }))
        });
        components::full_size_column().child(components::remaining_space_column().child(self.paginator.clone())).children(controls)
    }
}
