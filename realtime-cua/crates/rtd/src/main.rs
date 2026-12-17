// SPDX-License-Identifier: MIT

use anyhow::Context;
use base64::Engine;
use clap::{Parser, Subcommand};
use rt_bench::latency_stats;
use rt_capture::{encode_frame_jpeg, start_window_stream, CaptureConfig};
use rt_core::ObservationRing;
use rt_driver::{frontmost_window, CuaDriverClient};
use rt_executor::{ActionExecutor, ExecutionStatus};
use rt_input::{start_input_monitor, InputMonitorState};
use rt_model::OllamaPlanner;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "rtd", about = "Realtime CUA shell prototype")]
struct Cli {
    /// cua-driver daemon socket
    #[arg(
        long,
        default_value = "~/Library/Caches/cua-driver-local/cua-driver-local.sock"
    )]
    socket: String,

    #[command(subcommand)]
    command: Command,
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
        /// Probe duration in seconds
        #[arg(long, default_value_t = 3)]
        seconds: u64,
    },
    /// Run a bounded local-model Act-mode loop against one window.
    Run {
        /// User instruction for the planner
        instruction: String,
        /// Filter by application name; strongly recommended when the terminal is frontmost
        #[arg(long)]
        app: Option<String>,
        /// Ollama model name
        #[arg(long, default_value = "qwen3-vl:2b")]
        model: String,
        /// Ollama base URL
        #[arg(long, default_value = "http://127.0.0.1:11434")]
        ollama: String,
        /// Maximum planner/action iterations
        #[arg(long, default_value_t = 4)]
        max_steps: usize,
        /// Development override: run even if the double-Esc/input tap is unavailable
        #[arg(long, default_value_t = false)]
        allow_no_input_monitor: bool,
    },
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
    let socket = expand_home(&cli.socket);
    let driver = CuaDriverClient::connect(&socket).await?;

    match cli.command {
        Command::Doctor => doctor(&driver).await,
        Command::Windows { app } => windows(&driver, app.as_deref()).await,
        Command::CaptureProbe { app, seconds } => {
            capture_probe(&driver, app.as_deref(), seconds).await
        }
        Command::Run {
            instruction,
            app,
            model,
            ollama,
            max_steps,
            allow_no_input_monitor,
        } => {
            run(
                &driver,
                &instruction,
                app.as_deref(),
                &model,
                &ollama,
                max_steps,
                allow_no_input_monitor,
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
    seconds: u64,
) -> anyhow::Result<()> {
    let target = choose_target(driver, app).await?;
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
        ring.note_verified_unchanged();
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

async fn run(
    driver: &CuaDriverClient,
    instruction: &str,
    app: Option<&str>,
    model: &str,
    ollama: &str,
    max_steps: usize,
    allow_no_input_monitor: bool,
) -> anyhow::Result<()> {
    let target = choose_target(driver, app).await?;
    println!(
        "target: {} — {} (pid {}, window {})",
        target.app_name, target.title, target.pid, target.window_id
    );
    println!("instruction: {instruction}");

    let input_monitor = match start_input_monitor() {
        Ok(monitor) => Some(monitor),
        Err(error) if allow_no_input_monitor => {
            println!("warning: input monitor unavailable ({error}); continuing without double-Esc because --allow-no-input-monitor was passed");
            None
        }
        Err(error) => {
            anyhow::bail!(
                "input monitor unavailable ({error}); grant Input Monitoring permission or pass --allow-no-input-monitor for a dev-only run"
            );
        }
    };
    let input_state = input_monitor.as_ref().map(|monitor| monitor.state());

    let ring = Arc::new(ObservationRing::new(8));
    let capture_ring = Arc::clone(&ring);
    let window_id = target.window_id;
    let session = tokio::task::spawn_blocking(move || {
        start_window_stream(window_id, CaptureConfig::default(), capture_ring)
    })
    .await??;
    let heartbeat_ring = Arc::clone(&ring);
    let heartbeat = tokio::spawn(async move {
        loop {
            heartbeat_ring.note_verified_unchanged();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });

    wait_for_first_frame(&ring).await?;
    let first = ring.latest().context("capture produced no frame")?;
    println!(
        "first frame: seq={} {}x{}, native {:.0}x{:.0}",
        first.sequence,
        first.width,
        first.height,
        first.geometry.native_width,
        first.geometry.native_height
    );

    let planner = OllamaPlanner::new(ollama, model);
    println!("warming local planner {} ...", planner.model());
    planner.warm().await?;

    let executor = ActionExecutor {
        driver,
        freshness_window: Duration::from_millis(500),
    };
    let input_baseline = input_state.as_ref().map(|state| state.snapshot());
    let mut terminal = false;
    for step in 1..=max_steps {
        let frame = ring.latest().context("capture produced no frame")?;
        let basis_generation = frame.sequence;
        let encode_started = std::time::Instant::now();
        let encode_frame = frame.clone();
        let jpeg =
            tokio::task::spawn_blocking(move || encode_frame_jpeg(&encode_frame, 70)).await??;
        let encode_ms = encode_started.elapsed().as_secs_f64() * 1000.0;
        let jpeg_base64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);

        let planner_started = std::time::Instant::now();
        let output = if let (Some(state), Some(baseline)) = (&input_state, input_baseline) {
            tokio::select! {
                output = planner.plan_once(instruction, &target, &jpeg_base64) => output?,
                interrupt = wait_for_control_interrupt(Arc::clone(state), baseline) => {
                    println!("stopped before dispatch: {interrupt}");
                    terminal = true;
                    break;
                }
            }
        } else {
            planner
                .plan_once(instruction, &target, &jpeg_base64)
                .await?
        };
        let wall_planner_ms = planner_started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "step {step}: encode {encode_ms:.1} ms, planner wall {wall_planner_ms:.1} ms (server total {:?} ms), jpeg {} KiB",
            output.total_duration_ms,
            jpeg.len() / 1024
        );
        println!("planner raw: {}", output.raw_content);
        println!("planner action: {:?}", output.action);

        if let (Some(state), Some(baseline)) = (&input_state, input_baseline) {
            if let Some(interrupt) = control_interrupt(state, baseline) {
                println!("stopped before dispatch: {interrupt}");
                terminal = true;
                break;
            }
        }

        let report = executor
            .execute(&output.action, &target, &ring, basis_generation)
            .await?;
        println!(
            "execution: {:?} — {} (dispatch {:?} ms)",
            report.status, report.detail, report.dispatch_latency_ms
        );
        match report.status {
            ExecutionStatus::Done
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
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    if !terminal {
        println!("stopped after the bounded step limit; no further actions dispatched");
    }
    heartbeat.abort();
    session.stop();
    println!("capture stopped; frames remained memory-only");
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum ControlInterrupt {
    HumanInput,
    Abort,
}

impl std::fmt::Display for ControlInterrupt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HumanInput => write!(formatter, "physical user input took priority"),
            Self::Abort => write!(formatter, "double-Esc abort"),
        }
    }
}

fn control_interrupt(
    state: &InputMonitorState,
    baseline: rt_input::InputSnapshot,
) -> Option<ControlInterrupt> {
    let snapshot = state.snapshot();
    if snapshot.abort_epoch != baseline.abort_epoch {
        Some(ControlInterrupt::Abort)
    } else if snapshot.physical_epoch != baseline.physical_epoch {
        Some(ControlInterrupt::HumanInput)
    } else {
        None
    }
}

async fn wait_for_control_interrupt(
    state: Arc<InputMonitorState>,
    baseline: rt_input::InputSnapshot,
) -> ControlInterrupt {
    loop {
        if let Some(interrupt) = control_interrupt(&state, baseline) {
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
) -> anyhow::Result<rt_core::WindowTarget> {
    let windows = driver.list_windows(app).await?;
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
