// SPDX-License-Identifier: MIT

use crate::fast_paths::{BrowserController, FastPathOutcome};
use crate::freshness::{check_command_freshness, FreshnessCheck};
use crate::journal::ActionJournal;
use rt_core::{
    ActionSpeed, ActionUpdate, ActionUpdateOp, BodyToBrain, DesktopCommand, Modifier,
    ObservationRing, OverlayCommand, Point2D, WindowBounds, WindowTarget,
};
use rt_input::{DesktopInput, InputMonitorState};
use rt_safety::{
    command_digest, tier1_command_decision, ApprovalLedger, SafetyDecision, SafetyPolicy,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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
pub struct ApprovalReply {
    pub batch_seq: u64,
    pub command_id: String,
    pub approved: bool,
}

#[derive(Clone)]
pub struct SessionConfig {
    pub speed: ActionSpeed,
    pub display_width: f64,
    pub display_height: f64,
    /// Virtual-desktop top-left origin of the captured monitor (non-zero when
    /// targeting a secondary monitor or negative-origin layout).
    pub origin_x: f64,
    pub origin_y: f64,
    /// When true, actions animate the virtual cursor and journal without
    /// injecting real OS mouse/keyboard events.
    pub dry_run: bool,
    /// Explicit opt-in for `DesktopCommand::Shell` execution (off by default).
    pub allow_shell: bool,
    pub safety_policy: SafetyPolicy,
    /// Semantic fast-path controller for `DesktopCommand::Browser` (Wave 2).
    /// `None` keeps the honest "controller not attached" error so existing
    /// callers and `SessionConfig::default()` behave exactly as before.
    pub browser_controller: Option<Arc<dyn BrowserController>>,
    /// Optional live-updated speed profile (from HUD / Launcher) overriding `speed`.
    pub live_speed: Option<watch::Receiver<ActionSpeed>>,
}

impl SessionConfig {
    pub fn effective_speed(&self) -> ActionSpeed {
        self.live_speed
            .as_ref()
            .map(|rx| *rx.borrow())
            .unwrap_or(self.speed)
    }
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            speed: ActionSpeed::Balanced,
            display_width: 1280.0,
            display_height: 720.0,
            origin_x: 0.0,
            origin_y: 0.0,
            dry_run: false,
            allow_shell: false,
            safety_policy: SafetyPolicy::default(),
            browser_controller: None,
            live_speed: None,
        }
    }
}

/// Manual `Debug`: `dyn BrowserController` is not `Debug`, so the derive on
/// the struct was replaced while `Clone` (which `Arc<dyn ..>` supports) stays.
impl std::fmt::Debug for SessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionConfig")
            .field("speed", &self.speed)
            .field("display_width", &self.display_width)
            .field("display_height", &self.display_height)
            .field("origin_x", &self.origin_x)
            .field("origin_y", &self.origin_y)
            .field("dry_run", &self.dry_run)
            .field("allow_shell", &self.allow_shell)
            .field("safety_policy", &self.safety_policy)
            .field(
                "browser_controller",
                &self
                    .browser_controller
                    .as_ref()
                    .map(|_| "<BrowserController>"),
            )
            .finish()
    }
}

/// Callback invoked for `DesktopCommand::Overlay` and virtual cursor motion
/// without blocking input dispatch.
pub trait OverlaySink: Send + Sync {
    fn apply_overlay(&self, cmd: OverlayCommand);

    fn move_virtual_cursor(&self, _to: Point2D, _glide_ms: u64) {}

    fn pulse_click(&self, _at: Point2D) {}
}

/// Callback invoked when the executor finishes, nacks, or aborts a command,
/// and for live active-window safety lookup + HUD notifications.
pub trait BodyEventSink: Send + Sync {
    fn send_body_event(&self, event: BodyToBrain);
    fn force_next_frame(&self);

    /// Returns the live foreground window metadata if available so Tier-1
    /// safety evaluates against the real active app/title.
    fn active_window_target(&self) -> Option<WindowTarget> {
        None
    }

    /// Emits a line-delimited HUD command (`status ...`, `confirm_prompt ...`,
    /// `clear_confirm`) if a HUD is attached.
    fn notify_hud(&self, _command: String) {}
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
                self.in_flight.insert(update.command_id, update.fields);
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

/// Backward-compatible wrapper launching `run_executor_actor_with_state` with a
/// local `ActionJournal` and non-interactive confirmation handling.
#[allow(clippy::too_many_arguments)]
pub async fn run_executor_actor(
    rx: mpsc::Receiver<QueuedCommand>,
    observation_rx: watch::Receiver<u64>,
    intent_rx: watch::Receiver<u64>,
    input: Arc<dyn DesktopInput>,
    monitor: Arc<InputMonitorState>,
    ring: Arc<ObservationRing>,
    overlay: Arc<dyn OverlaySink>,
    sink: Arc<dyn BodyEventSink>,
    config: SessionConfig,
) {
    let journal = Arc::new(ActionJournal::new());
    run_executor_actor_with_state(
        rx,
        observation_rx,
        intent_rx,
        input,
        monitor,
        ring,
        overlay,
        sink,
        journal,
        None,
        config,
    )
    .await;
}

/// Runs the speculative executor loop against a `DesktopInput` backend,
/// enforcing:
/// - hard abort epochs & physical mouse/keyboard takeover pause
/// - visual freshness gating (`observation_epoch` + local patch diff)
/// - live active-window Tier-1 safety checks
/// - NOCA-inspired single-use, screen-epoch-bound `ApprovalLedger` confirmation
/// - pre-dispatch write-ahead `ActionJournal` logging
/// - smooth virtual cursor glide & click ripple animation
#[allow(clippy::too_many_arguments)]
pub async fn run_executor_actor_with_state(
    mut rx: mpsc::Receiver<QueuedCommand>,
    mut observation_rx: watch::Receiver<u64>,
    mut intent_rx: watch::Receiver<u64>,
    input: Arc<dyn DesktopInput>,
    monitor: Arc<InputMonitorState>,
    ring: Arc<ObservationRing>,
    overlay: Arc<dyn OverlaySink>,
    sink: Arc<dyn BodyEventSink>,
    journal: Arc<ActionJournal>,
    mut approval_rx: Option<mpsc::UnboundedReceiver<ApprovalReply>>,
    config: SessionConfig,
) {
    let mut last_abort = monitor.snapshot().abort_epoch;
    let mut last_physical = monitor.snapshot().physical_epoch;
    let mut last_intent_epoch: u64 = 0;
    let mut last_intent_gen: u64 = monitor.intent_baseline().0;
    let mut dropped_batch_seq: Option<u64> = None;
    let mut active_batch_seq: Option<u64> = None;
    let mut self_post_action_obs: Option<u64> = None;
    let approval_ledger = Mutex::new(ApprovalLedger::default());

    while let Some(item) = rx.recv().await {
        // When a fresh user intent begins, re-anchor physical & abort baselines
        // to the snapshot captured when that intent started — never let mouse
        // movement, typing, or a previous Stop from *before* this command drop it!
        let (intent_gen, base_phys, base_abort) = monitor.intent_baseline();
        if item.intent_epoch != last_intent_epoch || intent_gen != last_intent_gen {
            last_intent_epoch = item.intent_epoch;
            if intent_gen != last_intent_gen {
                last_intent_gen = intent_gen;
                last_physical = base_phys;
                last_abort = base_abort;
            } else {
                let fresh = monitor.snapshot();
                last_physical = fresh.physical_epoch;
                last_abort = fresh.abort_epoch;
            }
            dropped_batch_seq = None;
        }

        let snap = monitor.snapshot();
        // Never recursively drop cleanup commands emitted by a Stop itself.
        let is_cleanup = matches!(
            item.command,
            DesktopCommand::ReleaseAll | DesktopCommand::Overlay(OverlayCommand::ClearAll)
        );
        if !is_cleanup && snap.abort_epoch != last_abort {
            last_abort = snap.abort_epoch;
            let _ = input.release_all();
            sink.notify_hud("clear_confirm".to_owned());
            sink.notify_hud("status Stopped".to_owned());
            sink.send_body_event(BodyToBrain::StopRequested {
                reason: "abort_epoch triggered".to_owned(),
            });
            dropped_batch_seq = Some(item.batch_seq);
            continue;
        }
        // Non-destructive Guide Mode overlays and Stop cleanup commands
        // (`ReleaseAll`, `ClearAll`) never fight the user's physical cursor.
        let is_non_destructive = is_cleanup
            || matches!(
                item.command,
                DesktopCommand::Overlay(_)
                    | DesktopCommand::Done { .. }
                    | DesktopCommand::Infeasible { .. }
                    | DesktopCommand::Noop { .. }
            );
        if !is_non_destructive && snap.physical_epoch != last_physical {
            last_physical = snap.physical_epoch;
            let _ = input.release_all();
            sink.notify_hud("status Paused — you have control".to_owned());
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

        let target = sink.active_window_target().unwrap_or_else(|| WindowTarget {
            pid: 0,
            window_id: 0,
            app_name: String::new(),
            title: String::new(),
            bounds: WindowBounds {
                x: config.origin_x,
                y: config.origin_y,
                width: config.display_width,
                height: config.display_height,
            },
            z_index: None,
            is_on_screen: true,
            on_current_space: Some(true),
        });
        let verdict = tier1_command_decision(&item.command, &target, &config.safety_policy);
        match verdict.decision {
            SafetyDecision::Allow => {}
            SafetyDecision::Confirm { reason } => {
                // If an interactive approval channel is wired (live HUD / CLI),
                // issue a single-use epoch-bound token and wait for human approval.
                if let Some(ref mut rx_approval) = approval_rx {
                    let countdown_ms = verdict.countdown_ms.unwrap_or(10_000).max(3_000);
                    {
                        let mut ledger = approval_ledger.lock().unwrap_or_else(|e| e.into_inner());
                        ledger.expire_stale(current_obs);
                        ledger.issue(item.batch_seq, &item.command_id, &item.command, current_obs);
                    }
                    sink.notify_hud(format!("confirm_prompt {countdown_ms} {reason}"));
                    let wait_deadline = Duration::from_millis(countdown_ms.max(15_000));
                    let approved = wait_for_approval(
                        rx_approval,
                        item.batch_seq,
                        &item.command_id,
                        &monitor,
                        last_abort,
                        wait_deadline,
                    )
                    .await;
                    sink.notify_hud("clear_confirm".to_owned());
                    if !approved {
                        sink.send_body_event(BodyToBrain::CommandResult {
                            batch_seq: item.batch_seq,
                            command_id: item.command_id,
                            status: "confirm_required".to_owned(),
                            elapsed_ms: 0.0,
                            held_modifiers: input.held_modifiers(),
                            detail: Some(format!("unapproved: {reason}")),
                        });
                        dropped_batch_seq = Some(item.batch_seq);
                        continue;
                    }
                    // Verify single-use token against the live screen epoch AFTER approval!
                    let post_approval_obs = *observation_rx.borrow_and_update();
                    let verify_res = approval_ledger
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .verify_and_consume(
                            item.batch_seq,
                            &item.command_id,
                            &item.command,
                            post_approval_obs,
                        );
                    if let Err(err) = verify_res {
                        dropped_batch_seq = Some(item.batch_seq);
                        sink.notify_hud("status Screen changed — approval expired".to_owned());
                        sink.send_body_event(BodyToBrain::InputNack {
                            batch_seq: item.batch_seq,
                            reason: format!("approval invalidated before dispatch: {err:?}"),
                            current_observation_epoch: post_approval_obs,
                            held_modifiers: input.held_modifiers(),
                        });
                        continue;
                    }
                } else {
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
            }
            SafetyDecision::Deny { reason } => {
                sink.notify_hud(format!("status Blocked: {reason}"));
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

        // Write-ahead pre-dispatch journal entry for mutating actions.
        let is_mutating = !matches!(
            item.command,
            DesktopCommand::Overlay(_)
                | DesktopCommand::Done { .. }
                | DesktopCommand::Infeasible { .. }
                | DesktopCommand::Noop { .. }
                | DesktopCommand::Sleep { .. }
                | DesktopCommand::WaitDamage { .. }
                | DesktopCommand::Inspect { .. }
        );
        if is_mutating {
            journal.record_pending(
                item.batch_seq,
                &item.command_id,
                command_digest(&item.command),
                current_obs,
            );
        }

        sink.notify_hud(format!("status {}", describe_command(&item.command)));
        let started = Instant::now();
        let (status, detail) =
            dispatch_command(&item.command, &input, &overlay, &config).await;

        if is_mutating {
            if status == "ok" {
                journal.mark_committed(item.batch_seq, &item.command_id);
            } else {
                journal.mark_aborted(item.batch_seq, &item.command_id);
            }
        }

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

async fn wait_for_approval(
    rx: &mut mpsc::UnboundedReceiver<ApprovalReply>,
    batch_seq: u64,
    command_id: &str,
    monitor: &InputMonitorState,
    initial_abort: u64,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut poll = tokio::time::interval(Duration::from_millis(25));
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            _ = poll.tick() => {
                if monitor.snapshot().abort_epoch != initial_abort {
                    return false;
                }
            }
            reply = rx.recv() => {
                match reply {
                    Some(r) if r.batch_seq == batch_seq && r.command_id == command_id => {
                        return r.approved;
                    }
                    Some(r) if r.batch_seq == 0 && r.command_id.is_empty() => {
                        // Wildcard HUD "Allow" button approval for the currently displayed prompt.
                        return r.approved;
                    }
                    Some(_) => continue,
                    None => return false,
                }
            }
        }
    }
}

fn describe_command(cmd: &DesktopCommand) -> String {
    match cmd {
        DesktopCommand::Move { to } => format!("Moving cursor ({:.2}, {:.2})", to.x, to.y),
        DesktopCommand::Click { at, .. } => format!("Clicking ({:.2}, {:.2})", at.x, at.y),
        DesktopCommand::Drag { from, to, .. } => {
            format!("Dragging ({:.2},{:.2}) -> ({:.2},{:.2})", from.x, from.y, to.x, to.y)
        }
        DesktopCommand::Scroll { delta_y, .. } => {
            if *delta_y >= 0.0 {
                "Scrolling down".to_owned()
            } else {
                "Scrolling up".to_owned()
            }
        }
        DesktopCommand::KeyPress { key } => format!("Pressing {key}"),
        DesktopCommand::KeyHold { key, down } => {
            if *down {
                format!("Holding {key}")
            } else {
                format!("Releasing {key}")
            }
        }
        DesktopCommand::Hotkey { modifiers, key } => format!("Hotkey {modifiers:?}+{key}"),
        DesktopCommand::TypeText { text } => {
            let preview: String = text.chars().take(24).collect();
            format!("Typing \"{preview}\"")
        }
        DesktopCommand::Overlay(_) => "Guiding on screen".to_owned(),
        DesktopCommand::OpenApp { app } => format!("Opening {app}"),
        DesktopCommand::Shell { command, .. } => {
            let preview: String = command.chars().take(28).collect();
            format!("Shell: {preview}")
        }
        DesktopCommand::Done { reason } => reason
            .clone()
            .unwrap_or_else(|| "Done — ready for next command".to_owned()),
        DesktopCommand::Infeasible { reason } => reason
            .clone()
            .unwrap_or_else(|| "Unable to complete request".to_owned()),
        DesktopCommand::ReleaseAll => "Releasing held inputs".to_owned(),
        DesktopCommand::Sleep { .. } | DesktopCommand::WaitDamage { .. } => "Waiting for UI".to_owned(),
        DesktopCommand::Inspect { .. } => "Inspecting screen".to_owned(),
        DesktopCommand::Confirm { reason, .. } => format!("Confirm: {reason}"),
        DesktopCommand::Browser { action, .. } => format!("Browser: {action}"),
        DesktopCommand::Noop { .. } => "Idle".to_owned(),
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
    let ox = config.origin_x;
    let oy = config.origin_y;
    let speed = config.effective_speed();

    // Animate virtual cursor & click ripples non-blockingly for all pointer actions.
    match cmd {
        DesktopCommand::Move { to } => overlay.move_virtual_cursor(*to, speed.cursor_glide_ms()),
        DesktopCommand::Click { at, .. } => {
            overlay.move_virtual_cursor(*at, speed.cursor_glide_ms());
            overlay.pulse_click(*at);
        }
        DesktopCommand::Drag { from, to, .. } => {
            overlay.move_virtual_cursor(*from, speed.cursor_glide_ms());
            overlay.pulse_click(*from);
            overlay.move_virtual_cursor(*to, speed.cursor_glide_ms().max(80));
        }
        DesktopCommand::Scroll { at: Some(pt), .. } => {
            overlay.move_virtual_cursor(*pt, speed.cursor_glide_ms());
        }
        _ => {}
    }

    match cmd.clone() {
        DesktopCommand::Overlay(ov) => {
            overlay.apply_overlay(ov);
            ("ok".to_owned(), None)
        }
        DesktopCommand::Sleep { ms } => {
            tokio::time::sleep(Duration::from_millis(ms.min(5_000))).await;
            ("ok".to_owned(), None)
        }
        DesktopCommand::Done { reason }
        | DesktopCommand::Infeasible { reason }
        | DesktopCommand::Noop { reason } => ("ok".to_owned(), reason),
        DesktopCommand::WaitDamage { .. } | DesktopCommand::Inspect { .. } => {
            ("ok".to_owned(), None)
        }
        DesktopCommand::Confirm { reason, .. } => ("confirm_required".to_owned(), Some(reason)),
        DesktopCommand::OpenApp { app } => {
            if config.dry_run {
                return ("ok".to_owned(), Some(format!("dry-run open_app: {app}")));
            }
            let app_name = app.clone();
            match tokio::task::spawn_blocking(move || crate::app_launcher::launch_app(&app_name))
                .await
            {
                Ok(Ok(detail)) => ("ok".to_owned(), Some(detail)),
                Ok(Err(err)) => ("error".to_owned(), Some(err)),
                Err(err) => ("error".to_owned(), Some(format!("join error: {err}"))),
            }
        }
        DesktopCommand::Shell {
            command,
            timeout_ms,
        } => {
            if !config.allow_shell {
                return (
                    "denied".to_owned(),
                    Some(format!(
                        "shell fast-path requires explicit --allow-shell opt-in: {command}"
                    )),
                );
            }
            if config.dry_run {
                return ("ok".to_owned(), Some(format!("dry-run shell: {command}")));
            }
            run_opt_in_shell(&command, timeout_ms.unwrap_or(10_000)).await
        }
        DesktopCommand::Browser { action, selector, value } => {
            if config.dry_run {
                return ("ok".to_owned(), Some(format!("dry-run browser {action}")));
            }
            if let Some(ctrl) = &config.browser_controller {
                match ctrl
                    .execute_browser(&action, selector.as_deref(), value.as_deref())
                    .await
                {
                    FastPathOutcome { ok: true, detail } => ("ok".to_owned(), Some(detail)),
                    FastPathOutcome { ok: false, detail } => ("error".to_owned(), Some(detail)),
                }
            } else {
                (
                    "error".to_owned(),
                    Some(format!(
                        "browser fast-path controller not attached for action `{action}`"
                    )),
                )
            }
        }
        other => {
            if config.dry_run {
                return ("ok".to_owned(), Some(format!("dry-run: {other:?}")));
            }
            let input_clone = Arc::clone(input);
            let res = tokio::task::spawn_blocking(move || match other {
                DesktopCommand::Move { to } => {
                    input_clone.move_cursor(ox + to.x * w, oy + to.y * h, speed)
                }
                DesktopCommand::Click { at, button, count } => {
                    input_clone.click(ox + at.x * w, oy + at.y * h, button, count, speed)
                }
                DesktopCommand::Drag { from, to, button } => input_clone.drag(
                    ox + from.x * w,
                    oy + from.y * h,
                    ox + to.x * w,
                    oy + to.y * h,
                    button,
                    speed,
                ),
                DesktopCommand::Scroll {
                    at,
                    delta_x,
                    delta_y,
                } => {
                    if let Some(pt) = at {
                        input_clone.move_cursor(ox + pt.x * w, oy + pt.y * h, speed)?;
                    }
                    input_clone.scroll(
                        (-delta_x * 120.0).round() as i32,
                        (-delta_y * 120.0).round() as i32,
                    )
                }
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

async fn run_opt_in_shell(command: &str, timeout_ms: u64) -> (String, Option<String>) {
    let dur = Duration::from_millis(timeout_ms.clamp(500, 30_000));
    #[cfg(target_os = "windows")]
    let mut proc = {
        let mut c = tokio::process::Command::new("powershell");
        c.args(["-NoProfile", "-Command", command]);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut proc = {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-lc", command]);
        c
    };
    match tokio::time::timeout(dur, proc.output()).await {
        Ok(Ok(out)) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let snippet: String = format!("{stdout}{stderr}").chars().take(240).collect();
            if out.status.success() {
                ("ok".to_owned(), Some(snippet))
            } else {
                (
                    "error".to_owned(),
                    Some(format!("exit {}: {snippet}", out.status)),
                )
            }
        }
        Ok(Err(err)) => ("error".to_owned(), Some(format!("shell spawn failed: {err}"))),
        Err(_) => ("error".to_owned(), Some("shell command timed out".to_owned())),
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
        let mut ticker = tokio::time::interval(Duration::from_millis(5));
        loop {
            ticker.tick().await;
            let snap = monitor.snapshot();
            if snap.abort_epoch != last_abort {
                last_abort = snap.abort_epoch;
                let _ = input.release_all();
                let _held: Vec<Modifier> = input.held_modifiers();
                sink.notify_hud("clear_confirm".to_owned());
                sink.notify_hud("status Stopped".to_owned());
                sink.send_body_event(BodyToBrain::StopRequested {
                    reason: format!("{:?}", snap.last_kind),
                });
            }
        }
    })
}
