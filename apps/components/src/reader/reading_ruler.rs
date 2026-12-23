//! Reading-ruler controls independent of renderer types and preference storage.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{App, Div, Window, rems};
use reader_types::ReadingRulerStyle;
use ui_text::text;

use crate::{BrowserTheme, SettingsControlWidth, settings_field, settings_fields, settings_fieldset, settings_stepper, settings_stepper_button};

pub struct ReadingRulerState {
    pub current: ReadingRulerStyle,
    pub lines: usize,
}

/// Hosts map style values to their renderer and persist changes through callbacks.
pub fn reading_ruler_controls(state: ReadingRulerState, theme: BrowserTheme, on_style: impl Fn(ReadingRulerStyle, &mut Window, &mut App) + 'static, on_lines: impl Fn(usize, &mut Window, &mut App) + 'static) -> Div {
    let ReadingRulerState { current, lines } = state;
    let enabled = current != ReadingRulerStyle::Off;
    let style = crate::settings_choice_field(
        "reader-ruler-style",
        text!(reader::reading_ruler),
        [
            (ReadingRulerStyle::Off, text!(common::off), None, !enabled),
            (ReadingRulerStyle::Band, text!(reader::band), None, current == ReadingRulerStyle::Band),
            (ReadingRulerStyle::Focus, text!(reader::focus), None, current == ReadingRulerStyle::Focus),
            (ReadingRulerStyle::Underline, text!(reader::lines), None, current == ReadingRulerStyle::Underline),
        ],
        on_style,
        theme,
    );
    let lines = lines.clamp(1, 5);
    let on_lines = Rc::new(on_lines);
    let fewer_lines = on_lines.clone();
    let count = settings_field(text!(reader::ruler_lines), SettingsControlWidth::Full, theme).child(settings_stepper(
        settings_stepper_button("reader-ruler-fewer-lines", text!(reader::minus), !enabled || lines == 1).on_click(move |_, window, cx| fewer_lines(lines.saturating_sub(1), window, cx)),
        lines.to_string(),
        settings_stepper_button("reader-ruler-more-lines", "+", !enabled || lines == 5).on_click(move |_, window, cx| on_lines(lines + 1, window, cx)),
        theme,
    ));
    settings_fieldset(text!(reader::reading_aids), theme).child(settings_fields().child(style.flex_grow(2.0).flex_shrink(1.0).flex_basis(rems(20.0)).min_w_0().max_w_full()).child(count.flex_1().flex_basis(rems(11.0)).min_w_0().max_w_full()))
}
