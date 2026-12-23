//! Common reader page assembly and action routing.

use book_model::page_progress;
use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, Div, Stateful, Window};
#[cfg(all(not(feature = "mobile"), any(target_family = "wasm", target_os = "linux", target_os = "macos", target_os = "windows")))]
use gpui::{MouseButton, NavigationDirection};
use gpui_component::menu::{ContextMenuExt, OpenContextMenu};
use gpui_component::Theme;
use ui_components as components;

use super::{chrome, screenshot::Screenshot};
use crate::settings::{ListTab, ReaderSettings, SidebarTab};
use crate::shell::input;
use crate::shell::reader::{Document, ReaderView};
use crate::{
    CloseSearch, DecreaseScale, FocusReaderSearch, IncreaseScale, NavigateBack, NavigateForward, NextLine, NextPage, OpenReaderSettings, PreviousLine, PreviousPage, ReturnToLibrary, RevealReaderChrome, ToggleFullscreen, ToggleNotes,
    ToggleSearch, ToggleSidebar, ToggleToc,
};

pub(crate) struct DocumentFrame {
    pub(crate) document: Stateful<Div>,
    pub(crate) chapter: String,
    pub(crate) progress_fraction: f32,
    /// Shown instead of the percentage by page-based documents, e.g. `10/200`.
    pub(crate) page_label: Option<String>,
}

impl DocumentFrame {
    pub(crate) fn for_pages(document: Stateful<Div>, chapter: String, visible_pages: Option<(usize, usize)>, count: usize) -> Self {
        let percent = visible_pages.map_or(0.0, |(_, last)| page_progress(last, count));
        let page_label = Some(format!("{}/{count}", visible_pages.map_or(0, |(_, last)| last + 1)));
        Self { document, chapter, progress_fraction: percent / 100.0, page_label }
    }
}

impl ReaderView {
    pub(crate) fn render_pdf_document(&mut self, sidebar_visible: bool, theme: components::BrowserTheme, window: &mut Window, cx: &mut Context<Self>) -> DocumentFrame {
        let preferences = ReaderSettings::preferences(cx);
        let page_gap = preferences.synchronized.pdf_page_gap_px();
        let ruler_style = preferences.pdf_reading_ruler;
        let ruler_lines = preferences.pdf_reading_ruler_lines;
        let (horizontal_margin, vertical_margin) = chrome::fixed_page_margins(preferences.synchronized.pdf_horizontal_margin_px(), preferences.synchronized.pdf_vertical_margin_px(), sidebar_visible, window, cx);
        let selection_handles_visible = self.dictionary.is_none() && self.annotations.selected.is_none() && !sidebar_visible;
        self.document.pdf().update(cx, |pdf, cx| {
            pdf.set_selection_handles_visible(selection_handles_visible, cx);
            pdf.set_reading_ruler(ruler_style, ruler_lines, theme.accent, cx);
            pdf.set_page_gap(page_gap, cx);
        });
        let (visible_pages, page_count) = {
            let pdf = self.document.pdf().read(cx);
            (pdf.visible_page_range(), pdf.page_count())
        };
        let section_title = self.toc.active_title().unwrap_or(&self.title).to_owned();
        let document = components::reader_content()
            .id("pdf-reader-document")
            .child(self.document.pdf().clone())
            .px(horizontal_margin)
            .py(vertical_margin)
            .bg(theme.page_bg)
            .on_click(cx.listener(|reader, event, window, cx| {
                if chrome::is_page_tap(event) {
                    reader.dismiss_context_actions(cx);
                    reader.handle_document_tap(event.position(), None, window, cx);
                }
            }))
            .on_aux_click(cx.listener(|reader, event: &ClickEvent, window, cx| {
                if event.is_secondary() && components::uses_mobile_reader_controls(window) {
                    reader.open_selection_context_sheet(cx);
                }
            }))
            .on_long_press(cx.listener(|reader, _, _, cx| {
                reader.open_selection_context_sheet(cx);
                cx.stop_propagation();
            }));
        let document = if components::uses_mobile_reader_controls(window) {
            document.on_action(cx.listener(|reader, _: &OpenContextMenu, _, cx| reader.open_selection_context_sheet(cx))).into_any_element()
        } else {
            let context_target = cx.entity();
            document.context_menu(move |menu, window, cx| context_target.read(cx).selection_context_actions(false, cx).popup(menu, &context_target, window)).into_any_element()
        };
        let body = components::reader_document_body().id("pdf-reader-document-surface").child(document);
        DocumentFrame::for_pages(body, section_title, visible_pages, page_count)
    }

    pub(crate) fn render_page(&self, document: DocumentFrame, dock: Option<AnyElement>, sidebar: Option<AnyElement>, theme: components::BrowserTheme, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let chrome_visible = self.controls.chrome_visible;
        let active_tab = sidebar.as_ref().map(|_| self.sidebar_tab());
        self.controls.sync_system_bars(cx);
        let DocumentFrame { document, chapter, progress_fraction, page_label } = document;
        let document = document.into_any_element();
        let window_title = components::reader_window_title(&self.title, &chapter);
        let cached_title = window.use_keyed_state("reader-window-title", cx, |_, _| String::new());
        if cached_title.read(cx) != &window_title {
            window.set_window_title(&window_title);
            cached_title.update(cx, |cached, _| *cached = window_title);
        }
        let mobile = components::uses_mobile_reader_controls(window);
        let document = if window.supports_region_capture() || crate::windows::native_windows_available() {
            components::reader_document_body()
                .id("reader-screenshot-document")
                .debug_selector(|| "reader-screenshot-document".into())
                .when(matches!(self.screenshot, Screenshot::Dragging(_)), |document| document.cursor(gpui::CursorStyle::Crosshair))
                // Register capture listeners before the document's listeners, including
                // on the first frame before a drag has caused any redraw.
                .child(input::document_pointer_input(cx))
                .child(document)
                .children(self.screenshot.overlay(window.mouse_position(), theme))
                .into_any_element()
        } else {
            document
        };
        let history_controls = if mobile && chrome_visible && sidebar.is_none() { self.render_history_controls(theme, cx) } else { Vec::new() };
        let document = components::reader_document_layer(document, history_controls).into_any_element();

        let typography = Theme::global(cx);
        let page = components::app_page(typography.font_family.clone(), typography.font_size, theme).key_context("Reader");
        #[cfg(all(not(feature = "mobile"), any(target_family = "wasm", target_os = "linux", target_os = "macos", target_os = "windows")))]
        let page = [(NavigationDirection::Back, false), (NavigationDirection::Forward, true)].into_iter().fold(page, |page, (direction, forward)| {
            page.on_mouse_down(
                MouseButton::Navigate(direction),
                cx.listener(move |reader, _, window, cx| {
                    if components::mouse_navigation_enabled() {
                        reader.navigate_history(forward, window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                }),
            )
        });
        let page = page
            .on_action(cx.listener(|reader, _: &NavigateBack, window, cx| reader.navigate_history(false, window, cx)))
            .on_action(cx.listener(|reader, _: &NavigateForward, window, cx| reader.navigate_history(true, window, cx)))
            .on_action(cx.listener(|reader, _: &PreviousPage, window, cx| if !reader.page_sheet(false, window, cx) { reader.turn_page(false, window, cx) }))
            .on_action(cx.listener(|reader, _: &NextPage, window, cx| if !reader.page_sheet(true, window, cx) { reader.turn_page(true, window, cx) }))
            .on_action(cx.listener(|reader, _: &PreviousLine, window, cx| reader.step_line(false, window, cx)))
            .on_action(cx.listener(|reader, _: &NextLine, window, cx| reader.step_line(true, window, cx)))
            .on_action(cx.listener(|reader, _: &ToggleSidebar, window, cx| reader.toggle_sidebar_controls(window, cx)))
            .on_action(cx.listener(|reader, _: &ToggleToc, window, cx| reader.toggle_sidebar_tab(SidebarTab::List(ListTab::Contents), window, cx)))
            .on_action(cx.listener(|_, _: &ToggleFullscreen, window, _| window.toggle_fullscreen()))
            .on_action(cx.listener(|reader, _: &RevealReaderChrome, _, cx| reader.controls.set_chrome_visible(true, cx)))
            .on_action(cx.listener(|reader, _: &ToggleNotes, window, cx| reader.toggle_sidebar_tab(SidebarTab::List(ListTab::Notes), window, cx)))
            .on_action(cx.listener(|reader, _: &FocusReaderSearch, window, cx| reader.focus_search(window, cx)))
            .on_action(cx.listener(|reader, _: &OpenReaderSettings, window, cx| reader.select_sidebar_tab(SidebarTab::Settings, window, cx)))
            .on_action(cx.listener(|reader, _: &ToggleSearch, window, cx| reader.focus_search(window, cx)))
            .on_action(cx.listener(|reader, _: &CloseSearch, window, cx| {
                if !components::dismiss_back_overlay(window, cx) {
                    reader.back(components::BackOrigin::UserInterface, window, cx);
                }
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|reader, _: &IncreaseScale, _, cx| reader.adjust_scale(true, cx)))
            .on_action(cx.listener(|reader, _: &DecreaseScale, _, cx| reader.adjust_scale(false, cx)))
            .on_action(cx.listener(|reader, _: &ReturnToLibrary, window, cx| reader.return_to_library(window, cx)));
        if !mobile {
            let rail = chrome_visible.then(|| self.render_rail(progress_fraction, page_label.clone(), theme, window, cx).into_any_element());
            let page = page.child(self.desktop_sidebar_pointer_input(cx));
            let sidebar = sidebar.map(|sidebar| (sidebar, chrome::fitted_sidebar_width(window, cx)));
            return components::reader_desktop_page(page, rail, document, dock, sidebar, chrome::set_sidebar_width);
        }
        let top_bar = chrome_visible.then(|| self.render_top_bar(chapter, progress_fraction, page_label, theme, cx));
        let bottom_bar = chrome_visible.then(|| {
            let id = match self.document {
                Document::Epub(_) => "epub-reader-bottom-bar",
                Document::Pdf(_) => "pdf-reader-bottom-bar",
                Document::Comic(_) => "comic-reader-bottom-bar",
            };
            self.render_bottom_bar(id, theme, window, cx)
        });
        let partial_sheet = active_tab == Some(SidebarTab::Settings);

        let dismiss = cx.listener(|reader, event, window, cx| {
            cx.stop_propagation();
            if chrome::is_page_tap(event) {
                reader.hide_sidebar(window, cx);
            }
        });
        components::reader_mobile_page(page, document, dock, sidebar.map(|sheet| (sheet, partial_sheet)), top_bar, bottom_bar, theme, window, dismiss)
    }
}
