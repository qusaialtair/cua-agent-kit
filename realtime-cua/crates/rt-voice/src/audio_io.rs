// SPDX-License-Identifier: MIT

//! Audio resampling, 20 ms frame chunking, barge-in playback ring buffer, and
//! optional `cpal` live microphone/speaker streams (`--features live-audio`).
//!
//! Keeping `cpal` behind the optional `live-audio` feature ensures headless
//! Linux CI runners (which lack ALSA dev headers) build cleanly by default
//! while macOS and Windows desktop builds enable full mic + speaker I/O.

use std::collections::VecDeque;
use std::sync::Mutex;
use thiserror::Error;

/// Target sample rate for `EnergyVad` and Cohere Transcribe 2 Nano ASR.
pub const TARGET_SAMPLE_RATE_HZ: u32 = 16_000;
/// 20 ms @ 16 kHz = 320 mono samples.
pub const VAD_FRAME_SAMPLES: usize = 320;

#[derive(Debug, Error)]
pub enum AudioIoError {
    #[error("no default audio input device available")]
    NoInputDevice,
    #[error("no default audio output device available")]
    NoOutputDevice,
    #[error("audio device configuration error: {0}")]
    DeviceConfig(String),
    #[error("audio stream error: {0}")]
    Stream(String),
}

/// Downmixes interleaved `f32` audio (`[-1.0, 1.0]`) to mono and linearly
/// resamples from `src_rate_hz` to 16 kHz `i16` PCM.
pub fn downsample_to_16khz_mono(input: &[f32], src_rate_hz: u32, channels: usize) -> Vec<i16> {
    if input.is_empty() || src_rate_hz == 0 || channels == 0 {
        return Vec::new();
    }
    let frames = input.len() / channels;
    if frames == 0 {
        return Vec::new();
    }

    // 1. Downmix interleaved channels to mono f32.
    let mut mono = Vec::with_capacity(frames);
    let inv_ch = 1.0 / channels as f32;
    for f in 0..frames {
        let base = f * channels;
        let mut sum = 0.0f32;
        for c in 0..channels {
            sum += input[base + c];
        }
        mono.push(sum * inv_ch);
    }

    // 2. Linear resample to 16 kHz.
    let ratio = f64::from(src_rate_hz) / f64::from(TARGET_SAMPLE_RATE_HZ);
    let out_len = ((frames as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let s0 = mono[idx.min(frames - 1)];
        let s1 = mono[(idx + 1).min(frames - 1)];
        let sample = (s0 + (s1 - s0) * frac).clamp(-1.0, 1.0);
        out.push((sample * 32767.0).round() as i16);
    }
    out
}

/// Accumulates 16 kHz mono `i16` samples and emits exact 320-sample (20 ms)
/// frames suitable for `VoicePipeline::push_audio_frame`.
#[derive(Default)]
pub struct FrameChunker {
    buf: Vec<i16>,
}

impl FrameChunker {
    pub fn push(&mut self, samples: &[i16]) -> Vec<Vec<i16>> {
        self.buf.extend_from_slice(samples);
        let mut frames = Vec::new();
        while self.buf.len() >= VAD_FRAME_SAMPLES {
            let chunk: Vec<i16> = self.buf.drain(..VAD_FRAME_SAMPLES).collect();
            frames.push(chunk);
        }
        frames
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

/// Thread-safe PCM playback ring drained by the audio output callback and
/// flushed immediately (<1 ms) when VAD detects user speech barge-in.
#[derive(Default)]
pub struct PcmPlaybackRing {
    samples: Mutex<VecDeque<i16>>,
}

impl PcmPlaybackRing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends little-endian signed 16-bit PCM bytes into the playback ring.
    pub fn push_pcm16_le_bytes(&self, bytes: &[u8]) {
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        for pair in bytes.chunks_exact(2) {
            guard.push_back(i16::from_le_bytes([pair[0], pair[1]]));
        }
    }

    /// Pops one sample normalized to `[-1.0, 1.0]` for `cpal` output callbacks.
    pub fn pop_f32(&self) -> f32 {
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .pop_front()
            .map(|s| f32::from(s) / 32768.0)
            .unwrap_or(0.0)
    }

    /// Immediately clears all queued TTS audio (used on speech barge-in).
    pub fn clear(&self) {
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    pub fn len(&self) -> usize {
        self.samples.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(feature = "live-audio")]
pub mod live {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::sync::{mpsc, watch};

    pub struct LiveMicStream {
        _stream: cpal::Stream,
    }

    pub struct LiveSpeakerStream {
        _stream: cpal::Stream,
    }

    /// Starts continuous default-microphone capture, resampling to 16 kHz mono
    /// 20 ms frames and dropping audio before VAD while `mic_muted` is true.
    pub fn start_live_mic(
        mic_muted: Arc<AtomicBool>,
        frame_tx: mpsc::Sender<Vec<i16>>,
    ) -> Result<LiveMicStream, AudioIoError> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or(AudioIoError::NoInputDevice)?;
        let config = device
            .default_input_config()
            .map_err(|e| AudioIoError::DeviceConfig(e.to_string()))?;
        let src_rate = config.sample_rate().0;
        let channels = usize::from(config.channels());
        let chunker = Arc::new(Mutex::new(FrameChunker::default()));

        let err_fn = |err| tracing::warn!(%err, "cpal mic stream error");
        let stream = device
            .build_input_stream(
                &config.into(),
                move |data: &[f32], _| {
                    if mic_muted.load(Ordering::Relaxed) {
                        return;
                    }
                    let pcm = downsample_to_16khz_mono(data, src_rate, channels);
                    let frames = chunker
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(&pcm);
                    for frame in frames {
                        let _ = frame_tx.try_send(frame);
                    }
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioIoError::Stream(e.to_string()))?;
        stream
            .play()
            .map_err(|e| AudioIoError::Stream(e.to_string()))?;
        Ok(LiveMicStream { _stream: stream })
    }

    /// Starts continuous default-speaker playback draining `ring`, flushing
    /// instantaneously whenever `barge_in_rx` signals `true`.
    pub fn start_live_speaker(
        ring: Arc<PcmPlaybackRing>,
        barge_in_rx: watch::Receiver<bool>,
    ) -> Result<LiveSpeakerStream, AudioIoError> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or(AudioIoError::NoOutputDevice)?;
        let config = device
            .default_output_config()
            .map_err(|e| AudioIoError::DeviceConfig(e.to_string()))?;
        let channels = usize::from(config.channels());

        let err_fn = |err| tracing::warn!(%err, "cpal speaker stream error");
        let stream = device
            .build_output_stream(
                &config.into(),
                move |out: &mut [f32], _| {
                    if *barge_in_rx.borrow() {
                        ring.clear();
                        out.fill(0.0);
                        return;
                    }
                    for frame in out.chunks_mut(channels) {
                        let s = ring.pop_f32();
                        frame.fill(s);
                    }
                },
                err_fn,
                None,
            )
            .map_err(|e| AudioIoError::Stream(e.to_string()))?;
        stream
            .play()
            .map_err(|e| AudioIoError::Stream(e.to_string()))?;
        Ok(LiveSpeakerStream { _stream: stream })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_48khz_stereo_to_16khz_mono_preserves_length_and_amplitude() {
        // 48 kHz * 20 ms = 960 stereo frames -> 1920 f32 samples -> 320 mono 16 kHz samples
        let stereo = vec![0.5f32; 960 * 2];
        let out = downsample_to_16khz_mono(&stereo, 48_000, 2);
        assert_eq!(out.len(), VAD_FRAME_SAMPLES);
        assert!((out[0] - 16_384).abs() <= 2);
    }

    #[test]
    fn frame_chunker_emits_exact_20ms_frames() {
        let mut chunker = FrameChunker::default();
        assert!(chunker.push(&vec![100i16; 200]).is_empty());
        let frames = chunker.push(&vec![200i16; 500]);
        assert_eq!(frames.len(), 2); // 700 / 320 = 2 frames, 60 remaining
        assert_eq!(frames[0].len(), VAD_FRAME_SAMPLES);
        assert_eq!(frames[1].len(), VAD_FRAME_SAMPLES);
    }

    #[test]
    fn playback_ring_flushes_immediately_on_barge_in() {
        let ring = PcmPlaybackRing::new();
        let bytes: Vec<u8> = [1000i16, -1000, 2000]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        ring.push_pcm16_le_bytes(&bytes);
        assert_eq!(ring.len(), 3);
        assert!(ring.pop_f32() > 0.0);
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.pop_f32(), 0.0);
    }
}
