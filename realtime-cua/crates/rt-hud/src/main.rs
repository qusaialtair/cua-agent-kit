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
/// WS_EX_NOACTIVATE` + `WDA_EXCLUDEFROMCAPTURE`), event-driven via
/// `PostMessageW(WM_HUD_WAKE)` with OS-level global hotkeys (`Ctrl+Space`
/// show/hide, `Ctrl+D` voice/text mode toggle).
#[cfg(target_os = "windows")]
mod windows_hud {
    use crate::pill::{HudCommand, PillState};
    use anyhow::Context;
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, InvalidateRect,
        SetBkMode, SetTextColor, DT_CENTER, DT_SINGLELINE, DT_VCENTER, PAINTSTRUCT, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, MOD_CONTROL, VK_SPACE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetMessageW, GetSystemMetrics, PostMessageW, PostQuitMessage, RegisterClassW,
        SetWindowDisplayAffinity, ShowWindow, TranslateMessage, MSG, SM_CXSCREEN, SW_HIDE,
        SW_SHOWNOACTIVATE, WINDOW_DISPLAY_AFFINITY, WINDOW_EX_STYLE, WM_DESTROY, WM_HOTKEY,
        WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    pub const WDA_EXCLUDE_FROM_CAPTURE: u32 = 0x0000_0011;
    pub const WM_HUD_WAKE: u32 = 0x8001; // WM_APP + 1
    const HOTKEY_TOGGLE_HUD: i32 = 1;
    const HOTKEY_TOGGLE_INPUT: i32 = 2;
    const PILL_WIDTH: i32 = 680;
    const PILL_HEIGHT: i32 = 64;

    static WIN_PILL_STATE: OnceLock<Arc<Mutex<PillState>>> = OnceLock::new();

    pub fn run() -> anyhow::Result<()> {
        let state = Arc::new(Mutex::new(PillState::default()));
        let _ = WIN_PILL_STATE.set(Arc::clone(&state));
        let hwnd_raw = Arc::new(AtomicIsize::new(0));

        unsafe {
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
                PCWSTR::null(),
                WS_POPUP,
                x,
                34,
                PILL_WIDTH,
                PILL_HEIGHT,
                None,
                None,
                hinstance,
                None,
            )
            .context("CreateWindowExW failed for rt-hud")?;

            let _ = SetWindowDisplayAffinity(
                hwnd,
                WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDE_FROM_CAPTURE),
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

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

            let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE_HUD);
            let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE_INPUT);
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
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
                    let _ = InvalidateRect(hwnd, None, true);
                }
                LRESULT(0)
            }
            WM_HOTKEY => {
                if let Some(state) = WIN_PILL_STATE.get() {
                    let id = wparam.0 as i32;
                    let mut pill = state.lock().unwrap_or_else(|e| e.into_inner());
                    if id == HOTKEY_TOGGLE_HUD {
                        pill.toggle_visibility();
                        println!("hotkey toggle");
                        let _ = std::io::stdout().flush();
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
                        println!("hotkey toggle_input");
                        let _ = std::io::stdout().flush();
                    }
                    let _ = InvalidateRect(hwnd, None, true);
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                // Dark slate background RGB(14, 18, 28) -> COLORREF 0x001C120E
                let bg_brush = CreateSolidBrush(COLORREF(0x001C_120E));
                FillRect(hdc, &rect, bg_brush);
                let _ = DeleteObject(bg_brush);

                let header = WIN_PILL_STATE
                    .get()
                    .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).formatted_header())
                    .unwrap_or_else(|| "Control computer".to_owned());
                let mut wide: Vec<u16> = header.encode_utf16().collect();
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(0x00FA_F7F5));
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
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
