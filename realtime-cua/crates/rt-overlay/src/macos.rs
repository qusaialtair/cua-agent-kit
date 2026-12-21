// SPDX-License-Identifier: MIT

//! macOS click-through transparent annotation overlay.
//!
//! Configures the backing `NSWindow` with:
//! - `ignoresMouseEvents = true` (click-through everywhere except the hover-X)
//! - `NSWindowSharingNone` (`0`) so ScreenCaptureKit never feeds the agent's
//!   own annotations back to the vision model
//! - Floating borderless transparent level (`NSScreenSaverWindowLevel - 1`)
//!   across active Spaces.

use crate::scene::OverlayScene;
use crate::OverlayBackend;
use rt_core::{OverlayCommand, Point2D};
use std::sync::{Arc, Mutex};

/// `NSWindowSharingNone` — excludes the overlay window from ScreenCaptureKit.
pub const NS_WINDOW_SHARING_NONE: u64 = 0;

/// `NSScreenSaverWindowLevel - 1` — sits above normal apps and menus.
pub const OVERLAY_WINDOW_LEVEL: i64 = 999;

/// Normalized hit radius for the upper-left hover-`X` dismiss badge.
pub const DISMISS_HIT_RADIUS_NORM: f64 = 0.025;

pub struct MacosOverlayHost {
    scene: Arc<Mutex<OverlayScene>>,
}

impl MacosOverlayHost {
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
    /// dismiss `X`, meaning `NSWindow::setIgnoresMouseEvents(false)` should be
    /// temporarily enabled so the user can dismiss without clicking through.
    pub fn should_accept_mouse_at(&self, cursor_norm: Point2D) -> bool {
        let scene = self.scene.lock().unwrap();
        scene
            .hit_test_dismiss(cursor_norm, DISMISS_HIT_RADIUS_NORM)
            .is_some()
    }

    /// Applies Skydive's transparent click-through `NSWindowSharingNone` flags
    /// to an AppKit `NSWindow*` on the main thread.
    ///
    /// # Safety
    /// `window` must be a valid non-null `NSWindow*` pointer and this must be
    /// called on the macOS main thread.
    pub unsafe fn configure_overlay_window(window: *mut objc2::runtime::AnyObject) {
        use objc2::{class, msg_send};
        use objc2_app_kit as _;
        if window.is_null() {
            return;
        }
        let clear: *mut objc2::runtime::AnyObject = msg_send![class!(NSColor), clearColor];
        let _: () = msg_send![window, setOpaque: false];
        let _: () = msg_send![window, setBackgroundColor: clear];
        let _: () = msg_send![window, setHasShadow: false];
        let _: () = msg_send![window, setIgnoresMouseEvents: true];
        let _: () = msg_send![window, setSharingType: NS_WINDOW_SHARING_NONE];
        let _: () = msg_send![window, setLevel: OVERLAY_WINDOW_LEVEL];
        // CanJoinAllSpaces | Stationary | FullScreenAuxiliary
        let collection_behavior: u64 = 1 | (1 << 4) | (1 << 8);
        let _: () = msg_send![window, setCollectionBehavior: collection_behavior];
    }
}

impl Default for MacosOverlayHost {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayBackend for MacosOverlayHost {
    fn apply(&self, cmd: OverlayCommand) {
        let mut scene = self.scene.lock().unwrap();
        scene.apply(cmd);
        tracing::debug!(items = scene.len(), "macos overlay scene updated");
    }

    fn clear(&self) {
        let mut scene = self.scene.lock().unwrap();
        scene.apply(OverlayCommand::ClearAll);
    }
}
