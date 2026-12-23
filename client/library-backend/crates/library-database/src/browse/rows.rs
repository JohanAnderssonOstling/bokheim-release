//! Decode database rows without masking malformed values.

pub(crate) use crate::query_methods::parse_uuid_column;
pub use crate::query_methods::{invalid_integer_column, invalid_text_column};
pub(crate) use content_address::BookId;
use library_model::{BookCardRow, BookSource, CardKey};

pub(crate) fn read_book_card_row(row: &rusqlite::Row<'_>, catalog: bool) -> rusqlite::Result<BookCardRow> {
    let key = CardKey(row.get("key")?);
    let source = if row.get::<_, bool>("external")? {
        BookSource::ExternalCatalog { entry: key, downloadable: row.get("downloadable")? }
    } else {
        let book_id = BookId::from_bytes(key.0);
        if catalog { BookSource::Catalog { book_id } } else { BookSource::Library { book_id } }
    };
    let title = if catalog { row.get("title")? } else { book_model::display_title(row.get::<_, Option<String>>("title")?.as_deref()).to_owned() };
    let duration_column = row.as_ref().column_index("audiobook_duration_ms")?;
    let duration_ms: Option<i64> = row.get(duration_column)?;
    let size_column = row.as_ref().column_index("size_bytes")?;
    Ok(BookCardRow {
        source,
        title,
        subtitle: row.get("subtitle")?,
        author: row.get::<_, Option<String>>("author")?.unwrap_or_default(),
        progress: row.get::<_, Option<f32>>("progress")?.unwrap_or_default(),
        downloaded: row.get("downloaded")?,
        no_cover: row.get("no_cover")?,
        format_category: crate::browse::options::file_type_of(row.get("format")?),
        audiobook_duration_ms: duration_ms.map(u64::try_from).transpose().map_err(|e| invalid_integer_column(duration_column, e.to_string()))?,
        size_bytes: row.get::<_, Option<i64>>(size_column)?.map(u64::try_from).transpose().map_err(|error| invalid_integer_column(size_column, error.to_string()))?,
        format: row.get::<_, Option<i64>>("format")?.and_then(book_model::BookFormat::from_code),
        added_at: row.get::<_, Option<i64>>("added_at")?.unwrap_or_default(),
        source_directory: None,
    })
}
