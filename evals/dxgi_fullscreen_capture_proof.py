import argparse
import ctypes
import json
import os
import sys
import threading
import time
import traceback
from ctypes import wintypes
from pathlib import Path

from cua_mcp import McpClient, structured, tool_ok
from pngdiff import decode_png

user32 = ctypes.windll.user32
kernel32 = ctypes.windll.kernel32
gdi32 = ctypes.windll.gdi32
WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_longlong, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM)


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


def configure() -> None:
    user32.DefWindowProcW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    user32.DefWindowProcW.restype = ctypes.c_longlong
    user32.RegisterClassExW.argtypes = [ctypes.POINTER(WNDCLASSEXW)]
    user32.RegisterClassExW.restype = wintypes.ATOM
    user32.CreateWindowExW.argtypes = [
        wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD,
        ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
        wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID,
    ]
    user32.CreateWindowExW.restype = wintypes.HWND
    user32.DestroyWindow.argtypes = [wintypes.HWND]
    user32.DestroyWindow.restype = wintypes.BOOL
    user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    user32.PostMessageW.restype = wintypes.BOOL
    user32.GetMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT]
    user32.GetMessageW.restype = ctypes.c_int
    user32.TranslateMessage.argtypes = [ctypes.POINTER(wintypes.MSG)]
    user32.DispatchMessageW.argtypes = [ctypes.POINTER(wintypes.MSG)]
    user32.DispatchMessageW.restype = ctypes.c_longlong
    user32.SetTimer.argtypes = [wintypes.HWND, ctypes.c_size_t, wintypes.UINT, ctypes.c_void_p]
    user32.SetTimer.restype = ctypes.c_size_t
    user32.KillTimer.argtypes = [wintypes.HWND, ctypes.c_size_t]
    user32.KillTimer.restype = wintypes.BOOL
    user32.InvalidateRect.argtypes = [wintypes.HWND, ctypes.c_void_p, wintypes.BOOL]
    user32.InvalidateRect.restype = wintypes.BOOL
    user32.BeginPaint.argtypes = [wintypes.HWND, ctypes.c_void_p]
    user32.BeginPaint.restype = wintypes.HDC
    user32.EndPaint.argtypes = [wintypes.HWND, ctypes.c_void_p]
    user32.EndPaint.restype = wintypes.BOOL
    user32.FillRect.argtypes = [wintypes.HDC, ctypes.POINTER(wintypes.RECT), wintypes.HBRUSH]
    user32.FillRect.restype = ctypes.c_int
    user32.GetClientRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
    user32.GetClientRect.restype = wintypes.BOOL
    user32.PostQuitMessage.argtypes = [ctypes.c_int]
    kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
    kernel32.GetModuleHandleW.restype = wintypes.HMODULE
    gdi32.CreateSolidBrush.argtypes = [wintypes.COLORREF]
    gdi32.CreateSolidBrush.restype = wintypes.HBRUSH
    gdi32.DeleteObject.argtypes = [wintypes.HGDIOBJ]
    gdi32.DeleteObject.restype = wintypes.BOOL


configure()


class PulsingFullscreenWindow:
    def __init__(self, width: int, height: int) -> None:
        self.width = width
        self.height = height
        self.hwnd = 0
        self.tick = 0
        self.error = ""
        self.ready = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> None:
        self.thread.start()
        if not self.ready.wait(4):
            raise RuntimeError("fullscreen fixture thread did not start")
        if self.error or not self.hwnd:
            raise RuntimeError(self.error or "fullscreen fixture did not create its window")

    def close(self) -> None:
        if self.hwnd:
            user32.PostMessageW(wintypes.HWND(self.hwnd), 0x0010, 0, 0)
            self.thread.join(timeout=2)

    def _run(self) -> None:
        try:
            instance = kernel32.GetModuleHandleW(None)

            @WNDPROC
            def proc(hwnd, msg, wparam, lparam):
                if msg == 0x0002:
                    user32.KillTimer(hwnd, 1)
                    user32.PostQuitMessage(0)
                    return 0
                if msg == 0x0113 and wparam == 1:
                    self.tick += 1
                    user32.InvalidateRect(hwnd, None, False)
                    return 0
                if msg == 0x000F:
                    paint_bits = 72
                    paint_buffer = ctypes.create_string_buffer(paint_bits)
                    hdc = user32.BeginPaint(hwnd, paint_buffer)
                    rect = wintypes.RECT()
                    user32.GetClientRect(hwnd, ctypes.byref(rect))
                    color = 0x000000FF if self.tick % 2 == 0 else 0x00FF0000
                    brush = gdi32.CreateSolidBrush(wintypes.COLORREF(color))
                    user32.FillRect(hdc, ctypes.byref(rect), brush)
                    gdi32.DeleteObject(brush)
                    user32.EndPaint(hwnd, paint_buffer)
                    return 0
                return user32.DefWindowProcW(hwnd, msg, wparam, lparam)

            self._proc = proc
            wc = WNDCLASSEXW()
            wc.cbSize = ctypes.sizeof(WNDCLASSEXW)
            wc.lpfnWndProc = proc
            wc.hInstance = instance
            wc.lpszClassName = "CuaDxgiFullscreenProof"
            if not user32.RegisterClassExW(ctypes.byref(wc)) and ctypes.GetLastError() != 1410:
                raise RuntimeError(f"RegisterClassExW failed: {ctypes.GetLastError()}")
            hwnd = user32.CreateWindowExW(
                0x00000008,
                "CuaDxgiFullscreenProof",
                "Cua DXGI fullscreen proof",
                0x80000000 | 0x10000000,
                0,
                0,
                self.width,
                self.height,
                None,
                None,
                instance,
                None,
            )
            if not hwnd:
                raise RuntimeError(f"CreateWindowExW failed: {ctypes.GetLastError()}")
            self.hwnd = int(hwnd)
            user32.SetTimer(hwnd, 1, 33, None)
            self.ready.set()
            msg = wintypes.MSG()
            while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
                user32.TranslateMessage(ctypes.byref(msg))
                user32.DispatchMessageW(ctypes.byref(msg))
        except Exception as exc:
            self.error = str(exc)
            self.ready.set()


def png_pixel(path: Path, x: int, y: int) -> list[int]:
    width, height, _bpp, pixels = decode_png(path)
    if not (0 <= x < width and 0 <= y < height):
        raise RuntimeError(f"sample point outside screenshot {width}x{height}")
    index = (y * width + x) * 4
    return list(pixels[index:index + 4])


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--driver", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    width = int(user32.GetSystemMetrics(0))
    height = int(user32.GetSystemMetrics(1))
    fixture = PulsingFullscreenWindow(width, height)
    client = McpClient(args.driver)
    result: dict[str, object] = {"width": width, "height": height}
    try:
        fixture.start()
        os.environ["CUA_LOG"] = "debug"
        client.start()
        windows = client.call("list_windows", {"pid": os.getpid()}, timeout=10)
        rows = structured(windows).get("windows", [])
        matches = [row for row in rows if int(row.get("window_id") or 0) == fixture.hwnd]
        if not matches:
            raise RuntimeError("driver did not list the fullscreen proof window")
        front = client.call(
            "bring_to_front",
            {"pid": os.getpid(), "window_id": fixture.hwnd},
            timeout=15,
        )
        if not tool_ok(front):
            raise RuntimeError("bring_to_front failed for fullscreen proof window")
        time.sleep(0.3)
        shot = out.with_suffix(".png")
        started = time.monotonic()
        state = client.call(
            "get_window_state",
            {
                "pid": os.getpid(),
                "window_id": fixture.hwnd,
                "include_accessibility_tree": False,
                "include_screenshot": True,
                "screenshot_out_file": str(shot),
            },
            timeout=20,
        )
        elapsed = time.monotonic() - started
        if not tool_ok(state):
            raise RuntimeError("get_window_state failed for fullscreen proof window")
        if not shot.exists() or shot.stat().st_size == 0:
            raise RuntimeError("fullscreen proof screenshot was not written")
        desktop_shot = out.with_name(out.stem + "-desktop.png")
        desktop_started = time.monotonic()
        desktop_state = client.call(
            "get_desktop_state",
            {"screenshot_out_file": str(desktop_shot)},
            timeout=20,
        )
        desktop_elapsed = time.monotonic() - desktop_started
        if not tool_ok(desktop_state):
            raise RuntimeError("get_desktop_state failed while the fullscreen proof window was foreground")
        if not desktop_shot.exists() or desktop_shot.stat().st_size == 0:
            raise RuntimeError("desktop proof screenshot was not written")
        stderr = "".join(client._stderr_lines)
        dxgi_lines = [line.strip() for line in stderr.splitlines() if "DXGI Desktop Duplication" in line]
        shot_width, shot_height, _bpp, _pixels = decode_png(shot)
        center = png_pixel(shot, shot_width // 2, shot_height // 2)
        saturated = center[0] > 160 or center[2] > 160
        desktop_width, desktop_height, _desktop_bpp, _desktop_pixels = decode_png(desktop_shot)
        desktop_center = png_pixel(desktop_shot, desktop_width // 2, desktop_height // 2)
        desktop_saturated = desktop_center[0] > 160 or desktop_center[2] > 160
        result.update(
            {
                "status": "pass" if dxgi_lines and saturated and desktop_saturated else "fail",
                "elapsed_s": round(elapsed, 3),
                "desktop_elapsed_s": round(desktop_elapsed, 3),
                "screenshot": str(shot),
                "screenshot_dimensions": [shot_width, shot_height],
                "center_rgba": center,
                "desktop_screenshot": str(desktop_shot),
                "desktop_dimensions": [desktop_width, desktop_height],
                "desktop_center_rgba": desktop_center,
                "fixture_tick": fixture.tick,
                "dxgi_log_lines": dxgi_lines[-6:],
                "stderr_tail": stderr.splitlines()[-8:],
            }
        )
        if not dxgi_lines:
            result["error"] = "driver stderr did not confirm the DXGI duplication capture path"
            return 1
        if not saturated:
            result["error"] = "window screenshot center was not the fixture's saturated red or blue"
            return 1
        if not desktop_saturated:
            result["error"] = "desktop screenshot center was not the fixture's saturated red or blue"
            return 1
        return 0
    except Exception as exc:
        result.update(
            {
                "status": "fail",
                "error": str(exc),
                "traceback": traceback.format_exc(),
                "stderr_tail": getattr(client, "_stderr_lines", [])[-8:],
            }
        )
        return 1
    finally:
        try:
            client.close()
        except Exception:
            pass
        fixture.close()
        out.write_text(json.dumps(result, indent=2), encoding="utf-8")


if __name__ == "__main__":
    raise SystemExit(main())
