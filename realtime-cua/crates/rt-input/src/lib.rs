// SPDX-License-Identifier: MIT

use std::sync::atomic::{AtomicU64, Ordering};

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

/// Lock-free physical input state shared by the tap thread and the executor.
/// `physical_epoch` changes for user input; `abort_epoch` changes only for the
/// hard-abort gesture. Monotonic epochs avoid queue flooding from mouse motion.
#[derive(Debug)]
pub struct InputMonitorState {
    physical_epoch: AtomicU64,
    abort_epoch: AtomicU64,
    last_kind: AtomicU64,
}

impl InputMonitorState {
    pub fn new() -> Self {
        Self {
            physical_epoch: AtomicU64::new(0),
            abort_epoch: AtomicU64::new(0),
            last_kind: AtomicU64::new(InputEventKind::None as u64),
        }
    }

    pub fn note(&self, kind: InputEventKind) {
        self.last_kind.store(kind as u64, Ordering::Relaxed);
        self.physical_epoch.fetch_add(1, Ordering::Relaxed);
        if kind == InputEventKind::DoubleEscape {
            self.abort_epoch.fetch_add(1, Ordering::Relaxed);
        }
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
mod macos {
    use super::{
        BackgroundClickProfile, InputEventKind, InputMonitorState, BACKGROUND_CLICK_RELIABLE,
    };
    use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoop};
    use core_graphics::event::{
        CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
        EventField,
    };
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use thiserror::Error;

    const ESCAPE_KEYCODE: i64 = 0x35;
    const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_secs(1);

    #[derive(Debug, Error)]
    pub enum InputMonitorError {
        #[error("macOS refused the input event tap; grant Input Monitoring permission to rtd")]
        TapRejected,
        #[error("failed to create the event tap run-loop source")]
        RunLoopSource,
        #[error("input monitor thread failed to start")]
        Start,
    }

    pub struct InputMonitor {
        state: Arc<InputMonitorState>,
        run_loop: CFRunLoop,
        thread: Option<JoinHandle<()>>,
        stopped: Arc<AtomicBool>,
    }

    impl InputMonitor {
        pub fn state(&self) -> Arc<InputMonitorState> {
            Arc::clone(&self.state)
        }

        pub fn stop(mut self) {
            self.stopped.store(true, Ordering::Relaxed);
            self.run_loop.stop();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for InputMonitor {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Relaxed);
            self.run_loop.stop();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Start a passive global event tap on its own run-loop thread. This is
    /// deliberately independent of the planner and UI: a stalled model call
    /// must not disable physical-input or double-Esc detection.
    pub fn start_input_monitor() -> Result<InputMonitor, InputMonitorError> {
        start_input_monitor_with_state(Arc::new(InputMonitorState::new()))
    }

    pub fn start_input_monitor_with_state(
        state: Arc<InputMonitorState>,
    ) -> Result<InputMonitor, InputMonitorError> {
        let stopped = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_state = Arc::clone(&state);
        let thread_stopped = Arc::clone(&stopped);
        let thread = std::thread::Builder::new()
            .name("rt-input-tap".to_owned())
            .spawn(move || run_tap_thread(thread_state, thread_stopped, ready_tx))
            .map_err(|_| InputMonitorError::Start)?;
        let run_loop = ready_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| InputMonitorError::Start)??;
        Ok(InputMonitor {
            state,
            run_loop,
            thread: Some(thread),
            stopped,
        })
    }

    fn run_tap_thread(
        state: Arc<InputMonitorState>,
        stopped: Arc<AtomicBool>,
        ready: mpsc::Sender<Result<CFRunLoop, InputMonitorError>>,
    ) {
        let run_loop = CFRunLoop::get_current();
        let last_escape = Arc::new(Mutex::new(None::<Instant>));
        let callback_state = Arc::clone(&state);
        let callback_escape = Arc::clone(&last_escape);
        let tap = CGEventTap::new(
            CGEventTapLocation::HID,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            vec![
                CGEventType::KeyDown,
                CGEventType::LeftMouseDown,
                CGEventType::RightMouseDown,
                CGEventType::OtherMouseDown,
                CGEventType::MouseMoved,
                CGEventType::LeftMouseDragged,
                CGEventType::RightMouseDragged,
                CGEventType::OtherMouseDragged,
                CGEventType::ScrollWheel,
            ],
            move |_proxy, event_type, event| {
                if event_is_synthetic(event) {
                    return None;
                }
                match event_type {
                    CGEventType::KeyDown => {
                        let keycode =
                            event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
                        if keycode == ESCAPE_KEYCODE {
                            let mut last =
                                callback_escape.lock().unwrap_or_else(|e| e.into_inner());
                            let now = Instant::now();
                            if last.is_some_and(|then| {
                                now.duration_since(then) <= DOUBLE_ESCAPE_WINDOW
                            }) {
                                *last = None;
                                callback_state.note(InputEventKind::DoubleEscape);
                            } else {
                                *last = Some(now);
                                callback_state.note(InputEventKind::Keyboard);
                            }
                        } else {
                            callback_state.note(InputEventKind::Keyboard);
                        }
                    }
                    CGEventType::ScrollWheel => callback_state.note(InputEventKind::Scroll),
                    CGEventType::MouseMoved
                    | CGEventType::LeftMouseDown
                    | CGEventType::RightMouseDown
                    | CGEventType::OtherMouseDown
                    | CGEventType::LeftMouseDragged
                    | CGEventType::RightMouseDragged
                    | CGEventType::OtherMouseDragged => callback_state.note(InputEventKind::Mouse),
                    _ => {}
                }
                None
            },
        );
        let Ok(tap) = tap else {
            let _ = ready.send(Err(InputMonitorError::TapRejected));
            return;
        };
        let source = tap.mach_port.create_runloop_source(0);
        let Ok(source) = source else {
            let _ = ready.send(Err(InputMonitorError::RunLoopSource));
            return;
        };
        run_loop.add_source(&source, unsafe { kCFRunLoopDefaultMode });
        tap.enable();
        if ready.send(Ok(run_loop.clone())).is_err() {
            return;
        }
        while !stopped.load(Ordering::Relaxed) {
            // Run in bounded chunks so stop() cannot hang if CFRunLoopStop is
            // delivered before the tap thread enters CFRunLoopRun.
            CFRunLoop::run_in_mode(
                unsafe { kCFRunLoopDefaultMode },
                Duration::from_millis(100),
                false,
            );
        }
    }

    const SYNTHETIC_EVENT_TAG: i64 = 0x5254_4355_4149; // "RTCUAI"
    const CURSOR_SETTLE: Duration = Duration::from_millis(30);

    type SkyLightPostToPid = unsafe extern "C" fn(libc::pid_t, *mut std::ffi::c_void);
    type SkyLightSetWindowLocation = unsafe extern "C" fn(*mut std::ffi::c_void, f64, f64);

    fn ensure_skylight_loaded() {
        static LOADED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        LOADED.get_or_init(|| {
            let path = b"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight\0";
            unsafe {
                libc::dlopen(
                    path.as_ptr() as *const libc::c_char,
                    libc::RTLD_LAZY | libc::RTLD_GLOBAL,
                );
            }
        });
    }

    fn skylight_symbol(name: &'static [u8]) -> Option<*mut std::ffi::c_void> {
        ensure_skylight_loaded();
        let ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr() as *const libc::c_char) };
        (!ptr.is_null()).then_some(ptr)
    }

    fn skylight_post_to_pid(pid: i32, event: &core_graphics::event::CGEvent) -> bool {
        use foreign_types::ForeignType;
        static POST: std::sync::OnceLock<Option<SkyLightPostToPid>> = std::sync::OnceLock::new();
        let post = *POST.get_or_init(|| {
            skylight_symbol(b"SLEventPostToPid\0")
                .map(|ptr| unsafe { std::mem::transmute_copy(&ptr) })
        });
        let Some(post) = post else { return false };
        unsafe { post(pid as libc::pid_t, event.as_ptr() as *mut std::ffi::c_void) };
        true
    }

    fn skylight_set_window_location(event: &core_graphics::event::CGEvent, x: f64, y: f64) {
        use foreign_types::ForeignType;
        static SET_LOCATION: std::sync::OnceLock<Option<SkyLightSetWindowLocation>> =
            std::sync::OnceLock::new();
        let set_location = *SET_LOCATION.get_or_init(|| {
            skylight_symbol(b"CGEventSetWindowLocation\0")
                .map(|ptr| unsafe { std::mem::transmute_copy(&ptr) })
        });
        if let Some(set_location) = set_location {
            unsafe {
                set_location(event.as_ptr() as *mut std::ffi::c_void, x, y);
            }
        }
    }

    #[derive(Debug, Error)]
    pub enum ActiveInputError {
        #[error("failed to create a CoreGraphics event source")]
        EventSource,
        #[error("failed to create a CoreGraphics {0} event")]
        Event(&'static str),
        #[error("unsupported key name `{0}` for the direct macOS input lane")]
        UnknownKey(String),
    }

    fn tag_event(event: &core_graphics::event::CGEvent) {
        event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, SYNTHETIC_EVENT_TAG);
    }

    pub fn event_is_synthetic(event: &core_graphics::event::CGEvent) -> bool {
        event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) == SYNTHETIC_EVENT_TAG
    }

    /// Move the real cursor to an exact screen point and post one left click
    /// at the HID tap. This is the Skydive-style foreground hot path: no AX
    /// snapshot, no post-action screenshot, and no semantic settle wait. The
    /// executor remains responsible for target freshness and abort handling.
    pub fn post_left_click_foreground(x: f64, y: f64) -> Result<(), ActiveInputError> {
        use core_graphics::display::CGDisplay;
        use core_graphics::event::{CGEvent, CGEventType, CGMouseButton};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
        use core_graphics::geometry::CGPoint;

        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| ActiveInputError::EventSource)?;
        let point = CGPoint::new(x, y);
        let _ = CGDisplay::warp_mouse_cursor_position(point);
        let moved = CGEvent::new_mouse_event(
            source.clone(),
            CGEventType::MouseMoved,
            point,
            CGMouseButton::Left,
        )
        .map_err(|_| ActiveInputError::Event("mouse-move"))?;
        tag_event(&moved);
        moved.post(CGEventTapLocation::HID);
        std::thread::sleep(CURSOR_SETTLE);
        for (event_type, label) in [
            (CGEventType::LeftMouseDown, "mouse-down"),
            (CGEventType::LeftMouseUp, "mouse-up"),
        ] {
            let event =
                CGEvent::new_mouse_event(source.clone(), event_type, point, CGMouseButton::Left)
                    .map_err(|_| ActiveInputError::Event(label))?;
            event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, 1);
            tag_event(&event);
            event.post(CGEventTapLocation::HID);
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    pub fn skylight_post_available() -> bool {
        skylight_symbol(b"SLEventPostToPid\0").is_some()
    }

    fn window_relative_point(window_x: f64, window_y: f64, x: f64, y: f64) -> (f64, f64) {
        (x - window_x, y - window_y)
    }

    fn post_background_event(
        pid: i32,
        event: &core_graphics::event::CGEvent,
        window_x: f64,
        window_y: f64,
        x: f64,
        y: f64,
    ) {
        let (local_x, local_y) = window_relative_point(window_x, window_y, x, y);
        skylight_set_window_location(event, local_x, local_y);
        let _ = skylight_post_to_pid(pid, event);
    }

    /// Post a PID-routed background click without activating the target. This
    /// uses the same shape of WindowServer/SkyLight gesture evidence that
    /// WebKit and Chromium expect, but deliberately skips Cua Driver's semantic
    /// verification and focus-restoration machinery. Continuous capture and
    /// the realtime freshness gate provide the observation side instead.
    /// Post a PID-routed background click without activating the target. This
    /// uses the same shape of WindowServer/SkyLight gesture evidence that
    /// WebKit and Chromium expect, but deliberately skips Cua Driver's semantic
    /// verification and focus-restoration machinery. Continuous capture and
    /// the realtime freshness gate provide the observation side instead.
    pub fn post_left_click_background(
        pid: i32,
        x: f64,
        y: f64,
        window_id: u32,
        window_x: f64,
        window_y: f64,
    ) -> Result<(), ActiveInputError> {
        post_left_click_background_with_profile(
            pid,
            x,
            y,
            window_id,
            window_x,
            window_y,
            BACKGROUND_CLICK_RELIABLE,
        )
    }

    pub fn post_left_click_background_with_profile(
        pid: i32,
        x: f64,
        y: f64,
        window_id: u32,
        window_x: f64,
        window_y: f64,
        profile: BackgroundClickProfile,
    ) -> Result<(), ActiveInputError> {
        use core_graphics::event::{CGEvent, CGEventType, CGMouseButton};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
        use core_graphics::geometry::CGPoint;
        use std::time::{SystemTime, UNIX_EPOCH};

        #[derive(Clone, Copy)]
        struct Step {
            event_type: CGEventType,
            x: f64,
            y: f64,
            phase: i64,
            click_state: i64,
            delay_ms: u64,
        }

        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| ActiveInputError::EventSource)?;
        let click_group = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as i64;
        let mut steps = vec![Step {
            event_type: CGEventType::MouseMoved,
            x,
            y,
            phase: 2,
            click_state: 0,
            delay_ms: profile.settle_ms,
        }];
        if profile.offscreen_prime {
            // Compatibility-oriented recipe: some Chromium/WebKit surfaces are
            // more reliable when a complete offscreen press/release pair primes
            // their WindowServer input state before the real targetted pair.
            steps.extend([
                Step {
                    event_type: CGEventType::LeftMouseDown,
                    x: -1.0,
                    y: -1.0,
                    phase: 1,
                    click_state: 1,
                    delay_ms: 1,
                },
                Step {
                    event_type: CGEventType::LeftMouseUp,
                    x: -1.0,
                    y: -1.0,
                    phase: 2,
                    click_state: 1,
                    delay_ms: profile.dwell_ms,
                },
            ]);
        }
        let real_down_delay = if profile.offscreen_prime {
            1
        } else {
            profile.dwell_ms
        };
        steps.extend([
            Step {
                event_type: CGEventType::LeftMouseDown,
                x,
                y,
                phase: 3,
                click_state: 1,
                delay_ms: real_down_delay,
            },
            Step {
                event_type: CGEventType::LeftMouseUp,
                x,
                y,
                phase: 3,
                click_state: 1,
                delay_ms: 0,
            },
        ]);
        for step in steps {
            let point = CGPoint::new(step.x, step.y);
            let event = CGEvent::new_mouse_event(
                source.clone(),
                step.event_type,
                point,
                CGMouseButton::Left,
            )
            .map_err(|_| ActiveInputError::Event("background-mouse"))?;
            event.set_integer_value_field(EventField::MOUSE_EVENT_NUMBER, step.phase);
            event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, step.click_state);
            event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, 0);
            event.set_integer_value_field(EventField::MOUSE_EVENT_SUB_TYPE, 3);
            event.set_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID, i64::from(pid));
            event.set_integer_value_field(51, i64::from(window_id));
            event.set_integer_value_field(58, click_group);
            event.set_integer_value_field(
                EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER,
                i64::from(window_id),
            );
            event.set_integer_value_field(
                EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
                i64::from(window_id),
            );
            tag_event(&event);
            post_background_event(pid, &event, window_x, window_y, step.x, step.y);
            if step.delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(step.delay_ms));
            }
        }
        Ok(())
    }

    fn key_code(key: &str) -> Result<u16, ActiveInputError> {
        match key.to_ascii_lowercase().as_str() {
            "return" | "enter" => Ok(36),
            "tab" => Ok(48),
            "space" => Ok(49),
            "delete" | "backspace" => Ok(51),
            "escape" | "esc" => Ok(53),
            "left" | "arrowleft" => Ok(123),
            "right" | "arrowright" => Ok(124),
            "down" | "arrowdown" => Ok(125),
            "up" | "arrowup" => Ok(126),
            "home" => Ok(115),
            "end" => Ok(119),
            "pageup" => Ok(116),
            "pagedown" => Ok(121),
            other => Err(ActiveInputError::UnknownKey(other.to_owned())),
        }
    }

    /// Press and release one non-modifier key at the HID tap. The executor is
    /// responsible for ensuring the intended window is foreground/focused.
    pub fn post_key_foreground(key: &str) -> Result<(), ActiveInputError> {
        use core_graphics::event::{CGEvent, CGEventTapLocation};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let code = key_code(key)?;
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| ActiveInputError::EventSource)?;
        for down in [true, false] {
            let event = CGEvent::new_keyboard_event(source.clone(), code, down)
                .map_err(|_| ActiveInputError::Event("keyboard"))?;
            tag_event(&event);
            event.post(CGEventTapLocation::HID);
            std::thread::sleep(Duration::from_millis(4));
        }
        Ok(())
    }

    fn ascii_key(ch: char) -> Option<(u16, u64)> {
        use core_graphics::event::CGEventFlags;
        let shift = CGEventFlags::CGEventFlagShift.bits();
        let (code, shifted) = match ch {
            'a' => (0, false), 's' => (1, false), 'd' => (2, false), 'f' => (3, false),
            'h' => (4, false), 'g' => (5, false), 'z' => (6, false), 'x' => (7, false),
            'c' => (8, false), 'v' => (9, false), 'b' => (11, false), 'q' => (12, false),
            'w' => (13, false), 'e' => (14, false), 'r' => (15, false), 'y' => (16, false),
            't' => (17, false), '1' => (18, false), '2' => (19, false), '3' => (20, false),
            '4' => (21, false), '6' => (22, false), '5' => (23, false), '=' => (24, false),
            '9' => (25, false), '7' => (26, false), '-' => (27, false), '8' => (28, false),
            '0' => (29, false), ']' => (30, false), 'o' => (31, false), 'u' => (32, false),
            '[' => (33, false), 'i' => (34, false), 'p' => (35, false), 'l' => (37, false),
            'j' => (38, false), '\'' => (39, false), 'k' => (40, false), ';' => (41, false),
            '\\' => (42, false), ',' => (43, false), '/' => (44, false), 'n' => (45, false),
            'm' => (46, false), '.' => (47, false), ' ' => (49, false), '`' => (50, false),
            'A' => (0, true), 'S' => (1, true), 'D' => (2, true), 'F' => (3, true),
            'H' => (4, true), 'G' => (5, true), 'Z' => (6, true), 'X' => (7, true),
            'C' => (8, true), 'V' => (9, true), 'B' => (11, true), 'Q' => (12, true),
            'W' => (13, true), 'E' => (14, true), 'R' => (15, true), 'Y' => (16, true),
            'T' => (17, true), '!' => (18, true), '@' => (19, true), '#' => (20, true),
            '$' => (21, true), '^' => (22, true), '%' => (23, true), '+' => (24, true),
            '(' => (25, true), '&' => (26, true), '_' => (27, true), '*' => (28, true),
            ')' => (29, true), '}' => (30, true), 'O' => (31, true), 'U' => (32, true),
            '{' => (33, true), 'I' => (34, true), 'P' => (35, true), 'L' => (37, true),
            'J' => (38, true), '"' => (39, true), 'K' => (40, true), ':' => (41, true),
            '|' => (42, true), '<' => (43, true), '?' => (44, true), 'N' => (45, true),
            'M' => (46, true), '>' => (47, true), '~' => (50, true),
            _ => return None,
        };
        Some((code, if shifted { shift } else { 0 }))
    }

    fn post_background_key_pair(
        pid: i32,
        window_id: u32,
        keycode: u16,
        flags: u64,
        text: Option<&str>,
    ) -> Result<(), ActiveInputError> {
        use core_graphics::event::{CGEvent, CGEventFlags, EventField};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let source = CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|_| ActiveInputError::EventSource)?;
        for down in [true, false] {
            let event = CGEvent::new_keyboard_event(source.clone(), keycode, down)
                .map_err(|_| ActiveInputError::Event("background-keyboard"))?;
            if let Some(text) = text {
                event.set_string(text);
            }
            event.set_flags(CGEventFlags::from_bits_retain(flags));
            event.set_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID, i64::from(pid));
            event.set_integer_value_field(
                EventField::EVENT_SOURCE_UNIX_PROCESS_ID,
                i64::from(std::process::id()),
            );
            event.set_integer_value_field(51, i64::from(window_id));
            tag_event(&event);
            event.post_to_pid(pid);
        }
        Ok(())
    }

    /// Press and release one non-modifier key against a specific process/window
    /// without moving the user's cursor. This narrow lane assumes the target's
    /// keyboard focus has already been established; Cua Driver remains the
    /// compatibility fallback for focus acquisition and verification.
    pub fn post_key_background(
        pid: i32,
        window_id: u32,
        key: &str,
    ) -> Result<(), ActiveInputError> {
        let code = key_code(key)?;
        post_background_key_pair(pid, window_id, code, 0, None)
    }

    /// Type text into an already keyboard-focused target window using
    /// PID-routed CoreGraphics events. Printable ASCII uses real ANSI virtual
    /// keycodes; other scalar values use Unicode key-event payloads.
    pub fn post_type_text_background(
        pid: i32,
        window_id: u32,
        text: &str,
    ) -> Result<(), ActiveInputError> {
        use core_graphics::event::CGEventFlags;
        let mut first = true;
        for ch in text.chars() {
            if !first {
                std::thread::sleep(Duration::from_millis(1));
            }
            first = false;
            match ch {
                '\n' | '\r' => post_background_key_pair(pid, window_id, 36, 0, None)?,
                '\t' => post_background_key_pair(pid, window_id, 48, 0, None)?,
                _ => {
                    if let Some((keycode, flags)) = ascii_key(ch) {
                        let mut encoded = [0u16; 2];
                        let units = ch.encode_utf16(&mut encoded);
                        let payload = String::from_utf16_lossy(units);
                        post_background_key_pair(
                            pid,
                            window_id,
                            keycode,
                            flags & CGEventFlags::CGEventFlagShift.bits(),
                            Some(&payload),
                        )?;
                    } else {
                        post_background_key_pair(pid, window_id, 0, 0, Some(&ch.to_string()))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Type text at the HID tap using Unicode key-event payloads. Control
    /// characters return and tab are sent as their real key transitions. This
    /// is intentionally small compared with Cua Driver's compatibility ladder;
    /// it is the foreground fast lane, not the semantic fallback.
    pub fn post_type_text_foreground(text: &str) -> Result<(), ActiveInputError> {
        use core_graphics::event::{CGEvent, CGEventTapLocation};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| ActiveInputError::EventSource)?;
        let mut pending = String::new();
        let mut units = 0usize;
        let flush = |source: &CGEventSource, text: &str| -> Result<(), ActiveInputError> {
            if text.is_empty() {
                return Ok(());
            }
            for down in [true, false] {
                let event = CGEvent::new_keyboard_event(source.clone(), 0, down)
                    .map_err(|_| ActiveInputError::Event("unicode-keyboard"))?;
                event.set_string(text);
                tag_event(&event);
                event.post(CGEventTapLocation::HID);
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        };
        for ch in text.chars() {
            if matches!(ch, '\n' | '\r' | '\t') {
                flush(&source, &pending)?;
                pending.clear();
                units = 0;
                post_key_foreground(if ch == '\t' { "tab" } else { "return" })?;
                continue;
            }
            let width = ch.len_utf16();
            if units + width > 16 {
                flush(&source, &pending)?;
                pending.clear();
                units = 0;
            }
            pending.push(ch);
            units += width;
        }
        flush(&source, &pending)
    }

    /// Post one pixel-unit scroll impulse at the HID tap. Positive delta_y is
    /// the natural macOS wheel direction used by CoreGraphics; the planner's
    /// semantic sign normalization happens in the executor.
    pub fn post_scroll_foreground(delta_x: i32, delta_y: i32) -> Result<(), ActiveInputError> {
        use core_graphics::event::{CGEvent, CGEventTapLocation, ScrollEventUnit};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| ActiveInputError::EventSource)?;
        let event =
            CGEvent::new_scroll_event(source, ScrollEventUnit::PIXEL, 2, delta_y, delta_x, 0)
                .map_err(|_| ActiveInputError::Event("scroll"))?;
        tag_event(&event);
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::window_relative_point;

        #[test]
        fn background_window_location_is_window_relative() {
            assert_eq!(
                window_relative_point(589.0, 43.0, 938.0, 574.0),
                (349.0, 531.0)
            );
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::{
    post_key_background, post_key_foreground, post_left_click_background,
    post_left_click_background_with_profile, post_left_click_foreground, post_scroll_foreground,
    post_type_text_background, post_type_text_foreground,
    skylight_post_available, start_input_monitor, start_input_monitor_with_state, ActiveInputError,
    InputMonitor, InputMonitorError,
};

#[cfg(not(target_os = "macos"))]
#[derive(Debug, thiserror::Error)]
pub enum InputMonitorError {
    #[error("input monitoring is currently implemented for macOS only")]
    Unsupported,
}

#[cfg(not(target_os = "macos"))]
pub struct InputMonitor;

#[cfg(not(target_os = "macos"))]
pub fn start_input_monitor() -> Result<InputMonitor, InputMonitorError> {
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
}
