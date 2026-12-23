//! Per-window composition for the library and book reader.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ui_text::text;

use std::path::PathBuf;
mod keyboard;
#[cfg(feature = "kobo")]
mod kobo_bar;
mod panes;
mod playback;
pub use panes::ApplicationRoot;

use std::rc::Rc;

use app::{AppClient, NotificationLease};
use browser_ui::{AppServices, BrowserRoot, NavigationSession, OpenBookRequested, ReaderSession, SaveNavigationSession, WindowSession};
use gpui::prelude::*;
use gpui::{AnyView, App, Context, Entity, FocusHandle, Focusable, IntoElement, Render, SharedString, Subscription, Window, div};
#[cfg(all(not(feature = "mobile"), any(target_family = "wasm", target_os = "linux", target_os = "macos", target_os = "windows")))]
use gpui::{MouseButton, MouseDownEvent, NavigationDirection, canvas};
#[cfg(all(target_os = "linux", not(feature = "mobile")))]
use gpui::{MouseMoveEvent, px};
use gpui_component::{WindowExt, notification::Notification};
use gpui_image_eviction::trim_unused_images_after_transition;
use library_model::{BookLocator, LibraryId, ReaderDestination};
use reader_ui::{PreparedBook, PreparedReader, ReaderOpenError, ReaderPreparation, ReaderView};

use uuid::Uuid;

enum ReaderState {
    Pending(ReaderSession),
    Open { request: Uuid, session: ReaderSession, view: Entity<ReaderView> },
}

#[cfg(all(target_os = "linux", not(feature = "mobile")))]
const NATIVE_TITLEBAR_HOVER_HEIGHT: gpui::Pixels = px(34.0);

/// One cancellable request owns resolution, preparation and installation.
struct Opening {
    id: Uuid,
    _task: gpui::Task<()>,
}

struct AudiobookSurface {
    locator: BookLocator,
    session: Entity<reader_ui::PlaybackSession>,
    dock: Entity<reader_ui::AudiobookDock>,
    /// The expanded player page.
    player: Entity<reader_ui::AudiobookDock>,
}

fn active_reader_library_is_missing(active_library: Option<&LibraryId>, contains_library: impl FnOnce(&LibraryId) -> bool) -> bool {
    active_library.is_some_and(|library_id| !contains_library(library_id))
}

type NativeBackOverlay = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

/// Owns one pane and switches between its browser and reader.
pub(crate) struct ApplicationPane {
    #[cfg(feature = "kobo")]
    device_bar: Entity<kobo_bar::KoboDeviceBar>,
    save_navigation_session: SaveNavigationSession,
    last_saved_navigation: Option<NavigationSession>,
    browser: Entity<BrowserRoot>,
    backend: AppClient,
    reader: Option<ReaderState>,
    #[cfg(all(target_os = "linux", not(feature = "mobile")))]
    window_titlebar_visible: bool,
    #[cfg(all(target_os = "linux", not(feature = "mobile")))]
    native_decorations_visible: bool,
    #[cfg(all(target_os = "linux", not(feature = "mobile")))]
    titlebar_reveal_armed: bool,
    #[cfg(all(target_os = "linux", not(feature = "mobile")))]
    native_pointer_left_client: bool,
    audiobook: Option<AudiobookSurface>,
    /// Kept while playback restores, so a saved expanded player reopens.
    audiobook_expanded: bool,
    playback: Entity<playback::PlaybackController>,
    opening: Option<Opening>,
    opening_focus: FocusHandle,
    application_title: SharedString,
    _browser_subscription: Subscription,
    split_enabled: bool,
    notification_interest: Option<NotificationLease>,
}

impl ApplicationPane {
    #[cfg(test)]
    fn new(
        services: AppServices, session: WindowSession, backend: AppClient, application_title: impl Into<SharedString>, playback_restore_path: Option<PathBuf>, #[cfg(feature = "kobo")] kobo_auto_rotate: bool, window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_playback(
            services,
            session,
            backend,
            application_title,
            playback_restore_path,
            None,
            #[cfg(feature = "kobo")]
            kobo_auto_rotate,
            window,
            cx,
        )
    }

    pub fn open_window_target(&mut self, target: browser_ui::NewWindowTarget, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            browser_ui::NewWindowTarget::Book { locator, title } => {
                self.open_book(locator, title, None, window, cx);
            }
            browser_ui::NewWindowTarget::Folder { library_id, directory_id, title } => {
                self.browser.update(cx, |browser, cx| browser.open_folder(library_id, directory_id, title, window, cx));
            }
            browser_ui::NewWindowTarget::Subject { library_id, location, label } => {
                self.browser.update(cx, |browser, cx| browser.open_subject(library_id, location, label, window, cx));
            }
        }
    }

    pub(crate) fn new_with_playback(
        services: AppServices, session: WindowSession, backend: AppClient, application_title: impl Into<SharedString>, playback_restore_path: Option<PathBuf>, playback_controller: Option<Entity<playback::PlaybackController>>,
        #[cfg(feature = "kobo")] kobo_auto_rotate: bool, window: &mut Window, cx: &mut Context<Self>,
    ) -> Self {
        #[cfg(feature = "kobo")]
        let kobo_bar_services = services.clone();
        let browser = cx.new(|cx| BrowserRoot::new(services.clone(), session.initial.clone(), window, cx));
        let browser_subscription = cx.observe_in(&browser, window, |root, browser, window, cx| {
            let active_library = root.reader_session().map(|reader| reader.locator.library_id());
            let active_removed = active_reader_library_is_missing(active_library, |library_id| browser.read(cx).contains_library(library_id, cx));
            if active_removed {
                root.return_to_library(window, cx);
            }
            root.save_navigation(cx);
        });
        cx.subscribe_in(&browser, window, |root, _, request: &browser_ui::PaneRequest, window, cx| match request {
            browser_ui::PaneRequest::Browse => root.return_to_library(window, cx),
            request => cx.emit(request.clone()),
        })
        .detach();
        cx.subscribe_in(&browser, window, |root, _, request: &OpenBookRequested, window, cx| {
            root.open_book(request.locator.clone(), request.title.clone(), request.destination.clone(), window, cx);
        })
        .detach();
        cx.observe_window_activation(window, |root, window, _| root.update_notification_interest(window)).detach();
        let playback = playback_controller.unwrap_or_else(|| playback::PlaybackController::shared(backend.clone(), playback_restore_path, cx));
        cx.observe_in(&playback, window, |root, _, window, cx| root.sync_playback(window, cx)).detach();
        let mut root = Self {
            #[cfg(feature = "kobo")]
            device_bar: cx.new(|cx| kobo_bar::KoboDeviceBar::new(kobo_bar_services, kobo_auto_rotate, window, cx)),
            reader: session.initial.reader.filter(|reader| browser.read(cx).contains_library(reader.locator.library_id(), cx)).map(ReaderState::Pending),
            audiobook_expanded: session.initial.audiobook_expanded,
            save_navigation_session: session.save,
            last_saved_navigation: None,
            browser,
            backend,
            #[cfg(all(target_os = "linux", not(feature = "mobile")))]
            window_titlebar_visible: false,
            #[cfg(all(target_os = "linux", not(feature = "mobile")))]
            native_decorations_visible: false,
            #[cfg(all(target_os = "linux", not(feature = "mobile")))]
            titlebar_reveal_armed: true,
            #[cfg(all(target_os = "linux", not(feature = "mobile")))]
            native_pointer_left_client: false,
            application_title: application_title.into(),
            _browser_subscription: browser_subscription,
            split_enabled: false,
            notification_interest: None,
            audiobook: None,
            playback,
            opening: None,
            opening_focus: cx.focus_handle(),
        };
        root.update_notification_interest(window);
        root.sync_playback(window, cx);
        root.save_navigation(cx);
        if let Some(reader) = root.reader_session().cloned() {
            cx.defer_in(window, move |root, window, cx| root.restore_reader(reader, window, cx));
        }
        root
    }

    fn reader_session(&self) -> Option<&ReaderSession> {
        match &self.reader {
            Some(ReaderState::Pending(session) | ReaderState::Open { session, .. }) => Some(session),
            None => None,
        }
    }

    fn reader_view(&self) -> Option<&Entity<ReaderView>> {
        match &self.reader {
            Some(ReaderState::Open { view, .. }) => Some(view),
            _ => None,
        }
    }

    /// Persistence is derived from the browser and reader owners. The saved
    /// value is only retained to suppress redundant writes.
    fn save_navigation(&mut self, cx: &mut App) {
        let mut snapshot = self.browser.read(cx).navigation_session(cx);
        snapshot.reader = self.reader_session().cloned();
        snapshot.audiobook_expanded = self.audiobook_expanded;
        if self.last_saved_navigation.as_ref() != Some(&snapshot) {
            self.last_saved_navigation = Some(snapshot.clone());
            (self.save_navigation_session)(snapshot, cx);
        }
    }

    fn restore_reader(&mut self, reader: ReaderSession, window: &mut Window, cx: &mut Context<Self>) {
        if self.opening.is_some() || !matches!(&self.reader, Some(ReaderState::Pending(pending)) if pending == &reader) {
            return;
        }
        self.start_open(reader.locator, reader.title, None, true, window, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn import_and_open_path(&mut self, name: String, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.browser.update(cx, |browser, cx| browser.import_and_open_path(name, path, window, cx));
    }

    pub fn incoming_import_failed(&mut self, error: std::io::Error, window: &mut Window, cx: &mut Context<Self>) {
        self.browser.update(cx, |browser, cx| browser.incoming_import_failed(error, window, cx));
    }

    fn begin_opening(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Uuid {
        self.opening = None;
        self.opening_focus.focus(window, cx);
        Uuid::new_v4()
    }

    fn is_opening(&self, id: Uuid) -> bool {
        self.opening.as_ref().is_some_and(|opening| opening.id == id)
    }

    fn open_reader_link(&mut self, link: library_model::ReaderLink, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.reader, Some(ReaderState::Pending(_))) {
            self.reader = None;
        }
        let id = self.begin_opening(window, cx);
        let backend = self.backend.clone();
        let task = cx.spawn(async move |root, cx| {
            let fallback = text!(common::could_not_open_this_reader_link);
            let result = async {
                let library_id = *link.locator.library_id();
                if !backend.management.libraries().await.map_err(|error| ui_components::user_facing_error(&error, fallback))?.iter().any(|entry| *entry.library_id() == library_id) {
                    return Err(text!(common::this_link_refers_to_a_library_that_is_not_configured_on_this));
                }
                let library = backend.management.open_library(library_id).await.map_err(|error| ui_components::user_facing_error(&error, fallback))?;
                let book = link.locator.book_id();
                let mut anchor = link.anchor;
                if let Some(annotation_id) = link.annotation_id {
                    match library.annotation(book, annotation_id).await {
                        Ok(Some(annotation)) => anchor = annotation.anchor,
                        Ok(None) => {}
                        Err(error) => log::warn!("could not resolve linked annotation; using its saved passage: {error}"),
                    }
                }
                let reused = root
                    .update_in(cx, |root, window, cx| {
                        if !root.is_opening(id) {
                            return true;
                        }
                        let Some(ReaderState::Open { session, view: reader, .. }) = &root.reader else { return false };
                        if session.locator != link.locator {
                            return false;
                        }
                        if let Err(message) = reader.update(cx, |reader, cx| reader.open_annotation_anchor(&anchor, window, cx)) {
                            window.push_notification(Notification::error(message), cx);
                        }
                        root.opening = None;
                        cx.notify();
                        true
                    })
                    .map_err(|error| {
                        log::warn!("could not update the reader window: {error}");
                        fallback
                    })?;
                if reused {
                    return Ok(());
                }
                let title = library.book_detail(book).await.map_err(|error| ui_components::user_facing_error(&error, fallback))?.book.title;
                root.update_in(cx, |root, window, cx| {
                    if root.is_opening(id) {
                        root.open_book(link.locator, title, Some(ReaderDestination::Annotation(anchor)), window, cx);
                    }
                })
                .map_err(|error| {
                    log::warn!("could not update the reader window: {error}");
                    fallback
                })?;
                Ok(())
            }
            .await;
            if let Err(error) = result {
                let _ = root.update_in(cx, |root, window, cx| {
                    if root.is_opening(id) {
                        root.opening = None;
                        window.push_notification(Notification::error(error), cx);
                        cx.notify();
                    }
                });
            }
        });
        self.opening = Some(Opening { id, _task: task });
        self.save_navigation(cx);
        cx.notify();
    }

    pub fn open_book(&mut self, locator: BookLocator, title: String, destination: Option<ReaderDestination>, window: &mut Window, cx: &mut Context<Self>) {
        self.start_open(locator, title, destination, false, window, cx);
    }

    fn start_open(&mut self, locator: BookLocator, title: String, destination: Option<ReaderDestination>, restoring: bool, window: &mut Window, cx: &mut Context<Self>) {
        if browser_ui::library_is_being_removed(*locator.library_id(), cx) {
            return;
        }
        let audio_request = self.playback.update(cx, |controller, _| controller.reserve_open());
        let audio_position = destination.as_ref().and_then(ReaderDestination::audiobook_position);
        if !restoring && self.playback.update(cx, |controller, cx| controller.activate_current(audio_request, &locator, audio_position, cx)) {
            self.opening = None;
            if matches!(self.reader, Some(ReaderState::Pending(_))) {
                self.reader = None;
            }
            self.sync_playback(window, cx);
            self.save_navigation(cx);
            return;
        }
        let id = self.begin_opening(window, cx);
        // A book opened from elsewhere, such as a notification, is not left under the player.
        if !restoring {
            self.audiobook_expanded = false;
        }
        self.reader = Some(ReaderState::Pending(ReaderSession { locator: locator.clone(), title: title.clone() }));
        window.set_window_title(&title);
        if ui_components::uses_mobile_reader_controls(window) {
            cx.set_system_bars_visible(true);
        }
        let management = self.backend.management.clone();
        let preparation = ReaderPreparation::new(window, cx);
        let task = cx.spawn(async move |root, cx| {
            let result = async {
                let library = Rc::new(management.open_library(*locator.library_id()).await?);
                let (locator, book) = preparation.load(locator, title.clone(), &library, destination, cx).await?;
                Ok::<_, ReaderOpenError>((locator, library, book))
            }
            .await;
            let _ = root.update_in(cx, |root, window, cx| {
                if !root.is_opening(id) {
                    return;
                }
                root.opening = None;
                match result {
                    Ok((locator, library, PreparedBook::Document(prepared))) => {
                        root.playback.update(cx, |controller, cx| controller.prepare_open(audio_request, &locator, cx));
                        root.install_reader(id, locator, title, library, prepared, window, cx);
                    }
                    Ok((locator, library, PreparedBook::Audiobook(resolved))) => {
                        root.reader = None;
                        if !restoring && root.playback.update(cx, |controller, cx| controller.prepare_open(audio_request, &locator, cx)) {
                            let session = reader_ui::open_audiobook(locator.clone(), library.as_ref().clone(), resolved, audio_position, cx);
                            root.playback.update(cx, |controller, cx| controller.replace(locator, title, session, &library, cx));
                            root.sync_playback(window, cx);
                        }
                        root.save_navigation(cx);
                        cx.notify();
                    }
                    Err(error) => root.book_open_failed(&title, error, window, cx),
                }
            });
        });
        self.opening = Some(Opening { id, _task: task });
        self.save_navigation(cx);
        cx.notify();
    }

    fn install_reader(&mut self, request: Uuid, locator: BookLocator, title: String, library: Rc<library_backend::LibraryClient>, prepared: PreparedReader, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_playback(window, cx);
        let owner = cx.weak_entity();
        let close_reader = Rc::new(move |window: &mut Window, cx: &mut App| {
            let owner = owner.clone();
            window.defer(cx, move |window, cx| {
                let _ = owner.update(cx, |root, cx| {
                    if matches!(root.reader, Some(ReaderState::Open { request: current, .. }) if current == request) {
                        root.return_to_library(window, cx);
                    }
                });
            });
        });
        #[cfg(feature = "kobo")]
        let device_controls = Some(cx.new(|cx| kobo_bar::KoboDeviceHeader::new(self.device_bar.clone(), cx)).into());
        let library = (*library).clone();
        let reader = match prepared.create(
            locator.clone(),
            title.clone(),
            library,
            close_reader,
            #[cfg(feature = "kobo")]
            device_controls,
            window,
            cx,
        ) {
            Ok(reader) => reader,
            Err(error) => {
                self.book_open_failed(&title, error, window, cx);
                return;
            }
        };
        cx.observe(&reader, |_, _, cx| cx.notify()).detach();
        self.reader = Some(ReaderState::Open { request, session: ReaderSession { locator, title }, view: reader });
        browser_ui::evict_covers(window);
        self.backend.management.evict_cover_caches();
        self.save_navigation(cx);
        cx.set_keep_screen_awake(true);
        cx.notify();
    }

    pub fn return_to_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.opening = None;
        #[cfg(not(feature = "mobile"))]
        if self.reader.is_some() && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        self.reader = None;
        trim_unused_images_after_transition(window);
        self.save_navigation(cx);
        #[cfg(all(target_os = "linux", not(feature = "mobile")))]
        {
            if self.native_decorations_visible {
                window.request_decorations(gpui::WindowDecorations::Client);
            }
            self.window_titlebar_visible = false;
            self.native_decorations_visible = false;
            self.titlebar_reveal_armed = true;
            self.native_pointer_left_client = false;
        }
        cx.set_keep_screen_awake(false);
        cx.set_system_bars_visible(true);
        window.set_window_title(&self.application_title);
        self.browser.update(cx, |browser, cx| browser.focus_active_page(window, cx));
        cx.notify();
    }

    fn book_open_failed(&mut self, title: &str, error: impl Into<ReaderOpenError>, window: &mut Window, cx: &mut Context<Self>) {
        let error = error.into();
        log::error!("could not open {title:?}: {error:?}");
        self.return_to_library(window, cx);
        let message = error.user_message(text!(common::try_opening_the_book_again_if_it_still_won_t_open_download));
        window.push_notification(Notification::error(format!(text!(common::could_not_open), message = message, title = title)).id1::<Self>("book-open-error").autohide(false).close_button_always_visible(true), cx);
    }

    pub fn audiobook_session(&self) -> Option<Entity<reader_ui::PlaybackSession>> {
        self.audiobook.as_ref().map(|audio| audio.session.clone())
    }

    pub fn expand_audiobook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.audiobook.is_none() {
            return;
        }
        self.audiobook_expanded = true;
        // The covered library or reader keeps no focus, so Escape reaches the pane.
        self.opening_focus.focus(window, cx);
        self.save_navigation(cx);
        cx.notify();
    }

    fn collapse_audiobook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.audiobook_expanded = false;
        match self.reader_view() {
            Some(reader) => window.focus(&reader.focus_handle(cx), cx),
            None => self.browser.update(cx, |browser, cx| browser.focus_active_page(window, cx)),
        }
        self.save_navigation(cx);
        cx.notify();
    }

    fn player_page(&self) -> Option<&Entity<reader_ui::AudiobookDock>> {
        self.audiobook.as_ref().filter(|_| self.audiobook_expanded).map(|audio| &audio.player)
    }

    pub fn close_audiobook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.playback.update(cx, |controller, cx| controller.close(cx));
        self.sync_playback(window, cx);
    }

    fn sync_playback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.playback.read(cx).current.as_ref().map(|active| (active.record.locator.clone(), active.session.clone()));
        if active.as_ref().is_some_and(|(_, session)| self.audiobook.as_ref().is_some_and(|audio| &audio.session == session)) {
            return;
        }
        let old = self.audiobook.take();
        if let Some(old) = &old
            && matches!(&self.reader, Some(ReaderState::Open { session, .. }) if session.locator == old.locator)
        {
            self.return_to_library(window, cx);
        }
        let Some((locator, session)) = active else {
            // Closing playback closes its page; a restore still pending keeps it.
            if old.is_some() && self.audiobook_expanded {
                self.collapse_audiobook(window, cx);
            }
            cx.notify();
            return;
        };
        let dock = cx.new(|cx| reader_ui::AudiobookDock::new(session.clone(), cx));
        let player = cx.new(|cx| reader_ui::AudiobookDock::inline(session.clone(), cx));
        for view in [&dock, &player] {
            cx.subscribe_in(view, window, |root, _, action: &reader_ui::DockAction, window, cx| match action {
                reader_ui::DockAction::Expand => root.expand_audiobook(window, cx),
                reader_ui::DockAction::Collapse => root.collapse_audiobook(window, cx),
                reader_ui::DockAction::Close => root.close_audiobook(window, cx),
            })
            .detach();
        }
        self.audiobook = Some(AudiobookSurface { locator, session, dock, player });
        cx.notify();
    }

    fn update_notification_interest(&mut self, window: &Window) {
        if window.is_window_active() == self.notification_interest.is_some() {
            return;
        }
        self.notification_interest = window.is_window_active().then(|| self.backend.management.notification_interest());
    }

    /// Window-wide interactions are resolved by the entry point; a pane owns
    /// only its pending open and the currently active reader or browser.
    fn back(&mut self, origin: ui_components::BackOrigin, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.player_page().is_some() {
            self.collapse_audiobook(window, cx);
            return true;
        }
        if self.opening.is_some() || matches!(self.reader, Some(ReaderState::Pending(_))) {
            self.return_to_library(window, cx);
            return true;
        }
        let contexts = window.context_stack();
        let browsing = contexts.iter().any(|context| context.contains("Browser")) && !contexts.iter().any(|context| context.contains("Reader"));
        if let Some(reader) = self.reader_view().filter(|_| !browsing) {
            reader.update(cx, |reader, cx| reader.back(origin, window, cx));
            return true;
        }
        self.browser.update(cx, |browser, cx| browser.back(origin, window, cx))
    }

    pub fn native_back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        ui_components::dismiss_back_overlay(window, cx) || self.back(ui_components::BackOrigin::Native, window, cx)
    }
}

impl gpui::EventEmitter<browser_ui::PaneRequest> for ApplicationPane {}

impl Render for ApplicationPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.install_playback_keys(window, cx);
        #[cfg(target_os = "android")]
        if self.reader_view().is_some() {
            browser_ui::android_startup::initial_content_ready(window, cx);
        }
        let player_page = self.player_page().map(|player| AnyView::from(player.clone()));
        let footer = self
            .audiobook
            .as_ref()
            .filter(|audio| player_page.is_none() && !matches!(&self.reader, Some(ReaderState::Open { session, .. }) if session.locator == audio.locator))
            .map(|audio| AnyView::from(audio.dock.clone()));
        if let Some(audio) = &self.audiobook {
            audio.dock.update(cx, |dock, cx| dock.set_visible(footer.is_some(), window, cx));
            audio.player.update(cx, |player, cx| player.set_visible(player_page.is_some(), window, cx));
        }
        let embedded_reader = self.split_enabled && browser_ui::independent_panes_available() && !ui_components::uses_mobile_navigation(window);
        self.browser.update(cx, |browser, cx| browser.set_content_footer(footer.clone().filter(|_| self.reader_view().is_none() || embedded_reader), cx));
        let reader_surface = self.reader_view().filter(|_| embedded_reader).map(|reader| AnyView::from(reader.clone()));
        self.browser.update(cx, |browser, cx| browser.set_reader_surface(reader_surface, cx));
        let content = player_page.clone().or_else(|| self.reader_view().filter(|_| !embedded_reader).map(|reader| AnyView::from(reader.clone()))).unwrap_or_else(|| AnyView::from(self.browser.clone()));
        let root = div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .key_context("Application")
            .track_focus(&self.opening_focus)
            .when(player_page.is_some(), |root| {
                root.on_key_down(cx.listener(|pane, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && event.keystroke.modifiers == gpui::Modifiers::default() {
                        pane.collapse_audiobook(window, cx);
                        cx.stop_propagation();
                    }
                }))
            })
            .on_pinch(cx.listener(|pane, event, window, cx| pane.browser.update(cx, |browser, cx| browser.pinch_ui(event, window, cx))));
        #[cfg(all(not(feature = "mobile"), any(target_family = "wasm", target_os = "linux", target_os = "macos", target_os = "windows")))]
        let root = {
            let mouse_target = cx.weak_entity();
            // Use pane bounds so Back also reaches custom overlays that
            // occlude the page. Child readers handle their own history first.
            root.child(
                canvas(
                    |bounds, _, _| bounds,
                    move |_, bounds, window, _| {
                        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                            if !ui_components::mouse_navigation_enabled() || event.button != MouseButton::Navigate(NavigationDirection::Back) {
                                return;
                            }
                            // Modal layers occlude page hitboxes and own Back before
                            // a reader or the pane beneath them can navigate.
                            let handled = if phase.capture() { gpui_component::Root::dismiss_active_overlay(window, cx) } else { bounds.contains(&event.position) && mouse_target.update(cx, |pane, cx| pane.native_back(window, cx)).is_ok() };
                            if handled {
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
        };
        #[cfg(all(target_os = "linux", not(feature = "mobile")))]
        let root = root
            .on_mouse_exit(cx.listener(|root, _: &gpui::MouseExitEvent, _, _| {
                if root.native_decorations_visible {
                    root.native_pointer_left_client = true;
                }
            }))
            .on_mouse_move(cx.listener(|root, event: &MouseMoveEvent, window, cx| {
                if root.native_decorations_visible && root.native_pointer_left_client {
                    // Wayland sends MouseExit when the pointer leaves our
                    // surface for the compositor's title bar, then a move
                    // when it enters the client area again.
                    window.request_decorations(gpui::WindowDecorations::Client);
                    root.native_decorations_visible = false;
                    root.native_pointer_left_client = false;
                    root.titlebar_reveal_armed = false;
                    cx.notify();
                } else if !root.native_decorations_visible && !root.titlebar_reveal_armed && !root.window_titlebar_visible {
                    let trigger_bottom = gpui_component::window_paddings(window).top + NATIVE_TITLEBAR_HOVER_HEIGHT;
                    if event.position.y >= trigger_bottom {
                        root.titlebar_reveal_armed = true;
                    }
                }
            }));
        #[cfg(feature = "kobo")]
        let root = root.when(self.reader_view().is_none(), |root| root.child(self.device_bar.clone()));
        let root = root.child(div().flex_1().min_h_0().w_full().child(content));
        let root = root.children(footer.filter(|_| self.reader_view().is_some() && !embedded_reader).map(|footer| div().w_full().flex_none().child(footer)));
        #[cfg(all(target_os = "linux", not(feature = "mobile")))]
        let root = root.when(matches!(window.window_decorations(), gpui::Decorations::Client { .. }), |root| {
            let theme = ui_components::browser_theme(cx);
            if self.window_titlebar_visible {
                root.child(
                    div()
                        .id("window-titlebar-hover")
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .on_hover(cx.listener(|root, hovered: &bool, _, cx| {
                            if !*hovered {
                                root.window_titlebar_visible = false;
                                root.titlebar_reveal_armed = true;
                                cx.notify();
                            }
                        }))
                        .child(gpui_component::TitleBar::new().child(self.application_title.clone())),
                )
            } else {
                root.child(
                    div()
                        .id("window-titlebar-reveal")
                        .focusable()
                        .tab_index(0)
                        .focus(move |style| style.bg(theme.accent_wash))
                        .on_action(|_: &gpui_component::menu::OpenContextMenu, window, _| window.show_window_menu(gpui::point(gpui::px(12.), NATIVE_TITLEBAR_HOVER_HEIGHT)))
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(NATIVE_TITLEBAR_HOVER_HEIGHT)
                        .on_hover(cx.listener(|root, hovered: &bool, window, cx| {
                            if *hovered && root.titlebar_reveal_armed {
                                root.titlebar_reveal_armed = false;
                                root.native_pointer_left_client = false;
                                window.request_decorations(gpui::WindowDecorations::Server);
                                root.native_decorations_visible = matches!(window.window_decorations(), gpui::Decorations::Server);
                                root.window_titlebar_visible = !root.native_decorations_visible;
                                cx.notify();
                            }
                        })),
                )
            }
        });
        root
    }
}

#[cfg(all(test, not(target_arch = "wasm32"), not(feature = "kobo")))]
mod navigation_tests {
    use super::ApplicationPane as ApplicationRoot;
    use super::*;
    use browser_ui::{LibraryRoute, Route};
    use content_address::BookId;
    use gpui::{AnyWindowHandle, TestAppContext, WindowHandle};
    use gpui_component::Root;
    use library_model::ROOT_DIR_ID;
    use std::cell::Cell;

    fn press_native_back(window: AnyWindowHandle, cx: &mut TestAppContext) -> bool {
        cx.update_window(window, |view, window, cx| {
            let component = view.downcast::<Root>().ok().expect("component root");
            let root = component.read(cx).view().clone().downcast::<ApplicationRoot>().ok().expect("application root");
            root.update(cx, |root, cx| root.native_back(window, cx))
        })
        .unwrap()
    }

    async fn back_fixture(cx: &mut TestAppContext) -> (tempfile::TempDir, AppServices, AppClient, LibraryId) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let launch = app::host::BackendLaunch::initialize(app::AppDataLocation::native_path(directory.path())).unwrap();
        let (backend, startup) = AppClient::start_native(launch).unwrap();
        let library = backend.management.create_library_with_asset_storage("Back edge cases".into(), true).await.unwrap();
        let services = AppServices::new(backend.clone(), app::AppStartupState { libraries: backend.management.libraries().await.unwrap(), ..startup });
        cx.update(|cx| {
            gpui_component::init(cx);
            ui_components::register_fonts(cx).unwrap();
            browser_ui::bind_keys(cx);
        });
        (directory, services, backend, *library.library_id())
    }

    fn back_window(services: AppServices, backend: AppClient, library_id: LibraryId, route: LibraryRoute, cx: &mut TestAppContext) -> (WindowHandle<Root>, Entity<ApplicationRoot>) {
        let session = WindowSession { initial: NavigationSession { library_id: Some(library_id), route: Route::Library(route), ..Default::default() }, ..Default::default() };
        let window = cx.add_window(|window, cx| {
            let root = cx.new(|cx| ApplicationRoot::new(services, session, backend, "Back test", None, window, cx));
            Root::new(root, window, cx)
        });
        let root = window.update(cx, |root, _, _| root.view().clone().downcast::<ApplicationRoot>().ok().unwrap()).unwrap();
        (window, root)
    }

    #[gpui::test]
    async fn native_back_with_stale_modal_focus_respects_stacking_and_cancel_veto(cx: &mut TestAppContext) {
        let (_directory, services, backend, library_id) = back_fixture(cx).await;
        let (window, root) = back_window(services, backend, library_id, LibraryRoute::Home, cx);
        let lower_canceled = Rc::new(Cell::new(0));
        let upper_canceled = Rc::new(Cell::new(0));
        for counter in [&lower_canceled, &upper_canceled] {
            let counter = counter.clone();
            cx.update_window(window.into(), |_, window, cx| {
                window.open_dialog(cx, move |dialog, _, _| {
                    let counter = counter.clone();
                    dialog.title("Stacked dialog").on_cancel(move |_, _, _| {
                        counter.set(counter.get() + 1);
                        true
                    })
                });
            })
            .unwrap();
        }
        cx.run_until_parked();
        // Keep the handle alive but never render it, just as when a focused
        // control is removed without a replacement claiming focus.
        let stale_focus = cx.update(|cx| cx.focus_handle());
        cx.update_window(window.into(), |_, window, cx| stale_focus.focus(window, cx)).unwrap();
        assert!(press_native_back(window.into(), cx), "an open modal must prevent Android exit even with stale focus");
        cx.run_until_parked();
        assert_eq!(upper_canceled.get(), 1);
        assert_eq!(lower_canceled.get(), 0, "one Back must close only the top dialog");
        cx.update_window(window.into(), |_, window, cx| {
            assert!(window.has_active_dialog(cx));
            window.blur();
        })
        .unwrap();
        assert!(press_native_back(window.into(), cx));
        cx.run_until_parked();
        assert_eq!(lower_canceled.get(), 1);

        let vetoed = Rc::new(Cell::new(0));
        let veto_count = vetoed.clone();
        cx.update_window(window.into(), |_, window, cx| {
            window.open_dialog(cx, move |dialog, _, _| {
                let counter = veto_count.clone();
                dialog.title("Cannot dismiss yet").on_cancel(move |_, _, _| {
                    counter.set(counter.get() + 1);
                    false
                })
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, _| window.blur()).unwrap();
        assert!(press_native_back(window.into(), cx));
        cx.run_until_parked();
        assert_eq!(vetoed.get(), 1, "fallback must use the dialog's cancellation handler");
        cx.update_window(window.into(), |_, window, cx| assert!(window.has_active_dialog(cx))).unwrap();
        root.read_with(cx, |root, cx| assert_eq!(root.browser.read(cx).navigation_session(cx).route, Route::Library(LibraryRoute::Home)));
    }

    #[gpui::test]
    async fn book_open_failure_restores_the_previous_route_and_clears_the_saved_reader(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let launch = app::host::BackendLaunch::initialize(app::AppDataLocation::native_path(directory.path())).unwrap();
        let (backend, startup) = AppClient::start_native(launch).unwrap();
        let library = backend.management.create_library_with_asset_storage("Opening failure".into(), true).await.unwrap();
        let services = AppServices::new(backend.clone(), app::AppStartupState { libraries: backend.management.libraries().await.unwrap(), ..startup });
        cx.update(|cx| {
            gpui_component::init(cx);
            ui_components::register_fonts(cx).unwrap();
            browser_ui::bind_keys(cx);
            reader_ui::bind_keys(cx);
            reader_ui::configure(reader_ui::ReaderPreferences::default(), Rc::new(|_, _, _| {}), cx);
        });
        let initial = NavigationSession { library_id: Some(*library.library_id()), route: Route::Library(LibraryRoute::Authors), ..Default::default() };
        let (saved, snapshots) = async_channel::unbounded();
        let session = WindowSession { initial, save: Rc::new(move |snapshot, _| saved.try_send(snapshot).unwrap()) };
        let window = cx.add_window(|window, cx| {
            let root = cx.new(|cx| ApplicationRoot::new(services, session, backend, "Test", None, window, cx));
            gpui_component::Root::new(root, window, cx)
        });
        let root = window.update(cx, |root, _, _| root.view().clone().downcast::<ApplicationRoot>().ok().unwrap()).unwrap();
        snapshots.try_recv().unwrap();
        let locator = BookLocator::new(*library.library_id(), BookId::from_bytes([19; 32]));
        window.update(cx, |_, window, cx| root.update(cx, |root, cx| root.open_book(locator, "Unavailable book".into(), None, window, cx))).unwrap();
        while snapshots.recv().await.unwrap().reader.is_none() {}
        while snapshots.recv().await.unwrap().reader.is_some() {}
        cx.run_until_parked();
        root.read_with(cx, |root, _| {
            assert!(root.reader.is_none());
            assert!(root.opening.is_none());
            let saved = root.last_saved_navigation.as_ref().unwrap();
            assert!(saved.reader.is_none());
            assert_eq!(saved.route, Route::Library(LibraryRoute::Authors));
        });
        window.update(cx, |root, _, cx| assert_eq!(root.notification.read(cx).notifications().len(), 1)).unwrap();

        // Back during the pre-reader lookup cancels the opening overlay; it
        // must not navigate the still-focused browser page underneath it.
        window
            .update(cx, |_, window, cx| {
                root.update(cx, |root, cx| {
                    let id = root.begin_opening(window, cx);
                    root.opening = Some(Opening { id, _task: cx.spawn(async |_, _| std::future::pending::<()>().await) });
                    cx.notify();
                })
            })
            .unwrap();
        cx.run_until_parked();
        assert!(press_native_back(window.into(), cx));
        cx.run_until_parked();
        root.read_with(cx, |root, _| {
            assert!(root.opening.is_none());
            assert_eq!(root.last_saved_navigation.as_ref().unwrap().route, Route::Library(LibraryRoute::Authors));
        });
    }

    #[gpui::test]
    async fn failed_reader_link_clears_a_cancelled_audiobook_load(cx: &mut TestAppContext) {
        let (_directory, services, backend, library_id) = back_fixture(cx).await;
        let (window, root) = back_window(services, backend, library_id, LibraryRoute::Authors, cx);
        let link = library_model::ReaderLink { locator: BookLocator::new(library_id, BookId::from_bytes([19; 32])), annotation_id: None, anchor: book_model::AnnotationAnchor::epub_cfi("epubcfi(/6/2!/4/2/1:0)") };
        let (finished, completion) = async_channel::bounded(1);
        let _observation = cx.update(|cx| {
            cx.observe(&root, move |root, cx| {
                if root.read(cx).opening.is_none() {
                    let _ = finished.try_send(());
                }
            })
        });
        window
            .update(cx, |_, window, cx| {
                root.update(cx, |root, cx| {
                    root.opening = Some(Opening { id: Uuid::new_v4(), _task: cx.spawn(async |_, _| std::future::pending::<()>().await) });
                    root.open_reader_link(link, window, cx);
                    assert!(root.opening.is_some(), "the link lookup replaces the cancelled audiobook opening");
                })
            })
            .unwrap();
        completion.recv().await.unwrap();
        cx.run_until_parked();
        root.read_with(cx, |root, cx| {
            assert!(root.opening.is_none());
            assert!(root.reader.is_none());
            assert_eq!(root.browser.read(cx).navigation_session(cx).route, Route::Library(LibraryRoute::Authors));
        });
        window.update(cx, |root, _, cx| assert_eq!(root.notification.read(cx).notifications().len(), 1)).unwrap();
    }

    #[gpui::test]
    async fn persistence_combines_browser_state_and_pending_reader_and_is_window_local(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let launch = app::host::BackendLaunch::initialize(app::AppDataLocation::native_path(directory.path())).unwrap();
        let (backend, startup) = AppClient::start_native(launch).unwrap();
        let library = backend.management.create_library_with_asset_storage("Session".into(), true).await.unwrap();
        let services = AppServices::new(backend.clone(), app::AppStartupState { libraries: backend.management.libraries().await.unwrap(), ..startup });
        cx.update(|cx| {
            gpui_component::init(cx);
        });
        let reader = ReaderSession { locator: BookLocator::new(*library.library_id(), BookId::from_bytes([7; 32])), title: "Pending restoration".into() };
        let initial = NavigationSession { library_id: Some(*library.library_id()), route: Route::Library(LibraryRoute::Authors), reader: Some(reader.clone()), ..Default::default() };
        let (saved, snapshots) = async_channel::unbounded();
        let session = WindowSession { initial, save: Rc::new(move |snapshot, _| saved.try_send(snapshot).unwrap()) };
        let window = cx.add_window(|window, cx| ApplicationRoot::new(services.clone(), session, backend.clone(), "Test", None, window, cx));
        let first = snapshots.try_recv().unwrap();
        assert_eq!(first.route, Route::Library(LibraryRoute::Authors));
        assert_eq!(first.reader, Some(reader));
        // Even before restoration completes, a browser snapshot preserves the
        // pending reader instead of overwriting that part of the saved session.
        window
            .update(cx, |root, window, cx| {
                root.browser.update(cx, |browser, cx| browser.open_folder(*library.library_id(), ROOT_DIR_ID, "Folders".into(), window, cx));
                root.save_navigation(cx);
            })
            .unwrap();
        let changed = snapshots.try_recv().unwrap();
        assert_eq!(changed.route, Route::Library(LibraryRoute::Folders));
        assert_eq!(changed.reader, first.reader);
        // The backend runs on native threads. Await its persisted result;
        // draining the foreground executor alone does not await those threads.
        while snapshots.recv().await.unwrap().reader.is_some() {}
        cx.run_until_parked();
        // This book does not exist: a rejected restore must clear its snapshot.
        let current = window.update(cx, |root, _, _| root.last_saved_navigation.clone().unwrap()).unwrap();
        assert!(current.reader.is_none());
        while snapshots.try_recv().is_ok() {}
        let extra_services = services.for_new_window().await.unwrap();
        let extra = cx.add_window(|window, cx| ApplicationRoot::new(extra_services, WindowSession::default(), backend, "Extra", None, window, cx));
        extra.update(cx, |root, window, cx| root.browser.update(cx, |browser, cx| browser.open_folder(*library.library_id(), ROOT_DIR_ID, "Other window".into(), window, cx))).unwrap();
        cx.run_until_parked();
        assert!(snapshots.try_recv().is_err());
        assert_eq!(window.update(cx, |root, _, _| root.last_saved_navigation.clone().unwrap()).unwrap(), current);
    }
}
