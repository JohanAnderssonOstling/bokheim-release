//! SQLite-backed device registry of library storage roots.
//!
//! Registry and key/value behavior is identical on every target. Native code
//! supplies real directory roots; the browser supplies SQLite VFS filenames.

use account_contract::LibraryId;
use client_platform_runtime::filesystem as fs;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

const DATABASE_FILENAME: &str = "app-state-v1.sqlite3";

const SCHEMA: &str = r#"
    CREATE TABLE IF NOT EXISTS library_registry (
        library_id TEXT PRIMARY KEY NOT NULL,
        library_name TEXT NOT NULL CHECK(length(trim(library_name)) BETWEEN 1 AND 255),
        storage_path TEXT NOT NULL UNIQUE
    ) STRICT;
    CREATE TABLE IF NOT EXISTS detached_library (
        library_id TEXT PRIMARY KEY NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS library_configuration (
        library_id TEXT PRIMARY KEY NOT NULL,
        configuration BLOB NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS app_value (
        key TEXT PRIMARY KEY NOT NULL,
        value BLOB NOT NULL
    ) STRICT;
    -- Server libraries to delete after their library left the account.
    CREATE TABLE IF NOT EXISTS remote_deletion (
        library_id TEXT PRIMARY KEY NOT NULL,
        owner TEXT NOT NULL
    ) STRICT;
"#;

fn renamed_entry(existing: &LibraryEntry, name: &str) -> RegistryResult<LibraryEntry> {
    let entry = LibraryEntry::new(*existing.library_id(), name, existing.storage_locator())?;
    #[cfg(not(target_arch = "wasm32"))]
    if read_library_manifest(std::path::Path::new(existing.storage_locator())).ok().flatten().is_some_and(|(found, _)| found == *existing.library_id()) {
        platform::write_manifest(&entry)?;
    }
    Ok(entry)
}

pub type RegistryResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LibraryEntry {
    library_id: LibraryId,
    library_name: String,
    storage_locator: String,
}

impl LibraryEntry {
    fn new(library_id: LibraryId, name: &str, storage_locator: impl Into<String>) -> RegistryResult<Self> {
        Ok(Self { library_id, library_name: validate_name(name)?, storage_locator: storage_locator.into() })
    }

    pub fn library_id(&self) -> &LibraryId {
        &self.library_id
    }
    pub fn library_name(&self) -> &str {
        &self.library_name
    }
    pub fn storage_locator(&self) -> &str {
        &self.storage_locator
    }
}

mod configuration;
pub use configuration::LibraryConfiguration;
mod migration;
mod owner;
pub use owner::LibraryRegistry;
#[cfg(not(target_arch = "wasm32"))]
mod recovery;
#[cfg(not(target_arch = "wasm32"))]
mod relocation;

struct LocalRegistry {
    #[cfg(not(target_arch = "wasm32"))]
    app_data_locator: String,
    default_library_root: String,
    connection: Connection,
}

impl LocalRegistry {
    pub fn open_with_library_root(app_data_locator: impl Into<String>, default_library_root: impl Into<String>) -> RegistryResult<Self> {
        let app_data_locator = app_data_locator.into();
        let default_library_root = default_library_root.into();
        let database_locator = LibraryRegistry::database_locator(&app_data_locator);
        let mut connection = device_sqlite::open(database_locator, Some(std::time::Duration::from_secs(5)))?;
        migration::upgrade(&mut connection)?;
        Ok(Self {
            #[cfg(not(target_arch = "wasm32"))]
            app_data_locator,
            default_library_root,
            connection,
        })
    }

    /// Native databases belong to the device, independently of the content folder.
    #[cfg(not(target_arch = "wasm32"))]
    fn library_database_locator(&self, id: &LibraryId, _content_locator: &str) -> String {
        join_locator(&self.app_data_locator, &format!("libraries/{id}/library.db"))
    }

    pub fn entries(&mut self) -> RegistryResult<Vec<LibraryEntry>> {
        let connection = &mut self.connection;
        let mut statement = connection.prepare("SELECT library_id,library_name,storage_path FROM library_registry ORDER BY library_name COLLATE NOCASE,library_id")?;
        let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        rows.into_iter().map(|(id, name, path)| LibraryEntry::new(LibraryId::parse_str(&id)?, &name, path)).collect()
    }

    pub fn entry(&mut self, id: &LibraryId) -> RegistryResult<Option<LibraryEntry>> {
        let row = self.connection.query_row("SELECT library_name,storage_path FROM library_registry WHERE library_id=?1", [id.to_string()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).optional()?;
        row.map(|(name, path)| LibraryEntry::new(*id, &name, path)).transpose()
    }

    pub fn clear_value_if_current(&mut self, key: &str, value: &[u8]) -> RegistryResult<()> {
        self.connection.execute(include_str!("sql/clear_value_if_current.sql"), params![key, value])?;
        Ok(())
    }

    pub fn create(&mut self, name: &str, locator: Option<String>) -> RegistryResult<LibraryEntry> {
        self.create_with_asset_storage(name, locator, true)
    }

    /// Persist the policy before the new library becomes visible to background work.
    pub fn create_with_asset_storage(&mut self, name: &str, locator: Option<String>, asset_storage_enabled: bool) -> RegistryResult<LibraryEntry> {
        let library_root = self.default_library_root.clone();
        self.create_with_storage_root(name, locator, asset_storage_enabled, &library_root)
    }

    /// A folder registered before keeps its configuration.
    pub fn create_with_storage_root(&mut self, name: &str, locator: Option<String>, asset_storage_enabled: bool, library_root: &str) -> RegistryResult<LibraryEntry> {
        let generated_id = LibraryId::new_v4();
        let requested_name = if name.trim().is_empty() { "Library" } else { name };
        let requested_locator = match locator {
            Some(locator) => locator,
            None => platform::allocate_library_location(library_root, &generated_id, requested_name)?,
        };
        let entry = platform::prepare_created_library(generated_id, requested_name, requested_locator)?;
        if self.is_detached(entry.library_id())? {
            return Err("library is pending deletion".into());
        }

        let configuration = if asset_storage_enabled { LibraryConfiguration::Unbound } else { LibraryConfiguration::DeviceOnly };
        let tx = self.connection.transaction()?;
        configuration::create(&tx, entry.library_id(), &configuration)?;
        tx.execute(include_str!("sql/create_library.sql"), params![entry.library_id.to_string(), entry.library_name, entry.storage_locator])?;
        tx.commit()?;
        Ok(entry)
    }

    pub fn attach_remote(&mut self, id: &LibraryId, name: &str, library_root: &str) -> RegistryResult<LibraryEntry> {
        // An existing missing root may have moved. Account reconciliation must
        // not recreate it and prevent relocation from recognizing the move.
        if let Some(existing) = self.entry(id)? {
            let entry = renamed_entry(&existing, name)?;
            if existing.library_name() != entry.library_name() {
                self.connection.execute(include_str!("sql/update_library_name.sql"), params![id.to_string(), entry.library_name])?;
            }
            return Ok(entry);
        }
        let requested_locator = platform::allocate_library_location(library_root, id, name)?;
        let entry = platform::prepare_attached_library(*id, name, requested_locator)?;
        let tx = self.connection.transaction()?;
        configuration::create(&tx, id, &LibraryConfiguration::Unbound)?;
        tx.execute(
            "INSERT INTO library_registry(library_id,library_name,storage_path) VALUES(?1,?2,?3) ON CONFLICT(library_id) DO UPDATE SET library_name=excluded.library_name",
            params![id.to_string(), entry.library_name, entry.storage_locator],
        )?;
        tx.commit()?;
        Ok(entry)
    }

    pub fn is_detached(&mut self, library_id: &LibraryId) -> RegistryResult<bool> {
        Ok(self.connection.query_row("SELECT EXISTS(SELECT 1 FROM detached_library WHERE library_id=?1)", [library_id.to_string()], |row| row.get(0))?)
    }

    pub fn pending_server_deletions(&mut self) -> RegistryResult<Vec<LibraryId>> {
        let connection = &mut self.connection;
        let mut statement = connection.prepare(include_str!("sql/pending_server_deletions.sql"))?;
        let ids = statement.query_map([], |row| row.get::<_, String>(0))?.map(|row| Ok(LibraryId::parse_str(&row?)?)).collect();
        ids
    }

    pub fn complete_server_deletion(&mut self, library_id: &LibraryId) -> RegistryResult<()> {
        self.connection.execute("DELETE FROM detached_library WHERE library_id=?1", [library_id.to_string()])?;
        Ok(())
    }

    /// Delete local state directly. A failed cleanup leaves the entry registered
    /// so the user can retry the same command.
    pub fn remove(&mut self, library_id: &LibraryId) -> RegistryResult<()> {
        let Some(entry) = self.entry(library_id)? else { return Ok(()) };
        let locator = entry.storage_locator();
        #[cfg(target_arch = "wasm32")]
        platform::remove_database(locator)?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            platform::remove_library_state(library_id, locator)?;
            let assets = join_locator(&self.app_data_locator, &format!("assets/{library_id}"));
            match fs::remove_dir_all(&assets) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let database = self.library_database_locator(library_id, locator);
            for suffix in ["", "-wal", "-shm"] {
                match fs::remove_file(format!("{database}{suffix}")) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        let transaction = self.connection.transaction()?;
        transaction.execute("INSERT OR IGNORE INTO detached_library(library_id) VALUES(?1)", [library_id.to_string()])?;
        transaction.execute("DELETE FROM library_registry WHERE library_id=?1", [library_id.to_string()])?;
        transaction.commit()?;
        Ok(())
    }

    /// Discovers libraries exposed by the current platform and registers any
    /// new entries. Platforms without directory discovery return an explicit
    /// capability error from the adapter; registration behavior stays shared.
    pub fn discover(&mut self, parent: &std::path::Path) -> RegistryResult<()> {
        let discovered = platform::discover_libraries(parent)?;
        let tx = self.connection.transaction()?;
        for entry in discovered {
            let inserted = tx.execute(
                "INSERT INTO library_registry(library_id,library_name,storage_path) SELECT ?1,?2,?3 WHERE NOT EXISTS (SELECT 1 FROM detached_library WHERE library_id=?1) ON CONFLICT(library_id) DO NOTHING",
                params![entry.library_id.to_string(), entry.library_name, entry.storage_locator],
            )?;
            if inserted != 0 {
                configuration::create(&tx, entry.library_id(), &LibraryConfiguration::Unbound)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn read_value(&mut self, key: &str) -> RegistryResult<Option<Vec<u8>>> {
        Ok(self.connection.query_row("SELECT value FROM app_value WHERE key=?1", [key], |row| row.get(0)).optional()?)
    }

    pub fn write_value(&mut self, key: &str, value: &[u8]) -> RegistryResult<()> {
        self.connection.execute("INSERT INTO app_value(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key, value])?;
        Ok(())
    }

    pub fn remove_value(&mut self, key: &str) -> RegistryResult<()> {
        self.connection.execute("DELETE FROM app_value WHERE key=?1", [key])?;
        Ok(())
    }
}

fn validate_name(value: &str) -> RegistryResult<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 255 || value.chars().any(char::is_control) {
        return Err("invalid library name".into());
    }
    Ok(value.to_owned())
}

fn join_locator(root: &str, child: &str) -> String {
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        child.to_owned()
    } else {
        format!("{root}/{child}")
    }
}

/// Resolves a selected library folder and checks that its contents can be listed.
pub fn validate_library_folder(path: &Path) -> io::Result<PathBuf> {
    if !fs::metadata(path)?.is_dir() {
        return Err(io::Error::new(ErrorKind::NotADirectory, "selected path is not a directory"));
    }
    let _ = fs::read_dir(path)?;
    fs::canonicalize(path)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_library_manifest(root: &std::path::Path) -> RegistryResult<Option<(LibraryId, String)>> {
    platform::read_manifest(root)
}

#[cfg(not(target_arch = "wasm32"))]
pub use platform::LIBRARY_MANIFEST_FILENAME;

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use super::*;
    use client_platform_runtime::filesystem as fs;
    use library_files::manifest::{self, Manifest};
    use std::path::{Path, PathBuf};

    pub(super) fn allocate_library_location(root: &str, id: &LibraryId, name: &str) -> RegistryResult<String> {
        let root = Path::new(root);
        fs::create_dir_all(root)?;
        let safe: String = name.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
        let safe = safe.trim().trim_matches('.');
        let safe = if safe.is_empty() { "Library" } else { safe };
        for index in 0..10000 {
            let path = root.join(if index == 0 { safe.to_owned() } else { format!("{safe} ({index})") });
            match fs::create_dir(&path) {
                Ok(()) => {
                    write_manifest(&LibraryEntry::new(*id, name, path.to_string_lossy())?)?;
                    return Ok(validate_library_folder(&path)?.to_string_lossy().into_owned());
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    if read_manifest(&path).ok().flatten().is_some_and(|(existing, _)| existing == *id) {
                        return Ok(validate_library_folder(&path)?.to_string_lossy().into_owned());
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err("could not choose an unused library directory".into())
    }

    pub use manifest::FILENAME as LIBRARY_MANIFEST_FILENAME;
    const METADATA_DIRECTORY: &str = ".bokheim";

    pub(super) fn prepare_created_library(generated_id: LibraryId, name: &str, requested_locator: String) -> RegistryResult<LibraryEntry> {
        let requested = PathBuf::from(requested_locator);
        fs::create_dir_all(&requested)?;
        let requested = validate_library_folder(&requested)?;
        let (id, name) = read_manifest(&requested)?.unwrap_or((generated_id, validate_name(name)?));
        let entry = LibraryEntry::new(id, &name, requested.to_string_lossy())?;
        write_manifest(&entry)?;
        Ok(entry)
    }

    pub(super) fn validate_library_identity(id: &LibraryId, root: &Path) -> RegistryResult<()> {
        if read_manifest(root)?.is_some_and(|(existing, _)| existing != *id) {
            return Err("directory belongs to a different library".into());
        }
        Ok(())
    }

    pub(super) fn prepare_attached_library(id: LibraryId, name: &str, requested_locator: String) -> RegistryResult<LibraryEntry> {
        let path = PathBuf::from(requested_locator);
        fs::create_dir_all(&path)?;
        let path = validate_library_folder(&path)?;
        validate_library_identity(&id, &path)?;
        let entry = LibraryEntry::new(id, name, path.to_string_lossy())?;
        write_manifest(&entry)?;
        Ok(entry)
    }

    pub(super) fn discover_libraries(parent: &Path) -> RegistryResult<Vec<LibraryEntry>> {
        fs::create_dir_all(parent)?;
        let mut paths = fs::read_dir(parent)?.filter_map(Result::ok).filter_map(|entry| entry.file_type().ok().filter(|kind| kind.is_dir()).map(|_| entry.path())).collect::<Vec<_>>();
        paths.sort();
        let mut found = Vec::new();
        for path in paths {
            let path = validate_library_folder(&path)?;
            // A folder from an older version or another app must not stop startup.
            match read_manifest(&path) {
                Ok(Some((id, name))) => found.push(LibraryEntry::new(id, &name, path.to_string_lossy())?),
                Ok(None) => {}
                Err(error) => log::warn!("skipping library folder {}: {error}", path.display()),
            }
        }
        Ok(found)
    }

    pub(super) fn remove_library_state(id: &LibraryId, locator: &str) -> RegistryResult<()> {
        let root = Path::new(locator);
        // Another library may have taken this path since; leave its state alone.
        if read_manifest(root).ok().flatten().is_some_and(|(found, _)| found != *id) {
            return Ok(());
        }
        let metadata = root.join(METADATA_DIRECTORY);
        match fs::symlink_metadata(&metadata) {
            Ok(value) if value.is_dir() => fs::remove_dir_all(&metadata)?,
            Ok(_) => return Err(format!("library state path is not a directory: {}", metadata.display()).into()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        // The identity marker goes last, so a failed purge can retry.
        match fs::remove_file(root.join(LIBRARY_MANIFEST_FILENAME)) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub(super) fn read_manifest(root: &Path) -> RegistryResult<Option<(LibraryId, String)>> {
        let manifest = manifest::read(root)?;
        manifest.and_then(|manifest| manifest.library_id.zip(manifest.library_name)).map(|(id, name)| Ok((id, validate_name(&name)?))).transpose()
    }

    pub(super) fn write_manifest(entry: &LibraryEntry) -> RegistryResult<()> {
        let root = Path::new(entry.storage_locator());
        let mut manifest = Manifest::open(root)?;
        if manifest.library_id.is_some_and(|id| id != *entry.library_id()) {
            return Err("directory belongs to a different library".into());
        }
        if manifest.library_id != Some(*entry.library_id()) || manifest.library_name.as_deref() != Some(entry.library_name()) {
            manifest.library_id = Some(*entry.library_id());
            manifest.library_name = Some(entry.library_name().to_owned());
            manifest.write(root)?;
        }
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {

    pub(super) fn allocate_library_location(root: &str, id: &LibraryId, _name: &str) -> RegistryResult<String> {
        Ok(join_locator(root, &id.to_string()))
    }

    use super::*;
    use std::ffi::CString;

    pub(super) fn prepare_created_library(id: LibraryId, name: &str, requested_locator: String) -> RegistryResult<LibraryEntry> {
        LibraryEntry::new(id, name, requested_locator)
    }

    pub(super) fn prepare_attached_library(id: LibraryId, name: &str, requested_locator: String) -> RegistryResult<LibraryEntry> {
        LibraryEntry::new(id, name, requested_locator)
    }

    pub(super) fn discover_libraries(_parent: &std::path::Path) -> RegistryResult<Vec<LibraryEntry>> {
        Err("library directory discovery is not available on this platform".into())
    }

    pub(super) fn remove_database(locator: &str) -> RegistryResult<()> {
        let filename = CString::new(locator)?;
        // The registered SQLite VFS owns OPFS naming and deletion. Calling its
        // xDelete is the browser equivalent of removing the native database
        // file, and keeps that difference entirely at the storage boundary.
        let result = unsafe {
            let vfs = rusqlite::ffi::sqlite3_vfs_find(std::ptr::null());
            if vfs.is_null() {
                return Err("SQLite has no default VFS".into());
            }
            let delete = (*vfs).xDelete.ok_or("SQLite VFS does not support database deletion")?;
            delete(vfs, filename.as_ptr(), 1)
        };
        if result == rusqlite::ffi::SQLITE_OK || result == rusqlite::ffi::SQLITE_IOERR_DELETE_NOENT {
            Ok(())
        } else {
            Err(format!("SQLite VFS could not delete {locator}: error {result}").into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn unchanged_attachment_preserves_files_and_rows_but_repairs_backup() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let registry = LibraryRegistry::open(temp.path().join("state").to_string_lossy()).unwrap();
        let entry = registry.create("Books", None).unwrap();
        let root = std::path::Path::new(entry.storage_locator());
        let primary = root.join(LIBRARY_MANIFEST_FILENAME);
        let primary_inode = std::fs::metadata(&primary).unwrap().ino();
        let changes = registry.run(|registry| Ok(registry.connection.total_changes())).unwrap();
        registry.attach_remote(entry.library_id(), "Books", registry.default_library_root()).unwrap();
        assert_eq!(registry.run(|registry| Ok(registry.connection.total_changes())).unwrap(), changes);
        assert_eq!(std::fs::metadata(&primary).unwrap().ino(), primary_inode);
        assert!(!root.join(".bokheim/library.json").exists());
    }

    #[test]
    fn refresh_does_not_claim_a_markerless_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let registry = LibraryRegistry::open(temp.path().join("app").to_string_lossy()).unwrap();
        let entry = registry.create("Books", None).unwrap();
        std::fs::rename(entry.storage_locator(), temp.path().join("moved")).unwrap();
        std::fs::create_dir(entry.storage_locator()).unwrap();
        registry.attach_remote(entry.library_id(), "Renamed", registry.default_library_root()).unwrap();
        assert_eq!(registry.entry(entry.library_id()).unwrap().unwrap().library_name(), "Renamed");
        assert_eq!(std::fs::read_dir(entry.storage_locator()).unwrap().count(), 0);
    }

    #[test]
    fn refresh_and_removal_preserve_another_library_at_the_old_path() {
        let temp = tempfile::tempdir().unwrap();
        let registry = LibraryRegistry::open(temp.path().join("app").to_string_lossy()).unwrap();
        let entry = registry.create("Books", None).unwrap();
        let other = registry.create("Other", None).unwrap();
        std::fs::rename(entry.storage_locator(), temp.path().join("moved")).unwrap();
        std::fs::rename(other.storage_locator(), entry.storage_locator()).unwrap();
        let root = std::path::Path::new(entry.storage_locator());
        std::fs::create_dir_all(root.join(".bokheim")).and_then(|_| std::fs::write(root.join(".bokheim/session.json"), b"other session")).unwrap();
        let files = [".bokheim-library.json", ".bokheim/session.json"];
        let before = files.map(|file| std::fs::read(root.join(file)).unwrap());
        let database = registry.library_database_locator(entry.library_id(), entry.storage_locator());
        std::fs::create_dir_all(std::path::Path::new(&database).parent().unwrap()).unwrap();
        std::fs::write(&database, b"own database").unwrap();
        let folder_database = root.join(".bokheim/library.db");
        std::fs::write(&folder_database, b"folder database").unwrap();
        registry.attach_remote(entry.library_id(), "Renamed", registry.default_library_root()).unwrap();
        assert_eq!(files.map(|file| std::fs::read(root.join(file)).unwrap()), before);
        registry.remove(entry.library_id()).unwrap();
        assert_eq!(files.map(|file| std::fs::read(root.join(file)).unwrap()), before);
        assert!(folder_database.exists());
        assert!(!std::path::Path::new(&database).exists());
        assert!(registry.entry(entry.library_id()).unwrap().is_none());
        assert!(registry.entry(other.library_id()).unwrap().is_some());
    }

    #[test]
    fn device_database_paths_are_isolated_and_removed_with_registration() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("app");
        let registry = LibraryRegistry::open(app.to_string_lossy()).unwrap();
        let entry = registry.create("Books", Some(temp.path().join("books").to_string_lossy().into_owned())).unwrap();
        let other = registry.create("Other", Some(temp.path().join("other").to_string_lossy().into_owned())).unwrap();
        let database = registry.library_database_locator(entry.library_id(), entry.storage_locator());
        let other_database = registry.library_database_locator(other.library_id(), other.storage_locator());
        assert_eq!(std::path::Path::new(&database), app.join("libraries").join(entry.library_id().to_string()).join("library.db"));
        assert_eq!(database, registry.library_database_locator(entry.library_id(), "moved-content"));
        for path in [&database, &other_database] {
            std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
            std::fs::write(path, b"database").unwrap();
        }
        std::fs::write(format!("{database}-wal"), b"wal").unwrap();
        registry.remove(entry.library_id()).unwrap();
        assert!(!std::path::Path::new(&database).exists());
        assert!(!std::path::Path::new(&format!("{database}-wal")).exists());
        assert!(std::path::Path::new(&other_database).exists());
        assert!(std::path::Path::new(entry.storage_locator()).is_dir());
    }

    #[test]
    fn removal_deletes_folder_local_database_but_preserves_books() {
        let temp = tempfile::tempdir().unwrap();
        let registry = LibraryRegistry::open(temp.path().join("app").to_string_lossy()).unwrap();
        let entry = registry.create("Books", Some(temp.path().join("books").to_string_lossy().into_owned())).unwrap();
        let root = std::path::Path::new(entry.storage_locator());
        let database = root.join(".bokheim/library.db");
        std::fs::create_dir_all(database.parent().unwrap()).and_then(|_| std::fs::write(&database, b"database")).unwrap();
        let wal = database.with_file_name("library.db-wal");
        std::fs::write(&wal, b"wal").unwrap();
        std::fs::write(root.join("book.epub"), b"book").unwrap();
        registry.remove(entry.library_id()).unwrap();
        assert!(!database.exists());
        assert!(!wal.exists());
        assert_eq!(std::fs::read(root.join("book.epub")).unwrap(), b"book");
        assert!(registry.entry(entry.library_id()).unwrap().is_none());
        assert!(registry.is_detached(entry.library_id()).unwrap());
    }

    #[test]
    fn asset_storage_policy_survives_registry_reopen() {
        let temporary = tempfile::tempdir().unwrap();
        let app = temporary.path().join("app").to_string_lossy().into_owned();
        let registry = LibraryRegistry::open(&app).unwrap();
        let local = registry.create_with_asset_storage("Local", None, false).unwrap();
        let synced = registry.create("Synced", None).unwrap();
        assert!(!registry.asset_storage_enabled(local.library_id()).unwrap());
        assert!(registry.asset_storage_enabled(synced.library_id()).unwrap());
        drop(registry);
        let registry = LibraryRegistry::open(&app).unwrap();
        assert!(!registry.asset_storage_enabled(local.library_id()).unwrap());
        assert!(registry.asset_storage_enabled(synced.library_id()).unwrap());
        registry.remove(local.library_id()).unwrap();
        assert_eq!(registry.pending_server_deletions().unwrap(), vec![*local.library_id()]);
    }

    #[test]
    fn discovery_registers_manifests_and_preserves_existing_entries() {
        let temporary = tempfile::tempdir().unwrap();
        let parent = temporary.path().join("libraries");
        let source = LibraryRegistry::open(temporary.path().join("source").to_string_lossy()).unwrap();
        let original = source.create("Books", Some(parent.join("books").to_string_lossy().into_owned())).unwrap();
        let registry = LibraryRegistry::open(temporary.path().join("destination").to_string_lossy()).unwrap();
        registry.discover(&parent).unwrap();
        let discovered = registry.entries().unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].library_id(), original.library_id());
        assert_eq!(discovered[0].storage_locator(), original.storage_locator());
        registry.attach_remote(original.library_id(), "Registered name", registry.default_library_root()).unwrap();
        source.attach_remote(original.library_id(), "Manifest name", source.default_library_root()).unwrap();
        registry.discover(&parent).unwrap();
        let rediscovered = registry.entries().unwrap();
        assert_eq!(rediscovered[0].library_name(), "Registered name");
        assert_eq!(registry.entries().unwrap().len(), 1);
    }

    #[test]
    fn supplied_location_changes_only_future_libraries_and_preserves_selected_roots() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let next = root.path().join("next");
        let state = root.path().join("state");
        let registry = LibraryRegistry::open_with_library_root(state.to_str().unwrap(), first.to_str().unwrap()).unwrap();
        let created = registry.create("My Library", None).unwrap();
        assert_eq!(std::path::Path::new(created.storage_locator()), first.join("My Library"));
        assert_eq!(registry.entries().unwrap()[0].storage_locator(), created.storage_locator());
        let remote = registry.attach_remote(&LibraryId::new_v4(), "My Library", next.to_str().unwrap()).unwrap();
        assert_eq!(std::path::Path::new(remote.storage_locator()), next.join("My Library"));
        let selected = root.path().join("existing library");
        std::fs::create_dir_all(selected.join("Original folder")).unwrap();
        std::fs::write(selected.join("Original folder/book.epub"), b"original file").unwrap();
        let existing = registry.create("Existing", Some(selected.to_string_lossy().into_owned())).unwrap();
        assert_eq!(std::path::Path::new(existing.storage_locator()), selected);
        assert_eq!(std::fs::read(selected.join("Original folder/book.epub")).unwrap(), b"original file");
        drop(registry);
        let reopened = LibraryRegistry::open_with_library_root(state.to_str().unwrap(), first.to_str().unwrap()).unwrap();
        let again = reopened.attach_remote(remote.library_id(), "Renamed remote", next.to_str().unwrap()).unwrap();
        assert_eq!(again.storage_locator(), remote.storage_locator());
        let collision = reopened.create_with_storage_root("My Library", None, true, next.to_str().unwrap()).unwrap();
        assert_ne!(collision.storage_locator(), remote.storage_locator());
    }
}

mod pending;
pub use pending::RemoteReset;
