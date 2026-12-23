//! Portable account HTTP contracts shared by clients and account transports.

use serde::{Deserialize, Serialize};

mod billing;
mod http_contracts;
mod http_notifications;
mod libraries;
mod notifications;
pub use billing::{AccountEntitlementsResponse, AccountSubscription, ScheduledStoragePlanChange, StoragePlan, SubscriptionStatus};
pub use libraries::{DeleteLibraryResponse, LibraryDefinition};
pub use notifications::NotificationMessage;
pub use protobuf_wire::typed as http;

/// An account-owned library.
pub type LibraryId = uuid::Uuid;

pub const PASSWORD_MIN_CHARACTERS: usize = 12;
pub const PASSWORD_MAX_BYTES: usize = 1024;
pub const EMAIL_MAX_BYTES: usize = 254;
pub const EMAIL_VERIFICATION_PIN_DIGITS: usize = 6;
pub const EMAIL_RESEND_COOLDOWN_SECONDS: u32 = 60;
pub const ONE_TIME_TOKEN_BYTES: usize = 43;

/// Email and password supplied when signing in or registering an account.
#[derive(PartialEq, Eq)]
pub struct PasswordCredentials {
    pub email: String,
    pub password: String,
}

/// Explicit credentials and confirmation for the public account-deletion page.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteAccountRequest {
    pub email: String,
    pub password: String,
    pub confirmation: String,
}

#[derive(PartialEq, Eq)]
pub struct EmailRequest {
    pub email: String,
}

#[derive(PartialEq, Eq)]
pub struct EmailVerificationRequest {
    pub email: String,
    pub pin: String,
    /// The registration password. The PIN proves mailbox control; the password
    /// proves the verifier is the registrant whose password the account gets.
    pub password: String,
}

#[derive(PartialEq, Eq)]
pub struct ResetPasswordRequest {
    pub token: String,
    pub new_password: String,
}

#[derive(PartialEq, Eq)]
pub struct RefreshRequest {
    pub refresh_token: String,
}

#[derive(PartialEq, Eq)]
pub struct AuthResponse {
    /// Short-lived bearer credential used for ordinary API requests.
    pub token: String,
    /// Absolute Unix timestamp after which the access token is invalid.
    pub expires_at: i64,
    /// Long-lived credential accepted only by the refresh endpoint.
    pub refresh_token: String,
    /// Absolute Unix timestamp after which the refresh token is invalid.
    pub refresh_expires_at: i64,
    pub user: AccountIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountIdentity {
    pub user_id: String,
    pub email: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageUsage {
    /// Bytes held by completed, user-owned book and thumbnail assets.
    pub used_bytes: u64,
    /// Bytes temporarily reserved for uploads that have not completed yet.
    pub reserved_bytes: u64,
    pub quota_bytes: u64,
}

impl StorageUsage {
    pub const fn available_bytes(self) -> u64 {
        self.quota_bytes.saturating_sub(self.used_bytes.saturating_add(self.reserved_bytes))
    }
}

/// One library's share of the account's charged bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryStorageUsage {
    pub library_id: LibraryId,
    /// Bytes charged to the account and attributed to this library. The
    /// attributions across libraries partition the account's used bytes, so a
    /// book held by two libraries is counted under one of them only. A thumbnail
    /// is attributed to the first library that uploads it.
    pub used_bytes: u64,
}

/// Everything an account settings screen needs in one server response.
/// Device-local storage remains a client concern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSnapshotResponse {
    pub libraries: Vec<LibraryDefinition>,
    pub deleted_library_ids: Vec<LibraryId>,
    pub storage: StorageUsage,
    pub library_storage: Vec<LibraryStorageUsage>,
}
