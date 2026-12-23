#!/usr/bin/env python3
"""Generate HTTP protobuf messages, allocation schemas and borrowed encoders.

Run from any directory. Field and enum numbers are explicit; breaking a contract
requires an HTTP protocol bump. Persisted payload versions are independent.
"""
from pathlib import Path
import os
import subprocess
from protobuf_contracts import SCALARS, base, decode_field, message, write_field, decode_scalar, value_writer, proto_message

os.chdir(Path(__file__).resolve().parents[1])
# Explicit field numbers are part of the HTTP contract, independent of Serde.
sync = {
 'VersionKey': [(1, 'changed_at', 'millis'), (2, 'conflict_rank', 'ConflictRank'), (3, 'replica_id', 'uuid'), (4, 'replica_seq', 'seq')],
 'SyncCursor': [(1, 'generation', '?uuid'), (2, 'lifecycle_revision', '?revision'), (3, 'field_revision', '?revision')],
 'StateAddress': [(1, 'kind', 'str'), (2, 'entity_key', 'key'), (3, 'entity_subkey', 'str')],
 'OpaqueStateEntry': [(1, 'address', 'StateAddress'), (2, 'book', '?book'), (3, 'bytes', 'bytes')],
 'VersionedState': [(1, 'value', 'OpaqueStateEntry'), (2, 'version', 'VersionKey')],
 'OpaquePublication': [(1, 'publisher_seq', 'seq'), (2, 'state', 'VersionedState')],
 'StateDelivery': [(1, 'state', 'VersionedState'), (2, 'revision', 'revision')],
 'PushMutationsResponse': [(1, 'rejected', '*MutationRejection:1000')],
 'MutationRejection': [(1, 'publisher_seq', 'seq'), (2, 'reason', 'MutationRejectionReason')],
 'PullStateResponse': [(1, 'mutations', '*StateDelivery:4096'), (2, 'next_cursor', 'SyncCursor'), (3, 'has_more', 'bool')],
 'SyncExchangeRequest': [(1, 'library_id', 'uuid'), (2, 'replica_id', 'uuid'), (3, 'mutations', '*OpaquePublication:1000'), (4, 'cursor', 'SyncCursor')],
 'SyncExchangeResponse': [(1, 'push', 'PushMutationsResponse'), (2, 'pull', 'PullStateResponse')],
 'PlaybackGrant': [(1, 'path', 'str'), (2, 'expires_in_seconds', 'u32'), (3, 'book_id', 'book'), (4, 'length', 'u64')],
 'ThumbnailPresenceRequest': [(1, 'book_ids', '*book:4096')],
 'ThumbnailPresenceResponse': [(1, 'present', '*book:4096')],
 'BlobManifestEntry': [(1, 'book_id', 'book'), (2, 'size_bytes', 'u64'), (3, 'byte_checksum', '?hash')],
 'BlobManifestRequest': [(1, 'blobs', '*BlobManifestEntry:4096')],
 'RejectedBlobManifestEntry': [(1, 'book_id', 'book'), (2, 'reason', 'BlobManifestRejectionReason')],
 'OwnedBlob': [(1, 'book_id', 'book'), (2, 'size_bytes', 'u64'), (3, 'byte_checksum', 'hash')],
 'BlobManifestResponse': [(1, 'owned', '*OwnedBlob:4096'), (2, 'upload', '*book:4096'), (3, 'rejected', '*RejectedBlobManifestEntry:4096')],
 'ThumbnailBatchEntry': [(1, 'book_id', 'book'), (2, 'bytes', 'image'), (3, 'browse_bytes', 'image')],
 'ThumbnailBatchUploadRequest': [(1, 'thumbnails', '*ThumbnailBatchEntry:16')],
 'ThumbnailBatchDownloadRequest': [(1, 'book_ids', '*book:16')],
 'ThumbnailBatchDownloadResponse': [(1, 'thumbnails', '*ThumbnailBatchEntry:16')],
}
account = {
 'LibraryDefinition': [(1, 'library_id', 'uuid'), (2, 'library_name', 'str')],
 'DeleteLibraryResponse': [(1, 'library_id', 'uuid')],
 'PasswordCredentials': [(1, 'email', 'str'), (2, 'password', 'str')],
 'EmailRequest': [(1, 'email', 'str')],
 'EmailVerificationRequest': [(1, 'email', 'str'), (2, 'pin', 'str'), (3, 'password', 'str')],
 'ResetPasswordRequest': [(1, 'token', 'str'), (2, 'new_password', 'str')],
 'RefreshRequest': [(1, 'refresh_token', 'str')],
 'AuthResponse': [(1, 'token', 'str'), (2, 'expires_at', 'i64'), (3, 'refresh_token', 'str'), (4, 'refresh_expires_at', 'i64'), (5, 'user', 'AccountIdentity')],
 'AccountIdentity': [(1, 'user_id', 'str'), (2, 'email', 'str')],
 'StorageUsage': [(1, 'used_bytes', 'u64'), (2, 'reserved_bytes', 'u64'), (3, 'quota_bytes', 'u64')],
 'LibraryStorageUsage': [(1, 'library_id', 'uuid'), (2, 'used_bytes', 'u64')],
 'AccountSnapshotResponse': [(1, 'libraries', '*LibraryDefinition:4096'), (2, 'deleted_library_ids', '*uuid:4096'), (3, 'storage', 'StorageUsage'), (4, 'library_storage', '*LibraryStorageUsage:4096')],
 'StoragePlan': [(1, 'id', 'str'), (2, 'storage_quota_bytes', 'u64')],
 'ScheduledStoragePlanChange': [(1, 'plan', 'StoragePlan'), (2, 'effective_at', 'i64')],
 'AccountSubscription': [(1, 'plan', 'StoragePlan'), (2, 'pending_plan_change', '?ScheduledStoragePlanChange'), (3, 'status', 'SubscriptionStatus'), (4, 'current_period_end', '?i64'), (5, 'cancel_at_period_end', 'bool'), (6, 'cancel_effective_at', '?i64'), (7, 'access_until', '?i64'), (8, 'access_active', 'bool')],
 'AccountEntitlementsResponse': [(1, 'base_storage_quota_bytes', 'u64'), (2, 'storage_quota_bytes', 'u64'), (3, 'subscription', '?AccountSubscription')],
}
enums = {
 'ConflictRank': {'Update': 0, 'Delete': 1, 'Purge': 2},
 'MutationRejectionReason': {'TimestampTooFarFuture': 0, 'InvalidPayload': 1, 'BookFileMissing': 2},
 'BlobManifestRejectionReason': {'InvalidSize': 0, 'SizeMismatch': 1, 'QuotaExceeded': 2, 'UploadInProgress': 3},
 'SubscriptionStatus': {'Pending': 0, 'Trialing': 1, 'Active': 2, 'PastDue': 3, 'Paused': 4, 'Canceled': 5, 'Expired': 6},
}
alias={'VersionedState':'Versioned<OpaqueStateEntry>'}
primitives={'str':('String','string','Bytes(4096)'), 'uuid':('Vec<u8>','bytes','Bytes(16)'), 'book':('Vec<u8>','bytes','Bytes(32)'), 'hash':('Vec<u8>','bytes','Bytes(32)'), 'key':('Vec<u8>','bytes','Bytes(1024)'), 'bytes':('Vec<u8>','bytes','Bytes(usize::MAX)'), 'image':('Vec<u8>','bytes','Bytes(256 * 1024)')}
primitives.update({t: SCALARS[t] for t in ('u64','u32','i64','bool')})
for t in ('seq','revision','millis'):
    primitives[t]=('u64','uint64','Varint(i64::MAX as u64)')

def proto(t):
    if t in primitives:return primitives[t][0]
    if t in enums:return 'i32'
    return t+'Proto'
def dec(t,e):
    if t=='uuid':return 'uuid::Uuid'+'::from_slice(&'+e+').map_err(invalid)?'
    if t=='book':return 'decode_book_id(&'+e+')?'
    if t=='hash':return 'content_address::ContentHash::try_from('+e+'.as_slice()).map_err(invalid)?'
    if t=='key':return 'StateKey::from_storage(&value.kind, &'+e+').map_err(invalid)?'
    if t=='seq':return 'ReplicaSeq::new('+e+').map_err(invalid)?'
    if t=='revision':return 'LibraryRevision::new('+e+').map_err(invalid)?'
    if t=='millis':return '{ let v = '+e+'; if v > i64::MAX as u64 { return Err(invalid("timestamp exceeds database range")); } v }'
    scalar=decode_scalar(t,e,primitives,enums)
    if scalar is not None:return scalar
    return alias.get(t,t)+'::from_proto('+e+')?' if t not in alias else '<'+alias[t]+'>::from_proto('+e+')?'
write_value=value_writer(primitives,enums,
 {**{t:lambda e:e+'.as_bytes()' for t in ('str','uuid','book','hash','key')},
  **{t:lambda e:e+'.as_slice()' for t in ('bytes','image')}},
 scalar_values={t:lambda e:e+'.get()' for t in ('seq','revision')},emit_defaults=True)

for section,types,path in [('sync',sync,'shared/sync-common/src/http_contracts.rs'),('account',account,'shared/account-contract/src/http_contracts.rs')]:
    out=['//! Generated by scripts/generate-http-contracts.py. Edit the contract definitions there.','use prost::Message;', 'use crate::http::encoding::Encoder;','use crate::http::{Contract, Field, Kind, Schema, WireError, invalid, required};','use crate::*;']
    if section=='sync':out+=['use crate::api::assets::*;','fn decode_book_id(bytes: &[u8]) -> Result<BookId, WireError> { BookId::try_from(bytes).map_err(invalid) }']
    for name,fields in types.items():
        out+=message(name,fields,primitives,enums,proto)
        decode=[]; encoded=[]
        # State key conversion must borrow kind before it is moved.
        for tag,field,t in fields:
            b=base(t)
            decode.append(f'{field}: '+decode_field(t,'value.'+field,dec,b not in primitives and b not in enums))
            encoded.append(write_field(tag,t,'(&self.'+field+')',write_value,True))
        if name=='StateAddress':decode.insert(0,decode.pop(1))
        out+=[f'impl Contract for {alias.get(name,name)} {{',f'    type Proto = {name}Proto;',"    fn encode_fields(&self, encoder: &mut Encoder<'_>) -> Result<(), WireError> { "+' '.join(encoded)+' Ok(()) }',f'    fn from_proto(value: Self::Proto) -> Result<Self, WireError> {{ Ok(Self {{ '+', '.join(decode)+' }) }','}']
    Path(path).write_text('\n'.join(out)+'\n')

# Publish standard protobuf schemas for non-Rust implementations. The bounds in
# the Rust Schema implementations are mandatory admission rules, not proto hints.
for section, types in [('sync', sync), ('account', account)]:
    lines = ['// Generated by scripts/generate-http-contracts.py.', 'syntax = "proto3";', 'package bokheim.http;', '']
    for name, fields in types.items():
        lines+=proto_message(name,fields,primitives,enums)
    if section == 'account':
        lines += ['message Notification {', '  uint32 kind = 1; // 1=hello, 2=library_changed, 3=libraries_changed, 4=reconcile', '  optional uint64 heartbeat_seconds = 2;', '  optional uint64 timeout_seconds = 3;', '  optional bytes library_id = 4;', '}', '']
    if section == 'sync':
        lines += ['// Each HTTP body wraps one endpoint-specific message in payload.', 'message Envelope {', '  uint32 version = 1;', '  bytes payload = 2;', '}']
    Path(f'shared/protobuf-wire/proto/{section}.proto').write_text('\n'.join(lines)+'\n')
subprocess.run(['rustfmt', '--edition', '2021', '--config', 'style_edition=2024,skip_children=true', 'shared/sync-common/src/http_contracts.rs', 'shared/account-contract/src/http_contracts.rs'], check=True)
