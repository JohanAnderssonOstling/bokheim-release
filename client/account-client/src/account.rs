use crate::http::{authenticated_request, decode_response, with_body};
use crate::session::{AuthError, Session};
use account_contract::{AccountSnapshotResponse, DeleteLibraryResponse, LibraryDefinition, LibraryId};
use reqwest::Method;

pub async fn account_snapshot(session: &Session) -> Result<AccountSnapshotResponse, AuthError> {
    decode_response(authenticated_request(session, Method::GET, "api/account/snapshot")?).await
}

pub async fn create_library(session: &Session, library_id: LibraryId, library_name: String) -> Result<LibraryDefinition, AuthError> {
    let request = LibraryDefinition { library_id, library_name };
    decode_response(with_body(authenticated_request(session, Method::POST, "api/libraries")?, &request)?).await
}

pub async fn rename_library(session: &Session, library_id: LibraryId, library_name: String) -> Result<LibraryDefinition, AuthError> {
    let request = LibraryDefinition { library_id, library_name };
    decode_response(with_body(authenticated_request(session, Method::PUT, "api/libraries")?, &request)?).await
}

pub async fn delete_library(session: &Session, library_id: &LibraryId) -> Result<DeleteLibraryResponse, AuthError> {
    decode_response(authenticated_request(session, Method::DELETE, &format!("api/libraries/{library_id}"))?).await
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::Url;
    use account_contract::http as wire;
    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::Path;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::{delete, post};

    const TEST_TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const LIBRARY_ID: &str = "00000000-0000-4000-8000-000000000001";

    fn check_auth(headers: &HeaderMap) {
        assert_eq!(headers.get(header::AUTHORIZATION).unwrap(), format!("Bearer {TEST_TOKEN}").as_str());
        assert_eq!(headers.get(header::ACCEPT).unwrap(), wire::MEDIA_TYPE);
    }

    async fn write_library(method: Method, headers: HeaderMap, body: Bytes) -> Vec<u8> {
        check_auth(&headers);
        assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), wire::MEDIA_TYPE);
        let request: LibraryDefinition = wire::decode(&body, wire::MAX_DECODED_REQUEST_BYTES).unwrap();
        assert_eq!(request.library_id.to_string(), LIBRARY_ID);
        assert_eq!(request.library_name, if method == Method::POST { "Classics" } else { "Renamed" });
        wire::encode(&LibraryDefinition { library_id: request.library_id, library_name: request.library_name }).unwrap()
    }

    #[tokio::test]
    async fn account_mutations_preserve_methods_headers_bodies_and_status_errors() {
        let app = Router::new().route("/api/libraries", post(write_library).put(write_library)).route(
            "/api/libraries/:id",
            delete(|Path(id): Path<LibraryId>, headers: HeaderMap| async move {
                check_auth(&headers);
                assert!(headers.get(header::CONTENT_TYPE).is_none());
                if id.is_nil() {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                assert_eq!(id.to_string(), LIBRARY_ID);
                wire::encode(&DeleteLibraryResponse { library_id: id }).unwrap().into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let session = Session::try_new(origin, "user-1".into(), "reader@example.com".into(), TEST_TOKEN.into(), i64::MAX - 1, "r".repeat(43), i64::MAX).unwrap();
        let id = LIBRARY_ID.parse().unwrap();

        assert_eq!(create_library(&session, id, "Classics".into()).await.unwrap(), LibraryDefinition { library_id: id, library_name: "Classics".into() });
        assert_eq!(rename_library(&session, id, "Renamed".into()).await.unwrap(), LibraryDefinition { library_id: id, library_name: "Renamed".into() });
        assert_eq!(delete_library(&session, &id).await.unwrap().library_id, id);
        assert!(delete_library(&session, &LibraryId::nil()).await.unwrap_err().is_unauthorized());
        server.abort();
    }
}
