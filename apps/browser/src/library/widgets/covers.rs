//! Shared cover decoding, weak cache lookups, and eviction signals.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Weak};

use content_address::BookId;
use gpui::{App, BackgroundExecutor, RenderImage};
use gpui_image_eviction::trim_unused_images_after_transition;
use library_backend::{LibraryError};
use library_model::CardKey;
use uuid::Uuid;
use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

use super::cover_cache::CoverCache;

pub(crate) type LoadedCover = Arc<RenderImage>;

/// Book lookups are weak; the shared budgeted image cache retains the pixels.
pub(super) type BrowseCovers = CoverCache<(Uuid, CardKey)>;

impl gpui::Global for BrowseCovers {}

/// Published thumbnails end remembered absences, including for books with no
/// card on screen to hear about them.
pub(crate) fn forget_missing_covers(books: &HashSet<BookId>, cx: &mut App) {
    if books.is_empty() || !cx.has_global::<BrowseCovers>() {
        return;
    }
    let keys: HashSet<CardKey> = books.iter().map(|book| CardKey::from(*book)).collect();
    cx.global_mut::<BrowseCovers>().retain_missing(|(_, key)| !keys.contains(key));
}

#[derive(Default)]
pub(crate) struct CoversEvicted;

impl gpui::Global for CoversEvicted {}

pub(crate) fn evict_covers(cx: &mut App) {
    // Weak lookups do not retain pixels. Preserve them so other windows can
    // reuse their displayed images; only hidden views cancel their cover work.
    cx.set_global(CoversEvicted);
    cx.defer(|cx| {
        for handle in cx.windows() {
            let _ = handle.update(cx, |_, window, _| {
                trim_unused_images_after_transition(window);
            });
        }
    });
}

/// A decoded cover's width over its height, for boxing it at its own
/// proportions instead of the placeholder's.
pub(crate) fn cover_aspect_ratio(image: &RenderImage) -> f32 {
    let size = image.size(0);
    size.width.0.max(1) as f32 / size.height.0.max(1) as f32
}

/// Decode all browser cover sources on the worker executor, with one policy
/// for absent, failed and invalid images.
pub(crate) async fn load_cover_image(load: impl Future<Output = Result<Option<Vec<u8>>, LibraryError>>, executor: BackgroundExecutor) -> Result<Option<LoadedCover>, LibraryError> {
    match load.await? {
        Some(bytes) => executor.spawn(async move { loaded_cover_from_jpeg(bytes) }).await.map(Some).ok_or_else(|| LibraryError::from("cover is not a readable JPEG")),
        None => Ok(None),
    }
}

pub(crate) fn loaded_cover_from_jpeg(bytes: Vec<u8>) -> Option<LoadedCover> {
    if !bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return None;
    }
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes.as_slice()), options);
    let pixels = decoder.decode().ok()?;
    let (width, height) = decoder.dimensions()?;
    if width == 0 || height == 0 {
        return None;
    }
    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    let frame = image::Frame::new(image::RgbaImage::from_raw(width, height, pixels)?);
    Some(Arc::new(RenderImage::new(vec![frame])))
}

#[derive(Clone)]
pub(super) enum CoverState {
    Pending,
    Loaded(Weak<RenderImage>),
    Missing,
    Unavailable,
}

impl CoverState {
    pub(super) fn loaded(&self) -> Option<LoadedCover> {
        match self {
            Self::Loaded(image) => image.upgrade(),
            Self::Pending | Self::Missing | Self::Unavailable => None,
        }
    }
}
