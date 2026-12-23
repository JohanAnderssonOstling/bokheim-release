//! File boundaries for the read-only catalogue and its indexes.
use crate::{error, Connection, MetadataError, Path, PathBuf};
use reqwest::Url;
use std::fs;

pub(crate) fn immutable_uri(path: &Path) -> Result<String, MetadataError> {
    let mut url = Url::from_file_path(path.canonicalize().map_err(error)?).map_err(|_| MetadataError::from("invalid immutable snapshot path"))?;
    // Ordinary SQLite readers observe committed in-place maintenance and WAL.
    // `immutable=1` would retain stale pages after such an update.
    url.set_query(Some("mode=ro"));
    Ok(url.into())
}

pub(crate) fn require_separate(c: &Connection, mutable: &Path, label: &str) -> Result<(), MetadataError> {
    if !mutable.exists() {
        return Ok(());
    }
    let target = mutable.canonicalize().map_err(error)?;
    // Include every attached index and supplement.
    let mut query = c.prepare("SELECT file FROM pragma_database_list WHERE file!=''").map_err(error)?;
    for path in query.query_map([], |r| r.get::<_, String>(0)).map_err(error)? {
        let immutable = PathBuf::from(path.map_err(error)?);
        let same = target == immutable;
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            let a = fs::metadata(&target).map_err(error)?;
            let b = fs::metadata(&immutable).map_err(error)?;
            same || (a.dev(), a.ino()) == (b.dev(), b.ino())
        };
        if same {
            return Err(MetadataError::from(format!("{label} database must be separate from catalogue files")));
        }
    }
    Ok(())
}
