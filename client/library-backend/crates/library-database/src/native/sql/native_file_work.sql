-- Physical file snapshots and conditional commits.

-- name: native_projected_books?
SELECT DISTINCT p.content_hash
FROM local_file_projection p LEFT JOIN book b ON b.content_hash=p.content_hash
LEFT JOIN book_dir bd ON bd.book_row_id=b.row_id AND bd.dir_id=p.dir_id
LEFT JOIN dir d ON d.id=p.dir_id
LEFT JOIN local_directory_projection folder ON folder.dir_id=p.dir_id
WHERE b.row_id IS NULL OR d.id IS NULL
   OR (b.deleted_at IS NULL AND d.deleted_at IS NULL AND bd.trash_origin_dir_id IS NULL
       AND (bd.book_row_id IS NULL OR bd.deleted_at IS NOT NULL
            OR p.relative_path IS NOT (CASE WHEN p.dir_id='00000000-0000-0000-0000-000000000000' THEN '' ELSE rtrim(folder.relative_path,'/') END)||'/'||bd.file_name))
UNION
SELECT b.content_hash FROM book b JOIN book_dir bd ON bd.book_row_id=b.row_id
JOIN dir d ON d.id=bd.dir_id
WHERE b.deleted_at IS NULL AND bd.deleted_at IS NULL AND d.deleted_at IS NULL
  AND EXISTS(SELECT 1 FROM local_file_projection source WHERE source.content_hash=b.content_hash)
  AND (bd.is_downloaded=0 OR NOT EXISTS(SELECT 1 FROM local_file_projection p WHERE p.content_hash=b.content_hash AND p.dir_id=bd.dir_id))
ORDER BY content_hash;

-- name: native_directory_snapshot?
-- param: dir_id: &str
SELECT CASE WHEN projection.relative_path IS NOT NULL THEN '/' || ltrim(projection.relative_path, '/') END,
       directory.parent_id, directory.name
FROM dir directory
LEFT JOIN local_directory_projection projection ON projection.dir_id = directory.id
WHERE directory.id = :dir_id AND directory.deleted_at IS NULL;

-- name: native_directory_sibling_names?
-- param: parent_id: &str
SELECT name FROM dir WHERE parent_id = :parent_id AND deleted_at IS NULL;

-- name: native_directory_rename_conflict ->
-- param: dir_id: &str
-- param: name: &str
SELECT EXISTS(
    SELECT 1 FROM dir
    WHERE parent_id = (SELECT parent_id FROM dir WHERE id = :dir_id)
      AND id <> :dir_id AND name = :name AND deleted_at IS NULL
);

-- name: native_move_projection_paths!
-- param: prefix: &str
-- param: replacement: &str
-- param: upper: &str
UPDATE local_file_projection
SET relative_path = :replacement || substr(relative_path, length(:prefix) + 1)
WHERE relative_path >= :prefix AND relative_path < :upper;

-- name: native_move_directory_projection_paths!
-- param: prefix: &str
-- param: replacement: &str
-- param: upper: &str
UPDATE local_directory_projection
SET relative_path = :replacement || substr(relative_path, length(:prefix) + 1)
WHERE relative_path >= :prefix AND relative_path < :upper;

-- name: native_set_directory_projection!
-- param: dir_id: &str
-- param: relative_path: &str
INSERT INTO local_directory_projection(dir_id, relative_path) VALUES (:dir_id, '/'||ltrim(:relative_path,'/'))
ON CONFLICT(dir_id) DO UPDATE SET relative_path = excluded.relative_path;

-- name: native_rename_book!
-- param: dir_id: &str
-- param: content_hash: &BookId
-- param: name: &str
UPDATE book_dir SET file_name=:name WHERE dir_id=:dir_id AND book_row_id=(SELECT row_id FROM book WHERE content_hash=:content_hash);

-- Last materialized locations, including retained files for trashed books.
-- name: native_file_projection_paths?
-- param: content_hash: &BookId
SELECT p.dir_id, p.relative_path,
       b.row_id IS NULL OR d.id IS NULL,
       bd.book_row_id IS NOT NULL AND d.id IS NOT NULL
           AND (b.deleted_at IS NOT NULL OR bd.trash_origin_dir_id IS NOT NULL OR d.deleted_at IS NOT NULL)
FROM local_file_projection p
LEFT JOIN book b ON b.content_hash=p.content_hash
LEFT JOIN book_dir bd ON bd.book_row_id=b.row_id AND bd.dir_id=p.dir_id
LEFT JOIN dir d ON d.id=p.dir_id
WHERE p.content_hash=:content_hash ORDER BY p.relative_path;

-- name: native_record_remote_book!
-- param: content_hash: &BookId
INSERT INTO book_transfer(content_hash,server_has_book) SELECT content_hash,1 FROM book WHERE content_hash=:content_hash
ON CONFLICT(content_hash) DO UPDATE SET server_has_book=1;

-- name: native_directory_purges?
SELECT p.dir_id,trim(p.relative_path,'/')
FROM local_directory_projection p LEFT JOIN dir d ON d.id=p.dir_id
WHERE d.id IS NULL
ORDER BY length(trim(p.relative_path,'/')) DESC,p.dir_id;

-- name: native_directory_purge_ready ->
-- param: dir_id: &str
-- param: relative_path: &str
-- param: prefix: &str
SELECT EXISTS(
    SELECT 1 FROM local_directory_projection p LEFT JOIN dir d ON d.id=p.dir_id
    WHERE p.dir_id=:dir_id AND trim(p.relative_path,'/')=:relative_path AND d.id IS NULL
)
AND NOT EXISTS(
    SELECT 1 FROM local_file_projection
    WHERE ltrim(relative_path,'/')=:relative_path OR substr(ltrim(relative_path,'/'),1,length(:prefix))=:prefix
)
AND NOT EXISTS(
    SELECT 1 FROM local_directory_projection
    WHERE dir_id!=:dir_id AND (trim(relative_path,'/')=:relative_path OR substr(ltrim(relative_path,'/'),1,length(:prefix))=:prefix)
);

-- name: native_forget_purged_directory!
-- param: dir_id: &str
-- param: relative_path: &str
DELETE FROM local_directory_projection WHERE dir_id=:dir_id AND trim(relative_path,'/')=:relative_path
    AND NOT EXISTS(SELECT 1 FROM dir WHERE id=:dir_id);
