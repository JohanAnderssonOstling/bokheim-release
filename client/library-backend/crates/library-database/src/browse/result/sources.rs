//! Source adapters prepare identities and navigation without hydrating cards.
use super::*;
use crate::browse::books::BookQuery;
use library_model::HomeShelf;

impl Database {
    pub(super) fn prepare_browse_result(&self, location: BrowseLocation, books: &BookQuery<'_>) -> Result<BrowseResult, DatabaseError> {
        let options = books.options;
        let mut result = match location {
            BrowseLocation::Collection(collection) => {
                let mut result = BrowseResult::default();
                if let Some(id) = collection {
                    if let Some(name) = books.collection_name(id)? {
                        result.path.push(BrowsePathSegment { id: location, name });
                    }
                    result.direct = books.collection_books(id)?.into_iter().map(|book| (book, None)).collect();
                } else {
                    // Searching lists matching names; otherwise each series is a shelf.
                    result.groups = books
                        .collection_shelves()?
                        .into_iter()
                        .map(|(row, order)| if options.search.is_empty() { Group::Shelf(row, order.into_iter().map(|book| (book, None)).collect()) } else { Group::Link(row) })
                        .collect();
                }
                result
            }
            BrowseLocation::RemoteCatalog(_) => return Err("remote catalogs are loaded by the catalog service".into()),
            BrowseLocation::Folder(_) | BrowseLocation::Subject(_) | BrowseLocation::Catalog(_) => books.prepare_tree_result(location)?,
            BrowseLocation::Home(shelf) => self.prepare_home_result(shelf, options.file_types)?,
            BrowseLocation::Author(author) | BrowseLocation::CatalogAuthor(author) => {
                let mut result = BrowseResult::default();
                if author.is_none() {
                    let headings = books.author_headings()?;
                    if options.search.is_empty() {
                        let authors = headings
                            .iter()
                            .filter_map(|row| match row.id {
                                BrowseLocation::Author(id) | BrowseLocation::CatalogAuthor(id) => id,
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        let mut orders = books.author_orders(&authors)?;
                        result.groups = headings.into_iter().zip(authors).map(|(row, id)| Group::Shelf(row, orders.remove(&id).expect("requested author").into_iter().map(|book| (book, None)).collect())).collect();
                    } else {
                        result.groups = headings.into_iter().map(Group::Link).collect();
                    }
                } else if let Some(id) = author
                    && let Some(name) = books.author_name(id)?
                {
                    result.path.push(BrowsePathSegment { id: location, name });
                }
                if author.is_some() || !options.search.is_empty() {
                    result.direct = books.author_books(author)?.into_iter().map(|book| (book, None)).collect();
                }
                result
            }
            BrowseLocation::Notebook => BrowseResult { direct: self.notebook_book_ids(options)?.into_iter().map(|book| (book, None)).collect(), ..Default::default() },
            BrowseLocation::TextSearch => {
                let found = self.text_search_ids(options, None)?;
                BrowseResult { direct: found.iter().map(|(book, _)| (*book, None)).collect(), hits: found.into_iter().map(|(book, offsets)| (book, offsets.len())).collect(), ..Default::default() }
            }
            BrowseLocation::Books => BrowseResult { direct: books.ordered()?.into_iter().map(|book| (book, None)).collect(), ..Default::default() },
        };
        if !matches!(location, BrowseLocation::Notebook | BrowseLocation::TextSearch) {
            (result.language_counts, result.format_counts) = books.facets()?;
        }
        Ok(result)
    }

    /// One shelf's books, with links naming every shelf that has any.
    fn prepare_home_result(&self, shelf: HomeShelf, formats: i32) -> Result<BrowseResult, DatabaseError> {
        let mut result = BrowseResult::default();
        for found in self.home_shelves(formats)?.into_iter().filter(|found| !found.books.is_empty()) {
            // Shelves offer no download of their own; each card shows its state.
            result.groups.push(Group::Link(BrowseRow { page_turn: None, id: BrowseLocation::Home(found.shelf), name: String::new(), path: None, book_count: found.books.len(), downloaded_book_count: 0, size_bytes: None }));
            if found.shelf == shelf {
                result.direct = found.books.into_iter().map(|book| (book, None)).collect();
            }
        }
        Ok(result)
    }
}

impl BookQuery<'_> {
    fn prepare_tree_result(&self, location: BrowseLocation) -> Result<BrowseResult, DatabaseError> {
        let options = self.options;
        let tree = self.tree(location)?;
        let groups = tree
            .children(location, options)
            .into_iter()
            .map(|parent| {
                if options.search.is_empty() {
                    let children = tree.children(parent.id, options);
                    Group::Container(parent, children)
                } else {
                    Group::Link(parent)
                }
            })
            .collect();
        let direct = self.tree_books(location, !options.search.is_empty(), &tree.absorbed)?;
        Ok(BrowseResult { groups, path: tree.path, direct, ..Default::default() })
    }
}
