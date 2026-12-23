use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

fn memory_usage(phase: &str) {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        let value = |name| status.lines().find(|line| line.starts_with(name)).and_then(|line| line.split_whitespace().nth(1)).unwrap_or("unknown");
        println!("TTS_MEMORY phase={phase} rss_kib={} peak_rss_kib={}", value("VmRSS:"), value("VmHWM:"));
    }
}

fn main() {
    memory_usage("before_model");
    let loading = Instant::now();
    let model = reader_speech::load_model().expect("load Alba");
    println!("TTS_LOAD seconds={:.3}", loading.elapsed().as_secs_f64());
    memory_usage("after_model");
    let speed = std::env::args().nth(2).map(|value| value.parse::<f32>().expect("numeric speech speed")).unwrap_or(1.0);
    let output = std::env::args().nth(1).unwrap_or_else(|| "alba-sample.wav".into());
    let text = std::env::args().nth(3).unwrap_or_else(|| "This is Alba reading locally from Rust. The voice keeps its natural sentence pauses.".into());
    for run in 1..=2 {
        let started = Instant::now();
        let first_audio = Arc::new(AtomicU64::new(u64::MAX));
        let callback_time = first_audio.clone();
        let audio = model
            .generate_with_config(
                &text,
                &reader_speech::narration_config(speed, 1.0),
                Some(move |samples: &[f32], _: f32| {
                    if !samples.is_empty() {
                        let _ = callback_time.compare_exchange(u64::MAX, started.elapsed().as_micros() as u64, Ordering::Relaxed, Ordering::Relaxed);
                    }
                    true
                }),
            )
            .expect("generate speech");
        let seconds = started.elapsed().as_secs_f64();
        let audio_seconds = audio.samples().len() as f64 / audio.sample_rate() as f64;
        assert!(!audio.samples().is_empty());
        let first_audio_us = first_audio.load(Ordering::Relaxed);
        let first_audio_seconds = if first_audio_us == u64::MAX { None } else { Some(first_audio_us as f64 / 1_000_000.0) };
        println!(
            "TTS_GENERATION run={run} speed={speed} audio_seconds={audio_seconds:.3} generation_seconds={seconds:.3} rtf={:.3} realtime_speed={:.3} first_audio_seconds={first_audio_seconds:?}",
            seconds / audio_seconds,
            audio_seconds / seconds
        );
        memory_usage("after_generation");
        assert!(audio.save(&output));
        println!("Generated {audio_seconds:.2} seconds of Alba speech at {} Hz.", audio.sample_rate());
    }
}
