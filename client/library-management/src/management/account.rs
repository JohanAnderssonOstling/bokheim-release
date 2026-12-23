//! Library discovery, queued changes, and account access policy.
use super::LibraryService;
use crate::account::{CloudStorage, ServerLibraryStorageUsage};
use crate::executor::{self, BackendFuture};
use crate::{LibraryHandle, LibraryId, LibrarySyncState, LibrarySyncStatus, ManagementError};
use account_client::{AuthError, PendingSessionChange, Session, SessionChange};
use client_platform_runtime::executor::run_blocking;
#[cfg(target_arch = "wasm32")]
use client_platform_web::reserve_database_capacity;
use futures_util::{StreamExt, stream};
use library_registry::{LibraryConfiguration, LibraryEntry};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct LibraryListState {
    pub libraries: Vec<LibraryEntry>,
    pub sync_statuses: Vec<LibrarySyncStatus>,
}

pub(crate) struct RemoteAccountDetails {
    pub(crate) state: LibraryListState,
    pub(crate) cloud: CloudStorage,
}

impl LibraryService {
    pub(super) async fn remove_local_library(self: &Arc<Self>, library_id: LibraryId) -> Result<(), ManagementError> {
        self.retire(&library_id);
        #[cfg(target_arch = "wasm32")]
        client_platform_web::web_storage::purge_library(library_id).await?;
        let result = self.config.registry.access(move |registry| registry.remove(&library_id)).await;
        self.send_library_list_changed();
        result
    }

    pub async fn library_asset_storage_enabled(self: &Arc<Self>, id: &LibraryId) -> Result<bool, ManagementError> {
        let id = *id;
        self.run(move |service| service.library_asset_storage_enabled_on_storage(&id)).await
    }

    pub(crate) fn library_asset_storage_enabled_on_storage(&self, id: &LibraryId) -> Result<bool, ManagementError> {
        self.config.registry.asset_storage_enabled(id)
    }
    pub(crate) async fn require_account(self: &Arc<Self>) -> Result<account_client::Session, ManagementError> {
        self.run(move |service| service.config.account.require().map_err(ManagementError::from)).await
    }
    pub fn send_library_list_changed(&self) {
        self.config.library_list_changed.send_replace(());
    }
    pub(crate) async fn apply_account_change(self: &Arc<Self>, change: PendingSessionChange) -> Result<Option<Session>, ManagementError> {
        let result = self
            .run(move |this| {
                let identity = match change.change() {
                    SessionChange::SignIn(session) => {
                        if let Some(account) = this.account_identity_on_storage()? {
                            this.bind_unowned_libraries_on_storage(&account)?;
                        }
                        let identity = session.identity();
                        this.retire_other_account_libraries_on_storage(Some(&identity))?;
                        Some(identity)
                    }
                    SessionChange::SignOut => {
                        this.retire_other_account_libraries_on_storage(None)?;
                        None
                    }
                    SessionChange::AccountDeleted { .. } => None,
                };
                // Close inaccessible libraries before publishing new credentials.
                // A failed commit restores access using the still-current account.
                let session = match change.commit().map_err(ManagementError::from) {
                    Ok(session) => session,
                    Err(error) => return Err(error),
                };
                if let Some(identity) = identity {
                    this.bind_unowned_libraries_on_storage(&identity)?;
                }
                Ok(session)
            })
            .await;
        // Restore retired handles after a failed commit, or open libraries
        // made accessible by the committed account change before returning.
        self.open_registered().await?;
        if result.is_ok() {
            // Network maintenance must not keep the account command busy.
            executor::spawn_detached(self.synchronize_account());
        }
        self.send_library_list_changed();
        result
    }

    /// Read settings details without applying remote state or opening libraries.
    pub(crate) async fn read_remote_account_details(self: &Arc<Self>) -> Result<RemoteAccountDetails, ManagementError> {
        let expected_account = self.account_identity().await?;
        let snapshot = self.config.account.request(|session| Box::pin(async move { account_client::account_snapshot(&session).await })).await.map_err(ManagementError::from)?;
        let session = self.require_account().await?;
        let libraries = snapshot.libraries;
        let remote_ids = libraries.iter().map(|library| library.library_id).collect::<HashSet<_>>();
        let mut library_storage_usage = snapshot
            .library_storage
            .into_iter()
            .map(|entry| {
                let library_id = entry.library_id;
                let library_name = libraries.iter().find(|library| library.library_id == library_id).map(|library| library.library_name.clone()).unwrap_or_else(|| "Remote library".to_owned());
                ServerLibraryStorageUsage { library_id, library_name, used_bytes: entry.used_bytes }
            })
            .collect::<Vec<_>>();
        library_storage_usage.sort_by(|a, b| b.used_bytes.cmp(&a.used_bytes).then_with(|| a.library_name.to_lowercase().cmp(&b.library_name.to_lowercase())).then_with(|| a.library_id.cmp(&b.library_id)));
        self.check_account_identity(&expected_account).await?;
        let cloud = CloudStorage { usage: snapshot.storage, libraries: library_storage_usage };
        Ok(RemoteAccountDetails { state: self.library_list_state(Some(&session), Some(&remote_ids)).await?, cloud })
    }

    /// Account maintenance owns applying remote library discovery and policy.
    async fn reconcile_remote_libraries(self: &Arc<Self>) -> Result<(), ManagementError> {
        let account = self.account_identity().await?;
        let snapshot = self.config.account.request(|session| Box::pin(async move { account_client::account_snapshot(&session).await })).await?;
        self.apply_remote_library_deletions(&snapshot.deleted_library_ids, &account).await?;
        // Pending deletions stay hidden until their server write is acknowledged.
        let pending_deletions = self
            .config
            .registry
            .access(move |registry| {
                let mut pending = registry.pending_remote_deletions()?.into_iter().map(|(remote, _)| remote).collect::<HashSet<_>>();
                for id in registry.pending_server_deletions()? {
                    pending.insert(registry.remote_library(&id)?);
                }
                Ok(pending)
            })
            .await?;
        let libraries = snapshot.libraries.into_iter().filter(|library| !pending_deletions.contains(&library.library_id)).collect::<Vec<_>>();
        #[cfg(target_arch = "wasm32")]
        reserve_database_capacity(libraries.len()).await?;
        self.check_account_identity(&account).await?;
        self.attach_remote_libraries(&libraries, &account).await?;
        self.check_account_identity(&account).await?;
        self.send_library_list_changed();
        Ok(())
    }

    pub(super) async fn publish_library_deletion(self: &Arc<Self>, id: LibraryId) -> Result<(), ManagementError> {
        let account = self.account_identity().await?;
        if account.is_none() || self.config.registry.access(move |registry| registry.device_only(&id)).await? {
            return Ok(());
        }
        if !self.config.registry.access(move |registry| registry.accessible_to_account(&id, account.as_deref())).await? {
            return Ok(());
        }
        let remote = self.config.registry.access(move |registry| registry.remote_library(&id)).await?;
        self.config
            .account
            .request(|session| {
                Box::pin(async move {
                    self.check_library_account(&id, &session).await?;
                    match account_client::delete_library(&session, &remote).await {
                        Err(error) if error.is_not_found() => Ok(()),
                        result => result.map(|_| ()),
                    }
                })
            })
            .await?;
        self.config.registry.access(move |registry| registry.complete_server_deletion(&id)).await
    }

    /// Server libraries left behind when their library became a device library.
    pub(crate) async fn flush_remote_deletions(self: &Arc<Self>) -> Result<(), ManagementError> {
        let account = self.account_identity().await?;
        for (remote, owner) in self.config.registry.access(move |registry| registry.pending_remote_deletions()).await? {
            if account.as_deref() != Some(owner.as_str()) {
                continue;
            }
            self.config
                .account
                .request(|session| {
                    let owner = owner.clone();
                    Box::pin(async move {
                        if session.identity() != owner {
                            return Err(AuthError::SignInRequired("sign in to the account that owns this library"));
                        }
                        match account_client::delete_library(&session, &remote).await {
                            Err(error) if error.is_not_found() => Ok(()),
                            result => result.map(|_| ()),
                        }
                    })
                })
                .await?;
            self.config.registry.access(move |registry| registry.complete_remote_deletion(&remote)).await?;
        }
        Ok(())
    }

    pub(crate) async fn flush_pending_library_deletions(self: &Arc<Self>) -> Result<bool, ManagementError> {
        let mut all_flushed = true;
        for id in self.config.registry.access(move |registry| registry.pending_server_deletions()).await? {
            if let Err(error) = self.publish_library_deletion(id).await {
                all_flushed = false;
                log::warn!("library {id} remains queued for server deletion: {error}");
            }
        }
        if let Err(error) = self.flush_remote_deletions().await {
            all_flushed = false;
            log::warn!("server libraries remain queued for deletion: {error}");
        }
        Ok(all_flushed)
    }

    /// `deleted` holds server ids. Device libraries never follow a server deletion.
    pub(crate) async fn apply_remote_library_deletions(self: &Arc<Self>, deleted: &[LibraryId], account: &Option<String>) -> Result<(), ManagementError> {
        let _location = self.config.library_location_lock.lock().await;
        let local_ids = self.list().await?.into_iter().map(|entry| *entry.library_id()).collect::<HashSet<_>>();
        let deleted = deleted.to_vec();
        let deleted = self.config.registry.access(move |registry| deleted.iter().filter_map(|remote| registry.local_library(remote).transpose()).collect::<library_registry::RegistryResult<Vec<_>>>()).await?;
        for library_id in deleted.iter().filter(|library_id| local_ids.contains(library_id)) {
            let id = *library_id;
            let account = account.clone();
            self.run(move |this| this.check_account_identity_on_storage(&account)).await?;
            self.remove_local_library(id).await?;
            self.config.registry.access(move |registry| registry.complete_server_deletion(&id)).await?;
        }
        Ok(())
    }

    pub async fn attach_remote_libraries(self: &Arc<Self>, remote: &[account_contract::LibraryDefinition], account: &Option<String>) -> Result<(), ManagementError> {
        let account = account.clone();
        let expected_account = account.clone();
        let _storage_change = self.config.storage_change_lock.lock().await;
        let remote = remote.to_vec();
        let (needing_open, changed, registered) = self
            .run(move |this| {
                this.check_account_identity_on_storage(&expected_account)?;
                let mut registered = Vec::new();
                let mut needing_open = Vec::new();
                let mut changed = false;
                for library in &remote {
                    // A library that left and rejoined the account has a new server id.
                    let id = this.config.registry.local_library(&library.library_id)?.unwrap_or(library.library_id);
                    if this.config.registry.device_only(&id)? {
                        continue;
                    }
                    this.bind_to_current_account_on_storage(&id)?;
                    let existing = this.config.registry.entry(&id)?;
                    if this.config.registry.is_detached(&id)? {
                        continue;
                    }
                    registered.push(id);
                    // A stale server snapshot must not undo an offline rename.
                    if this.config.registry.pending_library_name(&id)?.is_some() {
                        continue;
                    }
                    let renamed = existing.as_ref().map(|entry| entry.library_name()) != Some(library.library_name.as_str());
                    if renamed {
                        changed = true;
                    }
                    // Library-list reconciliation updates registry metadata only. A live
                    // Library owns expensive shared resources (pool, scanner, sync manager,
                    // event forwarding) and must survive metadata refreshes unchanged.
                    let library_root = if existing.is_none() { this.effective_library_root()? } else { this.config.registry.default_library_root().to_owned() };
                    this.config.registry.attach_remote(&id, &library.library_name, &library_root)?;
                    if this.try_handle(&id).is_none() {
                        needing_open.push(id);
                    }
                }
                Ok((needing_open, changed, registered))
            })
            .await?;
        drop(_storage_change);
        // Each open rechecks registry policy in its own storage command. A
        // failed open leaves the library listed but unavailable.
        for library_id in needing_open {
            if let Err(error) = self.open(&library_id).await {
                log::warn!("Could not open registered library {library_id} during discovery: {error}");
            }
        }
        self.check_account_identity(&account).await?;
        if let Some(identity) = account {
            for id in registered {
                if let Some(handle) = self.try_handle(&id) {
                    handle.mark_remote_registered(identity.clone()).await?;
                }
            }
        }
        if changed {
            self.send_library_list_changed();
        }
        Ok(())
    }

    pub async fn library_list_state(self: &Arc<Self>, session: Option<&account_client::Session>, remote: Option<&HashSet<LibraryId>>) -> Result<LibraryListState, ManagementError> {
        let libraries = self.list().await?;
        let account = session.map(Session::identity);
        let ids = libraries.iter().map(|library| *library.library_id()).collect::<Vec<_>>();
        let configurations = self.config.registry.access(move |registry| ids.into_iter().map(|id| Ok((id, registry.configuration(&id)?))).collect::<library_registry::RegistryResult<Vec<_>>>()).await?;
        let requests = configurations.into_iter().map(|(id, configuration)| {
            let remote_present = remote.map(|remote| remote.contains(&configuration.remote(&id)));
            library_sync_status(id, self.try_handle(&id), configuration, account.as_deref(), remote_present)
        });
        let sync_statuses = stream::iter(requests).buffered(4).collect().await;
        Ok(LibraryListState { libraries, sync_statuses })
    }

    async fn publish_library_name(self: &Arc<Self>, id: LibraryId) -> Result<(), ManagementError> {
        let account = self.account_identity().await?;
        if account.is_none() || self.config.registry.access(move |registry| registry.device_only(&id)).await? {
            return Ok(());
        }
        if !self.config.registry.access(move |registry| registry.accessible_to_account(&id, account.as_deref())).await? {
            return Ok(());
        }
        let Some(name) = self.config.registry.access(move |registry| registry.pending_library_name(&id)).await? else { return Ok(()) };
        let remote = self.config.registry.access(move |registry| registry.remote_library(&id)).await?;
        self.config
            .account
            .request(|session| {
                let name = name.clone();
                Box::pin(async move {
                    self.check_library_account(&id, &session).await?;
                    account_client::rename_library(&session, remote, name).await
                })
            })
            .await?;
        // A second rename during the request must remain queued.
        self.config.registry.access(move |registry| registry.acknowledge_library_name(&id, &name)).await
    }

    pub(super) async fn publish_library_changes(self: &Arc<Self>, id: LibraryId) -> Result<(), ManagementError> {
        if self.current_account().await?.is_none() {
            return Ok(());
        }
        if self.try_handle(&id).is_some() {
            self.ensure_remote_library(id).await?;
        }
        let name = self.publish_library_name(id).await;
        self.send_library_list_changed();
        name
    }

    /// Startup, account commands, and global server events share this flow.
    pub fn synchronize_account(self: &Arc<Self>) -> impl BackendFuture<()> + use<> {
        // Capture cancellation before dispatch, so an unpolled continuation
        // cannot adopt an identity committed by a later command.
        let mut identity = self.config.account.subscribe_status();
        let service = self.clone();
        async move {
            let work = async {
                let account = service.account_identity().await?;
                if account.is_none() {
                    return Ok(());
                }
                // Existing libraries can sync immediately. Registration and
                // policy changes request their own refresh when committed.
                service.request_remote_work();
                let (writes, refresh) = tokio::join!(service.flush_account_writes_cycle(), service.reconcile_remote_libraries());
                service.check_account_identity(&account).await?;
                writes?;
                refresh
            };
            tokio::select! {
                biased;
                _ = identity.changed() => {},
                result = work => {
                    if let Err(error) = result {
                        log::warn!("account synchronization will resume on the next request: {error}");
                    }
                },
            }
        }
    }

    async fn flush_account_writes_cycle(self: &Arc<Self>) -> Result<(), ManagementError> {
        let mut failure = None;
        for entry in self.list().await? {
            if let Err(error) = self.publish_library_changes(*entry.library_id()).await {
                log::warn!("library {} has pending account changes: {error}", entry.library_id());
                failure.get_or_insert(error);
            }
        }
        if !self.flush_pending_library_deletions().await? {
            failure.get_or_insert_with(|| ManagementError::from("library deletions remain pending"));
        }
        failure.map_or(Ok(()), Err)
    }

    pub(crate) fn retire_other_account_libraries_on_storage(&self, account: Option<&str>) -> Result<(), ManagementError> {
        for library in self.open_handles() {
            if self.config.registry.entry(library.id())?.is_none() {
                continue;
            }
            if !self.config.registry.accessible_to_account(library.id(), account)? {
                self.retire(library.id());
            }
        }
        Ok(())
    }

    pub(crate) async fn check_library_account(self: &Arc<Self>, id: &LibraryId, session: &Session) -> Result<(), AuthError> {
        let id = *id;
        let session = session.clone();
        let registry = self.config.registry.clone();
        run_blocking(move || {
            if registry.device_only(&id).map_err(|error| AuthError::from(std::io::Error::other(error)))? {
                return Err(AuthError::SignInRequired("this library is kept only on this device"));
            }
            if registry.accessible_to_account(&id, Some(&session.identity())).map_err(|error| AuthError::from(std::io::Error::other(error)))? {
                Ok(())
            } else {
                Err(AuthError::SignInRequired("sign in to the account that owns this library"))
            }
        })
        .await
        .map_err(|error| AuthError::InvalidData(error.to_string()))?
    }

    pub async fn check_account_identity(self: &Arc<Self>, account: &Option<String>) -> Result<(), ManagementError> {
        let account = account.clone();
        self.run(move |service| service.check_account_identity_on_storage(&account)).await
    }

    pub(crate) fn check_account_identity_on_storage(&self, account: &Option<String>) -> Result<(), ManagementError> {
        if self.account_identity_on_storage()? != *account {
            return Err(ManagementError::from("account changed during background synchronization"));
        }
        Ok(())
    }
}

async fn library_sync_status(id: LibraryId, handle: Option<LibraryHandle>, configuration: LibraryConfiguration, account: Option<&str>, remote_present: Option<bool>) -> LibrarySyncStatus {
    let belongs_to_account = configuration.accessible_to_account(account);
    let device_only = configuration.device_only();
    if let Some(handle) = handle {
        match handle.sync_status(account.is_some() && belongs_to_account && !device_only, remote_present).await {
            Ok(mut status) => {
                status.asset_storage_enabled &= configuration.asset_storage_enabled();
                if account.is_some() && !belongs_to_account {
                    status.state = LibrarySyncState::AccountRequired;
                }
                return status;
            }
            Err(error) => log::warn!("Could not read sync status for library {}: {error}", id),
        }
    }
    let mut status = LibrarySyncStatus::placeholder(id, LibrarySyncState::Unavailable);
    status.asset_storage_enabled = configuration.asset_storage_enabled();
    status
}
