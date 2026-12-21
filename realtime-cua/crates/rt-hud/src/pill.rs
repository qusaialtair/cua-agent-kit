// SPDX-License-Identifier: MIT

//! OpenAI-Skydive-style floating pill state machine.
//!
//! Layout & shortcuts:
//! - Top-center draggable, non-activating pill (`NSWindowSharingNone` / `WDA_EXCLUDEFROMCAPTURE`)
//! - `Control+Space` toggles visibility
//! - `Cmd+D` (macOS) / `Ctrl+D` (Windows) flips Voice <-> Text input mode
//! - Single `Stop` button stops immediately; double-`Esc` stops unless a text field is focused
//! - Speed selector: `Deliberate` / `Balanced` / `Fast`

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PillMode {
    #[default]
    Act,
    Guide,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputMode {
    #[default]
    Voice,
    Text,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PillSpeed {
    Deliberate,
    #[default]
    Balanced,
    Fast,
}

#[derive(Clone, Debug)]
pub struct PillState {
    pub visible: bool,
    pub mode: PillMode,
    pub input_mode: InputMode,
    pub speed: PillSpeed,
    pub mic_muted: bool,
    pub draft_text: String,
    pub status_label: String,
    pub anchor_x_norm: f64,
    pub anchor_y_norm: f64,
    pub text_field_focused: bool,
    last_esc_ms: Option<u64>,
}

impl Default for PillState {
    fn default() -> Self {
        Self {
            visible: true,
            mode: PillMode::Act,
            input_mode: InputMode::Voice,
            speed: PillSpeed::Balanced,
            mic_muted: false,
            draft_text: String::new(),
            status_label: "Control computer".to_owned(),
            anchor_x_norm: 0.5,
            anchor_y_norm: 0.04,
            text_field_focused: false,
            last_esc_ms: None,
        }
    }
}

impl PillState {
    pub fn toggle_visibility(&mut self) {
        self.visible = !self.visible;
    }

    pub fn toggle_input_mode(&mut self) {
        self.input_mode = match self.input_mode {
            InputMode::Voice => InputMode::Text,
            InputMode::Text => InputMode::Voice,
        };
    }

    pub fn toggle_mic(&mut self) {
        self.mic_muted = !self.mic_muted;
    }

    pub fn set_mode(&mut self, mode: PillMode) {
        self.mode = mode;
    }

    pub fn set_speed(&mut self, speed: PillSpeed) {
        self.speed = speed;
    }

    pub fn drag_to(&mut self, x_norm: f64, y_norm: f64) {
        self.anchor_x_norm = x_norm.clamp(0.05, 0.95);
        self.anchor_y_norm = y_norm.clamp(0.02, 0.95);
    }

    /// Returns `true` when double-`Esc` should abort the active agent run.
    /// If the user is actively typing inside the pill's text input box, `Esc`
    /// only releases focus instead of killing the session.
    pub fn handle_escape(&mut self, now_ms: u64, double_tap_window_ms: u64) -> bool {
        if self.text_field_focused {
            self.text_field_focused = false;
            self.last_esc_ms = None;
            return false;
        }
        if let Some(prev) = self.last_esc_ms {
            if now_ms.saturating_sub(prev) <= double_tap_window_ms {
                self.last_esc_ms = None;
                return true;
            }
        }
        self.last_esc_ms = Some(now_ms);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pill_shortcuts_and_double_escape_guard() {
        let mut pill = PillState::default();
        pill.toggle_input_mode();
        assert_eq!(pill.input_mode, InputMode::Text);

        pill.text_field_focused = true;
        assert!(!pill.handle_escape(100, 450));
        assert!(!pill.text_field_focused);

        assert!(!pill.handle_escape(200, 450));
        assert!(pill.handle_escape(450, 450));
    }
}
