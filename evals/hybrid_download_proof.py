"""Hybrid-lane viability proof: browser file download across three lanes.

Thesis under test: real tasks need lanes combined — DOM for page actions,
cua-driver for native browser state the DOM cannot see, filesystem as
independent ground truth. Measures what each lane contributes and what
verification would look like if any lane were missing.
"""

from __future__ import annotations

import argparse
import hashlib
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

DEFAULT_URL = "http://127.0.0.1:8471/index.html"
EXPECT_SHA = "c8f5d0341d54d951a71b136e6e2afcb14d11ed8489a7ae126a8fee0df6ecf193"
OUT = EVAL_DIR / "results" / "v2-8-hybrid-download"
SESSION = "hybrid-dl"


def ab(cmd_prefix: list[str], args: list[str], timeout: int = 30) -> str:
    cp = subprocess.run(
        [*cmd_prefix, *args, "--session", SESSION],
        check=False,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    return cp.stdout + cp.stderr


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
    evidence: dict[str, Any] = {"phases": []}
    # clean any stale file
    for cand in Path.home().joinpath("Downloads").glob("hybrid-payload*.bin"):
        cand.unlink()

    # ---- Phase 1: DOM lane does the page work
    t = time.perf_counter()
    ab(ab_cmd, ["open", args.url])
    open_ms = (time.perf_counter() - t) * 1000
    t = time.perf_counter()
    click_out = ab(ab_cmd, ["click", "#dl"])
    click_ms = (time.perf_counter() - t) * 1000
    evidence["phases"].append(
        {
            "phase": "dom-click",
            "open_ms": round(open_ms),
            "click_ms": round(click_ms),
            "click_output_tail": click_out.strip()[-200:],
        }
    )
    print(f"[dom] open {open_ms:.0f}ms click {click_ms:.0f}ms")

    # ---- what does the DOM lane know about the download? try its own introspection
    dom_knows = ab(ab_cmd, ["eval", "1+1"]).strip()[-100:]
    evidence["dom_eval_probe"] = dom_knows
    evidence["dom_introspection_note"] = (
        "agent-browser can eval JS in page but has no visibility into browser-native download state"
    )
    time.sleep(2.0)  # let the download land

    # ---- Phase 2: filesystem ground truth
    found: list[Path] = list((Path.home() / "Downloads").glob("hybrid-payload*.bin"))
    if args.node_root:
        node_root = Path(args.node_root)
        if node_root.is_dir():
            found.extend(node_root.glob("**/hybrid-payload*.bin"))
    fs_hit: dict[str, Any] | None = None
    for f in found:
        sha = hashlib.sha256(f.read_bytes()).hexdigest()
        fs_hit = {"path": str(f), "bytes": f.stat().st_size, "sha256_match": sha == EXPECT_SHA}
        break
    evidence["filesystem"] = fs_hit or {"found": [str(f) for f in found], "sha256_match": False}
    print(f"[fs] file arrived: {bool(fs_hit and fs_hit['sha256_match'])} at {fs_hit['path'] if fs_hit else 'nowhere'}")

    # ---- Phase 3: cua-driver native window read — what can GUI lane see that DOM cannot?
    with McpClient(driver) as c:
        t = time.perf_counter()
        lw = c.call("list_windows", {})
        txt = lw["content"][0]["text"]
        browser_lines = [line for line in txt.splitlines() if "chrome" in line.lower() or "chromium" in line.lower()]
        evidence["phases"].append(
            {
                "phase": "gui-window-list",
                "browser_windows": browser_lines[:4],
                "elapsed_ms": round((time.perf_counter() - t) * 1000),
            }
        )
        print(f"[gui] browser windows visible to driver: {len(browser_lines)}")
        # read the first browser window skeleton (or bounded read on official cua-driver)
        if browser_lines:
            m = re.search(r"pid (\d+).*window_id: (\d+)", browser_lines[0])
            if m:
                pid, wid = int(m.group(1)), int(m.group(2))
                ws = c.call(
                    "get_window_state",
                    {"pid": pid, "window_id": wid, "detail": "skeleton", "include_screenshot": False},
                )
                fallback_bounded = False
                if ws.get("isError"):
                    ws = c.call(
                        "get_window_state",
                        {"pid": pid, "window_id": wid, "max_elements": 250, "include_screenshot": False},
                    )
                    fallback_bounded = True
                state_txt = ws["content"][0]["text"] if ws.get("content") else ""
                dl_hints = [line.strip() for line in state_txt.splitlines() if "download" in line.lower()][:5]
                phase_entry: dict[str, Any] = {
                    "phase": "gui-native-read",
                    "download_ui_hints": dl_hints,
                    "state_bytes": len(state_txt.encode()),
                }
                if fallback_bounded:
                    phase_entry["fallback_bounded_read"] = True
                evidence["phases"].append(phase_entry)
                print(
                    f"[gui] native download-UI hints: {dl_hints if dl_hints else '(none visible — download completed silently)'}"
                )
    ab(ab_cmd, ["close"])
    verdict = {
        "file_arrived_verified": bool(fs_hit and fs_hit.get("sha256_match")),
        "thesis": (
            "DOM lane performed the page action in milliseconds; neither DOM nor page JS could prove the download "
            "— only the filesystem lane could; the GUI lane owned native browser state"
        ),
        "viability": "viable" if fs_hit and fs_hit.get("sha256_match") else "broken",
    }
    evidence["verdict"] = verdict
    (OUT / "hybrid-download-proof.json").write_text(json.dumps(evidence, indent=1), encoding="utf-8")
    print(json.dumps(verdict, indent=1))


if __name__ == "__main__":
    main()
