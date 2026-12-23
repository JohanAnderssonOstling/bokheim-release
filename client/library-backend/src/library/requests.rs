//! Per-library wakeups coalesce work; SQLite owns durable pending operations.
use async_channel::{Receiver, Sender};
use content_address::BookId;
use library_model::DirId;
use std::collections::HashSet;
use std::sync::Mutex;
use tokio::sync::{watch, Notify};

#[derive(Default)]
pub(crate) struct SyncBatch {
    pub refresh: bool,
    /// Failed foreground work may include directories outside the book scope.
    pub recover: bool,
    /// None publishes only; Some also prepares the listed books.
    pub books: Option<HashSet<BookId>>,
    pub directories: HashSet<DirId>,
}

impl SyncBatch {
    pub fn books(books: impl IntoIterator<Item = BookId>) -> Self {
        Self { books: Some(books.into_iter().collect()), ..Self::default() }
    }
}

pub(crate) struct LibraryRequests {
    batch: Mutex<Option<SyncBatch>>,
    pub sync: Notify,
    pub downloads: Notify,
    /// Book transfers run beside record sync, which never waits for them.
    pub transfers: Notify,
    /// Thumbnails start as soon as a book id exists, never behind sync or uploads.
    thumbnail_queue: Sender<BookId>,
    pub thumbnails: Receiver<BookId>,
    scan: watch::Sender<bool>,
}

impl LibraryRequests {
    pub fn new() -> Self {
        let (thumbnail_queue, thumbnails) = async_channel::unbounded();
        Self { batch: Mutex::default(), sync: Notify::new(), downloads: Notify::new(), transfers: Notify::new(), thumbnail_queue, thumbnails, scan: watch::channel(false).0 }
    }

    /// Jobs skip books whose thumbnail already exists, so duplicates are cheap.
    pub fn request_thumbnails(&self, books: impl IntoIterator<Item = BookId>) {
        for book in books {
            // Unbounded, and the receiver lives as long as the sender.
            let _ = self.thumbnail_queue.try_send(book);
        }
    }

    pub fn recover(&self) {
        self.request(SyncBatch { recover: true, ..SyncBatch::books([]) });
    }

    pub fn request(&self, work: SyncBatch) {
        let mut batch = self.batch.lock().expect("pending synchronization");
        let batch = batch.get_or_insert_with(SyncBatch::default);
        batch.refresh |= work.refresh;
        batch.recover |= work.recover;
        batch.directories.extend(work.directories);
        if let Some(books) = work.books {
            batch.books.get_or_insert_default().extend(books);
            self.downloads.notify_one();
        }
        self.sync.notify_one();
    }

    pub(super) fn take_sync(&self) -> Option<SyncBatch> {
        self.batch.lock().expect("pending synchronization").take()
    }

    pub fn scan(&self) {
        self.scan.send_replace(true);
    }

    pub fn scan_started(&self) {
        self.scan.send_replace(false);
    }

    pub fn scan_requested(&self) -> bool {
        *self.scan.borrow()
    }

    pub fn scan_changes(&self) -> watch::Receiver<bool> {
        self.scan.subscribe()
    }
}
