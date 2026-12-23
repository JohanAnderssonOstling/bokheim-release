//! Accepted imports prepare concurrently; the library writer orders publication.
use super::LibraryHandle;
use super::operation::{ImportOperation, ImportReport, import_progress, imported_book};
#[cfg(not(target_arch = "wasm32"))]
use crate::executor::BackendTask;
use crate::executor::{self, BackendFuture};
use crate::{DirId, DirectoryImport, LibraryError};
use library_model::{BookCardRow, BookSource, CardKey, LibraryUpdate};
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
use uuid::Uuid;

type CatalogKey = (CardKey, DirId);

pub enum ImportSelection {
    Directory {
        directory: DirectoryImport,
        create_root: bool,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Paths {
        paths: Vec<PathBuf>,
        moving: bool,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Reader {
        source: crate::ReaderImportSource,
        options: crate::ReaderImportOptions,
    },
}

impl ImportSelection {
    pub fn name(&self) -> String {
        match self {
            Self::Directory { directory, .. } => directory.name.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Paths { paths, .. } => paths.first().and_then(|path| path.file_name()).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Reader { source, .. } => source.name().to_owned(),
        }
    }
}

#[derive(Default)]
pub(crate) struct ImportQueue {
    active: HashMap<Uuid, ImportOperation>,
    closed: bool,
    catalog: HashMap<CatalogKey, Uuid>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ImportQueue {
    pub(crate) fn finish(&mut self) -> BackendTask<()> {
        self.closed = true;
        let operations = self.active.values().cloned().collect::<Vec<_>>();
        executor::spawn(async move {
            for operation in operations {
                operation.result().await;
            }
        })
    }
}

impl LibraryHandle {
    pub fn submit_import(&self, parent: DirId, selection: ImportSelection) -> ImportOperation {
        let library = self.clone();
        self.start_import(selection.name(), None, async move {
            library
                .run_import(move |resources| async move {
                    let failures = match selection {
                        ImportSelection::Directory { directory, create_root } => resources.import_selected_directory(parent, directory, create_root).await?,
                        #[cfg(not(target_arch = "wasm32"))]
                        ImportSelection::Paths { paths, moving } => resources.import_paths(parent, paths, moving).await?,
                        #[cfg(not(target_arch = "wasm32"))]
                        ImportSelection::Reader { source, options } => return crate::ingestion::reader_import::import_reader(&resources, source, options).await,
                    };
                    Ok(ImportReport { failures, ..Default::default() })
                })
                .await
        })
    }

    pub fn submit_catalog_import(&self, parent: DirId, book: BookCardRow) -> ImportOperation {
        let library = self.clone();
        self.start_import(book.title, Some((book.source.key(), parent)), async move {
            let source = book.source;
            let book = library.import_book_source(parent, source, import_progress()).await?;
            imported_book(book, false);
            if let Err(error) = library_catalog::remote::remember_import(*library.id(), source.key(), book).await {
                return Ok(ImportReport { warnings: vec![format!("Book imported; catalog association could not be saved: {error}")], ..Default::default() });
            }
            Ok(ImportReport::default())
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn submit_stored_book(&self, parent: DirId, name: String, path: PathBuf) -> ImportOperation {
        let library = self.clone();
        self.start_import(name.clone(), None, async move {
            library.import_stored_book(parent, name, path).await?;
            Ok(ImportReport::default())
        })
    }

    /// The work owns its inputs and library until completion, independently of observers.
    pub(crate) fn start_import(&self, name: String, catalog: Option<CatalogKey>, work: impl BackendFuture<Result<ImportReport, LibraryError>>) -> ImportOperation {
        let mut queue = self.owner.imports.lock().expect("library import queue");
        if queue.closed {
            return ImportOperation::failed(name, "Library is closing".into());
        }
        if let Some(existing) = catalog.and_then(|key| queue.catalog.get(&key)).and_then(|id| queue.active.get(id)) {
            return existing.clone();
        }
        let (operation, reporter) = ImportOperation::new(name);
        let id = operation.id;
        queue.active.insert(id, operation.clone());
        if let Some(key) = catalog {
            queue.catalog.insert(key, id);
            self.owner.resources.events.publish(LibraryUpdate::CatalogImportsChanged);
        }
        let library = self.clone();
        executor::spawn_detached(async move {
            let report = reporter.run(work).await;
            let mut queue = library.owner.imports.lock().expect("library import queue");
            if let Some((source, parent)) = catalog {
                queue.catalog.remove(&(source, parent));
                library.owner.resources.events.finish_catalog_import(source, report.failures.is_empty());
            }
            queue.active.remove(&id);
            reporter.finish(report);
        });
        operation
    }

    pub fn catalog_book_held(&self, source: BookSource) -> bool {
        match source {
            BookSource::Library { .. } => true,
            _ => self.owner.resources.events.catalog_book_held(source.key()),
        }
    }

    pub fn catalog_import_pending(&self, source: BookSource, destination: DirId) -> bool {
        self.owner.imports.lock().expect("library import queue").catalog.contains_key(&(source.key(), destination))
    }
}
