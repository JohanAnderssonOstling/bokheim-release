//! Folder commands and the shared placement picker for folder and flat browsing.
//!
//! "Folder-scoped" covers both the folders a listing holds and the books placed
//! in it: copying, moving and discarding are placement changes either way, and
//! keeping them together gives one picker, one confirmation and one error path
//! for a selection that mixes the two.

use crate::ui::{NameEntry, notify_error};
use gpui_component::WindowExt;

use ui_text::text;

use ui_components::user_facing_error;

use library_backend::DownloadState;
use library_backend::LibraryError;
pub(crate) use library_backend::client::organization::FolderTargets;
use library_backend::client::organization::TargetOperation;
use library_model::BrowseLocation;

use content_address::BookId;
use gpui::prelude::*;
use gpui::{Anchor, AnyElement, App, ClipboardItem, Context, Entity, EventEmitter, Focusable, IntoElement, SharedString, Task, Window};
use gpui_component::dialog::Dialog;
use gpui_component::input::Input;
use gpui_component::menu::{DropdownMenu as _, PopupMenu};
use gpui_component::{Disableable, IconName};
use library_model::{DirId, ROOT_DIR_ID};
use ui_components as components;

use super::clipboard::BookClipboard;
use super::folder_picker::{FolderPicker, FolderPickerEvent};
use super::listing::BrowseItem;
use crate::library::services::{FolderPlacement, LibraryContext};
use crate::library::widgets::SelectionAction;

/// Names a set of targets the way a notification would: "3 books", "1 folder
/// and 2 books".
pub(super) fn describe(targets: &FolderTargets) -> String {
    if targets.is_empty() { String::new() } else { crate::ui::selection_count(targets.folders.len(), targets.books.len()) }
}

pub(crate) struct FoldersMoved(pub Vec<DirId>);

struct FolderNameDialog {
    /// The folder being renamed, or the parent a new folder is created under.
    /// Held per dialog because a chip's
    /// context menu acts on a folder the page is not inside.
    target_id: DirId,
    /// Present when renaming: the name that undo puts back. None creates a folder.
    previous_name: Option<String>,
    name: NameEntry,
}

struct TargetOutcome {
    result: Result<(), LibraryError>,
    completed_books: Vec<BookId>,
    changed: bool,
}

/// Translate the displayed selection into library command targets.
pub(super) fn targets_from_items<'a>(items: impl IntoIterator<Item = &'a BrowseItem>, source: DirId) -> Option<FolderTargets> {
    let mut targets = FolderTargets { source: Some(source), ..FolderTargets::default() };
    for item in items {
        match item {
            BrowseItem::Child { row, parent } => {
                if let BrowseLocation::Folder(id) = row.id {
                    targets.folders.push(id);
                    if let Some(parent) = parent {
                        targets.folder_parents.insert(id, *parent);
                    }
                }
            }
            BrowseItem::Book(book) => targets.books.extend(book.book_id()),
        }
    }
    targets.normalize_source();
    (!targets.is_empty()).then_some(targets)
}

/// The one modal the folder commands can have up at a time.
enum FolderDialog {
    Name(FolderNameDialog),
    Move,
}

/// Owns folder commands and book-copy destination selection. The shared browse page
/// observes high-level outcomes instead of carrying backend handles and modal
/// implementation state for every adapter.
pub(crate) struct FolderActions {
    ui: LibraryContext,
    dialog: Option<FolderDialog>,
    /// The destinations being loaded for the move picker. Replacing or
    /// clearing it drops the load, which cancels it.
    move_request: Option<Task<()>>,
}

impl EventEmitter<FoldersMoved> for FolderActions {}

impl FolderActions {
    pub(crate) fn new(ui: LibraryContext) -> Self {
        Self { ui, dialog: None, move_request: None }
    }

    pub(crate) fn has_modal(&self) -> bool {
        self.dialog.is_some()
    }

    pub(super) fn paste_books(&mut self, clipboard: BookClipboard, destination: DirId, window: &mut Window, cx: &mut Context<Self>) {
        let placement = if clipboard.cut { FolderPlacement::Move } else { FolderPlacement::Copy };
        let clear_clipboard = clipboard.cut.then(|| clipboard.to_item().and_then(|item| item.text())).flatten();
        let targets = FolderTargets { books: clipboard.books, source: clipboard.source, ..FolderTargets::default() };
        if clipboard.library_id == *self.library_id() {
            self.place_targets_with_clipboard(placement, targets, destination, None, clear_clipboard, cx);
        } else {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let _ = window;
                self.transfer_targets_with_clipboard(clipboard.library_id, placement, targets, destination, None, clear_clipboard, cx);
            }
            #[cfg(target_arch = "wasm32")]
            notify_error("book-paste-error", text!(browse::books_can_only_be_pasted_within_the_same_library_in_the_web), window, cx);
        }
    }

    /// On failure, keep only unfinished books so a retry starts after the
    /// successful prefix instead of trying to move those books a second time.
    fn update_pasted_clipboard(expected: Option<String>, completed: Option<Vec<BookId>>, cx: &mut Context<Self>) {
        let Some(expected) = expected else { return };
        if completed.as_ref().is_some_and(Vec::is_empty) {
            return;
        }
        let clipboard = cx.read_from_clipboard_async();
        cx.spawn(async move |actions, cx| {
            if let Ok(Some(item)) = clipboard.await
                && item.text().as_ref() == Some(&expected)
            {
                let replacement = match completed {
                    Some(completed) => {
                        let Some(mut clipboard) = BookClipboard::from_item(&item) else { return };
                        clipboard.books.retain(|book| !completed.contains(book));
                        if clipboard.books.is_empty() { Some(ClipboardItem::new_string(String::new())) } else { clipboard.to_item() }
                    }
                    None => Some(ClipboardItem::new_string(String::new())),
                };
                if let Some(replacement) = replacement {
                    let _ = actions.update(cx, |_, cx| {
                        cx.write_to_clipboard(replacement);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn name_dialog(&mut self) -> Option<&mut FolderNameDialog> {
        match &mut self.dialog {
            Some(FolderDialog::Name(dialog)) => Some(dialog),
            _ => None,
        }
    }

    pub(crate) fn dismiss_modal(&mut self, cx: &mut Context<Self>) -> bool {
        if matches!(&self.dialog, Some(FolderDialog::Name(dialog)) if dialog.name.saving) {
            return false;
        }
        self.dialog = None;
        self.move_request = None;
        cx.notify();
        true
    }

    pub(crate) fn cancel_move_selection(&mut self, cx: &mut Context<Self>) {
        self.move_request = None;
        if matches!(self.dialog, Some(FolderDialog::Move)) {
            self.dialog = None;
            let owner = cx.entity_id();
            cx.defer(move |cx| {
                cx.with_window(owner, |window, cx| window.close_dialog(cx));
            });
        }
        cx.notify();
    }

    /// Renames one listed folder, which need not be the folder the page is
    /// inside.
    pub(crate) fn open_rename(&mut self, directory_id: DirId, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if directory_id == ROOT_DIR_ID {
            return;
        }
        self.open_name_dialog_for(directory_id, Some(name), window, cx);
    }

    /// Renames a named folder, or creates a folder under `target_id`. The chip
    /// context menu passes the chip's folder; the toolbar passes the folder the
    /// page is currently inside.
    fn open_name_dialog_for(&mut self, target_id: DirId, previous_name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui.files_busy() {
            return;
        }
        if self.dialog.is_some() {
            return;
        }
        // A name dialog supersedes any destination lookup still in flight.
        self.move_request = None;
        let name = NameEntry::new(previous_name.clone().unwrap_or_default(), text!(common::folder_name), window, cx, Self::submit_name_dialog);
        let focus = name.input.focus_handle(cx);
        self.dialog = Some(FolderDialog::Name(FolderNameDialog { target_id, previous_name, name }));
        let actions = cx.entity();
        window.open_dialog(cx, move |dialog, window, cx| actions.read(cx).render_name_dialog(actions.clone(), dialog, window, cx));
        focus.focus(window, cx);
        cx.notify();
    }

    fn submit_name_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui.files_busy() {
            return;
        }
        let Some(dialog) = self.name_dialog() else { return };
        if dialog.name.saving {
            return;
        }
        let Some(name) = dialog.name.submit(text!(browse::enter_a_folder_name), cx) else {
            cx.notify();
            return;
        };
        let (target_id, previous_name) = (dialog.target_id, dialog.previous_name.clone());
        let session = self.ui.session();
        let library = self.ui.backend().clone();
        cx.spawn_in(window, async move |actions, cx| {
            let mut undo = None;
            let result = if previous_name.is_some() { library.rename_directory_undoable(target_id, name).await.map(|entry| undo = Some(entry)) } else { library.create_directory(target_id, name).await.map(|_| ()) };
            let undo_label = undo.map(|(previous, mut entry)| {
                let label = format!(text!(browse::renamed), previous = previous);
                entry.label = label.clone();
                let _ = session.update(cx, |session, _| session.push_undo(entry));
                label
            });
            let _ = actions.update_in(cx, |actions, window, cx| {
                match result {
                    Ok(()) => {
                        actions.dialog = None;
                        window.close_dialog(cx);
                    }
                    Err(error) => {
                        if let Some(dialog) = actions.name_dialog() {
                            dialog.name.saving = false;
                            dialog.name.error = Some(user_facing_error(&error, text!(browse::could_not_save_the_folder_name_please_try_again)).into());
                        }
                    }
                }
                if let Some(label) = undo_label {
                    crate::ui::notify_undoable("folder-rename", label, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Chooses a destination for copies or moves. Copies retain existing book
    /// placements and exclude them from undo.
    pub(super) fn open_placement_picker(&mut self, placement: FolderPlacement, targets: FolderTargets, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui.files_busy() {
            return;
        }
        if targets.is_empty() || targets.folders.contains(&ROOT_DIR_ID) || self.dialog.is_some() {
            return;
        }
        let library = self.ui.backend().clone();
        let task = cx.spawn_in(window, async move |actions, cx| {
            let result = library.folder_destinations().await;
            let _ = actions.update_in(cx, |actions, window, cx| match result {
                Ok(mut destinations) => {
                    targets.retain_destinations(&mut destinations);
                    let picker = cx.new(|cx| FolderPicker::new(targets.source.unwrap_or(ROOT_DIR_ID), destinations, window, cx));
                    cx.subscribe_in(&picker, window, move |actions, _, event, window, cx| {
                        if !matches!(actions.dialog, Some(FolderDialog::Move)) {
                            return;
                        }
                        actions.dialog = None;
                        window.close_dialog(cx);
                        if let FolderPickerEvent::Selected(destination) = *event
                            && !targets.all_in_folder(destination)
                        {
                            actions.place_targets(placement, targets.clone(), destination, None, cx);
                        }
                        cx.notify();
                    })
                    .detach();
                    let focus = picker.focus_handle(cx);
                    let owner = cx.entity();
                    window.open_dialog(cx, move |dialog, _, _| {
                        let owner = owner.clone();
                        dialog.w_auto().p_0().border_0().close_button(false).keyboard_confirm(false).on_cancel(move |_, _, cx| owner.update(cx, |actions, cx| actions.dismiss_modal(cx))).child(picker.clone())
                    });
                    focus.focus(window, cx);
                    actions.dialog = Some(FolderDialog::Move);
                    cx.notify();
                }
                Err(error) => {
                    notify_error("folder-destinations-error", user_facing_error(&error, text!(browse::could_not_finish_the_library_action_please_try_again)), window, cx);
                }
            });
        });
        self.move_request = Some(task);
    }

    /// Transfer resource bytes first; source removal and undo use their owning library.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn transfer_targets(&mut self, source_id: uuid::Uuid, placement: FolderPlacement, targets: FolderTargets, destination: DirId, destination_name: Option<SharedString>, cx: &mut Context<Self>) {
        self.transfer_targets_with_clipboard(source_id, placement, targets, destination, destination_name, None, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn transfer_targets_with_clipboard(
        &mut self, source_id: uuid::Uuid, placement: FolderPlacement, targets: FolderTargets, destination: DirId, destination_name: Option<SharedString>, clear_clipboard: Option<String>, cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        let source = self.ui.management().library(source_id);
        let library = self.ui.backend().clone();
        let session = self.ui.session();
        let label = format!("{} {}", if placement == FolderPlacement::Copy { text!(browse::copied) } else { text!(browse::moved) }, describe(&targets));
        let confirmation = destination_name.map(|name| format!(text!(browse::label_to_name), label = label, name = name)).unwrap_or_else(|| label.clone());
        cx.spawn(async move |actions, cx| {
            let source = match source {
                Ok(source) => source,
                Err(error) => {
                    let _ = actions.update_in(cx, |_, window, cx| {
                        crate::ui::notify_error("library-transfer", user_facing_error(&error, text!(browse::could_not_finish_the_library_action_please_try_again)), window, cx);
                    });
                    return;
                }
            };
            let selection = library_backend::client::TransferSelection { folders: targets.folders, books: targets.books, source: targets.source };
            let outcome = library.transfer_from(&source, selection, destination, placement == FolderPlacement::Move).await;
            let entry = outcome.undo_entry(&source, if outcome.error.is_some() { text!(browse::copied_items_between_libraries).to_owned() } else { label });
            let changed = !entry.is_empty();
            let _ = session.update(cx, |session, _| session.push_undo(entry));
            let _ = actions.update_in(cx, |_, window, cx| {
                if let Some(error) = outcome.error {
                    if changed {
                        crate::ui::notify_undoable("library-transfer-partial", text!(browse::copied_items_transfer_did_not_finish), window, cx);
                    }
                    notify_error("library-transfer-error", format!(text!(browse::could_not_finish_the_transfer_some_items_may_already_have_been_copied), user_facing_error(&error, "")), window, cx);
                } else {
                    Self::update_pasted_clipboard(clear_clipboard, None, cx);
                    if changed {
                        crate::ui::notify_undoable("library-transfer", confirmation, window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn library_id(&self) -> &uuid::Uuid {
        self.ui.backend().id()
    }

    /// Runs a placement whose destination is already known — a drop onto a
    /// folder, where the folder under the pointer is the answer the picker
    /// would otherwise have asked for.
    ///
    /// `destination_name` names the folder in the confirmation, where it is
    /// known.
    pub(crate) fn place_targets(&mut self, placement: FolderPlacement, targets: FolderTargets, destination_id: DirId, destination_name: Option<SharedString>, cx: &mut Context<Self>) {
        self.place_targets_with_clipboard(placement, targets, destination_id, destination_name, None, cx);
    }

    fn place_targets_with_clipboard(&mut self, placement: FolderPlacement, targets: FolderTargets, destination_id: DirId, destination_name: Option<SharedString>, clear_clipboard: Option<String>, cx: &mut Context<Self>) {
        if targets.is_empty() || targets.folders.contains(&destination_id) || self.ui.files_busy() {
            return;
        }
        let moved = if placement == FolderPlacement::Move { targets.folders.clone() } else { Vec::new() };
        let label = format!("{} {}", if placement == FolderPlacement::Copy { text!(browse::copied) } else { text!(browse::moved) }, describe(&targets));
        let confirmation = match destination_name {
            Some(name) => format!(text!(browse::label_to_name), label = label, name = name),
            None => label.clone(),
        };
        self.run_targets(
            targets,
            TargetOperation::Place(placement, destination_id),
            label,
            move |outcome, window, cx| {
                Self::update_pasted_clipboard(clear_clipboard, outcome.result.is_err().then_some(outcome.completed_books), cx);
                if outcome.result.is_ok() && !outcome.changed {
                    cx.notify();
                    return;
                }
                match outcome.result {
                    Ok(()) => {
                        cx.emit(FoldersMoved(moved));
                        crate::ui::notify_undoable("folder-placement", confirmation, window, cx);
                    }
                    Err(error) => {
                        // Items are placed one at a time, so a failure part-way
                        // leaves the earlier ones placed; each placement already
                        // reported its own contents change.
                        notify_error(
                            "folder-placement-error",
                            format!(
                                text!(browse::could_not_everything_selected_some_items_may_already_have_been_transferred),
                                match placement {
                                    FolderPlacement::Copy => text!(browse::copy_action),
                                    FolderPlacement::Move => text!(browse::move_action),
                                },
                                user_facing_error(&error, "")
                            ),
                            window,
                            cx,
                        );
                    }
                }
            },
            cx,
        );
    }

    /// Discards everything in `targets` at once. Folders go to Trash whole; a
    /// book leaves the folder it was listed in, which sends it to Trash only if
    /// that was the last place holding it.
    ///
    /// No confirmation: the removal is on the undo stack, and the toast that
    /// reports it offers the undo.
    pub(crate) fn trash_targets(&mut self, targets: FolderTargets, cx: &mut Context<Self>) {
        if targets.is_empty() || targets.folders.contains(&ROOT_DIR_ID) {
            return;
        }
        let label = format!(text!(browse::trashed), describe(&targets));
        let report = label.clone();
        self.run_targets(targets, TargetOperation::Remove, label, move |outcome, window, cx| Self::finish_removal(outcome.result, report, "folder-trash", text!(browse::move_everything_selected_to_trash), window, cx), cx);
    }

    /// Takes the selected books out of the folder they are listed in without
    /// moving anything to Trash directly: a book stays in the library while
    /// another folder holds it, and only reaches Trash when this was its last
    /// folder. Folders in the selection are left alone.
    pub(crate) fn remove_books_from_folder(&mut self, mut targets: FolderTargets, cx: &mut Context<Self>) {
        if targets.books.is_empty() {
            return;
        }
        targets.folders.clear();
        let label = format!(text!(browse::removed), describe(&targets));
        let report = label.clone();
        self.run_targets(targets, TargetOperation::Remove, label, move |outcome, window, cx| Self::finish_removal(outcome.result, report, "folder-remove", text!(browse::remove_everything_selected_from_the_folder), window, cx), cx);
    }

    fn finish_removal(result: Result<(), LibraryError>, label: String, id: &'static str, action: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        match result {
            Ok(()) => crate::ui::notify_undoable(id, label, window, cx),
            Err(error) => notify_error(id, format!(text!(browse::could_not), user_facing_error(&error, ""), action = action), window, cx),
        }
    }

    /// Commit undo before reporting completion, including any successful prefix.
    fn run_targets(&mut self, targets: FolderTargets, operation: TargetOperation, label: String, finished: impl FnOnce(TargetOutcome, &mut Window, &mut Context<Self>) + 'static, cx: &mut Context<Self>) {
        if self.ui.files_busy() {
            return;
        }
        let library = self.ui.backend().clone();
        let session = self.ui.session();
        cx.spawn(async move |actions, cx| {
            let outcome = library.organize(targets, operation, label).await;
            let changed = !outcome.undo.is_empty();
            let _ = session.update(cx, |session, _| session.push_undo(outcome.undo));
            let _ = actions.update_in(cx, |_, window, cx| {
                finished(TargetOutcome { result: outcome.result, completed_books: outcome.completed_books, changed }, window, cx);
            });
        })
        .detach();
    }

    /// Drops the downloaded copies for everything selected while keeping every
    /// entry. Books the server does not hold keep their bytes, and surface as
    /// an error naming the first one that could not be evicted.
    pub(crate) fn evict_downloads(&mut self, targets: FolderTargets, cx: &mut Context<Self>) {
        if self.ui.files_busy() || !self.ui.backend().can_remove_downloads() || targets.is_empty() {
            return;
        }
        let library = self.ui.backend().clone();
        cx.spawn(async move |actions, cx| {
            let result = library.evict_selection_downloads(targets).await;
            let _ = actions.update_in(cx, |_, window, cx| {
                if let Err(error) = result {
                    notify_error("folder-evict-error", format!(text!(browse::could_not_remove_every_download), user_facing_error(&error, "")), window, cx);
                }
            });
        })
        .detach();
    }

    fn render_name_dialog(&self, actions: Entity<Self>, surface: Dialog, window: &Window, cx: &App) -> Dialog {
        let Some(FolderDialog::Name(dialog)) = &self.dialog else { return surface };
        let theme = components::browser_theme(cx);
        let cancel = actions.clone();
        let busy = dialog.name.saving;
        let (title, idle_label, busy_label, id_suffix) = if dialog.previous_name.is_some() {
            (text!(browse::rename_folder), text!(browse::rename), text!(browse::renaming), "rename-folder")
        } else {
            (text!(browse::create_folder), text!(browse::create), text!(browse::creating), "create-folder")
        };
        let submit = components::dialog_confirm_button(format!("confirm-{id_suffix}"), if busy { busy_label } else { idle_label }, Some("enter"))
            .disabled(!dialog.name.ready(cx) || self.ui.files_busy())
            .on_click(window.listener_for(&actions, |actions, _, window, cx| actions.submit_name_dialog(window, cx)));
        let surface = dialog
            .name
            .dialog(surface, title, Input::new(&dialog.name.input).disabled(busy).h(gpui::rems(components::topbar_action_height_rem())), window)
            .on_cancel(move |_, _, cx| cancel.update(cx, |actions, cx| actions.dismiss_modal(cx)));
        dialog.name.finish_dialog(surface, format!("cancel-{id_suffix}"), submit, theme)
    }

    /// Resolve availability and commands together for menus and selection footers.
    pub(crate) fn selection_actions(actions: Entity<Self>, targets: FolderTargets, items: &[BrowseItem], cx: &App) -> Vec<SelectionAction> {
        // Renaming is a single-folder command: there is one name to type.
        let rename = match (targets.folders.as_slice(), targets.books.is_empty()) {
            ([id], true) => Some((*id, items.iter().filter_map(BrowseItem::child).find(|row| row.id == BrowseLocation::Folder(*id)).map(|row| row.name.clone()).unwrap_or_default())),
            _ => None,
        };
        let bridge = actions.read(cx).ui.updates().read(cx);
        let moving_blocked = actions.read(cx).ui.files_busy();
        let can_evict = targets.books.iter().any(|hash| matches!(bridge.download_state(*hash), Some(DownloadState::Downloaded))) || items.iter().filter_map(BrowseItem::child).any(|row| row.downloaded_book_count > 0);
        let folder_icon = || components::navigation_icon(components::NavigationIcon::Folder);
        let mut result = Vec::new();
        if let Some((id, name)) = rename {
            let actions = actions.clone();
            result.push(SelectionAction::new("rename", text!(browse::rename_2), IconName::Replace, move |window, cx| actions.update(cx, |actions, cx| actions.open_rename(id, name.clone(), window, cx))).disabled(moving_blocked));
        }
        let (copy_actions, copy_targets) = (actions.clone(), targets.clone());
        let (move_actions, move_targets) = (actions.clone(), targets.clone());
        result.push(
            SelectionAction::new("copy", text!(browse::copy_to_folder_2), IconName::Copy, move |window, cx| copy_actions.update(cx, |actions, cx| actions.open_placement_picker(FolderPlacement::Copy, copy_targets.clone(), window, cx)))
                .disabled(moving_blocked),
        );
        result.push(
            SelectionAction::new("move", text!(browse::move_to_folder_2), folder_icon(), move |window, cx| move_actions.update(cx, |actions, cx| actions.open_placement_picker(FolderPlacement::Move, move_targets.clone(), window, cx)))
                .disabled(moving_blocked),
        );
        if !targets.books.is_empty() {
            let (actions, targets) = (actions.clone(), targets.clone());
            result.push(
                SelectionAction::new("remove-from-folder", text!(browse::remove_from_folder), folder_icon(), move |_, cx| actions.update(cx, |actions, cx| actions.remove_books_from_folder(targets.clone(), cx))).disabled(moving_blocked),
            );
        }
        if can_evict && actions.read(cx).ui.backend().can_remove_downloads() {
            let (actions, targets) = (actions.clone(), targets.clone());
            result.push(
                SelectionAction::new("remove-download", text!(browse::remove_download), IconName::HardDrive, move |_, cx| actions.update(cx, |actions, cx| actions.evict_downloads(targets.clone(), cx)))
                    .with_tooltip(text!(browse::remove_local_download))
                    .disabled(moving_blocked),
            );
        }
        result.push(
            SelectionAction::new("trash", text!(browse::move_to_trash), components::navigation_icon(components::NavigationIcon::Trash2), move |_, cx| actions.update(cx, |actions, cx| actions.trash_targets(targets.clone(), cx)))
                .disabled(moving_blocked),
        );
        result
    }

    /// The same move/copy choices for internal items and external files.
    pub(super) fn drop_menu_items(name: &str, menu: PopupMenu, place: impl Fn(FolderPlacement, &mut App) + 'static) -> PopupMenu {
        let place = std::rc::Rc::new(place);
        let move_items = place.clone();
        menu.item(components::menu_item(format!(text!(browse::move_to), name = name), move |_, _, cx| move_items(FolderPlacement::Move, cx)).icon(components::navigation_icon(components::NavigationIcon::Folder)))
            .item(components::menu_item(format!(text!(browse::copy_to), name = name), move |_, _, cx| place(FolderPlacement::Copy, cx)).icon(IconName::Copy))
    }

    /// The commands for adding content to the folder being browsed, as menu
    /// items. Shared by the toolbar's Add button and by a secondary click on
    /// the listing's empty space.
    pub(crate) fn add_menu_items(actions: Entity<Self>, parent_id: DirId, menu: PopupMenu, busy: bool) -> PopupMenu {
        let create_actions = actions.clone();
        Self::import_menu_items(actions, parent_id, menu, busy)
            .item(components::menu_item(text!(browse::create_folder), move |_, window, cx| create_actions.update(cx, |actions, cx| actions.open_name_dialog_for(parent_id, None, window, cx))).icon(IconName::Plus).disabled(busy))
    }

    fn import_menu_items(actions: Entity<Self>, parent_id: DirId, menu: PopupMenu, busy: bool) -> PopupMenu {
        let add_book_actions = actions.clone();
        let add_folder_actions = actions.clone();
        let menu = menu
            .item(components::menu_item(text!(browse::add_book), move |_, _, cx| add_book_actions.update(cx, |actions, cx| actions.ui.choose_and_import_book(parent_id, cx))).icon(IconName::BookOpen).disabled(busy))
            .item(components::menu_item(text!(browse::add_folder), move |_, _, cx| add_folder_actions.update(cx, |actions, cx| actions.ui.choose_and_import_folder(parent_id, cx))).icon(IconName::FolderOpen).disabled(busy));
        menu
    }

    pub(crate) fn render_trigger(actions: Entity<Self>, parent_id: DirId, create_folder: bool, menu_anchor: Anchor, busy: bool) -> AnyElement {
        let (id, label) = if create_folder { ("folder-add", text!(browse::add)) } else { ("all-books-add", text!(browse::add_books)) };
        let items = if create_folder { Self::add_menu_items } else { Self::import_menu_items };
        let trigger = components::icon_button(id, label, IconName::Plus).disabled(busy);
        let menu = trigger.dropdown_menu_with_anchor(menu_anchor, move |menu, _, _| items(actions.clone(), parent_id, menu, busy));
        components::row(0.0).child(menu).into_any_element()
    }
}
