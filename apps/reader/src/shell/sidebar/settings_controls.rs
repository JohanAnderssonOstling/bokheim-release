//! Shared settings controls, independent of keyboard navigation.

use crate::settings::{ReaderPreferences, ReaderSettings};
use app_preferences::{READER_SPACING_MAX, READER_SPACING_MIN, ReaderPreferencePatch};
use gpui::{App, Context, Div, ElementId, SharedString, Stateful, Window, div, prelude::*};
use gpui_component::Selectable;
use ui_components as components;
use ui_components::SettingsControlWidth;
use ui_text::text;

pub(crate) const DESKTOP_FULLSCREEN: bool = cfg!(all(not(feature = "mobile"), any(target_os = "linux", target_os = "macos", target_os = "windows")));

/// A format's stored value and control identity; rendering and saving are shared.
#[derive(Clone, Copy)]
pub(crate) struct SpacingSetting {
    pub label: &'static str,
    pub ids: [&'static str; 2],
    pub read: fn(&ReaderPreferences) -> f32,
    pub patch: fn(f32) -> ReaderPreferencePatch,
}

/// Numeric preference rules shared by spacing and typography controls.
#[derive(Clone, Copy)]
pub(crate) struct NumericSetting {
    pub read: fn(&ReaderPreferences) -> f32,
    pub patch: fn(f32) -> ReaderPreferencePatch,
    pub limits: [f32; 2],
    pub step: f32,
    pub rounding: f32,
    pub activate: Option<ReaderPreferencePatch>,
    pub format: fn(f32) -> String,
}

impl NumericSetting {
    pub(crate) fn set(self, value: f32, cx: &mut App) -> bool {
        ReaderSettings::update(cx, |preferences| {
            if let Some(patch) = self.activate {
                preferences.apply_preference(patch);
            }
            preferences.apply_preference((self.patch)(value.clamp(self.limits[0], self.limits[1])));
        })
    }

    pub(crate) fn adjust(self, delta: f32, cx: &mut App) -> bool {
        let value = (self.read)(ReaderSettings::preferences(cx)) + delta;
        let value = if self.rounding > 0.0 { (value * self.rounding).round() / self.rounding } else { value };
        self.set(value, cx)
    }

    pub(crate) fn field(self, label: &'static str, ids: [&'static str; 2], tooltips: [Option<SharedString>; 2], theme: components::BrowserTheme, cx: &App) -> Div {
        components::settings_field(label, SettingsControlWidth::Full, theme).child(self.stepper(ids, tooltips, false, theme, cx))
    }

    pub(crate) fn stepper(self, ids: [&'static str; 2], tooltips: [Option<SharedString>; 2], selected: bool, theme: components::BrowserTheme, cx: &App) -> Div {
        let filled = selected && !cfg!(feature = "kobo");
        let value = div().text_color(if filled { theme.accent_text } else { theme.text_muted }).child((self.format)((self.read)(ReaderSettings::preferences(cx))));
        let [decrease, increase] = self.buttons(ids, tooltips, cx);
        components::settings_stepper(decrease.selected(filled), value, increase.selected(filled), theme)
    }

    /// Activate the stored custom value without nudging it.
    pub(crate) fn selectable_stepper(self, stepper: Div, id: impl Into<ElementId>, selected: bool, theme: components::BrowserTheme) -> Stateful<Div> {
        components::settings_choice_surface(stepper, selected, theme)
            .id(id)
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .aria_selected(selected)
            .border_color(if selected { theme.accent } else { theme.rule })
            .focus_visible(move |style| style.border_color(if selected && !cfg!(feature = "kobo") { theme.accent_text } else { theme.accent }))
            .on_click(move |_, _, cx| {
                self.set((self.read)(ReaderSettings::preferences(cx)), cx);
            })
    }

    pub(crate) fn buttons(self, ids: [&'static str; 2], tooltips: [Option<SharedString>; 2], cx: &App) -> [components::Button; 2] {
        let value = (self.read)(ReaderSettings::preferences(cx));
        let [decrease_tip, increase_tip] = tooltips;
        [(ids[0], text!(reader::minus), -self.step, value <= self.limits[0], decrease_tip), (ids[1], "+", self.step, value >= self.limits[1], increase_tip)].map(|(id, label, delta, disabled, tooltip)| {
            components::settings_stepper_button(id, label, disabled).debug_selector(move || id.into()).when_some(tooltip, |button, tooltip| button.tooltip(tooltip)).on_click(move |_, _, cx| {
                cx.stop_propagation();
                self.adjust(delta, cx);
            })
        })
    }
}

pub(crate) fn pixel_value(value: f32) -> String {
    format!("{value:.0}px")
}

pub(crate) fn spacing_rows(settings: [SpacingSetting; 3], theme: components::BrowserTheme, cx: &App) -> [Div; 3] {
    settings.map(|setting| {
        let number = NumericSetting { read: setting.read, patch: setting.patch, limits: [READER_SPACING_MIN, READER_SPACING_MAX], step: 8.0, rounding: 0.0, activate: None, format: pixel_value };
        number.field(setting.label, setting.ids, [None, None], theme, cx)
    })
}

pub(crate) fn body(window: &Window, theme: components::BrowserTheme, cx: &App) -> components::scroll::Scrollable<Div> {
    components::reader_settings_tab_body(theme, window).when(!cfg!(feature = "kobo"), |body| {
        let selected = cx.try_global::<components::theme::SelectedPalette>().map(|selection| (selection.0, selection.1));
        let picker = components::theme_picker("reader-theme", selected, |tint, appearance, _, cx| components::theme::select_palette(tint, appearance, cx));
        body.child(components::settings_section(theme).child(components::settings_field(text!(reader::theme), SettingsControlWidth::Full, theme).child(picker)))
    })
}

pub(crate) fn observe_fullscreen<C: 'static>(window: &mut Window, cx: &mut Context<C>) {
    if DESKTOP_FULLSCREEN {
        let mut fullscreen = window.is_fullscreen();
        // Fullscreen changes can also come from the window manager.
        cx.observe_window_bounds(window, move |_, window, cx| {
            let current = window.is_fullscreen();
            if current != fullscreen {
                fullscreen = current;
                cx.notify();
            }
        })
        .detach();
    }
}
