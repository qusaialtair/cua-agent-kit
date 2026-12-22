// SPDX-License-Identifier: MIT

//! Lightweight adaptive energy-based VAD with noise-floor tracking, hangover
//! smoothing, minimum voiced-duration filtering, and barge-in signaling.

use serde::{Deserialize, Serialize};

fn default_noise_floor_multiplier() -> f32 {
    2.8
}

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
            // Calibrated for desktop open mics: rejects room hum, fan noise,
            // and keyboard clicks while still catching natural conversational speech.
            speech_rms_threshold: 0.032,
            hangover_frames: 18,
            min_speech_frames: 5,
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
    voiced_frames_in_utterance: u32,
    noise_floor_rms: f32,
    noise_floor_multiplier: f32,
}

impl EnergyVad {
    pub fn new(config: VadConfig) -> Self {
        Self {
            config,
            speaking: false,
            active_run: 0,
            silence_run: 0,
            voiced_frames_in_utterance: 0,
            noise_floor_rms: 0.0,
            noise_floor_multiplier: default_noise_floor_multiplier(),
        }
    }

    pub fn push_frame(&mut self, pcm_i16: &[i16]) -> VadEvent {
        let rms = frame_rms(pcm_i16);
        let adaptive_threshold = self
            .config
            .speech_rms_threshold
            .max(self.noise_floor_rms * self.noise_floor_multiplier);
        let voiced = rms >= adaptive_threshold;

        if !self.speaking && !voiced {
            // Smoothly track ambient room noise floor when idle.
            if self.noise_floor_rms == 0.0 {
                self.noise_floor_rms = rms;
            } else {
                self.noise_floor_rms = self.noise_floor_rms * 0.96 + rms * 0.04;
            }
        }

        if voiced {
            self.silence_run = 0;
            self.active_run += 1;
            if !self.speaking && self.active_run >= self.config.min_speech_frames {
                self.speaking = true;
                self.voiced_frames_in_utterance = self.active_run;
                return VadEvent::SpeechStart;
            }
            if self.speaking {
                self.voiced_frames_in_utterance += 1;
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

    pub fn last_utterance_voiced_frames(&self) -> u32 {
        self.voiced_frames_in_utterance
    }

    pub fn noise_floor_rms(&self) -> f32 {
        self.noise_floor_rms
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
