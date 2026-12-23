//! Book access, transfer staging, and thumbnail storage.
//!
//! Native books live directly in library folders, with adjacent temporary
//! files for imports and downloads. Browser books have one hash-addressed
//! object in OPFS; their folder and trash locations exist only in SQLite.

use book_access::BoxedBookReader;
#[cfg(not(target_arch = "wasm32"))]
use client_platform_native::file_fingerprint::file_fingerprint;
#[cfg(not(target_arch = "wasm32"))]
use client_platform_native::filesystem::parent_directory;
use client_platform_runtime::executor::run_blocking;
#[cfg(target_arch = "wasm32")]
use client_platform_runtime::executor::storage_call;
#[cfg(not(target_arch = "wasm32"))]
use client_platform_runtime::filesystem as fs;
#[cfg(not(target_arch = "wasm32"))]
use client_platform_runtime::filesystem::temporary;
#[cfg(target_os = "android")]
use client_platform_runtime::filesystem::File;
#[cfg(target_arch = "wasm32")]
use client_platform_web::web_storage::FileWriter;
use content_address::ContentHash;
#[cfg(not(target_arch = "wasm32"))]
use content_address::HashingReader;
use library_model::{BookContent, RelativeBookPath};
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Error, ErrorKind};
use std::io::{Read, Seek, SeekFrom};
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::Ordering;

pub(crate) use content_address::BookId;
#[cfg(not(target_arch = "wasm32"))]
use tokio::io::AsyncWriteExt as _;
#[cfg(not(target_arch = "wasm32"))]
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard};

#[cfg(target_arch = "wasm32")]
mod browser_transfer;
mod text_cache;
pub use text_cache::TextCacheWriter;

pub use std::io::Error as AssetStoreError;

#[derive(Clone, Debug)]
pub struct AssetStore(imp::Handle);

impl AssetStore {
    /// Short native file operations run inline. Browser metadata includes the
    /// OPFS index, so it stays on the storage worker with its SQLite connection.
    async fn metadata<T: Send + 'static>(&self, operation: impl FnOnce(&Self) -> Result<T, AssetStoreError> + Send + 'static) -> Result<T, AssetStoreError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            operation(self)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let store = self.clone();
            run_blocking(move || operation(&store)).await.map_err(AssetStoreError::other)?
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn native_library_root(&self) -> &Path {
        &self.0.library_root
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn native_storage_identity(&self) -> &str {
        &self.0.storage_identity
    }

    /// Invalidate clones retained by cancelled work when switching roots.
    /// The caller holds exclusive root access after draining foreground work.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn retire(&self) {
        self.0.enabled.store(false, Ordering::Release);
        self.0.root_failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    }

    /// Keep the root in place through independent preparation and cleanup.
    /// Acquire before scheduling blocking work so queued calls are covered too.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn lock_root_shared(&self) -> OwnedRwLockReadGuard<()> {
        self.0.root_access.clone().read_owned().await
    }

    /// Stop workers before waiting: their blocking calls retain shared access
    /// until they have finished or cleaned up their owned files.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn lock_root_exclusive(&self) -> OwnedRwLockWriteGuard<()> {
        self.0.root_access.clone().write_owned().await
    }

    /// Returns a sibling cover from database-selected M4B paths.
    pub async fn m4b_sidecar_cover(&self, paths: Vec<RelativeBookPath>) -> Result<Option<Vec<u8>>, AssetStoreError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let handle = self.0.clone();
            run_blocking(move || imp::m4b_sidecar_cover(&handle, &paths)).await.map_err(AssetStoreError::other)?
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = paths;
            Ok(None)
        }
    }

    /// Opens database-selected book paths, archiving native MP3 folders for inspection.
    pub async fn open_book_reader(&self, paths: Vec<RelativeBookPath>) -> Result<Option<BoxedBookReader>, AssetStoreError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let root = self.lock_root_shared().await;
            let store = self.clone();
            run_blocking(move || {
                let _root = root;
                for path in paths {
                    if let Some(reader) = imp::open_book_at_path(&store.0, &path)? {
                        return Ok(Some(reader));
                    }
                }
                Ok(None)
            })
            .await
            .map_err(AssetStoreError::other)?
        }
        #[cfg(target_arch = "wasm32")]
        {
            imp::open_verified_reader(&paths).await.map(|reader| reader.map(|reader| Box::new(reader) as BoxedBookReader))
        }
    }

    /// Native directory placements require audiobook discovery, including track
    /// tags. Keep that potentially long inspection on the blocking worker.
    pub async fn book_exists(&self, paths: &[RelativeBookPath]) -> Result<bool, AssetStoreError> {
        #[cfg(target_arch = "wasm32")]
        {
            Ok(!paths.is_empty())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let store = self.clone();
            let paths = paths.to_vec();
            let root = self.lock_root_shared().await;
            run_blocking(move || {
                let _root = root;
                if store.is_retired() {
                    return Ok(false);
                }
                let present = paths.iter().any(|relative| store.placement_file_exists(relative));
                // Mount replacement can make the same relative path readable on
                // another storage instance. Validate it as part of this access.
                Ok(store.root_available() && present)
            })
            .await
            .map_err(AssetStoreError::other)?
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn is_retired(&self) -> bool {
        !self.0.enabled.load(Ordering::Acquire)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// `assets_root` belongs to application storage, independently of book folders.
    pub fn open(library_locator: &str, assets_root: &Path, identity: Option<String>) -> Result<Self, AssetStoreError> {
        imp::open(library_locator, assets_root, identity).map(|handle| Self(handle))
    }

    #[cfg(target_arch = "wasm32")]
    pub fn open(library_locator: &str) -> Result<Self, AssetStoreError> {
        imp::open(library_locator).map(|handle| Self(handle))
    }

    pub async fn verified_book_reader(&self, paths: Vec<RelativeBookPath>, content: BookContent) -> Result<Option<VerifiedBook>, AssetStoreError> {
        #[cfg(target_arch = "wasm32")]
        {
            let Some(reader) = imp::open_verified_reader(&paths).await? else { return Ok(None) };
            let (actual, length) = reader.checksum().await.map_err(AssetStoreError::other)?;
            if !content.checksums.is_empty() && !content.checksums.contains(&actual) {
                return Ok(None);
            }
            Ok(Some(VerifiedBook { reader, length, byte_checksum: actual }))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let store = self.clone();
            run_blocking(move || {
                use std::io::Seek as _;
                for relative_path in paths {
                    let path = imp::placement_path(&store.0, &relative_path);
                    let folder_revision = if fs::is_dir(&path) { Some(crate::filesystem::audiobook_fingerprint(&path)?) } else { None };
                    let Some(mut reader): Option<BoxedBookReader> = imp::open_book_at_path(&store.0, &relative_path)? else { continue };
                    let mut hasher = blake3::Hasher::new();
                    hasher.update_reader(&mut reader)?;
                    let actual = ContentHash::from(hasher.finalize());
                    if !content.checksums.contains(&actual) && !(folder_revision.is_some() && !content.recordings.is_empty() && imp::content_matches(&path, &content)?) {
                        continue;
                    }
                    if let Some(revision) = folder_revision {
                        if crate::filesystem::audiobook_fingerprint(&path)? != revision {
                            return Err(AssetStoreError::other("audiobook changed while preparing transfer"));
                        }
                    }
                    reader.seek(SeekFrom::Start(0))?;
                    return Ok(Some(VerifiedBook { reader, length: hasher.count(), byte_checksum: actual }));
                }
                Ok(None)
            })
            .await
            .map_err(AssetStoreError::other)?
        }
    }

    pub async fn read_thumbnail(&self, book: &BookId) -> Result<Option<Vec<u8>>, AssetStoreError> {
        imp::read_thumbnail(&self.0, *book).await
    }

    #[cfg(target_os = "android")]
    pub async fn open_playback_file(&self, relative_path: &RelativeBookPath) -> Result<Option<File>, AssetStoreError> {
        let store = self.clone();
        let relative_path = relative_path.clone();
        let root = self.lock_root_shared().await;
        run_blocking(move || {
            let _root = root;
            imp::open_playback_file(&store.0, &relative_path)
        })
        .await
        .map_err(AssetStoreError::other)?
    }

    /// Opens a native book at the selected library path. Reads can fail if its
    /// source files change or are removed.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn open_book_at_path(&self, relative_path: RelativeBookPath) -> Result<Option<BoxedBookReader>, AssetStoreError> {
        let store = self.clone();
        run_blocking(move || imp::open_book_at_path(&store.0, &relative_path)).await.map_err(AssetStoreError::other)?
    }

    /// Resolve a logical archive track through this folder's local name mapping.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn open_audiobook_track(&self, folder: RelativeBookPath, logical_name: String) -> Result<Option<BoxedBookReader>, AssetStoreError> {
        let store = self.clone();
        run_blocking(move || imp::open_audiobook_track(&store.0, &folder, &logical_name)).await.map_err(AssetStoreError::other)?
    }

    /// Opens a file for independent asynchronous document cursors.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn open_async_book_at_path(&self, relative_path: RelativeBookPath) -> Result<Option<book_access::AsyncBookSource>, AssetStoreError> {
        let store = self.clone();
        let root = self.lock_root_shared().await;
        run_blocking(move || {
            let _root = root;
            if store.is_retired() {
                return Ok(None);
            }
            let path = imp::placement_path(&store.0, &relative_path);
            let file = match fs::open(path) {
                Ok(file) => file,
                Err(error) => {
                    store.root_available();
                    return if error.kind() == ErrorKind::NotFound { Ok(None) } else { Err(error) };
                }
            };
            book_access::AsyncBookSource::from_file(file).map(Some)
        })
        .await
        .map_err(AssetStoreError::other)?
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn stage_book(&self, relative: RelativeBookPath, source: Box<dyn Read + Send>) -> Result<StagedBook, AssetStoreError> {
        let store = self.clone();
        let root = self.lock_root_shared().await;
        run_blocking(move || {
            let _root = root;
            if !store.root_available() {
                return Err(AssetStoreError::other("library folder is unavailable"));
            }
            let directory = parent_directory(&imp::placement_path(&store.0, &relative))?.to_owned();
            let mut file = temporary::Builder::new()
                .prefix(".bokheim-import.part-")
                .tempfile_in(&directory)
                .map_err(|error| AssetStoreError::other(Error::new(error.kind(), format!("could not create an import file in library folder '{}': {error}", directory.display()))))?;
            let mut source = HashingReader::new(source);
            std::io::copy(&mut source, file.as_file_mut()).map_err(|error| AssetStoreError::other(Error::new(error.kind(), format!("could not import the selected book into library folder '{}': {error}", directory.display()))))?;
            if source.size_bytes() == 0 {
                return Err(AssetStoreError::other("book is empty"));
            }
            let revision = crate::filesystem::fingerprint(file.path())?;
            Ok(StagedBook { byte_checksum: source.checksum(), size_bytes: source.size_bytes(), revision, temporary_path: file.into_temp_path() })
        })
        .await
        .map_err(AssetStoreError::other)?
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn begin_book_write(&self, relative: &RelativeBookPath) -> Result<AsyncAssetWriter, AssetStoreError> {
        let destination = imp::placement_path(&self.0, relative);
        let temporary = temporary::Builder::new().prefix(".bokheim-download.part-").tempfile_in(parent_directory(&destination)?)?;
        let (file, temporary_path) = temporary.into_parts();
        Ok(AsyncAssetWriter { file: tokio::fs::File::from_std(file), temporary_path, hasher: blake3::Hasher::new() })
    }

    #[cfg(target_arch = "wasm32")]
    pub async fn stage_book(&self, _relative: RelativeBookPath, mut source: Box<dyn Read + Send>) -> Result<StagedBook, AssetStoreError> {
        let store = self.clone();
        storage_call(move || async move { imp::stage_book(&store.0, source.as_mut()).await }).await.map_err(AssetStoreError::other)?
    }

    /// Copies a picked browser file into book storage while hashing it.
    #[cfg(target_arch = "wasm32")]
    pub async fn stage_browser_file(&self, source: client_platform_web::transport::import_io::ImportSource) -> Result<StagedBook, AssetStoreError> {
        let handle = self.0.clone();
        client_platform_runtime::executor::storage_call(move || async move {
            let file = source.into_file().map_err(AssetStoreError::other)?;
            imp::stage_browser_file(&handle, &file).await
        })
        .await
        .map_err(AssetStoreError::other)?
    }

    /// Store one cover. Sources can replace artwork or fill a missing cover.
    pub async fn write_thumbnail(&self, hash: &BookId, bytes: Vec<u8>, replace_existing: bool) -> Result<(), AssetStoreError> {
        let book = *hash;
        #[cfg(not(target_arch = "wasm32"))]
        {
            imp::write_thumbnail(&self.0, book, bytes, replace_existing).await
        }
        #[cfg(target_arch = "wasm32")]
        {
            let handle = self.0.clone();
            storage_call(move || async move { imp::write_thumbnail(&handle, book, bytes, replace_existing).await }).await.map_err(AssetStoreError::other)?
        }
    }

    pub async fn thumbnail_exists(&self, book_id: &BookId) -> Result<bool, AssetStoreError> {
        let owned_book = *book_id;
        self.metadata(move |store| imp::thumbnail_exists(&store.0, owned_book)).await
    }

    /// Whether a library-relative placement path is a readable file. Lets the
    /// import orchestrator resolve materialization work from a database snapshot
    /// without holding the writer.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn placement_file_exists(&self, relative: &RelativeBookPath) -> bool {
        let path = imp::placement_path(&self.0, relative);
        fs::is_file(&path) || fs::is_dir(&path) && audiobook_folder::discover(&path).is_ok_and(|tracks| !tracks.is_empty())
    }
}

pub struct VerifiedBook {
    #[cfg(not(target_arch = "wasm32"))]
    reader: BoxedBookReader,
    #[cfg(target_arch = "wasm32")]
    reader: client_platform_web::web_storage::FileReader,
    pub length: u64,
    pub byte_checksum: ContentHash,
}

impl VerifiedBook {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn into_upload_stream(self) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send {
        imp::upload_stream(self)
    }

    #[cfg(target_arch = "wasm32")]
    pub async fn upload_file(&self) -> Result<web_sys::Blob, AssetStoreError> {
        self.reader.upload_file().await.map_err(AssetStoreError::other)
    }
}

impl Read for VerifiedBook {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buffer)
    }
}
impl Seek for VerifiedBook {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.reader.seek(position)
    }
}

/// A downloaded book being written to disk, hashed as it arrives.
#[cfg(not(target_arch = "wasm32"))]
pub struct AsyncAssetWriter {
    // Close the handle before removing an abandoned temporary file.
    file: tokio::fs::File,
    temporary_path: temporary::TempPath,
    hasher: blake3::Hasher,
}

#[cfg(not(target_arch = "wasm32"))]
impl AsyncAssetWriter {
    pub async fn write_all(&mut self, buffer: &[u8]) -> Result<(), AssetStoreError> {
        let written = self.hasher.count();
        written.checked_add(buffer.len() as u64).ok_or_else(|| AssetStoreError::other("asset length overflow"))?;
        self.file.write_all(buffer).await?;
        self.hasher.update(buffer);
        Ok(())
    }

    /// Flush staged bytes and return their checksum independently of the book ID.
    /// The caller checks any expected checksum before publication.
    pub async fn finish_book(mut self) -> Result<StagedBook, AssetStoreError> {
        let checksum = ContentHash::from(self.hasher.finalize());
        self.file.flush().await?;
        drop(self.file);
        let revision = crate::filesystem::fingerprint(&self.temporary_path)?;
        Ok(StagedBook { byte_checksum: checksum, temporary_path: self.temporary_path, revision, size_bytes: self.hasher.count() })
    }
}

/// Own staged bytes, their checksum, size, and file revision together.
pub struct StagedBook {
    byte_checksum: ContentHash,
    size_bytes: u64,
    #[cfg(not(target_arch = "wasm32"))]
    temporary_path: temporary::TempPath,
    #[cfg(not(target_arch = "wasm32"))]
    revision: u64,
    #[cfg(target_arch = "wasm32")]
    writer: FileWriter,
}

#[cfg(not(target_arch = "wasm32"))]
impl StagedBook {
    pub fn path(&self) -> &Path {
        &self.temporary_path
    }

    pub fn verify_transfer_bytes(self, expected: Option<ContentHash>, expected_size: u64) -> Result<StagedBook, AssetStoreError> {
        if crate::filesystem::fingerprint(self.path())? != self.revision {
            return Err(AssetStoreError::other("transferred book changed after copying"));
        }
        if expected.is_some_and(|digest| self.byte_checksum != digest) || self.size_bytes != expected_size {
            return Err(AssetStoreError::other("transferred book failed content verification"));
        }
        Ok(self)
    }
}

pub use library_model::PublishedStagedBook;

impl StagedBook {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_reader(&self) -> Result<BoxedBookReader, AssetStoreError> {
        Ok(Box::new(fs::open(&self.temporary_path)?))
    }

    pub fn byte_checksum(&self) -> ContentHash {
        self.byte_checksum
    }

    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }
    #[cfg(target_arch = "wasm32")]
    pub async fn open_reader(&self) -> Result<BoxedBookReader, AssetStoreError> {
        Ok(Box::new(self.writer.open_reader().await.map_err(AssetStoreError::other)?))
    }
    #[cfg(target_arch = "wasm32")]
    pub async fn prepare_publication(&self) -> Result<PublishedStagedBook, AssetStoreError> {
        let (relative_path, length) = self.writer.prepare().await.map_err(AssetStoreError::other)?;
        Ok(PublishedStagedBook { physical_size_bytes: Some(length), name: String::new(), relative_path, published: true, fingerprint: None })
    }

    #[cfg(target_arch = "wasm32")]
    pub fn accept(self) {
        self.writer.accept();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn published_fingerprint(path: &Path) -> Result<Option<u64>, AssetStoreError> {
    match file_fingerprint(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Err(error),
        Err(error) => {
            // Fingerprints are a scan optimization. A completed publication can
            // be recorded without one and inspected again by the next scan.
            log::warn!("could not fingerprint published book '{}'; discovery will retry: {error}", path.display());
            Ok(None)
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod native;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native as imp;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn copied_digest_does_not_accept_modified_staging() {
        let library = tempfile::tempdir().unwrap();
        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let copied = store.stage_book(path("book.epub"), Box::new(std::io::Cursor::new(b"original"))).await.unwrap();
        std::fs::write(copied.path(), b"replaced").unwrap();
        let temporary = copied.path().to_owned();
        assert!(copied.verify_transfer_bytes(Some(blake3::hash(b"original").into()), 8).is_err());
        assert!(!temporary.exists());
    }

    #[tokio::test]
    async fn transferred_books_require_the_supplied_checksum_and_length() {
        let library = tempfile::tempdir().unwrap();
        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let bytes = b"verified transfer";
        let digest = content_address::ContentHash::from(blake3::hash(bytes));
        let wrong = content_address::ContentHash::from(blake3::hash(b"different bytes"));
        let length = bytes.len() as u64;
        for (checksum, size, accepted) in [(Some(digest), length, true), (None, length, true), (Some(wrong), length, false), (Some(digest), length + 1, false)] {
            let copied = store.stage_book(path("book.epub"), Box::new(std::io::Cursor::new(bytes))).await.unwrap();
            let temporary = copied.path().to_owned();
            let result = copied.verify_transfer_bytes(checksum, size);
            assert_eq!(result.is_ok(), accepted);
            if let Ok(staged) = result {
                assert_eq!(staged.byte_checksum(), digest);
                assert_eq!(staged.size_bytes(), length);
            }
            assert!(!temporary.exists(), "finished verification must release the temporary file");
        }
    }

    #[test]
    fn a_disappeared_publication_is_not_recorded_as_successful() {
        let library = tempfile::tempdir().unwrap();
        assert!(published_fingerprint(&library.path().join("missing.epub")).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changed_staged_revision_is_rejected_and_retry_does_not_duplicate_imports() {
        use std::io::Cursor;
        use std::time::UNIX_EPOCH;
        let library = tempfile::tempdir().unwrap();
        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let bytes = b"verified book";
        let copied = store.stage_book(path("book.epub"), Box::new(Cursor::new(bytes))).await.unwrap();
        // A changed timestamp must invalidate the captured revision even
        // when the file remains readable.
        fs::File::options().write(true).open(copied.path()).unwrap().set_modified(UNIX_EPOCH - Duration::from_secs(1)).unwrap();
        assert!(file_fingerprint(copied.path()).is_err());
        assert!(copied.prepare_publication(&store, &path("book.epub"), &[], false, &[]).and_then(|mut prepared| prepared.publish(&store, &[])).is_err());
        assert!(!library.path().join("book.epub").exists());

        let retry = store.stage_book(path("book.epub"), Box::new(Cursor::new(bytes))).await.unwrap();
        let published = retry.prepare_publication(&store, &path("book.epub"), &[], false, &[]).unwrap().publish(&store, &[]).unwrap();
        assert!(published.published);
        assert_eq!(published.name, "book.epub");
        assert_eq!(std::fs::read(library.path().join("book.epub")).unwrap(), bytes);
        assert!(!library.path().join("book 2.epub").exists());
    }

    fn path(value: &str) -> RelativeBookPath {
        RelativeBookPath::parse(value).unwrap()
    }

    fn nonportable_audio_archive() -> Vec<u8> {
        use std::io::{Cursor, Write};
        use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in [("NUL.mp3", b"opening".as_slice()), ("Disc?/track?.mp3", b"ending".as_slice()), ("chapters?.cue", b"FILE \"NUL.mp3\" MP3\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n".as_slice())] {
            zip.start_file(name, SimpleFileOptions::default().compression_method(CompressionMethod::Stored).system(zip::System::Unix)).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_download_repairs_names_using_database_title_hints() {
        let library = tempfile::tempdir().unwrap();
        let archive = nonportable_audio_archive();

        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let mut writer = store.begin_book_write(&path("Story")).unwrap();
        writer.write_all(&archive).await.unwrap();
        let staged = writer.finish_book().await.unwrap();
        let published = staged.prepare_publication(&store, &path("Story"), &[], true, &[("NUL.mp3".into(), "Database chapter title".into())]).unwrap().publish(&store, &[]).unwrap();
        assert!(published.published);
        assert_eq!(std::fs::read(library.path().join("Story/001 - Database chapter title.mp3")).unwrap(), b"opening");
        assert!(store.book_exists(&[path("Story")]).await.unwrap());
    }

    #[tokio::test]
    async fn foreign_audiobook_download_keeps_its_identity_through_copy_and_upload() {
        use std::io::{Cursor, Read, Write};
        use zip::{write::SimpleFileOptions, CompressionMethod, System, ZipWriter};
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored).system(if cfg!(windows) { System::Unix } else { System::Dos });
        for (name, bytes) in [("02.mp3", b"opening".as_slice()), ("01.mp3", b"ending".as_slice()), ("book.cue", b"FILE 02.mp3 MP3\n".as_slice()), ("book.nfo", b"Title: Story\n".as_slice())] {
            zip.start_file(name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        let archive = zip.finish().unwrap().into_inner();

        let library = tempfile::tempdir().unwrap();
        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let mut writer = store.begin_book_write(&path("Story")).unwrap();
        writer.write_all(&archive).await.unwrap();
        let staged = writer.finish_book().await.unwrap();
        let published = staged.prepare_publication(&store, &path("Story"), &[], true, &[]).unwrap().publish(&store, &[]).unwrap();
        assert!(published.published);
        assert!(store.book_exists(&[path("Story")]).await.unwrap());
        assert!(library.path().join("Story/02.mp3").is_file());
        store.prepare_placement(&BookContent { checksums: vec![blake3::hash(&archive).into()], recordings: vec![] }, &path("Copy"), &[], &[path("Story")], &[]).unwrap().unwrap().publish(&store, &[]).unwrap();
        assert!(store.book_exists(&[path("Copy")]).await.unwrap());
        let mut verified = store.verified_book_reader(vec![path("Copy")], BookContent { checksums: vec![blake3::hash(&archive).into()], recordings: vec![] }).await.unwrap().unwrap();
        let mut uploaded = Vec::new();
        verified.reader.read_to_end(&mut uploaded).unwrap();
        assert_eq!(uploaded, archive);
    }

    #[tokio::test]
    async fn mp3_folder_download_extracts_and_upload_repackages_same_revision() {
        let library = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir(source.path().join("Disc 1")).unwrap();
        std::fs::write(source.path().join("Disc 1/01.mp3"), b"opening").unwrap();
        std::fs::write(source.path().join("Disc 1/02.mp3"), b"ending").unwrap();
        std::fs::write(source.path().join("book.nfo"), b"Title: Story\n").unwrap();
        std::fs::write(source.path().join("book.cue"), b"FILE \"Disc 1/01.mp3\" MP3\nTRACK 01 AUDIO\nTITLE \"Opening\"\nINDEX 01 00:00:00\n").unwrap();
        std::fs::write(source.path().join("cover.jpg"), b"cover fixture").unwrap();
        let tracks = audiobook_folder::discover(source.path()).unwrap();
        let hash = BookId::from_initial_content((audiobook_folder::folder_hash(source.path()).unwrap()).into());
        let mut inventory = audiobook_folder::FolderInventory::read(source.path()).unwrap();
        let nfo = inventory.nfo().unwrap();
        let cue = inventory.cue().unwrap();
        let cover = inventory.cover().unwrap();
        let archive = audiobook_archive::write_archive_with_sidecars(std::io::Cursor::new(Vec::new()), &tracks, nfo.as_ref(), cue.as_ref(), cover.as_ref()).unwrap().into_inner();
        assert_eq!(hash, BookId::from_initial_content((blake3::hash(&archive)).into()));
        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let mut writer = store.begin_book_write(&path("Story")).unwrap();
        writer.write_all(&archive).await.unwrap();
        let staged = writer.finish_book().await.unwrap();
        let published = staged.prepare_publication(&store, &path("Story"), &[], true, &[]).unwrap().publish(&store, &[]).unwrap();
        assert!(published.published);
        assert_eq!(published.name, "Story");
        assert_eq!(std::fs::read(library.path().join("Story/Disc 1/02.mp3")).unwrap(), b"ending");
        assert_eq!(std::fs::read(library.path().join("Story/book.nfo")).unwrap(), b"Title: Story\n");
        assert_eq!(std::fs::read(library.path().join("Story/book.cue")).unwrap(), b"FILE \"Disc 1/01.mp3\" MP3\nTRACK 01 AUDIO\nTITLE \"Opening\"\nINDEX 01 00:00:00\n");
        assert_eq!(std::fs::read(library.path().join("Story/cover.jpg")).unwrap(), b"cover fixture");
        assert!(store.book_exists(&[path("Story")]).await.unwrap());
        let verified = store.verified_book_reader(vec![path("Story")], BookContent { checksums: vec![blake3::hash(&archive).into()], recordings: vec![] }).await.unwrap().unwrap();
        assert_eq!(verified.length, archive.len() as u64);
        assert_eq!(verified.byte_checksum, ContentHash::from(blake3::hash(&archive)));
        use futures_util::StreamExt as _;
        let result = verified.into_upload_stream().collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>, _>>().unwrap().concat();
        assert_eq!(result, archive);
    }

    #[tokio::test]
    async fn chunked_downloads_publish_the_verified_length_across_storage_checks() {
        let library = tempfile::tempdir().unwrap();
        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let bytes = (0..8 * 1024 * 1024 + 17).map(|index| (index % 251) as u8).collect::<Vec<_>>();

        let relative = path("chunked.epub");
        let mut writer = store.begin_book_write(&relative).unwrap();
        for chunk in bytes.chunks(64 * 1024) {
            writer.write_all(chunk).await.unwrap();
            writer.write_all(&[]).await.unwrap();
        }
        let staged = writer.finish_book().await.unwrap();
        assert_eq!(staged.size_bytes(), bytes.len() as u64);
        staged.prepare_publication(&store, &relative, &[], false, &[]).unwrap().publish(&store, &[]).unwrap();
        assert_eq!(std::fs::read(library.path().join("chunked.epub")).unwrap(), bytes);
    }

    #[tokio::test]
    async fn staged_download_checksum_is_independent_of_the_book_id() {
        let library = tempfile::tempdir().unwrap();
        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();

        let mut writer = store.begin_book_write(&path("book.epub")).unwrap();
        writer.write_all(b"different book").await.unwrap();
        let staged = writer.finish_book().await.unwrap();
        assert_eq!(staged.byte_checksum(), ContentHash::from(blake3::hash(b"different book")));
        assert_ne!(staged.byte_checksum(), ContentHash::from(blake3::hash(b"expected book")));
        assert!(!library.path().join("book.epub").exists());
    }

    #[tokio::test]
    async fn abandoned_downloads_remove_adjacent_temporary_files() {
        let library = tempfile::tempdir().unwrap();
        let store = AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();

        std::fs::write(library.path().join("book.epub"), b"existing user file").unwrap();
        for finish in [false, true] {
            let mut writer = store.begin_book_write(&path("/book.epub")).unwrap();
            writer.write_all(b"incomplete").await.unwrap();
            if finish {
                drop(writer.finish_book().await.unwrap());
            } else {
                drop(writer);
            }
            assert!(!std::fs::read_dir(library.path()).unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().contains(".part-")));
            assert_eq!(std::fs::read(library.path().join("book.epub")).unwrap(), b"existing user file");
        }
        assert!(!library.path().join(".bokheim/assets/book").exists());
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) mod browser;
#[cfg(target_arch = "wasm32")]
pub(crate) use browser as imp;

#[cfg(not(target_arch = "wasm32"))]
mod native_placement;
#[cfg(not(target_arch = "wasm32"))]
pub use native_placement::{PreparedBook, PreparedBookRemoval, PreparedRemoval};
