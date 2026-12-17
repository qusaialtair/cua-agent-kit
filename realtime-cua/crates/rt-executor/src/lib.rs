// SPDX-License-Identifier: MIT

use rt_core::{
    frame_region_unchanged, material_frame_change, FramePacket, ObservationRing, PlannedAction,
    WindowTarget,
};
use rt_driver::{
    CuaDriverClient, DriverError, DriverPixelFrame, REALTIME_ACTION_SESSION,
    REALTIME_CURSOR_SESSION,
};
use rt_input::{ActiveInputError, BackgroundClickProfile};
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
    #[error(transparent)]
    ActiveInput(#[from] ActiveInputError),
    #[error("direct input task failed to join")]
    Join,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionStatus {
    Executed,
    Done,
    Infeasible,
    Noop,
    Waited,
    ConfirmationRequired,
    Denied,
    Stale,
    Blocked,
}

#[derive(Clone, Debug)]
pub struct ExecutionReport {
    pub status: ExecutionStatus,
    pub detail: String,
    pub dispatch_latency_ms: Option<f64>,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickDelivery {
    /// Cua Driver's reliability-first background pixel lane. This is precise
    /// and exact-window aware, but intentionally pays activation/focus/settle
    /// work that is too slow for the realtime hot path.
    DriverBackground,
    /// Move the real cursor and post a HID click. Fast, foreground semantics.
    DirectForeground,
    /// PID-routed public CGEvent lane. Fast and cursor-preserving, but weaker
    /// app compatibility than the foreground HID lane on macOS.
    DirectBackground,
}

pub struct ActionExecutor<'a> {
    pub driver: &'a CuaDriverClient,
    pub freshness_window: Duration,
    pub click_delivery: ClickDelivery,
    pub background_click_profile: BackgroundClickProfile,
}

impl<'a> ActionExecutor<'a> {
    async fn click_element_with_refresh(
        &self,
        target: &WindowTarget,
        element_token: &str,
        label: &str,
        _ui_tree_revision: u64,
    ) -> Result<(rt_driver::ToolOutcome, bool), ExecutorError> {
        // Observation snapshots are intentionally polled continuously, but Cua
        // Driver invalidates older element tokens within a session whenever a
        // newer tree is read. Use a separate action session here so the scan
        // observer cannot invalidate the token between refresh and click.
        let snapshot = self
            .driver
            .accessibility_snapshot_in_session(target, None, 250, REALTIME_ACTION_SESSION)
            .await?;
        let token_index = element_token
            .rsplit_once(':')
            .and_then(|(_, index)| index.parse::<u32>().ok());
        let fresh = snapshot
            .elements
            .iter()
            .find(|element| {
                let same_index = token_index.is_some_and(|index| element.element_index == index);
                let same_label = element.label.as_deref() == Some(label)
                    || element.title.as_deref() == Some(label);
                same_index && same_label && element.enabled
            })
            .or_else(|| {
                let mut matches = snapshot.elements.iter().filter(|element| {
                    (element.label.as_deref() == Some(label)
                        || element.title.as_deref() == Some(label))
                        && element.enabled
                });
                match (matches.next(), matches.next()) {
                    (Some(element), None) => Some(element),
                    _ => None,
                }
            });
        let Some(fresh) = fresh else {
            return Err(DriverError::Tool {
                tool: "click".to_owned(),
                message: format!(
                    "element `{label}` disappeared or became ambiguous before the refreshed click"
                ),
            }
            .into());
        };
        let outcome = self
            .driver
            .click_element_in_session(
                target,
                &fresh.element_token,
                snapshot.ui_tree_revision,
                REALTIME_ACTION_SESSION,
            )
            .await?
            .ensure_success("click")?;
        Ok((outcome, true))
    }

    pub async fn execute(
        &self,
        action: &PlannedAction,
        target: &WindowTarget,
        ring: &ObservationRing,
        basis_generation: u64,
        basis_frame: &FramePacket,
        pixel_frame: DriverPixelFrame,
    ) -> Result<ExecutionReport, ExecutorError> {
        self.execute_inner(
            action,
            target,
            ring,
            basis_generation,
            basis_frame,
            pixel_frame,
            false,
        )
        .await
    }

    /// Re-run an action after explicit user confirmation. All freshness,
    /// physical-input, and denial checks still apply; only the tier-1
    /// confirmation gate is discharged by the user's affirmative control.
    pub async fn execute_confirmed(
        &self,
        action: &PlannedAction,
        target: &WindowTarget,
        ring: &ObservationRing,
        basis_generation: u64,
        basis_frame: &FramePacket,
        pixel_frame: DriverPixelFrame,
    ) -> Result<ExecutionReport, ExecutorError> {
        self.execute_inner(
            action,
            target,
            ring,
            basis_generation,
            basis_frame,
            pixel_frame,
            true,
        )
        .await
    }

    async fn execute_inner(
        &self,
        action: &PlannedAction,
        target: &WindowTarget,
        ring: &ObservationRing,
        basis_generation: u64,
        basis_frame: &FramePacket,
        pixel_frame: DriverPixelFrame,
        confirmation_granted: bool,
    ) -> Result<ExecutionReport, ExecutorError> {
        let proof = ring.proof();
        if proof.generation == 0 {
            return Err(ExecutorError::NoObservationBasis);
        }
        let mut local_region_override = false;
        let coordinate_input_surface =
            target.is_on_screen && target.on_current_space.unwrap_or(true);
        let coordinate_element_press = self.click_delivery == ClickDelivery::DirectBackground
            && coordinate_input_surface
            && matches!(
                action,
                PlannedAction::ElementPress {
                    center_x: Some(_),
                    center_y: Some(_),
                    ..
                }
            );
        // Keyboard actions are focus-based rather than pixel-coordinate-based.
        // The visual generation often advances precisely because the previous
        // click/type succeeded; treating that expected effect as staleness
        // causes a needless retry loop. The still-live capture heartbeat and
        // physical-input monitor remain the outer safety fence until a true
        // keyboard-focus proof exists.
        let frame_generation_required = !matches!(
            action,
            PlannedAction::ElementPress { .. }
                | PlannedAction::Type { .. }
                | PlannedAction::Key { .. }
        ) || coordinate_element_press;
        if frame_generation_required && proof.generation != basis_generation {
            let coordinate_point = match action {
                PlannedAction::Click { x, y } => Some((*x, *y)),
                PlannedAction::ElementPress {
                    center_x: Some(x),
                    center_y: Some(y),
                    ..
                } if coordinate_element_press => Some((*x, *y)),
                _ => None,
            };
            local_region_override = match (coordinate_point, action, ring.latest()) {
                (Some((x, y)), _, Some(current)) => {
                    frame_region_unchanged(basis_frame, &current, x, y, 24)
                }
                (
                    None,
                    PlannedAction::Type { .. }
                    | PlannedAction::Key { .. }
                    | PlannedAction::Scroll { .. }
                    | PlannedAction::Wait { .. }
                    | PlannedAction::Done { .. }
                    | PlannedAction::Infeasible { .. }
                    | PlannedAction::Noop { .. },
                    Some(current),
                ) => !material_frame_change(basis_frame, &current),
                _ => false,
            };
            if !local_region_override {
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
        }
        // Terminal decisions do not move the mouse, type, or otherwise alter
        // the machine, so the physical-action freshness proof must not reject
        // them. Generation changes above are still significant: a "done" based
        // on an obsolete scene is not accepted as task completion.
        let terminal_decision = matches!(
            action,
            PlannedAction::Done { .. }
                | PlannedAction::Infeasible { .. }
                | PlannedAction::Noop { .. }
        );
        if !terminal_decision && !proof.is_fresh(self.freshness_window) {
            let verified_age_ms = proof
                .verified_at
                .map(|instant| instant.elapsed().as_secs_f64() * 1000.0);
            return Ok(report(
                ExecutionStatus::Stale,
                format!(
                    "observation proof is outside the freshness window (stream_alive={}, verified_age={:?} ms, window={} ms)",
                    proof.stream_alive,
                    verified_age_ms,
                    self.freshness_window.as_millis()
                ),
                None,
                proof.generation,
            ));
        }

        if confirmation_granted && !terminal_decision {
            let reverified = match (action, ring.latest()) {
                (
                    PlannedAction::Click { x, y }
                    | PlannedAction::ElementPress {
                        center_x: Some(x),
                        center_y: Some(y),
                        ..
                    },
                    Some(current),
                ) => frame_region_unchanged(basis_frame, &current, *x, *y, 32),
                (_, Some(current)) => !material_frame_change(basis_frame, &current),
                (_, None) => false,
            };
            if !reverified {
                return Ok(report(
                    ExecutionStatus::Stale,
                    "target state changed during the confirmation pause".to_owned(),
                    None,
                    proof.generation,
                ));
            }
        }

        match tier1_decision(action, target) {
            SafetyDecision::Allow => {}
            SafetyDecision::Confirm { reason } => {
                if !confirmation_granted {
                    return Ok(report(
                        ExecutionStatus::ConfirmationRequired,
                        reason,
                        None,
                        proof.generation,
                    ));
                }
            }
            SafetyDecision::Deny { reason } => {
                return Ok(report(
                    ExecutionStatus::Denied,
                    reason,
                    None,
                    proof.generation,
                ));
            }
        }

        let started = Instant::now();
        match action {
            PlannedAction::Click { x, y } => {
                let detail = match self.click_delivery {
                    ClickDelivery::DriverBackground => {
                        let driver_x = *x * f64::from(pixel_frame.width);
                        let driver_y = *y * f64::from(pixel_frame.height);
                        let outcome = self
                            .driver
                            .click_window_pixel(target, driver_x, driver_y)
                            .await?
                            .ensure_success("click")?;
                        format!(
                            "clicked normalized ({x:.3},{y:.3}) as driver screenshot pixels ({driver_x:.1},{driver_y:.1}){}",
                            suffix(&outcome.text)
                        )
                    }
                    ClickDelivery::DirectForeground | ClickDelivery::DirectBackground => {
                        let screen_x = target.bounds.x + x.clamp(0.0, 1.0) * target.bounds.width;
                        let screen_y = target.bounds.y + y.clamp(0.0, 1.0) * target.bounds.height;
                        if self.click_delivery == ClickDelivery::DirectForeground {
                            if self
                                .foreground_occluder(target, screen_x, screen_y)
                                .await?
                                .is_some()
                            {
                                let _ = self.driver.bring_to_front(target).await?;
                                tokio::time::sleep(Duration::from_millis(40)).await;
                                if let Some(occluder) =
                                    self.foreground_occluder(target, screen_x, screen_y).await?
                                {
                                    return Ok(report(
                                        ExecutionStatus::Blocked,
                                        format!(
                                            "refused foreground click because window {} (`{}` / pid {}) still covers the target point; first occluder was {} — target was not raised",
                                            occluder.window_id,
                                            occluder.title,
                                            occluder.pid,
                                            occluder.window_id
                                        ),
                                        None,
                                        proof.generation,
                                    ));
                                }
                            }
                        }
                        let pid = target.pid;
                        let window_id = target.window_id;
                        let window_x = target.bounds.x;
                        let window_y = target.bounds.y;
                        let delivery = self.click_delivery;
                        let background_click_profile = self.background_click_profile;
                        tokio::task::spawn_blocking(move || {
                            if delivery == ClickDelivery::DirectForeground {
                                rt_input::post_left_click_foreground(screen_x, screen_y)
                            } else {
                                rt_input::post_left_click_background_with_profile(
                                    pid,
                                    screen_x,
                                    screen_y,
                                    window_id,
                                    window_x,
                                    window_y,
                                    background_click_profile,
                                )
                            }
                        })
                        .await
                        .map_err(|_| ExecutorError::Join)??;
                        format!(
                            "clicked normalized ({x:.3},{y:.3}) at screen logical ({screen_x:.1},{screen_y:.1}) through {:?}",
                            self.click_delivery
                        )
                    }
                };
                Ok(report(
                    ExecutionStatus::Executed,
                    format!(
                        "{detail}{}",
                        if local_region_override {
                            " — target patch unchanged across newer frame"
                        } else {
                            ""
                        }
                    ),
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::ElementPress {
                element_token,
                label,
                ui_tree_revision,
                center_x,
                center_y,
            } => {
                if self.click_delivery == ClickDelivery::DirectBackground
                    && coordinate_input_surface
                {
                    if let (Some(x), Some(y)) = (center_x, center_y) {
                        let screen_x = target.bounds.x + x.clamp(0.0, 1.0) * target.bounds.width;
                        let screen_y = target.bounds.y + y.clamp(0.0, 1.0) * target.bounds.height;
                        let pid = target.pid;
                        let window_id = target.window_id;
                        let window_x = target.bounds.x;
                        let window_y = target.bounds.y;
                        let background_click_profile = self.background_click_profile;
                        tokio::task::spawn_blocking(move || {
                            rt_input::post_left_click_background_with_profile(
                                pid,
                                screen_x,
                                screen_y,
                                window_id,
                                window_x,
                                window_y,
                                background_click_profile,
                            )
                        })
                        .await
                        .map_err(|_| ExecutorError::Join)??;
                        return Ok(report(
                            ExecutionStatus::Executed,
                            format!(
                                "pressed accessibility element `{label}` as a DirectBackground coordinate click at normalized ({x:.3},{y:.3})"
                            ),
                            Some(elapsed_ms(started)),
                            proof.generation,
                        ));
                    }
                }
                let (outcome, refreshed) = self
                    .click_element_with_refresh(target, element_token, label, *ui_tree_revision)
                    .await?;
                Ok(report(
                    ExecutionStatus::Executed,
                    format!(
                        "pressed accessibility element `{label}` through the driver{}{}",
                        if refreshed {
                            " after refreshing a stale token"
                        } else {
                            ""
                        },
                        suffix(&outcome.text)
                    ),
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::Type { text } => {
                let detail = if self.click_delivery == ClickDelivery::DirectForeground {
                    let text = text.clone();
                    let count = text.chars().count();
                    tokio::task::spawn_blocking(move || rt_input::post_type_text_foreground(&text))
                        .await
                        .map_err(|_| ExecutorError::Join)??;
                    format!("typed {count} characters through DirectForeground")
                } else if self.click_delivery == ClickDelivery::DirectBackground
                    && coordinate_input_surface
                {
                    let text = text.clone();
                    let count = text.chars().count();
                    let pid = target.pid;
                    let window_id = target.window_id;
                    tokio::task::spawn_blocking(move || {
                        rt_input::post_type_text_background(pid, window_id, &text)
                    })
                    .await
                    .map_err(|_| ExecutorError::Join)??;
                    format!("typed {count} characters through DirectBackground")
                } else {
                    let outcome = self
                        .driver
                        .type_text(target, text)
                        .await?
                        .ensure_success("type_text")?;
                    format!(
                        "typed {} characters{}",
                        text.chars().count(),
                        suffix(&outcome.text)
                    )
                };
                Ok(report(
                    ExecutionStatus::Executed,
                    detail,
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::Key { key } => {
                let detail = if self.click_delivery == ClickDelivery::DirectForeground {
                    let key_value = key.clone();
                    let key_label = key.clone();
                    tokio::task::spawn_blocking(move || rt_input::post_key_foreground(&key_value))
                        .await
                        .map_err(|_| ExecutorError::Join)??;
                    format!("pressed {key_label} through DirectForeground")
                } else if self.click_delivery == ClickDelivery::DirectBackground
                    && coordinate_input_surface
                {
                    let key_value = key.clone();
                    let key_label = key.clone();
                    let pid = target.pid;
                    let window_id = target.window_id;
                    tokio::task::spawn_blocking(move || {
                        rt_input::post_key_background(pid, window_id, &key_value)
                    })
                    .await
                    .map_err(|_| ExecutorError::Join)??;
                    format!("pressed {key_label} through DirectBackground")
                } else {
                    let outcome = self
                        .driver
                        .press_key(target, key)
                        .await?
                        .ensure_success("press_key")?;
                    format!("pressed {key}{}", suffix(&outcome.text))
                };
                Ok(report(
                    ExecutionStatus::Executed,
                    detail,
                    Some(elapsed_ms(started)),
                    proof.generation,
                ))
            }
            PlannedAction::Scroll { delta_x, delta_y } => {
                let direction = if delta_y.abs() >= delta_x.abs() {
                    if *delta_y >= 0.0 {
                        "down"
                    } else {
                        "up"
                    }
                } else if *delta_x >= 0.0 {
                    "right"
                } else {
                    "left"
                };
                let amount = ((delta_x.abs().max(delta_y.abs()) * 6.0).round() as u64).clamp(1, 20);
                let center_x = f64::from(pixel_frame.width) * 0.5;
                let center_y = f64::from(pixel_frame.height) * 0.5;
                let detail = if self.click_delivery == ClickDelivery::DirectForeground {
                    let wheel_x = (-delta_x * 120.0).round().clamp(-1200.0, 1200.0) as i32;
                    let wheel_y = (-delta_y * 120.0).round().clamp(-1200.0, 1200.0) as i32;
                    tokio::task::spawn_blocking(move || {
                        rt_input::post_scroll_foreground(wheel_x, wheel_y)
                    })
                    .await
                    .map_err(|_| ExecutorError::Join)??;
                    format!("scrolled {direction} through DirectForeground")
                } else {
                    let outcome = self
                        .driver
                        .call_tool(
                            "scroll",
                            json!({
                                "session": REALTIME_CURSOR_SESSION,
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
                    format!("scrolled {direction} by {amount}{}", suffix(&outcome.text))
                };
                Ok(report(
                    ExecutionStatus::Executed,
                    detail,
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
                reason
                    .clone()
                    .unwrap_or_else(|| "planner reports done".to_owned()),
                None,
                proof.generation,
            )),
            PlannedAction::Infeasible { reason } => Ok(report(
                ExecutionStatus::Infeasible,
                reason
                    .clone()
                    .unwrap_or_else(|| "planner reports the task is infeasible".to_owned()),
                None,
                proof.generation,
            )),
            PlannedAction::Noop { reason } => Ok(report(
                ExecutionStatus::Noop,
                reason
                    .clone()
                    .unwrap_or_else(|| "planner chose no action".to_owned()),
                None,
                proof.generation,
            )),
        }
    }
    async fn foreground_occluder(
        &self,
        target: &WindowTarget,
        screen_x: f64,
        screen_y: f64,
    ) -> Result<Option<WindowTarget>, DriverError> {
        let windows = self.driver.list_windows(None).await?;
        Ok(frontmost_window_at_point(windows, screen_x, screen_y)
            .filter(|window| !(window.pid == target.pid && window.window_id == target.window_id)))
    }
}

fn frontmost_window_at_point(
    windows: Vec<WindowTarget>,
    screen_x: f64,
    screen_y: f64,
) -> Option<WindowTarget> {
    windows
        .into_iter()
        .filter(|window| {
            window.is_on_screen
                && window.on_current_space != Some(false)
                && screen_x >= window.bounds.x
                && screen_x < window.bounds.x + window.bounds.width
                && screen_y >= window.bounds.y
                && screen_y < window.bounds.y + window.bounds.height
        })
        .max_by_key(|window| window.z_index.unwrap_or(0))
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

#[cfg(test)]
mod tests {
    use super::frontmost_window_at_point;
    use rt_core::{WindowBounds, WindowTarget};

    fn window(window_id: u32, z_index: i64, x: f64, y: f64) -> WindowTarget {
        WindowTarget {
            pid: window_id as i32,
            window_id,
            app_name: format!("app{window_id}"),
            title: format!("window{window_id}"),
            bounds: WindowBounds {
                x,
                y,
                width: 100.0,
                height: 100.0,
            },
            z_index: Some(z_index),
            is_on_screen: true,
            on_current_space: Some(true),
        }
    }

    #[test]
    fn higher_z_index_is_frontmost_at_point() {
        let back = window(1, 1, 0.0, 0.0);
        let front = window(2, 9, 0.0, 0.0);
        let hit = frontmost_window_at_point(vec![back, front], 50.0, 50.0).unwrap();
        assert_eq!(hit.window_id, 2);
    }

    #[test]
    fn windows_outside_point_are_not_occluders() {
        let back = window(1, 1, 0.0, 0.0);
        let elsewhere = window(2, 9, 200.0, 200.0);
        let hit = frontmost_window_at_point(vec![back, elsewhere], 50.0, 50.0).unwrap();
        assert_eq!(hit.window_id, 1);
    }
}
