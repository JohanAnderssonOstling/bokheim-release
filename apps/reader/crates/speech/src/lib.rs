//! Narration through native offline voices.
pub use audio_playback::{PlaybackBackend, PlaybackEvent, PlaybackStatus};
pub use operation_failure::OperationError as SpeechError;
mod chunks;
#[cfg(not(target_arch = "wasm32"))]
pub mod device;
mod protocol;
pub use reader_types::NarrationVoice;
mod catalogue;
#[cfg(not(target_arch = "wasm32"))]
mod downloads;
mod voices;
pub use catalogue::{CatalogVoice, find_model, model_catalogue};
#[cfg(not(target_arch = "wasm32"))]
pub use downloads::{download_model, downloaded_directory, is_model_installed, set_download_directory};

pub use chunks::{MAX_CHUNK_CHARS, next_chunk, next_chunk_with_language, next_chunk_with_limit};
#[cfg(not(target_arch = "wasm32"))]
pub use device::device_voices;
pub use protocol::{MediaMetadata, SpeechChunk, SpeechEvent, SpeechFailure, SpeechSettings};
pub use voices::{DeviceVoice, language_base, matching_device_voices, preview_text, voice_matches_languages};

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub use native::*;

#[cfg(not(target_arch = "wasm32"))]
impl DesktopSpeech {
    /// Transport observations reconcile the current backend intent. Content
    /// belongs to the current owner and generation; stop retires a former owner.
    pub fn accepts(&self, event: &SpeechEvent) -> bool {
        match event {
            SpeechEvent::TransportChanged { .. } => self.is_current(),
            SpeechEvent::Stopped { .. } => event.generation() == self.generation(),
            _ => self.is_current() && event.generation() == self.generation(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl PlaybackEvent<DesktopSpeech> for SpeechEvent {
    fn playback_state(&self, backend: &mut DesktopSpeech) -> Result<Option<PlaybackStatus>, SpeechError> {
        Ok(match self {
            Self::Stopped { .. } if backend.accepts(self) => Some(PlaybackStatus::Stopped),
            Self::TransportChanged { .. } | Self::Selected { .. } if backend.accepts(self) => Some(if backend.playback_requested() { PlaybackStatus::Running } else { PlaybackStatus::Paused }),
            _ => None,
        })
    }
}
