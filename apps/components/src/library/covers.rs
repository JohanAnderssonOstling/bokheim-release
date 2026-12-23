use super::book_card::{book_cover_badge_plate, cover_badge_fill};
use crate::{BOOK_COVER_BADGE_INSET, BOOK_COVER_PROGRESS_HEIGHT, BOOK_COVER_PROGRESS_SCRIM_HEIGHT, BrowserTheme, DOWNLOAD_ICON_SIZE_REM};
use gpui::prelude::*;
use gpui::{AnyElement, Bounds, BoxShadow, Div, ElementId, ImageSource, ObjectFit, Pixels, RenderImage, SharedString, Window, black, canvas, div, fill, img, linear_color_stop, linear_gradient, point, px, rems, size, transparent_black};
use gpui_component::{Icon, IconName, box_shadow};
use library_model::{FINISHED_PROGRESS_THRESHOLD, LibraryFileTypeFilter};
use std::sync::Arc;

/// `aspect_ratio` is the cover's own width-over-height once its art is
/// decoded, so the box takes the real cover's proportions instead of every
/// book being forced into the same frame. Callers without a decoded image yet
/// pass `BOOK_COVER_ASPECT_RATIO` as a placeholder.
pub fn book_cover(aspect_ratio: f32) -> Div {
    div().relative().w_full().min_w_0().aspect_ratio(aspect_ratio)
}

pub fn book_cover_frame(theme: BrowserTheme, aspect_ratio: f32) -> Div {
    book_cover(aspect_ratio).cursor_pointer().hover(move |style| style.bg(theme.hover))
}

/// A close contact shadow under a soft lift, lifting covers off the page —
/// pale ones especially. It stays within the card's padding, which the
/// paginator clips.
pub(super) fn book_cover_shadow(theme: BrowserTheme) -> Vec<BoxShadow> {
    let strength = theme.shadow.a * if theme.page_bg.l < 0.5 { 1.6 } else { 0.6 };
    let shade = |alpha: f32| {
        let mut color = black();
        color.a = alpha;
        color
    };
    vec![box_shadow(px(0.0), px(1.0), px(2.0), px(0.0), shade(strength)), box_shadow(px(0.0), px(2.0), px(6.0), px(0.0), shade(strength * 0.8))]
}

/// Marks a cover with its format: a book for ebooks, a document for PDFs and
/// headphones for audiobooks.
pub fn book_cover_format_badge(format: LibraryFileTypeFilter, theme: BrowserTheme) -> Div {
    let icon = match format {
        LibraryFileTypeFilter::Audiobook => Icon::new(crate::Headphones),
        LibraryFileTypeFilter::Pdf => Icon::new(IconName::File),
        LibraryFileTypeFilter::Book | LibraryFileTypeFilter::All => Icon::new(IconName::BookOpen),
    };
    book_cover_badge_plate(theme).absolute().left(px(BOOK_COVER_BADGE_INSET)).bottom(px(BOOK_COVER_BADGE_INSET)).child(icon.size(rems(DOWNLOAD_ICON_SIZE_REM)))
}

/// Cover art scaled to fit its frame without cropping.
pub fn book_cover_image(id: impl Into<SharedString>, source: impl Into<ImageSource>, opacity: f32) -> AnyElement {
    cover_with_art(div().relative().size_full(), source.into(), opacity).id(ElementId::from(id.into())).into_any_element()
}

/// Loaded library cover with optional reading-progress controls.
pub fn book_cover_with_image(image: Arc<RenderImage>, aspect_ratio: f32, opacity: f32, progress: Option<f32>, theme: BrowserTheme) -> Div {
    cover_with_art(book_cover(aspect_ratio).cursor_pointer().shadow(book_cover_shadow(theme)), image.into(), opacity).children(progress.and_then(|progress| book_cover_progress(progress, theme)))
}

fn cover_with_art(frame: Div, source: ImageSource, opacity: f32) -> Div {
    let retained = match &source {
        ImageSource::Render(image) => Some(image.clone()),
        _ => None,
    };
    frame.child(img(source).size_full().object_fit(ObjectFit::Contain).opacity(opacity)).when(cfg!(feature = "kobo"), |frame| {
        frame.child(div().absolute().inset_0().border_1().border_color(black().opacity(0.25)))
    }).children(retained.map(|image| {
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                // Keep visible pixels alive when the browse cache evicts them.
                if bounds.intersects(&window.content_mask().bounds) {
                    window.with_global_id("visible-cover-pixels".into(), |id, window| {
                        window.with_element_state(id, |_: Option<Arc<RenderImage>>, _| ((), image));
                    });
                }
            },
        )
        .absolute()
        .inset_0()
        .size_full()
    }))
}

fn paint_cover_progress(bounds: Bounds<Pixels>, fraction: f32, theme: BrowserTheme, window: &mut Window) {
    let scrim = Bounds::new(point(bounds.left(), bounds.bottom() - px(BOOK_COVER_PROGRESS_SCRIM_HEIGHT)), size(bounds.size.width, px(BOOK_COVER_PROGRESS_SCRIM_HEIGHT)));
    if !cfg!(feature = "kobo") {
        window.paint_quad(fill(scrim, linear_gradient(0.0, linear_color_stop(black().opacity(0.6), 0.0), linear_color_stop(transparent_black(), 1.0))));
    }
    let track = Bounds::new(point(bounds.left(), bounds.bottom() - px(BOOK_COVER_PROGRESS_HEIGHT)), size(bounds.size.width, px(BOOK_COVER_PROGRESS_HEIGHT)));
    if cfg!(feature = "kobo") {
        window.paint_quad(fill(track, theme.page_bg));
    }
    window.paint_quad(fill(Bounds::new(track.origin, size(track.size.width * fraction, track.size.height)), theme.accent));
}

/// The reader's place on the cover: a checkmark when finished, otherwise a
/// progress bar along the bottom edge after reading has started.
///
/// The bar's scrim keeps it legible over artwork. E-ink uses a page-coloured
/// track because its black accent would disappear into the scrim.
pub fn book_cover_progress(progress: f32, theme: BrowserTheme) -> Option<AnyElement> {
    if progress >= FINISHED_PROGRESS_THRESHOLD {
        return Some(
            book_cover_badge_plate(theme)
                .absolute()
                .right(px(BOOK_COVER_BADGE_INSET))
                .bottom(px(BOOK_COVER_BADGE_INSET))
                .border_color(theme.accent)
                .bg(cover_badge_fill(theme.accent))
                .text_color(theme.accent_text)
                .child(Icon::new(IconName::Check).size(rems(DOWNLOAD_ICON_SIZE_REM)))
                .into_any_element(),
        );
    }
    let fraction = (progress / 100.0).clamp(0.0, 1.0);
    if fraction <= 0.0 {
        return None;
    }
    Some(canvas(|_, _, _| (), move |bounds, _, window, _| paint_cover_progress(bounds, fraction, theme, window)).absolute().inset_0().size_full().into_any_element())
}
