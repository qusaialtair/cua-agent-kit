"""V2-5 VLM sidekick probe: measure a local vision model grounding GUI elements.

Starts llama-server with a Holo1.5 GGUF + mmproj, sends the eval-form screenshot
with cache_prompt=false (honest cold vision prefill), validates predicted points
against ground-truth element boxes, records latency/VRAM, then terminates the
server. Reproduces logs/v25-holo-cold.json; evidence consolidated in
results/v2-5-small-model-cascade/vlm-sidekick-probe.json.
"""

from __future__ import annotations

import argparse
import base64
import json
import re
import statistics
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
    with urllib.request.urlopen(req, timeout=120) as r:
        resp = json.loads(r.read())
    return (time.perf_counter() - t) * 1000, resp["choices"][0]["message"]["content"], resp.get("usage", {})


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
    ap.add_argument("--model", required=True, help="Holo1.5 Q4_K_M gguf")
    ap.add_argument("--mmproj", required=True)
    ap.add_argument("--screenshot", required=True)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--port", type=int, default=8301)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    baseline = vram_used_mib()
    outdir = Path(args.out)
    outdir.mkdir(parents=True, exist_ok=True)
    with open(outdir / "llama-server.log", "w", encoding="utf-8") as log:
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
            deadline = time.time() + 120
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
            img_b64 = base64.b64encode(Path(args.screenshot).read_bytes()).decode()
            targets = {
                "Submit eval form button": (33, 189, 316, 354),
                "Name text input field": (32, 719, 122, 158),
                "Message text area": (32, 718, 200, 297),
            }
            rows = []
            for rep in range(args.reps):
                for name, (x0, x1, y0, y1) in targets.items():
                    ms, out, usage = ask(
                        args.port, img_b64, f"Locate the {name}. Respond with only the coordinates (x, y)."
                    )
                    m = re.search(r"\((\d+),\s*(\d+)\)", out)
                    rows.append(
                        {
                            "rep": rep,
                            "target": name,
                            "cold_ms": round(ms, 1),
                            "hit": bool(m) and x0 <= int(m.group(1)) <= x1 and y0 <= int(m.group(2)) <= y1,
                            "xy": m.groups() if m else None,
                            "prompt_tokens": usage.get("prompt_tokens"),
                        }
                    )
            lat = [r["cold_ms"] for r in rows]
            result = {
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
            (outdir / "vlm-sidekick-probe.json").write_text(json.dumps(result, indent=1), encoding="utf-8")
            print(json.dumps(result, indent=1)[:600])
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()


if __name__ == "__main__":
    main()
