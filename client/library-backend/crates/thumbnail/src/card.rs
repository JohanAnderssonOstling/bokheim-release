//! Card-only crop and stretch, applied once while generating JPEG assets.
use super::{encode_jpeg, validate_cover_image_dimensions, ThumbnailResult, THUMBNAIL_WIDTH};
use fast_image_resize::images::{TypedImage, TypedImageRef};
use fast_image_resize::pixels::U8x3;
use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::RgbImage;
use thumbnail_contract::COVER_TARGET_HEIGHT_RATIO as CARD_TARGET_HEIGHT_RATIO;

/// Crops the sides of short covers and the top and bottom of tall ones.
const CARD_MAX_CROP: f64 = 0.07;
/// The same limit bounds stretching short covers and compressing tall ones.
const CARD_MAX_VERTICAL_STRETCH: f64 = 0.20;

/// Source crop in pixels and height of the stored JPEG, which is always
/// `THUMBNAIL_WIDTH` wide.
struct CardGeometry {
    left: f64,
    top: f64,
    source_width: f64,
    source_height: f64,
    output_height: u32,
}

fn card_geometry(source_width: u32, source_height: u32) -> CardGeometry {
    let width = f64::from(THUMBNAIL_WIDTH);
    let (original_width, original_height) = (f64::from(source_width), f64::from(source_height));
    let ratio = original_height / original_width;
    let mut crop_width = original_width;
    let mut crop_height = original_height;
    let mut output_ratio = ratio;
    if ratio > CARD_TARGET_HEIGHT_RATIO {
        // Tall covers mirror short ones: split mild corrections between
        // cropping the top and bottom and vertical compression.
        let correction = CARD_TARGET_HEIGHT_RATIO / ratio;
        let compression = correction.sqrt().max(1.0 - CARD_MAX_VERTICAL_STRETCH);
        let crop = (1.0 - correction / compression).clamp(0.0, CARD_MAX_CROP);
        // If cropping reaches its budget, use the remaining compression
        // allowance to reach the target when possible.
        let compression = (correction / (1.0 - crop)).max(1.0 - CARD_MAX_VERTICAL_STRETCH);
        crop_height *= 1.0 - crop;
        output_ratio = (ratio * compression * (1.0 - crop)).max(CARD_TARGET_HEIGHT_RATIO);
    } else if ratio < CARD_TARGET_HEIGHT_RATIO {
        // Short covers of every shape share the bounded adjustment. Split
        // mild corrections between crop and vertical stretch.
        let correction = CARD_TARGET_HEIGHT_RATIO / ratio;
        let stretch = correction.sqrt().min(1.0 + CARD_MAX_VERTICAL_STRETCH);
        let crop = (1.0 - stretch / correction).clamp(0.0, CARD_MAX_CROP);
        // If cropping reaches its budget, use the remaining stretch allowance
        // to reach the target when possible instead of stopping unnecessarily.
        let stretch = (correction * (1.0 - crop)).min(1.0 + CARD_MAX_VERTICAL_STRETCH);
        crop_width *= 1.0 - crop;
        output_ratio = (ratio * stretch / (1.0 - crop)).min(CARD_TARGET_HEIGHT_RATIO);
    }
    let mut output_height = (width * output_ratio).round().max(1.0) as u32;
    if ratio < CARD_TARGET_HEIGHT_RATIO {
        // Integer rounding must not push the actual vertical stretch over 20%.
        let max_height = (width * original_height * (1.0 + CARD_MAX_VERTICAL_STRETCH) / crop_width).floor().max(1.0) as u32;
        output_height = output_height.min(max_height);
    } else if ratio > CARD_TARGET_HEIGHT_RATIO {
        // Nor may it push the actual vertical compression over 20%.
        let min_height = (width * crop_height * (1.0 - CARD_MAX_VERTICAL_STRETCH) / original_width).ceil() as u32;
        output_height = output_height.max(min_height);
    }
    CardGeometry { left: (original_width - crop_width) / 2.0, top: (original_height - crop_height) / 2.0, source_width: crop_width, source_height: crop_height, output_height }
}

pub(super) fn encode_card(decoded: &RgbImage) -> ThumbnailResult<Vec<u8>> {
    let geometry = card_geometry(decoded.width(), decoded.height());
    // A very tall strip keeps a very tall card; refuse one past the pixel bound.
    validate_cover_image_dimensions(THUMBNAIL_WIDTH, geometry.output_height)?;
    let source = TypedImageRef::<U8x3>::from_buffer(decoded.width(), decoded.height(), decoded.as_raw())?;
    let mut destination = RgbImage::new(THUMBNAIL_WIDTH, geometry.output_height);
    let mut destination_view = TypedImage::<U8x3>::from_buffer(THUMBNAIL_WIDTH, geometry.output_height, destination.as_mut())?;
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Hamming)).crop(geometry.left, geometry.top, geometry.source_width, geometry.source_height);
    Resizer::new().resize_typed(&source, &mut destination_view, Some(&options))?;
    encode_jpeg(destination.as_raw(), THUMBNAIL_WIDTH, geometry.output_height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn square_and_portrait_crops_and_stretch_stay_within_budgets_at_the_stored_size() {
        let width = THUMBNAIL_WIDTH;
        for height in 240..450 {
            let geometry = card_geometry(300, height);
            let crop = 1.0 - geometry.source_width / 300.0;
            let stretch = f64::from(geometry.output_height) * geometry.source_width / (f64::from(width) * f64::from(height));
            assert!((0.0..=0.07 + 1e-12).contains(&crop), "{crop}");
            assert!(stretch >= 1.0 - 1.0 / f64::from(width) && stretch <= 1.20 + 1e-12, "{stretch}");
            assert!(f64::from(geometry.output_height) / f64::from(width) <= 1.5);
            assert_eq!(geometry.top, 0.0);
            assert!((geometry.left * 2.0 + geometry.source_width - 300.0).abs() < 1e-9);
        }
    }

    #[test]
    fn square_and_landscape_covers_both_receive_the_bounded_adjustment() {
        let square = card_geometry(600, 600);
        assert_eq!(square.output_height, 387);
        assert_eq!(square.source_width, 558.0);
        assert_eq!(square.left, 21.0);
        let landscape = card_geometry(600, 480);
        assert_eq!(landscape.output_height, 309);
        assert_eq!(landscape.source_width, 558.0);
        assert_eq!(landscape.left, 21.0);
        assert_eq!(landscape.top, 0.0);
    }

    #[test]
    fn tall_cover_clips_centered_top_and_bottom_in_the_generated_jpeg() {
        let source = RgbImage::from_fn(300, 600, |_, y| if (60..540).contains(&y) { Rgb([20, 160, 30]) } else { Rgb([220, 10, 20]) });
        let geometry = card_geometry(300, 600);
        assert!((geometry.top - 21.0).abs() < 1e-9);
        assert!((geometry.source_height - 558.0).abs() < 1e-9);
        let jpeg = encode_card(&source).unwrap();
        let card = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert_eq!(card.dimensions(), (300, 450));
        for y in [60, 225, 390] {
            assert!(card.get_pixel(150, y).0[1] > 140, "uncropped band at {y}");
        }
        assert!(card.get_pixel(150, 0).0[0] > 200, "compression should retain artwork beyond the former crop");
    }

    #[test]
    fn tall_cover_compression_stays_bounded_and_reduces_vertical_cropping() {
        let width = THUMBNAIL_WIDTH;
        for height in [966, 1020, 1080, 1200, 1300, 1800] {
            let geometry = card_geometry(600, height);
            let scale = f64::from(geometry.output_height) * geometry.source_width / (f64::from(width) * geometry.source_height);
            assert!((0.80 - 1e-12..=1.0).contains(&scale));
            assert!(geometry.source_height >= f64::from(height) * 0.93 - 1e-9 && geometry.source_height <= f64::from(height));
            assert!((geometry.top * 2.0 + geometry.source_height - f64::from(height)).abs() < 1e-9);
            assert!(geometry.output_height * 2 >= width * 3);
        }
    }

    #[test]
    fn stored_cover_has_the_card_adjustment() {
        let source = RgbImage::from_fn(600, 900, |x, _| if !(5..595).contains(&x) { Rgb([220, 10, 20]) } else { Rgb([20, 160, 30]) });
        let versions = crate::thumbnail_from_image(&source).unwrap();
        let card = image::load_from_memory(&versions).unwrap().to_rgb8();
        assert_eq!(card.dimensions(), (300, 450));
        assert!(card.get_pixel(3, 225).0[1] > 140);
    }

    #[test]
    fn capped_cropping_uses_available_stretch_to_reach_target() {
        let geometry = card_geometry(300, 375);
        assert_eq!(geometry.output_height, 450);
        assert_eq!(geometry.source_width, 279.0);
        let stretch = f64::from(geometry.output_height) * geometry.source_width / (300.0 * 375.0);
        assert!((stretch - 1.116).abs() < 1e-12);
        let wider = card_geometry(300, 360);
        assert_eq!(wider.output_height, 450);
    }
}
