// SPDX-License-Identifier: MIT

//! Windows click-through transparent annotation overlay.
//!
//! Backing HWND uses:
//! - `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//! - `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so DXGI capture
//!   never sees the agent's own annotations
//! - 32-bit premultiplied BGRA `CreateDIBSection` blitted via
//!   `UpdateLayeredWindow` (`ULW_ALPHA`, `AC_SRC_OVER`, `AC_SRC_ALPHA`) for
//!   per-pixel alpha translucency at 60 fps during cursor/ripple animation.

use crate::raster::rasterize_overlay_into;
use crate::scene::OverlayScene;
use crate::OverlayBackend;
use rt_core::{OverlayCommand, Point2D};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
    PeekMessageW, RegisterClassW, SetWindowDisplayAffinity, ShowWindow, TranslateMessage,
    UpdateLayeredWindow, MSG, PM_REMOVE, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, ULW_ALPHA,
    WINDOW_DISPLAY_AFFINITY, WINDOW_EX_STYLE, WNDCLASSW, WS_POPUP,
};

pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x0000_0011;
pub const DISMISS_HIT_RADIUS_NORM: f64 = 0.025;

/// Extended Win32 styles for a click-through, non-activating fullscreen overlay:
/// `WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE`.
pub const WS_EX_OVERLAY_CLICKTHROUGH: u32 =
    0x0000_0008 | 0x0000_0020 | 0x0000_0080 | 0x0008_0000 | 0x0800_0000;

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

    /// Spawns the live fullscreen click-through Win32 layered overlay thread.
    pub fn start_live_window(&self) {
        let mut slot = self.render_thread.lock().unwrap();
        if slot.is_some() {
            return;
        }
        let scene = Arc::clone(&self.scene);
        let dirty = Arc::clone(&self.dirty);
        let stop_flag = Arc::clone(&self.stop_flag);
        if let Ok(handle) = std::thread::Builder::new()
            .name("rt-overlay-win32".to_owned())
            .spawn(move || run_win32_overlay_loop(scene, dirty, stop_flag))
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
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn run_win32_overlay_loop(
    scene: Arc<Mutex<OverlayScene>>,
    dirty: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    unsafe {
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

        let width = GetSystemMetrics(SM_CXSCREEN).max(1);
        let height = GetSystemMetrics(SM_CYSCREEN).max(1);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_OVERLAY_CLICKTHROUGH),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            width,
            height,
            None,
            None,
            hinstance,
            None,
        ) else {
            return;
        };

        let _ = WindowsOverlayHost::exclude_hwnd_from_capture(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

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
        let dst_pos = POINT { x: 0, y: 0 };
        let src_pos = POINT { x: 0, y: 0 };
        let wnd_size = SIZE {
            cx: width,
            cy: height,
        };

        let mut msg = MSG::default();
        while !stop_flag.load(Ordering::Acquire) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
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

            std::thread::sleep(Duration::from_millis(if animating { 16 } else { 40 }));
        }

        SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        let _ = DestroyWindow(hwnd);
    }
}
