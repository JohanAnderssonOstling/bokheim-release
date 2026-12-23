//! Account details loaded on request while settings is open.
use super::{AccountSnapshot, AccountStatus, CloudStorage, Service};
use crate::executor::BoxedBackendFuture;
use crate::management::LocalLibraryStorageUsage;
use crate::{LibraryId, LibrarySyncState, LibrarySyncStatus, ManagementError};
use futures_util::FutureExt;
use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountOperation {
    Login,
    VerifyEmail,
    Logout,
    DeleteAccount,
}

#[derive(Clone, Debug)]
pub struct AccountOverview {
    pub snapshot: Arc<AccountSnapshot>,
    pub local_storage_usage: Vec<LocalLibraryStorageUsage>,
    pub asset_storage_pending: HashSet<LibraryId>,
    pub operation: Option<AccountOperation>,
    pub error: Option<Arc<dyn std::error::Error + Send + Sync>>,
}

/// Why the current overview cannot recommend enabling cloud book storage.
/// This is advisory; the storage command checks current capacity on admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudStorageBlocker {
    SignInRequired,
    LibrarySizePending,
    QuotaPending,
    QuotaUnavailable,
    PendingBooksUnknown,
    InsufficientCapacity,
}

/// The account's cloud storage as far as the overview knows it. Figures from
/// an earlier refresh stay `Loaded` when a later one fails; the overview
/// reports that error on its own.
#[derive(Clone, Copy, Debug)]
pub enum CloudStorageState<'a> {
    Loading,
    Failed,
    Loaded(&'a CloudStorage),
}

/// Sync status and storage quantities interpreted from one account overview.
#[derive(Clone, Debug)]
pub struct LibraryDetails {
    pub status: LibrarySyncStatus,
    pub local_bytes: Option<u64>,
    pub server_bytes: Option<u64>,
}

impl AccountOverview {
    pub fn cloud_storage(&self) -> CloudStorageState<'_> {
        match (&self.snapshot.cloud, &self.error) {
            (Some(cloud), _) => CloudStorageState::Loaded(cloud),
            (None, Some(_)) => CloudStorageState::Failed,
            (None, None) => CloudStorageState::Loading,
        }
    }

    pub fn library_details(&self, library_id: LibraryId) -> LibraryDetails {
        let unknown = if self.snapshot.account.signed_in() { LibrarySyncState::Checking } else { LibrarySyncState::LocalOnly };
        let status = self.snapshot.sync_statuses.iter().find(|status| status.library_id == library_id).cloned().unwrap_or_else(|| LibrarySyncStatus::placeholder(library_id, unknown));
        let local_bytes = self.local_storage_usage.iter().find(|usage| usage.library_id == library_id).and_then(|usage| usage.used_bytes);
        // A loaded account listing no share reports zero.
        let server_bytes = self.snapshot.cloud.as_ref().map(|cloud| cloud.libraries.iter().find(|entry| entry.library_id == library_id).map(|entry| entry.used_bytes).unwrap_or_default());
        LibraryDetails { status, local_bytes, server_bytes }
    }

    pub fn library_cloud_storage_blocker(&self, library_id: LibraryId) -> Option<CloudStorageBlocker> {
        if !self.snapshot.account.signed_in() {
            return Some(CloudStorageBlocker::SignInRequired);
        }
        let Some(bytes) = self.local_storage_usage.iter().find(|usage| usage.library_id == library_id).and_then(|usage| usage.cloud_bytes) else {
            return Some(CloudStorageBlocker::LibrarySizePending);
        };
        // Empty libraries need no upload capacity, even before quota loads.
        if bytes == 0 {
            return None;
        }
        let cloud = match self.cloud_storage() {
            CloudStorageState::Loading => return Some(CloudStorageBlocker::QuotaPending),
            CloudStorageState::Failed => return Some(CloudStorageBlocker::QuotaUnavailable),
            CloudStorageState::Loaded(cloud) => cloud,
        };
        let Some(pending) = self.snapshot.pending_cloud_bytes else {
            return Some(CloudStorageBlocker::PendingBooksUnknown);
        };
        (bytes > cloud.usage.available_bytes().saturating_sub(pending)).then_some(CloudStorageBlocker::InsufficientCapacity)
    }
}

pub(super) struct Overview {
    pub(super) state: watch::Sender<AccountOverview>,
    requests: watch::Sender<()>,
}

impl Overview {
    pub(super) fn new(account: AccountStatus) -> Self {
        Self {
            state: watch::channel(AccountOverview { snapshot: Arc::new(AccountSnapshot::empty(account)), local_storage_usage: Vec::new(), asset_storage_pending: HashSet::new(), operation: None, error: None }).0,
            requests: watch::channel(()).0,
        }
    }

    pub(super) fn refresh(&self) {
        self.requests.send_replace(());
    }
}

enum Details {
    Local(Vec<LocalLibraryStorageUsage>, Option<u64>),
    Remote(AccountSnapshot),
}

pub(super) fn run(service: &Arc<Service>) -> BoxedBackendFuture<'static, ()> {
    let local = watch_details(service, true);
    let remote = watch_details(service, false);
    Box::pin(async move {
        tokio::join!(local, remote);
    })
}

fn watch_details(service: &Arc<Service>, local: bool) -> BoxedBackendFuture<'static, ()> {
    let weak = Arc::downgrade(service);
    let mut identity = service.subscribe_status();
    let mut libraries = service.libraries.list_changes();
    let mut requests = service.overview.requests.subscribe();
    let state = service.overview.state.clone();
    Box::pin(async move {
        let mut refresh = true;
        loop {
            let account = identity.borrow_and_update().clone();
            state.send_if_modified(|state| {
                if state.snapshot.account == account {
                    return false;
                }
                state.snapshot = Arc::new(AccountSnapshot::empty(account));
                state.local_storage_usage.clear();
                state.error = None;
                true
            });
            let observing = state.receiver_count() != 0;
            tokio::select! {
                biased;
                changed = identity.changed() => {
                    if changed.is_err() { break; }
                    refresh = true;
                }
                _ = state.closed(), if observing => { refresh = true; }
                changed = requests.changed() => {
                    if changed.is_err() { break; }
                    refresh = true;
                }
                changed = libraries.changed(), if local => {
                    if changed.is_err() { break; }
                    refresh = true;
                }
                result = async {
                    let service = weak.upgrade()?;
                    Some(AssertUnwindSafe(async {
                        if local {
                            let (usage, pending) = service.libraries.storage_usage().await?;
                            Ok(Details::Local(usage, pending))
                        } else {
                            service.account_details().await.map(Details::Remote)
                        }
                    }).catch_unwind().await.unwrap_or_else(|_| Err(ManagementError::from("account details refresh panicked"))))
                }, if refresh && observing && state.borrow().operation.is_none() => {
                    let Some(result) = result else { break };
                    refresh = false;
                    state.send_modify(|state| {
                        // Commands and identity changes cancel the load. Check
                        // again under publication lock for a concurrent change.
                        if state.operation.is_some() || requests.has_changed().unwrap_or(true) || identity.has_changed().unwrap_or(true) || (local && libraries.has_changed().unwrap_or(true)) || state.snapshot.account != *identity.borrow() {
                            refresh = true;
                            return;
                        }
                        match result {
                            Ok(Details::Local(usage, pending)) => {
                                state.local_storage_usage = usage;
                                let snapshot = Arc::make_mut(&mut state.snapshot);
                                snapshot.pending_cloud_bytes = if snapshot.account.signed_in() { pending } else { None };
                            }
                            Ok(Details::Remote(mut snapshot)) if snapshot.account == state.snapshot.account => {
                                snapshot.pending_cloud_bytes = state.snapshot.pending_cloud_bytes;
                                state.snapshot = Arc::new(snapshot);
                                state.error = None;
                            }
                            Ok(_) => refresh = true,
                            Err(error) if local => log::warn!("could not read local storage usage: {error}"),
                            Err(error) => state.error = Some(error.into()),
                        }
                    });
                }
            }
        }
    })
}
