use crate::PlaybackError;
use audio_playback::PlaybackBackend;

use crate::{OpeningTiming, lock_state};
#[cfg(not(target_arch = "wasm32"))]
use library_backend::library::AudioStreamControl;
#[cfg(test)]
use std::io::ErrorKind;
use std::io::{BufReader, SeekFrom};
use std::num::{NonZeroU16, NonZeroU32};
#[cfg(feature = "kobo")]
use std::process::Child;
#[cfg(test)]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
#[cfg(any(feature = "kobo", test))]
use std::time::Instant;

use audio_playback::Output;
#[cfg(not(feature = "kobo"))]
use audio_playback::open_default;
use audio_playback::{PcmBlock, PcmSource, QueueObserver};
#[cfg(any(feature = "kobo", test))]
use crossbeam_channel::TryRecvError;
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use rodio::Decoder;
use rodio::source::Source;
use wsola::TimeStretch;

use crate::ReadSeek;

type AudioDecoder = Decoder<BufReader<Box<dyn ReadSeek>>>;

#[cfg(feature = "kobo")]
use audio_playback::{
    kobo::{self, OutputObserver},
    kobo_volume,
};

const BLOCK_SAMPLES: usize = 16_384;
// Keep several seconds of decoded audio available so short Kobo CPU or
// storage stalls do not reach the Bluetooth output. Startup still waits only
// for KOBO_PREBUFFER_BLOCKS below, so this does not add startup latency.
const BUFFERED_BLOCKS: usize = 32;
#[cfg(feature = "kobo")]
const KOBO_PREBUFFER_BLOCKS: usize = 6;
#[cfg(feature = "kobo")]
const KOBO_PREBUFFER_TIMEOUT: Duration = Duration::from_secs(3);
const EOF_CONFIRMATION_READS: usize = 8;
const NO_GENERATION: u64 = u64::MAX;
const REALTIME_TEMPO_EPSILON: f32 = 0.0001;

enum DecoderRequest {
    Seek { position: Duration, generation: u64 },
    Tempo(f32),
    Stop,
}

#[derive(Default)]
struct PendingDecoderRequests {
    seek: Option<(Duration, u64)>,
    tempo: Option<f32>,
    stop: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecoderRequestOutcome {
    Continue,
    Seeked,
    Stop,
}

type AudioChunk = PcmBlock<(u64, f32)>;

struct SharedState {
    updates: (async_channel::Sender<()>, async_channel::Receiver<()>),
    buffering: AtomicBool,
    output_lost: AtomicBool,
    stream_control: Option<AudioStreamControl>,
    decoder_stopped: AtomicBool,
    resume_blocks: usize,
    generation: AtomicU64,
    position: Mutex<PlaybackPosition>,
    decoder_end_generation: AtomicU64,
    playback_finished_generation: AtomicU64,
    error: Mutex<Option<PlaybackError>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PositionState {
    generation: u64,
    micros: u64,
}

struct PlaybackPosition {
    current: PositionState,
    confirmed: PositionState,
}

impl SharedState {
    fn notify(&self) {
        let _ = self.updates.0.try_send(());
    }

    fn set_buffering(&self, buffering: bool) {
        if self.buffering.swap(buffering, Ordering::AcqRel) != buffering {
            self.notify();
        }
    }

    fn position_micros(&self) -> u64 {
        lock_state(&self.position).current.micros
    }

    fn confirmed_position_micros(&self) -> Option<u64> {
        let position = lock_state(&self.position);
        (position.current.generation == position.confirmed.generation).then_some(position.confirmed.micros)
    }

    fn set_position_if_generation(&self, generation: u64, micros: u64) -> bool {
        let mut position = lock_state(&self.position);
        if position.current.generation != generation {
            return false;
        }
        let changed = position.current.micros / 250_000 != micros / 250_000;
        position.current.micros = micros;
        position.confirmed = position.current;
        drop(position);
        if changed {
            self.notify();
        }
        true
    }

    fn confirm_seek(&self, generation: u64, position: Duration) {
        lock_state(&self.position).confirmed = PositionState { generation, micros: position.as_micros() as u64 };
        self.notify();
    }

    fn reject_seek_if_current(&self, generation: u64, error: PlaybackError) -> bool {
        let mut position = lock_state(&self.position);
        let confirmed = position.confirmed;
        if self.generation.compare_exchange(generation, confirmed.generation, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return false;
        }
        if position.current.generation == generation {
            position.current = confirmed;
        }
        drop(position);
        *lock_state(&self.error) = Some(error);
        self.notify();
        true
    }

    fn playback_finished(&self) -> bool {
        self.playback_finished_generation.load(Ordering::Acquire) == self.generation.load(Ordering::Acquire)
    }
}

pub struct AudioEngine {
    #[cfg(feature = "kobo")]
    recovery: Mutex<Option<OutputRecovery>>,
    output: Output,
    #[cfg(feature = "kobo")]
    retry_output: (Receiver<AudioChunk>, NonZeroU16, NonZeroU32),
    request_tx: Sender<DecoderRequest>,
    worker: Option<JoinHandle<()>>,
    state: Arc<SharedState>,
    duration: Duration,
}

impl AudioEngine {
    #[cfg(feature = "kobo")]
    pub fn volume_percent() -> u8 {
        kobo_volume::control().load(Ordering::Acquire)
    }

    #[cfg(feature = "kobo")]
    pub fn set_volume_percent(percent: u8) {
        if let Err(error) = kobo_volume::set_percent(percent) {
            log::warn!("Could not save Kobo volume: {error}");
        }
    }

    pub fn open(reader: Box<dyn ReadSeek>, duration: Duration, stream_control: Option<AudioStreamControl>) -> Result<Self, PlaybackError> {
        let _opening = OpeningTiming::new("audio_engine_open");
        let decoder_timing = OpeningTiming::new("decoder_init");
        let decoder = open_decoder(reader)?;
        drop(decoder_timing);
        let channels = decoder.channels();
        let sample_rate = decoder.sample_rate();

        #[cfg(not(feature = "kobo"))]
        let output = open_default()?;
        // UI seeks must never block behind decoder work. The worker drains all
        // pending requests before decoding its next block, so bursts naturally
        // converge on the most recent seek.
        let (request_tx, request_rx) = unbounded();
        let (audio_tx, audio_rx) = bounded(BUFFERED_BLOCKS);
        let state = Arc::new(SharedState {
            updates: async_channel::bounded(1),
            buffering: AtomicBool::new(false),
            output_lost: AtomicBool::new(false),
            stream_control: stream_control.clone(),
            decoder_stopped: AtomicBool::new(false),
            resume_blocks: if stream_control.is_some() { 6 } else { 1 },
            generation: AtomicU64::new(0),
            position: Mutex::new(PlaybackPosition { current: PositionState { generation: 0, micros: 0 }, confirmed: PositionState { generation: 0, micros: 0 } }),
            decoder_end_generation: AtomicU64::new(NO_GENERATION),
            playback_finished_generation: AtomicU64::new(NO_GENERATION),
            error: Mutex::new(None),
        });
        let worker_state = state.clone();
        let decoder_state = state.clone();
        let worker = thread::Builder::new()
            .name("m4b-decode-wsola".into())
            .spawn(move || {
                if let Err(error) = decode_worker(decoder, channels, sample_rate, request_rx, audio_tx, decoder_state) {
                    *lock_state(&worker_state.error) = Some(error);
                }
                worker_state.decoder_stopped.store(true, Ordering::Release);
                worker_state.notify();
            })
            .map_err(PlaybackError::operation)?;

        #[cfg(not(feature = "kobo"))]
        output.append(audio_source(audio_rx, state.clone(), channels, sample_rate, duration));
        #[cfg(feature = "kobo")]
        let output = open_kobo_output(audio_rx.clone(), state.clone(), channels, sample_rate, duration, || false)?;

        Ok(Self {
            #[cfg(feature = "kobo")]
            recovery: Mutex::new(None),
            output,
            #[cfg(feature = "kobo")]
            retry_output: (audio_rx, channels, sample_rate),
            request_tx,
            worker: Some(worker),
            state,
            duration,
        })
    }

    pub fn playback_requested(&self) -> bool {
        #[cfg(not(feature = "kobo"))]
        let requested = !self.output.is_paused();
        #[cfg(feature = "kobo")]
        {
            if lock_state(&self.recovery).is_some() {
                return true;
            }
        }
        #[cfg(feature = "kobo")]
        let requested = self.output.is_playing();
        requested && !self.state.playback_finished() && !self.state.output_lost.load(Ordering::Acquire)
    }

    pub fn position(&self) -> Duration {
        Duration::from_micros(self.state.position_micros())
    }

    pub fn is_buffering(&self) -> bool {
        #[cfg(feature = "kobo")]
        if lock_state(&self.recovery).is_some() {
            return true;
        }
        // A seek can temporarily empty the queue while playback remains requested.
        self.state.buffering.load(Ordering::Acquire) && self.playback_requested()
    }

    pub fn events(&self) -> async_channel::Receiver<()> {
        self.state.updates.1.clone()
    }

    pub fn confirmed_position(&self) -> Option<Duration> {
        self.state.confirmed_position_micros().map(Duration::from_micros)
    }

    pub fn last_confirmed_position(&self) -> Duration {
        Duration::from_micros(lock_state(&self.state.position).confirmed.micros)
    }

    pub fn is_playing(&self) -> bool {
        #[cfg(not(feature = "kobo"))]
        {
            self.playback_requested() && !self.output.empty()
        }
        #[cfg(feature = "kobo")]
        {
            self.output.is_playing() && !self.state.playback_finished()
        }
    }

    pub fn finished(&self) -> bool {
        self.state.playback_finished()
    }

    #[cfg(feature = "kobo")]
    fn begin_output_recovery(&self) -> Result<(), PlaybackError> {
        let (receiver, channels, sample_rate) = &self.retry_output;
        let (receiver, state, channels, sample_rate, duration) = (receiver.clone(), self.state.clone(), *channels, *sample_rate, self.duration);
        let updates = self.state.updates.0.clone();
        let recovery = OutputRecovery::start(updates, move |cancelled| open_kobo_output(receiver, state, channels, sample_rate, duration, || cancelled.load(Ordering::Acquire)))?;
        self.state.output_lost.store(false, Ordering::Release);
        if let Some(control) = &self.state.stream_control {
            control.set_paused(true);
        }
        *lock_state(&self.recovery) = Some(recovery);
        Ok(())
    }

    #[cfg(feature = "kobo")]
    fn restart_output(&mut self, output: Output) -> Result<(), PlaybackError> {
        // The failed output dropped its partially consumed chunk. Reusing the
        // remaining queue would skip that audio while reporting an unbroken clock.
        // Invalidate old chunks and regenerate from the last confirmed position.
        let position = if self.state.playback_finished() { Duration::ZERO } else { self.confirmed_position().unwrap_or_else(|| self.position()) };
        // Stop the old output before clearing the finished generation: it may
        // still be draining aplay, or about to observe the end-of-book flag.
        self.output = output;
        self.seek_to(position)?;
        self.set_playing(true)
    }

    /// Finish an output recovery after its completion notification.
    pub fn refresh_output(&mut self) {
        #[cfg(feature = "kobo")]
        {
            let result = {
                let mut recovery = lock_state(&self.recovery);
                let Some(pending) = recovery.as_ref() else {
                    return;
                };
                match pending.result.try_recv() {
                    Ok(result) => {
                        recovery.take();
                        result
                    }
                    Err(TryRecvError::Empty) => return,
                    Err(TryRecvError::Disconnected) => {
                        recovery.take();
                        Err(PlaybackError::from("Audio output recovery stopped"))
                    }
                }
            };
            if let Err(error) = result.and_then(|output| self.restart_output(output)) {
                *lock_state(&self.state.error) = Some(error);
            }
        }
    }

    pub fn seek_to(&self, position: Duration) -> Result<(), PlaybackError> {
        let position = position.min(self.duration);
        request_seek(&self.state, &self.request_tx, position)
    }

    pub fn set_tempo(&mut self, tempo: f32) -> Result<(), PlaybackError> {
        let tempo = normalized_tempo(tempo)?;
        self.request_tx.send(DecoderRequest::Tempo(tempo)).map_err(|_| PlaybackError::from("audio decoder stopped"))
    }

    pub fn take_error(&self) -> Option<PlaybackError> {
        self.state.error.lock().ok()?.take()
    }
}

fn open_decoder(mut reader: Box<dyn ReadSeek>) -> Result<AudioDecoder, PlaybackError> {
    let length_timing = OpeningTiming::new("source_length_probe");
    let byte_len = stream_byte_len(&mut *reader)?;
    drop(length_timing);
    Decoder::builder().with_data(BufReader::new(reader)).with_byte_len(byte_len).with_seekable(true).build().map_err(PlaybackError::operation)
}

fn stream_byte_len(reader: &mut dyn ReadSeek) -> Result<u64, PlaybackError> {
    let original_position = reader.stream_position().map_err(PlaybackError::operation)?;
    let byte_len = reader.seek(SeekFrom::End(0)).map_err(PlaybackError::operation)?;
    reader.seek(SeekFrom::Start(original_position)).map_err(PlaybackError::operation)?;
    Ok(byte_len)
}

fn request_seek(state: &SharedState, request_tx: &Sender<DecoderRequest>, position: Duration) -> Result<(), PlaybackError> {
    let mut current_position = lock_state(&state.position);
    let previous_generation = state.generation.load(Ordering::Acquire);
    let generation = previous_generation.checked_add(1).filter(|generation| *generation != NO_GENERATION).ok_or_else(|| "audio seek generation exhausted".to_owned())?;
    let previous_position = current_position.current;
    state.generation.store(generation, Ordering::Release);
    current_position.current = PositionState { generation, micros: position.as_micros() as u64 };
    drop(current_position);
    if let Some(control) = &state.stream_control {
        control.request_seek(generation);
    }
    if request_tx.send(DecoderRequest::Seek { position, generation }).is_ok() {
        return Ok(());
    }

    let mut current = lock_state(&state.position);
    if state.generation.load(Ordering::Acquire) == generation {
        state.generation.store(previous_generation, Ordering::Release);
        if current.current.generation == generation {
            current.current = previous_position;
        }
    }
    Err(PlaybackError::from("audio decoder stopped"))
}

fn normalized_tempo(tempo: f32) -> Result<f32, PlaybackError> {
    if !tempo.is_finite() {
        return Err(PlaybackError::from("playback rate must be finite"));
    }
    Ok(tempo.clamp(wsola::MIN_TEMPO, wsola::MAX_TEMPO))
}

fn collect_pending_requests(first: Option<DecoderRequest>, request_rx: &Receiver<DecoderRequest>) -> PendingDecoderRequests {
    let mut pending = PendingDecoderRequests::default();
    let mut collect = |request| match request {
        DecoderRequest::Seek { position, generation } => pending.seek = Some((position, generation)),
        DecoderRequest::Tempo(tempo) => pending.tempo = Some(tempo),
        DecoderRequest::Stop => pending.stop = true,
    };
    if let Some(first) = first {
        collect(first);
    }
    while let Ok(request) = request_rx.try_recv() {
        collect(request);
    }
    pending
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        #[cfg(feature = "kobo")]
        lock_state(&self.recovery).take();
        if let Some(control) = &self.state.stream_control {
            control.cancel();
        }
        let _ = self.request_tx.send(DecoderRequest::Stop);
        #[cfg(not(feature = "kobo"))]
        self.output.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_decoder_block(decoder: &mut impl Iterator<Item = f32>, block_samples: usize) -> Vec<f32> {
    for _ in 0..EOF_CONFIRMATION_READS {
        let samples = decoder.by_ref().take(block_samples).collect::<Vec<_>>();
        if !samples.is_empty() {
            return samples;
        }
    }
    Vec::new()
}

struct DecoderWorker {
    decoder: AudioDecoder,
    stretch: TimeStretch,
    tempo: f32,
    generation: u64,
    channels: NonZeroU16,
    aligned_block: usize,
    request_rx: Receiver<DecoderRequest>,
    audio_tx: Sender<AudioChunk>,
    state: Arc<SharedState>,
}

fn decode_worker(decoder: AudioDecoder, channels: NonZeroU16, sample_rate: NonZeroU32, request_rx: Receiver<DecoderRequest>, audio_tx: Sender<AudioChunk>, state: Arc<SharedState>) -> Result<(), PlaybackError> {
    let stretch = TimeStretch::new(sample_rate.get(), channels.get()).map_err(PlaybackError::operation)?;
    let aligned_block = BLOCK_SAMPLES / channels.get() as usize * channels.get() as usize;
    DecoderWorker { decoder, stretch, tempo: 1.0, generation: 0, channels, aligned_block, request_rx, audio_tx, state }.run()
}

impl DecoderWorker {
    fn apply_pending_requests(&mut self, pending: PendingDecoderRequests) -> DecoderRequestOutcome {
        if pending.stop {
            return DecoderRequestOutcome::Stop;
        }
        if let Some(next) = pending.tempo {
            self.tempo = next;
            // A tempo change back to normal playback switches the decoder to the
            // direct path below. Reset WSOLA so samples buffered while stretching
            // cannot leak into the direct stream. Conversely, reset before
            // entering WSOLA so it never consumes stale state from direct audio.
            self.stretch.reset();
            self.stretch.set_tempo(next);
        }
        if let Some((position, next)) = pending.seek {
            if self.state.stream_control.as_ref().is_some_and(|control| !control.begin_seek(next)) {
                return DecoderRequestOutcome::Continue;
            }
            let _seek_timing = OpeningTiming::new("decoder_seek");
            eprintln!("AUDIOBOOK_TIMING phase=decoder_seek generation={next} target_ms={}", position.as_millis());
            if let Err(error) = self.decoder.try_seek(position) {
                self.state.reject_seek_if_current(next, PlaybackError::operation(error).context("Could not seek audiobook"));
                return DecoderRequestOutcome::Continue;
            }
            self.stretch.reset();
            self.generation = next;
            self.state.confirm_seek(next, position);
            self.state.decoder_end_generation.store(NO_GENERATION, Ordering::Release);
            return DecoderRequestOutcome::Seeked;
        }
        DecoderRequestOutcome::Continue
    }

    fn run(mut self) -> Result<(), PlaybackError> {
        loop {
            // A seek can invalidate I/O just before its command is enqueued. Wait
            // for that command rather than spinning the decoder on WouldBlock.
            let first = if self.state.stream_control.as_ref().is_some_and(|control| control.is_interrupted()) {
                match self.request_rx.recv() {
                    Ok(request) => Some(request),
                    Err(_) => break,
                }
            } else {
                None
            };
            let pending = collect_pending_requests(first, &self.request_rx);
            if self.apply_pending_requests(pending) == DecoderRequestOutcome::Stop {
                break;
            }

            // Symphonia's iterator uses `None` for both real EOF and some packet or
            // demuxer errors from which a later call can recover. A single empty
            // read therefore must not send playback to the end of the book.
            let input = read_decoder_block(&mut self.decoder, self.aligned_block);
            if let Some(control) = &self.state.stream_control {
                if control.is_cancelled() {
                    break;
                }
                if control.is_interrupted() {
                    continue;
                }
                if let Some(error) = control.failure() {
                    return Err(error.context("Audiobook stream unavailable"));
                }
            }
            let at_end = input.is_empty();
            let samples = if is_realtime_tempo(self.tempo) {
                // WSOLA is unnecessary at 1.0x and is expensive on Kobo's single
                // Cortex-A9 core. Pass decoded samples through unchanged so the
                // decoder can stay ahead of the Bluetooth output clock.
                input
            } else if at_end {
                self.stretch.flush()
            } else {
                let aligned = input.len() / self.channels.get() as usize * self.channels.get() as usize;
                self.stretch.push(&input[..aligned]);
                self.stretch.pull(self.aligned_block)
            };

            if !samples.is_empty() {
                let chunk = AudioChunk { marker: (self.generation, self.tempo), samples: Arc::new(samples), silence: 0 };
                match self.send_chunk(chunk) {
                    DecoderRequestOutcome::Stop => return Ok(()),
                    DecoderRequestOutcome::Seeked => continue,
                    DecoderRequestOutcome::Continue => {}
                }
            }
            if at_end {
                self.state.decoder_end_generation.store(self.generation, Ordering::Release);
                loop {
                    let Ok(request) = self.request_rx.recv() else { return Ok(()) };
                    let pending = collect_pending_requests(Some(request), &self.request_rx);
                    match self.apply_pending_requests(pending) {
                        DecoderRequestOutcome::Stop => return Ok(()),
                        DecoderRequestOutcome::Seeked => break,
                        DecoderRequestOutcome::Continue => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn send_chunk(&mut self, chunk: AudioChunk) -> DecoderRequestOutcome {
        loop {
            // Backpressure and decoder commands share one blocking wait. In
            // particular, a paused/full output queue needs no retry timer.
            crossbeam_channel::select! {
                send(self.audio_tx, chunk) -> result => return if result.is_ok() { DecoderRequestOutcome::Continue } else { DecoderRequestOutcome::Stop },
                recv(self.request_rx) -> request => {
                    let Ok(request) = request else { return DecoderRequestOutcome::Stop };
                    let pending = collect_pending_requests(Some(request), &self.request_rx);
                    let outcome = self.apply_pending_requests(pending);
                    if outcome != DecoderRequestOutcome::Continue { return outcome; }
                }
            }
        }
    }
}

fn is_realtime_tempo(tempo: f32) -> bool {
    (tempo - 1.0).abs() <= REALTIME_TEMPO_EPSILON
}

fn audio_source(audio_rx: Receiver<AudioChunk>, state: Arc<SharedState>, channels: NonZeroU16, sample_rate: NonZeroU32, duration: Duration) -> PcmSource<AudioProgress> {
    PcmSource::queued(audio_rx, AudioProgress { state, generation: None, channels, position_us: 0.0, sample_rate, duration }, channels, sample_rate, duration)
}

struct AudioProgress {
    state: Arc<SharedState>,
    generation: Option<u64>,
    channels: NonZeroU16,
    position_us: f64,
    sample_rate: NonZeroU32,
    duration: Duration,
}

impl QueueObserver for AudioProgress {
    type Marker = (u64, f32);
    fn accepts(&self, &(generation, _): &Self::Marker) -> bool {
        generation == self.state.generation.load(Ordering::Acquire)
    }
    fn ready(&self, queued: usize) -> bool {
        !self.state.buffering.load(Ordering::Acquire) || queued >= self.state.resume_blocks || self.state.decoder_end_generation.load(Ordering::Acquire) != NO_GENERATION || self.state.decoder_stopped.load(Ordering::Acquire)
    }
    fn started(&mut self, &(generation, _): &Self::Marker) {
        self.state.set_buffering(false);
        if self.generation != Some(generation) {
            self.position_us = self.state.position_micros() as f64;
            self.generation = Some(generation);
        }
    }
    fn consumed(&mut self, &(generation, tempo): &Self::Marker, samples: usize) {
        self.position_us += samples as f64 * f64::from(tempo) * 1_000_000.0 / f64::from(self.channels.get()) / f64::from(self.sample_rate.get());
        self.state.set_position_if_generation(generation, (self.position_us as u64).min(self.duration.as_micros() as u64));
    }
    fn idle(&mut self, disconnected: bool) -> bool {
        if disconnected {
            self.state.set_buffering(false);
            return false;
        }
        let end = self.state.decoder_end_generation.load(Ordering::Acquire);
        self.state.set_buffering(end == NO_GENERATION);
        if end != NO_GENERATION && self.state.set_position_if_generation(end, self.duration.as_micros() as u64) && self.state.playback_finished_generation.swap(end, Ordering::AcqRel) != end {
            if let Some(control) = &self.state.stream_control {
                control.set_paused(true);
            }
            self.state.notify();
        }
        true
    }
}

#[cfg(feature = "kobo")]
struct OutputRecovery {
    cancelled: Arc<AtomicBool>,
    result: Receiver<Result<Output, PlaybackError>>,
}

#[cfg(feature = "kobo")]
impl OutputRecovery {
    fn start(updates: async_channel::Sender<()>, work: impl FnOnce(Arc<AtomicBool>) -> Result<Output, PlaybackError> + Send + 'static) -> Result<Self, PlaybackError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = cancelled.clone();
        let (result, receiver) = bounded(1);
        thread::Builder::new()
            .name("kobo-output-recovery".into())
            .spawn(move || {
                let output = work(token.clone());
                if !token.load(Ordering::Acquire) {
                    let _ = result.send(output);
                    let _ = updates.try_send(());
                }
            })
            .map_err(|error| PlaybackError::operation(error).context("Could not start audio recovery"))?;
        Ok(Self { cancelled, result: receiver })
    }
}

#[cfg(feature = "kobo")]
impl Drop for OutputRecovery {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[cfg(feature = "kobo")]
fn open_kobo_output(audio_rx: Receiver<AudioChunk>, state: Arc<SharedState>, channels: NonZeroU16, sample_rate: NonZeroU32, duration: Duration, cancelled: impl Fn() -> bool) -> Result<Output, PlaybackError> {
    let _timing = OpeningTiming::new("bluetooth_output_open");
    let control = state.stream_control.clone();
    let child = kobo::open_child(channels, sample_rate, None, || cancelled() || control.as_ref().is_some_and(|control| control.is_cancelled()))?;
    kobo_output_from_child(child, audio_rx, state, channels, sample_rate, duration)
}

#[cfg(feature = "kobo")]
fn kobo_output_from_child(child: Arc<Mutex<Child>>, audio_rx: Receiver<AudioChunk>, state: Arc<SharedState>, channels: NonZeroU16, sample_rate: NonZeroU32, duration: Duration) -> Result<Output, PlaybackError> {
    let observer = KoboOutputObserver { receiver: audio_rx.clone(), state: state.clone() };
    let output = kobo::from_child(child, channels, sample_rate, observer)?;
    output.append(audio_source(audio_rx, state, channels, sample_rate, duration));
    Ok(output)
}

#[cfg(feature = "kobo")]
struct KoboOutputObserver {
    receiver: Receiver<AudioChunk>,
    state: Arc<SharedState>,
}
#[cfg(feature = "kobo")]
impl OutputObserver for KoboOutputObserver {
    fn prepare(&mut self, stop: &AtomicBool) {
        let _timing = OpeningTiming::new("prebuffer");
        let deadline = Instant::now() + KOBO_PREBUFFER_TIMEOUT;
        while self.receiver.len() < KOBO_PREBUFFER_BLOCKS && !stop.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        eprintln!("AUDIOBOOK_TIMING phase=prebuffer queued_blocks={} target_blocks={KOBO_PREBUFFER_BLOCKS} timed_out={}", self.receiver.len(), Instant::now() >= deadline);
    }
    fn finished(&self) -> bool {
        self.state.playback_finished()
    }
    fn output_lost(&self, error: Option<PlaybackError>) {
        self.state.output_lost.store(true, Ordering::Release);
        self.state.notify();
        if let Some(control) = &self.state.stream_control {
            control.set_paused(true);
        }
        if let Some(error) = error {
            log::warn!("Kobo audio output stopped: {error}");
            *lock_state(&self.state.error) = Some(error);
            self.state.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn kobo_pipe_loss_pauses_silently_and_retry_reseeks_before_output() {
        fn child(script: &str) -> Arc<Mutex<Child>> {
            Arc::new(Mutex::new(Command::new("/bin/sh").args(["-c", script]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap()))
        }
        let mut state = test_state(0, 42_000_000);
        let control = AudioStreamControl::default();
        Arc::get_mut(&mut state).unwrap().stream_control = Some(control.clone());
        let (samples, receiver) = bounded(BUFFERED_BLOCKS);
        for _ in 0..8 {
            samples.send(AudioChunk { marker: (0, 1.0), samples: Arc::new(vec![0.0; BLOCK_SAMPLES]), silence: 0 }).unwrap();
        }
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(22050).unwrap();
        let duration = Duration::from_secs(100);
        let failed_child = child("dd bs=4096 count=1 >/dev/null 2>&1; echo 'pcm_write:2050: write error: No such device' >&2; exit 1");
        let output = kobo_output_from_child(failed_child, receiver.clone(), state.clone(), channels, rate, duration).unwrap();
        output.play().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !output.is_closed() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(output.is_closed(), "failed pipe did not stop its output thread");
        assert!(!output.is_playing());
        assert!(state.output_lost.load(Ordering::Acquire));
        assert!(control.is_paused());
        assert!(state.error.lock().unwrap().is_none(), "headphone loss must not show a decoding error");
        let (request_tx, requests) = unbounded();
        let mut engine = AudioEngine { recovery: Mutex::new(None), output, retry_output: (receiver.clone(), channels, rate), request_tx, worker: None, state: state.clone(), duration };
        let confirmed = engine.last_confirmed_position();
        let replacement = kobo_output_from_child(child("exec cat >/dev/null"), receiver, state.clone(), channels, rate, duration).unwrap();
        assert!(!replacement.is_playing(), "a reconnected output must not start by itself");
        assert!(!engine.is_playing());
        assert!(control.is_paused());
        engine.restart_output(replacement).unwrap();
        assert!(matches!(requests.recv().unwrap(), DecoderRequest::Seek { position, generation: 1 } if position == confirmed));
        assert_eq!(state.generation.load(Ordering::Acquire), 1, "retry must invalidate the old PCM queue");
        assert!(engine.is_playing());
        assert!(!control.is_paused());
        assert!(!engine.state.output_lost.load(Ordering::Acquire));
        drop(engine);
        drop(samples);
    }

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn recovery_pause_discards_late_output_and_new_recovery_preserves_seek() {
        let state = test_state(0, 42_000_000);
        let (_samples, receiver) = bounded(BUFFERED_BLOCKS);
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(22050).unwrap();
        let duration = Duration::from_secs(100);
        let output = |receiver: Receiver<AudioChunk>, state: Arc<SharedState>| {
            let child = Command::new("/bin/sh").args(["-c", "exec cat >/dev/null"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
            kobo_output_from_child(Arc::new(Mutex::new(child)), receiver, state, channels, rate, duration).unwrap()
        };
        let (request_tx, requests) = unbounded();
        let mut engine = AudioEngine { recovery: Mutex::new(None), output: output(receiver.clone(), state.clone()), retry_output: (receiver.clone(), channels, rate), request_tx, worker: None, state: state.clone(), duration };
        let (deliver, result) = bounded(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        *engine.recovery.lock().unwrap() = Some(OutputRecovery { cancelled: cancelled.clone(), result });
        assert!(engine.is_buffering());
        assert!(!engine.is_playing());
        let _ = engine.set_playing(false);
        assert!(cancelled.load(Ordering::Acquire));
        assert!(!engine.is_buffering());
        assert!(deliver.send(Ok(output(receiver.clone(), state.clone()))).is_err());
        engine.refresh_output();
        assert!(!engine.is_playing());
        assert!(requests.try_recv().is_err());

        let (deliver, result) = bounded(1);
        *engine.recovery.lock().unwrap() = Some(OutputRecovery { cancelled: Arc::new(AtomicBool::new(false)), result });
        engine.seek_to(Duration::from_secs(70)).unwrap();
        assert!(matches!(requests.recv().unwrap(), DecoderRequest::Seek { generation: 1, .. }));
        deliver.send(Ok(output(receiver, state.clone()))).unwrap_or_else(|_| panic!("recovery receiver closed"));
        engine.refresh_output();
        assert!(matches!(requests.recv().unwrap(), DecoderRequest::Seek { position, generation: 2 } if position == Duration::from_secs(70)));
        assert!(engine.is_playing());
        let (_, result) = bounded(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        *engine.recovery.lock().unwrap() = Some(OutputRecovery { cancelled: cancelled.clone(), result });
        drop(engine);
        assert!(cancelled.load(Ordering::Acquire), "Close must cancel discovery before releasing the engine");
    }

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn kobo_close_interrupts_a_helper_that_never_reads_pcm() {
        let state = test_state(0, 0);
        let (samples, receiver) = bounded(BUFFERED_BLOCKS);
        for _ in 0..BUFFERED_BLOCKS {
            samples.send(AudioChunk { marker: (0, 1.0), samples: Arc::new(vec![0.0; BLOCK_SAMPLES]), silence: 0 }).unwrap();
        }
        let child = Command::new("/bin/sh").args(["-c", "exec sleep 30"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
        let child = Arc::new(Mutex::new(child));
        let cleanup = child.clone();
        let output = kobo_output_from_child(child, receiver, state.clone(), NonZeroU16::new(1).unwrap(), NonZeroU32::new(22050).unwrap(), Duration::from_secs(100)).unwrap();
        output.play().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.position_micros() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let consumed = state.position_micros();
        let (done, finished) = std::sync::mpsc::channel();
        let closing = thread::spawn(move || {
            drop(output);
            let _ = done.send(());
        });
        let closed = finished.recv_timeout(Duration::from_secs(2)).is_ok();
        // A regression must fail promptly rather than leave a helper behind or
        // hang the entire suite in the output thread's blocking pipe write.
        if !closed {
            let _ = cleanup.lock().unwrap().kill();
        }
        closing.join().unwrap();
        assert!(consumed > 0, "output never began consuming PCM");
        assert!(closed, "Close waited for an unresponsive audio helper");
        assert!(state.error.lock().unwrap().is_none());
        assert!(!state.output_lost.load(Ordering::Acquire));
    }

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn kobo_completed_output_restarts_at_zero_even_before_helper_exits() {
        let state = test_state(0, 100_000_000);
        state.playback_finished_generation.store(0, Ordering::Release);
        let (_samples, receiver) = bounded(BUFFERED_BLOCKS);
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(22050).unwrap();
        let duration = Duration::from_secs(100);
        let output = || {
            let child = Command::new("/bin/sh").args(["-c", "exec cat >/dev/null"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
            kobo_output_from_child(Arc::new(Mutex::new(child)), receiver.clone(), state.clone(), channels, rate, duration).unwrap()
        };
        let (request_tx, requests) = unbounded();
        let mut engine = AudioEngine { recovery: Mutex::new(None), output: output(), retry_output: (receiver.clone(), channels, rate), request_tx, worker: None, state: state.clone(), duration };
        assert!(!engine.output.is_closed());
        engine.restart_output(output()).unwrap();
        assert!(matches!(requests.recv().unwrap(), DecoderRequest::Seek { position: Duration::ZERO, generation: 1 }));
        assert!(!state.playback_finished());
        assert!(engine.is_playing());
    }

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn pausing_closes_the_helper_and_resume_reseeks_to_the_confirmed_position() {
        let state = test_state(0, 42_000_000);
        let (_samples, receiver) = bounded(BUFFERED_BLOCKS);
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(22050).unwrap();
        let duration = Duration::from_secs(100);
        let output = || {
            let child = Command::new("/bin/sh").args(["-c", "exec sleep 30"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
            kobo_output_from_child(Arc::new(Mutex::new(child)), receiver.clone(), state.clone(), channels, rate, duration).unwrap()
        };
        let (request_tx, requests) = unbounded();
        let mut engine = AudioEngine { recovery: Mutex::new(None), output: output(), retry_output: (receiver.clone(), channels, rate), request_tx, worker: None, state: state.clone(), duration };
        let _ = engine.set_playing(false);
        assert!(engine.output.is_closed());
        assert!(!engine.is_playing());
        assert_eq!(engine.confirmed_position(), Some(Duration::from_secs(42)));
        assert!(!state.output_lost.load(Ordering::Acquire), "an intentional pause is not an output failure");
        engine.restart_output(output()).unwrap();
        assert!(matches!(requests.recv().unwrap(), DecoderRequest::Seek { position, generation: 1 } if position == Duration::from_secs(42)));
        assert!(engine.is_playing());
        let _ = engine.set_playing(false);
    }

    fn test_state(generation: u64, position_us: u64) -> Arc<SharedState> {
        Arc::new(SharedState {
            updates: async_channel::bounded(1),
            buffering: AtomicBool::new(false),
            output_lost: AtomicBool::new(false),
            stream_control: None,
            decoder_stopped: AtomicBool::new(false),
            resume_blocks: 1,
            generation: AtomicU64::new(generation),
            position: Mutex::new(PlaybackPosition { current: PositionState { generation, micros: position_us }, confirmed: PositionState { generation, micros: position_us } }),
            decoder_end_generation: AtomicU64::new(NO_GENERATION),
            playback_finished_generation: AtomicU64::new(NO_GENERATION),
            error: Mutex::new(None),
        })
    }

    fn test_source(audio_rx: Receiver<AudioChunk>, state: Arc<SharedState>, channels: u16, sample_rate: u32) -> PcmSource<AudioProgress> {
        audio_source(audio_rx, state, NonZeroU16::new(channels).unwrap(), NonZeroU32::new(sample_rate).unwrap(), Duration::from_secs(100))
    }

    /// Exercises the actual MP4 demuxer and MP3 decoder without an audio device.
    /// Run explicitly with `cargo test --release -p audiobook-player --lib
    /// mp3_in_m4b_seek_interrupts_blocked_input -- --ignored`.
    #[test]
    #[ignore = "requires ffmpeg with libmp3lame"]
    fn mp3_in_m4b_seek_interrupts_blocked_input() {
        use std::io::{Cursor, Read, Seek};
        struct StallingReader {
            data: Cursor<Vec<u8>>,
            stall: Arc<AtomicBool>,
            control: AudioStreamControl,
            started: std::sync::mpsc::Sender<()>,
        }
        impl Read for StallingReader {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                if self.control.is_cancelled() {
                    return Err(ErrorKind::ConnectionAborted.into());
                }
                if self.control.is_interrupted() {
                    return Err(ErrorKind::WouldBlock.into());
                }
                if self.stall.load(Ordering::Acquire) {
                    let _ = self.started.send(());
                    loop {
                        if self.control.is_cancelled() {
                            return Err(ErrorKind::ConnectionAborted.into());
                        }
                        if self.control.is_interrupted() {
                            self.stall.store(false, Ordering::Release);
                            return Err(ErrorKind::WouldBlock.into());
                        }
                        thread::sleep(Duration::from_millis(2));
                    }
                }
                self.data.read(output)
            }
        }
        impl Seek for StallingReader {
            fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
                self.data.seek(position)
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mp3-in-m4b.m4b");
        let output = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=30", "-c:a", "libmp3lame", "-b:a", "128k", "-movflags", "+faststart", "-f", "mp4"])
            .arg(&path)
            .output()
            .expect("this integration test requires ffmpeg");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let control = AudioStreamControl::default();
        let stall = Arc::new(AtomicBool::new(false));
        let (started, waiting) = std::sync::mpsc::channel();
        let decoder = open_decoder(Box::new(StallingReader { data: Cursor::new(std::fs::read(&path).unwrap()), stall: stall.clone(), control: control.clone(), started })).unwrap();
        let channels = decoder.channels();
        let sample_rate = decoder.sample_rate();
        let mut state = test_state(0, 0);
        Arc::get_mut(&mut state).unwrap().stream_control = Some(control.clone());
        let (request_tx, request_rx) = unbounded();
        let (audio_tx, audio_rx) = bounded(128);
        let worker_state = state.clone();
        stall.store(true, Ordering::Release);
        let worker = thread::spawn(move || decode_worker(decoder, channels, sample_rate, request_rx, audio_tx, worker_state));
        let blocked = waiting.recv_timeout(Duration::from_secs(3));
        if blocked.is_err() {
            control.cancel();
            let _ = request_tx.send(DecoderRequest::Stop);
            let _ = worker.join();
            panic!("decoder did not reach the injected input stall");
        }
        let seek_started = Instant::now();
        request_seek(&state, &request_tx, Duration::from_secs(15)).unwrap();
        let mut resumed = None;
        while seek_started.elapsed() < Duration::from_secs(3) {
            match audio_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) if chunk.marker.0 == 1 && !chunk.samples.is_empty() => {
                    resumed = Some(chunk.samples);
                    break;
                }
                Ok(_) | Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }
        control.cancel();
        request_tx.send(DecoderRequest::Stop).unwrap();
        assert!(worker.join().unwrap().is_ok());
        let resumed = resumed.expect("MP3-in-M4B decoder did not resume after interrupted input");
        assert_eq!(state.confirmed_position_micros(), Some(15_000_000));
        assert!(state.error.lock().unwrap().is_none());
        let mut reference = open_decoder(Box::new(Cursor::new(std::fs::read(path).unwrap()))).unwrap();
        reference.try_seek(Duration::from_secs(15)).unwrap();
        let expected = read_decoder_block(&mut reference, BLOCK_SAMPLES / channels.get() as usize * channels.get() as usize);
        assert_eq!(resumed.as_slice(), expected.as_slice(), "recovered PCM must match an uninterrupted seek to the same position");
    }

    #[test]
    fn streaming_buffering_holds_position_until_prebuffer_is_ready() {
        let (audio_tx, audio_rx) = bounded(8);
        let mut state = test_state(0, 42_000_000);
        Arc::get_mut(&mut state).unwrap().resume_blocks = 6;
        let mut source = test_source(audio_rx, state.clone(), 1, 256);
        assert_eq!(source.next(), Some(0.0));
        assert!(state.buffering.load(Ordering::Acquire));
        for _ in 0..5 {
            audio_tx.send(AudioChunk { marker: (0, 1.0), samples: Arc::new(vec![0.5; 256]), silence: 0 }).unwrap();
            assert_eq!(source.next(), Some(0.0));
            assert_eq!(state.position_micros(), 42_000_000);
        }
        audio_tx.send(AudioChunk { marker: (0, 1.0), samples: Arc::new(vec![0.5; 256]), silence: 0 }).unwrap();
        assert_eq!(source.next(), Some(0.5));
        assert!(!state.buffering.load(Ordering::Acquire));
    }

    #[test]
    fn terminal_stream_failure_drains_short_tail_without_marking_eof() {
        let (audio_tx, audio_rx) = bounded(8);
        let mut state = test_state(0, 42_000_000);
        Arc::get_mut(&mut state).unwrap().resume_blocks = 6;
        let mut source = test_source(audio_rx, state.clone(), 1, 256);
        assert_eq!(source.next(), Some(0.0));
        audio_tx.send(AudioChunk { marker: (0, 1.0), samples: Arc::new(vec![0.5; 256]), silence: 0 }).unwrap();
        drop(audio_tx);
        state.decoder_stopped.store(true, Ordering::Release);
        for _ in 0..256 {
            assert_eq!(source.next(), Some(0.5));
        }
        assert_eq!(source.next(), None);
        assert_eq!(state.position_micros(), 43_000_000);
        assert!(!state.playback_finished());
    }

    #[test]
    fn stale_end_of_stream_cannot_overwrite_a_newer_chapter_seek() {
        let (_audio_tx, audio_rx) = bounded(1);
        let state = test_state(2, 25_000_000);
        state.decoder_end_generation.store(1, Ordering::Release);
        let mut source = test_source(audio_rx, state.clone(), 1, 1);

        assert_eq!(source.next(), Some(0.0));
        assert_eq!(state.position_micros(), 25_000_000);
        assert!(!state.playback_finished());
    }

    #[test]
    fn stale_decoder_seek_failure_cannot_roll_back_a_newer_request() {
        let (request_tx, _request_rx) = unbounded();
        let state = test_state(0, 0);
        request_seek(&state, &request_tx, Duration::from_secs(10)).unwrap();
        request_seek(&state, &request_tx, Duration::from_secs(20)).unwrap();

        assert!(!state.reject_seek_if_current(1, "stale failure".to_owned().into()));

        assert_eq!(state.generation.load(Ordering::Acquire), 2);
        assert_eq!(state.position_micros(), 20_000_000);
        assert_eq!(state.confirmed_position_micros(), None);
        assert!(state.error.lock().unwrap().is_none());
    }

    #[test]
    fn rapid_seek_burst_preserves_the_latest_request_without_backpressure() {
        let (request_tx, request_rx) = unbounded();
        let state = test_state(0, 0);

        for second in 1..=10_000 {
            request_seek(&state, &request_tx, Duration::from_secs(second)).unwrap();
        }

        assert_eq!(request_rx.len(), 10_000);
        assert_eq!(state.generation.load(Ordering::Acquire), 10_000);
        assert_eq!(state.position_micros(), 10_000_000_000);
        let pending = collect_pending_requests(None, &request_rx);
        assert_eq!(pending.seek, Some((Duration::from_secs(10_000), 10_000)));
        assert_eq!(request_rx.len(), 0);
    }

    #[test]
    fn seek_generation_exhaustion_fails_without_mutating_state() {
        let (request_tx, _request_rx) = unbounded();
        let state = test_state(NO_GENERATION - 1, 17_000_000);

        assert_eq!(request_seek(&state, &request_tx, Duration::from_secs(80)), Err(PlaybackError::from("audio seek generation exhausted")));
        assert_eq!(state.generation.load(Ordering::Acquire), NO_GENERATION - 1);
        assert_eq!(state.position_micros(), 17_000_000);
    }

    #[test]
    fn eof_on_a_zero_duration_source_finishes_at_zero() {
        let (_audio_tx, audio_rx) = bounded(1);
        let state = test_state(0, 0);
        state.decoder_end_generation.store(0, Ordering::Release);
        let mut source = audio_source(audio_rx, state.clone(), NonZeroU16::new(1).unwrap(), NonZeroU32::new(48_000).unwrap(), Duration::ZERO);

        assert_eq!(source.next(), Some(0.0));
        assert_eq!(state.position_micros(), 0);
        assert!(state.playback_finished());
    }

    #[test]
    fn generation_change_resets_partial_position_accounting() {
        let (audio_tx, audio_rx) = bounded(2);
        audio_tx.send(AudioChunk { marker: (0, 1.0), samples: Arc::new(vec![0.5; 255]), silence: 0 }).unwrap();
        let state = test_state(0, 0);
        let mut source = test_source(audio_rx, state.clone(), 1, 256);
        for _ in 0..255 {
            source.next();
        }

        state.generation.store(1, Ordering::Release);
        state.position.lock().unwrap().current = PositionState { generation: 1, micros: 10_000_000 };
        audio_tx.send(AudioChunk { marker: (1, 1.0), samples: Arc::new(vec![0.75; 256]), silence: 0 }).unwrap();
        for _ in 0..256 {
            assert_eq!(source.next(), Some(0.75));
        }

        assert_eq!(state.position_micros(), 11_000_000);
    }

    #[test]
    fn stale_chunks_followed_by_disconnect_end_cleanly() {
        let (audio_tx, audio_rx) = bounded(2);
        audio_tx.send(AudioChunk { marker: (2, 1.0), samples: Arc::new(vec![0.25; 8]), silence: 0 }).unwrap();
        drop(audio_tx);
        let state = test_state(3, 7_000_000);
        let mut source = test_source(audio_rx, state.clone(), 1, 1);

        assert_eq!(source.next(), None);
        assert_eq!(state.position_micros(), 7_000_000);
    }

    struct IntermittentDecoder {
        reads: std::vec::IntoIter<Option<f32>>,
    }

    impl Iterator for IntermittentDecoder {
        type Item = f32;

        fn next(&mut self) -> Option<Self::Item> {
            self.reads.next().flatten()
        }
    }

    #[test]
    fn transient_empty_decoder_reads_are_not_treated_as_eof() {
        for empty_reads in 1..EOF_CONFIRMATION_READS {
            let mut reads = vec![None; empty_reads];
            reads.extend([Some(0.25), Some(0.5), None]);
            let mut decoder = IntermittentDecoder { reads: reads.into_iter() };

            assert_eq!(read_decoder_block(&mut decoder, 16), [0.25, 0.5]);
        }
    }
}

impl PlaybackBackend for AudioEngine {
    fn set_playing(&self, playing: bool) -> Result<(), PlaybackError> {
        #[cfg(feature = "kobo")]
        if playing && (self.state.playback_finished() || self.output.is_closed()) {
            return self.begin_output_recovery();
        }
        if playing && self.state.playback_finished() {
            self.seek_to(Duration::ZERO)?;
        }
        if let Some(control) = &self.state.stream_control {
            control.set_paused(!playing);
        }
        if playing {
            self.state.output_lost.store(false, Ordering::Release);
            self.output.play()?;
        } else {
            #[cfg(feature = "kobo")]
            {
                lock_state(&self.recovery).take();
                self.output.close();
            }
            #[cfg(not(feature = "kobo"))]
            self.output.pause();
        }
        Ok(())
    }
    fn set_gain(&self, volume: f32) {
        self.output.set_volume(volume);
    }
}
