//! Device-owned recovery starts when filesystem access detects a lost root.

use super::LibraryService;
use crate::ManagementError;
use library_model::{LibraryBusyReason, LibraryId};
use std::sync::Arc;

impl LibraryService {
    pub async fn repair_missing_roots(self: Arc<Self>, requests: async_channel::Receiver<LibraryId>) {
        let state = Arc::downgrade(&self);
        drop(self);
        while let Ok(id) = requests.recv().await {
            let Some(backend) = state.upgrade() else { return };
            if let Err(error) = backend.recover_library_root(id).await {
                log::warn!("could not repair library folder {id}: {error}");
            }
        }
    }

    pub async fn recover_library_root(self: &Arc<Self>, id: LibraryId) -> Result<(), ManagementError> {
        let _location = self.config.library_location_lock.lock().await;
        let _opening = self.opening.lock().await;
        // Finish admitted work before replacing the registry location.
        if let Some(handle) = self.try_handle(&id) {
            handle.close_for_root_change(LibraryBusyReason::RecoveringLibrary).await?;
            self.retire(&id);
            self.send_library_list_changed();
        }
        let available =
            self.run(move |this| Ok(this.config.registry.accessible_to_account(&id, this.account_identity_on_storage()?.as_deref())? && this.config.registry.entry(&id)?.is_some() && !this.config.registry.is_detached(&id)?)).await?;
        if !available {
            return Ok(());
        }
        self.open_handle(id, true).await?;
        self.send_library_list_changed();
        Ok(())
    }

    /// Settle every open library before its storage is handed to another
    /// computer. The service then stays shut down; the app exits next.
    pub async fn close_for_storage_export(self: &Arc<Self>) -> Result<(), ManagementError> {
        let _location = self.config.library_location_lock.lock().await;
        let _opening = self.opening.lock().await;
        for handle in self.open_handles() {
            handle.close_for_root_change(LibraryBusyReason::ConnectingToComputer).await?;
        }
        self.shutdown();
        Ok(())
    }
}
