//! Notifications, download requests, and closure owned by one open library.

use async_channel::{Receiver, Sender};
use content_address::BookId;
use library_model::{BookDownloadStatus, BookFileActivity, CardKey, DownloadProgress, DownloadState, LibraryBusyReason, LibraryUpdate};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum DownloadWaitError {
    #[error("library is no longer running")]
    Closed,
    #[error("the existing download did not complete")]
    Interrupted,
}

#[derive(Clone)]
pub struct LibraryEvents(Arc<Mutex<UpdateState>>);

struct UpdateState {
    closed: watch::Sender<bool>,
    subscribers: Vec<Sender<LibraryUpdate>>,
    // Only queued/running requests live here. Completed availability belongs to storage.
    downloads: HashMap<BookId, (u64, watch::Sender<DownloadState>)>,
    held_catalog_books: HashSet<CardKey>,
    next_attempt: u64,
    active: Vec<LibraryBusyReason>,
}

impl LibraryEvents {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(UpdateState { closed: watch::channel(false).0, subscribers: Vec::new(), downloads: HashMap::new(), held_catalog_books: HashSet::new(), next_attempt: 0, active: Vec::new() })))
    }

    pub fn catalog_book_held(&self, book: CardKey) -> bool {
        self.0.lock().expect("library update state").held_catalog_books.contains(&book)
    }

    /// Refresh source membership after confirming a live library placement.
    pub fn set_catalog_book_held(&self, book: CardKey, held: bool) {
        let mut state = self.0.lock().expect("library update state");
        let changed = if held { state.held_catalog_books.insert(book) } else { state.held_catalog_books.remove(&book) };
        if changed {
            state.send(LibraryUpdate::CatalogImportsChanged);
        }
    }

    pub fn finish_catalog_import(&self, book: CardKey, imported: bool) {
        let mut state = self.0.lock().expect("library update state");
        if imported {
            state.held_catalog_books.insert(book);
        }
        state.send(LibraryUpdate::CatalogImportsChanged);
    }

    pub fn is_closed(&self) -> bool {
        *self.0.lock().expect("library update state").closed.borrow()
    }

    pub async fn closed(&self) {
        let mut closed = self.0.lock().expect("library update state").closed.subscribe();
        let _ = closed.wait_for(|closed| *closed).await;
    }

    pub fn contents_changed(&self) {
        self.publish(LibraryUpdate::Contents);
    }

    pub fn cover_changed(&self, book_id: BookId) {
        self.publish(LibraryUpdate::Covers(vec![book_id]));
    }

    /// Initial activity, download replay, and registration share the publication lock.
    pub fn subscribe(&self) -> Receiver<LibraryUpdate> {
        let (sender, receiver) = async_channel::unbounded();
        let mut state = self.0.lock().expect("library update state");
        if !*state.closed.borrow() {
            let _ = sender.try_send(LibraryUpdate::BookFileActivity(state.activity()));
            for (&book_id, (_, download)) in &state.downloads {
                let _ = sender.try_send(LibraryUpdate::Download(BookDownloadStatus::new(book_id, download.borrow().clone())));
            }
            state.subscribers.push(sender);
        }
        receiver
    }

    pub fn publish(&self, update: LibraryUpdate) {
        self.0.lock().expect("library update state").send(update);
    }

    pub fn activity(&self) -> BookFileActivity {
        self.0.lock().expect("library update state").activity()
    }

    /// Starts before awaiting storage access, so queued work is visible too.
    pub fn start_activity(&self, reason: Option<LibraryBusyReason>) -> Option<ForegroundActivity> {
        let reason = reason?;
        let mut state = self.0.lock().expect("library update state");
        if *state.closed.borrow() {
            return None;
        }
        let previous = state.activity();
        state.active.push(reason);
        state.publish_activity(previous);
        Some(ForegroundActivity { events: self.clone(), reason })
    }

    pub fn download_state(&self, book_id: &BookId) -> Option<DownloadState> {
        self.0.lock().expect("library update state").downloads.get(book_id).map(|(_, state)| state.borrow().clone())
    }

    fn is_current_download(&self, book: BookId, id: u64) -> bool {
        self.0.lock().expect("library update state").downloads.get(&book).is_some_and(|(current, _)| *current == id)
    }

    pub fn local_book_removed(&self, book: BookId) {
        let mut state = self.0.lock().expect("library update state");
        state.downloads.remove(&book);
        state.download(book, DownloadState::NotDownloaded);
    }

    pub fn queued_downloads(&self) -> Vec<(BookId, u64)> {
        let state = self.0.lock().expect("library update state");
        let mut queued: Vec<_> = state.downloads.iter().filter_map(|(&book, (id, download))| (*download.borrow() == DownloadState::Queued).then_some((book, *id))).collect();
        queued.sort_unstable_by_key(|(_, id)| *id);
        queued
    }

    pub fn request_downloads(&self, books: &[BookId]) {
        let mut state = self.0.lock().expect("library update state");
        for &book in books {
            state.request_download(book);
        }
    }

    /// Claim a queued request or join its running attempt. None means it completed.
    pub async fn foreground_download(&self, book: BookId) -> Result<Option<DownloadAttempt>, DownloadWaitError> {
        let (id, mut completion) = self.0.lock().expect("library update state").request_download(book).ok_or(DownloadWaitError::Closed)?;
        if let Some(attempt) = self.start_download(book, id) {
            return Ok(Some(attempt));
        }
        match completion.wait_for(|state| matches!(state, DownloadState::Downloaded | DownloadState::NotDownloaded)).await {
            Ok(state) if *state == DownloadState::Downloaded => Ok(None),
            _ => Err(DownloadWaitError::Interrupted),
        }
    }

    pub fn start_download(&self, book: BookId, id: u64) -> Option<DownloadAttempt> {
        let mut state = self.0.lock().expect("library update state");
        let Some((current, download)) = state.downloads.get_mut(&book) else {
            return None;
        };
        if *current != id || *download.borrow() != DownloadState::Queued {
            return None;
        }
        download.send_replace(DownloadState::Downloading(DownloadProgress::ZERO));
        state.download(book, DownloadState::Downloading(DownloadProgress::ZERO));
        Some(DownloadAttempt { events: self.clone(), book, id })
    }

    fn update_download(&self, book: BookId, id: u64, download: DownloadState) -> bool {
        let mut state = self.0.lock().expect("library update state");
        let Some((current, previous)) = state.downloads.get_mut(&book) else {
            return false;
        };
        if *current != id {
            return false;
        }
        if *previous.borrow() == download {
            return false;
        }
        previous.send_replace(download.clone());
        if !matches!(download, DownloadState::Downloading(_)) {
            state.downloads.remove(&book);
        }
        state.download(book, download);
        true
    }

    pub fn close(&self) {
        let mut state = self.0.lock().expect("library update state");
        state.closed.send_replace(true);
        state.downloads.clear();
        for sender in state.subscribers.drain(..) {
            sender.close();
        }
    }
}

/// Dropping an operation removes its busy reason, including on cancellation.
pub struct ForegroundActivity {
    events: LibraryEvents,
    reason: LibraryBusyReason,
}

impl Drop for ForegroundActivity {
    fn drop(&mut self) {
        let mut state = self.events.0.lock().expect("library update state");
        let previous = state.activity();
        if let Some(index) = state.active.iter().position(|reason| *reason == self.reason) {
            state.active.remove(index);
        }
        state.publish_activity(previous);
    }
}

impl UpdateState {
    fn activity(&self) -> BookFileActivity {
        BookFileActivity::from_reasons(&self.active)
    }

    fn publish_activity(&mut self, previous: BookFileActivity) {
        let activity = self.activity();
        if activity != previous {
            self.send(LibraryUpdate::BookFileActivity(activity));
        }
    }

    fn request_download(&mut self, book: BookId) -> Option<(u64, watch::Receiver<DownloadState>)> {
        if *self.closed.borrow() {
            return None;
        }
        if !self.downloads.contains_key(&book) {
            self.next_attempt += 1;
            let (state, _) = watch::channel(DownloadState::Queued);
            self.downloads.insert(book, (self.next_attempt, state));
            self.download(book, DownloadState::Queued);
        }
        let (id, state) = self.downloads.get(&book).unwrap();
        Some((*id, state.subscribe()))
    }

    fn download(&mut self, book: BookId, state: DownloadState) {
        self.send(LibraryUpdate::Download(BookDownloadStatus::new(book, state)));
    }

    fn send(&mut self, update: LibraryUpdate) {
        if !*self.closed.borrow() {
            self.subscribers.retain(|sender| sender.try_send(update.clone()).is_ok());
        }
    }
}

/// Owns one running request. Dropping a cancelled future clears its progress.
/// The request ID prevents an obsolete attempt from changing a newer request.
pub struct DownloadAttempt {
    events: LibraryEvents,
    book: BookId,
    id: u64,
}

impl DownloadAttempt {
    pub fn is_current(&self) -> bool {
        self.events.is_current_download(self.book, self.id)
    }

    pub fn current_check(&self) -> impl Fn() -> bool + Send + 'static + use<> {
        let (events, book, id) = (self.events.clone(), self.book, self.id);
        move || events.is_current_download(book, id)
    }

    pub fn progress(&self, progress: DownloadProgress) {
        self.events.update_download(self.book, self.id, DownloadState::Downloading(progress));
    }

    pub fn finish(self, state: DownloadState) {
        if self.events.update_download(self.book, self.id, state) {
            self.events.contents_changed();
        }
    }
}

impl Drop for DownloadAttempt {
    fn drop(&mut self) {
        if self.events.update_download(self.book, self.id, DownloadState::NotDownloaded) {
            self.events.contents_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use library_model::BookFileActivity;
    #[test]
    fn queued_progress_is_owned_without_subscribers_and_cannot_regress_completion() {
        let router = LibraryEvents::new();
        let hash = BookId::from_bytes([7; 32]);
        router.request_downloads(&[hash]);
        let id = router.queued_downloads()[0].1;
        let attempt = router.start_download(hash, id).unwrap();
        let downloading = DownloadState::Downloading(DownloadProgress::ZERO);
        assert_eq!(router.download_state(&hash), Some(downloading.clone()));
        let updates = router.subscribe();
        assert_eq!(updates.try_recv().unwrap(), LibraryUpdate::BookFileActivity(BookFileActivity::Idle));
        assert_eq!(updates.try_recv().unwrap(), LibraryUpdate::Download(BookDownloadStatus::new(hash, downloading)));
        attempt.finish(DownloadState::Downloaded);
        assert_eq!(router.download_state(&hash), None);
        assert_eq!(updates.try_recv().unwrap(), LibraryUpdate::Download(BookDownloadStatus::new(hash, DownloadState::Downloaded)));
        router.request_downloads(&[hash]);
        assert!(!router.update_download(hash, id, DownloadState::Downloading(DownloadProgress::ZERO)));
        assert_eq!(router.download_state(&hash), Some(DownloadState::Queued));
    }

    #[test]
    fn close_discards_pending_events_and_rejects_stale_emitters() {
        let router = LibraryEvents::new();
        let updates = router.subscribe();
        router.contents_changed();
        router.close();
        router.contents_changed();
        assert!(updates.is_closed());
        assert!(router.subscribe().is_closed());
        assert!(router.is_closed());
    }
}
