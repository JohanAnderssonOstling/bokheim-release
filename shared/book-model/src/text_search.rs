//! Extracted text is transient; only unit/token checkpoints enter the index.
use crate::{NormalizedRect, ReaderDestination};
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BookTextMatch {
    pub excerpt: String,
    pub excerpt_matches: Vec<Range<usize>>,
    pub target: Option<ReaderDestination>,
}

/// Ordered source parts covering a phrase, starting at a local token offset.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BookTextLocation {
    pub documents: Vec<String>,
    pub token_offset: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BookTextPart {
    pub document: String,
    pub text: String,
    /// Optional PDF character bounds, populated only for a requested result page.
    pub bounds: Vec<Option<NormalizedRect>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BookTextTarget {
    pub document: String,
    /// The excerpt shown for the hit, in characters of the document text.
    pub highlight: Range<usize>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BookTextCheckpoint {
    pub document: String,
    pub start: usize,
}

/// CPU-prepared input for one atomic FTS publication.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BookTextIndex {
    pub text: String,
    pub checkpoints: Vec<BookTextCheckpoint>,
}
