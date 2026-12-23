//! Shared HTTP wire contracts used by both the client and server transports.
//!
//! These types deliberately contain no HTTP-framework or application logic.
//! Each boundary still authenticates, validates status codes, and maps errors
//! independently.

pub mod assets {
    use crate::BookId;
    use std::collections::HashSet;
    use std::{fmt, io};

    /// Ephemeral read capability, never part of saved playback state.
    #[derive(Clone)]
    pub struct PlaybackGrant {
        pub path: String,
        pub expires_in_seconds: u32,
        pub book_id: BookId,
        pub length: u64,
    }
    impl fmt::Debug for PlaybackGrant {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("PlaybackGrant").field("expires_in_seconds", &self.expires_in_seconds).field("book_id", &self.book_id).finish_non_exhaustive()
        }
    }

    pub const MAX_BLOB_MANIFEST_ENTRIES: usize = 4096;
    pub const MAX_THUMBNAIL_PRESENCE_ENTRIES: usize = MAX_BLOB_MANIFEST_ENTRIES;
    pub const MAX_THUMBNAIL_BATCH_ENTRIES: usize = 16;
    pub const MAX_THUMBNAIL_BATCH_BYTES: usize = MAX_THUMBNAIL_BATCH_ENTRIES * crate::MAX_THUMBNAIL_BYTES as usize;
    pub const MAX_THUMBNAIL_BATCH_DOWNLOAD_BYTES: usize = MAX_THUMBNAIL_BATCH_BYTES + 1024 * 1024;

    #[derive(Debug, PartialEq, Eq)]
    pub struct ThumbnailPresenceRequest {
        pub book_ids: Vec<BookId>,
    }
    #[derive(Debug, PartialEq, Eq)]
    pub struct ThumbnailPresenceResponse {
        pub present: Vec<BookId>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct BlobManifestEntry {
        pub book_id: BookId,
        pub size_bytes: u64,
        pub byte_checksum: Option<content_address::ContentHash>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct BlobManifestRequest {
        pub blobs: Vec<BlobManifestEntry>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum BlobManifestRejectionReason {
        InvalidSize,
        SizeMismatch,
        QuotaExceeded,
        UploadInProgress,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct RejectedBlobManifestEntry {
        pub book_id: BookId,
        pub reason: BlobManifestRejectionReason,
    }

    /// A book the account already holds, with the server's size and checksum
    /// for the bytes it keeps under that identity.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct OwnedBlob {
        pub book_id: BookId,
        pub size_bytes: u64,
        pub byte_checksum: content_address::ContentHash,
    }

    /// Every requested book identity appears once across these three collections.
    /// `upload` means the bytes still require the ordinary quota-checked upload
    /// admission path, even when another account stores the same blob.
    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct BlobManifestResponse {
        pub owned: Vec<OwnedBlob>,
        pub upload: Vec<BookId>,
        pub rejected: Vec<RejectedBlobManifestEntry>,
    }

    fn invalid_manifest(message: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, message)
    }

    /// Ensures every requested blob is classified exactly once by the server.
    pub fn validate_blob_manifest_response(request: &BlobManifestRequest, response: &BlobManifestResponse) -> io::Result<()> {
        let requested: HashSet<_> = request.blobs.iter().map(|blob| blob.book_id).collect();
        if requested.len() != request.blobs.len() {
            return Err(invalid_manifest("blob manifest contains duplicate hashes"));
        }
        let classified = response.owned.iter().map(|entry| &entry.book_id).chain(&response.upload).chain(response.rejected.iter().map(|entry| &entry.book_id));
        let mut unique = HashSet::with_capacity(requested.len());
        for hash in classified {
            if !requested.contains(hash) || !unique.insert(*hash) {
                return Err(invalid_manifest("blob manifest response contains an unknown or repeated hash"));
            }
        }
        if unique != requested {
            return Err(invalid_manifest("blob manifest response omitted a requested hash"));
        }
        Ok(())
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ThumbnailBatchEntry {
        pub book_id: BookId,
        pub bytes: Vec<u8>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct ThumbnailBatchUploadRequest {
        pub thumbnails: Vec<ThumbnailBatchEntry>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct ThumbnailBatchDownloadRequest {
        pub book_ids: Vec<BookId>,
    }

    /// Requested covers that are left out are ones the server lacks.
    #[derive(Debug, PartialEq, Eq)]
    pub struct ThumbnailBatchDownloadResponse {
        pub thumbnails: Vec<ThumbnailBatchDownloadEntry>,
    }

    pub type ThumbnailBatchDownloadEntry = ThumbnailBatchEntry;
}
