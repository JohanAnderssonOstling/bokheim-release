//! GPUI library-browsing window.
//!
//! [`root::BrowserRoot`] owns window policy. Navigation owns routing,
//! [`navigation::Libraries`] owns library lifecycle and per-library
//! pages, and global pages remain stable across library selection.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ui_text::text;

mod library;
mod navigation;
mod preferences;
mod root;
mod services;
mod session;
mod ui;
mod universal;

#[cfg(target_os = "android")]
pub mod android_startup;

use book_model::BookFormat;

pub(crate) const BOOK_IMPORT_EXTENSIONS: [&str; BookFormat::IMPORT_EXTENSIONS.len()] = BookFormat::IMPORT_EXTENSIONS;

use gpui::{App, KeyBinding, Window, actions};
pub use gpui_component::menu::OpenContextMenu;
use library_backend::{DirectoryImport, DirectoryImportFile, ImportSource};
use ui_paginator::CursorMove;

/// Set by the Android host before opening any settings or libraries.
#[cfg(target_os = "android")]
pub struct AndroidStoragePolicy {
    pub all_files_access_available: bool,
    pub all_files_access_granted: bool,
}

#[cfg(target_os = "android")]
impl gpui::Global for AndroidStoragePolicy {}

pub fn split_panes_available(window: &gpui::Window) -> bool {
    independent_panes_available() && !ui_components::WindowWidthClass::for_window(window).is_compact()
}

pub fn independent_panes_available() -> bool {
    !cfg!(any(target_os = "android", target_os = "ios", feature = "mobile"))
}

pub fn native_windows_available() -> bool {
    !cfg!(any(target_arch = "wasm32", target_os = "android", target_os = "ios", feature = "mobile"))
}

#[derive(Clone, Debug, PartialEq)]
pub enum NewWindowTarget {
    Book { locator: library_model::BookLocator, title: String },
    Folder { library_id: library_model::LibraryId, directory_id: library_model::DirId, title: String },
    Subject { library_id: library_model::LibraryId, location: library_model::BrowseLocation, label: String },
}

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(no_json)]
pub struct OpenInNewWindow(pub NewWindowTarget);

/// Opens one author's books on the Authors page, from wherever their name is
/// shown.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(no_json)]
pub struct OpenAuthor {
    pub author: book_model::AuthorId,
    pub name: String,
}

/// Opens a subject page — the library's or the catalog's, by the location
/// its crumbs carry — at the end of `path`, which runs from the root down.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(no_json)]
pub struct OpenSubject {
    pub path: Vec<library_model::BrowsePathSegment>,
}

fn directory_import(selected: gpui::SelectedDirectory) -> DirectoryImport {
    DirectoryImport {
        name: selected.name,
        directories: selected.directories,
        files: selected
            .files
            .into_iter()
            .map(|file| {
                let path = file.path.clone();
                #[cfg(target_arch = "wasm32")]
                let source = {
                    let mut file = file;
                    ImportSource::from_export(file.take_browser_file())
                };
                #[cfg(not(target_arch = "wasm32"))]
                let source = {
                    let size_bytes = file.size_bytes;
                    ImportSource::new(Box::new(move || Box::pin(async move { file.open().await.map_err(|error| error.to_string()) }))).with_size_bytes(size_bytes)
                };
                DirectoryImportFile { path, source }
            })
            .collect(),
    }
}

pub use navigation::{GlobalRoute, LibraryRoute, Route};
pub use root::{BrowserRoot, OpenBookRequested};
#[cfg(feature = "kobo")]
pub use services::SaveKoboAutoRotate;
#[cfg(not(target_arch = "wasm32"))]
pub use services::bind_update_worker;
pub use services::{AppServices, PublishUpdate, UpdateAction, UpdateControls, UpdateEvent, UpdateView};
pub use services::{LibraryRemovalHook, LibraryRemovalPreparation, library_is_being_removed};
pub use session::{BrowsePageSession, NavigationSession, PaneRequest, ReaderSession, SaveNavigationSession, WindowSession};
/// Switches the selected library to one of its browse views, from the menu in
/// the phone's view heading.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(no_json)]
pub(crate) struct OpenLibraryView(pub(crate) LibraryRoute);

pub use universal::account_settings::AuthenticationRequest;

/// Release hidden library cover images after displaying a reader. Other
/// windows and panes keep their displayed artwork and in-flight cover loads.
pub fn evict_covers(window: &Window) {
    window.on_next_frame(|window, _| window.on_next_frame(|_, cx| library::evict_covers(cx)));
}

pub use ui_components::Back as DismissSettings;

actions!(
    bokheim_browser,
    [
        CloseSplitPane,
        OpenTrash,
        ShowSettings,
        DecreaseUiFontSize,
        IncreaseUiFontSize,
        PreviousDestination,
        NextDestination,
        NextHomeShelf,
        PreviousHomeShelf,
        OpenLibrarySwitcher,
        UndoLibraryAction,
        SelectLoadedItems,
        CopyBooks,
        CutBooks,
        PasteBooks
    ]
);

/// A plain navigation key for listings, the graph and keyboard choices. Views
/// that leave a key unused propagate it, so focused controls still receive it.
#[derive(Clone, Copy, Debug, PartialEq, gpui::Action)]
#[action(namespace = bokheim_browser, no_json)]
pub(crate) enum NavigationKey {
    Move(CursorMove),
    PreviousPage,
    NextPage,
    Activate,
}

const BOOK_CLIPBOARD_KEY_CONTEXT: &str = "BrowseClipboard && !Input && !PopupMenu && !Dialog";
const NAVIGATION_KEY_CONTEXT: &str = "NavigationKeys && !Input && !PopupMenu";
// On Home, Tab only switches shelves instead of moving focus.
const HOME_SHELF_KEY_CONTEXT: &str = "HomePage && !Input && !PopupMenu";
// A focused item activates on its own key-up click.
const ACTIVATION_KEY_CONTEXT: &str = "NavigationKeys && !Input && !PopupMenu && !BrowseItem";

pub fn bind_keys(cx: &mut App) {
    use ui_components::{ShortcutPage::Browse, bind_shortcut};
    bind_shortcut(cx, Browse, "browse.dismiss", text!(common::back), &["escape"], DismissSettings, "Browser");
    bind_shortcut(cx, Browse, "browse.font_decrease", text!(common::decrease_interface_font_size), &["secondary--"], DecreaseUiFontSize, "Browser");
    bind_shortcut(cx, Browse, "browse.font_increase", text!(common::increase_interface_font_size), &["secondary-+", "secondary-=", "secondary-shift-="], IncreaseUiFontSize, "Browser");
    bind_shortcut(cx, Browse, "browse.previous_destination", text!(browse::previous_destination), &["secondary-up"], PreviousDestination, "Browser");
    bind_shortcut(cx, Browse, "browse.next_destination", text!(browse::next_destination), &["secondary-down"], NextDestination, "Browser");
    bind_shortcut(cx, Browse, "browse.select_all", text!(browse::select_loaded_items), &["secondary-a"], SelectLoadedItems, "Trash && !BrowseItem && !Input && !PopupMenu && !Dialog");
    bind_shortcut(cx, Browse, "browse.undo", text!(browse::undo_library_action), &["secondary-z"], UndoLibraryAction, "Browser");
    cx.bind_keys([
        KeyBinding::new("escape", DismissSettings, Some("Application")),
        KeyBinding::new("backspace", DismissSettings, Some("Application && !Input && !NumberInput")),
        KeyBinding::new("backspace", DismissSettings, Some("BrowseNavigation && !Input && !PopupMenu && !Dialog")),
        KeyBinding::new("secondary-c", CopyBooks, Some(BOOK_CLIPBOARD_KEY_CONTEXT)),
        KeyBinding::new("secondary-x", CutBooks, Some(BOOK_CLIPBOARD_KEY_CONTEXT)),
        KeyBinding::new("secondary-v", PasteBooks, Some(BOOK_CLIPBOARD_KEY_CONTEXT)),
        KeyBinding::new("left", NavigationKey::Move(CursorMove::Left), Some(NAVIGATION_KEY_CONTEXT)),
        KeyBinding::new("right", NavigationKey::Move(CursorMove::Right), Some(NAVIGATION_KEY_CONTEXT)),
        KeyBinding::new("up", NavigationKey::Move(CursorMove::Up), Some(NAVIGATION_KEY_CONTEXT)),
        KeyBinding::new("down", NavigationKey::Move(CursorMove::Down), Some(NAVIGATION_KEY_CONTEXT)),
        KeyBinding::new("pageup", NavigationKey::PreviousPage, Some(NAVIGATION_KEY_CONTEXT)),
        KeyBinding::new("pagedown", NavigationKey::NextPage, Some(NAVIGATION_KEY_CONTEXT)),
        KeyBinding::new("enter", NavigationKey::Activate, Some(ACTIVATION_KEY_CONTEXT)),
        KeyBinding::new("tab", NextHomeShelf, Some(HOME_SHELF_KEY_CONTEXT)),
        KeyBinding::new("shift-tab", PreviousHomeShelf, Some(HOME_SHELF_KEY_CONTEXT)),
        #[cfg(not(target_os = "android"))]
        KeyBinding::new("back", DismissSettings, Some("Browser")),
    ]);
}

#[cfg(test)]
mod tests {
    use super::BOOK_CLIPBOARD_KEY_CONTEXT;
    use gpui::{KeyBindingContextPredicate, KeyContext};

    #[test]
    fn book_clipboard_context_keeps_text_editing_and_other_surfaces_separate() {
        let predicate = KeyBindingContextPredicate::parse(BOOK_CLIPBOARD_KEY_CONTEXT).unwrap();
        let mut contexts = vec![KeyContext::parse("Browser").unwrap()];
        assert_eq!(predicate.depth_of(&contexts), None);
        contexts.push(KeyContext::parse("BrowseClipboard").unwrap());
        assert!(predicate.depth_of(&contexts).is_some());
        for child in ["Input", "PopupMenu", "Dialog"] {
            contexts.push(KeyContext::parse(child).unwrap());
            assert_eq!(predicate.depth_of(&contexts), None);
            contexts.pop();
        }
    }
}

#[cfg(target_os = "android")]
pub mod android_authentication;

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Mutex;

    pub(crate) static BACKEND: Mutex<()> = Mutex::new(());
}
