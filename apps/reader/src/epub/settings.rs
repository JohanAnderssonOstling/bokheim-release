//! EPUB-specific appearance controls in the shared sidebar.

use crate::settings::{CjkFontChoice, ReaderSettings};
use crate::shell::reader::ReaderView;
use crate::shell::reading_ruler;
use crate::shell::sidebar::settings_controls;
use crate::shell::sidebar::settings_controls::{NumericSetting, SpacingSetting};
use crate::{ReaderFontFamily, ReaderTextAlignment};
use app_preferences::{
    FIRST_LINE_INDENT_MAX_EM, FONT_SIZE_MAX, FONT_SIZE_MIN, LINE_HEIGHT_MAX, LINE_HEIGHT_MIN, LINE_WIDTH_CH_MAX, LINE_WIDTH_CH_MIN, PARAGRAPH_SPACING_MAX_EM, PARAGRAPH_STEP_EM, ReaderFirstLineIndent, ReaderFontWeight, ReaderHyphenation,
    ReaderPreferencePatch, WORD_SPACING_MAX_PERCENT, WORD_SPACING_MIN_PERCENT, WORD_SPACING_STEP_PERCENT,
};
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Div, Window, div, font, px, rems};
use ui_components as components;
use ui_components::{ReadingRulerState, SettingsControlWidth};
use ui_text::text;

/// The stored value, accessible name, and preview for each segmented choice.
type Steps<T> = [(T, &'static str, &'static str); 3];

const TYPEFACES: [(ReaderFontFamily, &str, Option<&str>); 3] =
    [(ReaderFontFamily::Publisher, text!(reader::book), None), (ReaderFontFamily::Serif, text!(common::serif), Some("NV Garamond")), (ReaderFontFamily::SansSerif, text!(common::sans_serif), Some("Raleway"))];
const SYSTEM_FONT_PICKER: bool = !cfg!(target_arch = "wasm32");
const ALIGNMENTS: Steps<ReaderTextAlignment> = [
    (ReaderTextAlignment::Publisher, text!(reader::book), components::READER_BOOK_CHOICE_ICON),
    (ReaderTextAlignment::Start, text!(reader::left), "icons/reader-settings/align-left.svg"),
    (ReaderTextAlignment::Justify, text!(reader::justify), "icons/reader-settings/align-justify.svg"),
];

/// Soft line-length targets in characters; columns expand to fill the viewport.
const LINE_LENGTHS: Steps<(f64, f64)> = [
    ((25.0, 50.0), text!(reader::short), "icons/reader-settings/line-length-short.svg"),
    ((30.0, 70.0), text!(reader::medium), "icons/reader-settings/line-length-medium.svg"),
    ((60.0, 85.0), text!(reader::long), "icons/reader-settings/line-length-long.svg"),
];

pub(crate) const FONT_SIZE: NumericSetting =
    NumericSetting { read: |p| p.synchronized.font_size_px(), patch: ReaderPreferencePatch::FontSizePx, limits: [FONT_SIZE_MIN, FONT_SIZE_MAX], step: 1.0, rounding: 0.0, activate: None, format: settings_controls::pixel_value };
const WORD_SPACING: NumericSetting = NumericSetting {
    read: |p| p.synchronized.word_spacing_percent(),
    patch: ReaderPreferencePatch::WordSpacingPercent,
    limits: [WORD_SPACING_MIN_PERCENT, WORD_SPACING_MAX_PERCENT],
    step: WORD_SPACING_STEP_PERCENT,
    rounding: 0.0,
    activate: None,
    format: |value| format!(text!(reader::percent_rounded), percent = value),
};
const LINE_HEIGHT: NumericSetting = NumericSetting {
    read: |p| p.synchronized.line_height(),
    patch: ReaderPreferencePatch::LineHeight,
    limits: [LINE_HEIGHT_MIN, LINE_HEIGHT_MAX],
    step: 0.1,
    rounding: 10.0,
    activate: Some(ReaderPreferencePatch::OverrideLineHeight(true)),
    format: |value| format!(text!(reader::spacing_multiplier), value),
};
const PARAGRAPH_SPACING: NumericSetting = NumericSetting {
    read: |p| p.synchronized.paragraph_spacing_em(),
    patch: ReaderPreferencePatch::ParagraphSpacingEm,
    limits: [0.0, PARAGRAPH_SPACING_MAX_EM],
    step: PARAGRAPH_STEP_EM,
    rounding: 10.0,
    activate: Some(ReaderPreferencePatch::OverrideParagraphSpacing(true)),
    format: |value| format!(text!(reader::em), value),
};
const FIRST_LINE_INDENT: NumericSetting = NumericSetting {
    read: |p| p.synchronized.first_line_indent_em(),
    patch: ReaderPreferencePatch::FirstLineIndentEm,
    limits: [0.0, FIRST_LINE_INDENT_MAX_EM],
    step: PARAGRAPH_STEP_EM,
    rounding: 10.0,
    activate: Some(ReaderPreferencePatch::FirstLineIndent(ReaderFirstLineIndent::Custom)),
    format: |value| format!(text!(reader::em), value),
};

impl ReaderView {
    pub(crate) fn render_settings_panel(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = components::browser_theme(cx);
        let current = ReaderSettings::preferences(cx).clone();
        let font_size = FONT_SIZE.field(
            text!(reader::font_size),
            ["font-size-smaller", "font-size-larger"],
            [Some(components::configured_shortcut_tooltip(text!(reader::decrease_font_size), "reader.font_decrease", cx)), Some(components::configured_shortcut_tooltip(text!(reader::increase_font_size), "reader.font_increase", cx))],
            theme,
            cx,
        );
        let line_length = choice_row("reader-line-length", text!(reader::line_length), &LINE_LENGTHS, (current.synchronized.min_line_width_ch(), current.synchronized.max_line_width_ch()), theme, set_line_width_range);
        let typography = components::settings_fieldset(text!(reader::font), theme)
            .child(self.typeface_row(current.synchronized.font_family(), theme, cx))
            .children(self.cjk_typeface_row(theme, cx))
            .child(components::settings_columns([
                font_size,
                components::settings_choice_field(
                    "reader-font-weight",
                    text!(reader::font_weight),
                    ReaderFontWeight::ALL.map(|weight| (weight, weight.label(), None, weight == current.synchronized.font_weight())),
                    |weight, _, cx| ReaderSettings::apply(cx, ReaderPreferencePatch::FontWeight(weight)),
                    theme,
                ),
            ]));
        let composition = components::settings_fieldset(text!(reader::text_layout), theme)
            .child(choice_row("reader-alignment", text!(reader::alignment), &ALIGNMENTS, current.synchronized.text_alignment(), theme, |alignment, cx| ReaderSettings::apply(cx, ReaderPreferencePatch::TextAlignment(alignment))))
            .child(line_length)
            .child(components::settings_columns([
                components::settings_choice_field(
                    "reader-hyphenation",
                    text!(reader::hyphenation),
                    ReaderHyphenation::ALL.map(|mode| (mode, mode.label(), (mode == ReaderHyphenation::Book).then_some(components::READER_BOOK_CHOICE_ICON), mode == current.synchronized.hyphenation())),
                    |mode, _, cx| ReaderSettings::apply(cx, ReaderPreferencePatch::Hyphenation(mode)),
                    theme,
                ),
                first_line_indent_settings(theme, cx),
            ]));
        let [side_margins, vertical_margins, column_gap] = settings_controls::spacing_rows(
            [
                SpacingSetting { label: text!(reader::side_margins), ids: ["reader-side-margins-decrease", "reader-side-margins-increase"], read: |p| p.synchronized.horizontal_margin_px(), patch: ReaderPreferencePatch::HorizontalMarginPx },
                SpacingSetting {
                    label: text!(reader::vertical_margins),
                    ids: ["reader-vertical-margins-decrease", "reader-vertical-margins-increase"],
                    read: |p| p.synchronized.vertical_margin_px(),
                    patch: ReaderPreferencePatch::VerticalMarginPx,
                },
                SpacingSetting { label: text!(reader::column_gap), ids: ["reader-column-gap-decrease", "reader-column-gap-increase"], read: |p| p.synchronized.min_column_gap_px(), patch: ReaderPreferencePatch::MinColumnGapPx },
            ],
            theme,
            cx,
        );
        settings_controls::body(window, theme, cx)
            .child(typography)
            .child(composition)
            .child(
                components::settings_fieldset(text!(reader::spacing_and_margins), theme)
                    .child(
                        div().w_full().min_w_0().grid().grid_cols(2).gap(px(components::SPACE_MD))
                            .children(spacing_override_settings(theme, cx))
                            .child(WORD_SPACING.field(text!(reader::word_spacing), ["reader-word-spacing-decrease", "reader-word-spacing-increase"], [None, None], theme, cx))
                            .child(column_gap)
                            .child(side_margins)
                            .child(vertical_margins),
                    ),
            )
            .child(reading_ruler::render(
                ReadingRulerState { current: current.reading_ruler, lines: current.reading_ruler_lines },
                |preferences| (&mut preferences.reading_ruler, &mut preferences.reading_ruler_last_style, &mut preferences.reading_ruler_lines),
                theme,
            ))
            .children(crate::shell::sidebar::keyboard_settings::section(window, cx))
            .into_any_element()
    }

    /// Main typeface choices keep their sample beside the label.
    pub(crate) fn typeface_row(&self, current: ReaderFontFamily, theme: components::BrowserTheme, cx: &mut Context<Self>) -> gpui::Div {
        let preferences = ReaderSettings::preferences(cx);
        let custom = preferences.custom_fonts_enabled;
        let custom_label = preferences.system_font_family.clone().unwrap_or_else(|| text!(common::custom).into());
        let mut buttons: Vec<_> = TYPEFACES
            .iter()
            .enumerate()
            .map(|(index, &(family, name, face))| {
                if let Some(face) = face {
                    components::ensure_bundled_font(face, cx);
                }
                let button = if family == ReaderFontFamily::Publisher {
                    components::reader_book_choice(("reader-typeface", index), !custom && family == current, theme)
                } else {
                    components::settings_choice_button(("reader-typeface", index), name, Some(components::reader_typeface_sample(face.map(Into::into)).into_any_element()), !custom && family == current, theme)
                };
                button.on_click(cx.listener(move |this, _, window, cx| this.set_reader_font_family(family, window, cx)))
            })
            .collect();
        if SYSTEM_FONT_PICKER {
            buttons.push(components::settings_choice_button("reader-custom-fonts", custom_label, None, custom, theme).on_click(cx.listener(|this, _, window, cx| {
                this.document.epub().font_picker.update(cx, |picker, cx| picker.show(window, cx));
            })));
        }
        components::settings_field(if self.document.epub().cjk_sample.is_some() { text!(reader::latin_typeface) } else { text!(reader::typeface) }, SettingsControlWidth::Full, theme)
            .child(components::settings_choices("reader-typeface", buttons, theme))
    }
    pub(crate) fn cjk_typeface_row(&self, theme: components::BrowserTheme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let preferences = ReaderSettings::preferences(cx).clone();
        let cjk = self.document.epub().cjk_sample?;
        components::ensure_text_fonts(cjk, cx);
        let sample = || div().flex_none().flex().items_center().whitespace_nowrap().text_size(rems(1.25)).font_family(components::CJK_FONT_FAMILY).child(cjk);
        let system_family = preferences.saved_cjk_font_family().map(str::to_owned);
        let custom_sample = sample().when_some(system_family.clone().filter(|family| cx.text_system().font_id(&font(family.clone())).is_ok()), |sample, family| sample.font_family(family));
        let has_custom = system_family.is_some();
        let custom_label = system_family.unwrap_or_else(|| text!(common::custom).into());
        let mut buttons = vec![components::reader_book_choice("reader-cjk-publisher", preferences.cjk_font_choice == CjkFontChoice::Publisher, theme).on_click(cx.listener(|this, _, window, cx| {
            ReaderSettings::update(cx, |preferences| preferences.cjk_font_choice = CjkFontChoice::Publisher);
            this.document.epub().font_picker.update(cx, |picker, cx| picker.hide(window, cx));
        }))];
        if SYSTEM_FONT_PICKER {
            buttons.push(
                components::settings_choice_button("reader-cjk-system", custom_label, Some(custom_sample.into_any_element()), preferences.cjk_font_choice == CjkFontChoice::Custom, theme)
                    .track_focus(self.document.epub().font_picker.read(cx).cjk_focus())
                    .on_click(cx.listener(|this, _, window, cx| this.document.epub().font_picker.update(cx, |picker, cx| picker.activate_cjk(window, cx)))),
            );
        }
        Some(
            components::settings_field(text!(reader::cjk_typeface), SettingsControlWidth::Full, theme).child(components::settings_choices("reader-cjk-typeface", buttons, theme)).when(
                SYSTEM_FONT_PICKER && has_custom && preferences.cjk_font_choice == CjkFontChoice::Custom,
                |row| {
                    row.child(
                        components::action_button("reader-cjk-change-font", text!(reader::change_font)).on_click(cx.listener(|this, _, window, cx| this.document.epub().font_picker.update(cx, |picker, cx| picker.show_cjk(window, cx)))),
                    )
                },
            ),
        )
    }
}

fn spacing_override_settings(theme: components::BrowserTheme, cx: &App) -> [Div; 2] {
    let current = ReaderSettings::preferences(cx);
    [
        (
            LINE_HEIGHT,
            current.synchronized.override_line_height(),
            ReaderPreferencePatch::OverrideLineHeight(false),
            [text!(reader::line_spacing), text!(reader::custom_line_spacing), text!(reader::decrease_line_spacing), text!(reader::increase_line_spacing)],
            ["reader-line-spacing-mode", "reader-line-spacing-book", "reader-line-spacing-custom", "reader-line-height-decrease", "reader-line-height-increase"],
        ),
        (
            PARAGRAPH_SPACING,
            current.synchronized.override_paragraph_spacing(),
            ReaderPreferencePatch::OverrideParagraphSpacing(false),
            [text!(reader::paragraph_spacing), text!(reader::custom_paragraph_spacing), text!(reader::decrease_paragraph_spacing), text!(reader::increase_paragraph_spacing)],
            ["reader-paragraph-spacing-mode", "reader-paragraph-spacing-book", "reader-paragraph-spacing-custom", "reader-paragraph-spacing-decrease", "reader-paragraph-spacing-increase"],
        ),
    ]
    .map(|(setting, selected, reset, labels, ids)| {
        let [label, custom_label, decrease_tip, increase_tip] = labels;
        let [mode_id, book_id, custom_id, decrease_id, increase_id] = ids;
        let book = components::reader_book_choice(book_id, !selected, theme).on_click(move |_, _, cx| ReaderSettings::apply(cx, reset));
        let choices = components::settings_choices(mode_id, [book], theme);
        let stepper = setting.stepper([decrease_id, increase_id], [Some(decrease_tip.into()), Some(increase_tip.into())], selected, theme, cx);
        let stepper = setting.selectable_stepper(stepper, custom_id, selected, theme).debug_selector(move || custom_id.into()).aria_label(custom_label);
        components::settings_field(label, SettingsControlWidth::Full, theme).child(components::settings_custom_control(choices, stepper))
    })
}

fn first_line_indent_settings(theme: components::BrowserTheme, cx: &App) -> Div {
    let current_mode = ReaderSettings::preferences(cx).synchronized.first_line_indent();
    let buttons = [ReaderFirstLineIndent::Book, ReaderFirstLineIndent::Off].into_iter().enumerate().map(|(index, mode)| {
        let selected = current_mode == mode;
        let button = if mode == ReaderFirstLineIndent::Book {
            components::reader_book_choice(("reader-first-line-indent-mode", index), selected, theme)
        } else {
            components::settings_choice_button(("reader-first-line-indent-mode", index), mode.label(), None, selected, theme)
        };
        button.on_click(move |_, _, cx| ReaderSettings::apply(cx, ReaderPreferencePatch::FirstLineIndent(mode)))
    });
    let modes = components::settings_choices("reader-first-line-indent-mode", buttons, theme);
    let stepper = FIRST_LINE_INDENT.stepper(
        ["reader-first-line-indent-decrease", "reader-first-line-indent-increase"],
        [Some(text!(reader::decrease_first_line_indentation).into()), Some(text!(reader::increase_first_line_indentation).into())],
        current_mode == ReaderFirstLineIndent::Custom,
        theme,
        cx,
    );
    let stepper = FIRST_LINE_INDENT.selectable_stepper(stepper, ("reader-first-line-indent-mode", 2usize), current_mode == ReaderFirstLineIndent::Custom, theme).aria_label(text!(reader::custom_first_line_indentation));
    components::settings_field(text!(reader::first_line_indentation), SettingsControlWidth::Full, theme).child(components::settings_custom_control(modes, stepper))
}

/// A labelled segmented row with a preview for each choice. A stored value
/// that matches no choice, such as one kept from an older version, simply
/// selects none until a choice is selected.
fn choice_row<T: Copy + PartialEq + 'static>(id: &'static str, label: &'static str, steps: &Steps<T>, current: T, theme: components::BrowserTheme, choose: fn(T, &mut App)) -> Div {
    components::settings_choice_field(id, label, steps.iter().map(|&(value, name, picture)| (value, name, Some(picture), value == current)), move |value, _, cx| choose(value, cx), theme)
}

pub(crate) fn set_line_width_range(range: (f64, f64), cx: &mut App) {
    let minimum = range.0.clamp(LINE_WIDTH_CH_MIN, LINE_WIDTH_CH_MAX);
    let maximum = range.1.clamp(minimum, LINE_WIDTH_CH_MAX);
    ReaderSettings::update(cx, |preferences| {
        preferences.apply_preference(ReaderPreferencePatch::MinLineWidthCh(minimum));
        preferences.apply_preference(ReaderPreferencePatch::MaxLineWidthCh(maximum));
    });
}
