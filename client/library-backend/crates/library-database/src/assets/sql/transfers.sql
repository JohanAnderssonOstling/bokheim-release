-- Asset transfer pages. The database owns pending work.

-- name: transfer_upload_snapshot_intent?
-- param: content_hash: &BookId
SELECT upload_id, upload_size, upload_checksum
FROM book_transfer WHERE content_hash=:content_hash AND upload_id IS NOT NULL;

-- name: transfer_download_metadata?
-- param: content_hash: &BookId
SELECT format,duration_ms,CAST(toc_json AS BLOB),CAST(tracks_json AS BLOB)
FROM book WHERE content_hash=:content_hash AND deleted_at IS NULL;

-- name: transfer_pending_book_uploads?
-- param: after: i64
-- param: limit: i64
SELECT transfer.upload_id, transfer.content_hash, transfer.upload_size, transfer.upload_checksum
FROM book_transfer transfer
JOIN book b ON b.content_hash = transfer.content_hash AND b.deleted_at IS NULL
WHERE transfer.upload_id > :after
  AND EXISTS(SELECT 1 FROM book_dir bd WHERE bd.book_row_id = b.row_id AND bd.deleted_at IS NULL)
ORDER BY transfer.upload_id LIMIT :limit;

-- Covers are derived work, not an intent queue: select them directly from
-- authoritative state. The upload snapshot repeats this predicate only as a
-- last-moment safety check before bytes are sent.
-- name: transfer_pending_cover_uploads?
-- param: after: Option<&BookId>
-- param: limit: i64
SELECT content_hash FROM uploadable_covers
WHERE content_hash > COALESCE(:after,X'')
ORDER BY content_hash LIMIT :limit;

-- name: pending_thumbnail_downloads?
-- param: after: Option<&BookId>
-- param: limit: i64
-- Books whose cover this device should fetch: no local thumbnail and no bytes
-- here to generate one from, so pending work could not finish locally either.
SELECT b.content_hash FROM book b
LEFT JOIN book_transfer transfer ON transfer.content_hash = b.content_hash
WHERE b.content_hash > COALESCE(:after,X'') AND b.content_hash != '' AND b.deleted_at IS NULL
  AND transfer.cover_state IS NOT 'ready'
  AND NOT EXISTS(SELECT 1 FROM library_book_presence presence WHERE presence.book_row_id=b.row_id AND presence.downloaded=1)
ORDER BY b.content_hash LIMIT :limit;

-- name: transfer_mark_stored_book!
-- param: content_hash: &BookId
-- param: size_bytes: i64
UPDATE book_dir SET is_downloaded=1, size_bytes=:size_bytes
WHERE book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash AND deleted_at IS NULL)
  AND deleted_at IS NULL;

-- name: transfer_observe_stored_book!
-- param: content_hash: &BookId
-- param: checksum: &ContentHash
INSERT INTO local_file_content(book_id,dir_id,byte_hash)
SELECT b.content_hash, bd.dir_id, :checksum
FROM book b JOIN book_dir bd ON bd.book_row_id=b.row_id
WHERE b.content_hash=:content_hash AND b.deleted_at IS NULL AND bd.deleted_at IS NULL
ON CONFLICT(book_id,dir_id) DO UPDATE SET byte_hash=excluded.byte_hash;

-- name: record_remote_book!
-- param: content_hash: &BookId
INSERT INTO book_transfer(content_hash, server_has_book)
SELECT content_hash, 1 FROM book WHERE content_hash = :content_hash
ON CONFLICT(content_hash) DO UPDATE SET server_has_book = 1;

-- name: forget_remote_book!
-- param: content_hash: &BookId
UPDATE book_transfer SET server_has_book = 0 WHERE content_hash = :content_hash;

-- name: record_cover_presence_present!
-- param: hashes: &str
INSERT INTO book_transfer(content_hash, server_has_cover)
SELECT b.content_hash, 1
FROM json_each(:hashes) requested
JOIN book b ON b.content_hash = unhex(requested.value)
WHERE true
ON CONFLICT(content_hash) DO UPDATE SET server_has_cover = 1
WHERE book_transfer.server_has_cover = 0;


-- name: asset_clear_downloaded_placements !
-- param: content_hash: &SqlParam<'_>
UPDATE book_dir SET is_downloaded=0,local_hash=NULL,size_bytes=NULL WHERE book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash);

-- name: asset_clear_book_paths !
-- param: content_hash: &SqlParam<'_>
DELETE FROM local_file_projection WHERE content_hash=:content_hash;

-- name: is_book_downloaded ->
-- param: content_hash: &BookId
SELECT EXISTS (SELECT 1 FROM library_book_presence
WHERE book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash) AND downloaded=1);
