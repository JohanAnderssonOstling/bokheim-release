//! Persistent pages owned by one library session.

use ui_components as components;
use ui_components::ContentLayout as _;

use ui_text::text;

use std::collections::HashMap;
use std::rc::Rc;

#[cfg(test)]
use app::AppClient;
use gpui::prelude::*;
use gpui::{AnyView, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render, Subscription, Task, Window, div};
use gpui_component::IconName;
use library_backend::LibraryClient;
use library_management::management::ManagementClient;
#[cfg(test)]
use library_model::LibraryId;
use library_model::{BrowseLocation, BrowsePathSegment, LibraryBusyReason, ROOT_DIR_ID};

use super::widgets::mobile_context_menu::ContextMenu;
use crate::library::{BrowseKind, BrowsePage, HomePage, LibraryContext, LibraryFileActionsChanged, LibraryUpdateBridge, NotebookPage, TrashPage, UndoEntry, UndoStack};
use crate::navigation::{LibraryRoute, PageNavigation};
use crate::{BrowsePageSession, PaneRequest};

#[cfg(all(not(feature = "kobo"), any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(crate) mod reader_import;

pub(crate) struct LibrarySession {
    context_menu: Entity<ContextMenu>,
    pub(super) book_detail_request: Option<Task<()>>,
    busy_focus: FocusHandle,
    undo: UndoStack,
    library: LibraryContext,
    navigation: Rc<PageNavigation>,
    pages: HashMap<LibraryRoute, LibraryPage>,
    _library_updates_subscription: Subscription,
}

enum LibraryPage {
    Home(Entity<HomePage>),
    Browse { page: Entity<BrowsePage>, _subscriptions: [Subscription; 2] },
    Notebook(Entity<NotebookPage>),
    Trash(Entity<TrashPage>),
}

impl LibraryPage {
    fn view(&self) -> AnyView {
        match self {
            Self::Home(page) => page.clone().into(),
            Self::Browse { page, .. } => page.clone().into(),
            Self::Notebook(page) => page.clone().into(),
            Self::Trash(page) => page.clone().into(),
        }
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            Self::Home(page) => page.read(cx).focus_handle(cx),
            Self::Browse { page, .. } => page.read(cx).focus_handle(cx),
            Self::Notebook(page) => page.read(cx).focus_handle(cx),
            Self::Trash(page) => page.read(cx).focus_handle(cx),
        }
    }
}

impl EventEmitter<PaneRequest> for LibrarySession {}
impl EventEmitter<crate::OpenBookRequested> for LibrarySession {}
impl EventEmitter<LibraryRoute> for LibrarySession {}

impl LibrarySession {
    pub(crate) fn is_closed(&self) -> bool {
        self.library.backend().is_closed()
    }

    #[cfg(test)]
    pub(crate) fn new(management: ManagementClient, library_id: LibraryId, cx: &mut Context<Self>) -> Self {
        let library = management.library(library_id).unwrap();
        Self::with_navigation(management, library, Rc::new(PageNavigation::new(Some(library_id))), cx)
    }

    pub(crate) fn with_navigation(management: ManagementClient, library: LibraryClient, navigation: Rc<PageNavigation>, cx: &mut Context<Self>) -> Self {
        let updates = LibraryUpdateBridge::create(library.clone(), cx);
        let context_menu = ContextMenu::new(cx);
        let library = LibraryContext::new(management, library, updates, cx.entity().downgrade(), context_menu.downgrade());
        let library_updates = library.updates();
        let mut busy_reason = library.backend().book_file_activity().busy_reason();
        let library_updates_subscription = cx.subscribe(&library_updates, move |session, _, _: &LibraryFileActionsChanged, cx| {
            let next = session.library.backend().book_file_activity().busy_reason();
            if next != busy_reason {
                busy_reason = next;
                cx.notify();
            }
        });
        Self { context_menu, book_detail_request: None, busy_focus: cx.focus_handle(), undo: Default::default(), library, navigation, pages: HashMap::new(), _library_updates_subscription: library_updates_subscription }
    }

    /// Reservations apply only to pages in this library, never its switcher.
    pub(crate) fn blocks_navigation(&self) -> bool {
        self.library.backend().book_file_activity().busy_reason().is_some()
    }

    pub(crate) fn push_undo(&mut self, entry: UndoEntry) {
        self.undo.push(entry);
    }

    pub(crate) fn take_undo(&mut self) -> Option<UndoEntry> {
        self.undo.take()
    }

    fn page(&mut self, route: LibraryRoute, cx: &mut Context<Self>) -> &LibraryPage {
        self.pages.entry(route).or_insert_with(|| {
            let library = self.library.clone();
            match route.browse_kind() {
                Some(BrowseKind::Home) => LibraryPage::Home(cx.new(|cx| HomePage::new(library, cx))),
                Some(kind) => {
                    let page = cx.new(|cx| BrowsePage::new(kind, library, cx));
                    let mut saved = page.read(cx).saved_session(cx);
                    let subscriptions = [
                        cx.observe(&page, move |_, page, cx| {
                            let next = page.read(cx).saved_session(cx);
                            if saved != next {
                                saved = next;
                                cx.notify();
                            }
                        }),
                        cx.subscribe(&page, |_, _, request: &PaneRequest, cx| cx.emit(request.clone())),
                    ];
                    LibraryPage::Browse { page, _subscriptions: subscriptions }
                }
                None if route == LibraryRoute::Notebook => LibraryPage::Notebook(cx.new(|cx| NotebookPage::new(library, cx))),
                None if route == LibraryRoute::Search => LibraryPage::Notebook(cx.new(|cx| NotebookPage::text_search(library, cx))),
                None => LibraryPage::Trash(cx.new(|cx| TrashPage::new(library, cx))),
            }
        })
    }

    fn browse_page(&mut self, kind: BrowseKind, cx: &mut Context<Self>) -> Entity<BrowsePage> {
        let LibraryPage::Browse { page, .. } = self.page(kind.route(), cx) else { unreachable!("browse routes create browse pages") };
        page.clone()
    }

    fn current_browse_page(&self) -> Option<&Entity<BrowsePage>> {
        match self.pages.get(&self.route()?)? {
            LibraryPage::Browse { page, .. } => Some(page),
            _ => None,
        }
    }

    pub(crate) fn saved_page(&self, cx: &App) -> Option<BrowsePageSession> {
        self.current_browse_page().map(|page| page.read(cx).saved_session(cx))
    }

    pub(crate) fn restore_page(&mut self, saved: BrowsePageSession, cx: &mut Context<Self>) {
        let Some(route) = self.route() else { return };
        if let LibraryPage::Browse { page, .. } = self.page(route, cx) {
            page.clone().update(cx, |page, cx| page.restore_session(saved, cx));
        }
    }

    pub(crate) fn route(&self) -> Option<LibraryRoute> {
        self.navigation.library_route()
    }

    pub(crate) fn navigate_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.library.backend().book_file_activity().busy_reason().is_some() {
            return true;
        }
        let Some(page) = self.route().and_then(|route| self.pages.get(&route)) else { return false };
        match page {
            LibraryPage::Home(_) => false,
            LibraryPage::Browse { page, .. } => page.update(cx, |page, cx| page.navigate_back(window, cx)),
            LibraryPage::Notebook(page) => page.update(cx, |page, cx| page.navigate_back(window, cx)),
            LibraryPage::Trash(page) => page.update(cx, |page, cx| page.navigate_back(window, cx)),
        }
    }

    pub(crate) fn dismiss_context_menu(&mut self, cx: &mut App) {
        self.book_detail_request = None;
        self.context_menu.update(cx, |menu, cx| menu.dismiss(cx));
    }

    fn open_author(&mut self, author: book_model::AuthorId, name: String, cx: &mut Context<Self>) {
        cx.emit(LibraryRoute::Authors);
        self.browse_page(BrowseKind::Author, cx).update(cx, |page, cx| page.open_path(vec![BrowsePathSegment { id: BrowseLocation::Author(Some(author)), name: name }], cx));
    }

    /// A catalog subject opens on the Catalog page; every other on Subjects.
    fn open_subject_path(&mut self, path: Vec<BrowsePathSegment>, cx: &mut Context<Self>) {
        let (route, kind) = match path.first().map(|segment| segment.id) {
            Some(BrowseLocation::Catalog(_)) => (LibraryRoute::Catalog, BrowseKind::Catalog),
            Some(BrowseLocation::Collection(_)) => (LibraryRoute::Collections, BrowseKind::Collection),
            _ => (LibraryRoute::Subjects, BrowseKind::Subject),
        };
        cx.emit(route);
        self.browse_page(kind, cx).update(cx, |page, cx| page.open_path(path, cx));
    }

    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        if self.library.backend().book_file_activity().busy_reason().is_some() {
            return Some(self.busy_focus.clone());
        }
        self.pages.get(&self.route()?).map(|page| page.focus_handle(cx))
    }

    pub(crate) fn focus_page(&self, window: &mut Window, cx: &mut App) {
        if self.blocks_navigation() {
            if let Some(handle) = self.focus_handle(cx) {
                handle.focus(window, cx);
            }
            return;
        }
        if let Some(LibraryPage::Notebook(page)) = self.route().and_then(|route| self.pages.get(&route)) {
            page.update(cx, |page, cx| page.refresh(cx));
        }
        if let Some(handle) = self.focus_handle(cx) {
            handle.focus(window, cx);
        }
    }

    pub(crate) fn open_root(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Return to the root through the existing page so its installed
        // contents stay visible while the root query loads.
        if let Some(page) = self.current_browse_page().cloned()
            && !page.read(cx).saved_session(cx).path.is_empty()
        {
            page.update(cx, |page, cx| page.open_path(Vec::new(), cx));
        }
        self.activate_page(window, cx);
    }

    pub(crate) fn activate_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.navigation.library_id.get() != Some(*self.library.backend().id()) {
            return;
        }
        let Some(route) = self.route() else { return };
        self.page(route, cx);
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn refresh_notebook(&self, cx: &mut App) {
        if let Some(LibraryPage::Notebook(page)) = self.pages.get(&LibraryRoute::Notebook) {
            page.update(cx, |page, cx| page.refresh(cx));
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32"), not(feature = "kobo")))]
    pub(crate) async fn test_context(cx: &mut gpui::TestAppContext) -> (tempfile::TempDir, Entity<Self>, LibraryContext, Rc<AppClient>) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let launch = app::host::BackendLaunch::initialize(app::AppDataLocation::native_path(directory.path())).unwrap();
        let (backend, startup) = AppClient::start_native(launch).unwrap();
        let library = backend.management.create_library_with_asset_storage("UI regression fixture".into(), true).await.unwrap();
        cx.update(|cx| {
            gpui_component::init(cx);
        });
        cx.update(|cx| {
            crate::AppServices::new(backend.clone(), startup).configure(cx);
        });
        let backend = Rc::new(backend);
        let session = cx.new(|cx| Self::new(backend.management.clone(), *library.library_id(), cx));
        let context = cx.read_entity(&session, |session, _| session.library.clone());
        (directory, session, context, backend)
    }
}

impl Render for LibrarySession {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let updates = self.library.updates();
        let updates = updates.read(cx);
        let busy_label = match self.library.backend().book_file_activity().busy_reason() {
            Some(LibraryBusyReason::MovingLibrary) => Some(text!(browse::moving_library)),
            Some(LibraryBusyReason::RecoveringLibrary) => Some(text!(common::library_folder_unavailable_reconnect_its_drive_or_choose_another_library)),
            Some(LibraryBusyReason::ConnectingToComputer) => Some(text!(device::finishing_current_operations)),
            _ => None,
        };
        if let Some(label) = busy_label {
            self.dismiss_context_menu(cx);
            return components::library_section_content()
                .centered()
                .occlude()
                .debug_selector(|| "library-operation".into())
                .track_focus(&self.busy_focus)
                .child(ui_components::browser_loading_message(label, ui_components::browser_theme(cx)))
                .into_any_element();
        }
        let Some(route) = self.route() else { return div().into_any_element() };
        // Keep import destinations and the catalog mounted even when the local
        // library is empty: catalog books do not belong to it yet.
        let content = if !(matches!(route, LibraryRoute::Home | LibraryRoute::Subjects | LibraryRoute::Authors) && !updates.loading() && updates.book_count() == Some(0) && !updates.scanning()) {
            let view = self.page(route, cx).view();
            ui_components::library_section_content().debug_selector(|| "library-session-page".into()).child(view).into_any_element()
        } else {
            let theme = ui_components::browser_theme(cx);
            let actions = components::browser_empty_actions(window)
                .child(
                    ui_components::primary_button("empty-library-add-book").label(text!(browse::add_book_from_device)).icon(IconName::Plus).on_click(cx.listener(|session, _, _, cx| session.library.choose_and_import_book(ROOT_DIR_ID, cx))),
                )
                .child(ui_components::action_button("empty-library-catalog", text!(browse::go_to_catalog)).icon(IconName::BookOpen).on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(crate::OpenLibraryView(LibraryRoute::Catalog)), cx);
                }));
            // The browse page's own heading, which an empty view still needs to
            // reach the others, which may not be empty.
            let heading = ui_components::uses_mobile_navigation(window).then(|| ui_components::topbar(theme).child(crate::navigation::library_root_heading(route, theme)));
            ui_components::library_section_content()
                .debug_selector(|| "library-session-empty".into())
                .children(heading)
                .child(ui_components::remaining_space_column().child(ui_components::browser_actionable_empty(text!(browse::no_books_in_this_library), actions, theme).size_full()))
                .into_any_element()
        };
        ui_components::library_section_content()
            .on_action(cx.listener(|_, _: &crate::OpenTrash, _, cx| cx.emit(LibraryRoute::Trash)))
            .on_action(cx.listener(|session, open: &crate::OpenAuthor, _, cx| session.open_author(open.author, open.name.clone(), cx)))
            .on_action(cx.listener(|session, open: &crate::OpenSubject, _, cx| session.open_subject_path(open.path.clone(), cx)))
            .child(content)
            .child(self.context_menu.clone())
            .into_any_element()
    }
}

#[cfg(all(test, not(target_arch = "wasm32"), not(feature = "kobo")))]
mod tests {
    use super::*;
    use crate::library::{UndoEntry, UndoStep};
    use gpui::TestAppContext;

    #[gpui::test]
    async fn async_completion_records_undo_in_the_session_after_navigation(cx: &mut TestAppContext) {
        let _backend = crate::test_support::BACKEND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let launch = app::host::BackendLaunch::initialize(app::AppDataLocation::native_path(directory.path())).unwrap();
        let (backend, startup) = AppClient::start_native(launch).unwrap();
        let library = backend.management.create_library_with_asset_storage("Undo".into(), true).await.unwrap();
        cx.update(|cx| {
            gpui_component::init(cx);
        });
        cx.update(|cx| {
            crate::AppServices::new(backend.clone(), startup).configure(cx);
        });
        let window = cx.add_window(|_, cx| LibrarySession::new(backend.management.clone(), *library.library_id(), cx));
        let context = window.update(cx, |session, _, _| session.library.clone()).unwrap();
        let owner = context.session();
        let (finish, ready) = async_channel::bounded(1);
        // The operation owns its work. Its target is the session, independently
        // of the page that launched it or the currently displayed route.
        let task = cx.spawn(async move |mut cx| {
            ready.recv().await.unwrap();
            owner.update(&mut cx, |session, _| session.push_undo(UndoEntry::new("Completed move").with(UndoStep::TrashDirectory { directory: ROOT_DIR_ID }))).unwrap();
        });
        window
            .update(cx, |session, window, cx| {
                session.navigation.navigate(LibraryRoute::Authors.into());
                session.activate_page(window, cx);
            })
            .unwrap();
        finish.send(()).await.unwrap();
        task.await;
        assert_eq!(window.update(cx, |session, _, _| session.take_undo().unwrap().label).unwrap(), "Completed move");
        assert!(window.update(cx, |session, _, _| session.take_undo()).unwrap().is_none());
        let owner = context.session();
        let (finish, ready) = async_channel::bounded(1);
        let task = cx.spawn(async move |mut cx| {
            ready.recv().await.unwrap();
            owner.update(&mut cx, |session, _| session.push_undo(UndoEntry::new("Finished after close").with(UndoStep::TrashDirectory { directory: ROOT_DIR_ID })))
        });
        window.update(cx, |_, window, _| window.remove_window()).unwrap();
        cx.run_until_parked();
        finish.send(()).await.unwrap();
        assert!(task.await.is_err(), "background work must not keep a closed session alive");
        drop(context);
    }
}
