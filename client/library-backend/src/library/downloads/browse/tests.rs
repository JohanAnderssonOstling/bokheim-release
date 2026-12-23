use super::*;
use crate::library::lifecycle::concurrency_tests::fixture;
use crate::{DirId, DownloadState};
use library_model::{BrowseLocation, LibraryId, ROOT_DIR_ID};
use std::fs;

const EPUB: &[u8] = include_bytes!("../../../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub");
const OTHER_EPUB: &[u8] = include_bytes!("../../../../crates/book-inspection/tests/fixtures/malformed-language.epub");

fn query(directory: DirId) -> LibraryBrowseQuery {
    LibraryBrowseQuery { location: BrowseLocation::Folder(directory), search: String::new(), file_types: Vec::new(), chip_sort: Default::default(), book_sort: Default::default(), languages: Vec::new(), hide_finished: false, downloaded_only: false }
}

async fn nested_books(handle: &crate::library::LibraryHandle) -> (DirId, BookId, BookId) {
    let session = &handle.owner.resources;
    let shelf = handle.create_directory(ROOT_DIR_ID, "Shelf".into()).await.unwrap();
    let nested = handle.create_directory(shelf, "Nested".into()).await.unwrap();
    let import_source = tempfile::NamedTempFile::new().unwrap();
    fs::write(import_source.path(), EPUB).unwrap();
    let keep = Box::pin(session.import_stored_book(nested, "Keep.epub".into(), import_source.path().to_owned())).await.unwrap().book_id;
    let import_source = tempfile::NamedTempFile::new().unwrap();
    fs::write(import_source.path(), OTHER_EPUB).unwrap();
    let skip = Box::pin(session.import_stored_book(nested, "Skip.epub".into(), import_source.path().to_owned())).await.unwrap().book_id;
    handle.copy_book_to_directory(keep, Some(nested), shelf).await.unwrap();
    (shelf, keep, skip)
}

#[tokio::test]
async fn download_browse_preserves_filters_across_nested_placements_and_keeps_existing_requests() {
    let root = tempfile::tempdir().unwrap();
    let (service, _handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let session = &service;
    let (shelf, keep, skip) = nested_books(&_handle).await;
    for hash in [keep, skip] {
        session.database.run(move |database| database.record_remote_book(&hash)).await.unwrap();
        session.remove_local_book_copy(&session.storage, hash).await.unwrap();
    }
    let mut query = query(shelf);
    query.search = session.database.run(move |database| database.browse_book_detail(&keep)).await.unwrap().book.title;
    session.queue_browse_downloads(query.clone()).await.unwrap();
    assert!(matches!(session.current_download_state(&session.storage, keep).await.unwrap(), DownloadState::Queued));
    assert!(matches!(session.current_download_state(&session.storage, skip).await.unwrap(), DownloadState::NotDownloaded));
    let queued = session.events.queued_downloads();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, keep);
    session.queue_browse_downloads(query).await.unwrap();
    assert_eq!(session.events.queued_downloads(), queued);
}

#[tokio::test]
async fn folder_eviction_counts_unique_books_and_keeps_device_only_bytes_and_reader_state() {
    let root = tempfile::tempdir().unwrap();
    let (service, handle) = fixture(root.path(), "http://127.0.0.1:1".parse().unwrap()).await;
    let session = &service;
    let (shelf, remote, local) = nested_books(&handle).await;
    session.database.run(move |database| database.record_remote_book(&remote)).await.unwrap();
    let owned_position = book_model::BookLocation::Epub(book_model::EpubCfi::parse("epubcfi(/6/2)").unwrap());
    let owned_progress = Some(42.0);
    let owned_entry = None;
    session.database.run(move |database| database.update_reading_position(&remote, &owned_position, owned_progress, owned_entry.as_ref())).await.unwrap();
    let reading = session.database.run(move |database| database.reading_position(&remote)).await.unwrap();
    assert_eq!(handle.evict_folder_downloads(shelf).await.unwrap(), 1);
    assert!(!(&session.storage).book_exists(&session.database.run(move |database| database.book_paths(&remote)).await.unwrap()).await.unwrap());
    assert!((&session.storage).book_exists(&session.database.run(move |database| database.book_paths(&local)).await.unwrap()).await.unwrap());
    assert_eq!(session.database.run(move |database| database.reading_position(&remote)).await.unwrap(), reading);
    assert!(session.database.run(move |database| database.book_format(&remote)).await.unwrap().is_some());
    assert_eq!(handle.evict_folder_downloads(shelf).await.unwrap(), 0);
}
