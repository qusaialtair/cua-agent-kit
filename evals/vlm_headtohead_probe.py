"""Head-to-head VLM grounding probe: UI-TARS-1.5-7B vs the Holo1.5-3B baseline.

Same screenshot, same targets, same center-prompting rule as the v2-5 sidekick
probe. UI-TARS emits action-format output (click(start_box='(x,y)')) and may use
normalized 0-1000 coordinates, so parsing handles both raw and normalized forms
and reports the raw model output for audit. Honest cold prefill (cache_prompt=false).
"""

from __future__ import annotations

import argparse
import base64
import json
import re
import statistics
import struct
import subprocess
import time
import urllib.request
from pathlib import Path


def ask(port: int, img_b64: str, prompt: str) -> tuple[float, str, dict]:
    body = json.dumps(
        {
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64," + img_b64}},
                        {"type": "text", "text": prompt},
                    ],
                }
            ],
            "max_tokens": 96,
            "temperature": 0,
            "cache_prompt": False,
        }
    ).encode()
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/chat/completions", data=body, headers={"Content-Type": "application/json"}
    )
    t = time.perf_counter()
    with urllib.request.urlopen(req, timeout=180) as r:
        resp = json.loads(r.read())
    return (time.perf_counter() - t) * 1000, resp["choices"][0]["message"]["content"], resp.get("usage", {})


def parse_xy(out: str, w: int, h: int) -> tuple[tuple[int, int] | None, str | None]:
    m = re.search(r"\((\d+(?:\.\d+)?),\s*(\d+(?:\.\d+)?)\)", out)
    if not m:
        return None, None
    x, y = float(m.group(1)), float(m.group(2))
    scale = "raw"
    # If coords exceed image dims they must be normalized 0-1000; within dims treat as raw pixels.
    if x > w or y > h:
        x, y = x * w / 1000.0, y * h / 1000.0
        scale = "normalized-rescaled"
    return (round(x), round(y)), scale


def vram_used_mib() -> int:
    out = subprocess.run(
        ["nvidia-smi", "--query-gpu=memory.used", "--format=csv,noheader,nounits"],
        check=False,
        capture_output=True,
        text=True,
    )
    return int(out.stdout.strip().splitlines()[0])


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--llama-server", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--mmproj", required=True)
    ap.add_argument("--screenshot", required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--port", type=int, default=8302)
    ap.add_argument("--out", required=True)
    ap.add_argument("--label", default="ui-tars-1.5-7b-q4km")
    args = ap.parse_args()

    baseline = vram_used_mib()
    outdir = Path(args.out)
    outdir.mkdir(parents=True, exist_ok=True)
    with open(outdir / "llama-server-uitars.log", "w", encoding="utf-8") as log:
        proc = subprocess.Popen(
            [
                args.llama_server,
                "-m",
                args.model,
                "--mmproj",
                args.mmproj,
                "-ngl",
                "99",
                "-c",
                "8192",
                "--port",
                str(args.port),
                "--host",
                "127.0.0.1",
            ],
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        try:
            deadline = time.time() + 180
            while time.time() < deadline:
                try:
                    health = json.loads(
                        urllib.request.urlopen(f"http://127.0.0.1:{args.port}/health", timeout=2).read()
                    )
                    if health.get("status") == "ok":
                        break
                except Exception:
                    time.sleep(1)
            else:
                raise RuntimeError("llama-server did not become healthy")
            loaded = vram_used_mib()
            img = Path(args.screenshot).read_bytes()
            img_b64 = base64.b64encode(img).decode()
            w, h = struct.unpack(">II", img[16:24])
            print(f"screenshot {w}x{h}")
            targets = {
                "Submit eval form button": (33, 189, 316, 354),
                "Name text input field": (32, 719, 122, 158),
                "Message text area": (32, 718, 200, 297),
            }
            rows = []
            for rep in range(args.reps):
                for name, (x0, x1, y0, y1) in targets.items():
                    ms, out, usage = ask(
                        args.port,
                        img_b64,
                        f"Locate the center of the {name}. Respond with only the coordinates (x, y).",
                    )
                    xy, scale = parse_xy(out, w, h)
                    hit = bool(xy) and x0 <= xy[0] <= x1 and y0 <= xy[1] <= y1
                    rows.append(
                        {
                            "rep": rep,
                            "target": name,
                            "cold_ms": round(ms, 1),
                            "hit": hit,
                            "xy": xy,
                            "scale": scale,
                            "raw_output": out[:160],
                            "prompt_tokens": usage.get("prompt_tokens"),
                        }
                    )
                    print(f"  rep{rep} {name}: {round(ms)}ms hit={hit} xy={xy} raw={out[:80]!r}")
            lat = [r["cold_ms"] for r in rows]
            result = {
                "label": args.label,
                "baseline_vram_mib": baseline,
                "loaded_vram_mib": loaded,
                "vram_delta_mib": loaded - baseline,
                "cold_latency_ms": {
                    "median": round(statistics.median(lat), 1),
                    "min": round(min(lat), 1),
                    "max": round(max(lat), 1),
                },
                "hits": f"{sum(r['hit'] for r in rows)}/{len(rows)}",
                "rows": rows,
            }
            (outdir / "vlm-headtohead-uitars.json").write_text(json.dumps(result, indent=1), encoding="utf-8")
            print(json.dumps({k: v for k, v in result.items() if k != "rows"}, indent=1))
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
            time.sleep(3)
            print("post-shutdown vram mib:", vram_used_mib())


if __name__ == "__main__":
    main()
