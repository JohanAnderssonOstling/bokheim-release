//! Account section visuals: who is signed in, the storage meter with what each
//! library holds of it, and the table of this device's libraries.
//!
//! Only the status dots and the upload reservation carry a semantic colour, and
//! only while something is actually waiting; everything else is quiet.

use crate::primary_button;
use crate::{action_row, column, progress_fill, progress_track, row, settings_legend, single_line};
use gpui::Stateful;
use gpui::prelude::*;
use gpui::{Anchor, Div, Hsla, Pixels, SharedString, Window, div, px, rems};
use gpui_component::menu::{DropdownMenu as _, PopupMenu};
use library_model::FailedFileReason;
use ui_text::text;

use crate::{BrowserTheme, SPACE_MD, SPACE_SM, SPACE_XS, SPACE_XXS, TEXT_SM, TEXT_XS};

/// The account button carries the initial in the section header.
const ACCOUNT_AVATAR_SIZE_REM: f32 = crate::COMFORTABLE_ICON_SIZE_REM;
/// The swatch tying a breakdown line to its segment of the meter.
const SEGMENT_SWATCH_SIZE: f32 = 8.0;
/// A breakdown line's share and size columns, wide enough for "100%" and
/// "999.9 MB" so the figures line up down the list.
const BREAKDOWN_SHARE_WIDTH_REM: f32 = 3.0;
const BREAKDOWN_BYTES_WIDTH_REM: f32 = 4.5;
/// The height a breakdown line keeps, so the list reads at one rhythm.
const BREAKDOWN_ROW_HEIGHT_REM: f32 = 1.5;
/// Keeps the empty line the height a library row's name has.
const LIBRARY_NAME_HEIGHT_REM: f32 = 2.5;

/// The account initial opens actions from the section header.
pub fn account_avatar_button(initial: impl Into<SharedString>, build_menu: impl Fn(PopupMenu) -> PopupMenu + 'static) -> impl IntoElement {
    primary_button("account-menu")
        .label(initial)
        .aria_label(text!(account::account))
        .tooltip(text!(account::account))
        .p_0()
        .size(rems(ACCOUNT_AVATAR_SIZE_REM.max(crate::settings_control_size_rem())))
        .text_size(rems(TEXT_SM))
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, _| build_menu(menu.min_w(window.rem_size() * 18.0)))
}

/// The section title centred like every settings section's; the email
/// truncates on the left and the avatar sits on the right, in equal slots so
/// the title stays at the middle.
pub fn account_header(email: impl Into<SharedString>, trigger: impl IntoElement, theme: BrowserTheme) -> Div {
    crate::row(SPACE_SM)
        .w_full()
        .text_color(theme.text)
        .min_w_0()
        .flex_nowrap()
        .child(div().flex_1().min_w_0().truncate().text_size(rems(TEXT_XS)).text_color(theme.text).child(email.into()))
        .child(crate::section_title(text!(account::account)).flex_none())
        .child(div().flex_1().min_w_0().flex().justify_end().child(trigger))
}

/// Storage use followed by the account quota.
pub fn storage_summary(used: impl Into<SharedString>, of_quota: impl Into<SharedString>, theme: BrowserTheme) -> Div {
    row(SPACE_XS).w_full().flex_row().flex_wrap().items_baseline().text_size(rems(TEXT_SM)).child(div().text_color(theme.text).child(used.into())).child(div().text_color(theme.text_muted).child(of_quota.into()))
}

/// The quota meter. Each tuple is `(fraction, color)`; fractions are clamped to
/// the track.
pub fn storage_meter(segments: impl IntoIterator<Item = (f32, Hsla)>, theme: BrowserTheme) -> Div {
    let mut track = progress_track(theme).flex().flex_row();
    for (fraction, color) in segments {
        track = track.child(progress_fill(fraction, theme).bg(color));
    }
    track
}

/// What each library holds of the quota, one line apiece under the meter.
///
/// A legend wrapped along one line made the figures impossible to compare;
/// down a column, with the share and size in fixed columns, the largest
/// library is the one that reads largest.
pub fn storage_breakdown(rows: impl IntoIterator<Item = Div>) -> Div {
    column(SPACE_XXS).w_full().children(rows)
}

/// One line of [`storage_breakdown`]: the segment's colour, its name, its share
/// of the quota, and its size.
pub fn storage_breakdown_row(color: Hsla, name: impl Into<SharedString>, share: impl Into<SharedString>, bytes: impl Into<SharedString>, theme: BrowserTheme) -> Div {
    row(SPACE_SM)
        .w_full()
        .min_h(rems(BREAKDOWN_ROW_HEIGHT_REM))
        .text_size(rems(TEXT_XS))
        // E-ink draws no meter, so a swatch would key nothing.
        .when(!cfg!(feature = "kobo"), |row| row.child(div().size(px(SEGMENT_SWATCH_SIZE)).flex_none().bg(color)))
        .child(div().flex_1().min_w_0().truncate().text_color(theme.text).child(name.into()))
        .child(div().w(rems(BREAKDOWN_SHARE_WIDTH_REM)).flex_none().flex().justify_end().text_color(theme.text_muted).child(share.into()))
        .child(div().w(rems(BREAKDOWN_BYTES_WIDTH_REM)).flex_none().flex().justify_end().text_color(theme.text_muted).child(bytes.into()))
}

/// Categorical quota colours from the active palette. The meter and its legend
/// use the same colour for each library, with brighter colours in dark mode.
/// The sequence repeats once all five colours have been used.
pub fn usage_segment_color(index: usize, theme: BrowserTheme) -> Hsla {
    theme.usage_segments[index % theme.usage_segments.len()]
}

/// The list with no libraries in it. A line of its own rather than an empty
/// table, which would read as something that failed to load.
pub fn library_usage_empty(text: impl Into<SharedString>, theme: BrowserTheme) -> Div {
    div().w_full().py(px(SPACE_SM)).min_h(rems(LIBRARY_NAME_HEIGHT_REM)).flex().items_center().text_size(rems(TEXT_SM)).text_color(theme.text_muted).child(text.into())
}

/// Vertical rhythm for the storage block: summary, meter, breakdown.
pub fn storage_block() -> Div {
    column(SPACE_SM).w_full().pt(px(SPACE_XS))
}

/// The same columns determine cell widths and the layout's minimum width.
pub struct LibraryTableLayout {
    compact: bool,
    widths: [f32; 5],
    gap: f32,
}

impl LibraryTableLayout {
    pub fn new(compact: bool) -> Self {
        let action = crate::topbar_action_height_rem();
        Self { compact, widths: if compact { [3.5, 4.0, 3.5, action.max(3.0), action] } else { [8.0, 6.5, 9.0, 5.0, action] }, gap: if compact { 8.0 } else { 12.0 } }
    }
    pub fn min_width(&self, window: &Window) -> Pixels {
        window.rem_size() * self.widths.iter().sum::<f32>() + px(self.gap * 4.0)
    }
    pub fn viewport(&self, table: Div, window: &Window) -> Stateful<Div> {
        div().w_full().min_w_0().id("settings-library-table").overflow_x_scroll().child(table.w_full().when(self.compact, |table| table.min_w(self.min_width(window))))
    }
    pub fn header(&self, labels: [&'static str; 4], theme: BrowserTheme) -> Div {
        labels
            .into_iter()
            .enumerate()
            .fold(self.line().py(px(SPACE_XS)), |row, (column, label)| {
                let heading = settings_legend(label, theme).min_w_0();
                row.child(self.cell(column, heading))
            })
            .child(self.cell(4, div()))
    }
    pub fn row(&self, cells: [Div; 5]) -> Div {
        cells.into_iter().enumerate().fold(self.line().py(px(12.0)), |row, (column, cell)| row.child(self.cell(column, cell)))
    }
    fn line(&self) -> Div {
        row(self.gap).w_full()
    }
    fn cell(&self, column: usize, cell: Div) -> Div {
        let cell = cell.when(column > 0, |cell| cell.text_center().justify_center());
        if column == 0 || (self.compact && column == 2) { cell.flex_1().min_w(if self.compact { rems(0.0) } else { rems(self.widths[column]) }) } else { cell.w(rems(self.widths[column])).flex_none().text_center().justify_center() }
    }
}

pub fn library_usage_title(name: impl Into<SharedString>, theme: BrowserTheme) -> Div {
    row(SPACE_XS).flex_1().min_w_0().child(single_line(name).flex_1().font_weight(gpui::FontWeight::BOLD).text_size(rems(TEXT_SM)).text_color(theme.text))
}
#[derive(Clone, Copy)]
pub enum LibraryStatusTone {
    Muted,
    Warning,
    Accent,
}

pub fn library_usage_status(status: impl Into<SharedString>, tone: LibraryStatusTone, theme: BrowserTheme) -> Div {
    let color = match tone {
        LibraryStatusTone::Muted => theme.text_muted,
        LibraryStatusTone::Warning => theme.warning,
        LibraryStatusTone::Accent => theme.accent,
    };
    row(SPACE_XS).min_w_0().text_size(rems(TEXT_XS)).text_color(theme.text).child(div().size(px(SPACE_SM)).flex_none().rounded_full().bg(color)).child(single_line(status))
}
/// A second status line for library files that could not be imported. The
/// settings page opens the list when it is clicked.
pub fn library_failed_files_status(id: impl Into<gpui::ElementId>, count: usize, theme: BrowserTheme) -> Stateful<Div> {
    let label = if count == 1 { text!(account::file_could_not_be_added).to_owned() } else { format!(text!(account::files_could_not_be_added), count) };
    row(SPACE_XS)
        .id(id)
        .min_w_0()
        .cursor_pointer()
        .text_size(rems(TEXT_XS))
        .text_color(theme.text)
        .hover(|style| style.underline())
        .child(div().size(px(SPACE_SM)).flex_none().rounded_full().bg(theme.warning))
        .child(single_line(label))
}

/// The library's status, with the failed-files line under it when there is one.
pub fn library_status_cell(status: Div, failed_files: Option<Stateful<Div>>) -> Div {
    column(SPACE_XS).min_w_0().items_center().child(status).children(failed_files)
}

/// Why a library file failed, in words for its kind of book. The importer's
/// own message stays in the log.
pub fn failed_file_reason(path: &str, reason: FailedFileReason) -> String {
    use book_model::{BookFormat, BookKind};
    if reason == FailedFileReason::PermissionDenied {
        return text!(account::bokheim_does_not_have_permission_to_read_this_file).to_owned();
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    match BookFormat::from_file_name(name) {
        Some(format) => match format.kind() {
            BookKind::Text => format!(text!(account::not_a_valid_file), format.canonical_extension().to_uppercase()),
            BookKind::Pdf => text!(account::the_pdf_could_not_be_opened).to_owned(),
            BookKind::Audio => text!(account::not_a_supported_audio_file).to_owned(),
            BookKind::Comic => text!(account::the_comic_could_not_be_opened).to_owned(),
        },
        None => text!(account::the_file_could_not_be_read_as_a_book).to_owned(),
    }
}

/// The list behind the failed-files line: each file's path and reason.
pub fn failed_files_panel(files: &[(String, String)], close: crate::Button, window: &Window, theme: BrowserTheme) -> Div {
    let heading = crate::spread_row(SPACE_MD).child(crate::section_title(text!(account::files_that_could_not_be_added))).child(close);
    let mut list = column(SPACE_SM);
    for (index, (path, reason)) in files.iter().enumerate() {
        list = list.child(
            column(SPACE_XXS)
                .w_full()
                .min_w_0()
                .when(index > 0, |row| row.pt(px(SPACE_SM)).border_t_1().border_color(theme.rule))
                .child(div().min_w_0().whitespace_normal().text_size(rems(TEXT_SM)).child(path.clone()))
                .child(crate::supporting_text(reason.clone(), theme).whitespace_normal()),
        );
    }
    crate::dialog_panel(Some(heading.into_any_element()), crate::dialog_body("failed-files-body").fit_content().child(list), None, window, theme)
}

pub fn account_form_actions() -> Div {
    action_row().w_full().when(!cfg!(feature = "kobo"), |row| row.justify_end())
}
pub fn account_storage_list(breakdown: Div, scroll: &gpui::ScrollHandle, list_id: &'static str, scrollbar_id: &'static str) -> Div {
    use gpui_component::scroll::{Scrollbar, ScrollbarShow};
    let desktop = !crate::touch_ui();
    div()
        .relative()
        .w_full()
        .overflow_hidden()
        .child(breakdown.id(list_id).max_h(px(280.0)).overflow_hidden().track_scroll(scroll).when(!desktop, |list| list.overflow_y_scroll()).when(desktop, |list| list.pr(px(SPACE_MD))))
        .when(desktop, |list| list.child(div().absolute().inset_0().child(Scrollbar::vertical(scroll).id(scrollbar_id).scrollbar_show(ScrollbarShow::Always))))
}

pub fn account_modal_form(form: impl IntoElement, theme: BrowserTheme) -> Stateful<Div> {
    crate::modal_form_surface(theme).id("kobo-account-overlay").w(rems(30.0)).max_h_full().child(div().id("kobo-account-form").min_h_0().overflow_y_scroll().child(form))
}

pub fn account_sign_in_actions() -> Div {
    action_row().when(!cfg!(feature = "kobo"), |actions| actions.w_full())
}
