#![cfg(not(target_arch = "wasm32"))]

use crate::ingestion::reader_import::test_importer;
use crate::library::LibraryResources;
use book_inspection::InspectedBook;
use book_model::{BookDetails, BookFormat, BookRecord};
use content_address::BookId;
use library_database::BookRegistration;
use library_model::{PublishedStagedBook, ROOT_DIR_ID};
use std::fs;
use tempfile::TempDir;

const BOOK_BYTES: &[u8] = b"the only local copy of an unfinished upload";

async fn local_book() -> (TempDir, LibraryResources, BookId) {
    let root = TempDir::new().unwrap();
    let library = test_importer(root.path()).await;
    library.apply_storage_policy(true).await.unwrap();
    let database = &library.database;
    let hash = BookId::from_bytes(*blake3::hash(BOOK_BYTES).as_bytes());
    let record = BookRecord { metadata: BookDetails { title: "Book".into(), ..Default::default() }, description: String::new() };
    fs::write(root.path().join("book.epub"), BOOK_BYTES).unwrap();
    let owned_import = BookRegistration {
        source_identity: None,
        content: library_model::ObservedBookContent::File(content_address::ContentHash::try_from(hash.as_bytes()).unwrap()),
        parent_id: ROOT_DIR_ID,
        format: BookFormat::Epub,
        book_id: hash,
        size_bytes: BOOK_BYTES.len() as u64,
        metadata: Some(library_database::prepare_book_addition(&hash, BookFormat::Epub, InspectedBook { pdf: None, audiobook: None, metadata: record.clone(), toc: vec![] }).unwrap()),
        published: PublishedStagedBook { physical_size_bytes: None, name: "book.epub".into(), relative_path: "/book.epub".into(), published: true, fingerprint: None },
    };
    database.run(move |database| database.register_book(owned_import, false, Some(record))).await.unwrap();
    assert!(database.run(move |database| database.is_book_downloaded(&hash)).await.unwrap());
    assert!(database.run(move |database| database.book_upload_snapshot(&hash)).await.unwrap().intent.is_some());
    (root, library, hash)
}

#[tokio::test]
async fn unfinished_upload_keeps_its_file_and_queued_changes() {
    let (root, library, hash) = local_book().await;
    let database = &library.database;
    let before = database.run(move |database| database.book_upload_snapshot(&hash)).await.unwrap();

    let error = library.evict_local_book(hash).await.unwrap_err();

    assert!(error.to_string().contains("upload it before removing the download"));
    assert_eq!(fs::read(root.path().join("book.epub")).unwrap(), BOOK_BYTES);
    assert!(database.run(move |database| database.is_book_downloaded(&hash)).await.unwrap());
    assert_eq!(database.run(move |database| database.book_upload_snapshot(&hash)).await.unwrap().intent, before.intent);
    assert!(database.run(move |database| database.stored_sync_status()).await.unwrap().has_unsynced_changes);
}

#[tokio::test]
async fn uploaded_cover_does_not_allow_removing_the_only_book_copy() {
    let (root, library, hash) = local_book().await;
    let database = &library.database;
    database.run(move |database| database.record_server_covers(&[hash])).await.unwrap();

    assert!(library.evict_local_book(hash).await.is_err());
    assert_eq!(fs::read(root.path().join("book.epub")).unwrap(), BOOK_BYTES);
    assert!(database.run(move |database| database.is_book_downloaded(&hash)).await.unwrap());
}

#[tokio::test]
async fn server_backed_book_can_remove_its_file_and_keep_its_entry() {
    let (root, library, hash) = local_book().await;
    let database = &library.database;
    database.run(move |database| database.record_remote_book(&hash)).await.unwrap();
    let path = database.run(move |database| database.book_paths(&hash)).await.unwrap().first().unwrap().clone();

    library.evict_local_book(hash).await.unwrap();

    assert!(!root.path().join("book.epub").exists());
    assert!(!database.run(move |database| database.is_book_downloaded(&hash)).await.unwrap());
    assert!(database.run(move |database| database.book_paths(&hash)).await.unwrap().is_empty());
    assert_eq!(database.run(move |database| database.book_download_snapshot(&hash, None)).await.unwrap().unwrap().relative_path, path, "a download restores the evicted file name");
    assert_eq!(database.run(move |database| database.browse_book_detail(&hash)).await.unwrap().book.title, "Book");
    library.evict_local_book(hash).await.unwrap();
}
