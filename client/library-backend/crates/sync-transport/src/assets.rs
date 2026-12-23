use crate::api::{encoded_request, send};
use crate::state::SyncRequestError;
use content_address::BookId;
use sync_common::LibraryId;
use sync_common::api::assets::{
    BlobManifestEntry, BlobManifestRequest, BlobManifestResponse, PlaybackGrant, ThumbnailBatchDownloadRequest, ThumbnailBatchDownloadResponse, ThumbnailBatchEntry, ThumbnailBatchUploadRequest, ThumbnailPresenceRequest,
    ThumbnailPresenceResponse, validate_blob_manifest_response,
};
use url::{ParseError, Url};

/// HTTP and wire-format failures during asset transfers.
///
/// Clients keep ownership of file IO and downloads, while
/// this crate owns the sync service's HTTP status semantics.
#[derive(Debug, thiserror::Error)]
pub enum AssetResponseError {
    #[error("authentication access token was rejected")]
    AuthenticationRequired,
    #[error("book storage quota exceeded")]
    StorageQuotaExceeded,
    #[error("{0}")]
    Retryable(#[source] reqwest::Error),
    #[error("{0}")]
    Rejected(#[source] reqwest::Error),
    #[error("{0}")]
    Wire(#[source] sync_common::http::WireError),
    #[error("{0}")]
    Url(#[source] ParseError),
}

/// Applies the sync service's common status rules while preserving the body
/// for a streaming native client.
pub fn validate_streaming_asset_response(response: reqwest::Response) -> Result<reqwest::Response, AssetResponseError> {
    match classify_asset_status(response.status().as_u16()) {
        AssetStatus::Success => Ok(response),
        AssetStatus::AuthenticationRequired => Err(AssetResponseError::AuthenticationRequired),
        AssetStatus::StorageQuotaExceeded => Err(AssetResponseError::StorageQuotaExceeded),
        AssetStatus::Rejected => Err(AssetResponseError::Rejected(response.error_for_status().unwrap_err())),
        AssetStatus::Retryable => Err(AssetResponseError::Retryable(response.error_for_status().unwrap_err())),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum AssetStatus {
    Success,
    AuthenticationRequired,
    StorageQuotaExceeded,
    Retryable,
    Rejected,
}

/// Shared HTTP policy for reqwest responses and browser File uploads.
pub fn classify_asset_status(status: u16) -> AssetStatus {
    match status {
        401 => AssetStatus::AuthenticationRequired,
        507 => AssetStatus::StorageQuotaExceeded,
        0 | 408 | 429 | 500..=599 => AssetStatus::Retryable,
        400..=499 => AssetStatus::Rejected,
        _ => AssetStatus::Success,
    }
}

pub fn blob_endpoint(server_url: &Url, library_id: &LibraryId, book_id: &BookId) -> Result<Url, ParseError> {
    server_url.join(&format!("api/libraries/{library_id}/blobs/{book_id}"))
}

/// Playback authorization uses a bodyless POST and a small typed response.
pub async fn request_playback_grant(client: &reqwest::Client, server_url: &Url, access_token: &str, library_id: &LibraryId, book_id: &BookId) -> Result<PlaybackGrant, AssetResponseError> {
    let mut endpoint = blob_endpoint(server_url, library_id, book_id).map_err(AssetResponseError::Url)?;
    endpoint.set_path(&format!("{}/playback", endpoint.path()));
    let response = client.post(endpoint).bearer_auth(access_token).header(reqwest::header::ACCEPT, sync_common::http::MEDIA_TYPE).send().await.map_err(AssetResponseError::Retryable)?;
    let response = validate_streaming_asset_response(response)?;
    if !response.status().is_success() {
        return Err(AssetResponseError::Wire(sync_common::http::invalid("playback grant request did not succeed")));
    }
    let max_bytes = 16 * 1024;
    let bytes = crate::body::read(response, max_bytes).await.map_err(AssetResponseError::from)?;
    sync_common::http::decode(&bytes, max_bytes).map_err(AssetResponseError::Wire)
}

pub fn thumbnail_batch_endpoint(server_url: &Url, library_id: &LibraryId) -> Result<Url, ParseError> {
    server_url.join(&format!("api/libraries/{library_id}/thumbnail-batch"))
}
pub async fn thumbnail_presence(client: &reqwest::Client, server_url: &Url, access_token: &str, library_id: &LibraryId, book_ids: Vec<BookId>) -> Result<ThumbnailPresenceResponse, SyncRequestError> {
    send(client.post(server_url.join(&format!("api/libraries/{library_id}/thumbnails/presence"))?).bearer_auth(access_token), &ThumbnailPresenceRequest { book_ids }).await
}

pub async fn negotiate_blobs(client: &reqwest::Client, server_url: &Url, access_token: &str, library_id: &LibraryId, blobs: Vec<BlobManifestEntry>) -> Result<BlobManifestResponse, SyncRequestError> {
    let request = BlobManifestRequest { blobs };
    let response: BlobManifestResponse = send(client.post(server_url.join(&format!("api/libraries/{library_id}/blobs/negotiate"))?).bearer_auth(access_token), &request).await?;
    validate_blob_manifest_response(&request, &response).map_err(SyncRequestError::InvalidManifest)?;
    Ok(response)
}

pub async fn upload_book_stream_with_checksum(
    client: &reqwest::Client, server_url: &Url, access_token: &str, library_id: &LibraryId, identity: &BookId, checksum: Option<content_address::ContentHash>, content_length: u64, body: reqwest::Body,
) -> Result<(), AssetResponseError> {
    let mut request = client.put(blob_endpoint(server_url, library_id, identity).map_err(AssetResponseError::Url)?).bearer_auth(access_token).header(reqwest::header::CONTENT_LENGTH, content_length);
    if let Some(checksum) = checksum {
        request = request.header("x-bokheim-content-hash", checksum.to_hex());
    }
    let response = request.body(body).send().await.map_err(AssetResponseError::Retryable)?;
    validate_streaming_asset_response(response).map(drop)
}

pub async fn upload_thumbnail_batch(client: &reqwest::Client, server_url: &Url, access_token: &str, library_id: &LibraryId, thumbnails: Vec<ThumbnailBatchEntry>) -> Result<(), AssetResponseError> {
    let request = encoded_request(client.put(thumbnail_batch_endpoint(server_url, library_id).map_err(AssetResponseError::Url)?).bearer_auth(access_token), &ThumbnailBatchUploadRequest { thumbnails })
        .map_err(AssetResponseError::Wire)?;
    let response = request.send().await.map_err(AssetResponseError::Retryable)?;
    validate_streaming_asset_response(response).map(drop)
}

pub async fn download_thumbnail_batch(client: &reqwest::Client, server_url: &Url, access_token: &str, library_id: &LibraryId, book_ids: Vec<BookId>) -> Result<ThumbnailBatchDownloadResponse, AssetResponseError> {
    let request = encoded_request(client.post(thumbnail_batch_endpoint(server_url, library_id).map_err(AssetResponseError::Url)?).bearer_auth(access_token), &ThumbnailBatchDownloadRequest { book_ids }).map_err(AssetResponseError::Wire)?;
    let response = request.send().await.map_err(AssetResponseError::Retryable)?;
    let response = validate_streaming_asset_response(response)?;
    let bytes = crate::body::read(response, sync_common::api::assets::MAX_THUMBNAIL_BATCH_DOWNLOAD_BYTES).await.map_err(AssetResponseError::from)?;
    sync_common::http::decode(&bytes, sync_common::api::assets::MAX_THUMBNAIL_BATCH_DOWNLOAD_BYTES).map_err(AssetResponseError::Wire)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::{Body, Bytes},
        response::Response,
        routing::post,
    };
    use futures_util::StreamExt;
    use std::{convert::Infallible, time::Duration};
    use sync_common::{api::assets::MAX_THUMBNAIL_BATCH_DOWNLOAD_BYTES, transport::WireError};

    #[test]
    fn asset_endpoints_reject_opaque_origins_and_preserve_server_prefixes() {
        let library = LibraryId::from_u128(1);
        let hash = BookId::from_bytes([0xab; 32]);
        let invalid = Url::parse("data:text/plain,invalid-origin").unwrap();
        for endpoint in [blob_endpoint(&invalid, &library, &hash), thumbnail_batch_endpoint(&invalid, &library)] {
            assert_eq!(endpoint.unwrap_err(), ParseError::RelativeUrlWithCannotBeABaseBase);
        }
        let origin = Url::parse("https://example.com/reader/").unwrap();
        for (endpoint, path) in [(blob_endpoint(&origin, &library, &hash), format!("blobs/{hash}")), (thumbnail_batch_endpoint(&origin, &library), "thumbnail-batch".into())] {
            assert_eq!(endpoint.unwrap().as_str(), format!("https://example.com/reader/api/libraries/{library}/{path}"));
        }
    }

    #[tokio::test]
    async fn asset_requests_return_url_errors_before_sending() {
        let client = http_response::client();
        let origin = Url::parse("data:text/plain,invalid-origin").unwrap();
        let library = LibraryId::from_u128(1);
        let hash = BookId::from_bytes([0xab; 32]);
        let upload = upload_book_stream_with_checksum(&client, &origin, "test-token", &library, &hash, Some(content_address::ContentHash::from_bytes([1; 32])), 1, reqwest::Body::from("x")).await;
        assert!(matches!(upload, Err(AssetResponseError::Url(_))));
        let upload = upload_thumbnail_batch(&client, &origin, "test-token", &library, Vec::new()).await;
        assert!(matches!(upload, Err(AssetResponseError::Url(_))));
        let download = download_thumbnail_batch(&client, &origin, "test-token", &library, Vec::new()).await;
        assert!(matches!(download, Err(AssetResponseError::Url(_))));
    }

    #[tokio::test]
    async fn thumbnail_requests_preserve_methods_headers_and_payloads() {
        use axum::http::HeaderMap;
        use reqwest::header;
        use sync_common::http as wire;

        fn check_headers(headers: &HeaderMap) {
            assert_eq!(headers.get(header::AUTHORIZATION).unwrap(), "Bearer test-token");
            assert_eq!(headers.get(header::ACCEPT).unwrap(), wire::MEDIA_TYPE);
            assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), wire::MEDIA_TYPE);
        }
        fn thumbnail() -> ThumbnailBatchEntry {
            ThumbnailBatchEntry { book_id: BookId::from_bytes([0xab; 32]), bytes: vec![0, 128, 255] }
        }
        let app = Router::new().route(
            "/api/libraries/:id/thumbnail-batch",
            post(|headers: HeaderMap, body: Bytes| async move {
                check_headers(&headers);
                let request: ThumbnailBatchDownloadRequest = wire::decode(&body, wire::MAX_DECODED_REQUEST_BYTES).unwrap();
                assert_eq!(request.book_ids, vec![thumbnail().book_id]);
                wire::encode(&ThumbnailBatchDownloadResponse { thumbnails: vec![thumbnail()] }).unwrap()
            })
            .put(|headers: HeaderMap, body: Bytes| async move {
                check_headers(&headers);
                let request: ThumbnailBatchUploadRequest = wire::decode(&body, wire::MAX_DECODED_REQUEST_BYTES).unwrap();
                assert_eq!(request.thumbnails, vec![thumbnail()]);
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = http_response::client();
        let library_id = LibraryId::from_u128(1);
        upload_thumbnail_batch(&client, &origin, "test-token", &library_id, vec![thumbnail()]).await.unwrap();
        let response = download_thumbnail_batch(&client, &origin, "test-token", &library_id, vec![thumbnail().book_id]).await.unwrap();
        assert_eq!(response, ThumbnailBatchDownloadResponse { thumbnails: vec![thumbnail()] });
        server.abort();
    }

    #[tokio::test]
    async fn thumbnail_download_rejects_oversized_headers_before_waiting_for_the_body() {
        let app = Router::new().route(
            "/api/libraries/:id/thumbnail-batch",
            post(|| async {
                let body = futures_util::stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"x")) }).chain(futures_util::stream::pending());
                Response::builder().header("content-length", (MAX_THUMBNAIL_BATCH_DOWNLOAD_BYTES + 1).to_string()).body(Body::from_stream(body)).unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let response = tokio::time::timeout(Duration::from_secs(2), download_thumbnail_batch(&http_response::client(), &origin, "test-token", &LibraryId::from_u128(1), Vec::new())).await.unwrap();
        assert!(matches!(response, Err(AssetResponseError::Wire(WireError::TooLarge { limit })) if limit == MAX_THUMBNAIL_BATCH_DOWNLOAD_BYTES));
        server.abort();
    }
}
