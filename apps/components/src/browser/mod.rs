use crate::{normal_button, toolbar_button};
pub mod downloads;
pub mod start;
pub mod profile;
pub(crate) mod folder_picker;
pub mod trash;

pub use crate::standard::settings_choice::{browser_settings_page, browser_settings_pair};
pub use crate::standard::states::{browser_actionable_empty, browser_inline_note, browser_loading_message, browser_state_overlay};
pub use crate::standard::settings_choice::{SettingsContentWidth, browser_settings_compact_row, browser_settings_content, browser_settings_group_error, settings_stack};
pub use crate::standard::bars::{bottom_bar, selection_bar, topbar, ruled_topbar, ruled_topbar_action};
use crate::{ContentLayout, NAV_RAIL_SIZE_REM, action_button, column, full_size_column, icon_button, path_label, row, section_title};
use gpui::Pixels;
use gpui_component::Selectable;
use ui_text::text;

use crate::{CONTENT_INSET, NAV_RAIL_ICON_SIZE_REM, NAV_RAIL_LABEL_SIZE};
use std::path::Path;

use crate::Button;
use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, ClickEvent, Div, ElementId, Entity, Focusable, FontWeight, MouseButton, ObjectFit, SharedString, Stateful, Window, div, img, px, rems};
use gpui_component::input::{Input, InputState};
use gpui_component::{Icon, IconName};

use crate::{BrowserTheme, RADIUS_SM, SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXS, TEXT_MD, TEXT_SM, TEXT_XS, settings_control_size_rem, topbar_action_gap, topbar_action_height_rem};

/// A navigation destination, in the sidebar rail and the bottom bar alike: its
/// glyph (`NAV_RAIL_ICON_SIZE_REM` tall) over its name. The whole tile is the
/// button, and the current one takes the shared selection highlight. The
/// caller sizes the tile and sets the label's text, which the label inherits.
pub(crate) fn navigation_tile(id: impl Into<ElementId>, glyph: impl IntoElement, label: impl Into<SharedString>, selected: bool) -> Button {
    let button = toolbar_button(id)
        .min_w_0()
        .p_0()
        .child(div().size_full().min_w_0().flex().flex_col().items_center().justify_center().gap(px(SPACE_XXS)).child(div().flex_none().child(glyph)).child(div().w_full().min_w_0().truncate().text_center().child(label.into())));
    button.selected(selected)
}

/// A rail destination using the shared selected-button treatment.
pub fn nav_rail_item(id: impl Into<ElementId>, icon: impl Into<Icon>, label: impl Into<SharedString>, selected: bool) -> Button {
    navigation_tile(id, Icon::new(icon).size(rems(NAV_RAIL_ICON_SIZE_REM)), label, selected).w_full().h(rems(NAV_RAIL_SIZE_REM)).px(px(SPACE_XS)).text_size(rems(NAV_RAIL_LABEL_SIZE))
}

pub fn bottom_navigation(theme: BrowserTheme) -> Div {
    bottom_bar(theme).h(rems(crate::BOTTOM_NAV_HEIGHT_REM)).flex_row().items_stretch()
}

pub fn bottom_navigation_item(id: impl Into<ElementId>, icon: impl Into<Icon>, label: impl Into<SharedString>, selected: bool) -> Button {
    bottom_navigation_tile(id, Icon::new(icon).size(rems(NAV_RAIL_ICON_SIZE_REM)), label, selected)
}

/// A bottom bar cell: the navigation tile, sharing the bar's width with the
/// others and as tall as the bar.
pub(crate) fn bottom_navigation_tile(id: impl Into<ElementId>, glyph: impl IntoElement, label: impl Into<SharedString>, selected: bool) -> Button {
    navigation_tile(id, glyph, label, selected).h_full().flex_1().text_size(rems(TEXT_XS))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NavigationIcon {
    House,
    BookOpen,
    Books,
    Folder,
    Tags,
    Stack,
    User,
    Trash2,
    Building2,
    Settings,
    Notebook,
    Search,
}

pub fn navigation_icon(icon: NavigationIcon) -> Icon {
    let path = match icon {
        NavigationIcon::House => "icons/navigation/house.svg",
        NavigationIcon::BookOpen => "icons/navigation/book-open.svg",
        NavigationIcon::Books => "icons/navigation/books.svg",
        NavigationIcon::Folder => "icons/navigation/folder.svg",
        NavigationIcon::Tags => "icons/navigation/tags.svg",
        NavigationIcon::Stack => "icons/navigation/stack.svg",
        NavigationIcon::User => "icons/navigation/user.svg",
        NavigationIcon::Trash2 => "icons/navigation/trash-2.svg",
        NavigationIcon::Building2 => "icons/navigation/building-2.svg",
        NavigationIcon::Settings => "icons/navigation/settings.svg",
        NavigationIcon::Notebook => "icons/replace.svg",
        NavigationIcon::Search => return Icon::new(gpui_component::IconName::Search),
    };
    Icon::empty().path(path)
}

/// A centered topbar input that searches or filters.
///
/// Individual pages may add a contextual placeholder through their
/// `InputState`. `cleanable` gives a filter a way out that does not involve
/// selecting and deleting its text.
pub fn browser_search_control(state: &Entity<gpui_component::input::InputState>) -> Div {
    div().flex_1().min_w_0().centered().child(div().w_full().min_w_0().h(rems(topbar_action_height_rem())).flex_1().child(gpui::Styled::h(gpui_component::input::Input::new(state).cleanable(true), rems(topbar_action_height_rem()))))
}

/// Both input labels reveal the mounted editor and select its value on activation.
fn input_overlay(id: impl Into<ElementId>, state: &Entity<InputState>, disabled: bool, theme: BrowserTheme) -> Stateful<Div> {
    let state = state.clone();
    div().id(id).absolute().inset_0().min_w_0().px(px(SPACE_SM)).border_1().border_color(theme.border).rounded(px(RADIUS_SM)).bg(theme.page_bg).text_size(rems(TEXT_SM)).occlude()
        .text_color(if disabled { theme.text_muted } else { theme.text })
        .when(!disabled, |field| field.cursor_text())
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            window.prevent_default();
            if !disabled {
                state.update(cx, |state, cx| {
                    state.focus_handle(cx).focus(window, cx);
                    state.set_selected_range(0..state.value().len(), cx);
                });
            }
        })
}

/// Keep the URL editor mounted for keyboard focus, covering it with a centered
/// site identity until the user activates the field.
pub fn browser_address_control(state: &Entity<InputState>, active: bool, name: impl Into<SharedString>, favicon: Option<&str>, theme: BrowserTheme) -> Div {
    let state = state.clone();
    browser_search_control(&state).relative().when(!active, move |control| {
        let fallback = move || Icon::new(IconName::Globe).size(rems(TEXT_SM)).text_color(theme.text_muted).into_any_element();
        let glyph = div()
            .flex_none()
            .size(rems(TEXT_SM))
            .when_some(favicon, |glyph, url| glyph.child(img(url.to_owned()).size_full().object_fit(ObjectFit::Contain).with_fallback(fallback).with_loading(fallback)))
            .when(favicon.is_none(), |glyph| glyph.child(fallback()));
        control.child(
            input_overlay("browser-site-identity", &state, false, theme)
                .debug_selector(|| "browser-site-identity".into())
                .centered()
                .overflow_hidden()
                .child(
                    div()
                        .debug_selector(|| "browser-site-identity-content".into())
                        .centered()
                        .gap(px(SPACE_XS))
                        .min_w_0()
                        .max_w_full()
                        .child(glyph)
                        .child(div().debug_selector(|| "browser-site-name".into()).min_w_0().text_ellipsis().whitespace_nowrap().child(name.into())),
                ),
        )
    })
}

/// The rail and the page, side by side.
///
/// `items_stretch` is load-bearing: row children that declare no height of
/// their own must fill the cross axis, or they lay out at zero height and
/// nothing paints. The rail escaped that only because it sets `h_full`
/// explicitly; every page went through `library_section_content`, which does
/// not, and so rendered blank.
fn browser_body() -> Div {
    div().flex_1().min_h_0().flex().flex_row().items_stretch()
}

pub fn library_section_content() -> Div {
    div().flex_1().min_w_0().min_h_0().flex().flex_col()
}

pub fn library_switcher_group() -> Div {
    // Reserve the tile's full height so it stays above Home and inside the rail.
    div().relative().w_full().h(rems(NAV_RAIL_SIZE_REM)).flex_none().row(SPACE_SM)
}

/// Page actions and an optional search row share one opaque header surface.
pub fn browser_header(heading: Option<Div>, actions: Div, search: Option<Div>, theme: BrowserTheme) -> Div {
    let bar = topbar(theme).children(heading).child(actions);
    column(0.0).w_full().flex_none().bg(theme.page_bg).occlude().child(bar).children(search.map(|field| row(0.0).w_full().flex_none().px(px(CONTENT_INSET)).pb(px(CONTENT_INSET)).child(field)))
}

pub fn browser_topbar_left() -> Div {
    div().flex_1().min_w_0().flex().items_center().justify_start()
}

/// Shared navigation heading for browsing, book loading, and reading. `back`
/// is `None` on native mobile, where the OS back button/gesture already does
/// the same thing — see `has_native_back_button`.
pub fn mobile_navigation_heading(title: impl IntoElement, back: Option<Button>, theme: BrowserTheme) -> Div {
    div().flex_1().min_w_0().row(SPACE_SM).when(!cfg!(feature = "kobo"), |heading| heading.pl(px(if crate::touch_ui() { CONTENT_INSET } else { SPACE_MD }))).children(back).text_color(theme.text).child(section_title(title).flex_1().min_w_0().flex().truncate())
}

/// A heading title that opens a menu: the title as it always reads, with a
/// chevron saying it can be changed. Pulled left by its own padding so the
/// text lines up with the plain titles of other pages.
pub fn mobile_navigation_menu_title(id: impl Into<ElementId>, title: impl Into<SharedString>, theme: BrowserTheme) -> Button {
    let title: SharedString = title.into();
    toolbar_button(id)
        .w_full()
        .min_w_0()
        .max_w_full()
        .h(rems(topbar_action_height_rem()))
        .px(px(SPACE_XS))
        .ml(px(-SPACE_XS))
        .child(div().flex_1().min_w_0().row(SPACE_XS).child(div().text_size(rems(TEXT_MD)).flex_1().min_w_0().truncate().child(title)).child(Icon::new(IconName::ChevronDown).flex_none().text_color(theme.text_muted)))
}

pub fn mobile_navigation_bar(title: impl Into<SharedString>, back: Option<Button>, theme: BrowserTheme) -> Div {
    let title: SharedString = title.into();
    topbar(theme).child(mobile_navigation_heading(title, back, theme))
}

/// Right-aligned toolbar actions. The containing bar owns its outer inset.
pub fn browser_topbar_right(window: &Window) -> Div {
    div().flex_none().min_w_0().flex().items_center().justify_end().gap(px(topbar_action_gap(window)))
}

pub fn library_switcher_trigger(label: impl Into<SharedString>, theme: BrowserTheme) -> Button {
    nav_rail_item("library-switcher-trigger", navigation_icon(NavigationIcon::Books), label, false).font_weight(FontWeight::NORMAL).text_color(theme.text_accent)
}

pub fn library_switcher_panel() -> Div {
    column(0.0).w_full()
}

pub fn library_switcher_header(title: impl Into<SharedString>, theme: BrowserTheme) -> Div {
    div().flex_none().h(rems(settings_control_size_rem())).w_full().flex().items_center().justify_between().pl(px(SPACE_SM)).pb(px(SPACE_XS)).text_size(rems(TEXT_MD)).text_color(theme.text).child(title.into())
}

pub fn library_switcher_add_button() -> Button {
    icon_button("library-switcher-add", text!(common::add_library), IconName::Plus)
}

/// Library navigation uses the same single selection as other value pickers.
pub fn library_switcher_item(id: impl Into<ElementId>, label: impl Into<SharedString>, selected: bool, theme: BrowserTheme) -> Button {
    crate::choice_row_button(id, crate::single_line(label), selected, theme).flex_1().min_w_0()
}

pub fn library_switcher_row(library: impl IntoElement, actions: impl IntoElement) -> Div {
    row(SPACE_XS).w_full().child(library).child(actions)
}

pub fn library_switcher_menu_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    icon_button(id, format!(text!(common::manage), label.into()), IconName::EllipsisVertical)
}

/// The control for a setting whose value *is* a path: the path is the button's
/// label, so the row reads "Default save location — ~/Books" and clicking the
/// value is what changes it.
///
/// Long paths shrink to the available space and truncate in the middle,
/// preserving the beginning and end. The tooltip shows the full
/// compact label without changing the path used by the caller. Formatting is
/// applied here so every caller gets the same readable path.
pub fn browser_settings_path_button(id: impl Into<ElementId>, path: impl Into<SharedString>) -> Button {
    let path = path.into();
    let path = SharedString::from(path_label(Path::new(path.as_ref())));
    normal_button(id)
        .aria_label(path.clone())
        .tooltip(path.clone())
        .max_w_full()
        .min_w_0()
        .flex_shrink_1()
        .h(rems(settings_control_size_rem()))
        .px(px(SPACE_SM))
        .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis_middle().child(path))
}

/// A path setting's value as plain text beside the button that changes it, so
/// the value reads as a value and the action says what it does. Without a path
/// the placeholder keeps the row in place, and the table below does not move
/// once the path arrives.
pub fn browser_settings_path_value(id: impl Into<ElementId>, path: Option<&str>, placeholder: &'static str, change: Button, theme: BrowserTheme) -> Div {
    let value = match path {
        Some(path) => {
            let path = SharedString::from(path_label(Path::new(path)));
            let tooltip = path.clone();
            div().id(id).min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis_middle().tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx)).child(path)
        }
        None => div().id(id).text_color(theme.text_muted).child(placeholder),
    };
    row(SPACE_SM).flex_auto().min_w_0().max_w_full().justify_end().text_size(rems(TEXT_SM)).child(value).child(change)
}

/// Show a compact path until the user focuses the editor. The input stays
/// mounted and retains its original value for editing and file operations.
pub fn browser_path_input(id: impl Into<ElementId>, state: &Entity<InputState>, disabled: bool, theme: BrowserTheme, window: &Window, cx: &App) -> Div {
    let value = state.read(cx).value();
    let show_label = !value.is_empty() && !state.read(cx).focus_handle(cx).is_focused(window);
    let label = path_label(Path::new(value.as_ref()));
    let state = state.clone();
    div().w_full().min_w_0().relative().child(Input::new(&state).disabled(disabled)).when(show_label, move |field| {
        field.child(
            input_overlay(id, &state, disabled, theme)
                .flex()
                .items_center()
                .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().text_ellipsis_middle().child(label)),
        )
    })
}

/// Empty-library actions stack on compact navigation surfaces.
pub fn browser_empty_actions(window: &Window) -> Div {
    crate::centered().when(crate::uses_mobile_navigation(window), |actions| actions.flex_col()).gap(px(SPACE_SM))
}

/// Application content and its dock share a column; navigation is beside it
/// on desktop and below it on compact windows.
pub fn browser_shell(content: AnyElement, heading: Option<Div>, navigation: AnyElement, footer: Option<AnyView>, split: bool, window: &mut Window) -> Div {
    let content = library_section_content().h_full().children(heading).child(crate::remaining_space_column().relative().child(content));
    let footer = footer.map(|footer| div().w_full().flex_none().child(footer));
    let page = if crate::uses_mobile_navigation(window) {
        library_section_content().child(content).children(footer).when(!crate::keyboard_visible(window), |page| page.child(navigation))
    } else {
        browser_body().when(split, |body| body.gap(px(SPACE_SM))).child(navigation).child(content.children(footer))
    };
    full_size_column().relative().child(page)
}

pub fn browser_sidebar_column(theme: BrowserTheme, width: Pixels) -> Div {
    div().w(width).h_full().min_h_0().flex_none().flex().flex_col().bg(theme.page_bg)
}

pub fn browser_graph_books_panel(expanded: bool, listing: impl IntoElement, on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static, theme: BrowserTheme) -> Div {
    column(0.0)
        .w_full()
        .when(expanded, |panel| panel.flex_1().min_h_0())
        .when(!expanded, |panel| panel.flex_none())
        .bg(theme.page_bg)
        .border_t_1()
        .border_color(theme.rule)
        .child(action_button("graph-books-toggle", text!(browse::books)).w_full().icon(if expanded { IconName::ChevronDown } else { IconName::ChevronUp }).on_click(on_toggle))
        .when(expanded, |panel| panel.child(div().flex_1().min_h_0().child(listing)))
}
pub fn browser_graph_books_sidebar(width: u32) -> gpui_component::resizable::ResizablePanel {
    gpui_component::resizable::resizable_panel().size(px(width as f32)).size_range(px(166.0)..gpui::Pixels::MAX)
}

pub fn browser_graph_viewport(graph: impl IntoElement, controls: impl IntoElement, empty: bool, theme: BrowserTheme) -> Div {
    div().size_full()
        .relative()
        .min_h_0()
        .min_w_0()
        .child(graph)
        .child(div().absolute().right(px(CONTENT_INSET)).top(px(CONTENT_INSET)).child(controls))
        .when(empty, |area| area.child(div().absolute().left(px(CONTENT_INSET)).bottom(px(CONTENT_INSET)).text_color(theme.text_muted).child(text!(browse::no_matches))))
}
