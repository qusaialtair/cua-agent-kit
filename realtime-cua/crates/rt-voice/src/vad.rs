// SPDX-License-Identifier: MIT

//! Lightweight energy-based VAD with hangover smoothing and barge-in signaling.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VadConfig {
    pub sample_rate_hz: u32,
    pub speech_rms_threshold: f32,
    pub hangover_frames: u32,
    pub min_speech_frames: u32,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: 16_000,
            speech_rms_threshold: 0.015,
            hangover_frames: 15,
            min_speech_frames: 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VadEvent {
    Silence,
    SpeechStart,
    SpeechContinue,
    SpeechEnd,
}

pub struct EnergyVad {
    config: VadConfig,
    speaking: bool,
    active_run: u32,
    silence_run: u32,
}

impl EnergyVad {
    pub fn new(config: VadConfig) -> Self {
        Self {
            config,
            speaking: false,
            active_run: 0,
            silence_run: 0,
        }
    }

    pub fn push_frame(&mut self, pcm_i16: &[i16]) -> VadEvent {
        let rms = frame_rms(pcm_i16);
        let voiced = rms >= self.config.speech_rms_threshold;

        if voiced {
            self.silence_run = 0;
            self.active_run += 1;
            if !self.speaking && self.active_run >= self.config.min_speech_frames {
                self.speaking = true;
                return VadEvent::SpeechStart;
            }
            if self.speaking {
                return VadEvent::SpeechContinue;
            }
            return VadEvent::Silence;
        }

        self.active_run = 0;
        if self.speaking {
            self.silence_run += 1;
            if self.silence_run >= self.config.hangover_frames {
                self.speaking = false;
                self.silence_run = 0;
                return VadEvent::SpeechEnd;
            }
            return VadEvent::SpeechContinue;
        }
        VadEvent::Silence
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking
    }
}

pub fn frame_rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|s| {
            let n = (*s as f64) / (i16::MAX as f64);
            n * n
        })
        .sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_detects_speech_start_and_end() {
        let mut vad = EnergyVad::new(VadConfig {
            sample_rate_hz: 16_000,
            speech_rms_threshold: 0.05,
            hangover_frames: 2,
            min_speech_frames: 2,
        });
        let quiet = vec![0i16; 320];
        let loud = vec![8000i16; 320];

        assert_eq!(vad.push_frame(&quiet), VadEvent::Silence);
        assert_eq!(vad.push_frame(&loud), VadEvent::Silence);
        assert_eq!(vad.push_frame(&loud), VadEvent::SpeechStart);
        assert_eq!(vad.push_frame(&quiet), VadEvent::SpeechContinue);
        assert_eq!(vad.push_frame(&quiet), VadEvent::SpeechEnd);
    }
}
