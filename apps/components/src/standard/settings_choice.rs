//! Choice controls shared by application and reader settings.

use crate::choice_button;
use crate::Button;
use crate::tokens::selected_surface;
use gpui::prelude::*;
use gpui::{AnyElement, App, Div, ElementId, IntoElement, Pixels, SharedString, Stateful, Window, div, px, rems};
use std::rc::Rc;

use crate::{BrowserTheme, ContentLayout, RADIUS_SM, SETTINGS_CONTROL_GAP, SPACE_2XL, SPACE_MD, SPACE_SM, SPACE_XS, TEXT_SM, TEXT_XS, Scrollable, ScrollableElement, column, full_size_column, row, settings_control_size_rem, settings_legend, supporting_text};

/// Shared outline and height for settings controls.
pub fn settings_control_frame(theme: BrowserTheme) -> Div {
    div().h(rems(settings_control_size_rem())).rounded(px(RADIUS_SM)).border_1().border_color(theme.rule).bg(theme.page_bg)
}

/// One quiet outline with single-pixel separators between equal-width choices.
/// Callers choose the width to suit their settings surface.
fn settings_choice_group(theme: BrowserTheme) -> Div {
    settings_control_frame(theme).w_full().min_w_0().grid().gap(px(SETTINGS_CONTROL_GAP)).overflow_hidden().bg(theme.rule)
}

/// Build and measure the same labelled choices so sizing follows their content.
pub fn measured_settings_choices<T: Copy + PartialEq, const N: usize>(title: &'static str, choices: [(T, &'static str, &'static str); N], selected: T, button: impl Fn(Button, T) -> Button, window: &Window, cx: &App) -> Div {
    let theme = crate::browser_theme(cx);
    let width = crate::equal_choice_group_width(&choices.map(|(_, _, label)| label), TEXT_SM, 2.0 * SPACE_SM, SETTINGS_CONTROL_GAP, window, cx) + px(2.0);
    let group = settings_choices(title, choices.into_iter().map(|(value, id, label)| button(settings_choice_button(id, label, None, selected == value, theme), value)), theme);
    measured_settings_field(title, group, width, window, cx)
}

/// A single segmented row owns its outer height, including its outline.
/// Tracks share width equally until a segment's contents require more room.
pub fn settings_choice_row(columns: u16, theme: BrowserTheme) -> Div {
    settings_choice_group(theme).grid_cols_min_content(columns)
}

/// Buttons and composite segments share the same selected surface.
pub fn settings_choice_surface<T: Styled>(surface: T, selected: bool, theme: BrowserTheme) -> T {
    if !selected {
        return surface;
    }
    let surface = selected_surface(surface, theme);
    if cfg!(feature = "kobo") { surface.border_0().border_b(px(2.0)) } else { surface }
}

/// Controls belonging to one setting always share a single row.
pub fn settings_control_row() -> Div {
    div().w_full().min_w_0().flex().flex_row().flex_nowrap()
}

/// The same outline as [`settings_choice_row`] laid out as a grid,
/// for a list of independent on/off choices too long for one row.
pub fn settings_choice_button_grid(columns: u16, theme: BrowserTheme) -> Div {
    settings_choice_group(theme).grid_cols(columns)
}

/// Chosen values share the heavy accent used by selected buttons.
/// Kobo retains its underline so changing a setting avoids a solid e-ink fill.
/// Text and optional previews use the same segment and accessible label.
pub fn settings_choice_button(id: impl Into<ElementId>, label: impl Into<SharedString>, preview: Option<AnyElement>, selected: bool, theme: BrowserTheme) -> Button {
    let label = label.into();
    let text = div().min_w_0().max_w_full().whitespace_nowrap().overflow_hidden().text_ellipsis().child(label.clone());
    let content = match preview {
        Some(preview) => crate::row(SPACE_XS).min_w_0().child(div().flex_none().child(preview)).child(text),
        None => text.text_center(),
    };
    settings_choice_button_content(id, content, selected, theme).aria_label(label)
}

/// A segment with custom content, sharing the text choices' geometry and states.
pub fn settings_choice_button_content(id: impl Into<ElementId>, content: impl IntoElement, selected: bool, theme: BrowserTheme) -> Button {
    choice_button(id, selected).child(content).flex_1().min_w_0().h_auto().min_h(rems(settings_control_size_rem())).px(px(SPACE_SM)).bg(theme.page_bg)
}

/// Width policies for controls that fill a section or wrap together in a row.
pub enum SettingsControlWidth {
    Full,
    Flexible(Pixels),
    Content,
}

/// A small-caps heading and its control share one width policy.
pub fn settings_field(title: impl Into<SharedString>, width: SettingsControlWidth, theme: BrowserTheme) -> Div {
    let field = column(SPACE_XS).min_w_0();
    let field = match width {
        SettingsControlWidth::Full => field.w_full(),
        SettingsControlWidth::Flexible(width) => field.w_auto().flex_auto().flex_basis(width).max_w_full(),
        SettingsControlWidth::Content => field.w_auto().flex_none().min_w_auto().max_w_full(),
    };
    field.child(settings_legend(title, theme))
}

/// Related controls share the row's width and wrap as whole settings.
pub fn settings_fields() -> Div {
    div().w_full().min_w_0().row(SPACE_MD).flex_row().flex_wrap().items_start()
}

/// Complete choice field. Apps supply values and actions; optional previews retain their own content.
pub fn settings_choice_field<T: Copy + 'static>(
    id: &'static str, label: &'static str, choices: impl IntoIterator<Item = (T, &'static str, Option<&'static str>, bool)>, choose: impl Fn(T, &mut Window, &mut App) + 'static, theme: BrowserTheme,
) -> Div {
    let choose = Rc::new(choose);
    let buttons = choices.into_iter().enumerate().map(|(index, (value, label, picture, checked))| {
        let choose = choose.clone();
        let button = settings_choice_button((id, index), label, picture.map(|path| crate::reader_tile_picture(path).into_any_element()), checked, theme);
        button.on_click(move |_, window, cx| choose(value, window, cx))
    });
    settings_field(label, SettingsControlWidth::Full, theme).child(settings_choices(id, buttons, theme))
}

/// Choices wrap at their content widths when the container is too narrow.
pub fn settings_choices(id: impl Into<ElementId>, buttons: impl IntoIterator<Item = Button>, theme: BrowserTheme) -> Stateful<Div> {
    let buttons = buttons.into_iter().map(|button| button.flex_auto().max_w_full().h_auto().min_h(rems(settings_control_size_rem())));
    settings_choice_group(theme).h_auto().min_h(rems(settings_control_size_rem())).flex().flex_wrap().id(id).children(buttons)
}

/// The settings container supplies the outer spacing between sections.
pub fn settings_section(_theme: BrowserTheme) -> Div {
    div().w_full().min_w_0().column(SPACE_MD)
}

/// Whole fields wrap at their preferred widths before sharing spare width.
pub fn settings_columns(settings: impl IntoIterator<Item = Div>) -> Div {
    settings_fields().children(settings.into_iter().map(|setting| setting.w_auto().flex_auto().min_w_0().max_w_full()))
}

/// Label and control measurement share one width policy in every settings surface.
pub fn measured_settings_field(title: &'static str, control: impl IntoElement, minimum_width: Pixels, window: &Window, cx: &App) -> Div {
    let width = minimum_width.max(crate::interface_label_width(title, crate::TEXT_XS, window, cx));
    settings_field(title, SettingsControlWidth::Flexible(width), crate::browser_theme(cx)).child(control)
}

pub fn settings_fieldset_with_actions(title: impl Into<SharedString>, actions: impl IntoElement, theme: BrowserTheme) -> Div {
    settings_section(theme).child(settings_section_header(title, theme).child(crate::action_row().min_w_0().max_w_full().child(actions)))
}

pub fn settings_fieldset(title: impl Into<SharedString>, theme: BrowserTheme) -> Div {
    settings_section(theme).child(settings_section_header(title, theme))
}

pub(crate) fn settings_section_header(title: impl Into<SharedString>, theme: BrowserTheme) -> Div {
    // Move the section gap from below the heading to above it.
    crate::spread_row(SPACE_SM).w_full().pt(px(SPACE_MD)).mb(px(-SPACE_MD)).flex_wrap().text_color(theme.text).child(crate::section_title(title.into()).flex_1().text_center())
}

pub fn settings_block() -> Div {
    column(SPACE_MD).w_full()
}

/// The column the sections stack in, with the same air below the last section
/// as above the first, and an inset from the edges of narrow windows.
///
/// Sections are open — a heading and its rows, no box — so the space between
/// them is what separates one from the next, and it is wider than the space
/// inside one.
#[derive(Clone, Copy)]
pub enum SettingsContentWidth {
    Standard,
    Wide,
}

pub fn settings_stack() -> Div {
    column(0.0).gap(rems(1.0)).w_full().min_w_0()
}

pub fn browser_settings_content(width: SettingsContentWidth) -> Div {
    let max_width = match width {
        SettingsContentWidth::Standard => 640.0,
        SettingsContentWidth::Wide => 1440.0,
    };
    settings_stack().max_w(px(max_width)).px(px(SPACE_SM)).py(rems(1.0))
}

fn settings_row() -> Div {
    row(SPACE_SM).w_full().py(px(SPACE_SM))
}

/// What went wrong, said inside the group it went wrong in.
///
/// A failure belongs next to the control that caused it. One alert at the foot
/// of the page reported a theme that would not save from below the library
/// list, where nobody flipping a theme is looking.
pub fn browser_settings_group_error(text: impl Into<SharedString>, theme: BrowserTheme) -> Div {
    settings_row().text_size(rems(TEXT_XS)).text_color(theme.danger).child(text.into())
}

/// One setting: its name on the left, its control on the right.
///
/// The row wraps rather than squashing. Several of the controls it carries are
/// bounded — a choice group is up to the theme picker's width, and a stepper
/// has its own fixed width — so on a narrow window there is no width
/// left to take from them, and the name is what gets crushed instead. The name
/// therefore keeps its own size and the control drops to a line of its own when
/// the two no longer fit. No width class is consulted: the row wraps at exactly
/// the width its own contents stop fitting at, which is the right width whatever
/// the window is doing.
pub fn browser_settings_compact_row(title: impl Into<SharedString>, choices: impl IntoElement, theme: BrowserTheme) -> Div {
    settings_row().flex_wrap().justify_between().child(supporting_text(title.into(), theme).flex_none().max_w_full()).child(choices)
}


pub fn browser_settings_page() -> Scrollable<Div> {
    full_size_column().items_center().overflow_y_scrollbar()
}

/// Two sections side by side. Sections have no rules, so the gutter is what
/// separates them: wider than the gaps inside a section, and wrapped columns
/// sit as far apart as stacked sections.
pub fn browser_settings_pair(left: Div, right: Div, minimum_column: Pixels) -> Div {
    div().w_full().min_w_0().flex().gap_x(px(SPACE_2XL)).gap_y(rems(1.0)).flex_wrap().items_start().children([left, right].map(|content| div().min_w_0().flex_1().flex_basis(minimum_column).child(content)))
}
