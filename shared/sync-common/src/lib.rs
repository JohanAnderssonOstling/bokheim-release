//! Stable synchronization protocol shared by clients and the sync service.
//!
//! Library payload bytes are intentionally opaque here. Their client-side
//! schema lives in `library-replica`.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::num::NonZeroU64;
use std::{fmt, io};

pub mod api;
pub use protobuf_wire::typed as transport;
pub use protobuf_wire::typed as http;
mod http_contracts;
pub use wire;
mod protocol;
pub use protocol::{MutationIssue, PushBatcher, ValidatedPushResponse, validate_pull_batch, validate_push_response};

pub use content_address::BookId;
pub use thumbnail_contract::{MAX_THUMBNAIL_BYTES, is_stored_thumbnail};

/// Deterministic content-address fixture shared by protocol client and server tests.

/// Delivery fixture for values authored by the supplied replica. Forwarded
/// values already have a non-nil original author and preserve it.

/// A non-negative Unix timestamp measured in milliseconds.
pub type UnixMillis = u64;

/// The replica that produced a synchronized mutation.
pub type ReplicaId = uuid::Uuid;
/// A synchronized library.
pub type LibraryId = uuid::Uuid;
/// The server database history to which a pull checkpoint belongs.
pub type SyncGeneration = uuid::Uuid;
/// Stored-state format required by this release, independent of HTTP and SQL schema versions.
/// The payload schema and conversion remain client-owned; the relay uses this only for readiness.
pub const STATE_STORAGE_VERSION: u32 = 44;

/// Normal pull-page target; a larger value is delivered on its own.
/// The delivery allowance bounds ordinary pages below 4096 entries.
pub const MAX_PULL_BATCH_BYTES: usize = 4 * 1024 * 1024;
/// Fixed protobuf wrapper allowance; variable-length fields are counted too.
pub const STATE_DELIVERY_OVERHEAD_BYTES: usize = 1_024;
pub const MAX_PUSH_MUTATIONS: usize = 1_000;
/// Normal encoded request target; larger values travel individually within the HTTP request limit.
pub const MAX_PUSH_BATCH_BYTES: usize = 4 * 1024 * 1024;
/// Future skew beyond which the server uses its receipt time for conflict resolution.
pub const MAX_LWW_FUTURE_SKEW_MS: u64 = 5 * 60 * 1_000;

fn invalid_sequence() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "sequence numbers must be between one and the signed 64-bit database limit")
}

macro_rules! sequence_type {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(NonZeroU64);

        impl $name {
            pub fn new(value: u64) -> io::Result<Self> {
                if value > i64::MAX as u64 {
                    return Err(invalid_sequence());
                }
                NonZeroU64::new(value).map(Self).ok_or_else(invalid_sequence)
            }

            pub const fn get(self) -> u64 {
                self.0.get()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.get().fmt(formatter)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Self::new(u64::deserialize(deserializer)?).map_err(serde::de::Error::custom)
            }
        }
    };
}

sequence_type!(ReplicaSeq);
sequence_type!(LibraryRevision);

/// Canonical total order for last-writer-wins state cells.
///
/// Payload interpretation remains client-owned, but every Rust component that
/// selects a winner must compare this shared key. PostgreSQL mirrors this exact
/// field order in `enforce_lww_order()` so the atomic upsert has the same law.
/// A replica's sequence only increases, so `(replica_id, replica_seq)` names
/// one authored change and needs no further tie-breaker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct VersionKey {
    #[serde(deserialize_with = "deserialize_storable_millis")]
    pub changed_at: UnixMillis,
    pub conflict_rank: ConflictRank,
    pub replica_id: ReplicaId,
    pub replica_seq: ReplicaSeq,
}

impl VersionKey {
    pub fn new(changed_at: UnixMillis, conflict_rank: ConflictRank, replica_id: ReplicaId, replica_seq: ReplicaSeq) -> Self {
        Self { changed_at, conflict_rank, replica_id, replica_seq }
    }
}

/// Timestamps are stored in signed 64-bit database columns.
fn deserialize_storable_millis<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<UnixMillis, D::Error> {
    let value = UnixMillis::deserialize(deserializer)?;
    if value > i64::MAX as u64 {
        return Err(serde::de::Error::custom("timestamp exceeds the signed 64-bit database limit"));
    }
    Ok(value)
}

/// Breaks an exact timestamp tie: destructive updates win, and a purge wins
/// over a delete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "u8", try_from = "u8")]
pub enum ConflictRank {
    Update = 0,
    Delete = 1,
    Purge = 2,
}

impl From<ConflictRank> for u8 {
    fn from(rank: ConflictRank) -> Self {
        rank as u8
    }
}

impl TryFrom<u8> for ConflictRank {
    type Error = io::Error;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Update),
            1 => Ok(Self::Delete),
            2 => Ok(Self::Purge),
            _ => Err(invalid_conflict_rank()),
        }
    }
}

fn invalid_conflict_rank() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "conflict rank must be update, delete, or purge")
}

/// Compares versions known to have been produced by the same replica.
///
/// Replica identity is constant in this case, so omitting it produces exactly
/// the same ordering as [`VersionKey`] without requiring callers to manufacture
/// an identity they do not otherwise need.
pub fn compare_same_replica_versions(left: (UnixMillis, ConflictRank, ReplicaSeq), right: (UnixMillis, ConflictRank, ReplicaSeq)) -> Ordering {
    left.cmp(&right)
}

/// A pull checkpoint. Book lifecycles are delivered before every other value,
/// and a field is delivered only at or below the lifecycle cursor, so a field
/// never reaches a replica before its book. `field_revision` never exceeds
/// `lifecycle_revision`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncCursor {
    /// Absent only when starting from zero, including cursor recovery.
    pub generation: Option<SyncGeneration>,
    pub lifecycle_revision: Option<LibraryRevision>,
    pub field_revision: Option<LibraryRevision>,
}

impl SyncCursor {
    /// An unbound cursor can only bootstrap from zero. Existing checkpoints
    /// must name the current history, even when its head has passed them.
    pub fn belongs_to(self, generation: SyncGeneration) -> bool {
        match self.generation {
            Some(stored) => stored == generation,
            None => self == Self::default(),
        }
    }
}

/// A canonical value and its original last-writer-wins version.
#[derive(Debug, Clone, PartialEq)]
pub struct Versioned<T> {
    pub value: T,
    pub version: VersionKey,
}

/// An immutable submission snapshot. The publisher's sequence identifies it
/// within the publisher's requests; state.version always belongs to the
/// original author.
#[derive(Debug, Clone, PartialEq)]
pub struct Publication<T> {
    pub publisher_seq: ReplicaSeq,
    pub state: Versioned<T>,
}

impl<T: StatePayload> Publication<T> {
    /// Encode the domain value once and move the existing version into the envelope.
    pub fn into_opaque(self) -> Result<OpaquePublication, transport::WireError> {
        if self.state.version.changed_at > i64::MAX as u64 {
            return Err(transport::WireError::Decode("timestamp exceeds storage range".into()));
        }
        self.state.value.validate_version(&self.state.version)?;
        Ok(Publication { publisher_seq: self.publisher_seq, state: Versioned { value: self.state.value.into_entry()?, version: self.state.version } })
    }
}

/// The only representation needed by the service: an open state address, the
/// book the value belongs to, and the opaque serialized domain value. A purge
/// removes every value of its book; a book lifecycle holds the book's bytes
/// unless its version is a purge.
#[derive(Debug, Clone, PartialEq)]
pub struct OpaqueStateEntry {
    pub address: StateAddress,
    pub book: Option<BookId>,
    pub bytes: Vec<u8>,
}

impl OpaqueStateEntry {
    pub fn delivery_byte_budget(&self) -> usize {
        self.address.delivery_byte_budget(self.bytes.len())
    }
}

/// Client-owned serialization and envelope validation. This trait does not
/// introduce a second domain model or require the service to link that model.
pub trait StatePayload: Sized {
    fn recognizes_kind(kind: &str) -> bool;
    fn validate_version(&self, version: &VersionKey) -> Result<(), transport::WireError>;
    /// Produce the opaque payload directly, without a generic Serde value tree.
    fn into_entry(self) -> Result<OpaqueStateEntry, transport::WireError>;
    /// Interpret an already-decoded envelope without re-packing its payload.
    fn decode_entry(entry: &OpaqueStateEntry) -> Result<Self, transport::WireError>;
}

/// Decode client-owned protobuf payloads and validate their envelopes.
pub mod state_encoding {
    use super::*;

    /// Unknown kinds are retained by the relay and skipped by older domain clients.
    pub fn decode_known<T: StatePayload>(state: &Versioned<OpaqueStateEntry>) -> Result<Option<Versioned<T>>, transport::WireError> {
        if !T::recognizes_kind(&state.value.address.kind) {
            return Ok(None);
        }
        if state.version.changed_at > i64::MAX as u64 {
            return Err(transport::WireError::Decode("timestamp exceeds storage range".into()));
        }
        let value = T::decode_entry(&state.value)?;
        value.validate_version(&state.version)?;
        Ok(Some(Versioned { value, version: state.version.clone() }))
    }
}

pub type OpaquePublication = Publication<OpaqueStateEntry>;
pub type StateDelivery = Delivery<OpaqueStateEntry>;

/// Server delivery metadata is independent of the state's winning version.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery<T> {
    pub state: Versioned<T>,
    pub revision: LibraryRevision,
}

/// Every submitted publication not listed as rejected was accepted.
#[derive(Debug)]
pub struct PushMutationsResponse {
    pub rejected: Vec<MutationRejection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MutationRejection {
    pub publisher_seq: ReplicaSeq,
    pub reason: MutationRejectionReason,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MutationRejectionReason {
    TimestampTooFarFuture,
    InvalidPayload,
    /// A book is published only after its file reaches the server.
    BookFileMissing,
}

impl MutationRejectionReason {
    pub fn is_transient(self) -> bool {
        matches!(self, Self::TimestampTooFarFuture | Self::BookFileMissing)
    }
}

/// Lifecycle mutations precede field mutations within a page.
#[derive(Clone, Debug)]
pub struct PullStateResponse {
    pub mutations: Vec<StateDelivery>,
    pub next_cursor: SyncCursor,
    pub has_more: bool,
}

#[derive(Debug)]
pub struct SyncExchangeRequest {
    pub library_id: LibraryId,
    pub replica_id: ReplicaId,
    pub mutations: Vec<OpaquePublication>,
    pub cursor: SyncCursor,
}

#[derive(Debug)]
pub struct SyncExchangeResponse {
    pub push: PushMutationsResponse,
    pub pull: PullStateResponse,
}

/// The stable identity of one independently merged synchronization register.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StateAddress {
    pub kind: String,
    pub entity_key: StateKey,
    pub entity_subkey: String,
}

impl StateAddress {
    /// Matches the relay's SQL page accounting, including variable address bytes.
    pub fn delivery_byte_budget(&self, payload_bytes: usize) -> usize {
        payload_bytes.saturating_add(self.kind.len()).saturating_add(self.entity_key.as_bytes().len()).saturating_add(self.entity_subkey.len()).saturating_add(STATE_DELIVERY_OVERHEAD_BYTES)
    }
}

mod state_key;
pub use state_key::StateKey;
