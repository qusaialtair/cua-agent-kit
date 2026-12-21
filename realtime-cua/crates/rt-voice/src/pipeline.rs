// SPDX-License-Identifier: MIT

//! End-to-end voice pipeline combining `EnergyVad`, `AsrClient`
//! (Cohere Transcribe 2 Nano 450M default), deterministic `route_reflex`
//! (<1 ms stop/mode/speed control), and streaming `TtsClient`
//! (Kyutai Pocket TTS / Chatterbox-Nano / Qwen3-TTS-0.6B) with barge-in.

use crate::asr_client::{AsrClient, AsrError};
use crate::reflex::{route_reflex, ReflexCommand};
use crate::tts_client::{TtsClient, TtsError};
use crate::vad::{EnergyVad, VadEvent};
use crate::VoiceEngineConfig;
use base64::Engine;
use tokio::sync::{mpsc, watch};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceTurnOutcome {
    Reflex(ReflexCommand),
    Intent {
        text: String,
        language: Option<String>,
    },
    Empty,
}

pub struct VoicePipeline {
    vad: EnergyVad,
    asr: AsrClient,
    tts: TtsClient,
    utterance_pcm: Vec<i16>,
    barge_in_tx: watch::Sender<bool>,
    barge_in_rx: watch::Receiver<bool>,
}

impl VoicePipeline {
    pub fn new(config: VoiceEngineConfig) -> Self {
        let (barge_in_tx, barge_in_rx) = watch::channel(false);
        Self {
            vad: EnergyVad::new(config.vad),
            asr: AsrClient::new(config.asr),
            tts: TtsClient::new(config.tts),
            utterance_pcm: Vec::new(),
            barge_in_tx,
            barge_in_rx,
        }
    }

    /// Cancels any active TTS playback immediately (barge-in).
    pub fn trigger_barge_in(&self) {
        let _ = self.barge_in_tx.send(true);
    }

    /// Feeds one PCM-16 frame into VAD; returns `Some(pcm_wav_bytes)` when a
    /// complete user utterance finishes and is ready for ASR.
    pub fn push_audio_frame(&mut self, frame: &[i16]) -> (VadEvent, Option<Vec<u8>>) {
        let ev = self.vad.push_frame(frame);
        match ev {
            VadEvent::SpeechStart => {
                self.trigger_barge_in();
                self.utterance_pcm.clear();
                self.utterance_pcm.extend_from_slice(frame);
                (ev, None)
            }
            VadEvent::SpeechContinue => {
                self.utterance_pcm.extend_from_slice(frame);
                (ev, None)
            }
            VadEvent::SpeechEnd => {
                self.utterance_pcm.extend_from_slice(frame);
                let wav = encode_pcm16_wav(&self.utterance_pcm, 16_000);
                self.utterance_pcm.clear();
                (ev, Some(wav))
            }
            VadEvent::Silence => (ev, None),
        }
    }

    /// Transcribes a finished utterance with Cohere Transcribe 2 Nano and routes
    /// reflex commands locally before hitting Qwen4.
    pub async fn process_utterance_wav(&self, wav_bytes: &[u8]) -> Result<VoiceTurnOutcome, AsrError> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
        let transcript = self.asr.transcribe_pcm_base64(&b64).await?;
        let trimmed = transcript.text.trim();
        if trimmed.is_empty() {
            return Ok(VoiceTurnOutcome::Empty);
        }
        if let Some(reflex) = route_reflex(trimmed) {
            return Ok(VoiceTurnOutcome::Reflex(reflex));
        }
        Ok(VoiceTurnOutcome::Intent {
            text: trimmed.to_owned(),
            language: transcript.language,
        })
    }

    /// Streams TTS audio chunks for `text`, resetting the barge-in latch first.
    pub async fn speak_stream(
        &self,
        text: &str,
        audio_tx: mpsc::Sender<Vec<u8>>,
    ) -> Result<(), TtsError> {
        let _ = self.barge_in_tx.send(false);
        let rx = self.barge_in_rx.clone();
        self.tts.synthesize_stream(text, audio_tx, rx).await
    }
}

/// Minimal 16-bit mono PCM WAV encoder (44-byte RIFF header).
pub fn encode_pcm16_wav(samples: &[i16], sample_rate_hz: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = sample_rate_hz * 2;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate_hz.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_matches_pcm_length() {
        let pcm = vec![0i16, 1000, -1000, 500];
        let wav = encode_pcm16_wav(&pcm, 16_000);
        assert_eq!(wav.len(), 44 + pcm.len() * 2);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
    }
}
