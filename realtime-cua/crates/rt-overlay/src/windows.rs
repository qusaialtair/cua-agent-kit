// SPDX-License-Identifier: MIT

//! Windows click-through transparent annotation overlay.
//!
//! Backing HWND uses:
//! - `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//! - `NonRudeHWND=1` window property (adopted from Cua+ PR #8992) so Windows
//!   Explorer never demotes `Shell_TrayWnd` or reports `QUNS_BUSY` when our
//!   fullscreen overlay sits over an empty monitor
//! - `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so DXGI/WGC
//!   capture never feeds our own annotations back to the vision model
//! - Selective hover-`X` hit-testing: temporarily clears `WS_EX_TRANSPARENT`
//!   only while the pointer hovers an annotation's upper-left dismiss badge so
//!   clicking `X` dismisses just that annotation without clicking through
//! - 32-bit premultiplied BGRA `CreateDIBSection` blitted via
//!   `UpdateLayeredWindow` (`ULW_ALPHA`, `AC_SRC_OVER`, `AC_SRC_ALPHA`) at 60 fps
//!   during cursor/ripple animations and zero redraws when idle.

use crate::raster::rasterize_overlay_into;
use crate::scene::OverlayScene;
use crate::OverlayBackend;
use rt_core::{OverlayCommand, Point2D};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetSystemMetrics, GetWindowLongW, PeekMessageW, RegisterClassW, RemovePropW, SetPropW,
    SetWindowDisplayAffinity, SetWindowLongW, ShowWindow, TranslateMessage, UpdateLayeredWindow,
    GWL_EXSTYLE, MSG, PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, ULW_ALPHA,
    WINDOW_DISPLAY_AFFINITY, WINDOW_EX_STYLE, WM_LBUTTONDOWN, WNDCLASSW, WS_EX_TRANSPARENT,
    WS_POPUP,
};

pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x0000_0011;
pub const DISMISS_HIT_RADIUS_NORM: f64 = 0.025;
pub const NON_RUDE_HWND_PROP: PCWSTR = w!("NonRudeHWND");

/// Extended Win32 styles for a click-through, non-activating fullscreen overlay:
/// `WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE`.
pub const WS_EX_OVERLAY_CLICKTHROUGH: u32 =
    0x0000_0008 | 0x0000_0020 | 0x0000_0080 | 0x0008_0000 | 0x0800_0000;

#[derive(Clone)]
struct HoverDismissContext {
    scene: Arc<Mutex<OverlayScene>>,
    dirty: Arc<AtomicBool>,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

static HOVER_CTX: OnceLock<Mutex<Option<HoverDismissContext>>> = OnceLock::new();

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub struct WindowsOverlayHost {
    scene: Arc<Mutex<OverlayScene>>,
    dirty: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    render_thread: Mutex<Option<JoinHandle<()>>>,
}

impl WindowsOverlayHost {
    pub fn new() -> Self {
        Self {
            scene: Arc::new(Mutex::new(OverlayScene::default())),
            dirty: Arc::new(AtomicBool::new(true)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            render_thread: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> OverlayScene {
        self.scene.lock().unwrap().clone()
    }

    /// Spawns the live fullscreen click-through Win32 layered overlay thread on
    /// the primary monitor.
    pub fn start_live_window(&self) {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let width = GetSystemMetrics(SM_CXSCREEN).max(1);
            let height = GetSystemMetrics(SM_CYSCREEN).max(1);
            self.start_live_window_on_rect(0, 0, width, height);
        }
    }

    /// Spawns the live click-through Win32 layered overlay thread covering an
    /// explicit display rectangle `(left, top, width, height)`.
    pub fn start_live_window_on_rect(&self, left: i32, top: i32, width: i32, height: i32) {
        let mut slot = self.render_thread.lock().unwrap();
        if slot.is_some() {
            return;
        }
        let scene = Arc::clone(&self.scene);
        let dirty = Arc::clone(&self.dirty);
        let stop_flag = Arc::clone(&self.stop_flag);
        let w = width.max(1);
        let h = height.max(1);
        if let Ok(handle) = std::thread::Builder::new()
            .name("rt-overlay-win32".to_owned())
            .spawn(move || run_win32_overlay_loop(scene, dirty, stop_flag, left, top, w, h))
        {
            *slot = Some(handle);
        }
    }

    /// Updates the virtual cursor target with cubic ease-out glide animation.
    pub fn set_cursor_target(&self, to: Point2D, now_ms: u64, glide_ms: u64) {
        let mut scene = self.scene.lock().unwrap();
        scene.set_cursor_target(to, now_ms, glide_ms);
        self.dirty.store(true, Ordering::Release);
    }

    /// Triggers an expanding click ripple animation at `at`.
    pub fn trigger_click_ripple(&self, at: Point2D, now_ms: u64) {
        let mut scene = self.scene.lock().unwrap();
        scene.trigger_click_ripple(at, now_ms);
        self.dirty.store(true, Ordering::Release);
    }

    /// Returns `true` when the pointer is hovering an annotation's upper-left
    /// dismiss `X`, meaning `WS_EX_TRANSPARENT` can be temporarily cleared for
    /// hover-dismiss interaction.
    pub fn should_accept_mouse_at(&self, cursor_norm: Point2D) -> bool {
        let scene = self.scene.lock().unwrap();
        scene
            .hit_test_dismiss(cursor_norm, DISMISS_HIT_RADIUS_NORM)
            .is_some()
    }

    /// Marks `hwnd` with `NonRudeHWND=1` so Windows Explorer never demotes the
    /// taskbar when the fullscreen overlay sits over an empty monitor.
    pub unsafe fn mark_non_rude_hwnd(hwnd: HWND) {
        let _ = SetPropW(
            hwnd,
            NON_RUDE_HWND_PROP,
            HANDLE(1 as *mut std::ffi::c_void),
        );
    }

    /// Excludes `hwnd` from DXGI Desktop Duplication / WGC screen capture.
    pub fn exclude_hwnd_from_capture(hwnd: HWND) -> windows::core::Result<()> {
        unsafe { SetWindowDisplayAffinity(hwnd, WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDE_FROM_CAPTURE)) }
    }
}

impl Drop for WindowsOverlayHost {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.render_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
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
        self.dirty.store(true, Ordering::Release);
        tracing::debug!(items = scene.len(), "windows overlay scene updated");
    }

    fn clear(&self) {
        let mut scene = self.scene.lock().unwrap();
        scene.apply(OverlayCommand::ClearAll);
        self.dirty.store(true, Ordering::Release);
    }

    fn move_virtual_cursor(&self, to: Point2D, glide_ms: u64) {
        self.set_cursor_target(to, now_epoch_ms(), glide_ms);
    }

    fn pulse_click(&self, at: Point2D) {
        self.trigger_click_ripple(at, now_epoch_ms());
    }

    fn start_window(&self) {
        self.start_live_window();
    }

    fn start_window_on_rect(&self, left: i32, top: i32, width: i32, height: i32) {
        self.start_live_window_on_rect(left, top, width, height);
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_LBUTTONDOWN {
        let ctx = HOVER_CTX
            .get()
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone());
        if let Some(ctx) = ctx {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_ok() {
                let norm = Point2D::new(
                    f64::from(pt.x - ctx.left) / f64::from(ctx.width.max(1)),
                    f64::from(pt.y - ctx.top) / f64::from(ctx.height.max(1)),
                );
                let dismissed = {
                    let mut scene = ctx.scene.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(id) = scene.hit_test_dismiss(norm, DISMISS_HIT_RADIUS_NORM) {
                        scene.apply(OverlayCommand::Dismiss { id: id.clone() });
                        Some(id)
                    } else {
                        None
                    }
                };
                if let Some(id) = dismissed {
                    ctx.dirty.store(true, Ordering::Release);
                    tracing::info!(%id, "dismissed overlay annotation via hover-X");
                    return LRESULT(0);
                }
            }
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn run_win32_overlay_loop(
    scene: Arc<Mutex<OverlayScene>>,
    dirty: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return;
        };
        let class_name: Vec<u16> = "RealtimeCuaOverlayWnd\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_OVERLAY_CLICKTHROUGH),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            left,
            top,
            width,
            height,
            None,
            None,
            hinstance,
            None,
        ) else {
            return;
        };

        WindowsOverlayHost::mark_non_rude_hwnd(hwnd);
        let _ = WindowsOverlayHost::exclude_hwnd_from_capture(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        let slot = HOVER_CTX.get_or_init(|| Mutex::new(None));
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(HoverDismissContext {
            scene: Arc::clone(&scene),
            dirty: Arc::clone(&dirty),
            left,
            top,
            width,
            height,
        });

        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            let _ = RemovePropW(hwnd, NON_RUDE_HWND_PROP);
            let _ = DestroyWindow(hwnd);
            return;
        };
        let old_obj = SelectObject(mem_dc, dib);
        let byte_len = (width as usize) * (height as usize) * 4;

        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let dst_pos = POINT { x: left, y: top };
        let src_pos = POINT { x: 0, y: 0 };
        let wnd_size = SIZE {
            cx: width,
            cy: height,
        };

        let mut currently_interactive = false;
        let mut msg = MSG::default();
        while !stop_flag.load(Ordering::Acquire) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            // Selective hover-X hit-testing: keep full click-through everywhere
            // except directly over an annotation's upper-left dismiss badge.
            let has_items = !scene.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
            let wants_mouse = if has_items {
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    let norm = Point2D::new(
                        f64::from(pt.x - left) / f64::from(width.max(1)),
                        f64::from(pt.y - top) / f64::from(height.max(1)),
                    );
                    scene
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .hit_test_dismiss(norm, DISMISS_HIT_RADIUS_NORM)
                        .is_some()
                } else {
                    false
                }
            } else {
                false
            };
            if wants_mouse != currently_interactive {
                let cur_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                let next_style = if wants_mouse {
                    cur_style & !WS_EX_TRANSPARENT.0
                } else {
                    cur_style | WS_EX_TRANSPARENT.0
                };
                SetWindowLongW(hwnd, GWL_EXSTYLE, next_style as i32);
                currently_interactive = wants_mouse;
            }

            let now_ms = now_epoch_ms();
            let animating = {
                let mut guard = scene.lock().unwrap_or_else(|e| e.into_inner());
                guard.prune_expired_ripples(now_ms);
                guard.needs_animation_tick(now_ms)
            };

            if dirty.swap(false, Ordering::AcqRel) || animating {
                let snapshot = scene.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if !bits_ptr.is_null() {
                    let pixels = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, byte_len);
                    rasterize_overlay_into(&snapshot, width as u32, height as u32, now_ms, pixels);
                    let _ = UpdateLayeredWindow(
                        hwnd,
                        screen_dc,
                        Some(&dst_pos),
                        Some(&wnd_size),
                        mem_dc,
                        Some(&src_pos),
                        COLORREF(0),
                        Some(&blend),
                        ULW_ALPHA,
                    );
                }
            }

            std::thread::sleep(Duration::from_millis(if animating { 16 } else { 32 }));
        }

        if let Some(slot) = HOVER_CTX.get() {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        let _ = RemovePropW(hwnd, NON_RUDE_HWND_PROP);
        let _ = DestroyWindow(hwnd);
    }
}
