// SPDX-License-Identifier: MIT

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modifier {
    Shift,
    Control,
    Alt,
    /// Command on macOS, Win on Windows
    Meta,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionSpeed {
    /// Slow visible cursor glide + 120ms inter-click beat for human auditing
    Deliberate,
    /// Default: brisk smooth glide + 20ms beat
    #[default]
    Balanced,
    /// Instant teleport + 0ms cosmetic sleep
    Fast,
}

impl ActionSpeed {
    pub fn cursor_glide_ms(self) -> u64 {
        match self {
            Self::Deliberate => 140,
            Self::Balanced => 16,
            Self::Fast => 0,
        }
    }

    pub fn click_dwell_ms(self) -> u64 {
        match self {
            Self::Deliberate => 35,
            Self::Balanced => 4,
            Self::Fast => 1,
        }
    }

    pub fn post_action_beat_ms(self) -> u64 {
        match self {
            Self::Deliberate => 100,
            Self::Balanced => 8,
            Self::Fast => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point2D {
    /// Normalized [0.0, 1.0] within target display or window
    pub x: f64,
    pub y: f64,
}

impl Point2D {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && (0.0..=1.0).contains(&self.x)
            && (0.0..=1.0).contains(&self.y)
    }
}

fn default_left_button() -> MouseButton {
    MouseButton::Left
}

fn default_click_count() -> u8 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DesktopCommand {
    Move {
        to: Point2D,
    },
    Click {
        at: Point2D,
        #[serde(default = "default_left_button")]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u8,
    },
    Drag {
        from: Point2D,
        to: Point2D,
        #[serde(default = "default_left_button")]
        button: MouseButton,
    },
    Scroll {
        #[serde(default)]
        at: Option<Point2D>,
        #[serde(default)]
        delta_x: f64,
        #[serde(default)]
        delta_y: f64,
    },
    KeyPress {
        key: String,
    },
    KeyHold {
        key: String,
        down: bool,
    },
    Hotkey {
        modifiers: Vec<Modifier>,
        key: String,
    },
    TypeText {
        text: String,
    },
    ReleaseAll,
    Sleep {
        ms: u64,
    },
    WaitDamage {
        timeout_ms: u64,
    },
    Inspect {
        region: Option<crate::PixelRect>,
    },
    Confirm {
        reason: String,
        countdown_ms: Option<u64>,
    },
    Overlay(OverlayCommand),
    /// Cross-platform OS app/URL launcher fast-path (`chrome`, `notepad`, `settings`, `https://...`).
    OpenApp {
        app: String,
    },
    /// NOCA-inspired terminal fast-path (disabled unless explicitly opted in).
    Shell {
        command: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// NOCA-inspired browser DOM/CDP fast-path.
    Browser {
        action: String,
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        value: Option<String>,
    },
    Done {
        reason: Option<String>,
    },
    Infeasible {
        reason: Option<String>,
    },
    Noop {
        reason: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "snake_case")]
pub enum OverlayCommand {
    Circle {
        id: String,
        center: Point2D,
        radius: f64,
        color: Option<String>,
    },
    Rect {
        id: String,
        top_left: Point2D,
        width: f64,
        height: f64,
        color: Option<String>,
    },
    Arrow {
        id: String,
        from: Point2D,
        to: Point2D,
        color: Option<String>,
    },
    Polyline {
        id: String,
        points: Vec<Point2D>,
        color: Option<String>,
    },
    Label {
        id: String,
        at: Point2D,
        text: String,
        bg_color: Option<String>,
        fg_color: Option<String>,
    },
    Dismiss {
        id: String,
    },
    ClearAll,
    SetTheme {
        bg_color: String,
        fg_color: String,
        accent_color: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrainToBody {
    SessionCreated {
        session_id: String,
    },
    Commands {
        batch_seq: u64,
        observation_epoch: u64,
        intent_epoch: u64,
        updates: Vec<crate::ActionUpdate>,
    },
    LabelUpdated {
        label_id: String,
        title: String,
    },
    SafetyStarted {
        check_id: String,
    },
    SafetyFinished {
        check_id: String,
        outcome: String,
        explanation: Option<String>,
    },
    ConfirmRequest {
        batch_seq: u64,
        command_id: String,
        reason: String,
        countdown_ms: u64,
        observation_epoch: u64,
    },
    TurnTelemetry {
        batch_seq: u64,
        visual_kind: String,
        elapsed_ms: u64,
        ttfa_ms: Option<u64>,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        prewarmed: bool,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BodyToBrain {
    Hello {
        platform: String,
        display_width: u32,
        display_height: u32,
        scale_factor: f64,
    },
    Frame {
        observation_epoch: u64,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        codec: String,
        payload_b64: Option<String>,
        ax_diff_json: Option<serde_json::Value>,
    },
    UserIntent {
        intent_epoch: u64,
        source: String,
        text: String,
    },
    CommandResult {
        batch_seq: u64,
        command_id: String,
        status: String,
        elapsed_ms: f64,
        held_modifiers: Vec<Modifier>,
        detail: Option<String>,
    },
    InputNack {
        batch_seq: u64,
        reason: String,
        current_observation_epoch: u64,
        held_modifiers: Vec<Modifier>,
    },
    StopRequested {
        reason: String,
    },
    ConfirmResponse {
        batch_seq: u64,
        command_id: String,
        approved: bool,
    },
    ModeChanged {
        guide_mode: bool,
    },
    SpeedChanged {
        speed: ActionSpeed,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ActionUpdate, ActionUpdateOp};
    use serde_json::json;

    #[test]
    fn desktop_command_hotkey_and_drag_round_trip() {
        let hotkey = DesktopCommand::Hotkey {
            modifiers: vec![Modifier::Meta, Modifier::Shift],
            key: "p".to_owned(),
        };
        let encoded = serde_json::to_string(&hotkey).unwrap();
        let decoded: DesktopCommand = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, hotkey);

        let drag = DesktopCommand::Drag {
            from: Point2D::new(0.1, 0.2),
            to: Point2D::new(0.8, 0.7),
            button: MouseButton::Left,
        };
        let encoded = serde_json::to_string(&drag).unwrap();
        let decoded: DesktopCommand = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, drag);

        let open_app = DesktopCommand::OpenApp {
            app: "chrome".to_owned(),
        };
        let encoded = serde_json::to_string(&open_app).unwrap();
        assert_eq!(encoded, r#"{"kind":"open_app","app":"chrome"}"#);
        let decoded: DesktopCommand = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, open_app);
    }

    #[test]
    fn overlay_command_circle_and_label_round_trip() {
        let circle = DesktopCommand::Overlay(OverlayCommand::Circle {
            id: "hint-1".to_owned(),
            center: Point2D::new(0.5, 0.5),
            radius: 0.04,
            color: Some("#00FF88".to_owned()),
        });
        let encoded = serde_json::to_string(&circle).unwrap();
        let decoded: DesktopCommand = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, circle);

        let label = OverlayCommand::Label {
            id: "note-1".to_owned(),
            at: Point2D::new(0.25, 0.3),
            text: "Click Dark Mode here".to_owned(),
            bg_color: Some("#111111".to_owned()),
            fg_color: Some("#FFFFFF".to_owned()),
        };
        let encoded = serde_json::to_string(&label).unwrap();
        let decoded: OverlayCommand = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, label);
    }

    #[test]
    fn wire_messages_round_trip() {
        let brain_msg = BrainToBody::Commands {
            batch_seq: 7,
            observation_epoch: 42,
            intent_epoch: 3,
            updates: vec![ActionUpdate::new(
                7,
                "cmd-1",
                ActionUpdateOp::Ready,
                Some("click".to_owned()),
                json!({"at": {"x": 0.5, "y": 0.5}, "button": "left", "count": 1}),
                Some(42),
            )],
        };
        let encoded = serde_json::to_string(&brain_msg).unwrap();
        let decoded: BrainToBody = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, brain_msg);

        let nack = BodyToBrain::InputNack {
            batch_seq: 7,
            reason: "observation_epoch advanced".to_owned(),
            current_observation_epoch: 43,
            held_modifiers: vec![Modifier::Shift],
        };
        let encoded = serde_json::to_string(&nack).unwrap();
        let decoded: BodyToBrain = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, nack);
    }

    #[test]
    fn action_speed_profiles_are_monotonic() {
        assert!(ActionSpeed::Deliberate.cursor_glide_ms() > ActionSpeed::Balanced.cursor_glide_ms());
        assert!(ActionSpeed::Balanced.cursor_glide_ms() > ActionSpeed::Fast.cursor_glide_ms());
        assert_eq!(ActionSpeed::Fast.post_action_beat_ms(), 0);
    }
}
