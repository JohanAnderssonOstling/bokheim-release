//! EPUB annotation, footnote, and image overlays.

use crate::epub::{EpubDocument, ImageLoad};
use crate::shell::reader::ReaderView;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, Image, ImageFormat, IntoElement, Window};
use gpui_component::IconName;
use image::RgbaImage;
use skrift_column_paginator::OpenedImage;
use std::sync::Arc;
use ui_components as components;
use ui_text::text;

impl EpubDocument {
    /// Notes that a larger image source is loading, unless the image is only
    /// being saved. Returns whether a loading panel may follow.
    pub(crate) fn begin_image_load(&mut self) -> bool {
        if self.save_opened_image {
            return false;
        }
        self.image_load = ImageLoad::Pending;
        true
    }

    /// Shows the loading panel for a load still running after
    /// `IMAGE_LOADING_DELAY`. Returns whether it appeared.
    pub(crate) fn show_image_loading(&mut self, cx: &mut App) -> bool {
        if self.image_load != ImageLoad::Pending {
            return false;
        }
        self.image_backdrop = self.renderer.update(cx, |view, _| view.page_snapshot());
        self.image_preview = None;
        self.image_load = ImageLoad::Loading;
        true
    }

    pub(crate) fn open_image(&mut self, image: &OpenedImage, window: &mut Window, cx: &mut App) {
        if std::mem::take(&mut self.image_load) == ImageLoad::Dismissed {
            return;
        }
        let save_image = std::mem::take(&mut self.save_opened_image);
        let image = match image {
            OpenedImage::Raster { width, height, rgba } => {
                let Some(buffer) = RgbaImage::from_raw(*width as u32, *height as u32, rgba.clone()) else { return };
                let Ok(image) = Image::from_rgba(&buffer) else { return };
                image
            }
            OpenedImage::Svg { bytes } => Image::from_bytes(ImageFormat::Svg, bytes.clone()),
            OpenedImage::Encoded { bytes } => {
                // URIs need not name the format (queries, extensionless paths);
                // raster formats have signatures, and the remaining one is SVG.
                let format = match image::guess_format(bytes) {
                    Ok(image::ImageFormat::Png) => ImageFormat::Png,
                    Ok(image::ImageFormat::Jpeg) => ImageFormat::Jpeg,
                    Ok(image::ImageFormat::WebP) => ImageFormat::Webp,
                    Ok(image::ImageFormat::Gif) => ImageFormat::Gif,
                    Ok(image::ImageFormat::Bmp) => ImageFormat::Bmp,
                    Ok(image::ImageFormat::Tiff) => ImageFormat::Tiff,
                    Ok(image::ImageFormat::Ico) => ImageFormat::Ico,
                    Ok(image::ImageFormat::Pnm) => ImageFormat::Pnm,
                    _ => ImageFormat::Svg,
                };
                Image::from_bytes(format, bytes.clone())
            }
        };
        if save_image {
            ui_components::save_image(Arc::new(image), window, cx);
            return;
        }
        self.image_backdrop = self.renderer.update(cx, |view, _| view.page_snapshot());
        #[cfg(feature = "image-zoom")]
        self.image_canvas.update(cx, |canvas, _| canvas.camera = Default::default());
        self.image_preview = Some(Arc::new(image));
    }

    pub(crate) fn render_footnote(&self, cx: &mut Context<ReaderView>) -> Option<AnyElement> {
        let (_, prepared) = self.footnote.clone()?;
        let theme = components::browser_theme(cx);
        let panel = components::reader_footnote_panel(theme).child(components::section_title(text!(reader::footnote))).child(html_view_gpui::HtmlNoteElement::new(self.renderer.clone(), prepared));
        Some(
            panel
                .child(components::action_row().child(components::action_button("reader-footnote-open", text!(reader::go_to_note)).icon(IconName::ArrowRight).on_click(cx.listener(|this, _, _, cx| this.navigate_from_footnote(cx)))).child(
                    components::action_button("reader-footnote-close", text!(common::close)).icon(IconName::Close).on_click(cx.listener(|this, _, _, cx| {
                        this.document.epub_mut().footnote = None;
                        cx.notify();
                    })),
                ))
                .into_any_element(),
        )
    }

    pub(crate) fn render_image_preview(&self, entity: &Entity<ReaderView>, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        let close_image = entity.clone();
        let close = move |_: &mut Window, cx: &mut App| {
            close_image.update(cx, |this, cx| {
                this.document.epub_mut().close_image();
                cx.notify();
            })
        };
        let Some(image) = self.image_preview.clone() else {
            return (self.image_load == ImageLoad::Loading).then(|| components::ReaderImageLoading::new(close).into_any_element());
        };
        let theme = self.applied_style_overrides.as_ref().and_then(|overrides| overrides.theme);
        let cache = window.use_keyed_state("reader-image-colors", cx, |_, _| (image.id, None, image.clone()));
        let display_image = cache.update(cx, |cached, _| {
            if cached.0 != image.id || cached.1 != theme {
                let display = theme.and_then(|theme| html_view_gpui::adapt_reader_image(&image, theme)).map(Arc::new).unwrap_or_else(|| image.clone());
                *cached = (image.id, theme, display);
            }
            cached.2.clone()
        });
        let popup = components::ReaderImagePopup::new(image, window.safe_viewport_bounds().size).display_image(display_image);
        #[cfg(feature = "image-zoom")]
        let popup = popup.with_canvas(self.image_canvas.clone());
        Some(popup.on_dismiss(close).into_any_element())
    }
}
