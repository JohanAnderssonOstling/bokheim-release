//! Platform startup configuration; running operations go through client handles.

use crate::StartupError;
use crate::app::AppDataLocation;
#[cfg(not(target_arch = "wasm32"))]
use crate::app::BackendContext;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct BackendLaunch {
    data_dir: PathBuf,
    default_library_root: PathBuf,
    discover_libraries: bool,
    configured_library_storage: bool,
}

impl BackendLaunch {
    pub fn initialize(location: AppDataLocation) -> Result<Self, StartupError> {
        let default_library_root = location.default_library_root()?;
        let data_dir = location.data_dir()?;
        // Desktop startup opens instance and update locks before the backend
        // registry, which otherwise creates this directory on first launch.
        fs::create_dir_all(&data_dir).map_err(|error| format!("failed to create app-data directory {}: {error}", data_dir.display()))?;
        Ok(Self { data_dir, default_library_root, discover_libraries: false, configured_library_storage: false })
    }

    /// Location for platform-owned files such as desktop instance locks and UI sessions.
    pub fn app_data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Use the platform's persisted user-selected folder for future libraries.
    /// Existing library roots remain unchanged.
    pub fn with_library_storage(mut self, root: PathBuf) -> Self {
        self.default_library_root = root;
        self.configured_library_storage = true;
        self
    }

    /// Use this root for future libraries and register the libraries found in
    /// it. Saved locations continue to take precedence.
    pub fn with_library_discovery(mut self, root: PathBuf) -> Self {
        self.default_library_root = root;
        self.discover_libraries = true;
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn into_context(self) -> Result<BackendContext, StartupError> {
        let context = BackendContext::open(self.data_dir, &self.default_library_root)?;
        if self.configured_library_storage {
            #[cfg(target_os = "android")]
            let document_root = client_platform_runtime::filesystem::is_document_path(&self.default_library_root);
            #[cfg(not(target_os = "android"))]
            let document_root = false;
            if document_root {
                app_preferences::library_folder::remember_library_save_location(context.preferences.storage_root(), &self.default_library_root.to_string_lossy())?;
            } else {
                app_preferences::library_folder::set_library_save_location(context.preferences.storage_root(), &self.default_library_root.to_string_lossy())?;
            }
        }
        if self.discover_libraries {
            context.registry.discover(&self.default_library_root)?;
        }
        Ok(context)
    }
}

#[cfg(test)]
#[path = "../../tests/api/launch/tests.rs"]
mod tests;
