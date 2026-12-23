//! Browser route definitions.

use library_model::LibraryId;
use std::cell::Cell;
use ui_components::NavigationIcon;
use ui_text::text;

use crate::library::BrowseKind;

// Keep reciprocal browse routes and their presentation in one definition.
macro_rules! library_routes {
    ($($route:ident => ($label:expr, $icon:ident $(, $kind:ident)?)),* $(,)?) => {
        /// A page displaying the selected library's state.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub enum LibraryRoute { $($route),* }
        impl LibraryRoute {
            pub(crate) fn browse_kind(self) -> Option<BrowseKind> {
                match self { $(Self::$route => library_routes!(@kind $($kind)?)),* }
            }
            fn presentation(self) -> (&'static str, NavigationIcon) {
                match self { $(Self::$route => ($label, NavigationIcon::$icon)),* }
            }
        }
        impl BrowseKind {
            pub(crate) fn route(self) -> LibraryRoute {
                match self { $( $(Self::$kind => LibraryRoute::$route,)? )* Self::Notebook => LibraryRoute::Notebook, Self::TextSearch => LibraryRoute::Search }
            }
        }
    };
    (@kind $kind:ident) => { Some(BrowseKind::$kind) };
    (@kind) => { None };
}
library_routes! {
    Home => (text!(browse::home), House, Home),
    Books => (text!(browse::books), BookOpen, Books),
    Authors => (text!(browse::authors), User, Author),
    Collections => (text!(browse::series), Stack, Collection),
    Folders => (text!(browse::folders), Folder, Folder),
    Subjects => (text!(browse::subjects), Tags, Subject),
    Catalog => (text!(browse::catalog), Building2, Catalog),
    Trash => (text!(browse::trash), Trash2),
    Notebook => (text!(common::notes), Notebook),
    Search => (text!(common::search), Search),
}

/// A page shared across library selections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum GlobalRoute {
    Settings,
}

/// The currently displayed browser destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Route {
    Library(LibraryRoute),
    Global(GlobalRoute),
}

/// One pane's destination, independent of its library's cached page contents.
pub(crate) struct PageNavigation {
    pub library_id: Cell<Option<LibraryId>>,
    route: Cell<Route>,
    library_view: Cell<LibraryRoute>,
}

impl PageNavigation {
    pub fn new(library_id: Option<LibraryId>) -> Self {
        Self { library_id: Cell::new(library_id), route: Cell::new(LibraryRoute::Home.into()), library_view: Cell::new(LibraryRoute::Books) }
    }

    pub fn route(&self) -> Route {
        self.route.get()
    }

    pub fn library_route(&self) -> Option<LibraryRoute> {
        match self.route() {
            Route::Library(route) => Some(route),
            Route::Global(_) => None,
        }
    }

    pub fn library_view(&self) -> LibraryRoute {
        self.library_view.get()
    }

    pub fn navigate(&self, route: Route) {
        self.route.set(route);
        if let Route::Library(route) = route
            && super::LIBRARY_VIEWS.contains(&route)
        {
            self.library_view.set(route);
        }
    }
}

impl Route {
    pub(crate) fn presentation(self) -> (&'static str, ui_components::NavigationIcon) {
        match self {
            Self::Library(route) => route.presentation(),
            Self::Global(GlobalRoute::Settings) => (text!(common::settings), NavigationIcon::Settings),
        }
    }
}

impl From<LibraryRoute> for Route {
    fn from(route: LibraryRoute) -> Self {
        Self::Library(route)
    }
}

impl From<GlobalRoute> for Route {
    fn from(route: GlobalRoute) -> Self {
        Self::Global(route)
    }
}
