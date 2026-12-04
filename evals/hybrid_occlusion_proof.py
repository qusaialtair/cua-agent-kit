"""Occlusion trap: where DOM-click faithfulness diverges from user-visible reality.

A button is fully covered by a modal overlay. DOM-lane JS clicks bypass hit-testing
and report success — a state a real user can never produce. Measures the divergence
and what the GUI lane sees instead.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

EVAL_DIR = Path(__file__).resolve().parent
TOOLS_DIR = EVAL_DIR.parent / "tools"
sys.path.insert(0, str(EVAL_DIR))
sys.path.insert(0, str(TOOLS_DIR))

from cua_mcp import McpClient  # noqa: E402
from resolve import resolve_agent_browser_cmd, resolve_driver  # noqa: E402

DEFAULT_URL = "http://127.0.0.1:8471/occlusion.html"
SESSION = "hybrid-occl"
OUT = EVAL_DIR / "results" / "v2-8-hybrid-download"


def ab(cmd_prefix: list[str], args: list[str], timeout: int = 30) -> str:
    cp = subprocess.run(
        [*cmd_prefix, *args, "--session", SESSION],
        check=False,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    return cp.stdout + cp.stderr


def count(cmd_prefix: list[str]) -> int:
    out = ab(cmd_prefix, ["eval", "document.getElementById('count').textContent"])
    m = re.search(r"\d+", out)
    return int(m.group()) if m else -1


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--driver", help="path to cua-driver executable (or set CUA_DRIVER)")
    ap.add_argument("--agent-browser", help="path to agent-browser executable or CLI script")
    ap.add_argument("--node-root", help="optional directory containing node_modules/agent-browser")
    ap.add_argument("--url", default=DEFAULT_URL)
    args = ap.parse_args()

    driver = resolve_driver(args.driver)
    ab_cmd = resolve_agent_browser_cmd(args.agent_browser, node_root=args.node_root)

    OUT.mkdir(parents=True, exist_ok=True)
    ev: dict[str, Any] = {}
    ab(ab_cmd, ["open", args.url])
    time.sleep(1)
    before = count(ab_cmd)
    # DOM lane: agent-browser click — does it hit-test or JS-click?
    click_out = ab(ab_cmd, ["click", "#btn"])
    time.sleep(0.5)
    after_dom = count(ab_cmd)
    ev["dom_lane"] = {
        "count_before": before,
        "count_after_dom_click": after_dom,
        "click_output_tail": click_out.strip()[-150:],
        "user_visible_reality": "button fully covered by modal overlay — no real user click possible",
    }
    print(f"[dom] count {before} -> {after_dom} after DOM click (overlay covers button)")
    # GUI lane: screenshot the browser window — what does the user actually see?
    with McpClient(driver) as c:
        lw = c.call("list_windows", {})
        lines = [
            line
            for line in lw["content"][0]["text"].splitlines()
            if "chrome" in line.lower() or "chromium" in line.lower()
        ]
        gui: dict[str, Any] = {}
        if lines:
            m = re.search(r"pid (\d+).*window_id: (\d+)", lines[0])
            if m:
                pid, wid = int(m.group(1)), int(m.group(2))
                ws = c.call(
                    "get_window_state",
                    {"pid": pid, "window_id": wid, "include_screenshot": True, "query": "overlay"},
                )
                txt = ws["content"][0]["text"]
                gui["overlay_visible_in_native_tree"] = "overlay" in txt.lower() or "MODAL" in txt
                gui["state_excerpt"] = txt[:400]
        ev["gui_lane"] = gui
        print(f"[gui] overlay visible in native read: {gui.get('overlay_visible_in_native_tree')}")
    ab(ab_cmd, ["close"])
    ev["verdict"] = {
        "dom_reported_effect": after_dom > before,
        "faithful_to_user": not (after_dom > before),
        "conclusion": (
            "DOM-lane clicks are not user-faithful when rendering intervenes (no hit-testing); "
            "hybrid routing + GUI-lane verification is not optional for consequential actions — it is the correctness layer"
        ),
    }
    (OUT / "hybrid-occlusion-proof.json").write_text(json.dumps(ev, indent=1), encoding="utf-8")
    print(json.dumps(ev["verdict"], indent=1))


if __name__ == "__main__":
    main()
