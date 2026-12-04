"""Head-to-head browser lane bakeoff for the kit's local form task.

Measures the same semantic outcome through cua-driver typed browser tools,
Microsoft Playwright MCP, and Vercel agent-browser. Stagehand's LLM primitives
are reported as blocked when no model credential/endpoint is configured.
"""

from __future__ import annotations

import argparse
import functools
import http.server
import json
import os
import queue
import re
import socketserver
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

EVAL_DIR = Path(__file__).resolve().parent
TOOLS_DIR = EVAL_DIR.parent / "tools"
sys.path.insert(0, str(EVAL_DIR))
sys.path.insert(0, str(TOOLS_DIR))

from cua_mcp import McpClient, structured  # noqa: E402
from resolve import resolve_agent_browser_cmd, resolve_driver  # noqa: E402
from run import EvalContext, task_browser_form_submit  # noqa: E402


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args: Any) -> None:
        pass


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def serve_fixtures() -> tuple[Server, threading.Thread, str]:
    fixtures = EVAL_DIR / "fixtures"
    srv = Server(("127.0.0.1", 0), functools.partial(Quiet, directory=str(fixtures)))
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, th, f"http://127.0.0.1:{srv.server_address[1]}/form.html"


def text_of(result: dict[str, Any]) -> str:
    return "\n".join(str(x.get("text") or "") for x in result.get("content") or [] if isinstance(x, dict))


class StdioMcp:
    def __init__(self, cmd: list[str]) -> None:
        self.cmd = cmd
        self.i = 0
        self.q: queue.Queue[tuple[str, str]] = queue.Queue()
        self.p: subprocess.Popen[str] | None = None

    def start(self) -> None:
        self.p = subprocess.Popen(
            self.cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        assert self.p.stdout is not None
        assert self.p.stderr is not None
        threading.Thread(target=self._rd, args=(self.p.stdout, "out"), daemon=True).start()
        threading.Thread(target=self._rd, args=(self.p.stderr, "err"), daemon=True).start()
        self.req(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "browser-bakeoff", "version": "1"},
            },
        )
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})

    def _rd(self, s: Any, label: str) -> None:
        for line in iter(s.readline, ""):
            self.q.put((label, line))

    def send(self, x: dict[str, Any]) -> None:
        assert self.p is not None and self.p.stdin is not None
        self.p.stdin.write(json.dumps(x, separators=(",", ":")) + "\n")
        self.p.stdin.flush()

    def req(self, method: str, params: dict[str, Any], timeout: float = 30) -> dict[str, Any]:
        self.i += 1
        rid = self.i
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            lab, line = self.q.get(timeout=max(1, end - time.monotonic()))
            if lab == "err":
                continue
            try:
                msg = json.loads(line)
            except Exception:
                continue
            if msg.get("id") == rid:
                if "error" in msg:
                    raise RuntimeError(json.dumps(msg["error"]))
                return msg.get("result") or {}
        raise TimeoutError(method)

    def call(self, tool: str, args: dict[str, Any] | None = None, timeout: float = 30) -> dict[str, Any]:
        return self.req("tools/call", {"name": tool, "arguments": args or {}}, timeout)

    def close(self) -> None:
        if not self.p:
            return
        try:
            self.call("browser_close", {}, 5)
        except Exception:
            pass
        try:
            if self.p.stdin is not None:
                self.p.stdin.close()
            self.p.wait(timeout=2)
        except Exception:
            try:
                self.p.kill()
            except Exception:
                pass


class InstrumentedCtx(EvalContext):
    def __init__(self, *a: Any) -> None:
        super().__init__(*a)
        self.snapshot_bytes = 0
        self.tool_calls = 0
        self.action_calls = 0

    def call(self, tool: str, arguments: dict[str, Any] | None = None, **kw: Any) -> dict[str, Any]:
        self.tool_calls += 1
        if tool in {"browser_click", "browser_type", "browser_navigate", "browser_pointer"}:
            self.action_calls += 1
        r = super().call(tool, arguments, **kw)
        if tool == "get_browser_state":
            self.snapshot_bytes += len(json.dumps(structured(r), ensure_ascii=False))
        return r


def run_cua(driver: str) -> dict[str, Any]:
    client = McpClient(driver)
    client.start()
    try:
        with tempfile.TemporaryDirectory() as td:
            ctx = InstrumentedCtx(client, "v24-bakeoff-cua", Path(td))
            details = task_browser_form_submit(ctx)
            return {
                "status": "pass",
                "details": details,
                "snapshot_bytes": ctx.snapshot_bytes,
                "tool_calls": ctx.tool_calls,
                "action_calls": ctx.action_calls,
            }
    finally:
        client.close()


def run_playwright(node_root: str | None, url: str) -> dict[str, Any]:
    if not node_root:
        raise RuntimeError("Playwright MCP lane requires --node-root containing node_modules/@playwright/mcp")
    cli = Path(node_root) / "node_modules/@playwright/mcp/cli.js"
    if not cli.is_file():
        raise RuntimeError(f"Playwright MCP not found at {cli}")
    m = StdioMcp(["node", str(cli), "--browser", "msedge", "--isolated", "--headless"])
    m.start()
    snap_bytes = 0
    calls = 0
    actions = 0
    snap = ""
    try:
        for name, args in [("browser_navigate", {"url": url}), ("browser_snapshot", {})]:
            r = m.call(name, args)
            calls += 1
            actions += name == "browser_navigate"
            if name == "browser_snapshot":
                snap = text_of(r)
                snap_bytes += len(snap)

        def ref(label: str) -> str | None:
            mm = re.search(r'textbox "' + re.escape(label) + r'" \[ref=(e\d+)\]', snap)
            return mm.group(1) if mm else None

        nr, mr = ref("Name"), ref("Message")
        sm = re.search(r'button "Submit eval form" \[ref=(e\d+)\]', snap)
        if not (nr and mr and sm):
            raise RuntimeError("missing playwright refs")
        sr = sm.group(1)
        for target, text in [(nr, "Ada"), (mr, "cua-browser-check")]:
            m.call("browser_type", {"target": target, "text": text, "element": "form textbox"})
            calls += 1
            actions += 1
        m.call("browser_click", {"target": sr, "element": "submit button"})
        calls += 1
        actions += 1
        r = m.call("browser_snapshot", {})
        calls += 1
        final = text_of(r)
        snap_bytes += len(final)
        if "submitted name=Ada; message=cua-browser-check" not in final:
            raise RuntimeError("final snapshot missing result")
        return {"status": "pass", "snapshot_bytes": snap_bytes, "tool_calls": calls, "action_calls": actions}
    finally:
        m.close()


def ab(cmd_prefix: list[str], args: list[str], session: str) -> str:
    cp = subprocess.run(
        [*cmd_prefix, *args, "--session", session],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if cp.returncode:
        raise RuntimeError((cp.stderr + cp.stdout).strip()[:500])
    return cp.stdout


def run_agent_browser(cmd_prefix: list[str], url: str, run_id: int) -> dict[str, Any]:
    session = "v24bakeoff" + str(run_id) + str(int(time.time() * 1000) % 100000)
    snap_bytes = 0
    calls = 0
    actions = 0
    try:
        ab(cmd_prefix, ["open", url], session)
        calls += 1
        actions += 1
        snap = ab(cmd_prefix, ["snapshot", "-i"], session)
        calls += 1
        snap_bytes += len(snap)

        def ref(role: str, name: str) -> str | None:
            mm = re.search(role + r' "' + re.escape(name) + r'" \[ref=(e\d+)\]', snap)
            return mm.group(1) if mm else None

        nr, mr, sr = ref("textbox", "Name"), ref("textbox", "Message"), ref("button", "Submit eval form")
        if not (nr and mr and sr):
            raise RuntimeError("missing agent-browser refs")
        for target, text in [(nr, "Ada"), (mr, "cua-browser-check")]:
            ab(cmd_prefix, ["fill", "@" + target, text], session)
            calls += 1
            actions += 1
        ab(cmd_prefix, ["click", "@" + sr], session)
        calls += 1
        actions += 1
        final = ab(cmd_prefix, ["snapshot"], session)
        calls += 1
        snap_bytes += len(final)
        if "submitted name=Ada; message=cua-browser-check" not in final:
            raise RuntimeError("final snapshot missing result")
        return {"status": "pass", "snapshot_bytes": snap_bytes, "tool_calls": calls, "action_calls": actions}
    finally:
        try:
            ab(cmd_prefix, ["close"], session)
        except Exception:
            pass


def one_lane(name: str, fn: Any, runs: int) -> dict[str, Any]:
    rows = []
    for i in range(runs):
        t = time.monotonic()
        try:
            out = fn(i)
            elapsed = time.monotonic() - t
        except Exception as e:
            out = {"status": "fail", "error": str(e)[:500]}
            elapsed = time.monotonic() - t
        out["duration_s"] = round(elapsed, 3)
        rows.append(out)
    ok = [r for r in rows if r["status"] == "pass"]
    return {
        "lane": name,
        "runs": rows,
        "passes": len(ok),
        "median_duration_s": round(statistics.median([r["duration_s"] for r in ok]), 3) if ok else None,
        "median_snapshot_bytes": int(statistics.median([r.get("snapshot_bytes", 0) for r in ok])) if ok else None,
        "median_action_calls": statistics.median([r.get("action_calls", 0) for r in ok]) if ok else None,
    }


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--driver", help="path to cua-driver executable (or set CUA_DRIVER)")
    ap.add_argument("--agent-browser", help="path to agent-browser executable or CLI script")
    ap.add_argument("--node-root", help="directory containing node_modules for Playwright MCP / agent-browser")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--out", required=True)
    a = ap.parse_args()

    driver = resolve_driver(a.driver)
    ab_cmd = resolve_agent_browser_cmd(a.agent_browser, node_root=a.node_root)

    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    srv, th, url = serve_fixtures()
    lanes = []
    try:
        lanes.append(one_lane("cua-driver typed browser", lambda _i: run_cua(driver), a.runs))
        lanes.append(one_lane("Playwright MCP", lambda _i: run_playwright(a.node_root, url), a.runs))
        lanes.append(one_lane("agent-browser CLI", lambda i: run_agent_browser(ab_cmd, url, i), a.runs))
        creds = [
            k for k in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GOOGLE_API_KEY", "GEMINI_API_KEY"] if os.environ.get(k)
        ]
        lanes.append(
            {
                "lane": "Stagehand primitives",
                "status": "blocked" if not creds else "not_implemented",
                "reason": (
                    "no LLM credential/endpoint configured; act/observe/extract primitives require a model"
                    if not creds
                    else "credential present but local proof driver not implemented"
                ),
                "runs": [],
            }
        )
    finally:
        srv.shutdown()
        srv.server_close()
        th.join(timeout=2)
    result = {
        "task": "local form fill/submit",
        "url_shape": "same eval fixture",
        "lanes": lanes,
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    (out / "browser-lane-bakeoff.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
