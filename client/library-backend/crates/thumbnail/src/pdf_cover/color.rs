use super::*;

pub(super) enum Space {
    Device(usize),
    Icc(Box<moxcms::ColorProfile>, usize),
}
impl Space {
    pub(super) fn channels(&self) -> usize {
        match self {
            Self::Device(n) | Self::Icc(_, n) => *n,
        }
    }
    fn icc(bytes: &[u8], channels: usize) -> Option<Self> {
        if bytes.len() > 4 * 1024 * 1024 {
            return None;
        }
        let profile = moxcms::ColorProfile::new_from_slice(bytes).ok()?;
        let count = match profile.color_space {
            moxcms::DataColorSpace::Gray => 1,
            moxcms::DataColorSpace::Rgb => 3,
            moxcms::DataColorSpace::Cmyk => 4,
            _ => return None,
        };
        (channels == count).then_some(Self::Icc(Box::new(profile), channels))
    }
    /// `samples` holds exactly `channels()` bytes per pixel; the caller checks.
    pub(super) fn rgb(&self, samples: Vec<u8>, width: u32, height: u32) -> Option<RgbImage> {
        let pixels = samples.len() / self.channels();
        match self {
            Self::Icc(profile, n) => {
                let layout = match n {
                    1 => moxcms::Layout::Gray,
                    3 => moxcms::Layout::Rgb,
                    4 => moxcms::Layout::Rgba,
                    _ => return None,
                };
                let transform = profile.create_transform_8bit(layout, &moxcms::ColorProfile::new_srgb(), moxcms::Layout::Rgb, Default::default()).ok()?;
                let mut rgb = vec![0; pixels.checked_mul(3)?];
                transform.transform(&samples, &mut rgb).ok()?;
                RgbImage::from_raw(width, height, rgb)
            }
            Self::Device(3) => RgbImage::from_raw(width, height, samples),
            Self::Device(1) => Some(DynamicImage::ImageLuma8(image::GrayImage::from_raw(width, height, samples)?).to_rgb8()),
            Self::Device(4) => {
                let mut rgb = Vec::with_capacity(pixels.checked_mul(3)?);
                for pixel in samples.chunks_exact(4) {
                    for channel in &pixel[..3] {
                        rgb.push(((255 - u16::from(*channel)) * (255 - u16::from(pixel[3])) / 255) as u8);
                    }
                }
                RgbImage::from_raw(width, height, rgb)
            }
            _ => None,
        }
    }
}

/// Device spaces (or the page's Default replacement for them), named
/// resources and ICC profiles. Palettes, calibrated, Lab and other spaces
/// require PDFium.
pub(super) fn resolve_space(document: &Document, resources: &Dictionary, object: &Object) -> Option<Space> {
    let mut object = object;
    let mut use_default = true;
    for _ in 0..32 {
        object = resolve(document, object)?;
        if let Ok(array) = object.as_array() {
            if array.len() != 2 || array[0].as_name().ok()? != b"ICCBased" {
                return None;
            }
            let profile = resolve(document, &array[1])?.as_stream().ok()?;
            let n = usize::try_from(profile.dict.get(b"N").ok()?.as_i64().ok()?).ok()?;
            return Space::icc(&profile.get_plain_content_with_limit(4 * 1024 * 1024).ok()?, n);
        }
        let name = object.as_name().ok()?;
        let device = match name {
            b"DeviceGray" => Some((1, b"DefaultGray".as_slice())),
            b"DeviceRGB" => Some((3, b"DefaultRGB".as_slice())),
            b"DeviceCMYK" => Some((4, b"DefaultCMYK".as_slice())),
            _ => None,
        };
        let spaces = match resources.get(b"ColorSpace") {
            Ok(value) => Some(resolve(document, value)?.as_dict().ok()?),
            Err(_) => None,
        };
        if let Some((n, default)) = device {
            if use_default {
                use_default = false;
                if let Some(value) = spaces.and_then(|s| s.get(default).ok()) {
                    object = value;
                    continue;
                }
            }
            return Some(Space::Device(n));
        }
        object = spaces?.get(name).ok()?;
    }
    None
}
