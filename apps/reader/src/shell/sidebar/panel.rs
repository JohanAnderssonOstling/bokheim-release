//! One controller for hierarchical reader sidebars.

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Div, Entity, EventEmitter, FocusHandle, KeyDownEvent, Modifiers, Render, SharedString, Subscription, WeakEntity, Window, div, list, px};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::scroll::{Scrollbar, ScrollbarAxis};
use ui_components as components;

use super::annotation_data::annotation_data;
use super::annotations::reader_annotation_card;
use super::model::{GroupId, RowKey, SidebarData, SidebarRow, SidebarState};
use super::search;
use crate::settings::ListTab;
use crate::shell::reader::ReaderView;

pub(crate) struct SidebarQueryChanged(pub(crate) String);

pub(crate) struct SidebarPanel {
    owner: WeakEntity<ReaderView>,
    tab: ListTab,
    input: Entity<InputState>,
    focus: FocusHandle,
    state: SidebarState,
    rows_dirty: bool,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<SidebarQueryChanged> for SidebarPanel {}

impl SidebarPanel {
    pub(crate) fn new(tab: ListTab, window: &mut Window, cx: &mut Context<ReaderView>) -> Entity<Self> {
        let owner = cx.entity();
        cx.new(|cx: &mut Context<Self>| {
            let input = tab.query_input(window, cx);
            let input_changes = cx.subscribe_in(&input, window, |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let query = input.read(cx).value();
                    this.rows_dirty |= this.state.set_filter(&query);
                    cx.emit(SidebarQueryChanged(query.to_string()));
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.focus(window, cx),
                _ => {}
            });
            let owner_changes = cx.observe(&owner, |this, _, cx| {
                this.rows_dirty = true;
                cx.notify();
            });
            Self { owner: owner.downgrade(), tab, input, focus: cx.focus_handle(), state: SidebarState::default(), rows_dirty: true, _subscriptions: [input_changes, owner_changes] }
        })
    }

    pub(crate) fn query(&self, cx: &App) -> SharedString {
        self.input.read(cx).value()
    }

    pub(crate) fn focus_query(&self, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// The query field for the sidebar header.
    pub(crate) fn render_query(&self, theme: components::BrowserTheme) -> Div {
        self.tab.render_query(&self.input, theme)
    }

    pub(crate) fn set_placeholder(&self, placeholder: &'static str, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |input, cx| input.set_placeholder(placeholder, window, cx));
    }

    pub(crate) fn clear_filter(&self, window: &mut Window, cx: &mut App) -> bool {
        components::clear_search_input(&self.input, window, cx)
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    pub(crate) fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state = SidebarState::default();
        self.rows_dirty = true;
        self.input.update(cx, |input, cx| input.set_value(String::new(), window, cx));
        cx.notify();
    }

    fn data<'a>(&self, reader: &'a ReaderView) -> SidebarData<'a> {
        match self.tab {
            ListTab::Contents => SidebarData::contents(reader.toc.active),
            ListTab::Notes | ListTab::Bookmarks => {
                let (annotations, selected) = reader.annotation_data(self.tab);
                annotation_data(reader.annotation_groups(annotations), annotations, self.tab, &self.state.filter, selected)
            }
            ListTab::Search => SidebarData::search(&reader.search.groups, reader.search.generation, reader.search.total, reader.search.current),
        }
    }

    fn activate(&mut self, key: RowKey, window: &mut Window, cx: &mut Context<Self>) {
        self.state.cursor = Some(key.clone());
        self.focus(window, cx);
        if let Some(owner) = self.owner.upgrade() {
            owner.update(cx, |reader, cx| {
                match key {
                    RowKey::Group(id) => {
                        if !reader.open_sidebar_group(id, cx) {
                            return;
                        }
                    }
                    RowKey::Annotation(id) => reader.activate_sidebar_annotation(&id, window, cx),
                    RowKey::SearchMatch { generation, index } if reader.search.contains(generation, index) => reader.open_search_result(index, cx),
                    RowKey::SearchMatch { .. } => return,
                }
                if components::uses_mobile_reader_controls(window) {
                    reader.hide_sidebar(window, cx);
                }
            });
        }
        cx.notify();
    }

    /// Also captures the header's query field, so arrows move the cursor from it.
    pub(crate) fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers != Modifiers::default() {
            return;
        }
        let key = event.keystroke.key.as_str();
        match key {
            "up" | "down" => {
                self.state.move_cursor(key == "down");
                self.focus(window, cx);
            }
            // Text editing and actions inside a card retain their own keys.
            _ if !self.focus.is_focused(window) => return,
            "left" | "right" | "space" => {
                let Some(SidebarRow::Group { id, expanded, has_children: true, .. }) = self.state.cursor_row() else { return };
                let expanded = match key {
                    "left" => false,
                    "right" => true,
                    _ => !*expanded,
                };
                self.rows_dirty |= self.state.set_expanded(*id, expanded);
            }
            "enter" => {
                let Some(key) = self.state.cursor_row().and_then(SidebarRow::key) else { return };
                self.activate(key, window, cx);
            }
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    fn render_row(&self, index: usize, target: &Entity<Self>, theme: components::BrowserTheme, window: &mut Window, cx: &App) -> AnyElement {
        let Some(owner) = self.owner.upgrade() else { return div().into_any_element() };
        let reader = owner.read(cx);
        let Some(row) = self.state.rows.get(index) else { return div().into_any_element() };
        let content = match row {
            SidebarRow::Group { id, title, depth, expanded, has_children } => {
                let (id, expanded) = (*id, *expanded);
                let row = components::ContentsRow { depth: *depth, has_children: *has_children, expanded, selected: matches!(id, GroupId::TocEntry(ordinal) if reader.toc.active == Some(ordinal)), ..Default::default() };
                let disclosure = components::contents_disclosure(("reader-sidebar-disclosure", index), row, theme).when(row.has_children, |disclosure| {
                    disclosure.on_click(window.listener_for(target, move |panel, _, window, cx| {
                        cx.stop_propagation();
                        panel.focus(window, cx);
                        panel.rows_dirty |= panel.state.set_expanded(id, !expanded);
                        cx.notify();
                    }))
                });
                components::contents_row(("reader-sidebar-group", index), row, Some(disclosure), title.clone(), true, theme).into_any_element()
            }
            SidebarRow::Card { index, depth, id, .. } => {
                let (annotations, selected) = reader.annotation_data(self.tab);
                let Some(annotation) = annotations.get(*index).filter(|annotation| annotation.id == id.as_str()) else { return div().into_any_element() };
                components::full_width_column(0.0).pl(components::contents_indent(*depth)).child(reader_annotation_card(&owner, *index, annotation, selected == Some(annotation.id.as_str()), &self.state.filter, theme)).into_any_element()
            }
            SidebarRow::SearchMatch { index, depth, generation } => {
                if !reader.search.contains(*generation, *index) {
                    return div().into_any_element();
                }
                let Some((excerpt, query, options)) = reader.search_excerpt(*index, cx) else { return div().into_any_element() };
                search::result_row(*index, *depth, excerpt, query, options, reader.search.current == Some(*index), theme).into_any_element()
            }
            SidebarRow::Heading(title) => components::reader_annotation_group_heading(title.clone(), theme).into_any_element(),
        };
        let Some(key) = row.key() else { return content };
        let focused = self.focus.is_focused(window) && self.state.cursor.as_ref() == Some(&key);
        components::full_width_column(0.0)
            .id(("reader-sidebar-row", index))
            .relative()
            .on_click(window.listener_for(target, move |panel, _, window, cx| panel.activate(key.clone(), window, cx)))
            .child(content)
            .when(focused, |row| row.child(components::focus_ring(false, theme)))
            .into_any_element()
    }
}

impl Render for SidebarPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.owner.upgrade() else { return div().into_any_element() };
        let reader = owner.read(cx);
        if self.rows_dirty {
            let data = self.data(reader);
            self.state.replace(&reader.toc.toc.entries, data);
            self.rows_dirty = false;
        }
        let theme = components::browser_theme(cx);
        let id = match self.tab {
            ListTab::Contents => "reader-toc-list",
            ListTab::Notes => "reader-annotation-list",
            ListTab::Bookmarks => "reader-bookmark-list",
            ListTab::Search => "reader-search-results",
        };
        let target = cx.entity().downgrade();
        // Layout must only read the panel to avoid a second mutable borrow.
        let rows = list(self.state.list.clone(), move |row, window, cx| {
            let Some(target) = target.upgrade() else { return div().into_any_element() };
            target.read(cx).render_row(row, &target, theme, window, cx)
        })
        .size_full()
        .pr(px(components::READER_SCROLLBAR_GUTTER_PX));
        let rows = components::reader_toc(theme)
            .id(id)
            .relative()
            .flex_1()
            .child(rows)
            // Restore height estimates after layout changes the list width.
            .child(components::list_resize_hints(self.state.list.clone(), px(80.0)))
            .child(Scrollbar::new(&self.state.list).axis(ScrollbarAxis::Vertical));
        let panel = components::full_size_column()
            .child(rows)
            .id("reader-hierarchy-panel")
            .key_context("ReaderHierarchyPanel")
            .track_focus(&self.focus)
            .tab_stop(true)
            .capture_key_down(cx.listener(Self::key_down));
        panel
            .on_key_down(cx.listener(|panel, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers != Modifiers::default() {
                    return;
                }
                let direction = match event.keystroke.key.as_str() {
                    "pageup" => -1.0,
                    "pagedown" => 1.0,
                    _ => return,
                };
                if panel.state.list.max_offset_for_scrollbar().y > px(0.0) {
                    panel.state.list.scroll_by(panel.state.list.viewport_bounds().size.height * direction);
                    window.refresh();
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .into_any_element()
    }
}
