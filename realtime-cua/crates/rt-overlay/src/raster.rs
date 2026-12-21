// SPDX-License-Identifier: MIT

//! Pure-Rust premultiplied BGRA overlay rasterizer.
//!
//! Renders `OverlayScene` (Guide Mode circles, rects, arrows, polylines,
//! floating labels with upper-left hover-`X` dismiss badges, smooth virtual
//! cursor, and expanding click ripples) into a 32-bit premultiplied BGRA pixel
//! buffer suitable for Win32 `UpdateLayeredWindow` (`AC_SRC_ALPHA`) and
//! cross-platform verification tests.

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
                // Soft outer glow + crisp accent ring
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
                draw_arrowhead(buf, width, height, x0, y0, x1, y1, 12.0, rgba);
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
                let pill_w = ((text.chars().count().clamp(4, 36) as i32) * 8 + 24).min(360);
                let pill_h = 26;
                let x0 = (at.x * w) as i32;
                let y0 = (at.y * h) as i32;
                fill_rect(buf, width, height, x0, y0, x0 + pill_w, y0 + pill_h, bg);
                draw_rect_outline(buf, width, height, x0, y0, x0 + pill_w, y0 + pill_h, 1, fg);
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

    // Smooth interpolated virtual cursor
    if let Some(pos) = scene.cursor_position_at(now_ms) {
        let cx = pos.x * w;
        let cy = pos.y * h;
        let accent = to_rgba8(parse_hex_rgba(&scene.theme.accent_color));
        let glow = [accent[0], accent[1], accent[2], 96];
        draw_filled_circle(buf, width, height, cx, cy, 11.0, glow);
        draw_filled_circle(buf, width, height, cx, cy, 6.0, accent);
        draw_ring(buf, width, height, cx, cy, 6.5, 1.5, [255, 255, 255, 240]);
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
    draw_filled_circle(buf, width, height, cx, cy, 7.0, [20, 24, 32, 210]);
    draw_thick_line(buf, width, height, cx - 3.0, cy - 3.0, cx + 3.0, cy + 3.0, 1.4, [245, 247, 250, 240]);
    draw_thick_line(buf, width, height, cx - 3.0, cy + 3.0, cx + 3.0, cy - 3.0, 1.4, [245, 247, 250, 240]);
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
        assert!(opaque_pixels > 100, "expected painted overlay pixels, got {opaque_pixels}");
    }
}
