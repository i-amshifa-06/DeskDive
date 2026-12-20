//! Optional local text-to-speech playback with interruptible cancellation.
use std::sync::Arc;

use futures::future::BoxFuture;
use tokio::sync::Mutex;

use crate::config::TtsSettings;

pub trait TtsBackend: Send + Sync {
    fn speak(
        &self,
        text: String,
        voice: Option<String>,
        speed: f32,
    ) -> BoxFuture<'static, Result<(), String>>;
    fn stop(&self) -> BoxFuture<'static, ()>;
}

#[derive(Default)]
pub struct LocalProcessTts {
    active: Arc<Mutex<Option<tokio::process::Child>>>,
}

impl LocalProcessTts {
    #[cfg(any(target_os = "windows", test))]
    fn rate_from_speed(speed: f32) -> i32 {
        ((speed.clamp(0.5, 2.0) - 1.0) * 10.0)
            .round()
            .clamp(-10.0, 10.0) as i32
    }

    #[cfg(any(target_os = "linux", test))]
    fn wpm_from_speed(speed: f32) -> u32 {
        (175.0 * speed.clamp(0.5, 2.0)).round() as u32
    }
}

impl TtsBackend for LocalProcessTts {
    fn speak(
        &self,
        text: String,
        voice: Option<String>,
        speed: f32,
    ) -> BoxFuture<'static, Result<(), String>> {
        let active = self.active.clone();
        Box::pin(async move {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(());
            }
            {
                let mut guard = active.lock().await;
                if let Some(mut existing) = guard.take() {
                    let _ = existing.kill().await;
                }
            }
            #[cfg(target_os = "windows")]
            let mut cmd = {
                let mut c = tokio::process::Command::new("powershell.exe");
                c.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.Rate = [int]$env:DESKDIVE_TTS_RATE; if ($env:DESKDIVE_TTS_VOICE) { $s.SelectVoice($env:DESKDIVE_TTS_VOICE) }; $s.Speak($env:DESKDIVE_TTS_TEXT)",
                ]);
                c.env(
                    "DESKDIVE_TTS_RATE",
                    Self::rate_from_speed(speed).to_string(),
                );
                c.env("DESKDIVE_TTS_TEXT", trimmed);
                if let Some(v) = voice.as_deref().filter(|v| !v.trim().is_empty()) {
                    c.env("DESKDIVE_TTS_VOICE", v);
                } else {
                    c.env_remove("DESKDIVE_TTS_VOICE");
                }
                c
            };
            #[cfg(target_os = "linux")]
            let mut cmd = {
                let mut c = tokio::process::Command::new("espeak-ng");
                c.arg("-s").arg(Self::wpm_from_speed(speed).to_string());
                if let Some(v) = voice.as_deref().filter(|v| !v.trim().is_empty()) {
                    c.arg("-v").arg(v);
                }
                c.arg("--").arg(trimmed);
                c
            };
            #[cfg(not(any(target_os = "windows", target_os = "linux")))]
            {
                let _ = (voice, speed);
                return Err("Local TTS unavailable on this platform".into());
            }
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            {
                cmd.kill_on_drop(true);
                let child = cmd
                    .spawn()
                    .map_err(|err| format!("Local TTS unavailable: {err}"))?;
                *active.lock().await = Some(child);
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    let mut guard = active.lock().await;
                    let Some(child) = guard.as_mut() else {
                        return Ok(());
                    };
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            *guard = None;
                            return if status.success() {
                                Ok(())
                            } else {
                                Err(format!("Local TTS exited with {status}"))
                            };
                        }
                        Ok(None) => {}
                        Err(err) => {
                            *guard = None;
                            return Err(format!("Local TTS wait failed: {err}"));
                        }
                    }
                }
            }
        })
    }

    fn stop(&self) -> BoxFuture<'static, ()> {
        let active = self.active.clone();
        Box::pin(async move {
            let mut guard = active.lock().await;
            if let Some(mut child) = guard.take() {
                let _ = child.kill().await;
            }
        })
    }
}

pub fn platform_tts(settings: &TtsSettings) -> Option<Arc<dyn TtsBackend>> {
    settings
        .enabled
        .then(|| Arc::new(LocalProcessTts::default()) as Arc<dyn TtsBackend>)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_conversion_clamps_within_bounds() {
        assert_eq!(LocalProcessTts::rate_from_speed(0.1), -5);
        assert_eq!(LocalProcessTts::rate_from_speed(1.0), 0);
        assert_eq!(LocalProcessTts::rate_from_speed(2.5), 10);
        assert_eq!(LocalProcessTts::wpm_from_speed(1.0), 175);
    }
}
