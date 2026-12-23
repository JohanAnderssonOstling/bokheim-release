//! Shared catalog snapshots, hosted books checked against their hashes,
//! and retained cover images. Downloads need no account.
use client_platform_runtime::executor::run_blocking;
pub type CatalogError = Box<dyn std::error::Error + Send + Sync>;
use futures_util::{Stream, StreamExt, TryStreamExt};
use library_database::catalog::CatalogBook;
use library_model::{CardKey, ImportProgress};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use web_time::Instant;

mod cover_cache;
pub mod remote;
use cover_cache::{Address, CoverCache};

mod snapshots;
pub use snapshots::start;

#[cfg(test)]
mod download_tests;

/// One cache across libraries and display sizes. Disk retains successful
/// responses; a bounded set remembers missing covers without retaining images.
static COVERS: OnceLock<CoverCache> = OnceLock::new();
static COVER_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Open an app-wide directory of cover files on native storage or browser OPFS.
pub async fn configure_cover_cache(path: &Path) {
    COVERS.get_or_init(Default::default).configure(path).await
}

/// Forget missing-cover responses when entering a reader. Loads started before
/// this call may return to their caller, but cannot repopulate the set. Persistent
/// covers remain available when returning to browsing or restarting offline.
pub fn evict_cover_caches() {
    COVER_GENERATION.fetch_add(1, Ordering::SeqCst);
    if let Some(covers) = COVERS.get() {
        covers.clear();
    }
}

/// Where the catalog's files are served. `BOKHEIM_CATALOG_ORIGIN` points a
/// native build at another, for development before the catalog is hosted.
fn origin() -> String {
    std::env::var("BOKHEIM_CATALOG_ORIGIN").unwrap_or_else(|_| "https://catalogs.bokheim.se".into())
}

/// Download the resolved catalog book and verify its expected content hash.
pub async fn download_book_with_progress(book: &CatalogBook, progress: &impl Fn(ImportProgress)) -> Result<Vec<u8>, CatalogError> {
    let hash = book.hash.ok_or_else(|| CatalogError::from(operation_failure::OperationError::classified(operation_failure::Failure::NotFound, "the book is not hosted by the catalog")))?;
    let url = format!("{}/books/{hash}.epub", origin());
    let bytes = download_with_progress(&url, progress).await?;
    progress(ImportProgress::Importing { name: String::new() });
    run_blocking(move || {
        if content_address::hash_reader(&mut bytes.as_slice())? != hash {
            return Err(CatalogError::from(operation_failure::OperationError::classified(operation_failure::Failure::UnreadableBook, "the downloaded book differs from the catalog's")));
        }
        Ok(bytes)
    })
    .await?
}

/// Browser acquisitions use private OPFS generations, never whole-archive buffers.
#[cfg(target_arch = "wasm32")]
pub async fn download_audiobook_reader_with_progress(url: &str, temporary_name: &str, progress: &impl Fn(ImportProgress)) -> Result<client_platform_web::web_storage::FileReader, CatalogError> {
    use client_platform_web::web_storage;
    let mut source = web_storage::begin_write(temporary_name).await?;
    let stream = download_chunks(url, progress).await?;
    futures_util::pin_mut!(stream);
    while let Some(chunk) = stream.next().await {
        source.write_all(chunk?.as_ref()).await?;
    }
    progress(ImportProgress::Importing { name: String::new() });
    let reader = source.open_reader().await?;
    web_storage::stage_file_with(temporary_name, move |writer| {
        let _source = source;
        audiobook_archive::repack_zip_into(reader, writer, None).map(|_| ())
    })
    .await
    .map_err(CatalogError::from)
}

/// Stream a direct download into local temporary storage.
#[cfg(not(target_arch = "wasm32"))]
pub async fn download_file_with_progress(url: &str, root: &Path, progress: &impl Fn(ImportProgress)) -> Result<tempfile::NamedTempFile, CatalogError> {
    use tokio::io::AsyncWriteExt;
    let root = root.to_owned();
    let source = run_blocking(move || tempfile::Builder::new().prefix(".catalog-source-").tempfile_in(root)).await??;
    let stream = download_chunks(url, progress).await?;
    futures_util::pin_mut!(stream);
    let mut file = tokio::fs::OpenOptions::new().write(true).open(source.path()).await?;
    while let Some(chunk) = stream.next().await {
        file.write_all(chunk?.as_ref()).await?;
    }
    file.flush().await?;
    drop(file);
    progress(ImportProgress::Importing { name: String::new() });
    Ok(source)
}

/// Stream both archives through temporary files. Ownership removes them on failure.
#[cfg(not(target_arch = "wasm32"))]
pub async fn download_audiobook_file_with_progress(url: &str, root: &Path, progress: &impl Fn(ImportProgress)) -> Result<tempfile::NamedTempFile, CatalogError> {
    let source = download_file_with_progress(url, root, progress).await?;
    let root = root.to_owned();
    let output = run_blocking(move || tempfile::Builder::new().prefix(".catalog-audiobook-").tempfile_in(root)).await??;
    run_blocking(move || {
        let reader = source.reopen()?;
        let writer = output.reopen()?;
        use std::io::Write;
        let mut writer = audiobook_archive::repack_zip_into(std::io::BufReader::new(reader), std::io::BufWriter::new(writer), None)?;
        writer.flush()?;
        drop(writer);
        Ok::<_, std::io::Error>(output)
    })
    .await?
    .map_err(CatalogError::from)
}

async fn download_with_progress(url: &str, progress: &impl Fn(ImportProgress)) -> Result<Vec<u8>, CatalogError> {
    download_chunks(url, progress)
        .await?
        .try_fold(Vec::new(), async |mut bytes, chunk| {
            bytes.extend_from_slice(chunk.as_ref());
            Ok(bytes)
        })
        .await
}

async fn download_chunks<'a>(url: &str, progress: &'a impl Fn(ImportProgress)) -> Result<impl Stream<Item = Result<impl AsRef<[u8]>, CatalogError>> + 'a, CatalogError> {
    progress(ImportProgress::Downloading { downloaded_bytes: 0, total_bytes: None });
    let response = http_response::get(url).await.and_then(|response| response.error_for_status())?;
    let total_bytes = response.content_length().filter(|size| *size > 0);
    let stream = Box::pin(response.bytes_stream());
    Ok(futures_util::stream::try_unfold((stream, 0, Instant::now()), move |(mut stream, mut downloaded_bytes, mut last_report)| async move {
        let chunk = stream.next().await.transpose()?;
        downloaded_bytes += chunk.as_ref().map_or(0, |chunk| chunk.len() as u64);
        if chunk.is_none() || last_report.elapsed() >= Duration::from_millis(100) {
            progress(ImportProgress::Downloading { downloaded_bytes, total_bytes });
            last_report = Instant::now();
        }
        Ok(chunk.map(|chunk| (chunk, (stream, downloaded_bytes, last_report))))
    }))
}

/// Fetch a cover by book or entry identity, independently of catalog membership.
/// A failed fetch is not remembered, so the next request tries again.
pub async fn cover(key: impl Into<CardKey>) -> Option<Vec<u8>> {
    let key = key.into();
    let generation = COVER_GENERATION.load(Ordering::SeqCst);
    let address: Address = (origin(), key);
    let cache = COVERS.get_or_init(Default::default);
    if let Some(cover) = cache.get(&address).await {
        return cover;
    }
    let cover = fetch_cover_asset(&address.0, key).await.ok()?;
    cache.insert(address, cover.clone(), generation).await;
    cover
}

/// Fetch current selected artwork, with the stored cover as an offline fallback.
pub async fn fresh_catalog_cover(entry: CardKey) -> Result<Option<Vec<u8>>, CatalogError> {
    let generation = COVER_GENERATION.load(Ordering::SeqCst);
    let origin = origin();
    let cache = COVERS.get_or_init(Default::default);
    let result = fetch_cover_asset(&origin, entry).await;
    if let Ok(Some(cover)) = &result {
        cache.replace((origin, entry), Some(cover.clone()), generation).await;
        return result;
    }
    if let Some(Some(cover)) = cache.get(&(origin, entry)).await {
        return Ok(Some(cover));
    }
    result
}

async fn fetch_cover_asset(origin: &str, key: CardKey) -> Result<Option<Vec<u8>>, CatalogError> {
    let url = format!("{origin}/covers/{key}.jpg");
    let request = http_response::client().get(&url);
    // A manually supplied Cache-Control header triggers a CORS preflight.
    // Let browser Fetch perform cache revalidation without that custom header.
    #[cfg(target_arch = "wasm32")]
    let request = request.fetch_cache_no_cache();
    #[cfg(not(target_arch = "wasm32"))]
    let request = request.header(reqwest::header::CACHE_CONTROL, "no-cache");
    let response = request.send().await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response.error_for_status()?;
    Ok(Some(response.bytes().await?.to_vec()))
}

/// Fetch source artwork through the same persistent cover cache.
pub async fn remote_cover(key: CardKey, url: Option<&str>) -> Result<Option<Vec<u8>>, CatalogError> {
    let Some(url) = url else { return Ok(None) };
    let address = (url.to_owned(), key);
    let generation = COVER_GENERATION.load(Ordering::SeqCst);
    let cache = COVERS.get_or_init(Default::default);
    if let Some(cover) = cache.get(&address).await {
        return Ok(cover);
    }
    let response = http_response::get(url).await?.error_for_status()?;
    let cover = http_response::read(response, 8 * 1024 * 1024).await?;
    cache.insert(address, Some(cover.clone()), generation).await;
    Ok(Some(cover))
}

/// Browser downloads use the existing progress reporting.
#[cfg(target_arch = "wasm32")]
pub async fn download_remote_book(url: &str, progress: &impl Fn(ImportProgress)) -> Result<Vec<u8>, CatalogError> {
    download_with_progress(url, progress).await
}
