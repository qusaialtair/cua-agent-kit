import argparse
import json
import os
import shutil
import tempfile
import threading
import time
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from cua_mcp import McpClient, structured, tool_ok, tool_error_text

FIXTURES = Path(__file__).resolve().parent / "fixtures"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, _format, *args):
        pass

    def _send(self, body: bytes, filename: str | None = None):
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        if filename:
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Disposition", f'attachment; filename="{filename}"')
        else:
            self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path == "/download-timeout.html":
            self._send((FIXTURES / "download-timeout.html").read_bytes())
            return
        if path == "/fixture.txt":
            self._send((FIXTURES / "fixture.txt").read_bytes(), "fixture.txt")
            return
        if path in ("/slow-long.txt", "/slow-short.txt"):
            filename = path.rsplit("/", 1)[-1]
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Disposition", f'attachment; filename="{filename}"')
            chunk = (filename + "\n").encode() * 50
            self.send_header("Content-Length", str(len(chunk) * 8))
            self.end_headers()
            for _ in range(8):
                self.wfile.write(chunk)
                self.wfile.flush()
                time.sleep(0.3)
            return
        self.send_error(404)


def canonical_download_dir(path: str) -> str:
    real = os.path.realpath(path)
    unc_prefix = chr(92) * 2 + "?" + chr(92)
    if os.name == "nt" and not real.startswith(unc_prefix):
        return unc_prefix + real
    return real


def ref_named(snapshot: dict, name: str) -> str:
    for ref in snapshot.get("refs") or []:
        if ref.get("name") == name:
            return str(ref.get("ref") or "")
    raise RuntimeError(f"semantic snapshot did not expose {name!r}: {snapshot.get('refs')}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--driver", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    session = f"download-timeout-{int(time.time() * 1000)}"
    client = McpClient(args.driver)
    tempdir = tempfile.mkdtemp(prefix="cua-download-proof-")
    result = {"destination_root": tempdir}
    try:
        client.start()
        prepare = client.call("browser_prepare", {"allow_launch": True, "profile": {"mode": "isolated_new"}, "session": session}, timeout=70)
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
        port = server.server_address[1]
        nav = client.call("browser_navigate", {"target_id": target_id, "tab_id": tab_id, "url": f"http://127.0.0.1:{port}/download-timeout.html", "session": session}, timeout=30)
        if not tool_ok(nav):
            raise RuntimeError(f"browser_navigate failed: {tool_error_text(nav)}")
        time.sleep(0.7)
        snap = client.call("get_browser_state", {"target_id": target_id, "tab_id": tab_id, "snapshot_format": "semantic_v2", "session": session}, timeout=30)
        if not tool_ok(snap):
            raise RuntimeError(f"semantic snapshot failed: {tool_error_text(snap)}")
        snap_data = structured(snap)
        destination = canonical_download_dir(tempdir)
        result["canonical_destination_root"] = destination

        def download(link_name: str, timeout_ms: int):
            started = time.monotonic()
            response = client.call(
                "browser_download",
                {
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "ref": ref_named(snap_data, link_name),
                    "destination_root": destination,
                    "timeout_ms": timeout_ms,
                    "session": session,
                },
                timeout=20,
            )
            return response, round(time.monotonic() - started, 3)

        long_response, long_elapsed = download("Download slow long fixture", 5000)
        short_response, short_elapsed = download("Download slow short fixture", 1)
        files = sorted(p.name for p in Path(tempdir).iterdir())

        def completed_download(response):
            data = structured(response)
            download_id = str(data.get("download_id") or "")
            path = Path(tempdir) / download_id if download_id else None
            return (
                tool_ok(response)
                and data.get("status") == "completed"
                and path is not None
                and path.is_file()
                and path.stat().st_size == int(data.get("bytes") or -1)
            )

        long_completed = completed_download(long_response)
        short_completed = completed_download(short_response)
        short_refused = structured(short_response).get("status") == "refused" and "within 1 ms" in tool_error_text(short_response)
        result.update(
            {
                "status": "pass" if long_completed and short_refused and not short_completed else "fail",
                "long": {"ok": tool_ok(long_response), "elapsed_s": long_elapsed, "error": tool_error_text(long_response), "structured": structured(long_response)},
                "short": {"ok": tool_ok(short_response), "elapsed_s": short_elapsed, "error": tool_error_text(short_response), "structured": structured(short_response)},
                "long_completed": long_completed,
                "short_completed": short_completed,
                "files": files,
            }
        )
        if not long_completed:
            result["error"] = "timeout_ms=5000 slow download did not complete"
            return 1
        if not short_refused or short_completed:
            result["error"] = "timeout_ms=1 slow download did not refuse before completion"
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
        shutil.rmtree(tempdir, ignore_errors=True)
        out.write_text(json.dumps(result, indent=2), encoding="utf-8")


if __name__ == "__main__":
    raise SystemExit(main())
