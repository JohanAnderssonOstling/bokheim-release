//! Presentation of library storage and sync status, independent of account forms.
use crate::navigation::Libraries;
use crate::services::AppServices;
use crate::ui::format_storage_bytes;
use gpui::prelude::*;
use gpui::{App, Context, Div, Entity, IntoElement, Render, SharedString, Subscription, Window, div};
use gpui_component::{Disableable, WindowExt};
use gpui_component::alert::Alert;
use gpui_component::checkbox::Checkbox;
use gpui_component::menu::DropdownMenu as _;
use library_backend::{LibrarySyncState, LibrarySyncStatus};
use library_management::account::Client as AccountClient;
use library_management::account::{AccountOverview, CloudStorageBlocker, LibraryDetails};
use library_model::LibraryId;
#[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
use std::path::PathBuf;
use ui_components::{self as components, user_facing_error};
use ui_text::text;

use components::{LibraryStatusTone, LibraryTableLayout};

enum Feedback {
    Message(SharedString),
    Error(SharedString),
}

/// Library storage, sync status, and device-local location controls.
pub(crate) struct LibrarySettings {
    state: Entity<AccountClient>,
    active_library: Entity<Libraries>,
    compact: bool,
    feedback: Option<Feedback>,
    #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
    preferences: app_preferences::Client,
    #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
    default_library_location: Option<String>,
    _state_subscription: Subscription,
    _library_subscription: Subscription,
}

impl LibrarySettings {
    pub(crate) fn new(_services: &AppServices, state: Entity<AccountClient>, active_library: Entity<Libraries>, cx: &mut Context<Self>) -> Self {
        let state_subscription = cx.observe(&state, |_, _, cx| cx.notify());
        let library_subscription = cx.observe(&active_library, |_, _, cx| cx.notify());
        let page = Self {
            state,
            active_library,
            compact: true,
            feedback: None,
            #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
            preferences: _services.backend.preferences.clone(),
            #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
            default_library_location: None,
            _state_subscription: state_subscription,
            _library_subscription: library_subscription,
        };
        #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
        {
            let preferences = page.preferences.clone();
            let fallback = _services.startup.default_library_root.clone();
            cx.spawn(async move |page, cx| {
                let result = preferences.default_library_save_location(&fallback).await;
                cx.wait_for_update_slot().await;
                let _ = page.update(cx, |page, cx| {
                    match result {
                        Ok(path) => page.default_library_location = path,
                        Err(error) => page.feedback = Some(Feedback::Error(user_facing_error(&error, text!(account::could_not_load_the_library_location_please_try_again)).into())),
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        page
    }
}

impl Render for LibrarySettings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = components::browser_theme(cx);
        let compact = self.compact;
        let view = cx.weak_entity();
        div().w_full().min_w_0().child(self.libraries_section(compact, window, theme, cx)).on_children_prepainted(move |children, window, cx| {
            let Some(bounds) = children.first() else { return };
            let next_compact = bounds.size.width < LibraryTableLayout::new(false).min_width(window);
            if next_compact != compact {
                let view = view.clone();
                window.defer(cx, move |_, cx| {
                    let _ = view.update(cx, |view, cx| {
                        if view.compact != next_compact {
                            view.compact = next_compact;
                            cx.notify();
                        }
                    });
                });
            }
        })
    }
}

/// One library as the page shows it: the sync status joined to the two
/// quantities the page reports for it.
///
/// `server_bytes` is what the account is charged for and is what the quota
/// meter is built from; `local_bytes` is what has been downloaded here. They
/// answer different questions and are never mixed.
struct LibraryRow {
    #[cfg(all(feature = "filesystem-libraries", any(target_os = "linux", target_os = "macos", target_os = "windows", target_os = "android")))]
    local_path: String,
    name: String,
    status: LibrarySyncStatus,
    server_bytes: Option<u64>,
    local_bytes: Option<u64>,
}

impl LibraryRow {
    /// Server bytes rank the list once the server can report them; until then
    /// the local sizes are the only sizes there are.
    fn sort_bytes(&self) -> u64 {
        self.server_bytes.or(self.local_bytes).unwrap_or_default()
    }
}

impl LibrarySettings {
    fn library_rows(&self, overview: &AccountOverview, cx: &App) -> Vec<LibraryRow> {
        let mut rows: Vec<LibraryRow> = self
            .active_library
            .read(cx)
            .entries()
            .iter()
            .map(|library| {
                let LibraryDetails { status, local_bytes, server_bytes } = overview.library_details(*library.library_id());
                LibraryRow {
                    name: library.library_name().to_owned(),
                    status,
                    server_bytes,
                    local_bytes,
                    #[cfg(all(feature = "filesystem-libraries", any(target_os = "linux", target_os = "macos", target_os = "windows", target_os = "android")))]
                    local_path: library.storage_locator().to_owned(),
                }
            })
            .collect();
        // Sorted by the quantity the page leads with, falling back to the local
        // sizes while no server breakdown is available.
        rows.sort_by(|left, right| right.sort_bytes().cmp(&left.sort_bytes()).then_with(|| left.name.cmp(&right.name)));
        rows
    }

    /// The libraries this device holds: what each occupies, what it is doing,
    /// and where it stands with the account.
    ///
    /// The section closes with where a new library is put, because that setting
    /// is about this list — it decides where the next row in it will live — and
    /// a "Library storage" group of its own separated it from the only thing it
    /// refers to. It is a setting row like any other: the path is a value, and
    /// Change is what opens the folder picker.
    fn libraries_section(&self, compact: bool, window: &Window, theme: components::BrowserTheme, cx: &Context<Self>) -> Div {
        let overview = self.state.read(cx).overview();
        let rows = self.library_rows(&overview, cx);
        #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
        let location = {
            // The saved location is read once; a failed read reports itself
            // below and leaves the row choosable.
            let failed = matches!(self.feedback, Some(Feedback::Error(_)));
            let path = self.default_library_location.as_deref().map(client_platform_runtime::filesystem::display_path);
            let placeholder = if failed { text!(common::unavailable) } else { text!(common::loading) };
            let change = components::action_button("change-library-location", text!(account::change_library_location))
                .disabled(path.is_none() && !failed)
                .on_click(cx.listener(|page, _, _, cx| page.choose_library_location(cx)));
            let value = components::browser_settings_path_value("default-library-location", path.as_deref(), placeholder, change, theme);
            Some(components::browser_settings_compact_row(text!(account::new_libraries_are_saved_in), value, theme))
        };
        #[cfg(not(all(feature = "filesystem-libraries", not(target_arch = "wasm32"))))]
        let location: Option<Div> = None;
        let feedback = match &self.feedback {
            Some(Feedback::Error(error)) => Some(components::compact_alert(Alert::error("library-settings-error", error.clone())).into_any_element()),
            Some(Feedback::Message(message)) => Some(components::compact_alert(Alert::new("library-settings-message", message.clone())).into_any_element()),
            None => None,
        };
        let libraries = components::settings_fieldset(text!(common::libraries), theme).children(feedback.map(|feedback| components::settings_block().child(feedback)));

        if rows.is_empty() {
            return libraries.child(components::library_usage_empty(text!(account::no_local_libraries), theme)).children(location);
        }
        let mut table = div();
        let layout = LibraryTableLayout::new(compact);
        let header = layout.header([text!(common::library), text!(account::local_storage), text!(account::status), text!(account::cloud)], theme);
        table = table.child(header);
        for row in &rows {
            let local_bytes = row.local_bytes.map(format_storage_bytes).unwrap_or_else(|| if row.status.state == LibrarySyncState::Unavailable { text!(common::unavailable).to_owned() } else { "—".to_owned() });
            let (status, status_color) = match row.status.state {
                LibrarySyncState::Checking => (text!(account::loading_status), LibraryStatusTone::Muted),
                LibrarySyncState::Unavailable => (text!(common::unavailable), LibraryStatusTone::Warning),
                LibrarySyncState::Receiving => (text!(account::receiving_library), LibraryStatusTone::Accent),
                LibrarySyncState::Synced => (text!(account::up_to_date), LibraryStatusTone::Accent),
                LibrarySyncState::SyncPending if row.status.last_synced_at.is_none() => (text!(account::sync_pending), LibraryStatusTone::Warning),
                LibrarySyncState::SyncPending => (text!(account::changes_pending), LibraryStatusTone::Warning),
                LibrarySyncState::RemoteMissing => (text!(account::not_on_server), LibraryStatusTone::Warning),
                LibrarySyncState::AccountRequired => (text!(account::sign_in_to_library_account), LibraryStatusTone::Warning),
                LibrarySyncState::CloudStorageFull => (text!(account::cloud_storage_full_books_on_disk_were_not_added), LibraryStatusTone::Warning),
                LibrarySyncState::LocalOnly => (text!(account::local_storage), LibraryStatusTone::Muted),
            };
            let (status, status_color) = (status.to_owned(), status_color);
            let library_id = row.status.library_id;
            // Keep the folder action beside the name; expose its path on hover.
            #[cfg(all(feature = "filesystem-libraries", any(target_os = "linux", target_os = "macos", target_os = "windows", target_os = "android")))]
            let path = {
                let destination = PathBuf::from(&row.local_path);
                components::icon_button(SharedString::from(format!("library-path-{library_id}")), text!(account::library_location), gpui_component::IconName::FolderOpen)
                    .tooltip(client_platform_runtime::filesystem::display_path(&row.local_path))
                    .flex_none()
                    .on_click(move |_, _, cx| {
                        #[cfg(target_os = "android")]
                        if let Err(error) = client_platform_runtime::filesystem::show_document_folder(&destination) {
                            log::warn!("Could not open library folder: {error}");
                        }
                        #[cfg(not(target_os = "android"))]
                        cx.open_with_system(&destination);
                    })
                    .into_any_element()
            };
            // The column heading labels every switch in both layouts.
            let cloud_blocker = overview.library_cloud_storage_blocker(library_id).map(|reason| match reason {
                CloudStorageBlocker::SignInRequired => text!(account::sign_in_to_use_cloud_storage),
                CloudStorageBlocker::LibrarySizePending => text!(account::checking_the_library_size_before_adding_it_to_cloud_storage),
                CloudStorageBlocker::QuotaPending => text!(account::checking_available_cloud_storage),
                CloudStorageBlocker::QuotaUnavailable => text!(account::could_not_refresh_your_account_and_libraries_please_try_again),
                CloudStorageBlocker::PendingBooksUnknown => text!(account::checking_books_waiting_for_cloud_storage),
                CloudStorageBlocker::InsufficientCapacity => text!(account::not_enough_cloud_storage_free_space_or_keep_this_library_local_only),
            });
            let cloud = {
                Checkbox::new(SharedString::from(format!("asset-storage-{library_id}")))
                    .aria_label(format!("{}: {}", text!(account::cloud), row.name))
                    .tooltip(text!(account::cloud))
                    .checked(row.status.asset_storage_enabled)
                    .disabled(row.status.book_file_activity.blocks_file_changes() || overview.asset_storage_pending.contains(&library_id) || (!row.status.asset_storage_enabled && cloud_blocker.is_some()))
                    .on_click(cx.listener(move |page, enabled, _, cx| page.change_asset_storage(library_id, *enabled, cx)))
                    .into_any_element()
            };
            let cloud_hint = (overview.snapshot.account.signed_in() && !row.status.asset_storage_enabled).then_some(cloud_blocker).flatten().map(|message| components::supporting_text(message, theme));
            let local_size = components::supporting_text(local_bytes, theme);
            let title = components::library_usage_title(row.name.clone(), theme);
            #[cfg(all(feature = "filesystem-libraries", any(target_os = "linux", target_os = "macos", target_os = "windows", target_os = "android")))]
            let title = title.child(path);
            let status = components::library_usage_status(status, status_color, theme);
            let failed_files = (row.status.failed_files > 0).then(|| {
                components::library_failed_files_status(SharedString::from(format!("failed-files-{library_id}")), row.status.failed_files, theme)
                    .on_click(cx.listener(move |page, _, window, cx| page.show_failed_files(library_id, window, cx)))
            });
            let status = components::library_status_cell(status, failed_files);
            let cloud = components::row(0.0).flex_none().child(cloud);
            let menu = {
                let libraries = self.active_library.clone();
                let cloud_enabled = row.status.asset_storage_enabled;
                let files_busy = row.status.book_file_activity.blocks_file_changes();
                let has_actions = Libraries::library_actions_available(cloud_enabled);
                components::centered().when(has_actions, |cell| {
                    let more = components::library_switcher_menu_button(format!("settings-library-menu-{library_id}"), row.name.clone()).dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, cx| {
                        Libraries::library_actions_menu(libraries.clone(), None, library_id, cloud_enabled, files_busy, menu, cx).touch_friendly(compact || components::touch_ui())
                    });
                    cell.child(more)
                })
            };
            let library_row = layout.row([title, local_size, status, cloud, menu]);
            table = table.child(library_row).children(cloud_hint);
        }
        libraries.child(layout.viewport(table, window)).children(location)
    }

    /// Lists the library's files that could not be imported.
    fn show_failed_files(&mut self, library_id: LibraryId, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(library) = self.active_library.read(cx).management().library(library_id) else { return };
        cx.spawn_in(window, async move |_, cx| {
            let files = match library.failed_files().await {
                Ok(files) => files
                    .into_iter()
                    .map(|file| {
                        let reason = components::failed_file_reason(&file.relative_path, file.reason);
                        (file.relative_path.trim_start_matches('/').to_owned(), reason)
                    })
                    .collect::<Vec<_>>(),
                Err(error) => {
                    log::warn!("could not list the library's failed files: {error}");
                    return;
                }
            };
            let width = cx.update(|window, _| window.rem_size() * 32.0).ok();
            let _ = cx.update(|window, cx| {
                window.open_dialog(cx, move |dialog, window, cx| {
                    let theme = components::browser_theme(cx);
                    let close = components::icon_button("failed-files-close", text!(common::close), gpui_component::IconName::Close).on_click(|_, window, cx| window.close_dialog(cx));
                    dialog.when_some(width, |dialog, width| dialog.w(width)).p_0().close_button(false).child(components::failed_files_panel(&files, close, window, theme))
                });
            });
        })
        .detach();
    }

    /// Chooses the folder new libraries are created in.
    #[cfg(all(feature = "filesystem-libraries", not(target_arch = "wasm32")))]
    fn choose_library_location(&mut self, cx: &mut Context<Self>) {
        let directory = self.default_library_location.as_ref().map(PathBuf::from);
        let selection = cx.prompt_for_directories(gpui::PathPromptOptions { directory: directory.clone(), files: false, directories: true, multiple: false, prompt: Some(text!(account::choose_default_library_location).into()) });
        let preferences = self.preferences.clone();
        cx.spawn(async move |page, cx| {
            let paths = match selection.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => return,
                _ => {
                    cx.wait_for_update_slot().await;
                    let _ = page.update_in(cx, |_, window, cx| {
                        crate::ui::notify_error("library-location-save", text!(account::could_not_save_the_library_location_choose_an_accessible_folder_and_try), window, cx);
                    });
                    return;
                }
            };
            let Some(path) = paths.first().and_then(|directory| directory.local_path.as_ref()) else { return };
            if directory.as_ref() == Some(path) {
                return;
            }
            let result = preferences.set_default_library_save_location(path.to_string_lossy().into_owned()).await;
            cx.wait_for_update_slot().await;
            let _ = page.update_in(cx, |page, window, cx| {
                match result {
                    Ok(path) => {
                        page.default_library_location = Some(path);
                        page.feedback = None;
                    }
                    Err(error) => crate::ui::notify_error("library-location-save", user_facing_error(&error, text!(account::could_not_save_the_library_location_choose_an_accessible_folder_and_try)), window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn change_asset_storage(&mut self, library_id: LibraryId, enabled: bool, cx: &mut Context<Self>) {
        if self.state.read(cx).overview().asset_storage_pending.contains(&library_id) {
            return;
        }
        self.feedback = (!enabled).then(|| Feedback::Message(text!(account::saving_all_books_on_this_device_before_removing_cloud_storage).into()));
        let account = self.state.read(cx).clone();
        cx.spawn(async move |page, cx| {
            let result = account.set_library_asset_storage(library_id, enabled).await;
            cx.wait_for_update_slot().await;
            let _ = page.update_in(cx, |page, window, cx| {
                match result {
                    Ok(()) => {
                        page.feedback = (!enabled).then(|| Feedback::Message(text!(account::cloud_book_storage_is_off).into()));
                    }
                    Err(error) => {
                        let recovery = user_facing_error(&error, text!(account::could_not_change_cloud_storage_check_your_connection_and_free_space_then));
                        page.feedback = None;
                        crate::ui::notify_error(
                            "library-cloud-storage",
                            if enabled { recovery.to_owned() } else { format!(text!(account::cloud_book_storage_has_been_kept_retry_to_finish_saving_books_locally), recovery = recovery) },
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
