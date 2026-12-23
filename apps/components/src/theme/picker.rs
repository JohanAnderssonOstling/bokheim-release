//! Application theme picker shared by Browse and Reader settings.

use crate::content_button;
use gpui::div;
use ui_text::text;

use std::rc::Rc;

use crate::{Button, ContentLayout};
use app_preferences::{ApplicationTheme, ResolvedAppearance};
use gpui::prelude::*;
use gpui::{App, Div, ElementId, Window, px, rems, rgb};
use gpui_component::{Icon, IconName, Selectable};

use crate::theme::palette;

/// A swatch is a sample of text — "Aa" in the palette's ink — so the swatch and
/// everything drawn on it are in rems and grow with the UI font like the text
/// they sample.
const SWATCH_SIZE_REM: f32 = 3.0;
const MAX_GAP_REM: f32 = 1.0;

/// Each theme in each appearance: the two light palettes, then their dark
/// counterparts in the same order.
pub const THEME_CHOICES: [(ApplicationTheme, ResolvedAppearance); 4] =
    [(ApplicationTheme::Warm, ResolvedAppearance::Light), (ApplicationTheme::Cool, ResolvedAppearance::Light), (ApplicationTheme::Warm, ResolvedAppearance::Dark), (ApplicationTheme::Cool, ResolvedAppearance::Dark)];

/// Also the width of the settings choice groups, so the rows' controls end on
/// one line.
pub const THEME_PICKER_WIDTH_REM: f32 = THEME_CHOICES.len() as f32 * SWATCH_SIZE_REM + (THEME_CHOICES.len() - 1) as f32 * MAX_GAP_REM;

/// What a theme choice is called: its palette and its appearance.
pub fn theme_choice_label(theme: ApplicationTheme, appearance: ResolvedAppearance) -> String {
    format!(text!(common::theme_appearance), theme.label(), if appearance == ResolvedAppearance::Dark { text!(common::dark_appearance) } else { text!(common::light_appearance) })
}

/// All application palette choices. The host supplies selection state and saves
/// changes so each settings surface keeps its own preference error handling.
pub fn theme_picker(id: &'static str, selected: Option<(ApplicationTheme, ResolvedAppearance)>, on_select: impl Fn(ApplicationTheme, ResolvedAppearance, &mut Window, &mut App) + 'static) -> Div {
    let on_select = Rc::new(on_select);
    crate::row(0.0).w(rems(THEME_PICKER_WIDTH_REM)).max_w_full().flex_wrap().gap_y(rems(MAX_GAP_REM)).justify_between().children(THEME_CHOICES.into_iter().enumerate().map(|(index, (theme, appearance))| {
        let on_select = on_select.clone();
        theme_picker_swatch(format!("{id}-{index}"), theme, appearance, selected == Some((theme, appearance))).flex_none().on_click(move |_, window, cx| on_select(theme, appearance, window, cx))
    }))
}

pub fn theme_picker_swatch(id: impl Into<ElementId>, theme: ApplicationTheme, appearance: ResolvedAppearance, selected: bool) -> Button {
    let colors = palette(theme, appearance);
    let page = rgb(colors.surface_bg);
    let accent = rgb(colors.accent);
    let border = if selected { accent } else { rgb(colors.rule) };
    let label = theme_choice_label(theme, appearance);

    let sample = div()
        .relative()
        .size_full()
        // The preview owns its palette and selection border.
        .border_1()
        .border_color(border)
        .bg(page)
        .hover(move |style| style.border_color(if selected { accent } else { rgb(colors.border) }))
        .centered()
        .child(div().text_color(rgb(colors.ink_text)).text_size(rems(1.5)).child(text!(common::aa)))
        .child(div().absolute().bottom(rems(0.375)).left(rems(0.875)).w(rems(1.125)).h(px(3.0)).bg(accent))
        .when(selected, |sample| sample.child(div().absolute().top(px(2.0)).right(px(2.0)).size(rems(0.875)).centered().bg(accent).text_color(rgb(colors.accent_text)).child(Icon::new(IconName::Check).size(rems(0.625)))));

    content_button(id).selected(selected).size(rems(SWATCH_SIZE_REM)).p_0().tooltip(label).child(sample)
}
