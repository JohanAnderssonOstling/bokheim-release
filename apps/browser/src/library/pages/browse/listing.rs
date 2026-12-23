//! What a browse page lists — the folders or subjects under one location, and
//! the books with them.

use library_backend::LibraryBrowseData;
use std::collections::HashMap;
use std::{rc::Rc, sync::Arc};

use gpui::SharedString;
use library_model::{BookCardRow, BrowseBookSort, BrowseChipSort, BrowseEntry, BrowseLocation, BrowsePathSegment, BrowseRow, CardKey, DirId, LibraryBrowseQuery, NotebookContents, ROOT_DIR_ID};
use ui_components as components;

use super::controls::BrowseControls;
use crate::Route;
use crate::library::operations::BookCommands;
use crate::library::services::LibraryContext;
use crate::library::widgets::BookCardEvents;

/// What a browse page lists. Folders are real directories, with the
/// commands that go with them; subjects and authors are queries over the
/// library, Books is the flat library, and Home is its shelves of recent activity.
/// Catalog is the public-domain catalog's subject tree: books not in the library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BrowseKind {
    Home,
    Books,
    Folder,
    Subject,
    Author,
    Catalog,
    Notebook,
    TextSearch,
    Collection,
}

impl BrowseKind {
    pub(super) fn folder_commands(self) -> bool {
        self == Self::Folder
    }
    pub(super) fn copy_from_library(self) -> bool {
        self == Self::Books
    }
    pub(super) fn folder_actions(self) -> bool {
        self.folder_commands() || self.copy_from_library()
    }
    pub(super) fn catalog_import(self) -> bool {
        self == Self::Catalog && cfg!(not(target_arch = "wasm32"))
    }

    pub(super) fn root_location(self) -> BrowseLocation {
        // The catalog shown by author starts at `CatalogAuthor(None)`
        // instead; the navigator decides which.
        match self {
            Self::Home => BrowseLocation::Home(library_model::HomeShelf::RecentlyRead),
            Self::Books => BrowseLocation::Books,
            Self::Collection => BrowseLocation::Collection(None),
            Self::Folder => BrowseLocation::Folder(ROOT_DIR_ID),
            Self::Subject => BrowseLocation::Subject(library_model::ROOT_SUBJECT_ROUTE_ID),
            Self::Author => BrowseLocation::Author(None),
            Self::Catalog => BrowseLocation::Catalog(library_model::ROOT_SUBJECT_ROUTE_ID),
            Self::Notebook => BrowseLocation::Notebook,
            Self::TextSearch => BrowseLocation::TextSearch,
        }
    }

    pub(super) fn root_label(self) -> SharedString {
        Route::Library(self.route()).presentation().0.into()
    }

    /// Prefixes the element ids the page hands out.
    pub(super) fn list_prefix(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Books => "books",
            Self::Collection => "collections",
            Self::Folder => "folder",
            Self::Subject => "subject",
            Self::Author => "author",
            Self::Catalog => "catalog",
            Self::Notebook => "notebook",
            Self::TextSearch => "book-text-search",
        }
    }

    /// Only hierarchical collections can be shown as a graph.
    #[cfg(all(feature = "graph", not(feature = "kobo")))]
    pub(super) fn supports_graph(self) -> bool {
        matches!(self, Self::Folder | Self::Subject | Self::Catalog)
    }

    pub(super) fn child_icon(self) -> components::NavigationIcon {
        Route::Library(self.route()).presentation().1
    }
}

pub(super) use library_model::BrowseSection;

/// Resolved display items carry their placement and card, not layout indices.
#[derive(Clone)]
pub(super) enum BrowseItem {
    Child { row: BrowseRow, parent: Option<DirId> },
    Book(BookCardRow),
}

impl BrowseItem {
    pub(super) fn from_entry(entry: &BrowseEntry, parent: Option<DirId>) -> Self {
        match entry {
            BrowseEntry::Book(book) => Self::Book(book.clone()),
            BrowseEntry::Link(row) => Self::Child { row: row.clone(), parent },
            BrowseEntry::Container(section) | BrowseEntry::Shelf(section) => Self::Child { row: section.parent.clone(), parent },
        }
    }

    pub(super) fn child(&self) -> Option<&BrowseRow> {
        match self {
            Self::Child { row, .. } => Some(row),
            Self::Book(_) => None,
        }
    }
    pub(super) fn book(&self) -> Option<&BookCardRow> {
        match self {
            Self::Book(book) => Some(book),
            Self::Child { .. } => None,
        }
    }

    pub(super) fn key(&self) -> BrowseItemKey {
        match self {
            Self::Child { row, .. } => BrowseItemKey::Child(row.id),
            Self::Book(book) => BrowseItemKey::Book(book.key(), book.source_directory),
        }
    }
}

/// Internal identity keeps placements distinct; strings belong to UI element IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum BrowseItemKey {
    Child(BrowseLocation),
    Book(CardKey, Option<DirId>),
}
impl std::fmt::Display for BrowseItemKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Child(id) => write!(f, "chip:{id}"),
            Self::Book(key, Some(directory)) => write!(f, "book:{key}:placement:{directory}"),
            Self::Book(key, None) => write!(f, "book:{key}"),
        }
    }
}
pub(super) fn chip_id(id: BrowseLocation) -> SharedString {
    BrowseItemKey::Child(id).to_string().into()
}
pub(super) fn book_id(key: CardKey, directory: Option<DirId>) -> SharedString {
    BrowseItemKey::Book(key, directory).to_string().into()
}
/// One immutable result, shared by rendering and command targets. The index stores
/// positions only; row data stays in the query's entry array.
pub(in crate::library::pages) struct BrowseItems {
    pub(in crate::library::pages) entries: Arc<[BrowseEntry]>,
    pub(super) scope: BrowseLocation,
    indices: HashMap<SharedString, usize>,
}

impl BrowseItems {
    pub(super) fn new(entries: Arc<[BrowseEntry]>, scope: BrowseLocation) -> Rc<Self> {
        let indices = entries.iter().enumerate().map(|(index, entry)| (entry_key(entry).to_string().into(), index)).collect();
        Rc::new(Self { entries, scope, indices })
    }

    pub(super) fn at(&self, index: usize) -> Option<BrowseItem> {
        self.entries.get(index).map(|entry| BrowseItem::from_entry(entry, self.source()))
    }

    pub(super) fn get(&self, id: &SharedString) -> Option<BrowseItem> {
        if let Some(&index) = self.indices.get(id) {
            return self.at(index);
        }
        self.entries.iter().find_map(|entry| match entry {
            BrowseEntry::Container(section) | BrowseEntry::Shelf(section) => section.entries.iter().find(|entry| entry_key(entry).to_string() == id.as_ref()).map(|entry| BrowseItem::from_entry(entry, section.parent.id.folder())),
            _ => None,
        })
    }

    pub(super) fn source(&self) -> Option<DirId> {
        self.scope.folder()
    }

    pub(super) fn entries_in(&self, scope: Option<BrowseLocation>) -> &[BrowseEntry] {
        if scope.is_none_or(|scope| scope == self.scope) {
            return &self.entries;
        }
        self.entries
            .iter()
            .find_map(|entry| match entry {
                BrowseEntry::Container(section) | BrowseEntry::Shelf(section) if Some(section.parent.id) == scope => Some(&*section.entries),
                _ => None,
            })
            .unwrap_or(&[])
    }

    pub(super) fn contains_key(&self, id: &SharedString) -> bool {
        self.get(id).is_some()
    }
}

pub(super) fn entry_key(entry: &BrowseEntry) -> BrowseItemKey {
    match entry {
        BrowseEntry::Book(book) => BrowseItemKey::Book(book.key(), book.source_directory),
        BrowseEntry::Link(row) => BrowseItemKey::Child(row.id),
        BrowseEntry::Container(section) | BrowseEntry::Shelf(section) => BrowseItemKey::Child(section.parent.id),
    }
}

pub(super) fn resolve_items(ids: &[SharedString], items: &BrowseItems) -> Vec<BrowseItem> {
    ids.iter().filter_map(|id| items.get(id)).collect()
}

/// Route and displayed ancestry travel together, including missing routes
/// whose backend trail is empty. Requests cannot install one without the other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BrowseDestination {
    pub(super) location: BrowseLocation,
    pub(super) path: Vec<BrowsePathSegment>,
}

impl BrowseDestination {
    /// `root` is where an empty path leads: the kind's root, or for the
    /// catalog shown by author, its author index.
    pub(super) fn from_path(root: BrowseLocation, path: Vec<BrowsePathSegment>) -> Self {
        let location = path.last().map_or(root, |crumb| crumb.id);
        Self { location, path }
    }
}

/// Whether a chip still has books to bring onto this device. The browser
/// streams books it does not hold instead of downloading them, and catalog
/// books are added to the library, not downloaded.
pub(super) use crate::library::operations::can_download;

/// Whether a chip carries the download mark: only when it is partly on this
/// device. Which state is the common one differs from device to device, and on
/// one that holds almost nothing a mark on every remote chip would be on every
/// chip. A partly downloaded one is the exception either way — something begun
/// and not finished. A wholly remote one is downloaded from its menu instead.
pub(super) fn shows_download_mark(child: &BrowseRow) -> bool {
    child.downloaded_book_count > 0 && can_download(child)
}

/// The installed query and its complete ordered result.
pub(in crate::library::pages) struct BrowseListing {
    kind: BrowseKind,
    pub(super) controls: BrowseControls,
    pub(in crate::library::pages) installed_query: Option<LibraryBrowseQuery>,
    pub(in crate::library::pages) items: Rc<BrowseItems>,
    pub(super) book_start: usize,
    pub(in crate::library::pages) notebook: HashMap<content_address::BookId, NotebookContents>,
    commands: BookCommands,
}

impl BrowseListing {
    pub(super) fn new(ui: LibraryContext, kind: BrowseKind, book_events: BookCardEvents) -> Self {
        Self {
            kind,
            controls: Self::controls_for(kind, BrowseControls::library()),
            installed_query: None,
            items: BrowseItems::new(Arc::default(), kind.root_location()),
            book_start: 0,
            notebook: HashMap::new(),
            commands: BookCommands { ui, events: book_events, folder_commands: kind.folder_commands(), copy_from_library: kind.copy_from_library() },
        }
    }

    fn controls_for(kind: BrowseKind, mut controls: BrowseControls) -> BrowseControls {
        if kind == BrowseKind::Home {
            return controls.formats_only();
        }
        if matches!(kind, BrowseKind::Notebook | BrowseKind::TextSearch) {
            return BrowseControls::default();
        }
        if kind != BrowseKind::Folder {
            controls.collection_sorts.retain(|sort| !matches!(sort, BrowseChipSort::Size | BrowseChipSort::SizeDescending));
        }
        if kind == BrowseKind::Author {
            controls.book_sorts.clear();
        }
        if kind == BrowseKind::Collection {
            controls.collection_sorts.retain(|sort| matches!(sort, BrowseChipSort::Alphabetical | BrowseChipSort::BookCount));
        }
        if kind == BrowseKind::Books {
            controls.collection_sorts.clear();
        }
        // Catalog books have no reading history to sort by. The catalog can
        // be shown by subject or by author.
        if kind == BrowseKind::Catalog {
            controls.book_sorts.retain(|sort| !matches!(sort, BrowseBookSort::RecentlyRead | BrowseBookSort::Progress | BrowseBookSort::ProgressDescending | BrowseBookSort::Size | BrowseBookSort::SizeDescending));
            controls.downloaded = false;
            controls.hide_finished = false;
            controls.groupings = true;
        }
        controls
    }

    pub(super) fn install(&mut self, data: LibraryBrowseData, query: LibraryBrowseQuery) -> Vec<BrowsePathSegment> {
        let LibraryBrowseData { entries, path, language_counts, format_counts, notebook } = data;
        self.items = BrowseItems::new(entries, query.location);
        self.book_start = self.items.entries.iter().position(|entry| matches!(entry, BrowseEntry::Book(_))).unwrap_or(self.items.entries.len());
        self.notebook = notebook;
        self.controls = Self::controls_for(self.kind, BrowseControls::library_with_facets(&language_counts, &format_counts));
        match query.location {
            BrowseLocation::Collection(None) => self.controls.book_sorts.clear(),
            BrowseLocation::Collection(Some(_)) => self.controls.collection_sorts.clear(),
            _ => {}
        }
        if matches!(query.location, BrowseLocation::RemoteCatalog(_)) {
            self.controls = BrowseControls::default();
        }
        self.installed_query = Some(query);
        path
    }

    pub(in crate::library::pages) fn book_count(&self) -> usize {
        self.items.entries.len() - self.book_start
    }

    pub(super) fn child_count(&self) -> usize {
        self.book_start
    }

    pub(super) fn keys(&self, books_only: bool) -> impl Iterator<Item = BrowseItemKey> + '_ {
        self.items.entries[if books_only { self.book_start } else { 0 }..].iter().map(entry_key)
    }

    pub(super) fn item(&self, id: &SharedString) -> Option<BrowseItem> {
        self.items.get(id)
    }

    pub(super) fn commands(&self) -> BookCommands {
        self.commands.clone()
    }

    pub(super) fn child(&self, id: BrowseLocation) -> Option<BrowseRow> {
        self.item(&chip_id(id))?.child().cloned()
    }
}

pub(super) fn is_author_heading(location: BrowseLocation) -> bool {
    matches!(location, BrowseLocation::Author(Some(_)) | BrowseLocation::CatalogAuthor(Some(_)))
}

/// Author shelves show books; container previews show only nested entries.
pub(super) fn is_book_shelf(location: BrowseLocation) -> bool {
    matches!(location, BrowseLocation::Author(_) | BrowseLocation::CatalogAuthor(_))
}

#[cfg(test)]
mod tests {
    #[test]
    fn folder_placements_have_distinct_selection_and_cursor_ids() {
        let key = CardKey([1; 32]);
        let first = book_id(key, Some(DirId::from_u128(1)));
        let second = book_id(key, Some(DirId::from_u128(2)));
        let unplaced = book_id(key, None);
        assert_ne!(first, second, "two placements of one book must remain independently selectable");
        assert_ne!(first, unplaced);
        assert_ne!(second, unplaced);
    }

    use super::book_id;
    use library_model::{CardKey, DirId};
}
