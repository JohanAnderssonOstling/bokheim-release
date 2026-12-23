//! Shared top and bottom bar layouts.

use gpui::prelude::*;
use gpui::{Div, SharedString, div, px, rems};

use crate::{BrowserTheme, Button, CONTENT_INSET, SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXS, TEXT_SM, row, ruled_topbar_height_rem, topbar_height_rem};

/// A full-width bar along the bottom of the window, ruled off from the page
/// above: the navigation bar, and the audiobook dock.
pub fn bottom_bar(theme: BrowserTheme) -> Div {
    div().w_full().flex_none().flex().border_t_1().border_color(theme.rule).bg(theme.page_bg).text_color(theme.text)
}

/// Contextual commands stay at the bottom of their browse pane and wrap on
/// narrow screens without displacing the selection count or clear button.
pub fn selection_bar(label: impl Into<SharedString>, actions: impl IntoIterator<Item = impl IntoElement>, clear: Button, theme: BrowserTheme) -> Div {
    bottom_bar(theme)
        .min_w_0()
        .items_center()
        .px(px(SPACE_SM))
        .py(px(SPACE_XS))
        .gap(px(SPACE_SM))
        .child(div().flex_none().text_size(rems(TEXT_SM)).child(label.into()))
        .child(row(SPACE_XS).flex_1().min_w_0().flex_wrap().children(actions))
        .child(clear.flex_none())
}

/// The default bar along the top of a page. The page colour is what lets it
/// lie over content that scrolls or pages under it. In the library
/// it carries no underline: the breadcrumb and the actions already mark the
/// boundary. See [`crate::nav_rail_destinations`].
/// The bar owns the trailing content inset, so its action row needs no padding.
pub fn topbar(theme: BrowserTheme) -> Div {
    div().w_full().min_w_0()
        .h(rems(topbar_height_rem()))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(if crate::touch_ui() { SPACE_XXS } else { SPACE_MD }))
        .when(cfg!(feature = "kobo") || crate::touch_ui(), |bar| bar.pl(px(CONTENT_INSET)))
        .pr(px(if cfg!(feature = "kobo") || crate::touch_ui() { CONTENT_INSET } else { SPACE_MD }))
        .bg(theme.page_bg)
}

/// The reader's single-row topbar, sized to its controls without extra vertical
/// inset and ruled off from the book under it. On Kobo it is as tall as the
/// bottom navigation and its actions reach the corners, like the tiles below.
pub fn ruled_topbar(theme: BrowserTheme) -> Div {
    topbar(theme).h_auto().min_h(rems(ruled_topbar_height_rem())).map(|bar| if cfg!(feature = "kobo") { bar.px_0() } else { bar.px(px(SPACE_XS)) }).border_b_1().border_color(theme.rule)
}

/// Sizes an icon action to fill the height of [`ruled_topbar`].
pub fn ruled_topbar_action(button: Button) -> Button {
    button.size(rems(ruled_topbar_height_rem()))
}

