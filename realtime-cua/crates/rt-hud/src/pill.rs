// SPDX-License-Identifier: MIT

//! OpenAI-Skydive-style floating pill state machine.
//!
//! Layout & shortcuts:
//! - Top-center draggable, non-activating pill (`NSWindowSharingNone` / `WDA_EXCLUDEFROMCAPTURE`)
//! - `Control+Space` toggles visibility
//! - `Cmd+D` (macOS) / `Ctrl+D` (Windows) flips Voice <-> Text input mode
//! - Single `Stop` button stops immediately; double-`Esc` stops unless a text field is focused
//! - Speed selector: `Deliberate` / `Balanced` / `Fast`
//! - Live 5-bar mic waveform driven by `VadEvent` RMS energy + inline 3 s confirmation countdown.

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

/// Inline confirmation banner shown when Tier-1/Tier-2 safety requests approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmationBanner {
    pub reason: String,
    pub remaining_ms: u64,
    pub total_ms: u64,
}

impl ConfirmationBanner {
    pub fn new(reason: impl Into<String>, total_ms: u64) -> Self {
        let total = total_ms.max(1);
        Self {
            reason: reason.into(),
            remaining_ms: total,
            total_ms: total,
        }
    }

    /// Advances the countdown by `delta_ms`. Returns `true` when the timer expires.
    pub fn tick(&mut self, delta_ms: u64) -> bool {
        self.remaining_ms = self.remaining_ms.saturating_sub(delta_ms);
        self.remaining_ms == 0
    }

    pub fn progress(&self) -> f64 {
        (self.remaining_ms as f64 / self.total_ms.max(1) as f64).clamp(0.0, 1.0)
    }
}

/// Line-delimited IPC commands sent from `rtd body` to `rt-hud` over stdin.
#[derive(Clone, Debug, PartialEq)]
pub enum HudCommand {
    Status(String),
    Toast(String),
    MicLevel(f32),
    Latency {
        ms: u64,
        visual_kind: String,
        prewarmed: bool,
    },
    ConfirmPrompt { reason: String, countdown_ms: u64 },
    ClearConfirm,
    SetMode(PillMode),
    SetSpeed(PillSpeed),
    ToggleVisible,
    ToggleInputMode,
    Show,
    Hide,
    Quit,
}

impl HudCommand {
    pub fn parse_line(line: &str) -> Option<Self> {
        let trimmed = line.trim();
        if let Some(text) = trimmed.strip_prefix("status ") {
            return Some(Self::Status(text.chars().take(180).collect()));
        }
        if let Some(text) = trimmed.strip_prefix("toast ") {
            return Some(Self::Toast(text.chars().take(120).collect()));
        }
        if let Some(level) = trimmed.strip_prefix("mic_level ") {
            if let Ok(val) = level.trim().parse::<f32>() {
                return Some(Self::MicLevel(val.clamp(0.0, 1.0)));
            }
        }
        if let Some(rest) = trimmed.strip_prefix("latency ") {
            let mut parts = rest.split_whitespace();
            let ms = parts.next()?.parse::<u64>().ok()?;
            let visual_kind = parts.next().unwrap_or("img").to_owned();
            let prewarmed = parts
                .next()
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("kv"));
            return Some(Self::Latency {
                ms,
                visual_kind,
                prewarmed,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("confirm_prompt ") {
            let mut parts = rest.splitn(2, ' ');
            let ms = parts.next()?.parse::<u64>().ok()?;
            let reason = parts.next().unwrap_or("Confirm action").trim().to_owned();
            return Some(Self::ConfirmPrompt {
                reason,
                countdown_ms: ms,
            });
        }
        if let Some(mode) = trimmed.strip_prefix("mode ") {
            return match mode.trim().to_ascii_lowercase().as_str() {
                "guide" => Some(Self::SetMode(PillMode::Guide)),
                "act" => Some(Self::SetMode(PillMode::Act)),
                _ => None,
            };
        }
        if let Some(speed) = trimmed.strip_prefix("speed ") {
            return match speed.trim().to_ascii_lowercase().as_str() {
                "deliberate" | "slow" => Some(Self::SetSpeed(PillSpeed::Deliberate)),
                "balanced" | "normal" => Some(Self::SetSpeed(PillSpeed::Balanced)),
                "fast" | "turbo" => Some(Self::SetSpeed(PillSpeed::Fast)),
                _ => None,
            };
        }
        match trimmed {
            "clear_confirm" => Some(Self::ClearConfirm),
            "toggle" => Some(Self::ToggleVisible),
            "toggle_input" => Some(Self::ToggleInputMode),
            "show" => Some(Self::Show),
            "hide" => Some(Self::Hide),
            "quit" => Some(Self::Quit),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PillState {
    pub visible: bool,
    pub mode: PillMode,
    pub input_mode: InputMode,
    pub speed: PillSpeed,
    pub mic_muted: bool,
    pub mic_level: f32,
    pub last_latency_ms: Option<u64>,
    pub last_visual_kind: String,
    pub last_prewarmed: bool,
    pub confirm_banner: Option<ConfirmationBanner>,
    pub toast_text: Option<String>,
    pub toast_remaining_ms: u64,
    pub draft_text: String,
    pub status_label: String,
    pub anchor_x_norm: f64,
    pub anchor_y_norm: f64,
    pub text_field_focused: bool,
    pub quit: bool,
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
            mic_level: 0.0,
            last_latency_ms: None,
            last_visual_kind: String::new(),
            last_prewarmed: false,
            confirm_banner: None,
            toast_text: None,
            toast_remaining_ms: 0,
            draft_text: String::new(),
            status_label: "Listening".to_owned(),
            anchor_x_norm: 0.5,
            anchor_y_norm: 0.04,
            text_field_focused: false,
            quit: false,
            last_esc_ms: None,
        }
    }
}

impl PillState {
    pub fn apply_command(&mut self, cmd: HudCommand) {
        match cmd {
            HudCommand::Status(text) => {
                self.status_label = text;
                self.visible = true;
            }
            HudCommand::Toast(text) => {
                let clean = text.trim().to_owned();
                if clean.is_empty() {
                    self.toast_text = None;
                    self.toast_remaining_ms = 0;
                } else {
                    self.toast_text = Some(clean);
                    self.toast_remaining_ms = 2_800;
                    self.visible = true;
                }
            }
            HudCommand::MicLevel(level) => {
                self.mic_level = if self.mic_muted {
                    0.0
                } else {
                    level.clamp(0.0, 1.0)
                };
            }
            HudCommand::Latency {
                ms,
                visual_kind,
                prewarmed,
            } => {
                self.last_latency_ms = Some(ms);
                self.last_visual_kind = visual_kind;
                self.last_prewarmed = prewarmed;
            }
            HudCommand::ConfirmPrompt {
                reason,
                countdown_ms,
            } => {
                self.confirm_banner = Some(ConfirmationBanner::new(reason, countdown_ms));
                self.visible = true;
            }
            HudCommand::ClearConfirm => {
                self.confirm_banner = None;
            }
            HudCommand::SetMode(mode) => {
                self.mode = mode;
            }
            HudCommand::SetSpeed(speed) => {
                self.speed = speed;
            }
            HudCommand::ToggleVisible => self.toggle_visibility(),
            HudCommand::ToggleInputMode => self.toggle_input_mode(),
            HudCommand::Show => self.visible = true,
            HudCommand::Hide => self.visible = false,
            HudCommand::Quit => self.quit = true,
        }
    }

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
        if self.mic_muted {
            self.mic_level = 0.0;
        }
    }

    pub fn set_mode(&mut self, mode: PillMode) {
        self.mode = mode;
    }

    pub fn set_speed(&mut self, speed: PillSpeed) {
        self.speed = speed;
    }

    pub fn cycle_speed(&mut self) -> PillSpeed {
        self.speed = match self.speed {
            PillSpeed::Balanced => PillSpeed::Fast,
            PillSpeed::Fast => PillSpeed::Deliberate,
            PillSpeed::Deliberate => PillSpeed::Balanced,
        };
        self.speed
    }

    pub fn speed_short_label(&self) -> &'static str {
        match self.speed {
            PillSpeed::Fast => "Fast",
            PillSpeed::Balanced => "Bal",
            PillSpeed::Deliberate => "Slow",
        }
    }

    pub fn speed_wire_name(&self) -> &'static str {
        match self.speed {
            PillSpeed::Fast => "fast",
            PillSpeed::Balanced => "balanced",
            PillSpeed::Deliberate => "deliberate",
        }
    }

    pub fn latency_badge(&self) -> Option<String> {
        let ms = self.last_latency_ms?;
        let tag = if self.last_visual_kind.contains("video") {
            "VID"
        } else if self.last_prewarmed {
            "KV"
        } else {
            "IMG"
        };
        Some(format!("{ms}ms · {tag}"))
    }

    pub fn tick_timers(&mut self, delta_ms: u64) -> bool {
        let mut changed = false;
        if let Some(banner) = self.confirm_banner.as_mut() {
            if banner.tick(delta_ms) {
                self.confirm_banner = None;
            }
            changed = true;
        }
        if self.toast_remaining_ms > 0 {
            self.toast_remaining_ms = self.toast_remaining_ms.saturating_sub(delta_ms);
            if self.toast_remaining_ms == 0 {
                self.toast_text = None;
            }
            changed = true;
        }
        changed
    }

    pub fn drag_to(&mut self, x_norm: f64, y_norm: f64) {
        self.anchor_x_norm = x_norm.clamp(0.05, 0.95);
        self.anchor_y_norm = y_norm.clamp(0.02, 0.95);
    }

    /// Computes a symmetric 5-bar mic waveform in `[0.0, 1.0]` from live RMS energy.
    pub fn waveform_bars(&self) -> [f32; 5] {
        if self.mic_muted || self.input_mode == InputMode::Text {
            return [0.0; 5];
        }
        let lvl = self.mic_level.clamp(0.0, 1.0);
        [lvl * 0.45, lvl * 0.80, lvl, lvl * 0.80, lvl * 0.45]
    }

    /// Formats a compact Unicode waveform glyph string (e.g., `▂▄█▄▂`) for the HUD header.
    pub fn waveform_glyphs(&self) -> String {
        const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        self.waveform_bars()
            .into_iter()
            .map(|v| {
                let idx = ((v * 7.0).round() as usize).min(BLOCKS.len() - 1);
                BLOCKS[idx]
            })
            .collect()
    }

    /// Formats the pill's top status line including active confirmation countdown
    /// or live voice waveform indicator and Act/Guide badge.
    pub fn formatted_header(&self) -> String {
        let mode_badge = match self.mode {
            PillMode::Act => "ACT",
            PillMode::Guide => "GUIDE",
        };
        if let Some(banner) = &self.confirm_banner {
            let secs = (banner.remaining_ms as f64 / 1000.0).ceil() as u64;
            return format!("[{mode_badge}] ⚠ {} ({}s)", banner.reason, secs);
        }
        match self.input_mode {
            InputMode::Voice if !self.mic_muted => {
                format!("[{mode_badge}] {}  {}", self.waveform_glyphs(), self.status_label)
            }
            InputMode::Voice => format!("[{mode_badge}] 🔇  {}", self.status_label),
            InputMode::Text => format!("[{mode_badge}] ⌨  {}", self.status_label),
        }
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

    #[test]
    fn hud_command_parsing_waveform_and_countdown_banner() {
        let mut pill = PillState::default();
        pill.apply_command(HudCommand::parse_line("mic_level 0.8").unwrap());
        let bars = pill.waveform_bars();
        assert!((bars[2] - 0.8).abs() < 1e-6);
        assert!(bars[2] > bars[1] && bars[1] > bars[0]);

        pill.apply_command(
            HudCommand::parse_line("confirm_prompt 3000 Send email to Alex?").unwrap(),
        );
        assert!(pill.formatted_header().contains("Send email to Alex?"));
        let expired = pill.confirm_banner.as_mut().unwrap().tick(3000);
        assert!(expired);

        pill.apply_command(HudCommand::parse_line("toggle").unwrap());
        assert!(!pill.visible);
    }
}
