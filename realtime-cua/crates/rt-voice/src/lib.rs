// SPDX-License-Identifier: MIT

//! Zero-GPU-VRAM local voice pipeline for CUA+ Open Skydive.
//!
//! Default CPU-friendly stack (keeping 100% of RTX 5080 VRAM for Qwen4-35B-A3B):
//! - **ASR**: `Cohere Transcribe 2 Nano` (450M, Apache-2.0, 5.22% English WER,
//!   14 languages incl. Arabic/English auto-detect, word timestamps, zero
//!   silence hallucinations). Optional Arabic/code-switching upgrade:
//!   `cohere-transcribe-arabic-07-2026` (2B).
//! - **TTS**: `Kyutai Pocket TTS` (~100M, CPU ~200 ms TTFA) default, with
//!   `Chatterbox-Nano` (~110M, voice cloning) and `Qwen3-TTS-0.6B` (~97 ms TTFA)
//!   selectable via `TtsBackend`.

pub mod asr_client;
pub mod audio_io;
pub mod pipeline;
pub mod reflex;
pub mod tts_client;
pub mod vad;

pub use asr_client::{AsrClient, AsrConfig, AsrModelProfile, AsrTranscript, WordTimestamp};
pub use audio_io::{
    downsample_to_16khz_mono, normalized_rms_level, upsample_mono_to_rate, AudioIoError,
    FrameChunker, PcmPlaybackRing, TARGET_SAMPLE_RATE_HZ, VAD_FRAME_SAMPLES,
};
pub use pipeline::{encode_pcm16_wav, VoicePipeline, VoiceSpeaker, VoiceTurnOutcome};
pub use reflex::{infer_guide_intent, is_ambient_noise_transcript, route_reflex, ReflexCommand};
pub use tts_client::{TtsBackend, TtsClient, TtsConfig};
pub use vad::{EnergyVad, VadConfig, VadEvent};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VoiceEngineConfig {
    pub asr: AsrConfig,
    pub tts: TtsConfig,
    pub vad: VadConfig,
}
