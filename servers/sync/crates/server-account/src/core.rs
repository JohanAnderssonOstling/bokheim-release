//! Account contracts shared by account transports and identity consumers.
//!
//! The concrete PostgreSQL account service owns identity resolution, account
//! creation, credentials, session mutation, and the email outbox.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
pub use account_contract::AccountIdentity;

/// A newly issued opaque server-side session. The raw token crosses the
/// boundary exactly once; persistence adapters store only its digest.
#[derive(Clone)]
pub struct IssuedSession {
    pub token: String,
    pub expires_at: DateTime<Utc>,
    pub refresh_token: String,
    pub refresh_expires_at: DateTime<Utc>,
    pub user: AccountIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthAttempt {
    Login,
    DeleteAccount,
    PublicRegistration,
    ResendVerification,
    VerifyEmail,
    RequestPasswordReset,
    ResetPassword,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountEmailKind {
    VerifyEmail,
    ResetPassword,
}

impl AccountEmailKind {
    /// The outbox's stored `message_kind`, also bound into the token's AAD.
    pub(crate) const fn stored_name(self) -> &'static str {
        match self {
            Self::VerifyEmail => "verify_email",
            Self::ResetPassword => "reset_password",
        }
    }

    pub(crate) fn from_stored_name(name: &str) -> Option<Self> {
        [Self::VerifyEmail, Self::ResetPassword].into_iter().find(|kind| kind.stored_name() == name)
    }
}

/// Sensitive, short-lived mail work. Implementations must not log `token` and
/// must remove successfully delivered rows from persistent queues.
pub struct QueuedAccountEmail {
    pub id: String,
    pub recipient: String,
    pub kind: AccountEmailKind,
    pub token: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("email already taken")]
    EmailTaken,
    #[error("password must be at least {min_characters} characters and at most {max_bytes} bytes")]
    InvalidPassword { min_characters: usize, max_bytes: usize },
    #[error("email address is invalid")]
    InvalidEmail,
    #[error("invalid or expired one-time token")]
    InvalidOneTimeToken,
    #[error("too many authentication attempts")]
    RateLimited,
    #[error("authentication service failed: {0}")]
    Internal(String),
}

#[async_trait]
pub trait AccountEmailSender: Send + Sync {
    /// Implemented by an external email provider adapter. Account code never
    /// interprets provider credentials or performs SMTP/sendmail delivery.
    async fn send(&self, email: &QueuedAccountEmail) -> Result<(), String>;
}
