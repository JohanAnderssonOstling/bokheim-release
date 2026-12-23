-- Local thumbnail work.

-- name: pending_thumbnail_format?
-- param: content_hash: &BookId
SELECT b.format
FROM book b JOIN book_transfer transfer ON transfer.content_hash = b.content_hash AND transfer.cover_state = 'pending'
WHERE b.content_hash = :content_hash
  AND b.deleted_at IS NULL
  AND EXISTS(
    SELECT 1 FROM book_dir bd JOIN dir d ON d.id = bd.dir_id
    WHERE bd.book_row_id = b.row_id AND bd.deleted_at IS NULL AND d.deleted_at IS NULL
  );

-- name: thumbnail_without_cover!
-- param: content_hash: &BookId
-- The book itself has no cover: look one up from providers.
UPDATE book_transfer SET cover_state = 'lookup' WHERE content_hash = :content_hash AND cover_state = 'pending';

-- name: thumbnail_work_state?
-- param: content_hash: &BookId
SELECT cover_state FROM book_transfer WHERE content_hash = :content_hash AND cover_state IS NOT NULL;

-- name: pending_thumbnail_preparation?
SELECT b.content_hash
FROM book b JOIN book_transfer transfer ON transfer.content_hash=b.content_hash
WHERE b.deleted_at IS NULL AND transfer.cover_state='pending'
ORDER BY b.content_hash;
