// SPDX-License-Identifier: MIT

//! Software-rendered virtual desktop with interactive widgets, cursor tracking,
//! BGRA framebuffer output, and `OverlayScene` annotation rasterization.

use rt_core::{
    frame_digest, ActionSpeed, CaptureGeometry, FramePacket, Modifier, MouseButton,
    ObservationRing, OverlayCommand, Point2D,
};
use rt_input::{ActiveInputError, DesktopInput, HeldInputLedger};
use rt_orchestrator::OverlaySink;
use rt_overlay::scene::{OverlayItem, OverlayScene};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WidgetKind {
    Button,
    TextInput,
    Checkbox,
    Label,
}

#[derive(Clone, Debug)]
pub struct Widget {
    pub id: String,
    pub kind: WidgetKind,
    pub label: String,
    /// Normalized bounds in `[0.0, 1.0]`.
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub value: String,
    pub clicks: u32,
    pub checked: bool,
    pub focused: bool,
}

impl Widget {
    pub fn contains(&self, nx: f64, ny: f64) -> bool {
        nx >= self.x && nx <= self.x + self.w && ny >= self.y && ny <= self.y + self.h
    }

    pub fn center(&self) -> Point2D {
        Point2D::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

#[derive(Clone, Debug)]
pub struct DesktopState {
    pub width: u32,
    pub height: u32,
    pub cursor_x: f64,
    pub cursor_y: f64,
    pub scroll_y: i32,
    pub widgets: Vec<Widget>,
    pub overlay: OverlayScene,
    pub key_log: Vec<String>,
    pub hotkey_log: Vec<String>,
    pub release_all_count: u8,
    pub last_typed: String,
    pub status_banner: String,
}

impl DesktopState {
    /// Builds a realistic default "Open Skydive Demo Form" desktop scene.
    pub fn demo(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            cursor_x: 0.5,
            cursor_y: 0.5,
            scroll_y: 0,
            widgets: vec![
                Widget {
                    id: "title".into(),
                    kind: WidgetKind::Label,
                    label: "Open Skydive Virtual Workspace".into(),
                    x: 0.08,
                    y: 0.10,
                    w: 0.84,
                    h: 0.10,
                    value: String::new(),
                    clicks: 0,
                    checked: false,
                    focused: false,
                },
                Widget {
                    id: "email_input".into(),
                    kind: WidgetKind::TextInput,
                    label: "Email".into(),
                    x: 0.12,
                    y: 0.30,
                    w: 0.56,
                    h: 0.12,
                    value: String::new(),
                    clicks: 0,
                    checked: false,
                    focused: false,
                },
                Widget {
                    id: "terms_checkbox".into(),
                    kind: WidgetKind::Checkbox,
                    label: "Accept terms".into(),
                    x: 0.12,
                    y: 0.49,
                    w: 0.06,
                    h: 0.10,
                    value: String::new(),
                    clicks: 0,
                    checked: false,
                    focused: false,
                },
                Widget {
                    id: "submit_btn".into(),
                    kind: WidgetKind::Button,
                    label: "Submit".into(),
                    x: 0.12,
                    y: 0.68,
                    w: 0.24,
                    h: 0.13,
                    value: String::new(),
                    clicks: 0,
                    checked: false,
                    focused: false,
                },
                Widget {
                    id: "cancel_btn".into(),
                    kind: WidgetKind::Button,
                    label: "Cancel".into(),
                    x: 0.42,
                    y: 0.68,
                    w: 0.22,
                    h: 0.13,
                    value: String::new(),
                    clicks: 0,
                    checked: false,
                    focused: false,
                },
            ],
            overlay: OverlayScene::default(),
            key_log: Vec::new(),
            hotkey_log: Vec::new(),
            release_all_count: 0,
            last_typed: String::new(),
            status_banner: "ready".into(),
        }
    }

    pub fn widget(&self, id: &str) -> Option<&Widget> {
        self.widgets.iter().find(|w| w.id == id)
    }

    pub fn widget_mut(&mut self, id: &str) -> Option<&mut Widget> {
        self.widgets.iter_mut().find(|w| w.id == id)
    }

    /// Renders the current UI state + `OverlayScene` into a tightly packed BGRA buffer.
    pub fn render_bgra(&self) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let mut buf = vec![0u8; w * h * 4];

        // Slate background (#161B24)
        fill_rect(&mut buf, w, h, 0, 0, w, h, [0x24, 0x1B, 0x16, 0xFF]);

        // Window frame (#222938)
        let wx0 = (0.05 * w as f64) as usize;
        let wy0 = (0.06 * h as f64) as usize;
        let wx1 = (0.95 * w as f64) as usize;
        let wy1 = (0.94 * h as f64) as usize;
        fill_rect(&mut buf, w, h, wx0, wy0, wx1, wy1, [0x38, 0x29, 0x22, 0xFF]);
        stroke_rect(&mut buf, w, h, wx0, wy0, wx1, wy1, 2, [0x60, 0x4E, 0x40, 0xFF]);

        // Scroll indicator bar on right edge
        let scroll_norm = (self.scroll_y.clamp(-1000, 1000) + 1000) as f64 / 2000.0;
        let thumb_y = (wy0 + 8) + ((wy1 - wy0 - 36) as f64 * scroll_norm) as usize;
        fill_rect(
            &mut buf,
            w,
            h,
            wx1.saturating_sub(10),
            thumb_y,
            wx1.saturating_sub(4),
            thumb_y + 24,
            [0xB0, 0x90, 0x70, 0xFF],
        );

        // Render widgets
        for widget in &self.widgets {
            let x0 = (widget.x * w as f64) as usize;
            let y0 = (widget.y * h as f64) as usize;
            let x1 = ((widget.x + widget.w) * w as f64) as usize;
            let y1 = ((widget.y + widget.h) * h as f64) as usize;

            match widget.kind {
                WidgetKind::Label => {
                    fill_rect(&mut buf, w, h, x0, y0, x1, y1, [0x44, 0x33, 0x2A, 0xFF]);
                }
                WidgetKind::TextInput => {
                    fill_rect(&mut buf, w, h, x0, y0, x1, y1, [0x14, 0x10, 0x0D, 0xFF]);
                    let border = if widget.focused {
                        [0xF8, 0xBD, 0x38, 0xFF] // sky blue focus ring
                    } else {
                        [0x70, 0x60, 0x55, 0xFF]
                    };
                    stroke_rect(&mut buf, w, h, x0, y0, x1, y1, 2, border);
                    // Draw a visual bar proportional to typed text length so pixel digest changes
                    let text_px = (widget.value.len() * 7).min(x1.saturating_sub(x0 + 12));
                    if text_px > 0 {
                        fill_rect(
                            &mut buf,
                            w,
                            h,
                            x0 + 6,
                            y0 + 10,
                            x0 + 6 + text_px,
                            y1.saturating_sub(10),
                            [0xFA, 0xF7, 0xF5, 0xFF],
                        );
                    }
                }
                WidgetKind::Checkbox => {
                    fill_rect(&mut buf, w, h, x0, y0, x1, y1, [0x1C, 0x16, 0x12, 0xFF]);
                    stroke_rect(&mut buf, w, h, x0, y0, x1, y1, 2, [0xA0, 0x90, 0x80, 0xFF]);
                    if widget.checked {
                        fill_rect(
                            &mut buf,
                            w,
                            h,
                            x0 + 6,
                            y0 + 6,
                            x1.saturating_sub(6),
                            y1.saturating_sub(6),
                            [0x81, 0xB9, 0x10, 0xFF], // emerald
                        );
                    }
                }
                WidgetKind::Button => {
                    let color = if widget.clicks > 0 {
                        [0x5E, 0xC5, 0x22, 0xFF] // pressed green tint
                    } else if widget.id == "submit_btn" {
                        [0xEB, 0x63, 0x25, 0xFF] // primary blue
                    } else {
                        [0x5C, 0x4A, 0x40, 0xFF] // neutral
                    };
                    fill_rect(&mut buf, w, h, x0, y0, x1, y1, color);
                    stroke_rect(&mut buf, w, h, x0, y0, x1, y1, 2, [0xFA, 0xF7, 0xF5, 0xFF]);
                }
            }
        }

        // Software-rasterize Guide Mode OverlayScene annotations
        for (_id, item) in self.overlay.items() {
            match item {
                OverlayItem::Circle {
                    center, radius, ..
                } => {
                    let cx = (center.x * w as f64) as i32;
                    let cy = (center.y * h as f64) as i32;
                    let r = (radius * w.min(h) as f64) as i32;
                    draw_circle_ring(&mut buf, w, h, cx, cy, r, [0xF8, 0xBD, 0x38, 0xFF]);
                }
                OverlayItem::Rect {
                    top_left,
                    width,
                    height,
                    ..
                } => {
                    let x0 = (top_left.x * w as f64) as usize;
                    let y0 = (top_left.y * h as f64) as usize;
                    let x1 = ((top_left.x + width) * w as f64) as usize;
                    let y1 = ((top_left.y + height) * h as f64) as usize;
                    stroke_rect(&mut buf, w, h, x0, y0, x1, y1, 3, [0xF8, 0xBD, 0x38, 0xFF]);
                }
                OverlayItem::Arrow { from, to, .. } => {
                    draw_line(
                        &mut buf,
                        w,
                        h,
                        (from.x * w as f64) as i32,
                        (from.y * h as f64) as i32,
                        (to.x * w as f64) as i32,
                        (to.y * h as f64) as i32,
                        [0x38, 0xBD, 0xF8, 0xFF],
                    );
                }
                OverlayItem::Polyline { points, .. } => {
                    for pair in points.windows(2) {
                        draw_line(
                            &mut buf,
                            w,
                            h,
                            (pair[0].x * w as f64) as i32,
                            (pair[0].y * h as f64) as i32,
                            (pair[1].x * w as f64) as i32,
                            (pair[1].y * h as f64) as i32,
                            [0x38, 0xBD, 0xF8, 0xFF],
                        );
                    }
                }
                OverlayItem::Label { at, text, .. } => {
                    let x0 = (at.x * w as f64) as usize;
                    let y0 = (at.y * h as f64) as usize;
                    let badge_w = (text.len() * 6 + 12).min(w.saturating_sub(x0));
                    fill_rect(
                        &mut buf,
                        w,
                        h,
                        x0,
                        y0,
                        x0 + badge_w,
                        (y0 + 18).min(h),
                        [0x18, 0x13, 0x11, 0xFF],
                    );
                    stroke_rect(
                        &mut buf,
                        w,
                        h,
                        x0,
                        y0,
                        x0 + badge_w,
                        (y0 + 18).min(h),
                        1,
                        [0xF8, 0xBD, 0x38, 0xFF],
                    );
                }
            }
        }

        // Draw cursor crosshair
        let cx = (self.cursor_x * w as f64) as i32;
        let cy = (self.cursor_y * h as f64) as i32;
        draw_line(&mut buf, w, h, cx - 8, cy, cx + 8, cy, [0x00, 0xE5, 0xFF, 0xFF]);
        draw_line(&mut buf, w, h, cx, cy - 8, cx, cy + 8, [0x00, 0xE5, 0xFF, 0xFF]);

        buf
    }
}

/// Thread-safe handle to the simulated desktop framebuffer and `ObservationRing`.
#[derive(Clone)]
pub struct VirtualDesktop {
    state: Arc<Mutex<DesktopState>>,
    ring: Arc<ObservationRing>,
    seq: Arc<AtomicU64>,
    ledger: Arc<HeldInputLedger>,
}

impl VirtualDesktop {
    pub fn new(width: u32, height: u32, ring: Arc<ObservationRing>) -> Self {
        let desktop = Self {
            state: Arc::new(Mutex::new(DesktopState::demo(width, height))),
            ring,
            seq: Arc::new(AtomicU64::new(0)),
            ledger: Arc::new(HeldInputLedger::new()),
        };
        desktop.publish_frame();
        desktop
    }

    pub fn snapshot(&self) -> DesktopState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn ledger(&self) -> Arc<HeldInputLedger> {
        Arc::clone(&self.ledger)
    }

    pub fn input(&self) -> VirtualDesktopInput {
        VirtualDesktopInput {
            desktop: self.clone(),
        }
    }

    pub fn overlay_sink(&self) -> VirtualOverlaySink {
        VirtualOverlaySink {
            desktop: self.clone(),
        }
    }

    /// Forces a fresh render and pushes the resulting `FramePacket` into `ObservationRing`.
    pub fn publish_frame(&self) -> FramePacket {
        let (width, height, bgra) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (guard.width, guard.height, guard.render_bgra())
        };
        let digest = frame_digest(&bgra);
        let sequence = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        let pkt = FramePacket {
            sequence,
            captured_at: now,
            received_at: now,
            width,
            height,
            geometry: CaptureGeometry {
                output_width: width,
                output_height: height,
                native_width: f64::from(width),
                native_height: f64::from(height),
            },
            digest,
            bgra: Arc::new(bgra),
        };
        let meta = self.ring.publish_frame(
            pkt.width,
            pkt.height,
            pkt.geometry,
            pkt.digest,
            Arc::clone(&pkt.bgra),
            pkt.captured_at,
        );
        FramePacket {
            sequence: meta.sequence,
            ..pkt
        }
    }

    /// Simulates an external background window change (used for stale-speculation tests).
    pub fn mutate_external_banner(&self, banner: &str) -> FramePacket {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.status_banner = banner.to_owned();
            if let Some(lbl) = guard.widget_mut("title") {
                lbl.label = banner.to_owned();
            }
            if let Some(btn) = guard.widget_mut("submit_btn") {
                btn.clicks += 1;
            }
        }
        self.publish_frame()
    }
}

pub struct VirtualDesktopInput {
    desktop: VirtualDesktop,
}

impl DesktopInput for VirtualDesktopInput {
    fn move_cursor(&self, x: f64, y: f64, _speed: ActionSpeed) -> Result<(), ActiveInputError> {
        {
            let mut g = self.desktop.state.lock().unwrap_or_else(|e| e.into_inner());
            g.cursor_x = (x / f64::from(g.width)).clamp(0.0, 1.0);
            g.cursor_y = (y / f64::from(g.height)).clamp(0.0, 1.0);
        }
        self.desktop.publish_frame();
        Ok(())
    }

    fn click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        count: u8,
        _speed: ActionSpeed,
    ) -> Result<(), ActiveInputError> {
        self.desktop.ledger.record_button_down(button);
        {
            let mut g = self.desktop.state.lock().unwrap_or_else(|e| e.into_inner());
            let nx = (x / f64::from(g.width)).clamp(0.0, 1.0);
            let ny = (y / f64::from(g.height)).clamp(0.0, 1.0);
            g.cursor_x = nx;
            g.cursor_y = ny;

            // Hover-dismiss overlay handle if clicked near upper-left corner
            if let Some(id) = g.overlay.hit_test_dismiss(Point2D::new(nx, ny), 0.03) {
                g.overlay.apply(OverlayCommand::Dismiss { id });
            }

            let mut clicked_id = None;
            for w in &mut g.widgets {
                let hit = w.contains(nx, ny);
                w.focused = hit && w.kind == WidgetKind::TextInput;
                if hit {
                    w.clicks += u32::from(count.max(1));
                    if w.kind == WidgetKind::Checkbox {
                        w.checked = !w.checked;
                    }
                    clicked_id = Some(w.id.clone());
                }
            }
            if let Some(id) = clicked_id {
                g.status_banner = format!("clicked:{id}");
            }
        }
        self.desktop.ledger.record_button_up(button);
        self.desktop.publish_frame();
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
        self.desktop.ledger.record_button_down(button);
        self.move_cursor(to_x, to_y, speed)?;
        self.desktop.ledger.record_button_up(button);
        Ok(())
    }

    fn scroll(&self, _delta_x: i32, delta_y: i32) -> Result<(), ActiveInputError> {
        {
            let mut g = self.desktop.state.lock().unwrap_or_else(|e| e.into_inner());
            g.scroll_y = g.scroll_y.saturating_add(delta_y);
        }
        self.desktop.publish_frame();
        Ok(())
    }

    fn key_press(&self, key: &str) -> Result<(), ActiveInputError> {
        self.desktop.ledger.record_key_down(key);
        {
            let mut g = self.desktop.state.lock().unwrap_or_else(|e| e.into_inner());
            g.key_log.push(key.to_owned());
            if key.eq_ignore_ascii_case("backspace") {
                for w in &mut g.widgets {
                    if w.focused {
                        w.value.pop();
                    }
                }
            }
        }
        self.desktop.ledger.record_key_up(key);
        self.desktop.publish_frame();
        Ok(())
    }

    fn key_hold(&self, key: &str, down: bool) -> Result<(), ActiveInputError> {
        if down {
            self.desktop.ledger.record_key_down(key);
            if let Ok(m) = parse_modifier(key) {
                self.desktop.ledger.record_modifier_down(m);
            }
        } else {
            self.desktop.ledger.record_key_up(key);
            if let Ok(m) = parse_modifier(key) {
                self.desktop.ledger.record_modifier_up(m);
            }
        }
        Ok(())
    }

    fn hotkey(&self, modifiers: &[Modifier], key: &str) -> Result<(), ActiveInputError> {
        for &m in modifiers {
            self.desktop.ledger.record_modifier_down(m);
        }
        self.desktop.ledger.record_key_down(key);
        {
            let mut g = self.desktop.state.lock().unwrap_or_else(|e| e.into_inner());
            g.hotkey_log.push(format!("{modifiers:?}+{key}"));
        }
        self.desktop.ledger.record_key_up(key);
        for &m in modifiers {
            self.desktop.ledger.record_modifier_up(m);
        }
        self.desktop.publish_frame();
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), ActiveInputError> {
        {
            let mut g = self.desktop.state.lock().unwrap_or_else(|e| e.into_inner());
            g.last_typed = text.to_owned();
            for w in &mut g.widgets {
                if w.focused {
                    w.value.push_str(text);
                }
            }
        }
        self.desktop.publish_frame();
        Ok(())
    }

    fn release_all(&self) -> Result<(), ActiveInputError> {
        let _ = self.desktop.ledger.drain_all();
        let mut g = self.desktop.state.lock().unwrap_or_else(|e| e.into_inner());
        g.release_all_count += 1;
        Ok(())
    }

    fn held_modifiers(&self) -> Vec<Modifier> {
        self.desktop.ledger.snapshot_modifiers()
    }
}

pub struct VirtualOverlaySink {
    desktop: VirtualDesktop,
}

impl OverlaySink for VirtualOverlaySink {
    fn apply_overlay(&self, cmd: OverlayCommand) {
        {
            let mut g = self.desktop.state.lock().unwrap_or_else(|e| e.into_inner());
            g.overlay.apply(cmd);
        }
        self.desktop.publish_frame();
    }
}

fn parse_modifier(name: &str) -> Result<Modifier, ()> {
    match name.to_ascii_lowercase().as_str() {
        "cmd" | "super" | "meta" | "win" => Ok(Modifier::Meta),
        "ctrl" | "control" => Ok(Modifier::Control),
        "alt" | "option" => Ok(Modifier::Alt),
        "shift" => Ok(Modifier::Shift),
        _ => Err(()),
    }
}

fn fill_rect(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    bgra: [u8; 4],
) {
    let rx0 = x0.min(w);
    let rx1 = x1.min(w);
    let ry0 = y0.min(h);
    let ry1 = y1.min(h);
    for y in ry0..ry1 {
        let row = y * w * 4;
        for x in rx0..rx1 {
            let idx = row + x * 4;
            buf[idx..idx + 4].copy_from_slice(&bgra);
        }
    }
}

fn stroke_rect(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    t: usize,
    bgra: [u8; 4],
) {
    fill_rect(buf, w, h, x0, y0, x1, y0 + t, bgra);
    fill_rect(buf, w, h, x0, y1.saturating_sub(t), x1, y1, bgra);
    fill_rect(buf, w, h, x0, y0, x0 + t, y1, bgra);
    fill_rect(buf, w, h, x1.saturating_sub(t), y0, x1, y1, bgra);
}

fn put_px(buf: &mut [u8], w: usize, h: usize, x: i32, y: i32, bgra: [u8; 4]) {
    if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
        let idx = (y as usize * w + x as usize) * 4;
        buf[idx..idx + 4].copy_from_slice(&bgra);
    }
}

fn draw_line(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    bgra: [u8; 4],
) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        let x = (x0 as f64 + (x1 - x0) as f64 * t).round() as i32;
        let y = (y0 as f64 + (y1 - y0) as f64 * t).round() as i32;
        put_px(buf, w, h, x, y, bgra);
    }
}

fn draw_circle_ring(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: i32,
    cy: i32,
    r: i32,
    bgra: [u8; 4],
) {
    if r <= 0 {
        return;
    }
    let samples = (r * 8).max(32);
    for i in 0..samples {
        let ang = (i as f64 / samples as f64) * std::f64::consts::TAU;
        let x = cx + (ang.cos() * r as f64).round() as i32;
        let y = cy + (ang.sin() * r as f64).round() as i32;
        put_px(buf, w, h, x, y, bgra);
        put_px(buf, w, h, x + 1, y, bgra);
        put_px(buf, w, h, x, y + 1, bgra);
    }
}
