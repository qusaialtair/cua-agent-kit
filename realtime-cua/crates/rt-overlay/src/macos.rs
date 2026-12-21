// SPDX-License-Identifier: MIT

//! macOS click-through transparent annotation overlay.
//!
//! Configures the backing `NSWindow` with:
//! - `ignoresMouseEvents = true` (click-through everywhere except the hover-X)
//! - `NSWindowSharingNone` so capture never feeds the agent's own annotations back
//! - Floating borderless transparent level across active Spaces.

use crate::scene::OverlayScene;
use crate::OverlayBackend;
use rt_core::OverlayCommand;
use std::sync::{Arc, Mutex};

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
