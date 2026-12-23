use super::*;
use crate::library::LibrarySession;
use crate::library::operations::book_actions::run_book_command;
use gpui::TestAppContext;
use library_backend::client::organization::BookCommand;
use library_model::{LibraryFileTypeFilter, ROOT_DIR_ID};
use std::cell::RefCell;
use uuid::Uuid;

fn row() -> BookCardRow {
    BookCardRow {
        source: BookSource::Library { book_id: BookId::from_bytes([7; 32]) },
        title: "A book title".into(),
        subtitle: Some("A subtitle".into()),
        author: "Writer".into(),
        progress: 0.0,
        downloaded: true,
        no_cover: false,
        format_category: LibraryFileTypeFilter::Book,
        audiobook_duration_ms: None,
        size_bytes: None,
        format: None,
        added_at: 0,
        source_directory: None,
    }
}

#[gpui::test]
async fn placement_commands_preserve_folder_sources_and_flat_selection_order(cx: &mut TestAppContext) {
    let _backend = crate::test_support::BACKEND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_directory, _session, library, _app_client) = LibrarySession::test_context(cx).await;
    let received = Rc::new(RefCell::new(Vec::new()));
    let requests = received.clone();
    let events: BookCardEvents = Rc::new(move |event, _, _| {
        let BookCardEvent::Place(books, source, placement) = event else { panic!("expected a placement request") };
        requests.borrow_mut().push((books, source, placement));
    });
    let source = Uuid::new_v4();
    let book = BookCardRow { source_directory: Some(source), ..row() };
    let hash = book.library_file().unwrap();
    let window = cx.add_window(|_, _| gpui::Empty);
    let mut cards = Vec::new();
    for folder_commands in [true, false] {
        let card = cx.new(|cx| BookCardView::new(book.clone(), library.clone(), events.clone(), folder_commands, !folder_commands, cx));
        window.update(cx, |_, window, cx| card.read_with(cx, |card, cx| card.commands().actions(vec![card.book.clone()], true, cx)).into_iter().find(|action| action.id == "copy").unwrap().run(window, cx)).unwrap();
        if folder_commands {
            window.update(cx, |_, window, cx| card.read_with(cx, |card, cx| card.commands().actions(vec![card.book.clone()], true, cx)).into_iter().find(|action| action.id == "move").unwrap().run(window, cx)).unwrap();
        }
        cards.push(card);
    }
    let second = BookId::from_bytes([8; 32]);
    let other = cx.new(|cx| BookCardView::new(BookCardRow { source: BookSource::Library { book_id: second }, ..book }, library, events, false, true, cx));
    let copy = cx.update(|cx| cards[1].read(cx).commands().selection_actions([&cards[1], &other, &cards[1]].into_iter().map(|card| card.read(cx).book.clone()).collect(), cx).into_iter().find(|action| action.id == "copy").unwrap());
    window.update(cx, |_, window, cx| copy.run(window, cx)).unwrap();
    assert_eq!(*received.borrow(), [(vec![hash], Some(source), FolderPlacement::Copy), (vec![hash], Some(source), FolderPlacement::Move), (vec![hash], None, FolderPlacement::Copy), (vec![hash, second], None, FolderPlacement::Copy),]);
}

#[gpui::test]
async fn menu_commands_retain_their_error_target_until_the_backend_finishes(cx: &mut TestAppContext) {
    let _backend = crate::test_support::BACKEND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_directory, _session, library, _app_client) = LibrarySession::test_context(cx).await;
    let card = cx.new(|cx| BookCardView::new(row(), library, Rc::new(|_, _, _| {}), false, false, cx));
    let weak = card.downgrade();
    let (released, release) = async_channel::bounded(1);
    let _subscription = cx.update(|cx| {
        cx.observe_release(&card, move |_, _| {
            let _ = released.try_send(());
        })
    });
    cx.update(|cx| run_book_command(card.read(cx).ui.clone(), BookCommand::RemoveDownload, vec![row().library_file().unwrap()], cx));
    drop(card);
    release.recv().await.unwrap();
    assert!(weak.upgrade().is_none(), "command reporting must not retain its initiating card");
}

#[gpui::test]
async fn shared_book_commands_preserve_other_placements_and_stop_on_failed_eviction(cx: &mut TestAppContext) {
    let _backend = crate::test_support::BACKEND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_directory, _session, library, _app_client) = LibrarySession::test_context(cx).await;
    let backend = library.backend();
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../client/library-backend/crates/book-inspection/tests/fixtures");
    assert!(backend.import_paths(ROOT_DIR_ID, ["back-matter-evidence.epub", "ocr-image-priority.epub"].map(|name| fixtures.join(name)).into(), false).await.unwrap().is_empty());
    let query = library_model::LibraryBrowseQuery {
        location: library_model::BrowseLocation::Books,
        search: String::new(),
        file_types: Vec::new(),
        chip_sort: Default::default(),
        book_sort: Default::default(),
        languages: Vec::new(),
        hide_finished: false,
        downloaded_only: false,
    };
    let books = backend.browse(query).await.unwrap().entries.iter().filter_map(library_model::BrowseEntry::book).cloned().collect::<Vec<_>>();
    assert_eq!(books.len(), 2);
    let hashes = books.iter().map(|book| book.library_file().unwrap()).collect::<Vec<_>>();
    for read in [true, false] {
        backend.execute_books(BookCommand::SetRead(read), hashes.clone()).await.result.unwrap();
        for &hash in &hashes {
            assert_eq!(backend.book_detail(hash).await.unwrap().book.progress >= FINISHED_PROGRESS_THRESHOLD, read);
        }
    }
    // Local-only books must retain their only copy when eviction fails.
    assert!(backend.execute_books(BookCommand::RemoveDownload, hashes.clone()).await.result.is_err());
    for &hash in &hashes {
        assert!(matches!(backend.download_state(hash).await.unwrap(), DownloadState::Downloaded));
    }
    backend.create_directory(ROOT_DIR_ID, "Keep".into()).await.unwrap();
    let keep = backend.folder_destinations().await.unwrap().into_iter().find(|folder| folder.label == "Keep").unwrap().id;
    backend.copy_book_to_directory(hashes[0], Some(ROOT_DIR_ID), keep).await.unwrap();
    backend.execute_books(BookCommand::RemoveFromFolder(ROOT_DIR_ID), vec![hashes[0]]).await.result.unwrap();
    assert!(backend.trash().await.unwrap().books.is_empty(), "removing one placement must keep the book in its other folder");
    assert_eq!(backend.book_detail(hashes[0]).await.unwrap().source_directory_id, Some(keep.to_string()));
    backend.execute_books(BookCommand::Trash, hashes.clone()).await.result.unwrap();
    assert_eq!(backend.trash().await.unwrap().books.len(), 2);
    backend.restore_book(hashes[0]).await.unwrap();
    backend.execute_books(BookCommand::Trash, vec![hashes[0]]).await.result.unwrap();
    assert_eq!(backend.trash().await.unwrap().books.len(), 2);
}
