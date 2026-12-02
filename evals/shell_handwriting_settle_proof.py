"""Controlled Shell Handwriting occlusion-settle proof.

Creates a real fullscreen topmost Win32 window whose class uses the production
`ShellHandwritingCanvas` prefix. The first strict-background right-click starts
while that window is hit-test active; the harness hides it mid-wait and requires
input to proceed. The second keeps it visible and requires a bounded occlusion
refusal rather than input into the wrong surface.
"""

from __future__ import annotations

import argparse
import ctypes
import functools
import json
import os
import re
import sys
import threading
import time
from ctypes import wintypes
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

EVAL_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(EVAL_DIR))
sys.path.insert(0, str(EVAL_DIR.parent / "tools"))

from cua_mcp import McpClient, content_text, structured, tool_error_text, tool_ok  # noqa: E402
from resolve import resolve_driver  # noqa: E402

user32 = ctypes.windll.user32
kernel32 = ctypes.windll.kernel32
LRESULT = ctypes.c_ssize_t
WNDPROC = ctypes.WINFUNCTYPE(LRESULT, wintypes.HWND, wintypes.UINT, ctypes.c_size_t, ctypes.c_ssize_t)
user32.DefWindowProcW.restype = LRESULT
user32.DefWindowProcW.argtypes = [wintypes.HWND, wintypes.UINT, ctypes.c_size_t, ctypes.c_ssize_t]


class WNDCLASSEXW(ctypes.Structure):
    _fields_ = [
        ("cbSize", wintypes.UINT),
        ("style", wintypes.UINT),
        ("lpfnWndProc", WNDPROC),
        ("cbClsExtra", ctypes.c_int),
        ("cbWndExtra", ctypes.c_int),
        ("hInstance", wintypes.HINSTANCE),
        ("hIcon", wintypes.HANDLE),
        ("hCursor", wintypes.HANDLE),
        ("hbrBackground", wintypes.HANDLE),
        ("lpszMenuName", wintypes.LPCWSTR),
        ("lpszClassName", wintypes.LPCWSTR),
        ("hIconSm", wintypes.HANDLE),
    ]


class FakeShellHandwritingCanvas:
    """A real hit-testable fullscreen window with the shell-canvas class prefix."""

    def __init__(self) -> None:
        self.class_name = f"ShellHandwritingCanvas {{EVAL-{os.getpid()}}}"
        self.hwnd: int = 0
        self._proc = WNDPROC(self._wndproc)
        self._thread: threading.Thread | None = None

    def _wndproc(self, hwnd, msg, wparam, lparam):
        return user32.DefWindowProcW(hwnd, msg, wparam, lparam)

    def create(self) -> None:
        wc = WNDCLASSEXW()
        wc.cbSize = ctypes.sizeof(WNDCLASSEXW)
        wc.lpfnWndProc = self._proc
        wc.hInstance = kernel32.GetModuleHandleW(None)
        wc.lpszClassName = self.class_name
        wc.hbrBackground = 1
        atom = user32.RegisterClassExW(ctypes.byref(wc))
        if atom == 0 and ctypes.GetLastError() != 1410:  # ERROR_CLASS_ALREADY_EXISTS
            raise RuntimeError(f"RegisterClassExW failed: {ctypes.GetLastError()}")
        exstyle = 0x00000008 | 0x00000080 | 0x00080000 | 0x08000000  # topmost/tool/layered/noactivate
        style = 0x80000000 | 0x10000000  # WS_POPUP | WS_VISIBLE
        width = int(user32.GetSystemMetrics(0))
        height = int(user32.GetSystemMetrics(1))
        hwnd = user32.CreateWindowExW(
            exstyle,
            self.class_name,
            "Shell Handwriting Canvas",
            style,
            0,
            0,
            width,
            height,
            None,
            None,
            ctypes.c_void_p(wc.hInstance),
            None,
        )
        if not hwnd:
            raise RuntimeError(f"CreateWindowExW failed: {ctypes.GetLastError()}")
        self.hwnd = int(hwnd)

        def pump() -> None:
            msg = wintypes.MSG()
            while user32.IsWindow(self.hwnd):
                while user32.PeekMessageW(ctypes.byref(msg), None, 0, 0, 1):
                    user32.TranslateMessage(ctypes.byref(msg))
                    user32.DispatchMessageW(ctypes.byref(msg))
                time.sleep(0.01)

        self._thread = threading.Thread(target=pump, daemon=True)
        self._thread.start()

    def hide(self) -> None:
        if self.hwnd:
            user32.ShowWindow(self.hwnd, 0)  # SW_HIDE

    def show(self) -> None:
        if self.hwnd:
            user32.ShowWindow(self.hwnd, 5)  # SW_SHOW

    def destroy(self) -> None:
        if self.hwnd:
            user32.DestroyWindow(self.hwnd)
            self.hwnd = 0



class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, *args) -> None:
        pass


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--driver", help="path to cua-driver executable (or set CUA_DRIVER)")
    args = parser.parse_args()
    driver = resolve_driver(args.driver)

    server = ThreadingHTTPServer(
        ("127.0.0.1", 0), functools.partial(Quiet, directory=str(EVAL_DIR / "fixtures"))
    )
    threading.Thread(target=server.serve_forever, daemon=True).start()
    client = McpClient(driver)
    client.start()
    session = "shell-handwriting-settle-proof"
    out: dict = {}
    overlay = FakeShellHandwritingCanvas()
    pid = 0
    wid = 0

    def counts() -> dict[str, int] | None:
        state = client.call(
            "get_browser_state", {"pid": pid, "window_id": wid, "session": session}, timeout=15
        )
        if not tool_ok(state):
            return None
        tabs = structured(state).get("tabs") or []
        if not tabs:
            return None
        active = next((tab for tab in tabs if tab.get("active") is True), tabs[0])
        title = str((active or {}).get("title") or "").split(" - ", 1)[0].strip()
        match = re.match(r"clicks l(\d+) d(\d+) r(\d+)", title)
        if not match:
            return None
        return {"click": int(match.group(1)), "double": int(match.group(2)), "right": int(match.group(3))}

    try:
        prep = client.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}, "session": session},
            timeout=70,
        )
        if not tool_ok(prep):
            raise RuntimeError("browser_prepare: " + tool_error_text(prep))
        pid = int(structured(prep).get("prepared_pid") or 0)
        win = None
        deadline = time.time() + 8
        while time.time() < deadline and win is None:
            wins = structured(client.call("list_windows", {"pid": pid}, timeout=10)).get("windows") or []
            win = wins[0] if wins else None
            if win is None:
                time.sleep(0.25)
        if win is None:
            raise RuntimeError("browser window not found")
        wid = int(win["window_id"])
        bind = client.call(
            "get_browser_state", {"pid": pid, "window_id": wid, "session": session}, timeout=30
        )
        if not tool_ok(bind):
            raise RuntimeError("browser bind: " + tool_error_text(bind))
        bind_sc = structured(bind)
        target = str(bind_sc.get("target_id") or "")
        tabs = bind_sc.get("tabs") or []
        tab = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        nav = client.call(
            "browser_navigate",
            {
                "target_id": target,
                "tab_id": tab,
                "url": f"http://127.0.0.1:{server.server_address[1]}/canvas-clicks.html",
                "session": session,
            },
            timeout=30,
        )
        if not tool_ok(nav):
            raise RuntimeError("browser_navigate: " + tool_error_text(nav))
        client.call(
            "set_window_frame",
            {"pid": pid, "window_id": wid, "x": 40.0, "y": 40.0, "width": 901.0, "height": 641.0},
            timeout=10,
        )
        client.call("bring_to_front", {"pid": pid, "window_id": wid}, timeout=10)
        time.sleep(1.0)
        shot = EVAL_DIR / ".build" / "shell-handwriting-context.png"
        shot.parent.mkdir(parents=True, exist_ok=True)
        capture = client.call(
            "get_window_state",
            {
                "pid": pid,
                "window_id": wid,
                "include_accessibility_tree": False,
                "include_screenshot": True,
                "format": "png",
                "screenshot_out_file": str(shot),
                "session": session,
            },
            timeout=15,
        )
        if not tool_ok(capture):
            raise RuntimeError("screenshot context: " + tool_error_text(capture))
        deadline = time.time() + 5
        while counts() != {"click": 0, "double": 0, "right": 0} and time.time() < deadline:
            time.sleep(0.2)
        initial = counts()
        if initial != {"click": 0, "double": 0, "right": 0}:
            raise RuntimeError(f"oracle did not start clean: {initial!r}")

        click_args = {
            "pid": pid,
            "window_id": wid,
            "x": 220.0,
            "y": 250.0,
            "delivery_mode": "background",
            "session": session,
        }
        overlay.create()
        before = counts()
        holder: dict = {}

        def invoke_delayed() -> None:
            started = time.monotonic()
            holder["result"] = client.call("right_click", click_args, timeout=15)
            holder["elapsed"] = time.monotonic() - started

        first_started = time.monotonic()
        worker = threading.Thread(target=invoke_delayed)
        worker.start()
        time.sleep(0.5)
        overlay.hide()
        worker.join(timeout=8)
        first_elapsed = time.monotonic() - first_started
        first = holder.get("result", {})
        deadline = time.time() + 3
        after_first = counts()
        while after_first == before and time.time() < deadline:
            time.sleep(0.15)
            after_first = counts()
        out["settle_then_inject"] = {
            "ok": tool_ok(first),
            "elapsed_s": round(first_elapsed, 3),
            "before": before,
            "after": after_first,
            "right_delta": (after_first or {}).get("right", -1) - (before or {}).get("right", 0),
            "text": content_text(first),
            "error": tool_error_text(first) if not tool_ok(first) else "",
        }

        overlay.show()
        time.sleep(0.2)
        persistent_before = counts()
        persistent_started = time.monotonic()
        persistent = client.call("right_click", click_args, timeout=15)
        persistent_elapsed = time.monotonic() - persistent_started
        persistent_after = counts()
        out["persistent_refusal"] = {
            "ok": tool_ok(persistent),
            "elapsed_s": round(persistent_elapsed, 3),
            "before": persistent_before,
            "after": persistent_after,
            "right_delta": (persistent_after or {}).get("right", -1)
            - (persistent_before or {}).get("right", 0),
            "text": content_text(persistent),
            "error": tool_error_text(persistent) if not tool_ok(persistent) else "",
        }
    finally:
        overlay.destroy()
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

    print(json.dumps(out, indent=2))
    settled = out.get("settle_then_inject", {})
    persistent = out.get("persistent_refusal", {})
    if not settled.get("ok") or settled.get("right_delta") != 1:
        raise SystemExit("shell-canvas settle did not allow delayed input exactly once")
    if persistent.get("ok") or persistent.get("right_delta") != 0:
        raise SystemExit("persistent shell-canvas occlusion did not refuse without input")
    if "occluded" not in str(persistent.get("error") or persistent.get("text") or ""):
        raise SystemExit("persistent refusal was not reported as an occlusion")


if __name__ == "__main__":
    main()
