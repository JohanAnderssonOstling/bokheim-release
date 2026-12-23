//! Browser OPFS stores book bytes; folder and trash changes are metadata-only.

pub(crate) use super::AssetStoreError;
use super::StagedBook;
use client_platform_web::web_storage::{self, FileWriter};
use content_address::{BookId, ContentHash};
use library_model::RelativeBookPath;

#[derive(Clone, Debug)]
pub(crate) struct Handle {
    pub(crate) namespace: String,
}

pub(crate) async fn open_verified_reader(paths: &[RelativeBookPath]) -> Result<Option<web_storage::FileReader>, AssetStoreError> {
    let Some(path) = paths.first() else { return Ok(None) };
    web_storage::open_physical(path.as_str().trim_start_matches('/').to_owned()).await.map(Some).map_err(AssetStoreError::other)
}

fn book_prefix(handle: &Handle) -> String {
    format!("__libraries/{}/book", handle.namespace.trim_start_matches("assets/"))
}

pub(crate) fn open(library_locator: &str) -> Result<Handle, AssetStoreError> {
    Ok(Handle { namespace: namespace(library_locator)? })
}

pub(crate) fn namespace(locator: &str) -> Result<String, AssetStoreError> {
    let id = locator.rsplit('/').next().ok_or_else(|| AssetStoreError::other("library locator has no id"))?;
    let id = id.parse::<library_model::LibraryId>().map_err(AssetStoreError::other)?;
    Ok(format!("assets/{id}"))
}

pub(crate) fn name(handle: &Handle, asset_name: String) -> String {
    format!("{}/{}", handle.namespace, asset_name)
}

/// Copy and hash chunks on the storage worker. The writer and hasher belong to
/// this operation; no session state remains after it finishes or is dropped.
pub(crate) async fn stage_chunks<F>(handle: &Handle, expected: Option<ContentHash>, mut read: F) -> Result<StagedBook, AssetStoreError>
where
    F: AsyncFnMut() -> Result<Vec<u8>, AssetStoreError>,
{
    let mut writer = web_storage::begin_unpublished(&book_prefix(handle)).await.map_err(AssetStoreError::other)?;
    let mut hasher = blake3::Hasher::new();
    loop {
        let bytes = read().await?;
        if bytes.is_empty() {
            break;
        }
        writer.write_all(&bytes).await.map_err(AssetStoreError::other)?;
        hasher.update(&bytes);
        tokio::task::yield_now().await;
    }
    if writer.length() == 0 {
        return Err(AssetStoreError::other("book is empty"));
    }
    let checksum = ContentHash::from(hasher.finalize());
    if expected.is_some_and(|expected| checksum != expected) {
        return Err(AssetStoreError::other("transferred book failed content verification"));
    }
    Ok(staged_book(writer, checksum))
}

pub(crate) async fn stage_book(handle: &Handle, source: &mut (dyn std::io::Read + Send)) -> Result<StagedBook, AssetStoreError> {
    stage_chunks(handle, None, async || {
        // Keep chunk storage out of nested async frames on the WASM stack.
        let mut bytes = vec![0_u8; 64 * 1024];
        let length = source.read(&mut bytes)?;
        bytes.truncate(length);
        Ok(bytes)
    })
    .await
}

/// Copies a picked browser file into book storage, hashing it on the way.
pub(crate) async fn stage_browser_file(handle: &Handle, file: &web_sys::File) -> Result<StagedBook, AssetStoreError> {
    let (writer, checksum) = web_storage::stage_selected_file(&book_prefix(handle), file).await.map_err(AssetStoreError::other)?;
    Ok(staged_book(writer, checksum))
}

pub(crate) async fn stage_verified_book(handle: &Handle, source: &web_storage::FileReader, checksum: ContentHash) -> Result<StagedBook, AssetStoreError> {
    let (writer, checksum) = source.copy_verified_to(&book_prefix(handle), checksum).await.map_err(AssetStoreError::other)?;
    Ok(staged_book(writer, checksum))
}

fn staged_book(writer: FileWriter, checksum: ContentHash) -> StagedBook {
    let size_bytes = writer.length();
    StagedBook { byte_checksum: checksum, writer, size_bytes }
}

pub(crate) async fn read_thumbnail(handle: &Handle, book: BookId) -> Result<Option<Vec<u8>>, AssetStoreError> {
    client_platform_web::web_storage::read_file(&thumbnail_name(handle, book)).await.map_err(AssetStoreError::other)
}

pub(crate) async fn write_thumbnail(handle: &Handle, book: BookId, bytes: Vec<u8>, replace_existing: bool) -> Result<(), AssetStoreError> {
    let name = thumbnail_name(handle, book);
    let mut writer = web_storage::begin_write(&name).await.map_err(AssetStoreError::other)?;
    writer.write_all(&bytes).await.map_err(AssetStoreError::other)?;
    if replace_existing { writer.commit(&name).await } else { writer.commit_if_absent(&name).await }.map_err(AssetStoreError::other)
}

pub(crate) fn thumbnail_exists(handle: &Handle, book: BookId) -> Result<bool, AssetStoreError> {
    client_platform_web::web_storage::file_exists(&thumbnail_name(handle, book)).map_err(AssetStoreError::other)
}

fn thumbnail_name(handle: &Handle, book: BookId) -> String {
    name(handle, format!("thumbnail/{book}"))
}
