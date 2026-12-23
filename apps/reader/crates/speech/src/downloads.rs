//! Stream verified archives to disk and publish complete voice directories.
use crate::{CatalogVoice, SpeechError, language_base};
use flate2::read::GzDecoder;
use fs2::FileExt;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use update_protocol::{Artifact, stage_verified};

static DOWNLOAD_DIRECTORY: OnceLock<PathBuf> = OnceLock::new();

/// Android supplies its private, non-backup directory before the reader opens.
pub fn set_download_directory(directory: PathBuf) {
    let _ = DOWNLOAD_DIRECTORY.set(directory);
}

fn download_root() -> PathBuf {
    DOWNLOAD_DIRECTORY.get().cloned().unwrap_or_else(|| {
        let data = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("LOCALAPPDATA").map(PathBuf::from))
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("."));
        data.join("bokheim/tts/downloads")
    })
}

pub fn downloaded_directory(model: &CatalogVoice) -> PathBuf {
    download_root().join(&model.id).join(&model.version)
}

fn complete(directory: &Path, model: &CatalogVoice) -> bool {
    fs::read_to_string(directory.join(".download-sha256")).is_ok_and(|hash| hash == model.sha256)
        && directory.join(&model.model_file).is_file()
        && ["tokens.txt", "espeak-ng-data/phondata", "espeak-ng-data/phonindex", "espeak-ng-data/phontab", "espeak-ng-data/intonations"].iter().all(|name| directory.join(name).is_file())
        && directory.join("espeak-ng-data").join(format!("{}_dict", language_base(&model.phonemizer))).is_file()
}

pub fn is_model_installed(model: &CatalogVoice) -> bool {
    complete(&downloaded_directory(model), model)
}

/// Run on a background worker. Only catalogue URLs and checksums are accepted.
/// Temporary files are removed on failure; existing installations are preserved.
pub fn download_model(model: &CatalogVoice, mut progress: impl FnMut(u64, u64)) -> Result<(), SpeechError> {
    let root = download_root();
    fs::create_dir_all(&root).map_err(SpeechError::operation)?;
    let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(root.join("download.lock")).map_err(SpeechError::operation)?;
    lock.try_lock_exclusive().map_err(|error| SpeechError::operation(error).context("Another voice download is active"))?;
    let destination = downloaded_directory(model);
    if complete(&destination, model) {
        return Ok(());
    }
    // Remove only our abandoned staging directories while holding the lock.
    for entry in fs::read_dir(&root).map_err(SpeechError::operation)? {
        let entry = entry.map_err(SpeechError::operation)?;
        if entry.file_name().to_string_lossy().starts_with("voice-download-") && entry.file_type().map_err(SpeechError::operation)?.is_dir() {
            fs::remove_dir_all(entry.path()).map_err(SpeechError::operation)?;
        }
    }
    let needed = model.bytes + model.unpacked_bytes_limit + 8 * 1024 * 1024;
    if fs2::available_space(&root).map_err(SpeechError::operation)? < needed {
        return Err("There is not enough free space to download this voice.".into());
    }
    let staging = tempfile::Builder::new().prefix("voice-download-").tempdir_in(&root).map_err(SpeechError::operation)?;
    let archive_path = staging.path().join("voice.tar.gz");
    let client = http_response::blocking_client_builder().https_only(true).user_agent("Bokheim voice download").connect_timeout(Duration::from_secs(15)).timeout(Duration::from_secs(30 * 60)).build().map_err(SpeechError::operation)?;
    let response = client.get(&model.download_url).send().and_then(reqwest::blocking::Response::error_for_status).map_err(SpeechError::operation)?;
    let artifact = Artifact { url: model.download_url.clone(), bytes: model.bytes, sha256: model.sha256.clone() };
    progress(0, model.bytes);
    stage_verified(response, &archive_path, &staging.path().join("voice.part"), &artifact, progress)?;
    let unpacked = staging.path().join(&model.id);
    let mut archive = tar::Archive::new(GzDecoder::new(File::open(archive_path).map_err(SpeechError::operation)?));
    let mut total = 0u64;
    for (index, entry) in archive.entries().map_err(SpeechError::operation)?.enumerate() {
        let mut entry = entry.map_err(SpeechError::operation)?;
        let path = entry.path().map_err(SpeechError::operation)?.into_owned();
        let kind = entry.header().entry_type();
        if index >= 4096 || !path.starts_with(&model.id) || !(kind.is_file() || kind.is_dir()) {
            return Err("The voice archive contains an invalid entry.".into());
        }
        total = total.checked_add(entry.size()).filter(|total| *total <= model.unpacked_bytes_limit).ok_or("The voice archive is too large.")?;
        // tar checks the destination path and prevents extraction outside staging.
        if !entry.unpack_in(staging.path()).map_err(SpeechError::operation)? {
            return Err("The voice archive contains an invalid path.".into());
        }
        if kind.is_file() {
            OpenOptions::new().write(true).open(staging.path().join(path)).and_then(|file| file.sync_all()).map_err(SpeechError::operation)?;
        }
    }
    let mut marker = File::create(unpacked.join(".download-sha256")).map_err(SpeechError::operation)?;
    marker.write_all(model.sha256.as_bytes()).map_err(SpeechError::operation)?;
    marker.sync_all().map_err(SpeechError::operation)?;
    if !complete(&unpacked, model) {
        return Err("The voice archive is incomplete.".into());
    }
    fs::create_dir_all(destination.parent().ok_or("Invalid voice directory.")?).map_err(SpeechError::operation)?;
    // A complete edition returned above. Only an incomplete copy can remain here;
    // other installed versions have separate directories.
    if destination.exists() {
        fs::remove_dir_all(&destination).map_err(SpeechError::operation)?;
    }
    fs::rename(&unpacked, &destination).map_err(SpeechError::operation)?;
    Ok(())
}
