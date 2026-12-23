//! Alternative readings of a book's title, verified like the stored one.

use metadata_contract::books::TitleReading;
use metadata_contract::EditionIdentityQuery;

pub const MAX_ALTERNATIVE_QUERIES: usize = 4;

/// One query per distinct reading. A reading without authors is also tried
/// with the book's own credits.
pub fn queries(base: &EditionIdentityQuery, readings: &[TitleReading]) -> Vec<EditionIdentityQuery> {
    let mut queries = Vec::new();
    for reading in readings {
        let read_authors = (!reading.authors.is_empty() || reading.surname.is_some()).then(|| reading.authors.clone());
        for authors in read_authors.into_iter().chain(std::iter::once(base.authors.clone())) {
            let mut query = base.clone();
            query.title = reading.title.clone();
            query.authors = authors;
            query.author_surname = reading.surname.clone().filter(|_| query.authors.is_empty());
            query.book_year = query.book_year.or(reading.year);
            let equivalent = |other: &EditionIdentityQuery| {
                metadata_contract::matching::NormalizedTitle::new(&query.title).full == metadata_contract::matching::NormalizedTitle::new(&other.title).full && query.authors == other.authors && query.author_surname == other.author_surname
            };
            if equivalent(base) || queries.iter().any(equivalent) {
                continue;
            }
            query.query_id = format!("{}:alternative:{}", base.query_id, queries.len());
            queries.push(query);
            if queries.len() == MAX_ALTERNATIVE_QUERIES {
                return queries;
            }
        }
    }
    queries
}
