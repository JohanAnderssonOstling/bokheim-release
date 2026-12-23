//! Offline synthesis and playback on desktop and Android.
#[cfg(any(target_os = "android", test))]
#[path = "android.rs"]
pub mod android;
#[path = "audio_cache.rs"]
mod audio_cache;
#[path = "model.rs"]
mod model;
#[path = "prefetch.rs"]
mod prefetch;
#[path = "speech_text.rs"]
mod speech_text;

#[cfg(any(target_os = "android", test))]
use crate::MediaMetadata;
use crate::{MAX_CHUNK_CHARS, NarrationVoice, SpeechChunk, SpeechEvent, SpeechFailure, SpeechSettings, next_chunk_with_language};
use crate::{SpeechError, device::Audio as AudioChunk};
pub use model::{Voice, load_model, load_model_with_threads, load_voice, load_voice_with_threads, model_directory, set_model_preparer, voice_directory};

use async_channel::{Receiver, Sender};
use audio_cache::{AudioCache, AudioKey};
use audio_playback::{Output, PcmBlock, PcmSource, PlaybackBackend, QueueObserver, open_default};
use prefetch::TextPrefetch;
use sherpa_onnx::{GenerationConfig, OfflineTts};
use speech_text::prepare_speech_text;
use std::borrow::Cow;
use std::mem::take;
use std::num::{NonZeroU16, NonZeroU32};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

const VOICE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const AUDIO_BUFFER_SECONDS: usize = 60;
// Bound Alba's temporary inference buffers after number and unit expansion.
const ALBA_SYNTHESIS_CHARS: usize = 160;

/// The installed speech model supports English. A missing language declaration defaults to English.
pub fn supports_languages(languages: &[String]) -> bool {
    let mut declared = languages.iter().map(|language| language.trim()).filter(|language| !language.is_empty()).peekable();
    if declared.peek().is_none() {
        return true;
    }
    declared.any(|language| {
        let base = language.split(['-', '_']).next().unwrap_or(language);
        base.eq_ignore_ascii_case("en") || base.eq_ignore_ascii_case("eng")
    })
}

enum Command {
    Read {
        generation: u64,
        start: usize,
        cursor: u32,
        events: Sender<SpeechEvent>,
    },
    Chunk {
        generation: u64,
        index: usize,
        cursor: u32,
        chunk: Option<SpeechChunk>,
    },
    Stop {
        generation: u64,
    },
    OutputFailed {
        generation: u64,
        message: SpeechError,
    },
    Wake,
    #[cfg(test)]
    Shutdown,
    #[cfg(test)]
    Synchronize(mpsc::Sender<()>),
    #[cfg(test)]
    Hold {
        ready: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    },
}

struct Shared {
    commands: mpsc::Sender<Command>,
    generation: AtomicU64,
    paused: AtomicBool,
    // Logical reading item; pause/resume position belongs to the retained PCM source.
    cursor: AtomicUsize,
    count: AtomicUsize,
    end: AtomicUsize,
    output: Mutex<Weak<Output>>,
    gain: AtomicU32,
    route: Mutex<Option<Arc<SpeechClient>>>,
}

impl Shared {
    fn settings(&self) -> SpeechSettings {
        self.lock(&self.route).as_ref().map_or_else(SpeechSettings::default, |client| self.lock(&client.settings).clone())
    }

    /// Cancel stale PCM before recovering a lock. Each field still contains a
    /// valid Rust value, but a partially completed handoff must not keep playing.
    fn lock<'a, T>(&self, mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
        mutex.lock().unwrap_or_else(|error| {
            self.fail("Speech state was interrupted. Start reading aloud again to retry.", None);
            mutex.clear_poison();
            error.into_inner()
        })
    }

    fn fail(&self, message: &str, client: Option<&SpeechClient>) {
        self.paused.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        // This can run while another speech lock is held, including route.
        // Never wait for that lock while reporting a failure.
        let route = self.route.try_lock();
        if let Some(client) = client.or_else(|| route.as_ref().ok()?.as_ref().map(Arc::as_ref)) {
            let _ = client.events.try_send(SpeechEvent::Failed { generation: client.generation.load(Ordering::Acquire), failure: SpeechFailure::Interrupted, message: message.into() });
        }
        eprintln!("{message}");
    }

    fn set_paused(&self, paused: bool, client: &SpeechClient) {
        self.paused.store(paused, Ordering::Release);
        if !paused && self.commands.send(Command::Wake).is_err() {
            self.fail("The speech worker is unavailable. Reopen the reader to retry.", Some(client));
            return;
        }
        self.update_output();
        self.publish_state();
    }

    fn output_empty(&self) -> bool {
        self.lock(&self.output).upgrade().is_none_or(|output| output.empty())
    }

    fn discard_audio(&self) {
        if let Some(output) = self.lock(&self.output).upgrade() {
            output.stop();
        }
    }

    fn invalidate_audio(&self) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.discard_audio();
        generation
    }

    fn update_output(&self) {
        let output = self.lock(&self.output).upgrade();
        if let Some(output) = output {
            output.set_volume(f32::from_bits(self.gain.load(Ordering::Acquire)));
            if self.paused.load(Ordering::Acquire) {
                output.pause();
            } else if let Err(message) = output.play() {
                self.paused.store(true, Ordering::Release);
                let _ = self.commands.send(Command::OutputFailed { generation: self.generation.load(Ordering::Acquire), message });
            }
        }
    }
    fn publish_state(&self) {
        #[cfg(target_os = "android")]
        android::changed_for(self);
    }
}

/// Registry entries and settings snapshots can be retained after unwinding;
/// they do not contain an in-progress audio ownership transition.
fn recover_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| {
        eprintln!("Recovering interrupted speech registry state");
        mutex.clear_poison();
        error.into_inner()
    })
}

struct SpeechClient {
    id: u64,
    generation: AtomicU64,
    settings: Mutex<SpeechSettings>,
    #[cfg(any(target_os = "android", test))]
    metadata: Mutex<Arc<MediaMetadata>>,
    events: Sender<SpeechEvent>,
}

impl SpeechClient {
    fn try_send(&self, event: SpeechEvent) -> Result<(), async_channel::TrySendError<SpeechEvent>> {
        if event.generation() != self.generation.load(Ordering::Acquire) {
            return Ok(());
        }
        self.events.try_send(event)
    }

    /// Invalidate queued audio while retaining playback intent. Remote controls
    /// publish the replacement generation before the worker can produce audio.
    fn restart(&self, shared: &Shared, index: usize, remote: bool) -> bool {
        let generation = shared.invalidate_audio();
        self.generation.store(generation, Ordering::Release);
        shared.cursor.store(index, Ordering::Release);
        if remote {
            let _ = self.try_send(SpeechEvent::Selected { generation, index });
        }
        if shared.commands.send(Command::Read { generation, start: index, cursor: 0, events: self.events.clone() }).is_err() {
            shared.fail("The speech worker is unavailable. Reopen the reader to retry.", Some(self));
            return false;
        }
        true
    }
}

static RUNTIME: OnceLock<Mutex<Option<Arc<Shared>>>> = OnceLock::new();
static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);

impl Shared {
    fn new() -> Result<Arc<Self>, SpeechError> {
        let (commands, receiver) = mpsc::channel();
        let shared = Arc::new(Shared {
            commands,
            generation: AtomicU64::new(0),
            paused: AtomicBool::new(true),
            cursor: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
            end: AtomicUsize::new(usize::MAX),
            output: Mutex::new(Weak::new()),
            gain: AtomicU32::new(1.0f32.to_bits()),
            route: Mutex::new(None),
        });
        let worker_shared = shared.clone();
        thread::Builder::new()
            .name("reader-tts".into())
            .spawn(move || {
                if catch_unwind(AssertUnwindSafe(|| worker(receiver, worker_shared.clone()))).is_err() {
                    worker_shared.fail("The speech worker stopped unexpectedly. Reopen the reader to retry.", None);
                    if let Some(output) = recover_lock(&worker_shared.output).upgrade() {
                        output.stop();
                    }
                }
            })
            .map_err(SpeechError::operation)?;
        Ok(shared)
    }
}

/// A reader's control and event endpoint for the one process-wide speech worker.
/// Starting a different reader stops the previous session without loading another voice.
pub struct DesktopSpeech {
    events: Receiver<SpeechEvent>,
    shared: Arc<Shared>,
    client: Arc<SpeechClient>,
}

impl DesktopSpeech {
    pub fn new() -> Result<Self, SpeechError> {
        let mut runtime = recover_lock(RUNTIME.get_or_init(|| Mutex::new(None)));
        if let Some(current) = runtime.as_ref()
            && current.commands.send(Command::Wake).is_ok()
        {
            return Ok(Self::for_worker(current.clone()));
        }
        let next = Shared::new()?;
        let speech = Self::for_worker(next.clone());
        *runtime = Some(next);
        Ok(speech)
    }

    fn send(&self, command: Command) {
        if self.shared.commands.send(command).is_err() {
            self.shared.fail("The speech worker is unavailable. Reopen the reader to retry.", Some(&self.client));
        }
    }

    fn for_worker(shared: Arc<Shared>) -> Self {
        let id = NEXT_CLIENT.fetch_add(1, Ordering::Relaxed);
        let (sender, events) = async_channel::unbounded();
        let client = Arc::new(SpeechClient {
            id,
            generation: AtomicU64::new(0),
            settings: Mutex::new(SpeechSettings::default()),
            events: sender,
            #[cfg(any(target_os = "android", test))]
            metadata: Mutex::default(),
        });
        Self { events, shared, client }
    }

    fn owned<T>(&self, action: impl FnOnce() -> T) -> Option<T> {
        let owner = self.shared.lock(&self.shared.route);
        (owner.as_ref().map(|client| client.id) == Some(self.client.id)).then(action)
    }

    #[cfg(target_os = "android")]
    pub fn set_media_metadata(&self, next: &MediaMetadata) {
        let owner = self.shared.lock(&self.shared.route);
        let mut current = self.shared.lock(&self.client.metadata);
        if current.as_ref() != next {
            *current = Arc::new(next.clone());
            drop(current);
            if owner.as_ref().map(|client| client.id) == Some(self.client.id) {
                android::changed(self.client.id);
            }
        }
    }

    pub fn events(&self) -> Receiver<SpeechEvent> {
        self.events.clone()
    }

    pub fn generation(&self) -> u64 {
        self.client.generation.load(Ordering::Acquire)
    }

    pub fn playback_requested(&self) -> bool {
        self.owned(|| !self.shared.paused.load(Ordering::Acquire)).unwrap_or(false)
    }

    pub fn is_current(&self) -> bool {
        self.shared.lock(&self.shared.route).as_ref().map(|client| client.id) == Some(self.client.id)
    }

    pub fn read_items_from(&self, count: usize, start: usize, cursor: u32) -> u64 {
        let mut owner = self.shared.lock(&self.shared.route);
        if owner.as_ref().map(|client| client.id) != Some(self.client.id) {
            let previous = owner.take();
            if let Some(previous) = previous {
                #[cfg(target_os = "android")]
                android::detach(previous.id);
                let _ = previous.events.try_send(SpeechEvent::Stopped { generation: previous.generation.load(Ordering::Acquire) });
            }
            self.shared.gain.store(1.0f32.to_bits(), Ordering::Release);
            *owner = Some(self.client.clone());
        }
        let generation = self.invalidate_audio();
        self.shared.end.store(usize::MAX, Ordering::Release);
        self.shared.cursor.store(start, Ordering::Release);
        self.shared.count.store(count, Ordering::Release);
        self.shared.paused.store(false, Ordering::Release);
        #[cfg(target_os = "android")]
        {
            if let Err(message) = android::start(&self.shared, self.client.clone()) {
                self.shared.paused.store(true, Ordering::Release);
                let _ = self.client.try_send(SpeechEvent::Failed { generation, failure: SpeechFailure::AudioOutput, message });
                return generation;
            }
        }
        self.send(Command::Read { generation, start, cursor, events: self.client.events.clone() });
        generation
    }

    pub fn provide_chunk(&self, generation: u64, index: usize, cursor: u32, chunk: Option<SpeechChunk>) {
        self.owned(|| {
            if generation == self.client.generation.load(Ordering::Acquire) {
                self.send(Command::Chunk { generation, index, cursor, chunk });
            }
        });
    }

    pub fn skip_to(&self, index: usize) -> u64 {
        self.owned(|| self.client.restart(&self.shared, index, false));
        self.generation()
    }

    pub fn set_end_fragment(&self, end: Option<usize>) -> u64 {
        self.owned(|| {
            self.shared.end.store(end.unwrap_or(usize::MAX), Ordering::Release);
            self.send(Command::Wake);
        });
        self.client.generation.load(Ordering::Acquire)
    }

    pub fn cancel(&self) -> u64 {
        self.owned(|| {
            self.shared.count.store(0, Ordering::Release);
            self.invalidate_audio()
        })
        .unwrap_or_else(|| self.client.generation.load(Ordering::Acquire))
    }

    fn invalidate_audio(&self) -> u64 {
        self.shared.paused.store(true, Ordering::Release);
        let generation = self.shared.invalidate_audio();
        self.client.generation.store(generation, Ordering::Release);
        generation
    }

    pub fn configure(&self, mut next: SpeechSettings) -> Result<(), SpeechError> {
        if matches!(&next.voice, NarrationVoice::Device(id) if id.is_empty()) {
            return Err("Choose an installed local voice.".into());
        }
        if let NarrationVoice::Model(id) = &next.voice {
            let model = crate::find_model(id).ok_or("This voice is not in the Bokheim catalogue.")?;
            if !crate::is_model_installed(model) {
                return Err("Download this voice before selecting it.".into());
            }
        }
        next.rate = next.rate.clamp(0.5, 3.0);
        let owner = self.shared.lock(&self.shared.route);
        let mut settings = self.shared.lock(&self.client.settings);
        if *settings != next {
            *settings = next;
            drop(settings);
            if owner.as_ref().map(|client| client.id) == Some(self.client.id) {
                if self.shared.count.load(Ordering::Acquire) > 0 {
                    self.client.restart(&self.shared, self.shared.cursor.load(Ordering::Acquire), false);
                }
                self.shared.publish_state();
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn test_handle(sender: Sender<SpeechEvent>, events: Receiver<SpeechEvent>, shared: Arc<Shared>) -> Self {
        let mut speech = Self::for_worker(shared);
        speech.events = events;
        Arc::get_mut(&mut speech.client).unwrap().events = sender;
        speech.client.generation.store(speech.shared.generation.load(Ordering::Acquire), Ordering::Release);
        *speech.shared.route.lock().unwrap() = Some(speech.client.clone());
        speech
    }
}

impl Drop for DesktopSpeech {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Set timing during synthesis. sherpa-onnx multiplies the length of each
/// pause in the generated audio by `silence_scale`; 1.0 keeps the voice's own.
pub fn narration_config(speed: f32, sentence_pause: f32) -> GenerationConfig {
    GenerationConfig { speed: speed.clamp(0.5, 3.0), silence_scale: sentence_pause, ..Default::default() }
}

trait SpeechEngine {
    fn generate(&self, text: &str, config: &GenerationConfig, shared: &Arc<Shared>, generation: u64, emit: impl FnMut(AudioChunk) -> bool + 'static) -> Result<(), SpeechError>;
}

impl SpeechEngine for OfflineTts {
    fn generate(&self, text: &str, config: &GenerationConfig, shared: &Arc<Shared>, generation: u64, mut emit: impl FnMut(AudioChunk) -> bool + 'static) -> Result<(), SpeechError> {
        let current = shared.clone();
        let rate = u32::try_from(self.sample_rate()).ok().and_then(NonZeroU32::new).ok_or("Invalid speech sample rate.")?;
        let emitted = Arc::new(AtomicUsize::new(0));
        let emitted_count = emitted.clone();
        let audio = self
            .generate_with_config(
                text,
                config,
                Some(move |samples: &[f32], progress: f32| {
                    if generation != current.generation.load(Ordering::Acquire) {
                        return false;
                    }
                    if samples.is_empty() {
                        return true;
                    }
                    // Sherpa supplies each newly completed segment, not a
                    // cumulative waveform. Its memory expires on callback return.
                    emitted_count.fetch_add(samples.len(), Ordering::Relaxed);
                    emit(AudioChunk { samples: Arc::new(samples.to_vec()), rate, last: progress >= 1.0 })
                }),
            )
            .ok_or("Speech generation failed.")?;
        if generation != shared.generation.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        if audio.samples().is_empty() || emitted.load(Ordering::Relaxed) != audio.samples().len() {
            return Err("Speech generation failed.".into());
        }
        // The final waveform contains the same samples already queued by the
        // callbacks. Drop it without copying or replaying them.
        Ok(())
    }
}

/// Feeds completed synthesis segments to playback while inference continues.
/// Only the first segment announces the reader chunk's highlight. Passage-gap
/// silence is appended once, after the final segment has been generated.
struct AudioStream {
    output: Arc<Output>,
    fragment: SpeechFragment,
    gap: f32,
    error: Option<SpeechError>,
    chunks: Vec<AudioChunk>,
}

impl AudioStream {
    fn push(&mut self, audio: AudioChunk) -> bool {
        let fragment = &mut self.fragment;
        if fragment.generation != fragment.shared.generation.load(Ordering::Acquire) {
            return false;
        }
        if self.chunks.last().is_some_and(|chunk| chunk.rate != audio.rate) {
            self.error = Some("Speech sample rate changed during synthesis.".into());
            return false;
        }
        if audio.samples.is_empty() {
            return true;
        }
        self.chunks.push(audio.clone());
        let silence = if audio.last { (self.gap * audio.rate.get() as f32).round() as usize } else { 0 };
        fragment.refill_at = audio.rate.get() as usize * AUDIO_BUFFER_SECONDS;
        fragment.buffered.fetch_add(audio.samples.len() + silence, Ordering::AcqRel);
        self.output.append(PcmSource::single(PcmBlock { samples: audio.samples, silence, marker: () }, fragment.clone(), NonZeroU16::MIN, audio.rate));
        fragment.announce = false;
        fragment.shared.update_output();
        fragment.shared.publish_state();
        true
    }

    fn finish(&mut self) -> Result<NonZeroU32, SpeechError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        self.chunks.last().filter(|chunk| chunk.last).map(|chunk| chunk.rate).ok_or_else(|| "Speech generation did not finish.".into())
    }
}

fn worker(commands: mpsc::Receiver<Command>, shared: Arc<Shared>) {
    worker_with(commands, shared, load_voice, open_default, VOICE_IDLE_TIMEOUT);
}

fn unload_voice<E>(engine: &mut Option<E>) {
    if let Some(voice) = engine.take() {
        drop(voice);
        // glibc can retain freed inference buffers in the synthesis thread's
        // heap. Return those pages when the voice is explicitly retired, while
        // leaving the hot synthesis path and paused sessions alone.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

fn worker_with<E: SpeechEngine>(commands: mpsc::Receiver<Command>, shared: Arc<Shared>, mut load: impl FnMut(Voice) -> Result<E, SpeechError>, mut open: impl FnMut() -> Result<Output, SpeechError>, voice_idle_timeout: Duration) {
    let mut engine: Option<(Voice, E)> = None;
    let mut output = None::<Arc<Output>>;
    let mut prefetch = TextPrefetch::default();
    // Playback generations invalidate queued output, never reusable synthesis.
    let mut cache = AudioCache::default();
    let mut generation = 0;
    let mut events = None::<Sender<SpeechEvent>>;
    let mut finished = false;
    let mut retire_at = None::<Instant>;
    let mut unload_at = None::<Instant>;
    let mut buffered = Arc::new(AtomicUsize::new(0));
    let mut sample_rate = 22050;
    loop {
        if retire_at.is_some_and(|deadline| Instant::now() >= deadline) {
            output.take();
            retire_at = None;
        }
        if unload_at.is_some_and(|deadline| Instant::now() >= deadline) {
            // Starting publishes the item count before sending its command.
            // Keep the warm model if a new start already raced this deadline.
            if shared.count.load(Ordering::Acquire) == 0 {
                unload_voice(&mut engine);
            }
            unload_at = None;
        }
        // Pausing suspends output, not preparation. Keep filling the bounded
        // audio and text queues while the narration session remains active.
        // When full, wait for a control command, requested text, or freed capacity.
        let paused = shared.paused.load(Ordering::Acquire);
        let empty = shared.output_empty();
        let count = shared.count.load(Ordering::Acquire);
        let end = count.min(shared.end.load(Ordering::Acquire));
        let can_generate = prefetch.position().0 < end && prefetch.has_ready() && buffered.load(Ordering::Acquire) < sample_rate * AUDIO_BUFFER_SECONDS;
        let can_prefetch = prefetch.can_request(end, shared.settings().rate);
        let can_finish = prefetch.position().0 >= end && empty && !paused;
        let command = if events.is_some() && !finished && generation == shared.generation.load(Ordering::Acquire) && (can_generate || can_prefetch || can_finish) {
            match commands.try_recv() {
                Ok(command) => Some(command),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        } else if let Some(deadline) = retire_at.into_iter().chain(unload_at).min() {
            // One-shot resource deadlines. Commands interrupt this wait;
            // playback and pauses never require a periodic poll.
            match commands.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(command) => Some(command),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match commands.recv() {
                Ok(command) => Some(command),
                Err(_) => break,
            }
        };
        // A later navigation/start may have invalidated queued work while the
        // current synthesis ran. Skip its resource and playback changes.
        if command.as_ref().is_some_and(|command| match command {
            Command::Read { generation, .. } | Command::Stop { generation, .. } | Command::Chunk { generation, .. } | Command::OutputFailed { generation, .. } => *generation != shared.generation.load(Ordering::Acquire),
            _ => false,
        }) {
            continue;
        }
        match command {
            #[cfg(test)]
            Some(Command::Shutdown) => break,
            Some(Command::OutputFailed { generation: failed, message }) => {
                if failed == shared.generation.load(Ordering::Acquire) {
                    shared.discard_audio();
                    output.take();
                    retire_at = None;
                    let _ = events.as_ref().map(|events| events.try_send(SpeechEvent::Failed { generation: failed, failure: SpeechFailure::AudioOutput, message }));
                    events = None;
                }
            }
            #[cfg(test)]
            Some(Command::Synchronize(ready)) => {
                let _ = ready.send(());
            }
            #[cfg(test)]
            Some(Command::Hold { ready, release }) => {
                let _ = ready.send(());
                let _ = release.recv_timeout(Duration::from_secs(3));
            }
            Some(Command::Stop { generation: stopped }) => {
                generation = stopped;
                events = None;
                prefetch.reset(0, 0);
                retire_at = output.as_ref().filter(|output| finished && !output.drain_time().is_zero()).map(|output| Instant::now() + output.drain_time());
                if retire_at.is_none() {
                    output.take();
                }
                finished = false;
                unload_at = engine.as_ref().map(|_| Instant::now() + voice_idle_timeout);
                buffered = Arc::new(AtomicUsize::new(0));
            }
            Some(Command::Read { generation: next, start, cursor, events: next_events }) => {
                events = Some(next_events);
                if !shared.output_empty() {
                    // A paused device cannot drain Rodio's stopped sources.
                    output.take();
                }
                finished = false;
                retire_at = None;
                if shared.count.load(Ordering::Acquire) > 0 {
                    unload_at = None;
                }
                generation = next;
                prefetch.reset(start.min(shared.count.load(Ordering::Acquire)), cursor);
                buffered = Arc::new(AtomicUsize::new(0));
            }
            Some(Command::Chunk { generation: supplied_generation, index, cursor, chunk }) => {
                if supplied_generation == generation {
                    prefetch.provide(index, cursor, chunk);
                }
            }
            Some(Command::Wake) => {
                // Buffer wakes can revive completed sessions when their limit
                // grows, but must never restart synthesis after a failure.
                if finished && generation == shared.generation.load(Ordering::Acquire) {
                    finished = prefetch.position().0 >= shared.count.load(Ordering::Acquire).min(shared.end.load(Ordering::Acquire)) && shared.output_empty();
                }
            }
            None => {}
        }
        shared.publish_state();
        if finished || generation != shared.generation.load(Ordering::Acquire) {
            continue;
        }
        let Some(reader) = events.as_ref() else { continue };
        let end = shared.count.load(Ordering::Acquire).min(shared.end.load(Ordering::Acquire));
        // Sources beyond a lowered limit are discarded. Refill from that
        // boundary when the limit is lifted instead of skipping their text.
        if prefetch.position() > (end, 0) {
            prefetch.reset(end, 0);
        }
        let settings = shared.settings();
        // Extract the following text before blocking inference, so reader work
        // overlaps synthesis on this worker.
        prefetch.request(generation, end, settings.rate, reader);
        if buffered.load(Ordering::Acquire) >= sample_rate * AUDIO_BUFFER_SECONDS {
            continue;
        }
        if prefetch.position().0 < end
            && let Some((index, prepared)) = prefetch.take()
        {
            let Some(item) = prepared.filter(|chunk| !chunk.text.trim().is_empty()) else {
                continue;
            };
            let choice = &settings.voice;
            let (voice, device_voice) = match choice {
                NarrationVoice::Alba => (Some(Voice::Alba), None),
                NarrationVoice::George => (Some(Voice::George), None),
                NarrationVoice::Device(id) => (None, Some(id.as_str())),
                NarrationVoice::Model(id) => {
                    let Some(model) = crate::find_model(id) else {
                        let _ = reader.try_send(SpeechEvent::Failed { generation, failure: SpeechFailure::VoiceUnavailable, message: "This voice is not in the Bokheim catalogue.".into() });
                        continue;
                    };
                    (Some(Voice::Downloaded(model)), None)
                }
            };
            if generation != shared.generation.load(Ordering::Acquire) {
                continue;
            }
            let speed = settings.rate;
            let final_chunk = item.next_cursor.is_none();
            // Let local system voices pronounce numbers/units in their own language.
            let text = if device_voice.is_some() || matches!(voice, Some(Voice::Downloaded(_))) { Cow::Borrowed(item.text.as_str()) } else { prepare_speech_text(&item.text) };
            let mut config = narration_config(speed, settings.sentence_pause);
            if let Some(voice) = voice {
                config.sid = voice.speaker_id();
            }
            let key = AudioKey::new(&text, choice.clone(), &config);
            let cached = cache.get(&key);
            if device_voice.is_some() {
                unload_voice(&mut engine);
            }
            if cached.is_none()
                && let Some(voice) = voice
            {
                if engine.as_ref().is_some_and(|(loaded, _)| *loaded != voice) {
                    // Drop the previous session before allocating the next model.
                    unload_voice(&mut engine);
                }
                if engine.is_none() {
                    match load(voice) {
                        Ok(model) => engine = Some((voice, model)),
                        Err(message) => {
                            let _ = reader.try_send(SpeechEvent::Failed { generation, failure: SpeechFailure::VoiceUnavailable, message });
                            events = None;
                            continue;
                        }
                    }
                }
            }
            if generation != shared.generation.load(Ordering::Acquire) {
                continue;
            }
            if output.is_none() {
                match open() {
                    Ok(next) => {
                        let owner = Arc::downgrade(&shared);
                        next.set_error_handler(move |message| {
                            if let Some(shared) = owner.upgrade() {
                                let _ = shared.commands.send(Command::OutputFailed { generation: shared.generation.load(Ordering::Acquire), message });
                            }
                        });
                        let next = Arc::new(next);
                        let mut output_slot = shared.lock(&shared.output);
                        next.set_volume(f32::from_bits(shared.gain.load(Ordering::Acquire)));
                        *output_slot = Arc::downgrade(&next);
                        output = Some(next);
                    }
                    Err(message) => {
                        let _ = reader.try_send(SpeechEvent::Failed { generation, failure: SpeechFailure::AudioOutput, message });
                        events = None;
                        continue;
                    }
                }
            }
            let gap = if final_chunk { settings.paragraph_pause } else { 0.0 };
            let stream = Arc::new(Mutex::new(AudioStream {
                output: output.as_ref().expect("speech output was opened").clone(),
                fragment: SpeechFragment { shared: shared.clone(), events: reader.clone(), buffered: buffered.clone(), generation, index, marker: item.marker, refill_at: 0, announce: true },
                gap,
                error: None,
                chunks: Vec::new(),
            }));
            let reused = cached.is_some();
            let result = if let Some(chunks) = cached {
                let mut target = shared.lock(&stream);
                if chunks.into_iter().all(|audio| target.push(audio)) { Ok(()) } else { Err("Cancelled".into()) }
            } else if let Some(id) = device_voice.as_deref() {
                crate::device::synthesize(id, &text, speed, || generation != shared.generation.load(Ordering::Acquire)).and_then(|audio| if shared.lock(&stream).push(audio) { Ok(()) } else { Err("Cancelled".into()) })
            } else {
                let mut remaining = text.as_ref();
                // Slower speech creates longer waveforms for the same text.
                let max_chars = (ALBA_SYNTHESIS_CHARS as f32 * config.speed.min(1.0)) as usize;
                let mut result = Ok(());
                while !remaining.trim().is_empty() {
                    if generation != shared.generation.load(Ordering::Acquire) {
                        result = Err("Cancelled".into());
                        break;
                    }
                    let end = if matches!(voice, Some(Voice::Alba | Voice::Downloaded(_))) && remaining.chars().nth(max_chars).is_some() {
                        next_chunk_with_language(remaining, 0, max_chars, settings.languages.first().map_or("en", String::as_str)).expect("nonempty speech text has a chunk").end
                    } else {
                        remaining.len()
                    };
                    let (segment, rest) = remaining.split_at(end);
                    let last = rest.trim().is_empty();
                    let target = stream.clone();
                    let current = shared.clone();
                    result = engine.as_ref().expect("speech model was loaded").1.generate(segment, &config, &shared, generation, move |mut audio| {
                        // Keep the source highlight and paragraph pause attached
                        // to the original reader chunk, across synthesis calls.
                        audio.last &= last;
                        current.lock(&target).push(audio)
                    });
                    if result.is_err() {
                        break;
                    }
                    remaining = rest;
                }
                result
            };
            let result = result.and_then(|()| shared.lock(&stream).finish());
            if result.is_ok() && !reused {
                cache.insert(key, take(&mut shared.lock(&stream).chunks));
            }
            if generation != shared.generation.load(Ordering::Acquire) {
                continue;
            }
            let result = result.map(|rate| sample_rate = rate.get() as usize);
            if let Err(message) = result {
                shared.discard_audio();
                let _ = reader.try_send(SpeechEvent::Failed { generation, failure: SpeechFailure::Synthesis, message });
                events = None;
                continue;
            }
        }
        if prefetch.position().0 >= end && shared.output_empty() && !shared.paused.load(Ordering::Acquire) {
            finished = true;
            let _ = reader.try_send(SpeechEvent::Finished { generation });
        }
    }
    output.take();
    unload_voice(&mut engine);
}

#[derive(Clone)]
struct SpeechFragment {
    events: Sender<SpeechEvent>,
    shared: Arc<Shared>,
    buffered: Arc<AtomicUsize>,
    refill_at: usize,
    generation: u64,
    index: usize,
    marker: u64,
    announce: bool,
}

impl QueueObserver for SpeechFragment {
    type Marker = ();
    fn accepts(&self, _: &()) -> bool {
        self.generation == self.shared.generation.load(Ordering::Acquire) && self.index < self.shared.end.load(Ordering::Acquire)
    }
    fn started(&mut self, _: &()) {
        if self.announce {
            self.shared.cursor.store(self.index, Ordering::Release);
            let _ = self.events.try_send(SpeechEvent::Started { generation: self.generation, index: self.index, marker: self.marker });
        }
    }
    fn consumed(&mut self, _: &(), samples: usize) {
        let previous = self.buffered.fetch_sub(samples, Ordering::AcqRel);
        if previous >= self.refill_at && previous - samples < self.refill_at {
            let _ = self.shared.commands.send(Command::Wake);
        }
    }
    fn released(&mut self, _: &(), remaining: usize) {
        self.buffered.fetch_sub(remaining, Ordering::AcqRel);
        let _ = self.shared.commands.send(Command::Wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_playback::OutputControl;
    use rodio::{Player, Source, buffer::SamplesBuffer, queue::SourcesQueueOutput};

    type TestSamples = Arc<Mutex<SourcesQueueOutput>>;

    struct TestEngine {
        generated: mpsc::Sender<String>,
        speaker_ids: mpsc::Sender<i32>,
        samples: usize,
        unloaded: mpsc::Sender<()>,
        gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>,
        stream_gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>,
    }

    impl Drop for TestEngine {
        fn drop(&mut self) {
            let _ = self.unloaded.send(());
        }
    }

    impl SpeechEngine for TestEngine {
        fn generate(&self, text: &str, config: &GenerationConfig, _: &Arc<Shared>, _: u64, mut emit: impl FnMut(AudioChunk) -> bool + 'static) -> Result<(), SpeechError> {
            self.speaker_ids.send(config.sid).unwrap();
            self.generated.send(text.to_owned()).unwrap();
            if let Some(gate) = &self.gate {
                gate.lock().unwrap().recv_timeout(Duration::from_secs(3)).expect("release test synthesis");
            }
            let rate = NonZeroU32::new(1024).unwrap();
            if let Some(gate) = &self.stream_gate {
                if !emit(AudioChunk { samples: Arc::new(vec![0.25; self.samples / 2]), rate, last: false }) {
                    return Err("Cancelled".into());
                }
                gate.lock().unwrap().recv_timeout(Duration::from_secs(3)).expect("release remaining synthesis");
                emit(AudioChunk { samples: Arc::new(vec![0.25; self.samples - self.samples / 2]), rate, last: true });
            } else {
                emit(AudioChunk { samples: Arc::new(vec![0.25; self.samples]), rate, last: true });
            }
            Ok(())
        }
    }

    struct TestOutput {
        _samples: Option<TestSamples>,
        retired: mpsc::Sender<()>,
        paused: AtomicBool,
        states: mpsc::Sender<bool>,
    }

    impl OutputControl for TestOutput {
        fn pause(&self) {
            if !self.paused.swap(true, Ordering::AcqRel) {
                let _ = self.states.send(true);
            }
        }
        fn resume(&self) -> Result<(), SpeechError> {
            if self.paused.swap(false, Ordering::AcqRel) {
                let _ = self.states.send(false);
            }
            Ok(())
        }
    }

    impl Drop for TestOutput {
        fn drop(&mut self) {
            let _ = self.retired.send(());
        }
    }

    struct TestWorker {
        speech: DesktopSpeech,
        generated: mpsc::Receiver<String>,
        loaded_voices: mpsc::Receiver<Voice>,
        speaker_ids: mpsc::Receiver<i32>,
        opened: mpsc::Receiver<TestSamples>,
        retired: mpsc::Receiver<()>,
        unloaded: mpsc::Receiver<()>,
        device_states: mpsc::Receiver<bool>,
        loads: Arc<AtomicUsize>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl TestWorker {
        fn new(samples: usize) -> Self {
            Self::with_drain_time(samples, Duration::ZERO)
        }

        fn with_drain_time(samples: usize, drain_time: Duration) -> Self {
            Self::with_timeouts(samples, drain_time, VOICE_IDLE_TIMEOUT)
        }

        fn with_timeouts(samples: usize, drain_time: Duration, idle_timeout: Duration) -> Self {
            Self::with_controls(samples, drain_time, idle_timeout, None)
        }

        fn with_controls(samples: usize, drain_time: Duration, idle_timeout: Duration, gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>) -> Self {
            Self::with_streaming_controls(samples, drain_time, idle_timeout, gate, None)
        }

        fn with_streaming_controls(samples: usize, drain_time: Duration, idle_timeout: Duration, gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>, stream_gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>) -> Self {
            let (shared, receiver) = shared();
            let (sender, received) = async_channel::unbounded();
            let speech = DesktopSpeech::test_handle(sender, received, shared.clone());
            let (generated, generated_receiver) = mpsc::channel();
            let (loaded_voices, loaded_voice_receiver) = mpsc::channel();
            let (speaker_ids, speaker_id_receiver) = mpsc::channel();
            let (opened, opened_receiver) = mpsc::channel();
            let (retired, retired_receiver) = mpsc::channel();
            let (unloaded, unloaded_receiver) = mpsc::channel();
            let (states, state_receiver) = mpsc::channel();
            let loads = Arc::new(AtomicUsize::new(0));
            let load_count = loads.clone();
            let worker_shared = shared.clone();
            let worker = thread::spawn(move || {
                worker_with(
                    receiver,
                    worker_shared,
                    move |voice| {
                        load_count.fetch_add(1, Ordering::Relaxed);
                        loaded_voices.send(voice).unwrap();
                        Ok(TestEngine { generated: generated.clone(), speaker_ids: speaker_ids.clone(), samples, unloaded: unloaded.clone(), gate: gate.clone(), stream_gate: stream_gate.clone() })
                    },
                    move || {
                        let (player, source) = Player::new();
                        let samples = Arc::new(Mutex::new(source));
                        opened.send(samples.clone()).unwrap();
                        Ok(Output::new(player, TestOutput { _samples: Some(samples), retired: retired.clone(), paused: AtomicBool::new(true), states: states.clone() }, drain_time))
                    },
                    idle_timeout,
                )
            });
            Self {
                speech,
                generated: generated_receiver,
                loaded_voices: loaded_voice_receiver,
                speaker_ids: speaker_id_receiver,
                opened: opened_receiver,
                retired: retired_receiver,
                unloaded: unloaded_receiver,
                device_states: state_receiver,
                loads,
                worker: Some(worker),
            }
        }

        fn player(&self) -> Arc<Output> {
            wait_until(|| self.speech.shared.output.lock().unwrap().upgrade().is_some_and(|output| !output.empty()));
            self.speech.shared.output.lock().unwrap().upgrade().unwrap()
        }

        fn synchronize(&self) {
            let (ready, received) = mpsc::channel();
            self.speech.shared.commands.send(Command::Synchronize(ready)).unwrap();
            receive(&received);
        }

        fn hold(&self) -> mpsc::Sender<()> {
            let (ready, received) = mpsc::channel();
            let (release, waiting) = mpsc::channel();
            self.speech.shared.commands.send(Command::Hold { ready, release: waiting }).unwrap();
            receive(&received);
            release
        }
    }

    impl Drop for TestWorker {
        fn drop(&mut self) {
            self.speech.stop();
            let _ = self.speech.shared.commands.send(Command::Shutdown);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready() {
            assert!(Instant::now() < deadline, "worker did not reach the expected state");
            thread::yield_now();
        }
    }

    fn receive<T>(receiver: &mpsc::Receiver<T>) -> T {
        receiver.recv_timeout(Duration::from_secs(3)).expect("worker notification")
    }

    fn next_event(worker: &TestWorker) -> SpeechEvent {
        reader_event(&worker.speech.events)
    }

    fn reader_event(receiver: &Receiver<SpeechEvent>) -> SpeechEvent {
        let mut event = None;
        wait_until(|| {
            event = receiver.try_recv().ok();
            event.is_some()
        });
        event.unwrap()
    }

    fn consume_audio(samples: &TestSamples, count: usize) {
        for _ in 0..count {
            wait_until(|| samples.lock().unwrap().next().is_some_and(|sample| sample == 0.25));
        }
    }

    fn finished_generation(worker: &TestWorker) -> u64 {
        let mut finished = None;
        wait_until(|| {
            match worker.speech.events.try_recv() {
                Ok(SpeechEvent::Finished { generation }) => finished = Some(generation),
                Ok(SpeechEvent::Failed { message, .. }) => panic!("speech failed: {message}"),
                Ok(_) | Err(async_channel::TryRecvError::Empty) => {}
                Err(error) => panic!("worker event channel: {error}"),
            }
            finished.is_some()
        });
        finished.unwrap()
    }

    #[test]
    fn audio_lookahead_is_limited_by_seconds_instead_of_passages() {
        for samples_per_passage in [1024, 8192] {
            let worker = TestWorker::new(samples_per_passage);
            let generation = worker.speech.read_items_from(200, 0, 0);
            let expected = (1024 * AUDIO_BUFFER_SECONDS).div_ceil(samples_per_passage + 256);
            for index in 0..=expected {
                assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: requested, .. } if requested == index));
                worker.speech.provide_chunk(generation, index, 0, Some(SpeechChunk { text: format!("Passage {index}."), marker: index as u64, next_cursor: None }));
                if index < expected {
                    assert_eq!(receive(&worker.generated), format!("Passage {index}."));
                }
            }
            let samples = receive(&worker.opened);
            worker.synchronize();
            assert!(worker.generated.try_recv().is_err(), "stop generating once a minute of audio is buffered");
            assert_eq!(worker.player().len(), expected);
            consume_audio(&samples, samples_per_passage);
            assert_eq!(receive(&worker.generated), format!("Passage {expected}."), "consuming audio must refill the time budget");
        }
    }

    #[test]
    fn pausing_during_synthesis_keeps_filling_the_audio_budget_without_playing() {
        let (release, gate) = mpsc::channel();
        let worker = TestWorker::with_controls(20 * 1024, Duration::ZERO, VOICE_IDLE_TIMEOUT, Some(Arc::new(Mutex::new(gate))));
        let generation = worker.speech.read_items_from(5, 0, 0);
        for index in 0..3 {
            assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: requested, .. } if requested == index));
            let text = format!("Passage {index}.");
            worker.speech.provide_chunk(generation, index, 0, Some(SpeechChunk { text: text.clone(), marker: index as u64, next_cursor: None }));
            assert_eq!(receive(&worker.generated), text);
            if index == 1 {
                worker.speech.set_playing(false).unwrap();
                assert_eq!(worker.player().len(), 1);
            }
            release.send(()).unwrap();
        }
        let _samples = receive(&worker.opened);
        for index in 3..5 {
            assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: requested, .. } if requested == index));
            worker.speech.provide_chunk(generation, index, 0, Some(SpeechChunk { text: format!("Passage {index}."), marker: index as u64, next_cursor: None }));
        }
        worker.synchronize();
        assert_eq!(worker.player().len(), 3, "paused narration fills the same one-minute audio budget");
        assert!(worker.player().is_paused());
        assert!(worker.speech.shared.paused.load(Ordering::Acquire));
        assert_eq!(worker.speech.shared.generation.load(Ordering::Acquire), generation);
        assert_eq!(worker.speech.shared.cursor.load(Ordering::Acquire), 0);
        assert!(worker.speech.events.try_recv().is_err(), "preparation must not advance highlighting or finish playback");
        assert!(worker.generated.try_recv().is_err(), "generation sleeps once the buffer is full");
        worker.speech.stop();
        worker.synchronize();
        assert!(worker.generated.try_recv().is_err(), "stopping must not continue filling the remaining document");
    }

    #[test]
    fn paused_reader_continues_requesting_text_and_refills_after_resume() {
        let worker = TestWorker::new(20 * 1024);
        let generation = worker.speech.read_items_from(4, 0, 0);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: (0) as u64, next_cursor: None }));
        let samples = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "First.");
        worker.synchronize();
        worker.speech.set_playing(false).unwrap();
        for (index, text) in [(1, "Second."), (2, "Third."), (3, "Fourth.")] {
            assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: requested, .. } if requested == index));
            worker.speech.provide_chunk(generation, index, 0, Some(SpeechChunk { text: text.into(), marker: (index as u32 * 10) as u64, next_cursor: None }));
            if index < 3 {
                assert_eq!(receive(&worker.generated), text);
            }
        }
        worker.synchronize();
        assert_eq!(worker.player().len(), 3);
        assert!(worker.player().is_paused());
        assert!(worker.generated.try_recv().is_err(), "ready text waits when the audio budget is full");
        assert!(worker.speech.events.try_recv().is_err(), "paused preparation must not announce future passages");
        worker.speech.set_playing(true).unwrap();
        // Include the queued paragraph gaps when freeing audio capacity.
        consume_audio(&samples, 1024);
        assert_eq!(receive(&worker.generated), "Fourth.");
        assert!(matches!(next_event(&worker), SpeechEvent::Started { generation: current, index: 0, marker } if current == generation && marker == (0) as u64));
    }

    #[test]
    fn playback_and_highlighting_start_before_synthesis_finishes() {
        let (release, gate) = mpsc::channel();
        let worker = TestWorker::with_streaming_controls(512, Duration::ZERO, VOICE_IDLE_TIMEOUT, None, Some(Arc::new(Mutex::new(gate))));
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First sentence. Second sentence.".into(), marker: (0) as u64, next_cursor: None }));
        let samples = receive(&worker.opened);
        receive(&worker.generated);
        let player = worker.player();
        consume_audio(&samples, 256);
        assert!(matches!(next_event(&worker), SpeechEvent::Started { generation: started, index: 0, marker } if started == generation && marker == (0) as u64));
        wait_until(|| {
            samples.lock().unwrap().next();
            player.empty()
        });
        assert!(worker.speech.events.try_recv().is_err(), "draining a partial segment must not finish the passage");
        release.send(()).unwrap();
        worker.synchronize();
        consume_audio(&samples, 256);
        assert!(worker.speech.events.try_recv().is_err(), "later segments must not repeat or clear the highlight");
        wait_until(|| {
            samples.lock().unwrap().next();
            player.empty()
        });
        assert_eq!(finished_generation(&worker), generation);
    }

    #[test]
    fn navigating_during_streaming_discards_unfinished_and_buffered_audio() {
        let (release, gate) = mpsc::channel();
        let worker = TestWorker::with_streaming_controls(512, Duration::ZERO, VOICE_IDLE_TIMEOUT, None, Some(Arc::new(Mutex::new(gate))));
        let old_generation = worker.speech.read_items_from(2, 0, 0);
        next_event(&worker);
        worker.speech.provide_chunk(old_generation, 0, 0, Some(SpeechChunk { text: "Old first. Old second.".into(), marker: (0) as u64, next_cursor: None }));
        let old_samples = receive(&worker.opened);
        receive(&worker.generated);
        worker.player();
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { generation, index: 1, .. } if generation == old_generation));
        let generation = worker.speech.skip_to(1);
        for _ in 0..128 {
            assert_ne!(old_samples.lock().unwrap().next(), Some(0.25), "cancellation must silence already queued segments");
        }
        release.send(()).unwrap();
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { generation: requested, index: 1, .. } if requested == generation));
        worker.speech.provide_chunk(generation, 1, 0, Some(SpeechChunk { text: "New first. New second.".into(), marker: (100) as u64, next_cursor: None }));
        assert_eq!(receive(&worker.generated), "New first. New second.");
        worker.player();
        let samples = worker.opened.try_recv().unwrap_or_else(|_| old_samples.clone());
        consume_audio(&samples, 1);
        assert!(matches!(next_event(&worker), SpeechEvent::Started { generation: started, index: 1, marker } if started == generation && marker == (100) as u64));
        release.send(()).unwrap();
        worker.synchronize();
        assert!(worker.speech.events.try_recv().is_err());
    }

    #[test]
    #[ignore = "requires installed Alba and George voice assets"]
    fn installed_voices_deliver_incremental_audio_without_repeating_the_final_waveform() {
        for voice in [Voice::Alba, Voice::George] {
            let model = load_voice(voice).expect("load installed voice");
            let (shared, _receiver) = shared();
            let segments = Arc::new(Mutex::new(Vec::new()));
            let output = segments.clone();
            let started = Instant::now();
            let mut config = narration_config(1.0, 1.0);
            config.sid = voice.speaker_id();
            SpeechEngine::generate(&model, "The first sentence is ready. The second sentence follows.", &config, &shared, 4, move |audio| {
                output.lock().unwrap().push((audio.samples.len(), audio.last, started.elapsed()));
                true
            })
            .expect("stream synthesis segments");
            let segments = segments.lock().unwrap();
            assert!(segments.len() >= 2, "{voice:?} must deliver completed sentences separately");
            assert!(segments.iter().all(|(samples, _, _)| *samples > 0));
            assert!(segments[..segments.len() - 1].iter().all(|(_, last, _)| !last));
            assert!(segments.last().unwrap().1);
            assert!(segments[0].2 < segments.last().unwrap().2);
            println!("{voice:?}: {} segments; first ready at {:.2}s, finished at {:.2}s; playback speed 1×", segments.len(), segments[0].2.as_secs_f64(), segments.last().unwrap().2.as_secs_f64());
        }
    }

    #[test]
    fn changing_voice_restarts_the_current_passage_and_keeps_pause_state() {
        let worker = TestWorker::new(8192);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Current passage.".into(), marker: 0, next_cursor: None }));
        let _old_audio = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "Current passage.");
        assert_eq!(receive(&worker.loaded_voices), Voice::Alba);
        assert_eq!(receive(&worker.speaker_ids), 0);
        worker.player();
        worker.speech.set_playing(false).unwrap();
        worker.speech.configure(SpeechSettings { voice: NarrationVoice::George, ..Default::default() }).unwrap();
        let generation = worker.speech.generation();
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Current passage.".into(), marker: 0, next_cursor: None }));
        receive(&worker.unloaded);
        receive(&worker.opened);
        assert_eq!(receive(&worker.loaded_voices), Voice::George);
        assert_eq!(receive(&worker.generated), "Current passage.");
        assert_eq!(receive(&worker.speaker_ids), 26);
        assert_eq!(worker.speech.shared.generation.load(Ordering::Acquire), generation);
        assert!(worker.speech.shared.paused.load(Ordering::Acquire));
        assert!(worker.player().is_paused());
        assert_eq!(worker.loads.load(Ordering::Acquire), 2);
    }

    #[test]
    fn inactive_reader_voice_choice_does_not_change_the_active_reader() {
        let worker = TestWorker::new(8192);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Active reader.".into(), marker: 0, next_cursor: None }));
        receive(&worker.opened);
        receive(&worker.generated);
        assert_eq!(receive(&worker.loaded_voices), Voice::Alba);
        let inactive = DesktopSpeech::for_worker(worker.speech.shared.clone());
        inactive.configure(SpeechSettings { voice: NarrationVoice::George, ..Default::default() }).unwrap();
        assert_eq!(worker.speech.shared.settings().voice, NarrationVoice::Alba);
        assert_eq!(worker.loads.load(Ordering::Acquire), 1);
        let generation = inactive.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&inactive.events), SpeechEvent::Requested { index: 0, .. }));
        inactive.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "New reader.".into(), marker: 0, next_cursor: None }));
        receive(&worker.unloaded);
        assert_eq!(receive(&worker.loaded_voices), Voice::George);
        assert_eq!(receive(&worker.generated), "New reader.");
        assert_eq!(worker.loads.load(Ordering::Acquire), 2);
    }

    fn shared() -> (Arc<Shared>, mpsc::Receiver<Command>) {
        let (commands, receiver) = mpsc::channel();
        (
            Arc::new(Shared {
                commands,
                generation: AtomicU64::new(4),
                paused: AtomicBool::new(false),
                cursor: AtomicUsize::new(0),
                count: AtomicUsize::new(2),
                end: AtomicUsize::new(usize::MAX),
                output: Mutex::new(Weak::new()),
                gain: AtomicU32::new(1.0f32.to_bits()),
                route: Mutex::new(None),
            }),
            receiver,
        )
    }

    fn source(shared: &Arc<Shared>, events: &Sender<SpeechEvent>, index: usize, samples: impl Into<Arc<Vec<f32>>>, silence: usize, refill_at: usize) -> (PcmSource<SpeechFragment>, Arc<AtomicUsize>) {
        let samples = samples.into();
        let buffered = Arc::new(AtomicUsize::new(samples.len() + silence));
        let observer = SpeechFragment { shared: shared.clone(), events: events.clone(), buffered: buffered.clone(), refill_at, generation: 4, index, marker: 0, announce: true };
        (PcmSource::single(PcmBlock { samples, silence, marker: () }, observer, NonZeroU16::MIN, NonZeroU32::new(22050).unwrap()), buffered)
    }

    #[test]
    fn owned_pcm_keeps_the_allocation_and_releases_it_before_the_gap() {
        let (shared, _receiver) = shared();
        let (events, _) = async_channel::unbounded();
        let samples = Arc::new(vec![0.1, 0.2, 0.3]);
        let allocation = Arc::downgrade(&samples);
        let (mut pcm, _) = source(&shared, &events, 0, samples, 2, 256);
        assert_eq!(pcm.total_duration(), Some(Duration::from_secs_f64(5.0 / 22050.0)));
        assert!(allocation.upgrade().is_some());
        assert_eq!(pcm.next(), Some(0.1));
        assert_eq!(pcm.next(), Some(0.2));
        assert_eq!(pcm.next(), Some(0.3));
        assert!(allocation.upgrade().is_none(), "release PCM before emitting the gap");
        assert_eq!(pcm.collect::<Vec<_>>(), [0.0, 0.0]);
    }

    #[test]
    fn reader_endpoints_share_the_single_process_worker() {
        let first = DesktopSpeech::new().unwrap();
        let second = DesktopSpeech::new().unwrap();
        assert!(Arc::ptr_eq(&first.shared, &second.shared));
        assert_ne!(first.client.id, second.client.id);
        assert!(!first.is_current());
        assert!(!second.is_current());
    }

    #[test]
    fn opening_a_speech_session_and_changing_settings_does_not_load_the_voice() {
        let worker = TestWorker::new(8192);
        worker.speech.configure(SpeechSettings { rate: 1.25, ..Default::default() }).unwrap();
        worker.synchronize();
        assert_eq!(worker.loads.load(Ordering::Acquire), 0);
        assert!(worker.opened.try_recv().is_err());

        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Start reading only when requested.".into(), marker: 0, next_cursor: None }));
        assert_eq!(receive(&worker.generated), "Start reading only when requested.");
        assert_eq!(worker.loads.load(Ordering::Acquire), 1);
    }

    #[test]
    fn skipping_before_a_lazy_batch_starts_retains_its_item_count() {
        let worker = TestWorker::new(8192);
        let hold = worker.hold();
        worker.speech.read_items_from(12, 3, 50);
        let generation = worker.speech.skip_to(7);
        drop(hold);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { generation: requested, index: 7, cursor: 0, .. } if requested == generation));
        assert_eq!(worker.loads.load(Ordering::Acquire), 0);
    }

    #[test]
    fn cancelled_queued_controls_do_not_retire_the_existing_output() {
        let worker = TestWorker::new(8192);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Original item.".into(), marker: 0, next_cursor: None }));
        let _samples = receive(&worker.opened);
        receive(&worker.generated);
        let player = worker.player();
        worker.speech.set_playing(false).unwrap();
        let hold = worker.hold();
        worker.speech.read_items_from(10, 0, 0);
        worker.speech.skip_to(1);
        worker.speech.read_items_from(1, 0, 0);
        worker.speech.cancel();
        drop(hold);
        worker.synchronize();
        assert!(Arc::ptr_eq(&player, worker.speech.shared.output.lock().unwrap().upgrade().as_ref().unwrap()));
        assert!(worker.retired.try_recv().is_err());
        assert!(worker.generated.try_recv().is_err());
        assert!(worker.speech.events.try_recv().is_err());
    }

    #[test]
    fn switching_readers_reuses_the_voice_and_routes_events_only_to_the_active_reader() {
        let worker = TestWorker::new(8192);
        let former = DesktopSpeech::for_worker(worker.speech.shared.clone());
        let first_generation = former.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&former.events), SpeechEvent::Requested { index: 0, .. }));
        former.provide_chunk(first_generation, 0, 0, Some(SpeechChunk { text: "First reader.".into(), marker: 0, next_cursor: None }));
        let _old_samples = receive(&worker.opened);
        receive(&worker.generated);
        worker.player();
        let current = DesktopSpeech::for_worker(worker.speech.shared.clone());
        current.configure(SpeechSettings { rate: 1.5, ..Default::default() }).unwrap();
        assert_eq!(current.shared.settings().rate, 1.0, "inactive settings stay local");
        let generation = current.read_items_from(2, 1, 20);
        assert!(matches!(reader_event(&former.events), SpeechEvent::Stopped { generation: stopped } if stopped == first_generation));
        assert!(matches!(reader_event(&current.events), SpeechEvent::Requested { generation: requested, index: 1, cursor: 20, .. } if requested == generation));
        former.set_playing(false).unwrap();
        former.set_playing(true).unwrap();
        former.stop();
        former.cancel();
        former.skip_to(0);
        former.set_end_fragment(Some(0));
        former.configure(SpeechSettings { rate: 0.7, ..Default::default() }).unwrap();
        former.configure(SpeechSettings { rate: 0.7, paragraph_pause: 1.0, ..Default::default() }).unwrap();
        former.provide_chunk(first_generation, 0, 0, Some(SpeechChunk { text: "Old text.".into(), marker: (0) as u64, next_cursor: None }));
        assert_eq!(current.shared.generation.load(Ordering::Acquire), generation);
        assert!(!current.shared.paused.load(Ordering::Acquire));
        assert_eq!(current.shared.settings().rate, 1.5);
        assert_eq!(current.shared.settings().paragraph_pause, 0.25);
        assert_eq!(current.shared.count.load(Ordering::Acquire), 2);
        assert_eq!(current.shared.end.load(Ordering::Acquire), usize::MAX);
        drop(former);
        current.provide_chunk(generation, 1, 20, Some(SpeechChunk { text: "Current reader.".into(), marker: (20) as u64, next_cursor: None }));
        assert_eq!(receive(&worker.generated), "Current reader.");
        worker.synchronize();
        let samples = receive(&worker.opened);
        worker.player();
        receive(&worker.retired);
        assert_eq!(worker.loads.load(Ordering::Acquire), 1);
        consume_audio(&samples, 1);
        assert!(matches!(reader_event(&current.events), SpeechEvent::Started { generation: started, index: 1, .. } if started == generation));
        assert!(worker.speech.events.try_recv().is_ok(), "the original fixture reader received its takeover stop");
        assert!(worker.speech.events.try_recv().is_err(), "inactive readers must not consume the current reader's events");
    }

    #[test]
    fn skipping_paused_audio_prepares_the_new_item_without_waiting_for_a_callback() {
        let worker = TestWorker::new(25600);
        let generation = worker.speech.read_items_from(2, 0, 0);
        for (index, text) in ["First item.", "Second item."].into_iter().enumerate() {
            assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: requested, .. } if requested == index));
            worker.speech.provide_chunk(generation, index, 0, Some(SpeechChunk { text: text.into(), marker: index as u64, next_cursor: None }));
        }
        let _old_samples = receive(&worker.opened);
        receive(&worker.generated);
        worker.player();
        worker.speech.set_playing(false).unwrap();
        let generation = worker.speech.skip_to(1);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 1, .. }));
        worker.speech.provide_chunk(generation, 1, 0, Some(SpeechChunk { text: "Second item.".into(), marker: 1, next_cursor: None }));
        assert_eq!(receive(&worker.generated), "Second item.");
        let samples = receive(&worker.opened);
        receive(&worker.retired);
        let player = worker.player();
        assert!(player.is_paused());
        assert!(worker.speech.shared.paused.load(Ordering::Acquire));
        assert_eq!(worker.loads.load(Ordering::Acquire), 1);
        worker.speech.set_playing(true).unwrap();
        consume_audio(&samples, 1);
        assert!(matches!(next_event(&worker), SpeechEvent::Started { generation: started, index: 1, .. } if started == generation));
    }

    #[test]
    fn virtual_silence_counts_towards_buffering_and_drop_reclaims_the_tail() {
        let (shared, received) = shared();
        let (events, _) = async_channel::unbounded();
        let (mut audio, buffered) = source(&shared, &events, 0, vec![0.25; 64], 256, 256);
        assert_eq!(audio.by_ref().take(64).collect::<Vec<_>>(), vec![0.25; 64]);
        assert_eq!(audio.by_ref().take(65).collect::<Vec<_>>(), vec![0.0; 65]);
        assert_eq!(buffered.load(Ordering::Acquire), 192);
        assert!(matches!(received.try_recv(), Ok(Command::Wake)), "silence consumption crosses the refill threshold too");
        assert!(received.try_recv().is_err());
        drop(audio);
        assert_eq!(buffered.load(Ordering::Acquire), 0, "drop includes silence and the uncredited final sample");
        assert!(matches!(received.try_recv(), Ok(Command::Wake)));
    }

    #[test]
    fn pause_resume_keeps_exact_samples_and_queued_item() {
        let (shared, _receiver) = shared();
        let (events, received) = async_channel::unbounded();
        let (player, mut output) = Player::new();
        let player = Arc::new(Output::new(player, TestOutput { _samples: None, retired: mpsc::channel().0, paused: AtomicBool::new(true), states: mpsc::channel().0 }, Duration::ZERO));
        player.play().unwrap();
        *shared.output.lock().unwrap() = Arc::downgrade(&player);
        let speech = DesktopSpeech::test_handle(events.clone(), received.clone(), shared.clone());
        let (baseline, mut expected) = Player::new();
        for index in 0..2 {
            let samples: Vec<_> = (0..4096).map(|sample| (index * 4096 + sample + 1) as f32 / 10000.0).collect();
            baseline.append(SamplesBuffer::new(NonZeroU16::new(1).unwrap(), NonZeroU32::new(22050).unwrap(), samples.clone()));
            player.append(source(&shared, &events, index, samples, 0, 22050 * 8).0);
        }
        for _ in 0..1000 {
            assert_eq!(output.next(), expected.next());
        }
        speech.set_playing(false).unwrap();
        // Rodio applies control changes at its next control interval. Account
        // for those samples before checking the fully paused source.
        let mut paused = false;
        for _ in 0..1000 {
            let sample = output.next().unwrap();
            if sample == 0.0 {
                paused = true;
                break;
            }
            assert_eq!(Some(sample), expected.next());
        }
        assert!(paused);
        for _ in 0..4096 {
            assert_eq!(output.next(), Some(0.0));
        }
        assert_eq!(shared.generation.load(Ordering::Acquire), 4);
        assert_eq!(shared.cursor.load(Ordering::Acquire), 0);
        assert!(matches!(received.try_recv(), Ok(SpeechEvent::Started { index: 0, .. })));
        assert!(received.try_recv().is_err());
        speech.set_playing(true).unwrap();
        let first = (0..1000).find_map(|_| output.next().filter(|sample| *sample != 0.0)).expect("resume");
        assert_eq!(Some(first), expected.next());
        for _ in 0..6000 {
            assert_eq!(output.next(), expected.next());
        }
        assert!(matches!(received.try_recv(), Ok(SpeechEvent::Started { index: 1, .. })));
        speech.stop();
        *shared.output.lock().unwrap() = Weak::new();
    }

    #[test]
    fn navigating_back_reuses_completed_audio_and_announces_the_current_position() {
        let worker = TestWorker::new(1024 * AUDIO_BUFFER_SECONDS);
        let generation = worker.speech.read_items_from(2, 0, 0);
        for (index, text) in ["First item.", "Second item."].into_iter().enumerate() {
            assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: requested, .. } if requested == index));
            worker.speech.provide_chunk(generation, index, 0, Some(SpeechChunk { text: text.into(), marker: index as u64, next_cursor: None }));
        }
        let _original = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "First item.");
        worker.synchronize();
        worker.speech.set_playing(false).unwrap();
        let generation = worker.speech.skip_to(1);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 1, .. }));
        worker.speech.provide_chunk(generation, 1, 0, Some(SpeechChunk { text: "Second item.".into(), marker: 1, next_cursor: None }));
        let _second = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "Second item.");
        worker.synchronize();
        let generation = worker.speech.skip_to(0);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First item.".into(), marker: 0, next_cursor: None }));
        let replay = receive(&worker.opened);
        worker.synchronize();
        assert!(worker.generated.try_recv().is_err(), "navigation must reuse completed synthesis");
        assert!(worker.player().is_paused(), "navigation preserves pause state");
        worker.speech.set_playing(true).unwrap();
        consume_audio(&replay, 1);
        assert!(matches!(next_event(&worker), SpeechEvent::Started { generation: current, index: 0, .. } if current == generation));
    }

    #[test]
    fn restarting_narration_reuses_audio_with_fresh_reader_highlights() {
        let worker = TestWorker::new(1024 * AUDIO_BUFFER_SECONDS);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Same words.".into(), marker: (0) as u64, next_cursor: None }));
        let _original = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "Same words.");
        worker.synchronize();
        worker.speech.cancel();
        let generation = worker.speech.read_items_from(3, 2, 40);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 2, cursor: 40, .. }));
        worker.speech.provide_chunk(generation, 2, 40, Some(SpeechChunk { text: "Same words.".into(), marker: (40) as u64, next_cursor: None }));
        let replay = receive(&worker.opened);
        worker.synchronize();
        assert!(worker.generated.try_recv().is_err());
        consume_audio(&replay, 1);
        assert!(matches!(next_event(&worker), SpeechEvent::Started { generation: current, index: 2, marker } if current == generation && marker == (40) as u64));
    }

    #[test]
    fn low_buffer_signal_fires_once_before_the_chunk_ends() {
        let (shared, received) = shared();
        let (events, _) = async_channel::unbounded();
        let (mut audio, buffered) = source(&shared, &events, 0, vec![0.25; 1000], 0, 256);
        for _ in 0..768 {
            assert_eq!(audio.next(), Some(0.25));
        }
        assert!(matches!(received.try_recv(), Ok(Command::Wake)));
        assert!(received.try_recv().is_err());
        for _ in 0..200 {
            assert_eq!(audio.next(), Some(0.25));
        }
        assert!(received.try_recv().is_err(), "consumption below the threshold must not keep waking the worker");
        drop(audio);
        assert_eq!(buffered.load(Ordering::Acquire), 0);
        assert!(matches!(received.try_recv(), Ok(Command::Wake)), "retirement frees a queue slot");
    }

    #[test]
    fn worker_refills_before_a_long_chunk_ends_and_ignores_stale_stops() {
        let worker = TestWorker::new(1024 * AUDIO_BUFFER_SECONDS);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: Some(6) }));
        let samples = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "First.");
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, cursor: 6, .. }));
        worker.speech.provide_chunk(generation, 0, 6, Some(SpeechChunk { text: "Second.".into(), marker: 6, next_cursor: Some(13) }));
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, cursor: 13, .. }));
        worker.speech.provide_chunk(generation, 0, 13, Some(SpeechChunk { text: "Third.".into(), marker: 13, next_cursor: None }));
        let player = worker.player();
        assert!(worker.generated.try_recv().is_err(), "a minute of audio is enough to sleep");
        worker.speech.shared.commands.send(Command::Stop { generation: generation - 1 }).unwrap();
        consume_audio(&samples, 128);
        assert_eq!(receive(&worker.generated), "Second.");
        wait_until(|| player.len() == 2);
        assert!(worker.retired.try_recv().is_err(), "an old stop must not close the new session");
        assert!(worker.generated.try_recv().is_err(), "the worker waits again once refilled");
    }

    #[test]
    fn settings_changes_discard_buffered_audio_and_preserve_pause() {
        let worker = TestWorker::new(1024 * AUDIO_BUFFER_SECONDS);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Current.".into(), marker: 0, next_cursor: None }));
        let old_samples = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "Current.");
        worker.player();
        worker.speech.set_playing(false).unwrap();
        for settings in [SpeechSettings { rate: 1.5, ..Default::default() }, SpeechSettings { rate: 1.5, paragraph_pause: 0.5, ..Default::default() }] {
            let old_generation = worker.speech.generation();
            worker.speech.configure(settings).unwrap();
            let generation = worker.speech.generation();
            assert!(generation > old_generation);
            assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, .. }));
            worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Current.".into(), marker: 0, next_cursor: None }));
            assert_eq!(receive(&worker.generated), "Current.");
            receive(&worker.opened);
            worker.synchronize();
            assert!(worker.player().is_paused());
            assert_eq!(worker.speech.shared.settings().rate, 1.5);
            assert_eq!(worker.loads.load(Ordering::Acquire), 1);
            for _ in 0..256 {
                assert_ne!(old_samples.lock().unwrap().next(), Some(0.25), "old buffered speech must not resume");
            }
        }
    }

    #[test]
    fn reader_chunks_keep_source_ranges_and_request_the_next_cursor() {
        let worker = TestWorker::new(25600);
        let generation = worker.speech.read_items_from(1, 0, 47);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, cursor: 47, .. }));
        worker.speech.provide_chunk(generation, 0, 47, Some(SpeechChunk { text: "First. Still first chunk.".into(), marker: (47) as u64, next_cursor: Some(120) }));
        let samples = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "First. Still first chunk.", "reader chunks must not be split again");
        worker.player();
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, cursor: 120, max_chars: MAX_CHUNK_CHARS, .. }));
        assert!(worker.speech.events.try_recv().is_err(), "highlighting starts with playback, not synthesis");
        consume_audio(&samples, 128);
        match next_event(&worker) {
            SpeechEvent::Started { index: 0, marker, .. } => assert_eq!(marker, (47) as u64),
            other => panic!("unexpected event: {other:?}"),
        }
        worker.speech.provide_chunk(generation, 0, 120, Some(SpeechChunk { text: "Last chunk.".into(), marker: (120) as u64, next_cursor: None }));
        assert_eq!(receive(&worker.generated), "Last chunk.");
        wait_until(|| worker.player().len() == 2);
        consume_audio(&samples, 25473);
        match next_event(&worker) {
            SpeechEvent::Started { index: 0, marker, .. } => assert_eq!(marker, (120) as u64),
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(worker.speech.events.try_recv().is_err(), "the final chunk does not request more text");
    }

    #[test]
    fn text_prefetch_overlaps_synthesis_and_navigation_discards_its_response() {
        let (release, gate) = mpsc::channel();
        let worker = TestWorker::with_controls(1024, Duration::ZERO, VOICE_IDLE_TIMEOUT, Some(Arc::new(Mutex::new(gate))));
        let generation = worker.speech.read_items_from(3, 0, 0);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, cursor: 0, max_chars: MAX_CHUNK_CHARS, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Opening sentence.".into(), marker: (0) as u64, next_cursor: Some(100) }));
        assert_eq!(receive(&worker.generated), "Opening sentence.");
        // Inference is still blocked. The reader can already extract the next
        // sentence and deliver it while the worker is occupied.
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, cursor: 100, max_chars: MAX_CHUNK_CHARS, .. }));
        worker.speech.provide_chunk(generation, 0, 100, Some(SpeechChunk { text: "Stale prefetched sentence.".into(), marker: (100) as u64, next_cursor: None }));
        let next = worker.speech.skip_to(2);
        release.send(()).unwrap();
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { generation, index: 2, cursor: 0, max_chars: MAX_CHUNK_CHARS } if generation == next));
        worker.speech.provide_chunk(next, 2, 0, Some(SpeechChunk { text: "New position.".into(), marker: (200) as u64, next_cursor: None }));
        assert_eq!(receive(&worker.generated), "New position.");
        release.send(()).unwrap();
        worker.player();
        worker.synchronize();
        assert!(worker.generated.try_recv().is_err(), "discard stale prefetched text before synthesis");
    }

    #[test]
    fn skipping_discards_old_chunk_responses_and_starts_at_the_items_first_glyph() {
        let worker = TestWorker::new(8192);
        let old = worker.speech.read_items_from(2, 0, 99);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 0, cursor: 99, .. }));
        let generation = worker.speech.skip_to(1);
        assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: 1, cursor: 0, .. }));
        let chunk = || Some(SpeechChunk { text: "New item.".into(), marker: (200) as u64, next_cursor: None });
        worker.speech.provide_chunk(old, 0, 99, chunk());
        worker.speech.provide_chunk(generation, 1, 99, chunk());
        worker.synchronize();
        assert!(worker.generated.try_recv().is_err(), "only the matching request can supply audio");
        worker.speech.provide_chunk(generation, 1, 0, chunk());
        let samples = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "New item.");
        worker.player();
        consume_audio(&samples, 1);
        match next_event(&worker) {
            SpeechEvent::Started { generation: started, index: 1, marker } => {
                assert_eq!(started, generation);
                assert_eq!(marker, (200) as u64);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn empty_reader_items_advance_without_loading_the_voice() {
        let worker = TestWorker::new(8192);
        let generation = worker.speech.read_items_from(2, 0, 0);
        for index in 0..2 {
            assert!(matches!(next_event(&worker), SpeechEvent::Requested { index: requested, cursor: 0, .. } if requested == index));
            worker.speech.provide_chunk(generation, index, 0, None);
        }
        assert_eq!(finished_generation(&worker), generation);
        assert_eq!(worker.loads.load(Ordering::Relaxed), 0);
        assert!(worker.opened.try_recv().is_err());
    }

    #[test]
    fn stop_closes_paused_output_and_restart_reuses_the_loaded_voice() {
        let worker = TestWorker::new(8192);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        let samples = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "First.");
        worker.player();
        worker.speech.set_playing(false).unwrap();
        worker.speech.stop();
        receive(&worker.retired);
        assert!(worker.speech.shared.output.lock().unwrap().upgrade().is_none());
        assert_eq!(worker.loads.load(Ordering::Relaxed), 1);
        drop(samples);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Again.".into(), marker: 0, next_cursor: None }));
        let _samples = receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "Again.");
        worker.player();
        assert_eq!(worker.loads.load(Ordering::Relaxed), 1, "stop releases the device while retaining the voice");
    }

    #[test]
    fn stopping_session_leaves_voice_retirement_to_the_worker() {
        let worker = TestWorker::with_timeouts(8192, Duration::ZERO, Duration::from_millis(100));
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        receive(&worker.opened);
        receive(&worker.generated);
        worker.player();
        worker.speech.set_playing(false).unwrap();
        worker.speech.stop();
        receive(&worker.retired);
        receive(&worker.unloaded);
        worker.synchronize();
        assert!(worker.speech.shared.output.lock().unwrap().upgrade().is_none());
        assert!(worker.speech.shared.output.lock().unwrap().upgrade().is_none());
        assert!(worker.speech.shared.route.lock().unwrap().is_none());
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Again.".into(), marker: 0, next_cursor: None }));
        receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "Again.");
        assert_eq!(worker.loads.load(Ordering::Relaxed), 2, "starting again must reload the released voice");
    }

    #[test]
    fn superseded_release_and_dropping_an_inactive_endpoint_keep_the_current_reader_alive() {
        let worker = TestWorker::new(8192);
        let former = DesktopSpeech::for_worker(worker.speech.shared.clone());
        let generation = former.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&former.events), SpeechEvent::Requested { index: 0, .. }));
        former.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        receive(&worker.opened);
        receive(&worker.generated);
        worker.player();
        let hold = worker.hold();
        former.stop();
        let current = DesktopSpeech::for_worker(worker.speech.shared.clone());
        let generation = current.read_items_from(1, 0, 0);
        drop(former);
        drop(hold);
        assert!(matches!(reader_event(&current.events), SpeechEvent::Requested { index: 0, .. }));
        current.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Current reader.".into(), marker: 0, next_cursor: None }));
        assert_eq!(receive(&worker.generated), "Current reader.");
        worker.synchronize();
        assert!(worker.unloaded.try_recv().is_err(), "a stale release must not unload the active voice");
        assert_eq!(worker.loads.load(Ordering::Relaxed), 1);
        let inactive = DesktopSpeech::for_worker(worker.speech.shared.clone());
        drop(inactive);
        worker.synchronize();
        assert!(worker.unloaded.try_recv().is_err());
        assert!(current.shared.output.lock().unwrap().upgrade().is_some());
        assert!(current.shared.output.lock().unwrap().upgrade().is_some());
        assert_eq!(current.shared.generation.load(Ordering::Acquire), generation);
        assert!(current.is_current());
    }

    #[test]
    fn stopped_voice_unloads_at_the_idle_deadline_and_reloads_on_restart() {
        let idle = Duration::from_millis(100);
        let worker = TestWorker::with_timeouts(8192, Duration::ZERO, idle);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        receive(&worker.opened);
        receive(&worker.generated);
        worker.player();
        let stopped = Instant::now();
        worker.speech.stop();
        receive(&worker.retired);
        receive(&worker.unloaded);
        assert!(stopped.elapsed() >= idle, "keep the voice warm during the idle grace period");
        assert_eq!(worker.loads.load(Ordering::Relaxed), 1);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Again.".into(), marker: 0, next_cursor: None }));
        receive(&worker.opened);
        assert_eq!(receive(&worker.generated), "Again.");
        worker.player();
        assert_eq!(worker.loads.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn restarting_cancels_voice_retirement_and_a_stale_stop_cannot_restore_it() {
        let idle = Duration::from_millis(100);
        let worker = TestWorker::with_timeouts(8192, Duration::ZERO, idle);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        receive(&worker.opened);
        receive(&worker.generated);
        worker.player();
        worker.speech.stop();
        receive(&worker.retired);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Again.".into(), marker: 0, next_cursor: None }));
        receive(&worker.opened);
        receive(&worker.generated);
        worker.player();
        worker.speech.shared.commands.send(Command::Stop { generation: generation - 1 }).unwrap();
        worker.synchronize();
        assert!(worker.unloaded.recv_timeout(idle * 2).is_err(), "active playback must keep its model beyond the old idle deadline");
        assert_eq!(worker.loads.load(Ordering::Relaxed), 1);
        worker.speech.stop();
        receive(&worker.retired);
        receive(&worker.unloaded);
    }

    #[test]
    fn pausing_keeps_the_voice_and_pcm_beyond_the_idle_timeout() {
        let idle = Duration::from_millis(50);
        let worker = TestWorker::with_timeouts(8192, Duration::ZERO, idle);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        let samples = receive(&worker.opened);
        receive(&worker.generated);
        let player = worker.player();
        assert!(!receive(&worker.device_states), "start resumes the device only after audio is queued");
        consume_audio(&samples, 128);
        worker.speech.set_playing(false).unwrap();
        assert!(receive(&worker.device_states), "pause suspends device output immediately");
        worker.synchronize();
        assert!(worker.unloaded.recv_timeout(idle * 2).is_err());
        assert!(worker.retired.try_recv().is_err());
        assert_eq!(worker.loads.load(Ordering::Relaxed), 1);
        assert_eq!(player.len(), 1);
        worker.speech.set_playing(true).unwrap();
        assert!(!receive(&worker.device_states));
        assert!(Arc::ptr_eq(&player, &worker.player()), "resume keeps the same player and its retained sources");
        consume_audio(&samples, 1);
        assert_eq!(worker.loads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn exhausted_audio_finishes_after_resume_without_a_polling_timer() {
        let worker = TestWorker::new(16);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        let samples = receive(&worker.opened);
        receive(&worker.generated);
        let player = worker.player();
        consume_audio(&samples, 16);
        // Simulate the boundary where pause is published just as the output
        // consumes the final sample, before Rodio applies its pause control.
        worker.speech.shared.paused.store(true, Ordering::Release);
        wait_until(|| {
            samples.lock().unwrap().next();
            player.empty()
        });
        worker.speech.set_playing(true).unwrap();
        assert_eq!(finished_generation(&worker), generation);
    }

    #[test]
    fn natural_completion_drains_device_buffers_before_retiring_output() {
        let delay = Duration::from_millis(100);
        let worker = TestWorker::with_drain_time(16, delay);
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        let samples = receive(&worker.opened);
        receive(&worker.generated);
        let player = worker.player();
        consume_audio(&samples, 16);
        wait_until(|| {
            samples.lock().unwrap().next();
            player.empty()
        });
        assert_eq!(finished_generation(&worker), generation);
        let stopped = Instant::now();
        worker.speech.stop();
        receive(&worker.retired);
        assert!(stopped.elapsed() >= delay, "closing the device immediately could cut off its final buffers");
        assert!(worker.speech.shared.output.lock().unwrap().upgrade().is_none());
    }

    #[test]
    fn a_new_batch_reuses_output_during_the_completion_drain() {
        let worker = TestWorker::with_drain_time(16, Duration::from_secs(1));
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "First.".into(), marker: 0, next_cursor: None }));
        let samples = receive(&worker.opened);
        receive(&worker.generated);
        let player = worker.player();
        consume_audio(&samples, 16);
        wait_until(|| {
            samples.lock().unwrap().next();
            player.empty()
        });
        assert_eq!(finished_generation(&worker), generation);
        worker.speech.stop();
        worker.synchronize();
        assert!(worker.retired.try_recv().is_err());
        let generation = worker.speech.read_items_from(1, 0, 0);
        assert!(matches!(reader_event(&worker.speech.events), SpeechEvent::Requested { index: 0, .. }));
        worker.speech.provide_chunk(generation, 0, 0, Some(SpeechChunk { text: "Again.".into(), marker: 0, next_cursor: None }));
        assert_eq!(receive(&worker.generated), "Again.");
        worker.player();
        assert!(worker.opened.try_recv().is_err(), "cancel the retirement deadline and reuse the output");
        assert!(worker.retired.try_recv().is_err());
        assert_eq!(worker.loads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn skip_preserves_pause_and_old_audio_cannot_start() {
        let (shared, receiver) = shared();
        shared.paused.store(true, Ordering::Release);
        let (events, received) = async_channel::unbounded();
        let mut old = source(&shared, &events, 0, vec![0.25; 1000], 0, 22050 * 8).0;
        let speech = DesktopSpeech::test_handle(events.clone(), received.clone(), shared.clone());
        let generation = speech.skip_to(1);
        assert!(shared.paused.load(Ordering::Acquire));
        assert_eq!(shared.cursor.load(Ordering::Acquire), 1);
        assert!(matches!(receiver.recv().unwrap(), Command::Read { generation: next, start: 1, .. } if next == generation));
        assert_eq!(shared.count.load(Ordering::Acquire), 2);
        assert_eq!(old.next(), None);
        assert!(received.try_recv().is_err());
        speech.cancel();
        assert_eq!(shared.count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn chapter_limit_preserves_current_audio_and_discards_later_items() {
        let (shared, _receiver) = shared();
        let (events, received) = async_channel::unbounded();
        let mut current = source(&shared, &events, 0, vec![0.1, 0.2, 0.3], 0, 22050 * 8).0;
        let mut later = source(&shared, &events, 1, vec![0.4], 0, 22050 * 8).0;
        let speech = DesktopSpeech::test_handle(events.clone(), received, shared.clone());
        assert_eq!(current.next(), Some(0.1));
        assert_eq!(speech.set_end_fragment(Some(1)), 4);
        assert_eq!(current.next(), Some(0.2));
        assert_eq!(later.next(), None);
        assert_eq!(speech.set_end_fragment(None), 4);
        assert_eq!(current.next(), Some(0.3));
    }

    #[test]
    fn lazy_worker_requests_only_the_current_item_before_loading_the_model() {
        let (shared, receiver) = shared();
        let commands = shared.commands.clone();
        let (events, received) = async_channel::unbounded();
        shared.count.store(100000, Ordering::Release);
        let worker = thread::spawn(move || super::worker(receiver, shared));
        commands.send(Command::Read { generation: 4, start: 500, cursor: 12, events }).unwrap();
        assert!(matches!(received.recv_blocking().unwrap(), SpeechEvent::Requested { generation: 4, index: 500, cursor: 12, .. }));
        assert!(received.try_recv().is_err());
        commands.send(Command::Shutdown).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn dropping_speech_cancels_current_and_queued_audio() {
        let (shared, receiver) = shared();
        let (events, received) = async_channel::unbounded();
        let (player, mut output) = Player::new();
        let player = Arc::new(Output::new(player, TestOutput { _samples: None, retired: mpsc::channel().0, paused: AtomicBool::new(true), states: mpsc::channel().0 }, Duration::ZERO));
        player.play().unwrap();
        *shared.output.lock().unwrap() = Arc::downgrade(&player);
        let speech = DesktopSpeech::test_handle(events.clone(), received.clone(), shared.clone());
        for index in 0..2 {
            player.append(source(&shared, &events, index, vec![0.25; 22050], 0, 22050 * 8).0);
        }
        for _ in 0..1000 {
            output.next();
        }
        assert!(matches!(received.try_recv(), Ok(SpeechEvent::Started { index: 0, .. })));
        drop(speech);
        assert!(matches!(receiver.recv().unwrap(), Command::Stop { .. }), "dropping a session cancels its audio and starts worker-owned idle retirement");
        assert!(receiver.try_recv().is_err(), "dropping a reader must not shut down the shared worker");
        for _ in 0..1000 {
            output.next();
        }
        assert!(player.empty());
        assert!(received.try_recv().is_err());
        *shared.output.lock().unwrap() = Weak::new();
    }

    #[test]
    fn speech_eligibility_respects_declared_languages() {
        assert!(supports_languages(&[]));
        assert!(supports_languages(&["en-GB".into()]));
        assert!(!supports_languages(&["sv".into()]));
    }
}

impl PlaybackBackend for DesktopSpeech {
    fn set_gain(&self, gain: f32) {
        self.owned(|| {
            let output = self.shared.lock(&self.shared.output);
            self.shared.gain.store(gain.to_bits(), Ordering::Release);
            if let Some(output) = output.upgrade() {
                output.set_volume(gain);
            }
        });
    }

    fn set_playing(&self, playing: bool) -> Result<(), SpeechError> {
        self.owned(|| self.shared.set_paused(!playing, &self.client));
        Ok(())
    }
    fn stop(&self) {
        let mut owner = self.shared.lock(&self.shared.route);
        if owner.as_ref().map(|client| client.id) != Some(self.client.id) {
            return;
        }
        self.shared.count.store(0, Ordering::Release);
        self.invalidate_audio();
        #[cfg(target_os = "android")]
        android::stop(self.client.id);
        owner.take();
        self.send(Command::Stop { generation: self.generation() });
    }
    #[cfg(target_os = "android")]
    fn chapter_finished(&self, chapter: usize) {
        self.owned(|| android::chapter_finished(self.client.id, chapter));
    }
}
