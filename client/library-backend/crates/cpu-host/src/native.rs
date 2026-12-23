//! Native CPU execution over the shared blocking executor.

use crate::{BookTask, BoxedCpuReader, CpuError, CpuHost, CpuRequest, CpuResponse, execute, execute_book_with_mobi};
use book_inspection::inspect_mobi_frontmatter;
use client_platform_runtime::executor::{BoxedBackendFuture, run_blocking};

#[derive(Default)]
pub struct NativeHost;
impl CpuHost for NativeHost {
    fn book(&self, task: BookTask, reader: BoxedCpuReader) -> BoxedBackendFuture<'_, Result<CpuResponse, CpuError>> {
        Box::pin(async move { run_blocking(move || execute_book_with_mobi(task, reader, |book, text| inspect_mobi_frontmatter(book.clone(), text).map(|book| book.metadata.book))).await? })
    }
    fn request(&self, request: CpuRequest) -> BoxedBackendFuture<'_, Result<CpuResponse, CpuError>> {
        Box::pin(async move { run_blocking(move || execute(request)).await? })
    }
}
