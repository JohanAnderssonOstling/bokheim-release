//! Bluetooth PCM transport shared by audiobook and speech sources.
use super::{Output, OutputControl, kobo_volume};
use operation_failure::OperationError as AudioError;
use rodio::{
    Player,
    mixer::{MixerSource, mixer},
};
use std::io::{Read, Write};
use std::num::{NonZeroU16, NonZeroU32};
use std::os::fd::AsRawFd;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const OUTPUT_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Media-specific preparation and observations around the shared PCM writer.
pub trait OutputObserver: Send + 'static {
    fn prepare(&mut self, _stop: &AtomicBool) {}
    fn finished(&self) -> bool {
        false
    }
    fn output_lost(&self, _error: Option<AudioError>) {}
}
impl OutputObserver for () {}

type ErrorHandler = Arc<dyn Fn(AudioError) + Send + Sync>;
#[derive(Default)]
struct OutputError {
    message: Option<String>,
    handler: Option<ErrorHandler>,
}

/// Owns the PCM worker and its firmware audio process.
struct BluetoothOutput {
    playing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    child: Arc<Mutex<Child>>,
    thread: Option<JoinHandle<()>>,
    error: Arc<Mutex<OutputError>>,
}

fn lock_state<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn open_child(channels: NonZeroU16, sample_rate: NonZeroU32, buffer_time: Option<Duration>, cancelled: impl Fn() -> bool) -> Result<Arc<Mutex<Child>>, AudioError> {
    let device = connected_audio_device(&cancelled)?;
    if cancelled() {
        return Err("Audio output recovery cancelled".into());
    }
    let pcm = format!("bluealsa:DEV={device},PROFILE=a2dp");
    let mut command = Command::new("aplay");
    command.args(["-q", "-D", &pcm, "-t", "raw", "-f", "S16_LE", "-c", &channels.get().to_string(), "-r", &sample_rate.get().to_string()]);
    if let Some(buffer_time) = buffer_time {
        command.arg(format!("--buffer-time={}", buffer_time.as_micros()));
    }
    command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map(|child| Arc::new(Mutex::new(child))).map_err(|error| AudioError::operation(error).context("Could not start Kobo Bluetooth audio (aplay)"))
}

pub fn from_child(child: Arc<Mutex<Child>>, channels: NonZeroU16, sample_rate: NonZeroU32, observer: impl OutputObserver) -> Result<Output, AudioError> {
    let (controller, samples) = mixer(channels, sample_rate);
    let device = BluetoothOutput::from_child(child, samples, observer)?;
    Ok(Output::new(Player::connect_new(&controller), device, Duration::from_millis(750)))
}

impl BluetoothOutput {
    fn from_child(child: Arc<Mutex<Child>>, mut source: MixerSource, mut observer: impl OutputObserver) -> Result<Self, AudioError> {
        let mut process = lock_state(&child);
        let Some(mut input) = process.stdin.take() else {
            let _ = process.kill();
            let _ = process.wait();
            return Err("Kobo audio player has no input pipe".into());
        };
        // Bound queued PCM so playback observations stay close to the sound.
        // Old kernels can reject this request and still use their default pipe.
        unsafe {
            libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, 4096);
        }
        let stderr = process.stderr.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut output = Vec::new();
                let _ = pipe.read_to_end(&mut output);
                output
            })
        });
        drop(process);
        let worker_child = child.clone();
        let playing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let error = Arc::new(Mutex::new(OutputError::default()));
        let thread_error = error.clone();
        let thread_wake = wake.clone();
        let thread_playing = playing.clone();
        let thread_stop = stop.clone();
        let user_volume = kobo_volume::control();
        let worker = thread::Builder::new().name("kobo-bluealsa-output".into()).spawn(move || {
            let mut bytes = Vec::with_capacity(4096);
            let mut prepared = false;
            while !thread_stop.load(Ordering::Acquire) {
                {
                    let (gate, changed) = &*thread_wake;
                    let mut guard = lock_state(gate);
                    while !thread_playing.load(Ordering::Acquire) && !thread_stop.load(Ordering::Acquire) {
                        guard = changed.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                }
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }
                if !prepared {
                    observer.prepare(&thread_stop);
                    prepared = true;
                }
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }
                let Some(sample) = source.next() else {
                    break;
                };
                let volume = f32::from(user_volume.load(Ordering::Acquire)) / 100.0;
                let sample = (sample * volume).clamp(-1.0, 1.0);
                bytes.extend_from_slice(&((sample * i16::MAX as f32) as i16).to_le_bytes());
                if bytes.len() >= 4096 {
                    if input.write_all(&bytes).is_err() {
                        if !thread_stop.load(Ordering::Acquire) {
                            report_error(&thread_error, "Bluetooth audio output was lost".into());
                            observer.output_lost(None);
                        }
                        thread_playing.store(false, Ordering::Release);
                        break;
                    }
                    bytes.clear();
                }
                if observer.finished() {
                    break;
                }
            }
            if !bytes.is_empty() {
                let _ = input.write_all(&bytes);
            }
            drop(input);
            thread_playing.store(false, Ordering::Release);
            let status = wait_for_output_exit(&worker_child, &thread_stop, &thread_wake, OUTPUT_EXIT_TIMEOUT);
            let stderr = stderr.and_then(|reader| reader.join().ok()).map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned()).unwrap_or_default();
            if !thread_stop.load(Ordering::Acquire) && !observer.finished() && status.is_some_and(|status| !status.success()) {
                let detail = if stderr.is_empty() { "aplay exited without a diagnostic".to_owned() } else { stderr };
                observer.output_lost(Some(AudioError::new(detail.clone())));
                report_error(&thread_error, detail);
            }
        });
        let thread = match worker {
            Ok(thread) => thread,
            Err(error) => {
                let mut child = lock_state(&child);
                let _ = child.kill();
                let _ = child.wait();
                return Err(AudioError::operation(error).context("Could not start Kobo audio output thread"));
            }
        };
        Ok(Self { playing, stop, wake, child, thread: Some(thread), error })
    }

    fn play(&self) {
        let (gate, changed) = &*self.wake;
        let _guard = lock_state(gate);
        self.playing.store(true, Ordering::Release);
        changed.notify_all();
    }
    fn stop(&self) {
        {
            let (gate, changed) = &*self.wake;
            let _guard = lock_state(gate);
            self.stop.store(true, Ordering::Release);
            self.playing.store(false, Ordering::Release);
            changed.notify_all();
        }
        // Killing the helper interrupts a blocked PCM write during shutdown.
        let mut child = lock_state(&self.child);
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
    }
}

fn report_error(error: &Mutex<OutputError>, message: String) {
    let mut error = lock_state(error);
    error.message = Some(message.clone());
    let handler = error.handler.clone();
    drop(error);
    if let Some(handler) = handler {
        handler(message.into());
    }
}

impl OutputControl for BluetoothOutput {
    fn close(&self) {
        self.stop();
    }
    fn is_closed(&self) -> bool {
        self.stop.load(Ordering::Acquire) || lock_state(&self.error).message.is_some() || self.thread.as_ref().is_none_or(|thread| thread.is_finished())
    }
    fn pause(&self) {
        let _guard = lock_state(&self.wake.0);
        self.playing.store(false, Ordering::Release);
    }
    fn resume(&self) -> Result<(), AudioError> {
        if self.is_closed() {
            return Err("Bluetooth audio output is closed".into());
        }
        if let Some(message) = &lock_state(&self.error).message {
            return Err(message.clone().into());
        }
        self.play();
        Ok(())
    }
    fn set_error_handler(&self, handler: ErrorHandler) {
        lock_state(&self.error).handler = Some(handler);
    }
}
impl Drop for BluetoothOutput {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Adapt the TTS player mixer to the same Bluetooth transport as audiobooks.
pub fn open_default() -> Result<Output, AudioError> {
    let channels = NonZeroU16::new(1).unwrap();
    let rate = NonZeroU32::new(22050).unwrap();
    from_child(open_child(channels, rate, Some(Duration::from_millis(100)), || false)?, channels, rate, ())
}

fn wait_for_output_exit(child: &Mutex<Child>, stop: &AtomicBool, wake: &(Mutex<()>, Condvar), timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let mut child = lock_state(child);
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Err(_) => {
                    let _ = child.kill();
                    return child.wait().ok();
                }
                Ok(None) => {}
            }
            if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
                let _ = child.kill();
                return child.wait().ok();
            }
        }
        // Let ALSA drain briefly. Stop interrupts this wait immediately, and
        // a stuck helper is killed and reaped after the drain deadline.
        let (gate, changed) = wake;
        let guard = lock_state(gate);
        if !stop.load(Ordering::Acquire) {
            let _wait = changed.wait_timeout(guard, deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)));
        }
    }
}

fn connected_audio_device(cancelled: &impl Fn() -> bool) -> Result<String, AudioError> {
    // One budget for the complete discovery, not one budget per paired device.
    let deadline = Instant::now() + Duration::from_secs(8);
    let output = bluetooth_output(Command::new("bluetoothctl").args(["devices"]), deadline, cancelled)?;
    for line in String::from_utf8_lossy(&output).lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("Device") {
            continue;
        }
        let Some(address) = fields.next() else { continue };
        if !is_bluetooth_address(address) {
            continue;
        }
        let info = match bluetooth_output(Command::new("bluetoothctl").args(["info", address]), deadline, cancelled) {
            Ok(info) => info,
            Err(error) if cancelled() || Instant::now() >= deadline => return Err(error),
            Err(_) => continue,
        };
        let info = String::from_utf8_lossy(&info);
        let connected = info.lines().any(|line| line.trim() == "Connected: yes");
        let audio_sink = info.lines().any(|line| line.contains("Audio Sink"));
        if connected && audio_sink {
            return Ok(address.to_owned());
        }
    }
    Err(AudioError::from("No connected Bluetooth audio device found"))
}

fn bluetooth_output(command: &mut Command, deadline: Instant, cancelled: &impl Fn() -> bool) -> Result<Vec<u8>, AudioError> {
    let interrupted = || {
        if cancelled() {
            Some("Audio output recovery cancelled")
        } else if Instant::now() >= deadline {
            Some("Bluetooth audio discovery timed out")
        } else {
            None
        }
    };
    if let Some(error) = interrupted() {
        return Err(error.into());
    }
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|error| AudioError::operation(error).context("Could not query Bluetooth audio"))?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Bluetooth audio query has no output pipe".into());
    };
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        // Drain while the child runs so a large paired-device list cannot fill
        // the pipe and deadlock discovery. Bound retained command output.
        stdout.take(65_537).read_to_end(&mut bytes).map(|_| bytes)
    });
    let status = loop {
        if let Some(error) = interrupted() {
            break Err(AudioError::from(error));
        }
        match child.try_wait() {
            Ok(Some(status)) => break if status.success() { Ok(()) } else { Err(AudioError::from("Bluetooth audio query failed")) },
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => break Err(AudioError::operation(error).context("Could not wait for Bluetooth audio query")),
        }
    };
    if status.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let bytes = reader.join().map_err(|_| "Bluetooth audio query reader stopped".to_owned())?.map_err(|error| AudioError::operation(error).context("Could not read Bluetooth audio query"))?;
    status?;
    if bytes.len() > 65_536 {
        return Err("Bluetooth audio query output exceeded limit".into());
    }
    Ok(bytes)
}

fn is_bluetooth_address(value: &str) -> bool {
    value.len() == 17 && value.split(':').count() == 6 && value.split(':').all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn output_exit_deadline_kills_and_reaps_a_helper_stuck_after_eof() {
        let mut child = Command::new("/bin/sh").args(["-c", "cat >/dev/null; exec sleep 30"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        drop(child.stdin.take());
        let child = Mutex::new(child);
        let stop = AtomicBool::new(false);
        let wake = (Mutex::new(()), Condvar::new());
        let started = Instant::now();
        let status = wait_for_output_exit(&child, &stop, &wake, Duration::from_millis(50)).unwrap();
        assert!(!status.success());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(child.lock().unwrap().try_wait().unwrap().is_some());
    }

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn output_stop_interrupts_the_helper_drain_wait() {
        let child = Mutex::new(Command::new("/bin/sh").args(["-c", "exec sleep 30"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
        let stop = AtomicBool::new(true);
        let wake = (Mutex::new(()), Condvar::new());
        let started = Instant::now();
        assert!(wait_for_output_exit(&child, &stop, &wake, Duration::from_secs(30)).is_some());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn bluetooth_query_is_bounded_and_cancellable() {
        let started = Instant::now();
        let result = bluetooth_output(Command::new("/bin/sh").args(["-c", "exec sleep 30"]), started + Duration::from_millis(100), &|| false);
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));

        let cancelled = Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        let cancel = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            signal.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = bluetooth_output(Command::new("/bin/sh").args(["-c", "exec sleep 30"]), started + Duration::from_secs(8), &|| cancelled.load(Ordering::Acquire));
        cancel.join().unwrap();
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(all(feature = "kobo", unix))]
    #[test]
    fn bluetooth_query_drains_output_and_honors_shared_deadline_before_spawn() {
        let result = bluetooth_output(Command::new("/bin/sh").args(["-c", "head -c 60000 /dev/zero"]), Instant::now() + Duration::from_secs(2), &|| false).unwrap();
        assert_eq!(result.len(), 60_000);
        let result = bluetooth_output(&mut Command::new("/this-command-must-not-be-spawned"), Instant::now(), &|| false);
        assert!(result.unwrap_err().to_string().contains("timed out"));
    }
}
