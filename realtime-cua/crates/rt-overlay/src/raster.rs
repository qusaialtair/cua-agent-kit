// SPDX-License-Identifier: MIT

//! Pure-Rust premultiplied BGRA overlay rasterizer.
//!
//! Renders `OverlayScene` (Guide Mode circles, rects, arrows, polylines,
//! floating rounded labels with crisp built-in bitmap text and upper-left
//! hover-`X` dismiss badges, smooth virtual cursor with glow, and expanding
//! click ripples) into a 32-bit premultiplied BGRA pixel buffer suitable for
//! Win32 `UpdateLayeredWindow` (`AC_SRC_ALPHA`) and cross-platform tests.

use crate::scene::{parse_hex_rgba, OverlayItem, OverlayScene};
use rt_core::Point2D;

/// Rasterizes the full `OverlayScene` at `now_ms` into a newly allocated
/// premultiplied BGRA buffer of size `width * height * 4`.
pub fn rasterize_overlay_bgra(
    scene: &OverlayScene,
    width: u32,
    height: u32,
    now_ms: u64,
) -> Vec<u8> {
    let mut buf = vec![0u8; (width as usize).saturating_mul(height as usize).saturating_mul(4)];
    rasterize_overlay_into(scene, width, height, now_ms, &mut buf);
    buf
}

/// Rasterizes `OverlayScene` into an existing premultiplied BGRA buffer
/// (clears to fully transparent first).
pub fn rasterize_overlay_into(
    scene: &OverlayScene,
    width: u32,
    height: u32,
    now_ms: u64,
    buf: &mut [u8],
) {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if width == 0 || height == 0 || buf.len() < expected {
        return;
    }
    buf[..expected].fill(0);

    let w = width as f64;
    let h = height as f64;
    let min_dim = w.min(h);

    for (_id, item) in scene.items() {
        match item {
            OverlayItem::Circle {
                center,
                radius,
                color,
            } => {
                let rgba = to_rgba8(parse_hex_rgba(color));
                let cx = center.x * w;
                let cy = center.y * h;
                let r = (*radius * min_dim).max(4.0);
                let glow = [rgba[0], rgba[1], rgba[2], (rgba[3] as f64 * 0.28) as u8];
                draw_ring(buf, width, height, cx, cy, r, 7.0, glow);
                draw_ring(buf, width, height, cx, cy, r, 3.0, rgba);
                draw_dismiss_badge(buf, width, height, item.dismiss_anchor(), w, h);
            }
            OverlayItem::Rect {
                top_left,
                width: rw,
                height: rh,
                color,
            } => {
                let rgba = to_rgba8(parse_hex_rgba(color));
                let x0 = (top_left.x * w) as i32;
                let y0 = (top_left.y * h) as i32;
                let x1 = ((top_left.x + rw) * w) as i32;
                let y1 = ((top_left.y + rh) * h) as i32;
                let glow = [rgba[0], rgba[1], rgba[2], (rgba[3] as f64 * 0.22) as u8];
                draw_rect_outline(buf, width, height, x0 - 2, y0 - 2, x1 + 2, y1 + 2, 5, glow);
                draw_rect_outline(buf, width, height, x0, y0, x1, y1, 3, rgba);
                draw_dismiss_badge(buf, width, height, item.dismiss_anchor(), w, h);
            }
            OverlayItem::Arrow { from, to, color } => {
                let rgba = to_rgba8(parse_hex_rgba(color));
                let x0 = from.x * w;
                let y0 = from.y * h;
                let x1 = to.x * w;
                let y1 = to.y * h;
                draw_thick_line(buf, width, height, x0, y0, x1, y1, 3.0, rgba);
                draw_arrowhead(buf, width, height, x0, y0, x1, y1, 13.0, rgba);
                draw_dismiss_badge(buf, width, height, item.dismiss_anchor(), w, h);
            }
            OverlayItem::Polyline { points, color } => {
                let rgba = to_rgba8(parse_hex_rgba(color));
                for pair in points.windows(2) {
                    draw_thick_line(
                        buf,
                        width,
                        height,
                        pair[0].x * w,
                        pair[0].y * h,
                        pair[1].x * w,
                        pair[1].y * h,
                        3.0,
                        rgba,
                    );
                }
                draw_dismiss_badge(buf, width, height, item.dismiss_anchor(), w, h);
            }
            OverlayItem::Label {
                at,
                text,
                bg_color,
                fg_color,
            } => {
                let bg = to_rgba8(parse_hex_rgba(bg_color));
                let fg = to_rgba8(parse_hex_rgba(fg_color));
                let shown: String = text.chars().take(48).collect();
                let scale = 2i32;
                let char_adv = 6 * scale;
                let text_w = (shown.chars().count().max(1) as i32) * char_adv;
                let pill_w = (text_w + 36).clamp(80, 620);
                let pill_h = 34;
                let radius = pill_h / 2;
                let x0 = (at.x * w) as i32;
                let y0 = (at.y * h) as i32;
                // Official OpenAI Skydive callout pill (k_024.jpg): solid dark
                // full-radius pill with soft shadow & crisp pure-white lettering
                fill_rounded_rect(buf, width, height, x0 + 2, y0 + 4, x0 + pill_w + 2, y0 + pill_h + 4, radius, [0, 0, 0, 82]);
                fill_rounded_rect(buf, width, height, x0, y0, x0 + pill_w, y0 + pill_h, radius, [bg[0].min(18), bg[1].min(20), bg[2].min(26), bg[3].max(238)]);
                draw_rounded_rect_outline(
                    buf,
                    width,
                    height,
                    x0,
                    y0,
                    x0 + pill_w,
                    y0 + pill_h,
                    radius,
                    [255, 255, 255, 42],
                );
                draw_bitmap_text(buf, width, height, x0 + 18, y0 + 10, &shown, scale, fg);
                draw_dismiss_badge(buf, width, height, item.dismiss_anchor(), w, h);
            }
        }
    }

    // Expanding click ripples
    for (center, radius_norm, alpha, color) in scene.active_ripples(now_ms) {
        let (r, g, b, _) = parse_hex_rgba(&color);
        let rgba = to_rgba8((r, g, b, alpha));
        draw_ring(
            buf,
            width,
            height,
            center.x * w,
            center.y * h,
            (radius_norm * min_dim).max(3.0),
            2.5,
            rgba,
        );
    }

    // Official OpenAI Skydive autonomous cursor (live_056.jpg / frame_005.jpg):
    // plump smooth-rounded jet-black triangular dart with crisp pure-white halo
    // and subtle drop shadow, hotspot right at the upper-left rounded tip.
    if let Some(pos) = scene.cursor_position_at(now_ms) {
        let cx = pos.x * w;
        let cy = pos.y * h;
        draw_skydive_cursor(buf, width, height, cx, cy);
    }
}

fn sd_tri(px: f64, py: f64, ax: f64, ay: f64, bx: f64, by: f64, cx: f64, cy: f64) -> f64 {
    let (e0x, e0y) = (bx - ax, by - ay);
    let (e1x, e1y) = (cx - bx, cy - by);
    let (e2x, e2y) = (ax - cx, ay - cy);
    let (v0x, v0y) = (px - ax, py - ay);
    let (v1x, v1y) = (px - bx, py - by);
    let (v2x, v2y) = (px - cx, py - cy);
    let t0 = ((v0x * e0x + v0y * e0y) / (e0x * e0x + e0y * e0y).max(1e-9)).clamp(0.0, 1.0);
    let t1 = ((v1x * e1x + v1y * e1y) / (e1x * e1x + e1y * e1y).max(1e-9)).clamp(0.0, 1.0);
    let t2 = ((v2x * e2x + v2y * e2y) / (e2x * e2x + e2y * e2y).max(1e-9)).clamp(0.0, 1.0);
    let d0 = (v0x - e0x * t0).powi(2) + (v0y - e0y * t0).powi(2);
    let d1 = (v1x - e1x * t1).powi(2) + (v1y - e1y * t1).powi(2);
    let d2 = (v2x - e2x * t2).powi(2) + (v2y - e2y * t2).powi(2);
    let s = (e0x * e2y - e0y * e2x).signum();
    let inside = (s * (v0x * e0y - v0y * e0x))
        .min(s * (v1x * e1y - v1y * e1x))
        .min(s * (v2x * e2y - v2y * e2x));
    let d = d0.min(d1).min(d2).sqrt();
    if inside > 0.0 {
        -d
    } else {
        d
    }
}

fn draw_skydive_cursor(buf: &mut [u8], width: u32, height: u32, cx: f64, cy: f64) {
    // Scale slightly with display resolution so it looks crisp at both 1080p and 4K.
    let s = ((width.min(height) as f64) / 1080.0).clamp(0.9, 1.75);
    let p0 = (cx + 2.5 * s, cy + 2.5 * s);
    let p1 = (cx + 21.0 * s, cy + 9.2 * s);
    let p2 = (cx + 9.2 * s, cy + 21.8 * s);
    let p3 = (cx + 12.2 * s, cy + 12.6 * s);
    let round_r = 3.2 * s;
    let border_w = 2.4 * s;

    let min_x = (cx - 6.0 * s).floor().max(0.0) as i32;
    let max_x = (cx + 30.0 * s).ceil().min((width as i32 - 1) as f64) as i32;
    let min_y = (cy - 6.0 * s).floor().max(0.0) as i32;
    let max_y = (cy + 32.0 * s).ceil().min((height as i32 - 1) as f64) as i32;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let px = x as f64 + 0.5;
            let py = y as f64 + 0.5;
            let ds = sd_tri(px, py - 2.4 * s, p0.0, p0.1, p1.0, p1.1, p3.0, p3.1)
                .min(sd_tri(px, py - 2.4 * s, p0.0, p0.1, p3.0, p3.1, p2.0, p2.1))
                - (round_r + border_w);
            if ds > -1.0 && ds < 6.0 * s {
                let sh = ((-ds.max(0.0) / (2.6 * s)).exp() * 88.0).clamp(0.0, 255.0) as u8;
                if sh > 1 {
                    blend_premul_bgra(buf, width, height, x, y, [0, 0, 0, sh]);
                }
            }

            let d_body = sd_tri(px, py, p0.0, p0.1, p1.0, p1.1, p3.0, p3.1)
                .min(sd_tri(px, py, p0.0, p0.1, p3.0, p3.1, p2.0, p2.1))
                - round_r;
            let d_outer = d_body - border_w;
            if d_outer <= 0.8 {
                let outer_cov = (0.8 - d_outer).clamp(0.0, 1.0);
                blend_premul_bgra(
                    buf,
                    width,
                    height,
                    x,
                    y,
                    [255, 255, 255, (outer_cov * 252.0) as u8],
                );
                if d_body <= 0.8 {
                    let body_cov = (0.8 - d_body).clamp(0.0, 1.0);
                    blend_premul_bgra(
                        buf,
                        width,
                        height,
                        x,
                        y,
                        [12, 14, 18, (body_cov * 252.0) as u8],
                    );
                }
            }
        }
    }
}

fn to_rgba8((r, g, b, a): (f64, f64, f64, f64)) -> [u8; 4] {
    [
        (r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (b.clamp(0.0, 1.0) * 255.0).round() as u8,
        (a.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

#[inline]
fn blend_premul_bgra(buf: &mut [u8], width: u32, height: u32, x: i32, y: i32, rgba: [u8; 4]) {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 || rgba[3] == 0 {
        return;
    }
    let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
    let sa = f64::from(rgba[3]) / 255.0;
    let sr = f64::from(rgba[0]) * sa;
    let sg = f64::from(rgba[1]) * sa;
    let sb = f64::from(rgba[2]) * sa;

    let inv_sa = 1.0 - sa;
    let db = f64::from(buf[idx]);
    let dg = f64::from(buf[idx + 1]);
    let dr = f64::from(buf[idx + 2]);
    let da = f64::from(buf[idx + 3]) / 255.0;

    buf[idx] = (sb + db * inv_sa).clamp(0.0, 255.0).round() as u8;
    buf[idx + 1] = (sg + dg * inv_sa).clamp(0.0, 255.0).round() as u8;
    buf[idx + 2] = (sr + dr * inv_sa).clamp(0.0, 255.0).round() as u8;
    buf[idx + 3] = ((sa + da * inv_sa) * 255.0).clamp(0.0, 255.0).round() as u8;
}

fn fill_rect(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    rgba: [u8; 4],
) {
    let min_x = x0.min(x1).max(0);
    let max_x = x0.max(x1).min(width as i32 - 1);
    let min_y = y0.min(y1).max(0);
    let max_y = y0.max(y1).min(height as i32 - 1);
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            blend_premul_bgra(buf, width, height, x, y, rgba);
        }
    }
}

fn signed_rounded_box_dist(px: f64, py: f64, cx: f64, cy: f64, hx: f64, hy: f64, r: f64) -> f64 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

fn fill_rounded_rect(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    radius: i32,
    rgba: [u8; 4],
) {
    let min_x = x0.min(x1).max(0);
    let max_x = x0.max(x1).min(width as i32 - 1);
    let min_y = y0.min(y1).max(0);
    let max_y = y0.max(y1).min(height as i32 - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }
    let cx = (x0 + x1) as f64 * 0.5;
    let cy = (y0 + y1) as f64 * 0.5;
    let hx = ((x1 - x0).abs() as f64) * 0.5;
    let hy = ((y1 - y0).abs() as f64) * 0.5;
    let r = (radius as f64).min(hx).min(hy).max(0.0);
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let d = signed_rounded_box_dist(x as f64, y as f64, cx, cy, hx, hy, r);
            if d <= 0.5 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let px = [rgba[0], rgba[1], rgba[2], (f64::from(rgba[3]) * cov) as u8];
                blend_premul_bgra(buf, width, height, x, y, px);
            }
        }
    }
}

fn draw_rounded_rect_outline(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    radius: i32,
    rgba: [u8; 4],
) {
    let min_x = (x0.min(x1) - 1).max(0);
    let max_x = (x0.max(x1) + 1).min(width as i32 - 1);
    let min_y = (y0.min(y1) - 1).max(0);
    let max_y = (y0.max(y1) + 1).min(height as i32 - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }
    let cx = (x0 + x1) as f64 * 0.5;
    let cy = (y0 + y1) as f64 * 0.5;
    let hx = ((x1 - x0).abs() as f64) * 0.5;
    let hy = ((y1 - y0).abs() as f64) * 0.5;
    let r = (radius as f64).min(hx).min(hy).max(0.0);
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let d = signed_rounded_box_dist(x as f64, y as f64, cx, cy, hx, hy, r).abs();
            if d <= 1.2 {
                let cov = (1.2 - d).clamp(0.0, 1.0);
                let px = [rgba[0], rgba[1], rgba[2], (f64::from(rgba[3]) * cov) as u8];
                blend_premul_bgra(buf, width, height, x, y, px);
            }
        }
    }
}

fn draw_rect_outline(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thickness: i32,
    rgba: [u8; 4],
) {
    let t = thickness.max(1);
    fill_rect(buf, width, height, x0, y0, x1, y0 + t - 1, rgba);
    fill_rect(buf, width, height, x0, y1 - t + 1, x1, y1, rgba);
    fill_rect(buf, width, height, x0, y0, x0 + t - 1, y1, rgba);
    fill_rect(buf, width, height, x1 - t + 1, y0, x1, y1, rgba);
}

fn draw_filled_circle(
    buf: &mut [u8],
    width: u32,
    height: u32,
    cx: f64,
    cy: f64,
    radius: f64,
    rgba: [u8; 4],
) {
    let r_ceil = radius.ceil() as i32 + 1;
    let x0 = (cx as i32 - r_ceil).max(0);
    let x1 = (cx as i32 + r_ceil).min(width as i32 - 1);
    let y0 = (cy as i32 - r_ceil).max(0);
    let y1 = (cy as i32 + r_ceil).min(height as i32 - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let d = ((x as f64 - cx).hypot(y as f64 - cy)) - radius;
            if d <= 0.5 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let px = [rgba[0], rgba[1], rgba[2], (f64::from(rgba[3]) * cov) as u8];
                blend_premul_bgra(buf, width, height, x, y, px);
            }
        }
    }
}

fn draw_ring(
    buf: &mut [u8],
    width: u32,
    height: u32,
    cx: f64,
    cy: f64,
    radius: f64,
    stroke: f64,
    rgba: [u8; 4],
) {
    let half = (stroke * 0.5).max(0.5);
    let outer = radius + half + 1.0;
    let x0 = (cx - outer).floor().max(0.0) as i32;
    let x1 = (cx + outer).ceil().min((width as i32 - 1) as f64) as i32;
    let y0 = (cy - outer).floor().max(0.0) as i32;
    let y1 = (cy + outer).ceil().min((height as i32 - 1) as f64) as i32;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dist = ((x as f64 - cx).hypot(y as f64 - cy) - radius).abs();
            if dist <= half + 0.5 {
                let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
                let px = [rgba[0], rgba[1], rgba[2], (f64::from(rgba[3]) * cov) as u8];
                blend_premul_bgra(buf, width, height, x, y, px);
            }
        }
    }
}

fn draw_thick_line(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    stroke: f64,
    rgba: [u8; 4],
) {
    let steps = (x1 - x0).hypot(y1 - y0).ceil().max(1.0) as usize;
    let r = (stroke * 0.5).max(1.0);
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        draw_filled_circle(
            buf,
            width,
            height,
            x0 + (x1 - x0) * t,
            y0 + (y1 - y0) * t,
            r,
            rgba,
        );
    }
}

fn draw_arrowhead(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    head_len: f64,
    rgba: [u8; 4],
) {
    let angle = (y1 - y0).atan2(x1 - x0);
    let spread = 0.48_f64;
    let lx = x1 - head_len * (angle - spread).cos();
    let ly = y1 - head_len * (angle - spread).sin();
    let rx = x1 - head_len * (angle + spread).cos();
    let ry = y1 - head_len * (angle + spread).sin();
    draw_thick_line(buf, width, height, x1, y1, lx, ly, 2.5, rgba);
    draw_thick_line(buf, width, height, x1, y1, rx, ry, 2.5, rgba);
}

fn draw_dismiss_badge(buf: &mut [u8], width: u32, height: u32, anchor: Point2D, w: f64, h: f64) {
    let cx = anchor.x * w;
    let cy = anchor.y * h;
    // Translucent light-gray circle with dark crisp X (matches live_025.jpg)
    draw_filled_circle(buf, width, height, cx, cy, 8.5, [226, 230, 236, 225]);
    draw_ring(buf, width, height, cx, cy, 8.5, 1.0, [255, 255, 255, 190]);
    draw_thick_line(buf, width, height, cx - 3.0, cy - 3.0, cx + 3.0, cy + 3.0, 1.5, [30, 34, 42, 235]);
    draw_thick_line(buf, width, height, cx - 3.0, cy + 3.0, cx + 3.0, cy - 3.0, 1.5, [30, 34, 42, 235]);
}

/// Crisp built-in 5x7 uppercase/ASCII bitmap font for Guide Mode floating labels.
/// Zero external font dependencies; guaranteed identical rendering on all OSes.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '?' => [0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '>' => [0x10, 0x08, 0x04, 0x02, 0x04, 0x08, 0x10],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        ' ' => [0x00; 7],
        _ => [0x0E, 0x11, 0x02, 0x04, 0x04, 0x00, 0x04],
    }
}

fn draw_bitmap_text(
    buf: &mut [u8],
    width: u32,
    height: u32,
    start_x: i32,
    start_y: i32,
    text: &str,
    scale: i32,
    rgba: [u8; 4],
) {
    let scale = scale.max(1);
    let mut pen_x = start_x;
    for ch in text.chars() {
        let rows = glyph_5x7(ch);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) != 0 {
                    let px = pen_x + rx * scale;
                    let py = start_y + (ry as i32) * scale;
                    fill_rect(buf, width, height, px, py, px + scale - 1, py + scale - 1, rgba);
                }
            }
        }
        pen_x += 6 * scale;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rt_core::OverlayCommand;

    #[test]
    fn rasterizer_paints_non_transparent_pixels_for_circle_cursor_and_ripple() {
        let mut scene = OverlayScene::default();
        scene.apply(OverlayCommand::Circle {
            id: "c1".into(),
            center: Point2D::new(0.5, 0.5),
            radius: 0.12,
            color: None,
        });
        scene.set_cursor_target(Point2D::new(0.25, 0.25), 100, 0);
        scene.trigger_click_ripple(Point2D::new(0.25, 0.25), 100);

        let buf = rasterize_overlay_bgra(&scene, 160, 120, 180);
        let opaque_pixels = buf.chunks_exact(4).filter(|px| px[3] > 0).count();
        assert!(
            opaque_pixels > 100,
            "expected painted overlay pixels, got {opaque_pixels}"
        );
    }

    #[test]
    fn rasterizer_paints_distinct_foreground_text_pixels_in_guide_label() {
        let mut scene = OverlayScene::default();
        scene.apply(OverlayCommand::Label {
            id: "l1".into(),
            at: Point2D::new(0.1, 0.2),
            text: "CLICK SAVE".into(),
            bg_color: Some("#000000FF".into()),
            fg_color: Some("#FFFFFFFF".into()),
        });
        let buf = rasterize_overlay_bgra(&scene, 320, 120, 0);
        // Count bright white glyph pixels (R>240, G>240, B>240) inside the pill interior.
        let white_pixels = buf
            .chunks_exact(4)
            .filter(|px| px[0] > 240 && px[1] > 240 && px[2] > 240 && px[3] > 240)
            .count();
        assert!(
            white_pixels > 80,
            "expected rendered text pixels inside label pill, got {white_pixels}"
        );
    }
}
