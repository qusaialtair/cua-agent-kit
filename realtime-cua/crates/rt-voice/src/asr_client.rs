// SPDX-License-Identifier: MIT

//! Local HTTP ASR client targeting **Cohere Transcribe 2 Nano (450M)** by default
//! (Apache-2.0, 5.22% English WER, 14 languages incl. Arabic/English auto-detect,
//! word timestamps, zero silence hallucinations), with an optional profile for
//! `cohere-transcribe-arabic-07-2026` (2B) for heavy Arabic/English code-switching.

use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AsrError {
    #[error("ASR request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("ASR response parse error: {0}")]
    Parse(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsrModelProfile {
    /// Default CPU-friendly pick: Cohere Transcribe 2 Nano (450M)
    #[default]
    CohereTranscribe2Nano,
    /// Optional 2B model tuned for heavy Arabic / English code-switching
    CohereTranscribeArabic2B,
    /// Legacy GGUF/CPU fallback via transcribe.cpp
    CohereTranscribe032026Gguf,
}

impl AsrModelProfile {
    pub fn model_id(self) -> &'static str {
        match self {
            Self::CohereTranscribe2Nano => "cohere-transcribe-2-nano",
            Self::CohereTranscribeArabic2B => "cohere-transcribe-arabic-07-2026",
            Self::CohereTranscribe032026Gguf => "cohere-transcribe-03-2026",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AsrConfig {
    pub host: String,
    pub port: u16,
    pub use_tls: bool,
    pub profile: AsrModelProfile,
    /// `"auto"` enables automatic language detection across all 14 languages
    pub language: String,
    /// `"clean"` (punctuated/normalized) or `"verbatim"`
    pub mode: String,
    pub word_timestamps: bool,
    pub timeout_secs: u64,
}

impl Default for AsrConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 8091,
            use_tls: false,
            profile: AsrModelProfile::CohereTranscribe2Nano,
            // Default `"en"` eliminates spurious cross-language hallucinations
            // on room noise; configurable back to `"auto"` or `"ar"` if needed.
            language: "en".to_owned(),
            mode: "clean".to_owned(),
            word_timestamps: true,
            timeout_secs: 15,
        }
    }
}

impl AsrConfig {
    pub fn transcribe_url(&self) -> String {
        let scheme = if self.use_tls { "https" } else { "http" };
        format!("{scheme}://{}:{}/v1/audio/transcriptions", self.host, self.port)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WordTimestamp {
    pub word: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AsrTranscript {
    pub text: String,
    pub language: Option<String>,
    pub words: Vec<WordTimestamp>,
}

#[derive(Clone)]
pub struct AsrClient {
    config: AsrConfig,
    client: reqwest::Client,
}

impl AsrClient {
    pub fn new(config: AsrConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { config, client }
    }

    pub fn config(&self) -> &AsrConfig {
        &self.config
    }

    pub async fn transcribe_pcm_base64(&self, wav_base64: &str) -> Result<AsrTranscript, AsrError> {
        let payload = serde_json::json!({
            "model": self.config.profile.model_id(),
            "language": self.config.language,
            "mode": self.config.mode,
            "word_timestamps": self.config.word_timestamps,
            "audio_wav_base64": wav_base64,
        });
        let resp = self
            .client
            .post(self.config.transcribe_url())
            .json(&payload)
            .send()
            .await?
            .error_for_status()?;
        let parsed: AsrTranscript = resp
            .json()
            .await
            .map_err(|e| AsrError::Parse(e.to_string()))?;
        Ok(parsed)
    }
}
