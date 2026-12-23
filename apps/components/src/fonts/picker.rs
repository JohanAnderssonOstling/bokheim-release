//! Searchable font selection shared by interface and book settings.
use super::{FontCatalog, SystemFontFamilies};
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, EventEmitter, Focusable, Render, SharedString, SystemFontsLoading, Task, TextSystem, WeakEntity, Window, div, point, px};
use gpui_component::WindowExt;
use gpui_component::dialog::CancelDialog;
use gpui_component::list::{List, ListDelegate, ListEvent, ListItem, ListState};
use gpui_component::{IndexPath, VirtualListScrollHandle};
use ui_text::text;

pub enum FontPickerEvent {
    Selected(String),
    Dismissed,
}

pub struct FontPicker {
    catalog: FontCatalog,
    list: Entity<ListState<FontList>>,
    scroll: VirtualListScrollHandle,
    task: Option<Task<()>>,
    filter: fn(&TextSystem, &str) -> bool,
    selected: Option<String>,
    open: bool,
}

impl EventEmitter<FontPickerEvent> for FontPicker {}

impl FontPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let owner = cx.weak_entity();
        let list = cx.new(|cx| ListState::new(FontList { owner }, window, cx).searchable(true).keyboard_navigation(false));
        let scroll = list.read(cx).scroll_handle().clone();
        cx.observe_in(&list, window, |_, _, _, cx| cx.notify()).detach();
        cx.subscribe(&list, |picker, _, event: &ListEvent, cx| {
            if let ListEvent::Confirm(ix) = event
                && let Some(family) = picker.catalog.filtered.get(ix.row).map(|&index| picker.catalog.families[index].clone())
            {
                picker.selected = Some(family.clone());
                cx.emit(FontPickerEvent::Selected(family));
                cx.notify();
            }
        })
        .detach();
        cx.observe_global::<SystemFontFamilies>(|this, cx| {
            if this.catalog.waiting_for_registration && cx.try_global::<SystemFontsLoading>().is_none_or(|loading| loading.0.is_closed()) {
                this.catalog.waiting_for_registration = false;
                this.catalog.loading = false;
                this.load(cx);
            }
        })
        .detach();
        Self { list, catalog: FontCatalog::default(), scroll, task: None, filter: |_, _| true, selected: None, open: false }
    }

    pub fn catalog(&self) -> &FontCatalog {
        &self.catalog
    }
    pub fn scroll(&self) -> &VirtualListScrollHandle {
        &self.scroll
    }
    pub fn query(&self, cx: &App) -> SharedString {
        self.list.read(cx).query_input().read(cx).value()
    }
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_selected(&mut self, selected: Option<String>, cx: &mut Context<Self>) {
        if self.selected != selected {
            self.selected = selected;
            cx.notify();
        }
    }

    pub fn show(&mut self, selected: Option<String>, filter: fn(&TextSystem, &str) -> bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open {
            let picker = cx.entity();
            window.open_dialog(cx, move |dialog, window, _| {
                let picker = picker.clone();
                let close = picker.clone();
                let viewport = window.input_viewport().size;
                let width = (viewport.width - px(crate::SPACE_MD * 2.0)).max(px(1.0)).min(window.rem_size() * 40.0);
                let height = ((viewport.height - px(crate::SPACE_MD * 2.0)) * 0.9).max(px(1.0)).min(px(720.0));
                dialog
                    .w(width)
                    .h(height)
                    .p_0()
                    .gap_0()
                    .close_button(false)
                    .on_ok(|_, _, _| false)
                    .on_close(move |_, _, cx| {
                        close.update(cx, |picker, cx| {
                            picker.reset(cx);
                            cx.emit(FontPickerEvent::Dismissed);
                        })
                    })
                    .child(picker)
            });
        }
        if self.open && !std::ptr::fn_addr_eq(self.filter, filter) {
            self.task = None;
            self.catalog = FontCatalog::default();
        }
        self.open = true;
        self.selected = selected;
        self.filter = filter;
        self.list.update(cx, |list, cx| list.set_query("", window, cx));
        self.filter_font_catalog(cx);
        self.load(cx);
        self.list.read(cx).query_input().read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            window.close_dialog(cx);
            self.reset(cx);
        }
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.task = None;
        self.catalog = FontCatalog::default();
        cx.notify();
    }

    fn filter_font_catalog(&mut self, cx: &mut Context<Self>) {
        self.catalog.filter(&self.query(cx));
        self.scroll.base_handle().set_offset(point(px(0.0), px(0.0)));
        let list = self.list.clone();
        let selected = self.catalog.filtered.iter().position(|&index| self.selected.as_deref() == Some(self.catalog.families[index].as_str()));
        let first = selected.map(IndexPath::new).or_else(|| (!self.catalog.filtered.is_empty()).then_some(IndexPath::default()));
        cx.with_window(cx.entity_id(), |window, cx| list.update(cx, |list, cx| list.set_selected_index(first, window, cx)));
    }

    pub fn install_font_catalog(&mut self, families: Vec<String>, cx: &mut Context<Self>) {
        self.catalog.replace(families);
        self.filter_font_catalog(cx);
        cx.notify();
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.catalog.loaded || self.catalog.loading {
            return;
        }
        // Register previews lazily; constructing the picker does not enumerate fonts.
        if let Err(error) = super::register_picker_fonts(cx) {
            log::error!("failed to install font picker previews: {error}");
        }
        self.catalog.loading = true;
        self.catalog.text_system = Some(cx.text_system().clone());
        let cached = cx.try_global::<SystemFontFamilies>().map(|fonts| fonts.0.clone());
        if cx.try_global::<SystemFontsLoading>().is_some_and(|loading| !loading.0.is_closed()) {
            self.catalog.waiting_for_registration = true;
            return;
        }
        let select = self.filter;
        let text_system = cx.text_system().clone();
        let fonts = cx.background_executor().spawn(async move { cached.unwrap_or_else(|| text_system.font_family_names()).into_iter().filter(|family| select(&text_system, family)).collect::<Vec<_>>() });
        self.task = Some(cx.spawn(async move |owner, cx| {
            let selected = fonts.await;
            let _ = owner.update(cx, |owner, cx| owner.install_font_catalog(selected, cx));
        }));
    }

    fn panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = crate::browser_theme(cx);
        let unavailable = self.catalog.loaded && self.selected.as_ref().is_some_and(|family| !self.catalog.families.contains(family));
        div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .p(px(crate::SPACE_MD))
            .flex()
            .flex_col()
            .gap(px(crate::SPACE_SM))
            .id("font-picker-panel")
            .debug_selector(|| "font-picker-panel".into())
            .when(unavailable, |panel| panel.child(div().debug_selector(|| "font-picker-unavailable".into()).text_color(theme.text_muted).child(text!(common::saved_font_unavailable_on_this_device))))
            .child(
                div().id("font-picker-list").debug_selector(|| "font-picker-list".into()).flex_1().min_h_0().on_scroll_wheel(|_, _, cx| cx.stop_propagation()).child(
                    List::new(&self.list)
                        .search_placeholder(text!(common::search_fonts))
                        .search_suffix(move |_, cx| crate::dialog_close_button("font-picker-close", crate::browser_theme(cx)).on_click(|_, window, cx| window.dispatch_action(Box::new(CancelDialog), cx)).into_any_element()),
                ),
            )
            .into_any_element()
    }
}

impl Render for FontPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.panel(cx)
    }
}

/// The picker retains font discovery; the native list owns navigation and scrolling.
struct FontList {
    owner: WeakEntity<FontPicker>,
}

impl ListDelegate for FontList {
    type Item = ListItem;

    fn items_count(&self, _: usize, cx: &App) -> usize {
        self.owner.upgrade().map_or(0, |owner| owner.read(cx).catalog.filtered.len())
    }
    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<Self::Item> {
        let owner = self.owner.upgrade()?;
        let picker = owner.read(cx);
        let family = picker.catalog.families.get(*picker.catalog.filtered.get(ix.row)?)?.clone();
        let checked = picker.selected.as_deref() == Some(family.as_str());
        let theme = crate::browser_theme(cx);
        // Some script fonts cannot display the Latin letters in their own names.
        let supports_name = cx.text_system().font_supports_any_text(&gpui::font(family.clone()), &[family.as_str()]);
        let sample = crate::single_line(family.clone()).when(supports_name, |label| label.font_family(family));
        let row = crate::choice_row_button(("font-picker-row", ix.row), sample, checked, theme).tab_stop(false).debug_selector(move || format!("font-picker-row-{}", ix.row));
        Some(ListItem::new(("font-entry", ix.row)).selection_highlight(false).p_0().child(row))
    }
    fn perform_search(&mut self, query: &str, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
        let _ = self.owner.update(cx, |picker, cx| {
            picker.catalog.filter(query);
            cx.notify();
        });
        Task::ready(())
    }
    fn loading(&self, cx: &App) -> bool {
        self.owner.upgrade().is_some_and(|owner| owner.read(cx).catalog.loading)
    }
    fn render_loading(&mut self, _: &mut Window, cx: &mut Context<ListState<Self>>) -> impl IntoElement {
        div().flex_1().min_h_0().text_color(crate::browser_theme(cx).text_muted).child(text!(common::loading_fonts))
    }
    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<ListState<Self>>) -> impl IntoElement {
        div().flex_1().min_h_0().text_color(crate::browser_theme(cx).text_muted).child(text!(common::no_matching_fonts))
    }
}
