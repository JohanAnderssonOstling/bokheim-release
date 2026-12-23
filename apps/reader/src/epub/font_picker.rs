use gpui::{AppContext, Context, Entity, FocusHandle, TextSystem, Window};
use html_view_gpui::is_private_font_family;
use ui_components as components;

use crate::settings::{ReaderFontRole, ReaderSettings};

pub(crate) struct FontPicker {
    picker: Entity<components::FontPicker>,
    active_role: Option<ReaderFontRole>,
    cjk_focus: FocusHandle,
}

fn book_font_filter(_: &TextSystem, family: &str) -> bool {
    !is_private_font_family(family) && family != components::CJK_FONT_FAMILY
}

fn font_supports_cjk(text_system: &TextSystem, family: &str) -> bool {
    if family.starts_with('.') || is_private_font_family(family) || family == components::CJK_FONT_FAMILY {
        return false;
    }
    text_system.font_supports_any_text(&gpui::font(family.to_owned()), &["漢字中文", "汉字中文", "あいうえ", "アイウエ", "한글한국"])
}

impl FontPicker {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let picker = cx.new(|cx| components::FontPicker::new(window, cx));
        cx.subscribe(&picker, |this, _, event, cx| match event {
            components::FontPickerEvent::Selected(family) => this.choose(family.clone(), cx),
            components::FontPickerEvent::Dismissed => {
                this.active_role = None;
                cx.notify();
            }
        })
        .detach();
        Self { picker, active_role: None, cjk_focus: cx.focus_handle().tab_stop(true) }
    }

    pub(super) fn cjk_focus(&self) -> &FocusHandle {
        &self.cjk_focus
    }

    pub(super) fn activate_cjk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(family) = ReaderSettings::preferences(cx).saved_cjk_font_family().map(str::to_owned) {
            self.hide(window, cx);
            ReaderSettings::update(cx, |preferences| preferences.set_custom_font_family(ReaderFontRole::Cjk, family));
        } else {
            self.show_cjk(window, cx);
        }
    }

    pub(super) fn show_cjk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_role(ReaderFontRole::Cjk, window, cx);
    }

    pub(super) fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select_role(ReaderFontRole::Book, window, cx);
    }

    fn select_role(&mut self, role: ReaderFontRole, window: &mut Window, cx: &mut Context<Self>) {
        self.active_role = Some(role);
        let selected = ReaderSettings::preferences(cx).custom_font_family(role).map(str::to_owned);
        let filter = if role == ReaderFontRole::Cjk { font_supports_cjk } else { book_font_filter };
        self.picker.update(cx, |picker, cx| picker.show(selected, filter, window, cx));
        cx.notify();
    }

    fn choose(&mut self, family: String, cx: &mut Context<Self>) {
        let Some(role) = self.active_role else { return };
        ReaderSettings::update(cx, |preferences| preferences.set_custom_font_family(role, family));
        cx.notify();
    }
}

impl FontPicker {
    pub(super) fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_role = None;
        self.picker.update(cx, |picker, cx| picker.hide(window, cx));
        cx.notify();
    }
}
