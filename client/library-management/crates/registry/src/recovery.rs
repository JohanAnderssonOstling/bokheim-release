//! Recover folder identity before reopening device-owned library resources.

use super::{LibraryEntry, LocalRegistry, RegistryResult, platform};
use account_contract::LibraryId;
#[cfg(not(target_arch = "wasm32"))]
use client_platform_runtime::filesystem as fs;
use library_files::manifest;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) fn identity_key(id: &LibraryId) -> String {
    format!("library-root-storage:{id}")
}

pub(super) fn pending_key(id: &LibraryId) -> String {
    format!("library-root-recovery:{id}")
}

pub(super) fn storage_identity(root: &Path) -> RegistryResult<Option<Vec<u8>>> {
    Ok(manifest::read(root)?.map(|manifest| manifest.storage_identity.into_bytes()))
}

impl LocalRegistry {
    pub fn remember_library_root(&mut self, id: &LibraryId, identity: &[u8]) -> RegistryResult<()> {
        self.write_value(&identity_key(id), identity)?;
        self.remove_value(&pending_key(id))
    }

    pub fn recover_library_root(&mut self, id: &LibraryId, library_root: &str) -> RegistryResult<(LibraryEntry, String, bool)> {
        let entry = self.entry(id)?.ok_or("library not found")?;
        if self.is_detached(id)? {
            return Err("library is pending deletion".into());
        }
        let result = self.recover_registered_root(id, entry, library_root);
        if result.is_err() {
            // Clearing local availability after a failed repair also requires
            // reopening when the original mount returns unchanged.
            self.write_value(&pending_key(id), b"1")?;
        }
        result
    }

    fn recover_registered_root(&mut self, id: &LibraryId, entry: LibraryEntry, library_root: &str) -> RegistryResult<(LibraryEntry, String, bool)> {
        let root = Path::new(entry.storage_locator());
        let manifest = manifest::read(root)?;
        let previous = self.read_value(&identity_key(id))?;
        if let Some(manifest) = manifest {
            if let Some(name) = &manifest.library_name {
                super::validate_name(name)?;
            }
            let same_storage = previous.as_deref() == Some(manifest.storage_identity.as_bytes());
            // Finish a committed move that stopped before assigning the owner.
            if manifest.library_id.is_none() && same_storage {
                let repaired = platform::prepare_attached_library(*id, entry.library_name(), entry.storage_locator().to_owned())?;
                return Ok((repaired, manifest.storage_identity, self.read_value(&pending_key(id))?.is_some()));
            }
            if manifest.library_id == Some(*id) {
                let changed = self.read_value(&pending_key(id))?.is_some() || (previous.is_some() && !same_storage);
                if changed {
                    self.write_value(&pending_key(id), b"1")?;
                }
                return Ok((entry, manifest.storage_identity, changed));
            }
        }

        // Search the configured library parent and parents already selected by
        // this device. Never create search directories or recursively walk disks.
        let mut parents = HashSet::from([PathBuf::from(library_root)]);
        for registered in self.entries()? {
            if let Some(parent) = Path::new(registered.storage_locator()).parent() {
                parents.insert(parent.to_owned());
            }
        }
        let mut found = HashSet::new();
        for parent in parents {
            let entries = match fs::read_dir(parent) {
                Ok(entries) => entries,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for candidate in entries {
                let candidate = candidate?;
                if !candidate.file_type()?.is_dir() {
                    continue;
                }
                let path = candidate.path();
                if path == root {
                    continue;
                }
                if platform::read_manifest(&path).ok().flatten().is_some_and(|(found, _)| found == *id) && !self.library_root_retired(id, &path)? {
                    found.insert(fs::canonicalize(&path)?);
                }
            }
        }
        if found.len() > 1 {
            return Err("multiple folders have this library identity".into());
        }
        let locator = found.into_iter().next().map(|path| path.to_string_lossy().into_owned()).unwrap_or_else(|| entry.storage_locator().to_owned());
        // This also refuses to overwrite a different library at the saved path.
        let recovered = platform::prepare_attached_library(*id, entry.library_name(), locator)?;
        self.connection.execute("UPDATE library_registry SET storage_path=?2 WHERE library_id=?1", (id.to_string(), recovered.storage_locator()))?;
        self.write_value(&pending_key(id), b"1")?;
        let identity = manifest::read_current(Path::new(recovered.storage_locator()))?.storage_identity;
        Ok((recovered, identity, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LibraryRegistry, read_library_manifest};

    fn fixture() -> (tempfile::TempDir, LibraryRegistry, LibraryEntry) {
        let directory = tempfile::tempdir().unwrap();
        let registry = LibraryRegistry::open(directory.path().join("app").to_string_lossy()).unwrap();
        let entry = registry.create_with_asset_storage("Books", Some(directory.path().join("mount/books").to_string_lossy().into_owned()), false).unwrap();
        manifest::Manifest { storage_identity: "original".into(), ..manifest::read_current(Path::new(entry.storage_locator())).unwrap() }.write(Path::new(entry.storage_locator())).unwrap();
        registry.remember_library_root(entry.library_id(), &storage_identity(Path::new(registry.entry(entry.library_id()).unwrap().unwrap().storage_locator())).unwrap().unwrap()).unwrap();
        (directory, registry, entry)
    }

    #[test]
    fn missing_root_recreates_only_metadata_with_the_existing_identity() {
        let (_directory, registry, entry) = fixture();
        let root = Path::new(entry.storage_locator());
        fs::remove_dir_all(root).unwrap();
        let (recovered, _, true) = registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap() else { panic!("expected recovery") };
        assert_eq!(recovered.library_id(), entry.library_id());
        assert_eq!(recovered.storage_locator(), entry.storage_locator());
        assert_eq!(read_library_manifest(root).unwrap().unwrap().0, *entry.library_id());
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, true)), "recovery stays pending until resources open successfully");
    }

    #[test]
    fn discovery_relocates_the_same_library_before_recreating_its_old_path() {
        let (_directory, registry, entry) = fixture();
        let old = Path::new(entry.storage_locator());
        let moved = old.with_file_name("moved");
        fs::write(old.join("book.epub"), b"keep book").unwrap();
        fs::rename(old, &moved).unwrap();
        let (recovered, _, true) = registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap() else { panic!("expected relocation") };
        assert_eq!(Path::new(recovered.storage_locator()), moved);
        assert!(!old.exists());
        assert_eq!(fs::read(moved.join("book.epub")).unwrap(), b"keep book");
        assert!(!registry.asset_storage_enabled(entry.library_id()).unwrap());
        registry.remember_library_root(entry.library_id(), &storage_identity(Path::new(registry.entry(entry.library_id()).unwrap().unwrap().storage_locator())).unwrap().unwrap()).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, false)));
    }

    #[test]
    fn empty_mountpoint_and_missing_manifest_are_repaired() {
        let (_directory, registry, entry) = fixture();
        let root = Path::new(entry.storage_locator());
        fs::remove_file(root.join(platform::LIBRARY_MANIFEST_FILENAME)).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, true)));
        assert_eq!(read_library_manifest(root).unwrap().unwrap().0, *entry.library_id());
        manifest::Manifest { storage_identity: "recreated".into(), ..manifest::read_current(root).unwrap() }.write(root).unwrap();
        registry.remember_library_root(entry.library_id(), &storage_identity(Path::new(registry.entry(entry.library_id()).unwrap().unwrap().storage_locator())).unwrap().unwrap()).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, false)));
        fs::remove_dir_all(root).unwrap();
        fs::create_dir(root).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, true)));
    }

    #[test]
    fn returning_mount_with_the_same_library_and_another_storage_marker_reopens() {
        let (_directory, registry, entry) = fixture();
        let root = Path::new(entry.storage_locator());
        manifest::Manifest { storage_identity: "underlying disk".into(), ..manifest::read_current(root).unwrap() }.write(root).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, true)));
        registry.remember_library_root(entry.library_id(), &storage_identity(Path::new(registry.entry(entry.library_id()).unwrap().unwrap().storage_locator())).unwrap().unwrap()).unwrap();
        manifest::Manifest { storage_identity: "original".into(), ..manifest::read_current(root).unwrap() }.write(root).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, true)));
        registry.remember_library_root(entry.library_id(), &storage_identity(Path::new(registry.entry(entry.library_id()).unwrap().unwrap().storage_locator())).unwrap().unwrap()).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, false)));
    }

    #[test]
    fn recovery_does_not_overwrite_a_different_library() {
        let (directory, registry, entry) = fixture();
        fs::remove_dir_all(entry.storage_locator()).unwrap();
        let other = LibraryRegistry::open(directory.path().join("other-app").to_string_lossy()).unwrap();
        let replacement = other.create("Other", Some(entry.storage_locator().to_owned())).unwrap();
        assert!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).is_err());
        assert_eq!(read_library_manifest(Path::new(entry.storage_locator())).unwrap().unwrap().0, *replacement.library_id());
    }

    #[test]
    fn a_failed_recovery_requires_reopening_when_the_original_marker_returns() {
        let (_directory, registry, entry) = fixture();
        let root = Path::new(entry.storage_locator());
        let manifest = manifest::read_current(root).unwrap();
        manifest::Manifest { storage_identity: "".into(), ..manifest::read_current(root).unwrap() }.write(root).unwrap();
        assert!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).is_err());
        manifest.write(root).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, true)));
        registry.remember_library_root(entry.library_id(), &storage_identity(Path::new(registry.entry(entry.library_id()).unwrap().unwrap().storage_locator())).unwrap().unwrap()).unwrap();
        assert!(matches!(registry.recover_library_root(entry.library_id(), registry.default_library_root()).unwrap(), (_, _, false)));
    }
}
