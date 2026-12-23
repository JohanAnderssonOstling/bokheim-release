//! Browser shell and route coordinator.
//!
//! The pane shares one destination across its library sessions. Sessions own
//! library lifecycle and per-library page state. Settings belongs to this shell.
//! The sidebar draws whichever route it is handed.

use library_management::account::Client as AccountClient;
use operation_failure::Classified;
use std::rc::Rc;
use ui_text::text;

use ui_components::user_facing_error;

use crate::ui::notify_error;
use crate::{BrowsePageSession, NavigationSession, OpenBookRequested, PaneRequest};
use gpui::prelude::*;
use gpui::{App, AppContext, Context, Entity, EntityId, IntoElement, Render, Subscription, Window};
use gpui_component::IconName;
use library_model::{BrowseLocation, DirId, LibraryId, ROOT_DIR_ID};
use ui_components as components;

use super::sidebar::{Sidebar, SplitPane};
use super::{GlobalRoute, Libraries, LibraryRoute, Navigate, PageNavigation, Route};
use crate::library::LibrarySession;
use crate::preferences::Preferences;
use crate::services::AppServices;
use crate::universal::settings::SettingsPage;

/// Only the latest destination waits for library discovery or selection.
enum PendingNavigation {
    Restore(NavigationSession),
    Location { library_id: LibraryId, location: BrowseLocation, label: String },
}

impl PendingNavigation {
    fn library_id(&self) -> Option<LibraryId> {
        match self {
            Self::Restore(saved) => saved.library_id,
            Self::Location { library_id, .. } => Some(*library_id),
        }
    }
}

pub struct BrowserShell {
    services: AppServices,
    page_navigation: Rc<PageNavigation>,
    content_footer: Option<gpui::AnyView>,
    reader_surface: Option<gpui::AnyView>,
    split_close_enabled: bool,
    pending_navigation: Option<PendingNavigation>,
    libraries: Entity<Libraries>,
    settings: Entity<SettingsPage>,
    navigation: Entity<Sidebar>,
    observed_session: Option<(EntityId, [Subscription; 3])>,
    _library_subscription: Subscription,
    _navigation_subscription: Subscription,
}

impl gpui::EventEmitter<PaneRequest> for BrowserShell {}
impl gpui::EventEmitter<OpenBookRequested> for BrowserShell {}

impl BrowserShell {
    fn route(&self) -> Route {
        self.page_navigation.route()
    }

    pub(crate) fn set_reader_surface(&mut self, surface: Option<gpui::AnyView>, cx: &mut Context<Self>) {
        if self.reader_surface.as_ref().map(|view| view.entity_id()) != surface.as_ref().map(|view| view.entity_id()) {
            if surface.is_some()
                && let Some(session) = self.libraries.read(cx).selected_session()
            {
                session.update(cx, |session, cx| session.dismiss_context_menu(cx));
            }
            self.reader_surface = surface;
            cx.notify();
        }
    }

    pub(crate) fn set_split_close_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.split_close_enabled != enabled {
            self.split_close_enabled = enabled;
            cx.notify();
        }
    }

    fn close_reader_surface(&mut self, cx: &mut Context<Self>) {
        if self.reader_surface.take().is_some() {
            cx.emit(PaneRequest::Browse);
            cx.notify();
        }
    }

    pub(crate) fn set_content_footer(&mut self, footer: Option<gpui::AnyView>, cx: &mut Context<Self>) {
        if self.content_footer.as_ref().map(|view| view.entity_id()) == footer.as_ref().map(|view| view.entity_id()) {
            return;
        }
        self.content_footer = footer;
        cx.notify();
    }

    /// Builds the browser around the restored session and starts background subscriptions.
    pub fn new(services: AppServices, mut saved: NavigationSession, account_client: Entity<AccountClient>, preferences: Entity<Preferences>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let libraries = services.startup.libraries.clone();
        saved.reconcile(&libraries.iter().map(|entry| *entry.library_id()).collect::<Vec<_>>());
        let active_library_id = saved.library_id;
        let shell = cx.entity().downgrade();
        let navigate_callback: Navigate = Rc::new(move |route, window, cx| {
            let _ = shell.update(cx, |shell, cx| shell.select_destination(route, window, cx));
        });
        let libraries = cx.new(|cx| Libraries::new(services.backend.clone(), libraries, active_library_id, cx));
        cx.subscribe(&libraries, |_, _, request: &OpenBookRequested, cx| cx.emit(request.clone())).detach();
        let page_navigation = libraries.read(cx).page_navigation.clone();
        let session = libraries.read(cx).selected_session();
        let observed_session = session.as_ref().map(|session| Self::observe_session(session, window, cx));
        let navigation = cx.new(|cx| Sidebar::new(libraries.clone(), account_client.clone(), navigate_callback, cx));
        // Sidebar elements are rendered by this shell rather than as an entity
        // child. Forward its state changes so menus and dialogs are repainted.
        let navigation_subscription = cx.observe(&navigation, |_, _, cx| cx.notify());
        cx.subscribe(&navigation, |_, _, request: &PaneRequest, cx| cx.emit(request.clone())).detach();
        cx.subscribe(&navigation, |shell, _, _: &SplitPane, cx| {
            let session = shell.navigation_session(cx);
            cx.emit(PaneRequest::Open { session, side: components::SplitSide::Right });
        })
        .detach();
        let library_subscription = cx.observe_in(&libraries, window, |shell, libraries, window, cx| {
            shell.open_pending_navigation(window, cx);
            let session = libraries.read(cx).selected_session();
            let session_id = session.as_ref().map(Entity::entity_id);
            let selection_changed = shell.observed_session.as_ref().map(|(id, _)| *id) != session_id;
            if selection_changed {
                shell.close_reader_surface(cx);
                shell.observed_session = session.as_ref().map(|session| Self::observe_session(session, window, cx));
            }
            // Library selection changes the contents, never the pane's destination.
            // Background list refreshes must not take focus from an open control.
            if selection_changed && matches!(shell.route(), Route::Library(_)) && session.is_some() {
                shell.show_destination(shell.route(), None, window, cx);
            }
            cx.notify();
        });
        let settings = cx.new(|cx| SettingsPage::new(services.clone(), account_client, libraries.clone(), preferences, window, cx));
        let mut shell = Self {
            services,
            page_navigation,
            content_footer: None,
            reader_surface: None,
            split_close_enabled: false,
            pending_navigation: None,
            libraries,
            settings,
            navigation,
            observed_session,
            _library_subscription: library_subscription,
            _navigation_subscription: navigation_subscription,
        };
        shell.show_destination(saved.route, saved.page, window, cx);
        shell
    }

    /// Identity and subscriptions change together, so a cached session stops
    /// driving this shell as soon as another library is selected.
    fn observe_session(session: &Entity<LibrarySession>, window: &mut Window, cx: &mut Context<Self>) -> (EntityId, [Subscription; 3]) {
        let subscriptions = [
            cx.observe(session, |_, _, cx| cx.notify()),
            cx.subscribe(session, |_, _, request: &PaneRequest, cx| cx.emit(request.clone())),
            cx.subscribe_in(session, window, |shell, source, route: &LibraryRoute, window, cx| {
                if matches!(shell.route(), Route::Library(_)) && shell.libraries.read(cx).selected_session().is_some_and(|selected| selected.entity_id() == source.entity_id()) {
                    shell.navigate((*route).into(), window, cx);
                }
            }),
        ];
        (session.entity_id(), subscriptions)
    }

    /// A value snapshot assembled from the components that own navigation.
    pub(crate) fn navigation_session(&self, cx: &App) -> NavigationSession {
        let library_id = self.libraries.read(cx).selected_id();
        let page = if matches!(self.route(), Route::Library(_)) { self.libraries.read(cx).selected_session().and_then(|session| session.read(cx).saved_page(cx)) } else { None };
        NavigationSession { library_id, route: self.route(), page, ..Default::default() }
    }

    fn empty_libraries(&self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = components::browser_theme(cx);
        if self.libraries.read(cx).selected_is_opening() {
            return components::library_section_content().child(components::browser_loading_message(text!(common::loading), theme)).into_any_element();
        }
        if let Some(error) = &self.libraries.read(cx).selected_error {
            let message = user_facing_error(error, text!(browse::couldn_t_prepare_this_library_s_local_data_restart_the_app_if));
            return components::library_section_content().child(components::error_text(theme).child(message)).into_any_element();
        }
        if self.libraries.read(cx).creating_libraries() {
            return components::library_section_content().child(components::browser_loading_message(text!(browse::adding_library), theme)).into_any_element();
        }
        let actions = components::browser_empty_actions(window)
            .child(
                components::primary_button("create-first-library")
                    .label(text!(browse::create_new_library))
                    .icon(IconName::Plus)
                    .on_click(window.listener_for(&self.navigation, |navigation, _, window, cx| navigation.open_create_library_dialog(window, cx))),
            )
            .when(cfg!(not(target_arch = "arm")), |actions| {
                actions.child(
                    components::action_button("open-first-library-folder", text!(browse::open_library_from_folder))
                        .icon(IconName::FolderOpen)
                        .on_click(window.listener_for(&self.navigation, |navigation, _, _, cx| navigation.choose_library_folders(cx))),
                )
            });
        components::library_section_content().child(components::browser_actionable_empty(text!(browse::no_libraries_yet), actions, theme).size_full()).into_any_element()
    }

    pub(crate) fn restore_navigation(&mut self, saved: NavigationSession, window: &mut Window, cx: &mut Context<Self>) {
        self.close_reader_surface(cx);
        self.request_navigation(PendingNavigation::Restore(saved), window, cx);
    }

    fn request_navigation(&mut self, request: PendingNavigation, window: &mut Window, cx: &mut Context<Self>) {
        let library_id = request.library_id();
        if library_id == self.libraries.read(cx).selected_id() && self.libraries.read(cx).selected_library_blocks_navigation(cx) {
            return;
        }
        self.pending_navigation = Some(request);
        if let Some(id) = library_id {
            self.libraries.update(cx, |libraries, cx| libraries.select_library(id, cx));
        }
        self.open_pending_navigation(window, cx);
    }

    fn open_pending_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let libraries = self.libraries.read(cx);
        let session = libraries.selected_session();
        let Some(request) = self.pending_navigation.take_if(|request| request.library_id() == libraries.selected_id() && (session.is_some() || matches!(request, PendingNavigation::Restore(_)) && !libraries.selected_is_opening())) else {
            return;
        };
        if session.as_ref().is_some_and(|session| session.read(cx).blocks_navigation()) {
            return;
        }
        match request {
            PendingNavigation::Restore(saved) => self.show_destination(saved.route, saved.page, window, cx),
            PendingNavigation::Location { location, label, .. } => {
                let route = match location {
                    BrowseLocation::Folder(_) => LibraryRoute::Folders,
                    BrowseLocation::Collection(_) => LibraryRoute::Collections,
                    _ => LibraryRoute::Subjects,
                };
                let path = if location == BrowseLocation::Folder(ROOT_DIR_ID) { Vec::new() } else { vec![(location, label)] };
                self.show_destination(route.into(), Some(BrowsePageSession { path }), window, cx);
            }
        }
    }

    pub(crate) fn open_folder(&mut self, library_id: LibraryId, directory_id: DirId, title: String, window: &mut Window, cx: &mut Context<Self>) {
        self.request_navigation(PendingNavigation::Location { library_id, location: BrowseLocation::Folder(directory_id), label: title }, window, cx);
    }

    pub(crate) fn open_subject(&mut self, library_id: LibraryId, location: BrowseLocation, label: String, window: &mut Window, cx: &mut Context<Self>) {
        self.request_navigation(PendingNavigation::Location { library_id, location, label }, window, cx);
    }

    /// Imports a staged native file into the active library and opens it for reading.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn import_and_open_path(&mut self, name: String, path: std::path::PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        let library_id = self.libraries.read(cx).selected_id();
        let title = name.rsplit_once('.').map(|(title, _)| title).filter(|title| !title.is_empty()).unwrap_or(&name).to_owned();
        let import = self.services.backend.management.import_staged_book(library_id, name, path);
        cx.spawn(async move |root, cx| {
            let result = import.await;
            let _ = root.update_in(cx, |_, window, cx| match result {
                Ok(locator) => cx.emit(OpenBookRequested { locator, title, destination: None }),
                Err(error) => {
                    log::warn!("Could not import downloaded book: {error}");
                    notify_error("incoming-book-import-error", crate::ui::book_transfer_error_message(error.failure()), window, cx);
                }
            });
        })
        .detach();
    }

    /// Reports a failure that occurred before an incoming file reached the library.
    pub fn incoming_import_failed(&mut self, error: std::io::Error, window: &mut Window, cx: &mut Context<Self>) {
        notify_error("incoming-book-stage-error", format!(text!(browse::could_not_prepare_this_book_for_import), user_facing_error(&error, "")), window, cx);
    }

    /// Moves to the neighbouring rail destination. Clamped rather than
    /// wrapping: the rail is a visible list, and jumping from its end back to
    /// its start reads as a mis-press rather than navigation.
    pub(crate) fn step_destination(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let routes = super::sidebar::RAIL_ROUTES;
        let Some(current) = routes.iter().position(|route| *route == self.route()) else {
            return;
        };
        let Some(target) = current.checked_add_signed(delta).and_then(|index| routes.get(index)) else {
            return;
        };
        self.navigate(*target, window, cx);
    }

    /// Focuses whichever page is on screen.
    ///
    /// Page keys — including the `pageup`/`pagedown` that Android volume buttons
    /// dispatch — are handled by a listener on the *page's* focus handle, so
    /// focusing the shell or the root leaves the grid unreachable from the
    /// keyboard even though the browser is visible.
    pub(crate) fn focus_active_page(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = self.libraries.read(cx).selected_session()
            && matches!(self.route(), Route::Library(_))
        {
            session.update(cx, |session, cx| session.focus_page(window, cx));
        }
    }

    fn navigation_blocked(&self, route: Route, cx: &App) -> bool {
        matches!(route, Route::Library(_)) && self.libraries.read(cx).selected_session().is_some_and(|session| session.read(cx).blocks_navigation())
    }

    /// Selecting the active destination returns it to its root. Switching
    /// destinations keeps the cached page, as ordinary navigation does.
    fn select_destination(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        if self.navigation_blocked(route, cx) {
            return;
        }
        if self.route() != route {
            self.navigate(route, window, cx);
            return;
        }
        self.close_reader_surface(cx);
        match route {
            Route::Library(_) => {
                if let Some(session) = self.libraries.read(cx).selected_session() {
                    session.update(cx, |session, cx| session.open_root(window, cx));
                }
            }
            Route::Global(GlobalRoute::Settings) => {
                self.settings.update(cx, |page, cx| page.open_root(cx));
            }
        }
        cx.notify();
    }

    /// Replaces the current page with the view represented by `route`.
    pub(crate) fn navigate(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        if self.navigation_blocked(route, cx) {
            return;
        }
        if self.route() == route {
            self.close_reader_surface(cx);
            if matches!(route, Route::Library(LibraryRoute::Notebook | LibraryRoute::Search)) {
                self.focus_active_page(window, cx);
            }
            return;
        }
        self.show_destination(route, None, window, cx);
    }

    fn show_destination(&mut self, route: Route, page: Option<BrowsePageSession>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = self.libraries.read(cx).selected_session() {
            session.update(cx, |session, cx| session.dismiss_context_menu(cx));
        }
        self.close_reader_surface(cx);
        self.pending_navigation = None;
        self.page_navigation.navigate(route);
        self.settings.update(cx, |page, cx| page.set_open(route == Route::Global(GlobalRoute::Settings), cx));
        if matches!(route, Route::Library(_))
            && let Some(session) = self.libraries.read(cx).selected_session()
        {
            session.update(cx, |session, cx| {
                if let Some(page) = page {
                    session.restore_page(page, cx);
                }
                session.activate_page(window, cx);
            });
        } else if matches!(route, Route::Library(_)) && self.libraries.read(cx).selected_is_opening() {
            self.pending_navigation = Some(PendingNavigation::Restore(NavigationSession { library_id: self.libraries.read(cx).selected_id(), route, page, ..Default::default() }));
        }
        cx.notify();
    }

    /// Reveals the library switcher, for the pages that can be navigated out of
    /// at their top edge.
    pub(crate) fn open_library_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation.update(cx, |navigation, cx| navigation.open_library_switcher(window, cx));
    }

    pub(crate) fn contains_library(&self, library_id: &LibraryId, cx: &App) -> bool {
        self.libraries.read(cx).contains(library_id)
    }

    /// Closes shell overlays without changing the selected page.
    pub(crate) fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.navigation.read(cx).is_library_switcher_open(cx) {
            self.navigation.update(cx, |navigation, cx| navigation.close_library_switcher(window, cx));
            return true;
        }
        if self.navigation_blocked(self.route(), cx) {
            return true;
        }
        false
    }

    /// Unwind the active page; only native Back leaves a top-level library view.
    pub(crate) fn back(&mut self, origin: components::BackOrigin, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.dismiss(window, cx) {
            return true;
        }
        if matches!(self.route(), Route::Library(_))
            && let Some(session) = self.libraries.read(cx).selected_session()
            && session.update(cx, |session, cx| session.navigate_back(window, cx))
        {
            return true;
        }
        if matches!(self.route(), Route::Global(_)) || origin == components::BackOrigin::Native && self.route() != Route::Library(LibraryRoute::Home) {
            self.show_destination(LibraryRoute::Home.into(), None, window, cx);
            return true;
        }
        false
    }

    /// Native Back also returns top-level destinations to Home before exiting.
    pub(crate) fn navigate_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.back(components::BackOrigin::Native, window, cx)
    }
}

impl Render for BrowserShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let route = self.route();
        #[cfg(target_os = "android")]
        {
            let libraries = self.libraries.read(cx);
            let browse_route = matches!(route, Route::Library(route) if route.browse_kind().is_some());
            if !browse_route || self.reader_surface.is_some() || (!libraries.selected_is_opening() && libraries.selected_session().is_none()) {
                crate::android_startup::initial_content_ready(window, cx);
            }
        }
        let blocked_session = self.libraries.read(cx).selected_session().filter(|_| matches!(route, Route::Library(_)) && self.navigation_blocked(route, cx));
        let content = if let Some(session) = blocked_session {
            session.into_any_element()
        } else if let Some(reader) = &self.reader_surface {
            reader.clone().into_any_element()
        } else {
            match route {
                Route::Library(_) => match self.libraries.read(cx).selected_session() {
                    Some(session) => session.into_any_element(),
                    None => self.empty_libraries(window, cx),
                },
                Route::Global(GlobalRoute::Settings) => components::library_section_content().relative().child(self.settings.clone()).into_any_element(),
            }
        };
        let compact_navigation = components::uses_mobile_navigation(window);
        let mobile_heading = components::uses_mobile_navigation(window).then(|| route).and_then(|route| match route {
            Route::Global(super::GlobalRoute::Settings) => {
                let theme = components::browser_theme(cx);
                Some(components::mobile_navigation_bar(
                    text!(common::settings),
                    (!components::has_native_back_button())
                        .then(|| components::back_button("mobile-navigation-back").debug_selector(|| "mobile-navigation-back".into()).on_click(|_, window, cx| window.dispatch_action(Box::new(crate::DismissSettings), cx))),
                    theme,
                ))
            }
            // Browse pages, Home among them, own their current title.
            _ => None,
        });
        let sidebar = self.navigation.clone();
        let navigation = sidebar.read(cx).render_navigation(sidebar.clone(), route, self.page_navigation.library_view(), compact_navigation, self.split_close_enabled, window, cx);
        components::browser_shell(content, mobile_heading, navigation, self.content_footer.clone(), self.split_close_enabled, window).into_any_element()
    }
}

#[cfg(all(test, not(target_arch = "wasm32"), not(feature = "kobo")))]
mod tests {
    use super::*;
    use crate::LibraryRoute;
    use gpui::TestAppContext;
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    async fn only_the_selected_session_drives_routes_and_pane_requests(cx: &mut TestAppContext) {
        let _backend = crate::test_support::BACKEND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let launch = app::host::BackendLaunch::initialize(app::AppDataLocation::native_path(directory.path())).unwrap();
        let (backend, startup) = app::AppClient::start_native(launch).unwrap();
        let first = *backend.management.create_library_with_asset_storage("First".into(), true).await.unwrap().library_id();
        let second = *backend.management.create_library_with_asset_storage("Second".into(), true).await.unwrap().library_id();
        let startup = app::AppStartupState { libraries: backend.management.libraries().await.unwrap(), ..startup };
        let services = AppServices::new(backend, startup);
        cx.update(|cx| {
            gpui_component::init(cx);
        });
        let sync = cx.new(|_| services.backend.account.clone());
        let window = cx.add_window(|window, cx| {
            let content = cx.new(|_| gpui::Empty);
            gpui_component::Root::new(content, window, cx)
        });
        let shell = window
            .update(cx, |_, window, cx| {
                let preferences = Preferences::shared(&services, cx);
                let saved = NavigationSession { library_id: Some(first), ..Default::default() };
                cx.new(|cx| BrowserShell::new(services, saved, sync, preferences, window, cx))
            })
            .unwrap();
        let libraries = shell.read_with(cx, |shell, _| shell.libraries.clone());
        let original = libraries.read_with(cx, |libraries, _| libraries.selected_session().unwrap());
        let requests = Rc::new(Cell::new(0));
        let received = requests.clone();
        let _subscription = cx.update(|cx| cx.subscribe(&shell, move |_, _: &PaneRequest, _| received.set(received.get() + 1)));
        original.update(cx, |_, cx| cx.emit(PaneRequest::Close));
        assert_eq!(requests.get(), 1, "startup observes the restored session");

        libraries.update(cx, |libraries, cx| libraries.select_library(second, cx));
        cx.run_until_parked();
        let selected = libraries.read_with(cx, |libraries, _| libraries.selected_session().unwrap());
        original.update(cx, |_, cx| cx.emit(PaneRequest::Close));
        selected.update(cx, |_, cx| cx.emit(PaneRequest::Close));
        assert_eq!(requests.get(), 2, "a cached session must stop forwarding pane requests");
        window
            .update(cx, |_, _, cx| {
                selected.update(cx, |_, cx| cx.emit(LibraryRoute::Authors));
                original.update(cx, |_, cx| cx.emit(LibraryRoute::Catalog));
            })
            .unwrap();
        assert_eq!(shell.read_with(cx, |shell, _| shell.route()), Route::Library(LibraryRoute::Authors));
        window
            .update(cx, |_, window, cx| {
                shell.update(cx, |shell, cx| shell.navigate(GlobalRoute::Settings.into(), window, cx));
                selected.update(cx, |_, cx| cx.emit(LibraryRoute::Folders));
            })
            .unwrap();
        assert_eq!(shell.read_with(cx, |shell, _| shell.route()), GlobalRoute::Settings.into());

        libraries.update(cx, |libraries, cx| libraries.select_library(first, cx));
        cx.run_until_parked();
        window.update(cx, |_, window, cx| shell.update(cx, |shell, cx| shell.navigate_back(window, cx))).unwrap();
        assert_eq!(shell.read_with(cx, |shell, _| shell.route()), Route::Library(LibraryRoute::Home));
        original.update(cx, |_, cx| cx.emit(PaneRequest::Close));
        selected.update(cx, |_, cx| cx.emit(PaneRequest::Close));
        assert_eq!(requests.get(), 3, "returning to a cached session reconnects it exactly once");

        window.update(cx, |_, window, cx| shell.update(cx, |shell, cx| shell.navigate(Route::Library(LibraryRoute::Notebook), window, cx))).unwrap();
        let notebook_focus = window.update(cx, |_, window, cx| window.focused(cx)).unwrap();
        assert!(notebook_focus.is_some());
        for use_sidebar in [false, true] {
            window
                .update(cx, |_, window, cx| {
                    shell.update(cx, |shell, cx| {
                        if use_sidebar {
                            shell.select_destination(Route::Library(LibraryRoute::Notebook), window, cx);
                        } else {
                            shell.navigate(Route::Library(LibraryRoute::Notebook), window, cx);
                        }
                    })
                })
                .unwrap();
            assert_eq!(window.update(cx, |_, window, cx| window.focused(cx)).unwrap(), notebook_focus, "pressing Notebook again refreshes the existing page");
        }

        for id in [first, second] {
            libraries.update(cx, |libraries, cx| libraries.delete_library(id, cx));
            cx.condition(&libraries, |libraries, _| !libraries.contains(&id)).await;
        }
        cx.run_until_parked();
        original.update(cx, |_, cx| cx.emit(PaneRequest::Close));
        selected.update(cx, |_, cx| cx.emit(PaneRequest::Close));
        assert_eq!(requests.get(), 3, "removing every library disconnects retained sessions");
        assert!(shell.read_with(cx, |shell, _| shell.observed_session.is_none()));
    }
}
