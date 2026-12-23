-- Shared statements used by multiple database features.

-- name: shared_owner_replica_id?
SELECT replica_id FROM sync_metadata WHERE singleton = 1;


-- name: shared_owner_last_successful_sync_at?
SELECT last_successful_sync_at FROM sync_metadata WHERE singleton = 1;


-- name: shared_owner_server_library_created?
SELECT server_library_created FROM sync_metadata WHERE singleton = 1;


-- Thumbnail recovery and remote availability.


-- name: shared_request_thumbnail!
-- param: content_hash: &BookId
-- Check or make the cover; an existing thumbnail is confirmed, never replaced.
INSERT INTO book_transfer(content_hash, cover_state)
SELECT content_hash, 'pending' FROM book WHERE content_hash = :content_hash AND deleted_at IS NULL
ON CONFLICT(content_hash) DO UPDATE SET cover_state = 'pending';

-- name: shared_record_covers_ready!
-- param: hashes: &str
-- Every source of a stored cover (generation, provider, catalog, download) ends here.
INSERT INTO book_transfer(content_hash, cover_state)
SELECT b.content_hash, 'ready'
FROM json_each(:hashes) requested
JOIN book b ON b.content_hash = unhex(requested.value)
WHERE b.deleted_at IS NULL
ON CONFLICT(content_hash) DO UPDATE SET cover_state = 'ready'
WHERE book_transfer.cover_state IS NOT 'ready';

-- name: shared_discard_thumbnail!
-- param: content_hash: &BookId
UPDATE book_transfer SET cover_state = NULL WHERE content_hash = :content_hash AND cover_state = 'pending';


-- name: shared_scanner_sequence?
SELECT scan_seq FROM sync_metadata WHERE singleton = 1;


-- name: shared_advance_scanner_sequence ->
INSERT INTO sync_metadata(singleton,scan_seq) VALUES(1,1)
ON CONFLICT(singleton) DO UPDATE SET scan_seq=scan_seq+1
WHERE scan_seq<9223372036854775807
RETURNING scan_seq;


-- name: shared_scanner_enqueue_upload!
-- param: content_hash: &BookId
-- param: size_bytes: i64
-- Queues the bytes under a new upload id: one past any id still stored, so
-- an earlier upload's preparation never matches it.
INSERT INTO book_transfer(content_hash, upload_id, upload_size)
SELECT content_hash, (SELECT upload_seq + 1 FROM sync_metadata WHERE singleton=1), :size_bytes
FROM book WHERE content_hash = :content_hash
ON CONFLICT(content_hash) DO UPDATE SET upload_id = excluded.upload_id, upload_size = excluded.upload_size;



-- name: shared_scanner_publish_projection!
-- param: content_hash: &BookId
-- param: dir_id: &str
-- param: relative_path: &str
-- param: physical_size_bytes: Option<i64>
INSERT INTO local_file_projection(content_hash,dir_id,relative_path,physical_size_bytes)
VALUES(:content_hash,:dir_id,'/'||ltrim(:relative_path,'/'),:physical_size_bytes)
ON CONFLICT(content_hash,dir_id) DO UPDATE SET relative_path=excluded.relative_path,
    physical_size_bytes=COALESCE(excluded.physical_size_bytes,local_file_projection.physical_size_bytes)
WHERE local_file_projection.relative_path IS NOT excluded.relative_path
   OR (excluded.physical_size_bytes IS NOT NULL AND local_file_projection.physical_size_bytes IS NOT excluded.physical_size_bytes);


-- name: shared_occupied_file_names?
-- param: destination: &str
SELECT file_name FROM book_dir WHERE dir_id = :destination AND deleted_at IS NULL AND file_name IS NOT NULL;


-- name: shared_set_book_hash_downloaded!
-- param: content_hash: &BookId
-- param: is_downloaded: i32
UPDATE book_dir
SET is_downloaded = :is_downloaded
WHERE book_row_id = (SELECT row_id FROM book WHERE content_hash=:content_hash)
  AND deleted_at IS NULL AND is_downloaded IS NOT :is_downloaded;


-- name: shared_authors_insert_author_identity!
-- param: stable_id: &str
-- param: name: &str
INSERT INTO author_identity(stable_id, name)
VALUES(:stable_id, :name);


-- name: shared_bytes_seen ->
-- param: content_hash: &BookId
SELECT EXISTS(SELECT 1 FROM book_dir bd JOIN book b ON b.row_id=bd.book_row_id
              WHERE b.content_hash=:content_hash AND bd.size_bytes IS NOT NULL);

-- name: shared_record_size!
-- param: dir_id: &str
-- param: content_hash: &BookId
-- param: size_bytes: i64
UPDATE book_dir SET size_bytes=:size_bytes
WHERE dir_id=:dir_id AND book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash) AND size_bytes IS NOT :size_bytes;

-- name: shared_book_format?
-- param: content_hash: &BookId
SELECT format FROM book WHERE content_hash = :content_hash;

-- name: shared_book_name_conflict ->
-- param: dir_id: &str
-- param: file_name_key: &str
-- param: content_hash: &BookId
SELECT EXISTS(SELECT 1 FROM book_dir bd JOIN book b ON b.row_id=bd.book_row_id WHERE bd.dir_id=:dir_id AND portable_name_key(bd.file_name)=:file_name_key AND b.content_hash!=:content_hash AND bd.deleted_at IS NULL);

-- name: shared_live_book_placements?
-- param: content_hash: &BookId
-- The book's live placements; Rust turns each into a path.
SELECT bd.dir_id, bd.file_name, bd.is_downloaded
FROM book_dir bd
JOIN book b ON b.row_id = bd.book_row_id
WHERE b.content_hash = :content_hash AND b.deleted_at IS NULL AND bd.deleted_at IS NULL
ORDER BY bd.dir_id, bd.file_name;
