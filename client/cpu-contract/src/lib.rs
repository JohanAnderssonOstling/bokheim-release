//! Portable CPU worker messages, host interfaces, and typed submissions.
//! Execution and book/image parsing belong to `cpu-host`, not this contract.
use book_inspection_contract::{CachedPdfReader, InspectedBook};
use book_model::{BookFormat, BookRecord, BookTextIndex, BookTextLocation, BookTextMatch};
use client_platform_runtime_core::executor::{BackendSend, BoxedBackendFuture};
pub type CpuError = Box<dyn std::error::Error + Send + Sync>;
use content_address::{BookId, ContentHash};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek};
pub use update_protocol::Artifact;

/// Byte reader handed to CPU work. A single trait keeps the object type legal;
/// holders of book-access readers convert them with [`as_cpu_reader`].
pub trait CpuReader: Read + Seek + Send + Sync + 'static {}
impl<T: Read + Seek + Send + Sync + 'static> CpuReader for T {}
pub type BoxedCpuReader = Box<dyn CpuReader>;

/// Adapt an owned book reader (for example a book-access reader) for CPU work.
/// The opened reader owns its bytes; callers must not hold placement leases
/// across the conversion.
pub fn as_cpu_reader<R: Read + Seek + Send + Sync + 'static>(reader: R) -> BoxedCpuReader {
    Box::new(reader)
}

/// Metadata and cover parsers request ranges from the storage owner.
#[derive(Serialize, Deserialize)]
pub enum BookTask {
    Inspect {
        source_name: String,
        format: BookFormat,
        book_id: Option<BookId>,
        #[serde(default)]
        cached_pdf: Option<CachedPdfReader>,
        #[serde(default)]
        declared_pdf: Option<BookRecord>,
    },
    HashAudiobookContent {},
    Thumbnail {
        format: BookFormat,
    },
    TextMatches {
        format: BookFormat,
        locations: Vec<BookTextLocation>,
        query: String,
    },
    IndexText {
        format: BookFormat,
    },
}

#[derive(Serialize, Deserialize)]
pub enum CpuResponse {
    Inspection(InspectedBook),
    Hash(ContentHash),
    Thumbnail(#[serde(with = "serde_bytes")] Option<ThumbnailBytes>),
    TextMatches(Vec<BookTextMatch>),
    TextIndex(BookTextIndex),
}

pub type ThumbnailBytes = Vec<u8>;

/// Callers select an operation; only this boundary decodes the wire variant.
pub trait Operation: BackendSend + 'static {
    type Reply;
    fn request(self) -> CpuRequest;
    fn decode(response: CpuResponse) -> Result<Self::Reply, CpuError>;
}
pub trait BookOperation: Operation {
    fn task(self) -> BookTask;
}
#[derive(Serialize, Deserialize)]
pub enum CpuRequest {
    /// `taxonomy` names the snapshot a browser CPU worker loads before
    /// inspecting. None selects the web app's bundled reference;
    /// native hosts share the process taxonomy and also send none.
    Book { task: BookTask, taxonomy: Option<Artifact> },
    Cover {
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
}

pub struct Cover {
    pub bytes: Vec<u8>,
}
impl Operation for Cover {
    type Reply = ThumbnailBytes;
    fn request(self) -> CpuRequest {
        CpuRequest::Cover { bytes: self.bytes }
    }
    fn decode(response: CpuResponse) -> Result<Self::Reply, CpuError> {
        match response {
            CpuResponse::Thumbnail(Some(bytes)) => Ok(bytes),
            _ => Err("invalid CPU reply for Cover".into()),
        }
    }
}
macro_rules! book_operations {
    ($($name:ident { $($field:ident: $ty:ty),* } => $reply:ty, $pattern:pat => $value:expr;)*) => {$ (
        pub struct $name { $(pub $field: $ty),* }
        impl BookOperation for $name {
            fn task(self) -> BookTask { let Self { $($field),* } = self; BookTask::$name { $($field),* } }
        }
        impl Operation for $name {
            type Reply = $reply;
            fn request(self) -> CpuRequest { CpuRequest::Book { task: self.task(), taxonomy: None } }
            fn decode(response: CpuResponse) -> Result<Self::Reply, CpuError> {
                match response { $pattern => Ok($value), _ => Err(concat!("invalid CPU reply for ", stringify!($name)).into()) }
            }
        }
    )*};
}
book_operations! {
    HashAudiobookContent {} => ContentHash, CpuResponse::Hash(hash) => hash;
    IndexText { format: BookFormat } => BookTextIndex, CpuResponse::TextIndex(index) => index;
    TextMatches { format: BookFormat, locations: Vec<BookTextLocation>, query: String } => Vec<BookTextMatch>, CpuResponse::TextMatches(matches) => matches;
    Inspect { source_name: String, format: BookFormat, book_id: Option<BookId>, cached_pdf: Option<CachedPdfReader>, declared_pdf: Option<BookRecord> } => InspectedBook, CpuResponse::Inspection(inspection) => inspection;
    Thumbnail { format: BookFormat } => Option<ThumbnailBytes>, CpuResponse::Thumbnail(versions) => versions;
}

/// Execution host. Native hosts run work on the blocking executor; browser
/// hosts forward it to the CPU worker. Application startup shares a host
/// across its libraries; typed submissions are free functions below.
pub trait CpuHost: Send + Sync + 'static {
    fn book(&self, task: BookTask, reader: BoxedCpuReader) -> BoxedBackendFuture<'_, Result<CpuResponse, CpuError>>;
    fn request(&self, request: CpuRequest) -> BoxedBackendFuture<'_, Result<CpuResponse, CpuError>>;
}

pub async fn submit<O: Operation>(host: &dyn CpuHost, operation: O) -> Result<O::Reply, CpuError> {
    O::decode(host.request(operation.request()).await?)
}

pub async fn submit_book<B: BookOperation>(host: &dyn CpuHost, operation: B, reader: BoxedCpuReader) -> Result<B::Reply, CpuError> {
    B::decode(host.book(operation.task(), reader).await?)
}

pub async fn cover(host: &dyn CpuHost, bytes: Vec<u8>) -> Result<ThumbnailBytes, CpuError> {
    submit(host, Cover { bytes }).await
}

pub async fn generate_thumbnail(host: &dyn CpuHost, format: BookFormat, reader: BoxedCpuReader) -> Result<Option<ThumbnailBytes>, CpuError> {
    submit_book(host, Thumbnail { format }, reader).await
}
