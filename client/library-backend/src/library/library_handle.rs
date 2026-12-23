//! Shared async access and lifetime observation for one library.

use super::import::queue::ImportQueue;
use super::{LibraryOpenOptions, LibraryResources};
use crate::database::LibraryDatabase;
use crate::{executor, LibraryError, LibraryId};
use client_platform_runtime::task_scope::until_cancelled;
use library_files::AssetStore;
use library_model::BookFileActivity;
use std::ops::Deref;
use std::sync::{atomic::Ordering, Arc, Mutex};
#[cfg(not(target_arch = "wasm32"))]
use tokio::sync::RwLockReadGuard;

/// Keep a file operation admitted until it finishes. Shared access does not
/// serialize ordinary actions; only root replacement takes exclusive access.
pub(super) struct StorageSnapshot<'a> {
    assets: &'a AssetStore,
    #[cfg(not(target_arch = "wasm32"))]
    _access: RwLockReadGuard<'a, ()>,
}

impl Deref for StorageSnapshot<'_> {
    type Target = AssetStore;

    fn deref(&self) -> &Self::Target {
        self.assets
    }
}

#[derive(Clone)]
pub struct LibraryHandle {
    pub(super) owner: Arc<LibraryOwner>,
    pub(super) host: Option<Arc<dyn Send + Sync>>,
}

/// Caller-owned lifetime. Application operations retain resources independently;
/// closing the final handle cancels them through the library closure signal.
pub(super) struct LibraryOwner {
    pub resources: Arc<LibraryResources>,
    pub imports: Mutex<ImportQueue>,
    pub background: Mutex<Option<executor::BackendTask<()>>>,
}

impl LibraryOwner {
    fn close(&self) {
        self.resources.database.close();
        self.resources.events.close();
        self.background.lock().expect("library background task").take();
        #[cfg(all(feature = "watcher", not(target_arch = "wasm32")))]
        self.resources.watcher.lock().expect("library folder watcher").take();
    }
}

impl Drop for LibraryOwner {
    fn drop(&mut self) {
        self.close();
    }
}

impl LibraryHandle {
    pub async fn open(options: LibraryOpenOptions) -> Result<Self, LibraryError> {
        let resources = LibraryResources::open(options).await?;
        Ok(Self::from_resources(resources))
    }

    pub(super) fn from_resources(resources: LibraryResources) -> Self {
        let resources = Arc::new(resources);
        Self { owner: Arc::new(LibraryOwner { resources, imports: Mutex::new(ImportQueue::default()), background: Mutex::new(None) }), host: None }
    }

    /// Attach the application lifetime to a client copy. The service retains
    /// handles without a host, so this does not create an ownership cycle.
    pub fn new(mut handle: Self, host: Arc<dyn Send + Sync>) -> Self {
        handle.host = Some(host);
        handle
    }

    /// Retain file access until this operation finishes. Closure rejects new
    /// work and wakes callers waiting for access while a folder change drains it.
    pub(super) async fn storage(&self) -> Result<StorageSnapshot<'_>, LibraryError> {
        until_cancelled(
            async {
                // Folder changes close the handle before draining admitted file work.
                #[cfg(not(target_arch = "wasm32"))]
                let access = self.owner.resources.file_access.read().await;
                StorageSnapshot {
                    assets: &self.owner.resources.storage,
                    #[cfg(not(target_arch = "wasm32"))]
                    _access: access,
                }
            },
            self.closed(),
        )
        .await
        .ok_or_else(|| LibraryError::from("library is no longer running"))
    }

    /// Database calls own their scheduling and connection access.
    pub(super) fn database(&self) -> &LibraryDatabase {
        &self.owner.resources.database
    }

    pub fn is_closed(&self) -> bool {
        self.owner.resources.events.is_closed()
    }

    pub async fn closed(&self) {
        self.owner.resources.events.closed().await;
    }

    pub fn id(&self) -> &LibraryId {
        &self.owner.resources.id
    }

    /// Read current scan activity immediately, without dispatching work.
    pub fn scanning(&self) -> bool {
        self.owner.resources.scanning.load(Ordering::Acquire)
    }

    /// Read current file-operation activity without waiting for a subscription event.
    pub fn book_file_activity(&self) -> BookFileActivity {
        self.owner.resources.events.activity()
    }

    /// Queue a filesystem scan without delaying navigation or duplicating an active scan.
    #[cfg(all(feature = "scanner", not(target_arch = "wasm32")))]
    pub fn request_filesystem_scan(&self) {
        if !self.is_closed() && !self.scanning() {
            self.owner.resources.requests.scan();
        }
    }

    pub fn shutdown(&self) {
        self.owner.close();
    }
}
