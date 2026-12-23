//! Shared PostgreSQL capability plus synchronization and asset persistence.
//! Account persistence remains implemented by `server-account`.

mod applications;
mod assets;
mod billing;
mod cleanup;
mod database;
mod sync;
mod sync_store;

pub use account_contract::{LibraryStorageUsage, StorageUsage};
pub use applications::AssetApplication;
pub use billing::{ApplySubscriptionResult, BillingError, CancellationJob, PendingPlanChange, PostgresBillingService, StoredSubscription, SubscriptionChange, SubscriptionChangeRequest, SubscriptionEvent, SubscriptionSnapshot};
pub use cleanup::CleanupResult;
pub async fn configure_user_storage_quota(database: &PostgresDatabase, user_id: &str, quota_bytes: i64) -> Result<i64, sqlx::Error> {
    assets::configure_user_storage_quota(database, user_id, quota_bytes).await
}
pub use database::{check_ready, connect, connect_configured, migrate, needs_upgrade, rotate_sync_generation, upgrade_schema, verify_schema, DatabasePoolConfig, PostgresDatabase};
pub use sync::{PostgresSyncRepository, SyncError};
