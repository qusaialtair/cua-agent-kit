import argparse
import functools
import json
import threading
import time
import traceback
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from cua_mcp import McpClient, structured, tool_ok, tool_error_text


class QuietHttpHandler(SimpleHTTPRequestHandler):
    def log_message(self, _format, *args):
        pass


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--driver", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    fixtures = Path(__file__).resolve().parent / "fixtures"
    server = ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(QuietHttpHandler, directory=str(fixtures)))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    session = f"deep-cdp-{int(time.time() * 1000)}"
    client = McpClient(args.driver)
    result = {}
    try:
        client.start()
        prepare = client.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}, "session": session},
            timeout=70,
        )
        if not tool_ok(prepare):
            raise RuntimeError(f"browser_prepare failed: {tool_error_text(prepare)}")
        pid = int(structured(prepare).get("prepared_pid") or 0)
        rows = []
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline and not rows:
            rows = structured(client.call("list_windows", {"pid": pid, "session": session}, timeout=10)).get("windows") or []
            if not rows:
                time.sleep(0.2)
        if not rows:
            raise RuntimeError("isolated browser window did not appear")
        window_id = int(rows[0]["window_id"])
        bind = client.call("get_browser_state", {"pid": pid, "window_id": window_id, "session": session}, timeout=30)
        if not tool_ok(bind):
            raise RuntimeError(f"browser bind failed: {tool_error_text(bind)}")
        bind_data = structured(bind)
        target_id = str(bind_data.get("target_id") or "")
        tabs = bind_data.get("tabs") or []
        tab_id = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        port = int(server.server_address[1])
        nav = client.call(
            "browser_navigate",
            {"target_id": target_id, "tab_id": tab_id, "url": f"http://127.0.0.1:{port}/deep-cdp.html", "session": session},
            timeout=30,
        )
        if not tool_ok(nav):
            raise RuntimeError(f"browser_navigate failed: {tool_error_text(nav)}")
        time.sleep(0.7)
        started = time.monotonic()
        snap = client.call(
            "get_browser_state",
            {"target_id": target_id, "tab_id": tab_id, "snapshot_format": "semantic_v2", "session": session},
            timeout=35,
        )
        elapsed = round(time.monotonic() - started, 3)
        snap_data = structured(snap)
        text = json.dumps(snap_data, ensure_ascii=False, sort_keys=True)
        refs = snap_data.get("refs") or []
        target_refs = [r for r in refs if "Deep CDP target" in json.dumps(r, ensure_ascii=False)]
        result.update(
            {
                "status": "pass" if tool_ok(snap) and target_refs and elapsed < 10.0 and (snap_data.get("snapshot") or {}).get("complete") is True else "fail",
                "elapsed_s": elapsed,
                "snapshot_ok": tool_ok(snap),
                "snapshot_error": None if tool_ok(snap) else tool_error_text(snap),
                "target_found": bool(target_refs),
                "target_refs": target_refs,
                "refs_count": len(refs),
                "snapshot_complete": (snap_data.get("snapshot") or {}).get("complete"),
                "snapshot_object": snap_data.get("snapshot"),
                "snapshot_scope": (snap_data.get("snapshot") or {}).get("scope"),
                "selected_nodes": (snap_data.get("snapshot") or {}).get("selected_nodes"),
                "total_nodes": (snap_data.get("snapshot") or {}).get("total_nodes"),
            }
        )
        if not tool_ok(snap):
            result["error"] = "semantic_v2 snapshot failed"
            return 1
        if not target_refs:
            result["error"] = "semantic_v2 snapshot omitted the deep target"
            return 1
        if elapsed >= 10.0:
            result["error"] = "semantic_v2 snapshot waited out the deep-reply timeout"
            return 1
        if (snap_data.get("snapshot") or {}).get("complete") is not True:
            result["error"] = "semantic_v2 snapshot remained incomplete"
            return 1
        return 0
    except Exception as exc:
        result.update({"status": "fail", "error": str(exc), "traceback": traceback.format_exc()})
        return 1
    finally:
        try:
            client.call("end_session", {"session": session}, timeout=10)
        except Exception:
            pass
        try:
            client.close()
        except Exception:
            pass
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
        out.write_text(json.dumps(result, indent=2), encoding="utf-8")


if __name__ == "__main__":
    raise SystemExit(main())
