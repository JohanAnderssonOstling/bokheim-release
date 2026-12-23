use book_model::EpubCfi;
use book_model::BookLocation;
use super::*;
use crate::app::data::AppDataLocation;
use crate::host::BackendLaunch;
use account_contract::{AccountIdentity, AuthResponse, PasswordCredentials};
use library_backend::LibraryClient;
use library_model::ROOT_DIR_ID;
use std::fs;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LOCAL_EPUB: &[u8] = include_bytes!("../../../../library-backend/tests/fixtures/cloud-cover.epub");
const REMOTE_EPUB: &[u8] = include_bytes!("../../../../library-backend/crates/book-inspection/tests/fixtures/malformed-language.epub");

#[tokio::test]
async fn cloud_storage_changes_preserve_identity_and_retry_failed_downloads() {
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_url: account_client::Url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
    let fail_reads = Arc::new(AtomicBool::new(true));
    let deletions = Arc::new(AtomicUsize::new(0));
    let server_fail_reads = fail_reads.clone();
    let server_deletions = deletions.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                if stream.read_exact(&mut byte).await.is_err() {
                    break;
                }
                request.extend(byte);
            }
            if !request.ends_with(b"\r\n\r\n") {
                continue;
            }
            let request = String::from_utf8(request).unwrap();
            let length = request.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length: ").and_then(|value| value.parse::<usize>().ok())).unwrap_or(0);
            let mut request_body = vec![0; length];
            if stream.read_exact(&mut request_body).await.is_err() {
                continue;
            }
            let mut words = request.split_whitespace();
            let method = words.next().unwrap();
            let path = words.next().unwrap();
            let (status, extra_headers, body) = if method == "DELETE" {
                server_deletions.fetch_add(1, Ordering::SeqCst);
                let id = path.rsplit('/').next().unwrap().parse().unwrap();
                ("200 OK", format!("Content-Type: {}\r\n", sync_common::http::MEDIA_TYPE), sync_common::http::encode(&account_contract::DeleteLibraryResponse { library_id: id }).unwrap())
            } else if method == "GET" && path == "/api/account/snapshot" {
                let response = account_contract::AccountSnapshotResponse {
                    libraries: Vec::new(),
                    deleted_library_ids: Vec::new(),
                    storage: account_contract::StorageUsage { used_bytes: 0, reserved_bytes: 0, quota_bytes: u64::MAX },
                    library_storage: Vec::new(),
                };
                ("200 OK", format!("Content-Type: {}\r\n", sync_common::http::MEDIA_TYPE), sync_common::http::encode(&response).unwrap())
            } else if method == "POST" && path == "/api/auth/login" {
                let login: PasswordCredentials = sync_common::http::decode(&request_body, 8 * 1024 * 1024).unwrap();
                let user = login.email.split('@').next().unwrap().to_owned();
                let response = AuthResponse { token: login.password, expires_at: i64::MAX - 1, refresh_token: "r".repeat(43), refresh_expires_at: i64::MAX, user: AccountIdentity { user_id: user, email: login.email } };
                ("200 OK", format!("Content-Type: {}\r\n", sync_common::http::MEDIA_TYPE), sync_common::http::encode(&response).unwrap())
            } else if method == "POST" && path == "/api/libraries" {
                let request: account_contract::LibraryDefinition = sync_common::http::decode(&request_body, 8 * 1024 * 1024).unwrap();
                (
                    "200 OK",
                    format!("Content-Type: {}\r\n", sync_common::http::MEDIA_TYPE),
                    sync_common::http::encode(&account_contract::LibraryDefinition { library_id: request.library_id, library_name: request.library_name }).unwrap(),
                )
            } else if method == "POST" && path == "/api/sync/exchange" {
                let request: sync_common::SyncExchangeRequest = sync_common::http::decode(&request_body, 8 * 1024 * 1024).unwrap();
                let response = sync_common::SyncExchangeResponse {
                    push: sync_common::PushMutationsResponse { rejected: Vec::new() },
                    pull: sync_common::PullStateResponse { mutations: Vec::new(), next_cursor: sync_common::SyncCursor { generation: Some(sync_common::SyncGeneration::from_u128(1)), ..request.cursor }, has_more: false },
                };
                ("200 OK", format!("Content-Type: {}\r\n", sync_common::http::MEDIA_TYPE), sync_common::http::encode(&response).unwrap())
            } else if server_fail_reads.load(Ordering::SeqCst) || method != "GET" || !path.contains("/blobs/") {
                ("503 Service Unavailable", String::new(), Vec::new())
            } else {
                assert_eq!(method, "GET");
                let hash = path.rsplit('/').next().unwrap();
                let checksum = content_address::hash_reader(&mut std::io::Cursor::new(REMOTE_EPUB)).unwrap();
                let headers = format!("ETag: \"{hash}\"\r\nx-bokheim-content-hash: {checksum}\r\n");
                if let Some(range) = request.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("range: bytes=").map(str::to_owned)) {
                    let (start, end) = range.split_once('-').unwrap();
                    let start = start.parse::<usize>().unwrap();
                    let end = end.parse::<usize>().unwrap().min(REMOTE_EPUB.len() - 1);
                    ("206 Partial Content", format!("{headers}Content-Range: bytes {start}-{end}/{}\r\n", REMOTE_EPUB.len()), REMOTE_EPUB[start..=end].to_vec())
                } else {
                    ("200 OK", headers, REMOTE_EPUB.to_vec())
                }
            };
            let headers = format!("HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            if stream.write_all(headers.as_bytes()).await.is_err() {
                continue;
            }
            let _ = stream.write_all(&body).await;
        }
    });
    let context = BackendLaunch::initialize(AppDataLocation::native_path(root.path())).unwrap().into_context().unwrap();
    let backend = AppBackend::account_test_backend(context, server_url.clone()).await;
    backend.account_service.login("owner@example.com", &"a".repeat(43)).await.unwrap();
    let source = backend.library_service.create_with_asset_storage("Source".into(), true).await.unwrap();
    let id = *source.library_id();
    let library = LibraryClient::new(backend.library_service.handle(&id).unwrap(), Arc::new(()));
    let import_source = tempfile::NamedTempFile::new().unwrap();
    fs::write(import_source.path(), LOCAL_EPUB).unwrap();
    let downloaded = library.import_stored_book(ROOT_DIR_ID, "Book.epub".into(), import_source.path().to_owned()).await.unwrap();
    let import_source = tempfile::NamedTempFile::new().unwrap();
    fs::write(import_source.path(), REMOTE_EPUB).unwrap();
    let remote = library.import_stored_book(ROOT_DIR_ID, "Remote.epub".into(), import_source.path().to_owned()).await.unwrap();
    library.update_reading_position(downloaded, library_backend::client::persistence::ReadingPositionUpdate { position: BookLocation::Epub(EpubCfi::parse("epubcfi(/6/2)").unwrap()), percent: 42.0, entry: None }).await.unwrap();
    backend.library_service.retire(&id);
    {
        let db = library_database::Database::open(&backend.registry.library_database_locator(&id, source.storage_locator())).unwrap();
        db.record_remote_book(&remote).unwrap();
        db.evict_local_book(&remote).unwrap();
        std::fs::remove_file(std::path::Path::new(source.storage_locator()).join("Remote.epub")).unwrap();
    }
    backend.library_service.open(&id).await.unwrap();
    let error = backend.library_service.set_library_asset_storage(id, false).await.unwrap_err();
    assert!(error.to_string().contains("503"), "{error}");
    assert_eq!(deletions.load(Ordering::SeqCst), 0);
    assert!(backend.library_service.entry(&id).await.is_ok(), "failed transfers preserve the cloud library");
    assert!(backend.library_service.library_asset_storage_enabled(&id).await.unwrap(), "failed downloads must preserve cloud storage");
    assert_eq!(backend.library_service.list().await.unwrap().len(), 1, "the toggle must never create a copy");
    fail_reads.store(false, Ordering::SeqCst);
    backend.library_service.set_library_asset_storage(id, false).await.unwrap();
    assert_eq!(deletions.load(Ordering::SeqCst), 1, "turning off cloud storage deletes the server library");
    let entries = backend.library_service.list().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(*entries[0].library_id(), id);
    assert_eq!(entries[0].library_name(), "Source");
    assert_eq!(entries[0].storage_locator(), source.storage_locator());
    assert!(backend.registry.device_only(&id).unwrap());
    assert!(backend.registry.pending_remote_deletions().unwrap().is_empty());
    let local = LibraryClient::new(backend.library_service.handle(&id).unwrap(), Arc::new(()));
    assert_eq!(local.book_count().await.unwrap(), 2);
    assert!(local.resolve_book(downloaded).await.is_ok());
    assert!(local.resolve_book(remote).await.is_ok());
    assert_eq!(local.reading_position(downloaded).await.unwrap(), Some(BookLocation::Epub(EpubCfi::parse("epubcfi(/6/2)").unwrap())));
    assert_eq!(std::fs::read(std::path::Path::new(source.storage_locator()).join("Remote.epub")).unwrap(), REMOTE_EPUB);
    backend.library_service.set_library_asset_storage(id, true).await.unwrap();
    assert!(backend.library_service.library_asset_storage_enabled(&id).await.unwrap());
    assert_eq!(*backend.library_service.list().await.unwrap()[0].library_id(), id);
    assert_ne!(backend.registry.remote_library(&id).unwrap(), id, "rejoining never revives the deleted server library");
    backend.account_service.logout().await.unwrap();
    assert_eq!(backend.library_service.list().await.unwrap().len(), 1);
    backend.account_service.login("other@example.com", &"a".repeat(43)).await.unwrap();
    assert!(backend.library_service.list().await.unwrap().is_empty(), "a rejoined library belongs to the account that enabled cloud storage");
    server.abort();
}
