// SPDX-License-Identifier: MIT

//! End-to-end async runners for Open Skydive's Thin-Body / Fat-Brain split.
//!
//! - `run_brain(args)`: Hosts `BrainServer` (WebSocket), routes instant local
//!   voice/text reflexes via `rt-voice::route_reflex`, streams `Qwen4StreamPlanner`
//!   SSE commands, applies `rt-safety::tier1_command_decision` policy checks,
//!   and dispatches `BrainToBody::Commands` batches to the connected desktop body.
//! - `run_body(args)`: Connects `BodyClient` to the brain, wires `DesktopInput`
//!   (`MacosInput` / `WindowsInput`), `OverlayBackend` (`MacosOverlayHost` /
//!   `WindowsOverlayHost`), `ObservationRing`, `ActionAssembler`, abort watchdog,
//!   and the speculative executor actor.

use crate::skydive_cli::{BodyArgs, BrainArgs};
use base64::Engine;
use rt_core::{
    ActionSpeed, ActionUpdate, ActionUpdateOp, BodyToBrain, BrainToBody, DesktopCommand,
    ObservationRing, OverlayCommand,
};
use rt_input::{DesktopInput, InputMonitorState};
use rt_model::qwen4_stream::{Qwen4Config, Qwen4StreamPlanner};
use rt_orchestrator::{
    run_executor_actor, spawn_abort_watchdog, ActionAssembler, BodyEventSink, OverlaySink,
    SessionConfig,
};
use rt_overlay::{platform_overlay, OverlayBackend};
use rt_capture::{encode_frame_jpeg, AdaptiveDamageGate};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use rt_capture::{CaptureConfig, CaptureTarget};
use rt_transport::server::IncomingBodyPacket;
use rt_transport::{BinaryFrame, BodyClient, BrainServer};
use rt_safety::{tier1_command_decision, SafetyDecision, SafetyPolicy};
use rt_voice::{route_reflex, ReflexCommand};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};

fn parse_speed(value: &str) -> ActionSpeed {
    match value.trim().to_ascii_lowercase().as_str() {
        "deliberate" | "slow" => ActionSpeed::Deliberate,
        "fast" | "turbo" => ActionSpeed::Fast,
        _ => ActionSpeed::Balanced,
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Runs the Fat Brain server (typically on the RTX 5080 PC).
pub async fn run_brain(args: BrainArgs) -> anyhow::Result<()> {
    let bind_addr = args.bind_addr();
    let server = BrainServer::bind(&bind_addr).await?;
    tracing::info!(addr = %bind_addr, "Open Skydive brain server listening");

    let qwen_cfg = Qwen4Config {
        host: args.qwen4_host.clone(),
        port: args.qwen4_port,
        model: args.qwen4_model.clone(),
        ..Qwen4Config::default()
    };
    let planner = Qwen4StreamPlanner::new(qwen_cfg);

    loop {
        let mut conn = server.accept().await?;
        let session_id = format!("skydive-{}", unix_ms());
        conn.send(&BrainToBody::SessionCreated {
            session_id: session_id.clone(),
        })
        .await?;

        let mut latest_frame_data_url: Option<String> = None;
        let mut latest_obs_epoch: u64 = 0;
        let mut current_intent_epoch: u64 = 0;
        let mut batch_seq: u64 = 0;
        let mut guide_mode = false;
        let mut history: Vec<String> = Vec::new();
        let mut inflight_plan: Option<tokio::task::JoinHandle<()>> = None;
        let (out_tx, mut out_rx) = mpsc::channel::<BrainToBody>(64);

        loop {
            tokio::select! {
                Some(outgoing) = out_rx.recv() => {
                    if let Err(err) = conn.send(&outgoing).await {
                        tracing::warn!(%err, "failed sending BrainToBody message");
                        break;
                    }
                }
                incoming = conn.recv() => {
                    match incoming {
                        Ok(Some(IncomingBodyPacket::Binary(frame))) => {
                            latest_obs_epoch = frame.observation_epoch;
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.payload);
                            latest_frame_data_url = Some(format!("data:image/jpeg;base64,{b64}"));
                        }
                        Ok(Some(IncomingBodyPacket::Control(ctrl))) => {
                            match ctrl {
                                BodyToBrain::Hello { platform, display_width, display_height, scale_factor } => {
                                    tracing::info!(%platform, display_width, display_height, scale_factor, "body hello");
                                }
                                BodyToBrain::Frame { observation_epoch, payload_b64, .. } => {
                                    latest_obs_epoch = observation_epoch;
                                    if let Some(b64) = payload_b64 {
                                        latest_frame_data_url = Some(format!("data:image/jpeg;base64,{b64}"));
                                    }
                                }
                                BodyToBrain::StopRequested { reason } => {
                                    tracing::info!(%reason, "stop requested by body; aborting in-flight plan");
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
                                    tracing::debug!(nacked, %reason, latest_obs_epoch, "input nacked by body");
                                }
                                BodyToBrain::CommandResult { command_id, status, elapsed_ms, .. } => {
                                    history.push(format!("{command_id}:{status} ({elapsed_ms:.1}ms)"));
                                    if history.len() > 16 {
                                        history.remove(0);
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
                                            ReflexCommand::EnterGuideMode => {
                                                guide_mode = true;
                                            }
                                            ReflexCommand::EnterActMode => {
                                                guide_mode = false;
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

                                    if let Some(handle) = inflight_plan.take() {
                                        handle.abort();
                                    }

                                    let planner_clone = planner.clone();
                                    let out_tx_clone = out_tx.clone();
                                    let img = latest_frame_data_url.clone();
                                    let obs = latest_obs_epoch;
                                    let hist = history.join("\n");
                                    batch_seq += 1;
                                    let seq = batch_seq;

                                    inflight_plan = Some(tokio::spawn(async move {
                                        let (upd_tx, mut upd_rx) = mpsc::unbounded_channel::<ActionUpdate>();
                                        let forwarder = tokio::spawn(async move {
                                            let policy = SafetyPolicy::default();
                                            let dummy_target = rt_core::WindowTarget {
                                                pid: 0,
                                                window_id: 0,
                                                app_name: String::new(),
                                                title: String::new(),
                                                bounds: rt_core::WindowBounds { x: 0.0, y: 0.0, width: 1280.0, height: 720.0 },
                                                z_index: None,
                                                is_on_screen: true,
                                                on_current_space: Some(true),
                                            };
                                            while let Some(update) = upd_rx.recv().await {
                                                if update.op == ActionUpdateOp::Ready {
                                                    if let Ok(cmd) = serde_json::from_value::<DesktopCommand>(update.fields.clone()) {
                                                        let verdict = tier1_command_decision(&cmd, &dummy_target, &policy);
                                                        if let SafetyDecision::Deny { reason } = verdict.decision {
                                                            tracing::warn!(command_id = %update.command_id, %reason, "brain-side Tier-1 safety denied command");
                                                            continue;
                                                        }
                                                    }
                                                    let _ = out_tx_clone.send(BrainToBody::Commands {
                                                        batch_seq: seq,
                                                        observation_epoch: obs,
                                                        intent_epoch,
                                                        updates: vec![update],
                                                    }).await;
                                                }
                                            }
                                        });
                                        if let Err(err) = planner_clone
                                            .plan_stream(
                                                &text,
                                                &hist,
                                                "",
                                                img.as_deref(),
                                                guide_mode,
                                                obs,
                                                upd_tx,
                                            )
                                            .await
                                        {
                                            tracing::warn!(%err, "qwen4 stream planner error");
                                        }
                                        let _ = forwarder.await;
                                    }));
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
}

struct ChannelBodyEventSink {
    tx: mpsc::UnboundedSender<BodyToBrain>,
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
}

/// Runs the Thin Body client (M2 MacBook Air or Windows loopback).
pub async fn run_body(args: BodyArgs) -> anyhow::Result<()> {
    let ws_url = args.brain_ws_url();
    let mut client = BodyClient::connect(&ws_url).await?;

    let speed = parse_speed(&args.speed);
    let monitor = Arc::new(InputMonitorState::new());
    let ring = Arc::new(ObservationRing::new(8));
    let overlay_backend = Arc::new(platform_overlay());
    let overlay_sink: Arc<dyn OverlaySink> = Arc::new(OverlayAdapter {
        backend: Arc::clone(&overlay_backend),
    });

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
    let force_frame = Arc::new(Mutex::new(false));
    let body_sink: Arc<dyn BodyEventSink> = Arc::new(ChannelBodyEventSink {
        tx: ev_tx,
        force_frame: Arc::clone(&force_frame),
    });

    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    let (obs_tx, obs_rx) = watch::channel(0u64);
    let (intent_tx, intent_rx) = watch::channel(0u64);

    let session_cfg = SessionConfig {
        speed,
        display_width: args.max_capture_width as f64,
        display_height: (args.max_capture_width as f64 * 9.0 / 16.0).round(),
        ..SessionConfig::default()
    };

    let watchdog = spawn_abort_watchdog(
        Arc::clone(&monitor),
        Arc::clone(&input),
        Arc::clone(&body_sink),
    );
    let executor = tokio::spawn(run_executor_actor(
        cmd_rx,
        obs_rx,
        intent_rx,
        Arc::clone(&input),
        Arc::clone(&monitor),
        Arc::clone(&ring),
        overlay_sink,
        body_sink,
        session_cfg,
    ));

    client
        .send_control(&BodyToBrain::Hello {
            platform: std::env::consts::OS.to_owned(),
            display_width: args.max_capture_width,
            display_height: (args.max_capture_width as f64 * 9.0 / 16.0).round() as u32,
            scale_factor: 1.0,
        })
        .await?;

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

    let damage_gate = AdaptiveDamageGate::new(10);
    let mut capture_tick = tokio::time::interval(Duration::from_millis(33));
    capture_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut assembler = ActionAssembler::default();

    loop {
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
                        match encode_frame_jpeg(&frame, 75) {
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
                            }
                            Err(err) => {
                                tracing::warn!(%err, "JPEG encode failed for capture frame");
                            }
                        }
                    }
                }
            }
            Some(ev) = ev_rx.recv() => {
                if let Err(err) = client.send_control(&ev).await {
                    tracing::warn!(%err, "failed sending BodyToBrain event");
                    break;
                }
            }
            msg = client.recv() => {
                match msg {
                    Ok(Some(BrainToBody::SessionCreated { session_id })) => {
                        tracing::info!(%session_id, "joined brain session");
                    }
                    Ok(Some(BrainToBody::Commands { intent_epoch, updates, .. })) => {
                        if intent_epoch >= *intent_tx.borrow() {
                            let _ = intent_tx.send(intent_epoch);
                        }
                        for upd in updates {
                            if let Some(queued) = assembler.push(upd, intent_epoch) {
                                if cmd_tx.send(queued).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(Some(BrainToBody::Error { code, message })) => {
                        tracing::warn!(%code, %message, "brain reported error");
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

    if let Some(session) = capture_session {
        session.stop();
    }
    watchdog.abort();
    drop(cmd_tx);
    let _ = executor.await;
    Ok(())
}
