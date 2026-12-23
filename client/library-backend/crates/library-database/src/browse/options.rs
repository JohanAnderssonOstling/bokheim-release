//! Normalize transport options once, before opening a browse snapshot.
pub(crate) use book_model::BookFormat;
pub(crate) use library_model::{BrowseBookSort, BrowseChipSort, BrowseLocation, LibraryBrowseQuery, LibraryFileTypeFilter};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct BrowseOptions {
    pub search: String,
    pub file_types: i32,
    pub languages: String,
    pub chip_sort: BrowseChipSort,
    pub book_sort: BrowseBookSort,
    pub hide_finished: bool,
    pub downloaded_only: bool,
    /// Hides books without a local copy, like `downloaded_only`, but keeps empty folders.
    pub local_only: bool,
}

impl BrowseOptions {
    pub fn from_query(query: &LibraryBrowseQuery) -> Self {
        let file_types = if query.file_types.is_empty() || query.file_types.contains(&LibraryFileTypeFilter::All) { 0 } else { query.file_types.iter().fold(0, |mask, filter| mask | file_type_query_value(*filter)) };
        if matches!(query.location, BrowseLocation::Home(_)) {
            return Self { file_types, ..Self::default() };
        }
        if matches!(query.location, BrowseLocation::Notebook | BrowseLocation::TextSearch) {
            let search = if matches!(query.location, BrowseLocation::TextSearch) { query.search.trim().to_owned() } else { book_model::normalize_search_text(&query.search) };
            return Self { search, ..Self::default() };
        }
        Self {
            // FTS normalizes both sides with its own tokenizer. NFKD here
            // would change scripts such as Hangul without changing the index.
            search: book_model::normalize_search_text(&query.search),
            file_types,
            languages: {
                let mut languages = query.languages.iter().map(|language| base_language(language)).filter(|language| !language.is_empty()).collect::<Vec<_>>();
                languages.sort();
                languages.dedup();
                if languages.is_empty() { String::new() } else { format!(",{},", languages.join(",")) }
            },
            chip_sort: query.chip_sort,
            book_sort: if matches!(query.location, BrowseLocation::Author(_)) { BrowseBookSort::Alphabetical } else { query.book_sort },
            hide_finished: query.hide_finished,
            downloaded_only: query.downloaded_only,
            local_only: false,
        }
    }
}

/// The mask of stored `BookFormat` codes a file-type filter matches.
pub(crate) fn file_type_query_value(filter: LibraryFileTypeFilter) -> i32 {
    match filter {
        LibraryFileTypeFilter::All => 0,
        LibraryFileTypeFilter::Book => BookFormat::Epub as i32 | BookFormat::Mobi as i32 | BookFormat::Fb2 as i32 | BookFormat::Cbz as i32,
        LibraryFileTypeFilter::Pdf => BookFormat::Pdf as i32,
        LibraryFileTypeFilter::Audiobook => BookFormat::M4b as i32 | BookFormat::Mp3Folder as i32,
    }
}

/// The file-type filter a stored `BookFormat` code belongs to. A book whose
/// format no device has observed yet shows as a book.
pub(crate) fn file_type_of(format: Option<i64>) -> LibraryFileTypeFilter {
    match format.and_then(BookFormat::from_code) {
        Some(BookFormat::Pdf) => LibraryFileTypeFilter::Pdf,
        Some(BookFormat::M4b | BookFormat::Mp3Folder) => LibraryFileTypeFilter::Audiobook,
        _ => LibraryFileTypeFilter::Book,
    }
}

pub(crate) use book_model::base_language;
