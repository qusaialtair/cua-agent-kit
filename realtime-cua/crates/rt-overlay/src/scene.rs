// SPDX-License-Identifier: MIT

//! Platform-independent scene graph for Guide Mode annotations and hover-dismiss
//! hit testing. Keeps coordinates normalized in `[0.0, 1.0]` until final draw.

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
            Self::Circle { center, radius, .. } => {
                Point2D::new((center.x - radius).clamp(0.0, 1.0), (center.y - radius).clamp(0.0, 1.0))
            }
            Self::Rect { top_left, .. } => *top_left,
            Self::Arrow { from, to, .. } => Point2D::new(from.x.min(to.x), from.y.min(to.y)),
            Self::Polyline { points, .. } => points.first().copied().unwrap_or(Point2D::new(0.0, 0.0)),
            Self::Label { at, .. } => *at,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OverlayScene {
    pub theme: OverlayTheme,
    items: BTreeMap<String, OverlayItem>,
    pub virtual_cursor: Option<Point2D>,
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
}
