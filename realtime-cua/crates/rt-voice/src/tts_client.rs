// SPDX-License-Identifier: MIT

//! Streaming local HTTP TTS client keeping GPU VRAM free for Qwen4-35B-A3B.
//!
//! Backends:
//! - `PocketTts` (default): Kyutai Pocket TTS (~100M, CPU ~200 ms TTFA).
//! - `ChatterboxNano`: Chatterbox-Nano (~110M, MIT, voice cloning).
//! - `Qwen3Tts06B`: Qwen3-TTS-0.6B (Apache-2.0, ~97 ms streaming TTFA).

use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Error)]
pub enum TtsError {
    #[error("TTS request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("TTS playback cancelled by barge-in")]
    Cancelled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsBackend {
    /// Default CPU-only pick: Kyutai Pocket TTS (~100M, ~200 ms TTFA)
    #[default]
    PocketTts,
    /// Tiny quality + cloning upgrade: Chatterbox-Nano (~110M)
    ChatterboxNano,
    /// Ultra-low-latency streaming upgrade: Qwen3-TTS-0.6B (~97 ms TTFA)
    Qwen3Tts06B,
}

impl TtsBackend {
    pub fn model_id(self) -> &'static str {
        match self {
            Self::PocketTts => "kyutai-pocket-tts-100m",
            Self::ChatterboxNano => "chatterbox-nano",
            Self::Qwen3Tts06B => "qwen3-tts-0.6b",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TtsConfig {
    pub host: String,
    pub port: u16,
    pub use_tls: bool,
    pub backend: TtsBackend,
    pub voice: Option<String>,
    pub sample_rate_hz: u32,
    pub timeout_secs: u64,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 8092,
            use_tls: false,
            backend: TtsBackend::PocketTts,
            voice: None,
            sample_rate_hz: 24_000,
            timeout_secs: 20,
        }
    }
}

impl TtsConfig {
    pub fn speech_url(&self) -> String {
        let scheme = if self.use_tls { "https" } else { "http" };
        format!("{scheme}://{}:{}/v1/audio/speech", self.host, self.port)
    }
}

#[derive(Clone)]
pub struct TtsClient {
    config: TtsConfig,
    client: reqwest::Client,
}

impl TtsClient {
    pub fn new(config: TtsConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { config, client }
    }

    pub fn config(&self) -> &TtsConfig {
        &self.config
    }

    /// Streams raw PCM/audio byte chunks into `audio_tx` until complete or
    /// cancelled by VAD barge-in (`cancel_rx` flips to `true`).
    pub async fn synthesize_stream(
        &self,
        text: &str,
        audio_tx: mpsc::Sender<Vec<u8>>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<(), TtsError> {
        if *cancel_rx.borrow() {
            return Err(TtsError::Cancelled);
        }

        let body = serde_json::json!({
            "model": self.config.backend.model_id(),
            "input": text,
            "voice": self.config.voice,
            "response_format": "pcm",
            "sample_rate": self.config.sample_rate_hz,
            "stream": true,
        });

        let mut resp = self
            .client
            .post(self.config.speech_url())
            .json(&body)
            .send()
            .await?
            .error_for_status()?;

        loop {
            tokio::select! {
                changed = cancel_rx.changed() => {
                    if changed.is_ok() && *cancel_rx.borrow() {
                        return Err(TtsError::Cancelled);
                    }
                }
                chunk = resp.chunk() => {
                    match chunk? {
                        Some(bytes) => {
                            if audio_tx.send(bytes.to_vec()).await.is_err() {
                                return Ok(());
                            }
                        }
                        None => return Ok(()),
                    }
                }
            }
        }
    }
}
