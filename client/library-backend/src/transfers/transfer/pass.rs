//! Asset passes read session download requests and durable upload/cover work.
use crate::library::LibraryResources;
use crate::LibraryError;
use futures_util::{stream, StreamExt};
use operation_failure::Classified;
use operation_failure::Failure;
use std::future::Future;

const BOOK_PAGE: i64 = sync_common::api::assets::MAX_BLOB_MANIFEST_ENTRIES as i64;
const COVER_PAGE: i64 = sync_common::api::assets::MAX_THUMBNAIL_BATCH_ENTRIES as i64;

/// Continue after ordinary failures; lost sign-in stops the pass immediately.
#[derive(Default)]
pub(super) struct PassStatus {
    failure: Option<LibraryError>,
}

impl PassStatus {
    /// Record completions directly; lost sign-in drops in-flight requests.
    pub(super) async fn run<F>(&mut self, operation: &str, transfers: impl IntoIterator<Item = F>, concurrency: usize) -> Result<(), LibraryError>
    where
        F: Future<Output = Result<(), LibraryError>>,
    {
        let transfers = stream::iter(transfers).buffer_unordered(concurrency);
        tokio::pin!(transfers);
        while let Some(result) = transfers.next().await {
            self.record(operation, result)?;
        }
        Ok(())
    }

    fn record(&mut self, operation: &str, result: Result<(), LibraryError>) -> Result<(), LibraryError> {
        match result {
            Err(error) if error.failure() == Some(Failure::SignInRequired) => Err(error),
            Err(error) => {
                log::warn!("{operation} failed: {error}");
                if self.failure.is_none() || error.failure() == Some(Failure::CloudStorageFull) {
                    self.failure = Some(error);
                }
                Ok(())
            }
            Ok(()) => Ok(()),
        }
    }

    pub(super) fn finish(self) -> Result<(), LibraryError> {
        self.failure.map_or(Ok(()), Err)
    }
}

impl LibraryResources {
    pub async fn run_upload_pass(&self) -> Result<(), LibraryError> {
        if self.account.session().await.ok().flatten().is_none() || !self.asset_storage_enabled() {
            return Ok(());
        }
        let mut status = PassStatus::default();
        let result = self.upload_book_pages(&mut status).await;
        status.record("book upload", result)?;
        if self.asset_storage_enabled() {
            let result = self.transfer_cover_pages(&mut status, true).await;
            status.record("cover upload", result)?;
        }
        status.finish()
    }

    /// Accepted UI downloads run independently of a background sync batch.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn download_requested_books(&self) -> Result<(), LibraryError> {
        let mut status = PassStatus::default();
        let downloads = self.events.queued_downloads().into_iter().map(|(book, id)| self.download_book(book, id));
        status.run("book download", downloads, 4).await?;
        status.finish()
    }

    pub async fn run_download_pass(&self) -> Result<(), LibraryError> {
        if self.account.session().await.ok().flatten().is_none() {
            return Ok(());
        }
        let mut status = PassStatus::default();
        let result = self.transfer_cover_pages(&mut status, false).await;
        status.record("cover download", result)?;
        status.finish()
    }

    async fn upload_book_pages(&self, status: &mut PassStatus) -> Result<(), LibraryError> {
        let mut after = 0;
        loop {
            let page = self.database.query(move |database| database.pending_book_uploads(after, BOOK_PAGE)).await?;
            let Some(last) = page.last() else { break };
            after = last.id;
            let result = self.upload_books(&page, status).await;
            status.record("book upload", result)?;
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    async fn transfer_cover_pages(&self, status: &mut PassStatus, upload: bool) -> Result<(), LibraryError> {
        let operation = if upload { "cover upload" } else { "cover download" };
        let mut after = None;
        loop {
            let page = self.database.query(move |database| if upload { database.pending_cover_uploads(after.as_ref(), COVER_PAGE) } else { database.pending_thumbnail_downloads(after.as_ref(), COVER_PAGE) }).await?;
            let Some(last) = page.last() else { break };
            after = Some(*last);
            let result = if upload { self.upload_covers(&page).await } else { self.download_covers(&page).await };
            status.record(operation, result)?;
            tokio::task::yield_now().await;
        }
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use content_address::BookId;
    use std::{cell::Cell, future::pending, rc::Rc};
    use tokio::sync::Semaphore;

    struct Active(Rc<Cell<usize>>);

    impl Drop for Active {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    #[tokio::test]
    async fn downloads_overlap_with_a_four_request_limit() {
        let active = Rc::new(Cell::new(0));
        let peak = Rc::new(Cell::new(0));
        let finished = Rc::new(Cell::new(0));
        let gate = Rc::new(Semaphore::new(0));
        let download = |_: (BookId, u64)| {
            let (active, peak, finished, gate) = (active.clone(), peak.clone(), finished.clone(), gate.clone());
            async move {
                active.set(active.get() + 1);
                let _active = Active(active.clone());
                peak.set(peak.get().max(active.get()));
                gate.acquire().await.unwrap().forget();
                finished.set(finished.get() + 1);
                Ok(())
            }
        };
        let release = async {
            for _ in 0..100 {
                if active.get() == 4 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(active.get(), 4);
            gate.add_permits(12);
        };
        let mut status = PassStatus::default();
        let (result, ()) = tokio::join!(status.run("book download", (0..12).map(|index| (BookId::from_bytes([index; 32]), u64::from(index))).map(download), 4), release);
        result.unwrap();
        status.finish().unwrap();
        assert_eq!(peak.get(), 4);
        assert_eq!(finished.get(), 12);
        assert_eq!(active.get(), 0);
    }

    #[tokio::test]
    async fn ordinary_download_failures_leave_later_work_running() {
        let completed = Cell::new(0);
        let mut status = PassStatus::default();
        status
            .run(
                "book download",
                (0..10).map(|index| (BookId::from_bytes([index; 32]), u64::from(index))).map(|(hash, _)| {
                    let completed = &completed;
                    async move {
                        completed.set(completed.get() + 1);
                        if hash == BookId::from_bytes([1; 32]) {
                            Err(LibraryError::from("temporary failure"))
                        } else if hash == BookId::from_bytes([2; 32]) {
                            Err(LibraryError::from("permanent failure"))
                        } else {
                            Ok(())
                        }
                    }
                }),
                4,
            )
            .await
            .unwrap();
        assert!(status.finish().is_err());
        assert_eq!(completed.get(), 10);
    }

    #[tokio::test]
    async fn authentication_failure_cancels_in_flight_downloads_and_stops_the_page() {
        let started = Rc::new(Cell::new(0));
        let active = Rc::new(Cell::new(0));
        let mut status = PassStatus::default();
        let result = status
            .run(
                "book download",
                (0..12).map(|index| (BookId::from_bytes([index; 32]), u64::from(index))).map(|(hash, _)| {
                    let (started, active) = (started.clone(), active.clone());
                    async move {
                        started.set(started.get() + 1);
                        active.set(active.get() + 1);
                        let _active = Active(active);
                        if hash == BookId::from_bytes([0; 32]) {
                            for _ in 0..100 {
                                if started.get() == 4 {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                            Err(crate::transfers::error::authentication_required())
                        } else {
                            pending().await
                        }
                    }
                }),
                4,
            )
            .await;
        assert!(matches!(result, Err(error) if error.failure() == Some(operation_failure::Failure::SignInRequired)));
        assert_eq!(started.get(), 4);
        assert_eq!(active.get(), 0);
    }
}
