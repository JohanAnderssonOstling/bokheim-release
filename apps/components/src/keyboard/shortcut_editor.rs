//! The same shortcut controls embedded in the settings of their owning page.

use crate::ContentLayout;
use gpui_component::Selectable;
use ui_text::text;

use app_preferences::KeyboardShortcuts;
use gpui::prelude::*;
use gpui::{App, Context, FocusHandle, Focusable, IntoElement, Keystroke, Render, SharedString, Subscription, Window, div, rems};
use gpui_component::{Disableable, kbd::Kbd};

use crate::keyboard_settings::{keyboard_shortcut_overrides, save_keyboard_shortcuts};
use crate::{self as components, ShortcutPage, configured_shortcuts, shortcut_conflict, shortcut_settings};

pub struct KeyboardShortcutEditor {
    page: ShortcutPage,
    capturing: Option<&'static str>,
    saving: Option<KeyboardShortcuts>,
    warning: Option<SharedString>,
    focus: FocusHandle,
    rows: Vec<FocusHandle>,
    _capture: Subscription,
}

impl KeyboardShortcutEditor {
    pub fn new(page: ShortcutPage, cx: &mut Context<Self>) -> Self {
        let target = cx.weak_entity();
        let capture = cx.intercept_keystrokes(move |event, window, cx| {
            let Some(target) = target.upgrade() else { return };
            let editor = target.read(cx);
            if editor.capturing.is_none() || !editor.focus.contains_focused(window, cx) {
                return;
            }
            target.update(cx, |editor, cx| editor.capture_shortcut(&event.keystroke, cx));
            window.prevent_default();
            cx.stop_propagation();
        });
        Self { page, capturing: None, saving: None, warning: None, focus: cx.focus_handle(), rows: Vec::new(), _capture: capture }
    }

    pub fn cancel_capture(&mut self, cx: &mut Context<Self>) {
        self.capturing = None;
        self.warning = None;
        cx.notify();
    }

    fn save(&mut self, shortcuts: KeyboardShortcuts, cx: &mut Context<Self>) {
        if self.saving.is_some() {
            return;
        }
        self.capturing = None;
        self.warning = None;
        self.saving = Some(shortcuts.clone());
        let saved = save_keyboard_shortcuts(shortcuts, cx);
        cx.spawn(async move |editor, cx| {
            let result = saved.await;
            let _ = editor.update_in(cx, |editor, window, cx| {
                editor.saving = None;
                if let Err(error) = result {
                    components::notify_error("shortcut-save", format!(text!(common::keyboard_shortcuts_were_not_saved), components::user_facing_error(&*error, "")), window, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn capture_shortcut(&mut self, key: &Keystroke, cx: &mut Context<Self>) {
        let Some(id) = self.capturing else { return };
        if key.key == "escape" && key.modifiers == gpui::Modifiers::default() {
            self.cancel_capture(cx);
            return;
        }
        if matches!(key.key.as_str(), "control" | "ctrl" | "alt" | "shift" | "super" | "cmd" | "command" | "meta" | "platform" | "fn" | "function") {
            return;
        }
        let shortcut = key.unparse();
        #[cfg(target_arch = "wasm32")]
        let shortcut = if key.modifiers.platform { format!("cmd-{shortcut}") } else { shortcut };
        let settings = shortcut_settings(cx);
        let mut overrides = keyboard_shortcut_overrides(cx);
        overrides.insert(id.to_owned(), Vec::new());
        if let Err(warning) = shortcut_conflict(&settings, &overrides, id, None, &shortcut) {
            self.warning = Some(warning.into());
            cx.notify();
            return;
        }
        overrides.insert(id.to_owned(), vec![shortcut]);
        self.save(overrides, cx);
    }
}

impl Focusable for KeyboardShortcutEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for KeyboardShortcutEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = components::browser_theme(cx);
        let settings: Vec<_> = shortcut_settings(cx).into_iter().filter(|setting| setting.page == self.page).collect();
        // Preview the submitted keys while saving, without dimming or moving
        // the whole form. A failed save falls back to the persisted bindings.
        let overrides = self.saving.clone().unwrap_or_else(|| keyboard_shortcut_overrides(cx));
        while self.rows.len() < settings.len() {
            self.rows.push(cx.focus_handle());
        }
        let restore = components::action_button(format!("restore-{}-shortcuts", self.page.label()), text!(common::restore_defaults))
            .min_w(rems(components::SHORTCUT_CONTROL_WIDTH_REM))
            .max_w_full()
            .disabled(!settings.iter().any(|setting| overrides.contains_key(setting.id)))
            .on_click(cx.listener(|editor, _, _, cx| {
                if editor.saving.is_some() {
                    return;
                }
                let mut overrides = keyboard_shortcut_overrides(cx);
                for setting in shortcut_settings(cx).iter().filter(|setting| setting.page == editor.page) {
                    overrides.remove(setting.id);
                }
                editor.save(overrides, cx);
            }));
        let mut group = div().w_full().min_w_0().column(0.0);
        for (row, setting) in settings.iter().enumerate() {
            let id = setting.id;
            let keys = configured_shortcuts(setting, &overrides);
            let recording = self.capturing == Some(id);
            let label = if recording {
                text!(common::press_shortcut).to_owned()
            } else {
                keys.first().map(|key| Keystroke::parse(key).map(|key| Kbd::format(&key)).unwrap_or_else(|_| key.clone())).unwrap_or_else(|| text!(common::not_assigned).into())
            };
            let capture_focus = self.rows[row].clone();
            let control = components::action_button(format!("{id}-shortcut"), label)
                .selected(recording)
                .min_w(rems(components::SHORTCUT_CONTROL_WIDTH_REM))
                .max_w_full()
                .tooltip(if self.saving.is_some() {
                    text!(common::saving_keyboard_shortcuts)
                } else if recording {
                    text!(common::press_a_shortcut_or_click_to_cancel)
                } else {
                    text!(common::click_to_change_shortcut)
                })
                .on_click(cx.listener(move |editor, _, window, cx| {
                    if editor.saving.is_some() {
                        return;
                    }
                    editor.capturing = if editor.capturing == Some(id) { None } else { Some(id) };
                    editor.warning = None;
                    capture_focus.focus(window, cx);
                    cx.notify();
                }));
            let mut content = components::browser_settings_compact_row(setting.label, control, theme);
            if recording {
                content = content.children(self.warning.clone().map(|warning| components::browser_settings_group_error(warning, theme)));
            }
            group = group.child(div().w_full().relative().track_focus(&self.rows[row]).child(content));
        }
        components::settings_fieldset_with_actions(text!(settings::keyboard_shortcuts), restore, theme)
            .key_context("ShortcutSettings")
            .track_focus(&self.focus)
            .when(self.capturing.is_none(), |content| content.children(self.warning.clone().map(|warning| components::browser_settings_group_error(warning, theme))))
            .child(group)
    }
}
