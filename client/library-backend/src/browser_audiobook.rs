//! Local media retains a storage lease. Remote media uses a playback grant.

use crate::LibraryError;
use crate::library::DirectPlayback;
pub use crate::library::{PlaybackLocation, PlaybackSource};
use book_access::RemoteFileError;
use book_model::BookFormat;
use client_platform_web::transport::resources::{AsyncCallback, LocalMediaLease};
use client_platform_web::web_storage::FileReader;
use content_address::BookId;
use library_model::PlaybackMetadata;
use operation_failure::OperationError;
use std::future::Future;
use wasm_bindgen::JsValue;

pub struct BrowserAudiobook {
    pub source: PlaybackSource,
    pub(crate) renew: Option<AsyncCallback>,
    pub(crate) _lease: Option<LocalMediaLease>,
}

impl BrowserAudiobook {
    pub fn renewal(&self) -> JsValue {
        self.renew.as_ref().map(|renew| renew.value()).unwrap_or(JsValue::UNDEFINED)
    }
    pub fn direct_config(&self) -> Result<JsValue, OperationError> {
        let PlaybackLocation::Direct(config) = &self.source.location else { return Ok(JsValue::UNDEFINED) };
        client_platform_web::audiobook::playback_config(config)
    }
}

/// Remote authorization is polled only when no local file was supplied.
pub(crate) async fn prepare(
    book: BookId, metadata: Option<PlaybackMetadata>, file: Option<FileReader>, remote: impl Future<Output = Result<DirectPlayback, RemoteFileError>>,
) -> Result<(PlaybackSource, Option<LocalMediaLease>), LibraryError> {
    let mut metadata = metadata.ok_or("audiobook addition has no valid playback facts")?;
    let format = metadata.format;
    if !matches!(format, BookFormat::M4b | BookFormat::Mp3Folder) {
        return Err("book is not an audiobook".into());
    }
    // Playback uses persisted facts without waiting for optional artwork.
    let (location, local_lease) = match file {
        Some(file) if format == BookFormat::Mp3Folder => {
            if metadata.tracks.is_empty() {
                return Err("audiobook track index does not match the local book".into());
            }
            let (file, members) = client_platform_runtime::executor::run_blocking(move || {
                let mut file = file;
                let members = audiobook_archive::archived_tracks(&mut file)?;
                Ok::<_, std::io::Error>((file, members))
            })
            .await??;
            if members.len() != metadata.tracks.len() {
                return Err("local audiobook track count differs from its metadata".into());
            }
            for (track, member) in metadata.tracks.iter_mut().zip(members) {
                if track.name != member.name || track.length != member.length {
                    return Err("local audiobook tracks differ from their metadata".into());
                }
                track.offset = member.offset;
                if !track.valid() {
                    return Err("Downloaded audiobook has an invalid track index".into());
                }
            }
            let ranges = metadata.tracks.iter().map(|track| track.offset..track.offset + track.length);
            let (urls, lease) = client_platform_web::transport::resources::local_track_media_lease(file, ranges).await?;
            (PlaybackLocation::LocalTracks(urls), Some(lease))
        }
        Some(file) => {
            let (url, lease) = client_platform_web::transport::resources::local_media_lease(file).await?;
            (PlaybackLocation::LocalUrl(url), Some(lease))
        }
        None => {
            let source = remote.await?;
            if format == BookFormat::Mp3Folder && (metadata.tracks.is_empty() || source.book_id != book) {
                return Err("audiobook track index does not match the playback archive".into());
            }
            (PlaybackLocation::Direct(source), None)
        }
    };
    Ok((PlaybackSource { metadata, location }, local_lease))
}
