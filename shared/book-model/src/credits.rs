//! Bibliographic value types: publisher, language, identifier, contributor,
//! and other book metadata carried by synchronized book state.
//!
//! These types are validated data, not synchronization logic; the merge
//! policy that treats a whole [`BookMetadata`] value as a single
//! last-writer-wins register lives with the mutation protocol, not here.

use crate::validation::bounded;
use crate::{BookSubject, Identifier, LanguageTag, MarcRelatorCode};
use content_address::BookId;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, io};

pub type AgentId = uuid::Uuid;
pub type AuthorId = AgentId;
pub type ContributorId = AgentId;

pub fn agent_id_from_migration_seed(seed: &[u8]) -> AgentId {
    const NAMESPACE: uuid::Uuid = uuid::Uuid::from_bytes([0x7f, 0xe7, 0x7e, 0x34, 0x29, 0x7f, 0x4a, 0xfa, 0x99, 0x8d, 0x2f, 0x86, 0xf0, 0x58, 0x7b, 0x31]);
    uuid::Uuid::new_v5(&NAMESPACE, seed)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Contributor {
    contributor_id: ContributorId,
    name: String,
    role: MarcRelatorCode,
}

impl Contributor {
    #[cfg(feature = "random-ids")]
    pub fn new(name: impl AsRef<str>, role: MarcRelatorCode) -> io::Result<Self> {
        Self::with_id(ContributorId::new_v4(), name, role)
    }

    pub fn with_id(contributor_id: ContributorId, name: impl AsRef<str>, role: MarcRelatorCode) -> io::Result<Self> {
        Ok(Self { contributor_id, name: normalized_book_text(name.as_ref())?, role })
    }

    pub const fn contributor_id(&self) -> ContributorId {
        self.contributor_id
    }

    pub const fn agent_id(&self) -> AgentId {
        self.contributor_id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub const fn role_code(&self) -> MarcRelatorCode {
        self.role
    }
}

impl<'de> Deserialize<'de> for Contributor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct EncodedContributor {
            contributor_id: ContributorId,
            name: String,
            role: MarcRelatorCode,
        }

        let encoded = EncodedContributor::deserialize(deserializer)?;
        Self::with_id(encoded.contributor_id, encoded.name, encoded.role).map_err(serde::de::Error::custom)
    }
}

/// Bibliographic metadata that accompanies the title, author credits, and
/// description carried alongside it in synchronized book state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookMetadata {
    pub identifiers: Vec<Identifier>,
    pub publishers: Vec<String>,
    pub languages: Vec<LanguageTag>,
    /// Publication year, when known.
    pub year: Option<i32>,
    pub subjects: Vec<BookSubject>,
    #[serde(default)]
    pub collections: Vec<crate::BookCollection>,
    /// First publication of the work, separate from this edition's year.
    #[serde(default)]
    pub first_publication_year: Option<i32>,
}

impl BookMetadata {
    /// Promote ISBNs embedded in uncontrolled subject metadata while preserving
    /// declarations and existing identifiers.
    pub fn infer_embedded_subject_isbns(&mut self) -> io::Result<()> {
        for subject in &self.subjects {
            if !subject.source().rsplit(':').next().is_some_and(|source| source.eq_ignore_ascii_case("subject")) || subject.authority().is_some_and(|authority| !authority.eq_ignore_ascii_case("isbn")) {
                continue;
            }
            for isbn in crate::from_text(subject.name()) {
                crate::push_isbn(&mut self.identifiers, isbn, crate::Scope::Book).map_err(|_| invalid_book_metadata())?;
            }
        }
        Ok(())
    }
}

/// Book metadata shared by inspection, library state, and synchronization.
/// Description is a separate value and is never cleared by a metadata update.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BookDetails {
    pub title: String,
    pub subtitle: Option<String>,
    pub contributors: Vec<Contributor>,
    pub book: BookMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
/// Serde is used by catalog JSON and client MessagePack; synchronized storage uses the metadata contract’s record codec.
pub struct BookRecord {
    #[serde(flatten)]
    pub metadata: BookDetails,
    pub description: String,
}

impl std::ops::Deref for BookRecord {
    type Target = BookDetails;
    fn deref(&self) -> &Self::Target {
        &self.metadata
    }
}
impl std::ops::DerefMut for BookRecord {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.metadata
    }
}

impl BookDetails {
    pub fn authors(&self) -> impl Iterator<Item = &Contributor> {
        self.contributors.iter().filter(|contributor| contributor.role_code() == MarcRelatorCode(*b"aut"))
    }
}

/// One entry in a book's own hierarchical navigation document, shared by
/// content parsing, library storage, readers, bookmarks, and annotation exports.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookTocEntry {
    pub title: String,
    pub target: crate::BookLocation,
    pub children: Vec<BookTocEntry>,
}

/// Playback timing and ZIP location for one MP3 member.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudiobookTrack {
    pub name: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub offset: u64,
    pub length: u64,
}

impl AudiobookTrack {
    pub fn valid(&self) -> bool {
        !self.name.is_empty()
            && self.name.split('/').all(|part| !part.is_empty() && part != "." && part != ".." && !part.contains('\\'))
            && self.name.to_ascii_lowercase().ends_with(".mp3")
            && self.end_ms > self.start_ms
            && self.length > 0
            && self.offset.checked_add(self.length).is_some()
    }
}

/// Transport navigation belongs to one book; offsets still require checking
/// against the actual ZIP revision opened for playback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudiobookTrackIndex {
    pub items: Vec<AudiobookTrack>,
    pub book_id: BookId,
}

impl AudiobookTrackIndex {
    pub fn valid_for(&self, book: &BookId) -> bool {
        let mut end = 0;
        let mut names = HashSet::new();
        self.book_id == *book
            && !self.items.is_empty()
            && self.items.len() <= 1024
            && self.items.iter().all(|track| {
                let valid = track.valid() && track.start_ms == end && names.insert(&track.name);
                end = track.end_ms;
                valid
            })
    }
}

/// Complete value of the navigation register. Replacement includes absence:
/// `None` clears a prior duration or track index; empty entries clear the TOC.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookTocDocument {
    pub entries: Vec<BookTocEntry>,
    pub duration_ms: Option<u64>,
    pub tracks: Option<AudiobookTrackIndex>,
}

impl BookTocDocument {
    pub fn entries(entries: Vec<BookTocEntry>) -> Self {
        Self { entries, duration_ms: None, tracks: None }
    }
}

fn invalid_book_metadata() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "book metadata must contain bounded valid text")
}

fn normalized_book_text(value: &str) -> io::Result<String> {
    let value = bounded(value).map_err(|_| invalid_book_metadata())?;
    Ok(value.split_whitespace().collect::<Vec<_>>().join(" "))
}
