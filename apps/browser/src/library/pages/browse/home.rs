//! Home: read-only shelves of recent activity, for opening books. The topbar
//! chooses the shelf; the browse grid shows its books.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{Anchor, App, AppContext, Context, Entity, FocusHandle, Focusable, IntoElement, MouseButton, Render, SharedString, Window, div};
use gpui_component::menu::{DropdownMenu as _, OpenContextMenu};
use library_model::{BrowseEntry, BrowseLocation, BrowsePathSegment, BrowseRow, HomeShelf};
use ui_components as components;

use super::cards::PagedCards;
use super::controls::{BrowseControls, browse_options_control};
use super::events::{BrowseEvent, BrowseEvents};
use super::input::BrowseInput;
use super::listing::{BrowseItem, BrowseKind, BrowseListing};
use super::navigator::{BrowseNavigator, Loaded};
use crate::{NavigationKey, NextHomeShelf, PreviousHomeShelf};
use crate::library::pages::with_retry_banner;
use crate::library::services::LibraryContext;

fn shelf_label(shelf: HomeShelf) -> SharedString {
    components::browse_location_label(BrowseLocation::Home(shelf), "").to_owned().into()
}

pub(crate) struct HomePage {
    navigator: Entity<BrowseNavigator>,
    cards: Entity<PagedCards>,
    events: BrowseEvents,
    focus: FocusHandle,
    shown: HomeShelf,
}

impl HomePage {
    pub(crate) fn new(ui: LibraryContext, cx: &mut Context<Self>) -> Self {
        // Cards here only open books, so they raise no folder commands.
        let listing = BrowseListing::new(ui.clone(), BrowseKind::Home, Rc::new(|_, _, _| {}));
        // The only requests Home's grid makes are menus over its books.
        let commands = listing.commands();
        let events: BrowseEvents = Rc::new(move |event, window, cx| {
            let BrowseEvent::ItemsMenu(items, position) = event else { return };
            let books: Vec<_> = items.iter().filter_map(BrowseItem::book).cloned().collect();
            if !books.is_empty() {
                commands.show_menu(books, position, window, cx);
            }
        });
        let navigator = cx.new(|cx| BrowseNavigator::new(ui, BrowseKind::Home, listing, cx));
        cx.observe(&navigator, |_, _, cx| cx.notify()).detach();
        let selection = cx.new(|_| Default::default());
        // The result's links name the shelves; the grid shows only the books.
        let cards = cx.new(|cx| {
            let mut cards = PagedCards::new(navigator.clone(), selection, events.clone(), cx);
            cards.configure(true, cx);
            cards
        });
        // A shelf that empties gives way to the first one still holding books.
        cx.subscribe(&navigator, |home, _, _: &Loaded, cx| {
            let shelves = home.shelves(cx);
            if let Some(&first) = shelves.first().filter(|_| !shelves.contains(&home.shown)) {
                home.show(first, cx);
            }
        })
        .detach();
        Self { navigator, cards, events, focus: cx.focus_handle(), shown: HomeShelf::RecentlyRead }
    }

    /// The shelves holding books, in Home's order.
    fn shelves(&self, cx: &App) -> Vec<HomeShelf> {
        let entries = &self.navigator.read(cx).listing.items.entries;
        entries
            .iter()
            .filter_map(|entry| match entry {
                BrowseEntry::Link(BrowseRow { id: BrowseLocation::Home(shelf), .. }) => Some(*shelf),
                _ => None,
            })
            .collect()
    }

    fn show(&mut self, shelf: HomeShelf, cx: &mut Context<Self>) {
        self.shown = shelf;
        self.navigator.update(cx, |navigator, cx| navigator.open_path(vec![BrowsePathSegment { id: BrowseLocation::Home(shelf), name: String::new() }], cx));
    }

    /// Moves to the next or previous shelf, wrapping around.
    fn step_shelf(&mut self, step: isize, cx: &mut Context<Self>) {
        let shelves = self.shelves(cx);
        let Some(current) = shelves.iter().position(|&shelf| shelf == self.shown) else { return };
        self.show(shelves[(current as isize + step).rem_euclid(shelves.len() as isize) as usize], cx);
    }

    /// Content-width tabs, collapsing to the title menu in a compact window like the
    /// browse page's view switch. A lone shelf is just named.
    fn render_switcher(&self, compact: bool, cx: &Context<Self>) -> gpui::Div {
        let theme = components::browser_theme(cx);
        let shown = self.shown;
        let shelves = self.shelves(cx);
        match shelves.as_slice() {
            [] => return components::browser_topbar_left(),
            [only] => return components::mobile_navigation_heading(shelf_label(*only), None, theme),
            _ => {}
        }
        if !compact {
            let tabs = shelves.iter().map(|&shelf| {
                components::tab_button(("home-shelf", shelf as usize), shelf_label(shelf), shelf == shown, theme)
                    .flex_none()
                    .w_auto()
                    .border_color(if shelf == shown { theme.accent } else { gpui::transparent_black() })
                    .text_color(if shelf == shown { theme.text } else { theme.text_muted })
                    .hover(|style| style.text_color(theme.text))
                    .on_click(cx.listener(move |home, _, _, cx| home.show(shelf, cx)))
            });
            return components::browser_topbar_left().pl(gpui::px(components::SPACE_MD)).child(components::row(components::SPACE_SM).flex_none().children(tabs));
        }
        let page = cx.entity();
        let title = components::mobile_navigation_menu_title("home-shelf-menu", shelf_label(shown), theme).dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, window, _| {
            menu = menu.touch_friendly(components::touch_ui());
            for &shelf in &shelves {
                menu = menu.item(components::menu_item(shelf_label(shelf), window.listener_for(&page, move |home, _, _, cx| home.show(shelf, cx))).checked(shelf == shown));
            }
            menu
        });
        // The dropdown wraps its trigger; give the wrapper the heading's width.
        components::mobile_navigation_heading(div().w_full().min_w_0().child(title), None, theme)
    }
}

impl Focusable for HomePage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for HomePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.navigator.update(cx, |navigator, cx| navigator.refresh_if_needed(cx));
        let error = self.navigator.read(cx).error().cloned();
        #[cfg(target_os = "android")]
        if self.navigator.read(cx).listing.installed_query.is_some() || error.is_some() {
            crate::android_startup::initial_content_ready(window, cx);
        }
        let navigator = self.navigator.read(cx);
        let compact = components::WindowWidthClass::for_window(window).is_compact();
        // Home's only option is the format filter, offered when the library has several formats.
        let offered = navigator.listing.controls != BrowseControls::default() || !navigator.options.formats.is_empty();
        let filter = offered.then(|| browse_options_control(self.navigator.clone(), &navigator.options, false, compact, Anchor::TopRight));
        let header = components::browser_header(Some(self.render_switcher(compact, cx)), components::browser_topbar_right(window).children(filter), None, components::browser_theme(cx));
        let keyboard = self.cards.clone();
        let menu = self.cards.clone();
        let events = self.events.clone();
        let grid = div()
            .flex_1()
            .min_h_0()
            .track_focus(&self.focus)
            .key_context("NavigationKeys")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|home, _, window, cx| {
                    if !home.focus.contains_focused(window, cx) {
                        home.focus.focus(window, cx);
                    }
                }),
            )
            .on_action(move |key: &NavigationKey, window, cx| {
                if !keyboard.update(cx, |cards, cx| cards.handle_key(*key, window, cx)) {
                    cx.propagate();
                }
            })
            .on_action(move |_: &OpenContextMenu, window, cx| match menu.read(cx).cursor_menu(window, cx) {
                Some(event) => events(event, window, cx),
                None => cx.propagate(),
            })
            .child(self.cards.clone());
        let content = components::column(0.0)
            .size_full()
            .key_context("HomePage")
            .on_action(cx.listener(|home, _: &NextHomeShelf, _, cx| home.step_shelf(1, cx)))
            .on_action(cx.listener(|home, _: &PreviousHomeShelf, _, cx| home.step_shelf(-1, cx)))
            .child(header)
            .child(grid);
        with_retry_banner(content.into_any_element(), error, "retry-section", cx.listener(|home, _, _, cx| home.navigator.update(cx, |navigator, cx| navigator.reload(cx))))
    }
}
