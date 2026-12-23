//! Loaded catalog views and their next OPDS batch.

use std::collections::{HashSet, VecDeque};

use gpui::Context;
use library_backend::LibraryBrowseData;
use library_model::{BrowseEntry, BrowseLocation, BrowsePageDirection, LibraryBrowseQuery};

use super::listing::{BrowseDestination, entry_key};
use super::navigator::{BrowseLoad, BrowseNavigator};

struct CatalogPage {
    data: LibraryBrowseData,
    next: Option<BrowseLocation>,
    seen: HashSet<BrowseLocation>,
}

#[derive(Default)]
pub(super) struct CatalogPaging {
    pages: VecDeque<(LibraryBrowseQuery, CatalogPage)>,
    append: bool,
}

impl BrowseNavigator {
    pub(super) fn catalog_navigation(&mut self) {
        self.remote.append = false;
    }

    pub(super) fn loading_more_catalog(&self) -> bool {
        self.remote.append && self.load.busy()
    }

    pub(super) fn cached_catalog_page(&self, query: &LibraryBrowseQuery) -> Option<LibraryBrowseData> {
        if self.remote.append {
            return None;
        }
        self.remote.pages.iter().find(|(cached, _)| cached == query).map(|(_, page)| page.data.clone())
    }

    pub(super) fn catalog_has_more(&self) -> bool {
        self.remote.pages.iter().any(|(query, page)| query.location == self.destination.location && page.next.is_some())
    }

    pub(super) fn load_more_catalog(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.load, BrowseLoad::Idle) {
            return;
        }
        let Some(next) = self.remote.pages.iter().find(|(query, _)| query.location == self.destination.location).and_then(|(_, page)| page.next) else { return };
        let mut target = self.destination.clone();
        target.location = next;
        self.remote.append = true;
        self.load(target, false, cx);
    }

    /// Keep the catalog location stable as batches extend its loaded list.
    pub(super) fn install_catalog_page(&mut self, target: &mut BrowseDestination, query: &mut LibraryBrowseQuery, data: &mut LibraryBrowseData) -> bool {
        let append = std::mem::take(&mut self.remote.append);
        if !matches!(query.location, BrowseLocation::RemoteCatalog(_)) {
            return false;
        }
        let location = query.location;
        let next = data.entries.iter().find_map(|entry| match entry {
            BrowseEntry::Link(row) if row.page_turn == Some(BrowsePageDirection::Next) => Some(row.id),
            _ => None,
        });
        let mut entries: Vec<_> = data.entries.iter().filter(|entry| !matches!(entry, BrowseEntry::Link(row) if row.page_turn.is_some())).cloned().collect();
        let mut seen = HashSet::new();
        if append
            && let Some(index) = self.remote.pages.iter().position(|(cached, _)| self.listing.installed_query.as_ref() == Some(cached))
            && let Some((cached, page)) = self.remote.pages.remove(index)
        {
            let mut merged = page.data.entries.to_vec();
            let mut keys: HashSet<_> = merged.iter().map(entry_key).collect();
            merged.extend(entries.into_iter().filter(|entry| keys.insert(entry_key(entry))));
            entries = merged;
            seen = page.seen;
            data.notebook.extend(page.data.notebook);
            *query = cached;
            *target = self.destination.clone();
        }
        seen.insert(location);
        entries.sort_by_key(|entry| matches!(entry, BrowseEntry::Book(_)));
        data.entries = entries.into();
        data.path = target.path.clone();
        let page = CatalogPage { data: data.clone(), next: next.filter(|next| !seen.contains(next)), seen };
        self.remote.pages.retain(|(cached, _)| cached != query);
        self.remote.pages.push_back((query.clone(), page));
        if self.remote.pages.len() > 32 {
            self.remote.pages.pop_front();
        }
        append
    }
}
