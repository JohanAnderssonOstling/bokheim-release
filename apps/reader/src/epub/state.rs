use crate::epub::EpubDocument;
use crate::preparation::PreparedText;
use crate::settings::{ReaderSettings, library_interaction_palette, library_link_foreground, library_paint_palette, library_theme_adaptation};
use crate::shell::reader::ReaderView;
use gpui::prelude::*;
use gpui::{App, Context, Entity, Window};
use html_pipeline_tools::BookSource;
use html_view_gpui::HtmlView;
use library_model::BookLocator;
use skrift_column_paginator::{RendererCommand, RendererInitialConfig};
use std::sync::Arc;

mod appearance;

pub(crate) fn renderer_initial_config(window: &Window, cx: &App) -> RendererInitialConfig {
    renderer_config(window, !ReaderSettings::preferences(cx).chrome_hidden && ReaderSettings::preferences(cx).sidebar_open, cx)
}

fn renderer_config(window: &Window, sidebar_visible: bool, cx: &App) -> RendererInitialConfig {
    let preferences = ReaderSettings::preferences(cx);
    let (_, _, available_width) = EpubDocument::horizontal_layout(window, cx, sidebar_visible);
    // Prepare at the width the first render will use, so installing the
    // document does not immediately lay it out a second time.
    let (column_count, column_width) = EpubDocument::column_layout(f64::from(available_width), cx);
    RendererInitialConfig {
        font_size: preferences.synchronized.font_size_px(),
        column_width,
        scale: preferences.synchronized.zoom(),
        max_column_count: Some(column_count),
        style_overrides: preferences.style_overrides(Some(library_theme_adaptation(cx)), library_link_foreground(cx)),
        paint_palette: library_paint_palette(cx),
        interaction_palette: library_interaction_palette(cx),
        ..Default::default()
    }
}

impl EpubDocument {
    pub(crate) fn new(title: &str, book: Arc<BookSource>, cjk_sample: Option<&'static str>, renderer: Entity<HtmlView>, window: &mut Window, cx: &mut App) -> Self {
        let font_picker = cx.new(|cx| super::font_picker::FontPicker::new(window, cx));

        #[cfg(feature = "image-zoom")]
        // The image viewer sets the upper limit from each image's size.
        let image_canvas = cx.new(|_| ui_components::InfiniteCanvas::new(1.0, 2.0));
        renderer.update(cx, |view, _| view.set_wheel_scroll_enabled(false));
        Self {
            document_title: title.to_owned(),
            renderer,
            applied_palette: None,
            applied_font_size: None,
            applied_scale: None,
            applied_style_overrides: None,
            last_column_viewport_plan: None,
            gestures: Default::default(),
            swipe_preview: ui_components::SwipePreview::default(),
            page_turn: None,
            last_wheel_turn: None,
            page_bounds: None,
            font_picker,
            book,
            cjk_sample,
            reading_position: None,
            document_history: None,
            touch_selection: Default::default(),
            word_click: Default::default(),
            footnote: None,
            image_preview: None,
            image_load: Default::default(),
            image_backdrop: None,
            save_opened_image: false,
            pinch_scale: None,
            #[cfg(feature = "image-zoom")]
            image_canvas,
        }
    }
}

impl ReaderView {
    /// Standalone articles share the reader and native caches across navigation.
    pub(crate) fn replace_document(&mut self, locator: BookLocator, title: String, prepared: PreparedText, window: &mut Window, cx: &mut Context<Self>) -> Result<PreparedText, html::Error> {
        let PreparedText { book, cjk_sample, renderer: preparation, .. } = prepared;
        if self.document.is_durable() || !book.is_transient() {
            return Err("document replacement requires a standalone reader".into());
        }
        let renderer = &self.document.epub().renderer;
        let previous = renderer.update(cx, |view, cx| view.replace_document(preparation, cx))?;
        #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
        {
            self.close_tts_dock(cx);
            self.tts = Self::document_narration(book.languages(), cx);
        }
        let previous = PreparedText { book: self.document.epub().book.clone(), cjk_sample: self.document.epub().cjk_sample, renderer: previous, search_hit: None };
        self.locator = locator;
        self.title = title.clone();
        self.document.epub_mut().document_title = title;
        self.document.epub_mut().book = book;
        self.document.epub_mut().cjk_sample = cjk_sample;
        self.reset_replaced_document_ui(window, cx);
        self.toc.cfi = self.document.epub().book.cfi.clone();
        self.document.epub().install_progress_weights(cx);
        self.load_table_of_contents(cx);
        self.focus_document(window, cx);
        cx.notify();
        Ok(previous)
    }
}

impl EpubDocument {
    pub(crate) fn document_config(&self, window: &Window, sidebar_visible: bool, cx: &App) -> RendererInitialConfig {
        let mut config = renderer_config(window, sidebar_visible, cx);
        ReaderSettings::preferences(cx).apply_cjk_font(&mut config.style_overrides, self.cjk_sample);
        config
    }

    /// Installs weights obtained from container metadata. For EPUB these are
    /// uncompressed ZIP entry sizes, so progress is available without opening
    /// and parsing every chapter. The renderer command retains its historical
    /// name, but consumes generic relative weights.
    pub(crate) fn install_progress_weights(&self, cx: &mut App) {
        let weights = self.book.document_weights().to_vec();
        self.renderer.update(cx, |renderer, cx| renderer.apply(RendererCommand::SetDocumentTextLengths(weights), cx));
    }
}
