//! Extract a sole opaque, upright 8-bit image from image-only content.
//! JPEG2000, inline images, nested forms, text, paths, graphics settings,
//! transparency, palettes, decode ranges, mirroring and page rotation use PDFium.
//! Unknown drawing operations always fall back to rendering.
use super::*;
use lopdf::{Dictionary, Document, Object, Stream};

mod color;

type Matrix = [f64; 6];
type Rect = [f64; 4];
const IDENTITY: Matrix = [1., 0., 0., 1., 0., 0.];
const CONTENT_LIMIT: usize = 1024 * 1024;

#[derive(Clone)]
struct State {
    matrix: Matrix,
    clip: Rect,
}

pub(super) fn extract(reader: &mut (impl Read + Seek)) -> Option<RgbImage> {
    let document = &pdf_range_reader::cover(reader).ok()?;
    let page = document.objects.values().find_map(|object| {
        let dictionary = object.as_dict().ok()?;
        (dictionary.get(b"BokheimInspectionPage").and_then(Object::as_i64).ok() == Some(1)).then_some(dictionary)
    })?;
    let media = rectangle(inherited(document, page, b"MediaBox")?)?;
    let clip = match inherited(document, page, b"CropBox") {
        Some(bounds) => intersect(media, rectangle(bounds)?)?,
        None => media,
    };
    if let Some(rotation) = inherited(document, page, b"Rotate") {
        if rotation.as_i64().ok()?.rem_euclid(360) != 0 {
            return None;
        }
    }
    let resources = inherited(document, page, b"Resources")?.as_dict().ok()?;
    if page.has(b"Group") {
        return None;
    }

    // Find the sole image and the graphics state it is drawn with.
    let mut state = State { matrix: IDENTITY, clip };
    let mut remaining = CONTENT_LIMIT;
    let mut candidate: Option<(&Stream, State)> = None;
    let contents = resolve(document, page.get(b"Contents").ok()?)?;
    let mut bytes = Vec::new();
    let objects = match contents {
        Object::Array(items) => items.iter().collect::<Vec<_>>(),
        object => vec![object],
    };
    for object in objects {
        let stream = resolve(document, object)?.as_stream().ok()?;
        let content = stream.get_plain_content_with_limit(remaining).ok()?;
        remaining = remaining.checked_sub(content.len().checked_add(1)?)?;
        bytes.extend(content);
        bytes.push(b'\n');
    }
    let mut stack = Vec::new();
    // Strict parsing rejects trailing malformed data instead of accepting a partial page.
    for operation in lopdf::content::Content::decode_strict(&bytes).ok()?.operations {
        let args = &operation.operands;
        match operation.operator.as_str() {
            "q" if args.is_empty() => {
                if stack.len() >= 32 {
                    return None;
                }
                stack.push(state.clone());
            }
            "Q" if args.is_empty() => state = stack.pop()?,
            "cm" if args.len() == 6 => {
                let [a, b, c, d, e, f] = state.matrix;
                let [aa, bb, cc, dd, ee, ff]: Matrix = numbers(args)?.try_into().ok()?;
                let matrix = [a * aa + c * bb, b * aa + d * bb, a * cc + c * dd, b * cc + d * dd, a * ee + c * ff + e, b * ee + d * ff + f];
                if !matrix.iter().all(|v| v.is_finite()) {
                    return None;
                }
                state.matrix = matrix;
            }
            "Do" if args.len() == 1 && candidate.is_none() => {
                let objects = resolve(document, resources.get(b"XObject").ok()?)?.as_dict().ok()?;
                let object = objects.get(args[0].as_name().ok()?).ok()?;
                let stream = resolve(document, object)?.as_stream().ok()?;
                if stream.dict.get(b"Subtype").and_then(Object::as_name).ok()? != b"Image" || stream.dict.has(b"OC") {
                    return None;
                }
                candidate = Some((stream, state.clone()));
            }
            _ => return None,
        }
    }
    if !stack.is_empty() {
        return None;
    }
    let (stream, placed) = candidate?;

    // Decode the image to RGB.
    let dict = &stream.dict;
    // Preblended matte colours, standalone stencils and decode ranges need separate handling.
    if [b"Matte".as_slice(), b"Mask", b"SMask", b"SMaskInData", b"Decode"].iter().any(|key| dict.has(key)) {
        return None;
    }
    if let Ok(value) = dict.get(b"ImageMask") {
        if value.as_bool().ok()? {
            return None;
        }
    }
    let width = u32::try_from(dict.get(b"Width").ok()?.as_i64().ok()?).ok()?;
    let height = u32::try_from(dict.get(b"Height").ok()?.as_i64().ok()?).ok()?;
    validate_cover_image_dimensions(width, height).ok()?;
    // lopdf removes zlib, LZW and ASCII85 layers. A JPEG must be the only
    // filter, so its bytes reach jpeg-decoder untouched. Other codecs, chains
    // ending in a JPEG and per-filter parameter arrays are left to PDFium.
    let filters = match dict.get(b"Filter") {
        Ok(_) => stream.filters().ok()?,
        Err(_) => Vec::new(),
    };
    let jpeg = filters == [b"DCTDecode".as_slice()];
    if !jpeg && !filters.iter().all(|filter| matches!(*filter, b"FlateDecode" | b"LZWDecode" | b"ASCII85Decode")) {
        return None;
    }
    // lopdf reads only a direct parameter dictionary.
    let parameters = match dict.get(b"DecodeParms") {
        Ok(value) => Some(value.as_dict().ok()?),
        Err(_) => None,
    };
    if dict.get(b"BitsPerComponent").and_then(Object::as_i64).ok()? != 8 {
        return None;
    }
    let space = color::resolve_space(document, resources, dict.get(b"ColorSpace").ok()?)?;
    let channels = space.channels();
    let length = usize::try_from(u64::from(width) * u64::from(height)).ok()?.checked_mul(channels)?;
    let samples = if jpeg {
        if stream.content.len() > MAX_COVER_IMAGE_BYTES {
            return None;
        }
        let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(stream.content.as_slice()));
        decoder.set_max_decoding_buffer_size(length);
        decoder.read_info().ok()?;
        let info = decoder.info()?;
        if (u32::from(info.width), u32::from(info.height), info.pixel_format.pixel_bytes()) != (width, height, channels) {
            return None;
        }
        if let Some(transform) = parameters.and_then(|parameters| parameters.get(b"ColorTransform").ok()) {
            let transform = match (transform.as_i64().ok()?, channels) {
                (0, 3) => jpeg_decoder::ColorTransform::RGB,
                (0, 4) => jpeg_decoder::ColorTransform::CMYK,
                (1, 3) => jpeg_decoder::ColorTransform::YCbCr,
                (1, 4) => jpeg_decoder::ColorTransform::YCCK,
                _ => return None,
            };
            decoder.set_color_transform(transform);
        }
        let mut samples = decoder.decode().ok()?;
        // Undo jpeg-decoder's CMYK polarity normalization.
        if channels == 4 {
            for sample in &mut samples {
                *sample = 255 - *sample;
            }
        }
        samples
    } else {
        stream.get_plain_content_with_limit(length).ok()?
    };
    if samples.len() != length {
        return None;
    }
    let mut image = space.rgb(samples, width, height)?;

    // Place the image as drawn: crop to the clip and scale. Skewed, mirrored
    // or turned placement is left to PDFium.
    let [a, b, c, d, e, f] = placed.matrix;
    if !(b == 0. && c == 0. && a > 0. && d > 0.) {
        return None;
    }
    let bounds = [e, f, e + a, f + d];
    if !bounds.iter().all(|v| v.is_finite()) {
        return None;
    }
    let visible = intersect(bounds, placed.clip)?;
    let sx = f64::from(image.width()) / (bounds[2] - bounds[0]);
    let sy = f64::from(image.height()) / (bounds[3] - bounds[1]);
    // PDF coordinates start at the bottom; decoded raster rows start at the top.
    let x0 = ((visible[0] - bounds[0]) * sx).round().clamp(0., f64::from(image.width())) as u32;
    let x1 = ((visible[2] - bounds[0]) * sx).round().clamp(0., f64::from(image.width())) as u32;
    let y0 = ((bounds[3] - visible[3]) * sy).round().clamp(0., f64::from(image.height())) as u32;
    let y1 = ((bounds[3] - visible[1]) * sy).round().clamp(0., f64::from(image.height())) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    image = image::imageops::crop_imm(&image, x0, y0, x1 - x0, y1 - y0).to_image();
    let width = image.width().min(THUMBNAIL_WIDTH);
    let height = (f64::from(width) * (visible[3] - visible[1]) / (visible[2] - visible[0])).round();
    if !height.is_finite() || height < 1. || height > f64::from(MAX_COVER_IMAGE_DIMENSION) {
        return None;
    }
    let height = height as u32;
    validate_cover_image_dimensions(width, height).ok()?;
    if image.dimensions() != (width, height) {
        image = image::imageops::resize(&image, width, height, image::imageops::FilterType::Lanczos3);
    }
    Some(image)
}

fn rectangle(object: &Object) -> Option<Rect> {
    let rect: Rect = numbers(object.as_array().ok()?)?.try_into().ok()?;
    (rect[2] > rect[0] && rect[3] > rect[1]).then_some(rect)
}
fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let r = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
    (r[2] > r[0] && r[3] > r[1]).then_some(r)
}
fn resolve<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    document.dereference(object).ok().map(|(_, object)| object)
}
fn inherited<'a>(document: &'a Document, mut page: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    for _ in 0..256 {
        if let Ok(value) = page.get(key) {
            return resolve(document, value);
        }
        page = resolve(document, page.get(b"Parent").ok()?)?.as_dict().ok()?;
    }
    None
}
fn numbers(objects: &[Object]) -> Option<Vec<f64>> {
    objects
        .iter()
        .map(|object| {
            let number = match object {
                Object::Integer(value) => *value as f64,
                Object::Real(value) => f64::from(*value),
                _ => return None,
            };
            number.is_finite().then_some(number)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    fn fixture(content: &str, rotation: i64) -> Document {
        let mut document = Document::with_version("1.5");
        let pages = document.new_object_id();
        let image = document.add_object(Stream::new(
            dictionary! {
                "Type"=>"XObject", "Subtype"=>"Image", "Width"=>2, "Height"=>3,
                "ColorSpace"=>"DeviceRGB", "BitsPerComponent"=>8,
            },
            vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 0, 255, 0, 255, 255],
        ));
        let content = document.add_object(Stream::new(Dictionary::new(), content.as_bytes().to_vec()));
        let page = document.add_object(dictionary! {
            "Type"=>"Page", "Parent"=>pages, "MediaBox"=>vec![0.into(),0.into(),2.into(),3.into()],
            "Resources"=>dictionary!{"XObject"=>dictionary!{"Cover"=>image}}, "Contents"=>content,
        });
        document.objects.insert(pages, dictionary! {"Type"=>"Pages","Kids"=>vec![page.into()],"Count"=>1,"Rotate"=>rotation}.into());
        let root = document.add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages});
        document.trailer.set("Root", root);
        document
    }
    fn run(mut document: Document) -> Option<RgbImage> {
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        extract(&mut Cursor::new(bytes))
    }
    fn image_mut(document: &mut Document) -> &mut Stream {
        document.objects.values_mut().find_map(|object| object.as_stream_mut().ok().filter(|stream| stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image"))).unwrap()
    }
    const DRAW: &str = "q 2 0 0 3 0 0 cm /Cover Do Q";

    #[test]
    fn explicit_masks_require_rendering() {
        let mut document = fixture(DRAW, 0);
        let mask = document.add_object(Stream::new(dictionary! {"Subtype"=>"Image","Width"=>2,"Height"=>3,"ImageMask"=>true,"BitsPerComponent"=>1}, vec![0x40; 3]));
        image_mut(&mut document).dict.set("Mask", mask);
        assert!(run(document).is_none());
    }
    #[test]
    fn marked_content_with_comments_requires_rendering() {
        let content = format!("/Figure << /Example [1 % comment before closing array\n] % comment before closing dictionary\n>> BDC {DRAW} EMC");
        assert!(run(fixture(&content, 0)).is_none());
    }

    #[test]
    fn inline_images_and_truncated_content_require_rendering() {
        for content in ["q 2 0 0 3 0 0 cm BI /W 2 /H 3 /CS /G /BPC 8 ID  EI BI EI Q".to_owned(), format!("{DRAW} BI /W 1 /H 1 /CS /G /BPC 8 ID x EI"), format!("{DRAW} BI /W 1"), format!("{DRAW} (unterminated")] {
            assert!(run(fixture(&content, 0)).is_none());
        }
    }
    #[test]
    fn image_tiles_require_rendering_even_when_gapless() {
        for content in ["q 1 0 0 3 0 0 cm /Cover Do Q q 1 0 0 3 1 0 cm /Cover Do Q", "q 0.9 0 0 3 0 0 cm /Cover Do Q q 1 0 0 3 1 0 cm /Cover Do Q"] {
            assert!(run(fixture(content, 0)).is_none());
        }
    }
    #[test]
    fn calibrated_spaces_require_rendering_including_defaults() {
        for name in ["CalGray", "CalRGB", "Lab"] {
            let space = Object::Array(vec![Object::Name(name.as_bytes().to_vec()), dictionary! {"WhitePoint"=>vec![0.9642.into(),1.into(),0.8249.into()]}.into()]);
            let mut document = fixture(DRAW, 0);
            image_mut(&mut document).dict.set("ColorSpace", space.clone());
            assert!(run(document).is_none(), "{name}");
            let resources = dictionary! {"ColorSpace"=>dictionary! {"DefaultRGB"=>space}};
            assert!(color::resolve_space(&Document::new(), &resources, &Object::Name(b"DeviceRGB".to_vec())).is_none());
        }
    }
    #[test]
    fn small_image_margins_preserve_pixels_and_rotated_pages_require_rendering() {
        let original = run(fixture(DRAW, 0)).unwrap();
        assert_eq!(original.dimensions(), (2, 3));
        assert_eq!(run(fixture(DRAW, 360)).unwrap(), original);
        for rotation in [90, 180, 270, -90] {
            assert!(run(fixture(DRAW, rotation)).is_none(), "{rotation}");
        }
        let mut document = fixture(DRAW, 0);
        let id = *document.get_pages().get(&1).unwrap();
        document.get_object_mut(id).unwrap().as_dict_mut().unwrap().set("MediaBox", vec![(-1).into(), (-1).into(), 3.into(), 4.into()]);
        assert_eq!(run(document).unwrap(), original);
    }
    #[test]
    fn page_crop_is_supported_but_clipping_commands_require_rendering() {
        let original = run(fixture(DRAW, 0)).unwrap();
        let expected = image::imageops::crop_imm(&original, 1, 0, 1, 2).to_image();
        assert!(run(fixture(&format!("1 1 1 2 re W n {DRAW}"), 0)).is_none());
        assert!(run(fixture(&format!("1 1 1 2 re W* n {DRAW}"), 0)).is_none());
        assert!(run(fixture(&format!("1 1 m 2 1 l 2 3 l 1 3 l h W n {DRAW}"), 0)).is_none());
        for path in ["1 1 1 2 re 0 0 1 1 re W n", "W n", "1 1 1 2 re W", "0 0 m 1 1 2 2 3 3 c W n"] {
            assert!(run(fixture(&format!("{path} {DRAW}"), 0)).is_none(), "{path}");
        }
        let mut document = fixture(DRAW, 0);
        let id = *document.get_pages().get(&1).unwrap();
        document.get_object_mut(id).unwrap().as_dict_mut().unwrap().set("CropBox", vec![1.into(), 1.into(), 2.into(), 3.into()]);
        assert_eq!(run(document).unwrap(), expected);
        assert!(run(fixture(&format!("q 1 1 1 2 re W n Q {DRAW}"), 0)).is_none());
    }
    #[test]
    fn visible_content_complex_clipping_and_skew_require_rendering() {
        for contents in
            [format!("{DRAW} BT (Title) Tj ET"), format!("{DRAW} {DRAW}"), format!("{DRAW} 0 0 1 1 re f"), format!("0 0 m 1 1 l W n {DRAW}"), format!("{DRAW} BT 7 Tr (OCR) Tj ET"), format!("{DRAW} BT 3 Tr (OCR) Tj 0 Tr (Title) Tj ET")]
        {
            assert!(run(fixture(&contents, 0)).is_none(), "{contents}");
        }
        assert!(run(fixture(&format!("{DRAW} BT 3 Tr (OCR) Tj ET"), 0)).is_none());
    }
    #[test]
    fn all_text_including_invisible_ocr_requires_rendering() {
        for text in ["() Tj", "( ) Tj", "[( ) 10 ()] TJ", "(Title) Tj"] {
            assert!(run(fixture(&format!("{DRAW} BT {text} ET"), 0)).is_none());
            assert!(run(fixture(&format!("{DRAW} BT 3 Tr {text} ET"), 0)).is_none());
        }
    }
    #[test]
    fn non_image_commands_require_rendering_before_or_after_the_image() {
        for command in ["BT ET", "0 g", "1 0 0 rg", "1 w", "/GS0 gs", "0 0 1 1 re W n", "/Figure BMC EMC", "n"] {
            assert!(run(fixture(&format!("{command} {DRAW}"), 0)).is_none(), "{command}");
            assert!(run(fixture(&format!("{DRAW} {command}"), 0)).is_none(), "{command}");
        }
    }
    #[test]
    fn all_marked_content_requires_rendering() {
        let tagged = format!("/Figure <</MCID 0>> BDC {DRAW} EMC");
        assert!(run(fixture(&tagged, 0)).is_none());
        assert!(run(fixture(&format!("/OC <<>> BDC {DRAW} EMC"), 0)).is_none());
        assert!(run(fixture(&format!("/Figure BMC {DRAW}"), 0)).is_none());
    }
    #[test]
    fn nested_forms_require_rendering() {
        let mut document = fixture(DRAW, 0);
        let page_id = *document.get_pages().get(&1).unwrap();
        let resources = document.get_object(page_id).unwrap().as_dict().unwrap().get(b"Resources").unwrap().clone();
        let form = document.add_object(Stream::new(
            dictionary! {
                "Type"=>"XObject", "Subtype"=>"Form", "BBox"=>vec![0.into(),0.into(),2.into(),3.into()],
                "Matrix"=>vec![1.into(),0.into(),0.into(),1.into(),1.into(),0.into()], "Resources"=>resources,
            },
            DRAW.as_bytes().to_vec(),
        ));
        let contents = document.add_object(Stream::new(Dictionary::new(), b"/Nested Do".to_vec()));
        let page = document.get_object_mut(page_id).unwrap().as_dict_mut().unwrap();
        page.set("Contents", contents);
        page.set("Resources", dictionary! {"XObject"=>dictionary!{"Nested"=>form}});
        assert!(run(document).is_none());
    }
    #[test]
    fn skewed_mirrored_turned_and_transparent_images_require_rendering() {
        for matrix in ["2 0.5 0 3 0 0", "-2 0 0 3 2 0", "2 0 0 -3 0 3", "0 -2 3 0 0 2"] {
            assert!(run(fixture(&format!("q {matrix} cm /Cover Do Q"), 0)).is_none(), "{matrix}");
        }
        let mut document = fixture(DRAW, 0);
        let page = *document.get_pages().get(&1).unwrap();
        document.get_object_mut(page).unwrap().as_dict_mut().unwrap().set("Group", dictionary! {"S"=>"Transparency"});
        assert!(run(document).is_none());
        let mut document = fixture(DRAW, 0);
        image_mut(&mut document).dict.set("SMaskInData", 1);
        assert!(run(document).is_none());
    }
    #[test]
    fn soft_masks_require_rendering_even_when_opaque() {
        for value in [255, 254, 128, 0] {
            let mut document = fixture(DRAW, 0);
            let mask = document.add_object(Stream::new(
                dictionary! {
                    "Type"=>"XObject", "Subtype"=>"Image", "Width"=>2, "Height"=>3,
                    "ColorSpace"=>"DeviceGray", "BitsPerComponent"=>8,
                },
                vec![value; 6],
            ));
            image_mut(&mut document).dict.set("SMask", mask);
            assert!(run(document).is_none());
        }
    }
    #[test]
    fn large_jpeg_is_extracted_without_a_scaled_dimension_mismatch() {
        let mut document = fixture("q 800 0 0 1200 0 0 cm /Cover Do Q", 0);
        let mut encoded = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut encoded).encode(&vec![100; 800 * 1200 * 3], 800, 1200, image::ColorType::Rgb8.into()).unwrap();
        let image = image_mut(&mut document);
        image.dict.set("Width", 800);
        image.dict.set("Height", 1200);
        image.dict.set("Filter", Object::Name(b"DCTDecode".to_vec()));
        image.set_content(encoded);
        let page_id = *document.get_pages().get(&1).unwrap();
        document.get_object_mut(page_id).unwrap().as_dict_mut().unwrap().set("MediaBox", vec![0.into(), 0.into(), 800.into(), 1200.into()]);
        let image = run(document).unwrap();
        assert_eq!(image.dimensions(), (600, 900));
        assert!(image.as_raw().iter().all(|v| (i16::from(*v) - 100).abs() <= 2));
    }

    #[test]
    fn explicit_and_default_icc_profiles_convert_the_same_pixels() {
        let expected = run(fixture(DRAW, 0)).unwrap();
        for default in [false, true] {
            let mut document = fixture(DRAW, 0);
            let profile = document.add_object(Stream::new(dictionary! {"N"=>3}, moxcms::ColorProfile::new_srgb().encode().unwrap()));
            let space = Object::Array(vec![Object::Name(b"ICCBased".to_vec()), profile.into()]);
            if default {
                let page_id = *document.get_pages().get(&1).unwrap();
                document.get_object_mut(page_id).unwrap().as_dict_mut().unwrap().get_mut(b"Resources").unwrap().as_dict_mut().unwrap().set("ColorSpace", dictionary! {"DefaultRGB"=>space});
            } else {
                image_mut(&mut document).dict.set("ColorSpace", space);
            }
            let actual = run(document).unwrap();
            assert!(actual.as_raw().iter().zip(expected.as_raw()).all(|(a, b)| (i16::from(*a) - i16::from(*b)).abs() <= 1));
        }
    }
    #[test]
    fn jpeg2000_covers_require_rendering() {
        let mut document = fixture(DRAW, 0);
        let stream = image_mut(&mut document);
        stream.dict.set("Filter", Object::Name(b"JPXDecode".to_vec()));
        stream.dict.set("Decode", vec![1.into(), 0.into(), 1.into(), 0.into(), 1.into(), 0.into()]);
        stream.set_content(include_bytes!("../tests/fixtures/six-colours.jp2").to_vec());
        assert!(run(document).is_none());
    }
    #[test]
    fn indirect_jpeg2000_filters_require_rendering() {
        let mut document = fixture(DRAW, 0);
        let filter = document.add_object(Object::Name(b"JPXDecode".to_vec()));
        let stream = image_mut(&mut document);
        stream.dict.set("Filter", filter);
        stream.set_content(include_bytes!("../tests/fixtures/six-colours.jp2").to_vec());
        assert!(run(document).is_none());
    }
}
