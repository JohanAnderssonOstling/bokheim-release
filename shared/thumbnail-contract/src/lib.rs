//! Cover image limits shared by clients and servers.

/// One adjusted JPEG is used for all cover displays.
pub const THUMBNAIL_WIDTH: u32 = 300;

/// Target height divided by width for generated covers and placeholders.
pub const COVER_TARGET_HEIGHT_RATIO: f64 = 1.5;

/// Maximum encoded size of a synchronized JPEG cover. A 300-pixel-wide card
/// is typically 20-60 KiB; generation refuses anything larger than this.
pub const MAX_THUMBNAIL_BYTES: u64 = 256 * 1024;

/// The cheap check every receiver of a stored cover applies: a JPEG within
/// the synchronized size limit.
pub fn is_stored_thumbnail(bytes: &[u8]) -> bool {
    bytes.len() as u64 <= MAX_THUMBNAIL_BYTES && bytes.starts_with(&[0xff, 0xd8, 0xff])
}
