//! Filesystem-only inventory discovery.
//!
//! The session supplies an immutable database snapshot. Inspection retries
//! unstable files locally; the session owns scan scheduling and commits.

pub use crate::discovery::is_audiobook_folder;
use crate::discovery::{audiobook_member, audiobook_tracks, next_book_entry};
use crate::ingestion::fingerprint as book_fingerprint;
use crate::ingestion::{VerifiedBook, verify_audiobook_folder, verify_file};
use futures_util::future::join_all;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use book_model::BookFormat;
use cpu_contract::CpuHost;
use library_database::{BookInspectionPlan, BookObservation, BookRegistration, CreatedDirectory, FilesystemScan, ScanFileObservation, ScanKnownBook, ScanSnapshot};
use library_model::{DirId, PublishedStagedBook, ROOT_DIR_ID};

pub const PUBLISH_BATCH_SIZE: usize = 32;

/// Placement lookup for the immutable book inventory captured at scan startup.
/// Batch publication updates the snapshot's write guards, not its book inventory.
pub struct ScanBookIndex {
    by_placement: Vec<usize>,
}

impl ScanBookIndex {
    pub fn unchanged(&self, snapshot: &ScanSnapshot, file: &ScanFileObservation) -> bool {
        self.get(snapshot, file.directory, &file.name).is_some_and(|book| book.fingerprint == file.fingerprint)
    }

    /// Full scans can skip verified placements with complete saved metadata.
    pub fn needs_verification(&self, snapshot: &ScanSnapshot, file: &ScanFileObservation) -> bool {
        let format = if file.directory_entry { Some(BookFormat::Mp3Folder) } else { BookFormat::from_file_name(&file.name) };
        !self.get(snapshot, file.directory, &file.name).is_some_and(|book| book.fingerprint == file.fingerprint && format.is_some() && book.metadata_format == format)
    }

    pub fn new(snapshot: &ScanSnapshot) -> Self {
        let books = &snapshot.books;
        let mut by_placement: Vec<_> = (0..books.len()).collect();
        by_placement.sort_unstable_by(|&left, &right| (books[left].directory, books[left].name.as_str(), left).cmp(&(books[right].directory, books[right].name.as_str(), right)));
        Self { by_placement }
    }

    fn get<'a>(&self, snapshot: &'a ScanSnapshot, directory: DirId, name: &str) -> Option<&'a ScanKnownBook> {
        let end = self.by_placement.partition_point(|&index| {
            let book = &snapshot.books[index];
            (book.directory, book.name.as_str()) <= (directory, name)
        });
        // Keep the last inventory entry for duplicate placements, as the old
        // HashMap insertion order did.
        let index = *self.by_placement.get(end.checked_sub(1)?)?;
        let book = &snapshot.books[index];
        (book.directory == directory && book.name == name).then_some(book)
    }
}

fn excluded(snapshot: &ScanSnapshot, path: &Path) -> bool {
    snapshot.excluded_paths.iter().any(|excluded| {
        let excluded = Path::new(excluded);
        path == excluded || path.starts_with(excluded)
    })
}

fn excluded_audiobook_member(folder: &Path, excluded_paths: &[String]) -> bool {
    excluded_paths.iter().any(|excluded| {
        let excluded = Path::new(excluded);
        let Ok(relative) = excluded.strip_prefix(folder) else { return false };
        let Some(first) = relative.components().next() else { return true };
        let name = first.as_os_str().to_string_lossy();
        if audiobook_folder::is_disc_folder_name(&name) {
            return true;
        }
        if relative.components().count() != 1 {
            return false;
        }
        audiobook_member(Path::new(&*name))
    })
}

// Database paths use forward slashes on every platform. Join native components
// rather than replacing characters that could be part of a Unix filename.
fn portable_relative_path(path: &Path) -> Option<String> {
    Some(path.iter().map(OsStr::to_str).collect::<Option<Vec<_>>>()?.join("/"))
}

/// Walk `root` and return directory/file observations. Marker creation is
/// physical filesystem work; all inventory decisions are deferred to the caller.
pub fn discover(root: impl Into<PathBuf>, snapshot: &ScanSnapshot) -> FilesystemScan {
    discover_paths(root, snapshot, &[])
}

/// Discover only selected library-relative paths and their directory ancestors.
/// Empty selection performs a complete scan. Explicit selection may reimport
/// tombstoned bytes, while automatic discovery continues to respect Trash.
pub fn discover_paths(root: impl Into<PathBuf>, snapshot: &ScanSnapshot, paths: &[PathBuf]) -> FilesystemScan {
    let root = root.into();
    let importing = !paths.is_empty();
    let known = snapshot.directories.iter().map(|directory| (directory.id, directory)).collect::<HashMap<_, _>>();
    let tombstoned = snapshot.tombstoned_files.iter().map(|(directory, name)| (*directory, name.as_str())).collect::<HashSet<_>>();
    let mut result = FilesystemScan { readable: true, ..FilesystemScan::default() };
    let mut walk = library_files::filesystem::walk(&root);
    let mut parents = vec![ROOT_DIR_ID];
    let mut seen = HashSet::from([ROOT_DIR_ID]);

    while let Some(entry) = next_book_entry(&mut walk) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                log::warn!("scanner skipped unreadable filesystem entry: {error}");
                result.readable = false;
                continue;
            }
        };
        let relative = match entry.path().strip_prefix(&root) {
            Ok(path) => path,
            Err(_) => {
                result.readable = false;
                if entry.is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            }
        };
        if importing && !paths.iter().any(|path| relative.starts_with(path) || path.starts_with(relative)) {
            if entry.is_dir() {
                walk.skip_current_dir();
            }
            continue;
        }
        if excluded(snapshot, relative) {
            if entry.is_dir() {
                walk.skip_current_dir();
            }
            continue;
        }
        let Some(relative_path) = portable_relative_path(relative) else {
            result.readable = false;
            if entry.is_dir() {
                walk.skip_current_dir();
            }
            continue;
        };
        while parents.len() > entry.depth() {
            parents.pop();
        }
        let Some(parent_id) = parents.last().copied() else {
            result.readable = false;
            continue;
        };
        // Soft removal retains the bytes on disk. Respect the saved placement
        // tombstone so a later scan cannot import the book back out of Trash.
        // Skip audiobook folders before walking their tracks as well.
        if !importing && entry.file_name().to_str().is_some_and(|name| tombstoned.contains(&(parent_id, name))) {
            if entry.is_dir() {
                walk.skip_current_dir();
            }
            continue;
        }
        if entry.is_dir() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                result.readable = false;
                walk.skip_current_dir();
                continue;
            };
            let marker = entry.path().join(".biblos_uuid");
            let marker_contents = library_files::filesystem::read_to_string(&marker);
            if !importing && marker_contents.as_ref().ok().and_then(|marker| DirId::parse_str(marker.trim()).ok()).is_some_and(|id| known.get(&id).is_some_and(|known| known.deleted)) {
                walk.skip_current_dir();
                continue;
            }
            let mut inventory = match walk.directory_inventory(entry.path()) {
                Ok(inventory) => inventory,
                Err(error) => {
                    log::warn!("scanner could not list folder {}: {error}", entry.path().display());
                    result.readable = false;
                    walk.skip_current_dir();
                    continue;
                }
            };
            let selected = !importing || paths.iter().any(|path| relative.starts_with(path));
            match if selected { audiobook_tracks(&mut inventory, &root, |path| excluded(snapshot, path)) } else { Ok(None) } {
                Ok(Some(_)) if excluded_audiobook_member(relative, &snapshot.excluded_paths) => {
                    walk.reuse_inventory(inventory);
                    walk.skip_current_dir();
                    continue;
                }
                Ok(Some(tracks)) => {
                    match library_files::filesystem::audiobook_inventory_fingerprint(&mut inventory, &tracks).and_then(|fingerprint| Ok((fingerprint, inventory.physical_size_bytes()?))) {
                        Ok((fingerprint, size)) => result.files.push(ScanFileObservation { copied_content: None, directory_entry: true, physical_size_bytes: Some(size), directory: parent_id, name, path: relative_path, fingerprint }),
                        Err(_) => result.readable = false,
                    }
                    walk.reuse_inventory(inventory);
                    walk.skip_current_dir();
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    log::warn!("scanner could not inspect audiobook folder {}: {error}", entry.path().display());
                    result.readable = false;
                    walk.reuse_inventory(inventory);
                    walk.skip_current_dir();
                    continue;
                }
            }
            walk.reuse_inventory(inventory);
            let marker_id = match marker_contents {
                Ok(marker) => match DirId::parse_str(marker.trim()) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        result.readable = false;
                        walk.skip_current_dir();
                        continue;
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => {
                    result.readable = false;
                    walk.skip_current_dir();
                    continue;
                }
            };
            let mut id = marker_id.unwrap_or_else(DirId::new_v4);
            if known.get(&id).is_some_and(|known| known.deleted || (importing && known.path.as_deref().is_none_or(|path| path.trim_matches('/') != relative_path.trim_matches('/')))) {
                if !importing {
                    walk.skip_current_dir();
                    continue;
                }
                id = DirId::new_v4();
            }
            if seen.contains(&id) {
                id = DirId::new_v4();
            }
            if marker_id != Some(id) && library_files::filesystem::write(&marker, id.to_string()).is_err() {
                result.readable = false;
                walk.skip_current_dir();
                continue;
            }
            seen.insert(id);
            result.directories.push(CreatedDirectory { id, parent_id, name, relative_path });
            parents.push(id);
        } else {
            let Some(name) = entry.file_name().to_str() else {
                result.readable = false;
                continue;
            };
            match book_fingerprint(entry.path()) {
                Ok(fingerprint) => result.files.push(ScanFileObservation { copied_content: None, directory_entry: false, physical_size_bytes: entry.length(), directory: parent_id, name: name.to_owned(), path: relative_path, fingerprint }),
                Err(_) => result.readable = false,
            }
        }
    }
    result
}

fn retryable(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// Verify candidate bytes before the session resolves their identities in a batch.
async fn verify_files(root: impl Into<PathBuf>, files: &[ScanFileObservation], snapshot: &ScanSnapshot, known: &ScanBookIndex) -> (Vec<(ScanFileObservation, VerifiedBook)>, Vec<(String, std::io::Error)>) {
    let root = root.into();
    let mut failures = Vec::new();
    let mut result = Vec::new();
    let verifications = files.iter().map(|file| {
        let path = root.join(&file.path);
        let root = root.clone();
        async move {
            for attempt in 0..3 {
                let result = if file.directory_entry {
                    if excluded_audiobook_member(path.strip_prefix(&root).unwrap_or(&path), &snapshot.excluded_paths) {
                        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "audiobook contains a temporarily excluded file"))
                    } else {
                        verify_audiobook_folder(path.clone(), file.name.clone()).await
                    }
                } else {
                    verify_file(path.clone(), file.name.clone(), file.copied_content).await
                };
                match result {
                    Ok(mut book) => {
                        book.observation.known = known.get(snapshot, file.directory, &file.name).filter(|known| known.fingerprint == book.fingerprint).map(|known| known.book_id);
                        return Ok((file.clone(), book));
                    }
                    Err(error) if attempt == 2 || !retryable(&error) => return Err((file.path.clone(), error)),
                    Err(_) => client_platform_runtime::executor::sleep(std::time::Duration::from_millis(100)).await.map_err(|error| (file.path.clone(), std::io::Error::other(error)))?,
                }
            }
            unreachable!("verification attempts return a result")
        }
    });
    for verification in join_all(verifications).await {
        match verification {
            Ok(book) => result.push(book),
            Err((path, error)) => {
                log::warn!("could not verify {path}: {error}");
                failures.push((path, error));
            }
        }
    }
    (result, failures)
}

/// Verify files, look up their shared facts, then inspect only missing metadata.
pub async fn inspect_files<E, F>(
    root: impl Into<PathBuf>, files: &[ScanFileObservation], snapshot: &ScanSnapshot, known: &ScanBookIndex, host: &Arc<dyn CpuHost>, lookup: impl FnOnce(Vec<BookObservation>) -> F,
) -> Result<(Vec<BookRegistration>, Vec<(String, std::io::Error)>), E>
where
    F: std::future::Future<Output = Result<Vec<BookInspectionPlan>, E>>,
{
    let (verified, mut failures) = verify_files(root, files, snapshot, known).await;
    let observations = verified.iter().map(|(_, book)| book.observation).collect::<Vec<_>>();
    let plans = if observations.is_empty() { Vec::new() } else { lookup(observations).await? };
    assert_eq!(verified.len(), plans.len(), "one inspection plan is required per verified book");
    let mut result = Vec::new();
    let inspections = verified.into_iter().zip(plans).map(|((file, verified), plan)| async move {
        let observation = verified.observation;
        let book_id = plan.book_id;
        let size_bytes = verified.size_bytes;
        let published = PublishedStagedBook {
            physical_size_bytes: if file.directory_entry { file.physical_size_bytes } else { Some(size_bytes) },
            name: file.name,
            relative_path: file.path.clone(),
            published: true,
            fingerprint: Some(verified.fingerprint),
        };
        let inspection = verified.inspect(&**host, plan).await.map_err(|error| (file.path.clone(), error))?;
        let metadata = client_platform_runtime::executor::run_blocking(move || {
            inspection.map(|inspection| library_database::prepare_book_addition(&book_id, observation.format, inspection)).transpose()
        })
        .await
        .map_err(|error| (file.path.clone(), std::io::Error::other(error)))?
        .map_err(|error| (file.path.clone(), std::io::Error::other(error)))?;
        Ok(BookRegistration { source_identity: observation.source_identity, content: observation.content, parent_id: file.directory, format: observation.format, book_id, size_bytes, metadata, published })
    });
    for inspection in join_all(inspections).await {
        match inspection {
            Ok(book) => result.push(book),
            Err((path, error)) => {
                log::warn!("could not inspect {path}: {error}");
                failures.push((path, error));
            }
        }
    }
    Ok((result, failures))
}

#[cfg(test)]
mod tests {
    use super::*;
    use content_address::BookId;
    use library_model::ObservedBookContent;
    /// Inspection dispatch is unreachable here: fixtures exercise selection and
    /// failure plumbing with the book file absent, so hashing fails first.
    struct FailingHost;
    impl cpu_contract::CpuHost for FailingHost {
        fn book(&self, _task: cpu_contract::BookTask, _reader: cpu_contract::BoxedCpuReader) -> client_platform_runtime::executor::BoxedBackendFuture<'_, Result<cpu_contract::CpuResponse, cpu_contract::CpuError>> {
            Box::pin(async { Err("no CPU host in scanner tests".into()) })
        }
        fn request(&self, _request: cpu_contract::CpuRequest) -> client_platform_runtime::executor::BoxedBackendFuture<'_, Result<cpu_contract::CpuResponse, cpu_contract::CpuError>> {
            Box::pin(async { Err("no CPU host in scanner tests".into()) })
        }
    }
    fn host() -> Arc<dyn cpu_contract::CpuHost> {
        Arc::new(FailingHost)
    }

    #[tokio::test]
    async fn trashed_books_stay_trashed_after_reopening_and_scanning() {
        use book_inspection::InspectedBook;
        use book_model::{BookDetails, BookRecord};
        use library_database::{Database, ScanApplyResult};

        for format in [BookFormat::Epub, BookFormat::Mp3Folder] {
            for remove_last_placement in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let name = if format == BookFormat::Epub { "book.epub" } else { "Story" };
                let path = root.path().join(name);
                if format == BookFormat::Mp3Folder {
                    std::fs::create_dir(&path).unwrap();
                    std::fs::write(path.join("01.mp3"), b"audio").unwrap();
                } else {
                    std::fs::write(&path, b"book").unwrap();
                }
                let database_path = root.path().join(".library.db");
                let db = Database::open(&database_path).unwrap();
                db.initialize_library().unwrap();
                let mut snapshot = db.scan_snapshot().unwrap();
                let discovery = discover(root.path(), &snapshot);
                let fingerprint = discovery.files[0].fingerprint;
                let hash = BookId::from_initial_content((blake3::hash(b"book")).into());
                let book = library_database::BookRegistration {
                    source_identity: None,
                    content: ObservedBookContent::File(blake3::hash(b"book").into()),
                    parent_id: ROOT_DIR_ID,
                    format,
                    published: library_model::PublishedStagedBook { physical_size_bytes: None, name: name.into(), relative_path: name.into(), fingerprint: Some(fingerprint), published: true },
                    book_id: hash,
                    size_bytes: 4,
                    metadata: Some(
                        library_database::prepare_book_addition(
                            &hash,
                            format,
                            InspectedBook {
                                metadata: BookRecord { metadata: BookDetails { title: "Story".into(), subtitle: None, contributors: vec![], book: Default::default() }, description: String::new() },
                                toc: vec![],
                                audiobook: None,
                                pdf: None,
                            },
                        )
                        .unwrap(),
                    ),
                };
                let inspected = vec![book];
                let readable = discovery.readable;
                assert_eq!(db.apply_filesystem_observations(&mut snapshot, &discovery, inspected, false, false, None).unwrap().result, ScanApplyResult::Applied);
                assert_eq!(db.finish_filesystem_scan(&mut snapshot, &discovery, readable, &Default::default()).unwrap(), ScanApplyResult::Applied);
                let hash = db.resolve_scanned_content(content_address::ContentHash::from(blake3::hash(b"book")), None).unwrap();
                if remove_last_placement {
                    assert!(db.remove_book_placement(&hash, &ROOT_DIR_ID).unwrap());
                } else {
                    db.trash_book(&hash).unwrap();
                }
                drop(db);

                let reopened = Database::open(&database_path).unwrap();
                reopened.initialize_library().unwrap();
                let mut snapshot = reopened.scan_snapshot().unwrap();
                assert_eq!(snapshot.tombstoned_files, [(ROOT_DIR_ID, name.into())]);
                let discovery = discover(root.path(), &snapshot);
                assert!(discovery.readable);
                assert!(discovery.files.is_empty(), "retained files must not be reimported");
                let (inspected, failures) = inspect_files(root.path(), &discovery.files, &snapshot, &ScanBookIndex::new(&snapshot), &host(), async |observations| {
                    let database = library_database::Database::open(":memory:")?;
                    database.initialize_library()?;
                    database.plan_book_inspections(&observations)
                })
                .await
                .unwrap();
                assert!(failures.is_empty());
                let readable = discovery.readable;
                assert_eq!(reopened.apply_filesystem_observations(&mut snapshot, &discovery, inspected, false, false, None).unwrap().result, ScanApplyResult::Applied);
                assert_eq!(reopened.finish_filesystem_scan(&mut snapshot, &discovery, readable, &Default::default()).unwrap(), ScanApplyResult::Applied);
                assert_eq!(reopened.library_trash().unwrap().books[0].book_id, hash);
                assert!(path.exists(), "Trash must retain the physical book");

                reopened.restore_book(&hash).unwrap();
                let snapshot = reopened.scan_snapshot().unwrap();
                assert!(snapshot.tombstoned_files.is_empty(), "explicit restore clears the scan tombstone");
                assert!(reopened.library_trash().unwrap().books.is_empty());
            }
        }
    }

    #[test]
    fn removed_placements_do_not_hide_books_in_other_directories() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("Removed")).unwrap();
        std::fs::create_dir(root.path().join("Live")).unwrap();
        for name in ["book.epub", "Removed/book.epub", "Live/book.epub"] {
            std::fs::write(root.path().join(name), b"book").unwrap();
        }
        let mut snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec![], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let initial = discover(root.path(), &snapshot);
        let removed = initial.directories.iter().find(|directory| directory.name == "Removed").unwrap().id;
        snapshot.tombstoned_files = vec![(ROOT_DIR_ID, "book.epub".into()), (removed, "book.epub".into())];
        let scan = discover(root.path(), &snapshot);
        assert!(scan.readable);
        assert_eq!(scan.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["Live/book.epub"]);
        assert_eq!(scan.directories.len(), 2);
    }

    #[test]
    fn nested_books_and_audiobooks_use_portable_observation_paths() {
        let root = tempfile::tempdir().unwrap();
        let shelf = root.path().join("Shelf");
        let nested = shelf.join("Nested");
        let audiobook = shelf.join("Story");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&audiobook).unwrap();
        std::fs::write(nested.join("book.epub"), b"book").unwrap();
        std::fs::write(audiobook.join("01.mp3"), b"audio").unwrap();
        let snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec![], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let found = discover(root.path(), &snapshot);
        assert!(found.readable);
        let mut files = found.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>();
        files.sort_unstable();
        assert_eq!(files, ["Shelf/Nested/book.epub", "Shelf/Story"]);
        let mut directories = found.directories.iter().map(|directory| directory.relative_path.as_str()).collect::<Vec<_>>();
        directories.sort_unstable();
        assert_eq!(directories, ["Shelf", "Shelf/Nested"]);
        for path in files.into_iter().chain(directories) {
            assert!(root.path().join(path).exists(), "portable path must still open its native entry: {path}");
        }
    }

    #[test]
    fn staged_copies_are_invisible_until_published() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join(".bokheim-copy-abandoned");
        std::fs::create_dir_all(staging.join("contents/Nested")).unwrap();
        std::fs::write(staging.join("contents/Nested/book.epub"), b"partial copy").unwrap();
        let snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec![], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let found = discover(root.path(), &snapshot);
        assert!(found.readable);
        assert!(found.files.is_empty());
        assert!(found.directories.is_empty());
        assert!(!staging.join("contents/.biblos_uuid").exists());

        std::fs::write(staging.join("contents/Nested/book.epub"), b"complete copy").unwrap();
        std::fs::rename(staging.join("contents"), root.path().join("Books")).unwrap();
        let found = discover(root.path(), &snapshot);
        assert!(found.readable);
        assert_eq!(found.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["Books/Nested/book.epub"]);
        assert!(found.directories.iter().all(|directory| !directory.relative_path.starts_with('.')));
    }

    #[test]
    fn regular_scan_groups_mp3_tracks_as_one_book() {
        let root = tempfile::tempdir().unwrap();
        let book = root.path().join("Story");
        std::fs::create_dir_all(book.join("Disc 1")).unwrap();
        std::fs::write(book.join("Disc 1/01 Opening.mp3"), b"first").unwrap();
        std::fs::write(book.join("Disc 1/02 Ending.mp3"), b"last").unwrap();
        std::fs::write(book.join("book.nfo"), b"Title: Original\n").unwrap();
        let snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec![], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let first = discover(root.path(), &snapshot);
        assert!(first.readable);
        assert!(first.directories.is_empty());
        assert_eq!(first.files.len(), 1);
        assert_eq!(first.files[0].name, "Story");
        assert_eq!(first.files[0].path, "Story");
        let old_fingerprint = first.files[0].fingerprint;
        std::fs::write(book.join("book.nfo"), b"Title: Changed Story\n").unwrap();
        let nfo_changed = discover(root.path(), &snapshot);
        assert_ne!(nfo_changed.files[0].fingerprint, old_fingerprint);
        std::fs::write(book.join("book.cue"), b"FILE \"Disc 1/01 Opening.mp3\" MP3\n").unwrap();
        let cue_changed = discover(root.path(), &snapshot);
        assert_ne!(cue_changed.files[0].fingerprint, nfo_changed.files[0].fingerprint);
        std::fs::write(book.join("cover.jpg"), b"image").unwrap();
        let cover_changed = discover(root.path(), &snapshot);
        assert_ne!(cover_changed.files[0].fingerprint, cue_changed.files[0].fingerprint);
        std::fs::write(book.join("Disc 1/03 Epilogue.mp3"), b"more").unwrap();
        let changed = discover(root.path(), &snapshot);
        assert_ne!(changed.files[0].fingerprint, cover_changed.files[0].fingerprint);
        assert_eq!(changed.files.len(), 1);
    }

    #[test]
    fn loose_mp3_in_parent_does_not_hide_nested_books() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("Author");
        std::fs::create_dir_all(parent.join("Series/Book")).unwrap();
        std::fs::write(parent.join("loose.mp3"), b"audio").unwrap();
        std::fs::write(parent.join("Series/Book/01.mp3"), b"chapter").unwrap();
        let snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec![], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let found = discover(root.path(), &snapshot);
        assert!(found.readable);
        assert_eq!(found.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["Author/Series/Book"]);
        assert!(found.directories.iter().any(|directory| directory.relative_path == "Author"));
    }

    #[test]
    fn excluded_nested_book_does_not_prevent_mp3_folder_grouping() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Story");
        std::fs::create_dir_all(folder.join("Excluded/Other Book")).unwrap();
        std::fs::write(folder.join("01.mp3"), b"chapter").unwrap();
        std::fs::write(folder.join("Excluded/Other Book/01.mp3"), b"other chapter").unwrap();
        let snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec!["Story/Excluded".into()], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let found = discover(root.path(), &snapshot);
        assert!(found.readable);
        assert_eq!(found.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["Story"]);
    }

    #[test]
    fn excluded_track_in_mixed_directory_keeps_nested_book_visible() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Story");
        std::fs::create_dir_all(folder.join("Other")).unwrap();
        std::fs::write(folder.join("01.mp3"), b"chapter").unwrap();
        std::fs::write(folder.join("Other/book.epub"), b"book").unwrap();
        let snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec!["Story/02.mp3".into()], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let found = discover(root.path(), &snapshot);
        assert!(found.readable);
        assert_eq!(found.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["Story/Other/book.epub"]);
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_non_utf8_child_does_not_hide_mp3_folder() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Story");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("01.mp3"), b"chapter").unwrap();
        std::fs::create_dir(folder.join(OsString::from_vec(vec![b'x', 0xff]))).unwrap();
        std::fs::write(folder.join(OsString::from_vec(vec![b'y', 0xff])), b"unrelated").unwrap();
        let snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec![], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let found = discover(root.path(), &snapshot);
        assert!(found.readable);
        assert_eq!(found.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["Story"]);
    }

    #[test]
    fn m4b_next_to_mp3_is_not_hidden_by_folder_grouping() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Mixed");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("01.mp3"), b"chapter").unwrap();
        std::fs::write(folder.join("Complete.m4b"), b"book").unwrap();
        let snapshot = ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec![], directories: vec![], tombstoned_files: vec![], books: vec![] };
        let found = discover(root.path(), &snapshot);
        assert!(found.readable);
        assert_eq!(found.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["Mixed/Complete.m4b"]);
    }

    #[test]
    fn m4b_sibling_cover_changes_its_scan_fingerprint() {
        let root = tempfile::tempdir().unwrap();
        let book = root.path().join("Story.m4b");
        std::fs::write(&book, b"audio").unwrap();
        let before = book_fingerprint(&book).unwrap();
        std::fs::write(root.path().join("Story.jpg"), b"cover").unwrap();
        assert_ne!(book_fingerprint(&book).unwrap(), before);
        std::fs::remove_file(root.path().join("Story.jpg")).unwrap();
        assert_eq!(book_fingerprint(&book).unwrap(), before);
    }

    #[test]
    fn deleted_directory_is_not_scanned_as_an_import_destination() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("Misc");
        std::fs::create_dir(&directory).unwrap();
        let id = DirId::new_v4();
        std::fs::write(directory.join(".biblos_uuid"), id.to_string()).unwrap();
        std::fs::write(directory.join("book.epub"), b"book").unwrap();
        let snapshot = ScanSnapshot {
            placements: vec![],
            work_revision: 0,
            scan_id: 1,
            excluded_paths: vec![],
            directories: vec![library_database::ScanKnownDirectory { id, parent_id: ROOT_DIR_ID, name: "Misc".into(), path: Some("Misc".into()), deleted: true }],
            tombstoned_files: vec![],
            books: vec![],
        };
        let scan = discover(root.path(), &snapshot);
        assert!(scan.readable);
        assert!(scan.directories.is_empty());
        assert!(scan.files.is_empty());
    }

    #[test]
    fn deleted_directory_with_audio_tracks_is_not_imported_as_a_book() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("Old audiobook");
        std::fs::create_dir(&directory).unwrap();
        let id = DirId::new_v4();
        std::fs::write(directory.join(".biblos_uuid"), id.to_string()).unwrap();
        std::fs::write(directory.join("01 Opening.mp3"), b"audio").unwrap();
        let snapshot = ScanSnapshot {
            placements: vec![],
            work_revision: 0,
            scan_id: 1,
            excluded_paths: vec![],
            directories: vec![library_database::ScanKnownDirectory { id, parent_id: ROOT_DIR_ID, name: "Old audiobook".into(), path: Some("Old audiobook".into()), deleted: true }],
            tombstoned_files: vec![],
            books: vec![],
        };
        let scan = discover(root.path(), &snapshot);
        assert!(scan.readable);
        assert!(scan.directories.is_empty());
        assert!(scan.files.is_empty());
    }

    #[tokio::test]
    async fn scan_stable_invalid_metadata_is_not_retryable() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("book.epub");
        std::fs::write(&path, b"not an epub").unwrap();
        let verified = crate::ingestion::verify_file(path, "book.epub".into(), None).await.unwrap();
        let database = library_database::Database::open(":memory:").unwrap();
        database.initialize_library().unwrap();
        let plan = database.plan_book_inspections(&[verified.observation]).unwrap().remove(0);
        let error = verified.inspect(&*host(), plan).await.err().unwrap();
        assert!(!retryable(&error));

        {
            use std::io::{Error, ErrorKind::*};
            for kind in [Interrupted, WouldBlock, TimedOut] {
                assert!(retryable(&Error::from(kind)));
            }
            for kind in [InvalidData, PermissionDenied, NotFound, Other] {
                assert!(!retryable(&Error::from(kind)));
            }
        }
    }

    #[test]
    fn fingerprints_skip_unchanged_files_but_not_changed_or_uninspected_files() {
        // Deliberately absent: a matching fingerprint must skip opening it.
        let scan = FilesystemScan {
            files: vec![ScanFileObservation { copied_content: None, directory_entry: false, physical_size_bytes: None, directory: ROOT_DIR_ID, name: "book.epub".into(), path: "book.epub".into(), fingerprint: 42 }],
            readable: true,
            ..Default::default()
        };
        let mut snapshot = ScanSnapshot {
            placements: Vec::new(),
            work_revision: 0,
            scan_id: 1,
            excluded_paths: vec![],
            directories: vec![],
            tombstoned_files: vec![],

            books: vec![library_database::ScanKnownBook { book_id: BookId::from_bytes([0xaa; 32]), directory: ROOT_DIR_ID, name: "book.epub".into(), fingerprint: 42, metadata_format: Some(BookFormat::Epub) }],
        };
        assert!(!ScanBookIndex::new(&snapshot).needs_verification(&snapshot, &scan.files[0]));
        snapshot.books[0].fingerprint = 41;
        assert!(ScanBookIndex::new(&snapshot).needs_verification(&snapshot, &scan.files[0]));
        snapshot.books[0].fingerprint = 42;
        snapshot.books[0].metadata_format = None;
        assert!(ScanBookIndex::new(&snapshot).needs_verification(&snapshot, &scan.files[0]));
        snapshot.books[0].metadata_format = Some(BookFormat::Epub);
        snapshot.books[0].name = "old-name.epub".into();
        assert!(ScanBookIndex::new(&snapshot).needs_verification(&snapshot, &scan.files[0]));
    }

    #[test]
    fn synced_audiobook_metadata_skips_verified_unchanged_audio_only() {
        // Complete metadata permits a full scan to skip unchanged audio.
        let scan = FilesystemScan {
            files: vec![ScanFileObservation { copied_content: None, directory_entry: true, physical_size_bytes: None, directory: ROOT_DIR_ID, name: "Audio".into(), path: "Audio".into(), fingerprint: 42 }],
            readable: true,
            ..Default::default()
        };
        let mut snapshot = ScanSnapshot {
            work_revision: 0,
            scan_id: 1,
            excluded_paths: vec![],
            directories: vec![],
            placements: vec![],
            tombstoned_files: vec![],
            books: vec![library_database::ScanKnownBook { book_id: BookId::from_bytes([0xaa; 32]), directory: ROOT_DIR_ID, name: "Audio".into(), fingerprint: 42, metadata_format: Some(BookFormat::Mp3Folder) }],
        };
        assert!(!ScanBookIndex::new(&snapshot).needs_verification(&snapshot, &scan.files[0]));
        snapshot.books[0].fingerprint = 41;
        assert!(ScanBookIndex::new(&snapshot).needs_verification(&snapshot, &scan.files[0]));
        snapshot.books[0].fingerprint = 42;
        snapshot.books[0].metadata_format = None;
        assert!(ScanBookIndex::new(&snapshot).needs_verification(&snapshot, &scan.files[0]));
        snapshot.books[0].metadata_format = Some(BookFormat::M4b);
        assert!(ScanBookIndex::new(&snapshot).needs_verification(&snapshot, &scan.files[0]));
    }
}
