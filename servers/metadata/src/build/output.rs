//! Publish a complete SQLite file without replacing an existing output.
use crate::*;

pub(super) struct OutputFile {
    output: PathBuf,
    temporary: PathBuf,
    retain: bool,
}

impl OutputFile {
    pub fn reserve(output: &Path, label: &str) -> Result<Self, MetadataError> {
        let mut file = Self::resumable(output, output.with_extension(format!("{label}-{}", std::process::id())))?;
        fs::OpenOptions::new().write(true).create_new(true).open(&file.temporary).map_err(error)?;
        file.retain = false;
        Ok(file)
    }

    pub fn resumable(output: &Path, temporary: PathBuf) -> Result<Self, MetadataError> {
        if output.exists() {
            return Err(MetadataError::from(format!("output already exists: {}", output.display())));
        }
        Ok(Self { output: output.to_owned(), temporary, retain: true })
    }

    pub fn path(&self) -> &Path {
        &self.temporary
    }

    pub fn publish(&self, connection: Connection) -> Result<u64, MetadataError> {
        self.verify_integrity(&connection, false)?;
        self.publish_verified(connection)
    }

    pub fn verify_integrity(&self, connection: &Connection, full: bool) -> Result<(), MetadataError> {
        let integrity: String = connection.query_row(if full { "PRAGMA main.integrity_check" } else { "PRAGMA main.quick_check" }, [], |r| r.get(0)).map_err(error)?;
        if integrity != "ok" {
            return Err(MetadataError::from(format!("database integrity check failed for {}: {integrity}", self.output.display())));
        }
        Ok(())
    }

    /// Full imports already completed their full integrity check and checkpoint.
    pub fn publish_verified(&self, connection: Connection) -> Result<u64, MetadataError> {
        drop(connection);
        fs::hard_link(&self.temporary, &self.output).map_err(error)?;
        fs::remove_file(&self.temporary).map_err(error)?;
        fs::metadata(&self.output).map(|metadata| metadata.len()).map_err(error)
    }
}

impl Drop for OutputFile {
    fn drop(&mut self) {
        if !self.retain {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}
