//! Platform services and host initialization for application orchestration.
//! Shared execution and storage primitives retain one implementation in the core.
pub use client_platform_runtime_core::{byte_budget, coordinator, executor, file_storage, filesystem, protocol, task_scope, worker_lifecycle};

/// Conventional locations for hosts using shared desktop application data.
#[cfg(feature = "host")]
pub mod locations;

/// Mounted-device discovery for native hosts.
#[cfg(all(feature = "host", not(target_arch = "wasm32")))]
pub mod kobo {
    pub use client_platform_kobo::{detect_kobo_devices, KoboDevice};
}

#[cfg(all(feature = "host", target_arch = "wasm32"))]
pub use client_platform_web as web;
