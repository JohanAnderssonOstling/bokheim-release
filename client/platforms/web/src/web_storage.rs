//! Browser SQLite VFS bootstrap. All higher-level behavior remains in the
//! regular backend; this module only installs durable browser file semantics.

use sqlite_wasm_vfs::sahpool::{OpfsSAHError, OpfsSAHPoolCfgBuilder, OpfsSAHPoolUtil, install};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{self, Error, Seek, SeekFrom, Write};
use std::rc::Rc;
use std::time::Duration;

use client_platform_runtime_core::executor::{on_storage_thread, run_blocking, sleep, spawn_detached, storage_call, storage_cleanup};
use content_address::ContentHash;
use operation_failure::Classified;
use rusqlite::OptionalExtension;
use wasm_bindgen::prelude::*;

pub use operation_failure::OperationError as StorageError;

fn storage_js_error(error: JsValue) -> StorageError {
    error.into()
}
#[wasm_bindgen(module = "/src/staged_assets.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = removeAsset)]
    async fn remove_asset(name: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = removeLibrary)]
    async fn remove_library(library: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = listAssets)]
    async fn list_assets(prefix: &str) -> Result<js_sys::Array, JsValue>;
    #[wasm_bindgen(catch, js_name = createAsset)]
    async fn create_asset(name: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = writeStaged)]
    fn write_staged(name: &str, offset: f64, bytes: &[u8]) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = flushStaged)]
    fn flush_staged(name: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = stagedBlob)]
    async fn staged_blob(name: &str) -> Result<web_sys::Blob, JsValue>;
    #[wasm_bindgen(catch, js_name = openStaged)]
    async fn open_staged(name: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(catch, js_name = closeStaged)]
    fn close_staged(name: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(catch, js_name = readStaged)]
    fn read_staged(name: &str, offset: f64, bytes: &mut [u8]) -> Result<usize, JsValue>;
    #[wasm_bindgen(catch, js_name = retireStaged)]
    fn retire_staged(name: &str) -> Result<(), JsValue>;
}
fn js_error(error: JsValue) -> StorageError {
    error.into()
}
const VFS_NAME: &str = "bokheim-opfs-sahpool-v1";
const VFS_DIRECTORY: &str = ".bokheim-opfs-sahpool-v1";
const TRANSIENT_FILE_CAPACITY: u32 = 8;

thread_local! {
    static WRITING: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static READ_HANDLES: RefCell<HashMap<String, usize>> = RefCell::new(HashMap::new());
    static ASSET_INDEX: RefCell<Option<rusqlite::Connection>> = const { RefCell::new(None) };
    static STORAGE: RefCell<Option<Rc<OpfsSAHPoolUtil>>> = const { RefCell::new(None) };
}

/// Why browser storage could not be opened.
#[derive(Debug)]
pub enum StorageInitError {
    Unavailable,
    Executor(std::sync::Arc<dyn std::error::Error + Send + Sync>),
    /// Another tab holds the storage's file handles.
    Busy(String),
    Failed(StorageError),
}

impl From<StorageError> for StorageInitError {
    fn from(error: StorageError) -> Self {
        Self::Failed(error)
    }
}

impl std::fmt::Display for StorageInitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("browser startup requires a window"),
            Self::Executor(error) => std::fmt::Display::fmt(error, formatter),
            Self::Busy(error) => formatter.write_str(error),
            Self::Failed(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for StorageInitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unavailable | Self::Busy(_) => None,
            Self::Executor(error) => Some(error.as_ref()),
            Self::Failed(error) => Some(error),
        }
    }
}

pub async fn initialize() -> Result<(), StorageInitError> {
    let config = OpfsSAHPoolCfgBuilder::new().vfs_name(VFS_NAME).directory(VFS_DIRECTORY).clear_on_init(false).build();
    let storage = install::<rusqlite::ffi::WasmOsCallback>(&config, true).await.map_err(|error| {
        // A sync access handle cannot be created while another tab holds it.
        let busy = matches!(error, OpfsSAHError::CreateSyncAccessHandle(_));
        let error = storage_error(error);
        if busy && error.failure().is_none() {
            StorageInitError::Busy(error.to_string())
        } else {
            StorageInitError::Failed(error)
        }
    })?;
    super::reference_storage::recover(&storage)?;
    // SQLite can synchronously create short-lived journal files. Keep eight
    // unused handles available without permanently growing the pool on every
    // launch, and clean up surplus handles left by older builds.
    let required_capacity = storage.count().saturating_add(TRANSIENT_FILE_CAPACITY + 1);
    storage.reserve_minimum_capacity(required_capacity).await.map_err(storage_error)?;
    STORAGE.with(|slot| *slot.borrow_mut() = Some(Rc::new(storage)));
    let index = rusqlite::Connection::open("__asset_index_v1.sqlite3").map_err(StorageError::from).map_err(StorageInitError::from)?;
    super::asset_index::initialize(&index).map_err(StorageError::from).map_err(StorageInitError::from)?;
    ASSET_INDEX.with(|slot| *slot.borrow_mut() = Some(index));
    // Initialization must not wait for a library-wide object sweep.
    spawn_detached(async {
        if let Err(error) = sleep(Duration::ZERO).await {
            log::warn!("Object reclamation could not be scheduled: {error}");
            return;
        }
        if let Err(error) = reclaim_unreferenced_objects("__libraries/".into(), |name| {
            if !matches!(name.split('/').nth(2), Some("thumbnail" | "text-cache-v1")) {
                return Ok(true);
            }
            with_index(|index| index.query_row(include_str!("sql/web_storage/asset_lifecycle_contract_select.sql"), [name], |row| row.get(0)))
        })
        .await
        {
            log::warn!("Object reclamation will retry on next startup: {error}");
        }
    });
    let storage = self::storage()?;
    let surplus = storage.get_capacity().saturating_sub(storage.count().saturating_add(TRANSIENT_FILE_CAPACITY));
    if surplus != 0 {
        storage.reduce_capacity(surplus).await.map_err(storage_error)?;
    }
    Ok(())
}

/// Remove files in an owner's namespace after checking its current references.
pub async fn reclaim_unreferenced_objects(prefix: String, mut referenced: impl FnMut(&str) -> Result<bool, StorageError> + Send + 'static) -> Result<(), StorageError> {
    if !on_storage_thread() {
        return storage_call(move || async move { Box::pin(reclaim_unreferenced_objects(prefix, referenced)).await }).await?;
    }
    for value in list_assets(&prefix).await.map_err(js_error)?.iter() {
        let name = value.as_string().ok_or("Invalid object name")?;
        // Check the live writer and reference together, before yielding.
        if !WRITING.with(|files| files.borrow().contains(&name)) && !referenced(&name)? {
            remove_asset(&name).await.map_err(js_error)?;
        }
        sleep(Duration::ZERO).await?;
    }
    Ok(())
}

pub fn database_exists(name: &str) -> Result<bool, StorageError> {
    storage()?.exists(name).map_err(storage_error)
}

/// Bulk-install a closed, disposable reference cache, never a user database.
/// A pending pool entry lets the next startup discard an interrupted import.
pub fn import_reference_database(name: &str, image: &[u8]) -> Result<(), StorageError> {
    let storage = storage()?;
    super::reference_storage::import(&storage, name, image)
}

pub fn reference_database(name: &str) -> Result<Option<String>, StorageError> {
    with_index(|index| index.query_row("SELECT filename FROM reference_selection WHERE name=?1", [name], |row| row.get(0)).optional())
}

/// Publish a completed immutable file for the next startup. Open readers keep
/// their original file; publication never replaces an active reference.
pub fn publish_reference_database(name: &str, filename: &str) -> Result<(), StorageError> {
    with_index(|index| index.execute("INSERT INTO reference_selection(name,filename) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET filename=excluded.filename WHERE filename<>excluded.filename", [name, filename]).map(|_| ()))
}

/// Remove a closed generated reference cache, never an active library database.
pub fn remove_reference_database(name: &str) -> Result<(), StorageError> {
    let storage = storage()?;
    if storage.exists(name).map_err(storage_error)? {
        storage.delete_db(name).map_err(storage_error)?;
    }
    Ok(())
}

pub fn prune_reference_databases_except(prefix: &str, retained: &[String]) -> Result<(), StorageError> {
    let storage = storage()?;
    for name in storage.list() {
        if name.starts_with(prefix) && !retained.contains(&name) {
            storage.delete_db(&name).map_err(storage_error)?;
        }
    }
    Ok(())
}

/// Call only during startup, before any library opens an attached reference.
pub fn prune_reference_databases(prefix: &str, selected: &str) -> Result<(), StorageError> {
    let storage = storage()?;
    super::reference_storage::prune(&storage, prefix, selected)
}

pub async fn reserve_database_capacity(additional_databases: usize) -> Result<(), StorageError> {
    if !on_storage_thread() {
        return storage_call(move || async move { Box::pin(reserve_database_capacity(additional_databases)).await }).await?;
    }
    let storage = storage()?;
    let additional_databases = u32::try_from(additional_databases).unwrap_or(u32::MAX);
    let required_capacity = storage.count().saturating_add(additional_databases).saturating_add(TRANSIENT_FILE_CAPACITY);
    storage.reserve_minimum_capacity(required_capacity).await.map_err(storage_error)
}

pub(super) fn storage_error(error: OpfsSAHError) -> StorageError {
    let value = match &error {
        OpfsSAHError::GetDirHandle(value)
        | OpfsSAHError::GetFileHandle(value)
        | OpfsSAHError::CreateSyncAccessHandle(value)
        | OpfsSAHError::IterHandle(value)
        | OpfsSAHError::GetPath(value)
        | OpfsSAHError::RemoveEntity(value)
        | OpfsSAHError::GetSize(value)
        | OpfsSAHError::Read(value)
        | OpfsSAHError::Write(value)
        | OpfsSAHError::Flush(value)
        | OpfsSAHError::Truncate(value)
        | OpfsSAHError::Reflect(value) => Some(value.clone()),
        _ => None,
    };
    match value {
        Some(value) => StorageError::from(value).context(error),
        None => StorageError::new(error),
    }
}

fn storage() -> Result<Rc<OpfsSAHPoolUtil>, StorageError> {
    STORAGE.with(|slot| slot.borrow().clone().ok_or_else(|| StorageError::from("browser storage has not been initialized")))
}

fn with_index<T>(operation: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>) -> Result<T, StorageError> {
    ASSET_INDEX.with(|slot| {
        let index = slot.borrow();
        operation(index.as_ref().ok_or("browser asset index has not been initialized")?).map_err(Into::into)
    })
}

fn physical_name(name: &str) -> Result<Option<String>, StorageError> {
    with_index(|index| index.query_row(include_str!("sql/web_storage/physical_name_select.sql"), [name], |row| row.get(0)).optional())
}

/// The owner has removed or replaced this reference.
pub fn retire_file(physical: String) {
    storage_cleanup(move || retire(physical));
}

pub async fn read_file(name: &str) -> Result<Option<Vec<u8>>, StorageError> {
    if !on_storage_thread() {
        let name = name.to_owned();
        return storage_call(move || async move { Box::pin(read_file(&name)).await }).await?;
    }
    use std::io::Read;
    let Some(mut reader) = open_reader(name).await? else { return Ok(None) };
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Private bytes. The owner records their reference after the durability flush.
pub struct FileWriter {
    physical: String,
    length: u64,
    committed: bool,
}

pub async fn begin_write(name: &str) -> Result<FileWriter, StorageError> {
    if !on_storage_thread() {
        let name = name.to_owned();
        return storage_call(move || async move { Box::pin(begin_write(&name)).await }).await?;
    }
    create_asset_writer(new_asset_writer(name)?).await
}

fn new_asset_writer(name: &str) -> Result<FileWriter, StorageError> {
    let mut parts = name.split('/');
    let (Some("assets"), Some(library), Some(kind), Some(_asset), None) = (parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("Invalid library asset name".into());
    };
    let library = uuid::Uuid::parse_str(library).map_err(|_| "Invalid library asset owner")?;
    if !matches!(kind, "thumbnail" | "text-cache-v1") {
        return Err("Invalid library asset kind".into());
    }
    let physical = format!("__libraries/{library}/{kind}/{}", uuid::Uuid::new_v4());
    Ok(new_file_writer(physical))
}

/// Create private bytes. The caller owns publication and reference cleanup.
pub async fn begin_unpublished(prefix: &str) -> Result<FileWriter, StorageError> {
    if !on_storage_thread() {
        let prefix = prefix.to_owned();
        return storage_call(move || async move { Box::pin(begin_unpublished(&prefix)).await }).await?;
    }
    create_asset_writer(new_file_writer(format!("{prefix}/{}", uuid::Uuid::new_v4()))).await
}

fn new_file_writer(physical: String) -> FileWriter {
    WRITING.with(|files| files.borrow_mut().insert(physical.clone()));
    FileWriter { physical, length: 0, committed: false }
}

async fn create_asset_writer(writer: FileWriter) -> Result<FileWriter, StorageError> {
    // The task retains ownership across cancellation and closes/removes any late handle.
    let (sender, receiver) = tokio::sync::oneshot::channel();
    wasm_bindgen_futures::spawn_local(async move {
        let result = create_asset(&writer.physical).await.map_err(storage_js_error).map(|()| writer);
        let _ = sender.send(result);
    });
    receiver.await.map_err(|_| StorageError::from("book creation stopped"))?
}

const LOCAL_FILE_LIMIT: u64 = 8 * 1024 * 1024;

fn worker_checksum(result: &JsValue, expected_size: f64) -> Result<ContentHash, StorageError> {
    let size = js_sys::Reflect::get(result, &"size".into()).map_err(storage_js_error)?.as_f64();
    if size != Some(expected_size) {
        return Err("processed book has an unexpected size".into());
    }
    js_sys::Reflect::get(result, &"checksum".into()).map_err(storage_js_error)?.as_string().ok_or("import worker did not return a checksum")?.parse().map_err(|_| StorageError::from("import worker returned an invalid checksum"))
}

/// Stage a selected file in one pass. Small files stay with the storage owner
/// to avoid handing off their handle; larger files use the import worker.
pub async fn stage_selected_file(name: &str, file: &web_sys::File) -> Result<(FileWriter, ContentHash), StorageError> {
    stage_file(name, file, None).await
}

async fn stage_file(name: &str, file: &web_sys::Blob, verified_checksum: Option<ContentHash>) -> Result<(FileWriter, ContentHash), StorageError> {
    if !on_storage_thread() {
        return Err("selected file staging requires the storage executor".into());
    }
    if file.size() <= LOCAL_FILE_LIMIT as f64 {
        if file.size() <= 0.0 {
            return Err("cannot import an empty book".into());
        }
        let mut writer = begin_unpublished(name).await?;
        let buffer = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await.map_err(storage_js_error)?;
        let bytes = js_sys::Uint8Array::new(&buffer).to_vec();
        if bytes.len() as f64 != file.size() {
            return Err("imported book has an unexpected size".into());
        }
        writer.write_all(&bytes).await?;
        let checksum = verified_checksum.unwrap_or_else(|| blake3::hash(&bytes).into());
        return Ok((writer, checksum));
    }
    // Pin the private generation until the worker has flushed and closed it.
    let mut writer = new_file_writer(format!("{name}/{}", uuid::Uuid::new_v4()));
    let file = file.clone();
    let (mut sender, receiver) = tokio::sync::oneshot::channel();
    wasm_bindgen_futures::spawn_local(async move {
        let result = async {
            let abort = web_sys::AbortController::new().map_err(storage_js_error)?;
            let result = {
                let signal = abort.signal();
                let checksum = verified_checksum.map(|checksum| checksum.to_hex());
                let copying = super::import_worker::copy_file(&file, &writer.physical, &signal, checksum.as_deref());
                tokio::pin!(copying);
                tokio::select! {
                    biased;
                    _ = sender.closed() => {
                        abort.abort();
                        // Cancellation is acknowledged after closing the worker's
                        // file handle; only then may the generation be retired.
                        let _ = copying.await;
                        return Err(StorageError::from("book import was cancelled"));
                    }
                    result = &mut copying => result.map_err(storage_js_error)?,
                }
            };
            let size = file.size();
            let checksum = worker_checksum(&result, size)?;
            if verified_checksum.is_some_and(|expected| expected != checksum) {
                return Err(StorageError::from("copied book checksum changed"));
            }
            let stored_size = open_staged(&writer.physical).await.map_err(storage_js_error)?.as_f64().ok_or("invalid staged file size")?;
            if stored_size != size {
                return Err(StorageError::from("staged book has an unexpected size"));
            }
            writer.length = size as u64;
            Ok((writer, checksum))
        }
        .await;
        let _ = sender.send(result);
    });
    receiver.await.map_err(|_| StorageError::from("book import stopped"))?
}

/// A cursor over one physical file. Removal can cause later reads to fail.
pub struct FileReader {
    physical: String,
    position: u64,
    length: u64,
}

impl FileReader {
    /// Read at an offset without changing this reader's cursor.
    pub fn read_at(&self, offset: u64, bytes: &mut [u8]) -> std::io::Result<usize> {
        if !on_storage_thread() {
            return Err(Error::other("synchronous asset reads require the storage executor"));
        }
        read_staged(&self.physical, offset as f64, bytes).map_err(js_error).map_err(Error::other)
    }

    /// Copy an already verified, immutable generation without hashing it again.
    pub async fn copy_verified_to(&self, name: &str, checksum: ContentHash) -> Result<(FileWriter, ContentHash), StorageError> {
        let physical = self.physical.clone();
        let length = self.length;
        let name = name.to_owned();
        storage_call(move || async move {
            let file = staged_blob(&physical).await.map_err(storage_js_error)?;
            if file.size() != length as f64 {
                return Err(StorageError::from("stored book has an unexpected size"));
            }
            stage_file(&name, &file, Some(checksum)).await
        })
        .await?
    }

    pub async fn read_chunk(&mut self, length: usize) -> Result<Vec<u8>, StorageError> {
        let physical = self.physical.clone();
        let position = self.position;
        let bytes = run_blocking(move || {
            let mut bytes = vec![0; length];
            let count = read_staged(&physical, position as f64, &mut bytes).map_err(js_error)?;
            bytes.truncate(count);
            Ok::<_, StorageError>(bytes)
        })
        .await??;
        self.position += bytes.len() as u64;
        Ok(bytes)
    }

    pub async fn upload_file(&self) -> Result<web_sys::Blob, StorageError> {
        staged_blob(&self.physical).await.map_err(js_error)
    }

    /// Hash the file without moving the reader's position.
    pub async fn checksum(&self) -> Result<(ContentHash, u64), StorageError> {
        let physical = self.physical.clone();
        let length = self.length;
        storage_call(move || async move {
            let (mut sender, receiver) = tokio::sync::oneshot::channel();
            wasm_bindgen_futures::spawn_local(async move {
                let result = async {
                    if length <= LOCAL_FILE_LIMIT {
                        // Detect growth as well as truncation since opening.
                        let mut bytes = vec![0; length as usize + 1];
                        let count = read_staged(&physical, 0.0, &mut bytes).map_err(storage_js_error)?;
                        if count as u64 != length {
                            return Err(StorageError::from("stored book has an unexpected size"));
                        }
                        return Ok((blake3::hash(&bytes[..count]).into(), length));
                    }
                    let file = staged_blob(&physical).await.map_err(storage_js_error)?;
                    if file.size() != length as f64 {
                        return Err(StorageError::from("stored book has an unexpected size"));
                    }
                    let abort = web_sys::AbortController::new().map_err(storage_js_error)?;
                    let signal = abort.signal();
                    let hashing = super::import_worker::hash_file(&file, &signal);
                    tokio::pin!(hashing);
                    let result = tokio::select! {
                        biased;
                        _ = sender.closed() => {
                            abort.abort();
                            let _ = hashing.await;
                            return Err(StorageError::from("book verification was cancelled"));
                        }
                        result = &mut hashing => result.map_err(storage_js_error)?,
                    };
                    Ok((worker_checksum(&result, length as f64)?, length))
                }
                .await;
                let _ = sender.send(result);
            });
            receiver.await.map_err(|_| StorageError::from("book verification stopped"))?
        })
        .await?
    }

    fn new(physical: String, length: u64) -> Self {
        READ_HANDLES.with(|handles| *handles.borrow_mut().entry(physical.clone()).or_default() += 1);
        Self { physical, position: 0, length }
    }
}

// These counts only close shared OPFS handles. Removal always closes and deletes
// the file immediately, even when readers still hold a cursor.
impl Drop for FileReader {
    fn drop(&mut self) {
        let physical = self.physical.clone();
        storage_cleanup(move || {
            let last = READ_HANDLES.with(|handles| {
                let mut handles = handles.borrow_mut();
                let count = handles.get_mut(&physical).expect("open asset handle");
                *count -= 1;
                if *count != 0 {
                    return false;
                }
                handles.remove(&physical);
                true
            });
            if last && !WRITING.with(|files| files.borrow().contains(&physical)) {
                close(&physical);
            }
        });
    }
}

fn close(physical: &str) {
    if let Err(error) = close_staged(physical) {
        log::warn!("Could not close asset file {physical}: {}", storage_js_error(error));
    }
}

fn retire(physical: String) {
    if let Err(error) = retire_staged(&physical) {
        log::warn!("Could not retire asset file {physical}: {}", storage_js_error(error));
    }
}

impl std::io::Read for FileReader {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let count = self.read_at(self.position, bytes)?;
        self.position += count as u64;
        Ok(count)
    }
}

impl std::io::Seek for FileReader {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
        }
        .ok_or_else(|| Error::new(std::io::ErrorKind::InvalidInput, "invalid asset seek"))?;
        self.position = position;
        Ok(position)
    }
}

// Pin the generation before awaiting OPFS. The task owns the pin until opening
// completes, even if its caller is cancelled; a late handle cannot leak or race
// physical retirement.
pub async fn open_physical(physical: String) -> Result<FileReader, StorageError> {
    if !on_storage_thread() {
        return storage_call(move || async move { Box::pin(open_physical(physical)).await }).await?;
    }
    let mut reader = FileReader::new(physical, 0);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    wasm_bindgen_futures::spawn_local(async move {
        let result = async {
            reader.length = open_staged(&reader.physical).await.map_err(js_error)?.as_f64().ok_or("Invalid staged file size")? as u64;
            Ok(reader)
        }
        .await;
        let _ = sender.send(result);
    });
    receiver.await.map_err(|_| "file preparation stopped".to_owned())?
}

pub async fn open_reader(name: &str) -> Result<Option<FileReader>, StorageError> {
    if !on_storage_thread() {
        let name = name.to_owned();
        return storage_call(move || async move { Box::pin(open_reader(&name)).await }).await?;
    }
    let Some(physical) = physical_name(name)? else { return Ok(None) };
    open_physical(physical).await.map(Some)
}

impl FileWriter {
    pub fn length(&self) -> u64 {
        self.length
    }

    pub async fn open_reader(&self) -> Result<FileReader, StorageError> {
        let physical = self.physical.clone();
        let length = self.length;
        run_blocking(move || FileReader::new(physical, length)).await.map_err(StorageError::from)
    }

    pub async fn write_all(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        let physical = self.physical.clone();
        let offset = self.length;
        let owned = bytes.to_vec();
        run_blocking(move || write_staged(&physical, offset as f64, &owned).map_err(storage_js_error)).await??;
        self.length = self.length.checked_add(bytes.len() as u64).ok_or("asset length overflow")?;
        Ok(())
    }

    /// Flush completed bytes before the owner records their reference.
    pub async fn prepare(&self) -> Result<(String, u64), StorageError> {
        let physical = self.physical.clone();
        run_blocking(move || flush_staged(&physical).map_err(storage_js_error)).await??;
        Ok((self.physical.clone(), self.length))
    }

    /// The owner has recorded this file's reference.
    pub fn accept(mut self) {
        self.committed = true;
    }

    pub async fn commit(self, name: &str) -> Result<(), StorageError> {
        let name = name.to_owned();
        storage_call(move || async move { self.commit_on_storage(&name) }).await?
    }

    pub async fn commit_if_absent(self, name: &str) -> Result<(), StorageError> {
        let name = name.to_owned();
        storage_call(move || async move {
            if physical_name(&name)?.is_some() {
                return Ok(());
            }
            self.commit_on_storage(&name)
        })
        .await?
    }

    fn commit_on_storage(mut self, name: &str) -> Result<(), StorageError> {
        let previous = physical_name(name)?;
        flush_staged(&self.physical).map_err(storage_js_error)?;
        with_index(|index| super::asset_index::publish(index, name, &self.physical, self.length))?;
        self.committed = true;
        if let Some(previous) = previous.filter(|previous| previous != &self.physical) {
            retire(previous);
        }
        Ok(())
    }
}

impl Drop for FileWriter {
    fn drop(&mut self) {
        let physical = self.physical.clone();
        let committed = self.committed;
        storage_cleanup(move || {
            WRITING.with(|files| files.borrow_mut().remove(&physical));
            if !committed {
                retire(physical);
            } else if !READ_HANDLES.with(|handles| handles.borrow().contains_key(&physical)) {
                close(&physical);
            }
        });
    }
}

pub async fn write_file(name: &str, bytes: &[u8]) -> Result<(), StorageError> {
    let mut writer = begin_write(name).await?;
    writer.write_all(bytes).await?;
    writer.commit(name).await.map_err(Into::into)
}

/// A seekable cursor over one private OPFS generation. Synchronous writes run
/// only on its storage owner; the durable index still controls publication.
pub struct FileWriterCursor {
    writer: FileWriter,
    position: u64,
}

impl Write for FileWriterCursor {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !on_storage_thread() {
            return Err(Error::other("synchronous asset writes require the storage executor"));
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let end = self.position.checked_add(bytes.len() as u64).ok_or_else(|| Error::other("asset length overflow"))?;
        write_staged(&self.writer.physical, self.position as f64, bytes).map_err(storage_js_error).map_err(Error::other)?;
        self.position = end;
        self.writer.length = self.writer.length.max(end);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        // Sync-access writes are already handed to OPFS. The durability flush
        // happens once, immediately before committing the asset index.
        Ok(())
    }
}

impl Seek for FileWriterCursor {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.writer.length.checked_add_signed(offset),
        }
        .ok_or_else(|| Error::new(io::ErrorKind::InvalidInput, "invalid asset seek"))?;
        Ok(self.position)
    }
}

/// Build an unpublished file and return a reader that owns its lifetime.
/// The generation is retired when that last reader closes, including cancellation.
pub async fn stage_file_with<F>(name: &str, write: F) -> Result<FileReader, StorageError>
where
    F: FnOnce(&mut FileWriterCursor) -> io::Result<()> + Send + 'static,
{
    let name = name.to_owned();
    storage_call(move || async move {
        let mut cursor = FileWriterCursor { writer: begin_write(&name).await?, position: 0 };
        write(&mut cursor)?;
        cursor.writer.open_reader().await
    })
    .await?
}

/// Stream into a staged generation without collecting its bytes in memory.
/// Only a successful callback returning true publishes the completed file.
pub async fn write_file_with<F>(name: &str, write: F) -> Result<(), StorageError>
where
    F: FnOnce(&mut FileWriterCursor) -> io::Result<bool> + Send + 'static,
{
    let name = name.to_owned();
    storage_call(move || async move {
        let mut cursor = FileWriterCursor { writer: begin_write(&name).await?, position: 0 };
        if write(&mut cursor)? {
            cursor.writer.commit(&name).await?;
        }
        Ok(())
    })
    .await?
}

pub fn file_exists(name: &str) -> Result<bool, StorageError> {
    // Writers flush bytes before committing the index entry.
    Ok(physical_name(name)?.is_some())
}

/// Retire one library's physical OPFS container and its global index entries.
/// The caller has already detached the library from the registry and stopped
/// its actor. A failed removal leaves the durable purge record for retry.
pub async fn purge_library(library: uuid::Uuid) -> Result<(), StorageError> {
    if !on_storage_thread() {
        return storage_call(move || async move { Box::pin(purge_library(library)).await }).await?;
    }
    remove_library(&library.to_string()).await.map_err(js_error)?;
    with_index(|index| {
        let tx = index.unchecked_transaction()?;
        super::asset_index::purge_library(&tx, &library.to_string())?;
        tx.commit()
    })
}
