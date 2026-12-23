//! Client-owned typed protobuf sync-state format, independent of HTTP.
//!
//! Only the current typed storage version is accepted.
use crate::{BookAddition, BookFacts, BookLifecycleState, DirectoryLifecycleState, EnrichmentResult, LibraryStateEntry, ReadingPositionState};
use book_model::{
    Annotation, AnnotationAnchor, AnnotationKind, AnnotationRecurrence, AnnotationSource, AnnotationStyle, AudiobookChapter, AudiobookTrack, AudiobookTrackIndex, BookFormat, BookLocation, BookTocDocument, BookTocEntry, ChapterReadStatus,
    EpubCfi, EpubCfiScope, NormalizedRect, PdfAnnotationAnchor, PdfPageSize, PdfReaderMetadata, PdfStoredAnnotationKind, ReadProgress, RecurringScope,
};
use content_address::{BookId, ContentHash};
use library_model::DirId;
use metadata_contract::audible::{LookupRequest, RecordingEvidence};
use metadata_contract::record_transport;
use prost::Message;
use sync_common::http::{self as typed, Field, Kind, Schema, WireError, invalid, limit_exceeded, required};

use typed::encoding::Encoder;

mod generated;
mod page_columns;
use page_columns::PageColumnsProto;

pub const VERSION: u32 = sync_common::STATE_STORAGE_VERSION;
const MAX_BYTES: usize = typed::MAX_DECODED_REQUEST_BYTES;

trait Codec: Sized {
    type Proto: Message + Default + Schema;
    fn encode_fields(&self, encoder: &mut Encoder<'_>) -> Result<(), WireError>;
    fn bounded_len(&self, limit: usize) -> Result<usize, WireError> {
        // Standalone navigation sizing shares the stored-state budgets. The full
        // state pass also accounts for its enclosing messages and other fields.
        type Root = <LibraryStateEntry as Codec>::Proto;
        let mut encoder = Encoder::with_limits(Self::Proto::fields(), Root::MAX_DEPTH, Root::MAX_FIELDS, limit)?;
        self.encode_fields(&mut encoder)?;
        Ok(encoder.len())
    }
    fn from_proto(value: Self::Proto) -> Result<Self, WireError>;
}

pub fn encode(value: &LibraryStateEntry) -> Result<Vec<u8>, WireError> {
    // Bound recursion and traversal before domain validation or buffer allocation.
    let length = value.bounded_len(MAX_BYTES - 16)?;
    value.validate()?;
    typed::encode_envelope::<<LibraryStateEntry as Codec>::Proto>(VERSION, length, |encoder| value.encode_fields(encoder))
}

pub fn decode(bytes: &[u8]) -> Result<LibraryStateEntry, WireError> {
    let message = match typed::decode_message(bytes, MAX_BYTES, VERSION) {
        Ok(message) => message,
        // Earlier optional metadata fields keep their tags.
        Err(WireError::UnsupportedVersion(version @ (42 | 43))) => typed::decode_message(bytes, MAX_BYTES, version)?,
        Err(error) => return Err(error),
    };
    let value = LibraryStateEntry::from_proto(message)?;
    value.validate()?;
    Ok(value)
}

pub(crate) fn navigation_encoded_len(value: &BookTocDocument) -> Result<usize, WireError> {
    value.bounded_len(512 * 1024)
}

pub(crate) fn toc_encoded_len(value: &Vec<BookTocEntry>) -> Result<usize, WireError> {
    value.bounded_len(512 * 1024)
}
