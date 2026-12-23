//! Filtering and ordering shared by browse pages. Each page picks candidate
//! books its own way; these apply the page's filters and book order to them.
use super::{BrowseOptions, ordering};
use crate::{Database, DatabaseError, SqlParam};
use library_model::{BrowseBookSort, FINISHED_PROGRESS_THRESHOLD};
use rusqlite::{Connection, Row};

const FILTERS: &str = r#",
eligible AS (
 SELECT source_books.*,
        CASE WHEN :search='' THEN 0 ELSE instr(search_title,:search)>0 OR instr(search_author,:search)>0 END AS text_match
 FROM source_books
 WHERE visible AND (:downloaded_only=0 OR downloaded=1)
   AND (:formats=0 OR (:formats & format)!=0)
   AND (:languages='' OR EXISTS(SELECT 1 FROM languages
        WHERE languages.book_row_id=source_books.row_id AND instr(:languages,',' || languages.language || ',')>0))
   -- Every language of a multilingual catalog edition must be selected.
   AND (:languages='' OR NOT :catalog OR NOT EXISTS(SELECT 1 FROM languages
        WHERE languages.book_row_id=source_books.row_id AND instr(:languages,',' || languages.language || ',')=0))
   AND (:finished=0 OR progress<:threshold)
)
"#;

pub(super) struct BookQuery<'a> {
    pub(super) connection: &'a Connection,
    pub(super) catalog: bool,
    pub(super) options: &'a BrowseOptions,
    held: String,
}

impl Database {
    pub(super) fn book_query<'a>(&'a self, catalog: Option<&'a Connection>, options: &'a BrowseOptions) -> Result<BookQuery<'a>, DatabaseError> {
        let held = if catalog.is_some() { serde_json::to_string(&self.library_book_hashes()?)? } else { String::new() };
        Ok(BookQuery { connection: catalog.unwrap_or(&self.connection), catalog: catalog.is_some(), options, held })
    }
}

impl BookQuery<'_> {
    /// Append an explicit selection to the source's common eligible-book relation.
    pub(super) fn read(&self, sql: &str, parameters: &[(&str, &SqlParam<'_>)], mut read: impl FnMut(&Row<'_>) -> rusqlite::Result<()>) -> Result<(), DatabaseError> {
        let source = super::source::relations(self.catalog);
        let sql = format!("WITH RECURSIVE {source} {FILTERS} {sql}");
        let threshold = f64::from(FINISHED_PROGRESS_THRESHOLD);
        let downloaded_only = self.options.downloaded_only || self.options.local_only;
        let defaults: [(&str, &SqlParam<'_>); 8] = [
            (":held", &self.held),
            (":catalog", &self.catalog),
            (":search", &self.options.search),
            (":languages", &self.options.languages),
            (":formats", &self.options.file_types),
            (":finished", &self.options.hide_finished),
            (":downloaded_only", &downloaded_only),
            (":threshold", &threshold),
        ];
        let mut statement = self.connection.prepare_cached(&sql)?;
        for (name, value) in defaults.iter().chain(parameters) {
            if let Some(index) = statement.parameter_index(name)? {
                statement.raw_bind_parameter(index, value)?;
            }
        }
        let mut rows = statement.raw_query();
        while let Some(row) = rows.next()? {
            read(row)?;
        }
        Ok(())
    }

    pub(super) fn order(&self) -> String {
        let order = ordering::book_order(self.options.book_sort);
        if self.catalog && self.options.book_sort == BrowseBookSort::Alphabetical { format!("(source_priority=0) DESC,{order}") } else { order }
    }

    pub(super) fn ordered(&self) -> Result<Vec<i64>, DatabaseError> {
        let sql = format!("SELECT row_id FROM eligible WHERE :search='' OR text_match=1 ORDER BY {}", self.order());
        let mut books = Vec::new();
        self.read(&sql, &[], |row| {
            books.push(row.get(0)?);
            Ok(())
        })?;
        Ok(books)
    }
}
