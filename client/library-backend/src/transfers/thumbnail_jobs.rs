//! Generate and publish local thumbnails within the caller's processing flow.

use crate::library::LibraryResources;
use crate::LibraryError;
use book_model::BookFormat;
use content_address::BookId;
use cpu_contract::{as_cpu_reader, cover, generate_thumbnail};
use library_model::LibraryUpdate;
use operation_failure::Classified;
use std::io::SeekFrom;

impl LibraryResources {
    /// Store a cover and record it as ready. Covers are set once: only an
    /// explicit catalog choice replaces a stored one.
    pub(crate) async fn store_cover(&self, hash: BookId, bytes: Vec<u8>, replace: bool) -> Result<(), LibraryError> {
        self.storage.write_thumbnail(&hash, bytes, replace).await?;
        self.database.run(move |database| database.record_covers_ready(&[hash])).await?;
        Ok(())
    }

    /// Generate and acknowledge artwork, leaving missing sources for discovery
    /// and failed work pending for the next batch.
    pub async fn run_thumbnail_job(&self, hash: BookId) -> Result<(), LibraryError> {
        let result = async {
            if self.storage.thumbnail_exists(&hash).await? {
                self.database.run(move |database| database.record_covers_ready(&[hash])).await?;
                return Ok(());
            }
            let source = self
                .database
                .run(move |db| {
                    let Some(format) = db.pending_thumbnail_format(hash)? else { return Ok(None) };
                    Ok(Some((format, db.book_paths(&hash)?)))
                })
                .await?;
            let Some((format, paths)) = source else { return Ok(()) };
            let mut thumbnail = None;
            let (mut reader, sidecar) = {
                let Some(reader) = self.storage.open_book_reader(paths.clone()).await? else { return Ok(()) };
                let sidecar = if format == BookFormat::M4b { self.storage.m4b_sidecar_cover(paths).await? } else { None };
                (reader, sidecar)
            };
            if let Some(bytes) = sidecar {
                thumbnail = cover(&*self.cpu, bytes).await.ok();
            }
            let mut empty_source = false;
            if thumbnail.is_none() {
                empty_source = reader.seek(SeekFrom::End(0))? == 0;
                if !empty_source {
                    reader.seek(SeekFrom::Start(0))?;
                    thumbnail = generate_thumbnail(&*self.cpu, format, as_cpu_reader(reader)).await?;
                }
            }
            match thumbnail {
                Some(bytes) => self.store_cover(hash, bytes, false).await?,
                None if empty_source => self.database.run(move |database| database.discard_thumbnail_work(&hash)).await?,
                None => self.database.run(move |database| database.thumbnail_without_cover(&hash)).await?,
            }
            Ok::<_, LibraryError>(())
        }
        .await;
        if let Err(error) = &result {
            log::warn!("thumbnail recovery for {hash} will retry: {error}");
            self.events.publish(LibraryUpdate::ThumbnailFailed { book_id: hash, failure: error.failure() });
        }
        result
    }
}
