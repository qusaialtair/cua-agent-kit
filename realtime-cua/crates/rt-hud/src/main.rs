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

/// Native Windows Open Skydive floating capsule (`WS_EX_TOPMOST |
/// WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` + `WDA_EXCLUDEFROMCAPTURE` +
/// `NonRudeHWND=1` + Win11 rounded corners + custom double-buffered
/// anti-aliased dark-glass rendering). Zero stock Win95 buttons: every
/// pill control (`Act/Guide`, `Fast/Bal/Slow`, `Allow`, `Stop`, `UI`, `×`)
/// is custom-rendered with smooth hover states, live 5-bar waveform, glowing
/// status orb, live latency badge, and a seamless borderless steering input.
#[cfg(target_os = "windows")]
mod windows_hud {
    use crate::pill::{HudCommand, PillMode, PillSpeed, PillState};
    use anyhow::Context;
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicI32, AtomicIsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush,
        DeleteDC, DeleteObject, DrawTextW, EndPaint, InvalidateRect, SelectObject, SetBkColor,
        SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_LEFT,
        DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_MEDIUM, FW_SEMIBOLD, HDC, HFONT,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, ReleaseCapture, SetFocus, TrackMouseEvent, UnregisterHotKey, MOD_CONTROL,
        TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_RETURN, VK_SPACE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClientRect, GetMessageW, GetSystemMetrics, GetWindowRect, GetWindowTextLengthW,
        GetWindowTextW, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
        RemovePropW, SendMessageW, SetCursor, SetPropW, SetTimer, SetWindowDisplayAffinity,
        SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
        EN_KILLFOCUS, EN_SETFOCUS, ES_AUTOHSCROLL, GWLP_WNDPROC, HMENU, HTCAPTION, IDC_ARROW,
        IDC_HAND, MSG, SM_CXSCREEN, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
        SW_SHOWNOACTIVATE, WINDOW_DISPLAY_AFFINITY, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CHAR,
        WM_COMMAND, WM_CTLCOLOREDIT, WM_DESTROY, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_HOTKEY,
        WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_PAINT,
        WM_SETCURSOR, WM_SETFONT, WM_TIMER, WNDCLASSW, WNDPROC, WS_CHILD, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };

    pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x0000_0011;
    pub const WM_HUD_WAKE: u32 = 0x8001; // WM_APP + 1
    const WM_MOUSELEAVE: u32 = 0x02A3;
    const NON_RUDE_HWND_PROP: PCWSTR = w!("NonRudeHWND");
    const HOTKEY_TOGGLE_HUD: i32 = 1;
    const HOTKEY_TOGGLE_INPUT: i32 = 2;
    const TIMER_COUNTDOWN: usize = 1;
    const PILL_WIDTH: i32 = 724;
    const PILL_HEIGHT: i32 = 82;

    const ID_EDIT_INPUT: usize = 101;
    const BTN_NONE: i32 = 0;
    const BTN_MODE: i32 = 1;
    const BTN_SPEED: i32 = 2;
    const BTN_ALLOW: i32 = 3;
    const BTN_STOP: i32 = 4;
    const BTN_LAUNCHER: i32 = 5;
    const BTN_HIDE: i32 = 6;

    #[derive(Clone, Copy)]
    struct PillButtonRect {
        id: i32,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
    }

    impl PillButtonRect {
        const fn contains(&self, x: i32, y: i32) -> bool {
            x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
        }
    }

    const INPUT_RECT: PillButtonRect = PillButtonRect {
        id: 0,
        x0: 14,
        y0: 40,
        x1: 404,
        y1: 70,
    };

    const BUTTONS: [PillButtonRect; 6] = [
        PillButtonRect { id: BTN_MODE, x0: 412, y0: 40, x1: 472, y1: 70 },
        PillButtonRect { id: BTN_SPEED, x0: 478, y0: 40, x1: 528, y1: 70 },
        PillButtonRect { id: BTN_ALLOW, x0: 534, y0: 40, x1: 590, y1: 70 },
        PillButtonRect { id: BTN_STOP, x0: 596, y0: 40, x1: 646, y1: 70 },
        PillButtonRect { id: BTN_LAUNCHER, x0: 652, y0: 40, x1: 682, y1: 70 },
        PillButtonRect { id: BTN_HIDE, x0: 688, y0: 40, x1: 712, y1: 70 },
    ];

    static WIN_PILL_STATE: OnceLock<Arc<Mutex<PillState>>> = OnceLock::new();
    static EDIT_HWND: AtomicIsize = AtomicIsize::new(0);
    static ORIG_EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
    static EDIT_BG_BRUSH: AtomicIsize = AtomicIsize::new(0);
    static UI_FONT: AtomicIsize = AtomicIsize::new(0);
    static BOLD_FONT: AtomicIsize = AtomicIsize::new(0);
    static SMALL_FONT: AtomicIsize = AtomicIsize::new(0);
    static HOVERED_BTN: AtomicI32 = AtomicI32::new(BTN_NONE);

    pub fn run() -> anyhow::Result<()> {
        let state = Arc::new(Mutex::new(PillState::default()));
        let _ = WIN_PILL_STATE.set(Arc::clone(&state));
        let hwnd_raw = Arc::new(AtomicIsize::new(0));

        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hinstance = GetModuleHandleW(None).context("GetModuleHandleW failed")?;
            let class_name: Vec<u16> = "RealtimeCuaHudPillWnd\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(hud_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let screen_w = GetSystemMetrics(SM_CXSCREEN).max(PILL_WIDTH);
            let x = (screen_w - PILL_WIDTH) / 2;
            let ex_style: WINDOW_EX_STYLE = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                w!("Open Skydive"),
                WS_POPUP,
                x,
                22,
                PILL_WIDTH,
                PILL_HEIGHT,
                None,
                None,
                hinstance,
                None,
            )
            .context("CreateWindowExW failed for rt-hud")?;

            let corner_pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner_pref as *const _ as *const std::ffi::c_void,
                std::mem::size_of_val(&corner_pref) as u32,
            );
            let _ = SetPropW(
                hwnd,
                NON_RUDE_HWND_PROP,
                HANDLE(1 as *mut std::ffi::c_void),
            );
            let _ = SetWindowDisplayAffinity(
                hwnd,
                WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDE_FROM_CAPTURE),
            );

            let font = make_font(-14, FW_MEDIUM.0 as i32);
            let bold_font = make_font(-13, FW_SEMIBOLD.0 as i32);
            let small_font = make_font(-12, FW_SEMIBOLD.0 as i32);
            UI_FONT.store(font.0 as isize, Ordering::Release);
            BOLD_FONT.store(bold_font.0 as isize, Ordering::Release);
            SMALL_FONT.store(small_font.0 as isize, Ordering::Release);

            // Input well background RGB(22, 27, 38) -> COLORREF 0x00261B16
            let edit_brush = CreateSolidBrush(COLORREF(0x0026_1B16));
            EDIT_BG_BRUSH.store(edit_brush.0 as isize, Ordering::Release);

            let edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | ES_AUTOHSCROLL as u32),
                INPUT_RECT.x0 + 10,
                INPUT_RECT.y0 + 6,
                (INPUT_RECT.x1 - INPUT_RECT.x0) - 20,
                19,
                hwnd,
                HMENU(ID_EDIT_INPUT as *mut std::ffi::c_void),
                hinstance,
                None,
            )
            .context("failed creating HUD edit control")?;
            let _ = SendMessageW(edit, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            let prev_proc = SetWindowLongPtrW(
                edit,
                GWLP_WNDPROC,
                edit_subclass_proc as *const () as isize,
            );
            ORIG_EDIT_PROC.store(prev_proc, Ordering::Release);
            EDIT_HWND.store(edit.0 as isize, Ordering::Release);

            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(hwnd, TIMER_COUNTDOWN, 80, None);

            // Global OS hotkeys: Ctrl+Space (toggle pill), Ctrl+D (voice <-> text)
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

            let _ = KillTimer(hwnd, TIMER_COUNTDOWN);
            let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE_HUD);
            let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE_INPUT);
            let _ = RemovePropW(hwnd, NON_RUDE_HWND_PROP);
            let _ = DestroyWindow(hwnd);
            for h in [font, bold_font, small_font] {
                if !h.is_invalid() {
                    let _ = DeleteObject(h);
                }
            }
            if !edit_brush.is_invalid() {
                let _ = DeleteObject(edit_brush);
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
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            w!("Segoe UI"),
        )
    }

    fn emit_line(line: &str) {
        println!("{line}");
        let _ = std::io::stdout().flush();
    }

    unsafe fn submit_edit_text(edit: HWND) {
        let len = GetWindowTextLengthW(edit);
        if len <= 0 {
            return;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(edit, &mut buf) as usize;
        let text = String::from_utf16_lossy(&buf[..copied])
            .trim()
            .replace(['\n', '\r', '\t'], " ");
        if !text.is_empty() {
            emit_line(&format!("steer {text}"));
            let _ = SetWindowTextW(edit, w!(""));
        }
    }

    unsafe extern "system" fn edit_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_KEYDOWN {
            let vk = wparam.0 as u16;
            if vk == VK_RETURN.0 {
                submit_edit_text(hwnd);
                return LRESULT(0);
            }
            if vk == VK_ESCAPE.0 {
                let _ = SetFocus(HWND::default());
                return LRESULT(0);
            }
        }
        if msg == WM_CHAR
            && (wparam.0 == usize::from(VK_RETURN.0) || wparam.0 == usize::from(VK_ESCAPE.0))
        {
            return LRESULT(0);
        }
        let prev = ORIG_EDIT_PROC.load(Ordering::Acquire);
        if prev != 0 {
            let proc_fn: WNDPROC = std::mem::transmute(prev);
            return CallWindowProcW(proc_fn, hwnd, msg, wparam, lparam);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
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

    fn hit_test_button(x: i32, y: i32) -> i32 {
        for btn in &BUTTONS {
            if btn.contains(x, y) {
                return btn.id;
            }
        }
        BTN_NONE
    }

    // --- Anti-aliased software DIB painter (zero flicker, crisp SDF rounded pills) ---

    fn blend_px(buf: &mut [u8], w: i32, h: i32, x: i32, y: i32, rgb: [u8; 3], alpha: f32) {
        if x < 0 || y < 0 || x >= w || y >= h || alpha <= 0.001 {
            return;
        }
        let a = alpha.clamp(0.0, 1.0);
        let idx = ((y * w + x) * 4) as usize;
        let inv = 1.0 - a;
        buf[idx] = (buf[idx] as f32 * inv + rgb[2] as f32 * a).round() as u8;
        buf[idx + 1] = (buf[idx + 1] as f32 * inv + rgb[1] as f32 * a).round() as u8;
        buf[idx + 2] = (buf[idx + 2] as f32 * inv + rgb[0] as f32 * a).round() as u8;
        buf[idx + 3] = 255;
    }

    fn fill_rounded_rect_aa(
        buf: &mut [u8],
        w: i32,
        h: i32,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        radius: f32,
        fill: [u8; 3],
        fill_alpha: f32,
        border: Option<([u8; 3], f32)>,
    ) {
        let cx = (x0 + x1) as f32 * 0.5;
        let cy = (y0 + y1) as f32 * 0.5;
        let hx = ((x1 - x0) as f32 * 0.5).max(1.0);
        let hy = ((y1 - y0) as f32 * 0.5).max(1.0);
        let r = radius.min(hx).min(hy);

        for y in (y0 - 1).max(0)..=(y1 + 1).min(h - 1) {
            for x in (x0 - 1).max(0)..=(x1 + 1).min(w - 1) {
                let px = (x as f32 + 0.5 - cx).abs() - (hx - r);
                let py = (y as f32 + 0.5 - cy).abs() - (hy - r);
                let outside = px.max(0.0).hypot(py.max(0.0));
                let inside = px.max(py).min(0.0);
                let dist = outside + inside - r;
                if dist < 0.75 {
                    let cov = (0.5 - dist).clamp(0.0, 1.0);
                    blend_px(buf, w, h, x, y, fill, cov * fill_alpha);
                    if let Some((b_rgb, b_alpha)) = border {
                        let rim = (1.0 - (dist + 0.5).abs()).clamp(0.0, 1.0);
                        if rim > 0.01 {
                            blend_px(buf, w, h, x, y, b_rgb, rim * b_alpha);
                        }
                    }
                }
            }
        }
    }

    fn fill_circle_aa(
        buf: &mut [u8],
        w: i32,
        h: i32,
        cx: f32,
        cy: f32,
        radius: f32,
        rgb: [u8; 3],
        alpha: f32,
    ) {
        let x0 = (cx - radius - 1.5).floor() as i32;
        let y0 = (cy - radius - 1.5).floor() as i32;
        let x1 = (cx + radius + 1.5).ceil() as i32;
        let y1 = (cy + radius + 1.5).ceil() as i32;
        for y in y0.max(0)..=y1.min(h - 1) {
            for x in x0.max(0)..=x1.min(w - 1) {
                let d = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) - radius;
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    blend_px(buf, w, h, x, y, rgb, cov * alpha);
                }
            }
        }
    }

    unsafe fn draw_label(
        hdc: HDC,
        font: HFONT,
        text: &str,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: COLORREF,
        center: bool,
    ) {
        let old = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, color);
        let mut rc = RECT {
            left: x0,
            top: y0,
            right: x1,
            bottom: y1,
        };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let flags = if center {
            DT_CENTER | DT_VCENTER | DT_SINGLELINE
        } else {
            DT_LEFT | DT_VCENTER | DT_SINGLELINE
        };
        DrawTextW(hdc, &mut wide, &mut rc, flags);
        SelectObject(hdc, old);
    }

    unsafe fn paint_capsule(_hwnd: HWND, hdc: HDC, w: i32, h: i32) {
        let state_snap = WIN_PILL_STATE
            .get()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default();
        let hovered = HOVERED_BTN.load(Ordering::Acquire);

        let mem_dc = CreateCompatibleDC(hdc);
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
        let dib = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let Ok(dib) = dib else {
            let _ = DeleteDC(mem_dc);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(dib);
            let _ = DeleteDC(mem_dc);
            return;
        }
        let old_bmp = SelectObject(mem_dc, dib);
        let buf = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);

        // 1. Deep obsidian backdrop RGB(15, 19, 28) with subtle vertical sheen
        for y in 0..h {
            let t = y as f32 / (h.max(1) as f32);
            let r = (18.0 - t * 5.0).round() as u8;
            let g = (22.0 - t * 5.0).round() as u8;
            let b = (32.0 - t * 6.0).round() as u8;
            let row = (y * w * 4) as usize;
            for x in 0..w as usize {
                let i = row + x * 4;
                buf[i] = b;
                buf[i + 1] = g;
                buf[i + 2] = r;
                buf[i + 3] = 255;
            }
        }

        // Subtle outer border hairline
        fill_rounded_rect_aa(
            buf,
            w,
            h,
            0,
            0,
            w - 1,
            h - 1,
            10.0,
            [15, 19, 28],
            0.0,
            Some(([58, 70, 92], 0.55)),
        );

        // 2. Top 2px accent bar (sky-cyan normal, sweeping amber countdown during confirm)
        let confirm_progress = state_snap.confirm_banner.as_ref().map(|b| b.progress());
        let bar_w = match confirm_progress {
            Some(frac) => ((w as f64) * frac).round() as i32,
            None => w,
        };
        let bar_rgb = if confirm_progress.is_some() {
            [245, 158, 11]
        } else if state_snap.mode == PillMode::Guide {
            [45, 212, 191]
        } else {
            [56, 189, 248]
        };
        for y in 0..2.min(h) {
            for x in 0..bar_w.clamp(0, w) {
                blend_px(buf, w, h, x, y, bar_rgb, 0.92);
            }
        }

        // 3. Glowing status orb (left top strip)
        let orb_rgb = if confirm_progress.is_some() {
            [245, 158, 11]
        } else if state_snap.status_label.contains("Thinking")
            || state_snap.status_label.contains("Analyzing")
            || state_snap.status_label.contains("Clicking")
            || state_snap.status_label.contains("Typing")
        {
            [56, 189, 248]
        } else if state_snap.status_label.contains("Stopped")
            || state_snap.status_label.contains("Paused")
        {
            [248, 113, 113]
        } else {
            [52, 211, 153]
        };
        fill_circle_aa(buf, w, h, 22.0, 20.0, 8.0, orb_rgb, 0.22);
        fill_circle_aa(buf, w, h, 22.0, 20.0, 4.2, orb_rgb, 1.0);

        // 4. Compact mode badge pill (ACT / GUIDE)
        let (badge_bg, badge_border, badge_fg, badge_text) = match state_snap.mode {
            PillMode::Act => ([22, 42, 62], [56, 189, 248], COLORREF(0x00FC_D47D), "ACT"),
            PillMode::Guide => ([18, 48, 46], [45, 212, 191], COLORREF(0x00D4_EA5E), "GUIDE"),
        };
        fill_rounded_rect_aa(
            buf,
            w,
            h,
            34,
            11,
            84,
            29,
            8.0,
            badge_bg,
            0.95,
            Some((badge_border, 0.45)),
        );

        // 5. Smooth 5-bar live voice waveform
        let bars = state_snap.waveform_bars();
        for (idx, &v) in bars.iter().enumerate() {
            let bx = 94 + (idx as i32) * 5;
            let bh = (3.0 + v * 13.0).round() as i32;
            let by0 = 20 - bh / 2;
            let by1 = by0 + bh;
            let bar_col = if state_snap.mic_muted {
                [72, 82, 102]
            } else if v > 0.08 {
                [56, 189, 248]
            } else {
                [90, 104, 128]
            };
            fill_rounded_rect_aa(buf, w, h, bx, by0, bx + 2, by1, 1.2, bar_col, 0.95, None);
        }

        // 6. Latency telemetry chip (top-right)
        let latency_badge = state_snap.latency_badge();
        if latency_badge.is_some() {
            fill_rounded_rect_aa(
                buf,
                w,
                h,
                w - 116,
                11,
                w - 14,
                29,
                8.0,
                [24, 30, 44],
                0.95,
                Some(([62, 76, 102], 0.55)),
            );
        }

        // 7. Rounded dark input well with focus highlight ring
        let input_border = if state_snap.text_field_focused {
            ([56, 189, 248], 0.85)
        } else {
            ([48, 59, 80], 0.70)
        };
        fill_rounded_rect_aa(
            buf,
            w,
            h,
            INPUT_RECT.x0,
            INPUT_RECT.y0,
            INPUT_RECT.x1,
            INPUT_RECT.y1,
            14.0,
            [22, 27, 38],
            1.0,
            Some(input_border),
        );

        // 8. Custom anti-aliased pill buttons
        let has_confirm = state_snap.confirm_banner.is_some();
        for btn in &BUTTONS {
            let is_hover = hovered == btn.id;
            let (bg, border, _fg) = match btn.id {
                BTN_MODE => match state_snap.mode {
                    PillMode::Act => (
                        if is_hover { [30, 56, 82] } else { [22, 42, 62] },
                        ([56, 189, 248], if is_hover { 0.85 } else { 0.45 }),
                        COLORREF(0x00FA_F7F5),
                    ),
                    PillMode::Guide => (
                        if is_hover { [24, 66, 62] } else { [18, 48, 46] },
                        ([45, 212, 191], if is_hover { 0.85 } else { 0.50 }),
                        COLORREF(0x00FA_F7F5),
                    ),
                },
                BTN_SPEED => {
                    let accent = match state_snap.speed {
                        PillSpeed::Fast => [56, 189, 248],
                        PillSpeed::Balanced => [148, 163, 184],
                        PillSpeed::Deliberate => [245, 158, 11],
                    };
                    (
                        if is_hover { [38, 46, 64] } else { [27, 33, 48] },
                        (accent, if is_hover { 0.80 } else { 0.40 }),
                        COLORREF(0x00FA_F7F5),
                    )
                }
                BTN_ALLOW => {
                    if has_confirm {
                        (
                            if is_hover { [180, 110, 12] } else { [146, 88, 10] },
                            ([251, 191, 36], 0.95),
                            COLORREF(0x00FF_FFFF),
                        )
                    } else {
                        (
                            if is_hover { [38, 46, 64] } else { [26, 32, 45] },
                            ([64, 78, 102], if is_hover { 0.70 } else { 0.35 }),
                            COLORREF(0x00B8_A394),
                        )
                    }
                }
                BTN_STOP => (
                    if is_hover { [98, 28, 38] } else { [62, 22, 30] },
                    ([248, 113, 113], if is_hover { 0.90 } else { 0.50 }),
                    COLORREF(0x00A5_A5FC),
                ),
                BTN_LAUNCHER => (
                    if is_hover { [42, 52, 72] } else { [27, 33, 48] },
                    ([82, 98, 126], if is_hover { 0.75 } else { 0.35 }),
                    COLORREF(0x00E8_D8CB),
                ),
                BTN_HIDE => (
                    if is_hover { [46, 54, 72] } else { [24, 29, 42] },
                    ([74, 86, 110], if is_hover { 0.70 } else { 0.30 }),
                    COLORREF(0x00B8_A394),
                ),
                _ => ([28, 34, 48], ([64, 76, 98], 0.4), COLORREF(0x00FA_F7F5)),
            };
            fill_rounded_rect_aa(
                buf,
                w,
                h,
                btn.x0,
                btn.y0,
                btn.x1,
                btn.y1,
                14.0,
                bg,
                0.98,
                Some(border),
            );
        }

        // 9. Crisp ClearType typography on top of the DIB
        let ui_font = HFONT(UI_FONT.load(Ordering::Acquire) as *mut std::ffi::c_void);
        let bold_font = HFONT(BOLD_FONT.load(Ordering::Acquire) as *mut std::ffi::c_void);
        let small_font = HFONT(SMALL_FONT.load(Ordering::Acquire) as *mut std::ffi::c_void);

        draw_label(mem_dc, small_font, badge_text, 34, 11, 84, 29, badge_fg, true);

        let status_text = if let Some(banner) = &state_snap.confirm_banner {
            let secs = (banner.remaining_ms as f64 / 1000.0).ceil() as u64;
            format!("Confirm: {} ({}s)", banner.reason, secs)
        } else {
            state_snap.status_label.clone()
        };
        let status_right = if latency_badge.is_some() { w - 124 } else { w - 16 };
        let status_color = if has_confirm {
            COLORREF(0x0047_D3FC) // warm amber
        } else {
            COLORREF(0x00F4_ECE6)
        };
        draw_label(
            mem_dc,
            ui_font,
            &status_text,
            124,
            8,
            status_right,
            32,
            status_color,
            false,
        );

        if let Some(badge) = &latency_badge {
            draw_label(
                mem_dc,
                small_font,
                badge,
                w - 116,
                11,
                w - 14,
                29,
                COLORREF(0x00E8_C994),
                true,
            );
        }

        // Button captions
        let mode_caption = match state_snap.mode {
            PillMode::Act => "Act",
            PillMode::Guide => "Guide",
        };
        let speed_caption = state_snap.speed_short_label();
        for btn in &BUTTONS {
            let (label, fg) = match btn.id {
                BTN_MODE => (mode_caption, COLORREF(0x00FA_F7F5)),
                BTN_SPEED => (speed_caption, COLORREF(0x00EC_E2D8)),
                BTN_ALLOW => (
                    "Allow",
                    if has_confirm {
                        COLORREF(0x00FF_FFFF)
                    } else {
                        COLORREF(0x009E_8E80)
                    },
                ),
                BTN_STOP => ("Stop", COLORREF(0x0099_99FC)),
                BTN_LAUNCHER => ("UI", COLORREF(0x00E8_D8CB)),
                BTN_HIDE => ("×", COLORREF(0x00C2_B2A4)),
                _ => ("", COLORREF(0x00FA_F7F5)),
            };
            draw_label(
                mem_dc, bold_font, label, btn.x0, btn.y0, btn.x1, btn.y1, fg, true,
            );
        }

        let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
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
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_COUNTDOWN {
                    if let Some(state) = WIN_PILL_STATE.get() {
                        let changed = {
                            let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(banner) = pill.confirm_banner.as_mut() {
                                if banner.tick(80) {
                                    pill.confirm_banner = None;
                                }
                                true
                            } else {
                                false
                            }
                        };
                        if changed {
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                }
                LRESULT(0)
            }
            WM_HOTKEY => {
                if let Some(state) = WIN_PILL_STATE.get() {
                    let id = wparam.0 as i32;
                    let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                    if id == HOTKEY_TOGGLE_HUD {
                        pill.toggle_visibility();
                        emit_line("hotkey toggle");
                        let _ = ShowWindow(
                            hwnd,
                            if pill.visible {
                                SW_SHOWNOACTIVATE
                            } else {
                                SW_HIDE
                            },
                        );
                    } else if id == HOTKEY_TOGGLE_INPUT {
                        pill.toggle_input_mode();
                        emit_line("hotkey toggle_input");
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let hit = hit_test_button(x, y);
                if HOVERED_BTN.swap(hit, Ordering::AcqRel) != hit {
                    let _ = InvalidateRect(hwnd, None, false);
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
                if HOVERED_BTN.swap(BTN_NONE, Ordering::AcqRel) != BTN_NONE {
                    let _ = InvalidateRect(hwnd, None, false);
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let hovered = HOVERED_BTN.load(Ordering::Acquire);
                let cursor_id = if hovered != BTN_NONE {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    let _ = SetCursor(cur);
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_COMMAND => {
                let control_id = (wparam.0 & 0xFFFF) as usize;
                let notify_code = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if control_id == ID_EDIT_INPUT {
                    if notify_code == EN_SETFOCUS {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).text_field_focused = true;
                        }
                        emit_line("editing begin");
                        let _ = InvalidateRect(hwnd, None, false);
                    } else if notify_code == EN_KILLFOCUS {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).text_field_focused = false;
                        }
                        emit_line("editing end");
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                match hit_test_button(x, y) {
                    BTN_MODE => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            let new_mode = {
                                let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                                let next = match pill.mode {
                                    PillMode::Act => PillMode::Guide,
                                    PillMode::Guide => PillMode::Act,
                                };
                                pill.set_mode(next);
                                next
                            };
                            emit_line(match new_mode {
                                PillMode::Act => "mode act",
                                PillMode::Guide => "mode guide",
                            });
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                    BTN_SPEED => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            let wire = {
                                let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                                pill.cycle_speed();
                                pill.speed_wire_name()
                            };
                            emit_line(&format!("speed {wire}"));
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                    BTN_ALLOW => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).confirm_banner = None;
                        }
                        emit_line("confirm");
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                    BTN_STOP => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).confirm_banner = None;
                        }
                        emit_line("stop");
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                    BTN_LAUNCHER => {
                        emit_line("open_launcher");
                    }
                    BTN_HIDE => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).visible = false;
                        }
                        emit_line("hotkey toggle");
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    _ => {
                        if INPUT_RECT.contains(x, y) {
                            let raw = EDIT_HWND.load(Ordering::Acquire);
                            if raw != 0 {
                                let _ = SetFocus(HWND(raw as *mut std::ffi::c_void));
                            }
                        } else {
                            let _ = ReleaseCapture();
                            let _ = SendMessageW(
                                hwnd,
                                WM_NCLBUTTONDOWN,
                                WPARAM(HTCAPTION as usize),
                                LPARAM(0),
                            );
                        }
                    }
                }
                LRESULT(0)
            }
            WM_EXITSIZEMOVE => {
                let mut wr = RECT::default();
                if GetWindowRect(hwnd, &mut wr).is_ok() {
                    let screen_w = GetSystemMetrics(SM_CXSCREEN).max(PILL_WIDTH);
                    let cx = (wr.left + wr.right) / 2;
                    let snapped_x = if cx < screen_w / 3 {
                        20
                    } else if cx > (screen_w * 2) / 3 {
                        screen_w - PILL_WIDTH - 20
                    } else {
                        (screen_w - PILL_WIDTH) / 2
                    };
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        snapped_x,
                        wr.top.clamp(12, 160),
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                LRESULT(0)
            }
            WM_CTLCOLOREDIT => {
                let hdc = HDC(wparam.0 as *mut std::ffi::c_void);
                SetTextColor(hdc, COLORREF(0x00FA_F7F5));
                SetBkColor(hdc, COLORREF(0x0026_1B16));
                let brush_raw = EDIT_BG_BRUSH.load(Ordering::Acquire);
                LRESULT(brush_raw)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let w = (rect.right - rect.left).max(1);
                let h = (rect.bottom - rect.top).max(1);
                paint_capsule(hwnd, hdc, w, h);
                let _ = EndPaint(hwnd, &ps);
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
