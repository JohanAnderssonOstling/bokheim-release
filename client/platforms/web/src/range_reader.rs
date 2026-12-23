//! Owned byte-range access to browser-backed readers.

use crate::web_storage::{FileReader, StorageError};
use std::io::{Seek, SeekFrom};

/// Owns the file used by one subscription without changing its cursor.
pub struct ReaderLease {
    reader: FileReader,
}

impl ReaderLease {
    pub fn new(mut reader: FileReader) -> Result<(u64, Self), StorageError> {
        let length = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;
        Ok((length, Self { reader }))
    }

    pub fn read_range(&self, offset: u64, length: usize) -> Result<Vec<u8>, StorageError> {
        if length > 256 * 1024 {
            return Err("book range exceeds limit".into());
        }
        let mut bytes = vec![0; length];
        let mut filled = 0;
        while filled < length {
            let position = offset.checked_add(filled as u64).ok_or("book range offset overflow")?;
            let count = self.reader.read_at(position, &mut bytes[filled..])?;
            if count == 0 {
                break;
            }
            filled += count;
        }
        bytes.truncate(filled);
        Ok(bytes)
    }
}
