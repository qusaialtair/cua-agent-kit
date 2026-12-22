// SPDX-License-Identifier: MIT

//! macOS click-through transparent annotation overlay.
//!
//! Configures a fullscreen borderless `NSWindow` with:
//! - `ignoresMouseEvents = true` (click-through everywhere except hover-`X`)
//! - `NSWindowSharingNone` (`0`) so ScreenCaptureKit never feeds the agent's
//!   own annotations back to the vision model
//! - Floating borderless transparent level (`NSScreenSaverWindowLevel - 1`)
//!   across active Spaces
//! - Custom `RealtimeCuaOverlayView` (`NSView` subclass) drawing every
//!   `OverlayItem`, smooth virtual cursor, and expanding click ripple via
//!   native AppKit `NSBezierPath` + `NSColor`.

use crate::scene::{parse_hex_rgba, OverlayItem, OverlayScene};
use crate::OverlayBackend;
use objc2::mutability::MainThreadOnly;
use objc2::runtime::AnyObject;
use objc2_app_kit::NSView;
use objc2::{class, declare_class, msg_send, ClassType, DeclaredClass};
use objc2_app_kit as _;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use rt_core::{OverlayCommand, Point2D};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// `NSWindowSharingNone` — excludes the overlay window from ScreenCaptureKit.
pub const NS_WINDOW_SHARING_NONE: u64 = 0;

/// `NSScreenSaverWindowLevel - 1` — sits above normal apps and menus.
pub const OVERLAY_WINDOW_LEVEL: i64 = 999;

/// Normalized hit radius for the upper-left hover-`X` dismiss badge.
pub const DISMISS_HIT_RADIUS_NORM: f64 = 0.025;

/// Shared active scene read by `RealtimeCuaOverlayView::drawRect:`.
static ACTIVE_SCENE: OnceLock<Mutex<Option<Arc<Mutex<OverlayScene>>>>> = OnceLock::new();

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

declare_class!(
    struct RealtimeCuaOverlayView;

    unsafe impl ClassType for RealtimeCuaOverlayView {
        type Super = NSView;
        type Mutability = MainThreadOnly;
        const NAME: &'static str = "RealtimeCuaOverlayView";
    }

    impl DeclaredClass for RealtimeCuaOverlayView {}

    unsafe impl RealtimeCuaOverlayView {
        #[method(isFlipped)]
        fn is_flipped(&self) -> bool {
            // Top-left origin matching normalized screen coordinates [0.0, 1.0].
            true
        }

        #[method(drawRect:)]
        fn draw_rect(&self, dirty: NSRect) {
            let Some(holder) = ACTIVE_SCENE.get() else {
                return;
            };
            let Some(scene_arc) = holder.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
                return;
            };
            let scene = scene_arc.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let now_ms = now_epoch_ms();
            let w = dirty.size.width.max(1.0);
            let h = dirty.size.height.max(1.0);
            let min_dim = w.min(h);

            for (_id, item) in scene.items() {
                match item {
                    OverlayItem::Circle {
                        center,
                        radius,
                        color,
                    } => {
                        let r = (*radius * min_dim).max(4.0);
                        let rect = NSRect {
                            origin: NSPoint {
                                x: center.x * w - r,
                                y: center.y * h - r,
                            },
                            size: NSSize {
                                width: r * 2.0,
                                height: r * 2.0,
                            },
                        };
                        let (cr, cg, cb, ca) = parse_hex_rgba(color);
                        unsafe {
                            stroke_oval(rect, 3.0, (cr, cg, cb, ca));
                        }
                    }
                    OverlayItem::Rect {
                        top_left,
                        width,
                        height,
                        color,
                    } => {
                        let rect = NSRect {
                            origin: NSPoint {
                                x: top_left.x * w,
                                y: top_left.y * h,
                            },
                            size: NSSize {
                                width: width * w,
                                height: height * h,
                            },
                        };
                        unsafe {
                            stroke_rect(rect, 3.0, parse_hex_rgba(color));
                        }
                    }
                    OverlayItem::Arrow { from, to, color } => {
                        unsafe {
                            stroke_line(
                                NSPoint {
                                    x: from.x * w,
                                    y: from.y * h,
                                },
                                NSPoint {
                                    x: to.x * w,
                                    y: to.y * h,
                                },
                                3.0,
                                parse_hex_rgba(color),
                            );
                        }
                    }
                    OverlayItem::Polyline { points, color } => {
                        let rgba = parse_hex_rgba(color);
                        for pair in points.windows(2) {
                            unsafe {
                                stroke_line(
                                    NSPoint {
                                        x: pair[0].x * w,
                                        y: pair[0].y * h,
                                    },
                                    NSPoint {
                                        x: pair[1].x * w,
                                        y: pair[1].y * h,
                                    },
                                    3.0,
                                    rgba,
                                );
                            }
                        }
                    }
                    OverlayItem::Label {
                        at,
                        text,
                        bg_color,
                        fg_color,
                    } => {
                        let pill_w = ((text.chars().count().clamp(4, 36) as f64) * 8.0 + 24.0)
                            .min(360.0);
                        let rect = NSRect {
                            origin: NSPoint {
                                x: at.x * w,
                                y: at.y * h,
                            },
                            size: NSSize {
                                width: pill_w,
                                height: 26.0,
                            },
                        };
                        unsafe {
                            fill_rounded_rect(rect, 8.0, parse_hex_rgba(bg_color));
                            stroke_rect(rect, 1.0, parse_hex_rgba(fg_color));
                        }
                    }
                }
            }

            // Expanding click ripples
            for (center, radius_norm, alpha, color) in scene.active_ripples(now_ms) {
                let (cr, cg, cb, _) = parse_hex_rgba(&color);
                let r = (radius_norm * min_dim).max(3.0);
                let rect = NSRect {
                    origin: NSPoint {
                        x: center.x * w - r,
                        y: center.y * h - r,
                    },
                    size: NSSize {
                        width: r * 2.0,
                        height: r * 2.0,
                    },
                };
                unsafe {
                    stroke_oval(rect, 2.5, (cr, cg, cb, alpha));
                }
            }

            // Smooth interpolated virtual cursor
            if let Some(pos) = scene.cursor_position_at(now_ms) {
                let rect = NSRect {
                    origin: NSPoint {
                        x: pos.x * w - 6.0,
                        y: pos.y * h - 6.0,
                    },
                    size: NSSize {
                        width: 12.0,
                        height: 12.0,
                    },
                };
                unsafe {
                    fill_oval(rect, parse_hex_rgba(&scene.theme.accent_color));
                    stroke_oval(rect, 1.5, (1.0, 1.0, 1.0, 0.95));
                }
            }
        }
    }
);

unsafe fn set_ns_color((r, g, b, a): (f64, f64, f64, f64)) {
    let color: *mut AnyObject = msg_send![
        class!(NSColor),
        colorWithCalibratedRed: r
        green: g
        blue: b
        alpha: a
    ];
    if !color.is_null() {
        let _: () = msg_send![color, set];
    }
}

unsafe fn stroke_oval(rect: NSRect, width: f64, rgba: (f64, f64, f64, f64)) {
    set_ns_color(rgba);
    let path: *mut AnyObject = msg_send![class!(NSBezierPath), bezierPathWithOvalInRect: rect];
    if !path.is_null() {
        let _: () = msg_send![path, setLineWidth: width];
        let _: () = msg_send![path, stroke];
    }
}

unsafe fn fill_oval(rect: NSRect, rgba: (f64, f64, f64, f64)) {
    set_ns_color(rgba);
    let path: *mut AnyObject = msg_send![class!(NSBezierPath), bezierPathWithOvalInRect: rect];
    if !path.is_null() {
        let _: () = msg_send![path, fill];
    }
}

unsafe fn stroke_rect(rect: NSRect, width: f64, rgba: (f64, f64, f64, f64)) {
    set_ns_color(rgba);
    let path: *mut AnyObject = msg_send![class!(NSBezierPath), bezierPathWithRect: rect];
    if !path.is_null() {
        let _: () = msg_send![path, setLineWidth: width];
        let _: () = msg_send![path, stroke];
    }
}

unsafe fn fill_rounded_rect(rect: NSRect, radius: f64, rgba: (f64, f64, f64, f64)) {
    set_ns_color(rgba);
    let path: *mut AnyObject = msg_send![
        class!(NSBezierPath),
        bezierPathWithRoundedRect: rect
        xRadius: radius
        yRadius: radius
    ];
    if !path.is_null() {
        let _: () = msg_send![path, fill];
    }
}

unsafe fn stroke_line(from: NSPoint, to: NSPoint, width: f64, rgba: (f64, f64, f64, f64)) {
    set_ns_color(rgba);
    let path: *mut AnyObject = msg_send![class!(NSBezierPath), bezierPath];
    if !path.is_null() {
        let _: () = msg_send![path, setLineWidth: width];
        let _: () = msg_send![path, moveToPoint: from];
        let _: () = msg_send![path, lineToPoint: to];
        let _: () = msg_send![path, stroke];
    }
}

pub struct MacosOverlayHost {
    scene: Arc<Mutex<OverlayScene>>,
}

impl MacosOverlayHost {
    pub fn new() -> Self {
        let scene = Arc::new(Mutex::new(OverlayScene::default()));
        let slot = ACTIVE_SCENE.get_or_init(|| Mutex::new(None));
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&scene));
        Self { scene }
    }

    pub fn snapshot(&self) -> OverlayScene {
        self.scene.lock().unwrap().clone()
    }

    /// Updates the virtual cursor target with cubic ease-out glide animation.
    pub fn set_cursor_target(&self, to: Point2D, now_ms: u64, glide_ms: u64) {
        let mut scene = self.scene.lock().unwrap();
        scene.set_cursor_target(to, now_ms, glide_ms);
    }

    /// Triggers an expanding click ripple animation at `at`.
    pub fn trigger_click_ripple(&self, at: Point2D, now_ms: u64) {
        let mut scene = self.scene.lock().unwrap();
        scene.trigger_click_ripple(at, now_ms);
    }

    /// Returns `true` when the pointer is hovering an annotation's upper-left
    /// dismiss `X`, meaning `NSWindow::setIgnoresMouseEvents(false)` should be
    /// temporarily enabled so the user can dismiss without clicking through.
    pub fn should_accept_mouse_at(&self, cursor_norm: Point2D) -> bool {
        let scene = self.scene.lock().unwrap();
        scene
            .hit_test_dismiss(cursor_norm, DISMISS_HIT_RADIUS_NORM)
            .is_some()
    }

    /// Creates and orders front a fullscreen borderless transparent AppKit
    /// overlay `NSWindow` backed by `RealtimeCuaOverlayView`.
    ///
    /// # Safety
    /// Must be called on the macOS main thread after `NSApplication` init.
    pub unsafe fn create_fullscreen_window(&self) -> Option<*mut AnyObject> {
        let screen: *mut AnyObject = msg_send![class!(NSScreen), mainScreen];
        if screen.is_null() {
            return None;
        }
        let frame: NSRect = msg_send![screen, frame];
        let allocated: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        // NSWindowStyleMaskBorderless = 0, NSBackingStoreBuffered = 2
        let window: *mut AnyObject = msg_send![
            allocated,
            initWithContentRect: frame
            styleMask: 0u64
            backing: 2u64
            defer: false
        ];
        if window.is_null() {
            return None;
        }
        Self::configure_overlay_window(window);
        let view_alloc: *mut AnyObject = msg_send![RealtimeCuaOverlayView::class(), alloc];
        let view: *mut AnyObject = msg_send![view_alloc, initWithFrame: frame];
        if !view.is_null() {
            let _: () = msg_send![window, setContentView: view];
        }
        let _: () = msg_send![window, orderFrontRegardless];
        Some(window)
    }

    /// Applies Skydive's transparent click-through `NSWindowSharingNone` flags
    /// to an AppKit `NSWindow*` on the main thread.
    ///
    /// # Safety
    /// `window` must be a valid non-null `NSWindow*` pointer and this must be
    /// called on the macOS main thread.
    pub unsafe fn configure_overlay_window(window: *mut AnyObject) {
        if window.is_null() {
            return;
        }
        let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
        let _: () = msg_send![window, setOpaque: false];
        let _: () = msg_send![window, setBackgroundColor: clear];
        let _: () = msg_send![window, setHasShadow: false];
        let _: () = msg_send![window, setIgnoresMouseEvents: true];
        let _: () = msg_send![window, setSharingType: NS_WINDOW_SHARING_NONE];
        let _: () = msg_send![window, setLevel: OVERLAY_WINDOW_LEVEL];
        // CanJoinAllSpaces | Stationary | FullScreenAuxiliary
        let collection_behavior: u64 = 1 | (1 << 4) | (1 << 8);
        let _: () = msg_send![window, setCollectionBehavior: collection_behavior];
    }
}

impl Default for MacosOverlayHost {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayBackend for MacosOverlayHost {
    fn apply(&self, cmd: OverlayCommand) {
        let mut scene = self.scene.lock().unwrap();
        scene.apply(cmd);
        tracing::debug!(items = scene.len(), "macos overlay scene updated");
    }

    fn clear(&self) {
        let mut scene = self.scene.lock().unwrap();
        scene.apply(OverlayCommand::ClearAll);
    }

    fn move_virtual_cursor(&self, to: Point2D, glide_ms: u64) {
        self.set_cursor_target(to, now_epoch_ms(), glide_ms);
    }

    fn pulse_click(&self, at: Point2D) {
        self.trigger_click_ripple(at, now_epoch_ms());
    }
}
