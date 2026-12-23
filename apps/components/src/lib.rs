//! Shared presentation primitives for the GPUI desktop interface.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use reader::annotation_editor;
pub use annotation_editor::{ANNOTATION_EDITOR_WIDTH_REM, annotation_alias_input_row, annotation_editor_passage, annotation_note_input, recurring_scope_label};

pub mod account;
pub mod assets;
pub mod audiobook;
pub mod book;
pub use book::overlay as book_overlay;
use book::transfer_error as book_transfer_error;
pub use browser::profile as browse_profile;
pub mod browser;
pub use browser::downloads as browser_download;
pub use browser::start as browser_start;
pub mod standard;
pub use standard::{button, buttons, layout, menu_items, modal, responsive, scroll, searchable_picker, settings_choice, settings_stepper, tokens, trail};
pub use book::contents;
mod errors;
use browser::folder_picker;
mod fonts;
mod languages;
mod navigation;
pub use languages::{LANGUAGES, translation_languages};
pub use navigation::{Back, BackOrigin, clear_search_input, dismiss_back_overlay};
#[cfg(all(feature = "graph", not(feature = "kobo")))]
pub mod graph;
#[cfg(feature = "canvas")]
pub mod infinite_canvas;
pub mod keyboard;
pub use keyboard::settings as keyboard_settings;
use keyboard::shortcut_editor as keyboard_shortcut_editor;
pub mod library;
mod paginator;
pub use paginator::*;
pub use audiobook::player_dock;
pub mod reader;
use reader::reading_ruler;
pub mod swipe;
pub mod theme;
pub use theme::picker as theme_picker;
mod touchpad;
pub use browser::trash;

pub use account::*;
pub use assets::*;
pub use audiobook::*;
pub use book_overlay::*;
pub use book_transfer_error::book_transfer_error_message;
pub use browser::*;
pub use browser_download::*;
pub use browser_start::*;
pub use button::*;
pub use buttons::*;
pub use contents::*;
pub use errors::{AccountAction, authentication_error, notify_error, user_facing_error};
pub use folder_picker::*;
pub use fonts::{
    width_in_ch,
    BundledFontLoader, BundledFontRequest, CJK_FONT_FAMILY, FontCatalog, FontPicker, FontPickerEvent, SystemFontFamilies, bundled_font_loader, configured_ui_font_name, ensure_bundled_font, ensure_cjk_fonts, ensure_text_fonts,
    equal_choice_group_width, interface_label_width, register_fonts, register_interface_fonts,
};
#[cfg(all(feature = "graph", not(feature = "kobo")))]
pub use graph::*;
#[cfg(feature = "canvas")]
pub use infinite_canvas::*;
pub use keyboard::*;
pub use keyboard_settings::*;
pub use keyboard_shortcut_editor::*;
pub use layout::*;
pub use library::*;
pub use menu_items::*;
pub use modal::*;
pub use operation_failure::{Classified, Failure};
pub use player_dock::*;
pub use reader::*;
pub use reading_ruler::{ReadingRulerState, reading_ruler_controls};
pub use responsive::*;
pub use scroll::*;
pub use searchable_picker::{PickerPopoverOptions, SearchablePicker};
pub use settings_choice::*;
pub use settings_stepper::*;
pub use swipe::*;
pub use theme::*;
pub use theme_picker::*;
pub use tokens::*;
pub use touchpad::TouchpadNavigation;
pub use trail::*;
pub use trash::*;
pub use ui_text::path_label;
#[cfg(feature = "kobo")]
pub mod kobo;

#[cfg(target_os = "android")]
pub use fonts::configure_bundled_font_source;
#[cfg(target_arch = "wasm32")]
pub use fonts::{InterfaceFontFace, interface_font_faces};

mod image_save;
pub use image_save::{image_copying_available, image_saving_available, save_image};

use library::labels as library_labels;
pub use library_labels::{browse_book_sort_label, browse_chip_sort_label, browse_location_label, library_file_type_label};
