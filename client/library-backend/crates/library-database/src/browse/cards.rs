//! One ordered card loader and decoder for library and catalog books.
use super::books::BookQuery;
use super::rows::read_book_card_row;
use crate::DatabaseError;
use library_model::BookCardRow;
use rusqlite::Connection;

impl BookQuery<'_> {
    pub(super) fn load_cards(&self, ids: &[i64]) -> Result<Vec<BookCardRow>, DatabaseError> {
        load(self.connection, self.catalog, ids)
    }
}

pub(super) fn load(connection: &Connection, catalog: bool, ids: &[i64]) -> Result<Vec<BookCardRow>, DatabaseError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let source = super::source::relations(catalog);
    let sql = format!(
        "WITH {source} SELECT source_books.key,external,downloadable,title,subtitle,author,progress,format,added_at,size_bytes,downloaded,no_cover,audiobook_duration_ms FROM json_each(:book_ids) selected CROSS JOIN source_books ON source_books.row_id=selected.value ORDER BY selected.key"
    );
    let book_ids = serde_json::to_string(ids)?;
    let mut statement = connection.prepare_cached(&sql)?;
    let mut cards = Vec::with_capacity(ids.len());
    let parameter = statement.parameter_index(":book_ids")?.expect("card IDs parameter");
    statement.raw_bind_parameter(parameter, book_ids)?;
    let mut rows = statement.raw_query();
    while let Some(row) = rows.next()? {
        cards.push(read_book_card_row(row, catalog)?);
    }
    if cards.len() != ids.len() {
        return Err(DatabaseError::from("a browsed book disappeared before its card was loaded"));
    }
    Ok(cards)
}
