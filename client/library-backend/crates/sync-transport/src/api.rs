use crate::SyncRequestError;
use client_platform_runtime::executor::timeout;
use reqwest::{RequestBuilder, header};
use std::time::Duration;
use sync_common::http as wire;
use sync_common::http::Contract;

pub(crate) fn encoded_request<T: Contract>(request: RequestBuilder, value: &T) -> Result<RequestBuilder, wire::WireError> {
    Ok(request.header(header::ACCEPT, wire::MEDIA_TYPE).header(header::CONTENT_TYPE, wire::MEDIA_TYPE).body(wire::encode(value)?))
}

pub(crate) async fn send<T: Contract, R: Contract>(request: RequestBuilder, value: &T) -> Result<R, SyncRequestError> {
    // Bound headers and response-body consumption together, on native and web.
    timeout(Duration::from_secs(60), async {
        let response = encoded_request(request, value)?.send().await?;
        let status = response.status();
        if matches!(status, reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::SERVICE_UNAVAILABLE) {
            if let Some(delay) = response.headers().get(header::RETRY_AFTER).and_then(|value| value.to_str().ok()).and_then(crate::state::retry_after) {
                return Err(SyncRequestError::RetryAfter { status, delay });
            }
        }
        let response = response.error_for_status()?;
        let bytes = crate::body::read(response, wire::MAX_DECODED_RESPONSE_BYTES).await.map_err(SyncRequestError::from)?;
        Ok(wire::decode(&bytes, wire::MAX_DECODED_RESPONSE_BYTES)?)
    })
    .await
    .unwrap_or(Err(SyncRequestError::TimedOut))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Bytes,
        extract::Path,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use reqwest::Url;

    #[tokio::test]
    async fn sync_requests_preserve_recovery_statuses_and_codec_errors() {
        let app = Router::new().route(
            "/:status",
            post(|Path(status): Path<u16>, headers: HeaderMap, body: Bytes| async move {
                assert_eq!(headers.get(header::ACCEPT).unwrap(), wire::MEDIA_TYPE);
                assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), wire::MEDIA_TYPE);
                wire::decode::<()>(&body, wire::MAX_DECODED_REQUEST_BYTES).unwrap();
                (StatusCode::from_u16(status).unwrap(), "service rejected request")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = http_response::client();

        for status in [401, 403, 410, 404, 500, 200] {
            let error = send::<_, ()>(client.post(origin.join(&status.to_string()).unwrap()), &()).await.unwrap_err();
            match status {
                401 | 403 => assert!(matches!(error, SyncRequestError::AuthenticationRequired)),
                410 => assert!(matches!(error, SyncRequestError::CursorRejected)),
                200 => assert!(matches!(error, SyncRequestError::Wire(_))),
                _ => assert!(matches!(error, SyncRequestError::Http(error) if error.status().unwrap().as_u16() == status)),
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn sync_exchange_transports_compact_payloads_and_book_hashes() {
        use crate::exchange_changes;
        use content_address::BookId;
        use sync_common::LibraryId;
        use sync_common::{
            ConflictRank, LibraryRevision, OpaquePublication, OpaqueStateEntry, PullStateResponse, PushMutationsResponse, ReplicaId, ReplicaSeq, StateAddress, StateDelivery, SyncCursor, SyncExchangeRequest, SyncExchangeResponse,
            VersionKey, Versioned,
        };

        let app = Router::new().route(
            "/api/sync/exchange",
            post(|headers: HeaderMap, body: Bytes| async move {
                assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), wire::MEDIA_TYPE);
                let request: SyncExchangeRequest = wire::decode(&body, wire::MAX_DECODED_REQUEST_BYTES).unwrap();
                assert_eq!(request.mutations.len(), 1);
                let publication = request.mutations.into_iter().next().unwrap();
                assert_eq!(publication.state.value.bytes, (0..128 * 1024).map(|byte| byte as u8).collect::<Vec<_>>());
                assert_eq!(publication.state.value.address.entity_key.book(), publication.state.value.book);
                wire::encode(&SyncExchangeResponse {
                    push: PushMutationsResponse { rejected: Vec::new() },
                    pull: PullStateResponse {
                        mutations: vec![StateDelivery { state: publication.state, revision: LibraryRevision::new(1).unwrap() }],
                        next_cursor: SyncCursor { generation: Some(LibraryId::from_u128(2)), field_revision: Some(LibraryRevision::new(1).unwrap()), ..SyncCursor::default() },
                        has_more: false,
                    },
                })
                .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let book = BookId::from_bytes([0xab; 32]);
        let state = Versioned {
            value: OpaqueStateEntry { address: StateAddress { kind: "reading_position".into(), entity_key: book.into(), entity_subkey: "epub".into() }, book: Some(book), bytes: (0..128 * 1024).map(|byte| byte as u8).collect() },
            version: VersionKey::new(1, ConflictRank::Update, ReplicaId::from_u128(1), ReplicaSeq::new(1).unwrap()),
        };
        let response = exchange_changes(
            &http_response::client(),
            &server_url,
            "test-token",
            LibraryId::from_u128(3),
            ReplicaId::from_u128(1),
            vec![OpaquePublication { publisher_seq: ReplicaSeq::new(1).unwrap(), state: state.clone() }],
            SyncCursor::default(),
        )
        .await
        .unwrap();
        assert_eq!(response.pull.mutations[0].state, state);
        assert_eq!(response.pull.next_cursor.generation, Some(LibraryId::from_u128(2)));
        server.abort();
    }
}
