//! Each local browser reader owns its file and reads at explicit offsets.
use super::reads::run_read;
use crate::LibraryError;
use client_platform_web::range_reader::ReaderLease;
use futures_util::TryFutureExt;
use operation_failure::OperationError;
use std::future::Future;
use std::sync::Arc;

/// The fetcher and its in-flight reads share one immutable file lease.
pub(super) struct LocalBookReader {
    reader: ReaderLease,
}

impl LocalBookReader {
    pub(super) fn new(reader: ReaderLease) -> Self {
        Self { reader }
    }

    pub(super) fn read(self: Arc<Self>, offset: u64, length: usize) -> impl Future<Output = Result<Vec<u8>, OperationError>> + Send + 'static {
        run_read(async move {
            crate::executor::run_blocking(move || self.reader.read_range(offset, length).map_err(LibraryError::from)).await?
        })
        .map_err(|error| OperationError::from_classified(&error))
    }
}
