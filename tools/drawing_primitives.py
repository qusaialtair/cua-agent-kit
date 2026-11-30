"""Geometry helpers for cua-driver `drag` stroke arrays.

The driver contract uses window-local screenshot pixels. These helpers return
JSON-ready points and keep every shape within the driver limits: at most 16
strokes and 64 points per stroke.
"""

from __future__ import annotations

import math

Point = dict[str, float]
Stroke = list[Point]


def point(x: float, y: float) -> Point:
    return {"x": round(float(x), 2), "y": round(float(y), 2)}


def line(x1: float, y1: float, x2: float, y2: float) -> Stroke:
    return [point(x1, y1), point(x2, y2)]


def ellipse(cx: float, cy: float, rx: float, ry: float, segments: int = 32) -> Stroke:
    if not 3 <= segments <= 63:
        raise ValueError("ellipse segments must be between 3 and 63")
    stroke = [
        point(
            cx + rx * math.cos(2 * math.pi * index / segments),
            cy + ry * math.sin(2 * math.pi * index / segments),
        )
        for index in range(segments)
    ]
    stroke.append(stroke[0].copy())
    return stroke


def polygon(points: list[tuple[float, float]], close: bool = True) -> Stroke:
    if len(points) < 2 or len(points) + int(close) > 64:
        raise ValueError("polygon must fit the drag stroke point limits")
    stroke = [point(x, y) for x, y in points]
    if close:
        stroke.append(stroke[0].copy())
    return stroke


def cat_face(cx: float, cy: float, size: float) -> list[Stroke]:
    """Return a 14-stroke cat face suitable for one `drag` `strokes` call."""
    if size < 40:
        raise ValueError("size must be at least 40 pixels")
    r = size / 2
    ear_y = cy - r * 0.62
    ear_tip_y = cy - r * 1.35
    eye_y = cy - r * 0.18
    eye_r = size * 0.055
    nose_y = cy + r * 0.18
    mouth_y = cy + r * 0.42
    whisker_x = r * 0.38
    whisker_len = r * 0.78

    strokes: list[Stroke] = [
        ellipse(cx, cy, r * 0.78, r * 0.68, 36),
        polygon([(cx - r * 0.58, ear_y), (cx - r * 0.42, ear_tip_y), (cx - r * 0.18, ear_y)]),
        polygon([(cx + r * 0.18, ear_y), (cx + r * 0.42, ear_tip_y), (cx + r * 0.58, ear_y)]),
        ellipse(cx - r * 0.28, eye_y, eye_r, eye_r * 1.35, 12),
        ellipse(cx + r * 0.28, eye_y, eye_r, eye_r * 1.35, 12),
        polygon([(cx - r * 0.08, nose_y), (cx + r * 0.08, nose_y), (cx, nose_y + r * 0.12)]),
        polygon([(cx, nose_y + r * 0.12), (cx, mouth_y), (cx - r * 0.20, mouth_y + r * 0.08)], close=False),
        polygon([(cx, nose_y + r * 0.12), (cx, mouth_y), (cx + r * 0.20, mouth_y + r * 0.08)], close=False),
    ]
    for side in (-1, 1):
        base_x = cx + side * whisker_x
        end_x = base_x + side * whisker_len
        for row, dy in enumerate((-r * 0.05, r * 0.12, r * 0.29)):
            strokes.append(line(base_x, cy + dy, end_x, cy + dy + (row - 1) * r * 0.10))
    if len(strokes) > 16:
        raise AssertionError("cat_face exceeded the driver stroke limit")
    return strokes


def validate_strokes(strokes: list[Stroke]) -> None:
    if not 1 <= len(strokes) <= 16:
        raise ValueError("strokes must contain between 1 and 16 polylines")
    total = 0
    for stroke in strokes:
        if not 2 <= len(stroke) <= 64:
            raise ValueError("each stroke must contain between 2 and 64 points")
        total += len(stroke)
        for p in stroke:
            if set(p) != {"x", "y"} or not math.isfinite(p["x"]) or not math.isfinite(p["y"]):
                raise ValueError("each point must contain finite x and y only")
    if total > 256:
        raise ValueError("strokes must contain at most 256 total points")
