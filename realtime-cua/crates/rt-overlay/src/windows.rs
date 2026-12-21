// SPDX-License-Identifier: MIT

//! Windows click-through transparent annotation overlay.
//!
//! Backing HWND uses:
//! - `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//! - `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so DXGI capture
//!   never sees the agent's own annotations.

use crate::scene::OverlayScene;
use crate::OverlayBackend;
use rt_core::{OverlayCommand, Point2D};
use std::sync::{Arc, Mutex};

pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x0000_0011;
pub const DISMISS_HIT_RADIUS_NORM: f64 = 0.025;

/// Extended Win32 styles for a click-through, non-activating fullscreen overlay:
/// `WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE`.
pub const WS_EX_OVERLAY_CLICKTHROUGH: u32 =
    0x0000_0008 | 0x0000_0020 | 0x0000_0080 | 0x0008_0000 | 0x0800_0000;

pub struct WindowsOverlayHost {
    scene: Arc<Mutex<OverlayScene>>,
}

impl WindowsOverlayHost {
    pub fn new() -> Self {
        Self {
            scene: Arc::new(Mutex::new(OverlayScene::default())),
        }
    }

    pub fn snapshot(&self) -> OverlayScene {
        self.scene.lock().unwrap().clone()
    }

    /// Updates the virtual cursor target with cubic ease-out glide animation.
    pub fn set_cursor_target(&self, to: Point2D, now_ms: u64, glide_ms: u64) {
        let mut scene = self.scene.lock().unwrap();
        scene.set_cursor_target(to, now_ms, glide_ms);
    }

    /// Triggers an expanding click ripple animation at `at`.
    pub fn trigger_click_ripple(&self, at: Point2D, now_ms: u64) {
        let mut scene = self.scene.lock().unwrap();
        scene.trigger_click_ripple(at, now_ms);
    }

    /// Returns `true` when the pointer is hovering an annotation's upper-left
    /// dismiss `X`, meaning `WS_EX_TRANSPARENT` can be temporarily cleared for
    /// hover-dismiss interaction.
    pub fn should_accept_mouse_at(&self, cursor_norm: Point2D) -> bool {
        let scene = self.scene.lock().unwrap();
        scene
            .hit_test_dismiss(cursor_norm, DISMISS_HIT_RADIUS_NORM)
            .is_some()
    }

    /// Excludes `hwnd` from DXGI Desktop Duplication / WGC screen capture.
    pub fn exclude_hwnd_from_capture(
        hwnd: windows::Win32::Foundation::HWND,
    ) -> windows::core::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowDisplayAffinity, WINDOW_DISPLAY_AFFINITY,
        };
        unsafe { SetWindowDisplayAffinity(hwnd, WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDE_FROM_CAPTURE)) }
    }
}

impl Default for WindowsOverlayHost {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayBackend for WindowsOverlayHost {
    fn apply(&self, cmd: OverlayCommand) {
        let mut scene = self.scene.lock().unwrap();
        scene.apply(cmd);
        tracing::debug!(items = scene.len(), "windows overlay scene updated");
    }

    fn clear(&self) {
        let mut scene = self.scene.lock().unwrap();
        scene.apply(OverlayCommand::ClearAll);
    }
}
