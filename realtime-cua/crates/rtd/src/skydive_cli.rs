// SPDX-License-Identifier: MIT

//! Thin-Body / Fat-Brain CLI entry configuration for CUA+ Open Skydive.
//!
//! Designed to be mounted from `rtd`'s clap parser as:
//! - `rtd brain --bind 127.0.0.1:9444 --qwen4-host 127.0.0.1 --qwen4-port 8000`
//! - `rtd body --brain-host <pc-ip> --brain-port 9444 --speed balanced`

use clap::{Args, Subcommand};

#[derive(Clone, Debug, Subcommand)]
pub enum SkydiveCommand {
    /// Run the PC/server brain: Qwen4-35B-A3B streaming planner + voice + WS server.
    Brain(BrainArgs),
    /// Run the thin desktop body (macOS or Windows): capture + input + overlay + WS client.
    Body(BodyArgs),
}

#[derive(Clone, Debug, Args)]
pub struct BrainArgs {
    #[arg(long, default_value = "0.0.0.0")]
    pub bind_host: String,
    #[arg(long, default_value_t = 9444)]
    pub bind_port: u16,
    #[arg(long, default_value = "127.0.0.1")]
    pub qwen4_host: String,
    #[arg(long, default_value_t = 8000)]
    pub qwen4_port: u16,
    #[arg(long, default_value = "qwen4-35b-a3b")]
    pub qwen4_model: String,
    #[arg(long, default_value_t = 8091)]
    pub asr_port: u16,
    #[arg(long, default_value_t = 8092)]
    pub tts_port: u16,
}

#[derive(Clone, Debug, Args)]
pub struct BodyArgs {
    #[arg(long, default_value = "127.0.0.1")]
    pub brain_host: String,
    #[arg(long, default_value_t = 9444)]
    pub brain_port: u16,
    /// Action execution profile: deliberate | balanced | fast
    #[arg(long, default_value = "balanced")]
    pub speed: String,
    /// Start in Guide Mode (draw annotations instead of clicking)
    #[arg(long, default_value_t = false)]
    pub guide_mode: bool,
    /// Max width for downscaled capture frames
    #[arg(long, default_value_t = 1280)]
    pub max_capture_width: u32,
    /// Enable live microphone & speaker audio I/O (requires `--features live-audio`)
    #[arg(long, default_value_t = false)]
    pub voice: bool,
    /// Cohere Transcribe 2 Nano ASR host
    #[arg(long, default_value = "127.0.0.1")]
    pub asr_host: String,
    /// Cohere Transcribe 2 Nano ASR port
    #[arg(long, default_value_t = 8091)]
    pub asr_port: u16,
    /// Kyutai Pocket TTS port
    #[arg(long, default_value_t = 8092)]
    pub tts_port: u16,
}

impl BrainArgs {
    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.bind_host, self.bind_port)
    }
}

impl BodyArgs {
    pub fn brain_ws_url(&self) -> String {
        format!("ws://{}:{}/ws", self.brain_host, self.brain_port)
    }
}
