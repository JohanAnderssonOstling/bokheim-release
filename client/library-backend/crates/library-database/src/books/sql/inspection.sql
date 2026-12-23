-- Inspection cache reads and writes for all book sources.

-- name: has_book_metadata_select ->
-- param: content_hash: &BookId
-- param: format: i64
SELECT EXISTS(
    SELECT 1 FROM book WHERE content_hash=:content_hash
      AND NOT EXISTS(SELECT 1 FROM collection_inspection_pending WHERE content_hash=:content_hash)
      AND format=:format AND EXISTS(SELECT 1 FROM sync_state_version v
          WHERE v.state_kind='book_add' AND v.state_key=:content_hash AND v.state_subkey='' AND v.body IS NOT NULL)
);
