use crate::{PlaybackBackend, PlaybackError, PlaybackEvent, PlaybackStatus, SleepChoice, SleepPlan};
use gpui::{App, Context, Global, Task};
use std::{
    cell::{Cell, RefCell},
    ops::Deref,
    rc::{Rc, Weak},
    time::Duration,
};
use ui_components::user_facing_error;
use ui_text::text;
#[cfg(not(target_os = "android"))]
use web_time::Instant;

/// Connects source preparation to its view; Playback drives transport.
pub trait PlaybackHost: Sized + 'static {
    type Source: PlaybackSource;
    fn playback(&mut self) -> &mut Playback<Self::Source>;
    fn prepare_playback(&mut self, _cx: &mut Context<Self>) {}
    fn sync_playback(&mut self, _cx: &mut Context<Self>) {}
    fn should_notify_playback(&mut self) -> bool {
        true
    }
}

enum Update {
    #[cfg(not(target_os = "android"))]
    Pause,
    Gain(f32),
    Changed,
}

struct Registration {
    status: Cell<PlaybackStatus>,
    chapter: Cell<Option<usize>>,
    apply: Box<dyn Fn(Update, &mut App)>,
}

impl Registration {
    // Handoffs and timer updates run after the current view update. A removed
    // source disappears before its callback can touch a replacement view.
    fn update(self: &Rc<Self>, update: Update, cx: &mut App) {
        let source = Rc::downgrade(self);
        cx.defer(move |cx| {
            if let Some(source) = source.upgrade() {
                #[cfg(not(target_os = "android"))]
                if matches!(update, Update::Pause) && source.status.get() != PlaybackStatus::Paused {
                    return;
                }
                (source.apply)(update, cx);
            }
        });
    }
}

/// Content preparation and progress, independent of output transport.
pub trait PlaybackSource {
    type Backend: PlaybackBackend;
    fn stopped(&mut self, backend: Option<&Self::Backend>);
}

/// Owns the source and its lifetime; transport and sleep decisions are shared.
pub struct Playback<S: PlaybackSource> {
    events: Option<Task<()>>,
    /// Source-specific content operations; use Playback for transport.
    pub source: S,
    pub backend: Option<S::Backend>,
    pub error: Option<String>,
    state: Rc<Registration>,
    controller: Rc<RefCell<PlaybackController>>,
}

#[derive(Default)]
struct PlaybackController {
    active: Weak<Registration>,
    task: Option<Task<()>>,
    #[cfg(not(target_os = "android"))]
    plan: Option<SleepPlan>,
}

#[derive(Default)]
struct SharedPlayback(Rc<RefCell<PlaybackController>>);
impl Global for SharedPlayback {}

impl PlaybackController {
    fn select(&mut self, source: &Rc<Registration>, cx: &mut App) {
        if self.active.ptr_eq(&Rc::downgrade(source)) {
            return;
        }
        if let Some(previous) = self.active.upgrade() {
            // Android's service switches the actual player and reports the old
            // source's pause. The UI only selects which dock observes its timer.
            #[cfg(not(target_os = "android"))]
            {
                if previous.status.get() == PlaybackStatus::Running {
                    previous.status.set(PlaybackStatus::Paused);
                    previous.update(Update::Pause, cx);
                }
                previous.update(Update::Gain(1.0), cx);
            }
            previous.update(Update::Changed, cx);
        }
        self.active = Rc::downgrade(source);
        #[cfg(not(target_os = "android"))]
        if matches!(self.plan, Some(SleepPlan::EndOfChapter(_)))
            && let Some(chapter) = source.chapter.get()
        {
            self.plan = Some(SleepPlan::EndOfChapter(chapter));
        }
        source.update(Update::Changed, cx);
    }

    fn clear_sleep(&mut self) {
        #[cfg(target_os = "android")]
        let _ = crate::android::clear_sleep_if_idle();
        #[cfg(not(target_os = "android"))]
        {
            self.plan = None;
            self.task = None;
        }
    }

    #[cfg(not(target_os = "android"))]
    fn tick(&mut self, chapter_remaining: Option<Duration>, cx: &mut App) {
        let Some(source) = self.active.upgrade() else {
            self.clear_sleep();
            return;
        };
        let remaining = match self.plan {
            Some(SleepPlan::Until(deadline)) => Some(deadline.saturating_duration_since(Instant::now())),
            Some(SleepPlan::EndOfChapter(target)) => match source.chapter.get() {
                Some(chapter) if chapter > target => Some(Duration::ZERO),
                Some(chapter) if chapter == target => chapter_remaining,
                _ => None,
            },
            None => None,
        };
        if let Some(remaining) = remaining {
            if remaining.is_zero() {
                self.expire(cx);
            } else {
                source.update(Update::Gain((remaining.as_secs_f32() / 30.0).clamp(0.0, 1.0)), cx);
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    fn expire(&mut self, cx: &mut App) {
        self.clear_sleep();
        if let Some(source) = self.active.upgrade() {
            if source.status.get() != PlaybackStatus::Stopped {
                source.status.set(PlaybackStatus::Paused);
                source.update(Update::Pause, cx);
            }
            source.update(Update::Gain(1.0), cx);
            source.update(Update::Changed, cx);
        }
    }
}

impl<S: PlaybackSource> Playback<S> {
    pub fn state(&self) -> PlaybackStatus {
        self.state.status.get()
    }

    pub fn stop(&mut self) {
        if self.is_active() {
            if let Some(backend) = &self.backend {
                backend.stop();
            }
            self.stopped();
        }
    }

    pub fn with_source<T: PlaybackHost<Source = S>>(source: S, cx: &mut Context<T>) -> Self {
        #[cfg(target_os = "android")]
        let first = !cx.has_global::<SharedPlayback>();
        let controller = cx.default_global::<SharedPlayback>().0.clone();
        #[cfg(target_os = "android")]
        if first {
            let state = Rc::downgrade(&controller);
            let updates = crate::android::watch_sleep();
            controller.borrow_mut().task = Some(cx.spawn(async move |_, cx| {
                while updates.recv().await.is_ok() {
                    let Some(state) = state.upgrade() else {
                        break;
                    };
                    if let Some(source) = state.borrow().active.upgrade() {
                        cx.update(|cx| source.update(Update::Changed, cx));
                    }
                }
            }));
        }
        let owner = cx.entity().downgrade();
        let state = Rc::new(Registration {
            status: Cell::new(PlaybackStatus::Stopped),
            chapter: Cell::new(None),
            apply: Box::new(move |update, cx| {
                let _ = owner.update(cx, |owner, cx| {
                    match update {
                        #[cfg(not(target_os = "android"))]
                        Update::Pause => {
                            owner.playback().apply_playing(false);
                        }
                        Update::Gain(gain) => {
                            if let Some(backend) = &owner.playback().backend {
                                backend.set_gain(gain);
                            }
                            return;
                        }
                        Update::Changed => {}
                    }
                    owner.sync_playback(cx);
                    cx.notify();
                });
            }),
        });
        Self { events: None, source, backend: None, error: None, state, controller }
    }

    /// Connect prepared output, applying the latest transport intent before observing it.
    /// The handler returns false when an event needs no playback/UI update.
    pub fn connect<E: PlaybackEvent<S::Backend> + 'static, T: PlaybackHost<Source = S>>(
        &mut self, backend: S::Backend, events: async_channel::Receiver<E>, cx: &mut Context<T>, handle: impl Fn(&mut T, E, &mut Context<T>) -> bool + 'static,
    ) {
        self.backend = Some(backend);
        self.apply_playing(self.is_running());
        self.events = Some(cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this
                    .update(cx, |source, cx| {
                        if source.playback().is_active() {
                            let observed = source.playback().backend.as_mut().map(|backend| event.playback_state(backend));
                            match observed {
                                Some(Ok(Some(PlaybackStatus::Stopped))) => source.playback().stopped(),
                                Some(Ok(Some(status))) => source.playback().observe_running(status == PlaybackStatus::Running, cx),
                                Some(Err(error)) => source.playback().fail(user_facing_error(&error, text!(audiobook::playback_failed))),
                                _ => {}
                            }
                        }
                        if handle(source, event, cx) {
                            if source.playback().is_running() {
                                source.prepare_playback(cx);
                            }
                            // Chapter limits apply after transport and content changes.
                            source.sync_playback(cx);
                            if source.should_notify_playback() {
                                cx.notify();
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    pub fn is_active(&self) -> bool {
        self.state.status.get() != PlaybackStatus::Stopped
    }
    pub fn is_running(&self) -> bool {
        self.state.status.get() == PlaybackStatus::Running
    }
    pub fn is_paused(&self) -> bool {
        self.state.status.get() == PlaybackStatus::Paused
    }

    /// Backend observations update intent without replaying system commands.
    pub fn observe_running(&self, running: bool, cx: &mut App) {
        self.state.status.set(if running { PlaybackStatus::Running } else { PlaybackStatus::Paused });
        if running {
            self.controller.borrow_mut().select(&self.state, cx);
        }
    }

    pub fn play<T: PlaybackHost<Source = S>>(source: &mut T, cx: &mut Context<T>) {
        Self::set_playing(source, true, cx);
    }
    pub fn toggle<T: PlaybackHost<Source = S>>(source: &mut T, cx: &mut Context<T>) {
        let playing = !source.playback().is_running();
        Self::set_playing(source, playing, cx);
    }
    fn set_playing<T: PlaybackHost<Source = S>>(source: &mut T, playing: bool, cx: &mut Context<T>) {
        source.playback().observe_running(playing, cx);
        if playing {
            source.prepare_playback(cx);
        }
        source.sync_playback(cx);
        let running = source.playback().is_running();
        source.playback().apply_playing(running);
        cx.notify();
    }

    pub(super) fn apply_playing(&mut self, playing: bool) {
        if let Some(backend) = &self.backend
            && let Err(error) = backend.set_playing(playing)
        {
            self.fail(user_facing_error(&error, text!(audiobook::playback_failed)));
        }
    }
    pub fn fail(&mut self, message: impl Into<String>) {
        if self.is_active() {
            if let Some(backend) = &self.backend {
                let _ = backend.set_playing(false);
            }
            self.state.status.set(PlaybackStatus::Paused);
        }
        self.error = Some(message.into());
    }

    /// Record a backend stop without issuing another transport command.
    fn stopped(&mut self) {
        self.events = None;
        self.source.stopped(self.backend.as_ref());
        self.backend = None;
        self.error = None;
        self.state.status.set(PlaybackStatus::Stopped);
        let mut controller = self.controller.borrow_mut();
        if controller.active.ptr_eq(&Rc::downgrade(&self.state)) {
            controller.clear_sleep();
            controller.active = Weak::new();
        }
    }

    pub fn sleep_plan(&self) -> Option<SleepPlan> {
        let controller = self.controller.borrow();
        if !controller.active.ptr_eq(&Rc::downgrade(&self.state)) {
            return None;
        }
        #[cfg(target_os = "android")]
        {
            crate::android::sleep_plan()
        }
        #[cfg(not(target_os = "android"))]
        {
            controller.plan
        }
    }

    pub fn choose_sleep(&self, choice: SleepChoice, chapter: Option<usize>, cx: &mut App) -> Result<(), PlaybackError> {
        self.state.chapter.set(chapter);
        let controller = &self.controller;
        {
            let mut controller = controller.borrow_mut();
            let source = controller.active.upgrade().unwrap_or_else(|| self.state.clone());
            controller.select(&source, cx);
            #[cfg(target_os = "android")]
            crate::android::set_sleep(choice)?;
            #[cfg(not(target_os = "android"))]
            {
                controller.plan = choice.plan(source.chapter.get().unwrap_or_default());
            }
            source.update(Update::Gain(1.0), cx);
            source.update(Update::Changed, cx);
        }
        #[cfg(not(target_os = "android"))]
        {
            let state = Rc::downgrade(controller);
            let task = controller.borrow().plan.and_then(SleepPlan::deadline).map(|until| {
                cx.spawn(async move |cx| {
                    loop {
                        cx.background_executor().timer(until.saturating_duration_since(Instant::now()).min(Duration::from_secs(60))).await;
                        let Some(state) = state.upgrade() else {
                            break;
                        };
                        if cx.update(|cx| {
                            let mut state = state.borrow_mut();
                            state.tick(None, cx);
                            if let Some(source) = state.active.upgrade() {
                                source.update(Update::Changed, cx);
                            }
                            state.plan.is_none()
                        }) {
                            break;
                        }
                    }
                })
            });
            controller.borrow_mut().task = task;
        }
        Ok(())
    }

    /// Ordered chapter key and its remaining playback time; text reports the
    /// exact boundary through finish_chapter instead of estimating a duration.
    pub fn progress(&self, chapter: usize, remaining: Option<Duration>, cx: &mut App) {
        #[cfg(not(target_os = "android"))]
        let first = self.state.chapter.get().is_none();
        self.state.chapter.set(Some(chapter));
        #[cfg(not(target_os = "android"))]
        {
            let mut controller = self.controller.borrow_mut();
            if controller.active.ptr_eq(&Rc::downgrade(&self.state)) {
                if first && matches!(controller.plan, Some(SleepPlan::EndOfChapter(_))) {
                    controller.plan = Some(SleepPlan::EndOfChapter(chapter));
                    self.state.update(Update::Changed, cx);
                }
                controller.tick(remaining, cx);
            }
        }
        #[cfg(target_os = "android")]
        let _ = (cx, remaining);
    }

    pub fn chapter_limit(&self) -> Option<usize> {
        self.sleep_plan().and_then(SleepPlan::chapter)
    }

    pub fn finish_chapter<T: PlaybackHost<Source = S>>(source: &mut T, _cx: &mut Context<T>) {
        let Some(_chapter) = source.playback().chapter_limit() else { return };
        #[cfg(target_os = "android")]
        if let Some(backend) = &source.playback().backend {
            backend.chapter_finished(_chapter);
        }
        #[cfg(not(target_os = "android"))]
        source.playback().controller.borrow_mut().expire(_cx);
    }
}

impl<S: PlaybackSource> Deref for Playback<S> {
    type Target = S;
    fn deref(&self) -> &S {
        &self.source
    }
}

impl<S: PlaybackSource> Drop for Playback<S> {
    fn drop(&mut self) {
        self.stop();
    }
}
