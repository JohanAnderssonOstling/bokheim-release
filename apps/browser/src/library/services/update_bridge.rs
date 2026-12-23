//! Translates backend library updates into GPUI events.

use library_backend::{BookDownloadStatus, DownloadState};
use std::collections::{HashMap, HashSet};

use content_address::BookId;
use gpui::{AppContext, Context, Entity, EventEmitter, Task, WeakEntity};
use library_backend::LibraryClient;
use library_model::{BrowseLocation, LibraryUpdate};
use ui_components::Failure;
use ui_text::text;

use crate::ui::{book_transfer_error_message, notify_error};

/// Rows seed availability until the download stream publishes a newer state.
pub(crate) fn initial_download_state(downloaded: bool) -> DownloadState {
    if downloaded { DownloadState::Downloaded } else { DownloadState::NotDownloaded }
}

pub(crate) struct LibraryContentsChanged;
pub(crate) struct LibraryFileActionsChanged;

pub(super) struct BookUpdates;
impl EventEmitter<()> for BookUpdates {}
impl EventEmitter<DownloadState> for BookUpdates {}

pub(crate) struct LibraryUpdateBridge {
    library: LibraryClient,
    downloads: HashMap<BookId, DownloadState>,
    pub(crate) browse_downloads: HashSet<BrowseLocation>,
    book_events: HashMap<BookId, WeakEntity<BookUpdates>>,
    book_count: Option<usize>,
    _updates: Task<()>,
    _book_count_request: Option<Task<()>>,
}

impl EventEmitter<LibraryContentsChanged> for LibraryUpdateBridge {}
impl EventEmitter<LibraryFileActionsChanged> for LibraryUpdateBridge {}

impl LibraryUpdateBridge {
    pub(crate) fn create<C: AppContext>(library: LibraryClient, cx: &mut C) -> Entity<Self> {
        cx.new(|cx| Self::new(library, cx))
    }

    fn new(library: LibraryClient, cx: &mut Context<Self>) -> Self {
        let update_library = library.clone();
        let task = cx.spawn(async move |bridge, cx| {
            let updates = match update_library.updates() {
                Ok(state) => state,
                Err(error) => {
                    log::error!("failed to subscribe to library updates: {error}");
                    return;
                }
            };
            while let Ok(update) = updates.recv().await {
                // Everything already queued describes the same instant, so it
                // is answered together. "Contents changed" is idempotent — ten
                // copies ask for exactly what one asks for — and cover
                // notifications compose by union, so a burst costs one reload
                // instead of one per book.
                let mut batch = UpdateBatch::default();
                batch.absorb(update);
                while let Ok(update) = updates.try_recv() {
                    batch.absorb(update);
                }
                cx.defer_update(bridge.clone(), move |bridge, cx| bridge.apply(batch, cx));
            }
        });
        let mut bridge = Self { library, downloads: HashMap::new(), browse_downloads: HashSet::new(), book_events: HashMap::new(), book_count: None, _updates: task, _book_count_request: None };
        bridge.refresh_book_count(cx);
        bridge
    }

    pub(crate) fn scanning(&self) -> bool {
        self.library.scanning()
    }

    pub(crate) fn loading(&self) -> bool {
        self.book_count.is_none()
    }

    pub(crate) fn book_count(&self) -> Option<usize> {
        self.book_count
    }

    pub(crate) fn download_state(&self, book_id: BookId) -> Option<DownloadState> {
        self.downloads.get(&book_id).cloned()
    }

    pub(super) fn book_source(&mut self, book_id: BookId, cx: &mut Context<Self>) -> Entity<BookUpdates> {
        self.book_events.get(&book_id).and_then(WeakEntity::upgrade).unwrap_or_else(|| {
            let bridge = cx.weak_entity();
            let source = cx.new(|cx| {
                cx.on_release(move |_: &mut BookUpdates, cx| {
                    let _ = bridge.update(cx, |bridge, _| {
                        if bridge.book_events.get(&book_id).is_some_and(|source| source.upgrade().is_none()) {
                            bridge.book_events.remove(&book_id);
                        }
                    });
                })
                .detach();
                BookUpdates
            });
            self.book_events.insert(book_id, source.downgrade());
            source
        })
    }

    /// Book rows bootstrap the display only once. From then on the update
    /// stream owns the state; a later browse response cannot roll progress or
    /// completion back to an older row snapshot.
    pub(crate) fn track_download(&mut self, book_id: BookId, downloaded: bool) {
        self.downloads.entry(book_id).or_insert_with(|| initial_download_state(downloaded));
    }

    pub(super) fn set_download_state(&mut self, book_id: BookId, state: DownloadState, cx: &mut Context<Self>) {
        if self.downloads.get(&book_id) == Some(&state) {
            return;
        }
        self.downloads.insert(book_id, state.clone());
        if let Some(source) = self.book_events.get(&book_id).and_then(WeakEntity::upgrade) {
            source.update(cx, |_, cx| cx.emit(state));
        }
    }

    fn refresh_book_count(&mut self, cx: &mut Context<Self>) {
        let library = self.library.clone();
        self._book_count_request = Some(cx.spawn(async move |bridge, cx| {
            let result = library.book_count().await;
            cx.defer_update(bridge, |bridge, cx| match result {
                Ok(book_count) => {
                    if bridge.book_count != Some(book_count) {
                        bridge.book_count = Some(book_count);
                        cx.notify();
                    }
                }
                Err(error) => log::warn!("failed to determine whether the selected library is empty: {error}"),
            });
        }));
    }

    fn apply(&mut self, batch: UpdateBatch, cx: &mut Context<Self>) {
        let UpdateBatch { contents, file_actions, covers, downloads, download_failures, thumbnail_failure, scanning, scan_failure } = batch;
        let has_failures = !download_failures.is_empty() || thumbnail_failure.is_some() || scan_failure.is_some();
        if has_failures {
            let owner = cx.entity_id();
            // Feedback and state share one UI update, owned by the session
            // rather than the card that initiated the operation.
            let shown = cx.with_window(owner, |window, cx| {
                for (_, failure) in download_failures {
                    notify_error("book-download-error", book_transfer_error_message(failure), window, cx);
                }
                if let Some(failure) = thumbnail_failure {
                    let message = match failure {
                        Some(Failure::StorageFull) => text!(browse::cover_storage_full),
                        Some(Failure::ReadOnlyStorage | Failure::PermissionDenied) => text!(browse::cover_storage_not_writable),
                        Some(Failure::LibraryFolderUnavailable) => text!(browse::cover_storage_unavailable),
                        _ => text!(browse::cover_generation_failed),
                    };
                    notify_error("thumbnail-error", message, window, cx);
                }
                if let Some((failure, full_storage_path)) = scan_failure {
                    let message = match (failure, full_storage_path) {
                        (Some(Failure::StorageFull), Some(path)) => text!(browse::scan_storage_full_at).replace("{path}", &path),
                        (Some(Failure::StorageFull), None) => text!(browse::scan_storage_full).to_owned(),
                        (Some(Failure::ReadOnlyStorage | Failure::PermissionDenied), _) => text!(browse::scan_storage_not_writable).to_owned(),
                        (Some(Failure::LibraryFolderUnavailable), _) => text!(browse::scan_storage_unavailable).to_owned(),
                        _ => text!(browse::scan_failed).to_owned(),
                    };
                    notify_error("library-scan-error", message, window, cx);
                }
            });
            if shown.is_none() && has_failures {
                log::warn!("could not show library update failure: no current window");
            }
        }
        if file_actions {
            cx.emit(LibraryFileActionsChanged);
        }
        let scan_finished = scanning && !self.library.scanning();
        if scan_finished {
            self.book_count = None;
        }
        if scanning {
            cx.notify();
        }
        if contents || scan_finished {
            self.refresh_book_count(cx);
        }
        if contents {
            cx.emit(LibraryContentsChanged);
        }
        crate::library::widgets::forget_missing_covers(&covers, cx);
        for book_id in covers {
            if let Some(source) = self.book_events.get(&book_id).and_then(WeakEntity::upgrade) {
                source.update(cx, |_, cx| cx.emit(()));
            }
        }
        for status in downloads {
            self.set_download_state(status.book_id, status.state, cx);
        }
    }
}

/// Everything that arrived before the UI could answer, folded by how each kind
/// of update composes.
#[derive(Default)]
struct UpdateBatch {
    contents: bool,
    file_actions: bool,
    covers: HashSet<BookId>,
    /// Kept per book: each status names a different book, or supersedes an
    /// earlier status for the same one.
    downloads: Vec<BookDownloadStatus>,
    download_failures: Vec<(BookId, Option<ui_components::Failure>)>,
    thumbnail_failure: Option<Option<Failure>>,
    scanning: bool,
    scan_failure: Option<(Option<Failure>, Option<String>)>,
}

impl UpdateBatch {
    fn absorb(&mut self, update: LibraryUpdate) {
        match update {
            LibraryUpdate::Contents => self.contents = true,
            LibraryUpdate::BookFileActivity(_) | LibraryUpdate::CatalogImportsChanged | LibraryUpdate::SyncStatusChanged => self.file_actions = true,
            LibraryUpdate::Annotations => {}
            LibraryUpdate::Covers(book_ids) => self.covers.extend(book_ids),
            LibraryUpdate::ThumbnailFailed { failure, .. } => self.thumbnail_failure = Some(failure),
            LibraryUpdate::Download(status) => {
                self.downloads.retain(|existing| existing.book_id != status.book_id);
                self.downloads.push(status);
            }
            LibraryUpdate::DownloadFailed { book_id, failure } => {
                self.download_failures.retain(|(hash, _)| *hash != book_id);
                self.download_failures.push((book_id, failure));
            }
            LibraryUpdate::Scanning(_) => self.scanning = true,
            LibraryUpdate::ScanFailed { failure, full_storage_path } => self.scan_failure = Some((failure, full_storage_path)),
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32"), not(feature = "kobo")))]
mod tests {
    use super::*;
    use crate::library::LibrarySession;
    use gpui::{Subscription, TestAppContext};
    use library_model::DownloadProgress;

    #[test]
    fn download_alerts_survive_progress_coalescing_and_keep_each_books_failure() {
        let first = BookId::from_bytes([1; 32]);
        let second = BookId::from_bytes([2; 32]);
        let mut batch = UpdateBatch::default();
        use ui_components::Failure;
        batch.absorb(LibraryUpdate::DownloadFailed { book_id: first, failure: Some(Failure::StorageFull) });
        batch.absorb(LibraryUpdate::Download(BookDownloadStatus::new(first, DownloadState::NotDownloaded)));
        batch.absorb(LibraryUpdate::DownloadFailed { book_id: second, failure: Some(Failure::PermissionDenied) });
        assert_eq!(batch.download_failures, vec![(first, Some(Failure::StorageFull)), (second, Some(Failure::PermissionDenied))]);
        assert_eq!(batch.downloads, vec![BookDownloadStatus::new(first, DownloadState::NotDownloaded)]);
    }

    struct DownloadListener {
        states: Vec<DownloadState>,
        subscription: Option<Subscription>,
    }

    #[gpui::test]
    async fn downloads_dispatch_only_to_owners_of_the_matching_book(cx: &mut TestAppContext) {
        let _backend = crate::test_support::BACKEND.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_directory, _session, library, _app_client) = LibrarySession::test_context(cx).await;
        let updates = library.updates();
        let hash = BookId::from_bytes([11; 32]);
        let other_hash = BookId::from_bytes([12; 32]);
        let mut listen = |hash| cx.new(|cx| DownloadListener { states: Vec::new(), subscription: Some(library.subscribe_download(hash, cx, |listener: &mut DownloadListener, state, _| listener.states.push(state.clone()))) });
        let card = listen(hash);
        let detail = listen(hash);
        let unrelated = listen(other_hash);
        let states = [DownloadState::Queued, DownloadState::Downloading(DownloadProgress::ZERO), DownloadState::Downloading(DownloadProgress::from_ratio(1, 2)), DownloadState::Downloaded];
        for state in states.iter().cloned() {
            updates.update(cx, |updates, cx| updates.set_download_state(hash, state.clone(), cx));
            updates.update(cx, |updates, cx| updates.set_download_state(hash, state, cx));
        }
        cx.update(|cx| {
            assert_eq!(card.read(cx).states, states);
            assert_eq!(detail.read(cx).states, states);
            assert!(unrelated.read(cx).states.is_empty(), "unrelated callbacks must never run");
        });
        updates.update(cx, |updates, _| {
            updates.track_download(hash, false);
            assert_eq!(updates.download_state(hash), Some(DownloadState::Downloaded), "stale rows must not replace stream state");
        });
        card.update(cx, |listener, _| {
            listener.subscription.take();
        });
        cx.update(|cx| assert!(updates.read(cx).book_events[&hash].upgrade().is_some(), "the detail still owns the subscription"));
        detail.update(cx, |listener, _| {
            listener.subscription.take();
        });
        cx.update(|cx| assert!(updates.read(cx).book_events.get(&hash).is_none_or(|source| source.upgrade().is_none()), "the bridge must not keep abandoned event sources alive"));
        updates.update(cx, |updates, cx| updates.set_download_state(hash, DownloadState::NotDownloaded, cx));
        cx.update(|cx| assert!(!updates.read(cx).book_events.contains_key(&hash)));
    }
}
