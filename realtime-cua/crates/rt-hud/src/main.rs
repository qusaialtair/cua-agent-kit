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

/// Native Windows Skydive floating pill (`WS_EX_TOPMOST | WS_EX_TOOLWINDOW |
/// WS_EX_NOACTIVATE` + `WDA_EXCLUDEFROMCAPTURE` + `NonRudeHWND=1` + Win11
/// rounded corners), event-driven via `PostMessageW(WM_HUD_WAKE)` with OS-level
/// global hotkeys (`Ctrl+Space` show/hide, `Ctrl+D` voice/text mode toggle),
/// live text steering input, Act/Guide toggle, Allow/Stop controls, and
/// drag-to-snap horizontal docking.
#[cfg(target_os = "windows")]
mod windows_hud {
    use crate::pill::{HudCommand, PillMode, PillState};
    use anyhow::Context;
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
        InvalidateRect, SelectObject, SetBkColor, SetBkMode, SetTextColor, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
        FF_DONTCARE, FW_MEDIUM, HDC, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, ReleaseCapture, SetFocus, UnregisterHotKey, MOD_CONTROL, VK_ESCAPE,
        VK_RETURN, VK_SPACE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClientRect, GetMessageW, GetSystemMetrics, GetWindowRect, GetWindowTextLengthW,
        GetWindowTextW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, RemovePropW,
        SendMessageW, SetPropW, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW,
        SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, BS_PUSHBUTTON, EN_KILLFOCUS,
        EN_SETFOCUS, ES_AUTOHSCROLL, GWLP_WNDPROC, HMENU, HTCAPTION, MSG, SM_CXSCREEN, SWP_NOACTIVATE,
        SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WINDOW_DISPLAY_AFFINITY,
        WINDOW_EX_STYLE, WINDOW_STYLE, WM_CHAR, WM_COMMAND, WM_CTLCOLOREDIT, WM_DESTROY,
        WM_EXITSIZEMOVE, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_NCLBUTTONDOWN, WM_PAINT,
        WM_SETFONT, WM_TIMER, WNDCLASSW, WNDPROC, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };

    pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x0000_0011;
    pub const WM_HUD_WAKE: u32 = 0x8001; // WM_APP + 1
    const NON_RUDE_HWND_PROP: PCWSTR = w!("NonRudeHWND");
    const HOTKEY_TOGGLE_HUD: i32 = 1;
    const HOTKEY_TOGGLE_INPUT: i32 = 2;
    const TIMER_COUNTDOWN: usize = 1;
    const PILL_WIDTH: i32 = 720;
    const PILL_HEIGHT: i32 = 78;

    const ID_EDIT_INPUT: usize = 101;
    const ID_BTN_MODE: usize = 102;
    const ID_BTN_ALLOW: usize = 103;
    const ID_BTN_STOP: usize = 104;
    const ID_BTN_HIDE: usize = 105;

    static WIN_PILL_STATE: OnceLock<Arc<Mutex<PillState>>> = OnceLock::new();
    static EDIT_HWND: AtomicIsize = AtomicIsize::new(0);
    static MODE_BTN_HWND: AtomicIsize = AtomicIsize::new(0);
    static ORIG_EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
    static EDIT_BG_BRUSH: AtomicIsize = AtomicIsize::new(0);
    static UI_FONT: AtomicIsize = AtomicIsize::new(0);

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
                28,
                PILL_WIDTH,
                PILL_HEIGHT,
                None,
                None,
                hinstance,
                None,
            )
            .context("CreateWindowExW failed for rt-hud")?;

            // Native Win11 rounded corners + NonRudeHWND + exclude from capture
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

            // Clean Segoe UI font + dark slate input brush
            let font = CreateFontW(
                -15,
                0,
                0,
                0,
                FW_MEDIUM.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                CLEARTYPE_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                w!("Segoe UI"),
            );
            UI_FONT.store(font.0 as isize, Ordering::Release);
            let edit_brush = CreateSolidBrush(COLORREF(0x0026_1B17)); // dark slate RGB(23,27,38)
            EDIT_BG_BRUSH.store(edit_brush.0 as isize, Ordering::Release);

            // Child controls along the bottom row (y=36..68)
            let edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!(""),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | ES_AUTOHSCROLL as u32),
                14,
                38,
                448,
                28,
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

            let mode_btn = create_button(hwnd, hinstance, font, "Act", 470, 36, 58, 30, ID_BTN_MODE)?;
            MODE_BTN_HWND.store(mode_btn.0 as isize, Ordering::Release);
            let _allow_btn = create_button(hwnd, hinstance, font, "Allow", 534, 36, 62, 30, ID_BTN_ALLOW)?;
            let _stop_btn = create_button(hwnd, hinstance, font, "Stop", 602, 36, 62, 30, ID_BTN_STOP)?;
            let _hide_btn = create_button(hwnd, hinstance, font, "x", 672, 36, 32, 30, ID_BTN_HIDE)?;

            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(hwnd, TIMER_COUNTDOWN, 100, None);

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
            if !font.is_invalid() {
                let _ = DeleteObject(font);
            }
            if !edit_brush.is_invalid() {
                let _ = DeleteObject(edit_brush);
            }
        }
        Ok(())
    }

    unsafe fn create_button(
        parent: HWND,
        hinstance: windows::Win32::Foundation::HMODULE,
        font: HFONT,
        title: &str,
        x: i32,
        y: i32,
        w_px: i32,
        h_px: i32,
        id: usize,
    ) -> anyhow::Result<HWND> {
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let btn = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR(wide.as_ptr()),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | BS_PUSHBUTTON as u32),
            x,
            y,
            w_px,
            h_px,
            parent,
            HMENU(id as *mut std::ffi::c_void),
            hinstance,
            None,
        )
        .context("failed creating HUD button")?;
        let _ = SendMessageW(btn, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
        Ok(btn)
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
        if msg == WM_CHAR && (wparam.0 == usize::from(VK_RETURN.0) || wparam.0 == usize::from(VK_ESCAPE.0)) {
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

    unsafe fn sync_mode_button_label(mode: PillMode) {
        let raw = MODE_BTN_HWND.load(Ordering::Acquire);
        if raw != 0 {
            let btn = HWND(raw as *mut std::ffi::c_void);
            let label = match mode {
                PillMode::Act => w!("Act"),
                PillMode::Guide => w!("Guide"),
            };
            let _ = SetWindowTextW(btn, label);
        }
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
                    let (visible, mode, quit) = {
                        let pill = state.lock().unwrap_or_else(|e| e.into_inner());
                        (pill.visible, pill.mode, pill.quit)
                    };
                    if quit {
                        PostQuitMessage(0);
                        return LRESULT(0);
                    }
                    sync_mode_button_label(mode);
                    let _ = ShowWindow(
                        hwnd,
                        if visible {
                            SW_SHOWNOACTIVATE
                        } else {
                            SW_HIDE
                        },
                    );
                    let _ = InvalidateRect(hwnd, None, true);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_COUNTDOWN {
                    if let Some(state) = WIN_PILL_STATE.get() {
                        let changed = {
                            let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(banner) = pill.confirm_banner.as_mut() {
                                if banner.tick(100) {
                                    pill.confirm_banner = None;
                                }
                                true
                            } else {
                                false
                            }
                        };
                        if changed {
                            let _ = InvalidateRect(hwnd, None, true);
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
                    let _ = InvalidateRect(hwnd, None, true);
                }
                LRESULT(0)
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
                    } else if notify_code == EN_KILLFOCUS {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).text_field_focused = false;
                        }
                        emit_line("editing end");
                    }
                    return LRESULT(0);
                }
                match control_id {
                    ID_BTN_MODE => {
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
                            sync_mode_button_label(new_mode);
                            emit_line(match new_mode {
                                PillMode::Act => "mode act",
                                PillMode::Guide => "mode guide",
                            });
                            let _ = InvalidateRect(hwnd, None, true);
                        }
                    }
                    ID_BTN_ALLOW => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).confirm_banner = None;
                        }
                        emit_line("confirm");
                        let _ = InvalidateRect(hwnd, None, true);
                    }
                    ID_BTN_STOP => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).confirm_banner = None;
                        }
                        emit_line("stop");
                        let _ = InvalidateRect(hwnd, None, true);
                    }
                    ID_BTN_HIDE => {
                        if let Some(state) = WIN_PILL_STATE.get() {
                            state.lock().unwrap_or_else(|e| e.into_inner()).visible = false;
                        }
                        emit_line("hotkey toggle");
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                // Drag the pill by its top status strip; snaps horizontally on release.
                let _ = ReleaseCapture();
                let _ = SendMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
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
                SetBkColor(hdc, COLORREF(0x0026_1B17));
                let brush_raw = EDIT_BG_BRUSH.load(Ordering::Acquire);
                LRESULT(brush_raw)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);

                // Dark obsidian background RGB(14, 18, 28) -> COLORREF 0x001C120E
                let bg_brush = CreateSolidBrush(COLORREF(0x001C_120E));
                FillRect(hdc, &rect, bg_brush);
                let _ = DeleteObject(bg_brush);

                // Top accent bar (sky blue normal, amber countdown during confirmation)
                let (header, progress_opt) = WIN_PILL_STATE
                    .get()
                    .map(|s| {
                        let p = s.lock().unwrap_or_else(|e| e.into_inner());
                        (
                            p.formatted_header(),
                            p.confirm_banner.as_ref().map(|b| b.progress()),
                        )
                    })
                    .unwrap_or_else(|| ("[ACT] Control computer".to_owned(), None));

                let bar_w = match progress_opt {
                    Some(frac) => ((rect.right as f64) * frac).round() as i32,
                    None => rect.right,
                };
                let bar_color = if progress_opt.is_some() {
                    COLORREF(0x000B_9EF5) // amber RGB(245, 158, 11)
                } else {
                    COLORREF(0x00F8_BD38) // sky-400 RGB(56, 189, 248)
                };
                let bar_rect = RECT {
                    left: 0,
                    top: 0,
                    right: bar_w.max(0),
                    bottom: 3,
                };
                let bar_brush = CreateSolidBrush(bar_color);
                FillRect(hdc, &bar_rect, bar_brush);
                let _ = DeleteObject(bar_brush);

                let font_raw = UI_FONT.load(Ordering::Acquire);
                let prev_font = if font_raw != 0 {
                    Some(SelectObject(hdc, HFONT(font_raw as *mut std::ffi::c_void)))
                } else {
                    None
                };

                let mut text_rect = RECT {
                    left: 16,
                    top: 6,
                    right: rect.right - 16,
                    bottom: 32,
                };
                let mut wide: Vec<u16> = header.encode_utf16().collect();
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(
                    hdc,
                    if progress_opt.is_some() {
                        COLORREF(0x0047_D3FC)
                    } else {
                        COLORREF(0x00FA_F7F5)
                    },
                );
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut text_rect,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                if let Some(old) = prev_font {
                    SelectObject(hdc, old);
                }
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
