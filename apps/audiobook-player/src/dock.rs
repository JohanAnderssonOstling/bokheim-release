use ui_text::text;

use super::*;
use gpui::{Anchor, Entity, EventEmitter, ObjectFit, Subscription, TouchEvent, TouchId, TouchPhase, anchored, deferred, img, point, rems};
use std::rc::Rc;
use ui_components::{Button, PLAYER_DOCK_HEIGHT_REM, PLAYER_DOCK_TEXT_SIZE_REM, PlaybackTransportAction, SPACE_SM, TransportLayout, playback_secondary_button};

mod gestures;
#[cfg(feature = "kobo")]
mod volume;

pub enum DockAction {
    /// Show the expanded player page.
    Expand,
    /// Leave the expanded player page for what it covered.
    Collapse,
    Close,
}

/// How far a touch must travel sideways across the docked bar to change chapter.
const SWIPE_THRESHOLD: f32 = 40.0;

/// Compact projection of the retained playback entity. It has no decoder or
/// streaming resources of its own.
pub struct AudiobookDock {
    player: Entity<PlaybackSession>,
    playback_subscription: Option<Subscription>,
    compact: bool,
    compact_display: Option<CompactDisplay>,
    /// Drawn inside the expanded player sheet instead of the dock.
    inline: bool,
    /// The fraction of the current chapter the pointer/finger is dragging the
    /// position to. Present only during a drag, and what the progress bar
    /// reads while it is.
    scrub: Option<f32>,
    scrub_touch: Option<TouchId>,
    hover_x: Option<Pixels>,
    /// Where the progress track was last laid out, so a drag that has left it
    /// can still be turned into a position.
    progress_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The distance a touch swipe on the docked bar has travelled, while one is
    /// in progress.
    swipe: Option<gpui::Point<f32>>,
    seek_swipe: gestures::SeekSwipe,
    seek_finish: Option<gpui::Task<()>>,
    measured: Rc<Cell<NowPlayingMeasure>>,
}

#[derive(PartialEq)]
struct CompactDisplay {
    title: Option<String>,
    cover: Option<u64>,
    error: Option<String>,
    playing: bool,
}

/// Sizes the expanded player measured on the previous frame.
#[derive(Clone, Copy, Default)]
struct NowPlayingMeasure {
    /// The row of controls, from outer edge to outer edge.
    controls: Pixels,
    /// The space above the controls for the cover, title and author.
    region: Pixels,
    /// The title and author under the cover.
    metadata: Pixels,
}

impl AudiobookDock {
    pub fn new(player: Entity<PlaybackSession>, cx: &mut Context<Self>) -> Self {
        Self::create(player, false, cx)
    }

    /// The same controls, as the expanded player page.
    pub fn inline(player: Entity<PlaybackSession>, cx: &mut Context<Self>) -> Self {
        Self::create(player, true, cx)
    }

    fn create(player: Entity<PlaybackSession>, inline: bool, _cx: &mut Context<Self>) -> Self {
        Self {
            player,
            playback_subscription: None,
            compact: false,
            compact_display: None,
            inline,
            scrub: None,
            scrub_touch: None,
            hover_x: None,
            progress_bounds: Rc::new(Cell::new(Bounds::default())),
            swipe: None,
            seek_swipe: gestures::SeekSwipe::default(),
            seek_finish: None,
            measured: Rc::default(),
        }
    }

    /// Hidden views do not observe playback. The compact dock has no progress display.
    pub fn set_visible(&mut self, visible: bool, window: &Window, cx: &mut Context<Self>) {
        self.compact = !self.inline && ui_components::uses_mobile_reader_controls(window);
        if !visible {
            self.playback_subscription = None;
        } else if self.playback_subscription.is_none() {
            self.compact_display = Some(self.compact_display(cx));
            self.playback_subscription = Some(cx.observe(&self.player, |dock, _, cx| {
                if dock.compact {
                    let display = dock.compact_display(cx);
                    if dock.compact_display.as_ref() == Some(&display) {
                        return;
                    }
                    dock.compact_display = Some(display);
                }
                cx.notify();
            }));
            cx.notify();
        }
    }

    fn compact_display(&self, cx: &App) -> CompactDisplay {
        let player = self.player.read(cx);
        CompactDisplay {
            title: player.book.as_ref().map(|book| book.title.clone()),
            cover: player.book.as_ref().and_then(|book| book.cover.as_ref()).map(|cover| cover.id()),
            error: player.error.clone(),
            playing: player.transport_playing(),
        }
    }

    fn open_chapters(&self, window: &mut Window, cx: &mut Context<Self>) {
        let player = self.player.clone();
        window.open_sheet_at(Placement::Bottom, cx, move |sheet, window, cx| {
            let theme = ui_components::browser_theme(cx);
            let (chapters, active, status) = {
                let player = player.read(cx);
                (player.book.as_ref().map(|book| book.chapters.clone()).unwrap_or_default(), player.active_chapter_index(), player.chapter_read_status())
            };
            let reset_player = player.clone();
            let reset = ui_components::contents_read_reset_button("audiobook-reset-chapters").on_click(move |_, _, cx| {
                reset_player.update(cx, |player, cx| player.reset_read_status(cx));
            });
            let mut rows = ui_components::full_width_column(0.0).child(ui_components::contents_timing_header(reset.text_color(theme.text), theme));
            for (index, chapter) in chapters.iter().enumerate() {
                let player = player.clone();
                let position = chapter.start();
                let label = super::chapter_display_title(&chapter.title);
                let row = ui_components::ContentsRow {
                    selected: index == active,
                    read: status.is_completed(&book_model::BookLocation::Audiobook(chapter.start_ms)),
                    timing: Some(ui_components::ContentsTiming { start: position, duration: Some(chapter.end().saturating_sub(position)) }),
                    ..Default::default()
                };
                rows = rows.child(ui_components::contents_row(("audiobook-chapter", index), row, None::<gpui::Div>, label, true, theme)
                    .on_click(move |_, window, cx| {
                        player.update(cx, |player, cx| {
                            player.scrub_to(position, cx);
                            player.finish_scrub(cx);
                        });
                        window.close_sheet(cx);
                    }));
            }
            if chapters.is_empty() {
                rows = rows.child(ui_components::muted_line(text!(browse::no_contents_available), theme));
            }
            let height = (window.viewport_size().height - window.insets().effective().top).max(px(0.0));
            sheet.title(text!(browse::chapters)).title_bar(!ui_components::has_native_back_button()).size(height).child(rows)
        });
    }

    fn open_description(&self, window: &mut Window, cx: &mut Context<Self>) {
        let (locator, library) = self.player.read(cx).origin();
        cx.spawn_in(window, async move |dock, cx| {
            let result = library.book_detail(locator.book_id()).await.map(|detail| ui_html_components::BookDescription::new(detail.description));
            if let Err(error) = &result {
                log::warn!("could not load audiobook description: {error}");
            }
            let _ = dock.update_in(cx, |_, window, cx| {
                window.open_sheet_at(Placement::Bottom, cx, move |sheet, window, cx| {
                    let theme = ui_components::browser_theme(cx);
                    let content = match &result {
                        Ok(Some(description)) => description.render(theme, cx).into_any_element(),
                        Ok(None) => ui_components::muted_line(text!(browse::no_description_available), theme).into_any_element(),
                        Err(_) => ui_components::muted_line(text!(browse::could_not_load_book_details_please_try_again), theme).into_any_element(),
                    };
                    let height = (window.viewport_size().height - window.insets().effective().top).max(px(0.0));
                    sheet.title(text!(common::info)).title_bar(!ui_components::has_native_back_button()).size(height).child(div().w_full().child(content))
                });
            });
        }).detach();
    }

    fn chapters_button(&self, theme: ui_components::BrowserTheme, cx: &Context<Self>) -> Button {
        ui_components::playback_secondary_button(ui_components::icon_button("audiobook-chapters", text!(common::contents), IconName::Menu).text_color(theme.text)).on_click(cx.listener(|dock, _, window, cx| dock.open_chapters(window, cx)))
    }

    fn description_button(&self, theme: ui_components::BrowserTheme, cx: &Context<Self>) -> Button {
        ui_components::playback_secondary_button(ui_components::icon_button("audiobook-description", text!(common::info), IconName::Info).text_color(theme.text))
            .on_click(cx.listener(|dock, _, window, cx| dock.open_description(window, cx)))
    }

    /// A horizontal swipe across the docked bar changes chapter when the finger
    /// lifts: leftwards to the next chapter, rightwards to the previous one.
    fn handle_swipe(&mut self, event: &gpui::ScrollWheelEvent, cx: &mut Context<Self>) {
        if let gpui::ScrollDelta::Pages(delta) = event.delta {
            if self.swipe.take().is_some() && delta.x != 0.0 {
                if delta.x < 0.0 { self.next_chapter(cx) } else { self.previous_chapter(cx) }
            }
            cx.stop_propagation();
            return;
        }
        let gpui::ScrollDelta::Pixels(delta) = event.delta else { return };
        let delta = gpui::point(f32::from(delta.x), f32::from(delta.y));
        match event.touch_phase {
            gpui::TouchPhase::Started => self.swipe = Some(delta),
            gpui::TouchPhase::Moved => {
                if let Some(swipe) = &mut self.swipe {
                    *swipe = gpui::point(swipe.x + delta.x, swipe.y + delta.y);
                }
            }
            gpui::TouchPhase::Ended => {
                let Some(swipe) = self.swipe.take() else { return };
                let swipe = gpui::point(swipe.x + delta.x, swipe.y + delta.y);
                if swipe.x.abs() < SWIPE_THRESHOLD || swipe.x.abs() < swipe.y.abs() {
                    return;
                }
                if swipe.x < 0.0 { self.next_chapter(cx) } else { self.previous_chapter(cx) }
            }
            gpui::TouchPhase::Cancelled => self.swipe = None,
        }
        cx.stop_propagation();
    }

    /// The fraction of the current chapter at a window x coordinate.
    fn track_fraction(&self, x: Pixels) -> Option<f32> {
        let bounds = self.progress_bounds.get();
        let width = f32::from(bounds.size.width);
        (width > 0.0).then(|| (f32::from(x - bounds.left()) / width).clamp(0.0, 1.0))
    }

    fn begin_scrub(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(fraction) = self.track_fraction(x) else { return };
        self.hover_x = None;
        self.scrub = Some(fraction);
        cx.notify();
    }

    /// Follows the pointer while a press is dragging. A pointer merely passing
    /// over the bar moves nothing: the position changes only by pressing.
    fn hover_scrub(&mut self, x: Pixels, cx: &mut Context<Self>) {
        if self.scrub.is_none() {
            return;
        }
        let Some(fraction) = self.track_fraction(x) else { return };
        if self.scrub != Some(fraction) {
            self.scrub = Some(fraction);
            cx.notify();
        }
    }

    /// Commits the drag: the seek happens once, where the pointer was released.
    fn finish_scrub(&mut self, cx: &mut Context<Self>) {
        let Some(fraction) = self.scrub.take() else { return };
        self.player.update(cx, |player, cx| player.seek_in_chapter(fraction, cx));
        cx.notify();
    }

    fn handle_scrub_touch(&mut self, event: &TouchEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.phase == TouchPhase::Started && self.scrub.is_none() {
            self.begin_scrub(event.position.x, cx);
            if self.scrub.is_some() {
                self.scrub_touch = Some(event.id);
            }
        }
        if self.scrub_touch != Some(event.id) {
            return;
        }
        window.prevent_default();
        cx.stop_propagation();
        match event.phase {
            TouchPhase::Started | TouchPhase::Moved => self.hover_scrub(event.position.x, cx),
            TouchPhase::Ended => {
                self.hover_scrub(event.position.x, cx);
                self.scrub_touch = None;
                self.finish_scrub(cx);
            }
            TouchPhase::Cancelled => {
                self.scrub_touch = None;
                self.scrub = None;
                cx.notify();
            }
        }
    }

    /// Chapter skip, the seconds skips and play, at the size `layout` gives them.
    fn transport(&self, playing: bool, layout: TransportLayout, theme: ui_components::BrowserTheme, cx: &Context<Self>) -> Vec<(PlaybackTransportAction, Button)> {
        ui_components::playback_transport_buttons("now-playing", playing, layout, Some([text!(audiobook::previous_chapter), text!(audiobook::next_chapter)]), ui_components::PlaybackSkipKind::Seconds, theme)
            .into_iter()
            .map(|(action, button)| {
                let selector = match action {
                    PlaybackTransportAction::Previous => "audiobook-previous-chapter",
                    PlaybackTransportAction::Back => "audiobook-seek-back",
                    PlaybackTransportAction::PlayPause => "audiobook-play",
                    PlaybackTransportAction::Forward => "audiobook-seek-forward",
                    PlaybackTransportAction::Next => "audiobook-next-chapter",
                };
                let button = button.debug_selector(move || selector.into()).on_click(cx.listener(move |dock, _, _, cx| match action {
                    PlaybackTransportAction::Previous => dock.previous_chapter(cx),
                    PlaybackTransportAction::Back => dock.skip(super::SKIP_BACK_SECONDS, cx),
                    PlaybackTransportAction::PlayPause => dock.toggle_playback(cx),
                    PlaybackTransportAction::Forward => dock.skip(super::SKIP_FORWARD_SECONDS, cx),
                    PlaybackTransportAction::Next => dock.next_chapter(cx),
                }));
                (action, button)
            })
            .collect()
    }

    /// Makes a progress track scrubbable. Only one is on screen at a time, so
    /// they share an id and the recorded bounds.
    fn scrubbable(&self, track: gpui::Div, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let progress_bounds = self.progress_bounds.clone();
        let tooltip = self.hover_x.and_then(|x| {
            let fraction = self.track_fraction(x)?;
            let player = self.player.read(cx);
            let chapter = player.book.as_ref()?.chapters.get(player.active_chapter_index())?;
            let time = super::format_time(super::chapter_position_at_fraction(Duration::ZERO, chapter.end().saturating_sub(chapter.start()), fraction));
            let theme = ui_components::browser_theme(cx);
            Some(
                deferred(
                    anchored()
                        .anchor(Anchor::BottomLeft)
                        .position(point(x, self.progress_bounds.get().top() - px(ui_components::SPACE_XS)))
                        .snap_to_window()
                        .child(ui_components::caption_line(time, theme).px(px(SPACE_SM)).py(px(ui_components::SPACE_XS)).bg(theme.page_bg).text_color(theme.text).border_1().border_color(theme.rule)),
                )
                .with_priority(2),
            )
        });
        track
            .id("audiobook-dock-progress")
            .cursor_pointer()
            .on_prepaint(move |bounds, _, _| progress_bounds.set(bounds))
            // Pressing starts a scrub rather than seeking outright, so a
            // press-and-drag gesture is one action: the seek happens once,
            // wherever the finger/pointer has got to when it lifts.
            .on_mouse_down(MouseButton::Left, cx.listener(|dock, event: &gpui::MouseDownEvent, _, cx| dock.begin_scrub(event.position.x, cx)))
            .on_mouse_move(cx.listener(|dock, event: &MouseMoveEvent, _, cx| {
                let hover_x = (event.pressed_button.is_none() && dock.scrub.is_none()).then_some(event.position.x);
                if dock.hover_x != hover_x {
                    dock.hover_x = hover_x;
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(|dock, hovered: &bool, _, cx| {
                if !hovered && dock.hover_x.take().is_some() {
                    cx.notify();
                }
            }))
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(ui_components::playback_scrub_touch_listener(cx.listener(Self::handle_scrub_touch)))
            .child(dock_scrub_capture(cx))
            .children(tooltip)
    }
}

impl EventEmitter<DockAction> for AudiobookDock {}

/// Keep release handling in capture, before the track's click handler stops
/// propagation. Install it before a press so even a click between frames commits.
/// Dragging continues outside the track, but only while the button is held.
fn dock_scrub_capture(cx: &Context<AudiobookDock>) -> impl IntoElement {
    let hover = cx.listener(|dock, event: &MouseMoveEvent, _, cx| {
        if dock.scrub_touch.is_some() || dock.scrub.is_none() {
            return;
        }
        if event.pressed_button == Some(MouseButton::Left) {
            dock.hover_scrub(event.position.x, cx);
        } else {
            dock.scrub = None;
            cx.notify();
        }
    });
    let release = cx.listener(|dock, event: &gpui::MouseUpEvent, _, cx| {
        if event.button == MouseButton::Left && dock.scrub_touch.is_none() && dock.scrub.is_some() {
            dock.hover_scrub(event.position.x, cx);
            dock.finish_scrub(cx);
        }
    });
    canvas(
        |_, _, _| (),
        move |_, _: (), window, _| {
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    hover(event, window, cx);
                }
            });
            window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture {
                    release(event, window, cx);
                }
            });
        },
    )
    .absolute()
    .size_full()
}

impl AudiobookDock {
    fn toggle_playback(&mut self, cx: &mut Context<Self>) {
        self.player.update(cx, |player, cx| player.request_toggle(cx));
    }
    fn skip(&mut self, seconds: f64, cx: &mut Context<Self>) {
        self.player.update(cx, |player, cx| player.skip(seconds, cx));
    }
    fn previous_chapter(&mut self, cx: &mut Context<Self>) {
        self.player.update(cx, |player, cx| player.previous_chapter(cx));
    }
    fn next_chapter(&mut self, cx: &mut Context<Self>) {
        self.player.update(cx, |player, cx| player.next_chapter(cx));
    }
}

/// Title over the current chapter, both truncated: the same block in every
/// layout.
fn title_block(title: String, chapter: String, theme: ui_components::BrowserTheme) -> gpui::Div {
    ui_components::column(0.0)
        .flex_1().min_w_0()
        .child(ui_components::single_line(title).text_size(rems(PLAYER_DOCK_TEXT_SIZE_REM)).line_height_auto())
        .child(ui_components::caption_line(chapter, theme).line_height_auto())
}

/// The cover's square box; empty when the book has no cover.
fn cover_box(cover: Option<Arc<Image>>, size_rem: f32) -> gpui::Div {
    div().size(rems(size_rem)).flex_none().children(cover.map(|cover| ui_components::book_cover_image("audiobook-dock-cover", cover, 1.0)))
}

impl Render for AudiobookDock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ui_components::browser_theme(cx);
        let cover = self.player.read(cx).book.as_ref().and_then(|book| book.cover.clone());
        // The expanded player sizes the cover to its own proportions, from the
        // same decoded image the cover paints.
        let cover_ratio = cover.clone().filter(|_| self.inline).and_then(|cover| cover.use_render_image(window, cx)).map(|image| {
            let size = image.size(0);
            size.width.0.max(1) as f32 / size.height.0.max(1) as f32
        });
        let player = self.player.read(cx);
        let compact = ui_components::uses_mobile_reader_controls(window);
        if !self.inline {
            self.seek_swipe = gestures::SeekSwipe::default();
        }

        let (chapter_position, chapter_duration) = player.chapter_progress();
        let chapter_position = if cfg!(feature = "kobo") && chapter_position < chapter_duration { Duration::from_secs(chapter_position.as_secs() / 60 * 60) } else { chapter_position };
        let progress_fraction = if chapter_duration.is_zero() { 0.0 } else { (chapter_position.as_secs_f64() / chapter_duration.as_secs_f64()) as f32 };
        // A book that failed to open shows why, instead of opening forever.
        let title = match (&player.book, &player.error) {
            (Some(book), _) => book.title.clone(),
            (None, Some(error)) => error.clone().into(),
            (None, None) => text!(audiobook::opening_audiobook).into(),
        };
        let current_chapter = player.book.as_ref().and_then(|book| book.chapters.get(player.active_chapter_index())).map(|chapter| super::chapter_display_title(&chapter.title)).unwrap_or_else(|| text!(audiobook::no_chapter).into());
        let playing = player.transport_playing();
        if compact && !self.inline {
            let play = ui_components::playback_play_button("dock-play", playing, TransportLayout::MiniPlayer, theme).on_click(cx.listener(|dock, _, _, cx| {
                cx.stop_propagation();
                dock.toggle_playback(cx);
            }));
            let controls = ui_components::row(0.0)
                .w_full()
                .h(rems(3.5))
                .px(rems(SPACE_SM / 16.0))
                .gap(rems(SPACE_SM / 16.0))
                .child(cover_box(cover, 3.0))
                .child(ui_components::single_line(title).flex_1().min_w_0().text_size(rems(PLAYER_DOCK_TEXT_SIZE_REM)).line_height_auto());
            #[cfg(feature = "kobo")]
            let controls = controls.child(volume::button(theme));
            return ui_components::bottom_bar(theme)
                .id("audiobook-dock")
                .debug_selector(|| "audiobook-dock".into())
                .occlude()
                .cursor_pointer()
                .on_click(cx.listener(|_, _, _, cx| cx.emit(DockAction::Expand)))
                .on_scroll_wheel(cx.listener(|dock, event, _, cx| dock.handle_swipe(event, cx)))
                .child(controls.child(play))
                .into_any_element();
        }
        let display_fraction = self.scrub.unwrap_or(progress_fraction);
        let display_position = self.scrub.map(|fraction| super::chapter_position_at_fraction(Duration::ZERO, chapter_duration, fraction)).unwrap_or(chapter_position);
        let sleep_plan = player.sleep_plan();
        let rate = player.rate;
        let player_entity = self.player.clone();
        let choose_sleep = move |choice, cx: &mut App| player_entity.update(cx, |player, cx| player.choose_audiobook_sleep(choice, cx));
        let sleep = super::sleep_button(if self.inline { "now-playing-sleep" } else { "dock-sleep-timer" }, sleep_plan, compact, theme).when(self.inline && !compact, |button| button.debug_selector(|| "audiobook-inline-sleep".into()));
        let sleep = super::sleep_menu(sleep_plan.is_some()).button(sleep, compact, if self.inline { Anchor::TopRight } else { Anchor::BottomLeft }, choose_sleep);
        let player_entity = self.player.clone();
        let set_rate = move |rate, cx: &mut App| player_entity.update(cx, |player, cx| player.set_rate(rate, cx));
        let speed = super::speed_button(if self.inline { "now-playing-speed" } else { "dock-playback-rate" }, rate, theme).when(self.inline && !compact, |button| button.debug_selector(|| "audiobook-inline-speed".into()));
        let speed = super::speed_menu(rate).button(speed, compact, if self.inline { Anchor::TopLeft } else { Anchor::BottomRight }, set_rate);
        // The scrubber's ends in the expanded player: elapsed
        // and still to come in this chapter.
        let chapter_remaining = chapter_duration.saturating_sub(display_position);
        let elapsed = super::format_time(display_position);
        let remaining = format!("−{}", super::format_time(chapter_remaining));

        // The expanded sheet uses the same playback session as the dock.
        if self.inline {
            // One layout for both widths; the phone fills the window and spreads
            // its controls, the desktop stays compact and centres them.
            let viewport = window.safe_viewport_bounds().size;
            let narrow = compact && window.viewport_size().width < px(360.0);
            let layout = if compact { TransportLayout::Player } else { TransportLayout::Inline };
            // The outer controls' glyphs are the edges the scrubber and cover
            // line up with. Measurements come from the previous frame.
            let measured = self.measured.get();
            let inset = rems(ui_components::now_playing_edge_inset_rem(layout)).to_pixels(window.rem_size());
            let extent = (measured.controls > px(0.0)).then(|| (measured.controls - inset * 2.0).max(px(0.0)));
            let scrubber = div()
                .flex()
                .flex_col()
                .self_center()
                .when_some(extent, |scrubber, extent| scrubber.w(extent))
                .when(extent.is_none(), |scrubber| scrubber.w_full().px(inset))
                .child(ui_components::now_playing_inline_times(elapsed, current_chapter, remaining, theme))
                .child(self.scrubbable(ui_components::now_playing_scrub_track(display_fraction, theme), cx));
            let panel = ui_components::now_playing_inline().relative().child(scrubber);
            // The cover is as wide as the controls when the height above them allows.
            let ratio = cover_ratio.unwrap_or(ui_components::BOOK_COVER_ASPECT_RATIO);
            let max_width = extent.unwrap_or((viewport.width - px(32.0)).min(px(360.0)));
            let max_height = if measured.region > px(0.0) { measured.region - measured.metadata - px(SPACE_SM * 2.0) } else { viewport.height * 0.35 };
            let cover_width = max_width.min(max_height * ratio).max(px(64.0));
            let cover_height = cover_width / ratio;
            let buttons = self.transport(playing, layout, theme, cx).into_iter().map(|(action, button)| button.when(narrow, |button| button.size(px(if action == PlaybackTransportAction::PlayPause { 64.0 } else { 32.0 }))));
            let measured_cell = self.measured.clone();
            let record = |field: fn(&mut NowPlayingMeasure) -> &mut Pixels, size: fn(Bounds<Pixels>) -> Pixels| {
                let cell = measured_cell.clone();
                move |bounds: Bounds<Pixels>, window: &mut Window, _: &mut App| {
                    let mut measured = cell.get();
                    if *field(&mut measured) != size(bounds) {
                        *field(&mut measured) = size(bounds);
                        cell.set(measured);
                        // A refresh while drawing is ignored; ask for the next frame.
                        window.on_next_frame(|window, _| window.refresh());
                    }
                }
            };
            let width = |bounds: Bounds<Pixels>| bounds.size.width;
            let height = |bounds: Bounds<Pixels>| bounds.size.height;
            // Controls stay together in the middle instead of spreading to the edges.
            let gap = px(SPACE_SM * 2.0);
            let panel = if compact {
                let transport = ui_components::now_playing_transport().id("mobile-playback-controls").overflow_x_scroll().relative().children(buttons).on_prepaint(record(|measured| &mut measured.controls, width));
                // Both rows span the full width, so their outer buttons line up.
                let tools = ui_components::now_playing_tools().child(speed).child(sleep).child(self.chapters_button(theme, cx)).child(self.description_button(theme, cx));
                #[cfg(feature = "kobo")]
                let tools = tools.child(volume::button(theme));
                panel.child(transport).child(tools)
            } else {
                let controls = ui_components::row(0.0)
                    .id("audiobook-inline-controls")
                    .self_center()
                    .relative()
                    .mt(px(SPACE_SM))
                    .gap(gap)
                    .on_prepaint(record(|measured| &mut measured.controls, width))
                    .child(self.chapters_button(theme, cx))
                    .child(self.description_button(theme, cx))
                    .children(buttons)
                    .child(speed)
                    .child(sleep);
                #[cfg(feature = "kobo")]
                let controls = controls.child(volume::button(theme));
                panel.child(controls)
            };
            let artwork = match cover {
                Some(cover) => Some(img(cover).w(cover_width).h(cover_height).flex_none().object_fit(ObjectFit::Contain).into_any_element()),
                // A book without art gets the same generated cover its library card shows.
                None if player.cover_absent => player.book.as_ref().map(|book| {
                    let variant = ui_components::generated_cover_variant(library_model::CardKey::from(player.origin().0.book_id()));
                    let art = ui_components::book_cover_with_generated_art(book.title.clone(), None, book.author.as_deref().unwrap_or_default(), variant, theme);
                    div().w(cover_width).h(cover_height).flex_none().child(art).into_any_element()
                }),
                None => None,
            };
            let metadata = ui_components::column(SPACE_SM)
                .relative()
                .max_w(cover_width)
                .child(div().text_size(rems(1.25)).font_weight(gpui::FontWeight::BOLD).child(title))
                .children(player.book.as_ref().and_then(|book| book.author.clone()).map(|author| ui_components::caption_line(author, theme)))
                .on_prepaint(record(|measured| &mut measured.metadata, height));
            // Cover and title share one column, so their left edges line up.
            let cover_block = div().flex().flex_col().items_start().flex_none().gap(px(SPACE_SM)).pt(px(SPACE_SM)).children(artwork).child(metadata);
            // The space above the controls; the cover and title sit at its foot.
            let region = div().relative().flex_1().min_h_0().w_full().flex().flex_col().justify_end().items_center().child(cover_block).on_prepaint(record(|measured| &mut measured.region, height));
            let page = div()
                .id(if compact { "mobile-now-playing" } else { "desktop-now-playing" })
                .w_full()
                .min_w_0()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(SPACE_SM))
                .py(px(SPACE_SM));
            // Back shares the cover's vertical space instead of reserving a full bar.
            let back = (!ui_components::has_native_back_button()).then(|| {
                div().absolute().top_0().left_0().occlude().child(ui_components::back_button("now-playing-back").bg(theme.page_bg).on_click(cx.listener(|_, _, _, cx| cx.emit(DockAction::Collapse))))
            });
            return ui_components::full_size_column().relative().child(page.child(region).child(panel.child(gestures::seek_swipe_capture(cx)))).children(back).into_any_element();
        }

        let chapter_time = format!("{} / {}", super::format_time(display_position), super::format_time(chapter_duration));
        // The line is drawn thin, inside a taller hit area.
        let scrub_track = self.scrubbable(ui_components::player_dock_track(display_fraction, theme), cx);

        let transport = self.transport(playing, TransportLayout::Dock, theme, cx).into_iter().map(|(_, button)| button);
        let close = playback_secondary_button(ui_components::icon_button("dock-close", text!(common::close_player), IconName::Close)).on_click(cx.listener(|_, _, _, cx| cx.emit(DockAction::Close)));
        let book = title_block(title, current_chapter, theme).child(ui_components::caption_line(chapter_time, theme).line_height_auto()).id("audiobook-dock-expand").cursor_pointer();
        let transport = ui_components::player_dock_transport(None, transport, theme).id("audiobook-dock-transport").on_click(|_, _, cx| cx.stop_propagation());

        let tools = ui_components::player_dock_tools().id("audiobook-dock-tools").on_click(|_, _, cx| cx.stop_propagation()).child(self.chapters_button(theme, cx)).child(self.description_button(theme, cx)).child(sleep).child(speed).child(close);

        let leading = ui_components::row(0.0).gap(rems(SPACE_SM / 16.0)).h_full().min_w_0().flex_1().child(cover_box(cover, PLAYER_DOCK_HEIGHT_REM)).child(book);
        ui_components::player_dock(leading, transport, tools, false, theme)
            .id("audiobook-dock")
            .debug_selector(|| "audiobook-dock".into())
            .cursor_pointer()
            .on_click(cx.listener(|_, _, _, cx| cx.emit(DockAction::Expand)))
            .child(scrub_track)
            .into_any_element()
    }
}
