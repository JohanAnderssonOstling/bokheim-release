//! Context actions shared by desktop menus, mobile selection toolbars, and object sheets.

use crate::shell::reader::ReaderView;
use gpui::prelude::*;
use gpui::{AnyElement, App, Bounds, Entity, Pixels, Point, Size, Window, anchored, deferred, div, point, px, size};
use gpui_component::Icon;
use gpui_component::menu::PopupMenu;
use html::export::TableExportFormat;
use ui_components as components;

pub(crate) fn selection_toolbar_bounds(selection: Bounds<Pixels>, toolbar_size: Size<Pixels>, window: &Window) -> Bounds<Pixels> {
    let safe = window.safe_viewport_bounds();
    let Size { width, height } = toolbar_size;
    let min_y = safe.top() + px(8.0);
    let max_y = (safe.bottom() - height - px(8.0)).max(min_y);
    let above = selection.top() - height - px(12.0);
    let below = selection.bottom() + px(40.0);
    let y = if above >= min_y { above } else { below }.clamp(min_y, max_y);
    let min_x = safe.left() + px(8.0);
    let x = (selection.center().x - width / 2.0).clamp(min_x, (safe.right() - width - px(8.0)).max(min_x));
    Bounds { origin: point(x, y), size: size(width, height) }
}

#[derive(Clone)]
pub(crate) enum ContextCommand {
    OpenLinkInNewWindow(String),
    CopySelectionPlainText,
    CopySelection,
    CopySelectionWithSource,
    AnnotateSelection,
    LookupSelection,
    TranslateSelection,
    CopyTable { position: Point<Pixels>, format: TableExportFormat },
    SaveImage(Point<Pixels>),
    OpenImage(Point<Pixels>),
    CopyImage(Point<Pixels>),
    CopyEquationLatex(Point<Pixels>),
}

pub(crate) struct ContextAction {
    pub(crate) label: &'static str,
    pub(crate) icon: &'static str,
    pub(crate) command: ContextCommand,
}

#[derive(Default)]
pub(crate) struct ContextActions {
    sections: Vec<Vec<ContextAction>>,
}

impl ContextActions {
    /// One row where each cell fits its label, plus the 1 px border on each side.
    pub(crate) fn toolbar_layout(&self, window: &Window, cx: &App) -> (Size<Pixels>, Vec<Pixels>) {
        let widths = self.sections.iter().flatten().map(|action| components::reader_selection_action_width(action.label, window, cx)).collect::<Vec<_>>();
        let width = widths.iter().fold(px(2.0), |total, width| total + *width);
        (size(width, components::reader_selection_action_height(window) + px(2.0)), widths)
    }

    pub(crate) fn toolbar(&self, bounds: Bounds<Pixels>, theme: components::BrowserTheme, target: &Entity<ReaderView>, window: &Window, cx: &App) -> AnyElement {
        let (_, widths) = self.toolbar_layout(window, cx);
        let cell_height = (bounds.size.height - px(2.0)).max(px(0.0));
        let mut toolbar = components::reader_selection_toolbar(bounds.size, theme);
        for (index, (action, width)) in self.sections.iter().flatten().zip(widths).enumerate() {
            let command = action.command.clone();
            toolbar = toolbar.child(components::reader_selection_action(("reader-selection-action", index), action.label, action.icon).w(width).h(cell_height).on_click(window.listener_for(target, move |reader, _, window, cx| {
                cx.stop_propagation();
                reader.run_context_action(command.clone(), window, cx);
            })));
        }
        deferred(anchored().position(bounds.origin).child(toolbar)).with_priority(if components::uses_mobile_reader_controls(window) { 3 } else { 1 }).into_any_element()
    }

    pub(crate) fn add_section(&mut self, actions: Vec<ContextAction>) {
        if !actions.is_empty() {
            self.sections.push(actions);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    pub(crate) fn popup(&self, mut menu: PopupMenu, target: &Entity<ReaderView>, window: &Window) -> PopupMenu {
        for (index, section) in self.sections.iter().enumerate() {
            if index > 0 {
                menu = menu.separator();
            }
            for action in section {
                let command = action.command.clone();
                menu = menu.item(components::menu_item(action.label, window.listener_for(target, move |reader, _, window, cx| reader.run_context_action(command.clone(), window, cx))).icon(Icon::empty().path(action.icon)));
            }
        }
        menu
    }

    pub(crate) fn sheet(&self, theme: components::BrowserTheme, target: &Entity<ReaderView>, window: &Window) -> AnyElement {
        let mut rows = div().id("reader-context-sheet-rows").flex_1().min_h_0().overflow_y_scroll();
        for (section_index, section) in self.sections.iter().enumerate() {
            if section_index > 0 {
                rows = rows.child(components::bottom_sheet_divider(theme));
            }
            for (action_index, action) in section.iter().enumerate() {
                let command = action.command.clone();
                let label = components::row(12.0).child(Icon::empty().path(action.icon).size(px(20.0))).child(div().flex_1().min_w_0().child(action.label));
                rows = rows.child(components::choice_row_button(("reader-context-action", section_index * 10 + action_index), label, false, theme).on_click(window.listener_for(target, move |reader, _, window, cx| {
                    cx.stop_propagation();
                    reader.run_context_action(command.clone(), window, cx);
                })));
            }
        }
        components::bottom_sheet_overlay()
            .child(components::modal_scrim("reader-context-sheet-scrim", theme).on_click(window.listener_for(target, |reader, _, _, cx| reader.dismiss_context_actions(cx))))
            .child(components::bottom_sheet_surface(theme).id("reader-context-sheet").child(rows))
            .into_any_element()
    }
}
