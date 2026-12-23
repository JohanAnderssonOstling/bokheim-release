//! Where a browse page is and what it lists there: the location, the sort and
//! filter choices, the installed listing, and the request that replaces it.
//! The page's views read it and redraw when it loads; none of them load
//! anything themselves.

use ui_text::text;

use ui_components::user_facing_error;

use gpui::{Context, EventEmitter, SharedString, Subscription, Task};
use library_backend::LibraryBrowseData;
use library_database::DatabaseError;
use library_model::{BrowseEntry, BrowseLocation, BrowsePathSegment, BrowseRow, LibraryBrowseQuery, NotebookQuery};
use std::rc::Rc;

use super::catalog_paging::CatalogPaging;
use super::controls::{BrowseOptions, BrowseOptionsEvent};
use super::listing::{BrowseDestination, BrowseItem, BrowseKind, BrowseListing, chip_id};
use crate::library::services::{LibraryContentsChanged, LibraryContext};
use ui_components::browse_profile::Stage;

/// A listing was installed.
pub(in crate::library::pages) struct Loaded {
    /// The location the page was on before, when this load moved it.
    pub(super) left: Option<BrowseLocation>,
    /// Whether this load refreshed the same contents rather than replacing them.
    pub(in crate::library::pages) refresh: bool,
}

#[derive(Default)]
pub(super) enum BrowseLoad {
    #[default]
    Idle,
    Loading {
        query: LibraryBrowseQuery,
        _task: Task<()>,
    },
    Failed {
        message: SharedString,
        destination: BrowseDestination,
    },
}

impl BrowseLoad {
    pub(super) fn busy(&self) -> bool {
        matches!(self, Self::Loading { .. })
    }
}

pub(in crate::library::pages) struct BrowseNavigator {
    ui: LibraryContext,
    pub(in crate::library::pages) kind: BrowseKind,
    pub(super) destination: BrowseDestination,
    pub(in crate::library::pages) listing: BrowseListing,
    pub(super) options: BrowseOptions,
    /// Graph search filters the hierarchy locally, leaving its book panel unfiltered.
    search_graph: bool,
    pub(super) load: BrowseLoad,
    /// Infer and save initial catalog languages only when no preference is stored.
    catalog_languages_pending: bool,
    refresh_pending: bool,
    pub(super) remote: CatalogPaging,
    pub(super) custom_catalogs: Vec<BrowseRow>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Loaded> for BrowseNavigator {}

impl BrowseNavigator {
    pub(in crate::library::pages) fn error(&self) -> Option<&SharedString> {
        match &self.load {
            BrowseLoad::Failed { message, .. } => Some(message),
            _ => None,
        }
    }

    pub(in crate::library::pages) fn is_loading(&self) -> bool {
        matches!(self.load, BrowseLoad::Loading { .. }) || self.refresh_pending
    }

    pub(in crate::library::pages) fn library(&self) -> &LibraryContext {
        &self.ui
    }

    pub(super) fn library_id(&self) -> uuid::Uuid {
        *self.ui.backend().id()
    }

    /// Folder controls act on the filters of the displayed response, including
    /// while a replacement query is loading. Search matches folder names here.
    pub(super) fn child_query(&self, location: BrowseLocation) -> LibraryBrowseQuery {
        let mut query = self.listing.installed_query.clone().unwrap_or_else(|| self.options.backend_query(location, false));
        query.location = location;
        query.search.clear();
        query
    }

    /// A displayed section belongs to the installed response, even while a
    /// different filter or sort is still being loaded in the background.
    pub(in crate::library::pages) fn notebook(ui: LibraryContext, text: bool, cx: &mut Context<Self>) -> Self {
        let kind = if text { BrowseKind::TextSearch } else { BrowseKind::Notebook };
        let listing = BrowseListing::new(ui.clone(), kind, Rc::new(|_, _, _| {}));
        Self::new(ui, kind, listing, cx)
    }

    pub(in crate::library::pages) fn notebook_query(&self) -> NotebookQuery {
        NotebookQuery { search: self.options.search.clone() }
    }

    pub(super) fn new(ui: LibraryContext, kind: BrowseKind, listing: BrowseListing, cx: &mut Context<Self>) -> Self {
        let mut options = BrowseOptions::for_controls(&listing.controls);
        // The catalog opens grouped as it was last left.
        options.by_author = kind == BrowseKind::Catalog && crate::preferences::current_catalog_grouping(cx) == app_preferences::CatalogGrouping::Author;
        let stored_languages = crate::preferences::current_catalog_languages(cx);
        let catalog_languages_pending = kind == BrowseKind::Catalog && stored_languages.is_none();
        if kind == BrowseKind::Catalog
            && let Some(languages) = stored_languages
        {
            options.languages = languages;
        }
        let updates = ui.updates();
        let subscriptions = if matches!(kind, BrowseKind::Notebook | BrowseKind::TextSearch) { Vec::new() } else { vec![cx.subscribe(&updates, |navigator, _, _: &LibraryContentsChanged, cx| navigator.invalidate(cx))] };
        let root = if options.by_author { BrowseLocation::CatalogAuthor(None) } else { kind.root_location() };
        #[cfg(all(feature = "graph", not(feature = "kobo")))]
        let search_graph = kind.supports_graph() && !options.by_author && crate::preferences::current_graph_view(cx);
        #[cfg(not(all(feature = "graph", not(feature = "kobo"))))]
        let search_graph = false;
        Self {
            ui,
            kind,
            destination: BrowseDestination::from_path(root, Vec::new()),
            listing,
            options,
            search_graph,
            load: BrowseLoad::Idle,
            catalog_languages_pending,
            // Restoration can choose a destination before the first render.
            refresh_pending: true,
            remote: CatalogPaging::default(),
            custom_catalogs: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    pub(in crate::library::pages) fn reload(&mut self, cx: &mut Context<Self>) {
        let destination = match &self.load {
            BrowseLoad::Failed { destination, .. } => destination.clone(),
            _ => self.destination.clone(),
        };
        self.load(destination, false, cx);
    }

    /// Refreshes the current page after library changes while keeping the
    /// already-visible book cards painted until the new contents arrive.
    pub(in crate::library::pages) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(self.destination.clone(), true, cx);
    }

    /// Hidden cached pages retain one invalidation instead of issuing queries
    /// for every scan batch or completed download. The displayed page consumes
    /// it from render, after any request already in flight has finished.
    pub(in crate::library::pages) fn invalidate(&mut self, cx: &mut Context<Self>) {
        if !self.refresh_pending {
            self.refresh_pending = true;
            cx.notify();
        }
    }

    pub(in crate::library::pages) fn refresh_if_needed(&mut self, cx: &mut Context<Self>) {
        if self.refresh_pending && !self.load.busy() {
            self.load(self.destination.clone(), self.listing.installed_query.is_some(), cx);
        }
    }

    pub(super) fn is_remote(&self) -> bool {
        let location = match &self.load {
            BrowseLoad::Loading { query, .. } => query.location,
            BrowseLoad::Failed { destination, .. } => destination.location,
            _ => self.destination.location,
        };
        matches!(location, BrowseLocation::RemoteCatalog(_))
    }

    pub(super) fn open_catalog(&mut self, path: Vec<BrowsePathSegment>, cx: &mut Context<Self>) {
        self.catalog_navigation();
        self.options = BrowseOptions::for_controls(&self.listing.controls);
        self.catalog_languages_pending = false;
        if path.is_empty() {
            self.options.by_author = crate::preferences::current_catalog_grouping(cx) == app_preferences::CatalogGrouping::Author;
            self.options.languages = crate::preferences::current_catalog_languages(cx).unwrap_or_default();
        }
        // Enter the source immediately so loading errors and Back stay inside it.
        let destination = BrowseDestination::from_path(self.root(), path);
        self.destination = destination.clone();
        self.load(destination, false, cx);
    }

    pub(super) fn open_path(&mut self, path: Vec<BrowsePathSegment>, cx: &mut Context<Self>) {
        self.catalog_navigation();
        self.load(BrowseDestination::from_path(self.root(), path), false, cx);
    }

    /// Where the page's empty path leads: the catalog shown by author has
    /// its author index there instead of its subjects.
    pub(super) fn root(&self) -> BrowseLocation {
        if self.options.by_author { BrowseLocation::CatalogAuthor(None) } else { self.kind.root_location() }
    }

    /// Searches for `query`, or drops the search for an empty one.
    pub(in crate::library::pages) fn search(&mut self, query: String, cx: &mut Context<Self>) {
        if self.options.search == query {
            return;
        }
        self.options.search = query;
        // The graph filters its own hierarchy when notified.
        if self.search_graph {
            cx.notify();
        } else {
            self.reload(cx);
        }
    }

    #[cfg(all(feature = "graph", not(feature = "kobo")))]
    pub(super) fn graph_search(&self) -> &str {
        if self.search_graph { &self.options.search } else { "" }
    }

    /// A view switch changes what the shared search field filters.
    #[cfg(all(feature = "graph", not(feature = "kobo")))]
    pub(super) fn set_graph_search(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.search_graph == enabled {
            return;
        }
        self.search_graph = enabled;
        if !self.options.search.is_empty() {
            self.reload(cx);
        }
        cx.notify();
    }

    pub(super) fn select_option(&mut self, event: BrowseOptionsEvent, cx: &mut Context<Self>) {
        if self.options.apply(event.clone(), &self.listing.controls) {
            if self.kind == BrowseKind::Catalog && matches!(&event, BrowseOptionsEvent::ToggleLanguage(_)) {
                self.catalog_languages_pending = false;
                crate::preferences::save_catalog_languages(Some(self.options.languages.clone()), cx);
            }
            // A grouping is another root, not a filter of this page, and the
            // catalog opens with it next time.
            if let BrowseOptionsEvent::ShowByAuthor(by_author) = event {
                crate::preferences::save_catalog_grouping(if by_author { app_preferences::CatalogGrouping::Author } else { app_preferences::CatalogGrouping::Subject }, cx);
                #[cfg(all(feature = "graph", not(feature = "kobo")))]
                {
                    self.search_graph = !by_author && crate::preferences::current_graph_view(cx);
                }
                self.open_path(Vec::new(), cx);
            } else {
                self.reload(cx);
            }
        }
    }

    /// The trail to the child `child_id`: under the current path, through its
    /// group where the group is a real folder. The backend supplies the full
    /// displayed breadcrumb trail after the destination loads.
    pub(super) fn child_path(&self, child_id: BrowseLocation) -> Option<Vec<BrowsePathSegment>> {
        let item = self.listing.item(&chip_id(child_id))?;
        let child = item.child()?;
        let mut path = self.destination.path.clone();
        if let BrowseItem::Child { parent: Some(parent), .. } = &item
            && Some(*parent) != self.destination.location.folder()
        {
            let parent = self.listing.child(BrowseLocation::Folder(*parent))?;
            path.push(BrowsePathSegment { id: parent.id, name: parent.name.clone() });
        }
        path.push(BrowsePathSegment { id: child.id, name: child.name.clone() });
        Some(path)
    }

    /// Starts a load in place of any still running; the installed frame
    /// remains painted.
    pub(super) fn load(&mut self, destination: BrowseDestination, refresh: bool, cx: &mut Context<Self>) {
        if refresh {
            self.catalog_navigation();
        }
        let location = destination.location;
        let remote = matches!(location, BrowseLocation::RemoteCatalog(_));
        if remote {
            self.options = BrowseOptions::for_controls(&super::controls::BrowseControls::default());
            self.search_graph = false;
        } else if self.kind == BrowseKind::Catalog {
            #[cfg(all(feature = "graph", not(feature = "kobo")))]
            {
                self.search_graph = !self.options.by_author && crate::preferences::current_graph_view(cx);
            }
        }
        let query = self.options.backend_query(location, !self.search_graph);
        // Keep invalidations that arrived during this request for a later refresh.
        if !refresh && matches!(&self.load, BrowseLoad::Loading { query: pending, .. } if pending == &query) {
            return;
        }
        self.refresh_pending = false;
        if remote
            && !refresh
            && self.listing.installed_query.as_ref() != Some(&query)
            && let Some(mut data) = self.cached_catalog_page(&query)
        {
            data.path = destination.path.clone();
            self.install_listing(destination, false, query, data, cx);
            return;
        }
        // Navigation keeps the current frame painted until the next one is
        // ready. A browse query is a local read that returns inside a frame,
        // so covering the grid in the meantime only ever produced a flash —
        // one that appeared going back up the tree and not going down it, for
        // the same query against the same database.
        let ui = self.ui.clone();
        let infer_languages = self.catalog_languages_pending && matches!(location, BrowseLocation::Catalog(_) | BrowseLocation::CatalogAuthor(_));
        let system_languages = if infer_languages { sys_locale::get_locales().collect::<Vec<_>>() } else { Vec::new() };
        // Replacing the task cancels any previous query.
        self.load = BrowseLoad::Loading {
            query: query.clone(),
            _task: cx.spawn(async move |navigator, cx| {
                let request_stage = Stage::new("initial browse request including transport");
                let result = if matches!(query.location, BrowseLocation::TextSearch) && query.search.trim().chars().take(3).count() < 3 { Ok(LibraryBrowseData::default()) } else { ui.backend().browse(query.clone()).await };
                drop(request_stage);
                let library_languages = if infer_languages && result.is_ok() {
                    ui.backend().library_language_counts().await.unwrap_or_else(|error| {
                        log::warn!("could not infer catalog languages from the library: {error}");
                        Vec::new()
                    })
                } else {
                    Vec::new()
                };
                let _ = navigator.update(cx, |navigator, cx| {
                    if infer_languages
                        && navigator.catalog_languages_pending
                        && let Ok(data) = &result
                    {
                        // Another window may already have saved a choice while
                        // this request was in flight. Keep that choice too.
                        let stored = crate::preferences::current_catalog_languages(cx);
                        let needs_save = stored.is_none();
                        navigator.options.languages = super::languages::initial_selection(stored, &system_languages, &library_languages, &data.language_counts);
                        navigator.catalog_languages_pending = false;
                        if needs_save {
                            crate::preferences::save_catalog_languages(Some(navigator.options.languages.clone()), cx);
                        }
                        navigator.load(destination, refresh, cx);
                        return;
                    }
                    navigator.finish_request(destination, refresh, query, result, cx);
                });
            }),
        };
        cx.notify();
    }

    fn finish_request(&mut self, mut destination: BrowseDestination, refresh: bool, mut query: LibraryBrowseQuery, result: Result<LibraryBrowseData, DatabaseError>, cx: &mut Context<Self>) {
        self.load = BrowseLoad::Idle;
        match result {
            Ok(mut data) => {
                let append = self.install_catalog_page(&mut destination, &mut query, &mut data);
                self.install_listing(destination, refresh || append, query, data, cx);
            }
            Err(error) => {
                log::warn!("Browse failed for {}: {}", destination.location, error);
                self.load = BrowseLoad::Failed { message: user_facing_error(&error, text!(browse::could_not_load_this_page_please_try_again)).into(), destination };
            }
        }
        cx.notify();
    }

    fn install_listing(&mut self, mut destination: BrowseDestination, refresh: bool, query: LibraryBrowseQuery, mut data: LibraryBrowseData, cx: &mut Context<Self>) {
        self.load = BrowseLoad::Idle;
        if self.kind == BrowseKind::Catalog && destination.path.is_empty() {
            let search = query.search.to_lowercase();
            data.entries = self.custom_catalogs.iter().filter(|row| row.name.to_lowercase().contains(&search)).cloned().map(BrowseEntry::Link).chain(data.entries.iter().cloned()).collect::<Vec<_>>().into();
        }
        let refresh = refresh && self.listing.installed_query.as_ref() == Some(&query);
        let left = (self.destination.location != destination.location).then_some(self.destination.location);
        let _stage = Stage::new("initial browse UI installation");
        destination.path = self.listing.install(data, query);
        self.destination = destination;
        cx.emit(Loaded { left, refresh });
        cx.notify();
    }
}
