use crate::{LibraryId, LibrarySyncStatus};

use account_client::AccountStatus;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerLibraryStorageUsage {
    pub library_id: LibraryId,
    pub library_name: String,
    pub used_bytes: u64,
}

/// The signed-in account's quota and what each library holds of it.
#[derive(Clone, Debug)]
pub struct CloudStorage {
    pub usage: account_contract::StorageUsage,
    pub libraries: Vec<ServerLibraryStorageUsage>,
}

#[derive(Clone, Debug)]
pub struct AccountSnapshot {
    pub account: AccountStatus,
    /// None while signed out or before the account's storage first loads.
    pub cloud: Option<CloudStorage>,
    pub pending_cloud_bytes: Option<u64>,
    pub sync_statuses: Vec<LibrarySyncStatus>,
}

impl AccountSnapshot {
    pub(super) fn empty(account: AccountStatus) -> Self {
        Self { account, cloud: None, pending_cloud_bytes: None, sync_statuses: Vec::new() }
    }
}
