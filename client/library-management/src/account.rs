//! Account commands coordinated with library access for native and browser hosts.
mod client;
mod model;
mod notifications;
mod overview;
use crate::ManagementError;
use crate::executor::{self, BoxedBackendFuture, timeout};
use crate::management::LibraryService;
pub use account_client::AccountStatus;
pub use client::{AccountUpdates, Client, OverviewUpdates};
use library_services::account::LibraryAccount;
pub use model::{AccountSnapshot, CloudStorage, ServerLibraryStorageUsage};
pub use overview::{AccountOperation, AccountOverview, CloudStorageBlocker, CloudStorageState, LibraryDetails};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;

pub use account_client::AccountSession;

pub struct Service {
    account: AccountSession,
    libraries: Arc<LibraryService>,
    overview: overview::Overview,
    command_lock: tokio::sync::Mutex<()>,
}

impl Service {
    pub fn new(account: AccountSession, libraries: Arc<LibraryService>) -> Arc<Self> {
        let status = account.status();
        Arc::new(Self { account, libraries, overview: overview::Overview::new(status), command_lock: tokio::sync::Mutex::new(()) })
    }

    pub fn background(self: &Arc<Self>) -> BoxedBackendFuture<'static, ()> {
        let maintenance = background(self, LibraryAccount::new(&self.account));
        let overview = overview::run(self);
        Box::pin(async move {
            tokio::join!(maintenance, overview);
        })
    }
    pub fn subscribe_status(&self) -> watch::Receiver<AccountStatus> {
        self.account.subscribe_status()
    }
    pub fn account_status(&self) -> AccountStatus {
        self.account.status()
    }

    pub async fn login(&self, email: &str, password: &str) -> Result<(), ManagementError> {
        let change = self.account.prepare_login(email, password).await?;
        self.libraries.apply_account_change(change).await.map(|_| ())
    }

    pub async fn verify_email(&self, email: &str, pin: &str, password: &str) -> Result<(), ManagementError> {
        let change = self.account.prepare_verification(email, pin, password).await?;
        self.libraries.apply_account_change(change).await.map(|_| ())
    }

    pub async fn logout(&self) -> Result<(), ManagementError> {
        let session = self.libraries.apply_account_change(self.account.prepare_logout()).await?;
        if let Some(session) = session {
            // Revoke only the captured session without delaying a subsequent login.
            executor::spawn_detached(async move {
                if let Ok(Err(error)) = timeout(Duration::from_secs(8), account_client::logout(&session)).await {
                    log::warn!("Failed to notify server about logout: {error}");
                }
            });
        }
        Ok(())
    }

    pub async fn delete_account(&self, email: &str, password: &str) -> Result<(), ManagementError> {
        let change = self.account.prepare_deletion(email, password).await?;
        self.libraries.apply_account_change(change).await.map(|_| ())
    }

    pub async fn account_details(&self) -> Result<AccountSnapshot, ManagementError> {
        let account = self.account_status();
        let (state, cloud) = if account.signed_in() {
            let remote = self.libraries.read_remote_account_details().await?;
            (remote.state, Some(remote.cloud))
        } else {
            (self.libraries.library_list_state(None, None).await?, None)
        };
        Ok(AccountSnapshot { account, cloud, pending_cloud_bytes: None, sync_statuses: state.sync_statuses })
    }
}

fn background(service: &Arc<Service>, account: LibraryAccount) -> BoxedBackendFuture<'static, ()> {
    let state = Arc::downgrade(service);
    let (wake, requests) = watch::channel(());
    let interest = service.libraries.config.notification_interest.clone();
    let runtime_state = Arc::downgrade(&service.libraries);
    Box::pin(async move {
        tokio::join!(notifications::run(account, wake, interest, runtime_state), run_remote_requests(state, requests));
    })
}

async fn run_remote_requests(state: Weak<Service>, mut requests: watch::Receiver<()>) {
    while requests.changed().await.is_ok() {
        let Some(backend) = state.upgrade() else { return };
        backend.libraries.synchronize_account().await;
        backend.overview.refresh();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod maintenance_tests;
