// SPDX-License-Identifier: MIT

pub mod scene;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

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
