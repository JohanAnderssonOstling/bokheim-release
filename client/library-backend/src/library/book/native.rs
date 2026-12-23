//! Native book readers, filesystem availability, and playback resources.

use super::*;
use crate::asset_store::AssetStore;
use crate::database::LibraryDatabase;
use crate::library::downloads::persistent_download_state;
use crate::library::ResolvedBook;
use crate::library::{DocumentBook, LibraryResources};
use crate::placement::FileScope;
use crate::DownloadState;
use book_access::{FetchFuture, RemoteFileError};
#[cfg(target_os = "android")]
use client_platform_runtime::filesystem as fs;
use library_model::RelativeBookPath;
use remote_book_access::RemoteBookAccess;

pub(super) async fn local(library: &LibraryResources, storage: &AssetStore, hash: BookId, info: &LocalBookInfo) -> Result<Option<ResolvedBook>, LibraryError> {
    let download = persistent_download_state(&library.database, storage, hash).await?;
    if !matches!(download, DownloadState::Downloaded) {
        return Ok(None);
    }
    let book = match info.format {
        BookFormat::Mp3Folder => library.prepare_audiobook_track(storage, hash, 0).await.map(ResolvedBook::Audiobook)?,
        BookFormat::Epub | BookFormat::Mobi | BookFormat::Fb2 | BookFormat::Cbz => {
            let path = info.path.clone().ok_or("book placement not found")?;
            let source = open_with_replay(&library.database, storage, hash, path, |path| storage.open_async_book_at_path(path)).await?.ok_or("book content is not downloaded")?;
            ResolvedBook::Document(DocumentBook::from_async_source(DocumentFormat::try_from(info.format)?, source))
        }
        BookFormat::Pdf => {
            let path = info.path.clone().ok_or("book placement not found")?;
            ResolvedBook::Pdf(local_pdf(&library.database, storage, hash, path).await?)
        }
        BookFormat::M4b => {
            let path = info.path.clone().ok_or("book placement not found")?;
            #[cfg(target_os = "android")]
            let playback_file = storage.open_playback_file(&path).await?;
            #[cfg(target_os = "android")]
            let reader = if let Some(file) = &playback_file { Some(Box::new(file.try_clone()?) as BoxedBookReader) } else { storage.open_book_at_path(path).await? };
            #[cfg(not(target_os = "android"))]
            let reader = open_with_replay(&library.database, storage, hash, path, |path| async move { storage.open_book_at_path(path).await }).await?;
            ResolvedBook::Audiobook(AudiobookBook {
                reader: reader.ok_or("book content is not downloaded")?,
                stream_control: None,
                #[cfg(target_os = "android")]
                playback_file,
            })
        }
    };
    Ok(Some(book))
}

// Pin a file revision and its matching metadata while publication is excluded.
// The returned reader retains its file handle, not the book lease: exports can
// atomically replace the library file while this reader keeps the old revision.
async fn local_pdf(db: &LibraryDatabase, assets: &AssetStore, hash: BookId, path: RelativeBookPath) -> Result<PdfBook, LibraryError> {
    let opened = open_with_replay(db, assets, hash, path, |path: RelativeBookPath| async move {
        let Some(reader) = assets.open_book_at_path(path.clone()).await? else { return Ok(None) };
        let owned_relative_path = (path.as_str()).to_owned();
        let metadata = db.query(move |database| database.local_pdf_metadata(&hash, &owned_relative_path)).await?;
        Ok::<_, LibraryError>(Some((reader, metadata)))
    })
    .await?;
    let (reader, metadata) = opened.ok_or("book content is not downloaded")?;
    Ok(PdfBook { reader, metadata })
}

// A placement move can land between reading `info.path` and opening it.
// Drain pending work, then try remembered physical paths before live targets:
// sync may have moved the logical placement while local bytes remain at source.
async fn open_with_replay<T, E: Into<LibraryError>, F: std::future::Future<Output = Result<Option<T>, E>> + Send>(
    db: &LibraryDatabase, assets: &AssetStore, book_id: BookId, path: RelativeBookPath, mut open: impl FnMut(RelativeBookPath) -> F + Send,
) -> Result<Option<T>, LibraryError> {
    if let Some(reader) = open(path).await.map_err(Into::into)? {
        return Ok(Some(reader));
    }
    let _ = crate::placement::finish_file_changes(assets, db, FileScope::Books(vec![book_id], Vec::new())).await.1;
    for path in db.query(move |database| database.book_paths(&book_id)).await? {
        if let Some(reader) = open(path).await.map_err(Into::into)? {
            return Ok(Some(reader));
        }
    }
    Ok(None)
}

pub(super) async fn remote(handle: &LibraryHandle, storage: &AssetStore, hash: BookId, info: &LocalBookInfo) -> Result<ResolvedBook, LibraryError> {
    let library = &handle.owner.resources;
    match info.format {
        BookFormat::Mp3Folder => library.prepare_audiobook_track(storage, hash, 0).await.map(ResolvedBook::Audiobook),
        BookFormat::Epub | BookFormat::Mobi | BookFormat::Fb2 | BookFormat::Cbz => {
            let format = DocumentFormat::try_from(info.format)?;
            let source = handle.remote_document_source(hash, format, true).await?;
            Ok(ResolvedBook::Document(DocumentBook::from_remote_source(format, source)))
        }
        BookFormat::Pdf | BookFormat::M4b => {
            let (source, prefix) = describe_remote_file(&library.http_client, &library.account, library.id, hash).await?;
            let length = source.length;
            let access = RemoteBookAccess::new(library.http_client.clone(), library.account.clone(), library.id, source);
            if info.format == BookFormat::Pdf {
                let fetch = book_access::remote_file::native_bundle_fetch(access.batch_fetch())?;
                let reader = book_access::pdf_bundle::open(length, prefix, fetch)?;
                return Ok(ResolvedBook::Pdf(PdfBook { reader, metadata: library.database.query(move |database| database.pdf_metadata(&hash)).await? }));
            }
            let (reader, stream_control) = book_access::remote_file::native_audio_reader(length, prefix, access.fetch())?;
            Ok(ResolvedBook::Audiobook(AudiobookBook {
                reader,
                stream_control: Some(stream_control),
                #[cfg(target_os = "android")]
                playback_file: None,
            }))
        }
    }
}

impl LibraryResources {
    pub(crate) async fn prepare_audiobook_track(&self, storage: &AssetStore, hash: BookId, index: usize) -> Result<AudiobookBook, LibraryError> {
        let info = self.database.query(move |database| database.local_book_info(&hash)).await?;
        if info.format != BookFormat::Mp3Folder {
            return Err(LibraryError::from("book is not an MP3 folder"));
        }
        let owned_hash = hash;
        let track = self.database.query(move |database| database.audiobook_tracks(&owned_hash)).await?.into_iter().nth(index).ok_or_else(|| LibraryError::from("audiobook track is unavailable"))?;
        if !track.valid() {
            return Err(LibraryError::from("audiobook track index is invalid"));
        }
        if matches!(persistent_download_state(&self.database, storage, hash).await?, DownloadState::Downloaded) {
            let path = info.path.ok_or_else(|| LibraryError::from("audiobook placement is unavailable"))?;
            let reader = open_with_replay(&self.database, storage, hash, path, async |path| storage.open_audiobook_track(path, track.name.clone()).await).await?;
            if let Some(reader) = reader {
                return Ok(AudiobookBook {
                    reader,
                    stream_control: None,
                    #[cfg(target_os = "android")]
                    playback_file: None,
                });
            }
        }
        let (source, archive_prefix) = describe_remote_file(&self.http_client, &self.account, self.id, hash).await?;
        let archive_length = source.length;
        let access = RemoteBookAccess::new(self.http_client.clone(), self.account.clone(), self.id, source);
        let archive = book_access::remote_file::native_reader(archive_length, archive_prefix, access.clone().fetch())?;
        let member = client_platform_runtime::executor::run_blocking(move || audiobook_archive::archived_track(archive, index)).await??;
        if member.name != track.name || member.length != track.length || member.offset.checked_add(member.length).is_none_or(|end| end > archive_length) {
            return Err(LibraryError::from("remote audiobook track differs from its metadata"));
        }
        let prefix = access.read(member.offset, member.length.min(64 * 1024) as usize).await?;
        let base = member.offset;
        let length = member.length;
        let fetch = move |offset: u64, count: usize| {
            let access = access.clone();
            Box::pin(async move {
                if offset.checked_add(count as u64).is_none_or(|end| end > length) {
                    return Err(RemoteFileError::Failed("audiobook track range is invalid".into()));
                }
                access.read(base + offset, count).await
            }) as FetchFuture<'static, Result<Vec<u8>, RemoteFileError>>
        };
        let (reader, stream_control) = book_access::remote_file::native_audio_reader(length, prefix, fetch)?;
        Ok(AudiobookBook {
            reader,
            stream_control: Some(stream_control),
            #[cfg(target_os = "android")]
            playback_file: None,
        })
    }
}

pub struct AudiobookBook {
    pub reader: crate::library::BoxedBookReader,
    pub stream_control: Option<crate::library::AudioStreamControl>,
    #[cfg(target_os = "android")]
    pub playback_file: Option<fs::File>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::lifecycle::concurrency_tests::fixture;
    use book_inspection::InspectedBook;
    use book_model::BookRecord;
    use futures_util::io::AsyncReadExt;
    use library_database::BookRegistration;
    use library_model::{LibraryId, PublishedStagedBook, ROOT_DIR_ID};
    use std::io::Read;

    #[tokio::test]
    async fn local_readers_recover_a_stale_path_after_a_placement_move() {
        for format in [BookFormat::Epub, BookFormat::Pdf, BookFormat::M4b] {
            let root = tempfile::tempdir().unwrap();
            let (service, _handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
            let library = &service;
            let bytes = b"local book bytes";
            let hash = BookId::from_initial_content((blake3::hash(bytes)).into());
            let name = format!("Book.{}", format.canonical_extension());
            std::fs::write(root.path().join(&name), bytes).unwrap();
            let owned_import = BookRegistration {
                source_identity: None,
                content: library_model::ObservedBookContent::File(content_address::ContentHash::try_from(hash.as_bytes()).unwrap()),
                parent_id: ROOT_DIR_ID,
                format,
                book_id: hash,
                size_bytes: bytes.len() as u64,
                metadata: Some(
                    library_database::prepare_book_addition(&hash, format, InspectedBook { pdf: None, audiobook: None, metadata: BookRecord { metadata: Default::default(), description: String::new() }, toc: Vec::new() }).unwrap(),
                ),
                published: PublishedStagedBook { physical_size_bytes: None, name: name.clone(), relative_path: format!("/{name}"), published: true, fingerprint: None },
            };
            library.database.run(move |database| database.register_book(owned_import, false, None)).await.unwrap();
            let stale = library.database.run(move |database| database.local_book_info(&hash)).await.unwrap();
            let destination = _handle.create_directory(ROOT_DIR_ID, "Moved".into()).await.unwrap();
            _handle.move_book_placement(hash, ROOT_DIR_ID, destination).await.unwrap();
            assert!(!root.path().join(&name).exists());

            let opened = local(library, &library.storage, hash, &stale).await.unwrap().expect("the moved book remains downloaded");
            let mut content = Vec::new();
            match opened {
                ResolvedBook::Pdf(mut book) => {
                    book.reader.read_to_end(&mut content).unwrap();
                }
                ResolvedBook::Document(document) => {
                    document.source.reader().read_to_end(&mut content).await.unwrap();
                }
                ResolvedBook::Audiobook(mut book) => {
                    book.reader.read_to_end(&mut content).unwrap();
                }
            };
            assert_eq!(content, bytes);
        }
    }
}
