-- Immutable scanner inventory snapshots and revision guards.

-- name: scanner_file_work_revision ->
SELECT revision FROM local_scan_clock WHERE singleton=1;

-- name: scanner_pending_directories?
-- param: directories: &str
-- Folders with placement differences and everything below them, with where each was
-- last materialized; Rust adds each folder's live path.
SELECT pending.value, projection.relative_path
FROM json_each(:directories) pending
LEFT JOIN local_directory_projection projection ON projection.dir_id = pending.value
UNION
SELECT projection.dir_id,projection.relative_path
FROM local_directory_projection projection LEFT JOIN dir d ON d.id=projection.dir_id
WHERE d.id IS NULL;

-- name: scanner_directory_projection_retained ->
-- param: dir_id: &str
-- param: parent_id: &str
-- param: relative_path: &str
SELECT EXISTS(
    SELECT 1 FROM dir d
    JOIN local_directory_projection p ON p.dir_id=d.id
    WHERE d.id=:dir_id AND d.parent_id=:parent_id AND d.deleted_at IS NULL
      AND trim(p.relative_path,'/')=trim(:relative_path,'/')
);

-- name: scanner_known_books?
-- param: mp3_folder_format: i64
SELECT bd.local_hash,b.content_hash,bd.dir_id,bd.file_name,CASE WHEN EXISTS(SELECT 1 FROM sync_state_version v WHERE v.state_kind='book_add' AND v.state_key=b.content_hash AND v.state_subkey='' AND v.body IS NOT NULL) AND NOT EXISTS(SELECT 1 FROM collection_inspection_pending pending WHERE pending.content_hash=b.content_hash) THEN b.format END,
       b.format,b.duration_ms,CAST(b.toc_json AS BLOB),CAST(b.tracks_json AS BLOB),
       CASE WHEN b.format=:mp3_folder_format THEN NOT EXISTS(SELECT 1 FROM local_audiobook_content WHERE book_id=b.content_hash) ELSE 0 END
FROM book_dir bd JOIN book b ON b.row_id=bd.book_row_id
WHERE bd.deleted_at IS NULL AND b.deleted_at IS NULL AND bd.local_hash IS NOT NULL AND bd.file_name IS NOT NULL;

-- name: scanner_known_directories?
SELECT id,parent_id,name,deleted_at IS NULL FROM dir;

-- name: scanner_tombstoned_files?
SELECT removed.dir_id,removed.file_name FROM book_dir removed JOIN book b ON b.row_id=removed.book_row_id
WHERE removed.file_name IS NOT NULL AND (removed.deleted_at IS NOT NULL OR b.deleted_at IS NOT NULL)
-- Only retained bytes are skipped; a file put back after removal is imported.
AND EXISTS(SELECT 1 FROM local_file_projection p WHERE p.content_hash=b.content_hash AND p.dir_id=removed.dir_id)
AND NOT EXISTS(SELECT 1 FROM book_dir live JOIN book owner ON owner.row_id=live.book_row_id
    WHERE live.dir_id=removed.dir_id AND live.file_name=removed.file_name AND live.deleted_at IS NULL AND owner.deleted_at IS NULL);

-- name: scanner_placements?
SELECT b.content_hash, bd.dir_id, bd.file_name,
       bd.local_hash, bd.is_downloaded, projection.relative_path
FROM book_dir bd JOIN book b ON b.row_id=bd.book_row_id
LEFT JOIN local_file_projection projection ON projection.content_hash=b.content_hash AND projection.dir_id=bd.dir_id
WHERE bd.deleted_at IS NULL AND b.deleted_at IS NULL AND bd.file_name IS NOT NULL
ORDER BY bd.dir_id,b.content_hash;

-- name: scanner_changed_placements?
-- param: revision: i64
-- param: directories: &str
WITH changed(content_hash) AS (
    SELECT content_hash FROM local_scan_changed_book INDEXED BY idx_local_scan_changed_revision WHERE revision>:revision
    UNION SELECT b.content_hash FROM json_each(:directories) affected
        JOIN book_dir bd ON bd.dir_id=affected.value JOIN book b ON b.row_id=bd.book_row_id
)
SELECT b.content_hash,bd.dir_id,bd.file_name,bd.local_hash,bd.is_downloaded,projection.relative_path
FROM changed CROSS JOIN book b ON b.content_hash=changed.content_hash
CROSS JOIN book_dir bd ON bd.book_row_id=b.row_id
LEFT JOIN local_file_projection projection ON projection.content_hash=b.content_hash AND projection.dir_id=bd.dir_id
WHERE bd.deleted_at IS NULL AND b.deleted_at IS NULL AND bd.file_name IS NOT NULL
ORDER BY bd.dir_id,b.content_hash;
