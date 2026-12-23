//! One complete ordered browse result per query.
use super::books::BookQuery;
use super::{BrowseOptions, LibraryBrowseData};
use crate::{Database, DatabaseError, text_search::TextMatchPage};
use content_address::BookId;
use library_model::{BookCardRow, BrowseEntry, BrowseLocation, BrowsePathSegment, BrowseRow, BookTextMatchPage, BrowseSection, DirId, LibraryBrowseQuery, LibraryFormatCount, LibraryLanguageCount, NotebookContents};
use rusqlite::Connection;
use std::collections::{BTreeSet, HashMap};
mod sources;

type Item = (i64, Option<DirId>);

enum Group {
    Link(BrowseRow),
    Container(BrowseRow, Vec<BrowseRow>),
    Shelf(BrowseRow, Vec<Item>),
}

#[derive(Default)]
pub(crate) struct BrowseResult {
    groups: Vec<Group>,
    direct: Vec<Item>,
    path: Vec<BrowsePathSegment>,
    language_counts: Vec<LibraryLanguageCount>,
    format_counts: Vec<LibraryFormatCount>,
    /// Text-search hits per book row.
    hits: HashMap<i64, usize>,
}

impl BrowseResult {
    fn project(self, books: &BookQuery<'_>) -> Result<LibraryBrowseData, DatabaseError> {
        let mut loaded = self.direct.iter().map(|item| item.0).collect::<BTreeSet<_>>();
        for group in &self.groups {
            if let Group::Shelf(_, order) = group {
                loaded.extend(order.iter().map(|item| item.0));
            }
        }
        let ids = loaded.into_iter().collect::<Vec<_>>();
        let cards = ids.iter().copied().zip(books.load_cards(&ids)?).collect::<HashMap<_, _>>();
        let card = |&(book, directory): &Item| {
            let mut card = cards[&book].clone();
            card.source_directory = directory;
            BrowseEntry::Book(card)
        };
        let mut entries = self
            .groups
            .into_iter()
            .map(|group| match group {
                Group::Link(row) => BrowseEntry::Link(row),
                Group::Container(parent, links) => BrowseEntry::Container(BrowseSection { parent, entries: links.into_iter().map(BrowseEntry::Link).collect() }),
                Group::Shelf(parent, order) => BrowseEntry::Shelf(BrowseSection { parent, entries: order.iter().map(&card).collect() }),
            })
            .collect::<Vec<_>>();
        entries.extend(self.direct.iter().map(card));
        // Hit counts size each book's result paginator before any excerpt loads.
        let notebook = self
            .hits
            .iter()
            .filter_map(|(row, &total)| Some((cards.get(row)?.library_file()?, NotebookContents::Matches(BookTextMatchPage { total, ..Default::default() }))))
            .collect();
        Ok(LibraryBrowseData { entries: entries.into(), path: self.path, language_counts: self.language_counts, format_counts: self.format_counts, notebook })
    }
}

impl Database {
    /// Resolve complete catalog groups before importing changes library membership.
    /// Subject membership includes descendants; overlapping groups share one card.
    pub fn catalog_selection_books(&self, queries: &[LibraryBrowseQuery]) -> Result<Vec<BookCardRow>, DatabaseError> {
        crate::catalog::read(|catalog| {
            self.with_read_snapshot(|| {
                let mut books = BTreeSet::new();
                for query in queries {
                    let mut options = BrowseOptions::from_query(query);
                    if !matches!(query.location, BrowseLocation::Catalog(_) | BrowseLocation::CatalogAuthor(_)) {
                        return Err(DatabaseError::from("catalog selections require catalog locations"));
                    }
                    if matches!(query.location, BrowseLocation::Catalog(_)) {
                        options.search.clear();
                    }
                    books.extend(self.scope_book_rows(query.location, &self.book_query(Some(catalog), &options)?)?);
                }
                super::cards::load(catalog, true, &books.into_iter().collect::<Vec<_>>())
            })
        })
    }

    /// Unique identities in this scope and its descendants: missing books for
    /// download, or downloaded books with a server copy for eviction.
    pub fn browse_book_ids(&self, query: &LibraryBrowseQuery, downloaded: bool) -> Result<Vec<BookId>, DatabaseError> {
        if matches!(query.location, BrowseLocation::Catalog(_) | BrowseLocation::CatalogAuthor(_)) {
            return Err(DatabaseError::from("catalog books must be imported before managing local copies"));
        }
        self.with_read_snapshot(|| {
            let options = BrowseOptions::from_query(query);
            let books = self.scope_book_rows(query.location, &self.book_query(None, &options)?)?;
            let ids = serde_json::to_string(&books)?;
            Ok(self
                .connection
                .prepare_cached(
                    "SELECT book.content_hash FROM json_each(?1) selected
                 JOIN book ON book.row_id=selected.value
                 JOIN library_book_presence presence ON presence.book_row_id=book.row_id
                 WHERE presence.downloaded=?2
                   AND (?2=0 OR EXISTS(SELECT 1 FROM book_transfer transfer
                                       WHERE transfer.content_hash=book.content_hash AND transfer.server_has_book))",
                )?
                .query_map(rusqlite::params![ids, downloaded], |row| row.get(0))?
                .collect::<Result<_, _>>()?)
        })
    }

    /// Select a whole scope without building browse rows, counts or cards.
    fn scope_book_rows(&self, location: BrowseLocation, query: &BookQuery<'_>) -> Result<BTreeSet<i64>, DatabaseError> {
        let options = query.options;
        let books = match location {
            BrowseLocation::RemoteCatalog(_) => return Err("remote catalog selection requires a loaded feed page".into()),
            BrowseLocation::Folder(_) | BrowseLocation::Subject(_) | BrowseLocation::Catalog(_) => query.tree_books(location, true, &[])?.into_iter().map(|(book, _)| book).collect(),
            BrowseLocation::Author(author) => query.author_books(author)?,
            BrowseLocation::Collection(collection) => match collection {
                Some(id) => query.collection_books(id)?,
                None => Vec::new(),
            },
            BrowseLocation::CatalogAuthor(Some(author)) => query.author_books(Some(author))?,
            BrowseLocation::Books | BrowseLocation::CatalogAuthor(None) => query.ordered()?,
            BrowseLocation::Home(shelf) => self.home_shelves(options.file_types)?.into_iter().filter(|found| found.shelf == shelf).flat_map(|found| found.books).collect(),
            BrowseLocation::Notebook => self.notebook_book_ids(options)?,
            BrowseLocation::TextSearch => self.text_search_ids(options, None)?.into_iter().map(|(book, _)| book).collect(),
        };
        Ok(books.into_iter().collect())
    }

    /// Resolve just the match slots requested by a book row's paginator.
    pub fn text_search_matches(&self, query: &library_model::NotebookQuery, book: BookId, offset: usize, limit: usize) -> Result<Option<TextMatchPage>, DatabaseError> {
        if query.search.trim().chars().take(3).count() < 3 {
            return Ok(None);
        }
        let options = BrowseOptions::from_query(&query.browse_query());
        self.with_read_snapshot(|| {
            use book_model::{BookFormat, BookTextCheckpoint, BookTextLocation};
            use device_sqlite::fts5::tokens;
            use library_model::{BookTextMatch, BookTextMatchPage};
            use rusqlite::OptionalExtension;
            let source = self
                .connection
                .prepare_cached("SELECT b.format,i.checkpoints,i.revision FROM book b LEFT JOIN book_text_state i ON i.row_id=b.row_id WHERE b.content_hash=?1")?
                .query_row([book], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?, row.get::<_, Option<String>>(2)?)))
                .optional()?;
            let Some((format, checkpoints, revision)) = source else { return Ok(None) };
            let Some((_, offsets)) = self.text_search_ids(&options, Some(book))?.pop() else { return Ok(None) };
            let format = BookFormat::from_code(format).ok_or_else(|| DatabaseError::from("text search book format is missing"))?;
            let total = offsets.len();
            let offset = offset.min(total);
            let end = offset.saturating_add(limit).min(total);
            let checkpoints: Vec<BookTextCheckpoint> = checkpoints.as_deref().map(crate::stored_document::decode).transpose()?.unwrap_or_default();
            let phrase_length = tokens(&self.connection, &query.search)?.len();
            let locations = offsets[offset..end]
                .iter()
                .map(|token| {
                    let token = *token as usize;
                    let start = checkpoints.partition_point(|point| point.start <= token).saturating_sub(1);
                    let end = checkpoints.partition_point(|point| point.start < token + phrase_length);
                    BookTextLocation { documents: checkpoints[start..end].iter().map(|point| point.document.clone()).collect(), token_offset: checkpoints.get(start).map_or(0, |point| token - point.start) }
                })
                .collect();
            Ok(Some(TextMatchPage { format, revision: revision.unwrap_or_default(), locations, page: BookTextMatchPage { matches: vec![BookTextMatch::default(); end - offset], offset, total } }))
        })
    }

    /// One snapshot contains every matching entry and every nested book row.
    pub fn browse(&self, query: &LibraryBrowseQuery) -> Result<LibraryBrowseData, DatabaseError> {
        self.browse_with(query, false)
    }

    /// Signed out: only books on this device, but folders stay visible.
    pub fn browse_local(&self, query: &LibraryBrowseQuery) -> Result<LibraryBrowseData, DatabaseError> {
        self.browse_with(query, true)
    }

    fn browse_with(&self, query: &LibraryBrowseQuery, local_only: bool) -> Result<LibraryBrowseData, DatabaseError> {
        let operation = |catalog: Option<&Connection>| {
            self.with_read_snapshot(|| {
                let options = BrowseOptions { local_only, ..BrowseOptions::from_query(query) };
                let books = self.book_query(catalog, &options)?;
                let result = self.prepare_browse_result(query.location, &books)?;
                let mut data = result.project(&books)?;
                if query.location == BrowseLocation::Notebook {
                    for book in data.entries.iter().filter_map(BrowseEntry::book) {
                        let Some(id) = book.library_file() else { continue };
                        let page = self.notebook_annotation_page(&options, id, 0)?;
                        data.notebook.insert(id, NotebookContents::Annotations(page));
                    }
                }
                Ok(data)
            })
        };
        if matches!(query.location, BrowseLocation::Catalog(_) | BrowseLocation::CatalogAuthor(_)) { crate::catalog::read(|catalog| operation(Some(catalog))) } else { operation(None) }
    }
}
