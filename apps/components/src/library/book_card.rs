use super::browse::book_download_queued;
use crate::{
    BOOK_CARD_COVER_CONTENT_GAP, BOOK_CARD_PADDING, BOOK_CARD_SUBTITLE_SIZE, BOOK_CARD_TEXT_LINES, BOOK_CARD_TITLE_LINE_HEIGHT_EM, BOOK_CARD_TITLE_SIZE, BOOK_CARD_TITLE_WEIGHT, BOOK_COVER_BADGE_INSET, BrowserTheme, Button, ContentLayout,
    DOWNLOAD_ACTION_SIZE_REM, DOWNLOAD_ICON_SIZE_REM, RADIUS_SM, TOUCH_TARGET_REM, ensure_text_fonts, normal_button, topbar_action_height_rem,
};
use gpui::prelude::*;
use gpui::{App, AvailableSpace, Div, ElementId, Hsla, Pixels, SharedString, Stateful, Window, div, px, relative, rems, size, transparent_black};
use gpui_component::spinner::Spinner;
use gpui_component::{Disableable, Icon, IconName, Sizable, Theme};
use ui_text::text;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookCardPresentation {
    Grid,
    Section,
    GraphCover,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct BookCardInteraction {
    pub focused: bool,
    pub selected: bool,
    pub marquee: bool,
}

/// Cover, then the text block. The two levels each have one gap: `SPACE_MD`
/// separates the art from the words, `SPACE_XS` separates the words from each
/// other. Previously the wider first gap was a margin on the title fighting the
/// column's own gap, which meant two spacing mechanisms in one component.
/// Keyboard navigation and drag selection share the same outline.
///
/// Disable hover while selecting a band or when a section's outer keyboard
/// frame already paints hover for the whole cell.
pub fn book_card(id: impl Into<ElementId>, presentation: BookCardPresentation, interaction: BookCardInteraction, preview: bool, theme: BrowserTheme) -> Stateful<Div> {
    let BookCardInteraction { focused, selected, marquee } = interaction;
    div()
        .id(id)
        .relative()
        .w_full()
        .min_w_0()
        .flex_none()
        .flex()
        .flex_col()
        // Reserve the selection border inside the existing padding so
        // selection does not resize covers or alter pagination.
        .border_2()
        .border_color(if (focused || selected) && !preview { theme.accent } else { transparent_black() })
        .p(px((BOOK_CARD_PADDING - if presentation == BookCardPresentation::Grid { 2.0 } else { 3.0 }).max(0.0)))
        .gap(px(BOOK_CARD_COVER_CONTENT_GAP))
        .rounded(px(RADIUS_SM))
        .text_color(theme.text)
        .when(!marquee, |card| card.hover(move |style| style.bg(theme.hover)))
}

/// The grid cell a card sits in, at the row's uniform reserved height.
///
/// Carries no background of its own — a card's cover is boxed at its own
/// real proportions rather than the placeholder's, so `book_card` (which does
/// carry the focus tint) comes out shorter or taller than the cell. This cell
/// is plain space around it. The default `justify_end` pins grid and section
/// cards to the bottom edge; graph covers override it to align at the top.
pub fn book_card_cell() -> Div {
    div().relative().w_full().h_full().min_w_0().flex().flex_col().justify_end()
}

/// No colour of its own: the title inherits from the card, which is what turns
/// it to `accent_text` when the cell fills with the accent.
///
/// Takes only the lines it needs within the card's title-and-subtitle budget.
fn book_card_title() -> Div {
    div().w_full().min_w_0().flex_none().text_size(rems(BOOK_CARD_TITLE_SIZE)).line_height(relative(BOOK_CARD_TITLE_LINE_HEIGHT_EM)).font_weight(BOOK_CARD_TITLE_WEIGHT)
}

fn book_title_content(title: SharedString, subtitle: Option<SharedString>, width: Pixels, window: &mut Window, cx: &mut App) -> Div {
    ensure_text_fonts(&title, cx);
    if let Some(subtitle) = &subtitle {
        ensure_text_fonts(subtitle, cx);
    }
    let font_family = cx.try_global::<Theme>().map_or_else(|| window.text_style().font_family.clone(), |theme| theme.font_family.clone());
    let has_title = !title.trim().is_empty();
    let title_limit = BOOK_CARD_TEXT_LINES - usize::from(subtitle.is_some());
    let title_element = || div().w_full().min_w_0().flex_none().font_family(font_family.clone()).text_ellipsis().line_clamp(title_limit).child(title.clone());
    // The line count only determines how much space a subtitle receives.
    let title_lines = if has_title && subtitle.is_some() {
        let mut measured = title_element().into_any_element();
        let height = measured.layout_as_root(size(AvailableSpace::Definite(width), AvailableSpace::MaxContent), window, cx).height;
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.pixel_snap(style.line_height.to_pixels(font_size.into(), window.rem_size()));
        (f32::from(height) / f32::from(line_height)).round().max(1.0) as usize
    } else {
        0
    };
    div().w_full().min_w_0().font_family(font_family.clone()).flex().flex_col().when(has_title, |content| content.child(title_element())).children(subtitle.map(|subtitle| {
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .text_size(rems(BOOK_CARD_SUBTITLE_SIZE))
            .line_height(relative(BOOK_CARD_TITLE_LINE_HEIGHT_EM))
            .font_weight(gpui::FontWeight::NORMAL)
            .text_ellipsis()
            .line_clamp(BOOK_CARD_TEXT_LINES.saturating_sub(title_lines).max(1))
            .child(subtitle)
    }))
}

/// The visible title block at its actual height, within the three-line limit.
pub fn book_card_intrinsic_title(title: impl Into<SharedString>, subtitle: Option<&str>, width: Pixels, window: &mut Window, cx: &mut App) -> Div {
    let subtitle = subtitle.map(str::trim).filter(|value| !value.is_empty()).map(SharedString::from);
    let mut row = book_card_title();
    let content = window.with_text_style(Some(row.style().text.clone()), |window| book_title_content(title.into(), subtitle, width, window, cx));
    row.child(content)
}

/// A cover download action uses the same square, border and states as other
/// buttons. Pending downloads retain the button's position and show a spinner.
pub fn book_cover_download_badge(id: impl Into<ElementId>, pending: bool, theme: BrowserTheme) -> Button {
    let content = if pending { Spinner::new().icon(IconName::LoaderCircle).xsmall().color(theme.text).into_any_element() } else { download_glyph().text_color(theme.text).into_any_element() };
    cover_download_button(id, text!(browse::download_to_this_device), theme).disabled(pending).child(content)
}

/// A queued download uses the same button geometry but cannot be activated.
pub fn book_cover_queued_badge(id: impl Into<ElementId>, theme: BrowserTheme) -> Button {
    cover_download_button(id, text!(browse::queued_for_download), theme).disabled(true).child(book_download_queued().size(rems(DOWNLOAD_ICON_SIZE_REM)).text_color(theme.text))
}

fn cover_download_button(id: impl Into<ElementId>, label: impl Into<SharedString>, theme: BrowserTheme) -> Button {
    let label = label.into();
    let button = normal_button(id).absolute().top(px(BOOK_COVER_BADGE_INSET)).right(px(BOOK_COVER_BADGE_INSET)).size(rems(topbar_action_height_rem())).p_0().aria_label(label.clone()).tooltip(label);
    if cfg!(feature = "kobo") { button } else { button.bg(cover_badge_fill(theme.page_bg)).border_color(transparent_black()) }
}

/// The same corner for a catalog book the library already holds: a mark,
/// not an action.
pub fn book_cover_in_library_badge(id: impl Into<ElementId>, theme: BrowserTheme) -> Stateful<Div> {
    let plate = book_cover_badge_plate(theme).child(Icon::new(IconName::Check).size(rems(DOWNLOAD_ICON_SIZE_REM)).text_color(theme.text));
    // Touch keeps a larger transparent target around the same inset plate.
    if crate::touch_ui() {
        div().id(id).absolute().flex().items_start().justify_end().top_0().right_0().min_w(rems(TOUCH_TARGET_REM)).min_h(rems(TOUCH_TARGET_REM)).p(px(BOOK_COVER_BADGE_INSET)).child(plate)
    } else {
        plate.id(id).absolute().top(px(BOOK_COVER_BADGE_INSET)).right(px(BOOK_COVER_BADGE_INSET))
    }
}

pub(super) fn book_cover_badge_plate(theme: BrowserTheme) -> Div {
    let plate = div().size(rems(DOWNLOAD_ACTION_SIZE_REM)).centered().rounded(px(RADIUS_SM)).bg(cover_badge_fill(theme.page_bg)).text_color(theme.text);
    if cfg!(feature = "kobo") { plate.border_1().border_color(theme.rule) } else { plate }
}

/// Cover badges let the artwork show through without a border. E-ink keeps
/// them opaque and outlined, since its greys would dither.
pub(super) fn cover_badge_fill(color: Hsla) -> Hsla {
    if cfg!(feature = "kobo") { color } else { color.opacity(0.7) }
}

/// The cloud-and-arrow glyph every download action carries, on a book's cover
/// and on a folder or subject chip alike.
pub fn download_glyph() -> Icon {
    Icon::empty().path("icons/cloud-download.svg").size(rems(DOWNLOAD_ICON_SIZE_REM))
}

pub fn book_card_viewport(grid: bool, preview: bool) -> Div {
    div().w_full().h_full().min_w_0().when(grid, |frame| frame.overflow_hidden()).when(preview && !grid, |frame| frame.relative().border_1().border_color(transparent_black()))
}
