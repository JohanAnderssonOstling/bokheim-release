//! Direct async access to shared library management services.
use super::{LibraryFolderError, LibraryFolderStep, LibraryService};
use crate::executor;
use crate::{LibraryClient, LibraryId, ManagementError};
use library_backend::{DirectoryImport, ImportOperation, ImportSelection, ROOT_DIR_ID};
#[cfg(not(target_arch = "wasm32"))]
use library_backend::{ReaderImportSource, ReaderLibrarySummary};
#[cfg(not(target_arch = "wasm32"))]
use library_model::BookLocator;
use library_model::FolderImportEstimate;
use library_registry::LibraryEntry;
use library_services::interest::InterestLease;
#[cfg(not(target_arch = "wasm32"))]
use std::future::Future;
use std::sync::Arc;
use tokio::sync::watch;

pub struct NotificationLease {
    _interest: InterestLease,
    _client: ManagementClient,
}

pub enum LibraryCreation {
    Named { name: String, import: Option<ImportSelection> },
    Folders { paths: Vec<String>, directories: Vec<DirectoryImport> },
}

pub struct CreatedLibraries {
    pub entries: Vec<LibraryEntry>,
    pub errors: Vec<LibraryFolderError>,
    /// Accepted operations outlive their observers.
    pub imports: Vec<ImportOperation>,
}

#[derive(Clone)]
pub struct ManagementClient {
    service: Arc<LibraryService>,
    _host: Arc<dyn Send + Sync>,
}

impl ManagementClient {
    pub fn local(service: Arc<LibraryService>, host: Arc<dyn Send + Sync>) -> Self {
        Self { service, _host: host }
    }
    pub fn library(&self, id: LibraryId) -> Result<LibraryClient, ManagementError> {
        let handle = self.service.handle(&id)?;
        Ok(LibraryClient::new(handle, Arc::new(self.clone())))
    }
    /// Await library initialization without blocking the UI during startup.
    pub async fn open_library(&self, id: LibraryId) -> Result<LibraryClient, ManagementError> {
        if self.service.try_handle(&id).is_none() {
            executor::with_io_context(self.service.open(&id)).await?;
        }
        self.library(id)
    }
    pub async fn library_for_import(&self, selected: Option<LibraryId>) -> Result<LibraryClient, ManagementError> {
        let Some(id) = selected else {
            return self.library(*self.ensure_import_library().await?.library_id());
        };
        let library = self.library(id)?;
        library.book_count().await?;
        Ok(library)
    }
    /// Accept a staged file, retaining the import and its cleanup if the caller closes.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn import_staged_book(&self, selected: Option<LibraryId>, name: String, path: std::path::PathBuf) -> impl Future<Output = Result<BookLocator, ManagementError>> + 'static {
        let client = self.clone();
        let completion = executor::submit(self.clone(), async move {
            let result = async {
                let library = client.library_for_import(selected).await?;
                let report = library.submit_stored_book(ROOT_DIR_ID, name, path.clone()).result().await;
                if let Some(failure) = report.failures.first() {
                    return Err(ManagementError::from(failure.failure.map_or_else(|| operation_failure::OperationError::new("Book import failed"), |cause| operation_failure::OperationError::classified(cause, "Book import failed"))));
                }
                let book = report.books.first().copied().ok_or("Book import completed without a book")?;
                Ok(BookLocator::new(*library.id(), book))
            }
            .await;
            let _ = crate::executor::run_blocking(move || std::fs::remove_file(path)).await;
            result
        });
        async move { completion.await.map_err(|_| ManagementError::from("Book import stopped before completing"))? }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn reader_import_summary(&self, source: ReaderImportSource) -> Result<ReaderLibrarySummary, library_backend::LibraryError> {
        executor::with_io_context(library_backend::reader_import_summary(source)).await
    }
    pub fn evict_cover_caches(&self) {
        library_catalog::evict_cover_caches();
    }
    /// Finish library work so another computer can take over the storage.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn close_for_storage_export(&self) -> Result<(), ManagementError> {
        executor::with_io_context(self.service.close_for_storage_export()).await
    }
    pub async fn libraries(&self) -> Result<Vec<LibraryEntry>, ManagementError> {
        executor::with_io_context(self.service.list()).await
    }
    pub async fn create_library_with_asset_storage(&self, name: String, asset_storage_enabled: bool) -> Result<LibraryEntry, ManagementError> {
        executor::with_io_context(self.service.create_with_asset_storage(name, asset_storage_enabled)).await
    }
    /// Returns created entries before imports finish; accepted work outlives its receiver.
    pub async fn create_libraries(&self, request: LibraryCreation, asset_storage_enabled: bool) -> Result<CreatedLibraries, ManagementError> {
        let client = self.clone();
        executor::submit(self.clone(), async move {
            let folder_errors = matches!(request, LibraryCreation::Folders { .. });
            let (paths, selections) = match request {
                LibraryCreation::Named { name, import } => (Vec::new(), vec![(name, import)]),
                LibraryCreation::Folders { paths, directories } => (paths, directories.into_iter().map(|directory| (directory.name.clone(), Some(ImportSelection::Directory { directory, create_root: false }))).collect()),
            };
            let (mut entries, mut errors) = if paths.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                client.create_libraries_with_asset_storage(paths, asset_storage_enabled).await.unwrap_or_else(|error| (Vec::new(), vec![LibraryFolderError { folder_name: None, step: LibraryFolderStep::OpenLibrary, error: error.into() }]))
            };
            let mut imports = Vec::new();
            for (name, selection) in selections {
                match client.create_library_with_asset_storage(name.clone(), asset_storage_enabled).await {
                    Ok(entry) => {
                        if let Some(selection) = selection {
                            let label = selection.name();
                            imports.push(match client.library(*entry.library_id()) {
                                Ok(library) => library.submit_import(ROOT_DIR_ID, selection),
                                Err(error) => ImportOperation::failed(label, error),
                            });
                        }
                        entries.push(entry);
                    }
                    Err(error) if !folder_errors => return Err(error),
                    Err(error) => errors.push(LibraryFolderError { folder_name: Some(name), step: LibraryFolderStep::OpenLibrary, error: error.into() }),
                }
            }
            Ok(CreatedLibraries { entries, errors, imports })
        })
        .await?
    }
    pub async fn ensure_import_library(&self) -> Result<LibraryEntry, ManagementError> {
        executor::with_io_context(self.service.ensure_import_library()).await
    }
    pub async fn estimate_library_folders(&self, locators: Vec<String>) -> Result<FolderImportEstimate, ManagementError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use crate::executor::run_blocking;
            use filesystem_scanner::estimate::count_books;
            executor::with_io_context(run_blocking(move || count_books(locators))).await
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = locators;
            Err("Folder size estimation is unavailable on this device".into())
        }
    }
    pub async fn create_libraries_with_asset_storage(&self, locators: Vec<String>, asset_storage_enabled: bool) -> Result<(Vec<LibraryEntry>, Vec<LibraryFolderError>), ManagementError> {
        executor::with_io_context(self.service.create_libraries_from_paths_with_asset_storage(locators.into_iter().map(std::path::PathBuf::from).collect(), asset_storage_enabled)).await
    }
    pub async fn set_library_asset_storage(&self, library_id: LibraryId, enabled: bool) -> Result<(), ManagementError> {
        let service = self.service.clone();
        executor::submit(self.clone(), async move { executor::with_io_context(service.set_library_asset_storage(library_id, enabled)).await }).await?
    }
    pub async fn rename_library(&self, library_id: LibraryId, name: String) -> Result<(), ManagementError> {
        executor::with_io_context(self.service.rename_library(&library_id, &name)).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn move_library(&self, library_id: LibraryId, destination: String) -> Result<LibraryEntry, ManagementError> {
        let service = self.service.clone();
        executor::submit(self.clone(), async move { executor::with_io_context(service.move_library(library_id, destination)).await }).await?
    }
    pub async fn delete_library(&self, library_id: LibraryId) -> Result<(), ManagementError> {
        executor::with_io_context(self.service.delete_library(&library_id)).await
    }
    pub fn library_list_changes(&self) -> watch::Receiver<()> {
        self.service.list_changes()
    }
    pub fn notification_interest(&self) -> NotificationLease {
        NotificationLease { _interest: self.service.notification_interest(), _client: self.clone() }
    }
}
