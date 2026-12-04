"""V2-5 L2 loop closure proof: pixel-only form completion through a local VLM.

No accessibility refs, no DOM selectors: screenshot -> Holo1.5-3B grounds the
target -> agent-browser mouse clicks the predicted coordinates -> real keystrokes
type into whatever received focus -> exact result verified in a fresh snapshot.
This closes the VLM-coordinate->click->verify loop that vlm_sidekick_probe.py
only measured as grounding accuracy.
"""

from __future__ import annotations

import argparse
import base64
import functools
import http.server
import json
import os
import re
import shutil
import socketserver
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path

EVAL_DIR = Path(__file__).resolve().parent


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args: object) -> None:
        pass


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def resolve_ab_cmd(agent_browser: str | None = None, node_root: str | None = None) -> list[str]:
    tools_dir = str(EVAL_DIR.parent / "tools")
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    try:
        from resolve import resolve_agent_browser_cmd

        return resolve_agent_browser_cmd(agent_browser, node_root=node_root)
    except ImportError:
        pass

    explicit = agent_browser or os.environ.get("CUA_AGENT_BROWSER")
    if explicit:
        path = Path(explicit)
        if not path.is_file():
            raise FileNotFoundError(f"agent-browser not found: {path}")
        return ["node", str(path)] if path.suffix.lower() in {".js", ".mjs", ".cjs"} else [str(path)]

    if node_root:
        cli = Path(node_root) / "node_modules" / "agent-browser" / "bin" / "agent-browser.js"
        if cli.is_file():
            return ["node", str(cli)]
        raise FileNotFoundError(f"agent-browser.js not found under --node-root: {cli}")

    which = shutil.which("agent-browser")
    if which:
        return [which]

    local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
    standalone = local_app_data / "Programs" / "agent-browser" / "agent-browser.exe"
    if standalone.is_file():
        return [str(standalone)]

    env_root = os.environ.get("CUA_BROWSER_NODE_ROOT")
    if env_root:
        cli = Path(env_root) / "node_modules" / "agent-browser" / "bin" / "agent-browser.js"
        if cli.is_file():
            return ["node", str(cli)]

    raise FileNotFoundError("agent-browser not found; pass --agent-browser, --node-root, or install on PATH")


def serve() -> tuple[Server, threading.Thread, str]:
    srv = Server(("127.0.0.1", 0), functools.partial(Quiet, directory=str(EVAL_DIR / "fixtures")))
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, th, f"http://127.0.0.1:{srv.server_address[1]}/form.html"


def ab(ab_cmd: list[str], args: list[str], session: str) -> str:
    cp = subprocess.run(
        [*ab_cmd, *args, "--session", session],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if cp.returncode:
        raise RuntimeError((cp.stderr + cp.stdout).strip()[:400])
    return cp.stdout


def ground(port: int, img_b64: str, prompt: str) -> tuple[int, int, float]:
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
        }
    ).encode()
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/chat/completions", data=body, headers={"Content-Type": "application/json"}
    )
    t = time.perf_counter()
    with urllib.request.urlopen(req, timeout=60) as r:
        resp = json.loads(r.read())
    dt = (time.perf_counter() - t) * 1000
    m = re.search(r"\((\d+),\s*(\d+)\)", resp["choices"][0]["message"]["content"])
    if not m:
        raise RuntimeError("no coordinates in VLM response: " + resp["choices"][0]["message"]["content"][:120])
    return int(m.group(1)), int(m.group(2)), round(dt, 1)


def click_xy(ab_cmd: list[str], session: str, x: int, y: int) -> None:
    ab(ab_cmd, ["mouse", "move", str(x), str(y)], session)
    ab(ab_cmd, ["mouse", "down"], session)
    ab(ab_cmd, ["mouse", "up"], session)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--agent-browser", help="Path to standalone agent-browser executable or CLI script")
    ap.add_argument("--node-root", help="Directory containing node_modules/agent-browser")
    ap.add_argument("--llama-server", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--mmproj", required=True)
    ap.add_argument("--port", type=int, default=8302)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    ab_cmd = resolve_ab_cmd(args.agent_browser, args.node_root)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    steps = []
    with open(out / "llama-server.log", "w", encoding="utf-8") as log:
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
                raise RuntimeError("llama-server not healthy")
            srv, th, url = serve()
            session = f"v25loop{int(time.time()) % 100000}"
            started = time.monotonic()
            try:
                ab(ab_cmd, ["open", url], session)
                shot = str(out / "loop-screenshot.png")
                ab(ab_cmd, ["screenshot", shot], session)
                img_b64 = base64.b64encode(Path(shot).read_bytes()).decode()
                plan = [
                    ("Name text input field", "type", "Ada"),
                    ("Message text area", "type", "cua-browser-check"),
                    ("Submit eval form button", "click", None),
                ]
                for label, kind, text in plan:
                    x, y, ms = ground(
                        args.port,
                        img_b64,
                        f"Locate the center of the {label}. Respond with only the coordinates (x, y).",
                    )
                    click_xy(ab_cmd, session, x, y)
                    if kind == "type" and text is not None:
                        ab(ab_cmd, ["keyboard", "type", text], session)
                    steps.append({"target": label, "xy": [x, y], "grounding_ms": ms})
                final = ab(ab_cmd, ["snapshot"], session)
                ok = "submitted name=Ada; message=cua-browser-check" in final
                result: dict = {
                    "proof": "V2-5 L2 pixel-only loop closure",
                    "status": "pass" if ok else "fail",
                    "steps": steps,
                    "total_s": round(time.monotonic() - started, 2),
                    "note": "no accessibility refs or DOM selectors used for any action; verification via fresh snapshot",
                    "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                }
                if not ok:
                    result["final_excerpt"] = final[:300]
            finally:
                try:
                    ab(ab_cmd, ["close"], session)
                except Exception:
                    pass
                srv.shutdown()
                srv.server_close()
                th.join(timeout=2)
            (out / "vlm-loop-proof.json").write_text(json.dumps(result, indent=1), encoding="utf-8")
            print(json.dumps(result, indent=1))
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()


if __name__ == "__main__":
    main()
