//! Browser readers are built directly and retain their local resources.
use super::browser::LocalBookReader;
use super::*;
use crate::library::{LibraryHandle, PlaybackLocation, browser_audiobook};
use book_access::{FetchFuture, remote_file};
use client_platform_web::{
    range_reader::ReaderLease,
    transport::resources::AsyncCallback,
    web_storage::{self, FileReader},
};
use operation_failure::OperationError;
use remote_book_access::direct_audio_source;

pub(super) async fn local(handle: &LibraryHandle, _storage: &AssetStore, hash: BookId, info: &LocalBookInfo) -> Result<Option<ResolvedBook>, LibraryError> {
    let library = &handle.owner.resources;
    let Some(physical) = library.database.query(move |database| database.browser_book_file(hash)).await? else { return Ok(None) };
    let file = web_storage::open_physical(physical).await?;
    if matches!(info.format, BookFormat::M4b | BookFormat::Mp3Folder) {
        return audio(handle, hash, Some(file)).await.map(Some);
    }
    let metadata = if info.format == BookFormat::Pdf { library.database.query(move |database| database.pdf_metadata(&hash)).await? } else { None };
    let (length, reader) = crate::executor::run_blocking(move || ReaderLease::new(file)).await??;
    let lease = Arc::new(LocalBookReader::new(reader));
    let fetch = move |offset, length| -> FetchFuture<'static, Result<Vec<u8>, OperationError>> { Box::pin(lease.clone().read(offset, length)) };
    let book = if info.format == BookFormat::Pdf {
        ResolvedBook::Pdf(PdfBook { reader: remote_file::browser_reader(length, Vec::new(), fetch)?, metadata })
    } else {
        ResolvedBook::Document(DocumentBook::from_async_source(DocumentFormat::try_from(info.format)?, AsyncBookSource::browser(length, Vec::new(), fetch)?))
    };
    Ok(Some(book))
}

pub(super) async fn remote(handle: &LibraryHandle, _storage: &AssetStore, hash: BookId, info: &LocalBookInfo) -> Result<ResolvedBook, LibraryError> {
    if matches!(info.format, BookFormat::M4b | BookFormat::Mp3Folder) {
        return audio(handle, hash, None).await;
    }
    let library = &handle.owner.resources;
    if info.format == BookFormat::Pdf {
        let (source, prefix) = describe_remote_file(&library.http_client, &library.account, library.id, hash).await?;
        let length = source.length;
        let fetch = remote_file::browser_bundle_fetch(batch_fetch(handle.clone(), source))?;
        let reader = book_access::pdf_bundle::open(length, prefix, fetch).map_err(|error| OperationError::from_classified(&error))?;
        return Ok(ResolvedBook::Pdf(PdfBook { reader, metadata: library.database.query(move |database| database.pdf_metadata(&hash)).await? }));
    }
    let format = DocumentFormat::try_from(info.format)?;
    let source = handle.remote_document_source(hash, format, true).await?;
    Ok(ResolvedBook::Document(DocumentBook::from_remote_source(format, source)))
}

pub(super) fn range_fetch(library: LibraryHandle, source: book_access::RemoteFile) -> impl Fn(u64, usize) -> FetchFuture<'static, Result<Vec<u8>, OperationError>> {
    move |offset, length| {
        let library = library.clone();
        let source = source.clone();
        Box::pin(async move { library.read_file_range(source, offset, length).await.map_err(|error| OperationError::from_classified(&error)) })
    }
}

pub(super) fn batch_fetch(library: LibraryHandle, source: book_access::RemoteFile) -> impl Fn(Vec<(u64, usize)>) -> FetchFuture<'static, Result<Vec<u8>, OperationError>> {
    move |ranges| {
        let library = library.clone();
        let source = source.clone();
        Box::pin(async move { library.read_file_ranges(source, ranges).await.map_err(|error| OperationError::from_classified(&error)) })
    }
}

async fn audio(handle: &LibraryHandle, hash: BookId, file: Option<FileReader>) -> Result<ResolvedBook, LibraryError> {
    let library = &handle.owner.resources;
    let metadata = library.database.query(move |database| database.audiobook_playback_metadata(&hash)).await?;
    let (source, lease) = browser_audiobook::prepare(hash, metadata, file, direct_audio_source(&library.http_client, &library.account, library.id, hash)).await?;
    let renew = matches!(&source.location, PlaybackLocation::Direct(_)).then(|| {
        let library = handle.clone();
        AsyncCallback::new(move || {
            let library = library.clone();
            async move {
                let direct = library.renew_remote_audio(hash).await.map_err(|error| OperationError::from_classified(&error).into_js())?;
                client_platform_web::audiobook::playback_config(&direct).map_err(|error| error.context("Invalid direct playback configuration").into_js())
            }
        })
    });
    Ok(ResolvedBook::Audiobook(AudiobookBook { source, renew, _lease: lease }))
}

pub type AudiobookBook = browser_audiobook::BrowserAudiobook;
