//! Browser navigation, library switching, and route ownership.

use gpui::prelude::*;
use gpui::{SharedString, div};

mod folder_creation;
mod libraries;
mod library_errors;
mod route;
pub(crate) mod shell;
mod sidebar;

pub(crate) use libraries::Libraries;
pub(crate) use route::PageNavigation;
pub use route::{GlobalRoute, LibraryRoute, Route};
pub use shell::BrowserShell;
pub(crate) use sidebar::Sidebar;

pub(crate) type Navigate = std::rc::Rc<dyn Fn(Route, &mut gpui::Window, &mut gpui::App)>;

/// The browse views the compact Library tab holds, in menu order.
pub(crate) const LIBRARY_VIEWS: [LibraryRoute; 7] = [LibraryRoute::Books, LibraryRoute::Folders, LibraryRoute::Subjects, LibraryRoute::Authors, LibraryRoute::Collections, LibraryRoute::Search, LibraryRoute::Notebook];

/// The compact heading names the current location and opens the other views.
fn library_view_heading(current: LibraryRoute, title: impl Into<SharedString>, theme: ui_components::BrowserTheme) -> gpui::Div {
    use gpui_component::menu::DropdownMenu as _;
    let title = ui_components::mobile_navigation_menu_title("library-view-menu", title, theme).dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _cx| {
        menu = menu.touch_friendly(ui_components::touch_ui());
        for view in LIBRARY_VIEWS {
            let (label, icon) = Route::Library(view).presentation();
            menu = menu.item(ui_components::menu_item(label, move |_, window, cx| window.dispatch_action(Box::new(crate::OpenLibraryView(view)), cx)).icon(ui_components::navigation_icon(icon)).checked(view == current));
        }
        menu
    });
    // The dropdown adds a block wrapper around its trigger. Give that wrapper
    // the heading's full width instead of letting the flex row shrink it to fit.
    let title = div().w_full().min_w_0().child(title);
    ui_components::mobile_navigation_heading(
        title,
        (!ui_components::has_native_back_button())
            .then(|| ui_components::back_button("mobile-navigation-back").debug_selector(|| "mobile-navigation-back".into()).on_click(|_, window, cx| window.dispatch_action(Box::new(crate::DismissSettings), cx))),
        theme,
    )
}

/// The mobile heading at the root of a library page, whether the page shows its
/// books or the empty library.
pub(crate) fn library_root_heading(route: LibraryRoute, theme: ui_components::BrowserTheme) -> gpui::Div {
    let (title, _) = Route::Library(route).presentation();
    // Home is the root of the mobile tab bar: there is nothing to go back to.
    if route == LibraryRoute::Home {
        return ui_components::mobile_navigation_heading(title, None, theme);
    }
    library_heading(route, title, theme)
}

/// Keep the view switcher available while browsing within a library view.
pub(crate) fn library_heading(route: LibraryRoute, title: impl Into<SharedString>, theme: ui_components::BrowserTheme) -> gpui::Div {
    let title: SharedString = title.into();
    if LIBRARY_VIEWS.contains(&route) {
        return library_view_heading(route, title, theme);
    }
    ui_components::mobile_navigation_heading(
        title,
        (!ui_components::has_native_back_button())
            .then(|| ui_components::back_button("mobile-navigation-back").debug_selector(|| "mobile-navigation-back".into()).on_click(|_, window, cx| window.dispatch_action(Box::new(crate::DismissSettings), cx))),
        theme,
    )
}
