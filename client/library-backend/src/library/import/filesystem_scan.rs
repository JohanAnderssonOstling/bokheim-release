//! Filesystem discovery and inspection for one native library.

use crate::library::LibraryResources;
use crate::placement::FileScope;
use crate::{ImportFailure, ImportFailureKind, LibraryError};
use content_address::BookId;
use library_model::{CopiedFileContent, DirId, FailedFileReason, LibraryUpdate};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use book_model::BookRecord;
use client_platform_runtime::task_scope::OnDrop;
use filesystem_scanner::filesystem_scan::{PUBLISH_BATCH_SIZE, ScanBookIndex, discover, discover_paths, inspect_files};
use library_database::{BookRegistration, FailedFile, FilesystemScan, ScanSnapshot};
use std::io::ErrorKind;

type FilesystemImportFailure = (ImportFailureKind, String, LibraryError);

enum AdmissionPolicy {
    Scan,
    Import(Option<BookRecord>),
}

struct BatchReport {
    book_id: Option<BookId>,
    /// Failures that may resolve without the file changing; the scan retries.
    failures: Vec<FilesystemImportFailure>,
    /// Files whose contents could not be imported. Remembered, not retried.
    rejected: Vec<FailedFile>,
}

impl LibraryResources {
    /// Completes one walk. Scans are not retried: the folder watcher requests
    /// another when anything changes, including files skipped this time.
    /// Scanning activity is separate from committed contents notifications.
    pub(crate) async fn scan_folder(&self) -> Result<(), LibraryError> {
        let assets = self.storage.clone();
        if !assets.root_available() {
            return Err(LibraryError::from(operation_failure::OperationError::classified(operation_failure::Failure::LibraryFolderUnavailable, "library folder identity is unavailable")));
        }
        self.scanning.store(true, Ordering::Release);
        self.events.publish(LibraryUpdate::Scanning(true));
        let scanning = OnDrop::new(|| {
            self.scanning.store(false, Ordering::Release);
            self.events.publish(LibraryUpdate::Scanning(false));
        });
        let snapshot = self.database.run(move |database| database.scan_snapshot()).await?;
        let scan = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(self.scan_once(snapshot))).await.unwrap_or_else(|_| Err(LibraryError::from("library scan panicked")));
        // Finish already committed observations even when a later batch failed.
        let files = self.finish_file_changes(FileScope::All).await;
        scan?;
        files?;
        drop(scanning);
        Ok(())
    }

    async fn scan_once(&self, snapshot: ScanSnapshot) -> Result<(), LibraryError> {
        let assets = self.storage.clone();
        let root_access = assets.lock_root_shared().await;
        // Walking directories and fingerprinting files is blocking I/O.
        // Keep it off the library thread.
        let (mut snapshot, mut discovery) = crate::executor::run_blocking({
            let root = assets.native_library_root().to_owned();
            move || {
                let _root = root_access;
                let discovery = discover(root, &snapshot);
                (snapshot, discovery)
            }
        })
        .await?;
        let failed = self.database.query(|database| database.failed_files()).await?;
        // A book found in a new folder while its old file is missing has moved.
        let earlier: HashSet<(BookId, DirId)> = snapshot.placements.iter().map(|placement| (placement.book_id, placement.directory)).collect();
        let report = self.admit_discovery(&mut snapshot, &mut discovery, AdmissionPolicy::Scan, &failed).await?;
        if !assets.root_available() {
            return Err(LibraryError::from("library folder changed during scanning"));
        }
        // Rejected files are remembered; they do not make the scan incomplete.
        let readable = discovery.readable && report.failures.is_empty();
        let current = report.rejected;
        if discovery.readable {
            self.database.run(move |database| database.replace_failed_files(&current)).await?;
        } else if !current.is_empty() {
            self.database.run(move |database| database.record_failed_files(&current)).await?;
        }
        self.database.run(move |database| database.finish_filesystem_scan(&mut snapshot, &discovery, readable, &earlier)).await?;
        Ok(())
    }

    /// `failed` files are skipped by scans until they change; imports always inspect.
    async fn admit_discovery(&self, snapshot: &mut ScanSnapshot, discovery: &mut FilesystemScan, policy: AdmissionPolicy, failed: &HashMap<String, FailedFile>) -> Result<BatchReport, LibraryError> {
        let assets = &self.storage;
        let (importing, catalog_record) = match policy {
            AdmissionPolicy::Scan => (false, None),
            AdmissionPolicy::Import(record) => (true, record),
        };
        let mut report = BatchReport { book_id: None, failures: Vec::new(), rejected: Vec::new() };
        let known = ScanBookIndex::new(snapshot);
        // Associate unchanged legacy audiobooks with their new fingerprints
        // before admitting new copies. Keep the two groups in separate batches
        // so identity lookups can see those committed aliases.
        discovery.files.sort_by_key(|file| !known.unchanged(snapshot, file));
        let unchanged = discovery.files.partition_point(|file| known.unchanged(snapshot, file));
        let batches = [&discovery.files[..unchanged], &discovery.files[unchanged..]].into_iter().flat_map(|files| files.chunks(PUBLISH_BATCH_SIZE));
        for files in batches {
            if importing {
                for file in files {
                    self.report_importing(&file.name);
                }
            }
            let mut candidates = Vec::new();
            for file in files.iter().filter(|file| importing || known.needs_verification(snapshot, file)) {
                // An unchanged failed file stays failed without another inspection.
                match failed.get(&file.path).filter(|failure| failure.fingerprint == file.fingerprint) {
                    Some(failure) => report.rejected.push(failure.clone()),
                    None => candidates.push(file.clone()),
                }
            }
            let (inspected, rejected) = inspect_files(assets.native_library_root(), &candidates, snapshot, &known, &self.cpu, |observations| self.database.query(move |database| database.plan_book_inspections(&observations))).await?;
            if !assets.root_available() {
                return Err(LibraryError::from("library folder changed during scanning"));
            }
            for (path, error) in rejected {
                // A file that vanished mid-scan is retried; other failures are remembered.
                let reason = match error.kind() {
                    ErrorKind::NotFound => {
                        report.failures.push((ImportFailureKind::File, path, LibraryError::from(error)));
                        continue;
                    }
                    ErrorKind::PermissionDenied => FailedFileReason::PermissionDenied,
                    _ => FailedFileReason::Unreadable,
                };
                log::warn!("library file {path} could not be imported: {error}");
                let fingerprint = candidates.iter().find(|file| file.path == path).ok_or_else(|| LibraryError::from(format!("inspection rejected {path}, which it was not given")))?.fingerprint;
                if importing {
                    report.failures.push((ImportFailureKind::File, path.clone(), LibraryError::from(error)));
                }
                report.rejected.push(FailedFile { relative_path: path, fingerprint, reason });
            }
            if inspected.is_empty() && !importing {
                tokio::task::yield_now().await;
                continue;
            }
            if let Err(error) = self.admit_filesystem_batch(snapshot, discovery, &inspected, importing, catalog_record.clone(), &mut report).await {
                if !importing || !assets.root_available() || inspected.is_empty() {
                    return Err(error);
                }
                for book in &inspected {
                    if let Err(error) = self.admit_filesystem_batch(snapshot, discovery, std::slice::from_ref(book), true, catalog_record.clone(), &mut report).await {
                        report.failures.push((ImportFailureKind::File, book.published.relative_path.clone(), error));
                    }
                }
            }
            discovery.directories.clear();
            // Deliver queries and partial contents between publication batches.
            tokio::task::yield_now().await;
        }
        if importing && discovery.files.is_empty() {
            self.admit_filesystem_batch(snapshot, discovery, &[], true, None, &mut report).await?;
        }
        Ok(report)
    }

    /// Admit the same inspected observations for discovery
    /// and explicit imports. Only a complete scan may reconcile missing files.
    async fn admit_filesystem_batch(&self, snapshot: &mut ScanSnapshot, discovery: &FilesystemScan, inspected: &[BookRegistration], importing: bool, catalog_record: Option<BookRecord>, report: &mut BatchReport) -> Result<(), LibraryError> {
        let inspected = inspected.to_vec();
        if !self.storage.root_available() {
            return Err(LibraryError::from("library folder changed during admission"));
        }
        let mut next = snapshot.clone();
        let discovery = discovery.clone();
        let (next, admission) = self
            .database
            .run(move |database| {
                let admission = database.apply_filesystem_observations(&mut next, &discovery, inspected, importing, true, catalog_record)?;
                Ok((next, admission))
            })
            .await?;
        *snapshot = next;
        report.failures.extend(admission.rejected_directories.into_iter().map(|path| (ImportFailureKind::Folder, path, "folder changed during import; retry the import".into())));
        if importing {
            for (path, book) in admission.books {
                match book {
                    Some(book) => {
                        super::operation::imported_book(book.book_id, book.created);
                        report.book_id.get_or_insert(book.book_id);
                    }
                    None => report.failures.push((ImportFailureKind::File, path, "file was not admitted; its placement or contents changed during import".into())),
                }
            }
        } else {
            self.request_book_preparation(admission.books.into_iter().filter_map(|(_, book)| book.map(|book| book.book_id)));
        }
        Ok(())
    }

    /// Register one placed import through the same discovery and inspection as a scan.
    pub(crate) async fn import_filesystem_book(
        &self, path: PathBuf, copied: Option<CopiedFileContent>, catalog_record: Option<BookRecord>, reader: Option<crate::ingestion::ReaderStatePreparation>,
    ) -> Result<crate::ingestion::BookImportResult, LibraryError> {
        let (failures, books) = self.register_filesystem_paths(vec![path.clone()], catalog_record, copied).await?;
        if let Some((_, _, error)) = failures.into_iter().next() {
            return Err(error);
        }
        let book_id = books.ok_or("the imported file has no book record")?;
        let (reader, mut warnings) = if let Some(convert) = reader {
            let navigation = self.database.query(move |database| database.book_toc(&book_id)).await?;
            crate::executor::run_blocking(move || crate::ingestion::prepare_reader_state(book_id, &navigation, Some((path, convert)))).await?
        } else {
            (None, Vec::new())
        };
        if let Some(reader) = reader {
            if let Some(error) = self.database.run(move |database| database.apply_import_reader_state(book_id, reader)).await? {
                warnings.push(format!("Book imported; reader state could not be applied: {error}"));
            }
        }
        Ok(crate::ingestion::BookImportResult { book_id, warnings })
    }

    /// Admit selected paths through discovery and inspection without running a
    /// full scan or interpreting unselected paths as removals.
    pub(crate) async fn import_filesystem_paths(&self, paths: Vec<PathBuf>) -> Result<Vec<ImportFailure>, LibraryError> {
        let (failures, _) = self.register_filesystem_paths(paths, None, None).await?;
        Ok(failures
            .into_iter()
            .map(|(kind, path, error)| match kind {
                ImportFailureKind::File => ImportFailure::file(&[path], &error),
                ImportFailureKind::Folder => ImportFailure::folder(&[path], &error),
            })
            .collect())
    }

    async fn register_filesystem_paths(&self, paths: Vec<PathBuf>, catalog_record: Option<BookRecord>, copied: Option<CopiedFileContent>) -> Result<(Vec<FilesystemImportFailure>, Option<BookId>), LibraryError> {
        if paths.is_empty() {
            return Ok((Vec::new(), None));
        }
        let mut snapshot = self.database.run(move |database| database.scan_snapshot()).await?;
        let root = client_platform_runtime::filesystem::canonicalize(self.storage.native_library_root())?;
        let relative = paths.iter().map(|path| path.strip_prefix(&root).map(PathBuf::from)).collect::<Result<Vec<_>, _>>()?;
        let mut failures = Vec::new();
        for path in &relative {
            if snapshot.excluded_paths.iter().any(|excluded| path.starts_with(excluded) || PathBuf::from(excluded).starts_with(path)) {
                failures.push((ImportFailureKind::File, path.to_string_lossy().into_owned(), "selected path has unfinished placement work; retry the import".into()));
            }
        }
        let mut discovery = {
            let snapshot = snapshot.clone();
            let _root = self.storage.lock_root_shared().await;
            crate::executor::run_blocking(move || {
                let _root = _root;
                let mut discovery = discover_paths(root, &snapshot, &relative);
                if let Some(file) = discovery.files.iter_mut().find(|file| relative.first().is_some_and(|path| Path::new(&file.path) == path)) {
                    file.copied_content = copied;
                }
                discovery
            })
            .await?
        };
        if !discovery.readable {
            for path in &paths {
                failures.push((ImportFailureKind::Folder, path.to_string_lossy().into_owned(), "could not read every entry in the selected tree".into()));
            }
        }
        let report = self.admit_discovery(&mut snapshot, &mut discovery, AdmissionPolicy::Import(catalog_record), &HashMap::new()).await?;
        // Failures include rejected files; scans leave those alone until they change.
        failures.extend(report.failures);
        if !report.rejected.is_empty() {
            let rejected = report.rejected;
            self.database.run(move |database| database.record_failed_files(&rejected)).await?;
        }
        Ok((failures, report.book_id))
    }
}
