// SPDX-License-Identifier: MIT

mod active_window;
mod launcher;
mod skydive_cli;
mod skydive_runner;

use anyhow::Context;
use base64::Engine;
use clap::{Parser, Subcommand, ValueEnum};
use rt_bench::latency_stats;
use rt_capture::{
    crop_frame, encode_frame_jpeg, prepare_window_server, recognize_text, scale_frame_nearest,
    start_window_stream, CaptureConfig,
};
use rt_core::{
    build_decision_options_with_controls, extract_text_to_type, find_semantic_click_match,
    instruction_requests_enter, largest_frame_change_region, material_frame_change,
    parse_compiled_plan_lines, parse_explicit_plan, parse_planned_action, ActionUpdateOp,
    DecisionOptionKind, ExplicitPlanStep, ObservationRing, PixelRect, PlannedAction,
};
use rt_driver::{frontmost_window, CuaDriverClient};
use rt_executor::{ActionExecutor, ClickDelivery, ExecutionStatus};
use rt_input::{
    start_input_monitor, start_input_monitor_with_state, BackgroundClickProfile, InputMonitorState,
    BACKGROUND_CLICK_FAST, BACKGROUND_CLICK_RELIABLE, BACKGROUND_CLICK_TRACEABLE,
    BACKGROUND_CLICK_TURBO,
};
use rt_model::{
    DecisionClient, LlamaCppPlanner, LlamaDecisionClient, OllamaDecisionClient, OllamaPlanCompiler,
    OllamaPlanner, Planner, PlannerError, PlannerOutput,
};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;

#[cfg(target_os = "windows")]
const DEFAULT_DRIVER_SOCKET: &str = r"\\.\pipe\cua-driver";
#[cfg(not(target_os = "windows"))]
const DEFAULT_DRIVER_SOCKET: &str = "~/Library/Caches/cua-driver-local/cua-driver-local.sock";

#[derive(Parser)]
#[command(name = "rtd", about = "Realtime CUA / Open Skydive desktop runtime")]
struct Cli {
    /// cua-driver daemon socket or Windows named pipe
    #[arg(long, default_value = DEFAULT_DRIVER_SOCKET)]
    socket: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum PlannerBackend {
    /// Ollama's /api/chat endpoint. Easy, but qwen3-vl currently pays a 1024-image-token minimum.
    Ollama,
    /// Local OpenAI-compatible llama.cpp server with an explicit image-token budget.
    Llama,
}

impl Default for PlannerBackend {
    fn default() -> Self {
        Self::Llama
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum DecisionBackend {
    /// Ollama /api/generate. Convenient, but qwen3.5 currently runs through MLX
    /// and does not reuse changing-prefix decision state efficiently.
    Ollama,
    /// Text-only llama.cpp /completion backend with native KV prefix reuse.
    Llama,
}

impl Default for DecisionBackend {
    fn default() -> Self {
        Self::Llama
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum PerceptionMode {
    Auto,
    Accessibility,
    Vision,
}

impl Default for PerceptionMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum DecisionPlannerMode {
    /// Use the one-token accessibility decision planner before visual grounding.
    Auto,
    /// Disable the decision planner and go straight to the legacy vision planner fallback.
    Off,
}

impl Default for DecisionPlannerMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ClickDeliveryArg {
    DriverBackground,
    DirectForeground,
    DirectBackground,
}

impl From<ClickDeliveryArg> for ClickDelivery {
    fn from(value: ClickDeliveryArg) -> Self {
        match value {
            ClickDeliveryArg::DriverBackground => Self::DriverBackground,
            ClickDeliveryArg::DirectForeground => Self::DirectForeground,
            ClickDeliveryArg::DirectBackground => Self::DirectBackground,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum InputProbeMode {
    Background,
    Foreground,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum InputProfile {
    /// Compatibility-oriented background priming and 20 ms click dwell.
    Reliable,
    /// Reference-style move/down/up background click with shorter settle/dwell.
    Fast,
    /// Experimental zero-settle/zero-dwell lane; validate per application before use.
    Turbo,
    /// Slower, easier-to-observe input timing for debugging and demonstrations.
    Traceable,
}

#[derive(Clone, Copy, Debug)]
struct RealtimeControlProfile {
    background_click: BackgroundClickProfile,
    cursor_glide_ms: u64,
    cursor_dwell_ms: u64,
}

fn background_click_profile(
    profile: InputProfile,
    settle_ms: Option<u64>,
    dwell_ms: Option<u64>,
) -> BackgroundClickProfile {
    let mut resolved = match profile {
        InputProfile::Reliable => BACKGROUND_CLICK_RELIABLE,
        InputProfile::Fast => BACKGROUND_CLICK_FAST,
        InputProfile::Turbo => BACKGROUND_CLICK_TURBO,
        InputProfile::Traceable => BACKGROUND_CLICK_TRACEABLE,
    };
    if let Some(settle_ms) = settle_ms {
        resolved.settle_ms = settle_ms;
    }
    if let Some(dwell_ms) = dwell_ms {
        resolved.dwell_ms = dwell_ms;
    }
    resolved
}

fn realtime_control_profile(
    profile: InputProfile,
    settle_ms: Option<u64>,
    dwell_ms: Option<u64>,
    cursor_glide_ms: Option<u64>,
    cursor_dwell_ms: Option<u64>,
) -> RealtimeControlProfile {
    let (default_glide, default_dwell) = match profile {
        InputProfile::Reliable => (10, 0),
        InputProfile::Fast | InputProfile::Turbo => (0, 0),
        InputProfile::Traceable => (120, 20),
    };
    RealtimeControlProfile {
        background_click: background_click_profile(profile, settle_ms, dwell_ms),
        cursor_glide_ms: cursor_glide_ms.unwrap_or(default_glide),
        cursor_dwell_ms: cursor_dwell_ms.unwrap_or(default_dwell),
    }
}

#[derive(Subcommand)]
enum Command {
    /// Check daemon connectivity and list a small capability summary.
    Doctor,
    /// List on-screen windows visible to cua-driver.
    Windows {
        /// Filter by application name
        #[arg(long)]
        app: Option<String>,
    },
    /// Probe continuous capture without writing frames to disk.
    CaptureProbe {
        /// Filter by application name
        #[arg(long)]
        app: Option<String>,
        /// Exact window ID from `rtd windows`
        #[arg(long)]
        window_id: Option<u32>,
        /// Probe duration in seconds
        #[arg(long, default_value_t = 3)]
        seconds: u64,
    },
    /// Probe native on-device OCR over a captured window.
    OcrProbe {
        /// Filter by application name
        #[arg(long)]
        app: Option<String>,
        /// Exact window ID from `rtd windows`
        #[arg(long)]
        window_id: Option<u32>,
        /// Probe duration in seconds
        #[arg(long, default_value_t = 2)]
        seconds: u64,
    },
    /// Measure a persistent OCR reaction loop against a self-cycling target fixture.
    OcrReactProbe {
        /// Text-target instruction used by the OCR matcher
        #[arg(long, default_value = "Click the red TARGET button once.")]
        instruction: String,
        /// Application exact name
        #[arg(long)]
        app: String,
        /// Exact window id
        #[arg(long)]
        window_id: u32,
        /// Number of clicked appearances to measure
        #[arg(long, default_value_t = 8)]
        iterations: usize,
        /// Maximum probe duration in seconds
        #[arg(long, default_value_t = 30)]
        timeout_seconds: u64,
        /// Maximum capture output width in pixels
        #[arg(long, default_value_t = 1024)]
        capture_width: u32,
        /// Maximum capture frame rate
        #[arg(long, default_value_t = 30)]
        capture_fps: u32,
        /// Click delivery lane
        #[arg(long, value_enum, default_value_t = ClickDeliveryArg::DirectBackground)]
        click_delivery: ClickDeliveryArg,
        /// Input timing/choreography profile
        #[arg(long, value_enum, default_value_t = InputProfile::Reliable)]
        input_profile: InputProfile,
        /// Override pointer-settle delay before background mouse-down
        #[arg(long)]
        input_settle_ms: Option<u64>,
        /// Override background click dwell
        #[arg(long)]
        input_dwell_ms: Option<u64>,
        /// Development override: run even if the input tap is unavailable
        #[arg(long, default_value_t = false)]
        allow_no_input_monitor: bool,
        /// Write structured probe telemetry as JSON Lines
        #[arg(long)]
        telemetry_jsonl: Option<PathBuf>,
    },
    /// Probe passive physical-input and double-Esc detection.
    InputMonitorProbe {
        /// Probe duration in seconds
        #[arg(long, default_value_t = 5)]
        seconds: u64,
    },
    /// Probe direct low-latency input injection against a controlled target.
    InputProbe {
        /// Application exact name
        #[arg(long)]
        app: String,
        /// Exact window id
        #[arg(long)]
        window_id: u32,
        /// Normalized x coordinate in the captured window, 0..1
        #[arg(long)]
        x: f64,
        /// Normalized y coordinate in the captured window, 0..1
        #[arg(long)]
        y: f64,
        /// Input delivery mode
        #[arg(long, value_enum, default_value_t = InputProbeMode::Background)]
        mode: InputProbeMode,
        /// Background input timing/choreography profile
        #[arg(long, value_enum, default_value_t = InputProfile::Reliable)]
        input_profile: InputProfile,
        /// Override pointer-settle delay before background mouse-down
        #[arg(long)]
        input_settle_ms: Option<u64>,
        /// Override background click dwell
        #[arg(long)]
        input_dwell_ms: Option<u64>,
    },
    /// Run a bounded local-model Act-mode loop against one window.
    Run {
        /// User instruction for the planner
        instruction: String,
        /// Filter by application name; strongly recommended when the terminal is frontmost
        #[arg(long)]
        app: Option<String>,
        /// Exact window ID from `rtd windows`
        #[arg(long)]
        window_id: Option<u32>,
        /// Ollama model name / local model label
        #[arg(long, default_value = "qwen3-vl:2b-instruct")]
        model: String,
        /// Planner backend implementation for the visual grounding fallback
        #[arg(long, value_enum, default_value_t = PlannerBackend::Llama)]
        planner_backend: PlannerBackend,
        /// Structured one-token decision planner mode
        #[arg(long, value_enum, default_value_t = DecisionPlannerMode::Auto)]
        decision_planner: DecisionPlannerMode,
        /// Ollama text decision model used for first-token action scoring
        #[arg(long, default_value = "qwen3.5:0.8b")]
        decision_model: String,
        /// Decision-model inference backend
        #[arg(long, value_enum, default_value_t = DecisionBackend::Llama)]
        decision_backend: DecisionBackend,
        /// Text-only llama.cpp decision-server base URL
        #[arg(long, default_value = "http://127.0.0.1:11502")]
        decision_llama_url: String,
        /// GGUF model path for the text decision server; defaults to the cached Qwen3-0.6B model when present
        #[arg(long)]
        decision_model_path: Option<PathBuf>,
        /// Minimum uncalibrated decision probability required before accepting a direct action
        #[arg(long, default_value_t = 0.0)]
        decision_min_confidence: f64,
        /// Ollama base URL
        #[arg(long, default_value = "http://127.0.0.1:11434")]
        ollama: String,
        /// Local llama.cpp server base URL
        #[arg(long, default_value = "http://127.0.0.1:11500")]
        llama_url: String,
        /// llama-server executable used when the llama backend is not already healthy
        #[arg(
            long,
            default_value = "/opt/homebrew/opt/ollama/libexec/lib/ollama/llama-server"
        )]
        llama_server: PathBuf,
        /// Explicit GGUF model path for non-Ollama planner models
        #[arg(long)]
        llama_model_path: Option<PathBuf>,
        /// Explicit multimodal projector path for non-Ollama planner models
        #[arg(long)]
        llama_mmproj_path: Option<PathBuf>,
        /// Minimum vision tokens per image for the supervised llama backend
        #[arg(long, default_value_t = 512)]
        llama_image_min_tokens: u32,
        /// Maximum vision tokens per image for the supervised llama backend
        #[arg(long, default_value_t = 512)]
        llama_image_max_tokens: u32,
        /// Click delivery lane for Act mode
        #[arg(long, value_enum, default_value_t = ClickDeliveryArg::DirectForeground)]
        click_delivery: ClickDeliveryArg,
        /// Input timing/choreography profile
        #[arg(long, value_enum, default_value_t = InputProfile::Reliable)]
        input_profile: InputProfile,
        /// Override pointer-settle delay before background mouse-down
        #[arg(long)]
        input_settle_ms: Option<u64>,
        /// Override background click dwell
        #[arg(long)]
        input_dwell_ms: Option<u64>,
        /// Override driver agent-cursor glide duration
        #[arg(long)]
        cursor_glide_ms: Option<u64>,
        /// Override driver agent-cursor post-click dwell
        #[arg(long)]
        cursor_dwell_ms: Option<u64>,
        /// Maximum capture output width in pixels; height follows the window aspect ratio
        #[arg(long, default_value_t = 1024)]
        capture_width: u32,
        /// Maximum capture frame rate
        #[arg(long, default_value_t = 30)]
        capture_fps: u32,
        /// Perception ladder for Act mode
        #[arg(long, value_enum, default_value_t = PerceptionMode::Auto)]
        perception_mode: PerceptionMode,
        /// Maximum planner/action iterations
        #[arg(long, default_value_t = 4)]
        max_steps: usize,
        /// Visible HUD countdown before an unconfirmed sensitive action is rejected
        #[arg(long, default_value_t = 8000)]
        confirmation_timeout_ms: u64,
        /// Development override: run even if the double-Esc/input tap is unavailable
        #[arg(long, default_value_t = false)]
        allow_no_input_monitor: bool,
        /// Write structured runtime telemetry as JSON Lines; raw frames/audio are never written
        #[arg(long)]
        telemetry_jsonl: Option<PathBuf>,
        /// Experimental: crop vision input around the largest pre-action visual-change region
        #[arg(long, default_value_t = false)]
        vision_roi: bool,
    },
    /// Run Open Skydive Fat Brain (Qwen4 streaming server + reflex router).
    Brain(skydive_cli::BrainArgs),
    /// Run Open Skydive Thin Body (capture/input/overlay/HUD client).
    Body(skydive_cli::BodyArgs),
    /// Launch unified local Open Skydive (Brain + Body + HUD + Overlay on loopback).
    Skydive(skydive_cli::SkydiveArgs),
    /// Open the Open Skydive Launcher & Control Center desktop app window.
    Launcher(skydive_cli::LauncherArgs),
    /// Check local LLM, capture, input watchdog, HUD, and voice readiness.
    SkydiveDoctor(skydive_cli::DoctorArgs),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".parse().unwrap()),
        )
        .init();
    let cli = Cli::parse();
    match cli.command {
        Command::Brain(args) => return skydive_runner::run_brain(args).await,
        Command::Body(args) => return skydive_runner::run_body(args).await,
        Command::Skydive(args) => return skydive_runner::run_skydive(args).await,
        Command::Launcher(args) => return launcher::run_launcher(args).await,
        Command::SkydiveDoctor(args) => return skydive_runner::run_skydive_doctor(args).await,
        _ => {}
    }
    prepare_window_server()?;
    let socket = expand_home(&cli.socket);
    let driver = CuaDriverClient::connect(&socket).await?;

    match cli.command {
        Command::Brain(_)
        | Command::Body(_)
        | Command::Skydive(_)
        | Command::Launcher(_)
        | Command::SkydiveDoctor(_) => unreachable!(),
        Command::Doctor => doctor(&driver).await,
        Command::Windows { app } => windows(&driver, app.as_deref()).await,
        Command::CaptureProbe {
            app,
            window_id,
            seconds,
        } => capture_probe(&driver, app.as_deref(), window_id, seconds).await,
        Command::OcrProbe {
            app,
            window_id,
            seconds,
        } => ocr_probe(&driver, app.as_deref(), window_id, seconds).await,
        Command::OcrReactProbe {
            instruction,
            app,
            window_id,
            iterations,
            timeout_seconds,
            capture_width,
            capture_fps,
            click_delivery,
            input_profile,
            input_settle_ms,
            input_dwell_ms,
            allow_no_input_monitor,
            telemetry_jsonl,
        } => {
            ocr_react_probe(
                &driver,
                &instruction,
                &app,
                window_id,
                iterations,
                timeout_seconds,
                capture_width,
                capture_fps,
                click_delivery,
                background_click_profile(input_profile, input_settle_ms, input_dwell_ms),
                allow_no_input_monitor,
                telemetry_jsonl.as_deref(),
            )
            .await
        }
        Command::InputMonitorProbe { seconds } => input_monitor_probe(seconds).await,
        Command::InputProbe {
            app,
            window_id,
            x,
            y,
            mode,
            input_profile,
            input_settle_ms,
            input_dwell_ms,
        } => {
            let target = choose_target(&driver, Some(&app), Some(window_id)).await?;
            let screen_x = target.bounds.x + x.clamp(0.0, 1.0) * target.bounds.width;
            let screen_y = target.bounds.y + y.clamp(0.0, 1.0) * target.bounds.height;
            let started = std::time::Instant::now();
            let profile = background_click_profile(input_profile, input_settle_ms, input_dwell_ms);
            tokio::task::spawn_blocking(move || {
                if mode == InputProbeMode::Background {
                    rt_input::post_left_click_background_with_profile(
                        target.pid,
                        screen_x,
                        screen_y,
                        target.window_id,
                        target.bounds.x,
                        target.bounds.y,
                        profile,
                    )
                } else {
                    rt_input::post_left_click_foreground(screen_x, screen_y)
                }
            })
            .await??;
            println!(
                "skylight_post_available={}",
                rt_input::skylight_post_available()
            );
            println!(
                "posted {:?} click at screen logical ({:.1},{:.1}) in {:.1} ms",
                mode,
                screen_x,
                screen_y,
                started.elapsed().as_secs_f64() * 1000.0
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
            Ok(())
        }
        Command::Run {
            instruction,
            app,
            window_id,
            model,
            planner_backend,
            decision_planner,
            decision_model,
            decision_backend,
            decision_llama_url,
            decision_model_path,
            decision_min_confidence,
            ollama,
            llama_url,
            llama_server,
            llama_model_path,
            llama_mmproj_path,
            llama_image_min_tokens,
            llama_image_max_tokens,
            click_delivery,
            input_profile,
            input_settle_ms,
            input_dwell_ms,
            cursor_glide_ms,
            cursor_dwell_ms,
            capture_width,
            capture_fps,
            perception_mode,
            max_steps,
            confirmation_timeout_ms,
            allow_no_input_monitor,
            telemetry_jsonl,
            vision_roi,
        } => {
            run(
                &driver,
                &socket,
                &instruction,
                app.as_deref(),
                window_id,
                &model,
                planner_backend,
                decision_planner,
                &decision_model,
                decision_backend,
                &decision_llama_url,
                decision_model_path.as_deref(),
                decision_min_confidence,
                &ollama,
                &llama_url,
                &llama_server,
                llama_model_path.as_deref(),
                llama_mmproj_path.as_deref(),
                llama_image_min_tokens,
                llama_image_max_tokens,
                click_delivery,
                realtime_control_profile(
                    input_profile,
                    input_settle_ms,
                    input_dwell_ms,
                    cursor_glide_ms,
                    cursor_dwell_ms,
                ),
                capture_width,
                capture_fps,
                perception_mode,
                max_steps,
                confirmation_timeout_ms,
                allow_no_input_monitor,
                telemetry_jsonl.as_deref(),
                vision_roi,
            )
            .await
        }
    }
}

async fn doctor(driver: &CuaDriverClient) -> anyhow::Result<()> {
    let metadata = driver.metadata().await?;
    println!(
        "daemon metadata: {}",
        serde_json::to_string_pretty(&metadata)?
    );
    let windows = driver.list_windows(None).await?;
    println!("visible windows: {}", windows.len());
    if let Some(front) = frontmost_window(windows) {
        println!(
            "frontmost candidate: {} — {} (pid {}, window {})",
            front.app_name, front.title, front.pid, front.window_id
        );
    }
    println!("ollama: check separately with `curl http://127.0.0.1:11434/api/version`");
    Ok(())
}

async fn windows(driver: &CuaDriverClient, app: Option<&str>) -> anyhow::Result<()> {
    for window in driver.list_windows(app).await? {
        println!(
            "window={} pid={} z={:?} app={} title={} bounds=({:.0},{:.0} {:.0}x{:.0})",
            window.window_id,
            window.pid,
            window.z_index,
            window.app_name,
            window.title,
            window.bounds.x,
            window.bounds.y,
            window.bounds.width,
            window.bounds.height
        );
    }
    Ok(())
}

async fn capture_probe(
    driver: &CuaDriverClient,
    app: Option<&str>,
    window_id: Option<u32>,
    seconds: u64,
) -> anyhow::Result<()> {
    let target = choose_target(driver, app, window_id).await?;
    println!(
        "capturing {} — {} (pid {}, window {})",
        target.app_name, target.title, target.pid, target.window_id
    );
    let ring = Arc::new(ObservationRing::new(8));
    let capture_ring = Arc::clone(&ring);
    let window_id = target.window_id;
    let session = tokio::task::spawn_blocking(move || {
        start_window_stream(window_id, CaptureConfig::default(), capture_ring)
    })
    .await??;
    println!(
        "stream geometry: output {}x{}, native {:.0}x{:.0}",
        session.geometry.output_width,
        session.geometry.output_height,
        session.geometry.native_width,
        session.geometry.native_height
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    let mut last_sequence = 0;
    let mut last_frame_at = None;
    let mut frame_intervals_ms = Vec::new();
    while std::time::Instant::now() < deadline {
        if let Some(frame) = ring.latest() {
            if frame.sequence != last_sequence {
                println!(
                    "frame seq={} {}x{} digest={:x} bytes={}",
                    frame.sequence,
                    frame.width,
                    frame.height,
                    frame.digest,
                    frame.bgra.len()
                );
                if let Some(previous) = last_frame_at.replace(frame.received_at) {
                    frame_intervals_ms
                        .push(frame.received_at.duration_since(previous).as_secs_f64() * 1000.0);
                }
                last_sequence = frame.sequence;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("ring frames retained: {}", ring.recent_len());
    if let Some(stats) = latency_stats(&frame_intervals_ms) {
        println!(
            "frame interval: count={} p50={:.1} ms p95={:.1} ms max={:.1} ms",
            stats.count, stats.p50_ms, stats.p95_ms, stats.max_ms
        );
    }
    session.stop();
    Ok(())
}

async fn ocr_probe(
    driver: &CuaDriverClient,
    app: Option<&str>,
    window_id: Option<u32>,
    seconds: u64,
) -> anyhow::Result<()> {
    let target = choose_target(driver, app, window_id).await?;
    println!(
        "ocr capturing {} — {} (pid {}, window {})",
        target.app_name, target.title, target.pid, target.window_id
    );
    let ring = Arc::new(ObservationRing::new(8));
    let capture_ring = Arc::clone(&ring);
    let window_id = target.window_id;
    let session = tokio::task::spawn_blocking(move || {
        start_window_stream(window_id, CaptureConfig::default(), capture_ring)
    })
    .await??;

    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    let mut recognized = false;
    while std::time::Instant::now() < deadline {
        if let Some(frame) = ring.latest() {
            let ocr_frame = frame.clone();
            let started = std::time::Instant::now();
            let boxes = tokio::task::spawn_blocking(move || recognize_text(&ocr_frame)).await??;
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            println!(
                "ocr seq={} frame={}x{} boxes={} time={:.1} ms",
                frame.sequence,
                frame.width,
                frame.height,
                boxes.len(),
                elapsed_ms
            );
            for item in boxes.iter().take(20) {
                let (cx, cy) = item.center();
                println!(
                    "  `{text}` box=({x:.1},{y:.1},{w:.1},{h:.1}) center=({cx:.1},{cy:.1}) conf={conf:.2}",
                    text = item.text,
                    x = item.x,
                    y = item.y,
                    w = item.width,
                    h = item.height,
                    conf = item.confidence
                );
            }
            recognized = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if !recognized {
        println!("ocr probe captured no frame before the deadline");
    }
    session.stop();
    Ok(())
}

fn parse_cycle_clicked_title(title: &str) -> Option<(u128, u128)> {
    // Window titles can be truncated by macOS/Chrome, so the cycling fixture
    // encodes short modulo timestamps: rt-cua-c<cycle>-k<clicked>-s<shown>.
    let rest = title.strip_prefix("rt-cua-c")?;
    let (_, timing) = rest.split_once("-k")?;
    let (clicked_at, shown_at) = timing.split_once("-s")?;
    let clicked_at = clicked_at.parse::<u128>().ok()?;
    let shown_at = shown_at.parse::<u128>().ok()?;
    Some((shown_at, clicked_at))
}

async fn ocr_react_probe(
    driver: &CuaDriverClient,
    instruction: &str,
    app: &str,
    window_id: u32,
    iterations: usize,
    timeout_seconds: u64,
    capture_width: u32,
    capture_fps: u32,
    click_delivery: ClickDeliveryArg,
    background_click_profile: BackgroundClickProfile,
    allow_no_input_monitor: bool,
    telemetry_path: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let telemetry = Telemetry::open(telemetry_path)?;
    telemetry.event(
        "react_probe_start",
        serde_json::json!({
            "instruction_len": instruction.chars().count(),
            "iterations": iterations,
            "click_delivery": format!("{click_delivery:?}"),
        }),
    );
    let target = choose_target(driver, Some(app), Some(window_id)).await?;
    println!(
        "persistent OCR react probe: {} — {} (pid {}, window {})",
        target.app_name, target.title, target.pid, target.window_id
    );
    telemetry.event(
        "target_selected",
        serde_json::json!({
            "pid": target.pid,
            "window_id": target.window_id,
            "bounds": target.bounds,
        }),
    );

    let input_monitor = match start_input_monitor() {
        Ok(monitor) => Some(monitor),
        Err(error) if allow_no_input_monitor => {
            println!("warning: input monitor unavailable ({error}); continuing because --allow-no-input-monitor was passed");
            None
        }
        Err(error) => anyhow::bail!("input monitor unavailable ({error}); grant Input Monitoring permission or pass --allow-no-input-monitor"),
    };
    let input_state = input_monitor.as_ref().map(|monitor| monitor.state());
    let input_baseline = input_state.as_ref().map(|state| state.snapshot());

    let ring = Arc::new(ObservationRing::new(8));
    let capture_ring = Arc::clone(&ring);
    let capture_window_id = target.window_id;
    let session = tokio::task::spawn_blocking(move || {
        start_window_stream(
            capture_window_id,
            CaptureConfig {
                max_width: capture_width,
                fps: capture_fps,
                ..CaptureConfig::default()
            },
            capture_ring,
        )
    })
    .await??;
    wait_for_first_frame(&ring).await?;
    let first = ring.latest().context("capture produced no frame")?;
    telemetry.event(
        "capture_first_frame",
        serde_json::json!({
            "sequence": first.sequence,
            "width": first.width,
            "height": first.height,
        }),
    );

    // Warm Vision and establish whether the first cycle starts hidden or visible.
    // The first already-visible appearance is used only for arming/warmup so it
    // cannot contaminate the persistent-agent measurement with startup timing.
    let initial_scan = ocr_fast_turn(instruction, &ring, &first).await?;
    let mut armed = initial_scan.is_none();
    telemetry.event(
        "react_probe_armed",
        serde_json::json!({
            "initially_armed": armed,
            "initial_target_visible": initial_scan.is_some(),
        }),
    );

    let executor = ActionExecutor {
        driver,
        freshness_window: Duration::from_millis(500),
        click_delivery: click_delivery.into(),
        background_click_profile,
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_seconds);
    let mut last_digest = first.digest;
    let mut samples = Vec::new();
    let mut dispatch_samples = Vec::new();
    let mut effect_samples = Vec::new();
    let mut verified_count = 0usize;
    let mut terminal_reason = "deadline";

    while samples.len() < iterations && std::time::Instant::now() < deadline {
        if let (Some(state), Some(baseline)) = (&input_state, input_baseline) {
            if let Some(interrupt) = control_interrupt(state, baseline) {
                terminal_reason = match interrupt {
                    ControlInterrupt::Abort => "double_escape_abort",
                    ControlInterrupt::HudStop => "hud_stop",
                    ControlInterrupt::HumanInput => "human_input",
                };
                break;
            }
        }
        let Some(frame) = ring.latest() else {
            tokio::time::sleep(Duration::from_millis(5)).await;
            continue;
        };
        if frame.digest == last_digest {
            tokio::time::sleep(Duration::from_millis(5)).await;
            continue;
        }
        last_digest = frame.digest;
        if visual_change_roi(&ring, &frame).is_none() {
            continue;
        }
        let scan = ocr_fast_turn(instruction, &ring, &frame).await?;
        match scan {
            Some(ocr) if armed => {
                armed = false;
                let detection_finished = std::time::Instant::now();
                let action = ocr.turn.action.clone();
                let pixel_frame = rt_driver::DriverPixelFrame {
                    width: frame.width,
                    height: frame.height,
                };
                let report = executor
                    .execute(&action, &target, &ring, frame.sequence, &frame, pixel_frame)
                    .await?;
                let click_finished = std::time::Instant::now();
                let finished_unix_ms = unix_time_ms();
                let detected_ms = detection_finished
                    .saturating_duration_since(frame.captured_at)
                    .as_secs_f64()
                    * 1000.0;
                let vision_to_click_ms = click_finished
                    .saturating_duration_since(frame.captured_at)
                    .as_secs_f64()
                    * 1000.0;
                let dispatch_ms = report.dispatch_latency_ms.unwrap_or(0.0);
                let executed = report.status == ExecutionStatus::Executed;

                let mut verified = false;
                let mut clicked_timing = None;
                if executed {
                    let verify_deadline = std::time::Instant::now() + Duration::from_millis(800);
                    while std::time::Instant::now() < verify_deadline {
                        if let Ok(windows) = driver.list_windows(Some(app)).await {
                            if let Some(window) = windows.iter().find(|window| {
                                window.window_id == target.window_id
                                    && (window.title.contains("-k")
                                        || window.title.contains("-clicked-"))
                            }) {
                                verified = true;
                                clicked_timing = parse_cycle_clicked_title(&window.title);
                                if clicked_timing.is_none() && window.title.starts_with("rt-cua-c")
                                {
                                    println!("unparsed cycle title: {}", window.title);
                                }
                                break;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
                let shown_to_effect_ms = clicked_timing.map(|(shown_at, clicked_at)| {
                    if clicked_at >= shown_at {
                        clicked_at - shown_at
                    } else {
                        clicked_at + 100_000 - shown_at
                    }
                }
                    as f64);
                if let Some(shown_to_effect_ms) = shown_to_effect_ms {
                    effect_samples.push(shown_to_effect_ms);
                }
                if verified {
                    verified_count += 1;
                }
                if executed {
                    samples.push(vision_to_click_ms);
                    dispatch_samples.push(dispatch_ms);
                }
                let sample_index = samples.len();
                let (x, y) = match action {
                    PlannedAction::Click { x, y } => (x, y),
                    _ => (f64::NAN, f64::NAN),
                };
                telemetry.event(
                    "react_click",
                    serde_json::json!({
                        "sample": sample_index,
                        "sequence": frame.sequence,
                        "captured_to_detection_ms": detected_ms,
                        "ocr_ms": ocr.ocr_ms,
                        "dispatch_ms": dispatch_ms,
                        "vision_to_click_ms": vision_to_click_ms,
                        "status": format!("{:?}", report.status),
                        "verified": verified,
                        "used_roi": ocr.used_roi,
                        "box_count": ocr.box_count,
                        "matched_text": ocr.matched_text,
                        "x": x,
                        "y": y,
                        "finished_at_ms": finished_unix_ms,
                        "shown_to_effect_ms": shown_to_effect_ms,
                    }),
                );
                println!(
                    "react sample {}: vision-to-click {:.1} ms (detect {:.1}, dispatch {:.1}, OCR {:.1}, verified={}, shown-to-effect {:?} ms)",
                    sample_index,
                    vision_to_click_ms,
                    detected_ms,
                    dispatch_ms,
                    ocr.ocr_ms,
                    verified,
                    shown_to_effect_ms
                );
            }
            Some(_) => {
                telemetry.event(
                    "react_scan_present_disarmed",
                    serde_json::json!({"sequence": frame.sequence}),
                );
            }
            None => {
                if !armed {
                    telemetry.event(
                        "react_rearmed",
                        serde_json::json!({"sequence": frame.sequence}),
                    );
                }
                armed = true;
            }
        }
    }

    if samples.len() >= iterations {
        terminal_reason = "iterations_complete";
    }
    let stats = latency_stats(&samples);
    let dispatch_stats = latency_stats(&dispatch_samples);
    let effect_stats = latency_stats(&effect_samples);
    telemetry.event(
        "react_probe_summary",
        serde_json::json!({
            "terminal_reason": terminal_reason,
            "samples": samples.len(),
            "verified_count": verified_count,
            "vision_to_click": stats,
            "dispatch": dispatch_stats,
            "shown_to_effect": effect_stats,
        }),
    );
    println!(
        "persistent OCR react summary: verified {}/{}; vision-to-click {:?}; dispatch {:?}; shown-to-effect {:?}; reason {}",
        verified_count,
        samples.len(),
        stats,
        dispatch_stats,
        effect_stats,
        terminal_reason
    );
    session.stop();
    Ok(())
}

fn unix_time_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

struct Telemetry {
    started: std::time::Instant,
    file: Option<Mutex<std::fs::File>>,
}

impl Telemetry {
    fn open(path: Option<&std::path::Path>) -> anyhow::Result<Self> {
        let file = path
            .map(|path| {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent)?;
                    }
                }
                std::fs::File::create(path).map(Mutex::new)
            })
            .transpose()?;
        Ok(Self {
            started: std::time::Instant::now(),
            file,
        })
    }

    fn event(&self, event: &str, fields: serde_json::Value) {
        let Some(file) = &self.file else {
            return;
        };
        let mut object = serde_json::Map::new();
        object.insert(
            "t_ms".to_owned(),
            serde_json::json!(self.started.elapsed().as_secs_f64() * 1000.0),
        );
        object.insert("event".to_owned(), serde_json::json!(event));
        if let serde_json::Value::Object(fields) = fields {
            object.extend(fields);
        }
        if let Ok(mut file) = file.lock() {
            let _ = writeln!(file, "{}", serde_json::Value::Object(object));
            let _ = file.flush();
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ChangeRoi {
    rect: PixelRect,
    raw_rect: PixelRect,
    anchor_x: f64,
    anchor_y: f64,
    weight: usize,
    density: f64,
}

fn visual_change_roi(ring: &ObservationRing, current: &rt_core::FramePacket) -> Option<ChangeRoi> {
    let frames = ring.recent_frames();
    if frames.len() < 2 || frames.last()?.sequence != current.sequence {
        return None;
    }
    let mut baseline_index = frames.len() - 2;
    while baseline_index > 0 {
        let gap = frames[baseline_index + 1]
            .received_at
            .saturating_duration_since(frames[baseline_index].received_at);
        if gap >= Duration::from_millis(150) {
            break;
        }
        baseline_index -= 1;
    }
    let previous = &frames[baseline_index];
    if previous.sequence >= current.sequence
        || previous.digest == current.digest
        || previous.width != current.width
        || previous.height != current.height
    {
        return None;
    }
    let change = largest_frame_change_region(previous, current, 16, 24)?;
    let region = change.rect;
    if region.width < 20 || region.height < 20 {
        return None;
    }
    let margin_x = (region.width / 2).clamp(48, 160);
    let margin_y = (region.height / 2).clamp(48, 160);
    // Deliberately pad asymmetrically. A symmetric crop puts the changed
    // element at the exact image center, so a center-biased model can appear
    // accurate without localizing anything. Alternating the split keeps enough
    // context on both sides while making the anchor visibly off-center.
    let flip_x = (region.x / 16 + region.y / 16) % 2 == 0;
    let flip_y = !flip_x;
    let margin_x_total = margin_x.saturating_mul(2);
    let margin_y_total = margin_y.saturating_mul(2);
    let margin_x_left = if flip_x {
        margin_x_total / 4
    } else {
        margin_x_total.saturating_mul(3) / 4
    };
    let margin_x_right = margin_x_total.saturating_sub(margin_x_left);
    let margin_y_top = if flip_y {
        margin_y_total / 4
    } else {
        margin_y_total.saturating_mul(3) / 4
    };
    let margin_y_bottom = margin_y_total.saturating_sub(margin_y_top);
    let x0 = region.x.saturating_sub(margin_x_left);
    let y0 = region.y.saturating_sub(margin_y_top);
    let x1 = region
        .x
        .saturating_add(region.width)
        .saturating_add(margin_x_right)
        .min(current.width);
    let y1 = region
        .y
        .saturating_add(region.height)
        .saturating_add(margin_y_bottom)
        .min(current.height);
    let width = x1.checked_sub(x0)?;
    let height = y1.checked_sub(y0)?;
    if width < 24 || height < 24 {
        return None;
    }
    let frame_area = u64::from(current.width) * u64::from(current.height);
    let crop_area = u64::from(width) * u64::from(height);
    if crop_area * 5 >= frame_area * 4 {
        return None;
    }
    let anchor_x =
        ((f64::from(region.x) + f64::from(region.width) / 2.0) - f64::from(x0)) / f64::from(width);
    let anchor_y = ((f64::from(region.y) + f64::from(region.height) / 2.0) - f64::from(y0))
        / f64::from(height);
    Some(ChangeRoi {
        rect: PixelRect {
            x: x0,
            y: y0,
            width,
            height,
        },
        raw_rect: region,
        anchor_x,
        anchor_y,
        weight: change.weight,
        density: change.density,
    })
}

fn action_kind(action: &PlannedAction) -> &'static str {
    match action {
        PlannedAction::Click { .. } => "click",
        PlannedAction::ElementPress { .. } => "element_press",
        PlannedAction::Type { .. } => "type",
        PlannedAction::Key { .. } => "key",
        PlannedAction::Scroll { .. } => "scroll",
        PlannedAction::Wait { .. } => "wait",
        PlannedAction::Done { .. } => "done",
        PlannedAction::Infeasible { .. } => "infeasible",
        PlannedAction::Noop { .. } => "noop",
    }
}

async fn wait_for_visual_change(
    ring: &ObservationRing,
    before: &rt_core::FramePacket,
    timeout: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(after) = ring.latest() {
            if after.sequence > before.sequence && after.digest != before.digest {
                return true;
            }
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn input_monitor_probe(seconds: u64) -> anyhow::Result<()> {
    let monitor = start_input_monitor()?;
    let state = monitor.state();
    let mut last = state.snapshot();
    println!(
        "input monitor live: physical_epoch={} abort_epoch={}",
        last.physical_epoch, last.abort_epoch
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        let snapshot = state.snapshot();
        if snapshot != last {
            println!(
                "event kind={:?} physical_epoch={} abort_epoch={}",
                snapshot.last_kind, snapshot.physical_epoch, snapshot.abort_epoch
            );
            last = snapshot;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

async fn prepare_ollama_decision_client(
    ollama: &str,
    decision_model: &str,
) -> Option<DecisionClient> {
    let client = OllamaDecisionClient::new(ollama, decision_model);
    match client.is_loaded().await {
        Ok(true) => {
            println!("structured decision planner {decision_model} is already resident");
            Some(DecisionClient::Ollama(client))
        }
        Ok(false) => {
            println!("warming structured decision planner {decision_model} via Ollama ...");
            let warm_started = std::time::Instant::now();
            match client.warm().await {
                Ok(()) => {
                    println!(
                        "decision planner warm in {:.1} ms",
                        warm_started.elapsed().as_secs_f64() * 1000.0
                    );
                    Some(DecisionClient::Ollama(client))
                }
                Err(error) => {
                    println!("structured decision planner unavailable: {error}");
                    None
                }
            }
        }
        Err(error) => {
            println!("structured decision planner status unavailable: {error}");
            None
        }
    }
}

async fn run(
    driver: &CuaDriverClient,
    driver_socket: &std::path::Path,
    instruction: &str,
    app: Option<&str>,
    window_id: Option<u32>,
    model: &str,
    planner_backend: PlannerBackend,
    decision_planner: DecisionPlannerMode,
    decision_model: &str,
    decision_backend: DecisionBackend,
    decision_llama_url: &str,
    decision_model_path: Option<&std::path::Path>,
    decision_min_confidence: f64,
    ollama: &str,
    llama_url: &str,
    llama_server: &std::path::Path,
    llama_model_path: Option<&std::path::Path>,
    llama_mmproj_path: Option<&std::path::Path>,
    llama_image_min_tokens: u32,
    llama_image_max_tokens: u32,
    click_delivery: ClickDeliveryArg,
    control_profile: RealtimeControlProfile,
    capture_width: u32,
    capture_fps: u32,
    perception_mode: PerceptionMode,
    max_steps: usize,
    confirmation_timeout_ms: u64,
    allow_no_input_monitor: bool,
    telemetry_path: Option<&std::path::Path>,
    vision_roi_enabled: bool,
) -> anyhow::Result<()> {
    let telemetry = Telemetry::open(telemetry_path)?;
    telemetry.event(
        "run_start",
        serde_json::json!({
            "instruction_len": instruction.chars().count(),
            "perception_mode": format!("{perception_mode:?}"),
            "click_delivery": format!("{click_delivery:?}"),
            "max_steps": max_steps,
        }),
    );
    let plan_compilation_task = if parse_explicit_plan(instruction).is_none() {
        let compiler = OllamaPlanCompiler::new(ollama, decision_model);
        let source = instruction.to_owned();
        Some(tokio::spawn(async move { compiler.compile(&source).await }))
    } else {
        None
    };
    let mut hud: Option<HudClient> = None;
    hud_status(&mut hud, "selecting target window");
    if let Err(error) = driver
        .configure_cursor_motion(
            control_profile.cursor_glide_ms,
            control_profile.cursor_dwell_ms,
        )
        .await
    {
        println!("warning: fast agent-cursor configuration unavailable: {error}");
    }
    let target = choose_target(driver, app, window_id).await?;
    telemetry.event(
        "target_selected",
        serde_json::json!({
            "pid": target.pid,
            "window_id": target.window_id,
            "bounds": target.bounds,
        }),
    );
    hud_status(&mut hud, "starting continuous capture");
    println!(
        "target: {} — {} (pid {}, window {})",
        target.app_name, target.title, target.pid, target.window_id
    );
    println!("instruction: {instruction}");
    let (accessibility_cache, accessibility_task) = if perception_mode != PerceptionMode::Vision {
        let cache: AccessibilityCache = Arc::new(Mutex::new(None));
        match CuaDriverClient::connect(driver_socket).await {
            Ok(cache_driver) => {
                let cache_writer = Arc::clone(&cache);
                let cache_target = target.clone();
                let task = tokio::spawn(async move {
                    loop {
                        if let Ok(snapshot) = cache_driver
                            .accessibility_snapshot(&cache_target, None, 250)
                            .await
                        {
                            store_accessibility_cache(&cache_writer, snapshot);
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                });
                (Some(cache), Some(task))
            }
            Err(error) => {
                println!("continuous accessibility observer unavailable: {error}");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    if click_delivery == ClickDeliveryArg::DirectForeground {
        let raise_started = std::time::Instant::now();
        match driver.bring_to_front(&target).await {
            Ok(outcome) if outcome.is_error => println!(
                "target foreground request partial in {:.1} ms: {}",
                raise_started.elapsed().as_secs_f64() * 1000.0,
                outcome.text
            ),
            Ok(_) => println!(
                "target foregrounded in {:.1} ms",
                raise_started.elapsed().as_secs_f64() * 1000.0
            ),
            Err(error) => println!("warning: target foreground request failed: {error}"),
        }
    }

    let control_state = Arc::new(InputMonitorState::new());
    let _input_monitor = match start_input_monitor_with_state(Arc::clone(&control_state)) {
        Ok(monitor) => Some(monitor),
        Err(error) if allow_no_input_monitor => {
            println!("warning: input monitor unavailable ({error}); continuing without physical-input detection because --allow-no-input-monitor was passed");
            None
        }
        Err(error) => {
            anyhow::bail!(
                "input monitor unavailable ({error}); grant Input Monitoring permission or pass --allow-no-input-monitor for a dev-only run"
            );
        }
    };
    let input_state = Some(control_state);
    let (hud_event_sender, mut hud_events) = tokio::sync::mpsc::unbounded_channel();
    let (steering_sender, mut steering_events) = tokio::sync::mpsc::unbounded_channel();
    let hud_editing = Arc::new(AtomicBool::new(false));
    hud = match HudClient::spawn(
        input_state.clone(),
        hud_event_sender,
        steering_sender,
        Arc::clone(&hud_editing),
    ) {
        Ok(hud) => Some(hud),
        Err(error) => {
            println!("warning: HUD unavailable ({error}); continuing with terminal status only");
            None
        }
    };

    let ring = Arc::new(ObservationRing::new(8));
    let capture_ring = Arc::clone(&ring);
    let window_id = target.window_id;
    let session = tokio::task::spawn_blocking(move || {
        start_window_stream(
            window_id,
            CaptureConfig {
                max_width: capture_width,
                fps: capture_fps,
                ..CaptureConfig::default()
            },
            capture_ring,
        )
    })
    .await??;
    // ScreenCaptureKit's window stream is change-driven: no frame means no
    // observed damage, not necessarily a dead stream. Treat the live stream
    // handle as a verified-unchanged heartbeat while separately letting its
    // error handler mark the ring dead. If the stream errors, this heartbeat
    // stops immediately and the freshness gate closes.
    let heartbeat_ring = Arc::clone(&ring);
    let heartbeat_alive = session.alive_state();
    let heartbeat = tokio::spawn(async move {
        loop {
            if heartbeat_alive.load(std::sync::atomic::Ordering::Relaxed) {
                heartbeat_ring.note_verified_unchanged();
            } else {
                heartbeat_ring.mark_stream_dead();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    wait_for_first_frame(&ring).await?;
    let first = ring.latest().context("capture produced no frame")?;
    hud_status(&mut hud, "capture live; warming local planner");
    println!(
        "first frame: seq={} {}x{}, native {:.0}x{:.0}",
        first.sequence,
        first.width,
        first.height,
        first.geometry.native_width,
        first.geometry.native_height
    );
    telemetry.event(
        "capture_first_frame",
        serde_json::json!({
            "sequence": first.sequence,
            "width": first.width,
            "height": first.height,
            "native_width": first.geometry.native_width,
            "native_height": first.geometry.native_height,
        }),
    );

    let pixel_frame = if click_delivery == ClickDeliveryArg::DriverBackground {
        let pixel_frame = driver
            .prime_window_pixels(&target, first.width.max(first.height))
            .await?;
        println!(
            "driver pixel frame: {}x{} (capture output {}x{})",
            pixel_frame.width, pixel_frame.height, first.width, first.height
        );
        pixel_frame
    } else {
        println!("driver pixel-frame prime skipped for direct input hot path");
        rt_driver::DriverPixelFrame {
            width: first.width,
            height: first.height,
        }
    };

    let mut llama_guard: Option<LlamaServerGuard> = None;
    let mut planner: Option<Planner> = None;
    let executor = ActionExecutor {
        driver,
        freshness_window: Duration::from_millis(500),
        click_delivery: click_delivery.into(),
        background_click_profile: control_profile.background_click,
    };
    let mut explicit_plan = parse_explicit_plan(instruction).map(ExplicitPlanRuntime::new);
    if explicit_plan.is_none() {
        if let Some(task) = plan_compilation_task {
            match task.await {
                Ok(Ok(compilation)) => {
                    if let Some(steps) = parse_compiled_plan_lines(instruction, &compilation.text) {
                        println!(
                            "compiled instruction plan: {} step(s) in {:?} ms",
                            steps.len(),
                            compilation.total_duration_ms
                        );
                        explicit_plan = Some(ExplicitPlanRuntime::new(steps));
                    } else {
                        println!(
                            "compiled instruction plan rejected by strict grounding/grammar validation: {:?}",
                            compilation.text
                        );
                    }
                }
                Ok(Err(error)) => println!("instruction plan compiler unavailable: {error}"),
                Err(error) => println!("instruction plan compiler task failed: {error}"),
            }
        }
    }
    if let Some(plan) = explicit_plan.as_ref() {
        println!(
            "explicit instruction plan: {} deterministic step(s)",
            plan.steps.len()
        );
    }
    let mut primed_ocr_turn: Option<(u64, OcrFastTurn)> = None;
    if vision_roi_enabled && perception_mode != PerceptionMode::Accessibility {
        if let Some(frame) = ring.latest() {
            match ocr_fast_turn(instruction, &ring, &frame).await {
                Ok(Some(ocr)) => {
                    primed_ocr_turn = Some((frame.digest, ocr));
                }
                Ok(None) => {}
                Err(error) => println!("ocr fast path unavailable: {error}"),
            }
        }
        if primed_ocr_turn.is_none() {
            println!("waiting for a validated visual-change event before vision grounding");
            let wait_started = std::time::Instant::now();
            let deadline = wait_started + Duration::from_millis(2500);
            let mut unmatched_roi_since: Option<((u32, u32, u32, u32), std::time::Instant)> = None;
            let mut scanned_roi: Option<((u32, u32, u32, u32), std::time::Instant)> = None;
            while std::time::Instant::now() < deadline && primed_ocr_turn.is_none() {
                if let Some(latest) = ring.latest() {
                    if let Some(roi) = visual_change_roi(&ring, &latest) {
                        // Quantize the ROI signature. Pixel/frame digests change on
                        // every capture tick even when the semantic changed region is
                        // stable, so they cannot measure visual stability.
                        let roi_key = (
                            roi.rect.x / 8,
                            roi.rect.y / 8,
                            roi.rect.width / 8,
                            roi.rect.height / 8,
                        );
                        let should_scan = match scanned_roi {
                            Some((key, _)) => key != roi_key,
                            None => true,
                        };
                        if should_scan {
                            scanned_roi = Some((roi_key, std::time::Instant::now()));
                            match ocr_fast_turn(instruction, &ring, &latest).await {
                                Ok(Some(ocr)) => {
                                    println!(
                                        "visual-change event validated by OCR after {:.1} ms",
                                        wait_started.elapsed().as_secs_f64() * 1000.0
                                    );
                                    primed_ocr_turn = Some((latest.digest, ocr));
                                    break;
                                }
                                Ok(None) => {}
                                Err(error) => println!("ocr fast path unavailable: {error}"),
                            }
                        }
                        let stable = match unmatched_roi_since {
                            Some((key, since)) if key == roi_key => {
                                since.elapsed() >= Duration::from_millis(350)
                            }
                            _ => {
                                unmatched_roi_since = Some((roi_key, std::time::Instant::now()));
                                false
                            }
                        };
                        if stable {
                            println!(
                                "visual-change event remained unmatched by OCR for 350 ms; falling back to vision grounding"
                            );
                            break;
                        }
                    } else {
                        unmatched_roi_since = None;
                    }
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }
    }
    let mut _decision_llama_guard: Option<LlamaServerGuard> = None;
    let mut decision_client = if decision_planner == DecisionPlannerMode::Auto
        && perception_mode != PerceptionMode::Vision
    {
        match decision_backend {
            DecisionBackend::Ollama => prepare_ollama_decision_client(ollama, decision_model).await,
            DecisionBackend::Llama => {
                let default_model =
                    expand_home("~/.cache/rt-cua/models/Qwen_Qwen3-0.6B-Q4_K_M.gguf");
                let model_path = decision_model_path
                    .map(std::path::Path::to_path_buf)
                    .or(default_model.exists().then_some(default_model));
                let mut client = None;
                if let Some(model_path) = model_path {
                    match ensure_decision_llama_server(
                        decision_llama_url,
                        llama_server,
                        &model_path,
                    )
                    .await
                    {
                        Ok(guard) => {
                            _decision_llama_guard = Some(guard);
                            let llama_client =
                                DecisionClient::Llama(LlamaDecisionClient::new(decision_llama_url));
                            match llama_client.warm().await {
                                Ok(()) => {
                                    println!(
                                        "structured decision planner ready through llama.cpp at {decision_llama_url}"
                                    );
                                    client = Some(llama_client);
                                }
                                Err(error) => {
                                    println!("llama.cpp decision planner unavailable: {error}");
                                }
                            }
                        }
                        Err(error) => {
                            println!("llama.cpp decision server unavailable: {error}");
                        }
                    }
                } else {
                    println!(
                        "llama.cpp decision model missing; pass --decision-model-path or cache Qwen3-0.6B"
                    );
                }
                if client.is_none() {
                    println!("falling back to the Ollama decision backend");
                    client = prepare_ollama_decision_client(ollama, decision_model).await;
                }
                client
            }
        }
    } else {
        None
    };
    let mut action_history = Vec::new();
    let mut last_vision_digest: Option<u64> = None;
    let mut last_ocr_digest: Option<u64> = None;
    let mut vision_roi_rejected = false;
    let mut last_executed_action: Option<PlannedAction> = None;
    let mut pending_planner_finals = Vec::new();
    let mut explicit_click_wait_started: Option<std::time::Instant> = None;
    let mut terminal = false;
    let mut input_baseline = input_state.as_ref().map(|state| state.snapshot());
    let mut current_instruction = instruction.to_owned();
    let mut counted_steps = 0usize;
    let mut turn_number = 0usize;
    while counted_steps < max_steps {
        turn_number += 1;
        let step = turn_number;
        while let Ok(steering) = steering_events.try_recv() {
            if apply_steering_instruction(
                &mut current_instruction,
                steering.clone(),
                &mut explicit_plan,
                &mut explicit_click_wait_started,
                &mut last_executed_action,
                &mut last_vision_digest,
                &mut last_ocr_digest,
                &mut vision_roi_rejected,
                &mut action_history,
            ) {
                if let Some(state) = &input_state {
                    input_baseline = Some(state.snapshot());
                }
                primed_ocr_turn = None;
                println!("mid-flight steering accepted: {steering}");
                hud_status(&mut hud, &format!("steering: {steering}"));
                telemetry.event(
                    "mid_flight_steering",
                    serde_json::json!({
                        "step": step,
                        "instruction_len": steering.chars().count(),
                        "explicit_steps": explicit_plan.as_ref().map(|plan| plan.steps.len()),
                    }),
                );
            }
        }
        let frame = ring.latest().context("capture produced no frame")?;
        let basis_generation = frame.sequence;
        hud_status(&mut hud, &format!("planning turn {step}"));
        let action_history_text = action_history
            .iter()
            .enumerate()
            .map(|(index, detail)| format!("{}. {}", index + 1, detail))
            .collect::<Vec<_>>()
            .join("\n");

        let mut encode_ms = 0.0;
        let mut jpeg_len = 0;
        let mut planner_started = std::time::Instant::now();
        if explicit_plan
            .as_ref()
            .is_some_and(|plan| plan.type_verification_pending())
        {
            let snapshot = match accessibility_cache.as_ref().and_then(|cache| {
                fresh_cached_accessibility_within(cache, Duration::from_millis(80))
            }) {
                Some(snapshot) => Some(snapshot),
                None => match driver.accessibility_snapshot(&target, None, 250).await {
                    Ok(snapshot) => {
                        if let Some(cache) = accessibility_cache.as_ref() {
                            store_accessibility_cache(cache, snapshot.clone());
                        }
                        Some(snapshot)
                    }
                    Err(error) => {
                        println!("explicit type verification snapshot unavailable: {error}");
                        None
                    }
                },
            };
            if let Some(snapshot) = snapshot {
                if let Some(plan) = explicit_plan.as_mut() {
                    if plan.note_type_verification(&snapshot.elements) {
                        println!("explicit type verification: accessibility value confirmed");
                    }
                }
            }
        }
        let preplanned_turn = explicit_plan
            .as_mut()
            .and_then(|plan| plan.next_turn(&ring));
        if let Some(turn) = preplanned_turn.as_ref() {
            println!("explicit plan action: {:?}", turn.action);
        }
        let scan_instruction_owned = explicit_plan.as_ref().and_then(|plan| {
            plan.current_click_target()
                .map(|target| format!("click the {target}"))
        });
        let scan_instruction = scan_instruction_owned
            .as_deref()
            .unwrap_or(&current_instruction);
        let (semantic_turn, accessibility_snapshot) = if preplanned_turn.is_some() {
            (preplanned_turn, None)
        } else if perception_mode != PerceptionMode::Vision {
            match scan_accessibility_fast_path(
                driver,
                &target,
                scan_instruction,
                accessibility_cache.as_ref(),
            )
            .await
            {
                Ok(scan) => (scan.turn, Some(scan.snapshot)),
                Err(error) => {
                    println!("accessibility fast path unavailable: {error}");
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        let ocr_turn =
            if semantic_turn.is_none() && perception_mode != PerceptionMode::Accessibility {
                let primed = primed_ocr_turn
                    .take()
                    .and_then(|(digest, ocr)| (digest == frame.digest).then_some(ocr));
                if primed.is_some() {
                    primed
                } else if last_ocr_digest != Some(frame.digest) {
                    match ocr_fast_turn(&current_instruction, &ring, &frame).await {
                        Ok(ocr) => {
                            last_ocr_digest = Some(frame.digest);
                            ocr
                        }
                        Err(error) => {
                            println!("ocr fast path unavailable: {error}");
                            last_ocr_digest = Some(frame.digest);
                            None
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };

        let explicit_click_pending = semantic_turn.is_none()
            && ocr_turn.is_none()
            && explicit_plan
                .as_ref()
                .and_then(|plan| plan.current_click_target())
                .is_some();
        if explicit_click_pending {
            explicit_click_wait_started.get_or_insert_with(std::time::Instant::now);
        } else {
            explicit_click_wait_started = None;
        }
        let explicit_wait_turn = if explicit_click_pending {
            let elapsed = explicit_click_wait_started
                .map(|started| started.elapsed())
                .unwrap_or(Duration::ZERO);
            if perception_mode == PerceptionMode::Accessibility && elapsed >= Duration::from_secs(5)
            {
                Some(PlannerTurn {
                    action: PlannedAction::Infeasible {
                        reason: Some(
                            "explicit click target did not appear in the accessibility tree within 5 s"
                                .to_owned(),
                        ),
                    },
                    raw_content: serde_json::json!({
                        "perception": "explicit_plan_target_timeout",
                        "target": explicit_plan.as_ref().and_then(|plan| plan.current_click_target()),
                        "elapsed_ms": elapsed.as_millis(),
                    })
                    .to_string(),
                    final_output: None,
                    planner_task: None,
            internal: false,
                })
            } else if perception_mode != PerceptionMode::Vision
                && (perception_mode == PerceptionMode::Accessibility
                    || elapsed < Duration::from_millis(300))
            {
                Some(PlannerTurn {
                    action: PlannedAction::Wait { ms: 25 },
                    raw_content: serde_json::json!({
                        "perception": "explicit_plan_target_wait",
                        "target": explicit_plan.as_ref().and_then(|plan| plan.current_click_target()),
                        "elapsed_ms": elapsed.as_millis(),
                    })
                    .to_string(),
                    final_output: None,
                    planner_task: None,
                    internal: true,
                })
            } else {
                None
            }
        } else {
            None
        };
        let mut decision_turn = None;
        if explicit_wait_turn.is_none()
            && !explicit_click_pending
            && semantic_turn.is_none()
            && ocr_turn.is_none()
        {
            if let (Some(client), Some(snapshot)) =
                (decision_client.as_ref(), accessibility_snapshot.as_ref())
            {
                match decision_fast_turn(
                    &target,
                    snapshot,
                    instruction,
                    &action_history_text,
                    step,
                    max_steps,
                    client,
                    perception_mode != PerceptionMode::Accessibility,
                    decision_min_confidence,
                )
                .await
                {
                    Ok(outcome) => {
                        println!("{}", outcome.note);
                        telemetry.event(
                            "decision_fast_path",
                            serde_json::json!({
                                "step": step,
                                "note": outcome.note,
                                "use_vision": outcome.use_vision,
                            }),
                        );
                        decision_turn = outcome.turn;
                    }
                    Err(error) => {
                        println!("structured decision planner failed: {error}");
                        decision_client = None;
                    }
                }
            }
        }

        let skip_vision_grounding = semantic_turn.is_none()
            && ocr_turn.is_none()
            && explicit_wait_turn.is_none()
            && decision_turn.is_none()
            && perception_mode != PerceptionMode::Accessibility
            && last_vision_digest == Some(frame.digest);
        let mut vision_roi: Option<ChangeRoi> = None;

        let mut turn = if let Some(turn) = semantic_turn {
            turn
        } else if let Some(ocr) = ocr_turn {
            telemetry.event(
                "ocr_fast_path",
                serde_json::json!({
                    "step": step,
                    "ocr_ms": ocr.ocr_ms,
                    "box_count": ocr.box_count,
                    "matched_text": ocr.matched_text,
                    "used_roi": ocr.used_roi,
                }),
            );
            ocr.turn
        } else if let Some(wait) = explicit_wait_turn {
            wait
        } else if let Some(decision) = decision_turn {
            decision
        } else if perception_mode == PerceptionMode::Accessibility {
            PlannerTurn {
                action: PlannedAction::Noop {
                    reason: Some(
                        "no unique accessibility-element target matched the instruction".to_owned(),
                    ),
                },
                raw_content:
                    "{\"action\":\"noop\",\"reason\":\"no unique accessibility-element target\"}"
                        .to_owned(),
                final_output: None,
                planner_task: None,
                internal: false,
            }
        } else if skip_vision_grounding {
            PlannerTurn {
                action: PlannedAction::Noop {
                    reason: Some(
                        "visual frame is unchanged since the previous vision-grounding attempt"
                            .to_owned(),
                    ),
                },
                raw_content: "{\"action\":\"noop\",\"reason\":\"visual frame unchanged since previous grounding attempt\"}"
                    .to_owned(),
                final_output: None,
                planner_task: None,
            internal: false,
            }
        } else {
            if planner.is_none() {
                if planner_backend == PlannerBackend::Llama && llama_guard.is_none() {
                    llama_guard = Some(
                        ensure_llama_server(
                            llama_url,
                            llama_server,
                            model,
                            llama_model_path,
                            llama_mmproj_path,
                            llama_image_min_tokens,
                            llama_image_max_tokens,
                        )
                        .await?,
                    );
                }
                let next_planner = match planner_backend {
                    PlannerBackend::Ollama => Planner::Ollama(OllamaPlanner::new(ollama, model)),
                    PlannerBackend::Llama => {
                        Planner::LlamaCpp(LlamaCppPlanner::new(llama_url, model))
                    }
                };
                println!(
                    "warming local planner {} via {:?} ...",
                    next_planner.model(),
                    planner_backend
                );
                let warm_started = std::time::Instant::now();
                next_planner.warm().await?;
                println!(
                    "planner warm in {:.1} ms",
                    warm_started.elapsed().as_secs_f64() * 1000.0
                );
                hud_status(&mut hud, "planner ready");
                planner = Some(next_planner);
            }
            let planner = planner
                .as_ref()
                .context("vision planner was not initialized")?;
            if ring.latest().is_some_and(|latest| {
                latest.sequence != frame.sequence || latest.digest != frame.digest
            }) {
                println!(
                    "visual observation changed while the planner was warming; replanning from the newest frame"
                );
                continue;
            }
            last_vision_digest = Some(frame.digest);
            let encode_started = std::time::Instant::now();
            let roi_encode =
                if vision_roi_enabled && !vision_roi_rejected && action_history.is_empty() {
                    visual_change_roi(&ring, &frame)
                        .and_then(|roi| crop_frame(&frame, roi.rect).map(|cropped| (roi, cropped)))
                } else {
                    None
                };
            let encode_frame = if let Some((roi, cropped)) = roi_encode {
                println!(
                    "vision ROI: crop {}x{} at ({},{}) from {}x{}",
                    roi.rect.width,
                    roi.rect.height,
                    roi.rect.x,
                    roi.rect.y,
                    frame.width,
                    frame.height
                );
                telemetry.event(
                    "vision_roi",
                    serde_json::json!({
                        "step": step,
                        "x": roi.rect.x,
                        "y": roi.rect.y,
                        "width": roi.rect.width,
                        "height": roi.rect.height,
                        "anchor_x": roi.anchor_x,
                        "anchor_y": roi.anchor_y,
                        "weight": roi.weight,
                        "density": roi.density,
                    }),
                );
                vision_roi = Some(roi);
                cropped
            } else {
                frame.clone()
            };
            let jpeg =
                tokio::task::spawn_blocking(move || encode_frame_jpeg(&encode_frame, 70)).await??;
            encode_ms = encode_started.elapsed().as_secs_f64() * 1000.0;
            jpeg_len = jpeg.len();
            let jpeg_base64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
            planner_started = std::time::Instant::now();
            match plan_turn(
                planner,
                &current_instruction,
                &action_history_text,
                &target,
                &jpeg_base64,
                basis_generation,
                Arc::clone(&ring),
                frame.clone(),
                input_state.clone(),
                input_baseline,
                Arc::clone(&hud_editing),
                &mut steering_events,
            )
            .await?
            {
                PlannerTurnOutcome::Interrupted(interrupt) => {
                    telemetry.event(
                        "control_interrupt",
                        serde_json::json!({"step": step, "kind": interrupt.to_string()}),
                    );
                    hud_status(&mut hud, &format!("stopped: {interrupt}"));
                    println!("stopped before dispatch: {interrupt}");
                    terminal = true;
                    break;
                }
                PlannerTurnOutcome::ObservationStale => {
                    telemetry.event(
                        "planner_observation_stale",
                        serde_json::json!({
                            "step": step,
                            "basis_generation": basis_generation,
                            "cancellation": "async_connection_close",
                        }),
                    );
                    println!(
                        "visual observation changed while the planner was in flight; cancelled the stale request and replanning"
                    );
                    continue;
                }
                PlannerTurnOutcome::Steered(steering) => {
                    if apply_steering_instruction(
                        &mut current_instruction,
                        steering.clone(),
                        &mut explicit_plan,
                        &mut explicit_click_wait_started,
                        &mut last_executed_action,
                        &mut last_vision_digest,
                        &mut last_ocr_digest,
                        &mut vision_roi_rejected,
                        &mut action_history,
                    ) {
                        if let Some(state) = &input_state {
                            input_baseline = Some(state.snapshot());
                        }
                        primed_ocr_turn = None;
                        println!("mid-flight steering accepted: {steering}");
                        hud_status(&mut hud, &format!("steering: {steering}"));
                        telemetry.event(
                            "mid_flight_steering",
                            serde_json::json!({
                                "step": step,
                                "instruction_len": steering.chars().count(),
                                "explicit_steps": explicit_plan.as_ref().map(|plan| plan.steps.len()),
                                "cancelled_in_flight_planner": true,
                            }),
                        );
                    }
                    continue;
                }
                PlannerTurnOutcome::Turn(turn) => turn,
            }
        };
        if let Some(roi) = vision_roi {
            let crop_point = match &turn.action {
                PlannedAction::Click { x, y } => Some((*x, *y)),
                _ => None,
            };
            if let Some((x, y)) = crop_point {
                let anchor_distance = (x - roi.anchor_x).hypot(y - roi.anchor_y);
                if anchor_distance > 0.22 {
                    telemetry.event(
                        "vision_roi_rejected",
                        serde_json::json!({
                            "step": step,
                            "crop_x": x,
                            "crop_y": y,
                            "anchor_x": roi.anchor_x,
                            "anchor_y": roi.anchor_y,
                            "anchor_distance": anchor_distance,
                            "planner_raw": turn.raw_content,
                        }),
                    );
                    println!(
                        "vision ROI rejected: planner point ({x:.3},{y:.3}) is {anchor_distance:.3} from the changed-region anchor; falling back to full-frame grounding"
                    );
                    vision_roi_rejected = true;
                    last_vision_digest = None;
                    continue;
                }
                turn.action = PlannedAction::Click {
                    x: ((roi.rect.x as f64 + x * roi.rect.width as f64) / frame.width as f64)
                        .clamp(0.0, 1.0),
                    y: ((roi.rect.y as f64 + y * roi.rect.height as f64) / frame.height as f64)
                        .clamp(0.0, 1.0),
                };
            }
        }
        let time_to_action_ms = planner_started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "step {step}: encode {encode_ms:.1} ms, planner time-to-action {time_to_action_ms:.1} ms, jpeg {} KiB",
            jpeg_len / 1024
        );
        println!("planner raw: {}", turn.raw_content);
        println!("planner action: {:?}", turn.action);
        telemetry.event(
            "planner_step",
            serde_json::json!({
                "step": step,
                "encode_ms": encode_ms,
                "planner_ms": time_to_action_ms,
                "jpeg_bytes": jpeg_len,
                "action_kind": action_kind(&turn.action),
            }),
        );

        if last_executed_action
            .as_ref()
            .is_some_and(|previous| actions_effectively_identical(previous, &turn.action))
            && matches!(
                turn.action,
                PlannedAction::Click { .. }
                    | PlannedAction::ElementPress { .. }
                    | PlannedAction::Type { .. }
                    | PlannedAction::Key { .. }
                    | PlannedAction::Scroll { .. }
            )
        {
            hud_status(
                &mut hud,
                "stopped: repeated identical physical action blocked",
            );
            println!(
                "stopped before dispatch: planner repeated the identical physical action; treating this as a verification/state-memory failure rather than risking a double-fire"
            );
            terminal = true;
            break;
        }

        if let (Some(state), Some(baseline)) = (&input_state, input_baseline) {
            let suppress_physical = hud_editing.load(std::sync::atomic::Ordering::Relaxed);
            if let Some(interrupt) =
                control_interrupt_with_suppression(state, baseline, suppress_physical)
            {
                hud_status(&mut hud, &format!("stopped: {interrupt}"));
                println!("stopped before dispatch: {interrupt}");
                terminal = true;
                break;
            }
        }

        hud_status(&mut hud, &format!("dispatching step {step}"));
        let pre_execution_frame = ring.latest();
        let mut report = executor
            .execute(
                &turn.action,
                &target,
                &ring,
                basis_generation,
                &frame,
                pixel_frame,
            )
            .await?;
        let mut execution_finished_at_ms = unix_time_ms();
        if report.status == ExecutionStatus::ConfirmationRequired {
            let confirmation_reason = report.detail.clone();
            println!("tier-2 safety pause: {confirmation_reason}");
            telemetry.event(
                "safety_confirmation_required",
                serde_json::json!({
                    "step": step,
                    "action_kind": action_kind(&turn.action),
                    "reason": confirmation_reason,
                }),
            );
            let confirmation = wait_for_hud_confirmation(
                &mut hud,
                &mut hud_events,
                input_state.as_ref(),
                input_baseline,
                Duration::from_millis(confirmation_timeout_ms),
                &confirmation_reason,
                step,
            )
            .await;
            match confirmation {
                ConfirmationOutcome::Confirmed => {
                    println!(
                        "tier-2 confirmation granted; re-verifying target state before dispatch"
                    );
                    hud_status(&mut hud, "confirmation granted; re-verifying target");
                    if let Some(state) = &input_state {
                        // Clicking Allow is intentional physical input. Reset the
                        // preemption baseline after consuming that affirmative control
                        // so it is not misread as unrelated user takeover.
                        input_baseline = Some(state.snapshot());
                    }
                    report = executor
                        .execute_confirmed(
                            &turn.action,
                            &target,
                            &ring,
                            basis_generation,
                            &frame,
                            pixel_frame,
                        )
                        .await?;
                    execution_finished_at_ms = unix_time_ms();
                    telemetry.event(
                        "safety_confirmation",
                        serde_json::json!({
                            "step": step,
                            "outcome": "confirmed",
                            "post_confirmation_status": format!("{:?}", report.status),
                        }),
                    );
                }
                ConfirmationOutcome::Stopped => {
                    println!(
                        "tier-2 confirmation interrupted by stop/abort; action not dispatched"
                    );
                    hud_status(&mut hud, "stopped during confirmation");
                    telemetry.event(
                        "safety_confirmation",
                        serde_json::json!({"step": step, "outcome": "stopped"}),
                    );
                }
                ConfirmationOutcome::Rejected(reason) => {
                    println!("tier-2 confirmation rejected: {reason}; action not dispatched");
                    hud_status(&mut hud, &format!("confirmation rejected: {reason}"));
                    telemetry.event(
                        "safety_confirmation",
                        serde_json::json!({
                            "step": step,
                            "outcome": "rejected",
                            "reason": reason,
                        }),
                    );
                }
            }
        }
        println!(
            "execution: {:?} — {} (dispatch {:?} ms)",
            report.status, report.detail, report.dispatch_latency_ms
        );
        if report.dispatch_latency_ms.is_some() {
            println!("execution_at_ms: {execution_finished_at_ms}");
        }
        telemetry.event(
            "execution",
            serde_json::json!({
                "step": step,
                "status": format!("{:?}", report.status),
                "action_kind": action_kind(&turn.action),
                "dispatch_ms": report.dispatch_latency_ms,
                "finished_at_ms": execution_finished_at_ms,
            }),
        );
        let dispatch_text = report
            .dispatch_latency_ms
            .map(|latency| format!("{latency:.1} ms"))
            .unwrap_or_else(|| "not dispatched".to_owned());
        hud_status(
            &mut hud,
            &format!(
                "step {step}: {:?} · dispatch {dispatch_text}",
                report.status
            ),
        );
        if matches!(
            report.status,
            ExecutionStatus::Executed | ExecutionStatus::Stale
        ) {
            last_vision_digest = None;
        }
        if matches!(
            report.status,
            ExecutionStatus::Executed | ExecutionStatus::Waited
        ) {
            if let Some(plan) = explicit_plan.as_mut() {
                let effect_basis = pre_execution_frame.as_ref().unwrap_or(&frame);
                if plan.note_action(&turn.action, report.status.clone(), effect_basis) {
                    println!(
                        "explicit plan advanced to step {} of {}",
                        plan.next_index,
                        plan.steps.len()
                    );
                }
            }
        }
        if report.status == ExecutionStatus::Executed {
            last_executed_action = Some(turn.action.clone());
            action_history.push(match turn.action {
                PlannedAction::Click { x, y } => format!(
                    "step {step}: click at normalized integer coordinates ({},{}) executed",
                    (x * 1000.0).round() as u32,
                    (y * 1000.0).round() as u32
                ),
                PlannedAction::ElementPress { ref label, .. } => {
                    format!("step {step}: accessibility press on `{label}` executed")
                }
                _ => format!("step {step}: {:?} executed", turn.action),
            });
        }
        if let Some(task) = turn.planner_task {
            pending_planner_finals.push(task);
        } else if let Some(output) = turn.final_output {
            println!(
                "planner final: server total {:?} ms, eval tokens {:?}",
                output.total_duration_ms, output.eval_count
            );
        }
        if !turn.internal {
            counted_steps += 1;
        }
        if report.status == ExecutionStatus::Executed
            && counted_steps < max_steps
            && explicit_plan.is_none()
            && rt_core::is_single_click_instruction(&current_instruction)
        {
            let completed = match turn.action {
                PlannedAction::ElementPress { .. } => {
                    println!(
                        "post-action evidence: accessibility press was performed; single-click instruction complete"
                    );
                    true
                }
                PlannedAction::Click { .. } => {
                    if let Some(before) = pre_execution_frame.as_ref() {
                        let changed =
                            wait_for_visual_change(&ring, before, Duration::from_millis(400)).await;
                        if changed {
                            println!(
                                "post-action evidence: visual change observed; single-click instruction complete"
                            );
                        } else {
                            println!(
                                "post-action evidence: no conclusive visual change within 400 ms"
                            );
                        }
                        changed
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if completed {
                telemetry.event(
                    "post_action_completion",
                    serde_json::json!({"step": step, "action_kind": action_kind(&turn.action)}),
                );
                terminal = true;
                break;
            }
        }
        match report.status {
            ExecutionStatus::Done
            | ExecutionStatus::Infeasible
            | ExecutionStatus::ConfirmationRequired
            | ExecutionStatus::Denied => {
                terminal = true;
                break;
            }
            ExecutionStatus::Stale => {
                println!("stale action prevented; replanning from the newest frame");
            }
            _ => {}
        }
        let mut replan_delay = Duration::from_millis(150);
        if report.status == ExecutionStatus::Waited {
            replan_delay = Duration::ZERO;
        }
        if report.status == ExecutionStatus::Noop {
            let changed = if let Some(before) = pre_execution_frame.as_ref() {
                wait_for_visual_change(&ring, before, Duration::from_millis(50)).await
            } else {
                false
            };
            replan_delay = if changed {
                Duration::ZERO
            } else {
                Duration::from_millis(20)
            };
        }
        tokio::time::sleep(replan_delay).await;
    }

    if !terminal {
        telemetry.event("terminal", serde_json::json!({"reason": "step_limit"}));
        hud_status(&mut hud, "stopped at step limit");
        println!("stopped after the bounded step limit; no further actions dispatched");
    } else {
        telemetry.event(
            "terminal",
            serde_json::json!({"reason": "completed_or_controlled_stop"}),
        );
        hud_status(&mut hud, "session finished");
    }
    for task in pending_planner_finals {
        let mut task = task;
        tokio::select! {
            result = &mut task => {
                match result {
                    Ok(Ok(output)) => println!(
                        "planner final: server total {:?} ms, eval tokens {:?}",
                        output.total_duration_ms, output.eval_count
                    ),
                    Ok(Err(error)) => println!("planner final task failed after dispatch: {error}"),
                    Err(error) => println!("planner final failed after dispatch: {error}"),
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                task.abort();
                let _ = task.await;
                println!("planner final cancelled after streaming for 500 ms after dispatch");
            }
        }
    }
    if let Some(task) = accessibility_task {
        task.abort();
    }
    heartbeat.abort();
    session.stop();
    println!("capture stopped; frames remained memory-only");
    Ok(())
}

fn normalize_ocr_words(text: &str) -> String {
    let mut out = String::new();
    let mut spacing = false;
    for ch in text.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            if spacing && !out.is_empty() {
                out.push(' ');
            }
            spacing = false;
            out.push(ch);
        } else {
            spacing = true;
        }
    }
    out
}

fn within_one_edit(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    if a_chars.len() == b_chars.len() {
        return a_chars
            .iter()
            .zip(&b_chars)
            .filter(|(left, right)| left != right)
            .count()
            == 1;
    }
    if a_chars.len().abs_diff(b_chars.len()) != 1 {
        return false;
    }
    let (shorter, longer) = if a_chars.len() < b_chars.len() {
        (&a_chars, &b_chars)
    } else {
        (&b_chars, &a_chars)
    };
    let mut left = 0;
    let mut right = 0;
    let mut edits = 0;
    while left < shorter.len() && right < longer.len() {
        if shorter[left] == longer[right] {
            left += 1;
            right += 1;
        } else {
            edits += 1;
            if edits > 1 {
                return false;
            }
            right += 1;
        }
    }
    true
}

fn ocr_match_score(instruction: &str, text: &str) -> Option<i32> {
    let normalized_text = normalize_ocr_words(text);
    let compact_text = normalized_text.replace(' ', "");
    let mut best = None;
    for candidate in rt_core::semantic_click_candidates(instruction) {
        let normalized_candidate = normalize_ocr_words(&candidate.text);
        let compact_candidate = normalized_candidate.replace(' ', "");
        if normalized_candidate.is_empty() {
            continue;
        }
        let exact = normalized_text == normalized_candidate;
        let compact_exact = compact_candidate.len() >= 4 && compact_text == compact_candidate;
        let fuzzy_exact = compact_candidate.len() >= 5
            && compact_text.len() >= 4
            && within_one_edit(&compact_text, &compact_candidate);
        if exact || compact_exact || fuzzy_exact {
            let penalty = if exact || compact_exact { 0 } else { 8 };
            let score = 150 + candidate.priority - penalty;
            best = Some(best.map_or(score, |current: i32| current.max(score)));
        }
    }
    best
}

fn ocr_center_within_change(
    item: &rt_capture::OcrBox,
    crop: PixelRect,
    raw_change: PixelRect,
) -> bool {
    let (cx, cy) = item.center();
    let inflation = 6.0;
    let x0 = raw_change.x as f64 - crop.x as f64 - inflation;
    let y0 = raw_change.y as f64 - crop.y as f64 - inflation;
    let x1 = raw_change.x as f64 + raw_change.width as f64 - crop.x as f64 + inflation;
    let y1 = raw_change.y as f64 + raw_change.height as f64 - crop.y as f64 + inflation;
    cx >= x0 && cx <= x1 && cy >= y0 && cy <= y1
}

struct OcrFastTurn {
    turn: PlannerTurn,
    ocr_ms: f64,
    box_count: usize,
    matched_text: String,
    used_roi: bool,
}

async fn recognize_frame_text(
    frame: rt_core::FramePacket,
) -> anyhow::Result<(Vec<rt_capture::OcrBox>, f64)> {
    let started = std::time::Instant::now();
    let boxes = tokio::task::spawn_blocking(move || recognize_text(&frame)).await??;
    Ok((boxes, started.elapsed().as_secs_f64() * 1000.0))
}

fn rescale_ocr_boxes(boxes: Vec<rt_capture::OcrBox>, divisor: f64) -> Vec<rt_capture::OcrBox> {
    if (divisor - 1.0).abs() < f64::EPSILON {
        return boxes;
    }
    boxes
        .into_iter()
        .map(|mut item| {
            item.x /= divisor;
            item.y /= divisor;
            item.width /= divisor;
            item.height /= divisor;
            item
        })
        .collect()
}

fn collect_ocr_matches(
    instruction: &str,
    boxes: &[rt_capture::OcrBox],
    spatial_filter: Option<(PixelRect, PixelRect)>,
) -> Vec<(i32, f32, rt_capture::OcrBox)> {
    let mut matches = Vec::new();
    for item in boxes {
        if item.confidence < 0.5 {
            continue;
        }
        let Some(score) = ocr_match_score(instruction, &item.text) else {
            continue;
        };
        if let Some((crop, raw_change)) = spatial_filter {
            if !ocr_center_within_change(item, crop, raw_change) {
                continue;
            }
        }
        matches.push((score, item.confidence, item.clone()));
    }
    matches
}

async fn ocr_fast_turn(
    instruction: &str,
    ring: &ObservationRing,
    frame: &rt_core::FramePacket,
) -> anyhow::Result<Option<OcrFastTurn>> {
    if !rt_core::is_single_click_instruction(instruction)
        || rt_core::semantic_click_candidates(instruction).is_empty()
    {
        return Ok(None);
    }
    let roi = visual_change_roi(ring, frame);
    let mut offset_x = 0;
    let mut offset_y = 0;
    let mut used_roi = false;
    let mut spatial_filter = None;
    let boxes;
    let ocr_ms;

    if let Some(roi) = roi.as_ref() {
        if let Some(cropped) = crop_frame(frame, roi.rect) {
            const ROI_OCR_UPSCALE: u32 = 2;
            let (scan_crop, ocr_scale) = match scale_frame_nearest(&cropped, ROI_OCR_UPSCALE) {
                Some(scaled) => (scaled, f64::from(ROI_OCR_UPSCALE)),
                None => (cropped, 1.0),
            };
            let (scaled_roi_boxes, roi_ocr_ms) = recognize_frame_text(scan_crop).await?;
            let roi_boxes = rescale_ocr_boxes(scaled_roi_boxes, ocr_scale);
            let roi_matches =
                collect_ocr_matches(instruction, &roi_boxes, Some((roi.rect, roi.raw_rect)));
            if !roi_matches.is_empty() {
                offset_x = roi.rect.x;
                offset_y = roi.rect.y;
                used_roi = true;
                spatial_filter = Some((roi.rect, roi.raw_rect));
                boxes = roi_boxes;
                ocr_ms = roi_ocr_ms;
            } else {
                println!(
                    "ocr fast path: no exact target in change ROI ({} boxes, {roi_ocr_ms:.1} ms); scanning full frame",
                    roi_boxes.len()
                );
                let full_frame = frame.clone();
                let scanned = recognize_frame_text(full_frame).await?;
                boxes = scanned.0;
                ocr_ms = roi_ocr_ms + scanned.1;
            }
        } else {
            let full_frame = frame.clone();
            let scanned = recognize_frame_text(full_frame).await?;
            boxes = scanned.0;
            ocr_ms = scanned.1;
        }
    } else {
        let full_frame = frame.clone();
        let scanned = recognize_frame_text(full_frame).await?;
        boxes = scanned.0;
        ocr_ms = scanned.1;
    }

    let mut matches = collect_ocr_matches(instruction, &boxes, spatial_filter);
    if matches.is_empty() {
        println!(
            "ocr fast path: no exact target text in {} boxes ({ocr_ms:.1} ms{})",
            boxes.len(),
            if used_roi { ", ROI" } else { "" }
        );
        return Ok(None);
    }
    matches.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| (b.2.width * b.2.height).total_cmp(&(a.2.width * a.2.height)))
    });
    let best_score = matches[0].0;
    let best_confidence = matches[0].1;
    let best_count = matches
        .iter()
        .filter(|(score, confidence, _)| {
            *score == best_score && (*confidence - best_confidence).abs() < 0.2
        })
        .count();
    if best_count != 1 {
        println!(
            "ocr fast path: ambiguous exact target matches ({best_count}) in {} boxes",
            boxes.len()
        );
        return Ok(None);
    }
    let (_, _, item) = matches.remove(0);
    let (cx, cy) = item.center();
    let x = ((offset_x as f64) + cx) / frame.width as f64;
    let y = ((offset_y as f64) + cy) / frame.height as f64;
    if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
        return Ok(None);
    }
    let raw_content = serde_json::json!({
        "action": "click",
        "x": x,
        "y": y,
        "ocr_text": item.text,
        "ocr_confidence": item.confidence,
    })
    .to_string();
    println!(
        "ocr fast path: `{}` center normalized ({x:.4},{y:.4}) in {ocr_ms:.1} ms{}",
        item.text,
        if used_roi { ", ROI" } else { "" }
    );
    Ok(Some(OcrFastTurn {
        turn: PlannerTurn {
            action: PlannedAction::Click { x, y },
            raw_content,
            final_output: None,
            planner_task: None,
            internal: false,
        },
        ocr_ms,
        box_count: boxes.len(),
        matched_text: item.text,
        used_roi,
    }))
}

type AccessibilityCache = Arc<Mutex<Option<(rt_core::AccessibilitySnapshot, std::time::Instant)>>>;

fn fresh_cached_accessibility(
    cache: &AccessibilityCache,
) -> Option<rt_core::AccessibilitySnapshot> {
    fresh_cached_accessibility_within(cache, Duration::from_millis(350))
}

fn fresh_cached_accessibility_within(
    cache: &AccessibilityCache,
    max_age: Duration,
) -> Option<rt_core::AccessibilitySnapshot> {
    cache.lock().ok().and_then(|guard| {
        guard.as_ref().and_then(|(snapshot, captured_at)| {
            (captured_at.elapsed() <= max_age).then(|| snapshot.clone())
        })
    })
}

fn accessibility_snapshot_sequence(snapshot_id: &str) -> Option<u64> {
    snapshot_id
        .strip_prefix('s')
        .and_then(|digits| u64::from_str_radix(digits, 16).ok())
}

fn store_accessibility_cache(cache: &AccessibilityCache, snapshot: rt_core::AccessibilitySnapshot) {
    if let Ok(mut guard) = cache.lock() {
        let should_replace = match guard.as_ref() {
            None => true,
            Some((existing, _)) => match (
                accessibility_snapshot_sequence(&snapshot.snapshot_id),
                accessibility_snapshot_sequence(&existing.snapshot_id),
            ) {
                (Some(candidate), Some(current)) => candidate >= current,
                _ => true,
            },
        };
        if should_replace {
            *guard = Some((snapshot, std::time::Instant::now()));
        }
    }
}

fn normalized_element_center(
    target: &rt_core::WindowTarget,
    frame: rt_core::ElementFrame,
) -> Option<(f64, f64)> {
    if target.bounds.width <= 0.0 || target.bounds.height <= 0.0 {
        return None;
    }
    let x = (frame.x + frame.width * 0.5 - target.bounds.x) / target.bounds.width;
    let y = (frame.y + frame.height * 0.5 - target.bounds.y) / target.bounds.height;
    ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some((x, y))
}

struct ExplicitEffectCheck {
    basis_frame: rt_core::FramePacket,
    started: std::time::Instant,
    description: String,
}

struct ExplicitTypeVerification {
    text: String,
    started: std::time::Instant,
    confirmed: bool,
}

struct ExplicitPlanRuntime {
    steps: Vec<ExplicitPlanStep>,
    next_index: usize,
    pending_effect: Option<ExplicitEffectCheck>,
    pending_type: Option<ExplicitTypeVerification>,
}

impl ExplicitPlanRuntime {
    fn new(steps: Vec<ExplicitPlanStep>) -> Self {
        Self {
            steps,
            next_index: 0,
            pending_effect: None,
            pending_type: None,
        }
    }

    fn current_click_target(&self) -> Option<&str> {
        match self.steps.get(self.next_index) {
            Some(ExplicitPlanStep::Click { target }) => Some(target),
            _ => None,
        }
    }

    fn type_verification_pending(&self) -> bool {
        self.pending_type
            .as_ref()
            .is_some_and(|verification| !verification.confirmed)
    }

    fn note_type_verification(&mut self, elements: &[rt_core::AccessibilityElement]) -> bool {
        let Some(verification) = self.pending_type.as_mut() else {
            return false;
        };
        if verification.confirmed {
            return true;
        }
        let wanted = verification.text.to_ascii_lowercase();
        if wanted.trim().is_empty() {
            verification.confirmed = true;
            return true;
        }
        let confirmed = elements.iter().any(|element| {
            let role = element.role.to_ascii_lowercase();
            let editable = matches!(
                role.as_str(),
                "axtextfield"
                    | "textfield"
                    | "axtextarea"
                    | "textarea"
                    | "axcombobox"
                    | "combobox"
                    | "axsearchfield"
                    | "searchfield"
            );
            if !editable {
                return false;
            }
            [&element.value, &element.label, &element.title]
                .into_iter()
                .flatten()
                .any(|text| text.to_ascii_lowercase().contains(&wanted))
        });
        if confirmed {
            verification.confirmed = true;
        }
        confirmed
    }

    fn note_action(
        &mut self,
        action: &PlannedAction,
        status: ExecutionStatus,
        basis_frame: &rt_core::FramePacket,
    ) -> bool {
        let Some(expected) = self.steps.get(self.next_index) else {
            return false;
        };
        let matches_expected = match (expected, action) {
            (
                ExplicitPlanStep::Click { .. },
                PlannedAction::Click { .. } | PlannedAction::ElementPress { .. },
            ) => status == ExecutionStatus::Executed,
            (ExplicitPlanStep::Type { text }, PlannedAction::Type { text: actual }) => {
                status == ExecutionStatus::Executed && text == actual
            }
            (ExplicitPlanStep::Key { key }, PlannedAction::Key { key: actual }) => {
                status == ExecutionStatus::Executed && key == actual
            }
            (
                ExplicitPlanStep::Scroll { delta_x, delta_y },
                PlannedAction::Scroll {
                    delta_x: actual_x,
                    delta_y: actual_y,
                },
            ) => {
                status == ExecutionStatus::Executed
                    && delta_x.signum() == actual_x.signum()
                    && delta_y.signum() == actual_y.signum()
            }
            (ExplicitPlanStep::Wait { ms }, PlannedAction::Wait { ms: actual_ms }) => {
                status == ExecutionStatus::Waited && ms == actual_ms
            }
            _ => false,
        };
        if !matches_expected {
            return false;
        }
        let description = format!("{:?}", action);
        self.next_index += 1;
        if let PlannedAction::Type { text } = action {
            self.pending_type = Some(ExplicitTypeVerification {
                text: text.clone(),
                started: std::time::Instant::now(),
                confirmed: false,
            });
        }
        if matches!(
            action,
            PlannedAction::Click { .. }
                | PlannedAction::ElementPress { .. }
                | PlannedAction::Type { .. }
                | PlannedAction::Key { .. }
                | PlannedAction::Scroll { .. }
        ) {
            self.pending_effect = Some(ExplicitEffectCheck {
                basis_frame: basis_frame.clone(),
                started: std::time::Instant::now(),
                description,
            });
        }
        true
    }

    fn next_turn(&mut self, ring: &ObservationRing) -> Option<PlannerTurn> {
        if let Some(verification) = self.pending_type.as_ref() {
            if verification.confirmed {
                self.pending_type = None;
            } else if verification.started.elapsed() >= Duration::from_millis(700) {
                self.pending_type = None;
            } else {
                return Some(PlannerTurn {
                    action: PlannedAction::Wait { ms: 15 },
                    raw_content: serde_json::json!({
                        "perception": "explicit_plan_type_verification",
                        "waiting_for_accessibility_value": verification.text,
                    })
                    .to_string(),
                    final_output: None,
                    planner_task: None,
                    internal: true,
                });
            }
        }
        if self.next_index >= self.steps.len() {
            let mut verification = "no physical verification required";
            if let Some(check) = self.pending_effect.as_ref() {
                let verified = ring
                    .latest()
                    .is_some_and(|latest| material_frame_change(&check.basis_frame, &latest));
                if verified {
                    verification = "final physical action produced a material visual change";
                    self.pending_effect = None;
                } else if check.started.elapsed() < Duration::from_millis(500) {
                    return Some(PlannerTurn {
                        action: PlannedAction::Wait { ms: 20 },
                        raw_content: serde_json::json!({
                            "perception": "explicit_plan_verification",
                            "waiting_for_effect": check.description,
                        })
                        .to_string(),
                        final_output: None,
                        planner_task: None,
                        internal: true,
                    });
                } else {
                    verification = "final physical action was dispatched but its visual effect was not independently confirmed within 500 ms";
                    self.pending_effect = None;
                }
            }
            return Some(PlannerTurn {
                action: PlannedAction::Done {
                    reason: Some(format!("explicit plan completed; {verification}")),
                },
                raw_content: serde_json::json!({
                    "perception": "explicit_plan",
                    "complete": true,
                    "verification": verification,
                })
                .to_string(),
                final_output: None,
                planner_task: None,
                internal: false,
            });
        }
        let (action, kind) = match self.steps.get(self.next_index)? {
            ExplicitPlanStep::Click { .. } => return None,
            ExplicitPlanStep::Type { text } => (PlannedAction::Type { text: text.clone() }, "type"),
            ExplicitPlanStep::Key { key } => (PlannedAction::Key { key: key.clone() }, "key"),
            ExplicitPlanStep::Scroll { delta_x, delta_y } => (
                PlannedAction::Scroll {
                    delta_x: *delta_x,
                    delta_y: *delta_y,
                },
                "scroll",
            ),
            ExplicitPlanStep::Wait { ms } => (PlannedAction::Wait { ms: *ms }, "wait"),
        };
        Some(PlannerTurn {
            action,
            raw_content: serde_json::json!({
                "perception": "explicit_plan",
                "kind": kind,
                "step_index": self.next_index + 1,
                "step_count": self.steps.len(),
            })
            .to_string(),
            final_output: None,
            planner_task: None,
            internal: false,
        })
    }
}

fn apply_steering_instruction(
    current_instruction: &mut String,
    steering: String,
    explicit_plan: &mut Option<ExplicitPlanRuntime>,
    explicit_click_wait_started: &mut Option<std::time::Instant>,
    last_executed_action: &mut Option<PlannedAction>,
    last_vision_digest: &mut Option<u64>,
    last_ocr_digest: &mut Option<u64>,
    vision_roi_rejected: &mut bool,
    action_history: &mut Vec<String>,
) -> bool {
    let steering = steering.trim().to_owned();
    if steering.is_empty() {
        return false;
    }
    *current_instruction = steering.clone();
    *explicit_plan = parse_explicit_plan(&steering).map(ExplicitPlanRuntime::new);
    *explicit_click_wait_started = None;
    *last_executed_action = None;
    *last_vision_digest = None;
    *last_ocr_digest = None;
    *vision_roi_rejected = false;
    action_history.push(format!("user steering: {steering}"));
    true
}

struct AccessibilityFastScan {
    snapshot: rt_core::AccessibilitySnapshot,
    turn: Option<PlannerTurn>,
}

async fn scan_accessibility_fast_path(
    driver: &CuaDriverClient,
    target: &rt_core::WindowTarget,
    instruction: &str,
    cache: Option<&AccessibilityCache>,
) -> anyhow::Result<AccessibilityFastScan> {
    let mut snapshot = match cache.and_then(fresh_cached_accessibility) {
        Some(snapshot) => snapshot,
        None => {
            let snapshot = driver.accessibility_snapshot(target, None, 250).await?;
            if let Some(cache) = cache {
                store_accessibility_cache(cache, snapshot.clone());
            }
            snapshot
        }
    };
    let candidates = rt_core::semantic_click_candidates(instruction);
    if candidates.is_empty() {
        return Ok(AccessibilityFastScan {
            snapshot,
            turn: None,
        });
    }
    let mut selected_snapshot_revision = snapshot.ui_tree_revision;
    let mut selected = find_semantic_click_match(instruction, &snapshot.elements);
    if snapshot.truncated {
        selected = None;
        for candidate in candidates.iter().take(3) {
            let query = candidate.text.replace('|', " ");
            let queried = driver
                .accessibility_snapshot(target, Some(&query), 250)
                .await?;
            if let Some(found) = find_semantic_click_match(instruction, &queried.elements) {
                selected_snapshot_revision = queried.ui_tree_revision;
                selected = Some(found);
                snapshot = queried;
                break;
            }
        }
    }
    if selected.is_none() && std::env::var_os("RT_DEBUG_SEMANTIC").is_some() {
        println!(
            "semantic debug: candidates={} textfields={:?}",
            candidates.len(),
            snapshot
                .elements
                .iter()
                .filter(|element| matches!(
                    element.role.as_str(),
                    "AXTextField" | "AXTextArea" | "AXComboBox"
                ))
                .map(|element| {
                    format!(
                        "{}:{} label={:?} web={} enabled={} actions={:?}",
                        element.element_index,
                        element.role,
                        element.label,
                        element.in_web_content,
                        element.enabled,
                        element.actions
                    )
                })
                .collect::<Vec<_>>()
        );
    }
    let turn = selected.map(|semantic| {
        let center = snapshot
            .elements
            .iter()
            .find(|element| element.element_index == semantic.element_index)
            .and_then(|element| element.frame)
            .and_then(|frame| normalized_element_center(target, frame));
        PlannerTurn {
            action: PlannedAction::ElementPress {
                element_token: semantic.element_token.clone(),
                label: semantic.label.clone(),
                ui_tree_revision: selected_snapshot_revision,
                center_x: center.map(|center| center.0),
                center_y: center.map(|center| center.1),
            },
            raw_content: serde_json::json!({
                "perception": "accessibility",
                "candidate": semantic.candidate,
                "label": semantic.label,
                "element_index": semantic.element_index,
                "score": semantic.score,
                "snapshot_id": snapshot.snapshot_id,
                "truncated": snapshot.truncated
            })
            .to_string(),
            final_output: None,
            planner_task: None,
            internal: false,
        }
    });
    Ok(AccessibilityFastScan { snapshot, turn })
}

struct DecisionFastOutcome {
    turn: Option<PlannerTurn>,
    use_vision: bool,
    note: String,
}

async fn decision_fast_turn(
    target: &rt_core::WindowTarget,
    snapshot: &rt_core::AccessibilitySnapshot,
    instruction: &str,
    action_history_text: &str,
    step: usize,
    max_steps: usize,
    client: &DecisionClient,
    include_eyes: bool,
    min_confidence: f64,
) -> anyhow::Result<DecisionFastOutcome> {
    let has_activated_target = action_history_text.contains("accessibility press")
        || action_history_text.contains("click at normalized");
    let has_completed_type =
        action_history_text.contains("Type {") || action_history_text.contains("typed ");
    let has_completed_enter = action_history_text.contains("Key { key: \"enter\"")
        || action_history_text.contains("pressed enter");
    let text_to_type = extract_text_to_type(instruction);
    let enter_after_type = text_to_type.is_some() && instruction_requests_enter(instruction);

    // Explicit click/type/enter instructions are a deterministic macro once
    // their target has been activated. The learned decision model is still
    // responsible for choosing that target; replaying the user-specified text
    // or Enter key does not need another neural inference.
    if let Some(text) = text_to_type.clone() {
        if has_activated_target && !has_completed_type {
            return Ok(DecisionFastOutcome {
                turn: Some(PlannerTurn {
                    action: PlannedAction::Type { text },
                    raw_content: serde_json::json!({
                        "perception": "decision_macro",
                        "macro": "type_after_target_activation",
                        "snapshot_id": snapshot.snapshot_id,
                    })
                    .to_string(),
                    final_output: None,
                    planner_task: None,
                    internal: false,
                }),
                use_vision: false,
                note: "decision macro: target already activated, typing requested text".to_owned(),
            });
        }
        if has_completed_type && enter_after_type && !has_completed_enter {
            return Ok(DecisionFastOutcome {
                turn: Some(PlannerTurn {
                    action: PlannedAction::Key {
                        key: "enter".to_owned(),
                    },
                    raw_content: serde_json::json!({
                        "perception": "decision_macro",
                        "macro": "enter_after_type",
                        "snapshot_id": snapshot.snapshot_id,
                    })
                    .to_string(),
                    final_output: None,
                    planner_task: None,
                    internal: false,
                }),
                use_vision: false,
                note: "decision macro: text step complete, pressing requested enter".to_owned(),
            });
        }
        if has_completed_type && enter_after_type && has_completed_enter {
            return Ok(DecisionFastOutcome {
                turn: Some(PlannerTurn {
                    action: PlannedAction::Done {
                        reason: Some(
                            "explicit click/type/enter macro completed all requested actions"
                                .to_owned(),
                        ),
                    },
                    raw_content: serde_json::json!({
                        "perception": "decision_macro",
                        "macro": "complete_after_enter",
                        "snapshot_id": snapshot.snapshot_id,
                    })
                    .to_string(),
                    final_output: None,
                    planner_task: None,
                    internal: false,
                }),
                use_vision: false,
                note: "decision macro: explicit click/type/enter sequence complete".to_owned(),
            });
        }
    }

    let type_macro_pending = text_to_type.is_some()
        && (!has_completed_type || (enter_after_type && !has_completed_enter));
    let include_type = has_activated_target && !has_completed_type;
    let include_enter = (text_to_type.is_none() || has_completed_type) && !has_completed_enter;
    let include_done = !action_history_text.is_empty() && !type_macro_pending;
    let options = build_decision_options_with_controls(
        instruction,
        &snapshot.elements,
        include_eyes,
        include_type,
        include_done,
        include_enter,
    );
    let state = serde_json::json!({
        "goal": instruction,
        "text_to_type": text_to_type,
        "app": target.app_name,
        "window": target.title,
        "step": format!("{step} of {max_steps}"),
        "history": if action_history_text.is_empty() { "No actions yet." } else { action_history_text },
        "accessibility": {
            "element_count": snapshot.elements.len(),
            "truncated": snapshot.truncated,
        },
        "controls": {
            "type_option_unlocked": include_type,
            "done_option_unlocked": include_done,
        }
    });
    let decision_started = std::time::Instant::now();
    let decision = client.choose_action(&state, &options).await?;
    let decision_ms = decision_started.elapsed().as_secs_f64() * 1000.0;
    let selected = options
        .iter()
        .find(|option| option.value == decision.value)
        .ok_or_else(|| anyhow::anyhow!("decision selected unknown option {}", decision.value))?;
    let mut ranked_probabilities = decision.probabilities.clone();
    ranked_probabilities.sort_by(|(_, a), (_, b)| b.total_cmp(a));
    let top_probabilities = ranked_probabilities
        .iter()
        .take(5)
        .map(|(value, probability)| serde_json::json!({"value": value, "probability": probability}))
        .collect::<Vec<_>>();
    let low_confidence = decision.confidence < min_confidence;
    let mut note = format!(
        "decision {} ({}) confidence {:.3} in {:.1} ms",
        selected.value, decision.symbol, decision.confidence, decision_ms
    );
    let mut use_vision = matches!(
        selected.kind,
        DecisionOptionKind::Eyes | DecisionOptionKind::Unknown
    ) || low_confidence;
    if low_confidence {
        note.push_str(&format!(
            "; below confidence floor {min_confidence:.3}, using visual fallback"
        ));
    }
    let action = match selected.kind {
        DecisionOptionKind::Element => {
            let element_index = selected
                .element_index
                .ok_or_else(|| anyhow::anyhow!("element decision omitted element index"))?;
            let element = snapshot
                .elements
                .iter()
                .find(|element| element.element_index == element_index)
                .ok_or_else(|| {
                    anyhow::anyhow!("decision element {element_index} missing from snapshot")
                })?;
            let center = element
                .frame
                .and_then(|frame| normalized_element_center(target, frame));
            PlannedAction::ElementPress {
                element_token: element.element_token.clone(),
                label: selected
                    .element_label
                    .clone()
                    .unwrap_or_else(|| element.role.clone()),
                ui_tree_revision: snapshot.ui_tree_revision,
                center_x: center.map(|center| center.0),
                center_y: center.map(|center| center.1),
            }
        }
        DecisionOptionKind::TypeText => {
            if let Some(text) = text_to_type {
                PlannedAction::Type { text }
            } else {
                use_vision = true;
                PlannedAction::Noop {
                    reason: Some("decision selected type but no text was available".to_owned()),
                }
            }
        }
        DecisionOptionKind::Enter => PlannedAction::Key {
            key: "enter".to_owned(),
        },
        DecisionOptionKind::ScrollDown => PlannedAction::Scroll {
            delta_x: 0.0,
            delta_y: 1.0,
        },
        DecisionOptionKind::ScrollUp => PlannedAction::Scroll {
            delta_x: 0.0,
            delta_y: -1.0,
        },
        DecisionOptionKind::Wait => PlannedAction::Wait { ms: 350 },
        DecisionOptionKind::Done => PlannedAction::Done {
            reason: Some("structured decision planner marked the goal complete".to_owned()),
        },
        DecisionOptionKind::Eyes | DecisionOptionKind::Unknown => PlannedAction::Noop {
            reason: Some("decision planner requested fallback".to_owned()),
        },
    };
    if use_vision && !include_eyes {
        return Ok(DecisionFastOutcome {
            turn: Some(PlannerTurn {
                action: PlannedAction::Noop {
                    reason: Some(format!(
                        "decision requested visual fallback, but vision is disabled ({note})"
                    )),
                },
                raw_content: serde_json::json!({
                    "perception": "decision",
                    "decision": decision.value,
                    "symbol": decision.symbol,
                    "confidence": decision.confidence,
                    "decision_ms": decision_ms,
                    "model_total_duration_ms": decision.total_duration_ms,
                    "prompt_eval_count": decision.prompt_eval_count,
                    "top": top_probabilities,
                    "low_confidence": low_confidence,
                    "snapshot_id": snapshot.snapshot_id,
                })
                .to_string(),
                final_output: None,
                planner_task: None,
                internal: false,
            }),
            use_vision: false,
            note,
        });
    }
    let turn = (!use_vision).then_some(PlannerTurn {
        action,
        raw_content: serde_json::json!({
            "perception": "decision",
            "decision": decision.value,
            "symbol": decision.symbol,
            "confidence": decision.confidence,
            "decision_ms": decision_ms,
            "model_total_duration_ms": decision.total_duration_ms,
            "prompt_eval_count": decision.prompt_eval_count,
            "top": top_probabilities,
            "low_confidence": low_confidence,
            "snapshot_id": snapshot.snapshot_id,
            "truncated": snapshot.truncated,
        })
        .to_string(),
        final_output: None,
        planner_task: None,
        internal: false,
    });
    Ok(DecisionFastOutcome {
        turn,
        use_vision,
        note,
    })
}

fn planner_backend_is_healthy(base_url: &str) -> bool {
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    ureq::get(&url)
        .call()
        .is_ok_and(|response| response.status() == 200)
}

struct LlamaServerGuard {
    child: Option<std::process::Child>,
}

impl Drop for LlamaServerGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

async fn ensure_decision_llama_server(
    base_url: &str,
    server_path: &std::path::Path,
    model_path: &std::path::Path,
) -> anyhow::Result<LlamaServerGuard> {
    if planner_backend_is_healthy(base_url) {
        println!("llama decision backend already healthy at {base_url}");
        return Ok(LlamaServerGuard { child: None });
    }
    if !model_path.exists() {
        anyhow::bail!(
            "decision model does not exist at {}; pass --decision-model-path",
            model_path.display()
        );
    }
    if !server_path.exists() {
        anyhow::bail!(
            "llama-server does not exist at {}; pass --llama-server or use --decision-backend ollama",
            server_path.display()
        );
    }
    let port = planner_port(base_url)?;
    println!("starting local llama decision server on 127.0.0.1:{port}");
    let log_path = std::path::Path::new("/tmp/rt-cua-decision-llama-server.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let stderr = log.try_clone()?;
    let child = std::process::Command::new(server_path)
        .arg("--model")
        .arg(model_path)
        .arg("--port")
        .arg(port.to_string())
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--no-webui")
        .arg("--offline")
        .arg("-c")
        .arg("4096")
        .arg("-np")
        .arg("1")
        .arg("--reasoning")
        .arg("off")
        .arg("--cache-type-k")
        .arg("q8_0")
        .arg("--cache-type-v")
        .arg("q8_0")
        .arg("--flash-attn")
        .arg("on")
        .arg("-b")
        .arg("1024")
        .arg("-ub")
        .arg("1024")
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(stderr)
        .spawn()?;
    let url = base_url.trim_end_matches('/').to_owned();
    let healthy = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if planner_backend_is_healthy(&url) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(75));
        }
        false
    })
    .await?;
    if !healthy {
        anyhow::bail!(
            "llama decision server did not become healthy at {base_url}; inspect {}",
            log_path.display()
        );
    }
    Ok(LlamaServerGuard { child: Some(child) })
}

async fn ensure_llama_server(
    base_url: &str,
    server_path: &std::path::Path,
    model: &str,
    explicit_model_path: Option<&std::path::Path>,
    explicit_mmproj_path: Option<&std::path::Path>,
    image_min_tokens: u32,
    image_max_tokens: u32,
) -> anyhow::Result<LlamaServerGuard> {
    if planner_backend_is_healthy(base_url) {
        println!("llama planner backend already healthy at {base_url}");
        return Ok(LlamaServerGuard { child: None });
    }
    let (model_path, projector_path) = match (explicit_model_path, explicit_mmproj_path) {
        (Some(model_path), Some(projector_path)) => {
            (model_path.to_path_buf(), projector_path.to_path_buf())
        }
        (None, None) => resolve_ollama_gguf_paths(model)?,
        _ => anyhow::bail!("--llama-model-path and --llama-mmproj-path must be supplied together"),
    };
    if !model_path.exists() {
        anyhow::bail!("llama model does not exist at {}", model_path.display());
    }
    if !projector_path.exists() {
        anyhow::bail!(
            "llama mmproj does not exist at {}",
            projector_path.display()
        );
    }
    let port = planner_port(base_url)?;
    if !server_path.exists() {
        anyhow::bail!(
            "llama-server does not exist at {}; pass --llama-server or use --planner-backend ollama",
            server_path.display()
        );
    }
    println!(
        "starting local llama planner server on 127.0.0.1:{port} (image tokens {image_min_tokens}-{image_max_tokens})"
    );
    let log_path = std::path::Path::new("/tmp/rt-cua-llama-server.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let stderr = log.try_clone()?;
    let model_name_is = |needle: &str| {
        model.to_ascii_lowercase().contains(needle)
            || model_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.to_ascii_lowercase().contains(needle))
    };
    let deixis_profile = model_name_is("deixis");
    let sico_profile = model_name_is("sico");
    let mut command = std::process::Command::new(server_path);
    command
        .arg("--model")
        .arg(model_path)
        .arg("--mmproj")
        .arg(projector_path)
        .arg("--port")
        .arg(port.to_string())
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--no-webui")
        .arg("--offline")
        .arg("-c")
        .arg("8192")
        .arg("-np")
        .arg("1");
    if sico_profile {
        command.arg("--jinja");
    } else {
        if !deixis_profile {
            command
                .arg("--no-jinja")
                .arg("--chat-template")
                .arg("chatml");
        }
        command.arg("--reasoning").arg("off");
    }
    command
        .arg("--image-min-tokens")
        .arg(image_min_tokens.to_string())
        .arg("--image-max-tokens")
        .arg(image_max_tokens.to_string())
        .arg("--cache-type-k")
        .arg("q8_0")
        .arg("--cache-type-v")
        .arg("q8_0")
        .arg("--flash-attn")
        .arg("on")
        .arg("-b")
        .arg("1024")
        .arg("-ub")
        .arg("1024")
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(stderr);
    let child = command.spawn()?;
    let url = base_url.trim_end_matches('/').to_owned();
    let healthy = tokio::task::spawn_blocking(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        while std::time::Instant::now() < deadline {
            if planner_backend_is_healthy(&url) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    })
    .await?;
    if !healthy {
        anyhow::bail!(
            "llama-server did not become healthy at {base_url}; inspect {}",
            log_path.display()
        );
    }
    Ok(LlamaServerGuard { child: Some(child) })
}

fn planner_port(base_url: &str) -> anyhow::Result<u16> {
    base_url
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|part| part.parse::<u16>().ok())
        .context("llama planner URL must be a local host:port URL")
}

fn resolve_ollama_gguf_paths(model: &str) -> anyhow::Result<(PathBuf, PathBuf)> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    let root = PathBuf::from(home).join(".ollama/models");
    let (repository, tag) = model
        .split_once(':')
        .map(|(repository, tag)| (repository, tag))
        .unwrap_or((model, "latest"));
    let manifest = if repository.contains('/') {
        root.join("manifests/registry.ollama.ai")
            .join(repository)
            .join(tag)
    } else {
        root.join("manifests/registry.ollama.ai/library")
            .join(repository)
            .join(tag)
    };
    let manifest_text = std::fs::read_to_string(&manifest).with_context(|| {
        format!(
            "failed to read Ollama manifest {}; pull the model with `ollama pull {model}`",
            manifest.display()
        )
    })?;
    let manifest_json: serde_json::Value = serde_json::from_str(&manifest_text)?;
    let layers = manifest_json
        .get("layers")
        .and_then(serde_json::Value::as_array)
        .context("Ollama manifest omitted layers")?;
    let blob = |media_type: &str| -> anyhow::Result<PathBuf> {
        let digest = layers
            .iter()
            .find(|layer| {
                layer.get("mediaType").and_then(serde_json::Value::as_str) == Some(media_type)
            })
            .and_then(|layer| layer.get("digest"))
            .and_then(serde_json::Value::as_str)
            .with_context(|| format!("Ollama manifest omitted {media_type}"))?;
        let path = root.join("blobs").join(digest.replace(':', "-"));
        if !path.exists() {
            anyhow::bail!("Ollama blob {} does not exist", path.display());
        }
        Ok(path)
    };
    Ok((
        blob("application/vnd.ollama.image.model")?,
        blob("application/vnd.ollama.image.projector")?,
    ))
}

struct PlannerTurn {
    action: PlannedAction,
    raw_content: String,
    final_output: Option<PlannerOutput>,
    planner_task: Option<JoinHandle<Result<PlannerOutput, PlannerError>>>,
    internal: bool,
}

enum PlannerTurnOutcome {
    Turn(PlannerTurn),
    Interrupted(ControlInterrupt),
    ObservationStale,
    Steered(String),
}

async fn plan_turn(
    planner: &Planner,
    instruction: &str,
    history: &str,
    target: &rt_core::WindowTarget,
    jpeg_base64: &str,
    basis_generation: u64,
    ring: Arc<ObservationRing>,
    basis_frame: rt_core::FramePacket,
    input_state: Option<Arc<InputMonitorState>>,
    input_baseline: Option<rt_input::InputSnapshot>,
    hud_editing: Arc<AtomicBool>,
    steering_events: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
) -> anyhow::Result<PlannerTurnOutcome> {
    let (updates_tx, mut updates_rx) = tokio::sync::mpsc::unbounded_channel();
    let planner = planner.clone();
    let instruction = instruction.to_owned();
    let history = history.to_owned();
    let target = target.clone();
    let jpeg_base64 = jpeg_base64.to_owned();
    let mut planner_task = tokio::spawn(async move {
        planner
            .plan_stream(
                &instruction,
                &history,
                &target,
                &jpeg_base64,
                basis_generation,
                updates_tx,
            )
            .await
    });
    let interrupt_future = async move {
        if let (Some(state), Some(baseline)) = (input_state, input_baseline) {
            wait_for_control_interrupt_with_suppression(state, baseline, Some(hud_editing)).await
        } else {
            std::future::pending().await
        }
    };
    tokio::pin!(interrupt_future);
    let visual_change_future = async move {
        loop {
            if let Some(after) = ring.latest() {
                if after.sequence > basis_frame.sequence
                    && rt_core::material_frame_change(&basis_frame, &after)
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::pin!(visual_change_future);
    let mut updates_closed = false;
    let mut steering_closed = false;
    loop {
        tokio::select! {
            result = &mut planner_task => {
                let output = result.map_err(|error| anyhow::anyhow!("planner task join failed: {error}"))??;
                return Ok(PlannerTurnOutcome::Turn(PlannerTurn {
                    raw_content: output.raw_content.clone(),
                    action: output.action.clone(),
                    final_output: Some(output),
                    planner_task: None,
            internal: false,
                }));
            }
            update = updates_rx.recv(), if !updates_closed => {
                match update {
                    Some(update) if update.op == ActionUpdateOp::Ready => {
                        match parse_planned_action(&update.fields.to_string()) {
                            Ok(action) => {
                                return Ok(PlannerTurnOutcome::Turn(PlannerTurn {
                                    action,
                                    raw_content: update.fields.to_string(),
                                    final_output: None,
                                    planner_task: Some(planner_task),
                                    internal: false,
                                }));
                            }
                            Err(error) => {
                                println!("ignoring unparseable streamed action update: {error}");
                            }
                        }
                    }
                    Some(_) => {}
                    None => updates_closed = true,
                }
            }
            steering = steering_events.recv(), if !steering_closed => {
                match steering {
                    Some(text) if !text.trim().is_empty() => {
                        planner_task.abort();
                        let _ = planner_task.await;
                        return Ok(PlannerTurnOutcome::Steered(text.trim().to_owned()));
                    }
                    Some(_) => {}
                    None => steering_closed = true,
                }
            }
            interrupt = &mut interrupt_future => {
                planner_task.abort();
                let _ = planner_task.await;
                return Ok(PlannerTurnOutcome::Interrupted(interrupt));
            }
            _ = &mut visual_change_future => {
                planner_task.abort();
                let _ = planner_task.await;
                return Ok(PlannerTurnOutcome::ObservationStale);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfirmationOutcome {
    Confirmed,
    Rejected(&'static str),
    Stopped,
}

async fn wait_for_hud_confirmation(
    hud: &mut Option<HudClient>,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<HudEvent>,
    input_state: Option<&Arc<InputMonitorState>>,
    input_baseline: Option<rt_input::InputSnapshot>,
    timeout: Duration,
    reason: &str,
    step: usize,
) -> ConfirmationOutcome {
    if hud.is_none() {
        return ConfirmationOutcome::Rejected("confirmation HUD is unavailable");
    }
    // A stale Allow click must never authorize a future sensitive action.
    while events.try_recv().is_ok() {}
    let started = std::time::Instant::now();
    loop {
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return ConfirmationOutcome::Rejected("confirmation countdown expired");
        }
        if let (Some(state), Some(baseline)) = (input_state, input_baseline) {
            if state.snapshot().abort_epoch != baseline.abort_epoch {
                return ConfirmationOutcome::Stopped;
            }
        }
        let remaining = timeout - elapsed;
        let seconds = remaining.as_secs_f64().ceil().max(1.0) as u64;
        hud_status(
            hud,
            &format!("confirm step {step}: {reason} · Allow within {seconds}s"),
        );
        let slice = remaining.min(Duration::from_millis(100));
        match tokio::time::timeout(slice, events.recv()).await {
            Ok(Some(HudEvent::Confirm)) => return ConfirmationOutcome::Confirmed,
            Ok(Some(HudEvent::Stop)) => return ConfirmationOutcome::Stopped,
            Ok(None) => return ConfirmationOutcome::Rejected("confirmation HUD closed"),
            Err(_) => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HudEvent {
    Stop,
    Confirm,
}

struct HudClient {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
}

impl HudClient {
    fn spawn(
        stop_state: Option<Arc<InputMonitorState>>,
        events: tokio::sync::mpsc::UnboundedSender<HudEvent>,
        steering_events: tokio::sync::mpsc::UnboundedSender<String>,
        editing_state: Arc<AtomicBool>,
    ) -> anyhow::Result<Self> {
        let executable = std::env::current_exe()?
            .parent()
            .ok_or_else(|| anyhow::anyhow!("current executable has no parent directory"))?
            .join("rt-hud");
        if !executable.exists() {
            anyhow::bail!(
                "{} does not exist; build the workspace with `cargo build --workspace`",
                executable.display()
            );
        }
        let mut child = std::process::Command::new(executable)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        if let (Some(stdout), Some(state)) = (child.stdout.take(), stop_state) {
            std::thread::Builder::new()
                .name("rt-hud-control".to_owned())
                .spawn(move || {
                    use std::io::BufRead;
                    let reader = std::io::BufReader::new(stdout);
                    for line in reader.lines() {
                        match line.as_deref() {
                            Ok("stop") => {
                                state.request_abort();
                                let _ = events.send(HudEvent::Stop);
                            }
                            Ok("confirm") => {
                                let _ = events.send(HudEvent::Confirm);
                            }
                            Ok("editing begin") => {
                                editing_state.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            Ok("editing end") => {
                                editing_state.store(false, std::sync::atomic::Ordering::Relaxed);
                            }
                            Ok(text) => {
                                if let Some(instruction) = text.strip_prefix("steer ") {
                                    let instruction = instruction.trim().to_owned();
                                    if !instruction.is_empty() {
                                        let _ = steering_events.send(instruction);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    editing_state.store(false, std::sync::atomic::Ordering::Relaxed);
                })?;
        }
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("failed to open rt-hud stdin"))?;
        Ok(Self { child, stdin })
    }

    fn status(&mut self, text: &str) {
        let sanitized = text.replace('\n', " ");
        let _ = writeln!(self.stdin, "status {sanitized}");
        let _ = self.stdin.flush();
    }
}

impl Drop for HudClient {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "quit");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hud_status(hud: &mut Option<HudClient>, text: &str) {
    if let Some(hud) = hud {
        hud.status(text);
    }
}

fn actions_effectively_identical(previous: &PlannedAction, candidate: &PlannedAction) -> bool {
    match (previous, candidate) {
        (PlannedAction::Click { x: px, y: py }, PlannedAction::Click { x: cx, y: cy }) => {
            // The same VLM target often jitters by a few normalized units
            // between frames. Treat close repeats as one action for double-fire
            // prevention; deliberate repeated clicks need visible evidence or a
            // changed target rather than planner jitter.
            (px - cx).abs() < 0.015 && (py - cy).abs() < 0.015
        }
        (
            PlannedAction::ElementPress {
                label: previous, ..
            },
            PlannedAction::ElementPress {
                label: candidate, ..
            },
        ) => previous == candidate,
        _ => previous == candidate,
    }
}

#[derive(Clone, Copy, Debug)]
enum ControlInterrupt {
    HumanInput,
    Abort,
    HudStop,
}

impl std::fmt::Display for ControlInterrupt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HumanInput => write!(formatter, "physical user input took priority"),
            Self::Abort => write!(formatter, "double-Esc abort"),
            Self::HudStop => write!(formatter, "HUD stop"),
        }
    }
}

fn control_interrupt(
    state: &InputMonitorState,
    baseline: rt_input::InputSnapshot,
) -> Option<ControlInterrupt> {
    control_interrupt_with_suppression(state, baseline, false)
}

fn control_interrupt_with_suppression(
    state: &InputMonitorState,
    baseline: rt_input::InputSnapshot,
    suppress_physical: bool,
) -> Option<ControlInterrupt> {
    let snapshot = state.snapshot();
    if snapshot.abort_epoch != baseline.abort_epoch {
        if snapshot.last_kind == rt_input::InputEventKind::HudStop {
            Some(ControlInterrupt::HudStop)
        } else {
            Some(ControlInterrupt::Abort)
        }
    } else if !suppress_physical && snapshot.physical_epoch != baseline.physical_epoch {
        Some(ControlInterrupt::HumanInput)
    } else {
        None
    }
}

async fn wait_for_control_interrupt_with_suppression(
    state: Arc<InputMonitorState>,
    baseline: rt_input::InputSnapshot,
    suppress_physical: Option<Arc<AtomicBool>>,
) -> ControlInterrupt {
    let mut baseline = baseline;
    loop {
        let suppress = suppress_physical
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
        if suppress {
            // Control-panel typing is intentional agent input, not unrelated
            // user takeover. Keep the physical epoch aligned while editing so
            // leaving the field does not surface the already-consumed keys as
            // a delayed interruption.
            baseline.physical_epoch = state.snapshot().physical_epoch;
        }
        if let Some(interrupt) = control_interrupt_with_suppression(&state, baseline, suppress) {
            return interrupt;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_for_first_frame(ring: &ObservationRing) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        if ring.latest().is_some() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    anyhow::bail!("timed out waiting for the first capture frame")
}

async fn choose_target(
    driver: &CuaDriverClient,
    app: Option<&str>,
    window_id: Option<u32>,
) -> anyhow::Result<rt_core::WindowTarget> {
    let windows = driver.list_windows(app).await?;
    if let Some(window_id) = window_id {
        if let Some(window) = windows.iter().find(|window| window.window_id == window_id) {
            return Ok(window.clone());
        }
        return driver
            .list_windows_including_offscreen(app)
            .await?
            .into_iter()
            .find(|window| window.window_id == window_id)
            .with_context(|| format!("window id {window_id} was not found in list_windows"));
    }
    frontmost_window(windows).ok_or_else(|| match app {
        Some(app) => anyhow::anyhow!("no visible on-screen window matched app `{app}`"),
        None => anyhow::anyhow!("no visible on-screen window found"),
    })
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::{ocr_match_score, parse_cycle_clicked_title, within_one_edit};

    #[test]
    fn one_edit_matching_accepts_single_ocr_truncation() {
        assert!(within_one_edit("targe", "target"));
        assert!(within_one_edit("target", "target"));
        assert!(!within_one_edit("tar", "target"));
        assert!(!within_one_edit("txxxe", "target"));
    }

    #[test]
    fn ocr_match_accepts_exact_and_truncated_target_text() {
        let instruction = "Click the red TARGET button once.";
        assert!(ocr_match_score(instruction, "TARGET").is_some());
        assert!(ocr_match_score(instruction, "TARGE").is_some());
        assert!(ocr_match_score(instruction, "fixture generation").is_none());
    }

    #[test]
    fn cycle_title_parser_reads_short_shown_and_clicked_timestamps() {
        assert_eq!(
            parse_cycle_clicked_title("rt-cua-c12-k34567-s34500"),
            Some((34500, 34567))
        );
        assert_eq!(parse_cycle_clicked_title("rt-cua-c12-s34500"), None);
    }
}
