use crate::{BrowserTheme, CONTENT_INSET, SPACE_XS, TEXT_MD};
use gpui::prelude::*;
use gpui::{Div, ElementId, SharedString, Stateful, div, px, rems};
use gpui_component::{Icon, IconName};

/// The folder trail in the topbar: the root, then the path, on one line, folded
/// to the width the topbar leaves it — whole crumbs into one "…", from the
/// middle out, the root and the current folder never (see [`fold_trail`](crate::fold_trail)).
/// Should even "root › … › current" not fit, the current folder's name is
/// shortened with a trailing "…".
///
/// `labels` are the crumbs' names, root first, for the fold's tooltip.
/// Crumb padding is the only space in the trail — there is no gap — so the
/// label, its hit area and its distance from the chevron move together: change
/// it in [`folder_breadcrumb_item`].
pub fn folder_breadcrumb(crumbs: Vec<Stateful<Div>>, labels: Vec<SharedString>, theme: BrowserTheme) -> crate::FoldedTrail {
    let crumbs = crumbs.into_iter().map(IntoElement::into_any_element).collect();
    crate::folded_trail(
        "folder-breadcrumb",
        crumbs,
        move || breadcrumb_separator(theme).into_any_element(),
        move |folded| breadcrumb_fold("folder-breadcrumb-fold", &labels, folded, theme).into_any_element(),
    )
    .keep_end()
    .w_full()
}

/// The chevron between two crumbs, at the size and colour the toolkit's
/// breadcrumb drew it.
pub(crate) fn breadcrumb_separator(theme: BrowserTheme) -> Icon {
    Icon::new(IconName::ChevronRight).text_color(theme.text_muted).size_3p5()
}

/// Collapsed breadcrumbs name the hidden path in a tooltip.
pub(crate) fn breadcrumb_fold(id: impl Into<SharedString>, labels: &[SharedString], folded: std::ops::Range<usize>, theme: BrowserTheme) -> Stateful<Div> {
    let id = id.into();
    let hidden = SharedString::from(labels[folded].iter().map(|label| label.as_ref()).collect::<Vec<&str>>().join(" › "));
    folder_breadcrumb_item(SharedString::from(format!("{id}-{hidden}")), "…", true, theme)
        .text_color(theme.text_muted)
        .when(!hidden.is_empty(), |fold| fold.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(hidden.clone()).build(window, cx)))
}

/// The trail recedes and the current folder does not: ancestors are muted, the
/// last crumb keeps full ink. Weight used to carry this, but the interface has
/// no semibold face — see the type scale in `tokens.rs`.
///
/// The horizontal padding is `SPACE_XS` rather than the `CONTENT_INSET` the
/// rest of the browser is inset by, and it is the only thing between a label
/// and its chevron — the trail has no gap. A chevron is a separator, not a
/// neighbour: it belongs to the pair of crumbs around it, and at the inset it
/// reads as an item of its own.
///
/// `id` identifies the crumb within its trail. Every crumb but the current
/// one leads somewhere, which the page attaches.
pub fn folder_breadcrumb_item(id: impl Into<ElementId>, label: impl Into<SharedString>, current: bool, theme: BrowserTheme) -> Stateful<Div> {
    // One face for the whole trail: the display face at this size read thinner
    // than the interface face beside it, so the current folder looked lighter
    // than its ancestors. Ink against muted carries "current" on its own.
    div().id(id).flex_none().truncate().text_size(rems(TEXT_MD)).px(px(SPACE_XS)).py(px(SPACE_XS)).text_color(if current { theme.text } else { theme.text_muted }).when(!current, |crumb| crumb.cursor_pointer()).child(label.into())
}

/// The first crumb, set on the left edge of the covers below it.
///
/// Nothing above it carries a horizontal inset — the topbar and the column it
/// sits in are both unpadded — so this padding is the whole of the distance
/// between the rail and the trail, and `CONTENT_INSET` is where a book cover
/// starts: the card grid is flush with the column and the cover sits one
/// `BOOK_CARD_PADDING` inside its card. The two are the same token for exactly
/// this reason. Only the leading edge takes it; the trailing edge keeps the
/// tighter padding the chevrons are spaced on.
pub fn folder_breadcrumb_root_item(label: impl Into<SharedString>, current: bool, theme: BrowserTheme) -> Stateful<Div> {
    folder_breadcrumb_item(("folder-breadcrumb-crumb", 0usize), label, current, theme).pl(px(CONTENT_INSET))
}
