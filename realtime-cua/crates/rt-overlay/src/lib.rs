// SPDX-License-Identifier: MIT

pub mod raster;
pub mod scene;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

pub use raster::{rasterize_overlay_bgra, rasterize_overlay_into};
pub use scene::{OverlayItem, OverlayScene, OverlayTheme};

use rt_core::OverlayCommand;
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
