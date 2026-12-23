//! Read-only point lookups, per-book merging and Audible. No provider clients or keys.

use crate::schema;
use crate::*;
use metadata_contract::books::{BookEnrichmentRequest, BookEnrichmentResponse, BookFacts, MAX_BOOKS_PER_REQUEST};
use std::sync::Mutex;

pub(crate) mod alternatives;
pub(crate) mod audible;
pub(crate) mod books;
mod classification;
pub(crate) mod covers;
pub(crate) mod http;
pub(crate) mod identity;
pub(crate) mod related_isbn;
pub(crate) mod resolution;
mod sibling_subjects;
mod source_subjects;
mod subject_identity;
mod work_editions;
mod works;
pub use works::WorkLookup;

#[derive(Clone)]
pub struct MetadataService {
    pub(crate) state: Arc<ServiceState>,
}
pub(crate) struct ServiceState {
    pub(crate) database: PathBuf,
    pub(crate) works: WorkLookup,
    pub(crate) resolver: crate::source::service::Resolver,
    pub(crate) cache: Arc<Mutex<Connection>>,
    pub(crate) audible: audible::AudibleClient,
    pub(crate) snapshot: SnapshotDescription,
    pub(crate) schema_version: i64,
    pub(crate) started_at: Instant,
    pub(crate) books: EndpointMetrics,
    pub(crate) processed_items: AtomicU64,
    pub(crate) item_processing_duration_ms: AtomicU64,
}
impl MetadataService {
    /// Evaluate subject recovery without artwork or recording-provider requests.
    /// The catalogue is read-only; callers supply a separate scratch cache.
    pub async fn evaluate_subjects(&self, facts: Vec<BookFacts>) -> Result<BookEnrichmentResponse, MetadataError> {
        if facts.iter().any(|book| book.needs_cover || book.recording.is_some()) {
            return Err(MetadataError::from("subject evaluation must disable covers and recording lookups"));
        }
        let mut results = Vec::with_capacity(facts.len());
        for chunk in facts.chunks(MAX_BOOKS_PER_REQUEST) {
            results.extend(self.enrich_books(BookEnrichmentRequest { books: chunk.to_vec() }).await?.results);
        }
        Ok(BookEnrichmentResponse { policy: books::POLICY.into(), results })
    }

    pub fn open(source: &Path, cache: &Path) -> Result<Self, MetadataError> {
        Self::open_with_supplements(source, cache, None, None)
    }

    pub fn open_with_supplements(source: &Path, cache: &Path, providers: Option<&Path>, descriptions: Option<&Path>) -> Result<Self, MetadataError> {
        let mut indexes = WorkLookup::indexes().to_vec();
        indexes.push(("authorities", &crate::source::authorities::INDEX));
        indexes.push(("collections", &crate::source::collections::INDEX));
        let resolver = crate::source::service::Resolver::open_with_inputs(source, descriptions, providers, &indexes)?;
        let database = resolver.state.database.clone();
        let works = WorkLookup::with_pool(resolver.state.pool.clone());
        works.require_separate(cache)?;
        let snapshot = resolver.state.snapshot.clone();
        let d = Connection::open(cache).map_err(error)?;
        d.busy_timeout(Duration::from_secs(5)).map_err(error)?;
        d.execute_batch(schema::CACHE).map_err(error)?;
        d.execute_batch("CREATE TABLE IF NOT EXISTS resolved_cover(id TEXT PRIMARY KEY NOT NULL, bytes BLOB NOT NULL); CREATE TABLE IF NOT EXISTS cover_miss(id TEXT PRIMARY KEY NOT NULL,retry_after_ms INTEGER NOT NULL)").map_err(error)?;
        sibling_subjects::prepare_taxonomy();
        let cache = Arc::new(Mutex::new(d));
        let audible = audible::AudibleClient::with_persistent_cache(cache.clone());
        Ok(Self {
            state: Arc::new(ServiceState {
                database,
                works,
                resolver,
                cache,
                audible,
                snapshot,
                schema_version: SCHEMA_VERSION,
                started_at: Instant::now(),
                books: EndpointMetrics::default(),
                processed_items: AtomicU64::new(0),
                item_processing_duration_ms: AtomicU64::new(0),
            }),
        })
    }
    pub(crate) fn enrich_rich(&self, isbns: Vec<String>, needs_description: bool) -> Result<Vec<RichIsbnMetadataResult>, MetadataError> {
        crate::serve::http::validate_isbn_count(isbns.len())?;
        let c = self.state.resolver.connection()?;
        self.enrich_rich_on(&c, isbns, needs_description)
    }
    pub(super) fn enrich_rich_on(&self, c: &Connection, isbns: Vec<String>, needs_description: bool) -> Result<Vec<RichIsbnMetadataResult>, MetadataError> {
        let mut results = self.state.resolver.enrich_on(c, isbns)?;
        crate::source::providers::apply_many(c, &mut results)?;
        if !needs_description {
            for matched in results.iter_mut().flat_map(|answer| &mut answer.matches) {
                matched.description = None;
            }
        }
        Ok(results)
    }
}
