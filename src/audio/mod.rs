use std::sync::Arc;

use futures::{future::BoxFuture, stream::BoxStream};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::models::{PlaybackKey, PlaybackPrecision};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::LinuxAudio;

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native;
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
mod rate;

mod mock;
pub use mock::MockAudio;
pub mod tts;

const QUEUE_DEPTH: usize = 8;
const CAPTURE_SAMPLES: usize = 320;

fn capture_stream(
    mut receiver: mpsc::Receiver<Result<Pcm, AudioError>>,
) -> BoxStream<'static, Result<Pcm, AudioError>> {
    Box::pin(futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)))
}

pub use crate::models::Pcm;

/// Open devices lazily, when a capture stream or playback is requested.
pub fn platform_audio() -> Result<Arc<dyn AudioBackend>, AudioError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(LinuxAudio::new()))
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        Ok(Arc::new(native::CpalAudio::default()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Err(AudioError::Unavailable(std::env::consts::OS.into()))
    }
}

/// Number of mono 24 kHz samples rendered for one output. There is no
/// word timing in BrainEvent, so this never guesses a substring of TextDelta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackPosition {
    pub key: PlaybackKey,
    pub samples: usize,
    pub precision: PlaybackPrecision,
}

pub fn heard_prefix(
    key: PlaybackKey,
    submitted: usize,
    position: Option<PlaybackPosition>,
) -> PlaybackPosition {
    match position {
        Some(pos) if pos.key == key && pos.precision != PlaybackPrecision::Unknown => {
            PlaybackPosition {
                samples: pos.samples.min(submitted),
                ..pos
            }
        }
        _ => PlaybackPosition {
            key,
            samples: 0,
            precision: PlaybackPrecision::Unknown,
        },
    }
}

pub trait AudioBackend: Send + Sync {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>>;
    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>>;
    fn play_keyed_24k(&self, _key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.play_24k(pcm)
    }
    fn playback_position(&self) -> Option<PlaybackPosition> {
        None
    }
    /// Called before flushing the device, while its position is still valid.
    fn interrupted(&self, _heard_prefix: PlaybackPosition) {}
    /// Discard both queued and currently playing samples on interruption.
    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>>;
    fn is_playing(&self) -> bool;
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("Audio unavailable: {0}")]
    Unavailable(String),
    #[error("Audio capture failed: {0}")]
    Capture(String),
    #[error("Audio playback failed: {0}")]
    Playback(String),
}

#[cfg(test)]
mod tests;
