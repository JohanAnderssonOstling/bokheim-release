//! Book and cover transfers with independent metadata commands.
use super::pass::PassStatus;
use crate::library::LibraryResources;
use crate::transfers::error::{authentication_required, request_error, upload_admission_error};
use crate::transfers::{deadline::transfer_deadline, policy::SMALL_REQUEST_TIMEOUT};
use crate::LibraryError;
use account_client::Session;
use content_address::BookId;
use library_model::{BookUploadIntent, DownloadState, LibraryUpdate};
use library_services::events::DownloadAttempt;
use operation_failure::{Classified, Failure};
use std::{collections::HashSet, sync::atomic::Ordering};

impl LibraryResources {
    pub fn asset_storage_enabled(&self) -> bool {
        self.asset_storage_enabled.load(Ordering::Acquire)
    }

    async fn negotiate_uploads(&self, intents: &[BookUploadIntent], session: Session) -> Result<sync_common::api::assets::BlobManifestResponse, LibraryError> {
        let manifest = intents.iter().map(|intent| sync_common::api::assets::BlobManifestEntry { byte_checksum: intent.byte_checksum, book_id: intent.book_id, size_bytes: intent.size_bytes }).collect();
        let response = transfer_deadline(SMALL_REQUEST_TIMEOUT, crate::transfers::negotiate_blobs(&self.http_client, session.server_url(), session.token(), &self.remote_id, manifest)).await?.map_err(request_error)?;
        self.check_transfer_account(&session).await?;

        Ok(response)
    }


    /// Negotiate once per page; native uploads run four at a time, browser
    /// uploads sequentially. Every book writes as soon as its request finishes.
    pub(super) async fn upload_books(&self, intents: &[BookUploadIntent], status: &mut PassStatus) -> Result<(), LibraryError> {
        if !self.asset_storage_enabled() || intents.is_empty() {
            return Ok(());
        }
        let response = self.refreshed(|session| self.negotiate_uploads(intents, session)).await?;
        let uploads: Vec<_> = intents
            .iter()
            .map(|intent: &BookUploadIntent| {
                let owned = response.owned.iter().find(|item| item.book_id == intent.book_id).cloned();
                let rejected = response.rejected.iter().find(|item| item.book_id == intent.book_id).map(|item| upload_admission_error(item.reason));
                async move {
                    if let Some(error) = rejected {
                        Err(error)
                    } else if let Some(owned) = owned {
                        // The server already keeps these bytes; record its copy.
                        self.database.run(move |database| database.confirm_uploaded_content_with_pdf(owned.book_id, owned.byte_checksum, Some(owned.size_bytes), None)).await.map_err(LibraryError::from)
                    } else {
                        self.refreshed(|session| self.upload_book(intent, session)).await
                    }
                }
            })
            .collect();
        let concurrency = if cfg!(target_arch = "wasm32") { 1 } else { 4 };
        status.run("book upload", uploads, concurrency).await
    }

    async fn upload_book(&self, intent: &BookUploadIntent, session: Session) -> Result<(), LibraryError> {
        if !self.asset_storage_enabled() {
            return Ok(());
        }
        let owned_hash = intent.book_id;
        let snapshot = self.database.run(move |database| database.book_upload_snapshot(&owned_hash)).await?;
        self.upload_blob_version(&snapshot, intent, session).await
    }

    /// The upload candidates the server lacks; the others count as uploaded.
    /// Validate the response before recording any of them.
    async fn cover_presence(&self, hashes: &[BookId]) -> Result<Vec<BookId>, LibraryError> {
        self.refreshed(|session| async move {
            let response = transfer_deadline(SMALL_REQUEST_TIMEOUT, sync_transport::thumbnail_presence(&self.http_client, session.server_url(), session.token(), &self.remote_id, hashes.to_vec())).await?.map_err(request_error)?;
            let mut missing: HashSet<_> = hashes.iter().copied().collect();
            if response.present.iter().any(|hash| !missing.remove(hash)) {
                return Err(LibraryError::from("invalid thumbnail presence response"));
            }
            let missing = hashes.iter().filter(|hash| missing.contains(hash)).copied().collect::<Vec<_>>();
            self.check_transfer_account(&session).await?;
            self.database.run(move |database| database.record_server_covers(&response.present).map(|()| missing)).await
        })
        .await
    }

    pub(super) async fn upload_covers(&self, hashes: &[BookId]) -> Result<(), LibraryError> {
        if !self.asset_storage_enabled() {
            return Ok(());
        }
        let missing = self.cover_presence(hashes).await?;
        if missing.is_empty() {
            return Ok(());
        }
        self.refreshed(|session| self.upload_thumbnail_batch(&missing, session)).await
    }

    pub async fn download_covers(&self, hashes: &[BookId]) -> Result<(), LibraryError> {
        self.refreshed(|session| self.download_thumbnail_batch(hashes, session)).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn download_book(&self, hash: BookId, id: u64) -> Result<(), LibraryError> {
        let Some(attempt) = self.events.start_download(hash, id) else {
            return Ok(());
        };
        self.run_book_download(hash, attempt).await.map(|_| ())
    }

    /// Reuse an active download, or fetch cloud bytes for a missing local copy.
    /// Success requires a completed local copy.
    pub async fn save_book_locally(&self, hash: BookId) -> Result<(), LibraryError> {
        let Some(attempt) = self.events.foreground_download(hash).await? else {
            return Ok(());
        };
        match self.run_book_download(hash, attempt).await? {
            DownloadState::Downloaded => Ok(()),
            _ => Err(LibraryError::from("a book could not be saved locally; cloud storage has been kept")),
        }
    }

    async fn run_book_download(&self, hash: BookId, attempt: DownloadAttempt) -> Result<DownloadState, LibraryError> {
        #[cfg(not(target_arch = "wasm32"))]
        let result = self.fetch_book(hash, &attempt).await;
        #[cfg(target_arch = "wasm32")]
        let result = self.save_browser_book_locally(hash).await;
        if !attempt.is_current() {
            return result.map(|_| DownloadState::NotDownloaded);
        }
        if let Err(error) = &result {
            log::warn!("download of {hash} failed: {error}");
            self.events.publish(LibraryUpdate::DownloadFailed { book_id: hash, failure: error.failure() });
        }
        let storage = self.storage.clone();
        let availability = crate::transfers::books::local_book_available(&self.database, &storage, hash).await.map(|present| if present { DownloadState::Downloaded } else { DownloadState::NotDownloaded });
        // Always release the attempt, including failures while checking availability.
        attempt.finish(availability.as_ref().cloned().unwrap_or(DownloadState::NotDownloaded));
        if availability.as_ref().is_ok_and(|state| *state == DownloadState::Downloaded) {
            self.request_book_preparation([hash]);
        }
        result?;
        availability
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn fetch_book(&self, hash: BookId, attempt: &DownloadAttempt) -> Result<(), LibraryError> {
        let snapshot = {
            let storage = self.storage.clone();
            if crate::transfers::books::local_book_available(&self.database, &storage, hash).await? {
                return Ok(());
            }
            crate::placement::prepare_book_download(&self.storage, &self.database, hash).await?
        };
        if let Some(book) = snapshot {
            let book = &book;
            self.refreshed(|session| async move { transfer_deadline(crate::transfers::policy::BOOK_DOWNLOAD_TIMEOUT, Box::pin(self.download_blob(book, attempt, session))).await? }).await?;
        }
        Ok(())
    }

    pub(crate) async fn check_transfer_account(&self, expected: &Session) -> Result<(), LibraryError> {
        let current = self.account.session().await?.ok_or_else(authentication_required)?;
        if current.server_url() != expected.server_url() || current.user_id() != expected.user_id() {
            return Err(LibraryError::from(Failure::AccountChanged));
        }
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "executor/upload_tests.rs"]
mod upload_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod failure_tests {
    use super::*;
    use crate::database::LibraryDatabase;
    use crate::{transfers::error::authentication_required, LibraryError};
    use account_client::{AccountSession, Session};
    use content_address::ContentHash;
    use book_inspection::InspectedBook;
    use book_model::{BookDetails, BookFormat, BookRecord};
    use client_platform_runtime::executor::BoxedBackendFuture;
    use cpu_contract::{BookTask, BoxedCpuReader, CpuHost, CpuRequest, CpuResponse};
    use library_database::BookRegistration;
    use library_files::AssetStore;
    use library_model::{DownloadState, LibraryId, PublishedStagedBook, ROOT_DIR_ID};
    use library_registry::LibraryRegistry;
    #[cfg(not(target_arch = "wasm32"))]
    use library_services::events::DownloadAttempt;
    use library_services::{account::LibraryAccount, events::LibraryEvents};
    use operation_failure::Failure;
    use std::sync::Arc;
    use std::{
        cell::Cell,
        io::{self},
    };
    use sync_common::api::assets::{ThumbnailBatchDownloadResponse, ThumbnailBatchEntry};
    use url::Url;

    struct UnusedCpu;
    impl CpuHost for UnusedCpu {
        fn book(&self, _: BookTask, _: BoxedCpuReader) -> BoxedBackendFuture<'_, Result<CpuResponse, cpu_contract::CpuError>> {
            Box::pin(async { Err("unexpected CPU work".into()) })
        }
        fn request(&self, _: CpuRequest) -> BoxedBackendFuture<'_, Result<CpuResponse, cpu_contract::CpuError>> {
            Box::pin(async { Err("unexpected CPU work".into()) })
        }
    }

    async fn fixture() -> (tempfile::TempDir, LibraryResources, BookId) {
        let root = tempfile::tempdir().unwrap();
        let database = LibraryDatabase::open(":memory:").await.unwrap();
        database.run(move |database| database.initialize_library()).await.unwrap();
        let hash = BookId::from_bytes([7; 32]);
        let owned_import = BookRegistration {
            source_identity: None,
            content: library_model::ObservedBookContent::File(blake3::hash(b"book").into()),
            parent_id: ROOT_DIR_ID,
            format: BookFormat::Epub,
            book_id: hash,
            size_bytes: 4,
            metadata: Some(
                library_database::prepare_book_addition(
                    &hash,
                    BookFormat::Epub,
                    InspectedBook { pdf: None, audiobook: None, metadata: BookRecord { metadata: BookDetails { title: "Remote book".into(), ..Default::default() }, description: String::new() }, toc: vec![] },
                )
                .unwrap(),
            ),
            published: PublishedStagedBook { physical_size_bytes: None, name: "book.epub".into(), relative_path: "/book.epub".into(), published: false, fingerprint: None },
        };
        database.run(move |database| database.register_book(owned_import, false, None)).await.unwrap();
        database.run(move |database| database.record_remote_book(&hash)).await.unwrap();
        let events = LibraryEvents::new();
        events.request_downloads(&[hash]);
        let placement = AssetStore::open(root.path().to_str().unwrap(), &root.path().join(".bokheim/private-assets"), None).unwrap();
        let mut executor = {
            let task_root = root.path();
            let registry = library_registry::LibraryRegistry::open(task_root.join(".bokheim/account").to_string_lossy()).unwrap();
            let account = account_client::AccountSession::load(registry, "https://example.com".parse().unwrap()).unwrap();
            let id = library_model::LibraryId::new_v4();
            LibraryResources::open(crate::library::LibraryOpenOptions {
                id,
                remote_id: id,
                root: task_root.to_string_lossy().into_owned(),
                database_locator: task_root.join("library.sqlite3").to_string_lossy().into_owned(),
                assets_locator: task_root.join(".bokheim/private-assets").to_string_lossy().into_owned(),
                storage_identity: None,
                default_sync_server_url: "https://example.com".parse().unwrap(),
                metadata_server_url: "http://127.0.0.1:1".into(),
                asset_storage_enabled: false,
                reset_remote: false,
                reset_local_presence: false,
                account: library_services::account::LibraryAccount::new(&account),
                cpu: std::sync::Arc::new(cpu_host::NativeHost),
                root_failures: None,
            })
            .await
            .unwrap()
        };
        executor.storage = placement;
        executor.database = database;
        executor.events = events;
        executor.cpu = Arc::new(UnusedCpu);
        executor.apply_storage_policy(true).await.unwrap();
        (root, executor, hash)
    }

    fn session(user: &str, token: char) -> Session {
        Session::try_new("https://example.com".parse().unwrap(), user.into(), format!("{user}@example.com"), token.to_string().repeat(43), i64::MAX - 1, "r".repeat(43), i64::MAX).unwrap()
    }

    fn install_account(executor: &mut LibraryResources, server_url: account_client::Url) -> AccountSession {
        let account = AccountSession::load(LibraryRegistry::open(executor.storage.native_library_root().join(".bokheim/account").to_string_lossy()).unwrap(), server_url.clone()).unwrap();
        account.set(Session::try_new(server_url, "reader".into(), "reader@example.com".into(), "a".repeat(43), i64::MAX - 1, "r".repeat(43), i64::MAX).unwrap()).unwrap();
        executor.account = LibraryAccount::new(&account);
        account
    }

    #[tokio::test]
    async fn transfer_preflight_rejects_missing_credentials() {
        let (_root, executor, _hash) = fixture().await;
        let calls = Cell::new(0);
        let error = executor
            .refreshed(|_| {
                calls.set(calls.get() + 1);
                std::future::ready(Ok(()))
            })
            .await
            .unwrap_err();
        assert!(error.failure() == Some(Failure::SignInRequired));
        assert_eq!(calls.get(), 0);
    }

    #[tokio::test]
    async fn concurrent_token_renewal_retries_once_and_keeps_the_renewed_session() {
        for succeeds in [true, false] {
            let (_root, mut executor, _hash) = fixture().await;
            let account = install_account(&mut executor, "https://example.com".parse().unwrap());
            let calls = Cell::new(0);
            let result = executor
                .refreshed(|_| async {
                    calls.set(calls.get() + 1);
                    if calls.get() == 1 {
                        // Another worker renewed the token while the first request ran.
                        account.set(session("reader", 'b')).unwrap();
                        return Err(authentication_required());
                    }
                    assert_eq!(account.require().unwrap().token(), "b".repeat(43));
                    if succeeds {
                        Ok(42)
                    } else {
                        Err(authentication_required())
                    }
                })
                .await;
            assert_eq!(calls.get(), 2);
            if succeeds {
                assert_eq!(result.unwrap(), 42);
            } else {
                assert!(matches!(result, Err(error) if error.failure() == Some(Failure::SignInRequired)));
            }
            assert_eq!(account.require().unwrap().token(), "b".repeat(43), "a second rejection must not start another renewal");
        }
    }

    #[tokio::test]
    async fn retry_cannot_adopt_an_account_that_signed_in_during_the_transfer() {
        let (_root, mut executor, _hash) = fixture().await;
        let account = install_account(&mut executor, "https://example.com".parse().unwrap());
        let calls = Cell::new(0);
        let result: Result<(), LibraryError> = executor
            .refreshed(|_| async {
                calls.set(calls.get() + 1);
                account.set(session("other-reader", 'b')).unwrap();
                Err(authentication_required())
            })
            .await;
        assert!(matches!(result, Err(error) if error.failure() == Some(Failure::SignInRequired)));
        assert_eq!(calls.get(), 1);
        let current = account.require().unwrap();
        assert_eq!(current.user_id(), "other-reader");
        assert_eq!(current.token(), "b".repeat(43));
    }

    #[tokio::test]
    async fn an_unrefreshable_rejected_session_stops_before_a_second_transfer() {
        let (_root, mut executor, _hash) = fixture().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().fallback(|| async { axum::http::StatusCode::UNAUTHORIZED })).await.unwrap();
        });
        let account = install_account(&mut executor, origin);
        let calls = Cell::new(0);
        let result: Result<(), LibraryError> = executor
            .refreshed(|_| async {
                calls.set(calls.get() + 1);
                Err(authentication_required())
            })
            .await;
        let error = result.unwrap_err();
        assert_eq!(error.failure(), Some(Failure::SignInRequired), "{error:?}");
        assert_eq!(calls.get(), 1);
        assert!(account.session().await.unwrap().is_none());
        server.abort();
    }

    #[tokio::test]
    async fn a_mixed_manifest_skips_owned_bytes_and_preserves_admission_failures() {
        use sync_common::api::assets::{BlobManifestRejectionReason, BlobManifestResponse, OwnedBlob, RejectedBlobManifestEntry};

        let (_root, mut executor, owned) = fixture().await;
        let rejected = BookId::from_bytes([8; 32]);
        let canonical = ContentHash::from_bytes([9; 32]);
        let (server_url, server) = asset_server(BlobManifestResponse {
            owned: vec![OwnedBlob { book_id: owned, size_bytes: 6, byte_checksum: canonical }],
            upload: Vec::new(),
            rejected: vec![RejectedBlobManifestEntry { book_id: rejected, reason: BlobManifestRejectionReason::QuotaExceeded }],
        });
        install_account(&mut executor, server_url);
        let mut status = PassStatus::default();
        executor.upload_books(&[BookUploadIntent { byte_checksum: None, id: 1, book_id: owned, size_bytes: 4 }, BookUploadIntent { byte_checksum: None, id: 2, book_id: rejected, size_bytes: 4 }], &mut status).await.unwrap();
        server.join().unwrap();

        // Neither book has local bytes. Negotiation reports the server's
        // revision without uploading; rejection retains the quota cause.
        assert_eq!(executor.database.run(move |database| database.canonical_content_hash(owned)).await.unwrap(), Some(canonical));
        assert!(matches!(status.finish(), Err(error) if error.failure() == Some(Failure::CloudStorageFull)));
    }

    fn asset_server(response: impl sync_common::http::Contract) -> (Url, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use sync_common::http as transport;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
        let bytes = transport::encode(&response).unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut socket = BufReader::new(socket);
            let mut length = 0;
            let mut line = String::new();
            socket.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /api/libraries/"));
            loop {
                line.clear();
                socket.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            socket.read_exact(&mut vec![0; length]).unwrap();
            write!(socket.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
            socket.get_mut().write_all(&bytes).unwrap();
        });
        (origin, server)
    }

    #[tokio::test]
    async fn server_thumbnail_download_preserves_the_image_without_cpu_work() {
        let (_root, mut executor, hash) = fixture().await;
        let master = b"\xff\xd8\xffserver master";
        let (server_url, server) = asset_server(ThumbnailBatchDownloadResponse { thumbnails: vec![ThumbnailBatchEntry { book_id: hash, bytes: master.to_vec() }] });
        install_account(&mut executor, server_url);
        executor.download_covers(&[hash]).await.unwrap();
        server.join().unwrap();
        assert_eq!((&executor.storage).read_thumbnail(&hash).await.unwrap().unwrap(), master);
        assert_eq!(executor.database.run(move |database| database.thumbnail_work_state(&hash)).await.unwrap().as_deref(), Some("ready"));
        // The server has stopped: a cached cover must require no further request.
        executor.download_covers(&[hash]).await.unwrap();
    }

    #[tokio::test]
    async fn invalid_server_thumbnail_is_rejected_before_storage() {
        let (_root, mut executor, hash) = fixture().await;
        let (server_url, server) = asset_server(ThumbnailBatchDownloadResponse { thumbnails: vec![ThumbnailBatchEntry { book_id: hash, bytes: b"not a JPEG".to_vec() }] });
        install_account(&mut executor, server_url);
        assert!(executor.download_covers(&[hash]).await.is_err());
        server.join().unwrap();
        assert!(!(&executor.storage).thumbnail_exists(&hash).await.unwrap());
        assert!(!(&executor.storage).thumbnail_exists(&hash).await.unwrap());
    }

    struct RecoveryProcessor {
        cached: bool,
        has_cover: bool,
        fails: bool,
    }

    impl RecoveryProcessor {
        fn versions() -> Vec<u8> {
            b"master".to_vec()
        }
    }

    impl CpuHost for RecoveryProcessor {
        fn request(&self, request: CpuRequest) -> BoxedBackendFuture<'_, Result<CpuResponse, cpu_contract::CpuError>> {
            let CpuRequest::Cover { bytes } = request else { panic!("unexpected CPU request") };
            assert!(self.cached, "only the cached-artwork case should decode an image");
            assert_eq!(bytes, b"cached");
            Box::pin(async { Ok(CpuResponse::Thumbnail(Some(Self::versions()))) })
        }
        fn book(&self, task: BookTask, mut reader: BoxedCpuReader) -> BoxedBackendFuture<'_, Result<CpuResponse, cpu_contract::CpuError>> {
            let BookTask::Thumbnail { format } = task else { panic!("unexpected book task") };
            assert!(!self.cached, "cached artwork should not reopen the book");
            assert_eq!(format, BookFormat::Epub);
            Box::pin(async move {
                let mut bytes = Vec::new();
                reader.read_to_end(&mut bytes).unwrap();
                assert_eq!(bytes, b"book", "generation must read the book from its beginning");
                if self.fails {
                    return Err(cpu_contract::CpuError::from("CPU work failed"));
                }
                Ok(CpuResponse::Thumbnail(self.has_cover.then(Self::versions)))
            })
        }
    }

    #[tokio::test]
    async fn thumbnail_jobs_report_cached_generated_and_absent_artwork() {
        for (cached, has_cover) in [(true, true), (false, true), (false, false)] {
            let (root, mut executor, hash) = fixture().await;
            executor.database.run(move |database| database.shared_request_thumbnail(&hash)).await.unwrap();
            if cached {
                (&executor.storage).write_thumbnail(&hash, b"cached".to_vec(), true).await.unwrap();
            } else {
                std::fs::write(root.path().join("book.epub"), b"book").unwrap();
            }
            let processor = RecoveryProcessor { cached, has_cover, fails: false };
            executor.cpu = Arc::new(processor);
            executor.run_thumbnail_job(hash).await.unwrap();
            assert_eq!(executor.database.run(move |database| database.thumbnail_work_state(&hash)).await.unwrap().as_deref(), Some(if has_cover { "ready" } else { "lookup" }));
            assert_eq!((&executor.storage).thumbnail_exists(&hash).await.unwrap(), has_cover);
            if has_cover {
                // An existing cover is kept as it is; only generation writes a new one.
                let expected: &[u8] = if cached { b"cached" } else { b"master" };
                assert_eq!((&executor.storage).read_thumbnail(&hash).await.unwrap().unwrap(), expected);
            }
        }
    }

    #[tokio::test]
    async fn thumbnail_recovery_keeps_failed_work_pending_and_can_retry() {
        let (root, mut executor, hash) = fixture().await;
        executor.database.run(move |database| database.shared_request_thumbnail(&hash)).await.unwrap();
        std::fs::write(root.path().join("book.epub"), b"book").unwrap();
        executor.cpu = Arc::new(RecoveryProcessor { cached: false, has_cover: true, fails: true });
        let error = executor.run_thumbnail_job(hash).await.err().unwrap();
        assert!(error.to_string().contains("CPU work failed"));
        assert_eq!(executor.database.run(move |database| database.thumbnail_work_state(&hash)).await.unwrap().as_deref(), Some("pending"));
        assert!(!(&executor.storage).thumbnail_exists(&hash).await.unwrap());

        executor.cpu = Arc::new(RecoveryProcessor { cached: false, has_cover: true, fails: false });
        executor.run_thumbnail_job(hash).await.unwrap();
        assert!((&executor.storage).thumbnail_exists(&hash).await.unwrap());
        assert_eq!(executor.database.run(move |database| database.thumbnail_work_state(&hash)).await.unwrap().as_deref(), Some("ready"));
    }

    #[tokio::test]
    async fn local_recovery_leaves_server_master_untouched() {
        let (_root, executor, hash) = fixture().await;
        let master = b"\xff\xd8\xffcached server master";
        (&executor.storage).write_thumbnail(&hash, master.to_vec(), true).await.unwrap();
        executor.database.run(move |database| database.record_server_covers(&[hash])).await.unwrap();
        executor.database.run(move |database| database.shared_request_thumbnail(&hash)).await.unwrap();
        executor.run_thumbnail_job(hash).await.unwrap();
        assert_eq!((&executor.storage).read_thumbnail(&hash).await.unwrap().unwrap(), master);
    }

    #[tokio::test]
    async fn a_failure_before_download_bytes_arrive_also_reaches_the_user() {
        let (_root, executor, hash) = fixture().await;
        let updates = executor.events.subscribe();
        assert!(matches!(executor.download_book(hash, executor.events.queued_downloads()[0].1).await, Err(error) if error.failure() == Some(Failure::SignInRequired)));

        assert!(std::iter::from_fn(|| updates.try_recv().ok()).any(|update| matches!(update, LibraryUpdate::DownloadFailed { book_id, .. } if book_id == hash)));
        assert_eq!(executor.events.download_state(&hash), None);
    }

    #[tokio::test]
    async fn incomplete_download_alerts_and_clears_request() {
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
            time::timeout,
        };

        {
            let (_root, mut executor, hash) = fixture().await;
            let updates = executor.events.subscribe();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let server_url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
            install_account(&mut executor, server_url);
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                loop {
                    line.clear();
                    if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                // Close before the advertised body arrives. The incomplete
                // download must alert the user and retain the remote copy.
                socket.write_all(b"HTTP/1.1 200 OK\r\nx-bokheim-content-hash: 0000000000000000000000000000000000000000000000000000000000000000\r\nContent-Length: 9223372036854775807\r\nConnection: close\r\n\r\n").await.unwrap();
            });
            let error = timeout(Duration::from_secs(5), executor.download_book(hash, executor.events.queued_downloads()[0].1)).await.unwrap().unwrap_err();
            server.await.unwrap();
            assert!(error.to_string().contains("decoding response body"), "{error}");
            assert!(!executor.storage.native_library_root().join("book.epub").exists());

            let alerted = std::iter::from_fn(|| updates.try_recv().ok()).any(|update| matches!(update, LibraryUpdate::DownloadFailed { .. }));
            assert!(alerted);
            assert_eq!(executor.events.download_state(&hash), None);
            assert!(executor.database.run(move |database| database.cloud_quota_books()).await.unwrap().iter().any(|book| book.book_id == hash && book.server_has_book));
        }
    }
}
