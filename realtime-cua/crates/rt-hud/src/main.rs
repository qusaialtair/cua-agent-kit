// SPDX-License-Identifier: MIT

pub mod pill;

#[cfg(target_os = "macos")]
fn main() {
    if let Err(error) = macos::run() {
        eprintln!("rt-hud: {error}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "windows")]
fn main() {
    if let Err(error) = windows_hud::run() {
        eprintln!("rt-hud: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn main() {
    if let Err(error) = headless::run() {
        eprintln!("rt-hud: {error}");
        std::process::exit(1);
    }
}

/// Cross-platform stdin-driven HUD loop used on headless Linux hosts.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod headless {
    use crate::pill::{HudCommand, PillState};
    use std::io::BufRead;

    pub fn run() -> anyhow::Result<()> {
        let mut pill = PillState::default();
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if let Some(cmd) = HudCommand::parse_line(&line) {
                pill.apply_command(cmd);
                if pill.quit {
                    break;
                }
            }
        }
        Ok(())
    }
}

/// Native Windows 1:1 OpenAI Skydive floating widget:
/// - True per-pixel alpha `UpdateLayeredWindow` (`WS_EX_LAYERED | WS_EX_TOPMOST |
///   WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` + `WDA_EXCLUDEFROMCAPTURE` +
///   `NonRudeHWND=1`): zero rectangular window box, 100% click-through outside
///   the floating shapes, native high-DPI 4K rasterization.
/// - Top emblem: 6-lobed translucent sky-blue scalloped cloud orb with luminous
///   pearly rim, subtle voice-reactive breathing, and the iconic rounded black
///   Skydive pointer triangle centered inside.
/// - Bottom control: compact auto-sized frosted-pearl semicircular pill
///   (`Listening` + solid black circular Stop button with white rounded square).
/// - Hover reveal: minimal frosted circular controls for typing, mic mute, and
///   opening the Open Skydive window/settings.
/// - Typing mode (`Ctrl+D` or clicking the pill): expands cleanly into a frosted
///   capsule with glowing Skydive blue focus ring, blinking caret, and send button.
/// - Floating jet-black speech/status toast pill right beneath (`live_006` style).
#[cfg(target_os = "windows")]
mod windows_hud {
    use crate::pill::{HudCommand, InputMode, PillState};
    use anyhow::Context;
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{
        COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
        GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
        AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
        DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_MEDIUM, FW_NORMAL,
        FW_SEMIBOLD, HFONT, OUT_DEFAULT_PRECIS, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, ReleaseCapture, SetFocus, TrackMouseEvent, UnregisterHotKey, MOD_CONTROL,
        TME_LEAVE, TRACKMOUSEEVENT, VK_BACK, VK_ESCAPE, VK_RETURN, VK_SPACE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, GetWindowLongW, GetWindowRect, KillTimer, LoadCursorW, PostMessageW,
        PostQuitMessage, RegisterClassW, RemovePropW, SendMessageW, SetCursor, SetForegroundWindow,
        SetPropW, SetTimer, SetWindowDisplayAffinity, SetWindowLongW, SetWindowPos, ShowWindow,
        TranslateMessage, UpdateLayeredWindow, GWL_EXSTYLE, HTCAPTION, IDC_ARROW, IDC_HAND,
        IDC_IBEAM, MSG, SM_CXSCREEN, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
        SW_SHOW, SW_SHOWNOACTIVATE, ULW_ALPHA, WINDOW_DISPLAY_AFFINITY, WINDOW_EX_STYLE,
        WM_CHAR, WM_DESTROY, WM_EXITSIZEMOVE, WM_HOTKEY, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN,
        WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x0000_0011;
    pub const WM_HUD_WAKE: u32 = 0x8001; // WM_APP + 1
    const WM_MOUSELEAVE: u32 = 0x02A3;
    const NON_RUDE_HWND_PROP: PCWSTR = w!("NonRudeHWND");
    const HOTKEY_TOGGLE_HUD: i32 = 1;
    const HOTKEY_TOGGLE_INPUT: i32 = 2;
    const TIMER_ANIM: usize = 1;

    // Logical DIP canvas dimensions (scaled dynamically by system DPI for crisp 4K).
    const CANVAS_W_DIP: f32 = 440.0;
    const CANVAS_H_DIP: f32 = 152.0;

    const HIT_NONE: i32 = 0;
    const HIT_CLOUD: i32 = 1;
    const HIT_PILL: i32 = 2;
    const HIT_STOP: i32 = 3;
    const HIT_ALLOW: i32 = 4;
    const HIT_SEND: i32 = 5;
    const HIT_TYPE_BTN: i32 = 6;
    const HIT_MIC_BTN: i32 = 7;
    const HIT_SETTINGS_BTN: i32 = 8;

    #[derive(Clone, Copy, Default)]
    struct HitBox {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        active: bool,
    }

    impl HitBox {
        fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
            Self {
                x0,
                y0,
                x1,
                y1,
                active: true,
            }
        }
        fn contains(&self, x: f32, y: f32) -> bool {
            self.active && x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
        }
    }

    #[derive(Clone, Copy, Default)]
    struct LayoutHits {
        cloud: HitBox,
        pill: HitBox,
        stop: HitBox,
        allow: HitBox,
        send: HitBox,
        type_btn: HitBox,
        mic_btn: HitBox,
        settings_btn: HitBox,
    }

    impl LayoutHits {
        fn hit_test(&self, x: f32, y: f32) -> i32 {
            if self.stop.contains(x, y) {
                return HIT_STOP;
            }
            if self.allow.contains(x, y) {
                return HIT_ALLOW;
            }
            if self.send.contains(x, y) {
                return HIT_SEND;
            }
            if self.type_btn.contains(x, y) {
                return HIT_TYPE_BTN;
            }
            if self.mic_btn.contains(x, y) {
                return HIT_MIC_BTN;
            }
            if self.settings_btn.contains(x, y) {
                return HIT_SETTINGS_BTN;
            }
            if self.pill.contains(x, y) {
                return HIT_PILL;
            }
            if self.cloud.contains(x, y) {
                return HIT_CLOUD;
            }
            HIT_NONE
        }
    }

    static WIN_PILL_STATE: OnceLock<Arc<Mutex<PillState>>> = OnceLock::new();
    static LAYOUT_HITS: OnceLock<Mutex<LayoutHits>> = OnceLock::new();
    static DPI_SCALE_X100: AtomicU32 = AtomicU32::new(100);
    static CANVAS_PX_W: AtomicI32 = AtomicI32::new(440);
    static CANVAS_PX_H: AtomicI32 = AtomicI32::new(152);
    static HOVERED_PART: AtomicI32 = AtomicI32::new(HIT_NONE);
    static IS_HOVERED: AtomicBool = AtomicBool::new(false);
    static ANIM_TICK: AtomicU32 = AtomicU32::new(0);
    static FONT_PILL: AtomicIsize = AtomicIsize::new(0);
    static FONT_TOAST: AtomicIsize = AtomicIsize::new(0);
    static FONT_SMALL: AtomicIsize = AtomicIsize::new(0);

    fn dpi_scale() -> f32 {
        (DPI_SCALE_X100.load(Ordering::Acquire) as f32 / 100.0).clamp(1.0, 2.5)
    }

    pub fn run() -> anyhow::Result<()> {
        let state = Arc::new(Mutex::new(PillState::default()));
        let _ = WIN_PILL_STATE.set(Arc::clone(&state));
        let _ = LAYOUT_HITS.set(Mutex::new(LayoutHits::default()));
        let hwnd_raw = Arc::new(AtomicIsize::new(0));

        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let dpi = GetDpiForSystem().max(96);
            let scale = (dpi as f32 / 96.0).clamp(1.0, 2.5);
            DPI_SCALE_X100.store((scale * 100.0).round() as u32, Ordering::Release);
            let px_w = (CANVAS_W_DIP * scale).round() as i32;
            let px_h = (CANVAS_H_DIP * scale).round() as i32;
            CANVAS_PX_W.store(px_w, Ordering::Release);
            CANVAS_PX_H.store(px_h, Ordering::Release);

            let hinstance = GetModuleHandleW(None).context("GetModuleHandleW failed")?;
            let class_name: Vec<u16> = "OpenSkydiveFloatingOrbWnd\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(hud_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let screen_w = GetSystemMetrics(SM_CXSCREEN).max(px_w);
            let x = (screen_w - px_w) / 2;
            let y = (8.0 * scale).round() as i32;
            let ex_style: WINDOW_EX_STYLE =
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                w!("Open Skydive"),
                WS_POPUP,
                x,
                y,
                px_w,
                px_h,
                None,
                None,
                hinstance,
                None,
            )
            .context("CreateWindowExW failed for rt-hud")?;

            let _ = SetPropW(
                hwnd,
                NON_RUDE_HWND_PROP,
                HANDLE(1 as *mut std::ffi::c_void),
            );
            // Exclude HUD from DXGI/WGC capture by default; allow opting into
            // screenshot visibility via `RT_HUD_CAPTURE_VISIBLE=1` for UI audits.
            if std::env::var_os("RT_HUD_CAPTURE_VISIBLE").is_none() {
                let _ = SetWindowDisplayAffinity(
                    hwnd,
                    WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDE_FROM_CAPTURE),
                );
            }

            let font_pill = make_font(-(13.5 * scale).round() as i32, FW_SEMIBOLD.0 as i32);
            let font_toast = make_font(-(13.5 * scale).round() as i32, FW_MEDIUM.0 as i32);
            let font_small = make_font(-(12.0 * scale).round() as i32, FW_NORMAL.0 as i32);
            FONT_PILL.store(font_pill.0 as isize, Ordering::Release);
            FONT_TOAST.store(font_toast.0 as isize, Ordering::Release);
            FONT_SMALL.store(font_small.0 as isize, Ordering::Release);

            render_layered_hud(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(hwnd, TIMER_ANIM, 33, None); // ~30 fps smooth breathing & caret

            // Global OS hotkeys: Ctrl+Space (toggle visibility), Ctrl+D (type <-> voice)
            let _ = RegisterHotKey(hwnd, HOTKEY_TOGGLE_HUD, MOD_CONTROL, u32::from(VK_SPACE.0));
            let _ = RegisterHotKey(hwnd, HOTKEY_TOGGLE_INPUT, MOD_CONTROL, 0x44);

            hwnd_raw.store(hwnd.0 as isize, Ordering::Release);

            let reader_state = Arc::clone(&state);
            let reader_hwnd = Arc::clone(&hwnd_raw);
            std::thread::Builder::new()
                .name("rt-hud-stdin".to_owned())
                .spawn(move || read_stdin(reader_state, reader_hwnd))
                .context("failed to start rt-hud stdin reader")?;

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let _ = KillTimer(hwnd, TIMER_ANIM);
            let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE_HUD);
            let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE_INPUT);
            let _ = RemovePropW(hwnd, NON_RUDE_HWND_PROP);
            let _ = DestroyWindow(hwnd);
            for h in [font_pill, font_toast, font_small] {
                if !h.is_invalid() {
                    let _ = DeleteObject(h);
                }
            }
        }
        Ok(())
    }

    unsafe fn make_font(height: i32, weight: i32) -> HFONT {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            w!("Segoe UI"),
        )
    }

    fn emit_line(line: &str) {
        println!("{line}");
        let _ = std::io::stdout().flush();
    }

    unsafe fn enter_typing_mode(hwnd: HWND) {
        let cur = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongW(hwnd, GWL_EXSTYLE, (cur & !WS_EX_NOACTIVATE.0) as i32);
        if let Some(state) = WIN_PILL_STATE.get() {
            let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
            pill.input_mode = InputMode::Text;
            pill.text_field_focused = true;
            pill.visible = true;
        }
        emit_line("editing begin");
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(hwnd);
        render_layered_hud(hwnd);
    }

    unsafe fn exit_typing_mode(hwnd: HWND, clear_draft: bool) {
        let was_editing = WIN_PILL_STATE
            .get()
            .map(|s| {
                let mut pill = s.lock().unwrap_or_else(|e| e.into_inner());
                let prev = pill.text_field_focused || pill.input_mode == InputMode::Text;
                pill.input_mode = InputMode::Voice;
                pill.text_field_focused = false;
                if clear_draft {
                    pill.draft_text.clear();
                }
                prev
            })
            .unwrap_or(false);
        let cur = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongW(hwnd, GWL_EXSTYLE, (cur | WS_EX_NOACTIVATE.0) as i32);
        if was_editing {
            emit_line("editing end");
        }
        render_layered_hud(hwnd);
    }

    unsafe fn submit_draft_and_exit(hwnd: HWND) {
        let submitted = WIN_PILL_STATE
            .get()
            .and_then(|s| {
                let mut pill = s.lock().unwrap_or_else(|e| e.into_inner());
                let text = pill
                    .draft_text
                    .trim()
                    .replace(['\n', '\r', '\t'], " ");
                pill.draft_text.clear();
                if text.is_empty() {
                    None
                } else {
                    pill.toast_text = Some(text.clone());
                    pill.toast_remaining_ms = 2_400;
                    Some(text)
                }
            });
        if let Some(text) = submitted {
            emit_line(&format!("steer {text}"));
        }
        exit_typing_mode(hwnd, true);
    }

    fn read_stdin(state: Arc<Mutex<PillState>>, hwnd_raw: Arc<AtomicIsize>) {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if let Some(cmd) = HudCommand::parse_line(&line) {
                let should_quit = {
                    let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                    pill.apply_command(cmd);
                    pill.quit
                };
                wake_hwnd(&hwnd_raw);
                if should_quit {
                    break;
                }
            }
        }
        state.lock().unwrap_or_else(|e| e.into_inner()).quit = true;
        wake_hwnd(&hwnd_raw);
    }

    fn wake_hwnd(hwnd_raw: &AtomicIsize) {
        let raw = hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(raw as *mut std::ffi::c_void),
                    WM_HUD_WAKE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    // --- Premultiplied BGRA Porter-Duff & Signed-Distance-Field Renderer ---

    #[inline]
    fn blend_premul(buf: &mut [u8], w: i32, h: i32, x: i32, y: i32, rgb: [f32; 3], alpha: f32) {
        if x < 0 || y < 0 || x >= w || y >= h || alpha <= 0.001 {
            return;
        }
        let sa = alpha.clamp(0.0, 1.0);
        let idx = ((y * w + x) * 4) as usize;
        let inv = 1.0 - sa;
        let db = buf[idx] as f32;
        let dg = buf[idx + 1] as f32;
        let dr = buf[idx + 2] as f32;
        let da = buf[idx + 3] as f32 / 255.0;

        buf[idx] = (rgb[2] * sa + db * inv).clamp(0.0, 255.0).round() as u8;
        buf[idx + 1] = (rgb[1] * sa + dg * inv).clamp(0.0, 255.0).round() as u8;
        buf[idx + 2] = (rgb[0] * sa + dr * inv).clamp(0.0, 255.0).round() as u8;
        buf[idx + 3] = ((sa + da * inv) * 255.0).clamp(0.0, 255.0).round() as u8;
    }

    #[inline]
    fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
        let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    }

    #[inline]
    fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
        let t = t.clamp(0.0, 1.0);
        [
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
        ]
    }

    #[inline]
    fn smin(a: f32, b: f32, k: f32) -> f32 {
        let h = (k - (a - b).abs()).max(0.0) / k.max(0.0001);
        a.min(b) - h * h * k * 0.25
    }

    #[inline]
    fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
        let qx = (px - cx).abs() - (hx - r);
        let qy = (py - cy).abs() - (hy - r);
        qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
    }

    #[inline]
    fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
        let pax = px - ax;
        let pay = py - ay;
        let bax = bx - ax;
        let bay = by - ay;
        let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay).max(1e-6)).clamp(0.0, 1.0);
        (pax - bax * h).hypot(pay - bay * h)
    }

    #[inline]
    fn sd_triangle(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> f32 {
        let e0x = bx - ax;
        let e0y = by - ay;
        let e1x = cx - bx;
        let e1y = cy - by;
        let e2x = ax - cx;
        let e2y = ay - cy;

        let v0x = px - ax;
        let v0y = py - ay;
        let v1x = px - bx;
        let v1y = py - by;
        let v2x = px - cx;
        let v2y = py - cy;

        let t0 = ((v0x * e0x + v0y * e0y) / (e0x * e0x + e0y * e0y).max(1e-6)).clamp(0.0, 1.0);
        let t1 = ((v1x * e1x + v1y * e1y) / (e1x * e1x + e1y * e1y).max(1e-6)).clamp(0.0, 1.0);
        let t2 = ((v2x * e2x + v2y * e2y) / (e2x * e2x + e2y * e2y).max(1e-6)).clamp(0.0, 1.0);

        let pq0x = v0x - e0x * t0;
        let pq0y = v0y - e0y * t0;
        let pq1x = v1x - e1x * t1;
        let pq1y = v1y - e1y * t1;
        let pq2x = v2x - e2x * t2;
        let pq2y = v2y - e2y * t2;

        let s = (e0x * e2y - e0y * e2x).signum();
        let d0 = pq0x * pq0x + pq0y * pq0y;
        let d1 = pq1x * pq1x + pq1y * pq1y;
        let d2 = pq2x * pq2x + pq2y * pq2y;

        let s0 = s * (v0x * e0y - v0y * e0x);
        let s1 = s * (v1x * e1y - v1y * e1x);
        let s2 = s * (v2x * e2y - v2y * e2x);

        let d = d0.min(d1).min(d2).sqrt();
        let inside = s0.min(s1).min(s2);
        if inside > 0.0 {
            -d
        } else {
            d
        }
    }

    /// Official OpenAI Skydive 6-lobed organic sky-blue cloud orb SDF with
    /// soft voice-reactive breathing and pearly frosted glass lighting, plus
    /// the signature plump rounded black triangular pointer inside.
    fn draw_skydive_cloud_orb(
        buf: &mut [u8],
        w: i32,
        h: i32,
        cx: f32,
        cy: f32,
        scale: f32,
        phase: f32,
        mic_level: f32,
        working: bool,
        muted: bool,
    ) {
        let breath = 1.0
            + (phase * 1.4).sin() * 0.018
            + mic_level.clamp(0.0, 1.0) * 0.085
            + if working { (phase * 3.8).sin() * 0.028 } else { 0.0 };
        let r = 23.0 * scale * breath;
        let orbit = 0.55 * r;
        let lobe_r = 0.48 * r;
        let blend_k = 0.095 * r;
        let rot = -0.26 + if working { phase * 0.55 } else { (phase * 0.45).sin() * 0.05 };

        let mut lobes = [(0.0f32, 0.0f32, 0.0f32); 6];
        for (i, slot) in lobes.iter_mut().enumerate() {
            let a = rot + (i as f32) * (std::f32::consts::TAU / 6.0);
            let wobble = 1.0 + (phase * 2.1 + i as f32 * 1.3).sin() * (0.025 + mic_level * 0.045);
            *slot = (cx + orbit * wobble * a.cos(), cy + orbit * wobble * a.sin(), lobe_r);
        }

        let cloud_sdf = |px: f32, py: f32| -> f32 {
            let mut d = (px - cx).hypot(py - cy) - (0.58 * r);
            for &(lx, ly, lr) in &lobes {
                let dl = (px - lx).hypot(py - ly) - lr;
                d = smin(d, dl, blend_k);
            }
            d
        };

        // Plump rounded Skydive dart pointer vertices (matching live_056 / k_009)
        let ps = r * 0.36;
        let p0 = (cx - 0.68 * ps, cy - 0.72 * ps); // top-left rounded tip
        let p1 = (cx + 0.94 * ps, cy - 0.14 * ps); // upper-right wing
        let p2 = (cx - 0.08 * ps, cy + 0.98 * ps); // lower-left wing
        let p3 = (cx + 0.14 * ps, cy + 0.18 * ps); // gentle back notch
        let ptr_round = 0.30 * ps;

        let pad = (r * 1.65).ceil() as i32;
        let x0 = (cx as i32 - pad).max(0);
        let x1 = (cx as i32 + pad).min(w - 1);
        let y0 = (cy as i32 - pad).max(0);
        let y1 = (cy as i32 + pad).min(h - 1);

        let shadow_dy = 3.2 * scale;
        let shadow_blur = 8.0 * scale;

        for y in y0..=y1 {
            for x in x0..=x1 {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;

                // 1) Soft floating drop shadow beneath the cloud
                let ds = cloud_sdf(px, py - shadow_dy);
                if ds > -2.0 && ds < shadow_blur * 1.7 {
                    let sh = ((-ds.max(0.0) / (shadow_blur * 0.52)).exp()) * 0.24;
                    if sh > 0.004 {
                        blend_premul(buf, w, h, x, y, [14.0, 32.0, 68.0], sh);
                    }
                }

                // 2) Translucent 6-lobed sky-blue cloud body + luminous pearly rim
                let d = cloud_sdf(px, py);
                if d < 1.2 {
                    let cov = smoothstep(0.95, -0.75, d);
                    let nx = (px - cx) / r;
                    let ny = (py - cy) / r;
                    let diag = ((nx * 0.65 + ny * 0.75) * 0.5 + 0.5).clamp(0.0, 1.0);
                    let radial = (nx * nx + ny * ny).sqrt().clamp(0.0, 1.2);

                    let (c_hi, c_mid, c_deep) = if muted {
                        ([176.0, 204.0, 224.0], [110.0, 152.0, 196.0], [72.0, 108.0, 154.0])
                    } else {
                        ([132.0, 224.0, 255.0], [50.0, 174.0, 252.0], [20.0, 110.0, 238.0])
                    };

                    let mut col = if diag < 0.5 {
                        lerp3(c_hi, c_mid, diag * 2.0)
                    } else {
                        lerp3(c_mid, c_deep, (diag - 0.5) * 2.0)
                    };

                    // Luminous misty aqua center lift
                    let center_glow = (1.0 - (radial / 0.85)).clamp(0.0, 1.0);
                    col = lerp3(col, [118.0, 212.0, 255.0], center_glow * 0.24);

                    // Signature bright pearly-white frosted rim along the 6 scallops (k_009 / k_038)
                    let rim = smoothstep(-6.2 * scale, -0.4 * scale, d);
                    let top_spec = ((-nx * 0.55 - ny * 0.85) * 0.5 + 0.55).clamp(0.35, 1.0);
                    let rim_col = lerp3([216.0, 242.0, 255.0], [250.0, 253.0, 255.0], top_spec);
                    col = lerp3(col, rim_col, rim * (0.58 + 0.34 * top_spec));

                    // Crisp subtle outer glass edge highlight
                    let edge_line = (1.0 - (d + 0.55).abs() / (1.05 * scale).max(0.9)).clamp(0.0, 1.0);
                    col = lerp3(col, [255.0, 255.0, 255.0], edge_line * 0.45);

                    let body_alpha = cov * (0.93 - rim * 0.06);
                    blend_premul(buf, w, h, x, y, col, body_alpha);

                    // 3) Iconic rounded black Skydive pointer centered inside the cloud
                    let dt1 = sd_triangle(px, py, p0.0, p0.1, p1.0, p1.1, p3.0, p3.1);
                    let dt2 = sd_triangle(px, py, p0.0, p0.1, p3.0, p3.1, p2.0, p2.1);
                    let dp = dt1.min(dt2) - ptr_round;
                    if dp < 1.0 {
                        let pcov = smoothstep(0.75, -0.65, dp);
                        blend_premul(buf, w, h, x, y, [14.0, 18.0, 26.0], pcov * 0.94);
                    }
                }
            }
        }
    }

    fn draw_pill_surface(
        buf: &mut [u8],
        w: i32,
        h: i32,
        cx: f32,
        cy: f32,
        pw: f32,
        ph: f32,
        scale: f32,
        top_rgb: [f32; 3],
        bot_rgb: [f32; 3],
        fill_alpha: f32,
        border_rgb: [f32; 3],
        border_alpha: f32,
        glow_rgb: Option<([f32; 3], f32)>,
        shadow_alpha: f32,
    ) {
        let hx = pw * 0.5;
        let hy = ph * 0.5;
        let r = hy;
        let pad = (14.0 * scale).ceil() as i32;
        let x0 = ((cx - hx) as i32 - pad).max(0);
        let x1 = ((cx + hx) as i32 + pad).min(w - 1);
        let y0 = ((cy - hy) as i32 - pad).max(0);
        let y1 = ((cy + hy) as i32 + pad).min(h - 1);
        let shadow_dy = 3.6 * scale;
        let shadow_blur = 9.0 * scale;

        for y in y0..=y1 {
            let v_t = ((y as f32 + 0.5 - (cy - hy)) / ph.max(1.0)).clamp(0.0, 1.0);
            let fill_rgb = lerp3(top_rgb, bot_rgb, v_t);
            for x in x0..=x1 {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;

                // Soft multi-radius ambient shadow
                let ds = sd_rounded_box(px, py - shadow_dy, cx, cy, hx, hy, r);
                if ds > -1.0 && ds < shadow_blur * 1.8 {
                    let sh = (-ds.max(0.0) / (shadow_blur * 0.45)).exp() * shadow_alpha;
                    if sh > 0.003 {
                        blend_premul(buf, w, h, x, y, [8.0, 12.0, 22.0], sh);
                    }
                }

                let d = sd_rounded_box(px, py, cx, cy, hx, hy, r);

                // Optional crisp focus halo (typing pill blue glow matching k_007)
                if let Some((g_rgb, g_alpha)) = glow_rgb {
                    if d > -1.0 && d < 6.0 * scale {
                        let g = (-d.max(0.0) / (2.4 * scale)).exp() * g_alpha;
                        if g > 0.004 {
                            blend_premul(buf, w, h, x, y, g_rgb, g);
                        }
                    }
                }

                if d < 1.2 {
                    let cov = smoothstep(0.85, -0.65, d);
                    blend_premul(buf, w, h, x, y, fill_rgb, cov * fill_alpha);

                    // Crisp border rim
                    let rim = (1.0 - (d + 0.55 * scale).abs() / (0.95 * scale).max(0.85)).clamp(0.0, 1.0);
                    if rim > 0.01 {
                        blend_premul(buf, w, h, x, y, border_rgb, rim * border_alpha);
                    }
                }
            }
        }
    }

    fn draw_circle_aa(
        buf: &mut [u8],
        w: i32,
        h: i32,
        cx: f32,
        cy: f32,
        radius: f32,
        rgb: [f32; 3],
        alpha: f32,
    ) {
        let pad = radius.ceil() as i32 + 2;
        let x0 = (cx as i32 - pad).max(0);
        let x1 = (cx as i32 + pad).min(w - 1);
        let y0 = (cy as i32 - pad).max(0);
        let y1 = (cy as i32 + pad).min(h - 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) - radius;
                if d < 1.0 {
                    let cov = smoothstep(0.75, -0.65, d);
                    blend_premul(buf, w, h, x, y, rgb, cov * alpha);
                }
            }
        }
    }

    fn draw_rounded_box_aa(
        buf: &mut [u8],
        w: i32,
        h: i32,
        cx: f32,
        cy: f32,
        bw: f32,
        bh: f32,
        r: f32,
        rgb: [f32; 3],
        alpha: f32,
    ) {
        let hx = bw * 0.5;
        let hy = bh * 0.5;
        let x0 = (cx - hx - 2.0).floor().max(0.0) as i32;
        let x1 = (cx + hx + 2.0).ceil().min((w - 1) as f32) as i32;
        let y0 = (cy - hy - 2.0).floor().max(0.0) as i32;
        let y1 = (cy + hy + 2.0).ceil().min((h - 1) as f32) as i32;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let d = sd_rounded_box(x as f32 + 0.5, y as f32 + 0.5, cx, cy, hx, hy, r);
                if d < 1.0 {
                    let cov = smoothstep(0.75, -0.65, d);
                    blend_premul(buf, w, h, x, y, rgb, cov * alpha);
                }
            }
        }
    }

    fn draw_line_aa(
        buf: &mut [u8],
        w: i32,
        h: i32,
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        thickness: f32,
        rgb: [f32; 3],
        alpha: f32,
    ) {
        let r = thickness * 0.5;
        let x0 = (ax.min(bx) - r - 2.0).floor().max(0.0) as i32;
        let x1 = (ax.max(bx) + r + 2.0).ceil().min((w - 1) as f32) as i32;
        let y0 = (ay.min(by) - r - 2.0).floor().max(0.0) as i32;
        let y1 = (ay.max(by) + r + 2.0).ceil().min((h - 1) as f32) as i32;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let d = sd_segment(x as f32 + 0.5, y as f32 + 0.5, ax, ay, bx, by) - r;
                if d < 1.0 {
                    let cov = smoothstep(0.75, -0.65, d);
                    blend_premul(buf, w, h, x, y, rgb, cov * alpha);
                }
            }
        }
    }

    /// Draws the official OpenAI Skydive solid-black circular Stop button
    /// with a tiny crisp pure-white rounded square centered inside (k_009).
    fn draw_stop_circle(
        buf: &mut [u8],
        w: i32,
        h: i32,
        cx: f32,
        cy: f32,
        scale: f32,
        hovered: bool,
    ) {
        let bg = if hovered { [44.0, 48.0, 58.0] } else { [17.0, 19.0, 24.0] };
        draw_circle_aa(buf, w, h, cx, cy, 10.2 * scale, bg, 1.0);
        draw_rounded_box_aa(
            buf,
            w,
            h,
            cx,
            cy,
            6.8 * scale,
            6.8 * scale,
            1.6 * scale,
            [255.0, 255.0, 255.0],
            0.98,
        );
    }

    /// Minimalist circular hover icon button (keyboard / mic / settings).
    fn draw_hover_circle_icon(
        buf: &mut [u8],
        w: i32,
        h: i32,
        cx: f32,
        cy: f32,
        scale: f32,
        hovered: bool,
        kind: i32,
        muted: bool,
    ) {
        let r = 13.5 * scale;
        draw_pill_surface(
            buf,
            w,
            h,
            cx,
            cy,
            r * 2.0,
            r * 2.0,
            scale,
            if hovered { [255.0, 255.0, 255.0] } else { [248.0, 250.0, 253.0] },
            if hovered { [242.0, 246.0, 252.0] } else { [234.0, 238.0, 245.0] },
            0.92,
            [15.0, 23.0, 42.0],
            0.14,
            None,
            0.18,
        );
        let ink = [28.0, 32.0, 42.0];
        let stroke = 1.55 * scale;
        match kind {
            HIT_TYPE_BTN => {
                // Minimalist keyboard icon
                let kw = 11.5 * scale;
                let kh = 8.0 * scale;
                draw_line_aa(buf, w, h, cx - kw * 0.5, cy - kh * 0.5, cx + kw * 0.5, cy - kh * 0.5, stroke, ink, 0.88);
                draw_line_aa(buf, w, h, cx - kw * 0.5, cy + kh * 0.5, cx + kw * 0.5, cy + kh * 0.5, stroke, ink, 0.88);
                draw_line_aa(buf, w, h, cx - kw * 0.5, cy - kh * 0.5, cx - kw * 0.5, cy + kh * 0.5, stroke, ink, 0.88);
                draw_line_aa(buf, w, h, cx + kw * 0.5, cy - kh * 0.5, cx + kw * 0.5, cy + kh * 0.5, stroke, ink, 0.88);
                draw_line_aa(buf, w, h, cx - 2.6 * scale, cy + 1.5 * scale, cx + 2.6 * scale, cy + 1.5 * scale, stroke, ink, 0.88);
                for dx in [-3.0f32, 0.0, 3.0] {
                    draw_circle_aa(buf, w, h, cx + dx * scale, cy - 1.4 * scale, 0.9 * scale, ink, 0.88);
                }
            }
            HIT_MIC_BTN => {
                // Minimalist microphone icon (with diagonal slash when muted)
                let col = if muted { [190.0, 62.0, 62.0] } else { ink };
                draw_rounded_box_aa(buf, w, h, cx, cy - 1.8 * scale, 4.4 * scale, 7.2 * scale, 2.2 * scale, col, 0.92);
                draw_line_aa(buf, w, h, cx - 4.2 * scale, cy + 0.4 * scale, cx - 4.2 * scale, cy + 2.4 * scale, stroke, col, 0.88);
                draw_line_aa(buf, w, h, cx + 4.2 * scale, cy + 0.4 * scale, cx + 4.2 * scale, cy + 2.4 * scale, stroke, col, 0.88);
                draw_line_aa(buf, w, h, cx - 4.0 * scale, cy + 2.6 * scale, cx + 4.0 * scale, cy + 2.6 * scale, stroke, col, 0.88);
                draw_line_aa(buf, w, h, cx, cy + 2.6 * scale, cx, cy + 5.2 * scale, stroke, col, 0.88);
                if muted {
                    draw_line_aa(buf, w, h, cx - 5.5 * scale, cy - 5.5 * scale, cx + 5.5 * scale, cy + 5.5 * scale, 1.8 * scale, [220.0, 56.0, 56.0], 0.95);
                }
            }
            HIT_SETTINGS_BTN => {
                // Clean 3 horizontal dots
                for dx in [-4.0f32, 0.0, 4.0] {
                    draw_circle_aa(buf, w, h, cx + dx * scale, cy, 1.35 * scale, ink, 0.86);
                }
            }
            _ => {}
        }
    }

    /// Measures exact rendered width in pixels for `text` using `font`.
    unsafe fn measure_text_px(font: HFONT, text: &str) -> i32 {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(screen_dc);
        let old = SelectObject(mem_dc, font);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE::default();
        if !wide.is_empty() {
            let _ = GetTextExtentPoint32W(mem_dc, &wide, &mut sz);
        }
        SelectObject(mem_dc, old);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        sz.cx
    }

    /// Renders crisp anti-aliased Segoe UI text with TRUE per-pixel alpha onto
    /// our premultiplied BGRA layered buffer by extracting grayscale glyph
    /// coverage from a scratch black-background DIB (eliminates GDI's alpha=0 bug).
    unsafe fn draw_text_aa_premul(
        dst: &mut [u8],
        w: i32,
        h: i32,
        font: HFONT,
        text: &str,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        rgb: [f32; 3],
        alpha: f32,
        center: bool,
    ) {
        if text.is_empty() || x1 <= x0 || y1 <= y0 || alpha <= 0.005 {
            return;
        }
        let bw = (x1 - x0).clamp(1, w);
        let bh = (y1 - y0).clamp(1, h);
        let screen_dc = GetDC(None);
        let scratch_dc = CreateCompatibleDC(screen_dc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bw,
                biHeight: -bh,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(scratch_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(scratch_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(dib);
            let _ = DeleteDC(scratch_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        }
        let old_bmp = SelectObject(scratch_dc, dib);
        let old_font = SelectObject(scratch_dc, font);
        let scratch = std::slice::from_raw_parts_mut(bits as *mut u8, (bw * bh * 4) as usize);
        scratch.fill(0);

        SetBkMode(scratch_dc, TRANSPARENT);
        SetTextColor(scratch_dc, COLORREF(0x00FF_FFFF));
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: bw,
            bottom: bh,
        };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let flags = if center {
            windows::Win32::Graphics::Gdi::DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX
        } else {
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX
        };
        DrawTextW(scratch_dc, &mut wide, &mut rc, flags);

        for sy in 0..bh {
            let dy = y0 + sy;
            if dy < 0 || dy >= h {
                continue;
            }
            for sx in 0..bw {
                let dx = x0 + sx;
                if dx < 0 || dx >= w {
                    continue;
                }
                let si = ((sy * bw + sx) * 4) as usize;
                // Grayscale AA coverage from luminance
                let mask = scratch[si + 2].max(scratch[si + 1]).max(scratch[si]);
                if mask > 0 {
                    let cov = (mask as f32 / 255.0) * alpha;
                    blend_premul(dst, w, h, dx, dy, rgb, cov);
                }
            }
        }

        SelectObject(scratch_dc, old_font);
        SelectObject(scratch_dc, old_bmp);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(scratch_dc);
        let _ = ReleaseDC(None, screen_dc);
    }

    unsafe fn render_layered_hud(hwnd: HWND) {
        let state_snap = WIN_PILL_STATE
            .get()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default();
        let scale = dpi_scale();
        let w = CANVAS_PX_W.load(Ordering::Acquire).max(1);
        let h = CANVAS_PX_H.load(Ordering::Acquire).max(1);
        let tick = ANIM_TICK.load(Ordering::Acquire);
        let phase = (tick as f32) * 0.033;
        let hovered_part = HOVERED_PART.load(Ordering::Acquire);
        let is_hovered = IS_HOVERED.load(Ordering::Acquire);

        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(dib);
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        }
        let old_bmp = SelectObject(mem_dc, dib);
        let buf = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        buf.fill(0);

        let font_pill = HFONT(FONT_PILL.load(Ordering::Acquire) as *mut std::ffi::c_void);
        let font_toast = HFONT(FONT_TOAST.load(Ordering::Acquire) as *mut std::ffi::c_void);
        let font_small = HFONT(FONT_SMALL.load(Ordering::Acquire) as *mut std::ffi::c_void);

        let cx = w as f32 * 0.5;
        let cloud_cy = 34.0 * scale;
        let pill_cy = 75.5 * scale;
        let typing = state_snap.text_field_focused || state_snap.input_mode == InputMode::Text;
        let has_confirm = state_snap.confirm_banner.is_some();
        let working = state_snap.status_label != "Listening"
            && state_snap.status_label != "Ready"
            && state_snap.status_label != "Stopped";

        let mut hits = LayoutHits::default();
        hits.cloud = HitBox::new(
            cx - 30.0 * scale,
            cloud_cy - 30.0 * scale,
            cx + 30.0 * scale,
            cloud_cy + 24.0 * scale,
        );

        // --- LAYER 1: Frosted-pearl semicircular pill (drawn first so the bottom
        // edge of the 6-lobed sky-blue cloud orb softly overlaps its top rim,
        // matching k_009.jpg & crop_pill_006.png 1:1!) ---
        if typing {
            let pw = 356.0 * scale;
            let ph = 38.0 * scale;
            let pcy = 79.0 * scale;
            hits.pill = HitBox::new(cx - pw * 0.5, pcy - ph * 0.5, cx + pw * 0.5, pcy + ph * 0.5);

            draw_pill_surface(
                buf,
                w,
                h,
                cx,
                pcy,
                pw,
                ph,
                scale,
                [252.0, 253.0, 255.0],
                [241.0, 245.0, 252.0],
                0.96,
                [59.0, 130.0, 246.0],
                0.95,
                Some(([59.0, 130.0, 246.0], 0.34)),
                0.24,
            );

            let stop_cx = cx + pw * 0.5 - 19.0 * scale;
            draw_stop_circle(buf, w, h, stop_cx, pcy, scale, hovered_part == HIT_STOP);
            hits.stop = HitBox::new(
                stop_cx - 12.0 * scale,
                pcy - 12.0 * scale,
                stop_cx + 12.0 * scale,
                pcy + 12.0 * scale,
            );

            let send_cx = stop_cx - 26.0 * scale;
            let has_text = !state_snap.draft_text.trim().is_empty();
            let send_bg = if has_text {
                if hovered_part == HIT_SEND {
                    [20.0, 98.0, 224.0]
                } else {
                    [29.0, 116.0, 245.0]
                }
            } else {
                [226.0, 232.0, 240.0]
            };
            draw_circle_aa(buf, w, h, send_cx, pcy, 10.2 * scale, send_bg, 1.0);
            // Crisp upward arrow icon inside Send circle
            let a_col = if has_text { [255.0, 255.0, 255.0] } else { [100.0, 110.0, 128.0] };
            draw_line_aa(buf, w, h, send_cx, pcy + 4.0 * scale, send_cx, pcy - 3.8 * scale, 1.8 * scale, a_col, 0.98);
            draw_line_aa(buf, w, h, send_cx - 3.4 * scale, pcy - 0.6 * scale, send_cx, pcy - 4.0 * scale, 1.8 * scale, a_col, 0.98);
            draw_line_aa(buf, w, h, send_cx + 3.4 * scale, pcy - 0.6 * scale, send_cx, pcy - 4.0 * scale, 1.8 * scale, a_col, 0.98);
            hits.send = HitBox::new(
                send_cx - 12.0 * scale,
                pcy - 12.0 * scale,
                send_cx + 12.0 * scale,
                pcy + 12.0 * scale,
            );

            let text_x0 = (cx - pw * 0.5 + 18.0 * scale).round() as i32;
            let text_x1 = (send_cx - 16.0 * scale).round() as i32;
            let text_y0 = (pcy - ph * 0.5).round() as i32;
            let text_y1 = (pcy + ph * 0.5).round() as i32;

            if state_snap.draft_text.is_empty() {
                draw_text_aa_premul(
                    buf,
                    w,
                    h,
                    font_toast,
                    "Ask Skydive anything...",
                    text_x0,
                    text_y0,
                    text_x1,
                    text_y1,
                    [116.0, 126.0, 144.0],
                    0.95,
                    false,
                );
            } else {
                draw_text_aa_premul(
                    buf,
                    w,
                    h,
                    font_toast,
                    &state_snap.draft_text,
                    text_x0,
                    text_y0,
                    text_x1,
                    text_y1,
                    [17.0, 19.0, 24.0],
                    1.0,
                    false,
                );
            }
            // Smooth blinking blue caret
            if (tick / 16) % 2 == 0 {
                let tw = if state_snap.draft_text.is_empty() {
                    0
                } else {
                    measure_text_px(font_toast, &state_snap.draft_text)
                };
                let caret_x = (text_x0 + tw + (2.0 * scale).round() as i32).min(text_x1 - 2) as f32;
                draw_line_aa(
                    buf,
                    w,
                    h,
                    caret_x,
                    pcy - 8.5 * scale,
                    caret_x,
                    pcy + 8.5 * scale,
                    1.7 * scale,
                    [29.0, 116.0, 245.0],
                    0.95,
                );
            }
        } else if let Some(banner) = &state_snap.confirm_banner {
            let secs = (banner.remaining_ms as f64 / 1000.0).ceil() as u64;
            let label = format!("{} ({}s)", banner.reason, secs);
            let pw = 344.0 * scale;
            let ph = 35.0 * scale;
            hits.pill = HitBox::new(cx - pw * 0.5, pill_cy - ph * 0.5, cx + pw * 0.5, pill_cy + ph * 0.5);

            draw_pill_surface(
                buf,
                w,
                h,
                cx,
                pill_cy,
                pw,
                ph,
                scale,
                [255.0, 251.0, 242.0],
                [252.0, 243.0, 224.0],
                0.96,
                [245.0, 158.0, 11.0],
                0.92,
                Some(([245.0, 158.0, 11.0], 0.25)),
                0.24,
            );

            let stop_cx = cx + pw * 0.5 - 17.5 * scale;
            draw_stop_circle(buf, w, h, stop_cx, pill_cy, scale, hovered_part == HIT_STOP);
            hits.stop = HitBox::new(
                stop_cx - 12.0 * scale,
                pill_cy - 12.0 * scale,
                stop_cx + 12.0 * scale,
                pill_cy + 12.0 * scale,
            );

            let allow_w = 54.0 * scale;
            let allow_h = 22.0 * scale;
            let allow_cx = stop_cx - 14.0 * scale - allow_w * 0.5;
            let allow_bg = if hovered_part == HIT_ALLOW {
                [20.0, 98.0, 224.0]
            } else {
                [29.0, 116.0, 245.0]
            };
            draw_rounded_box_aa(buf, w, h, allow_cx, pill_cy, allow_w, allow_h, allow_h * 0.5, allow_bg, 1.0);
            draw_text_aa_premul(
                buf,
                w,
                h,
                font_small,
                "Allow",
                (allow_cx - allow_w * 0.5).round() as i32,
                (pill_cy - allow_h * 0.5).round() as i32,
                (allow_cx + allow_w * 0.5).round() as i32,
                (pill_cy + allow_h * 0.5).round() as i32,
                [255.0, 255.0, 255.0],
                1.0,
                true,
            );
            hits.allow = HitBox::new(
                allow_cx - allow_w * 0.5,
                pill_cy - allow_h * 0.5,
                allow_cx + allow_w * 0.5,
                pill_cy + allow_h * 0.5,
            );

            draw_text_aa_premul(
                buf,
                w,
                h,
                font_pill,
                &label,
                (cx - pw * 0.5 + 15.0 * scale).round() as i32,
                (pill_cy - ph * 0.5).round() as i32,
                (allow_cx - allow_w * 0.5 - 8.0 * scale).round() as i32,
                (pill_cy + ph * 0.5).round() as i32,
                [24.0, 24.0, 30.0],
                1.0,
                false,
            );
        } else {
            // --- EXACT 1:1 COMPACT OFFICIAL OPENAI SKYDIVE PILL (k_009 / crop_pill_006) ---
            let raw_label = if state_snap.mic_muted && state_snap.status_label == "Listening" {
                "Muted"
            } else {
                state_snap.status_label.as_str()
            };
            let display_label: String = raw_label.chars().take(28).collect();
            let measured_w = measure_text_px(font_pill, &display_label) as f32;
            let ph = 31.0 * scale;
            let pw = (measured_w + 50.0 * scale).clamp(112.0 * scale, 266.0 * scale);
            hits.pill = HitBox::new(cx - pw * 0.5, pill_cy - ph * 0.5, cx + pw * 0.5, pill_cy + ph * 0.5);

            draw_pill_surface(
                buf,
                w,
                h,
                cx,
                pill_cy,
                pw,
                ph,
                scale,
                [251.0, 252.0, 255.0],
                [235.0, 239.0, 246.0],
                0.92,
                [15.0, 23.0, 42.0],
                0.14,
                None,
                0.24,
            );

            // Crisp dark charcoal label (left-aligned inside frosted pill)
            let stop_cx = cx + pw * 0.5 - 16.0 * scale;
            draw_text_aa_premul(
                buf,
                w,
                h,
                font_pill,
                &display_label,
                (cx - pw * 0.5 + 15.0 * scale).round() as i32,
                (pill_cy - ph * 0.5).round() as i32,
                (stop_cx - 12.0 * scale).round() as i32,
                (pill_cy + ph * 0.5).round() as i32,
                [20.0, 23.0, 31.0],
                0.96,
                false,
            );

            // Exact solid black Stop circle with crisp white rounded square inside
            draw_stop_circle(buf, w, h, stop_cx, pill_cy, scale, hovered_part == HIT_STOP);
            hits.stop = HitBox::new(
                stop_cx - 11.5 * scale,
                pill_cy - 11.5 * scale,
                stop_cx + 11.5 * scale,
                pill_cy + 11.5 * scale,
            );

            // Hover-only minimal frosted circular controls (0 clutter at rest!)
            if is_hovered {
                let type_cx = cx - pw * 0.5 - 20.5 * scale;
                draw_hover_circle_icon(
                    buf,
                    w,
                    h,
                    type_cx,
                    pill_cy,
                    scale,
                    hovered_part == HIT_TYPE_BTN,
                    HIT_TYPE_BTN,
                    false,
                );
                hits.type_btn = HitBox::new(
                    type_cx - 14.0 * scale,
                    pill_cy - 14.0 * scale,
                    type_cx + 14.0 * scale,
                    pill_cy + 14.0 * scale,
                );

                let mic_cx = cx + pw * 0.5 + 20.5 * scale;
                draw_hover_circle_icon(
                    buf,
                    w,
                    h,
                    mic_cx,
                    pill_cy,
                    scale,
                    hovered_part == HIT_MIC_BTN,
                    HIT_MIC_BTN,
                    state_snap.mic_muted,
                );
                hits.mic_btn = HitBox::new(
                    mic_cx - 14.0 * scale,
                    pill_cy - 14.0 * scale,
                    mic_cx + 14.0 * scale,
                    pill_cy + 14.0 * scale,
                );

                let set_cx = mic_cx + 33.0 * scale;
                draw_hover_circle_icon(
                    buf,
                    w,
                    h,
                    set_cx,
                    pill_cy,
                    scale,
                    hovered_part == HIT_SETTINGS_BTN,
                    HIT_SETTINGS_BTN,
                    false,
                );
                hits.settings_btn = HitBox::new(
                    set_cx - 14.0 * scale,
                    pill_cy - 14.0 * scale,
                    set_cx + 14.0 * scale,
                    pill_cy + 14.0 * scale,
                );
            }
        }

        // --- LAYER 2: Iconic 6-Lobed Sky-Blue Cloud Orb resting cleanly atop the pill ---
        draw_skydive_cloud_orb(
            buf,
            w,
            h,
            cx,
            cloud_cy,
            scale,
            phase,
            state_snap.mic_level,
            working || has_confirm,
            state_snap.mic_muted,
        );

        // --- LAYER 3: Floating Jet-Black Speech / Action Toast Pill (live_006.jpg) ---
        if let Some(toast) = &state_snap.toast_text {
            let fade = (state_snap.toast_remaining_ms as f32 / 400.0).clamp(0.0, 1.0);
            if fade > 0.02 && !typing {
                let shown: String = toast.chars().take(46).collect();
                let tw = measure_text_px(font_toast, &shown) as f32;
                let toast_h = 30.0 * scale;
                let toast_w = (tw + 32.0 * scale).clamp(86.0 * scale, (w as f32) - 24.0 * scale);
                let toast_cy = 118.0 * scale;
                draw_pill_surface(
                    buf,
                    w,
                    h,
                    cx,
                    toast_cy,
                    toast_w,
                    toast_h,
                    scale,
                    [16.0, 18.0, 24.0],
                    [10.0, 12.0, 16.0],
                    0.94 * fade,
                    [255.0, 255.0, 255.0],
                    0.10 * fade,
                    None,
                    0.26 * fade,
                );
                draw_text_aa_premul(
                    buf,
                    w,
                    h,
                    font_toast,
                    &shown,
                    (cx - toast_w * 0.5 + 12.0 * scale).round() as i32,
                    (toast_cy - toast_h * 0.5).round() as i32,
                    (cx + toast_w * 0.5 - 12.0 * scale).round() as i32,
                    (toast_cy + toast_h * 0.5).round() as i32,
                    [255.0, 255.0, 255.0],
                    0.98 * fade,
                    true,
                );
            }
        }

        if let Some(slot) = LAYOUT_HITS.get() {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = hits;
        }

        let mut wr = RECT::default();
        let _ = GetWindowRect(hwnd, &mut wr);
        let dst_pos = POINT {
            x: wr.left,
            y: wr.top,
        };
        let src_pos = POINT { x: 0, y: 0 };
        let wnd_size = SIZE { cx: w, cy: h };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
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

        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_HUD_WAKE => {
                if let Some(state) = WIN_PILL_STATE.get() {
                    let (visible, quit) = {
                        let pill = state.lock().unwrap_or_else(|e| e.into_inner());
                        (pill.visible, pill.quit)
                    };
                    if quit {
                        PostQuitMessage(0);
                        return LRESULT(0);
                    }
                    let _ = ShowWindow(
                        hwnd,
                        if visible {
                            SW_SHOWNOACTIVATE
                        } else {
                            SW_HIDE
                        },
                    );
                    if visible {
                        render_layered_hud(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_ANIM {
                    ANIM_TICK.fetch_add(1, Ordering::Relaxed);
                    if let Some(state) = WIN_PILL_STATE.get() {
                        let visible = {
                            let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = pill.tick_timers(33);
                            pill.visible
                        };
                        if visible {
                            render_layered_hud(hwnd);
                        }
                    }
                }
                LRESULT(0)
            }
            WM_HOTKEY => {
                let id = wparam.0 as i32;
                if id == HOTKEY_TOGGLE_HUD {
                    if let Some(state) = WIN_PILL_STATE.get() {
                        let visible = {
                            let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                            pill.toggle_visibility();
                            pill.visible
                        };
                        emit_line("hotkey toggle");
                        let _ = ShowWindow(
                            hwnd,
                            if visible {
                                SW_SHOWNOACTIVATE
                            } else {
                                SW_HIDE
                            },
                        );
                        if visible {
                            render_layered_hud(hwnd);
                        }
                    }
                } else if id == HOTKEY_TOGGLE_INPUT {
                    let is_text = WIN_PILL_STATE
                        .get()
                        .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).input_mode == InputMode::Text)
                        .unwrap_or(false);
                    if is_text {
                        exit_typing_mode(hwnd, false);
                    } else {
                        enter_typing_mode(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let hit = LAYOUT_HITS
                    .get()
                    .map(|h| h.lock().unwrap_or_else(|e| e.into_inner()).hit_test(x, y))
                    .unwrap_or(HIT_NONE);
                let prev_hov = IS_HOVERED.swap(true, Ordering::AcqRel);
                let prev_part = HOVERED_PART.swap(hit, Ordering::AcqRel);
                if !prev_hov || prev_part != hit {
                    render_layered_hud(hwnd);
                }
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                let prev_hov = IS_HOVERED.swap(false, Ordering::AcqRel);
                let prev_part = HOVERED_PART.swap(HIT_NONE, Ordering::AcqRel);
                if prev_hov || prev_part != HIT_NONE {
                    render_layered_hud(hwnd);
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let hovered = HOVERED_PART.load(Ordering::Acquire);
                let is_text = WIN_PILL_STATE
                    .get()
                    .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).input_mode == InputMode::Text)
                    .unwrap_or(false);
                let cursor_id = match hovered {
                    HIT_STOP | HIT_ALLOW | HIT_SEND | HIT_TYPE_BTN | HIT_MIC_BTN
                    | HIT_SETTINGS_BTN => IDC_HAND,
                    HIT_PILL if is_text => IDC_IBEAM,
                    HIT_PILL => IDC_HAND,
                    _ => IDC_ARROW,
                };
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    let _ = SetCursor(cur);
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_RETURN.0 {
                    submit_draft_and_exit(hwnd);
                    return LRESULT(0);
                }
                if vk == VK_ESCAPE.0 {
                    exit_typing_mode(hwnd, true);
                    return LRESULT(0);
                }
                if vk == VK_BACK.0 {
                    if let Some(state) = WIN_PILL_STATE.get() {
                        state.lock().unwrap_or_else(|e| e.into_inner()).draft_text.pop();
                        render_layered_hud(hwnd);
                    }
                    return LRESULT(0);
                }
                LRESULT(0)
            }
            WM_CHAR => {
                let ch_val = wparam.0 as u32;
                if let Some(ch) = char::from_u32(ch_val) {
                    if !ch.is_control() {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                            if pill.text_field_focused && pill.draft_text.chars().count() < 140 {
                                pill.draft_text.push(ch);
                            }
                        }
                        render_layered_hud(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_KILLFOCUS => {
                exit_typing_mode(hwnd, false);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let hit = LAYOUT_HITS
                    .get()
                    .map(|h| h.lock().unwrap_or_else(|e| e.into_inner()).hit_test(x, y))
                    .unwrap_or(HIT_NONE);
                match hit {
                    HIT_STOP => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                            pill.confirm_banner = None;
                            pill.status_label = "Listening".to_owned();
                            pill.toast_text = Some("Stopped".to_owned());
                            pill.toast_remaining_ms = 1_600;
                        }
                        emit_line("stop");
                        exit_typing_mode(hwnd, true);
                    }
                    HIT_ALLOW => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).confirm_banner = None;
                        }
                        emit_line("confirm");
                        render_layered_hud(hwnd);
                    }
                    HIT_SEND => {
                        submit_draft_and_exit(hwnd);
                    }
                    HIT_TYPE_BTN => {
                        enter_typing_mode(hwnd);
                    }
                    HIT_MIC_BTN => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).toggle_mic();
                        }
                        emit_line("mic_toggle");
                        render_layered_hud(hwnd);
                    }
                    HIT_SETTINGS_BTN => {
                        emit_line("open_launcher");
                    }
                    HIT_PILL => {
                        let is_text = WIN_PILL_STATE
                            .get()
                            .map(|s| {
                                let p = s.lock().unwrap_or_else(|e| e.into_inner());
                                p.input_mode == InputMode::Text || p.confirm_banner.is_some()
                            })
                            .unwrap_or(false);
                        if !is_text {
                            enter_typing_mode(hwnd);
                        }
                    }
                    HIT_CLOUD => {
                        // Drag the floating Skydive cloud orb anywhere across the top of the screen
                        let _ = ReleaseCapture();
                        let _ = SendMessageW(
                            hwnd,
                            WM_NCLBUTTONDOWN,
                            WPARAM(HTCAPTION as usize),
                            LPARAM(0),
                        );
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_EXITSIZEMOVE => {
                let mut wr = RECT::default();
                let px_w = CANVAS_PX_W.load(Ordering::Acquire).max(1);
                let scale = dpi_scale();
                if GetWindowRect(hwnd, &mut wr).is_ok() {
                    let screen_w = GetSystemMetrics(SM_CXSCREEN).max(px_w);
                    let center = (wr.left + wr.right) / 2;
                    let snapped_x = if center < screen_w / 3 {
                        (12.0 * scale).round() as i32
                    } else if center > (screen_w * 2) / 3 {
                        screen_w - px_w - (12.0 * scale).round() as i32
                    } else {
                        (screen_w - px_w) / 2
                    };
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        snapped_x,
                        wr.top.clamp(4, (140.0 * scale).round() as i32),
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    // Link AppKit even though window construction intentionally uses raw
    // runtime messages rather than typed binding calls.
    use crate::pill::{HudCommand, PillState};
    use anyhow::Context;
    use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoop};
    use core_graphics::event::{
        CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
        CGEventType, EventField,
    };
    use objc2::mutability::Immutable;
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{class, declare_class, msg_send, sel, ClassType, DeclaredClass};
    use objc2_app_kit as _;
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use std::io::{BufRead, Write};
    use std::sync::{Arc, Mutex};

    const WIDTH: f64 = 680.0;
    const HEIGHT: f64 = 64.0;
    // NSWindowStyleMaskNonactivatingPanel.
    const NONACTIVATING_PANEL: u64 = 1 << 7;
    // NSBackingStoreBuffered.
    const BUFFERED: u64 = 2;
    // NSStatusWindowLevel.
    const STATUS_WINDOW_LEVEL: i64 = 25;
    // CanJoinAllSpaces | Stationary | FullScreenAuxiliary.
    const COLLECTION_BEHAVIOR: u64 = 1 | (1 << 4) | (1 << 8);
    // NSEventTypeApplicationDefined = 15 (wakes NSApplication runloop immediately).
    const NS_EVENT_TYPE_APP_DEFINED: u64 = 15;
    // macOS virtual keycodes for global Skydive hotkeys.
    const KEYCODE_SPACE: i64 = 49;
    const KEYCODE_D: i64 = 2;

    declare_class!(
        struct HudResponder;

        unsafe impl ClassType for HudResponder {
            type Super = NSObject;
            type Mutability = Immutable;
            const NAME: &'static str = "RealtimeCuaHudResponder";
        }

        impl DeclaredClass for HudResponder {}

        unsafe impl HudResponder {
            #[method(stop:)]
            fn stop(&self, _sender: *mut AnyObject) {
                println!("stop");
                let _ = std::io::stdout().flush();
            }

            #[method(confirm:)]
            fn confirm(&self, _sender: *mut AnyObject) {
                println!("confirm");
                let _ = std::io::stdout().flush();
            }

            #[method(controlTextDidBeginEditing:)]
            fn control_text_did_begin_editing(&self, _notification: *mut AnyObject) {
                println!("editing begin");
                let _ = std::io::stdout().flush();
            }

            #[method(controlTextDidEndEditing:)]
            fn control_text_did_end_editing(&self, _notification: *mut AnyObject) {
                println!("editing end");
                let _ = std::io::stdout().flush();
            }

            #[method(submit:)]
            fn submit(&self, sender: *mut AnyObject) {
                unsafe {
                    let value: *mut AnyObject = msg_send![sender, stringValue];
                    let bytes: *const std::ffi::c_char = msg_send![value, UTF8String];
                    if bytes.is_null() {
                        return;
                    }
                    let text = std::ffi::CStr::from_ptr(bytes)
                        .to_string_lossy()
                        .trim()
                        .replace(['\n', '\r', '\t'], " ");
                    if !text.is_empty() {
                        println!("steer {text}");
                        let _ = std::io::stdout().flush();
                        let empty = ns_string("");
                        let _: () = msg_send![sender, setStringValue: empty];
                    }
                }
            }
        }
    );

    pub fn run() -> anyhow::Result<()> {
        let state = Arc::new(Mutex::new(PillState::default()));
        let reader_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name("rt-hud-stdin".to_owned())
            .spawn(move || read_stdin(reader_state))
            .context("failed to start rt-hud stdin reader")?;

        let hotkey_state = Arc::clone(&state);
        let _ = std::thread::Builder::new()
            .name("rt-hud-hotkeys".to_owned())
            .spawn(move || run_global_hotkey_tap(hotkey_state));

        unsafe { run_appkit(state) }
    }

    /// Global macOS hotkey listener (`Control+Space` toggles HUD visibility,
    /// `Cmd+D` flips Voice <-> Text input mode). Non-fatal if Input Monitoring
    /// permission is not yet granted.
    fn run_global_hotkey_tap(state: Arc<Mutex<PillState>>) {
        let tap = CGEventTap::new(
            CGEventTapLocation::HID,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            vec![CGEventType::KeyDown],
            move |_proxy, event_type, event| {
                if !matches!(event_type, CGEventType::KeyDown) {
                    return None;
                }
                let keycode = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
                let flags = event.get_flags();
                let ctrl = flags.contains(CGEventFlags::CGEventFlagControl);
                let cmd = flags.contains(CGEventFlags::CGEventFlagCommand);
                if keycode == KEYCODE_SPACE && ctrl && !cmd {
                    let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                    pill.toggle_visibility();
                    println!("hotkey toggle");
                    let _ = std::io::stdout().flush();
                    unsafe { wake_appkit_main_loop() };
                } else if keycode == KEYCODE_D && cmd && !ctrl {
                    let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                    pill.toggle_input_mode();
                    println!("hotkey toggle_input");
                    let _ = std::io::stdout().flush();
                    unsafe { wake_appkit_main_loop() };
                }
                None
            },
        );
        let Ok(tap) = tap else {
            eprintln!("rt-hud: global hotkey tap unavailable (grant Input Monitoring permission to enable Control+Space / Cmd+D)");
            return;
        };
        let Ok(source) = tap.mach_port.create_runloop_source(0) else {
            return;
        };
        let run_loop = CFRunLoop::get_current();
        unsafe {
            run_loop.add_source(&source, kCFRunLoopDefaultMode);
        }
        tap.enable();
        CFRunLoop::run_current();
    }

    /// Wakes the main AppKit event loop immediately without 100 ms polling.
    unsafe fn wake_appkit_main_loop() {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return;
        }
        let zero = NSPoint { x: 0.0, y: 0.0 };
        let event: *mut AnyObject = msg_send![
            class!(NSEvent),
            otherEventWithType: NS_EVENT_TYPE_APP_DEFINED
            location: zero
            modifierFlags: 0u64
            timestamp: 0.0f64
            windowNumber: 0i64
            context: std::ptr::null::<AnyObject>()
            subtype: 0i16
            data1: 0i64
            data2: 0i64
        ];
        if !event.is_null() {
            let _: () = msg_send![app, postEvent: event atStart: false];
        }
    }

    fn read_stdin(state: Arc<Mutex<PillState>>) {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if let Some(cmd) = HudCommand::parse_line(&line) {
                let should_quit = {
                    let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                    pill.apply_command(cmd);
                    pill.quit
                };
                unsafe { wake_appkit_main_loop() };
                if should_quit {
                    break;
                }
            }
        }
        state.lock().unwrap_or_else(|e| e.into_inner()).quit = true;
        unsafe { wake_appkit_main_loop() };
    }

    unsafe fn run_appkit(state: Arc<Mutex<PillState>>) -> anyhow::Result<()> {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            anyhow::bail!("NSApplication sharedApplication was null");
        }
        // NSApplicationActivationPolicyAccessory = 1: no Dock icon or menu bar,
        // but ordinary windows/panels are still allowed. Prohibited suppresses UI.
        let _: bool = msg_send![app, setActivationPolicy: 1i64];
        let _: () = msg_send![app, finishLaunching];

        let screen: *mut AnyObject = msg_send![class!(NSScreen), mainScreen];
        if screen.is_null() {
            anyhow::bail!("no main screen");
        }
        let visible: NSRect = msg_send![screen, visibleFrame];
        let origin = NSPoint {
            x: visible.origin.x + (visible.size.width - WIDTH) / 2.0,
            y: visible.origin.y + visible.size.height - HEIGHT - 34.0,
        };
        let frame = NSRect {
            origin,
            size: NSSize {
                width: WIDTH,
                height: HEIGHT,
            },
        };
        let allocated: *mut AnyObject = msg_send![class!(NSPanel), alloc];
        let window: *mut AnyObject = msg_send![allocated,
            initWithContentRect: frame
            styleMask: NONACTIVATING_PANEL
            backing: BUFFERED
            defer: false
        ];
        if window.is_null() {
            anyhow::bail!("failed to create HUD panel");
        }

        let background: *mut AnyObject = msg_send![class!(NSColor),
            colorWithCalibratedRed: 0.025f64
            green: 0.035f64
            blue: 0.055f64
            alpha: 0.84f64
        ];
        let _: () = msg_send![window, setOpaque: false];
        let _: () = msg_send![window, setBackgroundColor: background];
        let _: () = msg_send![window, setHasShadow: true];
        let _: () = msg_send![window, setIgnoresMouseEvents: false];
        // NSWindowSharingNone: the HUD is user-facing chrome, not observation input.
        let sharing_type = if std::env::var_os("RT_HUD_CAPTURE_VISIBLE").is_some() {
            1u64
        } else {
            0u64
        };
        let _: () = msg_send![window, setSharingType: sharing_type];
        let _: () = msg_send![window, setLevel: STATUS_WINDOW_LEVEL];
        let _: () = msg_send![window, setCollectionBehavior: COLLECTION_BEHAVIOR];
        let _: () = msg_send![window, setReleasedWhenClosed: false];
        let _: () = msg_send![window, setHidesOnDeactivate: false];
        let _: () = msg_send![window, setBecomesKeyOnlyIfNeeded: true];

        let content: *mut AnyObject = msg_send![window, contentView];
        let _: () = msg_send![content, setWantsLayer: true];
        let layer: *mut AnyObject = msg_send![content, layer];
        if !layer.is_null() {
            let _: () = msg_send![layer, setCornerRadius: 16.0f64];
            let _: () = msg_send![layer, setMasksToBounds: true];
        }

        let label_frame = NSRect {
            origin: NSPoint { x: 18.0, y: 41.0 },
            size: NSSize {
                width: WIDTH - 202.0,
                height: 16.0,
            },
        };
        let label = label("Control computer", label_frame);
        let _: () = msg_send![content, addSubview: label];

        let responder: *mut AnyObject = msg_send![HudResponder::class(), new];
        let input = input_field(
            NSRect {
                origin: NSPoint { x: 18.0, y: 8.0 },
                size: NSSize {
                    width: WIDTH - 202.0,
                    height: 25.0,
                },
            },
            responder,
        );
        let _: () = msg_send![content, addSubview: input];
        let confirm = button(
            "Allow",
            NSRect {
                origin: NSPoint {
                    x: WIDTH - 142.0,
                    y: 18.0,
                },
                size: NSSize {
                    width: 64.0,
                    height: 29.0,
                },
            },
            responder,
            sel!(confirm:),
        );
        let _: () = msg_send![content, addSubview: confirm];
        let stop = button(
            "Stop",
            NSRect {
                origin: NSPoint {
                    x: WIDTH - 74.0,
                    y: 18.0,
                },
                size: NSSize {
                    width: 58.0,
                    height: 29.0,
                },
            },
            responder,
            sel!(stop:),
        );
        let _: () = msg_send![content, addSubview: stop];
        let _: () = msg_send![window, orderFrontRegardless];

        let mut last_header = String::new();
        let mut was_visible = true;
        let mut last_tick = std::time::Instant::now();
        loop {
            let now = std::time::Instant::now();
            let dt_ms = now.duration_since(last_tick).as_millis() as u64;
            last_tick = now;

            let (header, visible, has_countdown, quit) = {
                let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(banner) = pill.confirm_banner.as_mut() {
                    if banner.tick(dt_ms) {
                        pill.confirm_banner = None;
                    }
                }
                (
                    pill.formatted_header(),
                    pill.visible,
                    pill.confirm_banner.is_some(),
                    pill.quit,
                )
            };
            if quit {
                break;
            }
            if header != last_header {
                let _: () = msg_send![label, setStringValue: ns_string(&header)];
                last_header = header;
            }
            if visible != was_visible {
                if visible {
                    let _: () = msg_send![window, orderFrontRegardless];
                } else {
                    let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
                }
                was_visible = visible;
            }
            let wait_date: *mut AnyObject = if has_countdown {
                msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: 0.10f64]
            } else {
                msg_send![class!(NSDate), distantFuture]
            };
            let event: *mut AnyObject = msg_send![
                app,
                nextEventMatchingMask: u64::MAX
                untilDate: wait_date
                inMode: ns_string("NSDefaultRunLoopMode")
                dequeue: true
            ];
            if !event.is_null() {
                let event_type: u64 = msg_send![event, type];
                if event_type != NS_EVENT_TYPE_APP_DEFINED {
                    let _: () = msg_send![app, sendEvent: event];
                }
            }
        }
        let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
        let _: () = msg_send![window, close];
        Ok(())
    }

    unsafe fn input_field(frame: NSRect, target: *mut AnyObject) -> *mut AnyObject {
        let allocated: *mut AnyObject = msg_send![class!(NSTextField), alloc];
        let field: *mut AnyObject = msg_send![allocated, initWithFrame: frame];
        let _: () = msg_send![field, setEditable: true];
        let _: () = msg_send![field, setSelectable: true];
        let _: () = msg_send![field, setBordered: false];
        let _: () = msg_send![field, setBezeled: true];
        let _: () = msg_send![field, setDrawsBackground: true];
        let background: *mut AnyObject = msg_send![class!(NSColor),
            colorWithCalibratedRed: 0.09f64
            green: 0.11f64
            blue: 0.15f64
            alpha: 0.95f64
        ];
        let _: () = msg_send![field, setBackgroundColor: background];
        let color: *mut AnyObject = msg_send![class!(NSColor), whiteColor];
        let _: () = msg_send![field, setTextColor: color];
        let font: *mut AnyObject = msg_send![class!(NSFont), systemFontOfSize: 13.0f64];
        if !font.is_null() {
            let _: () = msg_send![field, setFont: font];
        }
        let _: () = msg_send![field, setPlaceholderString: ns_string("Control computer…")];
        let _: () = msg_send![field, setTarget: target];
        let _: () = msg_send![field, setAction: sel!(submit:)];
        let _: () = msg_send![field, setDelegate: target];
        field
    }

    unsafe fn button(
        title: &str,
        frame: NSRect,
        target: *mut AnyObject,
        action: objc2::runtime::Sel,
    ) -> *mut AnyObject {
        let allocated: *mut AnyObject = msg_send![class!(NSButton), alloc];
        let button: *mut AnyObject = msg_send![allocated, initWithFrame: frame];
        let _: () = msg_send![button, setTitle: ns_string(title)];
        let font: *mut AnyObject =
            msg_send![class!(NSFont), systemFontOfSize: 13.0f64 weight: 0.6f64];
        if !font.is_null() {
            let _: () = msg_send![button, setFont: font];
        }
        let _: () = msg_send![button, setTarget: target];
        let _: () = msg_send![button, setAction: action];
        button
    }

    unsafe fn label(text: &str, frame: NSRect) -> *mut AnyObject {
        let allocated: *mut AnyObject = msg_send![class!(NSTextField), alloc];
        let label: *mut AnyObject = msg_send![allocated, initWithFrame: frame];
        let _: () = msg_send![label, setStringValue: ns_string(text)];
        let _: () = msg_send![label, setEditable: false];
        let _: () = msg_send![label, setBordered: false];
        let _: () = msg_send![label, setDrawsBackground: false];
        let _: () = msg_send![label, setSelectable: false];
        let _: () = msg_send![label, setUsesSingleLineMode: true];
        let _: () = msg_send![label, setAlignment: 1i64]; // centre
        let font: *mut AnyObject =
            msg_send![class!(NSFont), systemFontOfSize: 11.0f64 weight: 0.5f64];
        if font.is_null() {
            let fallback: *mut AnyObject = msg_send![class!(NSFont), systemFontOfSize: 11.0f64];
            let _: () = msg_send![label, setFont: fallback];
        } else {
            let _: () = msg_send![label, setFont: font];
        }
        let color: *mut AnyObject = msg_send![class!(NSColor), whiteColor];
        let _: () = msg_send![label, setTextColor: color];
        label
    }

    unsafe fn ns_string(text: &str) -> *mut AnyObject {
        let text = std::ffi::CString::new(text).unwrap_or_default();
        msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()]
    }
}
