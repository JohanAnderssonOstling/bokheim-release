use ui_text::text;

use std::rc::Rc;

use gpui::{App, ElementId, SharedString, Window};
use gpui_component::menu::PopupMenu;
use gpui_component::{Disableable, Icon, IconName};
use ui_components as components;
use ui_components::Button;

/// One command shared by book overlays, context menus and selection footers.
#[derive(Clone)]
pub(crate) struct SelectionAction {
    pub(crate) id: &'static str,
    pub(crate) kind: SelectionActionKind,
    label: &'static str,
    tooltip: Option<&'static str>,
    icon: Icon,
    disabled: bool,
    run: Rc<dyn Fn(&mut Window, &mut App)>,
}

/// Menu placement is independent of command identifiers and producer order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionActionKind {
    OpenWindow,
    Download,
    Other,
}

impl SelectionAction {
    pub(crate) fn is_disabled(&self) -> bool {
        self.disabled
    }

    pub(crate) fn run(&self, window: &mut Window, cx: &mut App) {
        if !self.disabled {
            (self.run)(window, cx);
        }
    }

    pub(crate) fn new(id: &'static str, label: &'static str, icon: impl Into<Icon>, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Self { id, kind: SelectionActionKind::Other, label, tooltip: None, icon: icon.into(), disabled: false, run: Rc::new(run) }
    }

    pub(crate) fn download(label: &'static str, icon: impl Into<Icon>, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Self { kind: SelectionActionKind::Download, ..Self::new("download", label, icon, run) }
    }

    pub(crate) fn new_window(run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        Self { kind: SelectionActionKind::OpenWindow, ..Self::new("new-window", text!(browse::open_in_new_window), IconName::ExternalLink, run) }
    }

    pub(crate) fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub(crate) fn with_label(mut self, label: &'static str) -> Self {
        self.label = label;
        self
    }

    /// Explains a short label on buttons; menus show the label alone.
    pub(crate) fn with_tooltip(mut self, tooltip: &'static str) -> Self {
        self.tooltip = Some(tooltip);
        self
    }

    /// `stacked` lays the icon above the label for one-row mobile commands.
    pub(crate) fn command_button(&self, id: impl Into<ElementId>, primary: bool, stacked: bool, theme: components::BrowserTheme) -> Button {
        let button = if primary {
            components::primary_button(id).label(self.label).icon(self.icon.clone())
        } else if stacked {
            components::book_overlay_stacked_command(id, self.label, self.icon.clone(), theme)
        } else {
            components::book_overlay_command(id, self.label, self.icon.clone(), theme)
        };
        let button = match self.tooltip {
            Some(tooltip) => button.tooltip(tooltip),
            None => button,
        };
        button.disabled(self.disabled)
    }

    pub(crate) fn button(&self, theme: components::BrowserTheme) -> Button {
        let run = self.run.clone();
        self.command_button(SharedString::from(format!("selection-{}", self.id)), false, false, theme).on_click(move |_, window, cx| run(window, cx))
    }

    pub(crate) fn menu_item(&self, menu: PopupMenu) -> PopupMenu {
        if self.disabled {
            return menu;
        }
        let run = self.run.clone();
        menu.item(components::menu_item(self.label, move |_, window, cx| run(window, cx)).icon(self.icon.clone()))
    }
}
