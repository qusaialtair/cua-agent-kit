// SPDX-License-Identifier: MIT

use rt_core::{ObservationRing, PlannedAction, WindowTarget};
use rt_driver::{CuaDriverClient, DriverError};
use rt_safety::{tier1_decision, SafetyDecision};
use serde_json::json;
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExecutorError {
    #[error(transparent)]
    Driver(#[from] DriverError),
    #[error("there is no captured frame to use as an action basis")]
    NoObservationBasis,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionStatus {
    Executed,
    Done,
    Noop,
    Waited,
    ConfirmationRequired,
    Denied,
    Stale,
}

#[derive(Clone, Debug)]
pub struct ExecutionReport {
    pub status: ExecutionStatus,
    pub detail: String,
    pub dispatch_latency_ms: Option<f64>,
    pub generation: u64,
}

pub struct ActionExecutor<'a> {
    pub driver: &'a CuaDriverClient,
    pub freshness_window: Duration,
}

impl<'a> ActionExecutor<'a> {
    pub async fn execute(
        &self,
        action: &PlannedAction,
        target: &WindowTarget,
        ring: &ObservationRing,
        basis_generation: u64,
    ) -> Result<ExecutionReport, ExecutorError> {
        let proof = ring.proof();
        if proof.generation == 0 {
            return Err(ExecutorError::NoObservationBasis);
        }
        if proof.generation != basis_generation {
            return Ok(report(
                ExecutionStatus::Stale,
                format!(
                    "observation generation changed from {basis_generation} to {} before dispatch",
                    proof.generation
                ),
                None,
                proof.generation,
            ));
        }
        if !proof.is_fresh(self.freshness_window) {
            return Ok(report(
                ExecutionStatus::Stale,
                "observation proof is outside the freshness window".to_owned(),
                None,
                proof.generation,
            ));
        }

        match tier1_decision(action, target) {
            SafetyDecision::Allow => {}
            SafetyDecision::Confirm { reason } => {
                return Ok(report(
                    ExecutionStatus::ConfirmationRequired,
                    reason,
                    None,
                    proof.generation,
                ));
            }
            SafetyDecision::Deny { reason } => {
                return Ok(report(ExecutionStatus::Denied, reason, None, proof.generation));
            }
        }

        let started = Instant::now();
        match action {
            PlannedAction::Click { x, y } => {
                let frame = ring.latest().ok_or(ExecutorError::NoObservationBasis)?;
                let (native_x, native_y) = frame.geometry.normalized_to_native(*x, *y);
                let outcome = self
                    .driver
                    .click_window_pixel(target, native_x, native_y)
                    .await?
                    .ensure_success("click")?;
                Ok(report(
                    ExecutionStatus::Executed,
                    format!(
                        "clicked normalized ({x:.3},{y:.3}) as window pixels ({native_x:.1},{native_y:.1}){}",
                        suffix(&outcome.text)
                    ),
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::Type { text } => {
                let outcome = self
                    .driver
                    .type_text(target, text)
                    .await?
                    .ensure_success("type_text")?;
                Ok(report(
                    ExecutionStatus::Executed,
                    format!("typed {} characters{}", text.chars().count(), suffix(&outcome.text)),
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::Key { key } => {
                let outcome = self
                    .driver
                    .press_key(target, key)
                    .await?
                    .ensure_success("press_key")?;
                Ok(report(
                    ExecutionStatus::Executed,
                    format!("pressed {key}{}", suffix(&outcome.text)),
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::Scroll { delta_x, delta_y } => {
                let frame = ring.latest().ok_or(ExecutorError::NoObservationBasis)?;
                let direction = if delta_y.abs() >= delta_x.abs() {
                    if *delta_y >= 0.0 { "down" } else { "up" }
                } else if *delta_x >= 0.0 {
                    "right"
                } else {
                    "left"
                };
                let amount = ((delta_x.abs().max(delta_y.abs()) * 6.0).round() as u64).clamp(1, 20);
                let (center_x, center_y) = frame.geometry.normalized_to_native(0.5, 0.5);
                let outcome = self
                    .driver
                    .call_tool(
                        "scroll",
                        json!({
                            "pid": target.pid,
                            "window_id": target.window_id,
                            "x": center_x,
                            "y": center_y,
                            "direction": direction,
                            "amount": amount,
                            "delivery_mode": "background"
                        }),
                    )
                    .await?
                    .ensure_success("scroll")?;
                Ok(report(
                    ExecutionStatus::Executed,
                    format!("scrolled {direction} by {amount}{}", suffix(&outcome.text)),
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::Wait { ms } => {
                tokio::time::sleep(Duration::from_millis((*ms).min(5_000))).await;
                Ok(report(
                    ExecutionStatus::Waited,
                    format!("waited {ms} ms"),
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::Done { reason } => Ok(report(
                ExecutionStatus::Done,
                reason.clone().unwrap_or_else(|| "planner reports done".to_owned()),
                None,
                proof.generation,
            )),
            PlannedAction::Noop { reason } => Ok(report(
                ExecutionStatus::Noop,
                reason.clone().unwrap_or_else(|| "planner chose no action".to_owned()),
                None,
                proof.generation,
            )),
        }
    }
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn suffix(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!(" — {text}")
    }
}

fn report(
    status: ExecutionStatus,
    detail: String,
    dispatch_latency_ms: Option<f64>,
    generation: u64,
) -> ExecutionReport {
    ExecutionReport {
        status,
        detail,
        dispatch_latency_ms,
        generation,
    }
}
