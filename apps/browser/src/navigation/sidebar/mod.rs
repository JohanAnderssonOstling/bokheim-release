//! Responsive navigation sidebar and compact navigation bar.
//!
//! Renders whichever route the shell says is current; it owns no route of its
//! own, only the open/closed state of its own overlays.

use library_management::account::Client as AccountClient;
use ui_text::text;

mod add_library;
mod switcher_overlay;

use gpui::prelude::*;
use gpui::{Context, Entity, FocusHandle, SharedString, Window};
use gpui_component::IconName;
use ui_components as components;

use super::{GlobalRoute, Libraries, LibraryRoute, Navigate, Route};

/// The rail's destinations, in the order it draws them. The keyboard walks this
/// same list, so a shortcut can never land somewhere other than the neighbour
/// the reader can see.
pub(crate) const RAIL_ROUTES: [Route; 10] = [
    Route::Library(LibraryRoute::Home),
    Route::Library(LibraryRoute::Books),
    Route::Library(LibraryRoute::Folders),
    Route::Library(LibraryRoute::Subjects),
    Route::Library(LibraryRoute::Authors),
    Route::Library(LibraryRoute::Collections),
    Route::Library(LibraryRoute::Search),
    Route::Library(LibraryRoute::Notebook),
    Route::Library(LibraryRoute::Catalog),
    Route::Global(GlobalRoute::Settings),
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SwitcherMenu {
    Add,
    #[cfg(all(not(feature = "kobo"), any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    Import,
    Library,
}

pub(crate) struct Sidebar {
    libraries: Entity<Libraries>,
    account_client: Entity<AccountClient>,
    switcher_open: bool,
    library_setup_dialog: Option<switcher_overlay::LibrarySetupDialog>,
    navigate: Navigate,
    pub(super) switcher_focus: FocusHandle,
}

impl gpui::EventEmitter<crate::PaneRequest> for Sidebar {}

pub(super) struct SplitPane;

impl gpui::EventEmitter<SplitPane> for Sidebar {}

impl Sidebar {
    pub(crate) fn new(libraries: Entity<Libraries>, account_client: Entity<AccountClient>, navigate: Navigate, cx: &mut Context<Self>) -> Self {
        Self { libraries, account_client, library_setup_dialog: None, switcher_open: false, navigate, switcher_focus: cx.focus_handle() }
    }

    /// Draws the rail or the bottom bar, whichever the window width calls for.
    /// `library_view` is the Library tab's view: the one last shown, which the
    /// tab returns to.
    pub(super) fn render_navigation(&self, emitter: Entity<Self>, route: Route, library_view: LibraryRoute, compact: bool, close_pane: bool, window: &Window, cx: &gpui::App) -> gpui::AnyElement {
        if compact { self.render_bottom_navigation(emitter, route, library_view, window, cx) } else { self.render_sidebar(emitter, route, close_pane, window, cx) }
    }

    /// Compact windows share one Library tab for the browse views, switched
    /// from the menu in their heading (`library_view_heading`). Pointer type
    /// controls target sizing, while available width controls destinations.
    fn render_bottom_navigation(&self, emitter: Entity<Self>, route: Route, library_view: LibraryRoute, window: &Window, cx: &gpui::App) -> gpui::AnyElement {
        let theme = components::browser_theme(cx);
        let in_library_view = matches!(route, Route::Library(view) if super::LIBRARY_VIEWS.contains(&view));
        let tabs = vec![Route::Library(LibraryRoute::Home), Route::Library(library_view), Route::Library(LibraryRoute::Catalog), Route::Global(GlobalRoute::Settings)];
        let mut navigation = components::bottom_navigation(theme);
        for target in tabs {
            let (id, icon) = target.presentation();
            let library_tab = target == Route::Library(library_view);
            let (id, label, selected) = if library_tab { ("library", text!(common::library), in_library_view) } else { (id, id, route == target) };
            navigation = navigation.child(
                components::bottom_navigation_item(format!("bottom-{id}"), components::navigation_icon(icon), label, selected)
                    .on_click(window.listener_for(&emitter, move |navigation, _, window, cx| (navigation.navigate)(target, window, cx))),
            );
        }
        let library_name = self.active_library_name(cx);
        let navigation = navigation.child(
            components::bottom_navigation_item("bottom-libraries", components::navigation_icon(components::NavigationIcon::Books), library_name, false)
                .on_click(window.listener_for(&emitter, |navigation, _, window, cx| navigation.open_library_switcher(window, cx))),
        );
        navigation.bg(theme.page_bg).into_any_element()
    }

    fn render_sidebar(&self, emitter: Entity<Self>, route: Route, close_pane: bool, window: &Window, cx: &gpui::App) -> gpui::AnyElement {
        let theme = components::browser_theme(cx);
        // The switcher and destinations share the same square tile geometry.
        let destination = |target: Route| {
            let (id, icon) = target.presentation();
            let label = SharedString::from(id);
            components::nav_rail_item(id, components::navigation_icon(icon), label, route == target).on_click(window.listener_for(&emitter, move |navigation, _, window, cx| (navigation.navigate)(target, window, cx)))
        };
        let mut destinations = components::nav_rail_destinations();
        for target in RAIL_ROUTES.into_iter().filter(|route| !matches!(route, Route::Global(GlobalRoute::Settings))) {
            destinations = destinations.child(destination(target));
        }
        let split_available = crate::split_panes_available(window);
        if split_available {
            destinations =
                destinations.child(components::nav_rail_item("split-pane", IconName::PanelLeft, text!(browse::split), false).tooltip(text!(browse::open_split_pane)).on_click(window.listener_for(&emitter, |_, _, _, cx| cx.emit(SplitPane))));
        }
        if close_pane {
            destinations = destinations.child(components::nav_rail_item("close-pane", IconName::Close, text!(common::close), false).on_click(window.listener_for(&emitter, |_, _, _, cx| cx.emit(crate::PaneRequest::Close))));
        }
        let width = window.rem_size() * components::NAV_RAIL_SIZE_REM;
        let sidebar = components::sidebar(theme).flex_1().min_h_0().child(self.render_library_switcher_trigger(&emitter, window, cx)).child(destinations);
        components::browser_sidebar_column(theme, width).child(sidebar).child(destination(Route::Global(GlobalRoute::Settings))).into_any_element()
    }
}
