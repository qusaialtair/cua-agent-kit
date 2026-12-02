import ctypes
import json
import os
import sys
import time
from ctypes import wintypes

user32 = ctypes.windll.user32
kernel32 = ctypes.windll.kernel32

WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_longlong, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM)


class WNDCLASSW(ctypes.Structure):
    _fields_ = [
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
    ]


user32.DefWindowProcW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.DefWindowProcW.restype = ctypes.c_longlong
user32.RegisterClassW.argtypes = [ctypes.POINTER(WNDCLASSW)]
user32.RegisterClassW.restype = wintypes.ATOM
user32.CreateWindowExW.argtypes = [
    wintypes.DWORD,
    wintypes.LPCWSTR,
    wintypes.LPCWSTR,
    wintypes.DWORD,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    wintypes.HWND,
    wintypes.HMENU,
    wintypes.HINSTANCE,
    wintypes.LPVOID,
]
user32.CreateWindowExW.restype = wintypes.HWND
user32.ShowWindow.argtypes = [wintypes.HWND, ctypes.c_int]
user32.ShowWindow.restype = wintypes.BOOL
user32.UpdateWindow.argtypes = [wintypes.HWND]
user32.UpdateWindow.restype = wintypes.BOOL
user32.GetMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT]
user32.GetMessageW.restype = ctypes.c_int
user32.TranslateMessage.argtypes = [ctypes.POINTER(wintypes.MSG)]
user32.TranslateMessage.restype = wintypes.BOOL
user32.DispatchMessageW.argtypes = [ctypes.POINTER(wintypes.MSG)]
user32.DispatchMessageW.restype = ctypes.c_longlong
user32.PostQuitMessage.argtypes = [ctypes.c_int]
user32.SetFocus.argtypes = [wintypes.HWND]
user32.SetFocus.restype = wintypes.HWND
kernel32.GetModuleHandleW.argtypes = [wintypes.LPCWSTR]
kernel32.GetModuleHandleW.restype = wintypes.HMODULE

edit_hwnd = wintypes.HWND()


@WNDPROC
def wndproc(hwnd, msg, wparam, lparam):
    if msg == 0x0007 and edit_hwnd:
        user32.SetFocus(edit_hwnd)
        return 0
    if msg == 0x0002:
        user32.PostQuitMessage(0)
        return 0
    return user32.DefWindowProcW(hwnd, msg, wparam, lparam)


def main() -> int:
    global edit_hwnd
    if len(sys.argv) != 2:
        return 2
    instance = kernel32.GetModuleHandleW(None)
    wc = WNDCLASSW(
        style=0,
        lpfnWndProc=wndproc,
        cbClsExtra=0,
        cbWndExtra=0,
        hInstance=instance,
        hIcon=None,
        hCursor=None,
        hbrBackground=wintypes.HANDLE(6),
        lpszMenuName=None,
        lpszClassName="CuaWin32EditEvalWindow",
    )
    if not user32.RegisterClassW(ctypes.byref(wc)):
        err = ctypes.GetLastError()
        if err != 1410:
            raise RuntimeError(f"RegisterClassW failed: {err}")
    hwnd = user32.CreateWindowExW(
        0,
        "CuaWin32EditEvalWindow",
        "Cua Win32 edit eval",
        0x00CF0000,
        80,
        80,
        560,
        260,
        None,
        None,
        instance,
        None,
    )
    if not hwnd:
        raise RuntimeError(f"CreateWindowExW window failed: {ctypes.GetLastError()}")
    edit_hwnd = user32.CreateWindowExW(
        0x00000200,
        "EDIT",
        "",
        0x50200004,
        12,
        12,
        520,
        190,
        hwnd,
        wintypes.HMENU(1001),
        instance,
        None,
    )
    if not edit_hwnd:
        raise RuntimeError(f"CreateWindowExW edit failed: {ctypes.GetLastError()}")
    user32.ShowWindow(hwnd, 5)
    user32.UpdateWindow(hwnd)
    payload = {
        "pid": os.getpid(),
        "window_id": int(hwnd),
        "edit_hwnd": int(edit_hwnd),
        "title": "Cua Win32 edit eval",
    }
    with open(sys.argv[1], "w", encoding="utf-8") as handle:
        json.dump(payload, handle)
    msg = wintypes.MSG()
    while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
        user32.TranslateMessage(ctypes.byref(msg))
        user32.DispatchMessageW(ctypes.byref(msg))
    try:
        os.unlink(sys.argv[1])
    except OSError:
        pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
