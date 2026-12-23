use crate::extract::{sync_error, AuthUser};
use crate::state::AppState;
use ::wire::typed as wire;
use account_contract::{DeleteLibraryResponse, LibraryDefinition, NotificationMessage};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use sync_common::LibraryId;
use sync_common::SyncExchangeRequest;

pub(super) async fn create_library(State(state): State<AppState>, user: AuthUser, headers: HeaderMap, body: Bytes) -> Result<Response, axum::http::StatusCode> {
    let request: LibraryDefinition = server_wire_http::decode_request(&headers, &body, wire::MAX_DECODED_REQUEST_BYTES)?;
    let outcome = state.sync.create_library(&user.user_id, &request).await.map_err(sync_error)?.ok_or_else(|| sync_error(server_postgres::SyncError::LibraryOwnershipConflict))?;
    if outcome.changed {
        state.notifications.publish(&user.user_id, Some(user.credential), NotificationMessage::LibrariesChanged);
    }
    server_wire_http::response(&headers, outcome.library)
}

pub(super) async fn rename_library(State(state): State<AppState>, user: AuthUser, headers: HeaderMap, body: Bytes) -> Result<Response, axum::http::StatusCode> {
    let request: LibraryDefinition = server_wire_http::decode_request(&headers, &body, wire::MAX_DECODED_REQUEST_BYTES)?;
    let outcome = state.sync.rename_library(&user.user_id, &request).await.map_err(sync_error)?.ok_or_else(|| sync_error(server_postgres::SyncError::LibraryOwnershipConflict))?;
    if outcome.changed {
        state.notifications.publish(&user.user_id, Some(user.credential), NotificationMessage::LibrariesChanged);
    }
    server_wire_http::response(&headers, outcome.library)
}

pub(super) async fn delete_library(State(state): State<AppState>, user: AuthUser, headers: HeaderMap, Path(library_id): Path<String>) -> Result<Response, axum::http::StatusCode> {
    let library_id = LibraryId::parse_str(&library_id).map_err(|_| axum::http::StatusCode::BAD_REQUEST)?;
    if state.sync.delete_library(&user.user_id, &library_id).await.map_err(sync_error)? {
        state.notifications.publish(&user.user_id, Some(user.credential), NotificationMessage::LibrariesChanged);
    }
    server_wire_http::response(&headers, DeleteLibraryResponse { library_id })
}

pub(super) async fn exchange_events(State(state): State<AppState>, user: AuthUser, headers: HeaderMap, body: Bytes) -> Result<Response, axum::http::StatusCode> {
    let request: SyncExchangeRequest = server_wire_http::decode_request(&headers, &body, wire::MAX_DECODED_REQUEST_BYTES)?;
    let library_id = request.library_id;
    let response = state.sync.exchange(&user.user_id, &request).await.map_err(sync_error)?;
    if request.mutations.len() > response.push.rejected.len() {
        state.notifications.publish(&user.user_id, Some(user.credential.clone()), NotificationMessage::LibraryChanged { library_id });
    }
    server_wire_http::response(&headers, response)
}
