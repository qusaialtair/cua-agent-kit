// SPDX-License-Identifier: MIT

pub mod ledger;
pub use ledger::{HeldInputLedger, HeldState};

use rt_core::{ActionSpeed, Modifier, MouseButton};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

fn monotonic_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Magic user-data tag stamped onto every synthetic event emitted by rt-input
/// so the global physical-input watchdog ignores the agent's own actions.
pub const SYNTHETIC_EVENT_TAG: i64 = 0x5254_4355_4149; // "RTCUAI"

/// Minimum logical pixel movement before a physical MouseMoved event pauses
/// the agent, preventing sub-pixel optical/trackpad noise from triggering takeover.
pub const PHYSICAL_MOUSE_JITTER_PX: f64 = 12.0;

/// Timing/choreography controls for the experimental PID-routed background
/// click lane. `reliable` preserves the compatibility-oriented priming
/// sequence; `fast` uses the smaller reference-style move/down/up sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackgroundClickProfile {
    pub settle_ms: u64,
    pub dwell_ms: u64,
    pub offscreen_prime: bool,
}

pub const BACKGROUND_CLICK_RELIABLE: BackgroundClickProfile = BackgroundClickProfile {
    settle_ms: 15,
    dwell_ms: 20,
    offscreen_prime: true,
};

pub const BACKGROUND_CLICK_FAST: BackgroundClickProfile = BackgroundClickProfile {
    settle_ms: 12,
    dwell_ms: 10,
    offscreen_prime: false,
};

pub const BACKGROUND_CLICK_TURBO: BackgroundClickProfile = BackgroundClickProfile {
    settle_ms: 0,
    dwell_ms: 0,
    offscreen_prime: false,
};

pub const BACKGROUND_CLICK_TRACEABLE: BackgroundClickProfile = BackgroundClickProfile {
    settle_ms: 24,
    dwell_ms: 35,
    offscreen_prime: true,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InputEventKind {
    None = 0,
    Mouse = 1,
    Keyboard = 2,
    Scroll = 3,
    DoubleEscape = 4,
    HudStop = 5,
}

impl InputEventKind {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Mouse,
            2 => Self::Keyboard,
            3 => Self::Scroll,
            4 => Self::DoubleEscape,
            5 => Self::HudStop,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Error)]
pub enum ActiveInputError {
    #[error("failed to create a native event source")]
    EventSource,
    #[error("failed to create or post a native {0} event")]
    Event(&'static str),
    #[error("unsupported key name `{0}` for the direct input lane")]
    UnknownKey(String),
    #[error("direct desktop input is unsupported on this platform")]
    Unsupported,
}

/// Platform-agnostic real-time desktop input interface implemented by
/// `macos::MacosInput` and `windows::WindowsInput`.
pub trait DesktopInput: Send + Sync {
    fn move_cursor(&self, x: f64, y: f64, speed: ActionSpeed) -> Result<(), ActiveInputError>;
    fn click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        count: u8,
        speed: ActionSpeed,
    ) -> Result<(), ActiveInputError>;
    fn drag(
        &self,
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        button: MouseButton,
        speed: ActionSpeed,
    ) -> Result<(), ActiveInputError>;
    fn scroll(&self, delta_x: i32, delta_y: i32) -> Result<(), ActiveInputError>;
    fn key_press(&self, key: &str) -> Result<(), ActiveInputError>;
    fn key_hold(&self, key: &str, down: bool) -> Result<(), ActiveInputError>;
    fn hotkey(&self, modifiers: &[Modifier], key: &str) -> Result<(), ActiveInputError>;
    fn type_text(&self, text: &str) -> Result<(), ActiveInputError>;
    fn release_all(&self) -> Result<(), ActiveInputError>;
    fn held_modifiers(&self) -> Vec<Modifier>;
}

/// Lock-free physical input state shared by the watchdog hook thread and the
/// executor. `physical_epoch` changes for user input; `abort_epoch` changes only
/// for the hard-abort gesture. Monotonic epochs avoid queue flooding from motion.
#[derive(Debug)]
pub struct InputMonitorState {
    physical_epoch: AtomicU64,
    abort_epoch: AtomicU64,
    last_kind: AtomicU64,
    suppress_escape_abort: AtomicBool,
    intent_generation: AtomicU64,
    intent_baseline_physical: AtomicU64,
    intent_baseline_abort: AtomicU64,
    intent_grace_until_ms: AtomicU64,
}

impl InputMonitorState {
    pub fn new() -> Self {
        Self {
            physical_epoch: AtomicU64::new(0),
            abort_epoch: AtomicU64::new(0),
            last_kind: AtomicU64::new(InputEventKind::None as u64),
            suppress_escape_abort: AtomicBool::new(false),
            intent_generation: AtomicU64::new(0),
            intent_baseline_physical: AtomicU64::new(0),
            intent_baseline_abort: AtomicU64::new(0),
            intent_grace_until_ms: AtomicU64::new(0),
        }
    }

    /// Re-anchors the physical-takeover and abort baselines at the exact instant
    /// a user starts a new command (voice, typed, HUD click, or Launcher), so
    /// mouse motion, keystrokes, or prior Stop presses from *before* the command
    /// never retroactively drop the newly requested action.
    ///
    /// Also applies an optional `grace_ms` window (e.g. 350 ms for typed/clicked
    /// submits) so releasing the Enter key or mouse button that triggered the
    /// command does not self-trigger a takeover pause.
    pub fn begin_new_intent(&self, grace_ms: u64) {
        let phys = self.physical_epoch.load(Ordering::Acquire);
        let abort = self.abort_epoch.load(Ordering::Acquire);
        self.intent_baseline_physical.store(phys, Ordering::Release);
        self.intent_baseline_abort.store(abort, Ordering::Release);
        let until = if grace_ms > 0 {
            monotonic_now_ms().saturating_add(grace_ms)
        } else {
            0
        };
        self.intent_grace_until_ms.store(until, Ordering::Release);
        self.intent_generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn intent_baseline(&self) -> (u64, u64, u64) {
        (
            self.intent_generation.load(Ordering::Acquire),
            self.intent_baseline_physical.load(Ordering::Acquire),
            self.intent_baseline_abort.load(Ordering::Acquire),
        )
    }

    pub fn in_intent_grace_window(&self) -> bool {
        let until = self.intent_grace_until_ms.load(Ordering::Acquire);
        until > 0 && monotonic_now_ms() < until
    }

    pub fn note(&self, kind: InputEventKind) {
        if kind == InputEventKind::DoubleEscape && self.escape_abort_suppressed() {
            // When the HUD text box has focus, Esc should clear/exit the draft
            // rather than firing a task abort.
            self.last_kind
                .store(InputEventKind::Keyboard as u64, Ordering::Relaxed);
            self.physical_epoch.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // During the brief post-submit grace window, ignore trailing physical
        // mouse/key release events (but NEVER ignore an explicit DoubleEscape!).
        if kind != InputEventKind::DoubleEscape && self.in_intent_grace_window() {
            return;
        }
        self.last_kind.store(kind as u64, Ordering::Relaxed);
        self.physical_epoch.fetch_add(1, Ordering::Relaxed);
        if kind == InputEventKind::DoubleEscape {
            self.abort_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Enable or disable the double-Esc task abort guard. `rt-hud` sets this
    /// to `true` while its text field owns keyboard focus.
    pub fn set_suppress_escape_abort(&self, suppressed: bool) {
        self.suppress_escape_abort
            .store(suppressed, Ordering::Relaxed);
    }

    pub fn escape_abort_suppressed(&self) -> bool {
        self.suppress_escape_abort.load(Ordering::Relaxed)
    }

    /// Request the same hard-abort epoch transition as double-Esc. Interactive
    /// controls such as the HUD Stop button use this when they are not
    /// themselves physical-input events.
    pub fn request_abort(&self) {
        self.last_kind
            .store(InputEventKind::HudStop as u64, Ordering::Relaxed);
        self.abort_epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> InputSnapshot {
        InputSnapshot {
            physical_epoch: self.physical_epoch.load(Ordering::Relaxed),
            abort_epoch: self.abort_epoch.load(Ordering::Relaxed),
            last_kind: InputEventKind::from_u8(self.last_kind.load(Ordering::Relaxed) as u8),
        }
    }
}

impl Default for InputMonitorState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputSnapshot {
    pub physical_epoch: u64,
    pub abort_epoch: u64,
    pub last_kind: InputEventKind,
}

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "macos")]
pub use macos::{
    post_key_background, post_key_foreground, post_left_click_background,
    post_left_click_background_with_profile, post_left_click_foreground, post_scroll_foreground,
    post_type_text_background, post_type_text_foreground, skylight_post_available,
    start_input_monitor, start_input_monitor_with_state, InputMonitor, InputMonitorError,
    MacosInput,
};

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "windows")]
pub use windows::{
    start_input_monitor, start_input_monitor_with_state, InputMonitor, InputMonitorError,
    WindowsInput,
};

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[derive(Debug, Error)]
pub enum InputMonitorError {
    #[error("input monitoring is currently implemented for macOS and Windows only")]
    Unsupported,
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub struct InputMonitor {
    state: std::sync::Arc<InputMonitorState>,
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl InputMonitor {
    pub fn state(&self) -> std::sync::Arc<InputMonitorState> {
        std::sync::Arc::clone(&self.state)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn start_input_monitor() -> Result<InputMonitor, InputMonitorError> {
    Err(InputMonitorError::Unsupported)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn start_input_monitor_with_state(
    _state: std::sync::Arc<InputMonitorState>,
) -> Result<InputMonitor, InputMonitorError> {
    Err(InputMonitorError::Unsupported)
}

#[cfg(test)]
mod control_state_tests {
    use super::{InputEventKind, InputMonitorState};

    #[test]
    fn explicit_abort_request_raises_only_abort_epoch() {
        let state = InputMonitorState::new();
        let baseline = state.snapshot();
        state.request_abort();
        let after = state.snapshot();
        assert_eq!(after.physical_epoch, baseline.physical_epoch);
        assert_eq!(after.abort_epoch, baseline.abort_epoch + 1);
        assert_eq!(after.last_kind, InputEventKind::HudStop);
    }

    #[test]
    fn suppress_escape_abort_blocks_double_esc_transition() {
        let state = InputMonitorState::new();
        state.set_suppress_escape_abort(true);
        let baseline = state.snapshot();
        state.note(InputEventKind::DoubleEscape);
        let after = state.snapshot();
        assert_eq!(after.abort_epoch, baseline.abort_epoch);
        assert_eq!(after.physical_epoch, baseline.physical_epoch + 1);
        assert_eq!(after.last_kind, InputEventKind::Keyboard);

        state.set_suppress_escape_abort(false);
        state.note(InputEventKind::DoubleEscape);
        let after_unsuppressed = state.snapshot();
        assert_eq!(after_unsuppressed.abort_epoch, baseline.abort_epoch + 1);
        assert_eq!(after_unsuppressed.last_kind, InputEventKind::DoubleEscape);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn skylight_post_available() -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
pub fn post_left_click_foreground(_x: f64, _y: f64) -> Result<(), ActiveInputError> {
    Err(ActiveInputError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn post_left_click_background(_pid: i32, _x: f64, _y: f64, _wid: u32, _wx: f64, _wy: f64) -> Result<(), ActiveInputError> {
    Err(ActiveInputError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn post_left_click_background_with_profile(
    _pid: i32,
    _x: f64,
    _y: f64,
    _wid: u32,
    _wx: f64,
    _wy: f64,
    _profile: BackgroundClickProfile,
) -> Result<(), ActiveInputError> {
    Err(ActiveInputError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn post_type_text_foreground(_text: &str) -> Result<(), ActiveInputError> {
    Err(ActiveInputError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn post_type_text_background(_pid: i32, _wid: u32, _text: &str) -> Result<(), ActiveInputError> {
    Err(ActiveInputError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn post_key_foreground(_key: &str) -> Result<(), ActiveInputError> {
    Err(ActiveInputError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn post_key_background(_pid: i32, _wid: u32, _key: &str) -> Result<(), ActiveInputError> {
    Err(ActiveInputError::Unsupported)
}

#[cfg(not(target_os = "macos"))]
pub fn post_scroll_foreground(_dx: i32, _dy: i32) -> Result<(), ActiveInputError> {
    Err(ActiveInputError::Unsupported)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[derive(Default)]
pub struct NoopInput;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl NoopInput {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl DesktopInput for NoopInput {
    fn move_cursor(&self, _x: f64, _y: f64, _speed: ActionSpeed) -> Result<(), ActiveInputError> {
        Err(ActiveInputError::Unsupported)
    }
    fn click(&self, _x: f64, _y: f64, _b: MouseButton, _c: u8, _s: ActionSpeed) -> Result<(), ActiveInputError> {
        Err(ActiveInputError::Unsupported)
    }
    fn drag(&self, _fx: f64, _fy: f64, _tx: f64, _ty: f64, _b: MouseButton, _s: ActionSpeed) -> Result<(), ActiveInputError> {
        Err(ActiveInputError::Unsupported)
    }
    fn scroll(&self, _dx: i32, _dy: i32) -> Result<(), ActiveInputError> {
        Err(ActiveInputError::Unsupported)
    }
    fn key_press(&self, _key: &str) -> Result<(), ActiveInputError> {
        Err(ActiveInputError::Unsupported)
    }
    fn key_hold(&self, _key: &str, _down: bool) -> Result<(), ActiveInputError> {
        Err(ActiveInputError::Unsupported)
    }
    fn hotkey(&self, _m: &[Modifier], _key: &str) -> Result<(), ActiveInputError> {
        Err(ActiveInputError::Unsupported)
    }
    fn type_text(&self, _text: &str) -> Result<(), ActiveInputError> {
        Err(ActiveInputError::Unsupported)
    }
    fn release_all(&self) -> Result<(), ActiveInputError> {
        Ok(())
    }
    fn held_modifiers(&self) -> Vec<Modifier> {
        Vec::new()
    }
}
