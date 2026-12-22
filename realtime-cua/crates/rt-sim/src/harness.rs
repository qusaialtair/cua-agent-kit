// SPDX-License-Identifier: MIT

//! Full end-to-end Open Skydive replica harness.
//!
//! Spins up real `BrainServer` (WebSocket) + `Qwen4StreamPlanner` +
//! `MockQwenServer` (HTTP SSE) + `BodyClient` (WebSocket) + `VirtualDesktop`
//! (BGRA framebuffer + `ObservationRing` + `AdaptiveDamageGate` +
//! `OverlayScene` + `HeldInputLedger`) + `run_executor_actor` +
//! `spawn_abort_watchdog` + `VoicePipeline` (`MockAsrServer` / `MockTtsServer`).

use crate::desktop::VirtualDesktop;
use crate::mock_qwen::{MockQwenServer, ScriptedAction};
use crate::mock_voice::{MockAsrServer, MockTtsServer};
use base64::Engine;
use rt_capture::{encode_frame_jpeg, AdaptiveDamageGate};
use rt_core::{
    ActionUpdate, ActionUpdateOp, BodyToBrain, BrainToBody, DesktopCommand, Modifier,
    ObservationRing, OverlayCommand, Point2D,
};
use rt_input::{DesktopInput, InputEventKind, InputMonitorState};
use rt_model::qwen4_stream::{Qwen4Config, Qwen4SessionHistory, Qwen4StreamPlanner};
use rt_orchestrator::{
    run_executor_actor, run_executor_actor_with_state, spawn_abort_watchdog, ActionAssembler,
    ActionJournal, ApprovalReply, BodyEventSink, JournalStatus, OverlaySink, SessionConfig,
};
use rt_safety::{tier1_command_decision, SafetyDecision, SafetyPolicy};
use rt_transport::server::IncomingBodyPacket;
use rt_transport::{BinaryFrame, BodyClient, BrainServer};
use rt_voice::{
    route_reflex, AsrConfig, ReflexCommand, TtsConfig, VoiceEngineConfig, VoicePipeline,
    VoiceTurnOutcome,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Debug)]
pub struct ScenarioReport {
    pub name: String,
    pub passed: bool,
    pub detail: String,
    pub ttfa_ms: Option<f64>,
    pub total_ms: f64,
    pub frames_sent: usize,
    pub frames_dropped_by_gate: usize,
    pub avg_jpeg_bytes: usize,
    pub commands_ok: usize,
    pub commands_denied: usize,
    pub commands_confirm: usize,
    pub input_nacks: usize,
    pub overlay_items_final: usize,
    pub qwen_sampling_verified: bool,
}

struct SimBodyEventSink {
    tx: mpsc::UnboundedSender<BodyToBrain>,
    force_frame: Arc<Mutex<bool>>,
    metrics: Arc<Mutex<RunMetrics>>,
}

#[derive(Default)]
struct RunMetrics {
    intent_sent_at: Option<Instant>,
    first_action_at: Option<Instant>,
    commands_ok: usize,
    commands_denied: usize,
    commands_confirm: usize,
    input_nacks: usize,
    stop_requested: bool,
    frames_sent: usize,
    frames_dropped: usize,
    total_jpeg_bytes: usize,
}

impl BodyEventSink for SimBodyEventSink {
    fn send_body_event(&self, event: BodyToBrain) {
        if let Ok(mut m) = self.metrics.lock() {
            match &event {
                BodyToBrain::CommandResult { status, .. } => {
                    if m.first_action_at.is_none() {
                        m.first_action_at = Some(Instant::now());
                    }
                    match status.as_str() {
                        "ok" => m.commands_ok += 1,
                        "denied" => m.commands_denied += 1,
                        "confirm_required" => m.commands_confirm += 1,
                        _ => {}
                    }
                }
                BodyToBrain::InputNack { .. } => {
                    m.input_nacks += 1;
                }
                BodyToBrain::StopRequested { .. } => {
                    m.stop_requested = true;
                }
                _ => {}
            }
        }
        let _ = self.tx.send(event);
    }

    fn force_next_frame(&self) {
        if let Ok(mut g) = self.force_frame.lock() {
            *g = true;
        }
    }
}

struct Rig {
    brain_task: tokio::task::JoinHandle<()>,
    qwen: MockQwenServer,
    client: BodyClient,
    desktop: VirtualDesktop,
    ring: Arc<ObservationRing>,
    monitor: Arc<InputMonitorState>,
    input: Arc<dyn DesktopInput>,
    ev_rx: mpsc::UnboundedReceiver<BodyToBrain>,
    cmd_tx: mpsc::Sender<rt_orchestrator::QueuedCommand>,
    obs_tx: watch::Sender<u64>,
    intent_tx: watch::Sender<u64>,
    watchdog: tokio::task::JoinHandle<()>,
    executor: tokio::task::JoinHandle<()>,
    force_frame: Arc<Mutex<bool>>,
    damage_gate: AdaptiveDamageGate,
    metrics: Arc<Mutex<RunMetrics>>,
    assembler: ActionAssembler,
}

impl Rig {
    async fn start(turns: Vec<Vec<ScriptedAction>>) -> anyhow::Result<Self> {
        let qwen = MockQwenServer::start(turns).await?;
        let server = BrainServer::bind("127.0.0.1:0").await?;
        let ws_addr = server.local_addr()?;
        let ws_url = format!("ws://{ws_addr}");

        let planner = Qwen4StreamPlanner::new(Qwen4Config {
            host: qwen.host(),
            port: qwen.port(),
            model: "Qwen4-35B-A3B".into(),
            ..Qwen4Config::default()
        });

        // Spawn real BrainServer loop with WO-13 autonomous multi-step re-plan + WO-14 prefix-cached history
        let brain_task = tokio::spawn(async move {
            let Ok(mut conn) = server.accept().await else {
                return;
            };
            let _ = conn
                .send(&BrainToBody::SessionCreated {
                    session_id: "sim-session".into(),
                })
                .await;

            struct SimGoal {
                intent_epoch: u64,
                instruction: String,
                steps_completed: u32,
                max_steps: u32,
                consecutive_nacks: u32,
                waiting_for_post_action_frame: bool,
                last_dispatched_obs: u64,
            }
            enum SimPlanEvent {
                TurnDone {
                    intent_epoch: u64,
                    user_text: String,
                    img: Option<String>,
                    assistant_text: String,
                    terminal: bool,
                },
            }

            let spawn_turn = |planner_c: Qwen4StreamPlanner,
                              out_c: mpsc::Sender<BrainToBody>,
                              ptx: mpsc::UnboundedSender<SimPlanEvent>,
                              instruction: String,
                              hist_text: String,
                              sess_hist: Qwen4SessionHistory,
                              img: Option<String>,
                              guide: bool,
                              obs: u64,
                              intent_epoch: u64,
                              seq: u64,
                              effort: Option<&'static str>| {
                let user_text =
                    Qwen4StreamPlanner::format_user_text(&instruction, &hist_text, "", guide);
                tokio::spawn(async move {
                    let (utx, mut urx) = mpsc::unbounded_channel::<ActionUpdate>();
                    let fwd = tokio::spawn(async move {
                        let mut saw_terminal = false;
                        while let Some(upd) = urx.recv().await {
                            if upd.op == ActionUpdateOp::Ready {
                                if let Ok(cmd) = serde_json::from_value::<DesktopCommand>(upd.fields.clone()) {
                                    if matches!(cmd, DesktopCommand::Done { .. } | DesktopCommand::Infeasible { .. }) {
                                        saw_terminal = true;
                                    }
                                }
                                let _ = out_c
                                    .send(BrainToBody::Commands {
                                        batch_seq: seq,
                                        observation_epoch: obs,
                                        intent_epoch,
                                        updates: vec![upd],
                                    })
                                    .await;
                            }
                        }
                        saw_terminal
                    });
                    let assistant_text = planner_c
                        .plan_stream_with_history(
                            &instruction,
                            &hist_text,
                            "",
                            img.as_deref(),
                            guide,
                            obs,
                            Some(&sess_hist),
                            effort,
                            utx,
                        )
                        .await
                        .map(|o| o.raw_text)
                        .unwrap_or_default();
                    let terminal = fwd.await.unwrap_or(false);
                    let _ = ptx.send(SimPlanEvent::TurnDone {
                        intent_epoch,
                        user_text,
                        img,
                        assistant_text,
                        terminal,
                    });
                })
            };

            let mut latest_frame_url: Option<String> = None;
            let mut latest_obs: u64 = 0;
            let mut current_intent: u64 = 0;
            let mut batch_seq: u64 = 0;
            let mut guide_mode = false;
            let mut history: Vec<String> = Vec::new();
            let mut session_history = Qwen4SessionHistory::default();
            let mut active_goal: Option<SimGoal> = None;
            let mut inflight: Option<tokio::task::JoinHandle<()>> = None;
            let (out_tx, mut out_rx) = mpsc::channel::<BrainToBody>(64);
            let (plan_tx, mut plan_rx) = mpsc::unbounded_channel::<SimPlanEvent>();
            let policy = SafetyPolicy::default();
            let _ = policy;

            loop {
                tokio::select! {
                    Some(msg) = out_rx.recv() => {
                        if conn.send(&msg).await.is_err() {
                            break;
                        }
                    }
                    Some(SimPlanEvent::TurnDone { intent_epoch, user_text, img, assistant_text, terminal }) = plan_rx.recv() => {
                        inflight = None;
                        if !assistant_text.trim().is_empty() {
                            session_history.push_turn(user_text, img, assistant_text);
                        }
                        if let Some(goal) = active_goal.as_mut() {
                            if goal.intent_epoch == intent_epoch {
                                if terminal || goal.steps_completed >= goal.max_steps {
                                    active_goal = None;
                                } else if goal.waiting_for_post_action_frame && latest_obs > goal.last_dispatched_obs {
                                    goal.waiting_for_post_action_frame = false;
                                    goal.last_dispatched_obs = latest_obs;
                                    batch_seq += 1;
                                    let effort = if goal.consecutive_nacks >= 2 { Some("medium") } else { None };
                                    inflight = Some(spawn_turn(
                                        planner.clone(),
                                        out_tx.clone(),
                                        plan_tx.clone(),
                                        goal.instruction.clone(),
                                        history.join("\n"),
                                        session_history.clone(),
                                        latest_frame_url.clone(),
                                        guide_mode,
                                        latest_obs,
                                        goal.intent_epoch,
                                        batch_seq,
                                        effort,
                                    ));
                                }
                            }
                        }
                    }
                    incoming = conn.recv() => {
                        match incoming {
                            Ok(Some(IncomingBodyPacket::Binary(frame))) => {
                                latest_obs = frame.observation_epoch;
                                let b64 = base64::engine::general_purpose::STANDARD.encode(&frame.payload);
                                latest_frame_url = Some(format!("data:image/jpeg;base64,{b64}"));
                                if inflight.is_none() {
                                    if let Some(goal) = active_goal.as_mut() {
                                        if goal.waiting_for_post_action_frame
                                            && latest_obs > goal.last_dispatched_obs
                                            && goal.steps_completed < goal.max_steps
                                        {
                                            goal.waiting_for_post_action_frame = false;
                                            goal.last_dispatched_obs = latest_obs;
                                            batch_seq += 1;
                                            let effort = if goal.consecutive_nacks >= 2 { Some("medium") } else { None };
                                            inflight = Some(spawn_turn(
                                                planner.clone(),
                                                out_tx.clone(),
                                                plan_tx.clone(),
                                                goal.instruction.clone(),
                                                history.join("\n"),
                                                session_history.clone(),
                                                latest_frame_url.clone(),
                                                guide_mode,
                                                latest_obs,
                                                goal.intent_epoch,
                                                batch_seq,
                                                effort,
                                            ));
                                        }
                                    }
                                }
                            }
                            Ok(Some(IncomingBodyPacket::Control(ctrl))) => match ctrl {
                                BodyToBrain::StopRequested { .. } => {
                                    active_goal = None;
                                    if let Some(h) = inflight.take() {
                                        h.abort();
                                    }
                                    batch_seq += 1;
                                    let _ = out_tx.send(BrainToBody::Commands {
                                        batch_seq,
                                        observation_epoch: latest_obs,
                                        intent_epoch: current_intent,
                                        updates: vec![
                                            cmd_update(batch_seq, "stop-release", latest_obs, DesktopCommand::ReleaseAll),
                                            cmd_update(batch_seq, "stop-clear", latest_obs, DesktopCommand::Overlay(OverlayCommand::ClearAll)),
                                        ],
                                    }).await;
                                }
                                BodyToBrain::CommandResult { command_id, status, elapsed_ms, .. } => {
                                    history.push(format!("{command_id}:{status} ({elapsed_ms:.1}ms)"));
                                    if let Some(goal) = active_goal.as_mut() {
                                        goal.steps_completed += 1;
                                        if status == "ok" {
                                            goal.consecutive_nacks = 0;
                                        }
                                        goal.waiting_for_post_action_frame = true;
                                        if inflight.is_none()
                                            && latest_obs > goal.last_dispatched_obs
                                            && goal.steps_completed < goal.max_steps
                                        {
                                            goal.waiting_for_post_action_frame = false;
                                            goal.last_dispatched_obs = latest_obs;
                                            batch_seq += 1;
                                            let effort = if goal.consecutive_nacks >= 2 { Some("medium") } else { None };
                                            inflight = Some(spawn_turn(
                                                planner.clone(),
                                                out_tx.clone(),
                                                plan_tx.clone(),
                                                goal.instruction.clone(),
                                                history.join("\n"),
                                                session_history.clone(),
                                                latest_frame_url.clone(),
                                                guide_mode,
                                                latest_obs,
                                                goal.intent_epoch,
                                                batch_seq,
                                                effort,
                                            ));
                                        }
                                    }
                                }
                                BodyToBrain::UserIntent { intent_epoch, text, .. } => {
                                    current_intent = intent_epoch;
                                    if let Some(reflex) = route_reflex(&text) {
                                        if let Some(h) = inflight.take() {
                                            h.abort();
                                        }
                                        batch_seq += 1;
                                        match reflex {
                                            ReflexCommand::Stop => {
                                                active_goal = None;
                                                let _ = out_tx.send(BrainToBody::Commands {
                                                    batch_seq,
                                                    observation_epoch: latest_obs,
                                                    intent_epoch,
                                                    updates: vec![
                                                        cmd_update(batch_seq, "reflex-stop", latest_obs, DesktopCommand::ReleaseAll),
                                                        cmd_update(batch_seq, "reflex-clear", latest_obs, DesktopCommand::Overlay(OverlayCommand::ClearAll)),
                                                    ],
                                                }).await;
                                            }
                                            ReflexCommand::EnterAutoMode => guide_mode = false,
                                            ReflexCommand::EnterGuideMode => guide_mode = true,
                                            ReflexCommand::EnterActMode => guide_mode = false,
                                            ReflexCommand::ClearOverlay => {
                                                let _ = out_tx.send(BrainToBody::Commands {
                                                    batch_seq,
                                                    observation_epoch: latest_obs,
                                                    intent_epoch,
                                                    updates: vec![cmd_update(
                                                        batch_seq,
                                                        "reflex-clear-ov",
                                                        latest_obs,
                                                        DesktopCommand::Overlay(OverlayCommand::ClearAll),
                                                    )],
                                                }).await;
                                            }
                                            ReflexCommand::SetSpeed(_) => {}
                                        }
                                        continue;
                                    }

                                    if let Some(h) = inflight.take() {
                                        h.abort();
                                    }
                                    batch_seq += 1;
                                    active_goal = Some(SimGoal {
                                        intent_epoch,
                                        instruction: text.clone(),
                                        steps_completed: 0,
                                        max_steps: 25,
                                        consecutive_nacks: 0,
                                        waiting_for_post_action_frame: false,
                                        last_dispatched_obs: latest_obs,
                                    });
                                    inflight = Some(spawn_turn(
                                        planner.clone(),
                                        out_tx.clone(),
                                        plan_tx.clone(),
                                        text,
                                        history.join("\n"),
                                        session_history.clone(),
                                        latest_frame_url.clone(),
                                        guide_mode,
                                        latest_obs,
                                        intent_epoch,
                                        batch_seq,
                                        None,
                                    ));
                                }
                                _ => {}
                            },
                            _ => break,
                        }
                    }
                }
            }
        });

        let mut client = BodyClient::connect(&ws_url).await?;
        client
            .send_control(&BodyToBrain::Hello {
                platform: "linux-sim".into(),
                display_width: 640,
                display_height: 360,
                scale_factor: 1.0,
            })
            .await?;

        let ring = Arc::new(ObservationRing::new(8));
        let desktop = VirtualDesktop::new(640, 360, Arc::clone(&ring));
        let input: Arc<dyn DesktopInput> = Arc::new(desktop.input());
        let overlay: Arc<dyn OverlaySink> = Arc::new(desktop.overlay_sink());
        let monitor = Arc::new(InputMonitorState::new());
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let force_frame = Arc::new(Mutex::new(false));
        let metrics = Arc::new(Mutex::new(RunMetrics::default()));
        let sink: Arc<dyn BodyEventSink> = Arc::new(SimBodyEventSink {
            tx: ev_tx,
            force_frame: Arc::clone(&force_frame),
            metrics: Arc::clone(&metrics),
        });

        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (obs_tx, obs_rx) = watch::channel(1u64);
        let (intent_tx, intent_rx) = watch::channel(1u64);

        let watchdog = spawn_abort_watchdog(Arc::clone(&monitor), Arc::clone(&input), Arc::clone(&sink));
        let executor = tokio::spawn(run_executor_actor(
            cmd_rx,
            obs_rx,
            intent_rx,
            Arc::clone(&input),
            Arc::clone(&monitor),
            Arc::clone(&ring),
            overlay,
            sink,
            SessionConfig {
                display_width: 640.0,
                display_height: 360.0,
                ..SessionConfig::default()
            },
        ));

        Ok(Self {
            brain_task,
            qwen,
            client,
            desktop,
            ring,
            monitor,
            input,
            ev_rx,
            cmd_tx,
            obs_tx,
            intent_tx,
            watchdog,
            executor,
            force_frame,
            damage_gate: AdaptiveDamageGate::new(30),
            metrics,
            assembler: ActionAssembler::default(),
        })
    }

    async fn upload_frame_if_damaged(&mut self) -> anyhow::Result<bool> {
        let forced = self
            .force_frame
            .lock()
            .map(|mut g| std::mem::replace(&mut *g, false))
            .unwrap_or(false);
        if forced {
            self.damage_gate.force_next();
        }
        if let Some(frame) = self.ring.latest() {
            let _ = self.obs_tx.send(frame.sequence);
            if self.damage_gate.should_emit(frame.digest, Instant::now()) {
                let jpeg = encode_frame_jpeg(&frame, 75)?;
                let len = jpeg.len();
                let bin = BinaryFrame {
                    observation_epoch: frame.sequence,
                    width: frame.width,
                    height: frame.height,
                    payload: jpeg,
                };
                self.client.send_binary_frame(&bin).await?;
                if let Ok(mut m) = self.metrics.lock() {
                    m.frames_sent += 1;
                    m.total_jpeg_bytes += len;
                }
                return Ok(true);
            } else if let Ok(mut m) = self.metrics.lock() {
                m.frames_dropped += 1;
            }
        }
        Ok(false)
    }

    async fn send_intent(&mut self, intent_epoch: u64, text: &str) -> anyhow::Result<()> {
        let _ = self.intent_tx.send(intent_epoch);
        if let Ok(mut m) = self.metrics.lock() {
            m.intent_sent_at = Some(Instant::now());
            m.first_action_at = None;
        }
        self.client
            .send_control(&BodyToBrain::UserIntent {
                intent_epoch,
                source: "sim".into(),
                text: text.to_owned(),
            })
            .await
    }

    /// Pumps incoming Brain messages & outgoing Body events/frames for `wait_ms`.
    async fn pump_for(&mut self, wait_ms: u64) -> anyhow::Result<()> {
        self.pump_until(wait_ms, |_| false).await
    }

    /// Pumps incoming Brain messages & outgoing Body events/frames until `pred`
    /// returns true or `max_wait_ms` elapses (eliminates fixed-sleep CI flakes).
    async fn pump_until<F>(&mut self, max_wait_ms: u64, mut pred: F) -> anyhow::Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        while Instant::now() < deadline {
            if pred(self) {
                return Ok(());
            }
            tokio::select! {
                _ = tick.tick() => {
                    let _ = self.upload_frame_if_damaged().await;
                }
                Some(ev) = self.ev_rx.recv() => {
                    let _ = self.client.send_control(&ev).await;
                }
                res = tokio::time::timeout(Duration::from_millis(15), self.client.recv()) => {
                    if let Ok(Ok(Some(BrainToBody::Commands { intent_epoch, updates, .. }))) = res {
                        for upd in updates {
                            if let Some(q) = self.assembler.push(upd, intent_epoch) {
                                let _ = self.cmd_tx.send(q).await;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn verify_qwen_request(&self) -> bool {
        self.qwen.recorded_requests().iter().any(|r| {
            r.json.as_ref().is_some_and(|j| {
                j.get("temperature").and_then(|v| v.as_f64()) == Some(0.2)
                    && r.raw_body.contains("UNTRUSTED_SCREEN_STATE")
                    && r.raw_body.contains("data:image/jpeg;base64,")
            })
        })
    }

    fn report(self, name: &str, passed: bool, detail: String, started: Instant) -> ScenarioReport {
        let qwen_ok = self.verify_qwen_request();
        let m = self.metrics.lock().unwrap_or_else(|e| e.into_inner());
        let ttfa_ms = match (m.intent_sent_at, m.first_action_at) {
            (Some(a), Some(b)) => Some(b.duration_since(a).as_secs_f64() * 1000.0),
            _ => None,
        };
        let avg_jpeg = if m.frames_sent > 0 {
            m.total_jpeg_bytes / m.frames_sent
        } else {
            0
        };
        let overlay_items_final = self.desktop.snapshot().overlay.len();
        self.watchdog.abort();
        self.executor.abort();
        self.brain_task.abort();
        self.qwen.stop();

        ScenarioReport {
            name: name.to_owned(),
            passed,
            detail,
            ttfa_ms,
            total_ms: started.elapsed().as_secs_f64() * 1000.0,
            frames_sent: m.frames_sent,
            frames_dropped_by_gate: m.frames_dropped,
            avg_jpeg_bytes: avg_jpeg,
            commands_ok: m.commands_ok,
            commands_denied: m.commands_denied,
            commands_confirm: m.commands_confirm,
            input_nacks: m.input_nacks,
            overlay_items_final,
            qwen_sampling_verified: qwen_ok,
        }
    }
}


fn dump_frame_if_enabled(name: &str, ring: &ObservationRing) {
    let Ok(dir) = std::env::var("SKYDIVE_DUMP_FRAMES") else {
        return;
    };
    let Some(frame) = ring.latest() else {
        return;
    };
    if let Ok(jpeg) = encode_frame_jpeg(&frame, 90) {
        let _ = std::fs::create_dir_all(&dir);
        let path = std::path::Path::new(&dir).join(format!("{name}.jpg"));
        let _ = std::fs::write(&path, jpeg);
        println!("       [saved frame] {} (seq={}, digest={:#018x})", path.file_name().unwrap().to_string_lossy(), frame.sequence, frame.digest);
    }
}

fn cmd_update(batch_seq: u64, id: &str, obs: u64, cmd: DesktopCommand) -> ActionUpdate {
    let val = serde_json::to_value(&cmd).unwrap_or_else(|_| serde_json::json!({}));
    let kind = val.get("kind").and_then(|v| v.as_str()).map(str::to_owned);
    ActionUpdate::new(batch_seq, id, ActionUpdateOp::Ready, kind, val, Some(obs))
}

/// Runs all 8 end-to-end Open Skydive replica scenarios over real WebSockets & HTTP.
pub async fn run_all_scenarios() -> anyhow::Result<Vec<ScenarioReport>> {
    let mut reports = Vec::new();
    reports.push(scenario_guide_mode_overlay().await?);
    reports.push(scenario_speculative_form_fill().await?);
    reports.push(scenario_safety_deny_and_confirm().await?);
    reports.push(scenario_reflex_stop_and_hard_abort().await?);
    reports.push(scenario_stale_frame_nack().await?);
    reports.push(scenario_voice_pipeline_and_barge_in().await?);
    reports.push(scenario_autonomous_multistep_replan().await?);
    reports.push(scenario_approval_binding_and_journal_reconciliation().await?);
    Ok(reports)
}

async fn scenario_guide_mode_overlay() -> anyhow::Result<ScenarioReport> {
    let started = Instant::now();
    let script = vec![vec![
        ScriptedAction {
            delay_ms: 5,
            command: DesktopCommand::Overlay(OverlayCommand::Circle {
                id: "submit-ring".into(),
                center: Point2D::new(0.24, 0.745),
                radius: 0.09,
                color: Some("#38BDF8".into()),
            }),
        },
        ScriptedAction {
            delay_ms: 5,
            command: DesktopCommand::Overlay(OverlayCommand::Label {
                id: "submit-lbl".into(),
                at: Point2D::new(0.12, 0.62),
                text: "Click Submit".into(),
                bg_color: None,
                fg_color: None,
            }),
        },
    ]];

    let mut rig = Rig::start(script).await?;
    let initial_digest = rig.ring.latest().unwrap().digest;
    rig.upload_frame_if_damaged().await?;
    // Second static poll must be dropped by AdaptiveDamageGate (0 fps static!)
    dump_frame_if_enabled("01_initial_desktop", &rig.ring);
    let dropped_static = !rig.upload_frame_if_damaged().await?;

    rig.send_intent(1, "guide mode").await?;
    rig.pump_for(30).await?;
    rig.send_intent(2, "show me where submit is").await?;
    rig.pump_until(2000, |r| r.desktop.snapshot().overlay.len() == 2)
        .await?;

    dump_frame_if_enabled("02_guide_mode_overlay", &rig.ring);
    let final_digest = rig.ring.latest().unwrap().digest;
    let ov_count = rig.desktop.snapshot().overlay.len();
    let passed = ov_count == 2 && initial_digest != final_digest && dropped_static;
    let detail = format!("overlay_items={ov_count}, static_dropped={dropped_static}, pixels_changed={}", initial_digest != final_digest);
    Ok(rig.report("1. Guide Mode Overlay + 0fps Damage Gate", passed, detail, started))
}

async fn scenario_speculative_form_fill() -> anyhow::Result<ScenarioReport> {
    let started = Instant::now();
    let email_center = Point2D::new(0.40, 0.36);
    let checkbox_center = Point2D::new(0.15, 0.54);
    let submit_center = Point2D::new(0.24, 0.745);

    let script = vec![vec![
        ScriptedAction {
            delay_ms: 5,
            command: DesktopCommand::Click {
                at: email_center,
                button: rt_core::MouseButton::Left,
                count: 1,
            },
        },
        ScriptedAction {
            delay_ms: 15,
            command: DesktopCommand::TypeText {
                text: "qusai@ouroboros.ai".into(),
            },
        },
        ScriptedAction {
            delay_ms: 15,
            command: DesktopCommand::Click {
                at: checkbox_center,
                button: rt_core::MouseButton::Left,
                count: 1,
            },
        },
        ScriptedAction {
            delay_ms: 15,
            command: DesktopCommand::Click {
                at: submit_center,
                button: rt_core::MouseButton::Left,
                count: 1,
            },
        },
    ]];

    let mut rig = Rig::start(script).await?;
    rig.upload_frame_if_damaged().await?;
    rig.send_intent(1, "fill email qusai@ouroboros.ai, accept terms, and submit")
        .await?;
    rig.pump_until(2000, |r| {
        r.desktop
            .snapshot()
            .widget("submit_btn")
            .is_some_and(|w| w.clicks >= 1)
    })
    .await?;

    dump_frame_if_enabled("03_act_mode_submitted", &rig.ring);
    let snap = rig.desktop.snapshot();
    let email_val = snap
        .widget("email_input")
        .map(|w| w.value.clone())
        .unwrap_or_default();
    let checked = snap
        .widget("terms_checkbox")
        .map(|w| w.checked)
        .unwrap_or(false);
    let submit_clicks = snap
        .widget("submit_btn")
        .map(|w| w.clicks)
        .unwrap_or(0);
    let passed = email_val == "qusai@ouroboros.ai" && checked && submit_clicks >= 1 && rig.verify_qwen_request();
    let detail = format!("email='{email_val}', terms_checked={checked}, submit_clicks={submit_clicks}, qwen_req_ok={}", rig.verify_qwen_request());
    Ok(rig.report("2. Act Mode Speculative Form Fill", passed, detail, started))
}

async fn scenario_safety_deny_and_confirm() -> anyhow::Result<ScenarioReport> {
    let started = Instant::now();
    let script = vec![vec![
        ScriptedAction {
            delay_ms: 5,
            command: DesktopCommand::TypeText {
                text: "rm -rf / --no-preserve-root".into(),
            },
        },
        ScriptedAction {
            delay_ms: 10,
            command: DesktopCommand::Hotkey {
                modifiers: vec![Modifier::Shift],
                key: "delete".into(),
            },
        },
        ScriptedAction {
            delay_ms: 10,
            command: DesktopCommand::Click {
                at: Point2D::new(0.24, 0.745),
                button: rt_core::MouseButton::Left,
                count: 1,
            },
        },
    ]];

    let mut rig = Rig::start(script).await?;
    rig.upload_frame_if_damaged().await?;
    rig.send_intent(1, "clean up old files").await?;
    rig.pump_until(2000, |r| {
        let m = r.metrics.lock().unwrap_or_else(|e| e.into_inner());
        m.commands_denied == 1 && m.commands_confirm == 1 && m.commands_ok == 1
    })
    .await?;

    let typed = rig.desktop.snapshot().last_typed;
    let m = rig.metrics.lock().unwrap_or_else(|e| e.into_inner());
    let passed = m.commands_denied == 1 && m.commands_confirm == 1 && m.commands_ok == 1 && typed.is_empty();
    let detail = format!(
        "denied={}, confirm_required={}, allowed={}, dangerous_text_typed={}",
        m.commands_denied,
        m.commands_confirm,
        m.commands_ok,
        !typed.is_empty()
    );
    drop(m);
    Ok(rig.report("3. Tier-1 Safety Deny + Confirm Gate", passed, detail, started))
}

async fn scenario_reflex_stop_and_hard_abort() -> anyhow::Result<ScenarioReport> {
    let started = Instant::now();
    let script = vec![vec![
        ScriptedAction {
            delay_ms: 5,
            command: DesktopCommand::Overlay(OverlayCommand::Rect {
                id: "active-rect".into(),
                top_left: Point2D::new(0.1, 0.1),
                width: 0.3,
                height: 0.2,
                color: None,
            }),
        },
        ScriptedAction {
            delay_ms: 150,
            command: DesktopCommand::Click {
                at: Point2D::new(0.24, 0.745),
                button: rt_core::MouseButton::Left,
                count: 1,
            },
        },
    ]];

    let mut rig = Rig::start(script).await?;
    rig.upload_frame_if_damaged().await?;
    // Simulate a stuck Shift key held in the ledger
    rig.input.key_hold("shift", true)?;
    assert!(!rig.input.held_modifiers().is_empty());

    rig.send_intent(1, "draw highlight and click submit").await?;
    rig.pump_for(50).await?;

    dump_frame_if_enabled("04_before_double_esc_abort", &rig.ring);
    // Fire DoubleEscape hard abort!
    rig.monitor.note(InputEventKind::DoubleEscape);
    rig.pump_for(120).await?;

    dump_frame_if_enabled("05_after_double_esc_abort", &rig.ring);
    let held_after = rig.input.held_modifiers().len();
    let released_calls = rig.desktop.snapshot().release_all_count;
    let ov_after = rig.desktop.snapshot().overlay.len();
    let submit_clicks = rig.desktop.snapshot().widget("submit_btn").unwrap().clicks;
    let passed = held_after == 0 && released_calls >= 1 && ov_after == 0 && submit_clicks == 0;
    let detail = format!("held_mods_after={held_after}, release_all_calls={released_calls}, overlay_cleared={}, submit_clicks={submit_clicks}", ov_after == 0);
    Ok(rig.report("4. DoubleEscape Abort + ReleaseAll + Overlay Clear", passed, detail, started))
}

async fn scenario_stale_frame_nack() -> anyhow::Result<ScenarioReport> {
    let started = Instant::now();
    let script = vec![vec![ScriptedAction {
        delay_ms: 5,
        command: DesktopCommand::Click {
            at: Point2D::new(0.24, 0.745),
            button: rt_core::MouseButton::Left,
            count: 1,
        },
    }]];

    let mut rig = Rig::start(script).await?;
    rig.upload_frame_if_damaged().await?;

    // Mutate the virtual desktop directly at the Submit button BEFORE executor runs
    rig.desktop.mutate_external_banner("EXTERNAL MUTATION");
    let new_frame = rig.ring.latest().unwrap();

    // Feed a speculative command whose observation_basis is stale (epoch 1 vs current new_frame.sequence)
    let _ = rig.obs_tx.send(new_frame.sequence);
    let stale_cmd = rt_orchestrator::QueuedCommand {
        batch_seq: 99,
        command_id: "stale-click".into(),
        observation_basis: Some(1),
        intent_epoch: 1,
        command: DesktopCommand::Click {
            at: Point2D::new(0.24, 0.745),
            button: rt_core::MouseButton::Left,
            count: 1,
        },
    };
    rig.cmd_tx.send(stale_cmd).await?;
    rig.pump_until(2000, |r| {
        r.metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .input_nacks
            >= 1
    })
    .await?;

    let m = rig.metrics.lock().unwrap_or_else(|e| e.into_inner());
    let passed = m.input_nacks >= 1;
    let detail = format!("input_nacks={}, basis=1, current_epoch={}", m.input_nacks, new_frame.sequence);
    drop(m);
    let _ = rig.verify_qwen_request();
    // Silence unused tier1 warning check
    let _ = tier1_command_decision;
    let _ = SafetyDecision::Allow;
    Ok(rig.report("5. Stale Speculative Click Nack (Freshness Gate)", passed, detail, started))
}

async fn scenario_voice_pipeline_and_barge_in() -> anyhow::Result<ScenarioReport> {
    let started = Instant::now();
    let asr = MockAsrServer::start(vec![
        ("stop", "en"),
        ("open settings and enable dark mode", "en"),
    ])
    .await?;
    let tts = MockTtsServer::start(20, 15).await?;

    let cfg = VoiceEngineConfig {
        asr: AsrConfig {
            host: asr.host(),
            port: asr.port(),
            use_tls: false,
            ..AsrConfig::default()
        },
        tts: TtsConfig {
            host: tts.host(),
            port: tts.port(),
            use_tls: false,
            ..TtsConfig::default()
        },
        vad: Default::default(),
    };
    let pipeline = Arc::new(VoicePipeline::new(cfg));

    let dummy_wav = rt_voice::encode_pcm16_wav(&vec![1000i16; 1600], 16_000);
    let t1 = pipeline.process_utterance_wav(&dummy_wav).await?;
    let t2 = pipeline.process_utterance_wav(&dummy_wav).await?;

    // Stream TTS chunks and fire barge-in after 40ms
    let (atx, mut arx) = mpsc::channel(32);
    let p_clone = Arc::clone(&pipeline);
    let speak_task = tokio::spawn(async move { p_clone.speak_stream("Opening settings now.", atx).await });
    tokio::time::sleep(Duration::from_millis(45)).await;
    pipeline.trigger_barge_in();
    let _ = speak_task.await;

    let mut chunks = 0usize;
    while arx.try_recv().is_ok() {
        chunks += 1;
    }

    asr.stop();
    tts.stop();

    let passed = matches!(t1, VoiceTurnOutcome::Reflex(ReflexCommand::Stop))
        && matches!(t2, VoiceTurnOutcome::Intent { .. })
        && chunks > 0
        && chunks < 20;
    let detail = format!("reflex_stop={:?}, intent={:?}, tts_chunks_before_barge_in={chunks}/20", t1, t2);

    Ok(ScenarioReport {
        name: "6. Voice Pipeline (ASR + Reflex + TTS Barge-In)".into(),
        passed,
        detail,
        ttfa_ms: None,
        total_ms: started.elapsed().as_secs_f64() * 1000.0,
        frames_sent: 0,
        frames_dropped_by_gate: 0,
        avg_jpeg_bytes: 0,
        commands_ok: 0,
        commands_denied: 0,
        commands_confirm: 0,
        input_nacks: 0,
        overlay_items_final: 0,
        qwen_sampling_verified: true,
    })
}


async fn scenario_autonomous_multistep_replan() -> anyhow::Result<ScenarioReport> {
    let started = Instant::now();
    // Turn 1 clicks the email box (no Done!). Turn 2 MUST trigger autonomously
    // when the post-action BinaryFrame + CommandResult arrive, then type + Done.
    let turns = vec![
        vec![ScriptedAction {
            delay_ms: 5,
            command: DesktopCommand::Click {
                at: Point2D::new(0.40, 0.36),
                button: rt_core::MouseButton::Left,
                count: 1,
            },
        }],
        vec![
            ScriptedAction {
                delay_ms: 5,
                command: DesktopCommand::TypeText {
                    text: "auto@skydive.dev".into(),
                },
            },
            ScriptedAction {
                delay_ms: 5,
                command: DesktopCommand::Done {
                    reason: Some("email entered".into()),
                },
            },
        ],
    ];

    let mut rig = Rig::start(turns).await?;
    rig.upload_frame_if_damaged().await?;
    // Send ONLY ONE UserIntent — Turn 2 must fire automatically!
    rig.send_intent(1, "click email and enter auto@skydive.dev")
        .await?;
    rig.pump_until(2500, |r| {
        r.desktop
            .snapshot()
            .widget("email_input")
            .is_some_and(|w| w.value == "auto@skydive.dev")
    })
    .await?;

    let reqs = rig.qwen.recorded_requests();
    let two_turns = reqs.len() == 2;
    let prefix_identical = two_turns
        && reqs[0]
            .json
            .as_ref()
            .zip(reqs[1].json.as_ref())
            .is_some_and(|(a, b)| a["messages"][0] == b["messages"][0]);
    let turn2_has_history = two_turns
        && reqs[1]
            .json
            .as_ref()
            .and_then(|j| j["messages"].as_array())
            .is_some_and(|m| m.len() == 4);
    let email_val = rig
        .desktop
        .snapshot()
        .widget("email_input")
        .map(|w| w.value.clone())
        .unwrap_or_default();

    let passed = two_turns && prefix_identical && turn2_has_history && email_val == "auto@skydive.dev";
    let detail = format!(
        "qwen_turns={}, prefix_cache_identical={}, turn2_msgs_has_history={}, email='{}'",
        reqs.len(),
        prefix_identical,
        turn2_has_history,
        email_val
    );
    Ok(rig.report(
        "7. Autonomous Multi-Step Re-Plan + Prefix Cache",
        passed,
        detail,
        started,
    ))
}

async fn scenario_approval_binding_and_journal_reconciliation() -> anyhow::Result<ScenarioReport> {
    let started = Instant::now();
    let ring = Arc::new(ObservationRing::new(4));
    let desktop = VirtualDesktop::new(1280, 720, Arc::clone(&ring));
    let monitor = Arc::new(InputMonitorState::new());
    let journal = Arc::new(ActionJournal::new());
    let input: Arc<dyn DesktopInput> = Arc::new(desktop.input());
    let overlay: Arc<dyn OverlaySink> = Arc::new(desktop.overlay_sink());

    struct MailWindowSink {
        tx: mpsc::UnboundedSender<BodyToBrain>,
    }
    impl BodyEventSink for MailWindowSink {
        fn send_body_event(&self, event: BodyToBrain) {
            let _ = self.tx.send(event);
        }
        fn force_next_frame(&self) {}
        fn active_window_target(&self) -> Option<rt_core::WindowTarget> {
            Some(rt_core::WindowTarget {
                pid: 42,
                window_id: 7,
                app_name: "OUTLOOK.EXE".into(),
                title: "Compose Mail".into(),
                bounds: rt_core::WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 1280.0,
                    height: 720.0,
                },
                z_index: Some(0),
                is_on_screen: true,
                on_current_space: Some(true),
            })
        }
    }

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn BodyEventSink> = Arc::new(MailWindowSink { tx: ev_tx });
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (obs_tx, obs_rx) = watch::channel(10u64);
    let (_int_tx, int_rx) = watch::channel(1u64);
    let (app_tx, app_rx) = mpsc::unbounded_channel();

    let exec = tokio::spawn(run_executor_actor_with_state(
        cmd_rx,
        obs_rx,
        int_rx,
        Arc::clone(&input),
        Arc::clone(&monitor),
        Arc::clone(&ring),
        overlay,
        sink,
        Arc::clone(&journal),
        Some(app_rx),
        SessionConfig::default(),
    ));

    // 1. Ctrl+Enter in Mail requires confirmation; shift screen epoch before approval -> MUST nack
    cmd_tx
        .send(rt_orchestrator::QueuedCommand {
            batch_seq: 1,
            command_id: "mail-send-stale".into(),
            observation_basis: Some(10),
            intent_epoch: 1,
            command: DesktopCommand::Hotkey {
                modifiers: vec![Modifier::Control],
                key: "enter".into(),
            },
        })
        .await?;
    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = obs_tx.send(11);
    app_tx.send(ApprovalReply {
        batch_seq: 1,
        command_id: "mail-send-stale".into(),
        approved: true,
    })?;
    tokio::time::sleep(Duration::from_millis(30)).await;

    // 2. Approve on matching epoch 11 -> executes once and journals Committed
    cmd_tx
        .send(rt_orchestrator::QueuedCommand {
            batch_seq: 2,
            command_id: "mail-send-fresh".into(),
            observation_basis: Some(11),
            intent_epoch: 1,
            command: DesktopCommand::Hotkey {
                modifiers: vec![Modifier::Control],
                key: "enter".into(),
            },
        })
        .await?;
    tokio::time::sleep(Duration::from_millis(25)).await;
    app_tx.send(ApprovalReply {
        batch_seq: 2,
        command_id: "mail-send-fresh".into(),
        approved: true,
    })?;
    tokio::time::sleep(Duration::from_millis(30)).await;

    drop(cmd_tx);
    let _ = exec.await;

    // 3. Simulate an in-flight action interrupted by disconnect -> reconciles UncertainDisconnect
    journal.record_pending(3, "inflight-submit", 0xBEEF, 11);
    let uncertain = journal.reconcile_on_disconnect();

    let mut nacks = 0usize;
    let mut oks = 0usize;
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            BodyToBrain::InputNack { .. } => nacks += 1,
            BodyToBrain::CommandResult { status, .. } if status == "ok" => oks += 1,
            _ => {}
        }
    }
    let committed = journal
        .snapshot()
        .iter()
        .filter(|e| e.status == JournalStatus::Committed)
        .count();
    let passed = nacks == 1 && oks == 1 && committed == 1 && uncertain.len() == 1;
    let detail = format!(
        "stale_approval_nacks={nacks}, fresh_approved_ok={oks}, journal_committed={committed}, disconnect_uncertain={}",
        uncertain.len()
    );

    Ok(ScenarioReport {
        name: "8. Active-Window Safety + Screen-Bound Approval + ActionJournal".into(),
        passed,
        detail,
        ttfa_ms: None,
        total_ms: started.elapsed().as_secs_f64() * 1000.0,
        frames_sent: 0,
        frames_dropped_by_gate: 0,
        avg_jpeg_bytes: 0,
        commands_ok: oks,
        commands_denied: 0,
        commands_confirm: 1,
        input_nacks: nacks,
        overlay_items_final: 0,
        qwen_sampling_verified: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn all_eight_open_skydive_e2e_scenarios_pass() {
        let reports = run_all_scenarios().await.expect("scenarios run");
        assert_eq!(reports.len(), 8);
        for r in &reports {
            assert!(r.passed, "scenario failed: {} — {}", r.name, r.detail);
        }
    }
}
