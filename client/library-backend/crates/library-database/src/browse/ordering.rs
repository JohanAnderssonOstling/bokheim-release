//! Stable alphabetical and book-count ordering for browse sections.
use crate::browse::BrowseRow;
use library_model::BrowseChipSort;
use std::cmp::Reverse;

/// SQL over normalized book sort keys, with a stable identity tie-breaker.
/// Unknown sizes remain last in either direction.
pub(super) fn book_order(sort: library_model::BrowseBookSort) -> String {
    use library_model::BrowseBookSort;
    match sort {
        BrowseBookSort::RecentlyRead => "read_at DESC,search_title,title,key",
        BrowseBookSort::TitleDescending => "search_title DESC,title DESC,key",
        BrowseBookSort::Author => "search_author,search_title,title,key",
        BrowseBookSort::AuthorDescending => "search_author DESC,search_title,title,key",
        BrowseBookSort::Size => "size_bytes IS NULL,size_bytes,search_title,title,key",
        BrowseBookSort::SizeDescending => "size_bytes IS NULL,size_bytes DESC,search_title,title,key",
        BrowseBookSort::Progress => "progress,search_title,title,key",
        BrowseBookSort::ProgressDescending => "progress DESC,search_title,title,key",
        BrowseBookSort::Alphabetical => "search_title,title,key",
    }
    .into()
}

pub(super) fn sort_rows(rows: &mut [BrowseRow], sort: BrowseChipSort) {
    rows.sort_by_cached_key(|row| (book_model::normalize_search_text(&row.name), row.name.clone(), row.id));
    match sort {
        BrowseChipSort::TitleDescending => rows.reverse(),
        BrowseChipSort::BookCount => rows.sort_by_key(|row| Reverse(row.book_count)),
        BrowseChipSort::Size => rows.sort_by_key(|row| (row.size_bytes.is_none(), row.size_bytes)),
        BrowseChipSort::SizeDescending => rows.sort_by_key(|row| (row.size_bytes.is_none(), Reverse(row.size_bytes))),
        BrowseChipSort::Alphabetical => {}
    }
}

/// Put preferred rows first while preserving the order within both groups.
pub(super) fn prefer_rows(rows: &mut [BrowseRow], preferred: &dyn Fn(&BrowseRow) -> bool) {
    rows.sort_by_key(|row| !preferred(row));
}
