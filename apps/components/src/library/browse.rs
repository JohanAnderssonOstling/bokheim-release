use super::book_card::download_glyph;
use crate::{BrowserTheme, Button, RADIUS_SM, SPACE_MD, SPACE_SM, SPACE_XS, TEXT_SM, TEXT_XS, column, row, supporting_text};
use gpui::prelude::*;
use gpui::{AnyElement, App, Div, ElementId, Pixels, Point, SharedString, Stateful, div, px, rems, transparent_black};
use gpui_component::{Icon, Theme};
use ui_text::text;

/// The pill that follows the pointer while items are being dragged. It names
/// what is being carried rather than miniaturising it: a half-transparent copy
/// of three book covers reads as a rendering fault, and a count does not.
pub fn drag_preview(label: SharedString, theme: BrowserTheme) -> Div {
    div().px(px(SPACE_SM)).h(px(28.0)).flex().items_center().rounded(px(RADIUS_SM)).bg(theme.accent).text_color(theme.accent_text).text_size(rems(TEXT_XS)).child(label)
}

/// Marks the place a drag will land: an accent outline and a faint wash,
/// shown while a drag of `T`, or of files from the desktop, is over it and
/// `lands_here` says so. It is laid over the target's own content, so it shows
/// on a button as well as on a plain row, and it takes no clicks of its own.
/// The target it sits in has to be `relative`.
pub fn drop_highlight<T: 'static>(lands_here: impl Fn(&App) -> bool + 'static, theme: BrowserTheme) -> Div {
    let accent = theme.accent;
    let wash = theme.accent.opacity(0.08);
    let lands_here = std::rc::Rc::new(lands_here);
    let lands_here_files = lands_here.clone();
    #[cfg(target_arch = "wasm32")]
    let lands_here_browser_files = lands_here.clone();
    let highlight = div()
        .absolute()
        .inset_0()
        .drag_over::<T>(move |style, _, _, cx| if lands_here(cx) { style.border_2().border_color(accent).bg(wash) } else { style })
        .drag_over::<gpui::ExternalPaths>(move |style, _, _, cx| if lands_here_files(cx) { style.border_2().border_color(accent).bg(wash) } else { style });
    #[cfg(target_arch = "wasm32")]
    let highlight = highlight.drag_over::<gpui::ExternalFiles>(move |style, _, _, cx| if lands_here_browser_files(cx) { style.border_2().border_color(accent).bg(wash) } else { style });
    highlight
}

pub fn browse_keyboard_item(frame: Stateful<Div>, theme: BrowserTheme) -> Stateful<Div> {
    frame.relative().focusable().tab_index(0).key_context("BrowseItem").border_1().border_color(transparent_black()).focus_visible(move |style| style.border_color(theme.accent))
}
pub fn browse_download_mark(id: impl Into<ElementId>, theme: BrowserTheme) -> Button {
    crate::icon_button(id, text!(browse::download_remaining_books_to_this_device), download_glyph()).flex_none().text_color(theme.text)
}
pub fn section_card_subject(id: impl Into<ElementId>, label: impl Into<SharedString>, count: usize, download: Option<AnyElement>, selected: bool, theme: BrowserTheme) -> Stateful<Div> {
    let theme = theme.for_selection(selected);
    crate::selected_item(row(SPACE_SM), selected, theme)
        .when(!selected, |row| row.bg(transparent_black()))
        .gap(rems(0.5))
        .id(id)
        .group("section-card-subject")
        .min_h(rems(crate::SECTION_CARD_SUBJECT_ROW_HEIGHT_REM))
        .min_w_0()
        .cursor_pointer()
        .text_size(rems(TEXT_SM))
        .line_height_auto()
        .child(crate::single_line(label).id("label").flex_1().min_w_0())
        .children(download)
        .child(crate::caption_line(count.to_string(), theme).flex_none().min_w(rems(1.6)).px(rems(0.25)).text_center().bg(theme.hover))
}
pub fn book_download_queued() -> Icon {
    Icon::empty().path("icons/hourglass.svg").size(rems(TEXT_SM))
}
pub fn book_download_percent(progress: f32) -> Div {
    div().text_size(rems(TEXT_XS)).child(format!("{:.0}%", progress * 100.0))
}
pub fn browse_download_count(downloaded: usize, total: usize, theme: BrowserTheme) -> Div {
    supporting_text(format!("{downloaded}/{total}"), theme).min_w_0()
}
pub fn browse_download_body() -> Div {
    column(SPACE_MD).min_h_0().p(px(SPACE_MD))
}

const DRAG_PREVIEW_NUDGE: f32 = 12.0;

/// The pointer-following appearance uses the source paginator's measured items.
pub fn browse_drag_overlay(grab: Point<Pixels>, preview: impl IntoElement, cx: &App) -> Div {
    let browser_theme = crate::browser_theme(cx);
    let preview = div().flex().items_start().bg(browser_theme.page_bg.opacity(0.8)).child(preview);
    let theme = Theme::global(cx);
    column(SPACE_XS).font_family(theme.font_family.clone()).text_size(theme.font_size).pl(grab.x + px(DRAG_PREVIEW_NUDGE)).pt(grab.y + px(DRAG_PREVIEW_NUDGE)).items_start().child(preview)
}
