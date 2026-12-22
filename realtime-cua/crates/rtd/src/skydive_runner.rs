// SPDX-License-Identifier: MIT

//! End-to-end async runners for Open Skydive's Thin-Body / Fat-Brain split
//! plus single-command local loopback (`rtd skydive`) and hardware/model
//! diagnostics (`rtd skydive-doctor`).

use crate::active_window::{
    capture_active_context_json, capture_active_window, parse_window_target_from_context,
};
use crate::skydive_cli::{BodyArgs, BrainArgs, DoctorArgs, SkydiveArgs};
use base64::Engine;
use rt_capture::{encode_frame_jpeg, AdaptiveDamageGate, RollingVideoRing, VideoClipConfig};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use rt_capture::{CaptureConfig, CaptureTarget};
use rt_core::{
    ActionSpeed, ActionUpdate, ActionUpdateOp, BodyToBrain, BrainToBody, DesktopCommand,
    ObservationRing, OverlayCommand, Point2D, WindowBounds, WindowTarget,
};
use rt_input::{DesktopInput, InputMonitorState};
use rt_model::qwen4_stream::{
    Qwen4Config, Qwen4SessionHistory, Qwen4StreamPlanner, VisionMode, VisualInput,
};
use rt_orchestrator::{
    run_executor_actor_with_state, spawn_abort_watchdog, ActionAssembler, ActionJournal,
    AgentBrowserCliController, ApprovalReply, BodyEventSink, BrowserController,
    CuaDriverBrowserController, OverlaySink, SessionConfig,
};
use rt_overlay::{platform_overlay, OverlayBackend};
use rt_safety::{tier1_command_decision, SafetyDecision, SafetyPolicy};
use rt_transport::server::IncomingBodyPacket;
use rt_transport::{BinaryFrame, BodyClient, BrainServer};
use rt_voice::{infer_guide_intent, route_reflex, ReflexCommand};
use std::io::BufRead;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

pub fn parse_speed(value: &str) -> ActionSpeed {
    match value.trim().to_ascii_lowercase().as_str() {
        "deliberate" | "slow" => ActionSpeed::Deliberate,
        "fast" | "turbo" => ActionSpeed::Fast,
        _ => ActionSpeed::Balanced,
    }
}

/// Optional bi-directional control hooks used by `rtd launcher` so the
/// Launcher UI and the native Floating Pill (`rt-hud`) stay 100% synchronized.
#[derive(Default)]
pub struct LiveControlHooks {
    pub external_intent_rx: Option<mpsc::UnboundedReceiver<String>>,
    pub external_mode_rx: Option<mpsc::UnboundedReceiver<bool>>,
    pub external_speed_rx: Option<mpsc::UnboundedReceiver<ActionSpeed>>,
    pub external_stop_rx: Option<mpsc::UnboundedReceiver<()>>,
    pub event_tx: Option<tokio::sync::broadcast::Sender<serde_json::Value>>,
    pub launcher_url: Option<String>,
    pub custom_instructions: Option<Arc<Mutex<String>>>,
}

fn emit_launcher_event(
    tx: &Option<tokio::sync::broadcast::Sender<serde_json::Value>>,
    payload: serde_json::Value,
) {
    if let Some(sender) = tx {
        let _ = sender.send(payload);
    }
}

fn parse_vision_mode(value: &str) -> VisionMode {
    match value.trim().to_ascii_lowercase().as_str() {
        "video" | "video_url" | "clip" => VisionMode::Video,
        "image" | "image_url" | "frame" => VisionMode::Image,
        _ => VisionMode::Auto,
    }
}

fn default_cua_driver_socket() -> String {
    if cfg!(windows) {
        r"\\.\pipe\cua-driver".to_owned()
    } else {
        "/tmp/cua-driver.sock".to_owned()
    }
}

fn should_use_video_clip(
    mode: VisionMode,
    ffmpeg_ok: bool,
    ring_len: usize,
    steps_completed: u32,
    consecutive_nacks: u32,
) -> bool {
    if !ffmpeg_ok || ring_len == 0 {
        return false;
    }
    match mode {
        VisionMode::Image => false,
        VisionMode::Video => true,
        VisionMode::Auto => ring_len >= 2 && (steps_completed > 0 || consecutive_nacks > 0),
    }
}

fn encode_ring_for_turn(ring: &RollingVideoRing) -> anyhow::Result<Vec<u8>> {
    if ring.len() >= 2 {
        ring.encode_mp4()
    } else if let Some(single) = ring.latest_jpeg() {
        // Explicit `--vision-mode video` on a static 1-frame desktop: duplicate
        // the frame so ffmpeg muxes a valid 2-frame fragmented H.264 clip in RAM.
        RollingVideoRing::encode_mp4_from_jpegs(
            &[single.to_vec(), single.to_vec()],
            ring.config().encode_fps,
        )
    } else {
        anyhow::bail!("video ring is empty")
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
struct ActiveGoal {
    intent_epoch: u64,
    instruction: String,
    steps_completed: u32,
    max_steps: u32,
    consecutive_nacks: u32,
    waiting_for_post_action_frame: bool,
    last_dispatched_obs: u64,
}

#[derive(Debug)]
enum PlanEvent {
    TurnCompleted {
        intent_epoch: u64,
        user_text: String,
        image_data_url: Option<String>,
        assistant_text: String,
        commands_count: usize,
        terminal: bool,
    },
    PrewarmCompleted {
        obs_epoch: u64,
        elapsed_ms: u64,
    },
}

fn recovery_effort(consecutive_nacks: u32) -> Option<&'static str> {
    if consecutive_nacks >= 4 {
        Some("high")
    } else if consecutive_nacks >= 2 {
        Some("low")
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_plan_turn(
    planner: Qwen4StreamPlanner,
    policy: SafetyPolicy,
    active_target: WindowTarget,
    out_tx: mpsc::Sender<BrainToBody>,
    plan_tx: mpsc::UnboundedSender<PlanEvent>,
    instruction: String,
    history_text: String,
    ax_summary: String,
    session_history: Qwen4SessionHistory,
    img: Option<String>,
    video_clip: Option<RollingVideoRing>,
    video_fps: f64,
    guide_mode: bool,
    obs: u64,
    intent_epoch: u64,
    seq: u64,
    prewarmed: bool,
    reasoning_override: Option<&'static str>,
) -> tokio::task::JoinHandle<()> {
    let user_text =
        Qwen4StreamPlanner::format_user_text(&instruction, &history_text, &ax_summary, guide_mode);
    tokio::spawn(async move {
        let _ = out_tx
            .send(BrainToBody::LabelUpdated {
                label_id: format!("plan-{seq}"),
                title: if guide_mode {
                    "Guiding".to_owned()
                } else {
                    "Working".to_owned()
                },
            })
            .await;

        let (upd_tx, mut upd_rx) = mpsc::unbounded_channel::<ActionUpdate>();
        let out_fwd = out_tx.clone();
        let forwarder = tokio::spawn(async move {
            let mut saw_terminal = false;
            while let Some(update) = upd_rx.recv().await {
                if update.op == ActionUpdateOp::Ready {
                    if let Ok(cmd) = serde_json::from_value::<DesktopCommand>(update.fields.clone())
                    {
                        if matches!(
                            cmd,
                            DesktopCommand::Done { .. } | DesktopCommand::Infeasible { .. }
                        ) {
                            saw_terminal = true;
                        }
                        let verdict = tier1_command_decision(&cmd, &active_target, &policy);
                        if let SafetyDecision::Deny { reason } = verdict.decision {
                            tracing::warn!(
                                command_id = %update.command_id,
                                %reason,
                                "brain-side Tier-1 safety denied command"
                            );
                            let _ = out_fwd
                                .send(BrainToBody::SafetyFinished {
                                    check_id: update.command_id.clone(),
                                    outcome: "denied".to_owned(),
                                    explanation: Some(reason),
                                })
                                .await;
                            continue;
                        }
                    }
                    let _ = out_fwd
                        .send(BrainToBody::Commands {
                            batch_seq: seq,
                            observation_epoch: obs,
                            intent_epoch,
                            updates: vec![update],
                        })
                        .await;
                }
            }
            saw_terminal
        });

        let visual: Option<VisualInput> = if let Some(ring_snapshot) = video_clip {
            let clip_frames = ring_snapshot.len();
            let t_mux = Instant::now();
            match tokio::task::spawn_blocking(move || encode_ring_for_turn(&ring_snapshot)).await {
                Ok(Ok(mp4_bytes)) => {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&mp4_bytes);
                    tracing::debug!(
                        seq,
                        clip_frames,
                        mp4_bytes = mp4_bytes.len(),
                        mux_ms = t_mux.elapsed().as_millis() as u64,
                        fps = video_fps,
                        "encoded in-memory rolling MP4 micro-clip for native Qwen4 video_url"
                    );
                    Some(VisualInput::Video {
                        data_url: format!("data:video/mp4;base64,{b64}"),
                        fps: video_fps,
                    })
                }
                Ok(Err(err)) => {
                    tracing::warn!(%err, "rolling MP4 encode failed; falling back to image_url");
                    img.as_ref().map(|url| VisualInput::Image {
                        data_url: url.clone(),
                    })
                }
                Err(err) => {
                    tracing::warn!(%err, "rolling MP4 worker join failed; falling back to image_url");
                    img.as_ref().map(|url| VisualInput::Image {
                        data_url: url.clone(),
                    })
                }
            }
        } else {
            img.as_ref().map(|url| VisualInput::Image {
                data_url: url.clone(),
            })
        };
        let visual_kind = match &visual {
            Some(VisualInput::Video { .. }) => "video_url",
            Some(VisualInput::Image { .. }) => "image_url",
            None => "text_only",
        };

        let started = Instant::now();
        let (assistant_text, commands_count) = match planner
            .plan_stream_with_visual(
                &instruction,
                &history_text,
                &ax_summary,
                visual.as_ref(),
                guide_mode,
                obs,
                Some(&session_history),
                reasoning_override,
                upd_tx,
            )
            .await
        {
            Ok(output) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let cmd_count = output.commands.len();
                if cmd_count == 0 {
                    tracing::warn!(
                        seq,
                        visual_kind,
                        elapsed_ms,
                        raw_text = %output.raw_text,
                        "qwen4 returned zero parseable DesktopCommands"
                    );
                } else {
                    tracing::info!(
                        seq,
                        visual_kind,
                        prewarmed,
                        commands = cmd_count,
                        ttfa_ms = ?output.first_cmd_ms,
                        elapsed_ms,
                        prompt_tokens = ?output.prompt_tokens,
                        completion_tokens = ?output.completion_tokens,
                        "qwen4 stream turn completed"
                    );
                }
                let _ = out_tx
                    .send(BrainToBody::TurnTelemetry {
                        batch_seq: seq,
                        visual_kind: visual_kind.to_owned(),
                        elapsed_ms,
                        ttfa_ms: output.first_cmd_ms,
                        prompt_tokens: output.prompt_tokens,
                        completion_tokens: output.completion_tokens,
                        prewarmed,
                    })
                    .await;
                (output.raw_text, cmd_count)
            }
            Err(err) => {
                tracing::warn!(%err, visual_kind, "qwen4 stream planner error");
                let _ = out_tx
                    .send(BrainToBody::Error {
                        code: "planner_error".to_owned(),
                        message: err.to_string(),
                    })
                    .await;
                (String::new(), 0)
            }
        };
        let terminal = forwarder.await.unwrap_or(false);
        let _ = plan_tx.send(PlanEvent::TurnCompleted {
            intent_epoch,
            user_text,
            image_data_url: img,
            assistant_text,
            commands_count,
            terminal,
        });
    })
}

/// Runs the Fat Brain server (typically on the RTX 5080 PC).
pub async fn run_brain(args: BrainArgs) -> anyhow::Result<()> {
    let bind_addr = args.bind_addr();
    let server = BrainServer::bind(&bind_addr).await?;
    tracing::info!(addr = %bind_addr, "Open Skydive brain server listening");
    run_brain_on_server(server, args).await
}

pub async fn run_brain_on_server(server: BrainServer, args: BrainArgs) -> anyhow::Result<()> {
    let qwen_cfg = Qwen4Config {
        host: args.qwen4_host.clone(),
        port: args.qwen4_port,
        use_tls: args.qwen4_tls,
        model: args.qwen4_model.clone(),
        api_key: args.api_key.clone(),
        reasoning_effort: args.reasoning_effort.clone(),
        ..Qwen4Config::default()
    };
    let planner = Qwen4StreamPlanner::new(qwen_cfg);
    // Warm up SYSTEM_PROMPT in Basalt's KV prefix cache immediately while capture/HUD initialize.
    {
        let boot_planner = planner.clone();
        tokio::spawn(async move {
            match boot_planner.prewarm_visual(None, None).await {
                Ok(ms) => tracing::debug!(elapsed_ms = ms, "pre-warmed SYSTEM_PROMPT KV prefix"),
                Err(err) => tracing::debug!(%err, "background SYSTEM_PROMPT pre-warm skipped"),
            }
        });
    }
    let vision_mode = parse_vision_mode(&args.vision_mode);
    let video_fps = if args.video_fps.is_finite() && args.video_fps > 0.0 {
        args.video_fps
    } else {
        2.0
    };
    // Match MP4 encode_fps to the video_url sampling fps so Basalt decodes
    // every frame in the rolling clip and never drops the newest frame.
    let encode_fps = video_fps.round().clamp(1.0, 10.0) as u32;
    let video_fps = f64::from(encode_fps);
    let ffmpeg_ok = RollingVideoRing::ffmpeg_available();
    tracing::info!(
        ?vision_mode,
        video_fps,
        encode_fps,
        ffmpeg_ok,
        "brain visual pipeline configured"
    );
    let safety_policy = SafetyPolicy {
        blocked_apps: args.blocked_apps.clone(),
        confirm_apps: args.confirm_apps.clone(),
        confirm_labels: Vec::new(),
    };

    loop {
        let mut conn = server.accept().await?;
        let session_id = format!("skydive-{}", unix_ms());
        conn.send(&BrainToBody::SessionCreated {
            session_id: session_id.clone(),
        })
        .await?;

        let mut latest_frame_data_url: Option<String> = None;
        let mut video_ring = RollingVideoRing::new(VideoClipConfig {
            max_frames: 6,
            encode_fps,
            target_fps: video_fps,
        });
        let mut latest_obs_epoch: u64 = 0;
        let mut latest_ax_summary = String::new();
        let mut latest_target = WindowTarget {
            pid: 0,
            window_id: 0,
            app_name: String::new(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 720.0,
            },
            z_index: None,
            is_on_screen: true,
            on_current_space: Some(true),
        };
        let mut current_intent_epoch: u64 = 0;
        let mut batch_seq: u64 = 0;
        // `mode_lock`: None = fully automatic intent-driven Act/Guide per turn!
        let mut mode_lock: Option<bool> = None;
        let mut guide_mode = false;
        let mut history: Vec<String> = Vec::new();
        let mut session_history = Qwen4SessionHistory::default();
        let mut active_goal: Option<ActiveGoal> = None;
        let mut inflight_plan: Option<tokio::task::JoinHandle<()>> = None;
        let mut inflight_prewarm: Option<tokio::task::JoinHandle<()>> = None;
        let mut prewarmed_obs_epoch: Option<u64> = None;
        let mut last_prewarm_started: Option<Instant> = None;
        let (out_tx, mut out_rx) = mpsc::channel::<BrainToBody>(64);
        let (plan_tx, mut plan_rx) = mpsc::unbounded_channel::<PlanEvent>();

        loop {
            tokio::select! {
                Some(outgoing) = out_rx.recv() => {
                    if let Err(err) = conn.send(&outgoing).await {
                        tracing::warn!(%err, "failed sending BrainToBody message");
                        break;
                    }
                }
                Some(plan_ev) = plan_rx.recv() => {
                    match plan_ev {
                        PlanEvent::PrewarmCompleted { obs_epoch, elapsed_ms } => {
                            inflight_prewarm = None;
                            prewarmed_obs_epoch = Some(obs_epoch);
                            tracing::debug!(obs_epoch, elapsed_ms, "speculative KV vision pre-warm hot");
                        }
                        PlanEvent::TurnCompleted { intent_epoch, user_text, image_data_url, assistant_text, commands_count, terminal } => {
                            inflight_plan = None;
                            // Never poison session_history with zero-command or empty turns.
                            if commands_count > 0 && !assistant_text.trim().is_empty() {
                                session_history.push_turn(user_text, image_data_url, assistant_text);
                            }
                            if let Some(goal) = active_goal.as_mut() {
                                if goal.intent_epoch == intent_epoch {
                                    if terminal || commands_count == 0 || goal.steps_completed >= goal.max_steps {
                                        active_goal = None;
                                        let _ = out_tx.send(BrainToBody::LabelUpdated {
                                            label_id: "goal-done".to_owned(),
                                            title: "Listening".to_owned(),
                                        }).await;
                                    } else if goal.waiting_for_post_action_frame && latest_obs_epoch > goal.last_dispatched_obs {
                                        goal.waiting_for_post_action_frame = false;
                                        goal.last_dispatched_obs = latest_obs_epoch;
                                        batch_seq += 1;
                                        let clip = should_use_video_clip(
                                            vision_mode,
                                            ffmpeg_ok,
                                            video_ring.len(),
                                            goal.steps_completed,
                                            goal.consecutive_nacks,
                                        )
                                        .then(|| video_ring.clone());
                                        let is_warm = clip.is_none() && prewarmed_obs_epoch == Some(latest_obs_epoch);
                                        inflight_plan = Some(spawn_plan_turn(
                                            planner.clone(),
                                            safety_policy.clone(),
                                            latest_target.clone(),
                                            out_tx.clone(),
                                            plan_tx.clone(),
                                            goal.instruction.clone(),
                                            history.join("\n"),
                                            latest_ax_summary.clone(),
                                            session_history.clone(),
                                            latest_frame_data_url.clone(),
                                            clip,
                                            video_fps,
                                            guide_mode,
                                            latest_obs_epoch,
                                            goal.intent_epoch,
                                            batch_seq,
                                            is_warm,
                                            recovery_effort(goal.consecutive_nacks),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                incoming = conn.recv() => {
                    match incoming {
                        Ok(Some(IncomingBodyPacket::Binary(frame))) => {
                            latest_obs_epoch = frame.observation_epoch;
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.payload);
                            latest_frame_data_url = Some(format!("data:image/jpeg;base64,{b64}"));
                            video_ring.push_jpeg(frame.payload);

                            if inflight_plan.is_none() {
                                if let Some(goal) = active_goal.as_mut() {
                                    if goal.waiting_for_post_action_frame
                                        && latest_obs_epoch > goal.last_dispatched_obs
                                        && goal.steps_completed < goal.max_steps
                                    {
                                        goal.waiting_for_post_action_frame = false;
                                        goal.last_dispatched_obs = latest_obs_epoch;
                                        batch_seq += 1;
                                        let clip = should_use_video_clip(
                                            vision_mode,
                                            ffmpeg_ok,
                                            video_ring.len(),
                                            goal.steps_completed,
                                            goal.consecutive_nacks,
                                        )
                                        .then(|| video_ring.clone());
                                        let is_warm = clip.is_none() && prewarmed_obs_epoch == Some(latest_obs_epoch);
                                        inflight_plan = Some(spawn_plan_turn(
                                            planner.clone(),
                                            safety_policy.clone(),
                                            latest_target.clone(),
                                            out_tx.clone(),
                                            plan_tx.clone(),
                                            goal.instruction.clone(),
                                            history.join("\n"),
                                            latest_ax_summary.clone(),
                                            session_history.clone(),
                                            latest_frame_data_url.clone(),
                                            clip,
                                            video_fps,
                                            guide_mode,
                                            latest_obs_epoch,
                                            goal.intent_epoch,
                                            batch_seq,
                                            is_warm,
                                            recovery_effort(goal.consecutive_nacks),
                                        ));
                                    }
                                } else if vision_mode != VisionMode::Video {
                                    // Idle speculative KV pre-warm: pre-encode the current screen
                                    // frame into Basalt's NVFP4 KV prefix cache while the user
                                    // types/speaks so Turn 1 TTFA drops ~5x (to ~120 ms).
                                    let should_warm = inflight_prewarm.is_none()
                                        && last_prewarm_started
                                            .map(|t| t.elapsed() >= Duration::from_millis(900))
                                            .unwrap_or(true);
                                    if should_warm {
                                        if let Some(url) = latest_frame_data_url.clone() {
                                            last_prewarm_started = Some(Instant::now());
                                            let warm_planner = planner.clone();
                                            let warm_hist = session_history.clone();
                                            let warm_tx = plan_tx.clone();
                                            let obs_snap = latest_obs_epoch;
                                            inflight_prewarm = Some(tokio::spawn(async move {
                                                let vis = VisualInput::Image { data_url: url };
                                                if let Ok(ms) = warm_planner
                                                    .prewarm_visual(Some(&vis), Some(&warm_hist))
                                                    .await
                                                {
                                                    let _ = warm_tx.send(PlanEvent::PrewarmCompleted {
                                                        obs_epoch: obs_snap,
                                                        elapsed_ms: ms,
                                                    });
                                                }
                                            }));
                                        }
                                    }
                                }
                            }
                        }
                        Ok(Some(IncomingBodyPacket::Control(ctrl))) => {
                            match ctrl {
                                BodyToBrain::Hello { platform, display_width, display_height, scale_factor } => {
                                    tracing::info!(%platform, display_width, display_height, scale_factor, "body hello");
                                    latest_target.bounds.width = f64::from(display_width);
                                    latest_target.bounds.height = f64::from(display_height);
                                }
                                BodyToBrain::Frame { observation_epoch, payload_b64, ax_diff_json, .. } => {
                                    if observation_epoch > latest_obs_epoch {
                                        latest_obs_epoch = observation_epoch;
                                    }
                                    if let Some(b64) = payload_b64 {
                                        if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&b64) {
                                            video_ring.push_jpeg(raw);
                                        }
                                        latest_frame_data_url = Some(format!("data:image/jpeg;base64,{b64}"));
                                    }
                                    if let Some(ctx) = ax_diff_json {
                                        if let Some(target) = parse_window_target_from_context(&ctx) {
                                            latest_target = target;
                                        }
                                        latest_ax_summary = serde_json::to_string(&ctx).unwrap_or_default();
                                    }
                                }
                                BodyToBrain::ModeChanged { guide_mode: next } => {
                                    mode_lock = Some(next);
                                    guide_mode = next;
                                    tracing::info!(guide_mode, "locked brain mode");
                                }
                                BodyToBrain::SpeedChanged { speed } => {
                                    tracing::info!(?speed, "body speed changed");
                                }
                                BodyToBrain::ConfirmResponse { batch_seq: seq, command_id, approved } => {
                                    tracing::info!(seq, %command_id, approved, "confirm response noted");
                                }
                                BodyToBrain::StopRequested { reason } => {
                                    tracing::info!(%reason, "stop requested by body; aborting in-flight plan");
                                    active_goal = None;
                                    if let Some(handle) = inflight_plan.take() {
                                        handle.abort();
                                    }
                                    batch_seq += 1;
                                    let _ = out_tx.send(BrainToBody::Commands {
                                        batch_seq,
                                        observation_epoch: latest_obs_epoch,
                                        intent_epoch: current_intent_epoch,
                                        updates: vec![
                                            ready_command_update(
                                                batch_seq,
                                                "stop-release",
                                                latest_obs_epoch,
                                                DesktopCommand::ReleaseAll,
                                            ),
                                            ready_command_update(
                                                batch_seq,
                                                "stop-clear-overlay",
                                                latest_obs_epoch,
                                                DesktopCommand::Overlay(OverlayCommand::ClearAll),
                                            ),
                                        ],
                                    }).await;
                                }
                                BodyToBrain::InputNack { batch_seq: nacked, reason, current_observation_epoch, .. } => {
                                    latest_obs_epoch = current_observation_epoch;
                                    tracing::info!(nacked, %reason, latest_obs_epoch, "input nacked by body");
                                    if reason.contains("physical input takeover") {
                                        // Yield immediately to the human — pause active goal until they steer again.
                                        active_goal = None;
                                        if let Some(handle) = inflight_plan.take() {
                                            handle.abort();
                                        }
                                        continue;
                                    }
                                    if let Some(goal) = active_goal.as_mut() {
                                        goal.consecutive_nacks += 1;
                                        if let Some(handle) = inflight_plan.take() {
                                            handle.abort();
                                        }
                                        if goal.steps_completed < goal.max_steps {
                                            goal.waiting_for_post_action_frame = false;
                                            goal.last_dispatched_obs = latest_obs_epoch;
                                            batch_seq += 1;
                                            let clip = should_use_video_clip(
                                                vision_mode,
                                                ffmpeg_ok,
                                                video_ring.len(),
                                                goal.steps_completed,
                                                goal.consecutive_nacks,
                                            )
                                            .then(|| video_ring.clone());
                                            let is_warm = clip.is_none() && prewarmed_obs_epoch == Some(latest_obs_epoch);
                                            inflight_plan = Some(spawn_plan_turn(
                                                planner.clone(),
                                                safety_policy.clone(),
                                                latest_target.clone(),
                                                out_tx.clone(),
                                                plan_tx.clone(),
                                                goal.instruction.clone(),
                                                history.join("\n"),
                                                latest_ax_summary.clone(),
                                                session_history.clone(),
                                                latest_frame_data_url.clone(),
                                                clip,
                                                video_fps,
                                                guide_mode,
                                                latest_obs_epoch,
                                                goal.intent_epoch,
                                                batch_seq,
                                                is_warm,
                                                recovery_effort(goal.consecutive_nacks),
                                            ));
                                        }
                                    }
                                }
                                BodyToBrain::CommandResult { command_id, status, elapsed_ms, detail, .. } => {
                                    tracing::info!(%command_id, %status, elapsed_ms = format!("{elapsed_ms:.1}"), ?detail, "executed command");
                                    let entry = match detail {
                                        Some(d) if !d.is_empty() => {
                                            format!("{command_id}:{status} ({elapsed_ms:.1}ms) - {d}")
                                        }
                                        _ => format!("{command_id}:{status} ({elapsed_ms:.1}ms)"),
                                    };
                                    history.push(entry);
                                    if history.len() > 16 {
                                        history.remove(0);
                                    }
                                    if let Some(goal) = active_goal.as_mut() {
                                        goal.steps_completed += 1;
                                        if status == "ok" {
                                            goal.consecutive_nacks = 0;
                                        }
                                        goal.waiting_for_post_action_frame = true;
                                        if inflight_plan.is_none()
                                            && latest_obs_epoch > goal.last_dispatched_obs
                                            && goal.steps_completed < goal.max_steps
                                        {
                                            goal.waiting_for_post_action_frame = false;
                                            goal.last_dispatched_obs = latest_obs_epoch;
                                            batch_seq += 1;
                                            let clip = should_use_video_clip(
                                                vision_mode,
                                                ffmpeg_ok,
                                                video_ring.len(),
                                                goal.steps_completed,
                                                goal.consecutive_nacks,
                                            )
                                            .then(|| video_ring.clone());
                                            let is_warm = clip.is_none() && prewarmed_obs_epoch == Some(latest_obs_epoch);
                                            inflight_plan = Some(spawn_plan_turn(
                                                planner.clone(),
                                                safety_policy.clone(),
                                                latest_target.clone(),
                                                out_tx.clone(),
                                                plan_tx.clone(),
                                                goal.instruction.clone(),
                                                history.join("\n"),
                                                latest_ax_summary.clone(),
                                                session_history.clone(),
                                                latest_frame_data_url.clone(),
                                                clip,
                                                video_fps,
                                                guide_mode,
                                                latest_obs_epoch,
                                                goal.intent_epoch,
                                                batch_seq,
                                                is_warm,
                                                recovery_effort(goal.consecutive_nacks),
                                            ));
                                        }
                                    }
                                }
                                BodyToBrain::UserIntent { intent_epoch, source, text } => {
                                    current_intent_epoch = intent_epoch;
                                    tracing::info!(intent_epoch, %source, %text, "received user intent");

                                    if let Some(reflex) = route_reflex(&text) {
                                        if let Some(handle) = inflight_plan.take() {
                                            handle.abort();
                                        }
                                        batch_seq += 1;
                                        match reflex {
                                            ReflexCommand::Stop => {
                                                active_goal = None;
                                                let _ = out_tx.send(BrainToBody::Commands {
                                                    batch_seq,
                                                    observation_epoch: latest_obs_epoch,
                                                    intent_epoch,
                                                    updates: vec![
                                                        ready_command_update(
                                                            batch_seq,
                                                            "reflex-stop",
                                                            latest_obs_epoch,
                                                            DesktopCommand::ReleaseAll,
                                                        ),
                                                        ready_command_update(
                                                            batch_seq,
                                                            "reflex-stop-clear",
                                                            latest_obs_epoch,
                                                            DesktopCommand::Overlay(OverlayCommand::ClearAll),
                                                        ),
                                                    ],
                                                }).await;
                                            }
                                            ReflexCommand::EnterAutoMode => {
                                                mode_lock = None;
                                                guide_mode = false;
                                                let _ = out_tx.send(BrainToBody::LabelUpdated {
                                                    label_id: "mode".to_owned(),
                                                    title: "Auto mode active".to_owned(),
                                                }).await;
                                            }
                                            ReflexCommand::EnterGuideMode => {
                                                mode_lock = Some(true);
                                                guide_mode = true;
                                                let _ = out_tx.send(BrainToBody::LabelUpdated {
                                                    label_id: "mode".to_owned(),
                                                    title: "Guide Mode active".to_owned(),
                                                }).await;
                                            }
                                            ReflexCommand::EnterActMode => {
                                                mode_lock = Some(false);
                                                guide_mode = false;
                                                let _ = out_tx.send(BrainToBody::LabelUpdated {
                                                    label_id: "mode".to_owned(),
                                                    title: "Act Mode active".to_owned(),
                                                }).await;
                                            }
                                            ReflexCommand::ClearOverlay => {
                                                let _ = out_tx.send(BrainToBody::Commands {
                                                    batch_seq,
                                                    observation_epoch: latest_obs_epoch,
                                                    intent_epoch,
                                                    updates: vec![ready_command_update(
                                                        batch_seq,
                                                        "reflex-clear-overlay",
                                                        latest_obs_epoch,
                                                        DesktopCommand::Overlay(OverlayCommand::ClearAll),
                                                    )],
                                                }).await;
                                            }
                                            ReflexCommand::SetSpeed(new_speed) => {
                                                tracing::info!(?new_speed, "speed reflex acknowledged");
                                            }
                                        }
                                        continue;
                                    }

                                    if let Some(handle) = inflight_prewarm.take() {
                                        handle.abort();
                                    }
                                    if let Some(handle) = inflight_plan.take() {
                                        handle.abort();
                                    }
                                    // Fresh independent command: clear stale cross-goal context
                                    // so prompt_tokens stay ~1,100 and immune to history drift.
                                    if active_goal.is_none() {
                                        session_history.clear();
                                        history.clear();
                                    }
                                    // Automatic intent-driven mode: when unlocked (default),
                                    // infer Guide vs Act naturally from what the user asked!
                                    guide_mode = mode_lock.unwrap_or_else(|| infer_guide_intent(&text));
                                    batch_seq += 1;
                                    active_goal = Some(ActiveGoal {
                                        intent_epoch,
                                        instruction: text.clone(),
                                        steps_completed: 0,
                                        max_steps: 25,
                                        consecutive_nacks: 0,
                                        waiting_for_post_action_frame: false,
                                        last_dispatched_obs: latest_obs_epoch,
                                    });
                                    let clip = should_use_video_clip(
                                        vision_mode,
                                        ffmpeg_ok,
                                        video_ring.len(),
                                        0,
                                        0,
                                    )
                                    .then(|| video_ring.clone());
                                    let is_warm = clip.is_none() && prewarmed_obs_epoch == Some(latest_obs_epoch);
                                    inflight_plan = Some(spawn_plan_turn(
                                        planner.clone(),
                                        safety_policy.clone(),
                                        latest_target.clone(),
                                        out_tx.clone(),
                                        plan_tx.clone(),
                                        text,
                                        history.join("\n"),
                                        latest_ax_summary.clone(),
                                        session_history.clone(),
                                        latest_frame_data_url.clone(),
                                        clip,
                                        video_fps,
                                        guide_mode,
                                        latest_obs_epoch,
                                        intent_epoch,
                                        batch_seq,
                                        is_warm,
                                        None,
                                    ));
                                }
                            }
                        }
                        Ok(None) => {
                            tracing::info!(%session_id, "body disconnected");
                            break;
                        }
                        Err(err) => {
                            tracing::warn!(%err, "brain recv error");
                            break;
                        }
                    }
                }
            }
        }
        if let Some(handle) = inflight_plan.take() {
            handle.abort();
        }
        if let Some(handle) = inflight_prewarm.take() {
            handle.abort();
        }
    }
}

fn ready_command_update(
    batch_seq: u64,
    command_id: &str,
    obs_epoch: u64,
    cmd: DesktopCommand,
) -> ActionUpdate {
    let value = serde_json::to_value(&cmd).unwrap_or_else(|_| serde_json::json!({}));
    let kind = value
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    ActionUpdate::new(
        batch_seq,
        command_id,
        ActionUpdateOp::Ready,
        kind,
        value,
        Some(obs_epoch),
    )
}

struct OverlayAdapter<B: OverlayBackend> {
    backend: Arc<B>,
}

impl<B: OverlayBackend> OverlaySink for OverlayAdapter<B> {
    fn apply_overlay(&self, cmd: OverlayCommand) {
        self.backend.apply(cmd);
    }

    fn move_virtual_cursor(&self, to: Point2D, glide_ms: u64) {
        self.backend.move_virtual_cursor(to, glide_ms);
    }

    fn pulse_click(&self, at: Point2D) {
        self.backend.pulse_click(at);
    }
}

struct ChannelBodyEventSink {
    tx: mpsc::UnboundedSender<BodyToBrain>,
    hud_tx: mpsc::UnboundedSender<String>,
    force_frame: Arc<Mutex<bool>>,
}

impl BodyEventSink for ChannelBodyEventSink {
    fn send_body_event(&self, event: BodyToBrain) {
        let _ = self.tx.send(event);
    }

    fn force_next_frame(&self) {
        if let Ok(mut guard) = self.force_frame.lock() {
            *guard = true;
        }
    }

    fn active_window_target(&self) -> Option<WindowTarget> {
        capture_active_window()
    }

    fn notify_hud(&self, command: String) {
        let _ = self.hud_tx.send(command);
    }
}

fn find_hud_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let candidate = if cfg!(target_os = "windows") {
        dir.join("rt-hud.exe")
    } else {
        dir.join("rt-hud")
    };
    candidate.exists().then_some(candidate)
}

struct HudProcessHandle {
    child: tokio::process::Child,
    writer_task: tokio::task::JoinHandle<()>,
    reader_task: tokio::task::JoinHandle<()>,
}

fn spawn_hud_bridge(
    hud_tx_rx: mpsc::UnboundedReceiver<String>,
    ui_intent_tx: mpsc::UnboundedSender<(String, String)>,
    approval_tx: mpsc::UnboundedSender<ApprovalReply>,
    mode_tx: mpsc::UnboundedSender<bool>,
    speed_tx: mpsc::UnboundedSender<ActionSpeed>,
    mic_muted: Arc<std::sync::atomic::AtomicBool>,
    launcher_url: Option<String>,
    monitor: Arc<InputMonitorState>,
) -> Option<HudProcessHandle> {
    let bin = find_hud_binary()?;
    let mut child = tokio::process::Command::new(&bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    tracing::info!(path = %bin.display(), "spawned floating Skydive HUD pill");

    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;

    let writer_task = tokio::spawn(async move {
        let mut rx = hud_tx_rx;
        while let Some(line) = rx.recv().await {
            if stdin.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                break;
            }
            if stdin.flush().await.is_err() {
                break;
            }
        }
    });

    let reader_task = tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if let Some(goal) = trimmed.strip_prefix("steer ") {
                if !goal.trim().is_empty() {
                    let _ = ui_intent_tx.send(("typed".to_owned(), goal.trim().to_owned()));
                }
            } else if trimmed == "stop" {
                monitor.request_abort();
            } else if trimmed == "confirm" {
                let _ = approval_tx.send(ApprovalReply {
                    batch_seq: 0,
                    command_id: String::new(),
                    approved: true,
                });
            } else if trimmed == "editing begin" {
                monitor.set_suppress_escape_abort(true);
            } else if trimmed == "editing end" {
                monitor.set_suppress_escape_abort(false);
            } else if trimmed == "mode guide" {
                let _ = mode_tx.send(true);
            } else if trimmed == "mode act" {
                let _ = mode_tx.send(false);
            } else if let Some(val) = trimmed.strip_prefix("speed ") {
                let _ = speed_tx.send(parse_speed(val));
            } else if trimmed == "mic_toggle" || trimmed == "hotkey toggle_input" {
                let prev = mic_muted.load(std::sync::atomic::Ordering::Relaxed);
                mic_muted.store(!prev, std::sync::atomic::Ordering::Relaxed);
            } else if trimmed == "open_launcher" {
                if let Some(url) = &launcher_url {
                    crate::launcher::open_launcher_window(url);
                } else {
                    crate::launcher::spawn_detached_launcher();
                }
            }
        }
    });

    Some(HudProcessHandle {
        child,
        writer_task,
        reader_task,
    })
}

/// Runs the Thin Body client (M2 MacBook Air or Windows loopback).
pub async fn run_body(args: BodyArgs) -> anyhow::Result<()> {
    run_body_with_hooks(args, LiveControlHooks::default()).await
}

pub async fn run_body_with_hooks(
    args: BodyArgs,
    mut hooks: LiveControlHooks,
) -> anyhow::Result<()> {
    let _ = rt_capture::prepare_window_server();
    let ws_url = args.brain_ws_url();
    let mut client = BodyClient::connect(&ws_url).await?;

    let speed = parse_speed(&args.speed);
    let monitor = Arc::new(InputMonitorState::new());
    let ring = Arc::new(ObservationRing::new(8));
    let journal = Arc::new(ActionJournal::new());
    let overlay_backend = Arc::new(platform_overlay());
    let overlay_sink: Arc<dyn OverlaySink> = Arc::new(OverlayAdapter {
        backend: Arc::clone(&overlay_backend),
    });

    // Start OS-level physical mouse/keyboard & Double-Esc takeover watchdog.
    let _input_monitor_guard = match rt_input::start_input_monitor_with_state(Arc::clone(&monitor)) {
        Ok(guard) => {
            tracing::info!("global physical-input & Double-Esc watchdog active");
            Some(guard)
        }
        Err(err) => {
            tracing::warn!(%err, "global physical-input hook unavailable; continuing with HUD/CLI Stop");
            None
        }
    };

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let capture_session = {
        let cap_cfg = CaptureConfig {
            max_width: args.max_capture_width,
            fps: 10,
            queue_depth: 4,
        };
        match rt_capture::start_capture(CaptureTarget::PrimaryDisplay, cap_cfg, Arc::clone(&ring)) {
            Ok(session) => Some(session),
            Err(err) => {
                tracing::warn!(%err, "continuous capture unavailable; running without live screen uplink");
                None
            }
        }
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let capture_session: Option<rt_capture::CaptureSession> = {
        tracing::info!("Linux/headless body mode: continuous capture uplink disabled");
        None
    };

    // Derive REAL physical display dimensions & virtual-desktop origin from capture!
    let (origin_x, origin_y, display_width, display_height) = match &capture_session {
        Some(sess) => (
            f64::from(sess.origin_x),
            f64::from(sess.origin_y),
            sess.geometry.native_width.max(1.0),
            sess.geometry.native_height.max(1.0),
        ),
        None => (
            0.0,
            0.0,
            f64::from(args.max_capture_width),
            (f64::from(args.max_capture_width) * 9.0 / 16.0).round(),
        ),
    };

    if !args.no_overlay {
        overlay_backend.start_window_on_rect(
            origin_x as i32,
            origin_y as i32,
            display_width as i32,
            display_height as i32,
        );
    }

    #[cfg(target_os = "macos")]
    let input: Arc<dyn DesktopInput> = Arc::new(rt_input::MacosInput::new());
    #[cfg(target_os = "windows")]
    let input: Arc<dyn DesktopInput> = Arc::new(rt_input::WindowsInput::new());
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let input: Arc<dyn DesktopInput> = {
        tracing::info!("Linux/headless body mode: using NoopInput dry-run backend");
        Arc::new(rt_input::NoopInput::new())
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<BodyToBrain>();
    let (hud_tx, hud_rx) = mpsc::unbounded_channel::<String>();
    let (ui_intent_tx, mut ui_intent_rx) = mpsc::unbounded_channel::<(String, String)>();
    let (approval_tx, approval_rx) = mpsc::unbounded_channel::<ApprovalReply>();
    let (mode_tx, mut mode_rx) = mpsc::unbounded_channel::<bool>();
    let (speed_ev_tx, mut speed_ev_rx) = mpsc::unbounded_channel::<ActionSpeed>();
    let (live_speed_tx, live_speed_rx) = watch::channel(speed);
    let mic_muted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let force_frame = Arc::new(Mutex::new(false));
    let body_sink: Arc<dyn BodyEventSink> = Arc::new(ChannelBodyEventSink {
        tx: ev_tx,
        hud_tx: hud_tx.clone(),
        force_frame: Arc::clone(&force_frame),
    });

    let mut hud_proc = if !args.no_hud {
        spawn_hud_bridge(
            hud_rx,
            ui_intent_tx.clone(),
            approval_tx.clone(),
            mode_tx.clone(),
            speed_ev_tx.clone(),
            Arc::clone(&mic_muted),
            hooks.launcher_url.clone(),
            Arc::clone(&monitor),
        )
    } else {
        None
    };

    // Bridge external Launcher control channels into the local body channels.
    if let Some(mut ext_intent) = hooks.external_intent_rx.take() {
        let tx = ui_intent_tx.clone();
        tokio::spawn(async move {
            while let Some(goal) = ext_intent.recv().await {
                if tx.send(("typed".to_owned(), goal)).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(mut ext_mode) = hooks.external_mode_rx.take() {
        let tx = mode_tx.clone();
        let htx = hud_tx.clone();
        tokio::spawn(async move {
            while let Some(guide) = ext_mode.recv().await {
                let _ = htx.send(if guide { "mode guide" } else { "mode act" }.to_owned());
                if tx.send(guide).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(mut ext_speed) = hooks.external_speed_rx.take() {
        let tx = speed_ev_tx.clone();
        let htx = hud_tx.clone();
        tokio::spawn(async move {
            while let Some(sp) = ext_speed.recv().await {
                let name = match sp {
                    ActionSpeed::Fast => "fast",
                    ActionSpeed::Balanced => "balanced",
                    ActionSpeed::Deliberate => "deliberate",
                };
                let _ = htx.send(format!("speed {name}"));
                if tx.send(sp).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(mut ext_stop) = hooks.external_stop_rx.take() {
        let mon = Arc::clone(&monitor);
        tokio::spawn(async move {
            while ext_stop.recv().await.is_some() {
                mon.request_abort();
            }
        });
    }

    if args.guide_mode {
        let _ = hud_tx.send("mode guide".to_owned());
    }
    let _ = hud_tx.send(format!(
        "speed {}",
        match speed {
            ActionSpeed::Fast => "fast",
            ActionSpeed::Balanced => "balanced",
            ActionSpeed::Deliberate => "deliberate",
        }
    ));
    let _ = hud_tx.send(if args.voice {
        "status Listening".to_owned()
    } else {
        "status Ready".to_owned()
    });

    // Optional terminal stdin steering when not in pure one-shot goal mode.
    if args.goal.is_none() {
        let stdin_intent_tx = ui_intent_tx.clone();
        let stdin_monitor = Arc::clone(&monitor);
        let stdin_approval = approval_tx.clone();
        std::thread::Builder::new()
            .name("rtd-body-stdin".to_owned())
            .spawn(move || {
                let stdin = std::io::stdin();
                for line in stdin.lock().lines() {
                    let Ok(line) = line else { break };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("/stop") {
                        stdin_monitor.request_abort();
                    } else if trimmed.eq_ignore_ascii_case("/allow") {
                        let _ = stdin_approval.send(ApprovalReply {
                            batch_seq: 0,
                            command_id: String::new(),
                            approved: true,
                        });
                    } else {
                        let _ = stdin_intent_tx.send(("cli".to_owned(), trimmed.to_owned()));
                    }
                }
            })
            .ok();
    }

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (obs_tx, obs_rx) = watch::channel(0u64);
    let (intent_tx, intent_rx) = watch::channel(0u64);

    let browser_controller: Option<Arc<dyn BrowserController>> =
        match args.browser_fast_path.trim().to_ascii_lowercase().as_str() {
            "auto" | "cua-driver" | "cua_driver" | "driver" => {
                let sock = args
                    .cua_driver_socket
                    .clone()
                    .unwrap_or_else(default_cua_driver_socket);
                match CuaDriverBrowserController::connect(&sock).await {
                    Ok(ctrl) => {
                        tracing::info!(socket = %sock, "attached cua-driver semantic browser fast-path");
                        Some(Arc::new(ctrl) as Arc<dyn BrowserController>)
                    }
                    Err(err) => {
                        if args.browser_fast_path.eq_ignore_ascii_case("auto") {
                            tracing::debug!(socket = %sock, %err, "auto browser fast-path: cua-driver offline");
                        } else {
                            tracing::warn!(
                                socket = %sock,
                                %err,
                                "cua-driver browser fast-path unavailable; continuing without browser controller"
                            );
                        }
                        None
                    }
                }
            }
            "agent-browser" | "agent_browser" | "cli" => {
                tracing::info!("attached agent-browser CLI semantic browser fast-path");
                Some(Arc::new(AgentBrowserCliController::new()) as Arc<dyn BrowserController>)
            }
            _ => None,
        };

    let session_cfg = SessionConfig {
        speed,
        display_width,
        display_height,
        origin_x,
        origin_y,
        dry_run: args.dry_run,
        allow_shell: args.allow_shell,
        safety_policy: SafetyPolicy {
            blocked_apps: args.blocked_apps.clone(),
            confirm_apps: args.confirm_apps.clone(),
            confirm_labels: Vec::new(),
        },
        browser_controller,
        live_speed: Some(live_speed_rx),
    };

    let watchdog = spawn_abort_watchdog(
        Arc::clone(&monitor),
        Arc::clone(&input),
        Arc::clone(&body_sink),
    );
    let executor = tokio::spawn(run_executor_actor_with_state(
        cmd_rx,
        obs_rx,
        intent_rx,
        Arc::clone(&input),
        Arc::clone(&monitor),
        Arc::clone(&ring),
        overlay_sink,
        Arc::clone(&body_sink),
        Arc::clone(&journal),
        Some(approval_rx),
        session_cfg,
    ));

    client
        .send_control(&BodyToBrain::Hello {
            platform: std::env::consts::OS.to_owned(),
            display_width: display_width.round() as u32,
            display_height: display_height.round() as u32,
            scale_factor: 1.0,
        })
        .await?;
    if args.guide_mode {
        client
            .send_control(&BodyToBrain::ModeChanged { guide_mode: true })
            .await?;
    }

    let (voice_speak_tx, mut voice_tasks) = if args.voice {
        #[cfg(feature = "live-audio")]
        {
            let voice_cfg = rt_voice::VoiceEngineConfig {
                asr: rt_voice::AsrConfig {
                    host: args.asr_host.clone(),
                    port: args.asr_port,
                    ..rt_voice::AsrConfig::default()
                },
                tts: rt_voice::TtsConfig {
                    host: args.asr_host.clone(),
                    port: args.tts_port,
                    ..rt_voice::TtsConfig::default()
                },
                vad: rt_voice::VadConfig::default(),
            };
            let (mic_tx, mut mic_rx) = mpsc::channel::<Vec<i16>>(64);
            match rt_voice::audio_io::live::start_live_mic(Arc::clone(&mic_muted), mic_tx) {
                Ok(mic_stream) => {
                    let mut pipeline = rt_voice::VoicePipeline::new(voice_cfg);
                    let playback_ring = Arc::new(rt_voice::PcmPlaybackRing::new());
                    let speaker_stream = match rt_voice::audio_io::live::start_live_speaker(
                        Arc::clone(&playback_ring),
                        pipeline.barge_in_receiver(),
                    ) {
                        Ok(stream) => {
                            tracing::info!(
                                sample_rate_hz = stream.output_sample_rate_hz(),
                                "live cpal speaker playback + <1ms VAD barge-in active"
                            );
                            Some(stream)
                        }
                        Err(err) => {
                            tracing::warn!(%err, "live speaker unavailable; continuing mic-only");
                            None
                        }
                    };
                    let device_rate_hz = speaker_stream
                        .as_ref()
                        .map(|s| s.output_sample_rate_hz())
                        .unwrap_or(48_000);
                    let speaker = pipeline.speaker();
                    let (speak_tx, mut speak_rx) = mpsc::unbounded_channel::<String>();
                    let tts_speaking = Arc::new(std::sync::atomic::AtomicBool::new(false));

                    let tts_ring = Arc::clone(&playback_ring);
                    let tts_flag = Arc::clone(&tts_speaking);
                    let tts_task = tokio::spawn(async move {
                        let _keep_speaker = speaker_stream;
                        while let Some(text) = speak_rx.recv().await {
                            tts_flag.store(true, std::sync::atomic::Ordering::Release);
                            if let Err(err) = speaker
                                .speak_into_ring(&text, Arc::clone(&tts_ring), device_rate_hz)
                                .await
                            {
                                tracing::debug!(%err, "TTS utterance ended/skipped");
                            }
                            tts_flag.store(false, std::sync::atomic::Ordering::Release);
                        }
                    });

                    let voice_sink = Arc::clone(&body_sink);
                    let voice_intent_tx = ui_intent_tx.clone();
                    let voice_input = Arc::clone(&input);
                    let voice_overlay = Arc::clone(&overlay_backend);
                    let voice_hud = hud_tx.clone();
                    let voice_events = hooks.event_tx.clone();
                    let mic_tts_flag = Arc::clone(&tts_speaking);
                    let _ = voice_hud.send("status Listening".to_owned());
                    let mic_task = tokio::spawn(async move {
                        let _keep_mic = mic_stream;
                        while let Some(frame) = mic_rx.recv().await {
                            let level = rt_voice::normalized_rms_level(&frame);
                            let _ = voice_hud.send(format!("mic_level {level:.3}"));
                            if mic_tts_flag.load(std::sync::atomic::Ordering::Acquire) {
                                continue;
                            }
                            let (_vad_ev, maybe_wav) = pipeline.push_audio_frame(&frame);
                            if let Some(wav) = maybe_wav {
                                let _ = voice_hud.send("status Working".to_owned());
                                match pipeline.process_utterance_wav(&wav).await {
                                    Ok(rt_voice::VoiceTurnOutcome::Reflex(ReflexCommand::Stop)) => {
                                        let _ = voice_input.release_all();
                                        voice_overlay.apply(OverlayCommand::ClearAll);
                                        let _ = voice_hud.send("status Stopped".to_owned());
                                        let _ = voice_hud.send("toast Stopped".to_owned());
                                        voice_sink.send_body_event(BodyToBrain::StopRequested {
                                            reason: "voice reflex stop".to_owned(),
                                        });
                                    }
                                    Ok(rt_voice::VoiceTurnOutcome::Reflex(
                                        ReflexCommand::ClearOverlay,
                                    )) => {
                                        voice_overlay.apply(OverlayCommand::ClearAll);
                                        let _ = voice_hud.send("status Listening".to_owned());
                                    }
                                    Ok(rt_voice::VoiceTurnOutcome::Reflex(other)) => {
                                        tracing::info!(?other, "handled local voice reflex");
                                        let _ = voice_hud.send("status Listening".to_owned());
                                    }
                                    Ok(rt_voice::VoiceTurnOutcome::Intent { text, language }) => {
                                        let _ = voice_hud.send(format!("toast {text}"));
                                        emit_launcher_event(
                                            &voice_events,
                                            serde_json::json!({
                                                "kind": "voice_transcript",
                                                "text": text,
                                                "language": language,
                                            }),
                                        );
                                        // Route through unified intent channel so monotonic
                                        // intent_epoch & intent_tx stay 100% synchronized!
                                        let _ = voice_intent_tx.send(("voice".to_owned(), text));
                                    }
                                    Ok(rt_voice::VoiceTurnOutcome::Empty) => {
                                        let _ = voice_hud.send("status Listening".to_owned());
                                    }
                                    Err(err) => {
                                        tracing::debug!(%err, "ASR transcription skipped (endpoint offline?)");
                                        let _ = voice_hud.send("status Listening".to_owned());
                                    }
                                }
                            }
                        }
                    });
                    (Some(speak_tx), Some((mic_task, tts_task)))
                }
                Err(err) => {
                    tracing::warn!(%err, "live microphone unavailable; continuing without voice input");
                    (None, None)
                }
            }
        }
        #[cfg(not(feature = "live-audio"))]
        {
            tracing::warn!(
                "--voice requested, but binary was built without `live-audio`; rebuild with `--features live-audio` to enable cpal mic/speaker I/O"
            );
            (
                None::<mpsc::UnboundedSender<String>>,
                None::<(tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>)>,
            )
        }
    } else {
        (None, None)
    };

    let damage_gate = AdaptiveDamageGate::new(15);
    let mut capture_tick = tokio::time::interval(Duration::from_millis(10));
    capture_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut assembler = ActionAssembler::default();
    let mut next_intent_epoch = 1u64;
    let mut pending_initial_goal = args.goal.clone();
    let mut sent_initial_frame = false;
    let one_shot_deadline = if args.one_shot {
        Some(tokio::time::Instant::now() + Duration::from_secs(args.timeout_secs.max(5)))
    } else {
        None
    };

    loop {
        if let Some(deadline) = one_shot_deadline {
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!("one-shot goal timed out");
                break;
            }
        }

        tokio::select! {
            _ = capture_tick.tick() => {
                let forced = force_frame
                    .lock()
                    .map(|mut g| std::mem::replace(&mut *g, false))
                    .unwrap_or(false);
                if forced {
                    damage_gate.force_next();
                }
                if let Some(frame) = ring.latest() {
                    let _ = obs_tx.send(frame.sequence);
                    if damage_gate.should_emit(frame.digest, Instant::now()) {
                        let ax_diff_json = capture_active_context_json(
                            origin_x,
                            origin_y,
                            display_width,
                            display_height,
                        );
                        if ax_diff_json.is_some() {
                            let _ = client.send_control(&BodyToBrain::Frame {
                                observation_epoch: frame.sequence,
                                timestamp_ms: unix_ms(),
                                width: frame.width,
                                height: frame.height,
                                codec: "jpeg".to_owned(),
                                payload_b64: None,
                                ax_diff_json,
                            }).await;
                        }
                        match encode_frame_jpeg(&frame, 68) {
                            Ok(jpeg) => {
                                let bin = BinaryFrame {
                                    observation_epoch: frame.sequence,
                                    width: frame.width,
                                    height: frame.height,
                                    payload: jpeg,
                                };
                                if let Err(err) = client.send_binary_frame(&bin).await {
                                    tracing::warn!(%err, "failed sending BinaryFrame uplink");
                                    break;
                                }
                                sent_initial_frame = true;
                            }
                            Err(err) => {
                                tracing::warn!(%err, "JPEG encode failed for capture frame");
                            }
                        }
                    }
                }
                if (sent_initial_frame || capture_session.is_none()) && pending_initial_goal.is_some() {
                    if let Some(goal_text) = pending_initial_goal.take() {
                        let epoch = next_intent_epoch;
                        next_intent_epoch += 1;
                        monitor.begin_new_intent(0);
                        let _ = intent_tx.send(epoch);
                        let _ = hud_tx.send(format!("status Goal: {goal_text}"));
                        if let Err(err) = client.send_control(&BodyToBrain::UserIntent {
                            intent_epoch: epoch,
                            source: "cli".to_owned(),
                            text: goal_text,
                        }).await {
                            tracing::warn!(%err, "failed sending initial CLI goal");
                            break;
                        }
                    }
                }
            }
            Some((source, goal_text)) = ui_intent_rx.recv() => {
                let epoch = next_intent_epoch;
                next_intent_epoch += 1;
                // Re-anchor physical/abort baselines so mouse moves, clicks, or
                // prior Stop events before this command never silently drop it!
                // Give typed/clicked submits a 400ms key-up/click-release grace window.
                let grace_ms = if source == "typed" { 400 } else { 150 };
                monitor.begin_new_intent(grace_ms);
                let _ = intent_tx.send(epoch);
                let auto_guide = infer_guide_intent(&goal_text);
                let _ = hud_tx.send(if auto_guide { "mode guide" } else { "mode act" }.to_owned());
                let short_pill: String = goal_text.chars().take(28).collect();
                let _ = hud_tx.send(format!("status {short_pill}"));
                let full_goal = match &hooks.custom_instructions {
                    Some(ci_lock) => {
                        let ci = ci_lock
                            .lock()
                            .map(|g| g.trim().to_owned())
                            .unwrap_or_default();
                        if ci.is_empty() {
                            goal_text
                        } else {
                            format!("{goal_text}\nCustom instructions: {ci}")
                        }
                    }
                    None => goal_text,
                };
                if let Err(err) = client.send_control(&BodyToBrain::UserIntent {
                    intent_epoch: epoch,
                    source,
                    text: full_goal,
                }).await {
                    tracing::warn!(%err, "failed sending UserIntent");
                    break;
                }
            }
            Some(next_guide) = mode_rx.recv() => {
                emit_launcher_event(
                    &hooks.event_tx,
                    serde_json::json!({"kind": "mode", "guide_mode": next_guide}),
                );
                let _ = client.send_control(&BodyToBrain::ModeChanged { guide_mode: next_guide }).await;
            }
            Some(next_speed) = speed_ev_rx.recv() => {
                let _ = live_speed_tx.send(next_speed);
                emit_launcher_event(
                    &hooks.event_tx,
                    serde_json::json!({"kind": "speed", "speed": format!("{next_speed:?}").to_ascii_lowercase()}),
                );
                let _ = client.send_control(&BodyToBrain::SpeedChanged { speed: next_speed }).await;
            }
            Some(ev) = ev_rx.recv() => {
                if let BodyToBrain::CommandResult { command_id, status, elapsed_ms, detail, .. } = &ev {
                    if let Some(d) = detail {
                        if status == "ok" && !d.is_empty() && !d.starts_with("dry-run") {
                            let _ = hud_tx.send(format!("toast {d}"));
                        }
                    }
                    emit_launcher_event(
                        &hooks.event_tx,
                        serde_json::json!({
                            "kind": "command_result",
                            "command_id": command_id,
                            "status": status,
                            "elapsed_ms": elapsed_ms,
                            "detail": detail,
                        }),
                    );
                }
                if let Err(err) = client.send_control(&ev).await {
                    tracing::warn!(%err, "failed sending BodyToBrain event");
                    break;
                }
            }
            msg = client.recv() => {
                match msg {
                    Ok(Some(BrainToBody::SessionCreated { session_id })) => {
                        tracing::info!(%session_id, "joined brain session");
                        emit_launcher_event(
                            &hooks.event_tx,
                            serde_json::json!({"kind": "session", "session_id": session_id, "running": true}),
                        );
                    }
                    Ok(Some(BrainToBody::LabelUpdated { title, .. })) => {
                        let _ = hud_tx.send(format!("status {title}"));
                        emit_launcher_event(
                            &hooks.event_tx,
                            serde_json::json!({"kind": "status", "title": title}),
                        );
                    }
                    Ok(Some(BrainToBody::TurnTelemetry {
                        batch_seq,
                        visual_kind,
                        elapsed_ms,
                        ttfa_ms,
                        prompt_tokens,
                        completion_tokens,
                        prewarmed,
                    })) => {
                        let shown_ms = ttfa_ms.unwrap_or(elapsed_ms);
                        let _ = hud_tx.send(format!(
                            "latency {shown_ms} {visual_kind} {}",
                            if prewarmed { "1" } else { "0" }
                        ));
                        emit_launcher_event(
                            &hooks.event_tx,
                            serde_json::json!({
                                "kind": "telemetry",
                                "batch_seq": batch_seq,
                                "visual_kind": visual_kind,
                                "elapsed_ms": elapsed_ms,
                                "ttfa_ms": ttfa_ms,
                                "prompt_tokens": prompt_tokens,
                                "completion_tokens": completion_tokens,
                                "prewarmed": prewarmed,
                            }),
                        );
                    }
                    Ok(Some(BrainToBody::ConfirmRequest { reason, countdown_ms, .. })) => {
                        let _ = hud_tx.send(format!("confirm_prompt {countdown_ms} {reason}"));
                        emit_launcher_event(
                            &hooks.event_tx,
                            serde_json::json!({"kind": "confirm", "reason": reason, "countdown_ms": countdown_ms}),
                        );
                        if let Some(tx) = &voice_speak_tx {
                            let _ = tx.send(format!("Confirmation needed: {reason}"));
                        }
                    }
                    Ok(Some(BrainToBody::SafetyFinished { outcome, explanation, .. })) => {
                        if outcome == "denied" {
                            let detail = explanation.unwrap_or_else(|| "blocked by safety".to_owned());
                            let _ = hud_tx.send(format!("status Safety denied: {detail}"));
                            emit_launcher_event(
                                &hooks.event_tx,
                                serde_json::json!({"kind": "safety_denied", "detail": detail}),
                            );
                        }
                    }
                    Ok(Some(BrainToBody::Commands { intent_epoch, updates, .. })) => {
                        if intent_epoch >= *intent_tx.borrow() {
                            let _ = intent_tx.send(intent_epoch);
                        }
                        let mut saw_done = false;
                        for upd in updates {
                            if let Some(queued) = assembler.push(upd, intent_epoch) {
                                if matches!(
                                    queued.command,
                                    DesktopCommand::Done { .. } | DesktopCommand::Infeasible { .. }
                                ) {
                                    saw_done = true;
                                }
                                if cmd_tx.send(queued).await.is_err() {
                                    break;
                                }
                            }
                        }
                        if args.one_shot && saw_done {
                            // Brief flush for the final overlay draw / release without 250ms drag.
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            break;
                        }
                    }
                    Ok(Some(BrainToBody::Error { code, message })) => {
                        tracing::warn!(%code, %message, "brain reported error");
                        let _ = hud_tx.send(format!("status Error: {message}"));
                        if args.one_shot {
                            break;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        tracing::info!("brain disconnected");
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(%err, "body recv error");
                        break;
                    }
                }
            }
        }
    }

    // Reconcile any mid-flight actions on teardown/disconnect (never blindly replay).
    let uncertain = journal.reconcile_on_disconnect();
    if !uncertain.is_empty() {
        tracing::warn!(
            count = uncertain.len(),
            "reconciled in-flight actions as UncertainDisconnect on session end"
        );
    }

    let _ = hud_tx.send("quit".to_owned());
    if let Some(mut hud) = hud_proc.take() {
        hud.writer_task.abort();
        hud.reader_task.abort();
        let _ = hud.child.kill().await;
    }
    if let Some(session) = capture_session {
        session.stop();
    }
    let _ = input.release_all();
    watchdog.abort();
    if let Some((mic_task, tts_task)) = voice_tasks.take() {
        mic_task.abort();
        tts_task.abort();
    }
    drop(cmd_tx);
    let _ = executor.await;
    client.close().await;
    Ok(())
}

/// Launches Open Skydive in single-command local loopback mode (Brain + Body +
/// HUD + Overlay wired over an ephemeral localhost WebSocket).
pub async fn run_skydive(args: SkydiveArgs) -> anyhow::Result<()> {
    run_skydive_with_hooks(args, LiveControlHooks::default()).await
}

pub async fn run_skydive_with_hooks(
    args: SkydiveArgs,
    hooks: LiveControlHooks,
) -> anyhow::Result<()> {
    let _ = rt_capture::prepare_window_server();
    let server = BrainServer::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();
    tracing::info!(
        port,
        qwen4 = %format!("{}:{}", args.qwen4_host, args.qwen4_port),
        model = %args.qwen4_model,
        guide_mode = args.guide_mode,
        dry_run = args.dry_run,
        "starting unified local Open Skydive session"
    );

    let brain_args = BrainArgs {
        bind_host: "127.0.0.1".to_owned(),
        bind_port: port,
        qwen4_host: args.qwen4_host,
        qwen4_port: args.qwen4_port,
        qwen4_model: args.qwen4_model,
        asr_port: args.asr_port,
        tts_port: args.tts_port,
        api_key: args.api_key,
        qwen4_tls: args.qwen4_tls,
        reasoning_effort: args.reasoning_effort,
        vision_mode: args.vision_mode,
        video_fps: args.video_fps,
        blocked_apps: args.blocked_apps.clone(),
        confirm_apps: args.confirm_apps.clone(),
    };
    let body_args = BodyArgs {
        brain_host: "127.0.0.1".to_owned(),
        brain_port: port,
        speed: args.speed,
        guide_mode: args.guide_mode,
        dry_run: args.dry_run,
        allow_shell: args.allow_shell,
        browser_fast_path: args.browser_fast_path,
        cua_driver_socket: args.cua_driver_socket,
        max_capture_width: args.max_capture_width,
        goal: args.goal,
        one_shot: args.one_shot,
        timeout_secs: args.timeout_secs,
        no_hud: args.no_hud,
        no_overlay: args.no_overlay,
        voice: args.voice,
        asr_host: args.asr_host,
        asr_port: args.asr_port,
        tts_port: args.tts_port,
        blocked_apps: args.blocked_apps,
        confirm_apps: args.confirm_apps,
    };

    let brain_handle = tokio::spawn(async move {
        if let Err(err) = run_brain_on_server(server, brain_args).await {
            tracing::warn!(%err, "local brain task exited");
        }
    });

    let res = run_body_with_hooks(body_args, hooks).await;
    brain_handle.abort();
    res
}

/// Checks local LLM `/v1/models`, continuous screen capture, active-window
/// inspection, physical-input watchdog hook, `rt-hud` binary, and optional
/// voice endpoints, returning structured JSON checks reused by both CLI doctor
/// and the Open Skydive Launcher UI.
pub async fn collect_doctor_checks(args: &DoctorArgs) -> Vec<serde_json::Value> {
    let _ = rt_capture::prepare_window_server();
    let mut checks = Vec::<serde_json::Value>::new();

    // 1. Local LLM / Basalt / vLLM / SGLang probe
    let llm_url = format!("http://{}:{}/v1/models", args.qwen4_host, args.qwen4_port);
    let t0 = Instant::now();
    let llm_check = match ureq::get(&llm_url)
        .config()
        .timeout_global(Some(Duration::from_secs(3)))
        .build()
        .call()
    {
        Ok(mut resp) => {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let first_id = parsed
                .get("data")
                .and_then(|d| d.as_array())
                .and_then(|a| a.first())
                .and_then(|m| m.get("id"))
                .and_then(|s| s.as_str())
                .unwrap_or("unknown");
            let has_image = body.contains("\"image\"");
            let has_video = body.contains("\"video\"");
            serde_json::json!({
                "name": "llm_endpoint",
                "status": "pass",
                "url": llm_url,
                "latency_ms": t0.elapsed().as_millis() as u64,
                "model": first_id,
                "vision_image": has_image,
                "vision_video": has_video
            })
        }
        Err(err) => serde_json::json!({
            "name": "llm_endpoint",
            "status": "fail",
            "url": llm_url,
            "detail": format!("{err} (start Qwen4 35B or Mistral 5 Nano via desktop shortcut)")
        }),
    };
    let llm_has_video = llm_check
        .get("vision_video")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    checks.push(llm_check);

    // 1b. Native Qwen4 video_url micro-clip pipeline (in-memory ffmpeg + model video modality)
    let ffmpeg_ok = RollingVideoRing::ffmpeg_available();
    let video_check = if ffmpeg_ok && llm_has_video {
        serde_json::json!({
            "name": "native_video_url",
            "status": "pass",
            "ffmpeg": true,
            "model_video_modality": true,
            "detail": "in-memory H.264 micro-clip pipe ready for Qwen4 video_url"
        })
    } else if !ffmpeg_ok {
        serde_json::json!({
            "name": "native_video_url",
            "status": "warn",
            "ffmpeg": false,
            "model_video_modality": llm_has_video,
            "detail": "ffmpeg not found on PATH; --vision-mode auto/video will fall back to image_url"
        })
    } else {
        serde_json::json!({
            "name": "native_video_url",
            "status": "warn",
            "ffmpeg": true,
            "model_video_modality": false,
            "detail": "ffmpeg ready, but LLM /v1/models did not advertise 'video' input modality"
        })
    };
    checks.push(video_check);

    // 2. Continuous screen capture + JPEG encode timing
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let cap_check = {
        let ring = Arc::new(ObservationRing::new(4));
        let t_cap = Instant::now();
        match rt_capture::start_capture(
            CaptureTarget::PrimaryDisplay,
            CaptureConfig::default(),
            Arc::clone(&ring),
        ) {
            Ok(sess) => {
                let mut waited = 0u64;
                while ring.latest().is_none() && waited < 1000 {
                    std::thread::sleep(Duration::from_millis(15));
                    waited += 15;
                }
                let frame_info = ring.latest().map(|f| {
                    let t_enc = Instant::now();
                    let jpeg_bytes = encode_frame_jpeg(&f, 75).map(|b| b.len()).unwrap_or(0);
                    (
                        f.width,
                        f.height,
                        jpeg_bytes,
                        t_enc.elapsed().as_millis() as u64,
                    )
                });
                let origin = (sess.origin_x, sess.origin_y);
                let native = (sess.geometry.native_width, sess.geometry.native_height);
                sess.stop();
                match frame_info {
                    Some((w, h, jpeg_bytes, encode_ms)) => serde_json::json!({
                        "name": "screen_capture",
                        "status": "pass",
                        "first_frame_ms": t_cap.elapsed().as_millis() as u64,
                        "native": [native.0, native.1],
                        "origin": [origin.0, origin.1],
                        "scaled": [w, h],
                        "jpeg_bytes": jpeg_bytes,
                        "jpeg_encode_ms": encode_ms
                    }),
                    None => serde_json::json!({
                        "name": "screen_capture",
                        "status": "fail",
                        "detail": "capture started but produced no frame within 1000ms"
                    }),
                }
            }
            Err(err) => serde_json::json!({
                "name": "screen_capture",
                "status": "fail",
                "detail": err.to_string()
            }),
        }
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let cap_check = serde_json::json!({
        "name": "screen_capture",
        "status": "warn",
        "detail": "headless Linux build (no live desktop capture)"
    });
    checks.push(cap_check);

    // 3. Global physical-input & Double-Esc monitor probe
    let hook_check = match rt_input::start_input_monitor() {
        Ok(guard) => {
            drop(guard);
            serde_json::json!({
                "name": "input_watchdog",
                "status": "pass",
                "detail": "global physical-input + Double-Esc hook installed and cleaned up"
            })
        }
        Err(err) => serde_json::json!({
            "name": "input_watchdog",
            "status": "warn",
            "detail": err.to_string()
        }),
    };
    checks.push(hook_check);

    // 4. Active foreground window probe
    let win_check = match capture_active_window() {
        Some(target) => serde_json::json!({
            "name": "active_window_probe",
            "status": "pass",
            "app_name": target.app_name,
            "title": target.title
        }),
        None => serde_json::json!({
            "name": "active_window_probe",
            "status": "warn",
            "detail": "no foreground window detected"
        }),
    };
    checks.push(win_check);

    // 5. Floating HUD binary discovery
    let hud_check = match find_hud_binary() {
        Some(path) => serde_json::json!({
            "name": "rt_hud_binary",
            "status": "pass",
            "path": path.display().to_string()
        }),
        None => serde_json::json!({
            "name": "rt_hud_binary",
            "status": "warn",
            "detail": "build `cargo build -p rt-hud` so floating pill launches automatically"
        }),
    };
    checks.push(hud_check);

    // 6. Browser fast-path & live-audio feature readiness
    let driver_sock = args
        .cua_driver_socket
        .clone()
        .unwrap_or_else(default_cua_driver_socket);
    let cua_driver_ok = CuaDriverBrowserController::connect(&driver_sock).await.is_ok();
    checks.push(serde_json::json!({
        "name": "browser_fast_path",
        "status": if cua_driver_ok { "pass" } else { "optional_offline" },
        "cua_driver_socket": driver_sock,
        "cua_driver_connected": cua_driver_ok,
        "live_audio_compiled": cfg!(feature = "live-audio")
    }));

    // 7. Optional voice ASR/TTS endpoints
    for (label, port) in [("asr_endpoint", args.asr_port), ("tts_endpoint", args.tts_port)] {
        let addr = format!("{}:{port}", args.asr_host);
        let ok = std::net::TcpStream::connect_timeout(
            &addr
                .parse()
                .unwrap_or_else(|_| std::net::SocketAddr::from(([127, 0, 0, 1], port))),
            Duration::from_millis(250),
        )
        .is_ok();
        checks.push(serde_json::json!({
            "name": label,
            "status": if ok { "pass" } else { "optional_offline" },
            "addr": addr
        }));
    }

    checks
}

pub async fn run_skydive_doctor(args: DoctorArgs) -> anyhow::Result<()> {
    let checks = collect_doctor_checks(&args).await;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&checks)?);
    } else {
        println!("=== CUA+ Open Skydive Doctor ({}) ===", std::env::consts::OS);
        for item in &checks {
            let status = item["status"].as_str().unwrap_or("unknown").to_uppercase();
            let name = item["name"].as_str().unwrap_or("");
            println!("[{status:<16}] {name}: {item}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vision_mode_parser_and_auto_selector_work() {
        assert_eq!(parse_vision_mode("auto"), VisionMode::Auto);
        assert_eq!(parse_vision_mode("VIDEO"), VisionMode::Video);
        assert_eq!(parse_vision_mode("image"), VisionMode::Image);

        // Turn 1 in Auto mode uses fast single-frame image_url even with 2 frames buffered.
        assert!(!should_use_video_clip(VisionMode::Auto, true, 2, 0, 0));
        // Multi-step or NACK recovery in Auto mode upgrades to native video_url when >=2 frames exist.
        assert!(should_use_video_clip(VisionMode::Auto, true, 2, 1, 0));
        assert!(should_use_video_clip(VisionMode::Auto, true, 2, 0, 1));
        // Auto falls back to image_url if ffmpeg is missing or only 1 frame exists.
        assert!(!should_use_video_clip(VisionMode::Auto, false, 4, 2, 0));
        assert!(!should_use_video_clip(VisionMode::Auto, true, 1, 2, 0));
        // Explicit Video mode activates whenever ffmpeg is ready and >=1 frame exists.
        assert!(should_use_video_clip(VisionMode::Video, true, 1, 0, 0));
        assert!(!should_use_video_clip(VisionMode::Image, true, 6, 3, 2));
    }
}
