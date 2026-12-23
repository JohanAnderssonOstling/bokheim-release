use crate::PostgresDatabase;
use crate::assets::BookUploadReservation;
use crate::assets::{self, BookUploadAdmission};
use crate::cleanup::lock_publication;
use account_contract::{LibraryStorageUsage, StorageUsage};
use content_address::ContentHash;
use server_asset_store::{AssetError, AssetKind, AssetReader, FsAssetStore, StoredAsset};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use sync_common::BookId;
use sync_common::api::assets::{BlobManifestEntry, BlobManifestResponse};
use tokio::sync::Notify;

pub struct AssetApplication {
    pub(super) pool: PgPool,
    pub(super) store: Arc<FsAssetStore>,
    pub(super) cleanup: Arc<Notify>,
}

struct BookReservationCleanup {
    pool: PgPool,
    reservation: Option<BookUploadReservation>,
}

impl BookReservationCleanup {
    fn new(pool: PgPool, reservation: BookUploadReservation) -> Self {
        Self { pool, reservation: Some(reservation) }
    }

    fn disarm(&mut self) {
        self.reservation = None;
    }
}

impl Drop for BookReservationCleanup {
    fn drop(&mut self) {
        let Some(reservation) = self.reservation.take() else { return };
        let pool = self.pool.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = assets::abort_book_upload(&pool, &reservation).await;
            });
        }
    }
}

impl AssetApplication {
    pub fn new(database: PostgresDatabase, store: Arc<FsAssetStore>) -> Self {
        Self { pool: database.pool().clone(), cleanup: database.asset_cleanup_signal(), store }
    }

    pub async fn thumbnail_presence(&self, user_id: &str, library_id: &sync_common::LibraryId, hashes: &[BookId]) -> Result<Vec<BookId>, AssetError> {
        self.require_library(user_id, library_id).await?;
        let mut present = Vec::new();
        for hash in hashes {
            if self.store.size(user_id, AssetKind::Thumbnail, hash).await?.is_some() {
                present.push(*hash);
            }
        }
        Ok(present)
    }

    async fn require_library(&self, user_id: &str, library_id: &sync_common::LibraryId) -> Result<(), AssetError> {
        let enabled: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM libraries WHERE id=$1 AND user_id=$2 AND deleted_at IS NULL)")
            .bind(library_id.to_string())
            .bind(user_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|error| AssetError::Storage(error.to_string()))?;
        if !enabled {
            Err(AssetError::Forbidden)
        } else {
            Ok(())
        }
    }

    pub async fn negotiate_books(&self, user_id: &str, library_id: &sync_common::LibraryId, blobs: Vec<BlobManifestEntry>) -> Result<BlobManifestResponse, AssetError> {
        self.require_library(user_id, library_id).await?;
        if blobs.len() > sync_common::api::assets::MAX_BLOB_MANIFEST_ENTRIES {
            return Err(AssetError::InvalidInput("book manifest is too large".into()));
        }

        let mut hashes = HashSet::new();
        if blobs.iter().any(|blob| !hashes.insert(blob.book_id)) {
            return Err(AssetError::InvalidInput("book manifest contains duplicate content hashes".into()));
        }
        // Older clients omit the checksum. An unchanged book's id is its checksum.
        let blobs = blobs.into_iter().map(|blob| BlobManifestEntry { byte_checksum: blob.byte_checksum.or(Some(ContentHash::from_bytes(blob.book_id.to_bytes()))), ..blob }).collect::<Vec<_>>();
        // Verify and pin a temporary catalog inode before taking database
        // locks. A cancellation or rejected claim releases these temporary links.
        let mut catalog = HashMap::new();
        let mut prepared_checksums = HashSet::new();
        for blob in &blobs {
            if blob.size_bytes > 0 {
                if let Some(source) = blob.byte_checksum {
                    if prepared_checksums.insert(source) {
                        if let Some(book) = self.store.prepare_catalog_book(&source).await? {
                            catalog.insert(source, book);
                        }
                    }
                }
            }
        }
        let adopted_catalog = !catalog.is_empty();
        let response = assets::negotiate_books(&self.pool, user_id, library_id, &blobs, &self.store, catalog).await?;
        if adopted_catalog {
            self.cleanup.notify_one();
        }
        Ok(response)
    }

    pub async fn storage_usage(&self, user_id: &str) -> Result<StorageUsage, AssetError> {
        assets::storage_usage(&self.pool, user_id).await
    }

    pub async fn library_storage_usage(&self, user_id: &str) -> Result<Vec<LibraryStorageUsage>, AssetError> {
        assets::library_storage_usage(&self.pool, user_id).await
    }

    pub async fn open_from(&self, user_id: &str, library_id: &sync_common::LibraryId, kind: AssetKind, hash: &BookId, offset: u64) -> Result<Option<StoredAsset>, AssetError> {
        if kind == AssetKind::Book {
            let Some(checksum) = self.book_content_hash(user_id, library_id, hash).await? else {
                return Ok(None);
            };
            return self.store.open_book(hash, &checksum, offset).await;
        }
        self.require_library(user_id, library_id).await?;
        let Some(size) = self.store.size(user_id, kind, hash).await? else {
            return Ok(None);
        };
        assets::validate_thumbnail(&self.pool, user_id, library_id, hash, size).await?;
        self.store.open_from(user_id, kind, hash, offset).await
    }

    pub async fn audiobook_track(&self, user_id: &str, library_id: &sync_common::LibraryId, hash: &BookId, index: usize) -> Result<Option<(StoredAsset, audiobook_archive::ArchivedTrack)>, AssetError> {
        let Some(checksum) = self.book_content_hash(user_id, library_id, hash).await? else { return Ok(None) };
        let Some(asset) = self.store.open_book(hash, &checksum, 0).await? else { return Ok(None) };
        let track = self.store.book_tracks(&checksum).await?.into_iter().nth(index);
        Ok(track.map(|track| (asset, track)))
    }

    pub async fn book_content_hash(&self, user: &str, library: &sync_common::LibraryId, book: &BookId) -> Result<Option<ContentHash>, AssetError> {
        // No row means forbidden library access; a NULL checksum means the
        // account does not own this book. Lifecycle references grant no access.
        let bytes: Option<Option<Vec<u8>>> = sqlx::query_scalar(include_str!("sql/assets/book_read_access.sql")).bind(library.to_string()).bind(user).bind(book.as_bytes()).fetch_optional(&self.pool).await.map_err(storage)?;
        bytes.ok_or(AssetError::Forbidden)?.map(|bytes| ContentHash::try_from(bytes.as_slice()).map_err(storage)).transpose()
    }

    pub async fn put_book_with_checksum(&self, user_id: &str, library_id: &sync_common::LibraryId, hash: &BookId, checksum: ContentHash, length: u64, reader: AssetReader) -> Result<(), AssetError> {
        self.require_library(user_id, library_id).await?;

        // Reserve and verify actual bytes even when an object is already owned.
        let admission = assets::reserve_book_upload(&self.pool, user_id, library_id, hash, length, checksum).await?;
        let mut cleanup = match &admission {
            BookUploadAdmission::Reserved(reservation) => Some(BookReservationCleanup::new(self.pool.clone(), reservation.clone())),
            BookUploadAdmission::AlreadyOwned => None,
        };
        let result = async {
            let staged = self.store.stage_book(user_id, checksum, Some(length), reader).await?;
            let mut transaction = self.pool.begin().await.map_err(storage)?;
            lock_publication(&mut transaction).await?;
            assets::finish_book_upload(&mut transaction, user_id, library_id, hash, &admission, staged.size_bytes(), checksum).await?;
            staged.publish().await?;
            transaction.commit().await.map_err(storage)
        }
        .await;
        if result.is_err() {
            if let BookUploadAdmission::Reserved(reservation) = &admission {
                assets::abort_book_upload(&self.pool, reservation).await?;
            }
        }
        if let Some(cleanup) = &mut cleanup {
            cleanup.disarm();
        }
        result
    }

    pub async fn put_thumbnail(&self, user_id: &str, library_id: &sync_common::LibraryId, hash: &BookId, bytes: &[u8]) -> Result<(), AssetError> {
        self.put(user_id, library_id, AssetKind::Thumbnail, hash, Some(bytes.len() as u64), Box::new(std::io::Cursor::new(bytes.to_vec()))).await
    }

    pub async fn thumbnail(&self, user_id: &str, library_id: &sync_common::LibraryId, hash: &BookId) -> Result<Option<Vec<u8>>, AssetError> {
        self.require_library(user_id, library_id).await?;
        let Some(bytes) = self.store.thumbnail(user_id, hash).await? else { return Ok(None) };
        assets::validate_thumbnail(&self.pool, user_id, library_id, hash, bytes.len() as u64).await?;
        Ok(Some(bytes))
    }

    pub async fn put(&self, user_id: &str, library_id: &sync_common::LibraryId, kind: AssetKind, hash: &BookId, expected_len: Option<u64>, reader: AssetReader) -> Result<(), AssetError> {
        self.require_library(user_id, library_id).await?;
        let expected_len = expected_len.ok_or(AssetError::LengthRequired)?;
        if kind.max_bytes().is_some_and(|limit| expected_len > limit) {
            return Err(AssetError::TooLarge { limit: kind.max_bytes().unwrap_or(u64::MAX) });
        }
        if kind != AssetKind::Book {
            assets::validate_thumbnail_upload(&self.pool, user_id, library_id, hash, expected_len).await?;
            let staged = self.store.stage(user_id, kind, hash, Some(expected_len), reader).await?;
            let mut transaction = self.pool.begin().await.map_err(storage)?;
            lock_publication(&mut transaction).await?;
            assets::validate_thumbnail_upload_in_transaction(&mut transaction, user_id, library_id, hash, staged.size_bytes()).await?;
            staged.publish().await?;
            return transaction.commit().await.map_err(storage);
        }
        Err(AssetError::InvalidInput("book uploads require an explicit checksum".into()))
    }
}

fn storage(error: impl std::fmt::Display) -> AssetError {
    AssetError::Storage(error.to_string())
}
