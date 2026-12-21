// SPDX-License-Identifier: MIT

use crate::freshness::{check_command_freshness, FreshnessCheck};
use rt_core::{
    ActionSpeed, ActionUpdate, ActionUpdateOp, BodyToBrain, DesktopCommand, Modifier,
    ObservationRing, OverlayCommand, WindowBounds, WindowTarget,
};
use rt_input::{DesktopInput, InputMonitorState};
use rt_safety::{tier1_command_decision, SafetyDecision, SafetyPolicy};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentState {
    Idle,
    Running,
    PausedByUser,
    AwaitingConfirmation,
    Stopped,
}

#[derive(Clone, Debug)]
pub struct QueuedCommand {
    pub batch_seq: u64,
    pub command_id: String,
    pub observation_basis: Option<u64>,
    pub intent_epoch: u64,
    pub command: DesktopCommand,
}

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub speed: ActionSpeed,
    pub display_width: f64,
    pub display_height: f64,
    pub safety_policy: SafetyPolicy,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            speed: ActionSpeed::Balanced,
            display_width: 1280.0,
            display_height: 720.0,
            safety_policy: SafetyPolicy::default(),
        }
    }
}

/// Callback invoked for `DesktopCommand::Overlay` without blocking input dispatch.
pub trait OverlaySink: Send + Sync {
    fn apply_overlay(&self, cmd: OverlayCommand);
}

/// Callback invoked when the executor finishes, nacks, or aborts a command.
pub trait BodyEventSink: Send + Sync {
    fn send_body_event(&self, event: BodyToBrain);
    fn force_next_frame(&self);
}

/// Reassembles incremental `ActionUpdate`s into complete `DesktopCommand`s as
/// soon as `op == Ready` arrives, enabling Action 1 dispatch while Action 2 decodes.
#[derive(Default)]
pub struct ActionAssembler {
    in_flight: HashMap<String, serde_json::Value>,
}

impl ActionAssembler {
    pub fn push(&mut self, update: ActionUpdate, intent_epoch: u64) -> Option<QueuedCommand> {
        match update.op {
            ActionUpdateOp::Begin => {
                self.in_flight
                    .insert(update.command_id, update.fields);
                None
            }
            ActionUpdateOp::Delta => {
                let entry = self
                    .in_flight
                    .entry(update.command_id)
                    .or_insert_with(|| serde_json::json!({}));
                if let (Some(dst), Some(src)) = (entry.as_object_mut(), update.fields.as_object()) {
                    for (k, v) in src {
                        dst.insert(k.clone(), v.clone());
                    }
                }
                None
            }
            ActionUpdateOp::Cancelled => {
                self.in_flight.remove(&update.command_id);
                None
            }
            ActionUpdateOp::Ready => {
                self.in_flight.remove(&update.command_id);
                let command: DesktopCommand = serde_json::from_value(update.fields).ok()?;
                Some(QueuedCommand {
                    batch_seq: update.batch_seq,
                    command_id: update.command_id,
                    observation_basis: update.observation_basis,
                    intent_epoch,
                    command,
                })
            }
        }
    }

    pub fn clear(&mut self) {
        self.in_flight.clear();
    }
}

/// Runs the speculative executor loop against a `DesktopInput` backend,
/// enforcing abort epochs, user takeover pauses, freshness gating, and Tier-1 safety.
pub async fn run_executor_actor(
    mut rx: mpsc::Receiver<QueuedCommand>,
    mut observation_rx: watch::Receiver<u64>,
    mut intent_rx: watch::Receiver<u64>,
    input: Arc<dyn DesktopInput>,
    monitor: Arc<InputMonitorState>,
    ring: Arc<ObservationRing>,
    overlay: Arc<dyn OverlaySink>,
    sink: Arc<dyn BodyEventSink>,
    config: SessionConfig,
) {
    let mut last_abort = monitor.snapshot().abort_epoch;
    let mut last_physical = monitor.snapshot().physical_epoch;
    let mut dropped_batch_seq: Option<u64> = None;
    let mut active_batch_seq: Option<u64> = None;
    let mut self_post_action_obs: Option<u64> = None;

    while let Some(item) = rx.recv().await {
        let snap = monitor.snapshot();
        if snap.abort_epoch != last_abort {
            last_abort = snap.abort_epoch;
            let _ = input.release_all();
            sink.send_body_event(BodyToBrain::StopRequested {
                reason: "abort_epoch triggered".to_owned(),
            });
            dropped_batch_seq = Some(item.batch_seq);
            continue;
        }
        if snap.physical_epoch != last_physical {
            last_physical = snap.physical_epoch;
            let _ = input.release_all();
            sink.send_body_event(BodyToBrain::InputNack {
                batch_seq: item.batch_seq,
                reason: "user physical input takeover".to_owned(),
                current_observation_epoch: *observation_rx.borrow_and_update(),
                held_modifiers: input.held_modifiers(),
            });
            dropped_batch_seq = Some(item.batch_seq);
            continue;
        }
        if dropped_batch_seq == Some(item.batch_seq) {
            continue;
        }
        if item.intent_epoch != *intent_rx.borrow_and_update() {
            continue;
        }

        let current_obs = *observation_rx.borrow_and_update();
        // Subsequent actions in the same speculative batch should not self-nack
        // on visual changes caused by our own preceding action in that batch,
        // while still catching unexpected external mutations between steps.
        let effective_basis = if active_batch_seq == Some(item.batch_seq) {
            self_post_action_obs.or(item.observation_basis)
        } else {
            item.observation_basis
        };
        if let FreshnessCheck::Stale { reason } =
            check_command_freshness(&item.command, effective_basis, current_obs, &ring)
        {
            dropped_batch_seq = Some(item.batch_seq);
            sink.send_body_event(BodyToBrain::InputNack {
                batch_seq: item.batch_seq,
                reason,
                current_observation_epoch: current_obs,
                held_modifiers: input.held_modifiers(),
            });
            continue;
        }

        let target = WindowTarget {
            pid: 0,
            window_id: 0,
            app_name: String::new(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: config.display_width,
                height: config.display_height,
            },
            z_index: None,
            is_on_screen: true,
            on_current_space: Some(true),
        };
        let verdict = tier1_command_decision(&item.command, &target, &config.safety_policy);
        match verdict.decision {
            SafetyDecision::Allow => {}
            SafetyDecision::Confirm { reason } => {
                sink.send_body_event(BodyToBrain::CommandResult {
                    batch_seq: item.batch_seq,
                    command_id: item.command_id,
                    status: "confirm_required".to_owned(),
                    elapsed_ms: 0.0,
                    held_modifiers: input.held_modifiers(),
                    detail: Some(reason),
                });
                continue;
            }
            SafetyDecision::Deny { reason } => {
                sink.send_body_event(BodyToBrain::CommandResult {
                    batch_seq: item.batch_seq,
                    command_id: item.command_id,
                    status: "denied".to_owned(),
                    elapsed_ms: 0.0,
                    held_modifiers: input.held_modifiers(),
                    detail: Some(reason),
                });
                continue;
            }
        }

        let started = Instant::now();
        let (status, detail) =
            dispatch_command(&item.command, &input, &overlay, &config).await;
        active_batch_seq = Some(item.batch_seq);
        self_post_action_obs = ring
            .latest()
            .map(|f| f.sequence)
            .or_else(|| Some(*observation_rx.borrow_and_update()));
        sink.force_next_frame();
        sink.send_body_event(BodyToBrain::CommandResult {
            batch_seq: item.batch_seq,
            command_id: item.command_id,
            status,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            held_modifiers: input.held_modifiers(),
            detail,
        });
    }
}

async fn dispatch_command(
    cmd: &DesktopCommand,
    input: &Arc<dyn DesktopInput>,
    overlay: &Arc<dyn OverlaySink>,
    config: &SessionConfig,
) -> (String, Option<String>) {
    let w = config.display_width;
    let h = config.display_height;
    let speed = config.speed;

    match cmd.clone() {
        DesktopCommand::Overlay(ov) => {
            overlay.apply_overlay(ov);
            ("ok".to_owned(), None)
        }
        DesktopCommand::Sleep { ms } => {
            tokio::time::sleep(std::time::Duration::from_millis(ms.min(5_000))).await;
            ("ok".to_owned(), None)
        }
        DesktopCommand::Done { reason }
        | DesktopCommand::Infeasible { reason }
        | DesktopCommand::Noop { reason } => ("ok".to_owned(), reason),
        DesktopCommand::WaitDamage { .. } | DesktopCommand::Inspect { .. } => {
            ("ok".to_owned(), None)
        }
        DesktopCommand::Confirm { reason, .. } => ("confirm_required".to_owned(), Some(reason)),
        DesktopCommand::Shell { command, .. } => (
            "denied".to_owned(),
            Some(format!(
                "shell fast-path requires explicit opt-in controller: {command}"
            )),
        ),
        DesktopCommand::Browser { action, .. } => (
            "error".to_owned(),
            Some(format!(
                "browser fast-path controller not attached for action `{action}`"
            )),
        ),
        other => {
            let input_clone = Arc::clone(input);
            let res = tokio::task::spawn_blocking(move || match other {
                DesktopCommand::Move { to } => input_clone.move_cursor(to.x * w, to.y * h, speed),
                DesktopCommand::Click { at, button, count } => {
                    input_clone.click(at.x * w, at.y * h, button, count, speed)
                }
                DesktopCommand::Drag { from, to, button } => {
                    input_clone.drag(from.x * w, from.y * h, to.x * w, to.y * h, button, speed)
                }
                DesktopCommand::Scroll {
                    delta_x, delta_y, ..
                } => input_clone.scroll(
                    (-delta_x * 120.0).round() as i32,
                    (-delta_y * 120.0).round() as i32,
                ),
                DesktopCommand::KeyPress { key } => input_clone.key_press(&key),
                DesktopCommand::KeyHold { key, down } => input_clone.key_hold(&key, down),
                DesktopCommand::Hotkey { modifiers, key } => input_clone.hotkey(&modifiers, &key),
                DesktopCommand::TypeText { text } => input_clone.type_text(&text),
                DesktopCommand::ReleaseAll => input_clone.release_all(),
                _ => Ok(()),
            })
            .await;

            match res {
                Ok(Ok(())) => ("ok".to_owned(), None),
                Ok(Err(e)) => ("error".to_owned(), Some(e.to_string())),
                Err(e) => ("error".to_owned(), Some(format!("join error: {e}"))),
            }
        }
    }
}

/// Spawns a lightweight watchdog actor that immediately calls `release_all()`
/// on hard abort (`DoubleEscape` / `HudStop`).
pub fn spawn_abort_watchdog(
    monitor: Arc<InputMonitorState>,
    input: Arc<dyn DesktopInput>,
    sink: Arc<dyn BodyEventSink>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_abort = monitor.snapshot().abort_epoch;
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(5));
        loop {
            ticker.tick().await;
            let snap = monitor.snapshot();
            if snap.abort_epoch != last_abort {
                last_abort = snap.abort_epoch;
                let _ = input.release_all();
                let _held: Vec<Modifier> = input.held_modifiers();
                sink.send_body_event(BodyToBrain::StopRequested {
                    reason: format!("{:?}", snap.last_kind),
                });
            }
        }
    })
}
