//! GPUI reader surfaces embedded by the application shell.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use app_preferences::ReaderPreferencePatch;

mod comic;
mod epub;
mod narration;
mod pdf;
mod preparation;
mod settings;
mod shell;
mod windows;

type CloseReader = std::rc::Rc<dyn Fn(&mut gpui::Window, &mut gpui::App)>;

pub use app_preferences::PdfZoomMode;
pub use app_preferences::{ReaderFontFamily, ReaderTextAlignment};
pub use audiobook_player::{ActiveAudiobook, AudiobookDock, DockAction, PlaybackSession};
pub use gpui::SystemFontsLoading;
pub use narration::{NarrationLanguage, NarrationPreferences, NarrationVoice};
pub use preparation::{PreparedBook, PreparedReader, ReaderOpenError, ReaderPreparation, configure};
pub use settings::{CjkFontChoice, ReaderPreferences, SaveReaderSettings};
pub use shell::reader::ReaderView;

fn save_audiobook_speed(speed: f64, cx: &mut gpui::App) {
    settings::ReaderSettings::update(cx, |preferences| preferences.apply_preference(ReaderPreferencePatch::AudiobookSpeed(speed)));
}

pub fn open_audiobook(locator: library_model::BookLocator, library: library_backend::LibraryClient, resolved: library_backend::AudiobookBook, initial_position: Option<u64>, cx: &mut gpui::App) -> gpui::Entity<PlaybackSession> {
    use gpui::AppContext;
    let speed = settings::ReaderSettings::preferences(cx).synchronized.audiobook_speed();
    cx.new(|cx| PlaybackSession::open(locator, library, resolved, initial_position, speed, save_audiobook_speed, cx))
}

pub fn restore_audiobook(record: &ActiveAudiobook, library: library_backend::LibraryClient, cx: &mut gpui::App) -> gpui::Entity<PlaybackSession> {
    use gpui::AppContext;
    cx.new(|cx| PlaybackSession::restore(record, library, save_audiobook_speed, cx))
}

pub use ui_components::Back as CloseSearch;

// Other action names remain stable for application menus.
gpui::actions!(
    bokheim_reader,
    [
        NavigateBack,
        NavigateForward,
        PreviousPage,
        NextPage,
        PreviousLine,
        NextLine,
        PreviousSection,
        NextSection,
        ToggleSidebar,
        ToggleToc,
        RevealReaderChrome,
        ToggleNotes,
        FocusReaderSearch,
        ToggleSearch,
        OpenReaderSettings,
        IncreaseFont,
        DecreaseFont,
        IncreaseScale,
        DecreaseScale,
        IncreaseColumnWidth,
        DecreaseColumnWidth,
        ToggleFullscreen,
        ReturnToLibrary,
    ]
);

pub fn bind_keys(cx: &mut gpui::App) {
    shell::input::bind_reader_keys(cx);
    epub::render::bind_keys(cx);
    shell::input::bind_document_keys(cx, "PdfReaderDocument");
    shell::input::bind_document_keys(cx, "ComicReaderDocument");
}

#[cfg(not(target_arch = "wasm32"))]
pub use html_view_gpui::configure_font_cache;
