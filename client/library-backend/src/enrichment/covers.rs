//! Missing cover art downloaded directly from external providers. Covers
//! are set once: art only fills a book that has none.

use content_address::BookId;
use cpu_contract::cover;

use crate::enrichment::{EnrichmentResult, LibraryResources};

impl LibraryResources {
    /// Look up pending covers in bounded pages. Artwork publication owns its notifications.
    pub(crate) async fn fill_covers(&self, scope: Option<Vec<BookId>>) -> EnrichmentResult<()> {
        let mut after = None;
        loop {
            let scope = scope.clone();
            let candidates = self.database.query(move |database| database.enrichment_cover_candidates(after.as_ref(), scope.as_deref())).await?;
            let Some(last) = candidates.last() else { break };
            after = Some(*last);
            for hash in candidates {
                if let Err(error) = self.fill_cover(hash).await {
                    log::warn!("cover for {hash} will retry: {error}");
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn fill_cover(&self, hash: BookId) -> EnrichmentResult<()> {
        let Some((record, body)) = self.database.query(move |database| database.enrichment_cover_input(&hash)).await? else { return Ok(()) };
        if self.storage.thumbnail_exists(&hash).await? {
            self.database.run(move |database| database.record_covers_ready(&[hash])).await?;
            return Ok(());
        }
        if let Some(record) = record {
            if let Some(bytes) = self.cover_client.book_cover(&record).await? {
                let thumbnail = cover(&*self.cpu, bytes).await.map_err(|error| error.to_string())?;
                return self.store_cover(hash, thumbnail, false).await;
            }
        }
        self.database.run(move |database| database.complete_enrichment_without_cover(&hash, body.as_deref())).await?;
        Ok(())
    }
}
