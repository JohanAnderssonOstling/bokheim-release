//! Client-replica interpretation of opaque sync payloads.
//!
//! The sync service depends only on `sync-common` and never links this crate.

pub use book_model::BookDetails;
use book_model::{Annotation, BookRecord, BookTocDocument, PdfReaderMetadata};
mod enrichment;
mod library_state;
pub mod storage;
pub use enrichment::EnrichmentResult;

pub use library_state::{BookFacts, BookLifecycleState, DirectoryLifecycleState, ReadingPositionState};

use serde::{Deserialize, Serialize};

use content_address::{BookId, ContentHash};
use library_model::{DirId, FileName};
pub use sync_common::VersionKey;
use sync_common::{ConflictRank, OpaqueStateEntry, Publication, ReplicaId, ReplicaSeq, StateAddress, StatePayload, UnixMillis, Versioned};

mod directory_projection;
pub use directory_projection::{DirectoryIntent, DirectoryProjection, project_directories};

/// File facts and the latest optional enrichment for one book.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BookAddition {
    pub facts: BookFacts,
    /// File metadata while drafting; the finalized record after enrichment.
    pub record: BookRecord,
    pub navigation: Option<BookTocDocument>,
    pub pdf: Option<PdfReaderMetadata>,
    pub recording: Option<metadata_contract::audible::LookupRequest>,
    /// None means optional enrichment has not completed; file facts are already publishable.
    pub enrichment: Option<EnrichmentResult>,
}

impl BookAddition {
    /// Apply optional enrichment to the current record.
    pub fn apply_enrichment(&mut self, record: BookRecord, result: EnrichmentResult) {
        let collections = book_model::merge_collections(self.record.book.collections.iter().chain(&record.book.collections).cloned());
        let identifiers = book_model::merge_identifiers(self.record.book.identifiers.iter().chain(&record.book.identifiers).cloned());
        let languages = if self.record.book.languages.is_empty() { record.book.languages.clone() } else { self.record.book.languages.clone() };
        let publishers = if self.record.book.publishers.is_empty() { record.book.publishers.clone() } else { self.record.book.publishers.clone() };
        let year = self.record.book.year.or(record.book.year);
        let first_publication_year = self.record.book.first_publication_year.or(record.book.first_publication_year);
        // An answer naming no author never erases the authors the file declares.
        let keep_contributors = record.authors().next().is_none() && self.record.authors().next().is_some();
        self.record.metadata.book = record.metadata.book;
        self.record.book.collections = collections;
        self.record.book.identifiers = identifiers;
        self.record.book.languages = languages;
        self.record.book.publishers = publishers;
        self.record.book.year = year;
        self.record.book.first_publication_year = first_publication_year;
        if !keep_contributors {
            self.record.metadata.contributors = record.metadata.contributors;
        }
        if self.record.description.trim().is_empty() {
            self.record.description = record.description;
        }
        self.enrichment = Some(match (self.enrichment.take(), result) {
            (Some(EnrichmentResult::Found { toc: previous_toc, cover_id: previous_cover }), EnrichmentResult::Found { toc, cover_id }) => EnrichmentResult::Found { toc: toc.or(previous_toc), cover_id: cover_id.or(previous_cover) },
            (Some(previous @ EnrichmentResult::Found { .. }), EnrichmentResult::NoMatch) => previous,
            (_, result) => result,
        });
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LibraryStateEntry {
    DirectoryName {
        dir_id: DirId,
        name: FileName,
    },
    DirectoryParent {
        dir_id: DirId,
        parent_id: DirId,
    },
    DirectoryLifecycle {
        dir_id: DirId,
        value: DirectoryLifecycleState,
    },
    BookLifecycle {
        book_id: BookId,
        value: BookLifecycleState,
    },
    Placement {
        dir_id: DirId,
        book_id: BookId,
        present: bool,
        origin_folder_id: Option<String>,
    },
    ReadingPosition {
        book_id: BookId,
        value: ReadingPositionState,
    },
    Annotation {
        value: Annotation,
    },
    BookAdd {
        book_id: BookId,
        value: BookAddition,
    },
    ChapterReadStatus {
        book_id: BookId,
        value: book_model::ChapterReadStatus,
    },
    /// Byte revision fixed by the first successful upload.
    BookContent {
        book_id: BookId,
        checksum: ContentHash,
        size_bytes: Option<u64>,
        pdf: Option<PdfReaderMetadata>,
    },
}

/// A publication uses the same envelope whether its state is decoded or opaque.
pub type StatePublication = Publication<LibraryStateEntry>;

impl LibraryStateEntry {
    /// Identity is projected from the entry, never kept in a parallel enum.
    pub fn address(&self) -> StateAddress {
        let (entity_key, entity_subkey) = match self {
            Self::DirectoryName { dir_id, .. } | Self::DirectoryParent { dir_id, .. } | Self::DirectoryLifecycle { dir_id, .. } => (dir_id.to_string().into(), String::new()),
            Self::Placement { book_id, dir_id, .. } => ((*book_id).into(), dir_id.to_string()),
            Self::Annotation { value } => (value.id.clone().into(), String::new()),
            Self::BookLifecycle { book_id, .. } | Self::ReadingPosition { book_id, .. } | Self::ChapterReadStatus { book_id, .. } | Self::BookAdd { book_id, .. } | Self::BookContent { book_id, .. } => ((*book_id).into(), String::new()),
        };
        StateAddress { kind: self.kind().to_owned(), entity_key, entity_subkey }
    }

    /// The book this value belongs to. The service purges and accounts by it.
    pub fn book(&self) -> Option<content_address::BookId> {
        match self {
            Self::DirectoryName { .. } | Self::DirectoryParent { .. } | Self::DirectoryLifecycle { .. } => None,
            Self::Annotation { value, .. } => Some(value.book_id),
            Self::BookLifecycle { book_id, .. } | Self::Placement { book_id, .. } | Self::ReadingPosition { book_id, .. } | Self::ChapterReadStatus { book_id, .. } | Self::BookAdd { book_id, .. } | Self::BookContent { book_id, .. } => {
                Some(*book_id)
            }
        }
    }

    /// Construct a new authored state and its initial publication.
    pub fn publication(self, replica_id: ReplicaId, changed_at: UnixMillis, sequence: ReplicaSeq) -> StatePublication {
        let version = VersionKey::new(changed_at, self.conflict_rank(), replica_id, sequence);
        Publication { publisher_seq: sequence, state: Versioned { value: self, version } }
    }

    pub fn validate(&self) -> Result<(), sync_common::transport::WireError> {
        use sync_common::transport::WireError;
        let invalid = |message: &str| WireError::Decode(message.to_owned());
        match self {
            Self::BookContent { book_id, pdf, size_bytes, .. } => {
                if size_bytes.is_some_and(|size| size == 0 || size > i64::MAX as u64) {
                    return Err(invalid("invalid canonical book length"));
                }
                if pdf.as_ref().is_some_and(|pdf| !pdf.valid_for(book_id)) {
                    return Err(invalid("invalid canonical PDF reader metadata"));
                }
            }

            Self::ReadingPosition { value: ReadingPositionState { location, .. }, .. } => {
                location.validate().map_err(|error| invalid(&error.to_string()))?;
            }
            Self::Annotation { value, .. } => {
                value.validate().map_err(|error| invalid(&error.to_string()))?;
            }
            Self::BookAdd { book_id, value } => {
                if let Some(EnrichmentResult::Found { toc: Some(entries), .. }) = &value.enrichment {
                    storage::toc_encoded_len(entries)?;
                }
                if value.facts.added_at > i64::MAX as u64 {
                    return Err(invalid("book addition timestamp exceeds storage range"));
                }
                if value.pdf.as_ref().is_some_and(|pdf| !pdf.valid_for(book_id)) {
                    return Err(invalid("invalid PDF reader metadata"));
                }
                if let Some(navigation) = &value.navigation {
                    validate_navigation(navigation, book_id)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Rank used inside [`VersionKey`]. Destructive updates in unconditional
    /// registers win an exact timestamp tie.
    pub fn conflict_rank(&self) -> ConflictRank {
        match self {
            Self::Placement { present: false, .. } => ConflictRank::Delete,
            Self::DirectoryLifecycle { value: DirectoryLifecycleState::Deleted, .. } | Self::BookLifecycle { value: BookLifecycleState::Deleted { .. }, .. } | Self::Annotation { value: Annotation { deleted: true, .. } } => {
                ConflictRank::Delete
            }
            Self::DirectoryLifecycle { value: DirectoryLifecycleState::Purged, .. } | Self::BookLifecycle { value: BookLifecycleState::Purged, .. } => ConflictRank::Purge,
            _ => ConflictRank::Update,
        }
    }
}

impl StatePayload for LibraryStateEntry {
    fn recognizes_kind(kind: &str) -> bool {
        Self::is_known_kind(kind)
    }

    fn into_entry(self) -> Result<OpaqueStateEntry, sync_common::transport::WireError> {
        Ok(OpaqueStateEntry { address: self.address(), book: self.book(), bytes: storage::encode(&self)? })
    }

    fn decode_entry(entry: &OpaqueStateEntry) -> Result<Self, sync_common::transport::WireError> {
        use sync_common::transport::WireError;
        if !Self::recognizes_kind(&entry.address.kind) {
            return Err(WireError::Decode("unknown state kind".into()));
        }
        let value = storage::decode(&entry.bytes)?;
        if value.address() != entry.address || value.book() != entry.book {
            return Err(WireError::Decode("state envelope does not match its value".to_owned()));
        }
        Ok(value)
    }

    fn validate_version(&self, version: &VersionKey) -> Result<(), sync_common::transport::WireError> {
        if version.conflict_rank != self.conflict_rank() {
            return Err(sync_common::transport::WireError::Decode("state version rank does not match its value".into()));
        }
        Ok(())
    }
}

fn validate_navigation(value: &BookTocDocument, book_id: &BookId) -> Result<(), sync_common::transport::WireError> {
    use sync_common::transport::WireError;
    if value.duration_ms.is_some_and(|duration| duration > i64::MAX as u64) {
        return Err(WireError::Decode("audiobook duration exceeds storage range".into()));
    }
    if value.tracks.as_ref().is_some_and(|index| !index.valid_for(book_id) || index.items.last().map(|track| track.end_ms) != value.duration_ms) {
        return Err(WireError::Decode("invalid audiobook track index".into()));
    }
    storage::navigation_encoded_len(value)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use book_model::BookLocation;

    #[test]
    fn canonical_content_uses_its_current_persisted_discriminant() {
        let value = LibraryStateEntry::BookContent { book_id: BookId::from_bytes([7; 32]), checksum: ContentHash::from_bytes([8; 32]), size_bytes: Some(42), pdf: None };
        let encoded = sync_common::wire::encode(&value).unwrap();
        assert_eq!(encoded[sync_common::wire::encode(&()).unwrap().len()], 9);
        assert_eq!(sync_common::wire::decode::<LibraryStateEntry>(&encoded, 1024).unwrap(), value);
        let mut removed = sync_common::wire::encode(&()).unwrap();
        removed.push(10);
        assert!(sync_common::wire::decode::<LibraryStateEntry>(&removed, 1024).is_err());
    }

    #[test]
    fn replicas_require_current_storage_format() {
        let publication = LibraryStateEntry::DirectoryName { dir_id: DirId::from_u128(1), name: "Retained".into() }.publication(ReplicaId::from_u128(2), 3, ReplicaSeq::new(4).unwrap());
        let mut stored: Versioned<OpaqueStateEntry> = publication.into_opaque().unwrap().state;
        stored.value.bytes[1] = 33;
        assert!(matches!(sync_common::state_encoding::decode_known::<LibraryStateEntry>(&stored), Err(sync_common::transport::WireError::UnsupportedVersion(33))));
    }

    #[test]
    fn additions_can_be_published_before_and_after_enrichment() {
        assert!(!LibraryStateEntry::recognizes_kind("enrichment"));
        let mut addition = BookAddition {
            facts: BookFacts { added_at: 1, format: book_model::BookFormat::Epub },
            record: BookRecord { metadata: Default::default(), description: String::new() },
            navigation: None,
            pdf: None,
            recording: None,
            enrichment: None,
        };
        let publish = |value| LibraryStateEntry::BookAdd { book_id: BookId::from_bytes([0xff; 32]), value }.publication(ReplicaId::from_u128(1), 0, ReplicaSeq::new(1).unwrap());
        let draft = publish(addition.clone());
        assert!(draft.into_opaque().is_ok());
        addition.enrichment = Some(EnrichmentResult::NoMatch);
        let complete = publish(addition);
        assert!(complete.into_opaque().is_ok());
    }

    #[test]
    fn chapter_completion_has_a_separate_register_and_preserves_reading_position_encoding() {
        #[derive(Serialize)]
        struct LegacyPosition {
            location: BookLocation,
            progress: f32,
        }
        let position = ReadingPositionState { location: BookLocation::Audiobook(1500), progress: book_model::ReadProgress::new(30.0).unwrap() };
        let legacy = LegacyPosition { location: position.location.clone(), progress: position.progress.value() };
        assert_eq!(sync_common::wire::encode(&position).unwrap(), sync_common::wire::encode(&legacy).unwrap());
        let status = LibraryStateEntry::ChapterReadStatus { book_id: BookId::from_bytes([7; 32]), value: book_model::ChapterReadStatus::default() };
        let encoded = sync_common::wire::encode(&status).unwrap();
        assert_eq!(sync_common::wire::decode::<LibraryStateEntry>(&encoded, sync_common::wire::MAX_DECODED_REQUEST_BYTES).unwrap(), status);
        assert_eq!(status.address().kind, "chapter_read_status");
        let key = status.address().entity_key;
        assert_eq!(sync_common::StateKey::from_storage("chapter_read_status", key.as_bytes()).unwrap(), key);
    }
}
