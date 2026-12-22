// SPDX-License-Identifier: MIT

//! Thin-Body / Fat-Brain + Single-Command Local CLI configuration for CUA+ Open Skydive.
//!
//! Supported subcommands mounted in `rtd`:
//! - `rtd skydive` (single-command loopback: Brain + Body + HUD + Overlay)
//! - `rtd skydive-doctor` (hardware, local LLM, capture, hook, and HUD readiness check)
//! - `rtd brain --bind-host 0.0.0.0 --bind-port 9444 --qwen4-port 8080`
//! - `rtd body --brain-host <pc-ip> --brain-port 9444 --speed balanced`

use clap::{Args, Subcommand};

#[derive(Clone, Debug, Subcommand)]
pub enum SkydiveCommand {
    /// Run the PC/server brain: Qwen4-35B-A3B streaming planner + voice + WS server.
    Brain(BrainArgs),
    /// Run the thin desktop body (macOS or Windows): capture + input + overlay + HUD + WS client.
    Body(BodyArgs),
    /// Launch unified local Open Skydive (Brain + Body + HUD + Overlay on loopback).
    Skydive(SkydiveArgs),
    /// Open the Open Skydive Launcher & Control Center desktop app window.
    Launcher(LauncherArgs),
    /// Run live readiness checks against local Qwen4/Basalt, capture, hooks, HUD, and cua-driver.
    SkydiveDoctor(DoctorArgs),
}

#[derive(Clone, Debug, Args)]
pub struct BrainArgs {
    #[arg(long, default_value = "0.0.0.0")]
    pub bind_host: String,
    #[arg(long, default_value_t = 9444)]
    pub bind_port: u16,
    #[arg(long, default_value = "127.0.0.1")]
    pub qwen4_host: String,
    #[arg(long, default_value_t = 8080)]
    pub qwen4_port: u16,
    #[arg(long, default_value = "qwen4-35b-a3b-ud-q4_k_xl")]
    pub qwen4_model: String,
    #[arg(long, default_value_t = 8091)]
    pub asr_port: u16,
    #[arg(long, default_value_t = 8092)]
    pub tts_port: u16,
    /// Optional API key for remote OpenAI-compatible vision endpoints.
    #[arg(long)]
    pub api_key: Option<String>,
    /// Use HTTPS for the LLM endpoint.
    #[arg(long, default_value_t = false)]
    pub qwen4_tls: bool,
    /// Default reasoning effort (`none`, `low`, `high`).
    #[arg(long, default_value = "none")]
    pub reasoning_effort: String,
    /// Visual input mode for Qwen4 (`auto`, `video`, or `image`).
    /// `auto` uses single-frame `image_url` on turn 1 for minimum cold TTFA and
    /// switches to native `video_url` rolling micro-clips on multi-step & recovery turns.
    #[arg(long, default_value = "auto")]
    pub vision_mode: String,
    /// FPS for both the in-memory MP4 micro-clip mux and Qwen4's native `video_url`
    /// sampling hint (matching both ensures the newest frame is never subsampled out).
    #[arg(long, default_value_t = 2.0)]
    pub video_fps: f64,
    /// Apps where all mutating actions are denied by Tier-1 safety (repeatable).
    #[arg(long = "blocked-app")]
    pub blocked_apps: Vec<String>,
    /// Apps requiring explicit confirmation before mutating actions (repeatable).
    #[arg(long = "confirm-app")]
    pub confirm_apps: Vec<String>,
}

#[derive(Clone, Debug, Args)]
pub struct BodyArgs {
    #[arg(long, default_value = "127.0.0.1")]
    pub brain_host: String,
    #[arg(long, default_value_t = 9444)]
    pub brain_port: u16,
    /// Action execution profile: deliberate | balanced | fast
    #[arg(long, default_value = "fast")]
    pub speed: String,
    /// Start in Guide Mode (draw annotations instead of clicking)
    #[arg(long, default_value_t = false)]
    pub guide_mode: bool,
    /// Dry-run mode: animate virtual cursor & log actions without OS input injection
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
    /// Explicitly opt into executing `DesktopCommand::Shell` fast-path commands
    #[arg(long, default_value_t = false)]
    pub allow_shell: bool,
    /// Semantic browser fast-path backend (`auto`, `cua-driver`, `agent-browser`, `none`).
    #[arg(long, default_value = "auto")]
    pub browser_fast_path: String,
    /// Socket or Windows named pipe path for `cua-driver` when `--browser-fast-path cua-driver` is used.
    #[arg(long)]
    pub cua_driver_socket: Option<String>,
    /// Max width for downscaled capture frames
    #[arg(long, default_value_t = 960)]
    pub max_capture_width: u32,
    /// Optional initial goal sent automatically once the first frame is captured
    #[arg(long)]
    pub goal: Option<String>,
    /// Exit cleanly after the initial `--goal` reaches Done/Infeasible/Stop
    #[arg(long, default_value_t = false)]
    pub one_shot: bool,
    /// Maximum seconds to wait in `--one-shot` mode before timing out
    #[arg(long, default_value_t = 60)]
    pub timeout_secs: u64,
    /// Disable spawning the floating `rt-hud` pill
    #[arg(long, default_value_t = false)]
    pub no_hud: bool,
    /// Disable spawning the fullscreen click-through overlay window
    #[arg(long, default_value_t = false)]
    pub no_overlay: bool,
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
    /// Apps blocked by Tier-1 safety (repeatable)
    #[arg(long = "blocked-app")]
    pub blocked_apps: Vec<String>,
    /// Apps requiring confirmation by Tier-1 safety (repeatable)
    #[arg(long = "confirm-app")]
    pub confirm_apps: Vec<String>,
}

#[derive(Clone, Debug, Args)]
pub struct SkydiveArgs {
    #[arg(long, default_value = "127.0.0.1")]
    pub qwen4_host: String,
    #[arg(long, default_value_t = 8080)]
    pub qwen4_port: u16,
    #[arg(long, default_value = "qwen4-35b-a3b-ud-q4_k_xl")]
    pub qwen4_model: String,
    #[arg(long)]
    pub api_key: Option<String>,
    #[arg(long, default_value_t = false)]
    pub qwen4_tls: bool,
    #[arg(long, default_value = "none")]
    pub reasoning_effort: String,
    /// Visual input mode for Qwen4 (`auto`, `video`, or `image`).
    #[arg(long, default_value = "auto")]
    pub vision_mode: String,
    /// FPS for both the in-memory MP4 micro-clip mux and Qwen4's native `video_url`
    /// sampling hint (matching both ensures the newest frame is never subsampled out).
    #[arg(long, default_value_t = 2.0)]
    pub video_fps: f64,
    /// Action execution profile: deliberate | balanced | fast
    #[arg(long, default_value = "fast")]
    pub speed: String,
    /// Start in Guide Mode (draw click-through annotations instead of clicking)
    #[arg(long, default_value_t = false)]
    pub guide_mode: bool,
    /// Dry-run mode (no OS mouse/keyboard injection)
    #[arg(long, default_value_t = false)]
    pub dry_run: bool,
    /// Opt into Shell fast-path commands
    #[arg(long, default_value_t = false)]
    pub allow_shell: bool,
    /// Semantic browser fast-path backend (`auto`, `cua-driver`, `agent-browser`, `none`).
    #[arg(long, default_value = "auto")]
    pub browser_fast_path: String,
    /// Socket or Windows named pipe path for `cua-driver` when `--browser-fast-path cua-driver` is used.
    #[arg(long)]
    pub cua_driver_socket: Option<String>,
    #[arg(long, default_value_t = 960)]
    pub max_capture_width: u32,
    #[arg(long)]
    pub goal: Option<String>,
    #[arg(long, default_value_t = false)]
    pub one_shot: bool,
    #[arg(long, default_value_t = 60)]
    pub timeout_secs: u64,
    #[arg(long, default_value_t = false)]
    pub no_hud: bool,
    #[arg(long, default_value_t = false)]
    pub no_overlay: bool,
    #[arg(long, default_value_t = false)]
    pub voice: bool,
    #[arg(long, default_value = "127.0.0.1")]
    pub asr_host: String,
    #[arg(long, default_value_t = 8091)]
    pub asr_port: u16,
    #[arg(long, default_value_t = 8092)]
    pub tts_port: u16,
    #[arg(long = "blocked-app")]
    pub blocked_apps: Vec<String>,
    #[arg(long = "confirm-app")]
    pub confirm_apps: Vec<String>,
}

#[derive(Clone, Debug, Args)]
pub struct DoctorArgs {
    #[arg(long, default_value = "127.0.0.1")]
    pub qwen4_host: String,
    #[arg(long, default_value_t = 8080)]
    pub qwen4_port: u16,
    #[arg(long, default_value = "127.0.0.1")]
    pub asr_host: String,
    #[arg(long, default_value_t = 8091)]
    pub asr_port: u16,
    #[arg(long, default_value_t = 8092)]
    pub tts_port: u16,
    /// Optional `cua-driver` socket or named pipe path to probe.
    #[arg(long)]
    pub cua_driver_socket: Option<String>,
    /// Output machine-readable JSON instead of a human table.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Clone, Debug, Args)]
pub struct LauncherArgs {
    /// Localhost port for the Open Skydive Launcher UI & live SSE control API.
    #[arg(long, default_value_t = 9445)]
    pub port: u16,
    /// Serve the Launcher API without automatically opening an app window.
    #[arg(long, default_value_t = false)]
    pub no_browser: bool,
    /// Do not automatically start the floating Skydive pill & engine on Launcher boot.
    #[arg(long, default_value_t = false)]
    pub no_autostart: bool,
    #[arg(long, default_value = "127.0.0.1")]
    pub qwen4_host: String,
    #[arg(long, default_value_t = 8080)]
    pub qwen4_port: u16,
    #[arg(long, default_value = "qwen4-35b-a3b-ud-q4_k_xl")]
    pub qwen4_model: String,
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
