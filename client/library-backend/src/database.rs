//! The backend owns database access and complete library operations.
use crate::library::{
    events::LibraryEvents,
    requests::{LibraryRequests, SyncBatch},
};
use client_platform_runtime::executor::{run_blocking, storage_cleanup, BackendFuture};
use library_database::{CommittedChange, Database, DatabaseError};
use library_model::LibraryUpdate;
use library_mutations::MutationQueue;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Clone)]
pub struct LibraryDatabase {
    owner: Arc<DatabaseOwner>,
    queue: MutationQueue,
    pub(crate) events: LibraryEvents,
    pub(crate) requests: Arc<LibraryRequests>,
}

impl std::fmt::Debug for LibraryDatabase {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("LibraryDatabase").field("path", &self.owner.path).finish_non_exhaustive()
    }
}

struct DatabaseOwner {
    database: Mutex<Option<Database>>,
    /// Set when the library is retired. Clients may still hold this database,
    /// but none of their calls may reach it afterwards.
    closed: AtomicBool,
    path: PathBuf,
}

impl Drop for DatabaseOwner {
    fn drop(&mut self) {
        let database = self.database.get_mut().unwrap_or_else(PoisonError::into_inner).take();
        storage_cleanup(move || drop(database));
    }
}

fn execute<T, F: FnOnce(&Database) -> Result<T, DatabaseError>>(library: &LibraryDatabase, operation: F) -> Result<T, DatabaseError> {
    let database = library.owner.database.lock().unwrap_or_else(PoisonError::into_inner);
    let connection = match database.as_ref() {
        Some(connection) if !library.owner.closed.load(Ordering::Acquire) => connection,
        _ => return Err(DatabaseError::from("library is no longer running")),
    };
    // Roll back transactions on unwind before allowing another operation.
    let result = catch_unwind(AssertUnwindSafe(|| operation(connection))).unwrap_or_else(|_| Err(DatabaseError::from("database operation panicked")));
    let changes = connection.take_committed_changes();
    drop(database);
    let mut work = SyncBatch::default();
    let mut publish = false;
    for change in changes {
        match change {
            CommittedChange::Removed(book) => library.events.local_book_removed(book),
            #[cfg(target_arch = "wasm32")]
            CommittedChange::UnreferencedFile(physical) => client_platform_web::web_storage::retire_file(physical),
            CommittedChange::Contents => library.events.contents_changed(),
            CommittedChange::Annotations => library.events.publish(LibraryUpdate::Annotations),
            CommittedChange::Cover(book) => library.events.cover_changed(book),
            CommittedChange::SyncStatus => library.events.publish(LibraryUpdate::SyncStatusChanged),
            CommittedChange::Publication => publish = true,
            CommittedChange::FileBook(book) => {
                work.books.get_or_insert_default().insert(book);
            }
            CommittedChange::FileDirectory(directory) => {
                work.books.get_or_insert_default();
                work.directories.insert(directory);
            }
        }
    }
    if publish || work.books.is_some() {
        library.requests.request(work);
    }
    result
}

impl LibraryDatabase {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, DatabaseError> {
        let path = path.as_ref().to_owned();
        let owner = run_blocking(move || {
            Ok::<_, DatabaseError>(DatabaseOwner { database: Mutex::new(Some(Database::open(&path)?)), closed: AtomicBool::new(false), path })
        })
        .await??;
        Ok(Self { owner: Arc::new(owner), queue: MutationQueue::new(), events: LibraryEvents::new(), requests: Arc::new(LibraryRequests::new()) })
    }

    pub fn path(&self) -> &Path {
        &self.owner.path
    }

    /// Reject every later call. An operation already running finishes.
    pub(crate) fn close(&self) {
        self.owner.closed.store(true, Ordering::Release);
    }

    fn access<T: Send + 'static>(self, operation: impl FnOnce(&Database) -> Result<T, DatabaseError> + Send + 'static) -> impl Future<Output = Result<T, DatabaseError>> + Send + 'static {
        async move { run_blocking(move || execute(&self, operation)).await? }
    }

    /// Submit the whole operation now. Its observer cannot cancel accepted work.
    fn submit<T: Send + 'static, F: BackendFuture<Result<T, DatabaseError>>>(&self, operation: impl FnOnce(Self) -> F + Send + 'static) -> impl Future<Output = Result<T, DatabaseError>> + Send + 'static {
        let library = self.clone();
        let result = self.queue.submit(move || operation(library));
        async move { result.await? }
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn reclaim_browser_books(&self, library: library_model::LibraryId) -> impl Future<Output = Result<(), DatabaseError>> + 'static {
        let owner = Arc::downgrade(&self.owner);
        async move {
            client_platform_web::web_storage::reclaim_unreferenced_objects(format!("__libraries/{library}/book/"), move |physical| {
                let owner = owner.upgrade().ok_or("library is closed")?;
                let database = owner.database.lock().unwrap_or_else(PoisonError::into_inner);
                database.as_ref().ok_or("library is closed")?.browser_book_file_is_referenced(physical).map_err(client_platform_web::web_storage::StorageError::new)
            })
            .await
            .map_err(DatabaseError::from)
        }
    }

    /// Record the file reference and library data in the same transaction.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn publish_book<T: Send + 'static>(
        &self, staged: library_files::asset_store::StagedBook, commit: impl FnOnce(&Database, Result<library_model::PublishedStagedBook, DatabaseError>) -> Result<T, DatabaseError> + Send + 'static,
    ) -> impl Future<Output = Result<T, DatabaseError>> + Send + 'static {
        self.submit(move |library| async move {
            let publication = staged.prepare_publication().await.map_err(DatabaseError::from);
            let value = library.access(move |database| commit(database, publication)).await?;
            staged.accept();
            Ok(value)
        })
    }

    /// Stop new mutations and run the final root operation after accepted work.
    pub(crate) fn finish<T: Send + 'static>(&self, operation: impl Future<Output = Result<T, DatabaseError>> + Send + 'static) -> impl Future<Output = Result<T, DatabaseError>> + Send + 'static {
        let result = self.queue.finish(move || operation);
        async move { result.await? }
    }

    pub fn run<T: Send + 'static>(&self, operation: impl FnOnce(&Database) -> Result<T, DatabaseError> + Send + 'static) -> impl Future<Output = Result<T, DatabaseError>> + Send + 'static {
        self.submit(move |library| library.access(operation))
    }

    /// Reads of committed state do not wait for unrelated file publication.
    pub fn query<T: Send + 'static>(&self, operation: impl FnOnce(&Database) -> Result<T, DatabaseError> + Send + 'static) -> impl Future<Output = Result<T, DatabaseError>> + Send + 'static {
        self.clone().access(operation)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl library_annotation_export::ExportDatabase for LibraryDatabase {
    fn run<T: Send + 'static>(&self, operation: impl FnOnce(&Database) -> Result<T, DatabaseError> + Send + 'static) -> impl Future<Output = Result<T, DatabaseError>> + Send {
        self.run(operation)
    }
}
