-- Project canonical state into book, directory and reader tables.

-- name: projection_book_state ?
-- param: book_key: &SqlParam<'_>
-- param: full: bool
-- param: changed_kinds: &str
-- param: annotations: &str
SELECT body,changed_at FROM sync_state_version
WHERE book_key=:book_key AND body IS NOT NULL
  AND (:full OR state_kind='book_lifecycle'
    OR (state_kind='book_content' AND 'book_add' IN (SELECT value FROM json_each(:changed_kinds)))
    OR (state_kind IN (SELECT value FROM json_each(:changed_kinds))
    AND (state_kind!='annotation' OR state_key IN (SELECT value FROM json_each(:annotations)))));

-- name: projection_directory_state ?
-- param: changes: &str
SELECT v.body FROM json_each(:changes) d JOIN sync_state_version v
ON v.state_kind=json_extract(d.value,'$[0]') AND v.state_key=json_extract(d.value,'$[1]') AND v.state_subkey=json_extract(d.value,'$[2]')
WHERE v.body IS NOT NULL ORDER BY v.state_kind,v.state_key;

-- name: projection_remove_directory !
-- param: id: &SqlParam<'_>
DELETE FROM dir WHERE id=:id AND id!='00000000-0000-0000-0000-000000000000';

-- name: projection_book_exists ->
-- param: content_hash: &SqlParam<'_>
SELECT EXISTS(SELECT 1 FROM book WHERE content_hash=:content_hash);

-- name: projection_book_deleted ->
-- param: content_hash: &SqlParam<'_>
SELECT deleted_at IS NOT NULL FROM book WHERE content_hash=:content_hash;

-- name: projection_set_book_lifecycle !
-- param: content_hash: &BookId
-- param: deleted_at: Option<i64>
-- param: origin: Option<&str>
UPDATE book SET deleted_at=:deleted_at,trash_origin_dir_id=:origin
WHERE content_hash=:content_hash AND (deleted_at,trash_origin_dir_id) IS NOT (:deleted_at,:origin);

-- name: projection_set_book_reading !
-- param: content_hash: &BookId
-- param: position: Option<&[u8]>
-- param: progress: f32
-- param: read_at: Option<i64>
UPDATE book SET read_pos=:position,read_progress=:progress,read_at=:read_at
WHERE content_hash=:content_hash AND (read_pos,read_progress,read_at) IS NOT (:position,:progress,:read_at);

-- name: projection_clear_deleted_downloads !
-- param: content_hash: &SqlParam<'_>
UPDATE book_dir SET is_downloaded=0 WHERE book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash) AND is_downloaded!=0;

-- name: projection_clear_description !
-- param: content_hash: &SqlParam<'_>
DELETE FROM book_description WHERE book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash);

-- name: projection_clear_navigation !
-- param: content_hash: &SqlParam<'_>
UPDATE book SET entry_count=NULL, toc_json=NULL, duration_ms=NULL, tracks_json=NULL WHERE content_hash=:content_hash AND toc_json IS NOT NULL;

-- name: projection_trim_annotations !
-- param: content_hash: &SqlParam<'_>
DELETE FROM annotation WHERE book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash) AND id NOT IN
       (SELECT state_key FROM sync_state_version WHERE state_kind='annotation' AND book_key=:content_hash AND body IS NOT NULL);

-- name: projection_trim_placements !
-- param: content_hash: &SqlParam<'_>
DELETE FROM book_dir WHERE book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash) AND dir_id NOT IN
       (SELECT state_subkey FROM sync_state_version WHERE state_kind='placement' AND book_key=:content_hash AND body IS NOT NULL);

-- name: projection_clear_narrator !
-- param: content_hash: &SqlParam<'_>
UPDATE book SET narrator=NULL WHERE content_hash=:content_hash AND narrator IS NOT NULL;

-- name: projection_clear_pdf_metadata !
-- param: content_hash: &SqlParam<'_>
DELETE FROM pdf_reader_metadata WHERE content_hash=:content_hash;

-- name: projection_trim_dirty_annotations !
-- param: content_hash: &SqlParam<'_>
-- param: annotations: &str
DELETE FROM annotation WHERE id IN (
    SELECT d.value FROM json_each(:annotations) d
    LEFT JOIN sync_state_version v ON v.state_kind='annotation' AND v.state_key=d.value AND v.state_subkey=''
    WHERE v.body IS NULL
) AND book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash);
