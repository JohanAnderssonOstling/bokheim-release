//! Audio player and output transport.
use operation_failure::OperationError as AudioError;
use rodio::Player;
use std::sync::Arc;
use std::time::Duration;

pub trait OutputControl: Send + Sync {
    fn pause(&self);
    fn resume(&self) -> Result<(), AudioError>;
    fn close(&self) {
        self.pause();
    }
    fn is_closed(&self) -> bool {
        false
    }
    fn set_error_handler(&self, _handler: Arc<dyn Fn(AudioError) + Send + Sync>) {}
}

/// Owns the player and device together, so pause retains the queued audio and
/// closing playback releases both. Sources only append PCM and control transport.
pub struct Output {
    player: Player,
    device: Box<dyn OutputControl>,
    drain: Duration,
}

impl Output {
    pub fn new(player: Player, device: impl OutputControl + 'static, drain: Duration) -> Self {
        player.pause();
        Self { player, device: Box::new(device), drain }
    }
    pub fn set_error_handler(&self, handler: impl Fn(AudioError) + Send + Sync + 'static) {
        self.device.set_error_handler(Arc::new(handler));
    }
    pub fn append(&self, source: impl rodio::Source + Send + 'static) {
        self.player.append(source);
    }
    pub fn play(&self) -> Result<(), AudioError> {
        self.device.resume()?;
        self.player.play();
        Ok(())
    }
    pub fn pause(&self) {
        self.player.pause();
        self.device.pause();
    }
    pub fn stop(&self) {
        self.player.stop();
        self.player.pause();
    }
    pub fn close(&self) {
        self.stop();
        self.device.close();
    }
    pub fn is_closed(&self) -> bool {
        self.device.is_closed()
    }
    pub fn is_playing(&self) -> bool {
        !self.is_paused() && !self.is_closed()
    }
    pub fn empty(&self) -> bool {
        self.len() == 0
    }
    pub fn len(&self) -> usize {
        self.player.len()
    }
    pub fn is_paused(&self) -> bool {
        self.player.is_paused()
    }
    pub fn set_volume(&self, gain: f32) {
        self.player.set_volume(gain);
    }
    pub fn drain_time(&self) -> Duration {
        self.drain
    }
}
