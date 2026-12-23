//! Native library-file access and adjacent transfer staging.

use crate::filesystem::rename_entry;
use crate::manifest::{self, Manifest};
use client_platform_native::filesystem::{parent_directory, persist_noclobber};
use client_platform_runtime::executor::{run_blocking, storage_cleanup};
#[cfg(not(target_arch = "wasm32"))]
use client_platform_runtime::filesystem as fs;
#[cfg(not(target_arch = "wasm32"))]
use client_platform_runtime::filesystem::temporary;
use client_platform_runtime::filesystem::File;
use content_address::{hash_file, BookId, ContentHash};
use std::io::{Error, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};
pub(crate) mod projection;

pub(crate) use super::AssetStoreError;
pub(crate) use book_access::BoxedBookReader;
pub(crate) use library_model::{BookContent, RelativeBookPath};
pub(crate) use std::path::{Path, PathBuf};
pub(crate) type RootFailure = Box<dyn FnOnce() + Send + 'static>;
#[derive(Clone)]
pub(crate) struct Handle {
    pub(crate) library_root: PathBuf,
    pub(crate) assets_root: PathBuf,
    pub(crate) storage_identity: String,
    pub(crate) enabled: Arc<AtomicBool>,
    pub(crate) root_failure: Arc<Mutex<Option<RootFailure>>>,
    pub(crate) root_access: Arc<RwLock<()>>,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Handle").field("root", &self.assets_root).finish_non_exhaustive()
    }
}

pub(crate) fn upload_stream(book: super::VerifiedBook) -> impl futures_util::Stream<Item = Result<Vec<u8>, Error>> + Send {
    futures_util::stream::try_unfold((book, 0u64), |(mut book, sent)| async move {
        client_platform_runtime::executor::run_blocking(move || {
            use std::io::Read as _;
            let mut chunk = vec![0_u8; 64 * 1024];
            let length = book.reader.read(&mut chunk)?;
            let sent = sent + length as u64;
            if sent > book.length || (length == 0 && sent != book.length) {
                return Err(Error::other("book length changed while streaming"));
            }
            chunk.truncate(length);
            Ok::<_, Error>((length != 0).then_some((chunk, (book, sent))))
        })
        .await
        .map_err(Error::other)?
    })
}

pub(crate) fn open(library_locator: &str, assets_root: &Path, identity: Option<String>) -> Result<Handle, AssetStoreError> {
    let library_root = PathBuf::from(library_locator);
    #[cfg(target_os = "android")]
    fs::recover_document_tree(&library_root)?;
    let identity = match identity {
        Some(identity) => identity,
        None => Manifest::open(&library_root)?.storage_identity,
    };
    fs::create_dir_all(assets_root.join("thumbnail"))?;
    let handle = Handle { library_root, assets_root: assets_root.to_owned(), storage_identity: identity, enabled: Arc::new(AtomicBool::new(true)), root_failure: Default::default(), root_access: Default::default() };
    Ok(handle)
}

pub(crate) fn root_available(handle: &Handle) -> bool {
    if !handle.enabled.load(Ordering::Acquire) {
        return false;
    }
    let available = manifest::read_current(&handle.library_root).is_ok_and(|manifest| manifest.storage_identity == handle.storage_identity);
    if !available {
        let callback = handle.root_failure.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(callback) = callback {
            callback();
        }
    }
    available
}

pub(crate) fn placement_path(handle: &Handle, relative: &RelativeBookPath) -> PathBuf {
    library_path(handle, relative.as_str())
}

/// A library folder path: "" for the root, "a/b" below it.
pub(crate) fn library_path(handle: &Handle, relative: &str) -> PathBuf {
    handle.library_root.join(relative.trim_start_matches('/'))
}

pub(crate) fn m4b_sidecar_cover(handle: &Handle, paths: &[RelativeBookPath]) -> Result<Option<Vec<u8>>, AssetStoreError> {
    use std::io::Read as _;
    for relative in paths {
        let path = placement_path(handle, relative);
        if !path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| extension.eq_ignore_ascii_case("m4b")) {
            continue;
        }
        if let Some(cover) = audiobook_folder::discover_m4b_cover(&path)? {
            let mut bytes = Vec::new();
            fs::open(cover.path)?.take(audiobook_archive::MAX_COVER_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > audiobook_archive::MAX_COVER_BYTES {
                return Err(AssetStoreError::other("M4B cover exceeds byte limit"));
            }
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

pub(crate) fn content_matches(path: &Path, content: &BookContent) -> Result<bool, AssetStoreError> {
    if fs::is_dir(path) {
        let tracks = audiobook_folder::discover(path)?;
        if tracks.is_empty() {
            return Ok(false);
        }
        if !content.recordings.is_empty() {
            let recording = audiobook_folder::folder_content_with_reader(path, &tracks, |path| fs::open(path))?;
            if content.recordings.contains(&recording.checksum.into()) {
                return Ok(true);
            }
        }
        return Ok(!content.checksums.is_empty() && content.checksums.contains(&audiobook_folder::folder_hash(path)?.into()));
    }
    Ok(content.checksums.contains(&hash_file(&mut fs::open(path)?)?))
}

// Hashing and copying happen before taking SQLite's writer. The final file
// action checks that verified paths have not changed while preparing the job.
pub(crate) struct VerifiedPath {
    pub(crate) path: PathBuf,
    pub(crate) directory: bool,
    pub(crate) length: u64,
    pub(crate) modified: std::time::SystemTime,
    revision: u64,
}

impl VerifiedPath {
    pub(crate) fn matching(path: PathBuf, content: &BookContent, metadata: fs::Metadata) -> Result<Option<Self>, AssetStoreError> {
        if metadata.file_type().is_symlink() || !(metadata.is_file() || metadata.is_dir()) {
            return Err(AssetStoreError::other("unsupported book placement"));
        }
        let revision = placement_revision(&path, metadata.is_dir())?;
        let verified = Self { path, directory: metadata.is_dir(), length: metadata.len(), modified: metadata.modified()?, revision };
        if !content_matches(&verified.path, content)? {
            return Ok(None);
        }
        verified.check_metadata()?;
        Ok(Some(verified))
    }

    pub(crate) fn check_metadata(&self) -> Result<(), AssetStoreError> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if metadata.is_dir() != self.directory || metadata.file_type().is_symlink() || metadata.len() != self.length || metadata.modified()? != self.modified || placement_revision(&self.path, self.directory)? != self.revision {
            return Err(AssetStoreError::other("book changed while preparing file work"));
        }
        Ok(())
    }
}

/// Uses the same revision observations as scanning, including track contents'
/// metadata and file identities. Unrepresentable file timestamps fall back
/// to a byte digest so otherwise readable placements remain usable.
fn placement_revision(path: &Path, directory: bool) -> Result<u64, AssetStoreError> {
    if directory {
        return crate::filesystem::audiobook_fingerprint(path);
    }
    match crate::filesystem::fingerprint(path) {
        Ok(revision) => Ok(revision),
        Err(error) if error.kind() == ErrorKind::InvalidData => {
            // A readable file can have a pre-epoch timestamp that the scanner's
            // fingerprint cannot encode. Retain identity/change verification
            // for publication retries by hashing bytes on this uncommon path.
            let mut revision = blake3::Hasher::new();
            for part in client_platform_native::file_fingerprint::file_identity(path)? {
                revision.update(&part.to_le_bytes());
            }
            revision.update_reader(&mut fs::open(path)?)?;
            let mut bytes = [0; 8];
            bytes.copy_from_slice(&revision.finalize().as_bytes()[..8]);
            Ok(u64::from_le_bytes(bytes))
        }
        Err(error) => Err(error),
    }
}

pub(crate) enum PreparedPlacement {
    Existing(VerifiedPath),
    Copied {
        temporary: temporary::TempPath,
        revision: u64,
    },
    CopiedFolder {
        output: temporary::TempDir,
        _root: OwnedRwLockReadGuard<()>,
    },
    /// A move whose source is also queued for removal: nothing else can need
    /// it, so relocate instead of copying.
    Renamed {
        source: VerifiedPath,
    },
}

impl PreparedPlacement {
    /// Downloads and replayed placements use the same short publication.
    pub(crate) fn publish_at(&mut self, destination: &Path) -> Result<(), AssetStoreError> {
        match self {
            Self::Existing(file) => file.check_metadata(),
            Self::Copied { temporary, revision, .. } => {
                if crate::filesystem::fingerprint(&*temporary)? != *revision {
                    return Err(AssetStoreError::other("prepared file changed before publication; retry"));
                }
                rename_entry(temporary, destination)?;
                temporary.disable_cleanup(true);
                sync_parent(destination)
            }
            Self::CopiedFolder { output, .. } => {
                rename_entry(output.path(), destination)?;
                sync_parent(destination)
            }
            Self::Renamed { source, .. } => {
                source.check_metadata()?;
                rename_entry(&source.path, destination)?;
                sync_parent(destination)?;
                sync_parent(&source.path)
            }
        }
    }
}

pub struct PreparedRemoval {
    source: Option<VerifiedPath>,
    root: Arc<RwLock<()>>,
}

impl PreparedRemoval {
    pub fn publish(self) -> Result<(), AssetStoreError> {
        let Some(source) = self.source else { return Ok(()) };
        match source.check_metadata() {
            Ok(()) => discard_entry(&source.path, self.root),
            // A preceding placement may have moved this obsolete source.
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

pub(crate) fn prepare_removal(handle: &Handle, content: &BookContent, relative: &RelativeBookPath) -> Result<PreparedRemoval, AssetStoreError> {
    let path = placement_path(handle, relative);
    let source = match fs::symlink_metadata(&path).and_then(|metadata| VerifiedPath::matching(path, content, metadata)) {
        Ok(source) => source,
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok(PreparedRemoval { source, root: handle.root_access.clone() })
}

/// Detach the entry while admitted. Its bytes are already disposable, so use
/// the same locked staging format and abandoned-copy recovery as imports.
pub(crate) fn discard_entry(path: &Path, root: Arc<RwLock<()>>) -> Result<(), AssetStoreError> {
    discard_into(path, root, |destination| rename_entry(path, destination))
}

/// Dispose of detached entries through one locked staging and recovery path.
pub(crate) fn discard_into(path: &Path, root: Arc<RwLock<()>>, detach: impl FnOnce(&Path) -> Result<(), AssetStoreError>) -> Result<(), AssetStoreError> {
    let root = root.try_read_owned().map_err(|_| AssetStoreError::other("library folder is closing"))?;
    let staging = crate::filesystem::CopyStaging::new(path, parent_directory(path)?)?;
    let result = detach(&staging.path).and_then(|_| sync_parent(path));
    storage_cleanup(move || {
        let _root = root;
        drop(staging);
    });
    result
}

pub(crate) fn sync_parent(path: &Path) -> Result<(), AssetStoreError> {
    #[cfg(unix)]
    {
        let parent = path.parent().ok_or_else(|| AssetStoreError::other("asset has no parent"))?;
        client_platform_native::filesystem::sync_directory(parent).map_err(|error| AssetStoreError::other(Error::new(error.kind(), format!("could not sync changes to library folder '{}': {error}", parent.display()))))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(target_os = "android")]
pub(crate) fn open_playback_file(handle: &Handle, relative_path: &RelativeBookPath) -> Result<Option<File>, AssetStoreError> {
    if !handle.enabled.load(Ordering::Acquire) {
        return Ok(None);
    }
    let path = placement_path(handle, relative_path);
    match fs::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn open_audiobook_track(handle: &Handle, folder: &RelativeBookPath, logical_name: &str) -> Result<Option<BoxedBookReader>, AssetStoreError> {
    if !handle.enabled.load(Ordering::Acquire) {
        return Ok(None);
    }
    let folder = placement_path(handle, folder);
    if !fs::try_exists(&folder)? {
        root_available(handle);
        return Ok(None);
    }
    open_file_reader(&audiobook_folder::resolve_track_path(&folder, logical_name)?)
}

pub(crate) fn open_book_at_path(handle: &Handle, relative_path: &RelativeBookPath) -> Result<Option<BoxedBookReader>, AssetStoreError> {
    if !handle.enabled.load(Ordering::Acquire) {
        return Ok(None);
    }
    let path = placement_path(handle, relative_path);
    if fs::is_dir(&path) {
        let tracks = audiobook_folder::discover(&path)?;
        if tracks.is_empty() {
            return Ok(None);
        }
        let archive = audiobook_folder::folder_archive_reader(&path, &tracks, |path| fs::open(path))?;
        return Ok(Some(Box::new(archive)));
    }
    let result = open_file_reader(&path);
    if !matches!(&result, Ok(Some(_))) {
        root_available(handle);
    }
    result
}

fn open_file_reader(path: &Path) -> Result<Option<BoxedBookReader>, AssetStoreError> {
    match fs::open(path) {
        Ok(file) => Ok(Some(Box::new(file))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) async fn read_thumbnail(handle: &Handle, book: BookId) -> Result<Option<Vec<u8>>, AssetStoreError> {
    let handle = handle.clone();
    run_blocking(move || {
        if !handle.enabled.load(Ordering::Acquire) {
            return Ok(None);
        }
        match fs::read(thumbnail_path(&handle, book)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(AssetStoreError::other)?
}

pub(crate) async fn write_thumbnail(handle: &Handle, book: BookId, bytes: Vec<u8>, replace_existing: bool) -> Result<(), AssetStoreError> {
    let handle = handle.clone();
    run_blocking(move || {
        use std::io::Write as _;
        if !handle.enabled.load(Ordering::Acquire) {
            return Err(AssetStoreError::other("library folder is unavailable"));
        }
        let destination = thumbnail_path(&handle, book);
        let mut file = temporary::Builder::new().prefix(".bokheim-thumbnail.part-").tempfile_in(parent_directory(&destination)?)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        if !handle.enabled.load(Ordering::Acquire) {
            return Err(AssetStoreError::other("library storage closed while caching cover"));
        }
        let file = file.into_temp_path();
        let published = if replace_existing { file.persist(&destination) } else { persist_noclobber(file, &destination) };
        match published {
            Ok(_) => sync_parent(&destination),
            Err(error) if !replace_existing && error.error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.error),
        }
    })
    .await
    .map_err(AssetStoreError::other)?
}

pub(crate) fn thumbnail_exists(handle: &Handle, book: BookId) -> Result<bool, AssetStoreError> {
    Ok(handle.enabled.load(Ordering::Acquire) && fs::is_file(thumbnail_path(handle, book)))
}

fn thumbnail_path(handle: &Handle, book: BookId) -> PathBuf {
    handle.assets_root.join("thumbnail").join(book.to_string())
}

#[cfg(test)]
mod storage_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn missing_files_report_root_loss_once_and_leave_healthy_roots_alone() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let library = tempfile::tempdir().unwrap();
        let store = super::super::AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let failures = Arc::new(AtomicUsize::new(0));
        let reported = failures.clone();
        store.on_root_unavailable(move || {
            reported.fetch_add(1, Ordering::Relaxed);
        });
        let hash = BookId::from_initial_content((blake3::hash(b"missing book")).into());
        let paths = [RelativeBookPath::parse("book.epub").unwrap()];

        assert!(!store.book_exists(&paths).await.unwrap());
        assert!(store.read_thumbnail(&hash).await.unwrap().is_none());
        assert_eq!(failures.load(Ordering::Relaxed), 0, "missing individual files must not trigger root recovery");

        std::fs::remove_file(library.path().join(manifest::FILENAME)).unwrap();
        assert!(!store.book_exists(&paths).await.unwrap());
        assert_eq!(failures.load(Ordering::Relaxed), 1);
        assert!(!store.root_available());
        assert!(!store.book_exists(&paths).await.unwrap());
        assert_eq!(failures.load(Ordering::Relaxed), 1, "the unavailable store must not flood the recovery queue");
    }

    #[tokio::test]
    async fn a_returning_mount_reports_its_changed_identity_even_when_the_book_exists() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let library = tempfile::tempdir().unwrap();
        let store = super::super::AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let failures = Arc::new(AtomicUsize::new(0));
        let reported = failures.clone();
        store.on_root_unavailable(move || {
            reported.fetch_add(1, Ordering::Relaxed);
        });

        let paths = [RelativeBookPath::parse("book.epub").unwrap()];
        std::fs::write(library.path().join("book.epub"), b"book").unwrap();
        assert!(store.book_exists(&paths).await.unwrap());
        assert_eq!(failures.load(Ordering::Relaxed), 0);
        Manifest { storage_identity: "returned mount".into(), ..manifest::read_current(library.path()).unwrap() }.write(library.path()).unwrap();
        assert!(!store.book_exists(&paths).await.unwrap());
        assert_eq!(failures.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn dropping_download_writer_removes_its_temporary_file() {
        let library = tempfile::tempdir().unwrap();
        let store = super::super::AssetStore::open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let destination = library.path().join("book.epub");
        std::fs::write(&destination, b"existing book").unwrap();

        let path = RelativeBookPath::parse("book.epub").unwrap();
        let writer = store.begin_book_write(&path).unwrap();
        assert_eq!(std::fs::read_dir(library.path()).unwrap().count(), 4);
        drop(writer);
        assert_eq!(std::fs::read(&destination).unwrap(), b"existing book");
        assert_eq!(std::fs::read_dir(library.path()).unwrap().count(), 3);
    }

    #[test]
    fn admitted_thumbnail_write_finishes_after_cancellation() {
        let library = tempfile::tempdir().unwrap();
        let handle = open(library.path().to_str().unwrap(), &library.path().join(".bokheim/private-assets"), None).unwrap();
        let hash = BookId::from_initial_content(blake3::hash(b"thumbnail owner").into());
        let destination = thumbnail_path(&handle, hash);
        std::fs::write(&destination, b"original cover").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let mut pending = Box::pin(write_thumbnail(&handle, hash, b"replacement cover".to_vec(), true));
            let _ = futures_util::poll!(pending.as_mut());
            drop(pending);
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if std::fs::read(&destination).unwrap() == b"replacement cover" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
        });
        assert_eq!(std::fs::read(&destination).unwrap(), b"replacement cover");
    }
}

#[cfg(test)]
mod prepared_file_tests {
    use super::*;

    #[test]
    fn prepared_removal_preserves_a_file_changed_before_publish() {
        let root = tempfile::tempdir().unwrap();
        let handle = open(root.path().to_str().unwrap(), &root.path().join(".bokheim/private-assets"), None).unwrap();
        let path = root.path().join("book.epub");
        std::fs::write(&path, b"original").unwrap();
        let hash = BookId::from_initial_content((blake3::hash(b"original")).into());
        let prepared = prepare_removal(&handle, &BookContent { checksums: vec![blake3::hash(b"original").into()], recordings: vec![] }, &RelativeBookPath::parse("/book.epub").unwrap()).unwrap();
        std::fs::write(&path, b"externally changed book").unwrap();
        assert!(prepared.publish().is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"externally changed book");
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[tokio::test]
    async fn imported_and_renamed_m4b_uses_current_byte_identity() {
        let directory = tempfile::tempdir().unwrap();
        let store = super::super::AssetStore::open(directory.path().to_str().unwrap(), &directory.path().join(".bokheim/private-assets"), None).unwrap();
        let path = directory.path().join("book.m4b");
        std::fs::write(&path, include_bytes!("../../../tests/fixtures/embedded-cover.m4b")).unwrap();
        let original_identity = BookId::from_initial_content((hash_file(&mut File::open(&path).unwrap()).unwrap()).into());
        // A non-audio MP4 edit changes identity because all file bytes are hashed.
        use std::io::Write as _;
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"\0\0\0\x0cfreedata").unwrap();
        assert!(!content_matches(&path, &BookContent { checksums: vec![ContentHash::try_from(original_identity.as_bytes()).unwrap()], recordings: vec![] }).unwrap());
        let identity = BookId::from_initial_content((hash_file(&mut File::open(&path).unwrap()).unwrap()).into());
        let content = BookContent { checksums: vec![hash_file(&mut File::open(&path).unwrap()).unwrap()], recordings: vec![] };
        assert!(content_matches(&path, &content).unwrap());
        let copied = store.stage_book(RelativeBookPath::parse("copy.m4b").unwrap(), Box::new(File::open(&path).unwrap())).await.unwrap();
        assert!(content_matches(copied.path(), &content).unwrap());
        // Renaming preserves bytes and therefore preserves identity.
        let renamed = directory.path().join("extensionless");
        std::fs::rename(path, &renamed).unwrap();
        assert!(content_matches(&renamed, &content).unwrap());
        assert!(!content_matches(&renamed, &BookContent::default()).unwrap());
    }
}
