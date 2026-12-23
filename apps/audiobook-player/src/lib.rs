#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ui_components::normal_button;

pub use audio_playback::{PlaybackBackend, PlaybackEvent, PlaybackStatus};
use gpui_component::Selectable;
use gpui_component::button::ButtonGroup;
use operation_failure::OperationError as PlaybackError;
use ui_text::text;
use ui_components::settings_control_size_rem;

#[cfg(not(target_arch = "wasm32"))]
use library_backend::BookReader as ReadSeek;
use std::cell::Cell;
use std::rc::Rc;
mod dock;
mod playback;
mod session;
pub use dock::{AudiobookDock, DockAction};
pub use playback::{Playback, PlaybackHost, PlaybackSource};
pub use session::{ActiveAudiobook, PlaybackSession};
#[cfg(not(target_arch = "wasm32"))]
use std::io::SeekFrom;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use gpui::{Anchor, AnyElement, App, Bounds, ClickEvent, DispatchPhase, Image, ImageFormat, MouseButton, MouseMoveEvent, Pixels, SharedString, Styled, Window, canvas, div, prelude::*, px, rems};
use gpui_component::{Placement, WindowExt as _};
use web_time::Instant;

// Stage boundaries also appear on early returns, making failed opens visible
// in the Kobo launcher log without enabling per-sample audio logging.
struct OpeningTiming {
    phase: &'static str,
    started: Instant,
}
impl OpeningTiming {
    fn new(phase: &'static str) -> Self {
        eprintln!("AUDIOBOOK_TIMING phase={phase} event=start");
        Self { phase, started: Instant::now() }
    }
}
impl Drop for OpeningTiming {
    fn drop(&mut self) {
        eprintln!("AUDIOBOOK_TIMING phase={} event=end elapsed_ms={}", self.phase, self.started.elapsed().as_millis());
    }
}
#[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
mod audio_engine;

#[cfg(target_os = "android")]
#[path = "android_audio.rs"]
pub mod android;

// The service bridge and source-reader tests need no Android runtime.
#[cfg(all(test, not(target_arch = "wasm32"), not(target_os = "android")))]
#[path = "android_audio.rs"]
mod android_audio_tests;

#[cfg(target_os = "android")]
pub use android::AudioEngine;
#[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
pub use audio_engine::AudioEngine;
#[cfg(target_arch = "wasm32")]
mod web_audio;
use book_model::{AudiobookChapter, BookLocation, BookTocEntry, ChapterReadStatus};
use gpui_component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_component::{ElementExt, Icon, IconName};
use library_backend::LibraryClient;
use library_model::BookLocator;
use ui_components::Button;
#[cfg(target_arch = "wasm32")]
pub use web_audio::AudioEngine;

const POSITION_SAVE_INTERVAL: Duration = Duration::from_secs(5);
/// Recover small playback-state records after a worker unwinds. Source readers
/// use fallible locks instead: a poisoned reader must not be reused.
#[cfg(not(target_arch = "wasm32"))]
fn lock_state<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    match state.lock() {
        Ok(guard) => guard,
        Err(error) => {
            log::error!("Recovering poisoned audiobook state");
            let guard = error.into_inner();
            state.clear_poison();
            guard
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod lock_tests {
    use super::lock_state;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;

    #[test]
    fn playback_state_remains_available_after_a_worker_unwinds() {
        let state = Mutex::new(42);
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = state.lock().unwrap();
            panic!("worker failed while holding playback state");
        }));
        assert!(state.is_poisoned());
        *lock_state(&state) += 1;
        assert!(!state.is_poisoned());
        assert_eq!(*lock_state(&state), 43);
    }
}
/// How far the transport's two skip controls move. Back is shorter than
/// forward: it is used to hear something again.
const SKIP_BACK_SECONDS: f64 = -15.0;
const SKIP_FORWARD_SECONDS: f64 = 30.0;
/// The speeds offered by the playback menu.
const PLAYBACK_SPEEDS: [f64; 6] = [0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
/// The sleep timer's fixed lengths, in minutes.
const SLEEP_MINUTES: [u64; 5] = [5, 15, 30, 45, 60];

// Browser media callbacks report fractional progress, whereas the library stores
// percentages. Reject invalid media values before they reach persistence.
#[cfg(any(target_arch = "wasm32", test))]
fn browser_position_update(seconds: f64, fraction: f64) -> Option<(Duration, f32)> {
    if !fraction.is_finite() {
        return None;
    }
    let position = Duration::try_from_secs_f64(seconds).ok()?;
    Some((position, (fraction.clamp(0.0, 1.0) * 100.0) as f32))
}

#[derive(Clone)]
struct AudiobookBook {
    title: String,
    author: Option<String>,
    narrator: Option<String>,
    duration: Duration,
    chapters: Vec<AudiobookChapter>,
    cover: Option<Arc<Image>>,
}

/// Persists the narration speed. It belongs to the reader's settings rather
/// than to this session: it describes how someone listens, not what to.
type SaveSpeed = fn(f64, &mut App);

/// What the sleep timer is waiting for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SleepPlan {
    /// A wall clock: it runs down whether or not anything is playing, so a
    /// pause to answer the door does not silently extend the night.
    Until(Instant),
    /// The selected chapter's end. Android retargets it when the active source changes.
    EndOfChapter(usize),
}

impl SleepPlan {
    pub fn deadline(self) -> Option<Instant> {
        match self {
            Self::Until(deadline) => Some(deadline),
            Self::EndOfChapter(_) => None,
        }
    }

    pub fn chapter(self) -> Option<usize> {
        match self {
            Self::EndOfChapter(chapter) => Some(chapter),
            Self::Until(_) => None,
        }
    }

    pub fn label(self, now: Instant, compact: bool) -> SharedString {
        match self {
            Self::Until(deadline) if compact => format!("{}m", deadline.saturating_duration_since(now).as_secs().div_ceil(60)).into(),
            Self::Until(deadline) => format!(text!(audiobook::min), deadline.saturating_duration_since(now).as_secs().div_ceil(60)).into(),
            Self::EndOfChapter(_) if compact => text!(reader::ch).into(),
            Self::EndOfChapter(_) => text!(audiobook::chapter).into(),
        }
    }
}

/// A choice in the sleep timer menu, shared by the compact sheet and the wide
/// dropdown.
#[derive(Clone, Copy)]
pub enum SleepChoice {
    Minutes(u64),
    EndOfChapter,
    Off,
}

impl SleepChoice {
    /// "Off" is only offered while a timer is running.
    fn offered(armed: bool) -> impl Iterator<Item = SleepChoice> {
        SLEEP_MINUTES.into_iter().map(SleepChoice::Minutes).chain([SleepChoice::EndOfChapter]).chain(armed.then_some(SleepChoice::Off))
    }

    fn id(self) -> SharedString {
        match self {
            SleepChoice::Minutes(minutes) => format!("sleep-{minutes}").into(),
            SleepChoice::EndOfChapter => "sleep-chapter".into(),
            SleepChoice::Off => "sleep-off".into(),
        }
    }

    fn label(self) -> SharedString {
        match self {
            SleepChoice::Minutes(minutes) => format!(text!(audiobook::minutes), minutes = minutes).into(),
            SleepChoice::EndOfChapter => text!(audiobook::end_of_chapter).into(),
            SleepChoice::Off => text!(common::off).into(),
        }
    }

    pub fn plan(self, active_chapter: usize) -> Option<SleepPlan> {
        match self {
            SleepChoice::Minutes(minutes) => Some(SleepPlan::Until(Instant::now() + Duration::from_secs(minutes * 60))),
            SleepChoice::EndOfChapter => Some(SleepPlan::EndOfChapter(active_chapter)),
            SleepChoice::Off => None,
        }
    }
}

/// One line of the small-caps title over a row of presets.
const PRESET_TITLE_HEIGHT_REM: f32 = ui_components::TEXT_XS * 1.5;

/// A playback menu's choices, shared by the wide dropdown and compact sheet.
#[derive(Clone)]
pub struct PlaybackMenu<T> {
    id: &'static str,
    title: &'static str,
    choices: Vec<PlaybackChoice<T>>,
    presets: bool,
    /// Further rows of presets shown under these. Once there is more than one
    /// row, every row carries its title and `heading` names the whole sheet.
    below: Vec<PlaybackMenu<T>>,
    heading: Option<&'static str>,
}

#[derive(Clone)]
struct PlaybackChoice<T> {
    id: SharedString,
    label: SharedString,
    checked: bool,
    value: T,
    short_label: Option<SharedString>,
}

pub fn speed_menu(current_rate: f64) -> PlaybackMenu<f64> {
    let choices = PLAYBACK_SPEEDS.into_iter().map(|rate| PlaybackChoice { id: format!("speed-{rate}").into(), label: format_playback_rate(rate).into(), checked: same_rate(rate, current_rate), value: rate, short_label: None }).collect();
    PlaybackMenu { id: "playback-speed", title: text!(common::playback_speed), choices, presets: true, below: Vec::new(), heading: None }
}

pub fn sleep_menu(armed: bool) -> PlaybackMenu<SleepChoice> {
    let choices = SleepChoice::offered(armed)
        .map(|choice| {
            let short_label = match choice {
                SleepChoice::Minutes(minutes) => format!("{minutes}m"),
                SleepChoice::EndOfChapter => text!(audiobook::end).into(),
                SleepChoice::Off => text!(common::off).into(),
            };
            PlaybackChoice { id: choice.id(), label: choice.label(), checked: false, value: choice, short_label: Some(short_label.into()) }
        })
        .collect();
    PlaybackMenu { id: "sleep", title: text!(common::sleep_timer), choices, presets: true, below: Vec::new(), heading: Some(text!(common::sleep_timer)) }
}

pub fn speed_button(id: &'static str, rate: f64, theme: ui_components::BrowserTheme) -> Button {
    ui_components::playback_tool_button(id, format_playback_rate(rate), None, !same_rate(rate, 1.0), theme).tooltip(text!(common::playback_speed))
}

pub fn sleep_button(id: &'static str, plan: Option<SleepPlan>, compact: bool, theme: ui_components::BrowserTheme) -> Button {
    let label = plan.map(|plan| plan.label(Instant::now(), compact)).unwrap_or_else(|| if compact { text!(common::sleep).into() } else { text!(common::sleep_timer).into() });
    ui_components::playback_tool_button(id, label, Some(Icon::empty().path("icons/alarm.svg")), plan.is_some(), theme).tooltip(text!(common::sleep_timer)).when(compact, |button| button.w_auto().px(px(4.0)))
}

impl<T: Copy + 'static> PlaybackMenu<T> {
    pub fn new(id: &'static str, title: &'static str, choices: impl IntoIterator<Item = (T, SharedString, bool)>) -> Self {
        let choices = choices.into_iter().enumerate().map(|(index, (value, label, checked))| PlaybackChoice { id: format!("{id}-{index}").into(), label, checked, value, short_label: None }).collect();
        Self { id, title, choices, presets: false, below: Vec::new(), heading: None }
    }

    pub fn title(mut self, title: &'static str) -> Self {
        self.title = title;
        self
    }

    /// Carry the choices over to another value type, so menus can share one.
    pub fn map<U>(self, convert: impl Fn(T) -> U + Copy) -> PlaybackMenu<U> {
        let choices = self.choices.into_iter().map(|choice| PlaybackChoice { id: choice.id, label: choice.label, checked: choice.checked, value: convert(choice.value), short_label: choice.short_label }).collect();
        PlaybackMenu { id: self.id, title: self.title, choices, presets: self.presets, below: self.below.into_iter().map(|row| row.map(convert)).collect(), heading: self.heading }
    }

    /// Name the sheet that shows several rows, each under its own title.
    pub fn heading(mut self, heading: &'static str) -> Self {
        self.heading = Some(heading);
        self
    }

    /// Show `row`'s choices as another row of presets, under its own title.
    pub fn with_row(mut self, row: PlaybackMenu<T>) -> Self {
        self.below.push(row);
        self
    }

    fn rows(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(&self.below)
    }

    pub fn button(self, button: Button, compact: bool, anchor: Anchor, choose: impl Fn(T, &mut App) + Clone + 'static) -> AnyElement {
        if compact {
            button.on_click(move |_, window, cx| self.clone().open_sheet(window, cx, choose.clone())).into_any_element()
        } else {
            button.dropdown_menu_with_anchor(anchor, move |menu, _, _| self.clone().dropdown(menu, choose.clone())).into_any_element()
        }
    }

    /// Presets fill the row and keep enough width for their labels and padding.
    /// Larger text can scroll horizontally instead of shrinking the controls.
    fn preset_row<H: Fn(&ClickEvent, &mut Window, &mut App) + 'static>(id: &str, title: Option<&'static str>, choices: &[PlaybackChoice<T>], choose: impl Fn(usize, T) -> H, theme: ui_components::BrowserTheme) -> gpui::AnyElement {
        let buttons = choices.iter().enumerate().map(|(index, choice)| {
            let label = choice.short_label.clone().unwrap_or_else(|| choice.label.clone());
            let button = normal_button(choice.id.clone()).h(rems(settings_control_size_rem())).min_w(rems(settings_control_size_rem())).px(rems(0.5)).flex_grow(1.0).flex_shrink_0()
                .border_color(if choice.checked { theme.accent } else { theme.rule })
                .when(choice.short_label.is_some(), |button| button.tooltip(choice.label.clone()))
                .debug_selector({
                    let id = choice.id.to_string();
                    move || id.clone()
                })
                .child(div().text_size(rems(ui_components::TEXT_XS)).whitespace_nowrap().child(label));
            button.selected(choice.checked).on_click(choose(index, choice.value))
        });
        div()
            .id(SharedString::from(format!("{id}-presets")))
            .w_full()
            .flex_none()
            .p(px(ui_components::SPACE_MD))
            .overflow_x_scroll()
            .children(title.map(|title| ui_components::settings_legend(title, theme).h(rems(PRESET_TITLE_HEIGHT_REM)).mb(px(ui_components::SPACE_XS))))
            .child(ButtonGroup::new(SharedString::from(format!("{id}-choices"))).w_full().children(buttons))
            .into_any_element()
    }

    /// The window owns focus, dismissal and layering, so sheets opened from a
    /// short dock cover the reader and consume native Back before navigation.
    fn open_sheet(self, window: &mut Window, cx: &mut App, choose: impl Fn(T, &mut App) + 'static) {
        let choose = Rc::new(choose);
        window.open_sheet_at(Placement::Bottom, cx, move |sheet, window, cx| {
            let theme = ui_components::browser_theme(cx);
            let safe_area = window.insets().effective();
            let rem = f32::from(window.rem_size());
            let usable_height = (window.viewport_size().height - safe_area.top).max(px(0.0));
            let row_height = f32::from(ui_components::choice_row_height(window));
            let header_height = (ui_components::TEXT_MD * rem * 1.5).max(24.0) + 16.0;
            let titled = !self.below.is_empty();
            let preset_rows = self.rows().count() as f32;
            let title_height = if titled { PRESET_TITLE_HEIGHT_REM * rem + ui_components::SPACE_XS } else { 0.0 };
            let choices_height = if self.presets { preset_rows * (settings_control_size_rem() * rem + ui_components::SPACE_MD * 2.0 + title_height) } else { row_height * self.choices.len() as f32 };
            let height = (header_height + choices_height + f32::from(safe_area.bottom) + 1.0).min(f32::from(usable_height) * 0.8);
            let on_choose = |value| {
                let choose = choose.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    cx.stop_propagation();
                    window.close_sheet(cx);
                    choose(value, cx);
                }
            };
            let content = if self.presets {
                let rows = self.rows().map(|row| Self::preset_row(row.id, titled.then_some(row.title), &row.choices, |_, value| on_choose(value), theme));
                ui_components::column(0.0).children(rows).into_any_element()
            } else {
                let rows = self.choices.iter().map(|choice| {
                    ui_components::choice_row_button(choice.id.clone(), choice.label.clone(), choice.checked, theme)
                        .debug_selector({
                            let id = choice.id.to_string();
                            move || id.clone()
                        })
                        .on_click(on_choose(choice.value))
                });
                ui_components::column(0.0).children(rows).into_any_element()
            };
            sheet
                .title(div().text_size(rems(ui_components::TEXT_MD)).child(self.heading.unwrap_or(self.title)))
                .size(px(height))
                .resizable(false)
                .p_0()
                .bg(theme.page_bg)
                .border_color(theme.border)
                .child(div().w_full().flex().flex_col().border_t_1().border_color(theme.rule).child(content))
        });
    }

    fn dropdown(self, mut menu: PopupMenu, choose: impl Fn(T, &mut App) + Clone + 'static) -> PopupMenu {
        if self.presets {
            let titled = !self.below.is_empty();
            menu = menu.min_w(px(320.0)).when_some(self.heading, |menu, heading| menu.label(heading));
            for row in self.rows() {
                let title = titled.then_some(row.title);
                let selected = Rc::new(Cell::new(row.choices.iter().position(|choice| choice.checked).unwrap_or(0)));
                let render_selected = selected.clone();
                let choices: Rc<[PlaybackChoice<T>]> = row.choices.clone().into();
                let activate = choices.clone();
                let id = row.id;
                let choose = choose.clone();
                // The child records the clicked preset. The enclosing menu item
                // applies it and uses the popup's normal selection dismissal.
                menu = menu.item(
                    PopupMenuItem::element(move |_, cx| {
                        let selected = render_selected.clone();
                        Self::preset_row(
                            id,
                            title,
                            &choices,
                            move |index, _| {
                                let selected = selected.clone();
                                move |_, _, _| selected.set(index)
                            },
                            ui_components::browser_theme(cx),
                        )
                    })
                    .on_click(move |_, _, cx| {
                        if let Some(choice) = activate.get(selected.get()) {
                            choose(choice.value, cx);
                        }
                    }),
                );
            }
            return menu;
        }
        for choice in self.choices {
            let choose = choose.clone();
            menu = menu.item(ui_components::menu_item(choice.label, move |_, _, cx| choose(choice.value, cx)).checked(choice.checked));
        }
        menu
    }
}

pub fn format_playback_rate(rate: f64) -> String {
    let formatted = format!("{rate:.2}");
    format!("{}×", formatted.trim_end_matches('0').trim_end_matches('.'))
}

fn active_chapter_index(chapters: &[AudiobookChapter], position: Duration) -> usize {
    chapters.iter().rposition(|chapter| chapter.start() <= position).unwrap_or(0)
}

fn clamp_position(position: Duration, duration: Duration) -> Duration {
    position.min(duration)
}

fn previous_chapter_position(chapters: &[AudiobookChapter], position: Duration) -> Duration {
    let index = active_chapter_index(chapters, position);
    let chapter_start = chapters.get(index).map(|chapter| chapter.start()).unwrap_or_default();
    if position.saturating_sub(chapter_start) > Duration::from_secs(3) { chapter_start } else { chapters.get(index.saturating_sub(1)).map(|chapter| chapter.start()).unwrap_or_default() }
}

fn next_chapter_position(chapters: &[AudiobookChapter], position: Duration, duration: Duration) -> Duration {
    chapters.get(active_chapter_index(chapters, position) + 1).map(|chapter| chapter.start()).unwrap_or(duration)
}

fn relative_seek_position(position: Duration, seconds: f64, duration: Duration) -> Duration {
    if !seconds.is_finite() {
        return position.min(duration);
    }
    Duration::from_secs_f64((position.as_secs_f64() + seconds).clamp(0.0, duration.as_secs_f64()))
}

fn tempo_for(rate: f64) -> Result<f32, String> {
    if !rate.is_finite() {
        return Err("playback rate must be finite".to_owned());
    }
    Ok(rate as f32)
}

fn position_save_due(previous: Option<Duration>, position: Duration) -> bool {
    previous.is_none_or(|previous| previous.abs_diff(position) >= POSITION_SAVE_INTERVAL)
}

fn position_save_required(previous: Option<Duration>, position: Duration, force: bool) -> bool {
    previous != Some(position) && (force || position_save_due(previous, position))
}

fn playback_progress(position: Duration, duration: Duration) -> f32 {
    if duration.is_zero() {
        return 0.0;
    }
    (position.as_secs_f64() / duration.as_secs_f64() * 100.0).clamp(0.0, 100.0) as f32
}

fn chapter_position_at_fraction(start: Duration, end: Duration, fraction: f32) -> Duration {
    if !fraction.is_finite() {
        return start;
    }
    start + end.saturating_sub(start).mul_f32(fraction.clamp(0.0, 1.0))
}

/// Whether two speeds are the same offered step. Playback rates are a short
/// list of round numbers, so exact comparison is what is meant.
fn same_rate(left: f64, right: f64) -> bool {
    (left - right).abs() < f64::EPSILON
}

fn format_time(duration: Duration) -> String {
    #[cfg(feature = "kobo")]
    {
        format!(text!(audiobook::min), duration.as_secs() / 60)
    }
    #[cfg(not(feature = "kobo"))]
    {
        let seconds = duration.as_secs();
        let hours = seconds / 3600;
        let minutes = (seconds % 3600) / 60;
        let seconds = seconds % 60;
        if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
    }
}

fn chapter_display_title(title: &str) -> String {
    let title = title.trim();
    for separator in [" - ", " – ", " — "] {
        if let Some((name, suffix)) = title.rsplit_once(separator)
            && is_timestamp(suffix)
        {
            return name.trim().to_owned();
        }
    }
    title.to_owned()
}

fn is_timestamp(value: &str) -> bool {
    let parts = value.split(':').collect::<Vec<_>>();
    if !(2..=3).contains(&parts.len()) || parts.iter().any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit())) {
        return false;
    }
    parts[parts.len() - 2].parse::<u64>().is_ok_and(|minutes| minutes < 60) && parts[parts.len() - 1].parse::<u64>().is_ok_and(|seconds| seconds < 60)
}

impl PlaybackEvent<AudioEngine> for () {
    fn playback_state(&self, backend: &mut AudioEngine) -> Result<Option<PlaybackStatus>, PlaybackError> {
        #[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
        backend.refresh_output();
        if let Some(error) = backend.take_error() {
            return Err(error);
        }
        #[cfg(target_os = "android")]
        if backend.released() {
            return Ok(Some(PlaybackStatus::Stopped));
        }
        // A file ending is a content boundary. The source decides whether to
        // advance or pause; it is not an external pause of the whole book.
        #[cfg(not(target_arch = "wasm32"))]
        if backend.finished() && !backend.playback_requested() {
            return Ok(None);
        }
        Ok(Some(if backend.playback_requested() { PlaybackStatus::Running } else { PlaybackStatus::Paused }))
    }
}
