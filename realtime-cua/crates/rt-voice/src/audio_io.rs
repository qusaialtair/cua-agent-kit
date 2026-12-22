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

/// Computes the RMS amplitude of a 16-bit PCM frame normalized to `[0.0, 1.0]`
/// with speech-friendly gain (`(rms * 4.0).clamp(0.0, 1.0)`), returning `0.0`
/// on empty slices. Used by `rt-hud` to animate the 5-bar waveform smoothly.
pub fn normalized_rms_level(frame: &[i16]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = frame
        .iter()
        .map(|&s| {
            let n = f64::from(s) / f64::from(i16::MAX);
            n * n
        })
        .sum();
    let rms = (sum_sq / (frame.len() as f64)).sqrt();
    (rms * 4.0).clamp(0.0, 1.0) as f32
}

/// Linearly resamples mono 16-bit PCM (e.g. 24 kHz Pocket TTS / Kokoro output)
/// to `dst_rate_hz` (typically the 48 kHz WASAPI/CoreAudio device rate), so
/// speaker playback never sounds chipmunked or slowed down when the device
/// rate differs from the TTS engine rate.
pub fn upsample_mono_to_rate(samples: &[i16], src_rate_hz: u32, dst_rate_hz: u32) -> Vec<i16> {
    if samples.is_empty() || src_rate_hz == 0 || dst_rate_hz == 0 {
        return Vec::new();
    }
    if src_rate_hz == dst_rate_hz {
        return samples.to_vec();
    }
    let frames = samples.len();
    let ratio = f64::from(src_rate_hz) / f64::from(dst_rate_hz);
    let out_len = ((frames as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = i as f64 * ratio;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let s0 = f32::from(samples[idx.min(frames - 1)]);
        let s1 = f32::from(samples[(idx + 1).min(frames - 1)]);
        let sample = s0 + (s1 - s0) * frac;
        out.push(sample.clamp(-32768.0, 32767.0).round() as i16);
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

    /// Appends little-endian signed 16-bit PCM bytes after linearly
    /// resampling from `src_rate_hz` (TTS engine rate, e.g. 24 kHz) to
    /// `dst_rate_hz` (output device rate, e.g. 48 kHz), so `cpal` speaker
    /// streams always play at natural pitch and speed.
    pub fn push_pcm16_resampled(&self, bytes: &[u8], src_rate_hz: u32, dst_rate_hz: u32) {
        let mono: Vec<i16> = bytes
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let resampled = upsample_mono_to_rate(&mono, src_rate_hz, dst_rate_hz);
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        guard.extend(resampled);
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
        stop_tx: Option<std::sync::mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for LiveMicStream {
        fn drop(&mut self) {
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    pub struct LiveSpeakerStream {
        stop_tx: Option<std::sync::mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
        sample_rate_hz: u32,
    }

    impl Drop for LiveSpeakerStream {
        fn drop(&mut self) {
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl LiveSpeakerStream {
        /// Device sample rate (Hz) this stream renders at — the rate TTS PCM
        /// must be resampled to (via `PcmPlaybackRing::push_pcm16_resampled`)
        /// before entering the playback ring, so speech keeps natural pitch
        /// and speed on any output device.
        pub fn output_sample_rate_hz(&self) -> u32 {
            self.sample_rate_hz
        }
    }

    /// Downmix/resamples one captured callback buffer to 16 kHz mono 20 ms
    /// frames and forwards them to VAD. Shared by every supported sample
    /// format arm so mic handling stays identical across devices.
    fn emit_mic_frames(
        mono_f32: &[f32],
        src_rate: u32,
        channels: usize,
        chunker: &Arc<Mutex<FrameChunker>>,
        frame_tx: &mpsc::Sender<Vec<i16>>,
    ) {
        let pcm = downsample_to_16khz_mono(mono_f32, src_rate, channels);
        let frames = chunker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(&pcm);
        for frame in frames {
            let _ = frame_tx.try_send(frame);
        }
    }

    /// Starts continuous default-microphone capture, resampling to 16 kHz mono
    /// 20 ms frames and dropping audio before VAD while `mic_muted` is true.
    ///
    /// Owns the `!Send` `cpal::Stream` on a dedicated OS thread so
    /// `LiveMicStream` itself is `Send` and safe to hold inside `tokio::spawn`
    /// tasks across WASAPI (Windows), CoreAudio (macOS), and ALSA (Linux).
    pub fn start_live_mic(
        mic_muted: Arc<AtomicBool>,
        frame_tx: mpsc::Sender<Vec<i16>>,
    ) -> Result<LiveMicStream, AudioIoError> {
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), AudioIoError>>(1);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("rt-voice-mic".to_owned())
            .spawn(move || {
                let open = || -> Result<cpal::Stream, AudioIoError> {
                    let host = cpal::default_host();
                    let device = host
                        .default_input_device()
                        .ok_or(AudioIoError::NoInputDevice)?;
                    let config = device
                        .default_input_config()
                        .map_err(|e| AudioIoError::DeviceConfig(e.to_string()))?;
                    let src_rate = config.sample_rate().0;
                    let channels = usize::from(config.channels());
                    let stream_config = config.config();
                    let chunker = Arc::new(Mutex::new(FrameChunker::default()));

                    let err_fn = |err| tracing::warn!(%err, "cpal mic stream error");
                    // WASAPI/CoreAudio hand the callback the device's native sample format
                    // without automatic conversion, so build the stream matching
                    // `config.sample_format()` and normalize to f32 inside the callback.
                    // Unsupported formats fall back to a clean error — never a panic.
                    let stream = match config.sample_format() {
                        cpal::SampleFormat::F32 => device.build_input_stream(
                            &stream_config,
                            move |data: &[f32], _| {
                                if mic_muted.load(Ordering::Relaxed) {
                                    return;
                                }
                                emit_mic_frames(data, src_rate, channels, &chunker, &frame_tx);
                            },
                            err_fn,
                            None,
                        ),
                        cpal::SampleFormat::I16 => device.build_input_stream(
                            &stream_config,
                            move |data: &[i16], _| {
                                if mic_muted.load(Ordering::Relaxed) {
                                    return;
                                }
                                let converted: Vec<f32> =
                                    data.iter().map(|&s| f32::from(s) / 32768.0).collect();
                                emit_mic_frames(&converted, src_rate, channels, &chunker, &frame_tx);
                            },
                            err_fn,
                            None,
                        ),
                        cpal::SampleFormat::U16 => device.build_input_stream(
                            &stream_config,
                            move |data: &[u16], _| {
                                if mic_muted.load(Ordering::Relaxed) {
                                    return;
                                }
                                let converted: Vec<f32> = data
                                    .iter()
                                    .map(|&s| (f32::from(s) - 32768.0) / 32768.0)
                                    .collect();
                                emit_mic_frames(&converted, src_rate, channels, &chunker, &frame_tx);
                            },
                            err_fn,
                            None,
                        ),
                        other => {
                            return Err(AudioIoError::DeviceConfig(format!(
                                "unsupported default microphone sample format: {other:?}"
                            )))
                        }
                    }
                    .map_err(|e| AudioIoError::Stream(e.to_string()))?;
                    stream
                        .play()
                        .map_err(|e| AudioIoError::Stream(e.to_string()))?;
                    Ok(stream)
                };

                match open() {
                    Ok(stream) => {
                        let _ = init_tx.send(Ok(()));
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| AudioIoError::Stream(format!("failed to spawn mic thread: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(LiveMicStream {
                stop_tx: Some(stop_tx),
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(AudioIoError::Stream(
                    "mic thread exited before initializing stream".to_owned(),
                ))
            }
        }
    }

    /// Starts continuous default-speaker playback draining `ring`, flushing
    /// instantaneously whenever `barge_in_rx` signals `true`.
    ///
    /// Owns the `!Send` `cpal::Stream` on a dedicated OS thread so
    /// `LiveSpeakerStream` itself is `Send` and safe to hold inside `tokio::spawn`.
    pub fn start_live_speaker(
        ring: Arc<PcmPlaybackRing>,
        barge_in_rx: watch::Receiver<bool>,
    ) -> Result<LiveSpeakerStream, AudioIoError> {
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<u32, AudioIoError>>(1);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("rt-voice-speaker".to_owned())
            .spawn(move || {
                let open = || -> Result<(cpal::Stream, u32), AudioIoError> {
                    let host = cpal::default_host();
                    let device = host
                        .default_output_device()
                        .ok_or(AudioIoError::NoOutputDevice)?;
                    let config = device
                        .default_output_config()
                        .map_err(|e| AudioIoError::DeviceConfig(e.to_string()))?;
                    let channels = usize::from(config.channels());
                    let sample_rate_hz = config.sample_rate().0;
                    let stream_config = config.config();

                    let err_fn = |err| tracing::warn!(%err, "cpal speaker stream error");
                    // Same native-format handling as the mic stream: match the device's
                    // `sample_format()` and convert the ring's normalized f32 samples to
                    // the device format inside the callback. Unsupported formats fall back
                    // to a clean error — never a panic.
                    let stream = match config.sample_format() {
                        cpal::SampleFormat::F32 => device.build_output_stream(
                            &stream_config,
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
                        ),
                        cpal::SampleFormat::I16 => device.build_output_stream(
                            &stream_config,
                            move |out: &mut [i16], _| {
                                if *barge_in_rx.borrow() {
                                    ring.clear();
                                    out.fill(0i16);
                                    return;
                                }
                                for frame in out.chunks_mut(channels) {
                                    let s = ring.pop_f32();
                                    frame.fill((s * 32767.0).round() as i16);
                                }
                            },
                            err_fn,
                            None,
                        ),
                        cpal::SampleFormat::U16 => device.build_output_stream(
                            &stream_config,
                            move |out: &mut [u16], _| {
                                if *barge_in_rx.borrow() {
                                    ring.clear();
                                    out.fill(0u16);
                                    return;
                                }
                                for frame in out.chunks_mut(channels) {
                                    let s = ring.pop_f32();
                                    frame.fill(((s * 32767.0).round() as i32 + 32768) as u16);
                                }
                            },
                            err_fn,
                            None,
                        ),
                        other => {
                            return Err(AudioIoError::DeviceConfig(format!(
                                "unsupported default speaker sample format: {other:?}"
                            )))
                        }
                    }
                    .map_err(|e| AudioIoError::Stream(e.to_string()))?;
                    stream
                        .play()
                        .map_err(|e| AudioIoError::Stream(e.to_string()))?;
                    Ok((stream, sample_rate_hz))
                };

                match open() {
                    Ok((stream, sample_rate_hz)) => {
                        let _ = init_tx.send(Ok(sample_rate_hz));
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| AudioIoError::Stream(format!("failed to spawn speaker thread: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(sample_rate_hz)) => Ok(LiveSpeakerStream {
                stop_tx: Some(stop_tx),
                thread: Some(thread),
                sample_rate_hz,
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(AudioIoError::Stream(
                    "speaker thread exited before initializing stream".to_owned(),
                ))
            }
        }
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

    #[test]
    fn normalized_rms_level_scales_silence_and_speech() {
        // Empty frames and digital silence meter at exactly 0.0.
        assert_eq!(normalized_rms_level(&[]), 0.0);
        assert_eq!(normalized_rms_level(&vec![0i16; VAD_FRAME_SAMPLES]), 0.0);

        // Speech-friendly gain: quiet speech stays in (0.0, 1.0), loud speech
        // meters higher, and full-scale input saturates at 1.0.
        let quiet: Vec<i16> = (0..VAD_FRAME_SAMPLES)
            .map(|i| ((i as f32 * 0.15).sin() * 1_500.0) as i16)
            .collect();
        let loud: Vec<i16> = (0..VAD_FRAME_SAMPLES)
            .map(|i| ((i as f32 * 0.15).sin() * 8_000.0) as i16)
            .collect();
        let q = normalized_rms_level(&quiet);
        let l = normalized_rms_level(&loud);
        assert!(q > 0.0 && q < 1.0, "quiet level {q} out of (0, 1)");
        assert!(l > q, "loud level {l} must exceed quiet level {q}");
        assert!(l <= 1.0);
        assert_eq!(
            normalized_rms_level(&vec![i16::MAX; VAD_FRAME_SAMPLES]),
            1.0
        );
    }

    #[test]
    fn upsample_24khz_to_48khz_doubles_sample_count_smoothly() {
        // 10 ms monotonically rising ramp at 24 kHz -> exactly 2x samples.
        let src: Vec<i16> = (0..240).map(|i| (i * 40) as i16).collect();
        let out = upsample_mono_to_rate(&src, 24_000, 48_000);
        assert_eq!(out.len(), src.len() * 2);

        // Linear interpolation lands exactly on the original samples at even
        // positions (frac == 0), so pitch/speed are preserved.
        for (i, &s) in src.iter().enumerate() {
            assert_eq!(out[i * 2], s, "original sample {i} not preserved");
        }
        // Inserted midpoints stay between their neighbors -> smooth waveform,
        // no chipmunk/stutter artifacts.
        for i in 0..src.len() - 1 {
            let lo = src[i].min(src[i + 1]);
            let hi = src[i].max(src[i + 1]);
            let mid = out[i * 2 + 1];
            assert!(mid >= lo && mid <= hi, "midpoint {mid} outside [{lo}, {hi}]");
        }

        // Identity rates pass through, downsampling halves, degenerate input
        // yields an empty buffer instead of panicking.
        assert_eq!(upsample_mono_to_rate(&src, 24_000, 24_000), src);
        assert_eq!(upsample_mono_to_rate(&src, 48_000, 24_000).len(), 120);
        assert!(upsample_mono_to_rate(&[], 24_000, 48_000).is_empty());
        assert!(upsample_mono_to_rate(&src, 0, 48_000).is_empty());
    }

    #[test]
    fn playback_ring_push_pcm16_resampled_matches_device_rate() {
        let ring = PcmPlaybackRing::new();
        let bytes: Vec<u8> = [1000i16, -1000, 2000]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();

        // 24 kHz TTS PCM -> 48 kHz device: 3 samples become 6.
        ring.push_pcm16_resampled(&bytes, 24_000, 48_000);
        assert_eq!(ring.len(), 6);
        assert!(ring.pop_f32() > 0.0);
        ring.clear();

        // Odd trailing byte is ignored, consistent with push_pcm16_le_bytes.
        ring.push_pcm16_resampled(&[0u8; 3], 24_000, 48_000);
        assert_eq!(ring.len(), 2);
        ring.clear();

        // Matching rates pass samples through untouched.
        ring.push_pcm16_resampled(&bytes, 24_000, 24_000);
        assert_eq!(ring.len(), 3);
        ring.clear();
        assert!(ring.is_empty());
    }
}
