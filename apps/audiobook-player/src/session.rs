use crate::PlaybackError;
use gpui::Task;
use library_backend::{client::persistence::ReadingPositionUpdate, library::PlaybackOpening};
use ui_text::text;

use super::*;
use library_backend::AudiobookBook as OpenedAudiobook;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(target_arch = "wasm32"))]
use library_backend::library::AudioStreamControl;
use library_model::PlaybackMetadata;
use std::future::Future;
use std::pin::Pin;

/// Device-local playback restoration owned by the playback UI, not by a
/// library session or application backend.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ActiveAudiobook {
    pub version: u32,
    pub session_id: uuid::Uuid,
    pub locator: BookLocator,
    pub position_ms: u64,
    pub speed: f64,
    pub metadata: PlaybackMetadata,
    #[serde(default)]
    pub cover: Vec<u8>,
}

impl ActiveAudiobook {
    pub const VERSION: u32 = 1;

    pub fn new(locator: BookLocator, position_ms: u64, speed: f64, metadata: PlaybackMetadata) -> Self {
        Self { version: Self::VERSION, session_id: uuid::Uuid::new_v4(), locator, position_ms, speed, metadata, cover: Vec::new() }
    }

    pub fn validate(&self) -> Result<(), PlaybackError> {
        if self.version != Self::VERSION {
            return Err("unsupported active audiobook version".into());
        }
        if !self.speed.is_finite() || self.speed <= 0.0 {
            return Err("invalid active audiobook speed".into());
        }
        Ok(())
    }
}

/// Playback resources and behavior, independent of focus, menus, and view layout.
/// The application controller retains this session when individual views disappear.
pub type PlaybackSession = Playback<Audiobook>;

/// Loading and streaming resources retire together on replacement or stop.
#[derive(Default)]
struct AudioSource {
    task: Option<Task<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    control: Option<AudioStreamControl>,
    #[cfg(not(target_arch = "wasm32"))]
    track: Option<book_model::AudiobookTrack>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for AudioSource {
    fn drop(&mut self) {
        if let Some(control) = &self.control {
            control.cancel();
        }
    }
}

#[cfg(feature = "kobo")]
#[derive(PartialEq)]
struct ProgressDisplay {
    minute: u64,
    chapter: usize,
    running: bool,
    active: bool,
    buffering: bool,
    error: Option<String>,
}

pub struct Audiobook {
    #[cfg(feature = "kobo")]
    progress_display: Option<ProgressDisplay>,
    cover_task: Option<Task<()>>,
    restore_cover: Vec<u8>,
    #[cfg(target_os = "android")]
    stopped_position: Option<android::PositionSnapshot>,
    #[cfg(target_os = "android")]
    seek_source: Option<android::PositionSnapshot>,
    #[cfg(target_os = "android")]
    release: Option<Pin<Box<dyn Future<Output = Result<(), PlaybackError>>>>>,
    audio: AudioSource,
    save_speed: SaveSpeed,
    pending_seek: Option<Duration>,
    #[cfg(not(target_arch = "wasm32"))]
    tracks: Vec<book_model::AudiobookTrack>,
    origin: (BookLocator, LibraryClient),
    pub(super) book: Option<Arc<AudiobookBook>>,
    /// The cover lookup finished without usable art, so a generated cover stands in.
    pub(super) cover_absent: bool,
    pub(super) position: Duration,
    pub(super) read_status: ChapterReadStatus,
    pub(super) rate: f64,
    #[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
    pub(super) last_saved_position: Option<Duration>,
}

impl PlaybackSession {
    pub(super) fn origin(&self) -> (BookLocator, LibraryClient) {
        self.source.origin.clone()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn detach_track(&mut self) {
        #[cfg(target_os = "android")]
        if let Some(audio) = &self.backend {
            self.source.seek_source = Some(audio.position_snapshot());
            audio.detach();
        }
        self.backend.take();
        self.source.audio = AudioSource::default();
    }
    fn release_failed_source(&mut self) {
        #[cfg(target_arch = "wasm32")]
        if let Some(audio) = self.backend.as_ref().filter(|audio| audio.has_failed()) {
            // A failed media element cannot resume its exhausted range source.
            // Only this explicit user action releases and resolves a fresh one.
            self.source.position = audio.last_confirmed_position();
            self.backend.take();
        }
        #[cfg(not(target_arch = "wasm32"))]
        let failed = self.source.audio.control.as_ref().is_some_and(|control| control.failure().is_some());
        #[cfg(target_os = "android")]
        let failed = failed || self.backend.as_ref().is_some_and(AudioEngine::released);
        #[cfg(not(target_arch = "wasm32"))]
        if !self.transport_playing() && failed {
            if let Some(audio) = &self.backend {
                #[cfg(not(target_os = "android"))]
                {
                    self.source.position = self.track_offset().saturating_add(audio.last_confirmed_position());
                }
                #[cfg(target_os = "android")]
                {
                    self.source.position = self.track_offset().saturating_add(audio.position());
                    audio.stop();
                }
            }
            self.backend.take();
            self.source.audio = AudioSource::default();
        }
    }

    /// Refreshes a device-local restore record only from a confirmed playback
    /// position. A pending decoder seek must not become a durable resume point.
    pub fn update_restoration_record(&self, record: &mut ActiveAudiobook) -> bool {
        let Some(book) = &self.source.book else {
            return false;
        };
        let Some(position) = self.source.confirmed_position(self.backend.as_ref()) else { return false };
        record.position_ms = position.min(book.duration).as_millis() as u64;
        record.speed = self.source.rate;
        record.metadata.title = book.title.clone();
        record.metadata.author = book.author.clone().unwrap_or_default();
        record.metadata.narrator = book.narrator.clone();
        record.metadata.duration_ms = book.duration.as_millis() as u64;
        record.cover.clone_from(&self.source.restore_cover);
        record.metadata.chapters = book.chapters.clone();
        #[cfg(not(target_arch = "wasm32"))]
        {
            record.metadata.tracks = self.source.tracks.clone();
            record.metadata.format = if self.source.tracks.is_empty() { book_model::BookFormat::M4b } else { book_model::BookFormat::Mp3Folder };
        }
        true
    }

    /// Capture shutdown data without retaining an entity or borrowing App after
    /// an await. Android's final position is read after service release completes.
    pub fn final_restoration_snapshot(&self, mut record: ActiveAudiobook) -> Box<dyn FnOnce() -> ActiveAudiobook> {
        self.update_restoration_record(&mut record);
        #[cfg(target_os = "android")]
        let position = self.source.stopped_position.clone();
        Box::new(move || {
            #[cfg(target_os = "android")]
            if let Some(position) = position {
                record.position_ms = (position.last_position().as_millis() as u64).min(record.metadata.duration_ms);
            }
            record
        })
    }

    pub fn restore(record: &ActiveAudiobook, library: LibraryClient, save_speed: SaveSpeed, cx: &mut Context<Self>) -> Self {
        let mut session = Self::create(record.locator.clone(), library, None, None, record.speed, save_speed, cx);
        session.source.position = Duration::from_millis(record.position_ms);
        let book = Self::book_from_metadata(record.metadata.clone());
        #[cfg(not(target_arch = "wasm32"))]
        let book = {
            session.source.restore_cover.clone_from(&record.cover);
            AudiobookBook { cover: Self::cover_image(&session.source.restore_cover), ..book }
        };
        session.source.book = Some(Arc::new(book));
        #[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
        {
            session.source.last_saved_position = Some(session.source.position);
        }
        session
    }

    /// Rebuild a stopped session after an aborted removal, without opening media.
    /// Keep the entity identity so existing dock/full-player observers still work.
    pub fn recover_paused(&mut self, record: &ActiveAudiobook, cx: &mut Context<Self>) -> bool {
        if self.is_active() {
            return false;
        }
        let (_, library) = self.source.origin.clone();
        let replacement = Self::restore(record, library, self.source.save_speed, cx);
        *self = replacement;
        cx.notify();
        true
    }

    fn book_from_metadata(metadata: PlaybackMetadata) -> AudiobookBook {
        let duration = Duration::from_millis(metadata.duration_ms);
        let mut chapters = metadata.chapters;
        if chapters.is_empty() {
            chapters.push(AudiobookChapter { title: metadata.title.clone(), start_ms: 0, end_ms: metadata.duration_ms });
        }
        AudiobookBook { title: metadata.title, author: Some(metadata.author).filter(|author| !author.is_empty()), narrator: metadata.narrator, duration, chapters, cover: None }
    }

    fn cover_image(bytes: &[u8]) -> Option<Arc<Image>> {
        let format = if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            ImageFormat::Jpeg
        } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            ImageFormat::Png
        } else if bytes.starts_with(b"BM") {
            ImageFormat::Bmp
        } else {
            return None;
        };
        Some(Arc::new(Image::from_bytes(format, bytes.to_vec())))
    }

    fn apply_cover(&mut self, bytes: Vec<u8>) -> bool {
        // Keep device-local restoration small even when source artwork is large.
        if !self.is_active() || bytes.len() > 256 * 1024 || bytes == self.source.restore_cover {
            return false;
        }
        let Some(cover) = Self::cover_image(&bytes) else {
            return false;
        };
        #[cfg(target_os = "android")]
        if let Some(audio) = &self.backend {
            if let Err(error) = audio.set_artwork(&bytes) {
                log::warn!("Could not update Android audiobook artwork: {error}");
            }
        }
        self.source.restore_cover = bytes;
        if let Some(book) = &mut self.source.book {
            Arc::make_mut(book).cover = Some(cover);
        }
        true
    }

    pub fn ensure_source(&mut self, cx: &mut Context<Self>) {
        if !self.is_active() || !(self.is_running() || cfg!(target_os = "android") && self.source.pending_seek.is_some()) || self.backend.is_some() || self.source.audio.task.is_some() {
            return;
        }
        let target = self.source.position.as_millis() as u64;
        self.error = None;
        self.start_load(None, Some(target), cx);
    }

    /// Toggle transport intent from the dock.
    pub fn request_toggle(&mut self, cx: &mut Context<Self>) {
        Playback::toggle(self, cx);
    }

    pub(super) fn transport_playing(&self) -> bool {
        self.backend.as_ref().map_or(self.source.audio.task.is_some() && self.is_running(), AudioEngine::playback_requested)
    }

    /// Reopening the active book reuses its source and decoder. A target received
    /// while loading takes precedence over the asynchronously read saved position.
    pub fn activate(&mut self, position_ms: Option<u64>, cx: &mut Context<Self>) {
        if !self.is_active() {
            self.observe_running(false, cx);
        }
        self.release_failed_source();
        if let Some(position) = position_ms {
            self.seek_to(Duration::from_millis(position));
        }
        Playback::play(self, cx);
    }

    pub(super) fn set_rate(&mut self, rate: f64, cx: &mut Context<Self>) {
        let applied = tempo_for(rate).map_err(PlaybackError::from).and_then(|tempo| match self.backend.as_mut() {
            Some(audio) => audio.set_tempo(tempo),
            None => Ok(()),
        });
        match applied {
            Ok(()) => {
                self.source.rate = rate;
                (self.source.save_speed)(rate, cx);
            }
            Err(error) => self.error = Some(ui_components::user_facing_error(&error, text!(audiobook::playback_failed)).to_owned()),
        }
        cx.notify();
    }

    pub fn open(locator: BookLocator, library: LibraryClient, resolved: OpenedAudiobook, requested_position: Option<u64>, speed: f64, save_speed: fn(f64, &mut App), cx: &mut Context<Self>) -> Self {
        Self::create(locator, library, Some(resolved), requested_position, speed, save_speed, cx)
    }

    fn create(locator: BookLocator, library: LibraryClient, resolved: Option<OpenedAudiobook>, requested_position: Option<u64>, speed: f64, save_speed: SaveSpeed, cx: &mut Context<Self>) -> Self {
        let status_library = library.clone();
        let status_hash = locator.book_id();
        let mut session = Self::with_source(
            Audiobook {
                #[cfg(feature = "kobo")]
                progress_display: None,
                cover_task: None,
                restore_cover: Vec::new(),
                #[cfg(target_os = "android")]
                stopped_position: None,
                #[cfg(target_os = "android")]
                seek_source: None,
                #[cfg(target_os = "android")]
                release: None,
                audio: AudioSource::default(),
                save_speed,
                pending_seek: None,
                #[cfg(not(target_arch = "wasm32"))]
                tracks: Vec::new(),
                origin: (locator, library),
                book: None,
                cover_absent: false,
                position: Duration::ZERO,
                read_status: Default::default(),
                rate: speed,
                #[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
                last_saved_position: None,
            },
            cx,
        );
        session.observe_running(resolved.is_some(), cx);
        cx.spawn(async move |this, cx| {
            if let Ok(detail) = status_library.book_detail(status_hash).await {
                let _ = this.update(cx, |this, cx| {
                    this.source.read_status.completed.extend(detail.chapter_read_status.completed);
                    cx.notify();
                });
            }
        })
        .detach();
        if let Some(resolved) = resolved {
            session.start_load(Some(resolved), requested_position, cx);
        }
        session
    }

    fn audio_changed(&mut self, _: (), _cx: &mut Context<Self>) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        self.advance_track_if_finished(_cx);
        #[cfg(target_os = "android")]
        {
            let previous_target = self.source.seek_source.as_ref().and_then(android::PositionSnapshot::take_seek_request);
            let target = if let Some(audio) = &self.backend {
                let current_target = audio.take_seek_request();
                // Retain the old state until Java has replaced its
                // media item, so presses during loading are not lost.
                if audio.confirmed_position().is_some() {
                    self.source.seek_source = None;
                }
                current_target.or(previous_target)
            } else {
                previous_target
            };
            if let Some(target) = target {
                self.seek_to(target);
                self.finish_seek(_cx);
            }
        }
        if let (Some(audio), Some(book)) = (&self.backend, &self.source.book) {
            self.source.position = clamp_position(self.track_offset().saturating_add(audio.position()), book.duration);
        }
        self.update_chapter_read_status();
        #[cfg(any(target_os = "android", target_arch = "wasm32"))]
        if let Some(audio) = &self.backend {
            self.source.rate = audio.rate();
        }
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn advance_track_if_finished(&mut self, cx: &mut Context<Self>) {
        if !self.is_running() || !self.backend.as_ref().is_some_and(AudioEngine::finished) {
            return;
        }
        let next = self.source.audio.track.as_ref().and_then(|current| self.source.tracks.iter().find(|track| track.start_ms == current.end_ms)).cloned();
        if let Some(next) = next {
            self.source.position = Duration::from_millis(next.start_ms);
            self.detach_track();
        } else {
            self.observe_running(false, cx);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_audio(&mut self, opening: PlaybackOpening, cx: &mut Context<Self>) -> impl Future<Output = Result<(AudiobookBook, AudioEngine), PlaybackError>> + use<> {
        #[cfg(target_os = "android")]
        let initial_position = Duration::from_millis(opening.position_ms);
        let mut source = opening.content;
        self.source.audio.control = source.stream_control.clone();
        self.source.audio.track = opening.track.clone();
        self.source.tracks = opening.metadata.as_ref().map(|metadata| metadata.tracks.clone()).unwrap_or_default();
        if let Some(control) = &self.source.audio.control {
            control.set_paused(!self.is_running());
        }
        self.error = None;
        cx.notify();

        #[cfg(target_os = "android")]
        let persistence = self.source.origin.clone();
        cx.background_executor().spawn(async move {
            let _opening = OpeningTiming::new("load_source");
            let metadata_timing = OpeningTiming::new("metadata_read");
            let metadata = opening.metadata.ok_or("Audiobook metadata is not yet available")?;
            let book = Self::book_from_metadata(metadata);
            #[cfg(target_os = "android")]
            let track_start = opening.track.as_ref().map(|track| Duration::from_millis(track.start_ms)).unwrap_or_default();
            let track_duration = opening.track.as_ref().map(|track| Duration::from_millis(track.end_ms - track.start_ms)).unwrap_or(book.duration);
            #[cfg(target_os = "android")]
            let track_position = initial_position.saturating_sub(track_start).min(track_duration);
            drop(metadata_timing);
            let rewind_timing = OpeningTiming::new("rewind");
            source.reader.seek(SeekFrom::Start(0)).map_err(|error| PlaybackError::operation(error).context("Could not rewind M4B"))?;
            drop(rewind_timing);
            #[cfg(target_os = "android")]
            let audio = AudioEngine::open(source.reader, source.playback_file, source.stream_control, &book, persistence.0.clone(), opening.track.as_ref(), track_position, move |position, progress| {
                save_position(&persistence, position, progress);
            })?;
            #[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
            let audio = AudioEngine::open(source.reader, track_duration, source.stream_control).map_err(|error| PlaybackError::operation(error).context("Could not open audiobook audio"))?;
            Ok::<_, PlaybackError>((book, audio))
        })
    }

    #[cfg(target_arch = "wasm32")]
    fn prepare_audio(&mut self, opening: PlaybackOpening, _cx: &mut Context<Self>) -> impl Future<Output = Result<(AudiobookBook, AudioEngine), PlaybackError>> + use<> {
        let initial = Duration::from_millis(opening.position_ms);
        let source = opening.content;
        let result = (|| {
            let book = Self::book_from_metadata(source.source.metadata.clone());
            let persistence = self.source.origin.clone();
            let audio = AudioEngine::open(source, &book, initial, move |position, progress| {
                save_position(&persistence, position, progress);
            })?;
            Ok((book, audio))
        })();
        std::future::ready(result)
    }

    fn start_load(&mut self, resolved: Option<OpenedAudiobook>, requested_position: Option<u64>, cx: &mut Context<Self>) {
        self.source.audio = AudioSource::default();
        let (locator, library) = self.origin();
        let book_id = locator.book_id();
        #[cfg(not(target_arch = "wasm32"))]
        if self.source.restore_cover.is_empty() {
            let cover_library = library.clone();
            self.source.cover_task = Some(cx.spawn(async move |this, cx| {
                let bytes = cover_library.thumbnail(book_id).await.ok().flatten();
                let _ = this.update(cx, |session, cx| {
                    if !bytes.is_some_and(|bytes| session.apply_cover(bytes)) {
                        session.source.cover_absent = true;
                    }
                    cx.notify();
                });
            }));
        }
        self.source.audio.task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let opening_timing = OpeningTiming::new("playback_open");
                let opening = library.open_playback(book_id, requested_position, resolved).await.map_err(PlaybackError::operation)?;
                drop(opening_timing);
                let initial = Duration::from_millis(opening.position_ms);
                let work = this.update(cx, |this, cx| this.prepare_audio(opening, cx)).map_err(PlaybackError::operation)?;
                Ok::<_, PlaybackError>((work.await?, initial))
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.source.audio.task = None;
                this.finish_load(result, cx);
                this.ensure_source(cx);
                cx.notify();
            });
        }));
    }

    fn finish_load(&mut self, result: Result<((AudiobookBook, AudioEngine), Duration), PlaybackError>, cx: &mut Context<Self>) {
        if !self.is_active() {
            return;
        }
        match result {
            Ok(((mut book, mut audio), _initial_position)) => {
                book.cover = Self::cover_image(&self.source.restore_cover);
                #[cfg(target_os = "android")]
                if let Some(target) = self.source.seek_source.as_ref().and_then(android::PositionSnapshot::take_seek_request) {
                    self.source.pending_seek = Some(target);
                }
                let pending_seek = self.source.pending_seek.take();
                #[cfg(not(target_arch = "wasm32"))]
                if let (Some(track), Some(position)) = (&self.source.audio.track, pending_seek) {
                    let millis = position.as_millis() as u64;
                    if millis < track.start_ms || (millis >= track.end_ms && position < book.duration) {
                        self.source.position = position;
                        self.source.pending_seek = Some(position);
                        self.source.book = Some(Arc::new(book));
                        return;
                    }
                }
                let track_start = self.track_offset();
                #[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
                let initial_position = pending_seek.unwrap_or(_initial_position).min(book.duration).saturating_sub(track_start);
                #[cfg(any(target_os = "android", target_arch = "wasm32"))]
                let initial_position = pending_seek.unwrap_or_default().min(book.duration).saturating_sub(track_start);
                if (!initial_position.is_zero() || pending_seek.is_some())
                    && let Err(error) = audio.seek_to(initial_position)
                {
                    log::warn!("Could not restore audiobook position: {error}");
                    self.error = Some(text!(audiobook::could_not_restore_audiobook_position).to_owned());
                }
                // The saved speed is applied before playback is heard, so a book
                // never starts at 1× and then jumps.
                if let Ok(tempo) = tempo_for(self.source.rate)
                    && let Err(error) = audio.set_tempo(tempo)
                {
                    self.error = Some(ui_components::user_facing_error(&error, text!(audiobook::playback_failed)).to_owned());
                }
                let audio_position = track_start.saturating_add(audio.position());
                self.source.position = clamp_position(audio_position, book.duration);
                if let Some(error) = audio.take_error() {
                    self.error = Some(ui_components::user_facing_error(&error, text!(audiobook::playback_failed)).to_owned());
                }
                #[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
                {
                    self.source.last_saved_position = Some(self.source.position);
                }
                let events = audio.events();
                self.connect(audio, events, cx, Self::audio_changed);
                #[cfg(target_os = "android")]
                if let Some(cover) = &book.cover {
                    if let Some(audio) = &self.backend {
                        if let Err(error) = audio.set_artwork(cover.bytes()) {
                            log::warn!("Could not restore Android audiobook artwork: {error}");
                        }
                    }
                }
                self.source.book = Some(Arc::new(book));
            }
            Err(error) => {
                self.source.pending_seek = None;
                #[cfg(target_os = "android")]
                if self.source.seek_source.take().is_some() {
                    android::stop_detached_service();
                }
                self.fail(ui_components::user_facing_error(&error, text!(audiobook::playback_failed)));
            }
        }
    }

    /// Release decoder, network reads and ALSA before the Kobo powers down its radios.
    /// Retain the book and confirmed position for an explicit Play after waking.
    #[cfg(feature = "kobo")]
    pub fn prepare_sleep(&mut self, cx: &mut Context<Self>) {
        if !self.is_active() {
            return;
        }
        self.stop();
        self.observe_running(false, cx);
        cx.notify();
    }

    /// Stop producers and save their final confirmed position before deletion or shutdown.
    pub fn stop_and_flush(&mut self) -> Pin<Box<dyn Future<Output = Result<(), PlaybackError>>>> {
        self.stop();
        let origin = self.origin();
        let duration = self.source.book.as_ref().map(|book| book.duration);
        #[cfg(not(target_os = "android"))]
        let position = Some(self.source.position);
        #[cfg(target_os = "android")]
        let release = self.source.release.take();
        #[cfg(target_os = "android")]
        let snapshot = self.source.stopped_position.clone();
        Box::pin(async move {
            #[cfg(target_os = "android")]
            if let Some(release) = release {
                release.await?;
            }
            #[cfg(target_os = "android")]
            let position = snapshot.and_then(|snapshot| snapshot.saved_position());
            let (locator, library) = origin;
            if let (Some(duration), Some(position)) = (duration, position) {
                library.update_reading_position(locator.book_id(), position_update(position, playback_progress(position, duration))).await.map_err(PlaybackError::operation)?;
            }
            Ok(())
        })
    }

    pub fn is_buffering(&self) -> bool {
        self.backend.as_ref().is_some_and(AudioEngine::is_buffering)
    }

    pub(super) fn choose_audiobook_sleep(&mut self, choice: SleepChoice, cx: &mut Context<Self>) {
        if let Err(error) = self.choose_sleep(choice, self.source.book.as_ref().map(|_| self.active_chapter_index()), cx) {
            self.error = Some(ui_components::user_facing_error(&error, text!(audiobook::playback_failed)).to_owned());
        }
        cx.notify();
    }

    pub(super) fn seek_by(&mut self, seconds: f64) {
        let Some(book) = &self.source.book else { return };
        let position = relative_seek_position(self.source.position, seconds, book.duration);
        self.seek_to(position);
    }

    pub(super) fn seek_to(&mut self, position: Duration) {
        self.seek_to_inner(position, true);
    }

    fn seek_to_inner(&mut self, position: Duration, persist: bool) {
        self.update_chapter_read_status();
        if persist {
            self.source.persist_position(self.backend.as_ref(), true);
        }
        if !self.is_active() {
            return;
        }
        let position = self.source.book.as_ref().map(|book| clamp_position(position, book.duration)).unwrap_or(position);
        #[cfg(not(target_arch = "wasm32"))]
        if self.backend.is_some()
            && let Some(track) = &self.source.audio.track
        {
            let millis = position.as_millis() as u64;
            if millis < track.start_ms || (millis >= track.end_ms && self.source.book.as_ref().is_some_and(|book| position < book.duration)) {
                self.detach_track();
                #[cfg(target_os = "android")]
                if persist && let Some(book) = &self.source.book {
                    save_position(&self.source.origin, position, playback_progress(position, book.duration));
                }
            }
        }
        if let Some(audio) = &self.backend {
            match audio.seek_to(position.saturating_sub(self.track_offset())) {
                Ok(()) => self.source.position = position,
                Err(error) => self.error = Some(ui_components::user_facing_error(&error, text!(audiobook::playback_failed)).to_owned()),
            }
        } else {
            self.source.pending_seek = Some(position);
            if self.source.book.is_some() {
                self.source.position = position;
                if persist {
                    self.source.persist_position(None, true);
                }
            }
        }
    }

    /// The transport's seeks. Like `request_toggle`, each is a complete action:
    /// it moves, opens the source if playback wants one, and redraws.
    pub(super) fn skip(&mut self, seconds: f64, cx: &mut Context<Self>) {
        self.seek_by(seconds);
        self.finish_seek(cx);
    }

    /// Uses the same short navigation steps as the transport buttons.
    pub fn skip_backward(&mut self, cx: &mut Context<Self>) {
        self.skip(SKIP_BACK_SECONDS, cx);
    }

    pub fn skip_forward(&mut self, cx: &mut Context<Self>) {
        self.skip(SKIP_FORWARD_SECONDS, cx);
    }

    /// Live gesture updates reach the decoder immediately. Persisting every
    /// scroll sample would queue a database write for every finger movement.
    pub(super) fn scrub_to(&mut self, position: Duration, cx: &mut Context<Self>) {
        self.seek_to_inner(position, false);
        self.finish_seek(cx);
    }

    pub(super) fn finish_scrub(&mut self, cx: &mut Context<Self>) {
        self.source.persist_position(self.backend.as_ref(), true);
        cx.notify();
    }

    pub(super) fn previous_chapter(&mut self, cx: &mut Context<Self>) {
        if let Some(position) = self.source.book.as_ref().map(|book| previous_chapter_position(&book.chapters, self.source.position)) {
            self.seek_to(position);
        }
        self.finish_seek(cx);
    }

    pub(super) fn next_chapter(&mut self, cx: &mut Context<Self>) {
        if let Some(position) = self.source.book.as_ref().map(|book| next_chapter_position(&book.chapters, self.source.position, book.duration)) {
            self.seek_to(position);
        }
        self.finish_seek(cx);
    }

    /// Seeks to a fraction of the current chapter, as a scrub on the progress bar.
    pub(super) fn seek_in_chapter(&mut self, fraction: f32, cx: &mut Context<Self>) {
        let target = self.source.book.as_ref().and_then(|book| book.chapters.get(self.active_chapter_index())).map(|chapter| chapter_position_at_fraction(chapter.start(), chapter.end(), fraction));
        if let Some(target) = target {
            self.seek_to(target);
        }
        self.finish_seek(cx);
    }

    fn finish_seek(&mut self, cx: &mut Context<Self>) {
        self.update_chapter_read_status();
        self.ensure_source(cx);
        cx.notify();
    }

    pub fn is_playing(&self) -> bool {
        self.backend.as_ref().is_some_and(AudioEngine::is_playing)
    }

    /// Loading and buffering an explicitly started book also count as listening.
    #[cfg(feature = "kobo")]
    pub fn prevents_idle_sleep(&self) -> bool {
        self.transport_playing()
    }

    pub fn chapter_read_status(&self) -> ChapterReadStatus {
        self.source.read_status.clone()
    }

    fn update_chapter_read_status(&mut self) {
        let Some(book) = &self.source.book else { return };
        let target = book.chapters.get(self.active_chapter_index()).map(|chapter| BookLocation::Audiobook(chapter.start_ms));
        let at_end = !book.duration.is_zero() && self.source.position >= book.duration;
        if !at_end && self.source.read_status.active_target() == target.as_ref() {
            return;
        }
        let entries: Vec<_> = book.chapters.iter().map(|chapter| BookTocEntry { title: chapter.title.clone(), target: BookLocation::Audiobook(chapter.start_ms), children: Vec::new() }).collect();
        self.source.read_status.update(&entries, target.as_ref(), at_end);
    }

    pub fn reset_read_status(&mut self, cx: &mut Context<Self>) {
        self.source.persist_position(self.backend.as_ref(), true);
        let (locator, library) = self.origin();
        let operation = library.reset_read_status(locator.book_id());
        library.save("reset audiobook read status", async move { operation.await.map(|_| ()) });
        self.source.read_status.reset();
        cx.notify();
    }

    pub(super) fn chapter_progress(&self) -> (Duration, Duration) {
        self.source
            .book
            .as_ref()
            .and_then(|book| book.chapters.get(self.active_chapter_index()))
            .map(|chapter| {
                let duration = chapter.end().saturating_sub(chapter.start());
                (self.source.position.saturating_sub(chapter.start()).min(duration), duration)
            })
            .unwrap_or_default()
    }

    pub(super) fn active_chapter_index(&self) -> usize {
        let Some(book) = &self.source.book else { return 0 };
        active_chapter_index(&book.chapters, self.source.position)
    }
}

fn position_update(position: Duration, progress: f32) -> ReadingPositionUpdate {
    ReadingPositionUpdate { position: BookLocation::Audiobook(position.as_millis() as u64), percent: progress, entry: None }
}
fn save_position((locator, library): &(BookLocator, LibraryClient), position: Duration, progress: f32) {
    library.save("save audiobook position", library.update_reading_position(locator.book_id(), position_update(position, progress)));
}

impl PlaybackHost for PlaybackSession {
    type Source = Audiobook;
    fn playback(&mut self) -> &mut PlaybackSession {
        self
    }
    fn prepare_playback(&mut self, cx: &mut Context<Self>) {
        self.release_failed_source();
        #[cfg(target_os = "android")]
        {
            self.source.stopped_position = None;
        }
        self.ensure_source(cx);
    }
    fn sync_playback(&mut self, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(control) = &self.source.audio.control
            && control.is_paused() == self.is_running()
        {
            control.set_paused(!self.is_running());
        }
        if let Some(book) = &self.source.book {
            let chapter = self.active_chapter_index();
            #[cfg(not(target_os = "android"))]
            let remaining = book.chapters.get(chapter).map(|chapter| chapter.end().saturating_sub(self.source.position).div_f64(self.source.rate.max(0.01)));
            #[cfg(target_os = "android")]
            let remaining = {
                let _ = book;
                None
            };
            self.progress(chapter, remaining, cx);
        }
        self.source.persist_position(self.backend.as_ref(), !self.is_running());
    }

    #[cfg(feature = "kobo")]
    fn should_notify_playback(&mut self) -> bool {
        // Keep transport and position tracking precise, but redraw progress only
        // at minute boundaries or when the visible playback state changes.
        let display =
            ProgressDisplay { minute: self.chapter_progress().0.as_secs() / 60, chapter: self.active_chapter_index(), running: self.is_running(), active: self.is_active(), buffering: self.is_buffering(), error: self.error.clone() };
        let changed = self.source.progress_display.as_ref() != Some(&display);
        self.source.progress_display = Some(display);
        changed
    }
}

impl Audiobook {
    fn track_offset(&self) -> Duration {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.audio.track.as_ref().map(|track| Duration::from_millis(track.start_ms)).unwrap_or_default()
        }
        #[cfg(target_arch = "wasm32")]
        {
            Duration::ZERO
        }
    }

    fn confirmed_position(&self, backend: Option<&AudioEngine>) -> Option<Duration> {
        if let Some(audio) = backend {
            return audio.confirmed_position().map(|position| self.track_offset().saturating_add(position));
        }
        #[cfg(target_os = "android")]
        if let Some(snapshot) = &self.stopped_position {
            return Some(snapshot.last_position());
        }
        Some(self.position)
    }
    #[cfg(all(not(target_os = "android"), not(target_arch = "wasm32")))]
    pub(super) fn persist_position(&mut self, backend: Option<&AudioEngine>, force: bool) {
        let Some(book) = &self.book else { return };
        let Some(position) = self.confirmed_position(backend) else { return };
        let position = position.min(book.duration);
        if !position_save_required(self.last_saved_position, position, force) {
            return;
        }
        let progress = playback_progress(position, book.duration);
        save_position(&self.origin, position, progress);
        self.last_saved_position = Some(position);
    }
    #[cfg(any(target_os = "android", target_arch = "wasm32"))]
    pub(super) fn persist_position(&mut self, _backend: Option<&AudioEngine>, _force: bool) {}
}

impl PlaybackSource for Audiobook {
    type Backend = AudioEngine;

    fn stopped(&mut self, backend: Option<&AudioEngine>) {
        self.cover_task = None;
        #[cfg(not(target_os = "android"))]
        if let Some(audio) = backend {
            self.position = self.track_offset().saturating_add(audio.last_confirmed_position());
        }
        #[cfg(target_os = "android")]
        if let Some(audio) = backend {
            self.stopped_position = Some(audio.position_snapshot());
            self.release = Some(audio.release_completion());
        }
        self.audio = AudioSource::default();
        self.persist_position(None, true);
        #[cfg(target_os = "android")]
        if self.seek_source.take().is_some() {
            android::stop_detached_service();
        }
        self.pending_seek = None;
    }
}
