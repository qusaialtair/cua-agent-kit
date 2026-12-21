// SPDX-License-Identifier: MIT

//! Platform-independent scene graph for Guide Mode annotations, smooth virtual
//! cursor interpolation, click ripple animations, and hover-dismiss hit testing.
//! Keeps coordinates normalized in `[0.0, 1.0]` until final draw.

use rt_core::{OverlayCommand, Point2D};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverlayTheme {
    pub bg_color: String,
    pub fg_color: String,
    pub accent_color: String,
}

impl Default for OverlayTheme {
    fn default() -> Self {
        Self {
            bg_color: "#111318CC".to_owned(),
            fg_color: "#F5F7FA".to_owned(),
            accent_color: "#38BDF8".to_owned(),
        }
    }
}

/// Parses `#RRGGBB` or `#RRGGBBAA` hex strings into normalized `(r, g, b, a)`
/// in `[0.0, 1.0]`. Falls back to Skydive sky-blue on malformed input.
pub fn parse_hex_rgba(hex: &str) -> (f64, f64, f64, f64) {
    let clean = hex.trim().trim_start_matches('#');
    let parse_byte = |range: std::ops::Range<usize>| -> Option<f64> {
        u8::from_str_radix(clean.get(range)?, 16)
            .ok()
            .map(|v| f64::from(v) / 255.0)
    };
    if clean.len() == 6 {
        if let (Some(r), Some(g), Some(b)) = (parse_byte(0..2), parse_byte(2..4), parse_byte(4..6)) {
            return (r, g, b, 1.0);
        }
    } else if clean.len() == 8 {
        if let (Some(r), Some(g), Some(b), Some(a)) = (
            parse_byte(0..2),
            parse_byte(2..4),
            parse_byte(4..6),
            parse_byte(6..8),
        ) {
            return (r, g, b, a);
        }
    }
    (0.22, 0.74, 0.97, 1.0)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorAnimation {
    pub from: Point2D,
    pub to: Point2D,
    pub started_ms: u64,
    pub duration_ms: u64,
}

impl CursorAnimation {
    /// Cubic ease-out interpolation (`1 - (1 - t)^3`) matching Skydive's brisk
    /// glide curve. Returns `to` immediately when `duration_ms == 0` (`Fast`).
    pub fn position_at(&self, now_ms: u64) -> Point2D {
        if self.duration_ms == 0 || now_ms >= self.started_ms.saturating_add(self.duration_ms) {
            return self.to;
        }
        let elapsed = now_ms.saturating_sub(self.started_ms) as f64;
        let t = (elapsed / self.duration_ms as f64).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - t).powi(3);
        Point2D::new(
            self.from.x + (self.to.x - self.from.x) * eased,
            self.from.y + (self.to.y - self.from.y) * eased,
        )
    }

    pub fn is_finished(&self, now_ms: u64) -> bool {
        now_ms >= self.started_ms.saturating_add(self.duration_ms)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClickRipple {
    pub center: Point2D,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub max_radius_norm: f64,
    pub color: String,
}

impl ClickRipple {
    /// Returns `Some((radius_norm, alpha))` while active, or `None` once expired.
    pub fn state_at(&self, now_ms: u64) -> Option<(f64, f64)> {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        if self.duration_ms == 0 || elapsed >= self.duration_ms {
            return None;
        }
        let t = (elapsed as f64 / self.duration_ms as f64).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - t).powi(2);
        let radius = self.max_radius_norm * (0.25 + 0.75 * eased);
        let alpha = (1.0 - t).clamp(0.0, 1.0);
        Some((radius, alpha))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum OverlayItem {
    Circle {
        center: Point2D,
        radius: f64,
        color: String,
    },
    Rect {
        top_left: Point2D,
        width: f64,
        height: f64,
        color: String,
    },
    Arrow {
        from: Point2D,
        to: Point2D,
        color: String,
    },
    Polyline {
        points: Vec<Point2D>,
        color: String,
    },
    Label {
        at: Point2D,
        text: String,
        bg_color: String,
        fg_color: String,
    },
}

impl OverlayItem {
    /// Returns the normalized upper-left anchor point where the Skydive-style
    /// hover-`X` dismiss badge attaches.
    pub fn dismiss_anchor(&self) -> Point2D {
        match self {
            Self::Circle { center, radius, .. } => Point2D::new(
                (center.x - radius).clamp(0.0, 1.0),
                (center.y - radius).clamp(0.0, 1.0),
            ),
            Self::Rect { top_left, .. } => *top_left,
            Self::Arrow { from, to, .. } => Point2D::new(from.x.min(to.x), from.y.min(to.y)),
            Self::Polyline { points, .. } => {
                points.first().copied().unwrap_or(Point2D::new(0.0, 0.0))
            }
            Self::Label { at, .. } => *at,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OverlayScene {
    pub theme: OverlayTheme,
    items: BTreeMap<String, OverlayItem>,
    pub virtual_cursor: Option<Point2D>,
    cursor_anim: Option<CursorAnimation>,
    ripples: Vec<ClickRipple>,
}

impl OverlayScene {
    pub fn apply(&mut self, cmd: OverlayCommand) {
        let accent = self.theme.accent_color.clone();
        match cmd {
            OverlayCommand::Circle {
                id,
                center,
                radius,
                color,
            } => {
                self.items.insert(
                    id,
                    OverlayItem::Circle {
                        center,
                        radius,
                        color: color.unwrap_or(accent),
                    },
                );
            }
            OverlayCommand::Rect {
                id,
                top_left,
                width,
                height,
                color,
            } => {
                self.items.insert(
                    id,
                    OverlayItem::Rect {
                        top_left,
                        width,
                        height,
                        color: color.unwrap_or(accent),
                    },
                );
            }
            OverlayCommand::Arrow {
                id,
                from,
                to,
                color,
            } => {
                self.items.insert(
                    id,
                    OverlayItem::Arrow {
                        from,
                        to,
                        color: color.unwrap_or(accent),
                    },
                );
            }
            OverlayCommand::Polyline { id, points, color } => {
                self.items.insert(
                    id,
                    OverlayItem::Polyline {
                        points,
                        color: color.unwrap_or(accent),
                    },
                );
            }
            OverlayCommand::Label {
                id,
                at,
                text,
                bg_color,
                fg_color,
            } => {
                self.items.insert(
                    id,
                    OverlayItem::Label {
                        at,
                        text,
                        bg_color: bg_color.unwrap_or_else(|| self.theme.bg_color.clone()),
                        fg_color: fg_color.unwrap_or_else(|| self.theme.fg_color.clone()),
                    },
                );
            }
            OverlayCommand::Dismiss { id } => {
                self.items.remove(&id);
            }
            OverlayCommand::ClearAll => {
                self.items.clear();
                self.ripples.clear();
            }
            OverlayCommand::SetTheme {
                bg_color,
                fg_color,
                accent_color,
            } => {
                self.theme = OverlayTheme {
                    bg_color,
                    fg_color,
                    accent_color,
                };
            }
        }
    }

    /// Starts a smooth virtual cursor glide toward `to` over `glide_ms`
    /// (typically `ActionSpeed::cursor_glide_ms()`).
    pub fn set_cursor_target(&mut self, to: Point2D, now_ms: u64, glide_ms: u64) {
        let from = self.cursor_position_at(now_ms).unwrap_or(to);
        self.virtual_cursor = Some(to);
        self.cursor_anim = Some(CursorAnimation {
            from,
            to,
            started_ms: now_ms,
            duration_ms: glide_ms,
        });
    }

    /// Evaluates the interpolated virtual cursor position at `now_ms`.
    pub fn cursor_position_at(&self, now_ms: u64) -> Option<Point2D> {
        if let Some(anim) = self.cursor_anim {
            Some(anim.position_at(now_ms))
        } else {
            self.virtual_cursor
        }
    }

    /// Triggers an expanding click ripple ring at `at` (320 ms default decay).
    pub fn trigger_click_ripple(&mut self, at: Point2D, now_ms: u64) {
        self.ripples.push(ClickRipple {
            center: at,
            started_ms: now_ms,
            duration_ms: 320,
            max_radius_norm: 0.032,
            color: self.theme.accent_color.clone(),
        });
        if self.ripples.len() > 8 {
            let excess = self.ripples.len() - 8;
            self.ripples.drain(0..excess);
        }
    }

    /// Returns all currently active ripples as `(center, radius_norm, alpha, color)`.
    pub fn active_ripples(&self, now_ms: u64) -> Vec<(Point2D, f64, f64, String)> {
        self.ripples
            .iter()
            .filter_map(|r| {
                r.state_at(now_ms)
                    .map(|(radius, alpha)| (r.center, radius, alpha, r.color.clone()))
            })
            .collect()
    }

    /// Drops finished click ripples so idle scenes do zero redraw work.
    pub fn prune_expired_ripples(&mut self, now_ms: u64) {
        self.ripples.retain(|r| r.state_at(now_ms).is_some());
    }

    /// Returns `true` when an animation (cursor glide or ripple) needs another
    /// 60–120 fps display tick.
    pub fn needs_animation_tick(&self, now_ms: u64) -> bool {
        let cursor_moving = self
            .cursor_anim
            .is_some_and(|anim| !anim.is_finished(now_ms));
        let has_ripples = self.ripples.iter().any(|r| r.state_at(now_ms).is_some());
        cursor_moving || has_ripples
    }

    pub fn items(&self) -> impl Iterator<Item = (&String, &OverlayItem)> {
        self.items.iter()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Hit-tests the upper-left hover-`X` dismiss handle for any visible item.
    pub fn hit_test_dismiss(&self, cursor: Point2D, hit_radius: f64) -> Option<String> {
        let r2 = hit_radius * hit_radius;
        for (id, item) in &self.items {
            let anchor = item.dismiss_anchor();
            let dx = cursor.x - anchor.x;
            let dy = cursor.y - anchor.y;
            if dx * dx + dy * dy <= r2 {
                return Some(id.clone());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_scene_applies_and_hit_tests_dismiss_anchor() {
        let mut scene = OverlayScene::default();
        scene.apply(OverlayCommand::Circle {
            id: "c1".into(),
            center: Point2D::new(0.5, 0.5),
            radius: 0.05,
            color: None,
        });
        assert_eq!(scene.len(), 1);
        assert_eq!(
            scene.hit_test_dismiss(Point2D::new(0.45, 0.45), 0.02),
            Some("c1".into())
        );
        scene.apply(OverlayCommand::Dismiss { id: "c1".into() });
        assert!(scene.is_empty());
    }

    #[test]
    fn cursor_animation_eases_out_and_finishes_cleanly() {
        let mut scene = OverlayScene::default();
        scene.set_cursor_target(Point2D::new(0.1, 0.1), 1000, 0);
        scene.set_cursor_target(Point2D::new(0.9, 0.5), 1000, 100);

        let mid = scene.cursor_position_at(1050).unwrap();
        // Cubic ease-out at t=0.5 is 1 - 0.125 = 0.875, so x = 0.1 + 0.8 * 0.875 = 0.8
        assert!((mid.x - 0.8).abs() < 1e-6);
        assert!(scene.needs_animation_tick(1050));

        let end = scene.cursor_position_at(1100).unwrap();
        assert!((end.x - 0.9).abs() < 1e-6);
        assert!(!scene.needs_animation_tick(1100));
    }

    #[test]
    fn click_ripple_decays_and_prunes() {
        let mut scene = OverlayScene::default();
        scene.trigger_click_ripple(Point2D::new(0.5, 0.5), 500);
        let active = scene.active_ripples(660);
        assert_eq!(active.len(), 1);
        assert!(active[0].2 > 0.4 && active[0].2 < 0.6);

        scene.prune_expired_ripples(900);
        assert!(scene.active_ripples(900).is_empty());
        assert!(!scene.needs_animation_tick(900));
    }

    #[test]
    fn hex_rgba_parser_handles_rgb_and_rgba() {
        let (r, g, b, a) = parse_hex_rgba("#38BDF8");
        assert!((r - 56.0 / 255.0).abs() < 1e-6);
        assert!((g - 189.0 / 255.0).abs() < 1e-6);
        assert!((b - 248.0 / 255.0).abs() < 1e-6);
        assert!((a - 1.0).abs() < 1e-6);

        let (_, _, _, alpha) = parse_hex_rgba("#111318CC");
        assert!((alpha - 204.0 / 255.0).abs() < 1e-6);
    }
}
