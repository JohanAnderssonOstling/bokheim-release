use super::super::{library_handle::LibraryOwner, library_resources::LibraryResources};
use super::*;
use crate::client::persistence::ReadingPositionUpdate;
use crate::library::book::reading::thumbnail;
use crate::library::import::queue::ImportQueue;
use crate::placement::FileScope;
use crate::{BookId, LibraryId, LibrarySyncState};
use book_model::BookLocation;
use book_model::EpubCfi;
use library_model::BrowseEntry;
use library_model::{BookFileActivity, LibraryUpdate, ROOT_DIR_ID};
use library_registry::LibraryRegistry;
use library_services::account::LibraryAccount;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(in crate::library) async fn fixture(root: &std::path::Path, url: account_client::Url) -> (Arc<LibraryResources>, LibraryHandle) {
    let registry = LibraryRegistry::open(root.join(".bokheim/account").to_string_lossy()).unwrap();
    let account = account_client::AccountSession::load(registry, url.clone()).unwrap();
    account.set(account_client::Session::try_new(url.clone(), "user".into(), "reader@example.com".into(), "a".repeat(43), i64::MAX - 1, "r".repeat(43), i64::MAX).unwrap()).unwrap();
    let id = LibraryId::new_v4();
    let session = LibraryResources::open(crate::library::LibraryOpenOptions {
        id,
        remote_id: id,
        root: root.to_string_lossy().into_owned(),
        database_locator: root.join("library.sqlite").to_string_lossy().into_owned(),
        assets_locator: root.join(".bokheim/private-assets").to_string_lossy().into_owned(),
        storage_identity: None,
        default_sync_server_url: url,
        metadata_server_url: "http://127.0.0.1:1".into(),
        asset_storage_enabled: true,
        reset_remote: false,
        reset_local_presence: false,
        account: LibraryAccount::new(&account),
        cpu: Arc::new(cpu_host::NativeHost),
        root_failures: None,
    })
    .await
    .unwrap();
    let service = Arc::new(session);
    let imports = Mutex::new(ImportQueue::default());
    let handle = LibraryHandle { owner: Arc::new(LibraryOwner { resources: service.clone(), imports, background: Mutex::new(None) }), host: None };
    (service, handle)
}

#[cfg(feature = "scanner")]
#[tokio::test]
async fn scanner_records_manual_files_without_cloud_admission() {
    let root = tempfile::tempdir().unwrap();
    let (service, _handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let bytes = include_bytes!("../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub");
    let path = root.path().join("Manual.epub");
    std::fs::write(&path, bytes).unwrap();

    service.scan_folder().await.unwrap();
    assert_eq!(service.database.run(move |database| database.book_count()).await.unwrap(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(!_handle.scanning());

    let smaller = include_bytes!("../../crates/book-inspection/tests/fixtures/malformed-language.epub");
    let smaller_path = root.path().join("Small.epub");
    std::fs::write(&smaller_path, smaller).unwrap();
    service.scan_folder().await.unwrap();
    assert_eq!(service.database.run(move |database| database.book_count()).await.unwrap(), 2);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::read(&smaller_path).unwrap(), smaller);

    service.scan_folder().await.unwrap();
    assert_eq!(service.database.run(move |database| database.book_count()).await.unwrap(), 2);
    assert_ne!(service.sync_status(true, Some(true)).await.unwrap().state, LibrarySyncState::CloudStorageFull);
}

#[tokio::test]
async fn cloud_and_local_only_imports_commit_without_cloud_admission() {
    let root = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let (service, _handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let bytes = include_bytes!("../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub");
    let source = external.path().join("Book.epub");
    std::fs::write(&source, bytes).unwrap();
    let failures = service.import_paths(ROOT_DIR_ID, vec![source.clone()], true).await.unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert!(!source.exists());
    assert_eq!(std::fs::read(root.path().join("Book.epub")).unwrap(), bytes);
    let import_source = tempfile::NamedTempFile::new().unwrap();
    fs::write(import_source.path(), bytes).unwrap();
    service.import_stored_book(ROOT_DIR_ID, "Downloaded.epub".into(), import_source.path().to_owned()).await.unwrap();
    assert_eq!(service.database.run(move |database| database.book_count()).await.unwrap(), 1);
    assert_eq!(std::fs::read(root.path().join("Book.epub")).unwrap(), bytes);

    service.database.run(move |database| database.set_asset_storage_policy(false, false)).await.unwrap();
    let import_source = tempfile::NamedTempFile::new().unwrap();
    fs::write(import_source.path(), bytes).unwrap();
    service.import_stored_book(ROOT_DIR_ID, "Local.epub".into(), import_source.path().to_owned()).await.unwrap();
    assert_eq!(service.database.run(move |database| database.book_count()).await.unwrap(), 1);
}

#[cfg(feature = "scanner")]
#[tokio::test]
async fn failed_scan_releases_busy_state_and_can_scan_again() {
    use library_model::LibraryUpdate;

    let root = tempfile::tempdir().unwrap();
    let (service, _handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let updates = service.events.subscribe();
    let directory = root.path().join("offline");
    std::fs::create_dir(&directory).unwrap();
    let marker = directory.join(".biblos_uuid");
    std::fs::write(&marker, "invalid directory marker").unwrap();

    service.scan_folder().await.unwrap();
    assert!(!_handle.scanning(), "a failed scan must not block file replay");
    let mut observed = Vec::new();
    while let Ok(update) = updates.try_recv() {
        observed.push(update);
    }
    assert!(observed.contains(&LibraryUpdate::Scanning(true)));
    assert!(observed.contains(&LibraryUpdate::Scanning(false)));

    std::fs::remove_file(marker).unwrap();
    service.scan_folder().await.unwrap();
    assert!(!_handle.scanning());
}

#[tokio::test]
async fn saving_a_reading_position_refreshes_the_library_before_delayed_sync() {
    use library_model::{BrowseLocation, HomeShelf, LibraryBrowseQuery, ROOT_DIR_ID};

    let root = tempfile::tempdir().unwrap();
    let (service, handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let hash = BookId::from_initial_content((blake3::hash(b"reading-position wake")).into());
    let owned_import = library_database::BookRegistration {
        source_identity: None,
        content: library_model::ObservedBookContent::File(content_address::ContentHash::try_from(hash.as_bytes()).unwrap()),
        parent_id: ROOT_DIR_ID,
        format: book_model::BookFormat::Epub,
        book_id: hash,
        size_bytes: 100,
        metadata: Some(
            library_database::prepare_book_addition(
                &hash,
                book_model::BookFormat::Epub,
                book_inspection::InspectedBook {
                    pdf: None,
                    audiobook: None,
                    metadata: book_model::BookRecord { metadata: book_model::BookDetails { title: "Book".into(), ..Default::default() }, description: String::new() },
                    toc: Vec::new(),
                },
            )
            .unwrap(),
        ),
        published: library_model::PublishedStagedBook { physical_size_bytes: None, name: "Book.epub".into(), relative_path: "/Book.epub".into(), published: false, fingerprint: None },
    };
    service.database.run(move |database| database.register_book(owned_import, false, None)).await.unwrap();
    let query = LibraryBrowseQuery {
        location: BrowseLocation::Home(HomeShelf::RecentlyRead),
        search: String::new(),
        file_types: Vec::new(),
        chip_sort: Default::default(),
        book_sort: Default::default(),
        languages: Vec::new(),
        hide_finished: false,
        downloaded_only: false,
    };
    assert!(service
        .database
        .run({
            let query = (*(&query)).clone();

            move |database| database.browse(&query)
        })
        .await
        .unwrap()
        .entries
        .iter()
        .filter_map(BrowseEntry::book)
        .cloned()
        .collect::<Vec<_>>()
        .is_empty());
    let updates = service.events.subscribe();
    assert_eq!(updates.try_recv().unwrap(), LibraryUpdate::BookFileActivity(BookFileActivity::Idle));
    handle.update_reading_position(hash, ReadingPositionUpdate { position: BookLocation::Epub(EpubCfi::parse("epubcfi(/6/2)").unwrap()), percent: 10.0, entry: None }).await.unwrap();
    assert_eq!(service.database.run(move |database| database.reading_position(&hash)).await.unwrap(), Some(BookLocation::Epub(EpubCfi::parse("epubcfi(/6/2)").unwrap())));
    assert!(updates.is_empty(), "saving a reading position must not refresh the library UI");
    let owned_query = query.clone();

    let recent = service.database.run(move |database| database.browse(&owned_query)).await.unwrap().entries.iter().filter_map(BrowseEntry::book).cloned().collect::<Vec<_>>();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].book_id(), Some(hash));
    assert_eq!(recent[0].progress, 10.0);
    assert!(updates.is_empty());
    let has_position = service
        .database
        .run(move |database| {
            let mut outbox = database.sync_outbox_scan()?;
            loop {
                let page = database.sync_next_outbox_page(&mut outbox)?;
                if page.is_empty() {
                    return Ok(false);
                }
                if page.iter().any(|p| p.state.value.address.kind == "reading_position") {
                    return Ok(true);
                }
            }
        })
        .await
        .unwrap();
    assert!(has_position);

    // Updates within a chapter remain durable without refreshing the library UI.
    handle.update_reading_position(hash, ReadingPositionUpdate { position: BookLocation::Epub(EpubCfi::parse("epubcfi(/6/4)").unwrap()), percent: 20.0, entry: None }).await.unwrap();
    assert!(updates.is_empty(), "saving a reading position must not refresh the library UI");
    assert_eq!(
        service
            .database
            .run({
                let query = (*(&query)).clone();

                move |database| database.browse(&query)
            })
            .await
            .unwrap()
            .entries
            .iter()
            .filter_map(BrowseEntry::book)
            .next()
            .unwrap()
            .progress,
        20.0
    );
    handle.update_reading_position(hash, ReadingPositionUpdate { position: BookLocation::Epub(EpubCfi::parse("epubcfi(/6/4)").unwrap()), percent: 20.0, entry: None }).await.unwrap();
    assert!(updates.is_empty(), "an unchanged position should not reload the library");
}

#[tokio::test]
async fn thumbnails_load_by_hash_without_book_records_or_current_card_variants() {
    let root = tempfile::tempdir().unwrap();
    let (service, _handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let session = &service;
    let hash = BookId::from_initial_content((blake3::hash(b"existing book")).into());
    let master = b"existing cover";
    (&session.storage).write_thumbnail(&hash, master.to_vec(), true).await.unwrap();
    assert_eq!(thumbnail(&session.storage, hash).await.unwrap().as_deref(), Some(master.as_slice()));
    assert_eq!(session.database.run(move |database| database.thumbnail_work_state(&hash)).await.unwrap(), None);

    (&session.storage).write_thumbnail(&hash, master.to_vec(), true).await.unwrap();
    assert_eq!(thumbnail(&session.storage, hash).await.unwrap().as_deref(), Some(master.as_slice()));
}

#[tokio::test]
async fn subscription_registers_with_initial_state_and_receives_callback_events() {
    let root = tempfile::tempdir().unwrap();
    let (service, handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let session = service.clone();
    let _guard = session.events.start_activity(Some(library_model::LibraryBusyReason::Importing));
    let events = service.events.clone();
    let hash = BookId::from_bytes([3; 32]);
    let exercise = async {
        let updates = handle.updates().unwrap();
        assert!(!handle.scanning(), "foreground activity is separate from filesystem scanning");
        // Callback capabilities can cross threads without sharing service state.
        std::thread::spawn(move || events.cover_changed(hash)).join().unwrap();
        assert_eq!([updates.recv().await.unwrap(), updates.recv().await.unwrap()], [LibraryUpdate::BookFileActivity(BookFileActivity::from_reasons(&[library_model::LibraryBusyReason::Importing])), LibraryUpdate::Covers(vec![hash])]);
        handle.shutdown();
        assert!(updates.recv().await.is_err());
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        exercise.await;
    })
    .await
    .expect("subscription and event delivery must make progress");
}

#[tokio::test]
async fn retirement_stops_buffered_updates_without_polling_workers() {
    use crate::library::subscriptions::LibraryUpdates;
    let root = tempfile::tempdir().unwrap();
    let (service, handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let updates = service.events.subscribe();
    let updates = LibraryUpdates::new(updates, handle.clone());
    service.events.contents_changed();
    handle.shutdown();
    assert_eq!(updates.try_recv(), Err(async_channel::TryRecvError::Closed));
    assert!(updates.recv().await.is_err());
    assert!(handle.updates().is_err());
}

#[tokio::test]
async fn retirement_cancels_a_file_action_waiting_for_root_recovery() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let root = tempfile::tempdir().unwrap();
    let (_service, handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let _moving = handle.owner.resources.file_access.write().await;
    let mut creating = std::pin::pin!(handle.create_directory(ROOT_DIR_ID, "Shelf".into()));
    assert!(matches!(creating.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Pending));
    handle.shutdown();
    assert!(tokio::time::timeout(Duration::from_secs(1), creating).await.unwrap().is_err());
}

#[tokio::test]
async fn mutations_publish_committed_events_directly() {
    let root = tempfile::tempdir().unwrap();
    let (service, handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let updates = service.events.subscribe();
    let exercise = async {
        handle.create_directory(ROOT_DIR_ID, "Shelf".into()).await.unwrap();
        loop {
            if updates.recv().await.unwrap() == LibraryUpdate::Contents {
                break;
            }
        }
        handle.shutdown();
    };
    exercise.await;
}

#[tokio::test]
async fn folder_replay_follows_explicit_rename_work() {
    let root = tempfile::tempdir().unwrap();
    let (service, handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    service.scanning.store(false, std::sync::atomic::Ordering::Release);
    let folder = handle.create_directory(library_model::ROOT_DIR_ID, "Before".into()).await.unwrap();
    crate::placement::finish_file_changes(&service.storage, &service.database, FileScope::Directories(vec![folder])).await.1.unwrap();
    assert!(root.path().join("Before").is_dir());
    let exercise = async {
        for name in ["After", "Again"] {
            handle.rename_directory(folder, name.into()).await.unwrap();
            assert!(root.path().join(name).is_dir());
        }
        assert!(!root.path().join("Before").exists());
        assert!(!root.path().join("After").exists());
        handle.shutdown();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        exercise.await;
    })
    .await
    .expect("each rename reaches the disk");
}

#[tokio::test]
async fn browser_download_import_appears_on_home_before_enrichment() {
    use library_model::{BrowseLocation, HomeShelf, LibraryBrowseQuery, LibraryUpdate, ROOT_DIR_ID};
    use std::time::{SystemTime, UNIX_EPOCH};

    let library = tempfile::tempdir().unwrap();
    let downloads = tempfile::tempdir().unwrap();
    let source = downloads.path().join("download.epub");
    let bytes = include_bytes!("../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub");
    std::fs::write(&source, bytes).unwrap();
    let (service, _handle) = fixture(library.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let updates = service.events.subscribe();
    let started = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap();

    let failures = service.import_paths(ROOT_DIR_ID, vec![source.clone()], true).await.unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    let owned_checksum = blake3::hash(bytes).into();
    let hash = service.database.run(move |database| database.book_for_local_content(owned_checksum)).await.unwrap().unwrap();
    assert!(!source.exists());
    assert_eq!(std::fs::read(library.path().join("download.epub")).unwrap(), bytes);
    assert!(std::iter::from_fn(|| updates.try_recv().ok()).any(|update| update == LibraryUpdate::Contents));

    let query = LibraryBrowseQuery {
        location: BrowseLocation::Home(HomeShelf::RecentlyAdded),
        search: String::new(),
        file_types: Vec::new(),
        languages: Vec::new(),
        chip_sort: Default::default(),
        book_sort: Default::default(),
        hide_finished: false,
        downloaded_only: false,
    };
    let owned_query = query.clone();

    let page = service.database.run(move |database| database.browse(&owned_query)).await.unwrap();
    assert_eq!(page.entries.iter().filter_map(BrowseEntry::book).cloned().collect::<Vec<_>>().len(), 1);
    let book = &page.entries.iter().filter_map(BrowseEntry::book).cloned().collect::<Vec<_>>()[0];
    assert_eq!(book.book_id(), Some(hash));
    assert!(book.downloaded);
    assert!(book.added_at >= started);
}

#[tokio::test]
async fn failed_external_imports_stay_in_the_library_as_failed_files() {
    for moving in [false, true] {
        let library = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let source = external.path().join("broken.epub");
        std::fs::write(&source, b"invalid EPUB").unwrap();
        let (service, _handle) = fixture(library.path(), "http://127.0.0.1:1".parse().unwrap()).await;
        let shelf = _handle.create_directory(library_model::ROOT_DIR_ID, "Shelf".into()).await.unwrap();
        let failures = service.import_paths(shelf, vec![source.clone()], moving).await.unwrap();
        assert_eq!(failures.len(), 1);
        // A failed file is placed like any other and listed, so scans leave it alone.
        assert_eq!(source.exists(), !moving);
        let placed = library.path().join("Shelf/broken.epub");
        assert_eq!(std::fs::read(&placed).unwrap(), b"invalid EPUB");
        let failed = service.database.run(|database| database.failed_files()).await.unwrap();
        assert!(failed.keys().any(|path| path.trim_start_matches('/') == "Shelf/broken.epub"), "{failed:?}");
        // Importing the placed file again changes nothing and makes no copy.
        let failures = service.import_paths(shelf, vec![placed.clone()], true).await.unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(std::fs::read(&placed).unwrap(), b"invalid EPUB");
        assert!(!library.path().join("Shelf/broken 2.epub").exists());
    }
}

#[tokio::test]
async fn external_import_places_nested_books_before_registration() {
    for moving in [false, true] {
        let library = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let source = external.path().join("Books");
        std::fs::create_dir_all(source.join("Nested")).unwrap();
        let bytes = include_bytes!("../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub");
        std::fs::write(source.join("Nested/book.epub"), bytes).unwrap();
        std::fs::write(source.join("notes.txt"), b"sidecar").unwrap();
        let (service, _handle) = fixture(library.path(), "http://127.0.0.1:1".parse().unwrap()).await;
        let shelf = _handle.create_directory(library_model::ROOT_DIR_ID, "Shelf".into()).await.unwrap();
        let failures = service.import_paths(shelf, vec![source.clone()], moving).await.unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(source.exists(), !moving);
        assert_eq!(std::fs::read(library.path().join("Shelf/Books/Nested/book.epub")).unwrap(), bytes);
        assert_eq!(std::fs::read(library.path().join("Shelf/Books/notes.txt")).unwrap(), b"sidecar");
        let owned_checksum = blake3::hash(bytes).into();
        let hash = service.database.run(move |database| database.book_for_local_content(owned_checksum)).await.unwrap().unwrap();
        let mut paths: Vec<_> = service.database.run(move |database| database.book_paths(&hash)).await.unwrap().iter().map(|path| path.to_string()).collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths, vec!["/Shelf/Books/Nested/book.epub"]);
        let failures = service.import_paths(shelf, vec![library.path().join("Shelf/Books")], true).await.unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert!(!library.path().join("Shelf/Books 2").exists());
    }
}

#[tokio::test]
async fn selected_import_copies_all_files_before_shared_inspection() {
    use crate::{DirectoryImport, DirectoryImportFile, DirectoryImportReader, ImportSource};
    use std::io::Cursor;

    struct InterruptedReader(bool);
    impl std::io::Read for InterruptedReader {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            if self.0 {
                return Err(std::io::Error::other("copy interrupted"));
            }
            self.0 = true;
            let count = bytes.len().min(4);
            bytes[..count].copy_from_slice(&b"data"[..count]);
            Ok(count)
        }
    }

    let library = tempfile::tempdir().unwrap();
    let (service, _handle) = fixture(library.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let shelf = _handle.create_directory(library_model::ROOT_DIR_ID, "Shelf".into()).await.unwrap();
    let bytes = include_bytes!("../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub");
    let destination = library.path().join("Shelf");
    let directory = DirectoryImport {
        name: "Selected books".into(),
        directories: vec![],
        files: vec![
            DirectoryImportFile { path: vec!["broken.epub".into()], source: ImportSource::new(Box::new(|| Box::pin(async { Ok(Box::new(Cursor::new(b"invalid EPUB")) as DirectoryImportReader) }))) },
            DirectoryImportFile {
                path: vec!["book.epub".into()],
                source: ImportSource::new(Box::new(move || {
                    Box::pin(async move {
                        assert!(!destination.join("broken.epub").exists(), "copy the whole selection before publication or inspection");
                        Ok(Box::new(Cursor::new(bytes)) as DirectoryImportReader)
                    })
                })),
            },
            DirectoryImportFile { path: vec!["interrupted.epub".into()], source: ImportSource::new(Box::new(|| Box::pin(async { Ok(Box::new(InterruptedReader(false)) as DirectoryImportReader) }))) },
        ],
    };
    let failures = service.import_selected_directory(shelf, directory, false).await.unwrap();
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert_eq!(std::fs::read(library.path().join("Shelf/broken.epub")).unwrap(), b"invalid EPUB");
    assert_eq!(std::fs::read(library.path().join("Shelf/book.epub")).unwrap(), bytes);
    assert!(!library.path().join("Shelf/interrupted.epub").exists());
    let owned_checksum = blake3::hash(bytes).into();
    let hash = service.database.run(move |database| database.book_for_local_content(owned_checksum)).await.unwrap().unwrap();
    let paths = service.database.run(move |database| database.book_paths(&hash)).await.unwrap();
    assert!(!paths.is_empty());
    assert!(paths.iter().all(|path| path.as_str() == "/Shelf/book.epub"));
    assert!(std::fs::read_dir(library.path().join("Shelf")).unwrap().all(|entry| !entry.unwrap().file_name().to_string_lossy().starts_with(".bokheim-copy-")));
}

#[tokio::test]
async fn selected_folder_import_survives_source_removal_and_library_reopen() {
    use crate::{DirectoryImport, DirectoryImportFile, DirectoryImportReader, ImportSource};
    use std::fs::{self, File};

    let library = tempfile::tempdir().unwrap();
    let provider = tempfile::tempdir().unwrap();
    let source = provider.path().join("book.epub");
    let bytes = include_bytes!("../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub");
    fs::write(&source, bytes).unwrap();
    let hash;
    {
        let (service, _handle) = fixture(library.path(), "http://127.0.0.1:1".parse().unwrap()).await;
        let directory = DirectoryImport {
            name: "Selected books".into(),
            directories: vec![vec!["Nested".into()]],
            files: vec![DirectoryImportFile {
                path: vec!["Nested".into(), "book.epub".into()],
                source: ImportSource::new(Box::new(move || Box::pin(async move { Ok(Box::new(File::open(source).map_err(|error| error.to_string())?) as DirectoryImportReader) }))),
            }],
        };
        let failures = service.import_selected_directory(library_model::ROOT_DIR_ID, directory, false).await.unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        let owned_checksum = blake3::hash(bytes).into();
        hash = service.database.run(move |database| database.book_for_local_content(owned_checksum)).await.unwrap().unwrap();
        assert_eq!(fs::read(provider.path().join("book.epub")).unwrap(), bytes, "importing must leave the selected source untouched");
    }
    // A completed picker import must need neither the provider nor its URI
    // grant after restart. Only the managed library is opened again.
    provider.close().unwrap();
    let (service, _handle) = fixture(library.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    assert_eq!(fs::read(library.path().join("Nested/book.epub")).unwrap(), bytes);
    let paths = service.database.run(move |database| database.book_paths(&hash)).await.unwrap();
    assert!(!paths.is_empty());
    assert!(paths.iter().all(|path| path.as_str() == "/Nested/book.epub"));
}

#[tokio::test]
async fn selected_folder_import_uses_shared_folder_collision_handling() {
    use crate::{DirectoryImport, DirectoryImportFile, DirectoryImportReader, ImportSource};
    use std::io::Cursor;

    let library = tempfile::tempdir().unwrap();
    let (service, _handle) = fixture(library.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let shelf = _handle.create_directory(library_model::ROOT_DIR_ID, "Shelf".into()).await.unwrap();
    let existing = _handle.create_directory(shelf, "Books".into()).await.unwrap();
    let bytes = include_bytes!("../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub");
    let directory = DirectoryImport {
        name: "Books".into(),
        directories: vec![vec!["Nested".into()], vec!["Empty".into()]],
        files: vec![DirectoryImportFile { path: vec!["Nested".into(), "book.epub".into()], source: ImportSource::new(Box::new(move || Box::pin(async move { Ok(Box::new(Cursor::new(bytes)) as DirectoryImportReader) }))) }],
    };
    let failures = service.import_selected_directory(shelf, directory, true).await.unwrap();
    assert!(failures.is_empty(), "{failures:?}");
    assert!(library.path().join("Shelf/Books 2/Empty").is_dir());
    assert_eq!(std::fs::read(library.path().join("Shelf/Books 2/Nested/book.epub")).unwrap(), bytes);
    assert_eq!(
        service
            .database
            .run({
                let parent_id = *(&shelf);
                let name = ("Books").to_owned();
                move |database| database.child_directory(&parent_id, &name)
            })
            .await
            .unwrap(),
        Some(existing)
    );
    let owned_checksum = blake3::hash(bytes).into();
    let hash = service.database.run(move |database| database.book_for_local_content(owned_checksum)).await.unwrap().unwrap();
    let paths = service.database.run(move |database| database.book_paths(&hash)).await.unwrap();
    assert!(!paths.is_empty());
    assert!(paths.iter().all(|path| path.as_str() == "/Shelf/Books 2/Nested/book.epub"));
}
