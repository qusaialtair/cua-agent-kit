// SPDX-License-Identifier: MIT

//! End-to-end voice pipeline combining `EnergyVad`, `AsrClient`
//! (Cohere Transcribe 2 Nano 450M default), deterministic `route_reflex`
//! (<1 ms stop/mode/speed control), and streaming `TtsClient`
//! (Kyutai Pocket TTS / Chatterbox-Nano / Qwen3-TTS-0.6B) with barge-in.

use crate::asr_client::{AsrClient, AsrError};
use crate::reflex::{is_ambient_noise_transcript, route_reflex, ReflexCommand};
use crate::tts_client::{TtsClient, TtsError};
use crate::vad::{EnergyVad, VadEvent};
use crate::VoiceEngineConfig;
use base64::Engine;
use std::collections::VecDeque;
use tokio::sync::{mpsc, watch};

/// Keep 200 ms (10 × 20 ms frames) of pre-roll audio so the onset of spoken
/// words (e.g. "Open Chrome") is never clipped before VAD triggers `SpeechStart`.
const PRE_ROLL_FRAMES: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceTurnOutcome {
    Reflex(ReflexCommand),
    Intent {
        text: String,
        language: Option<String>,
    },
    Empty,
}

/// Cloneable, `Send + Sync + 'static` TTS playback handle linked to a
/// [`VoicePipeline`]'s barge-in latch. Lets the microphone VAD loop hold
/// `&mut VoicePipeline` while a concurrent task streams resampled TTS audio
/// into [`crate::PcmPlaybackRing`] and aborts in <1 ms on user speech barge-in.
#[derive(Clone)]
pub struct VoiceSpeaker {
    tts: TtsClient,
    barge_in_tx: watch::Sender<bool>,
    barge_in_rx: watch::Receiver<bool>,
}

impl VoiceSpeaker {
    /// Streams TTS for `text` straight into `ring`, resampling from the TTS
    /// engine rate to `device_rate_hz` and flushing immediately on barge-in.
    pub async fn speak_into_ring(
        &self,
        text: &str,
        ring: std::sync::Arc<crate::PcmPlaybackRing>,
        device_rate_hz: u32,
    ) -> Result<(), TtsError> {
        let src_rate_hz = self.tts.config().sample_rate_hz;
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);

        // Reset the latch up front so a stale `true` from a previous utterance
        // cannot cancel a fresh one.
        let _ = self.barge_in_tx.send(false);

        let mut barge_in_rx = self.barge_in_rx.clone();
        let drain = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = barge_in_rx.changed() => {
                        if changed.is_ok() && *barge_in_rx.borrow() {
                            ring.clear();
                            return Err(TtsError::Cancelled);
                        }
                    }
                    chunk = rx.recv() => {
                        match chunk {
                            Some(bytes) => {
                                if *barge_in_rx.borrow() {
                                    ring.clear();
                                    return Err(TtsError::Cancelled);
                                }
                                ring.push_pcm16_resampled(&bytes, src_rate_hz, device_rate_hz);
                            }
                            None => return Ok(()),
                        }
                    }
                }
            }
        });

        let cancel_rx = self.barge_in_rx.clone();
        let speak_result = self.tts.synthesize_stream(text, tx, cancel_rx).await;

        match drain.await {
            Ok(Err(_cancelled)) => Err(TtsError::Cancelled),
            Ok(Ok(())) => speak_result,
            Err(join_err) => {
                tracing::warn!(%join_err, "speak_into_ring drain task failed");
                speak_result
            }
        }
    }
}

pub struct VoicePipeline {
    vad: EnergyVad,
    asr: AsrClient,
    tts: TtsClient,
    pre_roll: VecDeque<Vec<i16>>,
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
            pre_roll: VecDeque::with_capacity(PRE_ROLL_FRAMES + 1),
            utterance_pcm: Vec::new(),
            barge_in_tx,
            barge_in_rx,
        }
    }

    /// Cancels any active TTS playback immediately (barge-in).
    pub fn trigger_barge_in(&self) {
        let _ = self.barge_in_tx.send(true);
    }

    /// Shared barge-in receiver: `live::start_live_speaker` (and any other
    /// consumer) observes the exact same `watch::Receiver<bool>` latch that
    /// `VadEvent::SpeechStart` flips automatically via `trigger_barge_in`.
    pub fn barge_in_receiver(&self) -> watch::Receiver<bool> {
        self.barge_in_rx.clone()
    }

    /// Feeds one PCM-16 frame into VAD; returns `Some(pcm_wav_bytes)` when a
    /// complete user utterance finishes and is ready for ASR.
    pub fn push_audio_frame(&mut self, frame: &[i16]) -> (VadEvent, Option<Vec<u8>>) {
        let ev = self.vad.push_frame(frame);
        match ev {
            VadEvent::SpeechStart => {
                self.trigger_barge_in();
                self.utterance_pcm.clear();
                for prev in self.pre_roll.drain(..) {
                    self.utterance_pcm.extend_from_slice(&prev);
                }
                self.utterance_pcm.extend_from_slice(frame);
                (ev, None)
            }
            VadEvent::SpeechContinue => {
                self.utterance_pcm.extend_from_slice(frame);
                (ev, None)
            }
            VadEvent::SpeechEnd => {
                self.utterance_pcm.extend_from_slice(frame);
                // Require at least ~80 ms of voiced energy to skip mic bumps/clicks.
                let min_voiced = self.vad.last_utterance_voiced_frames();
                let wav = if min_voiced >= 4 {
                    Some(encode_pcm16_wav(&self.utterance_pcm, 16_000))
                } else {
                    None
                };
                self.utterance_pcm.clear();
                (ev, wav)
            }
            VadEvent::Silence => {
                if self.pre_roll.len() >= PRE_ROLL_FRAMES {
                    self.pre_roll.pop_front();
                }
                self.pre_roll.push_back(frame.to_vec());
                (ev, None)
            }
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
        if is_ambient_noise_transcript(trimmed) {
            return Ok(VoiceTurnOutcome::Empty);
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

    /// Returns a cloneable [`VoiceSpeaker`] handle sharing this pipeline's
    /// barge-in latch so TTS playback can run concurrently with mic VAD.
    pub fn speaker(&self) -> VoiceSpeaker {
        VoiceSpeaker {
            tts: self.tts.clone(),
            barge_in_tx: self.barge_in_tx.clone(),
            barge_in_rx: self.barge_in_rx.clone(),
        }
    }

    /// Streams TTS for `text` straight into a `PcmPlaybackRing`, resampling
    /// each chunk from the TTS engine rate to the output device rate
    /// (`device_rate_hz`, e.g. `LiveSpeakerStream::output_sample_rate_hz()`) so
    /// speaker playback keeps natural pitch and speed. Flushes the ring
    /// immediately (`ring.clear()`) and reports `TtsError::Cancelled` the
    /// moment the barge-in latch flips.
    pub async fn speak_into_ring(
        &self,
        text: &str,
        ring: std::sync::Arc<crate::PcmPlaybackRing>,
        device_rate_hz: u32,
    ) -> Result<(), TtsError> {
        self.speaker()
            .speak_into_ring(text, ring, device_rate_hz)
            .await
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
    use crate::audio_io::VAD_FRAME_SAMPLES;

    #[test]
    fn wav_header_matches_pcm_length() {
        let pcm = vec![0i16, 1000, -1000, 500];
        let wav = encode_pcm16_wav(&pcm, 16_000);
        assert_eq!(wav.len(), 44 + pcm.len() * 2);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
    }

    #[tokio::test]
    async fn barge_in_receiver_flips_on_speech_start_and_resets_on_speak() {
        let mut config = VoiceEngineConfig::default();
        // Nothing listens on port 1, so synthesis fails fast; the latch reset
        // under test happens before any network I/O either way.
        config.tts.port = 1;
        config.tts.timeout_secs = 2;
        let mut pipeline = VoicePipeline::new(config);

        let rx = pipeline.barge_in_receiver();
        assert!(!*rx.borrow(), "barge-in latch starts idle");

        // Default VAD (min_speech_frames = 4) trips on the fourth consecutive
        // voiced frame, matching real 20 ms mic cadence.
        let loud = vec![8_000i16; VAD_FRAME_SAMPLES];
        for _ in 0..3 {
            let (ev, _) = pipeline.push_audio_frame(&loud);
            assert_eq!(ev, VadEvent::Silence);
        }
        let (ev4, _) = pipeline.push_audio_frame(&loud);
        assert_eq!(ev4, VadEvent::SpeechStart);
        assert!(
            *rx.borrow(),
            "SpeechStart must trip the shared barge-in latch"
        );

        // `speak_stream` resets the latch before synthesizing. Dropping the
        // audio receiver keeps the test deterministic regardless of any
        // responder on the port.
        let (tx, audio_rx) = mpsc::channel(1);
        drop(audio_rx);
        let _ = pipeline.speak_stream("hello", tx).await;
        assert!(
            !*rx.borrow(),
            "speak_stream must reset the barge-in latch for the next utterance"
        );
    }
}
