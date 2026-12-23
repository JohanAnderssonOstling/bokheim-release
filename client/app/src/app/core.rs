use super::data::{BackendContext, LibraryRegistry};
use crate::AppStartupState;
use crate::executor::{self, BackendTask};
use app_preferences::PreferenceStore;
use cpu_host::CpuHost;
use library_management::account::Service as AccountService;
use library_management::management::{LibraryService, LibraryServiceConfig};
use library_services::account::LibraryAccount;
use library_services::interest::NotificationInterest;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tokio::sync::{oneshot, watch};

pub(super) use crate::DeviceAccountSession;
use crate::StartupError;

/// Clients and accepted operations retain this owner through an `Arc`.
/// The final owner shuts down workers and releases the browser host.
pub(crate) struct AppBackend {
    pub(crate) app_storage_root: PathBuf,
    pub(crate) host_shutdown: OnceLock<oneshot::Sender<()>>,
    pub(super) registry: LibraryRegistry,
    pub(crate) preferences: Arc<PreferenceStore>,
    /// Shared registration and opening policy for every library kind.
    pub(crate) library_service: Arc<LibraryService>,
    pub(crate) account_service: Arc<AccountService>,
    background: Mutex<Background>,
}

enum Background {
    Ready {
        #[cfg(not(target_arch = "wasm32"))]
        root_requests: async_channel::Receiver<library_model::LibraryId>,
    },
    Running {
        _task: BackendTask<()>,
    },
    Stopped,
}

impl Drop for AppBackend {
    fn drop(&mut self) {
        if let Some(stopped) = self.host_shutdown.take() {
            let _ = stopped.send(());
        }
        *self.background.lock().unwrap_or_else(PoisonError::into_inner) = Background::Stopped;
        self.library_service.shutdown();
    }
}

impl AppBackend {
    pub(crate) fn start_background(self: &Arc<Self>) {
        let mut background = self.background.lock().unwrap_or_else(PoisonError::into_inner);
        *background = match std::mem::replace(&mut *background, Background::Stopped) {
            Background::Ready {
                #[cfg(not(target_arch = "wasm32"))]
                root_requests,
            } => {
                let account_background = self.account_service.background();
                #[cfg(not(target_arch = "wasm32"))]
                let roots = self.library_service.clone().repair_missing_roots(root_requests);
                library_management::start_catalog(&self.app_storage_root, &self.library_service);
                let weak = Arc::downgrade(self);
                Background::Running {
                    _task: executor::spawn(async move {
                        let startup = async move {
                            if let Some(backend) = weak.upgrade() {
                                if let Err(error) = backend.open_startup_libraries().await {
                                    log::warn!("could not open startup libraries: {error}");
                                }
                            }
                        };
                        #[cfg(not(target_arch = "wasm32"))]
                        tokio::join!(startup, account_background, roots);
                        #[cfg(target_arch = "wasm32")]
                        tokio::join!(startup, account_background);
                    }),
                }
            }
            running => running,
        };
    }

    pub(crate) async fn startup_state(&self) -> Result<AppStartupState, StartupError> {
        Ok(AppStartupState {
            default_library_root: self.registry.default_library_root().to_owned(),
            dictionary_storage_root: self.app_storage_root.join("dictionaries").to_string_lossy().into_owned(),
            preference_storage_root: self.preferences.storage_root().to_string_lossy().into_owned(),
            libraries: self.library_service.list().await?,
            browsing_preferences: self.preferences.browsing(),
            account_status: self.account_service.account_status(),
            reader_preferences: self.preferences.reader(),
        })
    }

    pub async fn new(context: BackendContext) -> Result<Arc<Self>, StartupError> {
        let account = DeviceAccountSession::load(context.registry.clone(), crate::api_server_url())?;
        Self::with_account(context, account).await
    }

    pub(crate) async fn open_startup_libraries(&self) -> Result<(), StartupError> {
        self.library_service.open_registered().await?;
        self.library_service.synchronize_account().await;
        Ok(())
    }

    pub(crate) async fn with_account(context: BackendContext, account: DeviceAccountSession) -> Result<Arc<Self>, StartupError> {
        #[cfg(not(target_arch = "wasm32"))]
        let cpu: Arc<dyn CpuHost> = Arc::new(cpu_host::NativeHost);
        #[cfg(target_arch = "wasm32")]
        let cpu: Arc<dyn CpuHost> = Arc::new(client_platform_runtime::web::cpu_host::new());
        #[cfg(not(target_arch = "wasm32"))]
        let (root_failures, root_requests) = async_channel::unbounded();
        let app_storage_root = context.app_data_dir;
        let library_list_changed = watch::channel(()).0;
        let library_service = LibraryService::new(LibraryServiceConfig {
            registry: context.registry.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            preference_storage_root: context.preferences.storage_root().to_owned(),
            cpu,
            account: LibraryAccount::new(&account),
            notification_interest: NotificationInterest::default(),
            sync_server: crate::api_server_url(),
            metadata_server: crate::METADATA_SERVER_ORIGIN.to_owned(),
            library_list_changed,
            cloud_quota_lock: Arc::default(),
            library_location_lock: Arc::default(),
            storage_change_lock: Arc::default(),
            #[cfg(not(target_arch = "wasm32"))]
            root_failures,
        });
        let preferences = context.preferences;
        let account_service = AccountService::new(account, library_service.clone());
        let background = Background::Ready {
            #[cfg(not(target_arch = "wasm32"))]
            root_requests,
        };
        let core = Arc::new(Self { background: Mutex::new(background), app_storage_root, host_shutdown: OnceLock::new(), account_service, registry: context.registry, preferences, library_service });
        if let Some(account) = core.library_service.account_identity().await? {
            // Libraries created locally while signed out can now synchronize.
            // Legacy caches wait for discovery to establish their ownership.
            core.registry.access(move |registry| registry.bind_unowned_libraries(&account)).await?;
        }
        Ok(core)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/app/core/library_client_lifecycle_tests.rs"]
mod library_client_lifecycle_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/app/quota/tests.rs"]
pub(super) mod quota_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/app/account/unavailable_library_tests.rs"]
mod unavailable_library_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/app/libraries/folder_add_tests.rs"]
mod folder_add_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/app/root_recovery/tests.rs"]
mod root_recovery_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/app/storage_copy/tests.rs"]
mod storage_copy_tests;
