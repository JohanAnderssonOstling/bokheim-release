//! Book metadata, reading locations, annotations, and publication facts shared by clients and servers.

mod annotations;
mod audiobook;
pub mod book_format;
mod canonical;
mod chapter_read;
mod collections;
mod credits;
pub use collections::{BookCollection, CollectionId, merge_collections, parse_collection_values};
mod file_order;
mod identifier;
mod language;
mod marc;
mod names;
mod normalized_rect;
mod pdf;
pub use normalized_rect::NormalizedRect;
pub use pdf::{PdfPageSize, PdfReaderMetadata, PdfStoredAnnotation, PdfStoredAnnotationKind};
mod reader_destination;
mod reading;
pub use reader_destination::ReaderDestination;
mod search_text;
mod text_search;
pub use text_search::{BookTextCheckpoint, BookTextIndex, BookTextLocation, BookTextMatch, BookTextPart, BookTextTarget};
mod location;
mod subject;
mod titles;
pub use location::BookLocation;
mod validation;
mod year;

pub use annotations::{AliasError, Annotation, AnnotationAnchor, AnnotationKind, AnnotationRecurrence, AnnotationSource, AnnotationStyle, PdfAnnotationAnchor, RecurringScope, parse_annotation_color};
pub use audiobook::{AudiobookChapter, ChapterOrigin, audiobook_chapter_display_title};
pub use book_format::{BookFormat, BookKind};
pub use canonical::{IsbnMatch, IsbnSource, canonical_doi, canonical_isbn, canonical_uuid, from_content_candidate, from_text, isbn_matches};
pub use chapter_read::ChapterReadStatus;
pub use content_address::BookId;
pub use credits::{AgentId, AudiobookTrack, AudiobookTrackIndex, AuthorId, BookDetails, BookMetadata, BookRecord, BookTocDocument, BookTocEntry, Contributor, ContributorId, agent_id_from_migration_seed};
pub use file_order::natural_cmp;
pub use identifier::{Identifier, Scheme, Scope, from_metadata_value, merge_identifiers, push_isbn};
pub use language::{LanguageTag, base_language};
pub use marc::{AUTHOR_MARC_RELATOR_CODE, CONTRIBUTOR_MARC_RELATOR_CODE, MarcRelatorCode, NARRATOR_MARC_RELATOR_CODE, marc_relator_code_from_metadata_role};
pub use names::{author_suffix, comparison_key, given_name_first, looks_like_organization, recognized_suffix};
pub use reading::{EpubCfi, EpubCfiScope, ReadProgress, layout_fraction_progress, page_progress};
pub use search_text::{normalize_search_text, normalized_substring_match};
pub use subject::BookSubject;
pub use titles::{browse_text, display_title, search_title};
pub use year::unique_book_year;

/// A non-negative Unix timestamp measured in milliseconds.
pub type UnixMillis = u64;
