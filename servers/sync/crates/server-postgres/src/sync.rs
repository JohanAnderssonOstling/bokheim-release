use crate::{PostgresDatabase, assets, sync_store};
use account_contract::LibraryDefinition;
use sqlx::{Error as SqlxError, PgPool, Postgres, Transaction};
use std::collections::HashSet;
use std::sync::Arc;
use sync_common::ConflictRank;
use sync_common::{PullStateResponse, PushMutationsResponse, SyncExchangeRequest, SyncExchangeResponse};
use tokio::sync::Notify;

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("authenticated user does not match the request")]
    Forbidden,
    #[error("library belongs to a different user")]
    LibraryOwnershipConflict,
    #[error("invalid library name")]
    InvalidLibraryName,
    #[error("synchronization request contains too many mutations")]
    TooManyMutations,
    #[error("synchronization request contains an ambiguous mutation identity")]
    AmbiguousMutationIdentity,
    #[error("stored synchronization data requires a newer client")]
    UpgradeRequired,
    #[error("client synchronization cursor is ahead of server state")]
    CursorAhead,
    #[error("client synchronization cursor belongs to a different server history")]
    HistoryMismatch,
    #[error("synchronization persistence failed: {0}")]
    Internal(String),
}

impl From<SqlxError> for SyncError {
    fn from(error: SqlxError) -> Self {
        internal(error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryNameOutcome {
    pub library: LibraryDefinition,
    pub changed: bool,
}

#[derive(Clone)]
pub struct PostgresSyncRepository {
    pub(super) pool: PgPool,
    pub(super) cleanup: Arc<Notify>,
}

impl PostgresSyncRepository {
    pub fn new(database: PostgresDatabase) -> Self {
        Self { pool: database.pool().clone(), cleanup: database.asset_cleanup_signal() }
    }

    async fn authorize_owned_library(&self, transaction: &mut Transaction<'_, Postgres>, user_id: &str, library_id: &sync_common::LibraryId) -> Result<bool, SyncError> {
        let row = sqlx::query(include_str!("sql/sync/authorize_owned_library.sql")).bind(library_id.to_string()).bind(user_id).fetch_optional(&mut **transaction).await.map_err(internal)?;
        Ok(row.is_some())
    }
}

fn pull_response(page: sync_store::FetchChangesPage) -> PullStateResponse {
    PullStateResponse { mutations: page.changes, next_cursor: page.next_cursor, has_more: page.has_more }
}

pub(crate) fn internal(error: impl std::fmt::Display) -> SyncError {
    SyncError::Internal(error.to_string())
}

impl PostgresSyncRepository {
    pub async fn list_libraries(&self, user_id: &str) -> Result<Vec<LibraryDefinition>, SyncError> {
        sync_store::list_libraries(&self.pool, user_id).await.map_err(internal)
    }

    pub async fn list_deleted_libraries(&self, user_id: &str) -> Result<Vec<sync_common::LibraryId>, SyncError> {
        let ids = sqlx::query_scalar::<_, String>("SELECT id FROM libraries WHERE user_id=$1 AND deleted_at IS NOT NULL ORDER BY deleted_at, id").bind(user_id).fetch_all(&self.pool).await.map_err(internal)?;
        ids.into_iter().map(|id| sync_common::LibraryId::parse_str(&id).map_err(internal)).collect()
    }

    pub async fn create_library(&self, user_id: &str, request: &LibraryDefinition) -> Result<Option<LibraryNameOutcome>, SyncError> {
        let name = request.library_name.trim();
        if name.is_empty() || name.len() > 255 || name.chars().any(char::is_control) {
            return Err(SyncError::InvalidLibraryName);
        }
        sync_store::create_library(&self.pool, user_id, &LibraryDefinition { library_name: name.to_owned(), ..request.clone() }).await.map_err(internal)
    }

    pub async fn rename_library(&self, user_id: &str, request: &LibraryDefinition) -> Result<Option<LibraryNameOutcome>, SyncError> {
        let name = request.library_name.trim();
        if name.is_empty() || name.len() > 255 || name.chars().any(char::is_control) {
            return Err(SyncError::InvalidLibraryName);
        }
        sync_store::rename_library(&self.pool, user_id, &LibraryDefinition { library_name: name.to_owned(), ..request.clone() }).await.map_err(internal)
    }

    /// Deletes library state and requests cleanup of unused physical assets.
    pub async fn delete_library(&self, user_id: &str, library_id: &sync_common::LibraryId) -> Result<bool, SyncError> {
        let mut transaction = self.pool.begin().await.map_err(internal)?;
        let library_id = library_id.to_string();
        let owned = sqlx::query("SELECT 1 FROM libraries WHERE id=$1 AND user_id=$2 AND deleted_at IS NULL FOR UPDATE").bind(&library_id).bind(user_id).fetch_optional(&mut *transaction).await.map_err(internal)?.is_some();
        if !owned {
            transaction.rollback().await.map_err(internal)?;
            return Ok(false);
        }

        // Retain the UUID row as a tombstone. Concurrent and stale upserts will
        // conflict with it and are forbidden from clearing deleted_at.
        sqlx::query("UPDATE libraries SET deleted_at=now(), name='Deleted library' WHERE id=$1 AND user_id=$2 AND deleted_at IS NULL").bind(&library_id).bind(user_id).execute(&mut *transaction).await.map_err(internal)?;

        sqlx::query(include_str!("sql/cloud_storage/delete_claims.sql")).bind(&library_id).execute(&mut *transaction).await.map_err(internal)?;
        sqlx::query(include_str!("sql/cloud_storage/release_reservations.sql")).bind(&library_id).bind(user_id).execute(&mut *transaction).await.map_err(internal)?;
        let lifecycle_hashes = sqlx::query_scalar::<_, Vec<u8>>("SELECT content_hash FROM sync_state WHERE library_id=$1 AND kind='book_lifecycle' AND version_rank<>2 AND content_hash IS NOT NULL")
            .bind(&library_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(internal)?;
        assets::apply_lifecycle_reference_deltas(
            &mut transaction,
            user_id,
            lifecycle_hashes.into_iter().map(|hash| sync_common::BookId::try_from(hash.as_slice()).map(|hash| (hash, -1))).collect::<Result<Vec<_>, _>>().map_err(internal)?,
        )
        .await
        .map_err(internal)?;
        sqlx::query(include_str!("sql/cloud_storage/release_unreferenced.sql")).bind(user_id).execute(&mut *transaction).await.map_err(internal)?;
        sqlx::query("DELETE FROM sync_state WHERE library_id=$1").bind(&library_id).execute(&mut *transaction).await.map_err(internal)?;
        sqlx::query("DELETE FROM sync_library_revision WHERE library_id=$1").bind(&library_id).execute(&mut *transaction).await.map_err(internal)?;
        transaction.commit().await.map_err(internal)?;
        self.cleanup.notify_one();
        Ok(true)
    }

    async fn load_changes(&self, user_id: &str, request: &SyncExchangeRequest) -> Result<PullStateResponse, SyncError> {
        match sync_store::fetch_changes(&self.pool, user_id, &request.library_id, &request.replica_id, request.cursor).await? {
            sync_store::FetchChangesResult::Page(page) => Ok(pull_response(page)),
            sync_store::FetchChangesResult::Unauthorized => Err(SyncError::LibraryOwnershipConflict),
        }
    }

    pub async fn exchange(&self, user_id: &str, request: &SyncExchangeRequest) -> Result<SyncExchangeResponse, SyncError> {
        if request.mutations.len() > sync_common::MAX_PUSH_MUTATIONS {
            return Err(SyncError::TooManyMutations);
        }
        let mut identities = HashSet::with_capacity(request.mutations.len());
        if !request.mutations.iter().all(|mutation| identities.insert(mutation.publisher_seq)) {
            return Err(SyncError::AmbiguousMutationIdentity);
        }
        if request.mutations.is_empty() {
            return Ok(SyncExchangeResponse { push: PushMutationsResponse { rejected: Vec::new() }, pull: self.load_changes(user_id, request).await? });
        }

        let mut transaction = self.pool.begin().await.map_err(internal)?;
        if !self.authorize_owned_library(&mut transaction, user_id, &request.library_id).await? {
            transaction.rollback().await.map_err(internal)?;
            return Err(SyncError::LibraryOwnershipConflict);
        }
        sync_store::validate_owned_cursor(&mut transaction, &request.library_id, request.cursor).await?;
        let inserted = sync_store::insert_changes(&mut transaction, user_id, &request.library_id, &request.replica_id, &request.mutations).await.map_err(internal)?;
        let page = sync_store::fetch_owned_changes(&mut transaction, &request.library_id, request.cursor).await?;
        transaction.commit().await.map_err(internal)?;
        if request.mutations.iter().any(|mutation| mutation.state.value.address.kind == "book_lifecycle" && mutation.state.version.conflict_rank == ConflictRank::Purge) {
            self.cleanup.notify_one();
        }
        Ok(SyncExchangeResponse { push: PushMutationsResponse { rejected: inserted.rejected }, pull: pull_response(page) })
    }
}
