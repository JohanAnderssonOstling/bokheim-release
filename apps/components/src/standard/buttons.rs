use crate::{normal_button, primary_button, content_button};
use crate::{BrowserTheme, Button};
use gpui::prelude::*;
use gpui::{ElementId, SharedString, rems};
use gpui_component::{Disableable, Icon, IconName, Sizable, Size};

use crate::topbar_action_height_rem;

/// Equal-width navigation tabs for settings and choice pickers.
pub fn tab_button(id: impl Into<ElementId>, label: impl Into<SharedString>, selected: bool, theme: BrowserTheme) -> Button {
    content_button(id).label(label).flex_1().border_b_2().border_color(if selected { theme.accent } else { theme.rule })
}

/// Standard labeled action. Variants and optional icons share the same geometry.
pub fn action_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    normal_button(id).label(label)
}

/// A borderless square icon action sized to the shared topbar controls.
pub fn icon_button(id: impl Into<ElementId>, label: impl Into<SharedString>, icon: impl Into<Icon>) -> Button {
    let label = label.into();
    let button = normal_button(id).icon(icon).size(rems(topbar_action_height_rem())).aria_label(label.clone()).tooltip(label);
    if cfg!(feature = "kobo") || crate::touch_ui() { button.with_size(Size::Large) } else { button }
}

/// Icon-only back navigation; callers provide the navigation action.
pub fn back_button(id: impl Into<ElementId>) -> Button {
    let label = ui_text::text!(common::back);
    icon_button(id, label, IconName::ArrowLeft).tooltip(crate::shortcut_tooltip(label, "escape"))
}

/// A standard icon button with a red trash icon.
pub fn delete_icon_button(id: impl Into<ElementId>, label: impl Into<SharedString>, theme: BrowserTheme) -> Button {
    icon_button(id, label, Icon::new(IconName::Delete).text_color(theme.danger))
}

/// A dialog's cancellation action with its Escape shortcut.
pub fn dialog_cancel_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    let label: SharedString = label.into();
    let tooltip = crate::shortcut_tooltip(label.clone(), "escape");
    action_button(id, label).tooltip(tooltip)
}

/// A dialog's primary action, paired with [`dialog_cancel_button`].
/// Pass a shortcut only when the dialog handles it outside the focused button.
pub fn dialog_confirm_button(id: impl Into<ElementId>, label: impl Into<SharedString>, shortcut: Option<&str>) -> Button {
    let label = label.into();
    let tooltip = shortcut.map(|shortcut| crate::shortcut_tooltip(label.clone(), shortcut));
    primary_button(id).label(label).when_some(tooltip, |button, tooltip| button.tooltip(tooltip))
}

/// A standard action that opens a link, with underline feedback.
pub fn link_button(id: impl Into<ElementId>, label: impl Into<SharedString>, disabled: bool) -> Button {
    action_button(id, label).hover(|style| style.underline()).disabled(disabled)
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_arch = "wasm32"))]
    mod password_tests {
        use gpui::{AppContext, Context, Entity, Focusable, IntoElement, KeyLocation, KeyUpEvent, Keystroke, Render, TestAppContext, VisualTestContext, Window};
        use gpui_component::input::{Input, InputState};

        struct PasswordFixture {
            input: Entity<InputState>,
        }

        impl Render for PasswordFixture {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                Input::new(&self.input).mask_toggle()
            }
        }

        fn draw(cx: &mut VisualTestContext) {
            cx.run_until_parked();
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }

        fn press(cx: &mut VisualTestContext, key: &str) {
            cx.simulate_keystrokes(key);
            cx.simulate_event(KeyUpEvent { keystroke: Keystroke::parse(key).unwrap(), key_location: KeyLocation::Standard });
            draw(cx);
        }

        #[gpui::test]
        fn password_reveal_is_keyboard_accessible_persistent_and_tracks_mask_resets(cx: &mut TestAppContext) {
            cx.update(gpui_component::init);
            let (root, cx) = cx.add_window_view(|window, cx| {
                let view = cx.new(|cx| {
                    let input = cx.new(|cx| InputState::new(window, cx).masked(true));
                    input.update(cx, |input, cx| input.set_value("example password", window, cx));
                    input.read(cx).focus_handle(cx).focus(window, cx);
                    PasswordFixture { input }
                });
                gpui_component::Root::new(view, window, cx)
            });
            let input = cx.update(|_, cx| {
                let view = root.read(cx).view().clone().downcast::<PasswordFixture>().ok().unwrap();
                view.read(cx).input.clone()
            });
            draw(cx);
            press(cx, "tab");
            press(cx, "enter");
            assert!(!input.read_with(cx, |input, _| input.is_masked()), "revealing survives key release and redraw");
            press(cx, "enter");
            assert!(input.read_with(cx, |input, _| input.is_masked()));
            press(cx, "enter");
            assert!(!input.read_with(cx, |input, _| input.is_masked()));
            // Account-flow completion re-masks the field without a window callback.
            input.update(cx, |input, cx| input.set_masked(true, cx));
            draw(cx);
            press(cx, "enter");
            input.read_with(cx, |input, _| {
                assert!(!input.is_masked(), "the button follows the input's actual mask after a reset");
                assert_eq!(input.value().as_str(), "example password");
            });
        }
    }
}
