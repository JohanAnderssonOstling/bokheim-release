//! Cached page sessions and coarse lifecycle operations for every library.

use ui_text::text;

use crate::library::services::watch_import;
use crate::ui::notify_warning;
use library_management::management::{CreatedLibraries, LibraryCreation, ManagementClient};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
#[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
use std::path::{Path, PathBuf};
use std::rc::Rc;

use app::{AppClient, LibraryEntry};
#[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
use gpui::PathPromptOptions;
use gpui::{App, AppContext, Context, Entity, EventEmitter, Task, Window};
use gpui_component::menu::PopupMenu;
use library_model::LibraryId;
#[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
use operation_failure::OperationError;
use ui_components::user_facing_error;

use super::PageNavigation;
use super::Sidebar;
use super::library_errors::folder_add_message;
use crate::OpenBookRequested;
use crate::library::LibrarySession;

pub(crate) struct Libraries {
    backend: AppClient,
    sessions: HashMap<LibraryId, Entity<LibrarySession>>,
    opening_libraries: HashSet<LibraryId>,
    entries: Vec<LibraryEntry>,
    pub(super) page_navigation: Rc<PageNavigation>,
    pub(super) selected_error: Option<library_management::ManagementError>,
    creating_libraries: usize,
    selection_epoch: Rc<Cell<u64>>,
    _list_updates: Task<()>,
}

impl EventEmitter<OpenBookRequested> for Libraries {}

fn selected_library_id(libraries: &[LibraryEntry], current: Option<LibraryId>, preferred: Option<LibraryId>) -> Option<LibraryId> {
    preferred
        .filter(|id| libraries.iter().any(|library| library.library_id() == id))
        .or_else(|| current.filter(|id| libraries.iter().any(|library| library.library_id() == id)))
        .or_else(|| libraries.first().map(|library| *library.library_id()))
}

impl Libraries {
    pub(super) fn new(backend: AppClient, entries: Vec<LibraryEntry>, library_id: Option<LibraryId>, cx: &mut Context<Self>) -> Self {
        let selection_epoch = Rc::new(Cell::new(0));
        let list_epoch = selection_epoch.clone();
        let list_backend = backend.management.clone();
        let list_updates = cx.spawn(async move |sessions, cx| {
            let mut changes = list_backend.library_list_changes();
            // Read after subscribing so discovery between startup and this
            // subscription cannot leave the tab with an outdated initial list.
            loop {
                let epoch = list_epoch.get();
                let result = list_backend.libraries().await;
                // If selection changed while reading, obtain a fresh snapshot
                // rather than losing the notification that triggered this read.
                if epoch != list_epoch.get() {
                    continue;
                }
                if sessions.update_in(cx, |sessions, window, cx| sessions.apply_library_list_result(epoch, result, window, cx)).is_err() {
                    return;
                }
                if changes.changed().await.is_err() {
                    return;
                }
            }
        });
        // The shared backend scheduler owns startup reconciliation. Each tab
        // uses the initial local list and subscribes to discovery updates.
        let mut libraries = Self {
            backend,
            sessions: HashMap::new(),
            opening_libraries: HashSet::new(),
            entries,
            page_navigation: Rc::new(PageNavigation::new(library_id)),
            selected_error: None,
            creating_libraries: 0,
            selection_epoch,
            _list_updates: list_updates,
        };
        if let Some(id) = library_id {
            libraries.set_selected_library(id, cx);
        }
        libraries
    }

    pub(crate) fn creating_libraries(&self) -> bool {
        self.creating_libraries > 0
    }

    pub(crate) fn entries(&self) -> &[LibraryEntry] {
        &self.entries
    }

    pub(crate) fn library_actions_available(cloud_enabled: bool) -> bool {
        cloud_enabled || cfg!(not(target_arch = "wasm32"))
    }

    pub(crate) fn library_actions_menu(libraries: Entity<Self>, navigation: Option<Entity<Sidebar>>, library_id: LibraryId, cloud_enabled: bool, busy: bool, menu: PopupMenu, cx: &App) -> PopupMenu {
        let host = libraries.read(cx);
        let Some(entry) = host.entries.iter().find(|entry| *entry.library_id() == library_id) else { return menu };
        let backend = host.backend_client();
        let name = entry.library_name().to_owned();
        let menu = crate::library::operations::library_book_menu(menu, navigation.clone(), backend.clone(), library_id, name.clone(), cloud_enabled, busy);
        #[cfg(not(target_arch = "wasm32"))]
        let menu = {
            let backend = backend.clone();
            menu.item(ui_components::menu_item(text!(browse::export_annotations), move |_, window, cx| crate::library::operations::open_annotation_export(backend.clone(), navigation.clone(), library_id, name.clone(), window, cx)))
        };
        #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
        let menu = menu.item(
            ui_components::menu_item(text!(browse::move_library), move |_, _, cx| {
                libraries.update(cx, |libraries, cx| libraries.choose_move_library(library_id, cx));
            })
            .disabled(busy),
        );
        menu
    }
    pub(crate) fn backend_client(&self) -> AppClient {
        self.backend.clone()
    }
    pub(crate) fn selected_id(&self) -> Option<LibraryId> {
        self.page_navigation.library_id.get()
    }
    pub(crate) fn selection_epoch(&self) -> u64 {
        self.selection_epoch.get()
    }
    pub(crate) fn contains(&self, library_id: &LibraryId) -> bool {
        self.entries.iter().any(|entry| entry.library_id() == library_id)
    }
    pub(super) fn selected_session(&self) -> Option<Entity<LibrarySession>> {
        self.selected_id().and_then(|id| self.sessions.get(&id).cloned())
    }

    pub(super) fn selected_is_opening(&self) -> bool {
        self.selected_id().is_some_and(|id| self.opening_libraries.contains(&id))
    }

    pub(super) fn selected_library_blocks_navigation(&self, cx: &App) -> bool {
        self.selected_session().is_some_and(|session| session.read(cx).blocks_navigation())
    }

    /// Selects a library, refreshing the authoritative list first when needed.
    pub(crate) fn select_library(&mut self, library_id: LibraryId, cx: &mut Context<Self>) {
        // A list read started before this selection may not contain a newly
        // added folder. It must not switch us back to the default library.
        let epoch = self.selection_epoch.get().wrapping_add(1);
        self.selection_epoch.set(epoch);
        if self.selected_id() == Some(library_id) && self.sessions.contains_key(&library_id) {
            return;
        }
        if self.contains(&library_id) {
            self.set_selected_library(library_id, cx);
            return;
        }
        let backend = self.backend.clone();
        cx.spawn(async move |sessions, cx| {
            let result = backend.management.libraries().await;
            let _ = sessions.update_in(cx, |sessions, window, cx| {
                if sessions.selection_epoch.get() != epoch {
                    return;
                }
                match result {
                    Ok(libraries) => {
                        sessions.reconcile(libraries, Some(library_id), cx);
                    }
                    Err(error) => sessions.notify_error(error, window, cx),
                }
            });
        })
        .detach();
    }

    pub(super) fn finish_library_creation(&mut self, created: CreatedLibraries, selection_epoch: u64, window: &mut Window, cx: &mut Context<Self>) {
        let activate = self.selection_epoch.get() == selection_epoch;
        let selected = created.entries.last().map(|entry| *entry.library_id());
        // Keep list reads begun before creation from evicting its import session.
        self.selection_epoch.set(self.selection_epoch.get().wrapping_add(1));
        for entry in created.entries {
            if !self.contains(entry.library_id()) {
                self.entries.push(entry);
            }
        }
        if !created.errors.is_empty() {
            notify_warning("library-add-warning", folder_add_message(&created.errors), window, cx);
        }
        if let Some(id) = selected.filter(|_| activate) {
            self.select_library(id, cx);
        }
        for operation in created.imports {
            watch_import(operation, window, cx);
        }
        cx.notify();
    }

    #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
    fn choose_move_library(&mut self, id: LibraryId, cx: &mut Context<Self>) {
        let directory = self.entries.iter().find(|library| *library.library_id() == id).map(|library| PathBuf::from(library.storage_locator()));
        let selection = cx.prompt_for_directories(PathPromptOptions { directory, files: false, directories: true, multiple: false, prompt: Some(text!(browse::choose_library_destination).into()) });
        cx.spawn(async move |libraries, cx| {
            let result = selection.await.map_err(|error| OperationError::from_error(&error)).and_then(|result| result.map_err(|error| OperationError::from_error(error.as_ref())));
            let mut directories = match result {
                Ok(Some(directories)) => directories,
                Ok(None) => return,
                Err(error) => {
                    let _ = libraries.update_in(cx, |libraries, window, cx| libraries.notify_error(error, window, cx));
                    return;
                }
            };
            if directories.len() != 1 {
                return;
            }
            let Some(destination) = directories.remove(0).local_path else {
                let _ = libraries.update_in(cx, |libraries, window, cx| libraries.notify_error("The selected folder does not provide a writable library storage location".to_owned(), window, cx));
                return;
            };
            let destination = destination.to_string_lossy().into_owned();
            let _ = libraries.update_in(cx, |libraries, window, cx| libraries.move_library(id, destination, window, cx));
        })
        .detach();
    }

    #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
    fn move_library(&mut self, library_id: LibraryId, destination: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.entries.iter().any(|library| *library.library_id() == library_id && Path::new(library.storage_locator()) == Path::new(&destination)) {
            return;
        }
        let Some(mut removal) = crate::services::library_removal::begin_library_removal(library_id, cx) else { return };
        let backend = self.backend.clone();
        crate::ui::notify_info("library-move", text!(browse::moving_library), window, cx);
        cx.spawn(async move |sessions, cx| {
            let result = removal.run(backend.management.move_library(library_id, destination)).await;
            let _ = sessions.update_in(cx, |sessions, window, cx| match result {
                Ok(entry) => {
                    sessions.selection_epoch.set(sessions.selection_epoch.get().wrapping_add(1));
                    if let Some(old) = sessions.entries.iter_mut().find(|old| *old.library_id() == library_id) {
                        *old = entry;
                    }
                    crate::ui::notify_info("library-move", text!(browse::library_moved), window, cx);
                    sessions.reconcile(sessions.entries.clone(), None, cx);
                }
                Err(error) => sessions.notify_error(error, window, cx),
            });
        })
        .detach();
    }

    pub(crate) fn delete_library(&mut self, library_id: LibraryId, cx: &mut Context<Self>) {
        let Some(mut removal) = crate::services::library_removal::begin_library_removal(library_id, cx) else { return };
        let backend = self.backend.clone();
        cx.spawn(async move |sessions, cx| {
            let result = removal.run(backend.management.delete_library(library_id)).await;
            let _ = sessions.update_in(cx, |sessions, window, cx| match result {
                Ok(()) => {
                    // Discard list reads started before this confirmed deletion.
                    sessions.selection_epoch.set(sessions.selection_epoch.get().wrapping_add(1));
                    let entries = sessions.entries.iter().filter(|entry| *entry.library_id() != library_id).cloned().collect();
                    sessions.reconcile(entries, None, cx);
                }
                Err(error) => sessions.notify_error(error, window, cx),
            });
        })
        .detach();
    }

    pub(crate) fn management(&self) -> ManagementClient {
        self.backend.management.clone()
    }

    pub(crate) fn create_selected_libraries(&mut self, directories: Vec<gpui::SelectedDirectory>, asset_storage_enabled: bool, cx: &mut Context<Self>) {
        let paths = directories.iter().filter_map(|directory| directory.local_path.as_ref().map(|path| path.to_string_lossy().into_owned())).collect();
        let directories = directories.into_iter().filter(|directory| directory.local_path.is_none()).map(crate::directory_import).collect();
        self.creating_libraries += 1;
        let selection_epoch = self.selection_epoch.get();
        let management = self.management();
        cx.spawn(async move |sessions, cx| {
            let result = management.create_libraries(LibraryCreation::Folders { paths, directories }, asset_storage_enabled).await;
            let _ = sessions.update_in(cx, |sessions, window, cx| {
                sessions.creating_libraries -= 1;
                match result {
                    Ok(created) => sessions.finish_library_creation(created, selection_epoch, window, cx),
                    Err(error) => sessions.notify_error(error, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn apply_library_list_result(&mut self, epoch: u64, result: Result<Vec<LibraryEntry>, library_management::ManagementError>, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection_epoch.get() != epoch {
            return;
        }
        match result {
            Ok(libraries) => {
                self.reconcile(libraries, None, cx);
            }
            Err(error) => self.notify_error(error, window, cx),
        }
    }

    fn reconcile(&mut self, libraries: Vec<LibraryEntry>, preferred_library_id: Option<LibraryId>, cx: &mut Context<Self>) {
        let library_ids = libraries.iter().map(|entry| *entry.library_id()).collect::<Vec<_>>();
        self.sessions.retain(|library_id, session| library_ids.contains(library_id) && !session.read(cx).is_closed());
        let library_id = selected_library_id(&libraries, self.selected_id(), preferred_library_id);
        let changed = library_id != self.selected_id();
        self.entries = libraries;
        if changed || library_id.is_some_and(|id| !self.sessions.contains_key(&id) && library_ids.contains(&id)) {
            match library_id {
                Some(id) => self.set_selected_library(id, cx),
                None => {
                    self.page_navigation.library_id.set(None);
                    self.selected_error = None;
                }
            }
        }
        cx.notify();
    }

    fn set_selected_library(&mut self, library_id: LibraryId, cx: &mut Context<Self>) {
        if self.selected_id() != Some(library_id)
            && let Some(session) = self.selected_session()
        {
            session.update(cx, |session, cx| session.dismiss_context_menu(cx));
        }
        self.selected_error = None;
        if self.entries.iter().any(|entry| *entry.library_id() == library_id)
            && !self.sessions.contains_key(&library_id)
            && self.ensure_session(library_id, cx).is_err()
            && self.opening_libraries.insert(library_id)
        {
            let management = self.backend.management.clone();
            cx.spawn(async move |libraries, cx| {
                let result = management.open_library(library_id).await;
                let _ = libraries.update(cx, |libraries, cx| {
                    libraries.opening_libraries.remove(&library_id);
                    if libraries.selected_id() != Some(library_id) || !libraries.contains(&library_id) {
                        return;
                    }
                    libraries.selected_error = result.and_then(|_| libraries.ensure_session(library_id, cx)).err();
                    #[cfg(target_os = "android")]
                    if libraries.selected_error.is_none()
                        && let Ok(library) = libraries.backend.management.library(library_id)
                    {
                        library.request_filesystem_scan();
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        self.page_navigation.library_id.set(Some(library_id));
        #[cfg(target_os = "android")]
        if self.selected_error.is_none()
            && !self.selected_is_opening()
            && let Ok(library) = self.backend.management.library(library_id)
        {
            library.request_filesystem_scan();
        }
        cx.notify();
    }

    fn ensure_session(&mut self, library_id: LibraryId, cx: &mut Context<Self>) -> Result<Entity<LibrarySession>, library_management::ManagementError> {
        if let Some(session) = self.sessions.get(&library_id).filter(|session| !session.read(cx).is_closed()) {
            return Ok(session.clone());
        }
        let library = self.backend.management.library(library_id)?;
        let session = cx.new(|cx| LibrarySession::with_navigation(self.backend.management.clone(), library, self.page_navigation.clone(), cx));
        cx.subscribe(&session, |_, _, request: &OpenBookRequested, cx| cx.emit(request.clone())).detach();
        self.sessions.insert(library_id, session.clone());
        Ok(session)
    }

    fn notify_error(&self, error: impl operation_failure::Classified, window: &mut Window, cx: &mut App) {
        crate::ui::notify_error("library-operation-error", user_facing_error(&error, text!(browse::could_not_finish_the_library_action_please_try_again)), window, cx);
    }
}

#[cfg(all(test, not(target_arch = "wasm32"), not(feature = "kobo")))]
mod tests {
    use super::*;
    use gpui::{SelectedDirectory, TestAppContext};

    #[gpui::test]
    async fn library_records_survive_creation_rename_and_removal_without_losing_selection(cx: &mut TestAppContext) {
        let _backend = crate::test_support::BACKEND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_directory, _session, library, app_client) = LibrarySession::test_context(cx).await;
        let backend = app_client;
        let initial = backend.management.libraries().await.unwrap();
        let original = *library.backend().id();
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|_| gpui::Empty);
            gpui_component::Root::new(view, window, cx)
        });
        let libraries = window.update(cx, |_, _, cx| cx.new(|cx| Libraries::new((*backend).clone(), initial.clone(), Some(original), cx))).unwrap();
        libraries.read_with(cx, |libraries, _| {
            assert_eq!(libraries.entries()[0].storage_locator(), initial[0].storage_locator());
            assert_eq!(libraries.selected_id(), Some(original));
        });
        libraries.update(cx, |libraries, cx| {
            libraries.create_selected_libraries(vec![SelectedDirectory { local_path: None, name: "Provider library".into(), directories: Vec::new(), files: Vec::new() }], true, cx);
        });
        cx.condition(&libraries, |libraries, _| !libraries.creating_libraries() && libraries.entries().iter().any(|entry| entry.library_name() == "Provider library")).await;
        let created = backend.management.libraries().await.unwrap().into_iter().find(|entry| entry.library_name() == "Provider library").unwrap();
        let id = *created.library_id();
        libraries.read_with(cx, |libraries, _| {
            let entry = libraries.entries().iter().find(|entry| *entry.library_id() == id).unwrap();
            assert_eq!(entry.storage_locator(), created.storage_locator());
            assert_eq!(libraries.selected_id(), Some(id));
        });
        backend.management.rename_library(id, "Renamed library".into()).await.unwrap();
        cx.condition(&libraries, |libraries, _| libraries.entries().iter().any(|entry| *entry.library_id() == id && entry.library_name() == "Renamed library")).await;
        libraries.read_with(cx, |libraries, _| {
            let entry = libraries.entries().iter().find(|entry| *entry.library_id() == id).unwrap();
            assert_eq!(entry.storage_locator(), created.storage_locator());
            assert_eq!(libraries.selected_id(), Some(id));
        });
        libraries.update(cx, |libraries, cx| libraries.delete_library(id, cx));
        cx.condition(&libraries, |libraries, _| !libraries.contains(&id)).await;
        libraries.read_with(cx, |libraries, _| assert_eq!(libraries.selected_id(), Some(original)));
    }
}
