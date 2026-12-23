//! One durable identity document for a library and its physical storage.

use client_platform_native::filesystem::{persist_noclobber, sync_directory};
use client_platform_runtime::filesystem::{self as fs, temporary::NamedTempFile};
use library_model::LibraryId;
use serde::{Deserialize, Serialize};
use std::io::{self, Error, ErrorKind, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const FILENAME: &str = ".bokheim-library.json";

#[derive(Deserialize, Serialize)]
pub struct Manifest {
    pub format: String,
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_id: Option<LibraryId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_name: Option<String>,
    pub storage_identity: String,
}

fn checked(root: &Path) -> io::Result<PathBuf> {
    let path = root.join(FILENAME);
    if !fs::is_document_path(root) {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_symlink() => return Err(Error::other("library metadata must not be a symbolic link")),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(path)
}

pub fn read(root: &Path) -> io::Result<Option<Manifest>> {
    match read_current(root) {
        Ok(manifest) => Ok(Some(manifest)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Read the identity without creating or repairing storage.
pub fn read_current(root: &Path) -> io::Result<Manifest> {
    let manifest: Manifest = serde_json::from_str(&fs::read_to_string(checked(root)?)?)?;
    if manifest.format != "bokheim-library" || manifest.version != 2 || manifest.storage_identity.is_empty() {
        return Err(Error::other("invalid library storage identity"));
    }
    if manifest.library_id.is_some() != manifest.library_name.is_some() {
        return Err(Error::other("library manifest owner is incomplete"));
    }
    Ok(manifest)
}

impl Manifest {
    /// Also used by temporary stores before management assigns a library owner.
    pub fn open(root: &Path) -> io::Result<Self> {
        if let Some(manifest) = read(root)? {
            return Ok(manifest);
        }
        let manifest = Self { format: "bokheim-library".into(), version: 2, library_id: None, library_name: None, storage_identity: Uuid::new_v4().to_string() };
        match manifest.publish(root, true) {
            Ok(()) => Ok(manifest),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => read_current(root),
            Err(error) => Err(error),
        }
    }

    pub fn write(&self, root: &Path) -> io::Result<()> {
        self.publish(root, false)
    }

    fn publish(&self, root: &Path, exclusive: bool) -> io::Result<()> {
        let destination = checked(root)?;
        let mut temporary = NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut temporary, self)?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        let temporary = temporary.into_temp_path();
        if exclusive { persist_noclobber(temporary, &destination) } else { temporary.persist(&destination) }.map_err(|error| error.error)?;
        sync_directory(root)
    }
}
