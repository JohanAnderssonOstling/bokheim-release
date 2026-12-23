//! Author names, heading aggregates, and indexed membership reads.
use super::books::BookQuery;
use super::{BrowseRow, invalid_integer_column, ordering, parse_uuid_column};
use crate::DatabaseError;
use crate::query_methods::text_column;
use book_model::{AUTHOR_MARC_RELATOR_CODE, AuthorId};
use library_model::BrowseLocation;
use rusqlite::{Row, types::Value};
use std::collections::HashMap;

const AUTHORS: &str = r#",
members AS NOT MATERIALIZED (
 SELECT credit.author_identity_id AS author_id,credit.book_row_id
 FROM book_contributor credit
 WHERE credit.role=:role AND trim(credit.name)!=''
),
names AS NOT MATERIALIZED (
 SELECT identity.id AS author_id,identity.stable_id AS identity,
        (SELECT min(credit.name) FROM book_contributor credit
         WHERE credit.author_identity_id=identity.id AND credit.role=:role AND trim(credit.name)!='') AS name
 FROM author_identity identity
)
"#;

impl BookQuery<'_> {
    pub(super) fn author_headings(&self) -> Result<Vec<BrowseRow>, DatabaseError> {
        let source = AUTHORS;
        let sql = format!(
            "{source}
            SELECT names.identity,names.name,count(DISTINCT eligible.row_id),count(DISTINCT CASE WHEN downloaded=1 THEN eligible.row_id END),min(source_priority)
            FROM names JOIN members USING(author_id) JOIN eligible ON eligible.row_id=members.book_row_id
            WHERE :search='' OR instr(normalize_search_text(names.name),:search)>0 GROUP BY names.author_id"
        );
        let role = &AUTHOR_MARC_RELATOR_CODE.0[..];
        let mut rows = Vec::new();
        let mut priorities = HashMap::new();
        self.read(&sql, &[(":role", &role)], |row| {
            let id = parse_uuid_column(text_column(row, 0)?, 0)?;
            let location = if self.catalog { BrowseLocation::CatalogAuthor(Some(id)) } else { BrowseLocation::Author(Some(id)) };
            rows.push(BrowseRow { page_turn: None, id: location, name: row.get(1)?, path: None, book_count: count(row, 2)?, downloaded_book_count: count(row, 3)?, size_bytes: None });
            priorities.insert(location, row.get::<_, u8>(4)?);
            Ok(())
        })?;
        rows.sort_unstable_by_key(|row| row.id);
        ordering::sort_rows(&mut rows, self.options.chip_sort);
        if self.catalog {
            ordering::prefer_rows(&mut rows, &|row| priorities[&row.id] == 0);
        }
        Ok(rows)
    }

    pub(super) fn author_name(&self, author: AuthorId) -> Result<Option<String>, DatabaseError> {
        let source = AUTHORS;
        let sql = format!("{source} SELECT name FROM names WHERE identity=:author AND name IS NOT NULL");
        let author = Value::Text(author.to_string());
        let role = &AUTHOR_MARC_RELATOR_CODE.0[..];
        let mut name = None;
        self.read(&sql, &[(":author", &author), (":role", &role)], |row| {
            name = Some(row.get(0)?);
            Ok(())
        })?;
        Ok(name)
    }

    /// The author index bounds both a single author's page and a batch of shelves.
    fn read_author_books(&self, selected: &[AuthorId], read: impl FnMut(&Row<'_>) -> rusqlite::Result<()>) -> Result<(), DatabaseError> {
        let source = AUTHORS;
        let sql = format!(
            "{source} SELECT DISTINCT names.identity,eligible.row_id
            FROM names CROSS JOIN members ON members.author_id=names.author_id CROSS JOIN eligible ON eligible.row_id=members.book_row_id
            WHERE names.identity IN (SELECT value FROM json_each(:authors))
              AND (:search='' OR text_match=1) ORDER BY {}",
            self.order()
        );
        let authors = serde_json::to_string(selected)?;
        let role = &AUTHOR_MARC_RELATOR_CODE.0[..];
        self.read(&sql, &[(":authors", &authors), (":role", &role)], read)
    }

    pub(super) fn author_orders(&self, selected: &[AuthorId]) -> Result<HashMap<AuthorId, Vec<i64>>, DatabaseError> {
        let mut orders = selected.iter().map(|&id| (id, Vec::new())).collect::<HashMap<_, _>>();
        if !selected.is_empty() {
            self.read_author_books(selected, |row| {
                orders.get_mut(&parse_uuid_column(text_column(row, 0)?, 0)?).expect("requested author").push(row.get(1)?);
                Ok(())
            })?;
        }
        Ok(orders)
    }

    pub(super) fn author_books(&self, author: Option<AuthorId>) -> Result<Vec<i64>, DatabaseError> {
        let mut books = Vec::new();
        if let Some(author) = author {
            self.read_author_books(&[author], |row| {
                books.push(row.get(1)?);
                Ok(())
            })?;
        } else {
            let source = AUTHORS;
            let sql = format!(
                "{source} SELECT eligible.row_id FROM eligible
                WHERE (:search='' OR text_match=1) AND EXISTS(SELECT 1 FROM members WHERE members.book_row_id=eligible.row_id)
                ORDER BY {}",
                self.order()
            );
            let role = &AUTHOR_MARC_RELATOR_CODE.0[..];
            self.read(&sql, &[(":role", &role)], |row| {
                books.push(row.get(0)?);
                Ok(())
            })?;
        }
        Ok(books)
    }
}

fn count(row: &Row<'_>, column: usize) -> rusqlite::Result<usize> {
    usize::try_from(row.get::<_, i64>(column)?).map_err(|_| invalid_integer_column(column, "author count must fit in usize"))
}
