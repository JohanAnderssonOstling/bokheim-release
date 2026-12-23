use app::{AppClient, AppStartupState};
use gpui::{App, Entity};
use std::rc::Rc;

use super::UpdateControls;

#[cfg(feature = "kobo")]
pub type SaveKoboAutoRotate = Rc<dyn Fn(bool, &mut App)>;

#[derive(Clone)]
pub struct AppServices {
    pub(crate) updates: Option<Entity<UpdateControls>>,
    pub(crate) backend: AppClient,
    pub(crate) startup: Rc<AppStartupState>,
    #[cfg(feature = "kobo")]
    pub(crate) save_kobo_auto_rotate: SaveKoboAutoRotate,
}

impl AppServices {
    /// Installs the device-local services shared by browser and reader windows.
    pub fn configure(&self, cx: &mut App) {
        dictionary_settings::configure(Rc::new(dictionary::LocalClient::new(self.startup.dictionary_storage_root.clone())), cx);
    }

    pub fn with_updates(mut self, updates: Entity<UpdateControls>) -> Self {
        self.updates = Some(updates);
        self
    }

    pub async fn for_new_window(&self) -> Result<Self, library_management::ManagementError> {
        let libraries = self.backend.management.libraries().await?;
        let mut services = self.clone();
        Rc::make_mut(&mut services.startup).libraries = libraries;
        Ok(services)
    }

    pub fn new(backend: AppClient, startup: AppStartupState, #[cfg(feature = "kobo")] save_kobo_auto_rotate: SaveKoboAutoRotate) -> Self {
        Self {
            updates: None,
            backend,
            startup: Rc::new(startup),
            #[cfg(feature = "kobo")]
            save_kobo_auto_rotate,
        }
    }

    #[cfg(feature = "kobo")]
    pub fn save_kobo_auto_rotate(&self, enabled: bool, cx: &mut App) {
        (self.save_kobo_auto_rotate)(enabled, cx);
    }

    #[cfg(feature = "kobo")]
    pub async fn close_for_storage_export(&self) -> Result<(), library_management::ManagementError> {
        self.backend.management.close_for_storage_export().await
    }
}
