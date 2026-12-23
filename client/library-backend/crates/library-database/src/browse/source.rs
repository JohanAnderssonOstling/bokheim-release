//! Source book fields shared by filtering, counts and card loading.
const LIBRARY: &str = r#"
source_books AS NOT MATERIALIZED (
 SELECT book.row_id,book.content_hash AS key,book.search_title,book.search_author,book.read_at,
        book.title,book.subtitle,book.author,coalesce(book.read_progress,0) AS progress,book.format,book.added_at,book.size_bytes,
        coalesce(presence.downloaded,0) AS downloaded,book.duration_ms AS audiobook_duration_ms,
        EXISTS(SELECT 1 FROM book_transfer transfer WHERE transfer.content_hash=book.content_hash AND transfer.cover_state='no_cover') AS no_cover,
        0 AS source_priority,0 AS external,0 AS downloadable,presence.book_row_id IS NOT NULL AS visible
 FROM book LEFT JOIN library_book_presence presence ON presence.book_row_id=book.row_id
),
languages AS NOT MATERIALIZED (SELECT book_row_id,language FROM book_language)
"#;

const CATALOG: &str = r#"
source_books AS NOT MATERIALIZED (
 SELECT book.row_id,book.content_hash AS key,book.search_title,book.search_author,NULL AS read_at,book.title,book.subtitle,book.author,
        0 AS progress,book.format,0 AS added_at,NULL AS size_bytes,0 AS downloaded,book.duration_ms AS audiobook_duration_ms,0 AS no_cover,
        book.source_priority,book.external,book.external=1 AND book.download_url IS NOT NULL AS downloadable,
        book.external=1 OR lower(hex(book.content_hash)) NOT IN (SELECT value FROM json_each(:held)) AS visible
 FROM book
),
languages AS NOT MATERIALIZED (SELECT book_row_id,language FROM book_language)
"#;

pub(super) fn relations(catalog: bool) -> &'static str {
    if catalog { CATALOG } else { LIBRARY }
}
