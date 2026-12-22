// SPDX-License-Identifier: MIT

pub mod raster;
pub mod scene;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

pub use raster::{rasterize_overlay_bgra, rasterize_overlay_into};
pub use scene::{OverlayItem, OverlayScene, OverlayTheme};

use rt_core::{OverlayCommand, Point2D};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OverlayError {
    #[error("overlay window creation failed: {0}")]
    Window(String),
    #[error("overlay rendering failed: {0}")]
    Render(String),
}

pub trait OverlayBackend: Send + Sync {
    fn apply(&self, cmd: OverlayCommand);
    fn clear(&self);

    /// Updates the smooth virtual cursor target in normalized `[0.0, 1.0]`
    /// display coordinates.
    fn move_virtual_cursor(&self, _to: Point2D, _glide_ms: u64) {}

    /// Triggers an expanding click ripple animation at normalized `at`.
    fn pulse_click(&self, _at: Point2D) {}

    /// Starts the native fullscreen click-through overlay window if supported.
    fn start_window(&self) {}

    /// Starts the native overlay window bound to a specific display rectangle.
    fn start_window_on_rect(&self, _left: i32, _top: i32, _width: i32, _height: i32) {
        self.start_window();
    }
}

#[cfg(target_os = "macos")]
pub fn platform_overlay() -> macos::MacosOverlayHost {
    macos::MacosOverlayHost::new()
}

#[cfg(target_os = "windows")]
pub fn platform_overlay() -> windows::WindowsOverlayHost {
    windows::WindowsOverlayHost::new()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[derive(Default)]
pub struct NoopOverlayHost {
    scene: std::sync::Arc<std::sync::Mutex<OverlayScene>>,
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl NoopOverlayHost {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn snapshot(&self) -> OverlayScene {
        self.scene.lock().unwrap().clone()
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl OverlayBackend for NoopOverlayHost {
    fn apply(&self, cmd: OverlayCommand) {
        self.scene.lock().unwrap().apply(cmd);
    }
    fn clear(&self) {
        self.scene.lock().unwrap().apply(OverlayCommand::ClearAll);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn platform_overlay() -> NoopOverlayHost {
    NoopOverlayHost::new()
}
