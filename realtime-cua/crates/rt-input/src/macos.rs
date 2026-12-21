// SPDX-License-Identifier: MIT

use crate::{
    ActiveInputError, BackgroundClickProfile, DesktopInput, HeldInputLedger, InputEventKind,
    InputMonitorState, BACKGROUND_CLICK_RELIABLE, PHYSICAL_MOUSE_JITTER_PX, SYNTHETIC_EVENT_TAG,
};
use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoop};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CGMouseButton, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use rt_core::{ActionSpeed, Modifier, MouseButton};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use thiserror::Error;

const ESCAPE_KEYCODE: i64 = 0x35;
const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_secs(1);
const CURSOR_SETTLE: Duration = Duration::from_millis(30);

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
    let last_mouse = Arc::new(Mutex::new(None::<(f64, f64)>));
    let callback_state = Arc::clone(&state);
    let callback_escape = Arc::clone(&last_escape);
    let callback_mouse = Arc::clone(&last_mouse);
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
                    let keycode = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
                    if keycode == ESCAPE_KEYCODE {
                        let mut last = callback_escape.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        if last
                            .is_some_and(|then| now.duration_since(then) <= DOUBLE_ESCAPE_WINDOW)
                        {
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
                CGEventType::MouseMoved => {
                    let loc = event.location();
                    let mut last = callback_mouse.lock().unwrap_or_else(|e| e.into_inner());
                    let moved_enough = match *last {
                        Some((lx, ly)) => {
                            let dx = loc.x - lx;
                            let dy = loc.y - ly;
                            (dx * dx + dy * dy).sqrt() > PHYSICAL_MOUSE_JITTER_PX
                        }
                        None => false,
                    };
                    if moved_enough || last.is_none() {
                        *last = Some((loc.x, loc.y));
                    }
                    if moved_enough {
                        callback_state.note(InputEventKind::Mouse);
                    }
                }
                CGEventType::LeftMouseDown
                | CGEventType::RightMouseDown
                | CGEventType::OtherMouseDown
                | CGEventType::LeftMouseDragged
                | CGEventType::RightMouseDragged
                | CGEventType::OtherMouseDragged => {
                    let loc = event.location();
                    *callback_mouse.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((loc.x, loc.y));
                    callback_state.note(InputEventKind::Mouse);
                }
                _ => {}
            }
            None
        },
    );
    let Ok(tap) = tap else {
        let _ = ready.send(Err(InputMonitorError::TapRejected));
        return;
    };
    let Ok(source) = tap.mach_port.create_runloop_source(0) else {
        let _ = ready.send(Err(InputMonitorError::RunLoopSource));
        return;
    };
    run_loop.add_source(&source, unsafe { kCFRunLoopDefaultMode });
    tap.enable();
    if ready.send(Ok(run_loop.clone())).is_err() {
        return;
    }
    while !stopped.load(Ordering::Relaxed) {
        CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            Duration::from_millis(100),
            false,
        );
    }
}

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

fn skylight_post_to_pid(pid: i32, event: &CGEvent) -> bool {
    use foreign_types::ForeignType;
    static POST: std::sync::OnceLock<Option<SkyLightPostToPid>> = std::sync::OnceLock::new();
    let post = *POST.get_or_init(|| {
        skylight_symbol(b"SLEventPostToPid\0").map(|ptr| unsafe { std::mem::transmute_copy(&ptr) })
    });
    let Some(post) = post else { return false };
    unsafe { post(pid as libc::pid_t, event.as_ptr() as *mut std::ffi::c_void) };
    true
}

fn skylight_set_window_location(event: &CGEvent, x: f64, y: f64) {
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

fn tag_event(event: &CGEvent) {
    event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, SYNTHETIC_EVENT_TAG);
}

pub fn event_is_synthetic(event: &CGEvent) -> bool {
    event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) == SYNTHETIC_EVENT_TAG
}

fn cg_button(button: MouseButton) -> (CGMouseButton, CGEventType, CGEventType, CGEventType) {
    match button {
        MouseButton::Left => (
            CGMouseButton::Left,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGEventType::LeftMouseDragged,
        ),
        MouseButton::Right => (
            CGMouseButton::Right,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGEventType::RightMouseDragged,
        ),
        MouseButton::Middle => (
            CGMouseButton::Center,
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGEventType::OtherMouseDragged,
        ),
    }
}

fn modifier_flag(modifier: Modifier) -> CGEventFlags {
    match modifier {
        Modifier::Shift => CGEventFlags::CGEventFlagShift,
        Modifier::Control => CGEventFlags::CGEventFlagControl,
        Modifier::Alt => CGEventFlags::CGEventFlagAlternate,
        Modifier::Meta => CGEventFlags::CGEventFlagCommand,
    }
}

fn modifier_keycode(modifier: Modifier) -> u16 {
    match modifier {
        Modifier::Shift => 56,
        Modifier::Control => 59,
        Modifier::Alt => 58,
        Modifier::Meta => 55,
    }
}

pub fn key_code(key: &str) -> Result<u16, ActiveInputError> {
    match key.to_ascii_lowercase().as_str() {
        "a" => Ok(0),
        "s" => Ok(1),
        "d" => Ok(2),
        "f" => Ok(3),
        "h" => Ok(4),
        "g" => Ok(5),
        "z" => Ok(6),
        "x" => Ok(7),
        "c" => Ok(8),
        "v" => Ok(9),
        "b" => Ok(11),
        "q" => Ok(12),
        "w" => Ok(13),
        "e" => Ok(14),
        "r" => Ok(15),
        "y" => Ok(16),
        "t" => Ok(17),
        "1" => Ok(18),
        "2" => Ok(19),
        "3" => Ok(20),
        "4" => Ok(21),
        "6" => Ok(22),
        "5" => Ok(23),
        "=" | "equal" => Ok(24),
        "9" => Ok(25),
        "7" => Ok(26),
        "-" | "minus" => Ok(27),
        "8" => Ok(28),
        "0" => Ok(29),
        "]" => Ok(30),
        "o" => Ok(31),
        "u" => Ok(32),
        "[" => Ok(33),
        "i" => Ok(34),
        "p" => Ok(35),
        "return" | "enter" => Ok(36),
        "l" => Ok(37),
        "j" => Ok(38),
        "'" => Ok(39),
        "k" => Ok(40),
        ";" => Ok(41),
        "\\" => Ok(42),
        "," => Ok(43),
        "/" => Ok(44),
        "n" => Ok(45),
        "m" => Ok(46),
        "." => Ok(47),
        "tab" => Ok(48),
        "space" => Ok(49),
        "`" => Ok(50),
        "delete" | "backspace" => Ok(51),
        "escape" | "esc" => Ok(53),
        "meta" | "command" | "cmd" | "super" => Ok(55),
        "shift" => Ok(56),
        "alt" | "option" => Ok(58),
        "control" | "ctrl" => Ok(59),
        "f1" => Ok(122),
        "f2" => Ok(120),
        "f3" => Ok(99),
        "f4" => Ok(118),
        "f5" => Ok(96),
        "f6" => Ok(97),
        "f7" => Ok(98),
        "f8" => Ok(100),
        "f9" => Ok(101),
        "f10" => Ok(109),
        "f11" => Ok(103),
        "f12" => Ok(111),
        "home" => Ok(115),
        "pageup" => Ok(116),
        "forwarddelete" => Ok(117),
        "end" => Ok(119),
        "pagedown" => Ok(121),
        "left" | "arrowleft" => Ok(123),
        "right" | "arrowright" => Ok(124),
        "down" | "arrowdown" => Ok(125),
        "up" | "arrowup" => Ok(126),
        other => Err(ActiveInputError::UnknownKey(other.to_owned())),
    }
}

/// Cross-platform `DesktopInput` implementation for macOS with transactional
/// `HeldInputLedger` release guarantees.
#[derive(Debug, Default)]
pub struct MacosInput {
    ledger: HeldInputLedger,
    last_cursor: Mutex<Option<(f64, f64)>>,
}

impl MacosInput {
    pub fn new() -> Self {
        Self::default()
    }

    fn event_source(&self) -> Result<CGEventSource, ActiveInputError> {
        CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| ActiveInputError::EventSource)
    }

    fn post_mouse_point(
        &self,
        source: &CGEventSource,
        event_type: CGEventType,
        button: CGMouseButton,
        point: CGPoint,
        click_state: Option<i64>,
    ) -> Result<(), ActiveInputError> {
        let event = CGEvent::new_mouse_event(source.clone(), event_type, point, button)
            .map_err(|_| ActiveInputError::Event("mouse"))?;
        if let Some(state) = click_state {
            event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, state);
        }
        tag_event(&event);
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn post_raw_key(
        &self,
        source: &CGEventSource,
        keycode: u16,
        down: bool,
        flags: CGEventFlags,
    ) -> Result<(), ActiveInputError> {
        let event = CGEvent::new_keyboard_event(source.clone(), keycode, down)
            .map_err(|_| ActiveInputError::Event("keyboard"))?;
        event.set_flags(flags);
        tag_event(&event);
        event.post(CGEventTapLocation::HID);
        Ok(())
    }
}

impl Drop for MacosInput {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

impl DesktopInput for MacosInput {
    fn move_cursor(&self, x: f64, y: f64, speed: ActionSpeed) -> Result<(), ActiveInputError> {
        let source = self.event_source()?;
        let glide_ms = speed.cursor_glide_ms();
        let start = *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner());
        if glide_ms > 0 {
            if let Some((sx, sy)) = start {
                let steps = 6usize;
                let step_sleep = Duration::from_millis((glide_ms / steps as u64).max(1));
                for i in 1..=steps {
                    let t = i as f64 / steps as f64;
                    let pt = CGPoint::new(sx + (x - sx) * t, sy + (y - sy) * t);
                    let _ = CGDisplay::warp_mouse_cursor_position(pt);
                    self.post_mouse_point(
                        &source,
                        CGEventType::MouseMoved,
                        CGMouseButton::Left,
                        pt,
                        None,
                    )?;
                    std::thread::sleep(step_sleep);
                }
                *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y));
                return Ok(());
            }
        }
        let pt = CGPoint::new(x, y);
        let _ = CGDisplay::warp_mouse_cursor_position(pt);
        self.post_mouse_point(&source, CGEventType::MouseMoved, CGMouseButton::Left, pt, None)?;
        *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y));
        Ok(())
    }

    fn click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        count: u8,
        speed: ActionSpeed,
    ) -> Result<(), ActiveInputError> {
        self.move_cursor(x, y, speed)?;
        let source = self.event_source()?;
        let (cg_btn, down_type, up_type, _) = cg_button(button);
        let pt = CGPoint::new(x, y);
        let dwell = Duration::from_millis(speed.click_dwell_ms());
        let clicks = count.max(1);
        for n in 1..=clicks {
            self.ledger.record_button_down(button);
            self.post_mouse_point(&source, down_type, cg_btn, pt, Some(i64::from(n)))?;
            if !dwell.is_zero() {
                std::thread::sleep(dwell);
            }
            self.post_mouse_point(&source, up_type, cg_btn, pt, Some(i64::from(n)))?;
            self.ledger.record_button_up(button);
        }
        let beat = speed.post_action_beat_ms();
        if beat > 0 {
            std::thread::sleep(Duration::from_millis(beat));
        }
        Ok(())
    }

    fn drag(
        &self,
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        button: MouseButton,
        speed: ActionSpeed,
    ) -> Result<(), ActiveInputError> {
        self.move_cursor(from_x, from_y, speed)?;
        let source = self.event_source()?;
        let (cg_btn, down_type, up_type, drag_type) = cg_button(button);
        let start = CGPoint::new(from_x, from_y);
        self.ledger.record_button_down(button);
        self.post_mouse_point(&source, down_type, cg_btn, start, Some(1))?;

        let steps = if speed == ActionSpeed::Fast { 2 } else { 10 };
        let step_ms = if speed == ActionSpeed::Fast {
            2
        } else {
            (speed.cursor_glide_ms().max(40) / steps as u64).max(4)
        };
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let pt = CGPoint::new(from_x + (to_x - from_x) * t, from_y + (to_y - from_y) * t);
            self.post_mouse_point(&source, drag_type, cg_btn, pt, Some(1))?;
            std::thread::sleep(Duration::from_millis(step_ms));
        }

        let end = CGPoint::new(to_x, to_y);
        self.post_mouse_point(&source, up_type, cg_btn, end, Some(1))?;
        self.ledger.record_button_up(button);
        *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some((to_x, to_y));
        Ok(())
    }

    fn scroll(&self, delta_x: i32, delta_y: i32) -> Result<(), ActiveInputError> {
        post_scroll_foreground(delta_x, delta_y)
    }

    fn key_press(&self, key: &str) -> Result<(), ActiveInputError> {
        post_key_foreground(key)
    }

    fn key_hold(&self, key: &str, down: bool) -> Result<(), ActiveInputError> {
        let code = key_code(key)?;
        let source = self.event_source()?;
        if down {
            self.ledger.record_key_down(key);
        }
        self.post_raw_key(&source, code, down, CGEventFlags::empty())?;
        if !down {
            self.ledger.record_key_up(key);
        }
        Ok(())
    }

    fn hotkey(&self, modifiers: &[Modifier], key: &str) -> Result<(), ActiveInputError> {
        let code = key_code(key)?;
        let source = self.event_source()?;
        let mut combined = CGEventFlags::empty();
        for &m in modifiers {
            combined |= modifier_flag(m);
            self.ledger.record_modifier_down(m);
            self.post_raw_key(&source, modifier_keycode(m), true, combined)?;
        }
        self.ledger.record_key_down(key);
        let key_result = (|| {
            self.post_raw_key(&source, code, true, combined)?;
            std::thread::sleep(Duration::from_millis(4));
            self.post_raw_key(&source, code, false, combined)
        })();
        self.ledger.record_key_up(key);
        for &m in modifiers.iter().rev() {
            combined.remove(modifier_flag(m));
            let _ = self.post_raw_key(&source, modifier_keycode(m), false, combined);
            self.ledger.record_modifier_up(m);
        }
        key_result
    }

    fn type_text(&self, text: &str) -> Result<(), ActiveInputError> {
        post_type_text_foreground(text)
    }

    fn release_all(&self) -> Result<(), ActiveInputError> {
        let held = self.ledger.drain_all();
        if held.is_empty() {
            return Ok(());
        }
        let source = self.event_source()?;
        let (lx, ly) = self
            .last_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or((0.0, 0.0));
        let pt = CGPoint::new(lx, ly);
        for button in held.buttons {
            let (cg_btn, _, up_type, _) = cg_button(button);
            let _ = self.post_mouse_point(&source, up_type, cg_btn, pt, Some(1));
        }
        for key in held.keys {
            if let Ok(code) = key_code(&key) {
                let _ = self.post_raw_key(&source, code, false, CGEventFlags::empty());
            }
        }
        for modifier in held.modifiers {
            let _ = self.post_raw_key(
                &source,
                modifier_keycode(modifier),
                false,
                CGEventFlags::empty(),
            );
        }
        Ok(())
    }

    fn held_modifiers(&self) -> Vec<Modifier> {
        self.ledger.snapshot_modifiers()
    }
}

pub fn post_left_click_foreground(x: f64, y: f64) -> Result<(), ActiveInputError> {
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
        let event = CGEvent::new_mouse_event(source.clone(), event_type, point, CGMouseButton::Left)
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
    event: &CGEvent,
    window_x: f64,
    window_y: f64,
    x: f64,
    y: f64,
) {
    let (local_x, local_y) = window_relative_point(window_x, window_y, x, y);
    skylight_set_window_location(event, local_x, local_y);
    let _ = skylight_post_to_pid(pid, event);
}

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
        let event =
            CGEvent::new_mouse_event(source.clone(), step.event_type, point, CGMouseButton::Left)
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

pub fn post_key_foreground(key: &str) -> Result<(), ActiveInputError> {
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

pub fn post_key_background(pid: i32, window_id: u32, key: &str) -> Result<(), ActiveInputError> {
    let code = key_code(key)?;
    post_background_key_pair(pid, window_id, code, 0, None)
}

pub fn post_type_text_background(
    pid: i32,
    window_id: u32,
    text: &str,
) -> Result<(), ActiveInputError> {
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

pub fn post_type_text_foreground(text: &str) -> Result<(), ActiveInputError> {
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

pub fn post_scroll_foreground(delta_x: i32, delta_y: i32) -> Result<(), ActiveInputError> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| ActiveInputError::EventSource)?;
    let event = CGEvent::new_scroll_event(source, ScrollEventUnit::PIXEL, 2, delta_y, delta_x, 0)
        .map_err(|_| ActiveInputError::Event("scroll"))?;
    tag_event(&event);
    event.post(CGEventTapLocation::HID);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{key_code, window_relative_point};

    #[test]
    fn background_window_location_is_window_relative() {
        assert_eq!(
            window_relative_point(589.0, 43.0, 938.0, 574.0),
            (349.0, 531.0)
        );
    }

    #[test]
    fn key_name_mapping_covers_alphanumeric_function_and_nav_keys() {
        for key in [
            "a", "z", "0", "9", "f1", "f12", "return", "tab", "space", "backspace", "escape",
            "left", "right", "up", "down", "home", "end", "pageup", "pagedown", "shift", "ctrl",
            "alt", "meta",
        ] {
            assert!(key_code(key).is_ok(), "missing mapping for key `{key}`");
        }
        assert!(key_code("nonexistent_key").is_err());
    }
}
