//! Reader chrome: controls, sidebar interaction, rail, and mobile bars.
//!
//! Desktop uses an icon rail beside the active panel. On phones, panels open
//! as sheets between the reader's top and bottom bars.

use super::input::capture_mouse;
use super::reader::ReaderView;
use super::sidebar::panel::SidebarPanel;
use super::source::{self, Placement as SourcePlacement};
use crate::settings::{ListTab, ReaderSettings, SidebarTab};
use gpui::prelude::*;
use gpui::{AnyElement, App, Bounds, ClickEvent, Context, Div, Focusable, MouseDownEvent, MouseMoveEvent, Pixels, PlatformInput, ScrollDelta, ScrollWheelEvent, Task, Window, canvas, div, point, px};
use gpui_component::{Disableable, Icon, IconName};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;
use ui_components::{self as components, READER_RAIL_WIDTH, READER_SIDEBAR_MAX_WIDTH, READER_SIDEBAR_MIN_WIDTH, ReaderDestination, uses_mobile_reader_controls};
use ui_text::text;

/// Panel visibility shared by every reader format.
pub(crate) struct ReaderControls {
    pub(crate) sidebar_tab: SidebarTab,
    pub(crate) sidebar_open: bool,
    pub(crate) chrome_visible: bool,
    rail_reveal: Option<Task<()>>,
    #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
    pub(crate) narration_dock_open: bool,
    system_bars_visible: Cell<Option<bool>>,
    /// Where the open panel was last drawn, so page keys can scroll it.
    sheet_bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl ReaderControls {
    pub(crate) fn new<C: 'static>(window: &mut Window, cx: &mut Context<C>) -> Self {
        super::sidebar::settings_controls::observe_fullscreen(window, cx);
        let preferences = ReaderSettings::preferences(cx);
        Self {
            #[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
            narration_dock_open: false,
            sidebar_tab: preferences.active_sidebar_tab,
            sidebar_open: preferences.sidebar_open,
            chrome_visible: !preferences.chrome_hidden,
            rail_reveal: None,
            system_bars_visible: Cell::new(None),
            sheet_bounds: Rc::default(),
        }
    }

    pub(crate) fn set_sidebar_open(&mut self, open: bool, cx: &mut App) {
        self.sidebar_open = open;
        ReaderSettings::update(cx, |preferences| preferences.sidebar_open = open);
    }

    pub(crate) fn select_sidebar_tab(&mut self, tab: SidebarTab, cx: &mut App) {
        self.sidebar_tab = tab;
        self.sidebar_open = true;
        ReaderSettings::update(cx, |preferences| {
            preferences.active_sidebar_tab = tab;
            preferences.sidebar_open = true;
        });
    }

    /// Includes initial display and search keeping chrome visible after paging.
    pub(crate) fn sync_system_bars(&self, cx: &App) {
        if self.system_bars_visible.replace(Some(self.chrome_visible)) != Some(self.chrome_visible) {
            cx.set_system_bars_visible(self.chrome_visible);
        }
    }

    /// Moving through the book uncovers the text on phones, where the bars
    /// sit over the page.
    pub(crate) fn hide_chrome_for_motion<C: 'static>(&mut self, window: &Window, cx: &mut Context<C>) {
        if uses_mobile_reader_controls(window) {
            self.set_chrome_visible(false, cx);
        }
    }

    pub(crate) fn set_chrome_visible<C: 'static>(&mut self, visible: bool, cx: &mut Context<C>) {
        self.rail_reveal = None;
        if self.chrome_visible == visible {
            return;
        }
        self.chrome_visible = visible;
        ReaderSettings::update(cx, |preferences| preferences.chrome_hidden = !visible);
        cx.notify();
    }
}

/// Each page-turn edge uses 10% of the width, with a 32-pixel minimum.
/// `x` is relative to the document surface. Direction follows the physical edge.
pub(crate) fn page_tap_direction(x: Pixels, width: Pixels) -> Option<bool> {
    let edge_width = (width * 0.1).max(px(32.0)).min(width * 0.5);
    if x < edge_width {
        Some(false)
    } else if x > width - edge_width {
        Some(true)
    } else {
        None
    }
}

/// Only unclaimed short document taps navigate or toggle controls. Links, images,
/// selections, and gestures consume their own input before this check runs.
pub(crate) fn is_page_tap(event: &ClickEvent) -> bool {
    matches!(event, ClickEvent::Mouse(_) | ClickEvent::Touch(_)) && event.standard_click()
}

/// Ignore sub-pixel divider movement when persisting the width.
const RESIZE_EPSILON: f32 = 1.0;

pub(super) fn set_sidebar_width(width: f32, cx: &mut App) {
    if (ReaderSettings::preferences(cx).toc_width - width).abs() >= RESIZE_EPSILON {
        ReaderSettings::update(cx, |preferences| preferences.toc_width = width);
    }
}

pub(super) fn fitted_sidebar_width(window: &Window, cx: &App) -> f32 {
    ReaderSettings::preferences(cx).toc_width.min(f32::from(window.viewport_size().width)).clamp(READER_SIDEBAR_MIN_WIDTH, READER_SIDEBAR_MAX_WIDTH)
}

/// The width the document gives up to the desktop rail and any visible panel.
/// Mobile sheets overlay the document without reducing its available width.
pub(crate) fn sidebar_width(visible: bool, window: &Window, cx: &App) -> f32 {
    if uses_mobile_reader_controls(window) || ReaderSettings::preferences(cx).chrome_hidden {
        return 0.0;
    }
    READER_RAIL_WIDTH + if visible { fitted_sidebar_width(window, cx) } else { 0.0 }
}

/// Fixed-page formats keep at least 100 pixels of content between their margins.
pub(crate) fn fixed_page_margins(horizontal: f32, vertical: f32, sidebar_visible: bool, window: &Window, cx: &App) -> (Pixels, Pixels) {
    let viewport = window.viewport_size();
    let inset = |requested: f32, available: f32| px(requested.min(((available - 100.0) / 2.0).max(0.0)));
    (inset(horizontal, f32::from(viewport.width) - sidebar_width(sidebar_visible, window, cx)), inset(vertical, f32::from(viewport.height)))
}

impl ReaderView {
    pub(crate) fn hide_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controls.set_sidebar_open(false, cx);
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(crate) fn sidebar_tab(&self) -> SidebarTab {
        let tab = self.controls.sidebar_tab;
        if self.available_tabs().contains(&tab) { tab } else { self.available_tabs()[0] }
    }

    pub(crate) fn sidebar_visible(&self, _: &Window) -> bool {
        self.controls.chrome_visible && self.controls.sidebar_open
    }

    pub(crate) fn select_sidebar_tab(&mut self, tab: SidebarTab, window: &mut Window, cx: &mut Context<Self>) {
        if !self.available_tabs().contains(&tab) {
            return;
        }
        if !self.sidebar_visible(window) || self.sidebar_tab() != tab {
            self.focus_document(window, cx);
        }
        self.controls.select_sidebar_tab(tab, cx);
        self.controls.set_chrome_visible(true, cx);
        if let SidebarTab::List(tab) = tab {
            self.sidebar_panel(tab).update(cx, |panel, cx| panel.focus(window, cx));
        }
        cx.notify();
    }

    pub(crate) fn toggle_sidebar_tab(&mut self, tab: SidebarTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_visible(window) && self.sidebar_tab() == tab { self.hide_sidebar(window, cx) } else { self.select_sidebar_tab(tab, window, cx) }
    }

    #[cfg(not(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32"))))]
    pub(crate) fn tts_available(&self) -> bool {
        false
    }

    #[cfg(not(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32"))))]
    pub(crate) fn press_tts(&mut self, _cx: &mut Context<Self>) {}
}

fn panel_destination(tab: SidebarTab) -> ReaderDestination {
    match tab {
        SidebarTab::List(ListTab::Contents) => ReaderDestination::Contents,
        SidebarTab::List(ListTab::Notes) => ReaderDestination::Notes,
        SidebarTab::List(ListTab::Bookmarks) => ReaderDestination::Marks,
        SidebarTab::List(ListTab::Search) => ReaderDestination::Search,
        SidebarTab::Description => ReaderDestination::Info,
        SidebarTab::Settings => ReaderDestination::Settings,
    }
}

impl ReaderView {
    /// Keep edge reveal active across panels that block mouse events.
    pub(crate) fn desktop_sidebar_pointer_input(&self, cx: &Context<Self>) -> AnyElement {
        let owner = cx.weak_entity();
        canvas(
            |bounds, _, _| bounds,
            move |_, bounds, window, _| {
                let Some(owner) = owner.upgrade() else { return };
                let reveal_edge = bounds.left() + px(24.0);
                window.on_mouse_event(capture_mouse(window.listener_for(&owner, |reader, _: &MouseDownEvent, _, _| reader.controls.rail_reveal = None)));
                window.on_mouse_event(capture_mouse(window.listener_for(&owner, move |reader, event: &MouseMoveEvent, window, cx| {
                    if reader.controls.chrome_visible || event.pressed_button.is_some() || !bounds.contains(&event.position) || event.position.x >= reveal_edge {
                        reader.controls.rail_reveal = None;
                        return;
                    }
                    if reader.controls.rail_reveal.is_none() {
                        let timer = cx.background_executor().timer(Duration::from_millis(350));
                        reader.controls.rail_reveal = Some(cx.spawn_in(window, async move |reader, cx| {
                            timer.await;
                            let _ = reader.update_in(cx, |reader, window, cx| {
                                reader.controls.rail_reveal = None;
                                let position = window.mouse_position();
                                if window.is_window_hovered() && bounds.contains(&position) && position.x < reveal_edge {
                                    reader.controls.set_chrome_visible(true, cx);
                                }
                            });
                        }));
                    }
                })));
            },
        )
        .absolute()
        .size_full()
        .into_any_element()
    }

    pub(crate) fn render_sidebar(&self, body: AnyElement, theme: components::BrowserTheme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mobile = components::uses_mobile_reader_controls(window);
        let active = self.sidebar_tab();
        let fit_content = active == SidebarTab::Settings && mobile;
        // Panels have no title: the header holds their query field, if any.
        let content = match active {
            SidebarTab::List(tab) => {
                let panel = self.sidebar_panel(tab);
                panel.read(cx).render_query(theme).capture_key_down(window.listener_for(panel, SidebarPanel::key_down))
            }
            SidebarTab::Description | SidebarTab::Settings => div().flex_1(),
        };
        let header = components::reader_panel_header(content, theme)
            .when(active == SidebarTab::List(ListTab::Search), |header| header.child(self.render_search_header(theme, cx)))
            .when(active == SidebarTab::List(ListTab::Bookmarks), |header| header.child(self.render_bookmark_button(cx)));
        #[cfg(feature = "kobo")]
        let header = header.when(active == SidebarTab::Settings, |header| {
            header.h(gpui::rems(components::topbar_height_rem())).when_some(self.device_controls.clone(), |header, controls| header.child(div().key_context("ReaderDeviceControls").flex_none().child(controls)))
        });
        // Native Back closes the panel, so those platforms have no close button.
        let native_back = components::has_native_back_button();
        let header = header.when(!native_back, |header| {
            header.child(components::icon_button("reader-sidebar-close", components::shortcut_tooltip(text!(reader::close_sidebar), "escape"), IconName::Close).debug_selector(|| "reader-sidebar-close".into()).on_click(
                cx.listener(|reader, _, window, cx| {
                    cx.stop_propagation();
                    reader.hide_sidebar(window, cx);
                }),
            ))
        });
        // Settings and Description then have nothing left in their header.
        let header = (!native_back || matches!(active, SidebarTab::List(_))).then_some(header);

        let body = div().tab_group().child(body);
        let sheet_bounds = self.controls.sheet_bounds.clone();
        components::reader_sidebar(header, body, fit_content, theme)
            .key_context("ReaderSidebar")
            .child(canvas(move |bounds, _, _| sheet_bounds.set(bounds), |_, _, _, _| {}).absolute().size_full())
            .into_any_element()
    }

    /// An open mobile sheet covers the book, so page keys (Android volume,
    /// Kobo page buttons) scroll whatever list or panel is under its centre.
    pub(crate) fn page_sheet(&self, forward: bool, window: &mut Window, cx: &mut App) -> bool {
        if !uses_mobile_reader_controls(window) || !self.sidebar_visible(window) {
            return false;
        }
        let position = self.controls.sheet_bounds.get().center();
        let delta = ScrollDelta::Pages(point(0.0, if forward { -1.0 } else { 1.0 }));
        window.defer(cx, move |window, cx| {
            window.dispatch_event(PlatformInput::ScrollWheel(ScrollWheelEvent { position, delta, ..Default::default() }), cx);
        });
        true
    }

    fn history_button(&self, forward: bool, cx: &Context<Self>) -> components::Button {
        let (back_available, forward_available) = self.history_availability();
        let (id, label, shortcut, icon, available) = if forward {
            ("reader-history-forward", text!(common::forward), "reader.forward", IconName::ArrowRight, forward_available)
        } else {
            ("reader-history-back", text!(common::back), "reader.back", IconName::ArrowLeft, back_available)
        };
        components::icon_button(id, components::configured_shortcut_tooltip(label, shortcut, cx), icon).debug_selector(move || id.into()).disabled(!available).on_click(cx.listener(move |reader, _, window, cx| {
            cx.stop_propagation();
            reader.navigate_history(forward, window, cx);
        }))
    }

    /// Touch readers expose available reading-history directions at the page edges while
    /// the controls are showing, without putting a hit target over the text.
    pub(crate) fn render_history_controls(&self, theme: components::BrowserTheme, cx: &Context<Self>) -> Vec<AnyElement> {
        let history = self.history_availability();
        [false, true]
            .into_iter()
            .filter(|forward| if *forward { history.1 } else { history.0 })
            .map(|forward| {
                let button = self.history_button(forward, cx).size(gpui::rems(components::TOUCH_TARGET_REM)).rounded_full().border_1().border_color(theme.rule).bg(theme.page_bg).occlude();
                div().absolute().top_0().bottom_0().flex().items_center().when(forward, |edge| edge.right(px(components::SPACE_SM))).when(!forward, |edge| edge.left(px(components::SPACE_SM))).child(button).into_any_element()
            })
            .collect()
    }

    /// The desktop rail: library, panels and reading history, then settings,
    /// reading aloud and the progress ring at the foot.
    pub(crate) fn render_rail(&self, progress_fraction: f32, page_label: Option<String>, theme: components::BrowserTheme, window: &Window, cx: &Context<Self>) -> Div {
        let active = self.sidebar_visible(window).then(|| self.sidebar_tab());
        let item = |tab: SidebarTab| {
            let destination = panel_destination(tab);
            let index = destination as usize;
            components::icon_button(("reader-rail", index), destination.tooltip(destination.label(), cx), destination.icon())
                .aria_label(destination.label())
                .debug_selector(move || format!("reader-rail-{index}"))
                .on_click(cx.listener(move |reader, _, window, cx| reader.toggle_sidebar_tab(tab, window, cx)))
        };
        let mut rail = components::reader_rail(theme)
            .debug_selector(|| "reader-rail".into())
            .when(active.is_some(), |rail| rail.key_context("ReaderSidebar"))
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .child(
                components::icon_button("reader-rail-library", ReaderDestination::Library.tooltip(self.close_label(), cx), ReaderDestination::Library.icon())
                    .aria_label(self.close_label())
                    .on_click(cx.listener(|reader, _, window, cx| reader.close_reader(window, cx))),
            )
            .child(div().flex_none().h(px(components::SPACE_SM)));
        for &tab in self.available_tabs() {
            if tab != SidebarTab::Settings {
                rail = rail.child(item(tab));
            }
        }
        rail = rail.when(super::sidebar::settings_controls::DESKTOP_FULLSCREEN, |rail| {
            let fullscreen = window.is_fullscreen();
            let label = if fullscreen { text!(reader::exit_full_screen) } else { text!(reader::enter_full_screen) };
            rail.child(
                components::icon_button("reader-rail-fullscreen", components::configured_shortcut_tooltip(label, "reader.fullscreen", cx), Icon::empty().path(if fullscreen { "icons/exit-fullscreen.svg" } else { "icons/fullscreen.svg" }))
                    .aria_label(label)
                    .debug_selector(|| "reader-rail-fullscreen".into())
                    .on_click(|_, window, _| window.toggle_fullscreen()),
            )
        });
        rail = rail
            .child(
                components::icon_button("reader-rail-hide", text!(reader::hide_sidebar), IconName::PanelLeft)
                    .aria_label(text!(reader::hide_sidebar))
                    .debug_selector(|| "reader-rail-hide".into())
                    .on_click(cx.listener(|reader, _, window, cx| {
                        reader.controls.set_chrome_visible(false, cx);
                        reader.focus_handle(cx).focus(window, cx);
                    })),
            )
            .child(self.history_button(false, cx))
            .child(self.history_button(true, cx))
            .children(source::actions(self.source_url(), SourcePlacement::Reader, window, cx))
            .child(components::reader_content())
            .child(item(SidebarTab::Settings));
        if self.tts_available() {
            rail = rail.child(
                components::icon_button("reader-rail-tts", ReaderDestination::Tts.tooltip(text!(reader::read_aloud), cx), ReaderDestination::Tts.icon())
                    .aria_label(text!(reader::read_aloud))
                    .on_click(cx.listener(|reader, _, _, cx| reader.press_tts(cx))),
            );
        }
        let percent = format!("{:.0}", progress_fraction * 100.0);
        rail.child(components::reader_progress_ring(progress_fraction, percent, theme)).children(page_label.map(|label| components::reader_rail_page_label(label, theme)))
    }

    /// The touch reader's top bar: reading history, book and chapter, progress and
    /// search, plus a library button where native Back is unavailable.
    pub(crate) fn render_top_bar(&self, chapter: String, progress_fraction: f32, page_label: Option<String>, theme: components::BrowserTheme, cx: &Context<Self>) -> AnyElement {
        let progress = page_label.unwrap_or_else(|| format!(text!(reader::percent_rounded), percent = progress_fraction * 100.0));
        components::ruled_topbar(theme)
            .when(cfg!(feature = "kobo") || !components::has_native_back_button(), |bar| {
                bar.child(
                    components::reader_top_bar_item("reader-top-library", ReaderDestination::Library, self.close_label(), theme, cx).on_click(cx.listener(|reader, _, window, cx| reader.close_reader(window, cx))),
                )
            })
            .child(components::reader_top_bar_progress(progress, theme))
            .child(components::reader_top_bar_title(self.title.clone(), chapter, theme))
            .when(self.available_tabs().contains(&SidebarTab::List(ListTab::Search)), |bar| {
                bar.child(
                    components::reader_top_bar_item("reader-top-search", ReaderDestination::Search, ReaderDestination::Search.label(), theme, cx)
                        .on_click(cx.listener(|reader, _, window, cx| reader.toggle_sidebar_tab(SidebarTab::List(ListTab::Search), window, cx))),
                )
            })
            .into_any_element()
    }

    /// The phone's bar below the page: Contents, Notes, Settings and reading
    /// aloud. Tapping the open sheet's action closes it.
    pub(crate) fn render_bottom_bar(&self, id: &'static str, theme: components::BrowserTheme, window: &Window, cx: &Context<Self>) -> AnyElement {
        let active = self.sidebar_visible(window).then(|| self.sidebar_tab());
        let mut bar = components::bottom_navigation(theme).id(id);
        // Search is in the top bar.
        for &tab in self.available_tabs().iter().filter(|tab| **tab != SidebarTab::List(ListTab::Search)) {
            bar = bar.child(components::reader_bottom_bar_item((id, panel_destination(tab) as usize), panel_destination(tab), active == Some(tab), theme, cx).on_click(cx.listener(move |reader, _, window, cx| reader.toggle_sidebar_tab(tab, window, cx))));
        }
        if self.tts_available() {
            bar = bar.child(components::reader_bottom_bar_item((id, usize::MAX), ReaderDestination::Tts, false, theme, cx).on_click(cx.listener(|reader, _, _, cx| reader.press_tts(cx))));
        }
        bar.children(source::actions(self.source_url(), SourcePlacement::Reader, window, cx)).into_any_element()
    }
}
