//! Work-scoped edition index contract.
use crate::*;
pub(crate) const INDEX: super::Index =
    super::Index { suffix: ".work-editions-v2.sqlite3", version: 2, name: "work editions", tables: &["SELECT work_id,edition_id,evidence FROM edition_lcc LIMIT 0", "SELECT work_id,book_year,edition_id FROM edition_year LIMIT 0"] };

#[derive(Deserialize)]
pub(crate) struct EditionEvidence {
    pub edition_id: i64,
    pub work_id: i64,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub book_year: Option<i32>,
    pub authors: Vec<String>,
    pub isbn13: String,
    pub codes: Vec<String>,
}
