//! User volume is independent of the sleep fade and survives output recovery.

use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

fn path() -> PathBuf {
    env::var_os("BOKHEIM_KOBO_DATA_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/mnt/onboard/.adds/bokheim")).join("audio-volume")
}

pub fn control() -> &'static AtomicU8 {
    static VOLUME: OnceLock<AtomicU8> = OnceLock::new();
    VOLUME.get_or_init(|| {
        let percent = fs::read_to_string(path()).ok().and_then(|value| value.trim().parse::<u8>().ok()).filter(|percent| *percent <= 100).unwrap_or(100);
        AtomicU8::new(percent)
    })
}

pub fn set_percent(percent: u8) -> io::Result<()> {
    let percent = percent.min(100);
    control().store(percent, Ordering::Release);
    let path = path();
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, percent.to_string())?;
    fs::rename(temporary, path)
}
