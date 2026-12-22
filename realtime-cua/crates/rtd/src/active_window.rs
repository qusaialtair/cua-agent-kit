// SPDX-License-Identifier: MIT

//! Fast, non-blocking foreground window & compact control context probe.
//!
//! Gives both Tier-1 safety (`rt-safety::tier1_command_decision`) and the
//! vision planner (`<UNTRUSTED_SCREEN_STATE>`) real active app/title/bounds
//! metadata in <0.5 ms without blocking on heavy accessibility tree walks.

use rt_core::WindowTarget;
use serde_json::Value;

/// Returns the currently focused foreground window (`app_name`, `title`,
/// `pid`, `window_id`, `bounds`) on supported platforms.
pub fn capture_active_window() -> Option<WindowTarget> {
    platform::capture_active_window()
}

/// Returns compact JSON describing the active foreground window, normalized
/// cursor position, and up to 20 visible named child controls relative to the
/// captured display rectangle `(origin_x, origin_y, width, height)`.
pub fn capture_active_context_json(
    origin_x: f64,
    origin_y: f64,
    display_width: f64,
    display_height: f64,
) -> Option<Value> {
    platform::capture_active_context_json(origin_x, origin_y, display_width, display_height)
}

#[cfg(target_os = "windows")]
mod platform {
    use rt_core::{WindowBounds, WindowTarget};
    use serde_json::{json, Value};
    use std::path::Path;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM, POINT, RECT};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetClassNameW, GetCursorPos, GetForegroundWindow, GetWindowRect,
        GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };

    fn read_window_text(hwnd: HWND) -> String {
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize).min(256) + 1];
            let copied = GetWindowTextW(hwnd, &mut buf) as usize;
            String::from_utf16_lossy(&buf[..copied]).trim().to_owned()
        }
    }

    fn read_class_name(hwnd: HWND) -> String {
        unsafe {
            let mut buf = [0u16; 128];
            let copied = GetClassNameW(hwnd, &mut buf) as usize;
            String::from_utf16_lossy(&buf[..copied]).trim().to_owned()
        }
    }

    fn read_process_basename(pid: u32) -> String {
        if pid == 0 {
            return String::new();
        }
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return String::new();
            };
            let mut buf = [0u16; 512];
            let mut size = buf.len() as u32;
            let name = if QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
            .is_ok()
            {
                let full = String::from_utf16_lossy(&buf[..size as usize]);
                Path::new(&full)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(full)
            } else {
                String::new()
            };
            let _ = CloseHandle(handle);
            name
        }
    }

    pub fn capture_active_window() -> Option<WindowTarget> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_invalid() {
                return None;
            }
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let mut rect = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rect);
            let title = read_window_text(hwnd);
            let app_name = read_process_basename(pid);
            Some(WindowTarget {
                pid: pid as i32,
                window_id: hwnd.0 as usize as u32,
                app_name,
                title,
                bounds: WindowBounds {
                    x: f64::from(rect.left),
                    y: f64::from(rect.top),
                    width: f64::from((rect.right - rect.left).max(0)),
                    height: f64::from((rect.bottom - rect.top).max(0)),
                },
                z_index: Some(0),
                is_on_screen: true,
                on_current_space: Some(true),
            })
        }
    }

    struct ChildCollectState {
        origin_x: f64,
        origin_y: f64,
        display_w: f64,
        display_h: f64,
        controls: Vec<Value>,
    }

    unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut ChildCollectState);
        if state.controls.len() >= 20 {
            return BOOL(0);
        }
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let text = read_window_text(hwnd);
        if text.is_empty() {
            return BOOL(1);
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return BOOL(1);
        }
        let w = f64::from(rect.right - rect.left);
        let h = f64::from(rect.bottom - rect.top);
        if w < 4.0 || h < 4.0 {
            return BOOL(1);
        }
        let cx = ((f64::from(rect.left) + w * 0.5 - state.origin_x) / state.display_w).clamp(0.0, 1.0);
        let cy = ((f64::from(rect.top) + h * 0.5 - state.origin_y) / state.display_h).clamp(0.0, 1.0);
        let class = read_class_name(hwnd);
        let label: String = text.chars().take(48).collect();
        state.controls.push(json!({
            "class": class,
            "label": label,
            "center": {
                "x": (cx * 1000.0).round() / 1000.0,
                "y": (cy * 1000.0).round() / 1000.0
            }
        }));
        BOOL(1)
    }

    pub fn capture_active_context_json(
        origin_x: f64,
        origin_y: f64,
        display_width: f64,
        display_height: f64,
    ) -> Option<Value> {
        let target = capture_active_window()?;
        let dw = display_width.max(1.0);
        let dh = display_height.max(1.0);
        let cursor = unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_ok() {
                Some(json!({
                    "x": (((f64::from(pt.x) - origin_x) / dw).clamp(0.0, 1.0) * 1000.0).round() / 1000.0,
                    "y": (((f64::from(pt.y) - origin_y) / dh).clamp(0.0, 1.0) * 1000.0).round() / 1000.0
                }))
            } else {
                None
            }
        };

        let mut collect = ChildCollectState {
            origin_x,
            origin_y,
            display_w: dw,
            display_h: dh,
            controls: Vec::new(),
        };
        unsafe {
            let hwnd = GetForegroundWindow();
            if !hwnd.is_invalid() {
                let _ = EnumChildWindows(
                    hwnd,
                    Some(enum_child_proc),
                    LPARAM(&mut collect as *mut ChildCollectState as isize),
                );
            }
        }

        Some(json!({
            "active_window": {
                "pid": target.pid,
                "window_id": target.window_id,
                "app_name": target.app_name,
                "title": target.title,
                "bounds": {
                    "x": target.bounds.x,
                    "y": target.bounds.y,
                    "width": target.bounds.width,
                    "height": target.bounds.height
                }
            },
            "cursor": cursor,
            "controls": collect.controls
        }))
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use rt_core::WindowTarget;
    use serde_json::Value;

    pub fn capture_active_window() -> Option<WindowTarget> {
        None
    }

    pub fn capture_active_context_json(
        _origin_x: f64,
        _origin_y: f64,
        _display_width: f64,
        _display_height: f64,
    ) -> Option<Value> {
        None
    }
}

/// Parses an active `WindowTarget` back out of `BodyToBrain::Frame.ax_diff_json`
/// so the Brain evaluates Tier-1 safety against real foreground window context.
pub fn parse_window_target_from_context(ctx: &Value) -> Option<WindowTarget> {
    let aw = ctx.get("active_window")?;
    let bounds = aw.get("bounds")?;
    Some(WindowTarget {
        pid: aw.get("pid").and_then(Value::as_i64).unwrap_or(0) as i32,
        window_id: aw.get("window_id").and_then(Value::as_u64).unwrap_or(0) as u32,
        app_name: aw
            .get("app_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        title: aw
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        bounds: rt_core::WindowBounds {
            x: bounds.get("x").and_then(Value::as_f64).unwrap_or(0.0),
            y: bounds.get("y").and_then(Value::as_f64).unwrap_or(0.0),
            width: bounds.get("width").and_then(Value::as_f64).unwrap_or(1280.0),
            height: bounds.get("height").and_then(Value::as_f64).unwrap_or(720.0),
        },
        z_index: Some(0),
        is_on_screen: true,
        on_current_space: Some(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_window_target_from_context_json() {
        let ctx = json!({
            "active_window": {
                "pid": 4242,
                "window_id": 9001,
                "app_name": "OUTLOOK.EXE",
                "title": "Compose Mail",
                "bounds": { "x": 0.0, "y": 0.0, "width": 1600.0, "height": 900.0 }
            }
        });
        let target = parse_window_target_from_context(&ctx).unwrap();
        assert_eq!(target.pid, 4242);
        assert_eq!(target.app_name, "OUTLOOK.EXE");
        assert_eq!(target.title, "Compose Mail");
    }
}
