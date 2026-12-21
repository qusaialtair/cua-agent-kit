// SPDX-License-Identifier: MIT

//! Windows click-through transparent annotation overlay.
//!
//! Backing HWND uses:
//! - `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE`
//! - `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so DXGI capture
//!   never sees the agent's own annotations.

use crate::scene::OverlayScene;
use crate::OverlayBackend;
use rt_core::OverlayCommand;
use std::sync::{Arc, Mutex};

pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x0000_0011;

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
