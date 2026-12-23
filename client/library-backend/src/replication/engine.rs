//! State synchronization against the library database.

use crate::database::LibraryDatabase;
use crate::replication::error::SyncError;
use crate::replication::state_sync;
use content_address::BookId;
use library_database::OutboxScan;
use library_model::LibraryId;
use std::collections::HashSet;
use sync_common::{validate_pull_batch, validate_push_response, MutationIssue, OpaquePublication, PushBatcher, PushMutationsResponse, ReplicaId, ReplicaSeq, SyncCursor};
use url::Url;

struct SubmittedBatch {
    ids: Vec<ReplicaSeq>,
    creations: Vec<(ReplicaSeq, BookId)>,
}

impl SubmittedBatch {
    fn new(mutations: &[OpaquePublication]) -> Self {
        Self {
            ids: mutations.iter().map(|mutation| mutation.publisher_seq).collect(),
            creations: mutations.iter().filter(|mutation| mutation.state.value.address.kind == "book_lifecycle").filter_map(|mutation| mutation.state.value.address.entity_key.book().map(|book| (mutation.publisher_seq, book))).collect(),
        }
    }

    fn defer_rejected_fields(&self, remaining: &mut Outgoing, response: &PushMutationsResponse) {
        if self.creations.is_empty() || response.rejected.is_empty() {
            return;
        }
        let rejected: HashSet<_> = response.rejected.iter().map(|rejection| rejection.publisher_seq).collect();
        let books = self.creations.iter().filter(|(id, _)| rejected.contains(id)).map(|(_, book)| *book).collect::<Vec<_>>();
        remaining.batches.defer_book_fields(&books);
    }
}

#[derive(Default)]
struct Outgoing {
    scan: Option<OutboxScan>,
    batches: PushBatcher,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PullPolicy {
    Ignore,
    Apply,
}

pub struct SyncEngine<'a> {
    pub(crate) database: &'a LibraryDatabase,
    pub(crate) http_client: &'a reqwest::Client,
    pub(crate) library_id: LibraryId,
    pub(crate) replica_id: ReplicaId,
    pub(crate) server_url: &'a Url,
    pub(crate) access_token: &'a str,
}

impl SyncEngine<'_> {
    /// Publish only committed local mutations. Exchange replies may contain a
    /// pull page, but an inactive library must neither apply nor advance it.
    pub async fn drain_outbox(&self) -> Result<(), SyncError> {
        let (_, mut remaining) = self.prepare_exchange().await?;
        self.exchange_until_idle(SyncCursor::default(), &mut remaining, PullPolicy::Ignore).await
    }

    pub async fn synchronize(&self) -> Result<(), SyncError> {
        if self.database.query(|database| database.sync_cursor_recovery_pending()).await? {
            self.resume_cursor_recovery().await?;
        }
        for attempt in 0..2 {
            let (cursor, remaining) = self.prepare_exchange().await?;
            match self.exchange_prepared(cursor, remaining).await {
                Ok(()) => return Ok(()),
                Err(SyncError::CursorRejected) if attempt == 0 => {
                    self.database.run(|database| database.sync_begin_cursor_recovery()).await?;
                    self.resume_cursor_recovery().await?;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("cursor recovery retry must return")
    }

    async fn resume_cursor_recovery(&self) -> Result<(), SyncError> {
        let mut remaining = Outgoing::default();
        self.exchange_until_idle(SyncCursor::default(), &mut remaining, PullPolicy::Apply).await?;
        let mut after = None;
        loop {
            let (next, _) = self.database.run(move |database| database.sync_recover_state_page(after.as_ref())).await?;
            if next.is_none() {
                break;
            }
            after = next;
            // Commit each page before yielding to keep the browser responsive.
            tokio::task::yield_now().await;
            #[cfg(target_arch = "wasm32")]
            client_platform_runtime::executor::sleep(std::time::Duration::from_millis(1)).await.map_err(library_database::DatabaseError::from)?;
        }
        Ok(())
    }

    async fn exchange_prepared(&self, starting_cursor: SyncCursor, mut remaining: Outgoing) -> Result<(), SyncError> {
        self.exchange_until_idle(starting_cursor, &mut remaining, PullPolicy::Apply).await
    }

    async fn prepare_exchange(&self) -> Result<(SyncCursor, Outgoing), SyncError> {
        Ok(self
            .database
            .run(|database| {
                let cursor = database.sync_pull_cursor()?;
                let remaining = Outgoing { scan: Some(database.sync_outbox_scan()?), ..Default::default() };
                Ok((cursor, remaining))
            })
            .await?)
    }

    async fn next_push_batch(&self, remaining: &mut Outgoing) -> Result<Vec<OpaquePublication>, SyncError> {
        while !remaining.batches.has_batch() {
            let Some(mut scan) = remaining.scan.take() else { break };
            let (page, scan) = self.database.run(move |database| Ok((database.sync_next_outbox_page(&mut scan)?, scan))).await?;
            if page.is_empty() {
                break;
            }
            remaining.scan = Some(scan);
            // Pages are bounded by SQLite; the existing batcher owns their
            // publications and enforces the request limits when draining them.
            for publication in page {
                remaining.batches.push(publication).map_err(SyncError::failed)?;
            }
        }
        let issues = remaining.batches.take_untransmittable().into_iter().map(MutationIssue::Untransmittable).collect::<Vec<_>>();
        self.record_issues(issues).await?;
        Ok(remaining.batches.next_batch())
    }

    async fn prepare_acknowledgements(&self, submitted: &SubmittedBatch, response: &PushMutationsResponse) -> Result<Vec<ReplicaSeq>, SyncError> {
        let validated = validate_push_response(&submitted.ids, response).map_err(SyncError::failed)?;
        self.record_issues(validated.issues).await?;
        Ok(validated.completed)
    }

    async fn exchange_until_idle(&self, mut cursor: SyncCursor, remaining: &mut Outgoing, pull: PullPolicy) -> Result<(), SyncError> {
        let mut requested = self.next_push_batch(remaining).await?;
        if requested.is_empty() && pull == PullPolicy::Ignore {
            return Ok(());
        }
        loop {
            let submitted = SubmittedBatch::new(&requested);
            let response = sync_transport::exchange_changes(self.http_client, self.server_url, self.access_token, self.library_id, self.replica_id, requested, cursor).await?;
            let acknowledgements = self.prepare_acknowledgements(&submitted, &response.push).await?;
            let has_more = pull == PullPolicy::Apply && response.pull.has_more;
            if pull == PullPolicy::Apply {
                if let Err(error) = validate_pull_batch(&response.pull, cursor) {
                    // Preserve the old failure policy: a malformed pull response
                    // must not discard independently valid push acknowledgments.
                    state_sync::acknowledge(self.database, &acknowledgements).await?;
                    return Err(SyncError::failed(error));
                }
                cursor = response.pull.next_cursor;
                state_sync::apply_response(self.database, &acknowledgements, response.pull).await?;
            } else {
                state_sync::acknowledge(self.database, &acknowledgements).await?;
            }
            submitted.defer_rejected_fields(remaining, &response.push);
            requested = self.next_push_batch(remaining).await?;
            if requested.is_empty() && !has_more {
                return Ok(());
            }
        }
    }

    async fn record_issues(&self, issues: Vec<MutationIssue>) -> Result<(), SyncError> {
        if !issues.is_empty() {
            self.database.run(move |database| database.sync_record_mutation_issues(&issues)).await?;
        }
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "engine_tests.rs"]
mod tests;
