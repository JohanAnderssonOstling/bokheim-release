//! Ingest a native book already present on disk, whether copied or discovered.

use std::io::{self, Seek};
use std::path::{Path, PathBuf};

use book_inspection::InspectedBook;
use book_model::BookFormat;
use client_platform_runtime::executor;
use content_address::{BookId, hash_reader_with_size};
use cpu_contract::{CpuHost, Inspect, as_cpu_reader, submit_book};
use library_database::{BookInspectionPlan, BookObservation};
use library_model::{CopiedFileContent, ObservedBookContent};

/// A verified revision kept open until identity lookup and inspection finish.
pub struct VerifiedBook {
    pub observation: BookObservation,
    pub size_bytes: u64,
    pub fingerprint: u64,
    path: PathBuf,
    name: String,
    source: VerifiedSource,
}

enum VerifiedSource {
    File(client_platform_runtime::filesystem::File),
    Folder { manifest: audiobook_archive::ContentManifest, tracks: Vec<audiobook_archive::SourceFile> },
}

impl VerifiedBook {
    /// Reuse saved facts, or inspect this verified revision with the same reader.
    pub async fn inspect(self, host: &dyn CpuHost, plan: BookInspectionPlan) -> io::Result<Option<InspectedBook>> {
        let Self { observation, fingerprint, path, name, source, .. } = self;
        let format = observation.format;
        let folder = matches!(&source, VerifiedSource::Folder { .. });
        let inspection = if plan.inspect {
            Some(match source {
                VerifiedSource::File(reader) => {
                    let identity = BookId::from_initial_content(observation.content.byte_checksum().expect("verified file checksum"));
                    submit_book(host, Inspect { source_name: name.clone(), format, book_id: Some(identity), cached_pdf: plan.cached_pdf, declared_pdf: None }, as_cpu_reader(reader)).await.map_err(io::Error::other)?
                }
                VerifiedSource::Folder { manifest, tracks } => {
                    let path = path.clone();
                    let name = name.clone();
                    executor::run_blocking(move || {
                        book_inspection::inspect_audiobook_folder_content(Path::new(&name), &path, &manifest.tracks, &tracks, |path| library_files::filesystem::open(path)).map_err(io::Error::other)
                    })
                    .await
                    .map_err(io::Error::other)??
                }
            })
        } else {
            None
        };
        // Identity lookup and inspection must describe the same file revision.
        executor::run_blocking(move || if folder { require_folder_unchanged(&path, fingerprint) } else { require_unchanged(&path, fingerprint) }).await.map_err(io::Error::other)??;
        Ok(inspection)
    }
}

/// Reuse a matching copied checksum or hash the open file before inspection.
pub async fn verify_file(path: PathBuf, name: String, copied: Option<CopiedFileContent>) -> io::Result<VerifiedBook> {
    executor::run_blocking(move || {
        let format = BookFormat::from_file_name(&name).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unsupported book format"))?;
        let mut reader = library_files::filesystem::open(&path)?;
        let revision = library_files::filesystem::open_file_fingerprint(&reader)?;
        let fingerprint = fingerprint_with_audio(&path, revision)?;
        let (checksum, size_bytes) = match copied.filter(|copied| copied.fingerprint == revision) {
            Some(copied) => (copied.checksum, reader.metadata()?.len()),
            None => hash_reader_with_size(&mut reader)?,
        };
        if size_bytes == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "empty book"));
        }
        reader.rewind()?;
        let source_identity = if format == BookFormat::Pdf {
            let identity = book_inspection::pdf_source_identity::read(&mut reader).ok().flatten();
            reader.rewind()?;
            identity
        } else {
            None
        };
        let content = if format == BookFormat::Mp3Folder {
            let content_hash = audiobook_archive::archive_content_hash(&mut reader)?.into();
            reader.rewind()?;
            ObservedBookContent::Audiobook { content_hash, archive_checksum: Some(checksum) }
        } else {
            ObservedBookContent::File(checksum)
        };
        if fingerprint_with_audio(&path, library_files::filesystem::open_file_fingerprint(&reader)?)? != fingerprint {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "book changed during verification"));
        }
        Ok(VerifiedBook { observation: BookObservation { content, source_identity, format, known: None }, size_bytes, fingerprint, path, name, source: VerifiedSource::File(reader) })
    })
    .await
    .map_err(io::Error::other)?
}

/// Hash MP3 members and sidecars without creating a transport archive.
pub async fn verify_audiobook_folder(path: PathBuf, name: String) -> io::Result<VerifiedBook> {
    executor::run_blocking(move || {
        let mut inventory = audiobook_folder::FolderInventory::read(&path)?;
        let tracks = inventory.tracks()?;
        if tracks.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "audiobook folder has no MP3 tracks"));
        }
        let fingerprint = library_files::filesystem::audiobook_inventory_fingerprint(&mut inventory, &tracks)?;
        require_folder_unchanged(&path, fingerprint)?;
        let manifest = inventory.content_with_reader(&tracks, |path| library_files::filesystem::open(path))?;
        require_folder_unchanged(&path, fingerprint)?;
        let content = ObservedBookContent::Audiobook { content_hash: manifest.checksum.into(), archive_checksum: None };
        Ok(VerifiedBook {
            observation: BookObservation { content, source_identity: None, format: BookFormat::Mp3Folder, known: None },
            size_bytes: manifest.archive_size,
            fingerprint,
            path,
            name,
            source: VerifiedSource::Folder { manifest, tracks },
        })
    })
    .await
    .map_err(io::Error::other)?
}

fn require_folder_unchanged(path: &Path, fingerprint: u64) -> io::Result<()> {
    if library_files::filesystem::audiobook_fingerprint(path)? != fingerprint {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "audiobook folder changed during inspection"));
    }
    Ok(())
}

fn require_unchanged(path: &Path, fingerprint: u64) -> io::Result<()> {
    if self::fingerprint(path)? != fingerprint {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "book changed during ingestion"));
    }
    Ok(())
}

/// Revision used by ingestion and scanning, including M4B sibling artwork.
pub fn fingerprint(path: &Path) -> std::io::Result<u64> {
    fingerprint_with_audio(path, library_files::filesystem::fingerprint(path)?)
}

fn fingerprint_with_audio(path: &Path, audio: u64) -> io::Result<u64> {
    if !path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| extension.eq_ignore_ascii_case("m4b")) {
        return Ok(audio);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&audio.to_le_bytes());
    if let Some(cover) = audiobook_folder::discover_m4b_cover(path)? {
        hasher.update(cover.name.as_bytes());
        hasher.update(&library_files::filesystem::fingerprint(cover.path)?.to_le_bytes());
    }
    let [a, b, c, d, e, f, g, h, ..] = *hasher.finalize().as_bytes();
    Ok(u64::from_le_bytes([a, b, c, d, e, f, g, h]))
}
