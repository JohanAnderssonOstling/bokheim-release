//! Collection search selects names, while standard filters select member books.
use super::books::BookQuery;
use super::{BrowseLocation, BrowseRow, DatabaseError, parse_uuid_column};
use crate::query_methods::text_column;
use book_model::CollectionId;
use library_model::BrowseChipSort;
use rusqlite::types::Value;

impl BookQuery<'_> {
    pub(super) fn collection_name(&self, id: CollectionId) -> Result<Option<String>, DatabaseError> {
        Ok(self.connection.query_row("SELECT min(name) FROM book_collection WHERE collection_id=?1", [id.to_string()], |row| row.get(0))?)
    }

    /// Series with more than one book, each with its books, in one query
    /// ordered by series and then by book.
    pub(super) fn collection_shelves(&self) -> Result<Vec<(BrowseRow, Vec<i64>)>, DatabaseError> {
        let series_order = match self.options.chip_sort {
            BrowseChipSort::BookCount => "series_books DESC,normalize_search_text(series_name),series_name",
            BrowseChipSort::TitleDescending => "normalize_search_text(series_name) DESC,series_name DESC",
            BrowseChipSort::Alphabetical | BrowseChipSort::Size | BrowseChipSort::SizeDescending => "normalize_search_text(series_name),series_name",
        };
        let mut shelves: Vec<(BrowseRow, Vec<i64>)> = Vec::new();
        self.read(
            &format!(
                "SELECT collection_id,series_name,series_books,series_downloaded,row_id FROM (
                   SELECT c.collection_id,min(c.name) OVER series AS series_name,count(*) OVER series AS series_books,sum(e.downloaded=1) OVER series AS series_downloaded,e.*
                   FROM eligible e JOIN book_collection c ON c.book_row_id=e.row_id
                   WHERE :search='' OR instr(normalize_search_text(c.name),:search)>0
                   WINDOW series AS (PARTITION BY c.collection_id))
                 WHERE series_books>1 ORDER BY {series_order},collection_id,{}",
                self.order()
            ),
            &[],
            |row| {
                let id = BrowseLocation::Collection(Some(parse_uuid_column(text_column(row, 0)?, 0)?));
                if shelves.last().is_none_or(|(series, _)| series.id != id) {
                    let series = BrowseRow { page_turn: None, id, name: row.get(1)?, path: None, book_count: row.get::<_, i64>(2)? as usize, downloaded_book_count: row.get::<_, i64>(3)? as usize, size_bytes: None };
                    shelves.push((series, Vec::new()));
                }
                shelves.last_mut().expect("series pushed").1.push(row.get(4)?);
                Ok(())
            },
        )?;
        Ok(shelves)
    }

    pub(super) fn collection_books(&self, id: CollectionId) -> Result<Vec<i64>, DatabaseError> {
        let mut books = Vec::new();
        self.read(
            &format!("SELECT e.row_id FROM eligible e JOIN book_collection c ON c.book_row_id=e.row_id WHERE c.collection_id=:collection AND (:search='' OR instr(normalize_search_text(c.name),:search)>0) ORDER BY {}", self.order()),
            &[(":collection", &Value::Text(id.to_string()))],
            |row| {
                books.push(row.get(0)?);
                Ok(())
            },
        )?;
        Ok(books)
    }
}
