// SPDX-License-Identifier: MIT

use crate::{
    ActiveInputError, DesktopInput, HeldInputLedger, InputEventKind, InputMonitorState,
    PHYSICAL_MOUSE_JITTER_PX, SYNTHETIC_EVENT_TAG,
};
use rt_core::{ActionSpeed, Modifier, MouseButton};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use thiserror::Error;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, VIRTUAL_KEY, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F10,
    VK_F11, VK_F12, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_HOME, VK_LCONTROL,
    VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB,
    VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, GetSystemMetrics, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG,
    MSLLHOOKSTRUCT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
};

const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_secs(1);

static HOOK_STATE: OnceLock<Mutex<Option<Arc<InputMonitorState>>>> = OnceLock::new();
static LAST_ESCAPE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static LAST_MOUSE: OnceLock<Mutex<Option<(i32, i32)>>> = OnceLock::new();

#[derive(Debug, Error)]
pub enum InputMonitorError {
    #[error("Windows refused to install the low-level input hook")]
    HookRejected,
    #[error("input monitor thread failed to start")]
    Start,
}

pub struct InputMonitor {
    state: Arc<InputMonitorState>,
    thread_id: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl InputMonitor {
    pub fn state(&self) -> Arc<InputMonitorState> {
        Arc::clone(&self.state)
    }

    pub fn stop(mut self) {
        self.signal_quit();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn signal_quit(&self) {
        let tid = self.thread_id.load(Ordering::Relaxed);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        self.signal_quit();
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
    let slot = HOOK_STATE.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&state));
    let esc_slot = LAST_ESCAPE.get_or_init(|| Mutex::new(None));
    *esc_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let mouse_slot = LAST_MOUSE.get_or_init(|| Mutex::new(None));
    *mouse_slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    tracing::debug!("starting Windows low-level input monitor hook thread");
    let thread_id = Arc::new(AtomicU32::new(0));
    let (ready_tx, ready_rx) = mpsc::channel();
    let tid_slot = Arc::clone(&thread_id);

    let thread = std::thread::Builder::new()
        .name("rt-input-winhook".to_owned())
        .spawn(move || unsafe {
            let tid = GetCurrentThreadId();
            tid_slot.store(tid, Ordering::Relaxed);
            let kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0);
            let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0);
            let (Ok(kbd), Ok(mouse)) = (kbd, mouse) else {
                let _ = ready_tx.send(Err(InputMonitorError::HookRejected));
                return;
            };
            if ready_tx.send(Ok(())).is_err() {
                let _ = UnhookWindowsHookEx(kbd);
                let _ = UnhookWindowsHookEx(mouse);
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnhookWindowsHookEx(kbd);
            let _ = UnhookWindowsHookEx(mouse);
        })
        .map_err(|_| InputMonitorError::Start)?;

    ready_rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| InputMonitorError::Start)??;

    Ok(InputMonitor {
        state,
        thread_id,
        thread: Some(thread),
    })
}

unsafe extern "system" fn keyboard_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if info.dwExtraInfo != SYNTHETIC_EVENT_TAG as usize {
            let msg = wparam.0 as u32;
            if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                if let Some(state) = HOOK_STATE
                    .get()
                    .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone())
                {
                    if VIRTUAL_KEY(info.vkCode as u16) == VK_ESCAPE {
                        let mutex = LAST_ESCAPE.get_or_init(|| Mutex::new(None));
                        let mut last = mutex.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        if last
                            .is_some_and(|then| now.duration_since(then) <= DOUBLE_ESCAPE_WINDOW)
                        {
                            *last = None;
                            state.note(InputEventKind::DoubleEscape);
                        } else {
                            *last = Some(now);
                            state.note(InputEventKind::Keyboard);
                        }
                    } else {
                        state.note(InputEventKind::Keyboard);
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        if info.dwExtraInfo != SYNTHETIC_EVENT_TAG as usize {
            if let Some(state) = HOOK_STATE
                .get()
                .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone())
            {
                match wparam.0 as u32 {
                    WM_MOUSEWHEEL => state.note(InputEventKind::Scroll),
                    WM_MOUSEMOVE => {
                        let mutex = LAST_MOUSE.get_or_init(|| Mutex::new(None));
                        let mut last = mutex.lock().unwrap_or_else(|e| e.into_inner());
                        let moved_enough = match *last {
                            Some((lx, ly)) => {
                                let dx = f64::from(info.pt.x - lx);
                                let dy = f64::from(info.pt.y - ly);
                                (dx * dx + dy * dy).sqrt() > PHYSICAL_MOUSE_JITTER_PX
                            }
                            None => false,
                        };
                        if moved_enough || last.is_none() {
                            *last = Some((info.pt.x, info.pt.y));
                        }
                        if moved_enough {
                            state.note(InputEventKind::Mouse);
                        }
                    }
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                        let mutex = LAST_MOUSE.get_or_init(|| Mutex::new(None));
                        *mutex.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((info.pt.x, info.pt.y));
                        state.note(InputEventKind::Mouse);
                    }
                    _ => {}
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

fn modifier_vk(modifier: Modifier) -> VIRTUAL_KEY {
    match modifier {
        Modifier::Shift => VK_LSHIFT,
        Modifier::Control => VK_LCONTROL,
        Modifier::Alt => VK_LMENU,
        Modifier::Meta => VK_LWIN,
    }
}

pub fn virtual_key(key: &str) -> Result<VIRTUAL_KEY, ActiveInputError> {
    let lower = key.to_ascii_lowercase();
    if lower.len() == 1 {
        let ch = lower.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            return Ok(VIRTUAL_KEY(u16::from(ch.to_ascii_uppercase())));
        }
        if ch.is_ascii_digit() {
            return Ok(VIRTUAL_KEY(u16::from(ch)));
        }
    }
    match lower.as_str() {
        "return" | "enter" => Ok(VK_RETURN),
        "tab" => Ok(VK_TAB),
        "space" => Ok(VK_SPACE),
        "backspace" => Ok(VK_BACK),
        "delete" | "forwarddelete" => Ok(VK_DELETE),
        "escape" | "esc" => Ok(VK_ESCAPE),
        "left" | "arrowleft" => Ok(VK_LEFT),
        "right" | "arrowright" => Ok(VK_RIGHT),
        "up" | "arrowup" => Ok(VK_UP),
        "down" | "arrowdown" => Ok(VK_DOWN),
        "home" => Ok(VK_HOME),
        "end" => Ok(VK_END),
        "pageup" => Ok(VK_PRIOR),
        "pagedown" => Ok(VK_NEXT),
        "shift" => Ok(VK_LSHIFT),
        "control" | "ctrl" => Ok(VK_LCONTROL),
        "alt" | "option" => Ok(VK_LMENU),
        "meta" | "win" | "super" | "command" | "cmd" => Ok(VK_LWIN),
        "f1" => Ok(VK_F1),
        "f2" => Ok(VK_F2),
        "f3" => Ok(VK_F3),
        "f4" => Ok(VK_F4),
        "f5" => Ok(VK_F5),
        "f6" => Ok(VK_F6),
        "f7" => Ok(VK_F7),
        "f8" => Ok(VK_F8),
        "f9" => Ok(VK_F9),
        "f10" => Ok(VK_F10),
        "f11" => Ok(VK_F11),
        "f12" => Ok(VK_F12),
        other => Err(ActiveInputError::UnknownKey(other.to_owned())),
    }
}

/// Pure virtual-desktop absolute normalization matching Windows `SendInput`
/// (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`). Maps `virt_x` -> `0`
/// and `virt_x + virt_w - 1` -> `65535`, supporting negative secondary-monitor
/// origins without fencepost drift.
pub fn to_virtualdesk_absolute(
    x: f64,
    y: f64,
    virt_x: i32,
    virt_y: i32,
    virt_w: i32,
    virt_h: i32,
) -> (i32, i32) {
    let denom_x = f64::from((virt_w - 1).max(1));
    let denom_y = f64::from((virt_h - 1).max(1));
    let nx = ((x - f64::from(virt_x)) * 65535.0 / denom_x)
        .round()
        .clamp(0.0, 65535.0) as i32;
    let ny = ((y - f64::from(virt_y)) * 65535.0 / denom_y)
        .round()
        .clamp(0.0, 65535.0) as i32;
    (nx, ny)
}

fn normalized_virtual_desktop(x: f64, y: f64) -> (i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        to_virtualdesk_absolute(x, y, vx, vy, vw, vh)
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), ActiveInputError> {
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err(ActiveInputError::Event("SendInput"));
    }
    Ok(())
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: SYNTHETIC_EVENT_TAG as usize,
            },
        },
    }
}

fn key_input(vk: VIRTUAL_KEY, down: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if down {
                    Default::default()
                } else {
                    KEYEVENTF_KEYUP
                },
                time: 0,
                dwExtraInfo: SYNTHETIC_EVENT_TAG as usize,
            },
        },
    }
}

fn unicode_input(unit: u16, down: bool) -> INPUT {
    let flags = if down {
        KEYEVENTF_UNICODE
    } else {
        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: SYNTHETIC_EVENT_TAG as usize,
            },
        },
    }
}

fn button_flags(button: MouseButton) -> (windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS, windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) {
    match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

/// Cross-platform `DesktopInput` implementation for Windows using `SendInput`
/// and a transactional `HeldInputLedger`.
#[derive(Debug, Default)]
pub struct WindowsInput {
    ledger: HeldInputLedger,
    last_cursor: Mutex<Option<(f64, f64)>>,
}

impl WindowsInput {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Drop for WindowsInput {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

impl DesktopInput for WindowsInput {
    fn move_cursor(&self, x: f64, y: f64, speed: ActionSpeed) -> Result<(), ActiveInputError> {
        let glide_ms = speed.cursor_glide_ms();
        let start = *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner());
        if glide_ms > 0 {
            if let Some((sx, sy)) = start {
                let steps = 6usize;
                let step_sleep = Duration::from_millis((glide_ms / steps as u64).max(1));
                for i in 1..=steps {
                    let t = i as f64 / steps as f64;
                    let (nx, ny) =
                        normalized_virtual_desktop(sx + (x - sx) * t, sy + (y - sy) * t);
                    send_inputs(&[mouse_input(
                        nx,
                        ny,
                        0,
                        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    )])?;
                    std::thread::sleep(step_sleep);
                }
                *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y));
                return Ok(());
            }
        }
        let (nx, ny) = normalized_virtual_desktop(x, y);
        send_inputs(&[mouse_input(
            nx,
            ny,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )])?;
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
        let (down_flag, up_flag) = button_flags(button);
        let dwell = Duration::from_millis(speed.click_dwell_ms());
        let clicks = count.max(1);
        for _ in 0..clicks {
            self.ledger.record_button_down(button);
            send_inputs(&[mouse_input(0, 0, 0, down_flag)])?;
            if !dwell.is_zero() {
                std::thread::sleep(dwell);
            }
            send_inputs(&[mouse_input(0, 0, 0, up_flag)])?;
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
        let (down_flag, up_flag) = button_flags(button);
        self.ledger.record_button_down(button);
        send_inputs(&[mouse_input(0, 0, 0, down_flag)])?;

        let steps = if speed == ActionSpeed::Fast { 2 } else { 10 };
        let step_ms = if speed == ActionSpeed::Fast {
            2
        } else {
            (speed.cursor_glide_ms().max(40) / steps as u64).max(4)
        };
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let (nx, ny) = normalized_virtual_desktop(
                from_x + (to_x - from_x) * t,
                from_y + (to_y - from_y) * t,
            );
            send_inputs(&[mouse_input(
                nx,
                ny,
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            )])?;
            std::thread::sleep(Duration::from_millis(step_ms));
        }

        send_inputs(&[mouse_input(0, 0, 0, up_flag)])?;
        self.ledger.record_button_up(button);
        *self.last_cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some((to_x, to_y));
        Ok(())
    }

    fn scroll(&self, delta_x: i32, delta_y: i32) -> Result<(), ActiveInputError> {
        let mut inputs = Vec::with_capacity(2);
        if delta_y != 0 {
            inputs.push(mouse_input(0, 0, delta_y, MOUSEEVENTF_WHEEL));
        }
        if delta_x != 0 {
            inputs.push(mouse_input(0, 0, delta_x, MOUSEEVENTF_HWHEEL));
        }
        if !inputs.is_empty() {
            send_inputs(&inputs)?;
        }
        Ok(())
    }

    fn key_press(&self, key: &str) -> Result<(), ActiveInputError> {
        let vk = virtual_key(key)?;
        self.ledger.record_key_down(key);
        let res = send_inputs(&[key_input(vk, true), key_input(vk, false)]);
        self.ledger.record_key_up(key);
        res
    }

    fn key_hold(&self, key: &str, down: bool) -> Result<(), ActiveInputError> {
        let vk = virtual_key(key)?;
        if down {
            self.ledger.record_key_down(key);
        }
        let res = send_inputs(&[key_input(vk, down)]);
        if !down {
            self.ledger.record_key_up(key);
        }
        res
    }

    fn hotkey(&self, modifiers: &[Modifier], key: &str) -> Result<(), ActiveInputError> {
        let vk = virtual_key(key)?;
        let mut inputs = Vec::with_capacity(modifiers.len() * 2 + 2);
        for &m in modifiers {
            self.ledger.record_modifier_down(m);
            inputs.push(key_input(modifier_vk(m), true));
        }
        self.ledger.record_key_down(key);
        inputs.push(key_input(vk, true));
        inputs.push(key_input(vk, false));
        self.ledger.record_key_up(key);
        for &m in modifiers.iter().rev() {
            inputs.push(key_input(modifier_vk(m), false));
            self.ledger.record_modifier_up(m);
        }
        send_inputs(&inputs)
    }

    fn type_text(&self, text: &str) -> Result<(), ActiveInputError> {
        let mut inputs = Vec::new();
        for ch in text.chars() {
            match ch {
                '\n' | '\r' => {
                    inputs.push(key_input(VK_RETURN, true));
                    inputs.push(key_input(VK_RETURN, false));
                }
                '\t' => {
                    inputs.push(key_input(VK_TAB, true));
                    inputs.push(key_input(VK_TAB, false));
                }
                _ => {
                    let mut buf = [0u16; 2];
                    for unit in ch.encode_utf16(&mut buf).iter().copied() {
                        inputs.push(unicode_input(unit, true));
                        inputs.push(unicode_input(unit, false));
                    }
                }
            }
        }
        if !inputs.is_empty() {
            send_inputs(&inputs)?;
        }
        Ok(())
    }

    fn release_all(&self) -> Result<(), ActiveInputError> {
        let held = self.ledger.drain_all();
        if held.is_empty() {
            return Ok(());
        }
        let mut inputs = Vec::new();
        for button in held.buttons {
            let (_, up_flag) = button_flags(button);
            inputs.push(mouse_input(0, 0, 0, up_flag));
        }
        for key in held.keys {
            if let Ok(vk) = virtual_key(&key) {
                inputs.push(key_input(vk, false));
            }
        }
        for modifier in held.modifiers {
            inputs.push(key_input(modifier_vk(modifier), false));
        }
        if !inputs.is_empty() {
            send_inputs(&inputs)?;
        }
        Ok(())
    }

    fn held_modifiers(&self) -> Vec<Modifier> {
        self.ledger.snapshot_modifiers()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtualdesk_normalization_handles_negative_secondary_monitors_and_corners() {
        // Multi-monitor layout matching secondary 1440x2560 left of primary 2560x1440:
        // virtual rect x=-1440, y=0, w=4000, h=2560
        let (tl_x, tl_y) = to_virtualdesk_absolute(-1440.0, 0.0, -1440, 0, 4000, 2560);
        assert_eq!((tl_x, tl_y), (0, 0));

        let (br_x, br_y) = to_virtualdesk_absolute(2559.0, 2559.0, -1440, 0, 4000, 2560);
        assert_eq!((br_x, br_y), (65535, 65535));

        // Primary top-left (0, 0) must sit past the secondary monitor seam (> 1440/4000 * 65535)
        let (seam_left, _) = to_virtualdesk_absolute(-1.0, 720.0, -1440, 0, 4000, 2560);
        let (seam_right, _) = to_virtualdesk_absolute(0.0, 720.0, -1440, 0, 4000, 2560);
        assert!(seam_left < seam_right);

        // Single 2560x1440 monitor exact corners and center
        assert_eq!(to_virtualdesk_absolute(0.0, 0.0, 0, 0, 2560, 1440), (0, 0));
        assert_eq!(
            to_virtualdesk_absolute(2559.0, 1439.0, 0, 0, 2560, 1440),
            (65535, 65535)
        );
    }

    #[test]
    fn virtual_key_maps_alphanumeric_function_and_navigation_keys() {
        assert_eq!(virtual_key("a").unwrap(), VIRTUAL_KEY(b'A' as u16));
        assert_eq!(virtual_key("Z").unwrap(), VIRTUAL_KEY(b'Z' as u16));
        assert_eq!(virtual_key("7").unwrap(), VIRTUAL_KEY(b'7' as u16));
        assert_eq!(virtual_key("enter").unwrap(), VK_RETURN);
        assert_eq!(virtual_key("f12").unwrap(), VK_F12);
        assert_eq!(virtual_key("cmd").unwrap(), VK_LWIN);
        assert_eq!(virtual_key("arrowup").unwrap(), VK_UP);
        assert!(virtual_key("nonexistent_key_xyz").is_err());
    }
}
