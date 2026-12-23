//! A browse page: a navigator and the views of what it lists, with the
//! chrome around them. Every kind has the cards; the trees also have a graph,
//! and folders the commands that go with real directories.

use super::super::search::SearchField;
use app_preferences::BookListView;
use gpui_component::Selectable;
use ui_text::text;

use crate::library::operations::add_catalog_books;
use crate::ui::notify_error;
use crate::{BrowsePageSession, NavigationKey, NavigationSession, PaneRequest};
use std::rc::Rc;

#[cfg(all(feature = "graph", not(feature = "kobo")))]
use super::books_panel::BooksPanel;
use content_address::BookId;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Div, Entity, FocusHandle, Focusable as _, IntoElement, MouseButton, Pixels, Point, Render, SharedString, Stateful, Subscription, Window};
use gpui_component::menu::{DropdownMenu as _, PopupMenu};
use gpui_component::{Icon, IconName};
use library_model::{BrowseLocation, BrowsePathSegment, DirId, ROOT_DIR_ID};
use ui_components as components;

use super::browser_actions::BrowserActions;
use super::cards::PagedCards;
use super::catalog_sources::CatalogSources;
use super::clipboard::{BookClipboard, FocusedBookClipboard};
use super::controls::{browse_language_control, browse_options_control};
use super::drag_drop::{FolderDrop, folder_drop_target, import_drop_target};
use super::events::{BrowseEvent, BrowseEvents};
use super::folder_actions::{FolderActions, FolderTargets, FoldersMoved};
#[cfg(all(feature = "graph", not(feature = "kobo")))]
use super::graph::{BrowseGraph, GraphTap};
use super::input::BrowseInput;
use super::listing::{BrowseItem, BrowseKind, BrowseListing};
use super::navigator::{BrowseNavigator, Loaded};
use super::selection::BrowseSelection;
use super::selection_actions::selection_actions;
use super::table::BookTableView;
use crate::library::pages::with_retry_banner;
use crate::library::services::{FolderPlacement, LibraryContext};
use crate::library::widgets::{BookCardEvent, BookCardEvents, SelectionActionKind};
#[cfg(all(feature = "graph", not(feature = "kobo")))]
use crate::preferences::save_graph_view;
use crate::preferences::{BrowseViewSetting, current_book_list_view, current_graph_view, save_book_list_view};
use crate::{CopyBooks, CutBooks, OpenContextMenu, PasteBooks, UndoLibraryAction};
use ui_components::browse_profile::Stage;

pub(crate) use ui_components::SplitSide as BrowseSplitSide;

/// The shared listing presentation, with an optional page-specific graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrowseView {
    Cards,
    Table,
    #[cfg(all(feature = "graph", not(feature = "kobo")))]
    Graph,
}

impl From<BookListView> for BrowseView {
    fn from(view: BookListView) -> Self {
        match view {
            BookListView::Cards => Self::Cards,
            BookListView::Table => Self::Table,
        }
    }
}

pub(crate) struct BrowsePage {
    ui: LibraryContext,
    navigator: Entity<BrowseNavigator>,
    selection: Entity<BrowseSelection>,
    cards: Entity<PagedCards>,
    table: Option<Entity<BookTableView>>,
    /// How the cards reach the page; also given to the drop targets the page
    /// draws itself.
    browse_events: BrowseEvents,
    /// The graph, on the kinds that are trees.
    #[cfg(all(feature = "graph", not(feature = "kobo")))]
    graph: Option<Entity<BrowseGraph>>,
    #[cfg(all(feature = "graph", not(feature = "kobo")))]
    books_panel: Entity<BooksPanel>,
    /// Folder commands and the shared copy picker on All books.
    folder_actions: Option<Entity<FolderActions>>,
    browser_actions: Option<Entity<BrowserActions>>,
    catalog_sources: Option<Entity<CatalogSources>>,
    /// The book page shown over the location, and its close requests.
    focus: FocusHandle,
    restore_focus: bool,
    search: SearchField,
    _subscriptions: Vec<Subscription>,
    profile_render_pending: Option<Stage>,
}

impl gpui::EventEmitter<PaneRequest> for BrowsePage {}

impl BrowsePage {
    pub(crate) fn new(kind: BrowseKind, ui: LibraryContext, cx: &mut Context<Self>) -> Self {
        let folder_actions = kind.folder_actions().then(|| cx.new(|_| FolderActions::new(ui.clone())));
        let browser_actions = kind.catalog_import().then(|| cx.new(|cx| BrowserActions::new(ui.clone(), cx)));
        // Weak, because the page holds the cards that hold this.
        let page = cx.weak_entity();
        let book_events: BookCardEvents = Rc::new(move |event, window, cx| {
            let _ = page.update(cx, |page, cx| page.handle_book_event(event, window, cx));
        });
        let listing = BrowseListing::new(ui.clone(), kind, book_events);
        let navigator = cx.new(|cx| BrowseNavigator::new(ui.clone(), kind, listing, cx));
        let catalog_sources = (kind == BrowseKind::Catalog).then(|| cx.new(|cx| CatalogSources::new(navigator.clone(), cx)));
        let selection = cx.new(|_| BrowseSelection::default());
        let page = cx.weak_entity();
        let browse_events: BrowseEvents = Rc::new(move |event, window, cx| {
            let _ = page.update(cx, |page, cx| page.handle_browse_event(event, window, cx));
        });
        let focus = cx.focus_handle().tab_index(0).tab_stop(true);
        let cards = cx.new(|cx| PagedCards::new(navigator.clone(), selection.clone(), browse_events.clone(), cx));
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        let graph = kind.supports_graph().then(|| cx.new(|cx| BrowseGraph::new(navigator.clone(), cx)));
        let updates = ui.updates();
        let mut subscriptions = vec![
            cx.observe(&navigator, |_, _, cx| cx.notify()),
            cx.observe(&selection, |_, _, cx| cx.notify()),
            cx.subscribe(&updates, |_, _, _: &crate::library::services::LibraryFileActionsChanged, cx| cx.notify()),
            cx.subscribe(&navigator, |page, navigator, loaded: &Loaded, cx| {
                let items = navigator.read(cx).listing.items.clone();
                page.selection.update(cx, |selection, cx| selection.listing_changed(&items, loaded.left.is_some() || !loaded.refresh, cx));
                // A move can swap the graph and the listing, such as the catalog's grouping switch.
                page.restore_focus |= loaded.left.is_some();
                if log::log_enabled!(target: "browse_profile", log::Level::Debug)
                    && let Some(previous) = page.profile_render_pending.replace(Stage::deferred("listing installation to rendered frame"))
                {
                    previous.cancel();
                }
            }),
            // Only repaints: the empty listing reads whether a scan is running.
            cx.observe(&updates, |_, _, cx| cx.notify()),
            cx.observe_global::<BrowseViewSetting>(Self::view_changed),
        ];
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        if let Some(graph) = &graph {
            subscriptions.push(cx.observe(graph, |_, _, cx| cx.notify()));
            subscriptions.push(cx.subscribe(graph, |page, _, tap: &GraphTap, cx| match tap {
                GraphTap::Select(path) => page.open_path(path.clone(), cx),
                GraphTap::Open => page.set_view(if page.navigator.read(cx).kind == BrowseKind::Catalog { BrowseView::Cards } else { current_book_list_view(cx).into() }, cx),
            }));
        }
        if let Some(sources) = &catalog_sources {
            subscriptions.push(cx.observe(sources, |_, _, cx| cx.notify()));
        }
        if let Some(actions) = &browser_actions {
            subscriptions.push(cx.observe(actions, |_, _, cx| cx.notify()));
        }
        if let Some(actions) = &folder_actions {
            subscriptions.push(cx.subscribe(actions, |page, _, moved: &FoldersMoved, cx| {
                if matches!(page.navigator.read(cx).destination.location, BrowseLocation::Folder(id) if moved.0.contains(&id)) {
                    page.open_path(Vec::new(), cx);
                }
            }));
        }
        Self {
            ui,
            navigator,
            selection,
            cards,
            table: None,
            browse_events,
            #[cfg(all(feature = "graph", not(feature = "kobo")))]
            graph,
            #[cfg(all(feature = "graph", not(feature = "kobo")))]
            books_panel: BooksPanel::new(cx),
            folder_actions,
            browser_actions,
            catalog_sources,
            focus,
            restore_focus: false,
            search: SearchField::default(),
            _subscriptions: subscriptions,
            profile_render_pending: None,
        }
    }

    /// The graph, while it is the view shown.
    #[cfg(all(feature = "graph", not(feature = "kobo")))]
    fn shown_graph(&self, cx: &App) -> Option<&Entity<BrowseGraph>> {
        self.graph.as_ref().filter(|_| current_graph_view(cx) && !self.navigator.read(cx).is_remote() && !self.navigator.read(cx).options.by_author)
    }

    fn is_graph_view(&self, cx: &App) -> bool {
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        {
            self.shown_graph(cx).is_some()
        }
        #[cfg(not(all(feature = "graph", not(feature = "kobo"))))]
        {
            let _ = cx;
            false
        }
    }

    fn view(&self, cx: &App) -> BrowseView {
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        if self.is_graph_view(cx) {
            return BrowseView::Graph;
        }
        if matches!(self.navigator.read(cx).kind, BrowseKind::Author | BrowseKind::Catalog) {
            return BrowseView::Cards;
        }
        current_book_list_view(cx).into()
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.navigator.update(cx, |navigator, cx| navigator.reload(cx));
    }

    fn handle_browse_event(&mut self, event: BrowseEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            BrowseEvent::OpenBook(book, position) => {
                if let Some(id) = book.library_file() {
                    self.ui.open_book_at(id, book.title, None, cx);
                } else {
                    self.open_items_menu(vec![BrowseItem::Book(book)], position, window, cx);
                }
            }
            BrowseEvent::ItemMenu(item, position) => self.open_item_menu(item, position, window, cx),
            BrowseEvent::OpenChild(location) => self.open_child(location, window, cx),
            BrowseEvent::SplitChild(location, side) => self.request_split_child(location, side, cx),
            BrowseEvent::ItemsMenu(items, position) => {
                self.open_items_menu(items, position, window, cx);
            }
            BrowseEvent::SpaceMenu(position) => {
                self.open_folder_menu(position, window, cx);
            }
            BrowseEvent::FolderContentsMenu(parent, position) => {
                self.open_folder_contents_menu(parent, position, window, cx);
            }
            BrowseEvent::Download(location) => self.ui.set_browse_downloaded(self.navigator.read(cx).child_query(location), true, cx),
            BrowseEvent::DropOnto(destination, name, contents) => self.drop_onto_folder(destination, name, contents, window, cx),
        }
    }

    fn handle_book_event(&mut self, event: BookCardEvent, window: &mut Window, cx: &mut Context<Self>) {
        match (event, self.folder_actions.clone()) {
            (BookCardEvent::Place(books, source, placement), Some(actions)) => actions.update(cx, |actions, cx| actions.open_placement_picker(placement, FolderTargets { books, source, ..FolderTargets::default() }, window, cx)),
            (BookCardEvent::Remove(book, source), Some(actions)) => actions.update(cx, |actions, cx| actions.remove_books_from_folder(FolderTargets { books: vec![book], source: Some(source), ..FolderTargets::default() }, cx)),
            // Cards offer the folder commands only on a page that has them.
            (_, None) => {}
        }
    }

    /// Imports paths dropped from the desktop into the resolved destination.
    fn import_dropped_paths(&mut self, destination: DirId, paths: Vec<std::path::PathBuf>, placement: FolderPlacement, cx: &mut Context<Self>) {
        let ui = self.ui.clone();
        #[cfg(not(target_arch = "wasm32"))]
        ui.import_dropped_paths(destination, paths, placement == FolderPlacement::Move, cx);
        // The desktop hands over paths this build has no filesystem for.
        #[cfg(target_arch = "wasm32")]
        let _ = (ui, destination, paths, placement, cx);
    }

    /// Catalog books import immediately; existing items and files offer placement.
    fn drop_onto_folder(&mut self, destination: DirId, name: SharedString, contents: FolderDrop, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui.files_busy() {
            return;
        }
        let contents = match contents {
            #[cfg(target_arch = "wasm32")]
            FolderDrop::BrowserFiles(files) => {
                self.dismiss_menu(cx);
                self.ui.import_browser_files(destination, files.take(), cx);
                return;
            }
            FolderDrop::Catalog(books) => {
                self.dismiss_menu(cx);
                let library = self.ui.backend().clone();
                window.spawn(cx, async move |cx| add_catalog_books(&library, books, destination, None, cx).await).detach();
                self.clear_selection(cx);
                return;
            }
            contents => contents,
        };
        if let FolderDrop::Items(targets) = &contents
            && (!targets.accepts(*self.ui.backend().id(), destination) || self.folder_actions.is_none())
        {
            return;
        }
        let actions = self.folder_actions.clone();
        let page = cx.entity();
        self.show_menu(window.mouse_position(), window, cx, move |menu| {
            let destination_name = name.clone();
            FolderActions::drop_menu_items(&name, menu, move |placement, cx| match &contents {
                FolderDrop::Files(paths) => page.update(cx, |page, cx| page.import_dropped_paths(destination, paths.clone(), placement, cx)),
                FolderDrop::Items(targets) => {
                    if let Some(actions) = &actions {
                        actions.update(cx, |actions, cx| {
                            if targets.library_id == *actions.library_id() {
                                actions.place_targets(placement, targets.targets.clone(), destination, Some(destination_name.clone()), cx);
                            } else {
                                #[cfg(not(target_arch = "wasm32"))]
                                actions.transfer_targets(targets.library_id, placement, targets.targets.clone(), destination, Some(destination_name.clone()), cx);
                            }
                        });
                    }
                }
                FolderDrop::Catalog(_) => unreachable!("catalog drops import before opening a placement menu"),
                #[cfg(target_arch = "wasm32")]
                FolderDrop::BrowserFiles(_) => unreachable!("browser drops import before opening a placement menu"),
            })
        });
        self.clear_selection(cx);
    }

    /// Hides the search box and hands the keyboard back to the listing.
    fn close_search(&mut self, cx: &mut Context<Self>) {
        self.search.open = false;
        self.restore_focus = true;
        cx.notify();
    }

    fn toggle_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.open {
            self.close_search(cx);
        } else {
            let placeholder = self.search_placeholder(cx);
            let input = self.search.input(placeholder, window, cx, |page, query, _, cx| page.navigator.update(cx, |navigator, cx| navigator.search(query, cx)));
            input.read(cx).focus_handle(cx).focus(window, cx);
            if cfg!(target_os = "android") {
                window.show_soft_keyboard();
            }
            self.search.open = true;
            cx.notify();
        }
    }

    fn search_placeholder(&self, cx: &App) -> &'static str {
        if self.navigator.read(cx).kind == BrowseKind::Collection {
            text!(browse::search_series)
        } else if self.is_graph_view(cx) {
            text!(browse::filter_graph)
        } else {
            text!(common::search)
        }
    }

    /// Leaves the current location for the one above it. Already at the root
    /// is not a failure, but it is unhandled, so the key falls through.
    pub(crate) fn open_parent(&mut self, cx: &mut Context<Self>) -> bool {
        let mut path = self.navigator.read(cx).destination.path.clone();
        if path.pop().is_none() {
            return false;
        }
        self.open_path(path, cx);
        true
    }

    /// Escape unwinds one local context before leaving the current folder.
    pub(crate) fn navigate_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.selection.read(cx).is_empty() {
            self.clear_selection(cx);
            return true;
        }
        if self.search.clear(window, cx) {
            return true;
        }
        if !self.navigator.read(cx).options.search.is_empty() {
            self.navigator.update(cx, |navigator, cx| navigator.search(String::new(), cx));
            return true;
        }
        if self.search.open {
            self.close_search(cx);
            return true;
        }
        self.open_parent(cx)
    }

    /// Off while a menu or folder dialog has the keyboard.
    fn listing_actions_enabled(&self, cx: &App) -> bool {
        !self.ui.context_menu().read_with(cx, |menu, _| menu.is_open()).unwrap_or(false) && !self.folder_actions.as_ref().is_some_and(|actions| actions.read(cx).has_modal())
    }

    /// Opens the menu over the keyboard cursor, for readers who are not holding
    /// a pointer. The menu takes the keyboard from here and walks with the
    /// arrows on its own.
    fn on_open_context_menu(&mut self, _: &OpenContextMenu, window: &mut Window, cx: &mut Context<Self>) {
        if !self.listing_actions_enabled(cx) || self.search.focused(window, cx) || !self.open_folder_menu(window.mouse_position(), window, cx) {
            cx.propagate();
        }
    }

    /// Takes back the last library action — the menu command, drop, or rename
    /// that this library performed, whichever page performed it.
    fn on_undo(&mut self, _: &UndoLibraryAction, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.ui.undo(cx) {
            cx.propagate();
        }
    }

    fn open_child(&mut self, child_id: BrowseLocation, window: &mut Window, cx: &mut Context<Self>) {
        let navigator = self.navigator.read(cx);
        let Some(path) = navigator.child_path(child_id) else { return };
        // Opening a match leaves the search: what it found is now the page.
        if !navigator.options.search.is_empty() {
            self.navigator.update(cx, |navigator, _| navigator.options.search.clear());
            if let Some(input) = self.search.cached() {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
        self.open_path(path, cx);
    }

    pub(crate) fn open_path(&mut self, path: Vec<BrowsePathSegment>, cx: &mut Context<Self>) {
        self.dismiss_menu(cx);
        let navigator = self.navigator.read(cx);
        if path.last().map_or(navigator.root(), |crumb| crumb.id) != navigator.destination.location
            && let Some(actions) = &self.folder_actions
        {
            actions.update(cx, |actions, cx| actions.cancel_move_selection(cx));
        }
        self.navigator.update(cx, |navigator, cx| {
            if path.is_empty() && navigator.is_remote() {
                navigator.open_catalog(path, cx);
            } else {
                navigator.open_path(path, cx);
            }
        });
    }

    fn set_view(&mut self, view: BrowseView, cx: &mut Context<Self>) {
        let kind = self.navigator.read(cx).kind;
        if kind == BrowseKind::Author {
            return;
        }
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        if view == BrowseView::Graph && (self.graph.is_none() || self.navigator.read(cx).is_remote() || self.navigator.read(cx).options.by_author) {
            return;
        }
        let previous = (current_book_list_view(cx), current_graph_view(cx));
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        save_graph_view(view == BrowseView::Graph, cx);
        if kind != BrowseKind::Catalog {
            match view {
                BrowseView::Cards => save_book_list_view(BookListView::Cards, cx),
                BrowseView::Table => save_book_list_view(BookListView::Table, cx),
                #[cfg(all(feature = "graph", not(feature = "kobo")))]
                BrowseView::Graph => {}
            }
        }
        // A changed preference invokes the observer; choosing the current view
        // still dismisses its menu and restores focus.
        if previous == (current_book_list_view(cx), current_graph_view(cx)) {
            self.view_changed(cx);
        }
    }

    fn view_changed(&mut self, cx: &mut Context<Self>) {
        if self.navigator.read(cx).kind == BrowseKind::Author {
            return;
        }
        self.dismiss_menu(cx);
        self.clear_selection(cx);
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        {
            let graph_search = self.is_graph_view(cx);
            self.navigator.update(cx, |navigator, cx| navigator.set_graph_search(graph_search, cx));
        }
        self.restore_focus = true;
        cx.notify();
    }

    /// The root, then the path; the trail folds itself to the topbar's width.
    fn breadcrumb(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = components::browser_theme(cx);
        let navigator = self.navigator.read(cx);
        let (root_label, path) = (navigator.kind.root_label(), navigator.destination.path.clone());
        let mut root = components::folder_breadcrumb_root_item(root_label.clone(), path.is_empty(), theme);
        if !path.is_empty() {
            root = root.on_click(cx.listener(|page, _, _, cx| page.open_path(Vec::new(), cx)));
        }
        let mut crumbs = vec![self.breadcrumb_drop_target(root, ROOT_DIR_ID, root_label.clone(), theme, cx)];
        for (index, crumb) in path.iter().enumerate() {
            let current = index + 1 == path.len();
            let label = components::browse_location_label(crumb.id, &crumb.name).to_owned();
            let mut item = components::folder_breadcrumb_item(("folder-breadcrumb-crumb", index + 1), label.clone(), current, theme);
            if !current {
                let trail = path[..=index].to_vec();
                item = item.on_click(cx.listener(move |page, _, _, cx| page.open_path(trail.clone(), cx)));
            }
            if let BrowseLocation::Folder(destination) = crumb.id {
                item = self.breadcrumb_drop_target(item, destination, label.into(), theme, cx);
            }
            crumbs.push(item);
        }
        let labels = std::iter::once(root_label).chain(path.iter().map(|crumb| SharedString::from(components::browse_location_label(crumb.id, &crumb.name).to_owned()))).collect();
        components::folder_breadcrumb(crumbs, labels, theme).into_any_element()
    }

    /// An ancestor folder is exactly as valid a destination for a drag as one
    /// shown in the grid below it, so each breadcrumb segment takes drops, and
    /// shows it will, the way a folder chip does.
    fn breadcrumb_drop_target(&self, item: Stateful<Div>, destination: DirId, name: SharedString, theme: components::BrowserTheme, cx: &App) -> Stateful<Div> {
        let events = self.browse_events.clone();
        let library_id = *self.ui.backend().id();
        if self.navigator.read(cx).kind == BrowseKind::Books {
            import_drop_target(item, library_id, destination, text!(browse::library_root).into(), events)
        } else {
            folder_drop_target(item, library_id, destination, name, true, events, theme)
        }
    }

    fn navigation_heading(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        if components::uses_mobile_navigation(window) {
            let navigator = self.navigator.read(cx);
            let theme = components::browser_theme(cx);
            let route = navigator.kind.route();
            // At a page's root the heading names the page; anywhere deeper, the
            // title is the place itself.
            let Some(crumb) = navigator.destination.path.last() else {
                return crate::navigation::library_root_heading(route, theme);
            };
            crate::navigation::library_heading(route, components::browse_location_label(crumb.id, &crumb.name).to_owned(), theme)
        } else {
            components::browser_topbar_left().child(self.breadcrumb(cx))
        }
    }

    fn catalog_root(&self, cx: &App) -> bool {
        let navigator = self.navigator.read(cx);
        navigator.kind == BrowseKind::Catalog && navigator.destination.path.is_empty()
    }

    fn trash_button(&self, cx: &App) -> Option<AnyElement> {
        (self.navigator.read(cx).kind == BrowseKind::Folder).then(|| {
            components::icon_button("open-browse-trash", text!(browse::trash), components::navigation_icon(components::NavigationIcon::Trash2))
                .debug_selector(|| "open-browse-trash".into())
                .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::OpenTrash), cx))
                .into_any_element()
        })
    }

    fn render_view_switch(&self, collapsed: bool, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let current = self.view(cx);
        let mut choices = vec![(BrowseView::Cards, "browse-view-cards", text!(browse::cards_view), "icons/layout-dashboard.svg")];
        if self.navigator.read(cx).kind != BrowseKind::Catalog {
            choices.push((BrowseView::Table, "browse-view-table", text!(browse::table_view), "icons/table.svg"));
        }
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        let choices = {
            let mut choices = choices;
            if self.graph.is_some() && !self.navigator.read(cx).is_remote() && !self.navigator.read(cx).options.by_author {
                choices.push((BrowseView::Graph, "browse-view-graph", text!(browse::graph_view), "icons/network.svg"));
            }
            choices
        };
        if choices.len() == 1 {
            return None;
        }
        let switch = if collapsed {
            let (_, _, label, icon) = choices.iter().find(|(view, ..)| *view == current).unwrap_or(&choices[0]);
            let page = cx.entity();
            components::icon_button("browse-view-menu", *label, Icon::empty().path(*icon))
                .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, window, _| {
                    let mut menu = menu.touch_friendly(components::touch_ui() || cfg!(feature = "kobo"));
                    for &(view, _, label, _) in &choices {
                        menu = menu.item(components::menu_item(label, window.listener_for(&page, move |page, _, _, cx| page.set_view(view, cx))).checked(current == view));
                    }
                    menu
                })
                .into_any_element()
        } else {
            components::browser_topbar_right(window)
                .children(
                    choices
                        .into_iter()
                        .map(|(view, id, label, icon)| components::icon_button(id, label, Icon::empty().path(icon)).selected(current == view).aria_label(label).on_click(cx.listener(move |page, _, _, cx| page.set_view(view, cx)))),
                )
                .into_any_element()
        };
        Some(switch)
    }

    fn open_item_menu(&mut self, item: BrowseItem, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let (_, mut items) = self.selected_items(cx);
        if !items.iter().any(|selected| selected.key() == item.key()) {
            items = vec![item];
        }
        self.open_items_menu(items, position, window, cx);
    }

    fn render_topbar(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = components::browser_theme(cx);
        let graph_shown = self.is_graph_view(cx);
        let compact = components::WindowWidthClass::for_window(window).is_compact();
        let compact_graph = graph_shown && compact;
        let search_field = self.search.cached().filter(|_| self.search.open && !self.navigator.read(cx).is_remote()).map(components::browser_search_control);
        let search_open = search_field.is_some();
        let search_button_label = if search_open {
            text!(browse::hide_search)
        } else if self.navigator.read(cx).kind == BrowseKind::Collection {
            text!(browse::search_series)
        } else if graph_shown {
            text!(common::search)
        } else {
            text!(browse::search_books_or_authors)
        };
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        let graph_expansion_controls = self.shown_graph(cx).cloned().map(|graph| graph.update(cx, |graph, cx| graph.expansion_controls(window, cx)));
        let navigator = self.navigator.read(cx);
        let (browse_controls, options, folder, all_books) = (&navigator.listing.controls, &navigator.options, navigator.destination.location.folder(), navigator.kind == BrowseKind::Books);
        let collapsed_views = compact || components::touch_ui() || cfg!(feature = "kobo");
        let menu_anchor = gpui::Anchor::TopRight;
        let controls = components::browser_topbar_right(window).when(navigator.kind != BrowseKind::Author, |controls| controls.children(self.render_view_switch(collapsed_views, window, cx))).when(!navigator.is_remote(), |controls| {
            controls
                .child(components::icon_button("toggle-browse-search", search_button_label, IconName::Search).selected(search_open || !options.search.is_empty()).on_click(cx.listener(|page, _, window, cx| page.toggle_search(window, cx))))
        });
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        let controls = controls.children(graph_expansion_controls);
        let controls = controls
            .when(self.catalog_root(cx), |controls| controls.children(self.catalog_sources.as_ref().map(|sources| CatalogSources::add_button(sources, window))))
            .when(!compact_graph, |controls| controls.children(self.folder_actions.as_ref().zip(folder).map(|(actions, parent)| FolderActions::render_trigger(actions.clone(), parent, true, menu_anchor, self.ui.files_busy()))))
            .when(all_books, |controls| controls.children(self.folder_actions.clone().map(|actions| FolderActions::render_trigger(actions, ROOT_DIR_ID, false, menu_anchor, self.ui.files_busy()))))
            .children(self.browser_actions.as_ref().and_then(|actions| BrowserActions::render_browser_trigger(actions, window, cx)))
            .children(self.trash_button(cx))
            .children(browse_language_control(self.navigator.clone(), browse_controls, options, compact, menu_anchor))
            .when(!navigator.is_remote(), |controls| controls.child(browse_options_control(self.navigator.clone(), options, self.listing_is_table(cx), compact, menu_anchor)));
        let heading = (!graph_shown).then(|| self.navigation_heading(window, cx));
        components::browser_header(heading, controls, search_field, theme).into_any_element()
    }

    pub(crate) fn request_split_child(&mut self, child_id: BrowseLocation, side: BrowseSplitSide, cx: &mut Context<Self>) {
        if let Some(path) = self.navigator.read(cx).child_path(child_id) {
            let session = NavigationSession {
                library_id: Some(*self.ui.backend().id()),
                route: self.navigator.read(cx).kind.route().into(),
                page: Some(BrowsePageSession { path: path.into_iter().map(|crumb| (crumb.id, crumb.name)).collect() }),
                ..Default::default()
            };
            cx.emit(PaneRequest::Open { session, side });
        }
    }

    pub(crate) fn saved_session(&self, cx: &App) -> BrowsePageSession {
        let path = self.navigator.read(cx).destination.path.iter().map(|crumb| (crumb.id, crumb.name.clone())).collect();
        BrowsePageSession { path }
    }

    pub(crate) fn restore_session(&mut self, saved: BrowsePageSession, cx: &mut Context<Self>) {
        self.open_path(saved.path.into_iter().map(|(location, label)| BrowsePathSegment { id: location, name: label }).collect(), cx);
    }

    /// The graph's book panel always shows covers.
    pub(super) fn listing_is_table(&self, cx: &App) -> bool {
        !matches!(self.navigator.read(cx).kind, BrowseKind::Author | BrowseKind::Catalog) && current_book_list_view(cx) == BookListView::Table && !self.is_graph_view(cx)
    }

    fn render_listing(&mut self, books_only: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if !self.listing_is_table(cx) {
            self.cards.update(cx, |cards, cx| cards.configure(books_only, cx));
            return self.render_listing_view(self.cards.clone(), cx);
        }
        let table = self.table.get_or_insert_with(|| cx.new(|cx| BookTableView::new(self.navigator.clone(), self.selection.clone(), self.browse_events.clone(), self.ui.clone(), self.focus.clone(), window, cx)));
        table.update(cx, |table, cx| table.configure(books_only, cx));
        let table = table.clone();
        self.render_listing_view(table, cx)
    }

    fn render_listing_view<V: BrowseInput>(&self, view: Entity<V>, cx: &mut Context<Self>) -> AnyElement {
        let keyboard = view.clone();
        let menu = view.clone();
        gpui::div()
            .size_full()
            .key_context("NavigationKeys")
            // The table already registers this handle on its own root.
            .when(!self.listing_is_table(cx), |listing| listing.track_focus(&self.focus))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|page, _, window, cx| {
                    if !page.focus.contains_focused(window, cx) {
                        page.focus.focus(window, cx);
                    }
                }),
            )
            .when(self.listing_actions_enabled(cx), |listing| {
                listing
                    .on_action(move |key: &NavigationKey, window, cx| {
                        if !keyboard.update(cx, |view, cx| view.handle_key(*key, window, cx)) {
                            cx.propagate();
                        }
                    })
                    .on_action(cx.listener(move |page, _: &OpenContextMenu, window, cx| {
                        if let Some(event) = menu.read(cx).cursor_menu(window, cx) {
                            page.handle_browse_event(event, window, cx);
                        } else {
                            cx.propagate();
                        }
                    }))
            })
            .child(view)
            .into_any_element()
    }

    fn cursor_item(&self, cx: &App) -> Option<BrowseItem> {
        if self.listing_is_table(cx) { self.table.as_ref()?.read(cx).cursor_item(cx) } else { self.cards.read(cx).cursor_item(cx) }
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = components::browser_theme(cx);
        let books_only = self.is_graph_view(cx);
        let view = self.render_listing(books_only, window, cx);
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        let view = if let Some(graph) = self.shown_graph(cx).cloned() {
            let controls = self.render_topbar(window, cx);
            let graph = graph.update(cx, |graph, cx| graph.render_navigation(controls, window, cx));
            self.books_panel.update(cx, |panel, cx| panel.render_panel(&self.navigator, graph, view, &self.focus, window, cx))
        } else {
            view
        };
        let navigator = self.navigator.read(cx);
        let empty = navigator.listing.book_count() == 0 && (books_only || navigator.listing.child_count() == 0);
        let updates = self.ui.updates().read(cx);
        let scanning_empty_library = empty && updates.scanning();
        let waiting_for_library = empty && updates.loading();
        // Keep loaded catalog cards visible while another batch arrives.
        let show_loading = (scanning_empty_library || waiting_for_library || (navigator.is_remote() && navigator.is_loading() && (empty || !navigator.loading_more_catalog()))) && navigator.error().is_none();
        let loading_label = if scanning_empty_library { text!(browse::scanning_library) } else { text!(common::loading) };
        let error = navigator.error().cloned();
        let mut body = components::full_size_column().relative();
        // Folder space imports into that folder; library query pages use root.
        if let BrowseLocation::Folder(destination) = navigator.destination.location {
            // Not outlined: it holds every other target, and the one under
            // the pointer is the one to show.
            let name = navigator.destination.path.last().map_or_else(|| navigator.kind.root_label(), |crumb| crumb.name.clone().into());
            body = folder_drop_target(body, *self.ui.backend().id(), destination, name, false, self.browse_events.clone(), theme);
        } else if matches!(navigator.kind, BrowseKind::Books | BrowseKind::Subject | BrowseKind::Author) {
            body = import_drop_target(body, *self.ui.backend().id(), ROOT_DIR_ID, text!(browse::library_root).into(), self.browse_events.clone());
        }
        let body = body
            .child(view)
            .when(show_loading || (empty && !books_only && !navigator.is_loading() && error.is_none()), |body| {
                let message = if navigator.options.search.is_empty() { text!(browse::no_items_here) } else { text!(browse::no_matches) };
                let note = if show_loading { components::browser_loading_message(loading_label, theme) } else { components::supporting_text(message, theme) };
                let overlay = components::browser_state_overlay(note, show_loading, theme).when(show_loading, |overlay| overlay.debug_selector(|| "browse-loading-overlay".into()));
                body.child(overlay)
            })
            .into_any_element();
        let body = with_retry_banner(body, error, "retry-section", cx.listener(|page, _, _, cx| page.reload(cx)));
        body
    }

    fn render_shell(&self, topbar: Option<AnyElement>, body: AnyElement, cx: &mut Context<Self>) -> gpui::Div {
        let selection_footer = self.render_selection_footer(cx);
        let mut key_context = gpui::KeyContext::default();
        if self.is_graph_view(cx) {
            key_context.add("BrowseGraph");
        }
        if self.listing_actions_enabled(cx) {
            key_context.add("BrowseNavigation");
        }
        if self.clipboard_keys_enabled(cx) {
            key_context.add("BrowseClipboard");
        }
        components::full_size_column()
            .key_context(key_context)
            .on_action(cx.listener(Self::on_open_context_menu))
            .on_action(cx.listener(|page, _: &CopyBooks, window, cx| page.clipboard_books(false, None, window, cx)))
            .on_action(cx.listener(|page, _: &CutBooks, window, cx| page.clipboard_books(true, None, window, cx)))
            .on_action(cx.listener(|page, action: &FocusedBookClipboard, window, cx| page.clipboard_books(action.cut, Some((action.book, action.source)), window, cx)))
            .on_action(cx.listener(Self::on_paste_books))
            .on_action(cx.listener(Self::on_undo))
            .children(topbar)
            .child(components::remaining_space_column().child(body))
            .children(selection_footer)
    }

    fn clipboard_keys_enabled(&self, cx: &App) -> bool {
        self.navigator.read(cx).kind != BrowseKind::Catalog && self.listing_actions_enabled(cx)
    }

    fn clipboard_books(&mut self, cut: bool, focused: Option<(BookId, Option<DirId>)>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.clipboard_keys_enabled(cx) || self.search.focused(window, cx) {
            cx.propagate();
            return;
        }
        let (mut source, items) = self.selected_items(cx);
        let mut books = items.iter().filter_map(|item| item.book()?.library_file()).collect::<Vec<_>>();
        let focused = focused.or_else(|| {
            if !self.selection.read(cx).is_empty() || !self.focus.contains_focused(window, cx) {
                return None;
            }
            Some((self.cursor_item(cx)?.book()?.library_file()?, source))
        });
        if let Some((book, directory)) = focused
            && (!books.contains(&book) || directory != source)
        {
            books = vec![book];
            source = directory;
        }
        if cut && self.ui.files_busy() {
            return;
        }
        if books.is_empty() {
            cx.propagate();
            return;
        }
        let clipboard = BookClipboard { library_id: *self.ui.backend().id(), books, source, cut };
        if let Some(item) = clipboard.to_item() {
            cx.write_to_clipboard(item);
        }
    }

    fn on_paste_books(&mut self, _: &PasteBooks, window: &mut Window, cx: &mut Context<Self>) {
        if !self.clipboard_keys_enabled(cx) || self.search.focused(window, cx) {
            cx.propagate();
            return;
        }
        let Some(actions) = self.folder_actions.clone() else {
            cx.propagate();
            return;
        };
        let navigator = self.navigator.read(cx);
        let destination = navigator.destination.location.folder().unwrap_or(ROOT_DIR_ID);
        let clipboard = cx.read_from_clipboard_async();
        cx.spawn(async move |page, cx| {
            let clipboard = match clipboard.await {
                Ok(Some(item)) => BookClipboard::from_item(&item),
                Ok(None) => None,
                Err(error) => {
                    log::warn!("Could not read the clipboard: {error}");
                    let _ = page.update_in(cx, |_, window, cx| notify_error("book-paste-error", text!(browse::could_not_read_the_clipboard), window, cx));
                    None
                }
            };
            let Some(clipboard) = clipboard else { return };
            let _ = page.update_in(cx, |_, window, cx| actions.update(cx, |actions, cx| actions.paste_books(clipboard, destination, window, cx)));
        })
        .detach();
    }

    /// Every entry point uses the same resolved rows, placements and availability.
    fn open_items_menu(&mut self, items: Vec<BrowseItem>, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        // One book opens its overlay, in a folder too: its own commands
        // include the folder's.
        if !items.is_empty() && items.iter().all(|item| matches!(item, BrowseItem::Book(_))) && (items.len() == 1 || self.navigator.read(cx).destination.location.folder().is_none()) {
            let books = items.into_iter().filter_map(|item| if let BrowseItem::Book(book) = item { Some(book) } else { None }).collect();
            self.open_book_menu(books, position, window, cx);
            return;
        }
        let single_chip = match items.as_slice() {
            [item] => item.child(),
            _ => None,
        };
        let remove_catalog = self.catalog_sources.as_ref().and_then(|sources| {
            let feed = sources.read(cx).feeds.iter().find(|feed| single_chip.is_some_and(|row| row.id == BrowseLocation::RemoteCatalog(feed.key)))?.clone();
            Some(components::menu_item("Remove catalog", window.listener_for(sources, move |sources, _, window, cx| sources.remove(feed.clone(), window, cx))))
        });
        let split_target = single_chip.filter(|_| crate::split_panes_available(window)).map(|chip| chip.id);
        let source = self.navigator.read(cx).destination.location.folder();
        let actions = selection_actions(self.navigator.read(cx), self.folder_actions.clone(), source, &items, cx).into_iter().filter(|action| !action.is_disabled()).collect::<Vec<_>>();
        if actions.is_empty() && split_target.is_none() && remove_catalog.is_none() {
            self.dismiss_menu(cx);
            return;
        }
        let page = cx.weak_entity();
        self.show_menu(position, window, cx, move |mut menu| {
            if let Some(remove) = remove_catalog {
                menu = menu.item(remove);
            }
            for action in actions.iter().filter(|action| action.kind == SelectionActionKind::OpenWindow) {
                menu = action.menu_item(menu);
            }
            if let Some(child_id) = split_target {
                menu = menu.item(components::menu_item_with_split_actions(text!(browse::open_left), text!(browse::open_right), move |side, _, cx| {
                    let _ = page.update(cx, |page, cx| {
                        page.request_split_child(child_id, side, cx);
                        page.dismiss_menu(cx);
                    });
                }));
            }
            for action in actions.iter().filter(|action| action.kind == SelectionActionKind::Download) {
                menu = action.menu_item(menu);
            }
            if actions.iter().any(|action| action.kind == SelectionActionKind::Other) && (split_target.is_some() || actions.iter().any(|action| action.kind != SelectionActionKind::Other)) {
                menu = menu.separator();
            }
            actions.iter().filter(|action| action.kind == SelectionActionKind::Other).fold(menu, |menu, action| action.menu_item(menu))
        });
    }

    fn open_book_menu(&mut self, books: Vec<library_model::BookCardRow>, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.navigator.read(cx).listing.commands().show_menu(books, position, window, cx);
        self.restore_focus = false;
    }

    fn dismiss_menu(&mut self, cx: &mut Context<Self>) {
        self.ui.cancel_menu_request(cx);
        let _ = self.ui.context_menu().update(cx, |menu, cx| menu.dismiss(cx));
    }

    /// Opens the library pane's context menu at `position`, built by `items`.
    fn show_menu(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>, items: impl FnOnce(PopupMenu) -> PopupMenu + 'static) {
        self.restore_focus = false;
        let menu = self.ui.context_menu();
        self.ui.cancel_menu_request(cx);
        window.defer(cx, move |window, cx| {
            let _ = menu.update(cx, |menu, cx| menu.show(position, window, cx, items));
        });
    }

    /// Opens the folder's own commands where the listing has no item — the
    /// same menu the toolbar's Add button drops down, at the pointer.
    fn open_folder_menu(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let BrowseLocation::Folder(parent_id) = self.navigator.read(cx).destination.location else { return false };
        self.open_folder_contents_menu(parent_id, position, window, cx)
    }

    fn open_folder_contents_menu(&mut self, parent_id: DirId, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(actions) = self.folder_actions.clone() else { return false };
        let busy = self.ui.files_busy();
        self.show_menu(position, window, cx, move |menu| FolderActions::add_menu_items(actions.clone(), parent_id, menu, busy));
        true
    }

    fn selected_items(&self, cx: &App) -> (Option<DirId>, Vec<BrowseItem>) {
        let navigator = self.navigator.read(cx);
        let selection = self.selection.read(cx);
        (selection.source().or(navigator.destination.location.folder()), selection.items(&navigator.listing))
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selection.update(cx, |selection, cx| selection.clear(cx))
    }

    fn render_selection_footer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (source, items) = self.selected_items(cx);
        if items.is_empty() {
            return None;
        }
        let theme = components::browser_theme(cx);
        let actions = selection_actions(self.navigator.read(cx), self.folder_actions.clone(), source, &items, cx);
        Some(
            components::selection_bar(
                format!(text!(browse::selected), items.len()),
                actions.iter().map(|action| {
                    let id = action.id;
                    action.button(theme).debug_selector(move || format!("selection-action-{id}"))
                }),
                components::icon_button("clear-selection", text!(browse::clear_selection), IconName::Close).debug_selector(|| "clear-browse-selection".into()).on_click(cx.listener(|page, _, _, cx| {
                    page.clear_selection(cx);
                })),
                theme,
            )
            .debug_selector(|| "browse-selection-footer".into())
            .into_any_element(),
        )
    }
}

impl Render for BrowsePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.navigator.update(cx, |navigator, cx| navigator.refresh_if_needed(cx));
        #[cfg(target_os = "android")]
        if self.navigator.read(cx).listing.installed_query.is_some() || self.navigator.read(cx).error().is_some() {
            crate::android_startup::initial_content_ready(window, cx);
        }
        if let Some(stage) = self.profile_render_pending.take() {
            window.on_next_frame(move |_, _| {
                stage.finish("rendered");
            });
        }
        if std::mem::take(&mut self.restore_focus) {
            self.focus.focus(window, cx);
            if self.search.open
                && let Some(input) = self.search.cached()
            {
                let placeholder = self.search_placeholder(cx);
                input.update(cx, |input, cx| input.set_placeholder(placeholder, window, cx));
            }
        }
        let topbar = (!self.is_graph_view(cx)).then(|| self.render_topbar(window, cx));
        let body = self.render_body(window, cx);
        self.render_shell(topbar, body, cx)
    }
}

impl gpui::Focusable for BrowsePage {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

#[cfg(all(test, not(target_arch = "wasm32"), not(feature = "kobo")))]
mod tests {
    use super::*;
    use crate::library::LibrarySession;
    use gpui::{TestAppContext, VisualTestContext};
    use gpui_component::Root;
    use library_model::BrowseEntry;
    use std::fs;

    async fn import_clipboard_books(library: &LibraryContext) -> tempfile::TempDir {
        let external = tempfile::tempdir().unwrap();
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../client/library-backend/crates/book-inspection/tests/fixtures");
        let paths = ["back-matter-evidence.epub", "ocr-image-priority.epub"].map(|name| {
            let path = external.path().join(name);
            fs::copy(fixtures.join(name), &path).unwrap();
            path
        });
        assert!(library.backend().import_paths(ROOT_DIR_ID, paths.into(), false).await.unwrap().is_empty());
        external
    }

    #[gpui::test]
    async fn book_clipboard_keeps_only_unfinished_moves_for_retry(cx: &mut TestAppContext) {
        let _backend = crate::test_support::BACKEND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_directory, _session, library, _app_client) = LibrarySession::test_context(cx).await;
        let _external = import_clipboard_books(&library).await;
        library.backend().create_directory(ROOT_DIR_ID, "Retry destination".into()).await.unwrap();
        let destination = library.backend().folder_destinations().await.unwrap().into_iter().find(|folder| folder.label == "Retry destination").unwrap().id;
        cx.update(crate::bind_keys);
        let page = cx.new(|cx| BrowsePage::new(BrowseKind::Books, library.clone(), cx));
        let navigator = page.read_with(cx, |page, _| page.navigator.clone());
        let window = cx.add_window(|window, cx| Root::new(page.clone(), window, cx));
        cx.condition(&navigator, |navigator, _| navigator.listing.book_count() == 2).await;
        let books = navigator.read_with(cx, |navigator, cx| navigator.listing.items.entries.iter().filter_map(BrowseEntry::book).map(|book| book.book_id().unwrap()).collect::<Vec<_>>());
        // Make the second source unavailable until after the first paste.
        library.backend().remove_book_from_directory(books[1], ROOT_DIR_ID).await.unwrap();
        let clipboard = BookClipboard { library_id: *library.backend().id(), books: books.clone(), source: Some(ROOT_DIR_ID), cut: true };
        cx.write_to_clipboard(clipboard.to_item().unwrap());
        let actions = page.read_with(cx, |page, _| page.folder_actions.clone().unwrap());
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, cx| actions.update(cx, |actions, cx| actions.paste_books(clipboard, destination, window, cx)));
        visual.condition(&actions, |_, cx| cx.read_from_clipboard().as_ref().and_then(BookClipboard::from_item).is_some_and(|clipboard| clipboard.books == [books[1]])).await;
        let remaining = BookClipboard::from_item(&visual.read_from_clipboard().unwrap()).unwrap();
        assert_eq!(remaining.books, [books[1]]);
        assert_eq!(remaining.source, Some(ROOT_DIR_ID));
        assert!(remaining.cut);

        library.backend().restore_book_placement(books[1], ROOT_DIR_ID).await.unwrap();
        visual.update(|window, cx| actions.update(cx, |actions, cx| actions.paste_books(remaining, destination, window, cx)));
        visual.condition(&actions, |_, cx| cx.read_from_clipboard().and_then(|item| item.text()).is_none()).await;
        assert!(visual.read_from_clipboard().and_then(|item| item.text()).is_none());
        let query = visual.read_entity(&navigator, |navigator, _| navigator.options.backend_query(BrowseLocation::Folder(ROOT_DIR_ID), false));
        let root = library.backend().browse(query).await.unwrap();
        assert!(root.entries.iter().filter_map(BrowseEntry::book).cloned().collect::<Vec<_>>().is_empty(), "both books should have moved out of the source");
    }
}
