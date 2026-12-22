// SPDX-License-Identifier: MIT

use rt_core::{frame_region_unchanged, material_frame_change, DesktopCommand, ObservationRing};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FreshnessCheck {
    Fresh,
    Stale { reason: String },
}

/// Evaluates whether a speculative command decoded against `basis_epoch` is
/// still safe to dispatch given the current observation ring and epoch.
pub fn check_command_freshness(
    cmd: &DesktopCommand,
    basis_epoch: Option<u64>,
    current_epoch: u64,
    ring: &ObservationRing,
) -> FreshnessCheck {
    // Non-mutating, guide-overlay, app-launch, and release commands never go stale visually.
    if matches!(
        cmd,
        DesktopCommand::Overlay(_)
            | DesktopCommand::OpenApp { .. }
            | DesktopCommand::ReleaseAll
            | DesktopCommand::Done { .. }
            | DesktopCommand::Infeasible { .. }
            | DesktopCommand::Noop { .. }
            | DesktopCommand::WaitDamage { .. }
    ) {
        return FreshnessCheck::Fresh;
    }

    let Some(basis) = basis_epoch else {
        return FreshnessCheck::Fresh;
    };
    if basis == current_epoch {
        return FreshnessCheck::Fresh;
    }

    let frames = ring.recent_frames();
    let basis_frame = frames.iter().find(|f| f.sequence == basis);
    let current_frame = frames.last();

    if let (Some(b), Some(c)) = (basis_frame, current_frame) {
        match cmd {
            DesktopCommand::Click { at, .. }
            | DesktopCommand::Move { to: at }
            | DesktopCommand::Drag { from: at, .. } => {
                if frame_region_unchanged(b, c, at.x, at.y, 24) {
                    return FreshnessCheck::Fresh;
                }
            }
            DesktopCommand::TypeText { .. }
            | DesktopCommand::KeyPress { .. }
            | DesktopCommand::Hotkey { .. }
            | DesktopCommand::Scroll { .. } => {
                if !material_frame_change(b, c) {
                    return FreshnessCheck::Fresh;
                }
            }
            _ => {}
        }
    }

    FreshnessCheck::Stale {
        reason: format!(
            "observation_epoch advanced from {basis} to {current_epoch} and target changed"
        ),
    }
}
