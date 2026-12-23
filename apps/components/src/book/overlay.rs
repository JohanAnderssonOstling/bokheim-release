//! The book overlay: what a book is, and what can be done with it, opened from
//! its card in place of a context menu.
//!
//! It shows the title, author, description, subjects and available commands.
//! Its width is consistent across books, and its body scrolls within the viewport.
//!
//! This component owns responsive placement and dismissal; its helpers style
//! the contents. Commands and book data belong to the card.

use crate::{Button, ScrollableElement};
use gpui::prelude::*;
use gpui::{AnyElement, App, ClickEvent, Div, ElementId, Entity, SharedString, Stateful, Window, deferred, div, px, rems};
use gpui_component::Icon;
use gpui_component::popover::{PopoverState, popover_scope};

use crate::{BrowserTheme, ContentLayout, SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXS, TEXT_MD, TEXT_SM, TEXT_XS, FoldedTrail, breadcrumb_fold, breadcrumb_separator, column, folded_trail, folder_breadcrumb_item, row, topbar_action_height_rem};

const BOOK_OVERLAY_WIDTH_CH: f32 = 80.0;
const COMMAND_GAP: f32 = SPACE_XS;

/// Responsive book information surface. The popover owns focus and Escape;
/// outside clicks dismiss the same state on desktop and touch layouts.
/// The primary action sits beside the title; other actions share the bottom row.
pub fn book_overlay(
    id: impl Into<ElementId>, state: &Entity<PopoverState>, headline: Div, body: impl IntoIterator<Item = AnyElement>, primary: Option<Button>, actions: Vec<Button>, on_dismiss: impl Fn(&mut Window, &mut App) + 'static, window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = crate::browser_theme(cx);
    let mobile = crate::uses_mobile_navigation(window);
    let margin = px(SPACE_MD);
    let surface = if mobile {
        crate::bottom_sheet_surface(theme).id(id)
    } else {
        let width = crate::width_in_ch(BOOK_OVERLAY_WIDTH_CH, window).min((window.safe_viewport_bounds().size.width - margin * 2.0).max(px(0.0)));
        crate::modal_surface(theme).id(id).w(width).flex().flex_col().overflow_hidden()
    };
    let max_height = (window.safe_viewport_bounds().size.height - margin * 2.0).max(px(0.0));
    let surface = surface.max_h(if mobile { max_height.min(window.safe_viewport_bounds().size.height * 0.8) } else { max_height });
    let header = div().flex_none().w_full().min_w_0().row(SPACE_MD).items_start().px(px(SPACE_MD)).pt(px(SPACE_MD)).child(headline).children(primary.map(|primary| primary.flex_none()));
    let body = div().w_full().min_w_0().min_h_0().column(SPACE_SM).px(px(SPACE_MD)).pt(px(SPACE_SM)).pb(px(SPACE_MD)).children(body).overflow_y_scrollbar().fit_content();
    // Commands are stacked cells that share one row; see book_overlay_stacked_command.
    let commands = (!actions.is_empty()).then(|| row(COMMAND_GAP).flex_none().w_full().px(px(SPACE_MD)).py(px(SPACE_SM)).border_t_1().border_color(theme.rule).children(actions));
    let surface = popover_scope(surface.child(header).child(body).children(commands), state, on_dismiss, window, cx);
    let scrim = crate::modal_scrim("book-overlay-scrim", theme).on_click(window.listener_for(state, |state, _, window, cx| state.dismiss(window, cx)));
    let placement = if mobile { crate::PopupPlacement::Sheet } else { crate::PopupPlacement::Dialog };
    let layer = crate::popup_overlay(placement, Some(scrim.into_any_element()), surface, window);
    deferred(layer).with_priority(1).into_any_element()
}

/// The column the title and byline stack in, wrapping within the overlay.
pub fn book_overlay_headline() -> Div {
    div().flex_1().min_w_0().column(SPACE_XS)
}

/// The display face for the overlay title.
pub fn book_overlay_title(title: impl Into<SharedString>, subtitle: Option<&str>, theme: BrowserTheme) -> Div {
    let title: SharedString = title.into();
    let subtitle = subtitle.filter(|subtitle| !subtitle.trim().is_empty()).map(SharedString::from);
    column(SPACE_XS)
        .child(div().when_some(theme.display_font_family(), |text, family| text.font_family(family)).text_size(rems(TEXT_MD)).line_height_auto().text_color(theme.text).child(title))
        .children(subtitle.map(|subtitle| div().text_size(rems(TEXT_MD)).text_color(theme.text_muted).child(subtitle)))
}

/// "by" and the names after it, in a muted caption.
pub fn book_overlay_byline(theme: BrowserTheme) -> Div {
    div().flex().flex_row().flex_wrap().items_baseline().gap(px(SPACE_XS)).gap_y_0().text_size(rems(TEXT_SM)).text_color(theme.text_muted)
}

/// Plain words in a byline: "by", "read by", the comma between names.
pub fn book_overlay_byline_text(text: impl Into<SharedString>) -> Div {
    div().flex_none().child(text.into())
}

/// A name that goes to that author's page.
pub fn book_overlay_name_link(id: impl Into<ElementId>, name: impl Into<SharedString>, comma: bool, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static, theme: BrowserTheme) -> Div {
    let name: SharedString = name.into();
    let link = div().id(id).cursor_pointer().text_color(theme.text_accent).hover(|style| style.underline()).child(name).min_w_0().on_click(on_click);
    div().min_w_0().flex().child(link).when(comma, |name| name.child(","))
}

/// How long an audiobook runs, or that a catalog book is already held: facts
/// checked rather than read, separated by a middot.
pub fn book_overlay_facts(facts: impl IntoIterator<Item = SharedString>, theme: BrowserTheme) -> Div {
    let mut row = div().flex().flex_row().flex_wrap().items_baseline().gap(px(SPACE_SM)).text_size(rems(TEXT_XS)).text_color(theme.text_muted);
    for (index, fact) in facts.into_iter().enumerate() {
        if index > 0 {
            row = row.child(div().flex_none().text_color(theme.rule).child("·"));
        }
        row = row.child(div().flex_none().child(fact));
    }
    row
}

/// The subjects, one path to a line.
pub fn book_overlay_subjects() -> Div {
    div().w_full().min_w_0().column(SPACE_XXS)
}

/// A command: icon and label, on no surface of its own until hovered.
pub fn book_overlay_command(id: impl Into<ElementId>, label: impl Into<SharedString>, icon: impl Into<Icon>, theme: BrowserTheme) -> Button {
    crate::action_button(id, label).icon(icon.into()).text_color(theme.text).h(rems(topbar_action_height_rem())).px(px(SPACE_SM))
}

/// An overlay command: icon above a short label, sharing one row equally
/// with the other commands.
pub fn book_overlay_stacked_command(id: impl Into<ElementId>, label: impl Into<SharedString>, icon: impl Into<Icon>, theme: BrowserTheme) -> Button {
    let label = label.into();
    crate::toolbar_button(id)
        .aria_label(label.clone())
        .flex_1()
        .min_w_0()
        .px(px(SPACE_XXS))
        .py(px(SPACE_XS))
        .text_color(theme.text)
        .child(column(SPACE_XXS).w_full().min_w_0().items_center().text_size(rems(TEXT_XS)).child(icon.into().size(rems(1.25))).child(div().w_full().truncate().text_center().child(label)))
}

/// A subject path with links to each ancestor, on one line: crumbs that do not
/// fit fold from the middle into one "…" that names them in its tooltip.
pub fn book_overlay_subject(id: impl Into<SharedString>, labels: &[SharedString], theme: BrowserTheme, crumb: impl Fn(usize, Stateful<Div>) -> Stateful<Div>) -> FoldedTrail {
    let id = id.into();
    let last = labels.len().saturating_sub(1);
    let crumbs = labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            // The first crumb sits on the overlay's text edge, under the title.
            let text = folder_breadcrumb_item((SharedString::from(format!("{id}-crumb")), index), label.clone(), index == last, theme).when(index == 0, |text| text.pl_0()).cursor_pointer().hover(|style| style.underline());
            let text = if index == last { text.text_color(theme.text_accent) } else { text.text_color(theme.text_muted) };
            crumb(index, text).into_any_element()
        })
        .collect();
    let (fold_id, labels) = (SharedString::from(format!("{id}-fold")), labels.to_vec());
    folded_trail(id, crumbs, move || breadcrumb_separator(theme).into_any_element(), move |folded| breadcrumb_fold(fold_id.clone(), &labels, folded, theme).into_any_element()).keep_end().w_full()
}
