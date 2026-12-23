//! Thumbnail transfer execution and notifications.
use crate::library::LibraryResources;
use crate::transfers::deadline::transfer_deadline;
use crate::transfers::error::asset_error;
use crate::transfers::policy::SMALL_REQUEST_TIMEOUT;
use crate::LibraryError;
use account_client::Session;
use content_address::BookId;
use std::collections::HashSet;
use sync_common::api::assets::ThumbnailBatchEntry;

impl LibraryResources {
    /// Upload one page of covers in one request. Generation bounds every
    /// stored cover, so a full page always fits the batch byte limit.
    pub(crate) async fn upload_thumbnail_batch(&self, hashes: &[BookId], session: Session) -> Result<(), LibraryError> {
        let mut thumbnails = Vec::with_capacity(hashes.len());
        for &hash in hashes {
            match self.storage.read_thumbnail(&hash).await? {
                Some(bytes) => thumbnails.push(ThumbnailBatchEntry { book_id: hash, bytes }),
                None => self.database.run(move |database| database.shared_request_thumbnail(&hash)).await?,
            }
        }
        if thumbnails.is_empty() {
            return Ok(());
        }
        let uploaded = thumbnails.iter().map(|thumbnail| thumbnail.book_id).collect::<Vec<_>>();
        let response = transfer_deadline(SMALL_REQUEST_TIMEOUT, crate::transfers::upload_thumbnail_batch(&self.http_client, session.server_url(), session.token(), &self.remote_id, thumbnails)).await?;
        self.check_transfer_account(&session).await?;
        response.map_err(asset_error)?;
        self.database.run(move |database| database.record_server_covers(&uploaded)).await?;
        Ok(())
    }
    /// Covers that are ready or received are written once for the batch, also
    /// when it fails partway: what was stored still counts.
    pub(crate) async fn download_thumbnail_batch(&self, hashes: &[BookId], session: Session) -> Result<(), LibraryError> {
        let mut ready = Vec::new();
        let mut received = Vec::new();
        let result = async {
            let mut remaining = HashSet::<BookId>::new();
            for hash in hashes {
                if self.storage.thumbnail_exists(hash).await? {
                    ready.push(*hash);
                } else {
                    remaining.insert(*hash);
                }
            }
            if remaining.is_empty() {
                return Ok(());
            }
            let response = transfer_deadline(SMALL_REQUEST_TIMEOUT, crate::transfers::download_thumbnail_batch(&self.http_client, session.server_url(), session.token(), &self.remote_id, remaining.iter().copied().collect())).await?;
            self.check_transfer_account(&session).await?;
            let response = response.map_err(asset_error)?;
            for thumbnail in response.thumbnails {
                let hash = thumbnail.book_id;
                if !remaining.remove(&hash) {
                    return Err(LibraryError::from("thumbnail batch returned an unexpected or duplicate hash"));
                }
                if !sync_common::is_stored_thumbnail(&thumbnail.bytes) {
                    return Err(LibraryError::from("thumbnail batch returned invalid bytes"));
                }
                self.storage.write_thumbnail(&hash, thumbnail.bytes, false).await?;
                self.check_transfer_account(&session).await?;
                received.push(hash);
                ready.push(hash);
            }
            // Requested covers the server did not return are ones it lacks.
            Ok(())
        }
        .await;
        self.database.run(move |database| database.complete_cover_downloads(&ready, &received)).await?;
        result
    }
}
