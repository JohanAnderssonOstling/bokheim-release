//! EPUB document rendering and navigation.

pub(crate) mod font_picker;
pub(crate) mod render;
pub(crate) mod settings;
pub(crate) mod state;
pub(crate) mod toc;
#[cfg(all(test, feature = "native-tts", not(any(feature = "kobo", target_arch = "wasm32"))))]
mod tts;

use crate::shell::lookups::dictionary::WordClick;
use fixed_page::PageGestures;
use gpui::{Bounds, Entity, Image, Pixels};
use html::style::ReaderStyleOverrides;
use html_pipeline_tools::BookSource;
use html_view_gpui::{HtmlPageSnapshot, HtmlView};
use skrift_column_paginator::ReadingPosition;
use std::sync::Arc;
use ui_components::PageTurn;
use web_time::Instant;

/// A larger image source being fetched for the image viewer.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum ImageLoad {
    #[default]
    Idle,
    /// Loading without a panel; most loads finish before it would appear.
    Pending,
    /// Slow to load: the viewer shows a loading panel until the image arrives.
    Loading,
    /// The reader closed the viewer or left the page; the image is discarded
    /// on arrival.
    Dismissed,
}

/// How long an image may load before the viewer shows its loading panel.
pub(crate) const IMAGE_LOADING_DELAY: std::time::Duration = std::time::Duration::from_millis(300);

pub(crate) enum DocumentNavigation {
    Link(String),
    BeginJump(String),
    Settled(String),
    History(bool),
}

pub(crate) struct EpubDocument {
    pub(crate) document_title: String,
    pub(crate) renderer: Entity<HtmlView>,
    pub(crate) applied_palette: Option<ui_components::theme::SelectedPalette>,
    pub(crate) applied_font_size: Option<f32>,
    pub(crate) applied_scale: Option<f64>,
    pub(crate) applied_style_overrides: Option<ReaderStyleOverrides>,
    pub(crate) last_column_viewport_plan: Option<(gpui::EntityId, f64, f64, u8, f64)>,
    pub(crate) gestures: PageGestures,
    pub(crate) swipe_preview: ui_components::SwipePreview,
    pub(crate) page_turn: Option<PageTurn<HtmlPageSnapshot>>,
    pub(crate) last_wheel_turn: Option<Instant>,
    pub(crate) page_bounds: Option<Bounds<Pixels>>,
    pub(crate) font_picker: Entity<font_picker::FontPicker>,
    pub(crate) book: Arc<BookSource>,
    pub(crate) cjk_sample: Option<&'static str>,
    pub(crate) reading_position: Option<ReadingPosition>,
    pub(crate) document_history: Option<(bool, bool)>,
    pub(crate) touch_selection: render::touch_selection::TouchSelectionState,
    pub(crate) word_click: WordClick,
    pub(crate) footnote: Option<(skrift_column_paginator::FootnotePreview, html_view_gpui::PreparedNote)>,
    pub(crate) image_preview: Option<Arc<Image>>,
    pub(crate) image_load: ImageLoad,
    pub(crate) image_backdrop: Option<HtmlPageSnapshot>,
    pub(crate) save_opened_image: bool,
    /// The font scale of a pinch in progress, applied when it ends.
    pub(crate) pinch_scale: Option<f32>,
    #[cfg(feature = "image-zoom")]
    pub(crate) image_canvas: Entity<ui_components::InfiniteCanvas>,
}

impl EpubDocument {
    pub(crate) fn set_document_history(&mut self, availability: (bool, bool)) -> bool {
        self.document_history.replace(availability) != Some(availability)
    }

    pub(crate) fn reset_view_state(&mut self) {
        self.reading_position = None;
        self.reset_selection_interaction();
        self.gestures = Default::default();
        self.clear_navigation_overlays();
        self.image_backdrop = None;
        self.save_opened_image = false;
        self.last_column_viewport_plan = None;
    }

    pub(crate) fn reset_selection_interaction(&mut self) {
        self.touch_selection = Default::default();
        self.word_click = Default::default();
    }

    pub(crate) fn clear_navigation_overlays(&mut self) {
        self.footnote = None;
        self.close_image();
        self.cancel_page_transition();
    }

    pub(crate) fn dismiss_overlay(&mut self) -> bool {
        self.close_image() || self.footnote.take().is_some()
    }

    /// Closes the image viewer, including one still loading. Returns whether
    /// it was open.
    pub(crate) fn close_image(&mut self) -> bool {
        let shown = self.image_load == ImageLoad::Loading;
        if matches!(self.image_load, ImageLoad::Pending | ImageLoad::Loading) {
            self.image_load = ImageLoad::Dismissed;
        }
        self.image_preview.take().is_some() || shown
    }

    /// A new press, key or scroll supersedes an image still loading without
    /// its panel: the reader has moved on, so the image is discarded.
    pub(crate) fn cancel_pending_image(&mut self) {
        if self.image_load == ImageLoad::Pending {
            self.image_load = ImageLoad::Dismissed;
        }
    }

    /// Whether the image viewer is showing an image or its loading panel.
    pub(crate) fn image_viewer_open(&self) -> bool {
        self.image_preview.is_some() || self.image_load == ImageLoad::Loading
    }

    pub(crate) fn cancel_page_transition(&mut self) {
        self.page_turn = None;
        self.swipe_preview.clear();
    }

    pub(crate) fn progress_fraction(&self) -> f32 {
        self.reading_position.as_ref().map_or(0.0, |position| position.fraction)
    }
}
