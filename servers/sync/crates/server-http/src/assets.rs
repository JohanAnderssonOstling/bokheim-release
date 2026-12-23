use crate::extract::{AuthUser, asset_error};
use crate::state::AppState;
use ::wire::typed as wire;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use futures_util::{StreamExt, TryStreamExt};
use server_asset_store::AssetKind;
use std::collections::HashSet;
use sync_common::api::assets::{
    BlobManifestRequest, MAX_BLOB_MANIFEST_ENTRIES, MAX_THUMBNAIL_BATCH_BYTES, MAX_THUMBNAIL_BATCH_ENTRIES, ThumbnailBatchDownloadEntry, ThumbnailBatchDownloadRequest, ThumbnailBatchDownloadResponse,
    ThumbnailBatchUploadRequest,
};
use sync_common::{BookId, LibraryId};
use tokio_util::io::StreamReader;

const THUMBNAIL_BATCH_READ_CONCURRENCY: usize = 8;

mod ranges;
use ranges::response_headers;
pub(crate) use ranges::{stream_asset, stream_audio_track};

fn required_content_length(headers: &HeaderMap) -> Result<u64, StatusCode> {
    headers.get(header::CONTENT_LENGTH).ok_or(StatusCode::LENGTH_REQUIRED)?.to_str().ok().and_then(|value| value.parse::<u64>().ok()).ok_or(StatusCode::BAD_REQUEST)
}

async fn get(state: &AppState, user_id: &str, library_id: &LibraryId, kind: AssetKind, hash: &BookId, request_headers: &HeaderMap) -> Result<Response, StatusCode> {
    let Some(asset) = state.assets.open_from(user_id, library_id, kind, hash, 0).await.map_err(asset_error)? else {
        return Err(StatusCode::NOT_FOUND);
    };
    let mut response = stream_asset(asset, kind, request_headers, state.transfer_governor.clone(), user_id.to_owned()).await?;
    if kind == AssetKind::Book {
        if let Some(checksum) = state.assets.book_content_hash(user_id, library_id, hash).await.map_err(asset_error)? {
            response.headers_mut().insert("x-bokheim-content-hash", checksum.to_hex().parse().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
        }
    }
    Ok(response)
}

async fn put(state: &AppState, user_id: &str, library_id: &LibraryId, kind: AssetKind, hash: &BookId, headers: &HeaderMap, body: Body) -> Result<StatusCode, StatusCode> {
    let content_length = required_content_length(headers)?;
    if let Some(limit) = kind.max_bytes() {
        let len = content_length;
        if len > limit {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
    let governor = state.transfer_governor.clone();
    let throttled_user = user_id.to_string();
    let stream = body.into_data_stream().map_err(|error| std::io::Error::other(error.to_string())).and_then(move |chunk| {
        let governor = governor.clone();
        let user_id = throttled_user.clone();
        async move {
            governor.upload(&user_id, chunk.len()).await?;
            Ok(chunk)
        }
    });
    let reader = StreamReader::new(stream.boxed());
    if kind == AssetKind::Book {
        let checksum = headers.get("x-bokheim-content-hash").and_then(|value| value.to_str().ok()).and_then(|value| value.parse().ok()).ok_or(StatusCode::BAD_REQUEST)?;
        state.assets.put_book_with_checksum(user_id, library_id, hash, checksum, content_length, Box::new(reader)).await.map_err(asset_error)?;
    } else {
        state.assets.put(user_id, library_id, kind, hash, Some(content_length), Box::new(reader)).await.map_err(asset_error)?;
    }
    Ok(StatusCode::OK)
}

pub(super) async fn get_blob(State(state): State<AppState>, user: AuthUser, Path((library_id, hash)): Path<(LibraryId, BookId)>, headers: HeaderMap) -> Result<Response, StatusCode> {
    get(&state, &user.user_id, &library_id, AssetKind::Book, &hash, &headers).await
}

pub(super) async fn put_blob(State(state): State<AppState>, user: AuthUser, Path((library_id, hash)): Path<(LibraryId, BookId)>, headers: HeaderMap, body: Body) -> Result<StatusCode, StatusCode> {
    put(&state, &user.user_id, &library_id, AssetKind::Book, &hash, &headers, body).await
}

pub(super) async fn post_blob_manifest(State(state): State<AppState>, user: AuthUser, Path(library_id): Path<LibraryId>, headers: HeaderMap, body: Bytes) -> Result<Response, StatusCode> {
    let request: BlobManifestRequest = server_wire_http::decode_request(&headers, &body, wire::MAX_DECODED_REQUEST_BYTES)?;
    if request.blobs.len() > MAX_BLOB_MANIFEST_ENTRIES {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let response = state.assets.negotiate_books(&user.user_id, &library_id, request.blobs).await.map_err(asset_error)?;
    server_wire_http::response(&headers, response)
}

async fn put_thumbnail_batch_inner(state: &AppState, user_id: &str, library_id: &LibraryId, headers: HeaderMap, body: Body, content_length: u64) -> Result<StatusCode, StatusCode> {
    let body = to_bytes(body, MAX_THUMBNAIL_BATCH_BYTES + 1024 * 1024).await.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    if body.len() as u64 != content_length {
        return Err(StatusCode::BAD_REQUEST);
    }
    let request: ThumbnailBatchUploadRequest = server_wire_http::decode_request(&headers, &body, MAX_THUMBNAIL_BATCH_BYTES + 1024 * 1024)?;
    if request.thumbnails.is_empty() || request.thumbnails.len() > MAX_THUMBNAIL_BATCH_ENTRIES {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut seen = HashSet::with_capacity(request.thumbnails.len());
    let mut total = 0_usize;
    for thumbnail in request.thumbnails {
        if !seen.insert(thumbnail.book_id) || !sync_common::is_stored_thumbnail(&thumbnail.bytes) {
            return Err(StatusCode::BAD_REQUEST);
        }
        total = total.checked_add(thumbnail.bytes.len()).ok_or(StatusCode::PAYLOAD_TOO_LARGE)?;
        if total > MAX_THUMBNAIL_BATCH_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        state.assets.put_thumbnail(user_id, library_id, &thumbnail.book_id, &thumbnail.bytes).await.map_err(asset_error)?;
    }
    Ok(StatusCode::OK)
}

pub(super) async fn put_thumbnail_batch(State(state): State<AppState>, user: AuthUser, Path(library_id): Path<LibraryId>, headers: HeaderMap, body: Body) -> Result<StatusCode, StatusCode> {
    let content_length = required_content_length(&headers)?;
    if content_length > (MAX_THUMBNAIL_BATCH_BYTES + 1024 * 1024) as u64 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let _permit = state.thumbnail_uploads.acquire(&user.user_id, content_length).ok_or(StatusCode::TOO_MANY_REQUESTS)?;
    match tokio::time::timeout(server_asset_store::MAX_THUMBNAIL_UPLOAD_DURATION, put_thumbnail_batch_inner(&state, &user.user_id, &library_id, headers, body, content_length)).await {
        Ok(result) => result,
        Err(_) => Err(StatusCode::REQUEST_TIMEOUT),
    }
}

pub(super) async fn post_thumbnail_batch(State(state): State<AppState>, user: AuthUser, Path(library_id): Path<LibraryId>, headers: HeaderMap, body: Bytes) -> Result<Response, StatusCode> {
    let request: ThumbnailBatchDownloadRequest = server_wire_http::decode_request(&headers, &body, wire::MAX_DECODED_REQUEST_BYTES)?;
    if request.book_ids.is_empty() || request.book_ids.len() > MAX_THUMBNAIL_BATCH_ENTRIES {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut seen = HashSet::with_capacity(request.book_ids.len());
    if request.book_ids.iter().any(|hash| !seen.insert(*hash)) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let assets = &state.assets;
    let user_id = &user.user_id;
    let loaded = futures_util::stream::iter(request.book_ids.into_iter().map(|hash| async move {
        let thumbnail = assets.thumbnail(user_id, &library_id, &hash).await.map_err(asset_error)?;
        Ok::<_, StatusCode>((hash, thumbnail))
    }))
    .buffer_unordered(THUMBNAIL_BATCH_READ_CONCURRENCY)
    .try_collect::<Vec<_>>()
    .await?;

    // Requested covers left out of the response are ones this account lacks.
    let mut response = ThumbnailBatchDownloadResponse { thumbnails: Vec::new() };
    let mut total = 0_usize;
    for (hash, bytes) in loaded {
        let Some(bytes) = bytes else { continue };
        total = total.checked_add(bytes.len()).ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        if total > MAX_THUMBNAIL_BATCH_BYTES {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        response.thumbnails.push(ThumbnailBatchDownloadEntry { book_id: hash, bytes });
    }
    server_wire_http::response(&headers, response)
}

pub(super) async fn post_thumbnail_presence(State(state): State<AppState>, user: AuthUser, Path(library_id): Path<LibraryId>, headers: HeaderMap, body: Bytes) -> Result<Response, StatusCode> {
    let request: sync_common::api::assets::ThumbnailPresenceRequest = server_wire_http::decode_request(&headers, &body, wire::MAX_DECODED_REQUEST_BYTES)?;
    if request.book_ids.is_empty() || request.book_ids.len() > sync_common::api::assets::MAX_THUMBNAIL_PRESENCE_ENTRIES {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut seen = HashSet::with_capacity(request.book_ids.len());
    if request.book_ids.iter().any(|hash| !seen.insert(*hash)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let present = state.assets.thumbnail_presence(&user.user_id, &library_id, &request.book_ids).await.map_err(asset_error)?;
    server_wire_http::response(&headers, sync_common::api::assets::ThumbnailPresenceResponse { present })
}

#[cfg(test)]
mod tests {
    use super::ranges::{ByteRange, parse_range};
    use super::response_headers;
    use crate::bandwidth::TransferGovernor;
    use axum::http::{StatusCode, header};
    use server_asset_store::AssetKind;
    use std::io::Cursor;
    use sync_common::BookId;

    #[tokio::test]
    async fn audio_track_ranges_are_relative_to_the_mp3_entry() {
        let book_id = BookId::from_bytes([0xcc; 32]);
        let asset = server_asset_store::StoredAsset { reader: Box::new(Cursor::new(b"zip!TRACKaudio!tail".to_vec())), total_len: 19, offset: 0, book_id };
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::RANGE, "bytes=2-5".parse().unwrap());
        let response = super::stream_audio_track(asset, 4, 10, &headers, TransferGovernor::new(Default::default()), "test".into()).await.unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers().get(header::CONTENT_RANGE).unwrap(), "bytes 2-5/10");
        assert_eq!(response.headers().get(header::CONTENT_TYPE).unwrap(), "audio/mpeg");
        assert_eq!(axum::body::to_bytes(response.into_body(), 1024).await.unwrap().as_ref(), b"ACKa");
    }

    #[tokio::test]
    async fn range_responses_are_bound_to_the_content_hash() {
        let book_id = BookId::from_bytes([0xbb; 32]);
        let payload = b"0123456789abcdef";
        for (range, validator, expected) in [("bytes=4-7", format!("\"{book_id}\""), StatusCode::PARTIAL_CONTENT), ("bytes=4-7", "\"old-revision\"".into(), StatusCode::OK)] {
            let asset = server_asset_store::StoredAsset { reader: Box::new(Cursor::new(payload.to_vec())), total_len: payload.len() as u64, offset: 0, book_id };
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(header::RANGE, range.parse().unwrap());
            headers.insert(header::IF_RANGE, validator.parse().unwrap());
            let response = super::stream_asset(asset, AssetKind::Book, &headers, TransferGovernor::new(Default::default()), "test".into()).await.unwrap();
            assert_eq!(response.status(), expected);
            assert_eq!(response.headers().get(header::ETAG).unwrap().to_str().unwrap(), format!("\"{book_id}\""));
            let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(bytes.as_ref(), if expected == StatusCode::OK { payload.as_slice() } else { &payload[4..8] });
        }
        let asset = server_asset_store::StoredAsset { reader: Box::new(Cursor::new(payload.to_vec())), total_len: payload.len() as u64, offset: 0, book_id };
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::RANGE, "bytes=18446744073709551615-".parse().unwrap());
        assert_eq!(super::stream_asset(asset, AssetKind::Book, &headers, TransferGovernor::new(Default::default()), "test".into()).await.unwrap_err(), StatusCode::RANGE_NOT_SATISFIABLE);
    }
}
