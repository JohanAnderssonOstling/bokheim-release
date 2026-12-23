//! Application clients, account state, and startup configuration.
//! Platform launchers and worker entry points use [`host`].
pub mod host;

mod api;
mod app;
use client_platform_runtime::executor;
pub use library_management::management::{LibraryFolderError, LibraryFolderStep, NotificationLease};
pub(crate) mod hosting;

pub use app::{API_SERVER_ORIGIN, METADATA_SERVER_ORIGIN, Url, api_server_url, metadata_server_url};
pub use app::{APP_NAME, APP_NAME_LOWER};
pub use app::{AccountSnapshot, AppClient, AppStartupState};
pub use app::{AccountStatus, AppDataLocation, LibraryEntry, ServerLibraryStorageUsage};
pub type StartupError = Box<dyn std::error::Error + Send + Sync>;
pub(crate) use library_management::account::AccountSession as DeviceAccountSession;
pub use library_management::management::LocalLibraryStorageUsage;
pub use operation_failure::{Classified, Failure};

/// Initialize the logging system. Call this once at the start of your application.
///
/// Example:
/// ```no_run
/// app::init_logging();
/// ```
pub fn init_logging() {
    env_logger::Builder::from_default_env()
        .filter_level(log::LevelFilter::Warn)
        .filter_module("wgpu", log::LevelFilter::Warn)
        .filter_module("wgpu_core", log::LevelFilter::Warn)
        .filter_module("wgpu_hal", log::LevelFilter::Warn)
        .filter_module("zbus", log::LevelFilter::Warn)
        .filter_module("ashpd", log::LevelFilter::Warn)
        .init();
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) use api::BackendLaunch;
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) use app::BackendContext;

#[cfg(target_arch = "wasm32")]
mod web;
