//! Book action planning uses rows and library context, independently of card entities.
use super::book::{BookCommand, open_book_windows, report_book_failure};
use crate::library::services::{FolderPlacement, LibraryContext, initial_download_state, present_import};
use crate::library::widgets::{BookCardEvent, BookCardEvents, SelectionAction};
use crate::ui::{notify_error, notify_undoable};
use content_address::BookId;
use gpui::{AnyElement, App, AsyncWindowContext, IntoElement, div};
use gpui_component::{Disableable, Icon, IconName};
use library_backend::{DownloadState, LibraryClient};
use library_model::{BookCardRow, BookSource, DirId, FINISHED_PROGRESS_THRESHOLD, LibraryBrowseQuery, ROOT_DIR_ID};
use std::{collections::HashSet, rc::Rc};
use ui_components as components;
use ui_text::text;

#[derive(Clone)]
pub(crate) struct BookCommands {
    pub(crate) ui: LibraryContext,
    pub(crate) events: BookCardEvents,
    pub(crate) folder_commands: bool,
    pub(crate) copy_from_library: bool,
}

/// Runs a book command from the card menu: the backend call, with failures
/// surfaced as toasts.
pub(crate) fn run_book_command(ui: LibraryContext, command: BookCommand, books: Vec<BookId>, cx: &mut App) {
    if matches!(command, BookCommand::RemoveDownload) && !ui.backend().can_remove_downloads() {
        return;
    }
    if !matches!(command, BookCommand::SetRead(_)) && ui.files_busy() {
        return;
    }
    let library = ui.backend().clone();
    let session = ui.session();
    let book_count = books.len();
    let updates = ui.updates();
    cx.spawn(async move |cx| {
        let outcome = library.execute_books(command, books).await;
        let completed = outcome.completed_books.len();
        let label = (!outcome.undo.is_empty()).then(|| {
            let books = crate::ui::selection_count(0, completed);
            match command {
                BookCommand::RemoveFromFolder(_) => format!(text!(browse::removed), books),
                _ => format!(text!(browse::trashed), books),
            }
        });
        if let Some(label) = &label {
            let mut entry = outcome.undo;
            entry.label = label.clone();
            let _ = session.update(cx, |session, _| session.push_undo(entry));
        }
        let _ = updates.downgrade().update_in(cx, |_, window, cx| {
            if let Some(label) = label {
                notify_undoable("book-removal", label, window, cx);
            }
            if let Err(error) = outcome.result {
                report_book_failure(command, error, book_count, window, cx);
            }
        });
    })
    .detach();
}

impl BookCommands {
    pub(crate) fn available_action(&self, book: BookCardRow, command: &str, cx: &App) -> Option<SelectionAction> {
        self.actions(vec![book], true, cx).into_iter().find(|action| action.id == command && !action.is_disabled())
    }

    pub(crate) fn selection_actions(&self, books: Vec<BookCardRow>, cx: &App) -> Vec<SelectionAction> {
        self.actions(books, false, cx)
    }

    /// Books and groups share one import action; resolve groups before imports change membership.
    pub(crate) fn catalog_download_action(&self, queries: Vec<LibraryBrowseQuery>, selected_books: Vec<BookCardRow>) -> SelectionAction {
        let disabled = self.ui.files_busy();
        let ui = self.ui.clone();
        SelectionAction::download(text!(browse::download_selected_books), components::download_glyph(), move |window, cx| {
            if ui.files_busy() {
                return;
            }
            let (library, queries, selected_books) = (ui.backend().clone(), queries.clone(), selected_books.clone());
            window
                .spawn(cx, async move |cx| {
                    let result = if queries.is_empty() { Ok(Vec::new()) } else { library.catalog_selection_books(queries).await };
                    match result {
                        Ok(mut books) => {
                            books.extend(selected_books);
                            add_catalog_books(&library, books, ROOT_DIR_ID, Some(text!(browse::added_to_library)), cx).await;
                        }
                        Err(error) => {
                            let message = format!(text!(browse::could_not_queue_downloads), components::user_facing_error(&error, ""));
                            let _ = cx.update(|window, cx| notify_error("catalog-selection-download-error", message, window, cx));
                        }
                    }
                })
                .detach();
        })
        .disabled(disabled)
    }

    /// The table exposes the same local-copy actions as the cover and menu.
    pub(crate) fn download_checkbox(ui: &LibraryContext, book: &BookCardRow, cx: &mut App) -> AnyElement {
        let Some(book_id) = book.library_file() else { return div().into_any_element() };
        let updates = ui.updates();
        updates.update(cx, |updates, _| updates.track_download(book_id, book.downloaded));
        let updates = updates.read(cx);
        let state = updates.download_state(book_id).unwrap_or_else(|| initial_download_state(book.downloaded));
        let downloaded = matches!(state, DownloadState::Downloaded);
        if downloaded && !ui.backend().can_remove_downloads() {
            return Icon::new(IconName::Check).into_any_element();
        }
        let pending = matches!(state, DownloadState::Queued | DownloadState::Downloading(_));
        let activity = ui.backend().book_file_activity();
        let label = match state {
            DownloadState::Downloaded => text!(browse::remove_local_download),
            DownloadState::Queued => text!(browse::queued_for_download),
            DownloadState::Downloading(_) => text!(browse::downloading),
            DownloadState::NotDownloaded => text!(browse::download_to_this_device),
        };
        let command_ui = ui.clone();
        let checkbox = components::selection_checkbox(format!("book-downloaded-{}", book.key()), format!("{}: {} — {}", text!(browse::downloaded), book.title, label), downloaded)
            .indeterminate(pending)
            .tooltip(label)
            .disabled(pending || if downloaded { activity.blocks_file_changes() } else { activity.blocks_download_requests() || cfg!(target_arch = "wasm32") })
            .on_click(move |checked, _, cx| {
                cx.stop_propagation();
                if *checked {
                    command_ui.download_book(book_id, cx);
                } else {
                    run_book_command(command_ui.clone(), BookCommand::RemoveDownload, vec![book_id], cx);
                }
            });
        let status = match state {
            DownloadState::Queued => Some(components::book_download_queued().into_any_element()),
            DownloadState::Downloading(progress) => Some(components::book_download_percent(progress.value()).into_any_element()),
            _ => None,
        };
        components::download_cell(format!("book-download-cell-{}", book.key()), checkbox, status)
    }

    pub(crate) fn download_action(&self, books: &[BookCardRow], cx: &App) -> Option<SelectionAction> {
        let updates = self.ui.updates().read(cx);
        let mut seen = HashSet::new();
        let mut pending = false;
        let mut downloads = Vec::new();
        for book in books {
            let Some(hash) = book.library_file().filter(|hash| seen.insert(*hash)) else { continue };
            let state = updates.download_state(hash).unwrap_or_else(|| initial_download_state(book.downloaded));
            match state {
                DownloadState::NotDownloaded => downloads.push((hash, Some(book.title.clone()))),
                DownloadState::Queued | DownloadState::Downloading(_) => pending = true,
                DownloadState::Downloaded => {}
            }
        }
        if seen.is_empty() {
            return None;
        }
        let disabled = downloads.is_empty() || self.ui.backend().book_file_activity().blocks_download_requests();
        let label = if !disabled {
            text!(browse::download_selected_books)
        } else if pending {
            text!(browse::downloading)
        } else {
            text!(browse::downloaded)
        };
        let ui = self.ui.clone();
        Some(SelectionAction::download(label, components::download_glyph(), move |_, cx| ui.download_books(downloads.clone(), cx)).disabled(disabled))
    }

    /// Define each action once; the overlay adds its single-book commands and
    /// keeps folder placement, while selections act on the deduplicated list.
    pub(crate) fn actions(&self, mut books: Vec<BookCardRow>, overlay: bool, cx: &App) -> Vec<SelectionAction> {
        let mut seen = HashSet::new();
        books.retain(|book| seen.insert(book.key()));
        if books.is_empty() {
            return Vec::new();
        }
        let files_busy = self.ui.files_busy();
        let adding = books.iter().any(|book| self.ui.backend().catalog_import_pending(book.source, ROOT_DIR_ID));
        if books.iter().any(|book| book.library_file().is_none()) {
            let not_offered = |book: &BookCardRow| matches!(book.source, BookSource::ExternalCatalog { downloadable: false, .. });
            let nothing_offered = books.iter().all(not_offered);
            let mut actions = Vec::new();
            if overlay && books.len() == 1 && (!not_offered(&books[0]) || self.ui.backend().catalog_book_held(books[0].source)) {
                let (ui, book) = (self.ui.clone(), books[0].clone());
                let audio = book.format_category == library_model::LibraryFileTypeFilter::Audiobook;
                let icon: Icon = if audio { components::Headphones.into() } else { IconName::BookOpen.into() };
                actions.push(
                    SelectionAction::new("open", if audio { text!(browse::listen) } else { text!(browse::read) }, icon, move |window, cx| {
                        let (ui, book) = (ui.clone(), book.clone());
                        window
                            .spawn(cx, async move |cx| {
                                let result = ui.backend().catalog_existing_book(book.source).await;
                                let id = match result {
                                    Ok(Some(id)) => Some(id),
                                    Ok(None) => {
                                        let operation = ui.backend().submit_catalog_import(ROOT_DIR_ID, book.clone());
                                        let report = present_import(operation, None, cx).await;
                                        report.books.first().copied()
                                    }
                                    Err(error) => {
                                        let _ = cx.update(|window, cx| notify_error("catalog-read-error", components::user_facing_error(&error, "Could not open this book"), window, cx));
                                        None
                                    }
                                };
                                if let Some(id) = id {
                                    let _ = cx.update(|_, cx| ui.open_book_at(id, book.title, None, cx));
                                }
                            })
                            .detach();
                    })
                    .disabled(adding || files_busy),
                );
            }
            let missing = books.into_iter().filter(|book| !self.ui.backend().catalog_book_held(book.source) && !not_offered(book)).collect::<Vec<_>>();
            let mut action = if missing.is_empty() {
                if overlay {
                    return actions;
                }
                let label = if nothing_offered { text!(browse::not_offered_for_download) } else { text!(browse::in_your_library) };
                SelectionAction::download(label, IconName::Info, |_, _| {}).disabled(true)
            } else {
                let label = if adding {
                    text!(browse::adding)
                } else if overlay {
                    text!(browse::add)
                } else {
                    text!(browse::download_selected_books)
                };
                self.catalog_download_action(Vec::new(), missing).with_label(label).disabled(adding || files_busy)
            };
            action.id = "add";
            actions.push(action);
            return actions;
        }
        let hashes = books.iter().filter_map(|book| book.library_file()).collect::<Vec<_>>();
        let downloaded = books
            .iter()
            .filter_map(|book| {
                let hash = book.library_file()?;
                let state = self.ui.updates().read(cx).download_state(hash).unwrap_or_else(|| initial_download_state(book.downloaded));
                matches!(state, DownloadState::Downloaded).then_some(hash)
            })
            .collect::<Vec<_>>();
        let book = &books[0];
        let read = book.progress < FINISHED_PROGRESS_THRESHOLD;
        let folder = book.source_directory.filter(|_| overlay);
        let in_folder = self.folder_commands && folder.is_some();
        let download = self.download_action(&books, cx);
        let mut actions = Vec::new();
        if overlay {
            let (ui, book) = (self.ui.clone(), book.clone());
            let audiobook = book.format_category == library_model::LibraryFileTypeFilter::Audiobook;
            let icon: Icon = if audiobook { components::Headphones.into() } else { IconName::BookOpen.into() };
            actions.push(SelectionAction::new("open", if audiobook { text!(browse::listen) } else { text!(browse::read) }, icon, move |_, cx| {
                if let Some(id) = book.library_file() {
                    ui.open_book_at(id, book.title.clone(), None, cx);
                }
            }));
        } else {
            actions.extend(download.clone());
        }
        if crate::native_windows_available() {
            let library_id = *self.ui.backend().id();
            let action = SelectionAction::new_window(move |window, cx| open_book_windows(library_id, &books, window, cx));
            actions.push(if overlay { action.with_label(text!(browse::new_window)) } else { action });
        }
        if in_folder || self.copy_from_library {
            let (events, hashes) = (Rc::clone(&self.events), hashes.clone());
            let source = folder.filter(|_| self.folder_commands);
            let label = if overlay { text!(common::copy) } else { text!(browse::copy_to_folder_2) };
            actions.push(SelectionAction::new("copy", label, IconName::Copy, move |window, cx| events(BookCardEvent::Place(hashes.clone(), source, FolderPlacement::Copy), window, cx)).disabled(files_busy));
        }
        if in_folder {
            let (events, hashes) = (Rc::clone(&self.events), hashes.clone());
            actions.push(SelectionAction::new("move", text!(browse::move), IconName::FolderOpen, move |window, cx| events(BookCardEvent::Place(hashes.clone(), folder, FolderPlacement::Move), window, cx)).disabled(files_busy));
        }
        if overlay {
            let ui = self.ui.clone();
            let (label, icon) = if read { (text!(browse::mark_read), IconName::Check) } else { (text!(browse::mark_unread), IconName::Undo2) };
            let hashes = hashes.clone();
            actions.push(SelectionAction::new("toggle-read", label, icon, move |_, cx| {
                run_book_command(ui.clone(), BookCommand::SetRead(read), hashes.clone(), cx);
            }));
            actions.extend(download.filter(|action| !action.is_disabled()).map(|action| action.with_label(text!(common::download))));
        }
        if !downloaded.is_empty() && self.ui.backend().can_remove_downloads() {
            let ui = self.ui.clone();
            actions.push(
                SelectionAction::new("remove-download", text!(browse::remove_download), IconName::HardDrive, move |_, cx| {
                    run_book_command(ui.clone(), BookCommand::RemoveDownload, downloaded.clone(), cx);
                })
                .with_tooltip(text!(browse::remove_local_download))
                .disabled(files_busy),
            );
        }
        let events = Rc::clone(&self.events);
        let ui = self.ui.clone();
        let folder_commands = self.folder_commands;
        let (id, label) = if overlay { ("remove", text!(browse::remove)) } else { ("trash", text!(browse::move_to_trash)) };
        actions.push(
            SelectionAction::new(id, label, components::navigation_icon(components::NavigationIcon::Trash2), move |window, cx| match folder {
                Some(folder) if folder_commands => events(BookCardEvent::Remove(hashes[0], folder), window, cx),
                folder => {
                    let command = folder.map_or(BookCommand::Trash, BookCommand::RemoveFromFolder);
                    run_book_command(ui.clone(), command, hashes.clone(), cx);
                }
            })
            .disabled(files_busy),
        );
        actions
    }
}
pub(crate) async fn add_catalog_books(library: &LibraryClient, books: Vec<BookCardRow>, destination: DirId, success_message: Option<&str>, cx: &mut AsyncWindowContext) {
    let mut seen = HashSet::new();
    for book in books {
        if matches!(book.source, BookSource::Library { .. } | BookSource::ExternalCatalog { downloadable: false, .. }) || !seen.insert(book.key()) {
            continue;
        }
        let operation = library.submit_catalog_import(destination, book);
        present_import(operation, success_message, cx).await;
    }
}
