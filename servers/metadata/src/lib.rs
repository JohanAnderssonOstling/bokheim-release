use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use metadata_contract::{AuthorMetadata, AuthorityIdentifier, RichWorkMetadataMatch, SubjectHeading};
use metadata_contract::{
    Classification, ClassificationScheme, EditionIdentityMatch, EditionIdentityQuery, EditionTitleMatch, EvidenceScope, IdentityStatus, LookupStatus, MAX_ISBNS_PER_REQUEST, MAX_REQUEST_BYTES, RichIsbnMetadataResult, SnapshotDescription,
};
use r2d2::Pool;
use r2d2::PooledConnection;
use r2d2_sqlite::SqliteConnectionManager;
#[cfg(feature = "builder")]
use rusqlite::OptionalExtension;
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[cfg(feature = "builder")]
use std::time::SystemTime;

const SCHEMA_VERSION: i64 = 1;
const MAX_TITLE_SUBSTRINGS_PER_QUERY: usize = 64;
// Scheme 1 is reserved for legacy Dewey rows; readers ignore it.
const LCC_SCHEME: i64 = 2;
const QUERY_CONCURRENCY: u32 = 4;

// Check often enough to retain the query deadline without adding noticeable
// callback overhead to large enrichment batches.

const READ_CACHE_KIB: usize = 16_384;
const READ_MMAP_BYTES: usize = 67_108_864;
const BULK_EVIDENCE_IDS_PER_QUERY: usize = 30_000;

#[derive(Default)]
struct EndpointMetrics {
    requests: AtomicU64,
    errors: AtomicU64,
    in_flight: AtomicU64,
    total_duration_ms: AtomicU64,
}

type QueryConnection = PooledConnection<SqliteConnectionManager>;

#[derive(Serialize)]
struct EndpointMetricsSnapshot {
    requests: u64,
    errors: u64,
    in_flight: u64,
    total_duration_ms: u64,
    average_duration_ms: f64,
}

pub type MetadataError = Box<dyn std::error::Error + Send + Sync>;

fn poisoned<T>(error: std::sync::PoisonError<T>) -> MetadataError {
    error.to_string().into()
}

mod query;

mod source;
pub(crate) fn error(error: impl Into<MetadataError>) -> MetadataError {
    error.into()
}
#[cfg(feature = "builder")]
pub use build::import::{import_collections, import_description_snapshot, import_edition_descriptions, import_snapshot, import_snapshot_with_series, import_subject_editions};
pub(crate) use source::{classification_similarity_keys, open_library_id, sql_placeholders};

pub(crate) use query::query_connection;
pub use serve::http::app;
mod isbn;
pub(crate) use isbn::Isbn13;

#[cfg(all(test, feature = "builder"))]
pub(crate) use build::authority_ingestion::ingest_wikidata_authorities;

#[cfg(feature = "builder")]
mod build;
mod schema;
mod snapshot;
#[cfg(feature = "builder")]
pub use build::{import_authorities, index_authorities, index_work_editions, index_work_search};
mod serve;
pub use serve::{MetadataService, WorkLookup};
