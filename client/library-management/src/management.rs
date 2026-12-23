//! Library lifecycle and storage policy.
use crate::executor::{BackendOutput, BackendSend};
use crate::library::{LibraryHandle, LibraryOpenOptions};
use crate::{LibraryId, ManagementError};
use account_client::{Session, Url};
use cpu_contract::CpuHost;
use library_registry::{LibraryConfiguration, LibraryEntry, LibraryRegistry, RemoteReset};
use library_services::account::LibraryAccount;
use library_services::interest::{InterestLease, NotificationInterest};
use operation_failure::{Failure, OperationError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::watch;

mod account;
mod background;
mod client;
mod folder_error;
mod lifecycle;
mod locations;
#[cfg(not(target_arch = "wasm32"))]
mod root_recovery;
pub use folder_error::{LibraryFolderError, LibraryFolderStep};
#[cfg(not(target_arch = "wasm32"))]
mod library_move;
mod quota;
mod registration;
pub use account::LibraryListState;
mod statistics;
pub use client::{CreatedLibraries, LibraryCreation, ManagementClient, NotificationLease};
pub use statistics::LocalLibraryStorageUsage;

/// Host capabilities; library creation does not depend on an application object.
pub struct LibraryServiceConfig {
    pub registry: LibraryRegistry,
    #[cfg(not(target_arch = "wasm32"))]
    pub preference_storage_root: std::path::PathBuf,
    pub cpu: Arc<dyn CpuHost>,
    pub account: LibraryAccount,
    pub notification_interest: NotificationInterest,
    pub sync_server: Url,
    pub metadata_server: String,
    pub library_list_changed: watch::Sender<()>,
    pub cloud_quota_lock: Arc<tokio::sync::Mutex<()>>,
    pub library_location_lock: Arc<tokio::sync::Mutex<()>>,
    pub storage_change_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    pub root_failures: async_channel::Sender<LibraryId>,
}

/// Shared library ownership; background workers retain weak references.
pub struct LibraryService {
    pub(crate) config: LibraryServiceConfig,
    // None means shutdown has started. Retained clients cannot reopen libraries.
    handles: Mutex<Option<HashMap<LibraryId, LibraryHandle>>>,
    opening: tokio::sync::Mutex<()>,
}

impl Drop for LibraryService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl LibraryService {
    pub fn new(config: LibraryServiceConfig) -> Arc<Self> {
        Arc::new(Self { config, handles: Mutex::new(Some(HashMap::new())), opening: tokio::sync::Mutex::new(()) })
    }

    /// Resolve an already-open library at a transport or workflow boundary.
    pub fn handle(&self, id: &LibraryId) -> Result<LibraryHandle, ManagementError> {
        self.try_handle(id).ok_or_else(|| ManagementError::from(format!("library {id} is not open")))
    }

    pub(crate) fn try_handle(&self, id: &LibraryId) -> Option<LibraryHandle> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner).as_ref()?.get(id).filter(|handle| !handle.is_closed()).cloned()
    }

    pub(crate) fn open_handles(&self) -> Vec<LibraryHandle> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|handles| handles.values().filter(|handle| !handle.is_closed()).cloned().collect()).unwrap_or_default()
    }

    // The caller holds `opening` across root changes and construction. Handle
    // lookups stay available, but closed handles cannot accept new clients.
    async fn open_handle(self: &Arc<Self>, id: LibraryId, reset_local_presence: bool) -> Result<(), ManagementError> {
        if self.handles.lock().unwrap_or_else(PoisonError::into_inner).is_none() {
            return Err(ManagementError::from("library service has shut down"));
        }
        if self.try_handle(&id).is_some() {
            return Ok(());
        }
        let (options, reset_token) = self.open_options(id).await?;
        #[cfg(not(target_arch = "wasm32"))]
        let options = LibraryOpenOptions { reset_local_presence: reset_local_presence || options.reset_local_presence, ..options };
        #[cfg(target_arch = "wasm32")]
        let _ = reset_local_presence;
        #[cfg(not(target_arch = "wasm32"))]
        let storage_identity = options.storage_identity.clone().ok_or("validated storage identity is missing")?;
        let handle = LibraryHandle::open(options).await?;
        self.run(move |service| {
            // Finalize the applied reset and publish in the same storage command
            // as the access check. A failed acknowledgement leaves no live handle.
            service.entry_on_storage(&id)?;
            let mut handles = service.handles.lock().unwrap_or_else(PoisonError::into_inner);
            let handles = handles.as_mut().ok_or_else(|| ManagementError::from("library service has shut down"))?;
            // Shutdown cannot interleave with acknowledgement and publication.
            if let Some(token) = reset_token {
                service.config.registry.acknowledge_remote_reset(&id, token)?;
            }
            handles.insert(id, handle);
            Ok(())
        })
        .await?;
        #[cfg(not(target_arch = "wasm32"))]
        self.config.registry.access(move |registry| registry.remember_library_root(&id, storage_identity.as_bytes())).await?;
        if let Some(library) = self.try_handle(&id) {
            library.initialize_background();
        }
        Ok(())
    }

    pub fn retire(&self, id: &LibraryId) {
        if let Some(handle) = self.handles.lock().unwrap_or_else(PoisonError::into_inner).as_mut().and_then(|handles| handles.remove(id)) {
            handle.shutdown();
        }
    }

    /// Stop libraries immediately even when clients retain the service.
    pub fn shutdown(&self) {
        let handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(handles) = handles {
            for handle in handles.into_values() {
                handle.shutdown();
            }
        }
    }

    pub(crate) async fn run<T: BackendOutput + Send>(self: &Arc<Self>, operation: impl FnOnce(Arc<Self>) -> Result<T, ManagementError> + BackendSend + Send + 'static) -> Result<T, ManagementError> {
        let service = self.clone();
        self.config.registry.access(move |_| Ok(operation(service))).await?
    }

    pub fn list_changes(&self) -> watch::Receiver<()> {
        self.config.library_list_changed.subscribe()
    }

    pub fn notification_interest(&self) -> InterestLease {
        self.config.notification_interest.view()
    }

    pub async fn current_account(self: &Arc<Self>) -> Result<Option<Session>, ManagementError> {
        self.run(move |service| service.current_account_on_storage()).await
    }

    pub(crate) fn current_account_on_storage(&self) -> Result<Option<Session>, ManagementError> {
        self.config.account.current().map_err(ManagementError::from)
    }

    pub async fn account_identity(self: &Arc<Self>) -> Result<Option<String>, ManagementError> {
        self.run(move |service| service.account_identity_on_storage()).await
    }

    pub(crate) fn account_identity_on_storage(&self) -> Result<Option<String>, ManagementError> {
        Ok(self.current_account_on_storage()?.as_ref().map(Session::identity))
    }

    pub(crate) fn update_library_owner_on_storage(&self, id: &LibraryId) -> Result<(), ManagementError> {
        if let Some(library) = self.try_handle(id) {
            let owner = match self.config.registry.configuration(id)? {
                LibraryConfiguration::Account { owner, .. } => Some(owner),
                _ => None,
            };
            library.set_account_owner(owner);
        }
        Ok(())
    }

    pub(crate) fn bind_to_current_account_on_storage(&self, id: &LibraryId) -> Result<(), ManagementError> {
        if !self.config.registry.device_only(id)? {
            if let Some(account) = self.account_identity_on_storage()? {
                self.config.registry.bind_library_account(id, &account)?;
            }
        }
        self.update_library_owner_on_storage(id)
    }

    pub(crate) fn bind_unowned_libraries_on_storage(&self, account: &str) -> Result<(), ManagementError> {
        self.config.registry.bind_unowned_libraries(account)?;
        for library in self.open_handles() {
            self.update_library_owner_on_storage(library.id())?;
        }
        Ok(())
    }

    pub async fn list(self: &Arc<Self>) -> Result<Vec<LibraryEntry>, ManagementError> {
        self.run(move |service| service.list_on_storage()).await
    }

    pub(crate) fn list_on_storage(&self) -> Result<Vec<LibraryEntry>, ManagementError> {
        self.config.registry.entries_for_account(self.account_identity_on_storage()?.as_deref())
    }

    pub async fn entry(self: &Arc<Self>, library_id: &LibraryId) -> Result<LibraryEntry, ManagementError> {
        let library_id = *library_id;
        self.run(move |service| service.entry_on_storage(&library_id)).await
    }

    pub(crate) fn entry_on_storage(&self, library_id: &LibraryId) -> Result<LibraryEntry, ManagementError> {
        if !self.config.registry.accessible_to_account(library_id, self.account_identity_on_storage()?.as_deref())? {
            return Err(ManagementError::from(OperationError::classified(Failure::SignInRequired, "sign in to the account that owns this library")));
        }
        self.config.registry.entry(library_id)?.ok_or_else(|| ManagementError::from(format!("library not found: {library_id}")))
    }

    /// Startup isolates unavailable libraries so other libraries can still open.
    pub async fn open_registered(self: &Arc<Self>) -> Result<(), ManagementError> {
        for entry in self.list().await? {
            if self.try_handle(entry.library_id()).is_some() {
                continue;
            }
            if let Err(error) = self.open(entry.library_id()).await {
                log::warn!("Could not open library {} during startup: {error}", entry.library_id());
            }
        }
        Ok(())
    }

    pub async fn create_with_asset_storage(self: &Arc<Self>, name: String, asset_storage_enabled: bool) -> Result<LibraryEntry, ManagementError> {
        let entry = self.register_with_asset_storage(&name, None, asset_storage_enabled).await?;
        self.finish_created(entry).await
    }

    /// Register first so a caller adding folders can report registration and open failures separately.
    pub async fn register_with_asset_storage(self: &Arc<Self>, name: &str, locator: Option<String>, asset_storage_enabled: bool) -> Result<LibraryEntry, ManagementError> {
        let name = name.to_owned();
        self.run(move |this| {
            let previous = this.config.registry.entries()?;
            let library_root = if locator.is_none() { this.effective_library_root()? } else { this.config.registry.default_library_root().to_owned() };
            // A folder registered before keeps its configuration.
            let entry = this.config.registry.create_with_storage_root(&name, locator, asset_storage_enabled, &library_root)?;
            this.bind_to_current_account_on_storage(entry.library_id())?;
            if previous.iter().any(|old| old.library_id() == entry.library_id() && old.storage_locator() != entry.storage_locator()) {
                this.retire(entry.library_id());
            }
            Ok(entry)
        })
        .await
    }

    /// The check and creation share one storage command to avoid duplicate import destinations.
    pub async fn ensure_import_library(self: &Arc<Self>) -> Result<LibraryEntry, ManagementError> {
        let _location = self.config.library_location_lock.lock().await;
        for entry in self.list().await? {
            if self.try_handle(entry.library_id()).is_some() || self.open(entry.library_id()).await.is_ok() {
                return Ok(entry);
            }
        }
        let enabled = self.current_account().await?.is_some();
        let entry = self.register_with_asset_storage("Library", None, enabled).await?;
        self.finish_created(entry).await
    }

    pub async fn finish_created(self: &Arc<Self>, entry: LibraryEntry) -> Result<LibraryEntry, ManagementError> {
        self.open(entry.library_id()).await?;
        self.config.library_list_changed.send_replace(());
        if let Err(error) = self.publish_library_changes(*entry.library_id()).await {
            log::warn!("library creation has pending account changes: {error}");
        }
        if let Some(library) = self.try_handle(entry.library_id()) {
            library.request_remote_refresh();
        }
        Ok(entry)
    }

    pub async fn rename_library(self: &Arc<Self>, library_id: &LibraryId, name: &str) -> Result<(), ManagementError> {
        let library_id = *library_id;
        let name = name.to_owned();
        self.run(move |this| {
            // Require an existing library; renaming must never recreate a deleted one.
            this.entry_on_storage(&library_id)?;
            this.config.registry.rename_library(&library_id, &name)?;
            this.config.library_list_changed.send_replace(());
            Ok(())
        })
        .await?;
        if let Err(error) = self.publish_library_changes(library_id).await {
            log::warn!("library rename will resume in the next sync: {error}");
        }
        if let Some(library) = self.try_handle(&library_id) {
            library.request_remote_refresh();
        }
        Ok(())
    }

    pub async fn open(self: &Arc<Self>, library_id: &LibraryId) -> Result<(), ManagementError> {
        let library_id = *library_id;
        let _opening = self.opening.lock().await;
        let result = self.open_handle(library_id, false).await;
        #[cfg(not(target_arch = "wasm32"))]
        if result.is_err() {
            let _ = self.config.root_failures.try_send(library_id);
        }
        result
    }

    /// Resolve account access, folder recovery, and storage policy in one registry command.
    pub async fn open_options(self: &Arc<Self>, library_id: LibraryId) -> Result<(LibraryOpenOptions, Option<RemoteReset>), ManagementError> {
        self.run(move |service| {
            let session = service.current_account_on_storage()?;
            let mut configuration = service.config.registry.configuration(&library_id)?;
            if !configuration.accessible_to_account(session.as_ref().map(Session::identity).as_deref()) {
                return Err(ManagementError::from(OperationError::classified(Failure::SignInRequired, "sign in to the account that owns this library")));
            }
            #[cfg(not(target_arch = "wasm32"))]
            let (entry, storage_identity, recovered) = {
                let root = service.effective_library_root()?;
                service.config.registry.recover_library_root(&library_id, &root)?
            };
            #[cfg(target_arch = "wasm32")]
            let entry = service.config.registry.entry(&library_id)?.ok_or_else(|| ManagementError::from(format!("library not found: {library_id}")))?;
            if !configuration.device_only() {
                if let Some(session) = &session {
                    configuration = service.config.registry.bind_library_account(&library_id, &session.identity())?;
                }
            }
            let reset_token = service.config.registry.remote_reset(&library_id)?;
            let asset_storage_enabled = configuration.asset_storage_enabled();
            let remote_id = configuration.remote(&library_id);
            let owner = match configuration {
                LibraryConfiguration::Account { owner, .. } => Some(owner),
                _ => None,
            };
            let library_path = entry.storage_locator();
            Ok((
                LibraryOpenOptions {
                    id: library_id,
                    remote_id,
                    root: library_path.to_owned(),
                    database_locator: service.config.registry.library_database_locator(&library_id, library_path),
                    #[cfg(not(target_arch = "wasm32"))]
                    assets_locator: service.config.registry.library_assets_locator(&library_id),
                    default_sync_server_url: session.map(|session| session.server_url().clone()).unwrap_or_else(|| service.config.sync_server.clone()),
                    metadata_server_url: service.config.metadata_server.clone(),
                    asset_storage_enabled,
                    reset_remote: reset_token.is_some(),
                    #[cfg(not(target_arch = "wasm32"))]
                    reset_local_presence: recovered,
                    #[cfg(not(target_arch = "wasm32"))]
                    storage_identity: Some(storage_identity),
                    account: service.config.account.clone().with_owner(owner),
                    cpu: service.config.cpu.clone(),
                    #[cfg(not(target_arch = "wasm32"))]
                    root_failures: Some(service.config.root_failures.clone()),
                },
                reset_token,
            ))
        })
        .await
    }
}
