#!/usr/bin/env python3
"""cua_vision — zero-dependency coordinate grid, zoom ruler, and visual diff tool.

Gives any LLM or computer-use agent sub-5px pixel grounding on custom-painted
surfaces (Qt/CAD toolbars, canvases, games, Electron) and independent visual
change verification with zero third-party packages (pure Python stdlib).

Examples:
  python tools/cua_vision.py grid shot.png grid.png --step 100
  python tools/cua_vision.py grid shot.png toolbar.png --crop 450,0,1250,90 --scale 2 --step 50
  python tools/cua_vision.py grid shot.png check.png --mark 592,47:File
  python tools/cua_vision.py diff before.png after.png --out diff.png
"""

from __future__ import annotations

import argparse
import json
import struct
import zlib
from pathlib import Path
from typing import Any

PNG_SIG = b"\x89PNG\r\n\x1a\n"

# Minimal 5x7 bitmap font (5 columns wide x 7 rows tall, MSB on left).
FONT_5X7: dict[str, tuple[int, ...]] = {
    "0": (0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E),
    "1": (0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E),
    "2": (0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F),
    "3": (0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E),
    "4": (0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02),
    "5": (0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E),
    "6": (0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E),
    "7": (0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08),
    "8": (0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E),
    "9": (0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C),
    "A": (0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11),
    "B": (0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E),
    "C": (0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E),
    "D": (0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C),
    "E": (0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F),
    "F": (0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10),
    "G": (0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F),
    "H": (0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11),
    "I": (0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E),
    "J": (0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C),
    "K": (0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11),
    "L": (0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F),
    "M": (0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11),
    "N": (0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11),
    "O": (0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E),
    "P": (0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10),
    "Q": (0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D),
    "R": (0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11),
    "S": (0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E),
    "T": (0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04),
    "U": (0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E),
    "V": (0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04),
    "W": (0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11),
    "X": (0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11),
    "Y": (0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04),
    "Z": (0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F),
    "-": (0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00),
    ":": (0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00),
    ",": (0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08),
    ".": (0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04),
    "+": (0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00),
    "(": (0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02),
    ")": (0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08),
    "/": (0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10),
    " ": (0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00),
}


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa = abs(p - a)
    pb = abs(p - b)
    pc = abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def read_png(path: str | Path) -> tuple[int, int, bytearray]:
    """Decode an 8-bit non-interlaced RGB/RGBA PNG into (width, height, rgb_bytes)."""
    raw = Path(path).read_bytes()
    if raw[:8] != PNG_SIG:
        raise ValueError(f"not a PNG file: {path}")
    pos = 8
    width = height = bit_depth = color_type = interlace = 0
    idat = bytearray()
    while pos + 8 <= len(raw):
        length, ctype = struct.unpack(">I4s", raw[pos : pos + 8])
        pos += 8
        chunk = raw[pos : pos + length]
        pos += length + 4
        if ctype == b"IHDR":
            width, height, bit_depth, color_type, _comp, _filt, interlace = struct.unpack(">IIBBBBB", chunk)
        elif ctype == b"IDAT":
            idat.extend(chunk)
        elif ctype == b"IEND":
            break
    if bit_depth != 8 or interlace != 0 or color_type not in (2, 6):
        raise ValueError(
            f"unsupported PNG format: bit_depth={bit_depth}, color_type={color_type}, interlace={interlace}"
        )
    bpp = 3 if color_type == 2 else 4
    stride = width * bpp
    inflated = zlib.decompress(bytes(idat))
    prev = bytearray(stride)
    rgb = bytearray(width * height * 3)
    src = 0
    dst = 0
    for _y in range(height):
        flt = inflated[src]
        src += 1
        row = bytearray(inflated[src : src + stride])
        src += stride
        if flt == 1:
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 0xFF
        elif flt == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 0xFF
        elif flt == 3:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif flt == 4:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                up = prev[i]
                up_left = prev[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + _paeth(left, up, up_left)) & 0xFF
        elif flt != 0:
            raise ValueError(f"unsupported PNG filter type {flt}")
        prev = row
        if bpp == 3:
            rgb[dst : dst + width * 3] = row
            dst += width * 3
        else:
            for x in range(0, stride, 4):
                rgb[dst] = row[x]
                rgb[dst + 1] = row[x + 1]
                rgb[dst + 2] = row[x + 2]
                dst += 3
    return width, height, rgb


def _png_chunk(ctype: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(ctype)
    crc = zlib.crc32(data, crc) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + ctype + data + struct.pack(">I", crc)


def write_png(path: str | Path, width: int, height: int, rgb: bytearray | bytes) -> None:
    """Encode an 8-bit RGB buffer to PNG using Python stdlib zlib."""
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    stride = width * 3
    raw = bytearray((stride + 1) * height)
    for y in range(height):
        raw[y * (stride + 1)] = 0
        raw[y * (stride + 1) + 1 : (y + 1) * (stride + 1)] = rgb[y * stride : (y + 1) * stride]
    compressed = zlib.compress(bytes(raw), level=6)
    out = PNG_SIG + _png_chunk(b"IHDR", ihdr) + _png_chunk(b"IDAT", compressed) + _png_chunk(b"IEND", b"")
    Path(path).parent.mkdir(parents=True, exist_ok=True)
    Path(path).write_bytes(out)


def _blend_px(buf: bytearray, w: int, h: int, x: int, y: int, color: tuple[int, int, int], alpha: float) -> None:
    if 0 <= x < w and 0 <= y < h:
        idx = (y * w + x) * 3
        inv = 1.0 - alpha
        buf[idx] = int(buf[idx] * inv + color[0] * alpha)
        buf[idx + 1] = int(buf[idx + 1] * inv + color[1] * alpha)
        buf[idx + 2] = int(buf[idx + 2] * inv + color[2] * alpha)


def _fill_rect(
    buf: bytearray,
    w: int,
    h: int,
    x1: int,
    y1: int,
    x2: int,
    y2: int,
    color: tuple[int, int, int],
    alpha: float = 1.0,
) -> None:
    for y in range(max(0, y1), min(h, y2)):
        for x in range(max(0, x1), min(w, x2)):
            _blend_px(buf, w, h, x, y, color, alpha)


def _draw_text(
    buf: bytearray,
    w: int,
    h: int,
    x: int,
    y: int,
    text: str,
    fg: tuple[int, int, int] = (255, 255, 0),
    bg: tuple[int, int, int] | None = (15, 15, 20),
) -> None:
    upper = text.upper()
    text_w = len(upper) * 6 + 2
    if bg is not None:
        _fill_rect(buf, w, h, x - 1, y - 1, x + text_w, y + 9, bg, alpha=0.82)
    cx = x + 1
    for ch in upper:
        glyph = FONT_5X7.get(ch, FONT_5X7[" "])
        for row_idx, bits in enumerate(glyph):
            for col_idx in range(5):
                if bits & (1 << (4 - col_idx)):
                    _blend_px(buf, w, h, cx + col_idx, y + row_idx + 1, fg, 1.0)
        cx += 6


def _crop_and_scale(
    src_w: int,
    src_h: int,
    src_rgb: bytearray,
    crop: tuple[int, int, int, int],
    scale: int,
) -> tuple[int, int, bytearray]:
    x1, y1, x2, y2 = crop
    cw, ch = x2 - x1, y2 - y1
    out_w, out_h = cw * scale, ch * scale
    out = bytearray(out_w * out_h * 3)
    for sy in range(ch):
        src_row_off = (y1 + sy) * src_w * 3
        if scale == 1:
            dst_off = sy * out_w * 3
            out[dst_off : dst_off + cw * 3] = src_rgb[src_row_off + x1 * 3 : src_row_off + x2 * 3]
        else:
            row_scaled = bytearray(out_w * 3)
            for sx in range(cw):
                p = src_row_off + (x1 + sx) * 3
                r, g, b = src_rgb[p], src_rgb[p + 1], src_rgb[p + 2]
                base = sx * scale * 3
                for k in range(scale):
                    row_scaled[base + k * 3] = r
                    row_scaled[base + k * 3 + 1] = g
                    row_scaled[base + k * 3 + 2] = b
            for ky in range(scale):
                dst_off = (sy * scale + ky) * out_w * 3
                out[dst_off : dst_off + out_w * 3] = row_scaled
    return out_w, out_h, out


def parse_rect(spec: str) -> tuple[int, int, int, int]:
    parts = [int(p.strip()) for p in spec.split(",")]
    if len(parts) != 4:
        raise ValueError(f"expected x1,y1,x2,y2, got: {spec}")
    x1, y1, x2, y2 = parts
    if x2 <= x1 or y2 <= y1:
        raise ValueError(f"invalid rectangle {spec}: x2>x1 and y2>y1 required")
    return x1, y1, x2, y2


def parse_mark(spec: str) -> tuple[int, int, str]:
    coords, _, label = spec.partition(":")
    parts = [int(p.strip()) for p in coords.split(",")]
    if len(parts) != 2:
        raise ValueError(f"expected x,y[:label], got: {spec}")
    return parts[0], parts[1], label.strip() or f"({parts[0]},{parts[1]})"


def render_grid(
    in_path: str | Path,
    out_path: str | Path,
    *,
    step: int | None = None,
    crop: tuple[int, int, int, int] | None = None,
    scale: int = 1,
    marks: list[tuple[int, int, str]] | None = None,
) -> dict[str, Any]:
    src_w, src_h, src_rgb = read_png(in_path)
    if scale < 1:
        raise ValueError("scale must be >= 1")
    if crop is None:
        rect = (0, 0, src_w, src_h)
        eff_step = step if step is not None else 100
    else:
        x1 = max(0, min(src_w - 1, crop[0]))
        y1 = max(0, min(src_h - 1, crop[1]))
        x2 = max(x1 + 1, min(src_w, crop[2]))
        y2 = max(y1 + 1, min(src_h, crop[3]))
        rect = (x1, y1, x2, y2)
        eff_step = step if step is not None else 25
    if eff_step < 5:
        raise ValueError("step must be >= 5")

    out_w, out_h, buf = _crop_and_scale(src_w, src_h, src_rgb, rect, scale)
    ox, oy, rx2, ry2 = rect
    first_x = ((ox + eff_step - 1) // eff_step) * eff_step
    for gx in range(first_x, rx2, eff_step):
        px = (gx - ox) * scale
        major = gx % (eff_step * 2) == 0
        color = (255, 70, 70) if major else (255, 160, 60)
        alpha = 0.72 if major else 0.42
        for py in range(out_h):
            _blend_px(buf, out_w, out_h, px, py, color, alpha)
        _draw_text(buf, out_w, out_h, min(px + 2, max(0, out_w - 30)), 2, str(gx), fg=(255, 255, 0))

    first_y = ((oy + eff_step - 1) // eff_step) * eff_step
    for gy in range(first_y, ry2, eff_step):
        py = (gy - oy) * scale
        major = gy % (eff_step * 2) == 0
        color = (70, 210, 255) if major else (80, 170, 220)
        alpha = 0.72 if major else 0.42
        for px in range(out_w):
            _blend_px(buf, out_w, out_h, px, py, color, alpha)
        _draw_text(buf, out_w, out_h, 2, min(py + 2, max(0, out_h - 10)), str(gy), fg=(140, 255, 255))

    for mx, my, label in marks or []:
        if ox <= mx < rx2 and oy <= my < ry2:
            px = (mx - ox) * scale
            py = (my - oy) * scale
            for d in range(-10, 11):
                _blend_px(buf, out_w, out_h, px + d, py, (0, 255, 80), 0.95)
                _blend_px(buf, out_w, out_h, px, py + d, (0, 255, 80), 0.95)
            _draw_text(buf, out_w, out_h, min(px + 6, max(0, out_w - 60)), max(12, py - 12), label, fg=(0, 255, 120))

    write_png(out_path, out_w, out_h, buf)
    return {
        "src_size": [src_w, src_h],
        "out_size": [out_w, out_h],
        "crop": list(rect),
        "scale": scale,
        "step": eff_step,
        "out_path": str(Path(out_path)),
    }


def diff_images(
    before_path: str | Path,
    after_path: str | Path,
    *,
    region: tuple[int, int, int, int] | None = None,
    threshold: int = 8,
    out_path: str | Path | None = None,
) -> dict[str, Any]:
    bw, bh, brgb = read_png(before_path)
    aw, ah, argb = read_png(after_path)
    if (bw, bh) != (aw, ah):
        return {
            "changed": True,
            "size_mismatch": True,
            "before_size": [bw, bh],
            "after_size": [aw, ah],
        }
    x1, y1, x2, y2 = region if region is not None else (0, 0, aw, ah)
    x1, y1 = max(0, x1), max(0, y1)
    x2, y2 = min(aw, x2), min(ah, y2)

    changed_pixels = 0
    total_pixels = max(0, x2 - x1) * max(0, y2 - y1)
    total_abs = 0
    min_x, min_y, max_x, max_y = aw, ah, -1, -1
    vis = bytearray(len(argb)) if out_path else None
    if vis is not None:
        for i in range(len(argb)):
            vis[i] = argb[i] // 2

    for y in range(y1, y2):
        row_off = y * aw * 3
        for x in range(x1, x2):
            p = row_off + x * 3
            dr = abs(argb[p] - brgb[p])
            dg = abs(argb[p + 1] - brgb[p + 1])
            db = abs(argb[p + 2] - brgb[p + 2])
            delta = (dr + dg + db) / 3.0
            total_abs += dr + dg + db
            if max(dr, dg, db) >= threshold:
                changed_pixels += 1
                if x < min_x:
                    min_x = x
                if y < min_y:
                    min_y = y
                if x > max_x:
                    max_x = x
                if y > max_y:
                    max_y = y
                if vis is not None:
                    vis[p] = 255
                    vis[p + 1] = 40
                    vis[p + 2] = 220
            elif vis is not None and delta > 0:
                vis[p] = argb[p]

    bbox = [min_x, min_y, max_x, max_y] if changed_pixels > 0 else None
    if vis is not None and out_path is not None:
        if bbox is not None:
            _draw_text(vis, aw, ah, bbox[0], max(0, bbox[1] - 10), f"{bbox[0]},{bbox[1]}", fg=(255, 255, 0))
        write_png(out_path, aw, ah, vis)

    return {
        "changed": changed_pixels > 0,
        "changed_pixels": changed_pixels,
        "total_pixels": total_pixels,
        "changed_fraction": round(changed_pixels / total_pixels, 6) if total_pixels else 0.0,
        "mean_abs_delta": round(total_abs / (total_pixels * 3), 3) if total_pixels else 0.0,
        "changed_bbox": bbox,
        "diff_path": str(Path(out_path)) if out_path else None,
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Coordinate grid, zoomed ruler, and visual diff for cua-driver PNGs.")
    sub = ap.add_subparsers(dest="cmd", required=True)

    g = sub.add_parser("grid", help="overlay a screenshot-space coordinate grid (with optional crop/zoom/marks)")
    g.add_argument("input", help="input PNG path")
    g.add_argument("output", help="output PNG path")
    g.add_argument(
        "--step", type=int, help="grid spacing in original screenshot pixels (default 100, or 25 with --crop)"
    )
    g.add_argument("--crop", help="crop rectangle x1,y1,x2,y2 in original screenshot pixels")
    g.add_argument("--scale", type=int, default=1, help="integer upscale factor for fine toolbar crops")
    g.add_argument("--mark", action="append", default=[], help="mark x,y[:label] in original screenshot pixels")

    d = sub.add_parser("diff", help="compare before/after screenshots and report changed_bbox")
    d.add_argument("before", help="before PNG path")
    d.add_argument("after", help="after PNG path")
    d.add_argument("--region", help="optional x1,y1,x2,y2 region to inspect")
    d.add_argument("--threshold", type=int, default=8, help="per-channel pixel delta threshold (default 8)")
    d.add_argument("--out", help="optional output PNG highlighting changed pixels")

    args = ap.parse_args()
    if args.cmd == "grid":
        crop = parse_rect(args.crop) if args.crop else None
        marks = [parse_mark(m) for m in args.mark]
        report = render_grid(args.input, args.output, step=args.step, crop=crop, scale=args.scale, marks=marks)
    else:
        region = parse_rect(args.region) if args.region else None
        report = diff_images(args.before, args.after, region=region, threshold=args.threshold, out_path=args.out)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
