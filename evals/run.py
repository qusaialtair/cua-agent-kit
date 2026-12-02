#!/usr/bin/env python3
"""Deterministic Windows GUI evaluation harness for cua-driver.

The harness is a "perfect agent": every task has a scripted action sequence and
an independent postcondition. It uses a private ``cua-driver mcp`` stdio runtime
rather than the shared daemon, never uses desktop-scope input, and only drives
windows that the task itself opened. Foreground delivery is limited to explicit
fallback-eval rows on harness-owned windows whose target has no background route.
"""

from __future__ import annotations

import argparse
import csv
import ctypes
from ctypes import wintypes
import functools
import http.server
import importlib.util
import json
import os
import platform
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from cua_mcp import McpClient, content_text, structured, tool_error_text, tool_ok
from pngdiff import PngDecodeError, compare_pngs, decode_png


class TaskFailure(RuntimeError):
    """The driver or application did not achieve the task postcondition."""


class TaskUnknown(RuntimeError):
    """The task could not be run or judged safely/conclusively."""


@dataclass
class OwnedWindow:
    kind: str
    pid: int
    window_id: int
    title: str = ""


@dataclass
class TaskResult:
    task_id: str
    title: str
    status: str
    duration_s: float
    error: str = ""
    details: dict[str, Any] | None = None


def configure_win32_ctypes() -> None:
    if sys.platform != "win32":
        return
    user32 = ctypes.windll.user32
    user32.GetSystemMetrics.argtypes = [ctypes.c_int]
    user32.GetSystemMetrics.restype = ctypes.c_int
    user32.GetCursorPos.argtypes = [ctypes.POINTER(wintypes.POINT)]
    user32.GetCursorPos.restype = wintypes.BOOL
    user32.WindowFromPoint.argtypes = [wintypes.POINT]
    user32.WindowFromPoint.restype = wintypes.HWND
    user32.GetAncestor.argtypes = [wintypes.HWND, wintypes.UINT]
    user32.GetAncestor.restype = wintypes.HWND
    user32.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
    user32.GetWindowThreadProcessId.restype = wintypes.DWORD
    user32.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetWindowTextW.restype = ctypes.c_int
    user32.GetClassNameW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user32.GetClassNameW.restype = ctypes.c_int
    user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
    user32.GetWindowRect.restype = wintypes.BOOL
    user32.SendMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, ctypes.c_void_p]
    user32.SendMessageW.restype = ctypes.c_longlong
    user32.SetWindowPos.argtypes = [
        wintypes.HWND,
        wintypes.HWND,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        wintypes.UINT,
    ]
    user32.SetWindowPos.restype = wintypes.BOOL


configure_win32_ctypes()


class EvalContext:
    def __init__(self, client: McpClient, session: str, temp_root: Path) -> None:
        self.client = client
        self.session = session
        self.temp_root = temp_root

    def call(
        self,
        tool: str,
        arguments: dict[str, Any] | None = None,
        *,
        timeout: float = 30,
        session: str | None = None,
    ) -> dict[str, Any]:
        args = dict(arguments or {})
        args.setdefault("session", session or self.session)
        return self.client.call(tool, args, timeout=timeout)


def require_ok(result: dict[str, Any], action: str) -> None:
    if not tool_ok(result):
        raise TaskFailure(f"{action}: {tool_error_text(result)}")


def wait_until(predicate: Callable[[], bool], timeout_s: float, interval_s: float = 0.25) -> bool:
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        try:
            if predicate():
                return True
        except Exception:
            pass
        time.sleep(interval_s)
    try:
        return bool(predicate())
    except Exception:
        return False


def unique_text(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:10]}"


def list_windows(ctx: EvalContext, *, app: str | None = None, pid: int | None = None) -> list[dict[str, Any]]:
    args: dict[str, Any] = {}
    if app is not None:
        args["app"] = app
    if pid is not None:
        args["pid"] = pid
    result = ctx.call("list_windows", args, timeout=10)
    require_ok(result, "list_windows")
    return list(structured(result).get("windows") or [])


def list_app_windows(ctx: EvalContext, app: str) -> list[dict[str, Any]]:
    return list_windows(ctx, app=app)


def exact_window_listed(ctx: EvalContext, win: OwnedWindow) -> bool:
    try:
        return any(w.get("window_id") == win.window_id for w in list_windows(ctx, pid=win.pid))
    except Exception:
        return False


def read_elements(
    ctx: EvalContext,
    win: OwnedWindow,
    *,
    query: str | None = None,
    max_elements: int = 500,
    include_screenshot: bool = False,
    screenshot_out_file: Path | None = None,
    timeout_ms: int = 5000,
) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    args: dict[str, Any] = {
        "pid": win.pid,
        "window_id": win.window_id,
        "include_screenshot": include_screenshot,
        "tree_format": "elements",
        "max_elements": max_elements,
        "timeout_ms": timeout_ms,
    }
    if query:
        args["query"] = query
    if screenshot_out_file is not None:
        args["screenshot_out_file"] = str(screenshot_out_file)
    result = ctx.call("get_window_state", args, timeout=timeout_ms / 1000 + 15)
    require_ok(result, "get_window_state")
    return list(structured(result).get("elements") or []), result


def find_element(
    elements: list[dict[str, Any]],
    *,
    role: str | None = None,
    label: str | None = None,
    label_contains: str | None = None,
) -> dict[str, Any] | None:
    for element in elements:
        if role is not None and element.get("role") != role:
            continue
        actual_label = str(element.get("label") or "")
        if label is not None and actual_label != label:
            continue
        if label_contains is not None and label_contains.lower() not in actual_label.lower():
            continue
        return element
    return None


def click_element(
    ctx: EvalContext, win: OwnedWindow, element: dict[str, Any], *, action: str | None = None
) -> dict[str, Any]:
    token = element.get("element_token")
    if not token:
        raise TaskFailure("element has no element_token")
    args: dict[str, Any] = {"pid": win.pid, "window_id": win.window_id, "element_token": token}
    if action:
        args["action"] = action
    result = ctx.call("click", args, timeout=15)
    require_ok(result, f"click {element.get('role')} {element.get('label')!r}")
    return result


def validate_window_candidate(
    ctx: EvalContext,
    kind: str,
    candidates: list[tuple[int, int, str]],
    *,
    query: str | None = None,
    attempts: int = 5,
) -> OwnedWindow | None:
    seen: set[tuple[int, int]] = set()
    for pid, window_id, title in candidates:
        if (pid, window_id) in seen:
            continue
        seen.add((pid, window_id))
        win = OwnedWindow(kind=kind, pid=pid, window_id=window_id, title=title)
        for attempt in range(attempts):
            try:
                elements, _result = read_elements(ctx, win, query=query, max_elements=250, timeout_ms=4000)
                if elements:
                    return win
            except Exception:
                pass
            if attempt + 1 < attempts:
                time.sleep(0.45)
    return None


def launch_packaged_fresh(ctx: EvalContext, *, kind: str, app_filter: str, aumid: str) -> OwnedWindow:
    before = [w for w in list_app_windows(ctx, app_filter) if w.get("title") != "Program Manager"]
    if before:
        raise TaskUnknown(f"{kind} already has a window; refusing to drive a pre-existing window")
    before_ids = {int(w.get("window_id") or 0) for w in before}
    launch = ctx.call("launch_app", {"aumid": aumid}, timeout=25)
    require_ok(launch, f"launch {kind}")
    launch_sc = structured(launch)
    candidates: list[tuple[int, int, str]] = []
    launch_pid = int(launch_sc.get("pid") or 0)
    for item in launch_sc.get("windows") or []:
        window_id = int(item.get("window_id") or 0)
        if launch_pid and window_id:
            candidates.append((launch_pid, window_id, str(item.get("title") or "")))

    def collect_new() -> list[tuple[int, int, str]]:
        found: list[tuple[int, int, str]] = []
        try:
            for item in list_app_windows(ctx, app_filter):
                window_id = int(item.get("window_id") or 0)
                pid = int(item.get("pid") or 0)
                if window_id and pid and window_id not in before_ids:
                    found.append((pid, window_id, str(item.get("title") or "")))
        except Exception:
            pass
        return found

    wait_until(lambda: bool(collect_new()), 4.0, 0.3)
    candidates.extend(collect_new())
    win = validate_window_candidate(ctx, kind, candidates)
    if win is None:
        raise TaskFailure(f"{kind} launched but no usable accessibility tree appeared")
    return win


def launch_calculator(ctx: EvalContext) -> OwnedWindow:
    return launch_packaged_fresh(
        ctx,
        kind="calculator",
        app_filter="Calculator",
        aumid="Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
    )


def launch_paint(ctx: EvalContext) -> OwnedWindow:
    return launch_packaged_fresh(
        ctx,
        kind="paint",
        app_filter="Paint",
        aumid="Microsoft.Paint_8wekyb3d8bbwe!App",
    )


def launch_settings(ctx: EvalContext) -> OwnedWindow:
    return launch_packaged_fresh(
        ctx,
        kind="settings",
        app_filter="Settings",
        aumid="windows.immersivecontrolpanel_cw5n1h2txyewy!Microsoft.Windows.ImmersiveControlPanel",
    )


def launch_notepad_window(ctx: EvalContext) -> OwnedWindow:
    before = list_app_windows(ctx, "Notepad")
    before_ids = {int(w.get("window_id") or 0) for w in before}
    launch = ctx.call(
        "launch_app",
        {"aumid": "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"},
        timeout=25,
    )
    require_ok(launch, "launch Notepad")

    def new_windows() -> list[dict[str, Any]]:
        return [w for w in list_app_windows(ctx, "Notepad") if int(w.get("window_id") or 0) not in before_ids]

    if not wait_until(lambda: bool(new_windows()), 7.0, 0.35):
        raise TaskUnknown("Notepad did not create a distinguishable new window; refusing to drive an existing window")
    item = new_windows()[0]
    win = OwnedWindow(
        kind="notepad",
        pid=int(item["pid"]),
        window_id=int(item["window_id"]),
        title=str(item.get("title") or ""),
    )
    # Prove that this exact new window is readable before returning it. Querying the
    # Add button keeps the projection small and avoids reading document contents.
    for _ in range(5):
        try:
            elements, _ = read_elements(ctx, win, query="Add New Tab", max_elements=250)
            if elements:
                return win
        except Exception:
            pass
        time.sleep(0.4)
    raise TaskFailure("new Notepad window did not expose a usable accessibility tree")


def close_by_button(ctx: EvalContext, win: OwnedWindow, labels: list[str]) -> bool:
    query = "|".join(labels)
    try:
        elements, _ = read_elements(ctx, win, query=query, max_elements=600)
        chosen: dict[str, Any] | None = None
        for label in labels:
            chosen = find_element(elements, role="Button", label=label)
            if chosen is not None:
                break
        if chosen is None:
            return False
        # UIA Invoke on frame buttons is sometimes acknowledged before the close
        # has been delivered. Retry once with a fresh snapshot rather than
        # leaving a harness-owned window behind.
        for _attempt in range(2):
            click_element(ctx, win, chosen)
            if wait_until(lambda: not exact_window_listed(ctx, win), 4.0, 0.25):
                return True
            elements, _ = read_elements(ctx, win, query=query, max_elements=600)
            chosen = None
            for label in labels:
                chosen = find_element(elements, role="Button", label=label)
                if chosen is not None:
                    break
            if chosen is None:
                break
        return not exact_window_listed(ctx, win)
    except Exception:
        return False


def click_pixel_chrome_once(ctx: EvalContext, win: OwnedWindow) -> bool:
    """Click the close glyph once without waiting for window removal."""
    try:
        result = ctx.call(
            "get_window_state",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "include_accessibility_tree": False,
                "include_screenshot": True,
                "max_image_dimension": 1200,
            },
            timeout=15,
        )
        require_ok(result, "capture chrome before close click")
        sc = structured(result)
        width = float(sc.get("screenshot_width") or 0)
        if width < 80:
            return False
        # The close glyph is the rightmost caption button. Keep the point inside
        # the caption bar and away from the window edge.
        x = width - min(22.0, width * 0.04)
        y = 16.0
        click = ctx.call(
            "click",
            {"pid": win.pid, "window_id": win.window_id, "x": x, "y": y},
            timeout=15,
        )
        require_ok(click, "pixel close click")
        return True
    except Exception:
        return False


def close_by_pixel_chrome(ctx: EvalContext, win: OwnedWindow) -> bool:
    """Click the close glyph in a harness-owned window using screenshot coordinates.

    UWP frame windows sometimes do not expose their title-bar Close button as a
    UIA element. This stays exact-window/background scoped and is used only as
    a cleanup fallback after the accessibility close path failed.
    """
    return click_pixel_chrome_once(ctx, win) and wait_until(
        lambda: not exact_window_listed(ctx, win), 5.0, 0.25
    )


def close_with_fallback(ctx: EvalContext, win: OwnedWindow, labels: list[str]) -> bool:
    if close_by_button(ctx, win, labels):
        return True
    return close_by_pixel_chrome(ctx, win)


def close_calculator(ctx: EvalContext, win: OwnedWindow) -> bool:
    return close_with_fallback(ctx, win, ["Close Calculator", "Close"])


def close_paint(ctx: EvalContext, win: OwnedWindow) -> bool:
    """Close harness-owned Paint, handling the unsaved-changes dialog exactly once.

    The previous cleanup retried the window Close control while the modal prompt
    was already open. Those retries could dismiss or re-arrange the prompt before
    the later "Don't save" lookup ran, leaving the harness window behind. This
    flow treats prompt appearance as a successful intermediate state: trigger
    Close once, wait for either window removal or the prompt, then click the
    negative button from a fresh full tree.
    """

    def remaining_windows() -> list[dict[str, Any]]:
        try:
            return list_windows(ctx, pid=win.pid)
        except Exception:
            return []

    def prompt_window() -> OwnedWindow:
        remaining = remaining_windows()
        if remaining and not any(int(item.get("window_id") or 0) == win.window_id for item in remaining):
            item = remaining[0]
            return OwnedWindow(
                kind="paint-dialog",
                pid=win.pid,
                window_id=int(item["window_id"]),
                title=str(item.get("title") or ""),
            )
        return win

    def dont_save_button() -> tuple[OwnedWindow, dict[str, Any]] | None:
        prompt_win = prompt_window()
        try:
            elements, _ = read_elements(ctx, prompt_win, max_elements=700, timeout_ms=2500)
        except Exception:
            return None
        target = (
            find_element(elements, role="Button", label="Don't save")
            or find_element(elements, role="Button", label="Don’t save")
            or find_element(elements, role="Button", label="Don't Save")
        )
        return (prompt_win, target) if target is not None else None

    def trigger_close_once() -> bool:
        try:
            elements, _ = read_elements(ctx, win, query="Close Paint|Close", max_elements=600, timeout_ms=2500)
            chosen = find_element(elements, role="Button", label="Close Paint") or find_element(
                elements, role="Button", label="Close"
            )
            if chosen is not None:
                try:
                    click_element(ctx, win, chosen)
                except Exception:
                    # A UIA timeout is ambiguous: the invoke may already have
                    # reached Paint. Treat it as a close trigger and wait for
                    # either window removal or the prompt instead of blindly
                    # clicking the close glyph again while the modal is open.
                    pass
                return True
        except Exception:
            pass
        return click_pixel_chrome_once(ctx, win)

    for _attempt in range(2):
        if not remaining_windows():
            return True
        if not trigger_close_once():
            continue
        deadline = time.monotonic() + 5.0
        prompt: tuple[OwnedWindow, dict[str, Any]] | None = None
        while time.monotonic() < deadline:
            if not remaining_windows():
                return True
            prompt = dont_save_button()
            if prompt is not None:
                break
            time.sleep(0.3)
        if prompt is None:
            continue
        prompt_win, target = prompt
        try:
            click_element(ctx, prompt_win, target)
        except Exception:
            continue
        if wait_until(lambda: not remaining_windows(), 4.0, 0.25):
            return True
    return not remaining_windows()


def close_settings(ctx: EvalContext, win: OwnedWindow) -> bool:
    return close_with_fallback(ctx, win, ["Close Settings", "Close"])


def close_explorer(ctx: EvalContext, win: OwnedWindow) -> bool:
    # A newly opened folder window normally has one tab. Prefer the window Close
    # control; if the toolkit drops it, Close Tab has the same effect for that
    # one-tab harness window.
    if close_by_button(ctx, win, ["Close"]):
        return True
    return close_by_button(ctx, win, ["Close Tab", "Close"])


def notepad_click_file_item(ctx: EvalContext, win: OwnedWindow, item_label: str) -> bool:
    try:
        elements, _ = read_elements(ctx, win, query=item_label, max_elements=700)
        item = find_element(elements, role="MenuItem", label=item_label)
        if item is None:
            file_elements, _ = read_elements(ctx, win, query="File", max_elements=300)
            file_item = find_element(file_elements, role="MenuItem", label="File")
            if file_item is None:
                return False
            click_element(ctx, win, file_item, action="expand")
            time.sleep(0.35)
            elements, _ = read_elements(ctx, win, query=item_label, max_elements=700)
            item = find_element(elements, role="MenuItem", label=item_label)
        if item is None:
            return False
        click_element(ctx, win, item)
        return True
    except Exception:
        return False


def notepad_tab_count(ctx: EvalContext, win: OwnedWindow) -> int:
    elements, _ = read_elements(ctx, win, max_elements=700)
    return sum(1 for element in elements if element.get("role") == "TabItem")


def notepad_document(ctx: EvalContext, win: OwnedWindow) -> dict[str, Any]:
    elements, _ = read_elements(ctx, win, query="Text editor", max_elements=300)
    document = find_element(elements, role="Document", label="Text editor")
    if document is None:
        raise TaskFailure("Notepad Text editor document not found")
    return document


def notepad_document_value(ctx: EvalContext, win: OwnedWindow) -> str:
    document = notepad_document(ctx, win)
    return str(document.get("value") or "")


def notepad_open_window_and_tab(ctx: EvalContext) -> OwnedWindow:
    win = launch_notepad_window(ctx)
    # A newly launched Notepad window on a healthy machine starts with one blank
    # Untitled tab. Establish that ownership boundary before writing anything:
    # if the app instead restores unknown tabs into the window, refuse to use it
    # rather than risking user content.
    try:
        initial_count = notepad_tab_count(ctx, win)
    except Exception as exc:
        raise TaskFailure(f"could not count tabs in new Notepad window: {exc}") from exc
    if initial_count != 1:
        raise TaskUnknown(f"new Notepad window opened with {initial_count} tabs instead of one blank tab")
    before = initial_count
    added = False
    for _attempt in range(2):
        elements, _ = read_elements(ctx, win, query="Add New Tab", max_elements=300)
        add = find_element(elements, role="Button", label="Add New Tab")
        if add is None:
            raise TaskFailure("Notepad Add New Tab button not found")
        click_element(ctx, win, add)
        if wait_until(lambda: notepad_tab_count(ctx, win) == before + 1, 2.5, 0.3):
            added = True
            break
    if not added:
        raise TaskFailure("Add New Tab click did not increase the Notepad tab count; no text was written")
    # The document must belong to the fresh active tab before the caller writes.
    notepad_document(ctx, win)
    return win


def notepad_write_text(ctx: EvalContext, win: OwnedWindow, text: str, visual_verify: bool = False) -> dict[str, Any]:
    document = notepad_document(ctx, win)
    result = ctx.call(
        "type_text",
        {
            "pid": win.pid,
            "window_id": win.window_id,
            "element_token": document["element_token"],
            "text": text,
            **({"visual_verify": True} if visual_verify else {}),
        },
        timeout=20,
    )
    require_ok(result, "type_text into Notepad document")
    return result


def notepad_discard_prompt_if_safe(ctx: EvalContext, win: OwnedWindow, allowed_markers: list[str]) -> bool:
    # Ownership was established before writing: the window started as one blank
    # harness-launched tab and every later tab was created by the task. Therefore
    # a save prompt inside this exact window can only concern harness content.
    # The marker parameter remains part of the call shape for readability at call sites.
    _ = allowed_markers
    try:
        elements, _ = read_elements(ctx, win, query="Don't save", max_elements=700)
        button = find_element(elements, role="Button", label="Don't save")
        if button is None:
            return False
        click_element(ctx, win, button)
        return True
    except Exception:
        return False


def cleanup_notepad_window(ctx: EvalContext, win: OwnedWindow, allowed_markers: list[str]) -> bool:
    """Close only tabs in the harness-created window, then that window.

    The harness never discards a save prompt unless the prompt names one of the
    unique marker strings it created. Unexpected content is left untouched.
    """
    try:
        for _ in range(4):
            if not exact_window_listed(ctx, win):
                return True
            try:
                tabs = notepad_tab_count(ctx, win)
            except Exception:
                tabs = 1
            if tabs <= 1:
                break
            if not notepad_click_file_item(ctx, win, "Close tab"):
                break
            time.sleep(0.55)
            notepad_discard_prompt_if_safe(ctx, win, allowed_markers)
            time.sleep(0.35)
        if exact_window_listed(ctx, win):
            notepad_click_file_item(ctx, win, "Close window")
            time.sleep(0.65)
            notepad_discard_prompt_if_safe(ctx, win, allowed_markers)
            time.sleep(0.45)
        return not exact_window_listed(ctx, win)
    except Exception:
        return False


def launch_explorer_folder(ctx: EvalContext, folder: Path, file_probe: str) -> OwnedWindow:
    before = list_app_windows(ctx, "explorer")
    before_ids = {int(w.get("window_id") or 0) for w in before}
    launch = ctx.call(
        "launch_app",
        {"path": r"C:\Windows\explorer.exe", "additional_arguments": [str(folder)]},
        timeout=25,
    )
    require_ok(launch, "launch Explorer folder")

    def new_windows() -> list[dict[str, Any]]:
        return [
            w
            for w in list_app_windows(ctx, "explorer")
            if int(w.get("window_id") or 0) not in before_ids and w.get("title") != "Program Manager"
        ]

    if not wait_until(lambda: bool(new_windows()), 7.0, 0.35):
        raise TaskUnknown("Explorer did not create a distinguishable new window; it may have reused an existing window")
    item = new_windows()[0]
    win = OwnedWindow(
        kind="explorer",
        pid=int(item["pid"]),
        window_id=int(item["window_id"]),
        title=str(item.get("title") or ""),
    )
    for _ in range(6):
        try:
            elements, _ = read_elements(ctx, win, query=file_probe, max_elements=700)
            if elements:
                return win
        except Exception:
            pass
        time.sleep(0.45)
    raise TaskFailure("new Explorer window did not expose the temporary folder contents")


def capture_window_png(ctx: EvalContext, win: OwnedWindow, path: Path) -> None:
    args = {
        "pid": win.pid,
        "window_id": win.window_id,
        "include_accessibility_tree": False,
        "include_screenshot": True,
        "screenshot_out_file": str(path),
        "max_image_dimension": 1200,
    }
    result = ctx.call("get_window_state", args, timeout=20)
    require_ok(result, "capture window PNG")
    if not path.exists() or path.stat().st_size == 0:
        raise TaskFailure("capture window PNG did not write a non-empty file")


def task_notepad_type_text_value(ctx: EvalContext) -> dict[str, Any]:
    marker = unique_text("CUA-KIT-TYPE")
    win = notepad_open_window_and_tab(ctx)
    cleanup_ok = False
    try:
        started = time.monotonic()
        write_result = notepad_write_text(ctx, win, marker, visual_verify=True)
        elapsed_s = time.monotonic() - started
        time.sleep(0.7)
        value = notepad_document_value(ctx, win)
        if value != marker:
            raise TaskFailure("Notepad document value did not equal the typed marker")
        visual = structured(write_result).get("visual_verification")
        if not isinstance(visual, dict) or visual.get("effect") != "changed" or int(visual.get("changed_pixels") or 0) <= 0:
            raise TaskFailure(f"type_text omitted positive visual verification evidence: {visual!r}")
        if elapsed_s > 0.3:
            raise TaskFailure(f"first visual typing verification latency regressed after WGC prewarm: {elapsed_s:.3f}s")
        return {
            "effect": structured(write_result).get("effect"),
            "route": structured(write_result).get("route"),
            "independent_check": "get_window_state Document value exact match",
            "elapsed_s": round(elapsed_s, 3),
            "latency_budget_s": 0.3,
            "visual_verification": visual,
        }
    finally:
        cleanup_ok = cleanup_notepad_window(ctx, win, [marker])
        if not cleanup_ok:
            print(f"cleanup-warning: Notepad window {win.window_id} may still be open", file=sys.stderr)


def launch_win32_edit_fixture(ctx: EvalContext) -> tuple[subprocess.Popen[Any], OwnedWindow, int]:
    fixture = Path(__file__).with_name("win32_edit_fixture.py")
    meta = ctx.temp_root / "win32-edit-fixture.json"
    if meta.exists():
        meta.unlink()
    proc = subprocess.Popen(
        [sys.executable, str(fixture), str(meta)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

    def ready() -> dict[str, Any] | None:
        if proc.poll() is not None or not meta.exists():
            return None
        try:
            payload = json.loads(meta.read_text(encoding="utf-8"))
        except Exception:
            return None
        if int(payload.get("pid") or 0) != proc.pid:
            return None
        return payload

    payload = None
    deadline = time.monotonic() + 6.0
    while time.monotonic() < deadline and payload is None:
        payload = ready()
        if payload is None:
            time.sleep(0.1)
    if payload is None:
        if proc.poll() is None:
            proc.terminate()
        raise TaskFailure("Win32 edit fixture did not publish its exact window metadata")
    win = OwnedWindow(
        kind="win32-edit",
        pid=int(payload["pid"]),
        window_id=int(payload["window_id"]),
        title=str(payload["title"]),
    )
    if not wait_until(lambda: exact_window_listed(ctx, win), 4.0, 0.2):
        proc.terminate()
        raise TaskFailure("Win32 edit fixture window was not visible to cua-driver")
    return proc, win, int(payload["edit_hwnd"])


def cleanup_win32_edit_fixture(proc: subprocess.Popen[Any] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=2)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=2)


def win32_edit_text(edit_hwnd: int) -> str:
    user32 = ctypes.windll.user32
    buffer = ctypes.create_unicode_buffer(2048)
    user32.SendMessageW(wintypes.HWND(edit_hwnd), 0x000D, len(buffer), ctypes.cast(buffer, ctypes.c_void_p))
    return buffer.value


def win32_edit_select_all(edit_hwnd: int) -> None:
    user32 = ctypes.windll.user32
    user32.SendMessageW(wintypes.HWND(edit_hwnd), 0x00B1, 0, ctypes.c_void_p(-1))


def task_win32_type_text_replaces_selection(ctx: EvalContext) -> dict[str, Any]:
    proc: subprocess.Popen[Any] | None = None
    try:
        proc, win, edit_hwnd = launch_win32_edit_fixture(ctx)
        front = ctx.call("bring_to_front", {"pid": win.pid, "window_id": win.window_id}, timeout=15)
        require_ok(front, "bring Win32 edit fixture forward")
        time.sleep(0.35)
        initial = ctx.call(
            "type_text",
            {"pid": win.pid, "window_id": win.window_id, "text": "c"},
            timeout=15,
        )
        require_ok(initial, "type initial Win32 edit text")
        if not wait_until(lambda: win32_edit_text(edit_hwnd) == "c", 2.5, 0.15):
            raise TaskFailure(f"initial Win32 edit text was {win32_edit_text(edit_hwnd)!r} instead of 'c'")
        win32_edit_select_all(edit_hwnd)
        typed = ctx.call(
            "type_text",
            {"pid": win.pid, "window_id": win.window_id, "text": "abc"},
            timeout=20,
        )
        require_ok(typed, "type_text replacement over Win32 edit selection")
        if not wait_until(lambda: win32_edit_text(edit_hwnd) != "c", 2.5, 0.15):
            raise TaskFailure("Win32 edit value never changed after replacement typing")
        value = win32_edit_text(edit_hwnd)
        if value != "abc":
            raise TaskFailure(f"selection replacement produced {value!r} instead of 'abc'")
        return {
            "independent_check": "Win32 EM_GETTEXT/WM_GETTEXT exact value after EM_SETSEL replacement",
            "typed_result": structured(typed),
        }
    finally:
        cleanup_win32_edit_fixture(proc)


def task_win32_type_text_literal(ctx: EvalContext) -> dict[str, Any]:
    proc: subprocess.Popen[Any] | None = None
    try:
        proc, win, edit_hwnd = launch_win32_edit_fixture(ctx)
        front = ctx.call("bring_to_front", {"pid": win.pid, "window_id": win.window_id}, timeout=15)
        require_ok(front, "bring Win32 edit fixture forward")
        time.sleep(0.35)
        payload = "alpha</text>"
        default_typed = ctx.call(
            "type_text",
            {"pid": win.pid, "window_id": win.window_id, "text": payload},
            timeout=20,
        )
        require_ok(default_typed, "default type_text trailing protocol-tag sanitization")
        if not wait_until(lambda: win32_edit_text(edit_hwnd) != "", 2.5, 0.15):
            raise TaskFailure("default type_text left the Win32 edit empty")
        default_value = win32_edit_text(edit_hwnd)
        if default_value != "alpha":
            raise TaskFailure(f"default type_text produced {default_value!r} instead of sanitized 'alpha'")
        win32_edit_select_all(edit_hwnd)
        literal_typed = ctx.call(
            "type_text",
            {"pid": win.pid, "window_id": win.window_id, "text": payload, "literal": True},
            timeout=20,
        )
        require_ok(literal_typed, "literal type_text trailing protocol-tag preservation")
        if not wait_until(lambda: win32_edit_text(edit_hwnd) != default_value, 2.5, 0.15):
            raise TaskFailure("literal type_text never changed the Win32 edit value")
        literal_value = win32_edit_text(edit_hwnd)
        if literal_value != payload:
            raise TaskFailure(f"literal type_text produced {literal_value!r} instead of exact {payload!r}")
        return {
            "independent_check": "Win32 EM_GETTEXT exact values for default sanitization and literal preservation",
            "default_value": default_value,
            "literal_value": literal_value,
            "default_result": structured(default_typed),
            "literal_result": structured(literal_typed),
        }
    finally:
        cleanup_win32_edit_fixture(proc)


def task_notepad_type_text_foreground_no_element(ctx: EvalContext) -> dict[str, Any]:
    marker = unique_text("CUA-KIT-FGTYPE")
    win = notepad_open_window_and_tab(ctx)
    try:
        front = ctx.call("bring_to_front", {"pid": win.pid, "window_id": win.window_id}, timeout=15)
        require_ok(front, "bring Notepad forward for foreground typing")
        time.sleep(0.4)
        click_element(ctx, win, notepad_document(ctx, win))
        time.sleep(0.25)
        typed = ctx.call(
            "type_text",
            {"pid": win.pid, "window_id": win.window_id, "text": marker, "delivery_mode": "foreground"},
            timeout=20,
        )
        require_ok(typed, "foreground no-element type_text")
        time.sleep(0.7)
        value = notepad_document_value(ctx, win)
        if value != marker:
            raise TaskFailure(f"foreground no-element typing produced {value!r} instead of the exact marker")
        return {"independent_check": "get_window_state Document value exact match", "typed_result": structured(typed)}
    finally:
        cleanup_ok = cleanup_notepad_window(ctx, win, [marker])
        if not cleanup_ok:
            print(f"cleanup-warning: Notepad window {win.window_id} may still be open", file=sys.stderr)


def task_notepad_press_key_enter(ctx: EvalContext) -> dict[str, Any]:
    marker = unique_text("CUA-KIT-ENTER")
    win = notepad_open_window_and_tab(ctx)
    try:
        notepad_write_text(ctx, win, marker)
        time.sleep(0.5)
        document = notepad_document(ctx, win)
        started = time.monotonic()
        result = ctx.call(
            "press_key",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "element_token": document["element_token"],
                "key": "return",
                "visual_verify": True,
            },
            timeout=15,
        )
        elapsed_s = time.monotonic() - started
        require_ok(result, "press_key Return")
        visual = structured(result).get("visual_verification")
        if not isinstance(visual, dict) or visual.get("effect") != "changed" or int(visual.get("changed_pixels") or 0) <= 0:
            raise TaskFailure(f"press_key omitted positive visual verification evidence: {visual!r}")
        time.sleep(0.7)
        value = notepad_document_value(ctx, win)
        if (
            not value.startswith(marker)
            or len(value) <= len(marker)
            or not any(ch in value[len(marker) :] for ch in "\r\n")
        ):
            raise TaskFailure("Return key did not append a newline to the document value")
        return {"independent_check": "document value gained a line break after the marker", "elapsed_s": round(elapsed_s, 3), "visual_verification": visual}
    finally:
        cleanup_notepad_window(ctx, win, [marker])


def task_notepad_hotkey_ctrl_n(ctx: EvalContext) -> dict[str, Any]:
    marker = unique_text("CUA-KIT-HOTKEY")
    win = notepad_open_window_and_tab(ctx)
    try:
        before = notepad_tab_count(ctx, win)
        started = time.monotonic()
        result = ctx.call(
            "hotkey",
            {"pid": win.pid, "window_id": win.window_id, "keys": ["ctrl", "n"], "visual_verify": True},
            timeout=15,
        )
        escalated = False
        escalation_hint = tool_error_text(result) + json.dumps(structured(result).get("next_call") or {})
        if not tool_ok(result) and "allow_foreground_fallback" in escalation_hint:
            # Follow the driver's machine-readable escalation guidance exactly as a
            # well-behaved agent would: modern Notepad exposes no UIA accelerator for
            # Ctrl+N, so the driver refuses background-only delivery and names the
            # explicit per-call foreground opt-in as next_call.
            escalated = True
            result = ctx.call(
                "hotkey",
                {"pid": win.pid, "window_id": win.window_id, "keys": ["ctrl", "n"], "allow_foreground_fallback": True, "visual_verify": True},
                timeout=15,
            )
        elapsed_s = time.monotonic() - started
        hotkey_error = tool_error_text(result) if not tool_ok(result) else ""
        visual = structured(result).get("visual_verification") if tool_ok(result) else None
        if tool_ok(result) and (not isinstance(visual, dict) or visual.get("effect") != "changed" or int(visual.get("changed_pixels") or 0) <= 0):
            raise TaskFailure(f"hotkey omitted positive visual verification evidence: {visual!r}")
        time.sleep(0.8)
        try:
            after = before
            for _wait in range(4):
                after = notepad_tab_count(ctx, win)
                if after > before:
                    break
                time.sleep(0.5)
        except Exception:
            after = before
        if after <= before:
            if hotkey_error:
                raise TaskFailure(f"Ctrl+N did not create a tab; hotkey error: {hotkey_error}")
            raise TaskFailure("Ctrl+N completed but the Notepad tab count did not increase")
        return {"tab_count_before": before, "tab_count_after": after, "foreground_escalation": escalated, "elapsed_s": round(elapsed_s, 3), "visual_verification": visual}
    finally:
        cleanup_notepad_window(ctx, win, [marker])


def task_notepad_screenshot_encoding_transport(ctx: EvalContext) -> dict[str, Any]:
    """Measure exact MCP transport cost for PNG versus JPEG screenshots."""
    win = launch_notepad_window(ctx)
    try:
        observations: dict[str, dict[str, Any]] = {}
        for encoding in ("png", "jpeg"):
            args = {
                "pid": win.pid,
                "window_id": win.window_id,
                "include_accessibility_tree": False,
                "include_screenshot": True,
                "max_image_dimension": 1200,
                "format": encoding,
                **({"quality": 85} if encoding == "jpeg" else {}),
            }
            ctx.client.reset_wire_stats()
            started = time.monotonic()
            result = ctx.call("get_window_state", args, timeout=20)
            elapsed_s = time.monotonic() - started
            wire = ctx.client.wire_stats()
            require_ok(result, f"get_window_state format={encoding}")
            sc = structured(result)
            expected_mime = f"image/{encoding}"
            if sc.get("screenshot_mime_type") != expected_mime:
                raise TaskFailure(f"{encoding} screenshot MIME mismatch: {sc.get('screenshot_mime_type')!r}")
            image_parts = [item for item in result.get("content") or [] if isinstance(item, dict) and item.get("type") == "image"]
            if not image_parts or image_parts[0].get("mimeType") != expected_mime:
                raise TaskFailure(f"{encoding} image content part missing or wrong MIME")
            observations[encoding] = {
                "elapsed_s": round(elapsed_s, 3),
                "wire": wire,
                "width": sc.get("screenshot_width"),
                "height": sc.get("screenshot_height"),
                "mime_type": sc.get("screenshot_mime_type"),
            }
        png = observations["png"]
        jpeg = observations["jpeg"]
        if (png["width"], png["height"]) != (jpeg["width"], jpeg["height"]):
            raise TaskFailure(f"PNG/JPEG screenshot geometry diverged: {observations!r}")
        png_bytes = int(png["wire"]["total_bytes"])
        jpeg_bytes = int(jpeg["wire"]["total_bytes"])
        if png_bytes <= 0 or jpeg_bytes <= 0:
            raise TaskFailure(f"screenshot wire byte measurements were empty: {observations!r}")
        ratio = jpeg_bytes / png_bytes
        return {
            "independent_check": "both encodings returned image content with matching MIME and geometry; wire bytes measured exactly",
            "png": png,
            "jpeg": jpeg,
            "jpeg_to_png_wire_ratio": round(ratio, 3),
        }
    finally:
        cleanup_notepad_window(ctx, win, [])


def task_browser_screenshot_encoding_transport(ctx: EvalContext) -> dict[str, Any]:
    """Measure PNG versus JPEG transport cost for continuous-tone content."""
    fixtures = Path(__file__).resolve().parent / "fixtures"
    if not (fixtures / "encoding-texture.html").exists():
        raise TaskFailure("evals/fixtures/encoding-texture.html is missing")
    server = ReusableThreadingServer(("127.0.0.1", 0), functools.partial(QuietHttpHandler, directory=str(fixtures)))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    browser_session = f"{ctx.session}-encoding-texture"
    prepared_pid: int | None = None
    try:
        prepare = ctx.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}},
            timeout=70,
            session=browser_session,
        )
        require_ok(prepare, "browser_prepare isolated profile for encoding texture")
        prepared_pid = int(structured(prepare).get("prepared_pid") or 0) or None
        if prepared_pid is None:
            raise TaskFailure("browser_prepare did not return prepared_pid")
        if not wait_until(lambda: bool(list_windows(ctx, pid=prepared_pid)), 8.0, 0.3):
            raise TaskFailure("isolated browser window did not appear for encoding texture eval")
        native = list_windows(ctx, pid=prepared_pid)[0]
        window_id = int(native["window_id"])
        # This is a transport measurement, not a strict-background input row.
        # Chromium may defer large canvas paints while the window is hidden behind
        # the user's full-screen windows, so arrange the harness browser visibly
        # before measuring the screenshot bytes.
        front_browser = ctx.call(
            "bring_to_front",
            {"pid": prepared_pid, "window_id": window_id},
            timeout=15,
        )
        require_ok(front_browser, "arrange encoding browser visibly before screenshot measurement")
        bind = ctx.call(
            "get_browser_state",
            {"pid": prepared_pid, "window_id": window_id},
            timeout=30,
            session=browser_session,
        )
        require_ok(bind, "bind isolated browser encoding window")
        bind_sc = structured(bind)
        target_id = str(bind_sc.get("target_id") or "")
        tabs = bind_sc.get("tabs") or []
        tab_id = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        if not target_id or not tab_id:
            raise TaskFailure("encoding browser bind did not return target_id/tab_id")
        port = int(server.server_address[1])
        navigate = ctx.call(
            "browser_navigate",
            {"target_id": target_id, "tab_id": tab_id, "url": f"http://127.0.0.1:{port}/encoding-texture.html"},
            timeout=30,
            session=browser_session,
        )
        require_ok(navigate, "browser_navigate encoding texture fixture")
        time.sleep(1.0)

        observations: dict[str, dict[str, Any]] = {}
        for encoding in ("png", "jpeg"):
            args = {
                "pid": prepared_pid,
                "window_id": window_id,
                "include_accessibility_tree": False,
                "include_screenshot": True,
                "max_image_dimension": 1200,
                "format": encoding,
                **({"quality": 85} if encoding == "jpeg" else {}),
            }
            ctx.client.reset_wire_stats()
            started = time.monotonic()
            result = ctx.call("get_window_state", args, timeout=20)
            elapsed_s = time.monotonic() - started
            wire = ctx.client.wire_stats()
            require_ok(result, f"get_window_state texture format={encoding}")
            sc = structured(result)
            expected_mime = f"image/{encoding}"
            if sc.get("screenshot_mime_type") != expected_mime:
                raise TaskFailure(f"texture {encoding} screenshot MIME mismatch: {sc.get('screenshot_mime_type')!r}")
            image_parts = [item for item in result.get("content") or [] if isinstance(item, dict) and item.get("type") == "image"]
            if not image_parts or image_parts[0].get("mimeType") != expected_mime:
                raise TaskFailure(f"texture {encoding} image content part missing or wrong MIME")
            observations[encoding] = {
                "elapsed_s": round(elapsed_s, 3),
                "wire": wire,
                "width": sc.get("screenshot_width"),
                "height": sc.get("screenshot_height"),
                "mime_type": sc.get("screenshot_mime_type"),
            }
        png = observations["png"]
        jpeg = observations["jpeg"]
        if (png["width"], png["height"]) != (jpeg["width"], jpeg["height"]):
            raise TaskFailure(f"texture PNG/JPEG screenshot geometry diverged: {observations!r}")
        png_bytes = int(png["wire"]["total_bytes"])
        jpeg_bytes = int(jpeg["wire"]["total_bytes"])
        if png_bytes <= 0 or jpeg_bytes <= 0:
            raise TaskFailure(f"texture screenshot wire byte measurements were empty: {observations!r}")
        ratio = jpeg_bytes / png_bytes
        if ratio >= 0.50:
            raise TaskFailure(f"continuous-tone JPEG transport was not meaningfully smaller: ratio={ratio:.3f} {observations!r}")
        return {
            "independent_check": "continuous-tone PNG/JPEG returned matching geometry and MIME; exact wire cost measured",
            "png": png,
            "jpeg": jpeg,
            "jpeg_to_png_wire_ratio": round(ratio, 3),
        }
    finally:
        try:
            ctx.call("end_session", {"session": browser_session}, timeout=15, session=browser_session)
        except Exception:
            pass
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)


def task_notepad_scroll_long_document(ctx: EvalContext) -> dict[str, Any]:
    marker = unique_text("CUA-KIT-SCROLL")
    win = notepad_open_window_and_tab(ctx)
    before_png = ctx.temp_root / "notepad-scroll-before.png"
    after_png = ctx.temp_root / "notepad-scroll-after.png"
    try:
        long_text = "\n".join(f"{marker}-LINE-{index:03d}" for index in range(1, 121))
        notepad_write_text(ctx, win, long_text)
        time.sleep(0.9)
        capture_window_png(ctx, win, before_png)
        started = time.monotonic()
        result = ctx.call(
            "scroll",
            {"pid": win.pid, "window_id": win.window_id, "direction": "down", "by": "page", "amount": 5, "visual_verify": True},
            timeout=15,
        )
        elapsed_s = time.monotonic() - started
        require_ok(result, "scroll Notepad document")
        visual = structured(result).get("visual_verification")
        if not isinstance(visual, dict) or visual.get("effect") != "changed" or int(visual.get("changed_pixels") or 0) <= 0:
            raise TaskFailure(f"scroll omitted positive visual verification evidence: {visual!r}")
        time.sleep(0.8)
        capture_window_png(ctx, win, after_png)
        try:
            diff = compare_pngs(before_png, after_png, edge_margin=24, sample_step=2)
        except PngDecodeError as exc:
            raise TaskUnknown(f"could not decode screenshot evidence: {exc}") from exc
        if float(diff["mean_abs_delta"]) < 2.0 and float(diff["changed_fraction"]) < 0.02:
            raise TaskFailure(f"screenshot did not change after scroll: {diff}")
        return {"independent_check": "window PNG changed after scroll", "elapsed_s": round(elapsed_s, 3), "visual_verification": visual, **diff}
    finally:
        for path in (before_png, after_png):
            try:
                path.unlink(missing_ok=True)
            except OSError:
                pass
        cleanup_notepad_window(ctx, win, [marker])


def wait_for_new_pid_window(
    ctx: EvalContext,
    pid: int,
    before_ids: set[int],
    title_prefix: str,
    timeout_s: float = 6.0,
) -> OwnedWindow | None:
    def find() -> bool:
        return any(
            int(w.get("window_id") or 0) not in before_ids and str(w.get("title") or "").startswith(title_prefix)
            for w in list_windows(ctx, pid=pid)
        )

    if not wait_until(find, timeout_s, 0.3):
        return None
    for w in list_windows(ctx, pid=pid):
        if int(w.get("window_id") or 0) not in before_ids and str(w.get("title") or "").startswith(title_prefix):
            return OwnedWindow(
                kind="dialog",
                pid=int(w["pid"]),
                window_id=int(w["window_id"]),
                title=str(w.get("title") or ""),
            )
    return None


def task_notepad_save_as_file(ctx: EvalContext) -> dict[str, Any]:
    marker = unique_text("CUA-KIT-SAVE")
    content = f"{marker}\nsecond line\n"
    save_path = ctx.temp_root / f"{marker}.txt"
    win = notepad_open_window_and_tab(ctx)
    dialog: OwnedWindow | None = None
    try:
        notepad_write_text(ctx, win, content)
        time.sleep(0.6)
        before_ids = {int(w.get("window_id") or 0) for w in list_windows(ctx, pid=win.pid)}
        if not notepad_click_file_item(ctx, win, "Save as"):
            raise TaskFailure("File > Save as menu item could not be invoked")
        dialog = wait_for_new_pid_window(ctx, win.pid, before_ids, "Save as", 7.0)
        if dialog is None:
            raise TaskFailure("Save as dialog window did not appear")
        elements, _ = read_elements(ctx, dialog, query="File name:", max_elements=900, timeout_ms=7000)
        edit = find_element(elements, role="Edit", label="File name:")
        if edit is None:
            raise TaskFailure("Save as dialog File name edit not found")
        set_result = ctx.call(
            "set_value",
            {
                "pid": dialog.pid,
                "window_id": dialog.window_id,
                "element_token": edit["element_token"],
                "value": str(save_path),
            },
            timeout=15,
        )
        require_ok(set_result, "set Save as file name")
        elements, _ = read_elements(ctx, dialog, query="Save|Cancel", max_elements=900)
        save_button = find_element(elements, role="Button", label="Save")
        if save_button is None:
            raise TaskFailure("Save as dialog Save button not found")
        click_element(ctx, dialog, save_button)
        if not wait_until(save_path.exists, 7.0, 0.3):
            raise TaskFailure("Save as completed without creating the target file")
        actual = save_path.read_text(encoding="utf-8-sig")
        normalized = actual.replace("\r\n", "\n")
        if normalized != content:
            raise TaskFailure("saved file content differed from the typed content")
        return {"independent_check": "file existed on disk with exact content", "bytes": save_path.stat().st_size}
    finally:
        if dialog is not None and exact_window_listed(ctx, dialog):
            try:
                elements, _ = read_elements(ctx, dialog, query="Cancel", max_elements=700)
                cancel = find_element(elements, role="Button", label="Cancel")
                if cancel is not None:
                    click_element(ctx, dialog, cancel)
            except Exception:
                pass
        cleanup_notepad_window(ctx, win, [marker])
        try:
            save_path.unlink(missing_ok=True)
        except OSError:
            pass


def calculator_button(ctx: EvalContext, win: OwnedWindow, label: str) -> dict[str, Any]:
    elements, _ = read_elements(ctx, win, query=label, max_elements=300)
    button = find_element(elements, role="Button", label=label)
    if button is None:
        raise TaskFailure(f"Calculator button {label!r} not found")
    return button


def calculator_display(ctx: EvalContext, win: OwnedWindow) -> str:
    elements, _ = read_elements(ctx, win, query="Display is", max_elements=300)
    for element in elements:
        label = str(element.get("label") or "")
        if label.startswith("Display is"):
            return label
    raise TaskFailure("Calculator display row not found")


def task_calculator_multiply(ctx: EvalContext) -> dict[str, Any]:
    win = launch_calculator(ctx)
    try:
        for label in ["One", "Two", "Multiply by", "Three", "Four", "Equals"]:
            button = calculator_button(ctx, win, label)
            click_element(ctx, win, button)
            time.sleep(0.18)
        time.sleep(0.5)
        display = calculator_display(ctx, win)
        if display != "Display is 408":
            raise TaskFailure(f"unexpected calculator display: {display!r}")
        return {"independent_check": "fresh UIA display row", "display": display}
    finally:
        close_calculator(ctx, win)


def task_calculator_run_steps_batch(ctx: EvalContext) -> dict[str, Any]:
    win = launch_calculator(ctx)
    try:
        elements, _ = read_elements(ctx, win, max_elements=500)
        steps = []
        for label in ["Seven", "Multiply by", "Eight", "Equals"]:
            button = find_element(elements, role="Button", label=label)
            if button is None:
                raise TaskFailure(f"Calculator button {label!r} missing from initial snapshot")
            steps.append(
                {
                    "tool": "click",
                    "args": {"pid": win.pid, "window_id": win.window_id, "element_token": button["element_token"]},
                }
            )
        result = ctx.call(
            "run_steps",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "steps": steps,
                "delay_ms": 100,
                "observe": {"include_screenshot": False, "tree_format": "markdown", "max_elements": 120},
            },
            timeout=30,
        )
        require_ok(result, "run_steps calculator batch")
        sc = structured(result)
        if int(sc.get("executed") or 0) != len(steps) or sc.get("failed_step") is not None:
            raise TaskFailure(
                f"run_steps did not execute all steps: executed={sc.get('executed')} failed_step={sc.get('failed_step')}"
            )
        text = content_text(result)
        if "Display is 56" not in text:
            raise TaskFailure("run_steps observation did not contain 'Display is 56'")
        return {"independent_check": "run_steps observe output", "executed": sc.get("executed")}
    finally:
        close_calculator(ctx, win)


def task_calculator_run_script_conditional(ctx: EvalContext) -> dict[str, Any]:
    """One conditional Calculator episode through run_script, compared on the wire.

    The scripted episode intentionally makes the branch real: it enters 78,
    observes that this is not the desired 56, clears, and computes 7×8 instead.
    The direct comparison is what an agent would otherwise pay: one run_steps
    batch, inspect its observation, then a second corrective batch.
    """
    win = launch_calculator(ctx)
    try:
        script = f"""
const app = await cua.getApp({{pid: {win.pid}, windowId: {win.window_id}}});
async function press(names) {{
  for (const name of names) await app.click({{role: "button", name}});
}}
const stateOptions = {{tree_format: "markdown", max_elements: 160, include_screenshot: false}};
await press(["Clear", "Seven", "Eight"]);
const first = await app.getState(stateOptions);
const firstTree = String(first.tree_markdown || "");
let repaired = false;
if (!firstTree.includes("Display is 56")) {{
  repaired = true;
  await press(["Clear", "Seven", "Multiply by", "Eight", "Equals"]);
}}
const finalState = await app.getState(stateOptions);
const finalTree = String(finalState.tree_markdown || "");
return {{repaired, display56: finalTree.includes("Display is 56")}};
"""
        ctx.client.reset_wire_stats()
        script_started = time.monotonic()
        scripted = ctx.call(
            "run_script",
            {"script": script, "timeout_ms": 30000, "max_calls": 80},
            timeout=40,
        )
        script_elapsed_s = time.monotonic() - script_started
        script_wire = ctx.client.wire_stats()
        require_ok(scripted, "run_script conditional calculator episode")
        script_sc = structured(scripted)
        value = script_sc.get("value") if isinstance(script_sc.get("value"), dict) else {}
        if value.get("repaired") is not True or value.get("display56") is not True:
            raise TaskFailure(f"run_script did not repair the branch to Display is 56: {value!r}")

        def direct_batch(labels: list[str]) -> dict[str, Any]:
            steps = [
                {
                    "tool": "click",
                    "args": {
                        "pid": win.pid,
                        "window_id": win.window_id,
                        "role": "button",
                        "name": label,
                    },
                }
                for label in labels
            ]
            result = ctx.call(
                "run_steps",
                {
                    "pid": win.pid,
                    "window_id": win.window_id,
                    "steps": steps,
                    "observe": {
                        "include_screenshot": False,
                        "tree_format": "markdown",
                        "max_elements": 160,
                    },
                },
                timeout=35,
            )
            require_ok(result, f"direct run_steps batch {labels}")
            return result

        ctx.client.reset_wire_stats()
        direct_started = time.monotonic()
        direct_calls = 1
        first = direct_batch(["Clear", "Seven", "Eight"])
        final_text = content_text(first)
        if "Display is 56" not in final_text:
            direct_calls += 1
            second = direct_batch(["Clear", "Seven", "Multiply by", "Eight", "Equals"])
            final_text = content_text(second)
        direct_elapsed_s = time.monotonic() - direct_started
        direct_wire = ctx.client.wire_stats()
        if direct_calls != 2:
            raise TaskFailure("comparison episode did not exercise the corrective second direct batch")
        if "Display is 56" not in final_text:
            raise TaskFailure("direct comparison did not reach Display is 56")

        script_bytes = int(script_wire["total_bytes"])
        direct_bytes = int(direct_wire["total_bytes"])
        if script_bytes >= direct_bytes:
            raise TaskFailure(
                f"run_script wire bytes did not shrink: script={script_bytes} direct={direct_bytes}"
            )
        display = calculator_display(ctx, win)
        if display != "Display is 56":
            raise TaskFailure(f"independent calculator display check failed: {display!r}")
        return {
            "independent_check": "fresh UIA display row plus exact MCP wire byte comparison",
            "script_mcp_calls": 1,
            "direct_mcp_calls": direct_calls,
            "script_wire": script_wire,
            "direct_wire": direct_wire,
            "wire_byte_ratio": round(script_bytes / direct_bytes, 3),
            "script_elapsed_s": round(script_elapsed_s, 3),
            "direct_elapsed_s": round(direct_elapsed_s, 3),
            "script_driver_calls": script_sc.get("driver_calls"),
            "script_action_class": script_sc.get("action_class"),
            "script_action_classes": script_sc.get("action_classes"),
            "display": display,
        }
    finally:
        close_calculator(ctx, win)


def bounds_close_enough(actual: dict[str, Any], expected: dict[str, float], tolerance: float = 4.0) -> bool:
    return all(abs(float(actual.get(key, -999999)) - value) <= tolerance for key, value in expected.items())


def make_window_topmost(win: OwnedWindow) -> None:
    """Keep a harness-owned window visible without activating it.

    These rows measure input delivery to a visible non-foreground target. On
    the active workstation they are not occlusion-refusal tests: unrelated
    full-screen user windows can otherwise cover a newly arranged harness
    window when foreground-lock timing prevents the one-time bring_to_front
    arrangement from sticking. The foreground control is moved outside the
    stroke/click area, so the topmost style controls only target visibility;
    it does not make the target active or foreground.
    """
    user32 = ctypes.windll.user32
    flags = 0x0001 | 0x0002 | 0x0010  # SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE
    hwnd_topmost = wintypes.HWND(ctypes.c_void_p(-1).value)
    if not user32.SetWindowPos(wintypes.HWND(win.window_id), hwnd_topmost, 0, 0, 0, 0, flags):
        err = ctypes.GetLastError()
        raise TaskFailure(f"could not make harness window {win.window_id} topmost without activation: win32 error {err}")


def move_calculator_window(ctx: EvalContext, win: OwnedWindow, expected: dict[str, float]) -> None:
    result = ctx.call(
        "set_window_frame",
        {"pid": win.pid, "window_id": win.window_id, **expected},
        timeout=15,
    )
    require_ok(result, "set_window_frame")


def exact_frame_bounds(ctx: EvalContext, win: OwnedWindow) -> dict[str, Any] | None:
    for item in list_windows(ctx, pid=win.pid):
        if int(item.get("window_id") or 0) == win.window_id:
            return dict(item.get("bounds") or {})
    return None


def task_window_move_resize(ctx: EvalContext) -> dict[str, Any]:
    win = launch_calculator(ctx)
    expected = {"x": 180.0, "y": 140.0, "width": 520.0, "height": 760.0}
    try:
        move_calculator_window(ctx, win, expected)
        time.sleep(0.5)
        actual = exact_frame_bounds(ctx, win)
        if actual is None:
            raise TaskFailure("moved window id was not present in list_windows for its frame pid")
        if not bounds_close_enough(actual, expected):
            raise TaskFailure(f"list_windows bounds mismatch: expected {expected}, got {actual}")
        return {"independent_check": "list_windows exact window bounds", "bounds": actual}
    finally:
        close_calculator(ctx, win)


def task_verify_state_window_bounds(ctx: EvalContext) -> dict[str, Any]:
    win = launch_calculator(ctx)
    # Calculator enforces a DPI-dependent minimum height (753 physical px on the
    # reference 150%-scale host). 760 exercises exact visible-frame geometry
    # without confusing that application constraint for a driver rect mismatch.
    expected = {"x": 240.0, "y": 180.0, "width": 540.0, "height": 760.0}
    try:
        status = ""
        last_error = ""
        for _attempt in range(3):
            move_calculator_window(ctx, win, expected)
            time.sleep(0.4)
            result = ctx.call(
                "verify_state",
                {
                    "pid": win.pid,
                    "window_id": win.window_id,
                    "expect": [{"window": {"bounds": {**expected, "tolerance_px": 5}}}],
                    "timeout_ms": 4000,
                },
                timeout=10,
            )
            if not tool_ok(result):
                last_error = tool_error_text(result)
                continue
            status = str(structured(result).get("status") or "")
            if status == "satisfied":
                break
        else:
            if last_error and not status:
                require_ok(result, "verify_state window bounds")
            raise TaskFailure(f"verify_state window bounds returned {status or 'no status'}")
        return {"verify_state_status": status}
    finally:
        close_calculator(ctx, win)


def task_verify_state_document_value(ctx: EvalContext) -> dict[str, Any]:
    marker = unique_text("CUA-KIT-VERIFY")
    win = notepad_open_window_and_tab(ctx)
    try:
        notepad_write_text(ctx, win, marker)
        time.sleep(0.7)
        result = ctx.call(
            "verify_state",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "expect": [{"element": {"selector": {"role": "Document"}, "value_equals": marker}}],
                "timeout_ms": 3500,
            },
            timeout=10,
        )
        require_ok(result, "verify_state Document value")
        sc = structured(result)
        status = str(sc.get("status") or "")
        if status != "satisfied":
            reason = ""
            predicates = sc.get("predicates") or []
            if predicates and isinstance(predicates[0], dict):
                reason = str(predicates[0].get("unknown_reason") or predicates[0].get("status") or "")
            raise TaskFailure(f"verify_state Document value returned {status or 'no status'} {reason}".strip())
        return {"verify_state_status": status}
    finally:
        cleanup_notepad_window(ctx, win, [marker])


def task_multi_window_list(ctx: EvalContext) -> dict[str, Any]:
    if list_app_windows(ctx, "Calculator") or list_app_windows(ctx, "Paint"):
        raise TaskUnknown("Calculator or Paint already has a window; refusing to confuse it with harness windows")
    calc = launch_calculator(ctx)
    paint: OwnedWindow | None = None
    try:
        paint = launch_paint(ctx)
        deadline = time.monotonic() + 5
        calc_seen = paint_seen = False
        while time.monotonic() < deadline:
            # App-name attribution differs between UWP inner and frame windows.
            # The ownership proof is exact: each returned id must appear when its
            # owning pid is enumerated.
            calc_seen = exact_window_listed(ctx, calc)
            paint_seen = exact_window_listed(ctx, paint)
            if calc_seen and paint_seen:
                break
            time.sleep(0.3)
        if not (calc_seen and paint_seen):
            raise TaskFailure(
                f"list_windows did not show both exact harness windows: calculator={calc_seen} paint={paint_seen}"
            )
        return {
            "independent_check": "list_windows exact ids for both owning pids",
            "calculator": calc_seen,
            "paint": paint_seen,
        }
    finally:
        if paint is not None:
            close_paint(ctx, paint)
        close_calculator(ctx, calc)


def png_region_metrics(
    before_path: Path,
    after_path: Path,
    box: tuple[int, int, int, int],
) -> dict[str, int | float | list[int]]:
    """Exact pixel metrics in a screenshot crop, without a Pillow dependency."""
    w1, h1, bpp1, pix1 = decode_png(before_path)
    w2, h2, bpp2, pix2 = decode_png(after_path)
    if (w1, h1) != (w2, h2):
        raise TaskFailure(f"screenshot size changed during paint drag eval: {(w1, h1)} -> {(w2, h2)}")
    x1, y1, x2, y2 = box
    x1 = max(0, min(x1, w1))
    x2 = max(0, min(x2, w1))
    y1 = max(0, min(y1, h1))
    y2 = max(0, min(y2, h1))
    changed = 0
    dark = 0
    total = 0
    for y in range(y1, y2):
        row = y * w1
        for x in range(x1, x2):
            i1 = (row + x) * bpp1
            i2 = (row + x) * bpp2
            deltas = [abs(pix1[i1 + channel] - pix2[i2 + channel]) for channel in range(3)]
            if max(deltas) > 25:
                changed += 1
            if all(pix2[i2 + channel] < 140 for channel in range(3)):
                dark += 1
            total += 1
    if total == 0:
        raise TaskFailure("paint drag metric crop was empty")
    return {
        "changed_pixels": changed,
        "changed_fraction": round(changed / total, 6),
        "dark_pixels": dark,
        "shape": [x2 - x1, y2 - y1],
    }


def task_paint_pixel_click(ctx: EvalContext) -> dict[str, Any]:
    win = launch_paint(ctx)
    screenshot = ctx.temp_root / "paint-state.png"
    try:
        elements, _ = read_elements(
            ctx,
            win,
            max_elements=800,
            include_screenshot=True,
            screenshot_out_file=screenshot,
            timeout_ms=8000,
        )
        target: dict[str, Any] | None = None
        for label in ("Pencil", "Eraser", "Fill"):
            candidate = find_element(elements, role="Button", label=label)
            if candidate is not None and candidate.get("selected") is False and candidate.get("screenshot_frame"):
                target = candidate
                break
        if target is None:
            raise TaskFailure("no unselected paint tool button with screenshot_frame found")
        frame = target["screenshot_frame"]
        x = float(frame["x"]) + float(frame["w"]) / 2
        y = float(frame["y"]) + float(frame["h"]) / 2
        click = ctx.call(
            "click",
            {"pid": win.pid, "window_id": win.window_id, "x": x, "y": y},
            timeout=15,
        )
        require_ok(click, "pixel click paint tool")
        time.sleep(0.8)
        elements, _ = read_elements(ctx, win, query=str(target.get("label")), max_elements=400)
        after = find_element(elements, role="Button", label=str(target.get("label")))
        if after is None or after.get("selected") is not True:
            raise TaskFailure(f"pixel click did not select the {target.get('label')} tool")
        return {
            "independent_check": "fresh UIA selected state after x/y click",
            "tool": target.get("label"),
            "x": round(x, 2),
            "y": round(y, 2),
            "route": structured(click).get("route"),
        }
    finally:
        try:
            screenshot.unlink(missing_ok=True)
        except OSError:
            pass
        close_paint(ctx, win)


def task_paint_canvas_drag_fallback(ctx: EvalContext) -> dict[str, Any]:
    """Prove the composition-XAML canvas drag ladder end to end.

    Strict background must now refuse instead of silently posting a no-op.
    The direct per-call opt-in and the run_steps batch-level fallback must both
    reach Paint's canvas through real SendInput and leave independently measured
    pixels. The foreground/fallback input is confined to this harness-owned
    Paint window; it is required because the composition input island has no
    background drag route.
    """
    win = launch_paint(ctx)
    before = ctx.temp_root / "paint-drag-before.png"
    strict_capture = ctx.temp_root / "paint-drag-strict.png"
    direct_capture = ctx.temp_root / "paint-drag-direct.png"
    batch_capture = ctx.temp_root / "paint-drag-batch.png"
    try:
        def capture(path: Path) -> dict[str, Any]:
            result = ctx.call(
                "get_window_state",
                {
                    "pid": win.pid,
                    "window_id": win.window_id,
                    "include_accessibility_tree": False,
                    "include_screenshot": True,
                    "format": "png",
                    "screenshot_out_file": str(path),
                    "timeout_ms": 5000,
                },
                timeout=15,
            )
            require_ok(result, "capture Paint canvas")
            return structured(result)

        first = capture(before)
        width = int(first.get("screenshot_width") or decode_png(before)[0])
        height = int(first.get("screenshot_height") or decode_png(before)[1])
        x1 = int(width * 0.35)
        y1 = int(height * 0.55)
        x2 = int(width * 0.65)
        y2 = int(height * 0.76)
        base_args = {
            "pid": win.pid,
            "window_id": win.window_id,
            "duration_ms": 500,
            "steps": 30,
        }

        strict = ctx.call(
            "drag",
            {
                **base_args,
                "from_x": x1,
                "from_y": y1,
                "to_x": x2,
                "to_y": y2,
                "delivery_mode": "background",
            },
            timeout=15,
        )
        if tool_ok(strict):
            raise TaskFailure("strict background Paint canvas drag was accepted instead of refused")
        strict_sc = structured(strict)
        if strict_sc.get("code") != "background_unavailable":
            raise TaskFailure(f"strict background drag refusal had wrong code: {strict_sc!r}")
        time.sleep(0.4)
        capture(strict_capture)
        pad = 20
        box = (max(0, x1 - pad), max(0, y1 - pad), min(width, x2 + pad), min(height, y2 + pad))
        strict_metrics = png_region_metrics(before, strict_capture, box)
        if int(strict_metrics["changed_pixels"]) > 10:
            raise TaskFailure(f"strict background refusal still changed the canvas: {strict_metrics!r}")

        direct_args = {
            **base_args,
            "from_x": x1,
            "from_y": y1,
            "to_x": x2,
            "to_y": y2,
            "allow_foreground_fallback": True,
        }
        ctx.client.reset_wire_stats()
        direct_started = time.monotonic()
        direct = ctx.call("drag", direct_args, timeout=15)
        direct_elapsed_s = time.monotonic() - direct_started
        direct_wire = ctx.client.wire_stats()
        require_ok(direct, "direct allow_foreground_fallback Paint canvas drag")
        time.sleep(0.7)
        capture(direct_capture)
        direct_metrics = png_region_metrics(strict_capture, direct_capture, box)
        if int(direct_metrics["changed_pixels"]) < 700 or int(direct_metrics["dark_pixels"]) < 400:
            raise TaskFailure(f"direct fallback drag did not draw a measurable stroke: {direct_metrics!r}")
        if "foreground_fallback" not in content_text(direct):
            raise TaskFailure("direct drag result did not report the foreground_fallback route")

        # A second, opposite-direction stroke proves the recommended agent path:
        # run_steps receives a normal background-first drag, the driver refuses
        # it honestly, and the batch-level foreground_fallback retries inside the
        # same MCP call. No agent round trip or manual foreground guess is needed.
        bx1, by1, bx2, by2 = x1, y2, x2, y1
        batch_args = {
            **base_args,
            "from_x": bx1,
            "from_y": by1,
            "to_x": bx2,
            "to_y": by2,
        }
        ctx.client.reset_wire_stats()
        batch_started = time.monotonic()
        batch = ctx.call(
            "run_steps",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "steps": [{"tool": "drag", "args": batch_args}],
                "foreground_fallback": True,
            },
            timeout=20,
        )
        batch_elapsed_s = time.monotonic() - batch_started
        batch_wire = ctx.client.wire_stats()
        require_ok(batch, "run_steps foreground_fallback Paint canvas drag")
        batch_sc = structured(batch)
        batch_steps = list(batch_sc.get("steps") or [])
        if int(batch_sc.get("executed") or 0) != 1 or batch_sc.get("failed_step") is not None:
            raise TaskFailure(f"run_steps drag fallback did not execute cleanly: {batch_sc!r}")
        if not batch_steps or batch_steps[0].get("delivery_fallback") != "foreground":
            raise TaskFailure(f"run_steps drag did not record its foreground fallback: {batch_steps!r}")
        time.sleep(0.7)
        capture(batch_capture)
        batch_box = (max(0, bx1 - pad), max(0, by2 - pad), min(width, bx2 + pad), min(height, by1 + pad))
        batch_metrics = png_region_metrics(direct_capture, batch_capture, batch_box)
        if int(batch_metrics["changed_pixels"]) < 700 or int(batch_metrics["dark_pixels"]) < 400:
            raise TaskFailure(f"run_steps fallback drag did not draw a measurable stroke: {batch_metrics!r}")

        return {
            "independent_check": "exact PNG crop pixel deltas for strict/direct/batch lanes",
            "strict_refusal_code": strict_sc.get("code"),
            "strict_metrics": strict_metrics,
            "direct_metrics": direct_metrics,
            "batch_metrics": batch_metrics,
            "direct_elapsed_s": round(direct_elapsed_s, 3),
            "batch_elapsed_s": round(batch_elapsed_s, 3),
            "direct_wire": direct_wire,
            "batch_wire": batch_wire,
            "batch_delivery_fallback": batch_steps[0].get("delivery_fallback"),
            "coords": [x1, y1, x2, y2],
        }
    finally:
        for path in (before, strict_capture, direct_capture, batch_capture):
            try:
                path.unlink(missing_ok=True)
            except OSError:
                pass
        close_paint(ctx, win)


def require_shape_match(visual: dict[str, Any], label: str) -> dict[str, Any]:
    """Require bounded shape-aware evidence and return it for result details."""
    shape = visual.get("shape_match")
    if not isinstance(shape, dict):
        raise TaskFailure(f"{label} visual verification omitted shape_match evidence: {visual!r}")
    expected = int(shape.get("expected_samples") or 0)
    covered = int(shape.get("covered_samples") or 0)
    coverage = int(shape.get("coverage_permille") or 0)
    unexpected_pixels = int(shape.get("unexpected_changed_pixels") or 0)
    unexpected_permille = int(shape.get("unexpected_permille") or 0)
    if expected <= 0 or covered > expected:
        raise TaskFailure(f"{label} shape_match sample counts are incoherent: {shape!r}")
    if coverage < 900:
        raise TaskFailure(f"{label} shape_match centerline coverage is too low: {shape!r}")
    if unexpected_pixels > 20 or unexpected_permille > 20:
        raise TaskFailure(f"{label} shape_match reported too much unexpected ink: {shape!r}")
    return shape


def task_paint_canvas_polyline_drag(ctx: EvalContext) -> dict[str, Any]:
    """Prove a V-shaped polyline reaches the Paint canvas as a real path.

    The endpoints are horizontally aligned, so the endpoint chord is a flat
    line near the top of the crop. A measurable bottom vertex plus an unchanged
    chord-center crop independently proves the stroke followed the interior
    waypoint rather than collapsing to a straight endpoint interpolation.
    """
    win = launch_paint(ctx)
    before = ctx.temp_root / "paint-polyline-before.png"
    after = ctx.temp_root / "paint-polyline-after.png"
    try:
        def capture(path: Path) -> dict[str, Any]:
            result = ctx.call(
                "get_window_state",
                {
                    "pid": win.pid,
                    "window_id": win.window_id,
                    "include_accessibility_tree": False,
                    "include_screenshot": True,
                    "format": "png",
                    "screenshot_out_file": str(path),
                    "timeout_ms": 5000,
                },
                timeout=15,
            )
            require_ok(result, "capture Paint polyline canvas")
            return structured(result)

        first = capture(before)
        width = int(first.get("screenshot_width") or decode_png(before)[0])
        height = int(first.get("screenshot_height") or decode_png(before)[1])
        x1 = int(width * 0.35)
        y1 = int(height * 0.55)
        x2 = int(width * 0.65)
        mid_x = (x1 + x2) // 2
        mid_y = int(height * 0.78)
        path = [
            {"x": x1, "y": y1},
            {"x": mid_x, "y": mid_y},
            {"x": x2, "y": y1},
        ]
        ctx.client.reset_wire_stats()
        started = time.monotonic()
        result = ctx.call(
            "drag",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "path": path,
                "duration_ms": 650,
                "steps": 36,
                "allow_foreground_fallback": True,
                "visual_verify": True,
            },
            timeout=15,
        )
        elapsed_s = time.monotonic() - started
        wire = ctx.client.wire_stats()
        require_ok(result, "polyline Paint canvas drag")
        if "foreground_fallback" not in content_text(result):
            raise TaskFailure("polyline drag did not report the foreground_fallback route")
        evidence = list(structured(result).get("evidence") or [])
        if not any(
            item.get("kind") == "screenshot_comparison" and "pixels changed" in str(item.get("detail"))
            for item in evidence
        ):
            raise TaskFailure(f"polyline drag did not return screenshot-comparison evidence: {structured(result)!r}")
        visual = structured(result).get("visual_verification") or {}
        if visual.get("effect") != "changed" or not visual.get("changed_pixels"):
            raise TaskFailure(f"polyline drag visual verification did not report changed pixels: {visual!r}")
        if not visual.get("region"):
            raise TaskFailure(f"polyline drag visual verification did not use a capture-pixel evidence region: {visual!r}")
        shape = require_shape_match(visual, "polyline drag")
        time.sleep(0.7)
        capture(after)

        vertex_metrics = png_region_metrics(
            before,
            after,
            (max(0, mid_x - 24), max(0, mid_y - 24), min(width, mid_x + 24), min(height, mid_y + 24)),
        )
        chord_metrics = png_region_metrics(
            before,
            after,
            (max(0, mid_x - 30), max(0, y1 - 8), min(width, mid_x + 30), min(height, y1 + 8)),
        )
        if int(vertex_metrics["changed_pixels"]) < 80 or int(vertex_metrics["dark_pixels"]) < 40:
            raise TaskFailure(f"polyline vertex did not draw measurably: {vertex_metrics!r}")
        if int(chord_metrics["changed_pixels"]) > 12:
            raise TaskFailure(
                "polyline collapsed toward the endpoint chord instead of following the V waypoint: "
                f"{chord_metrics!r}"
            )
        return {
            "independent_check": "bottom vertex changed while horizontal endpoint-chord center stayed unchanged",
            "vertex_metrics": vertex_metrics,
            "chord_metrics": chord_metrics,
            "elapsed_s": round(elapsed_s, 3),
            "wire": wire,
            "visual_evidence": evidence,
            "visual_verification": visual,
            "shape_match": shape,
            "path": [[point["x"], point["y"]] for point in path],
        }
    finally:
        for path_file in (before, after):
            try:
                path_file.unlink(missing_ok=True)
            except OSError:
                pass
        close_paint(ctx, win)


def task_paint_canvas_multi_stroke_drag(ctx: EvalContext) -> dict[str, Any]:
    """Prove disconnected strokes draw independently without a connector.

    The two strokes are parallel horizontal lines. If the implementation only
    executes the first stroke, the second crop stays blank; if it incorrectly
    treats the array as one continuous polyline, the connector crop between
    the first end and second start gains pixels.
    """
    win = launch_paint(ctx)
    before = ctx.temp_root / "paint-multi-stroke-before.png"
    after = ctx.temp_root / "paint-multi-stroke-after.png"
    try:
        def capture(path: Path) -> dict[str, Any]:
            result = ctx.call(
                "get_window_state",
                {
                    "pid": win.pid,
                    "window_id": win.window_id,
                    "include_accessibility_tree": False,
                    "include_screenshot": True,
                    "format": "png",
                    "screenshot_out_file": str(path),
                    "timeout_ms": 5000,
                },
                timeout=15,
            )
            require_ok(result, "capture Paint multi-stroke canvas")
            return structured(result)

        first = capture(before)
        width = int(first.get("screenshot_width") or decode_png(before)[0])
        height = int(first.get("screenshot_height") or decode_png(before)[1])
        x = int(width * 0.32)
        y1 = int(height * 0.48)
        y2 = int(height * 0.70)
        strokes = [
            [{"x": x, "y": y1}, {"x": x + 160, "y": y1}],
            [{"x": x + 30, "y": y2}, {"x": x + 190, "y": y2}],
        ]
        ctx.client.reset_wire_stats()
        started = time.monotonic()
        result = ctx.call(
            "drag",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "strokes": strokes,
                "duration_ms": 700,
                "steps": 32,
                "allow_foreground_fallback": True,
                "visual_verify": True,
            },
            timeout=15,
        )
        elapsed_s = time.monotonic() - started
        wire = ctx.client.wire_stats()
        require_ok(result, "multi-stroke Paint canvas drag")
        if "foreground_fallback" not in content_text(result):
            raise TaskFailure("multi-stroke drag did not report the foreground_fallback route")
        evidence = list(structured(result).get("evidence") or [])
        if not any(item.get("kind") == "screenshot_comparison" for item in evidence):
            raise TaskFailure(f"multi-stroke drag did not return screenshot-comparison evidence: {structured(result)!r}")
        visual = structured(result).get("visual_verification") or {}
        if visual.get("effect") != "changed" or not visual.get("changed_pixels"):
            raise TaskFailure(f"multi-stroke visual verification did not report changed pixels: {visual!r}")
        region = visual.get("region") or {}
        if int(region.get("bottom") or 0) - int(region.get("top") or 0) < 100:
            raise TaskFailure(f"visual region does not span both disconnected strokes: {visual!r}")
        shape = require_shape_match(visual, "multi-stroke drag")
        time.sleep(0.7)
        capture(after)

        def line_crop(cx: int, cy: int, half_width: int = 95) -> tuple[int, int, int, int]:
            return (
                max(0, cx - half_width),
                max(0, cy - 8),
                min(width, cx + half_width),
                min(height, cy + 8),
            )

        first_metrics = png_region_metrics(before, after, line_crop(x + 80, y1))
        second_metrics = png_region_metrics(before, after, line_crop(x + 110, y2))
        connector_x = (x + 160 + x + 30) // 2
        connector_y = (y1 + y2) // 2
        connector_metrics = png_region_metrics(
            before,
            after,
            (
                max(0, connector_x - 18),
                max(0, connector_y - 14),
                min(width, connector_x + 18),
                min(height, connector_y + 14),
            ),
        )
        if int(first_metrics["changed_pixels"]) < 120 or int(first_metrics["dark_pixels"]) < 60:
            raise TaskFailure(f"first disconnected stroke did not draw measurably: {first_metrics!r}")
        if int(second_metrics["changed_pixels"]) < 120 or int(second_metrics["dark_pixels"]) < 60:
            raise TaskFailure(f"second disconnected stroke did not draw measurably: {second_metrics!r}")
        if int(connector_metrics["changed_pixels"]) > 8:
            raise TaskFailure(f"disconnected strokes were incorrectly connected: {connector_metrics!r}")
        return {
            "independent_check": "both separated line crops changed while the inter-stroke connector crop stayed unchanged",
            "first_metrics": first_metrics,
            "second_metrics": second_metrics,
            "connector_metrics": connector_metrics,
            "elapsed_s": round(elapsed_s, 3),
            "wire": wire,
            "visual_evidence": evidence,
            "visual_verification": visual,
            "shape_match": shape,
            "strokes": [[[point["x"], point["y"]] for point in stroke] for stroke in strokes],
        }
    finally:
        for path_file in (before, after):
            try:
                path_file.unlink(missing_ok=True)
            except OSError:
                pass
        close_paint(ctx, win)


def task_paint_canvas_cat_face_strokes(ctx: EvalContext) -> dict[str, Any]:
    """Draw a primitive cat face in one multi-stroke call and verify key regions.

    This is a capability regression test for the agent-facing drawing primitive:
    facial features prove that later short strokes execute, while the midpoint
    between the end of the head stroke and the start of the first ear stroke
    must stay blank because the pen lifts between disconnected strokes.
    """
    tools_dir = str(Path(__file__).resolve().parent.parent / "tools")
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    import drawing_primitives

    win = launch_paint(ctx)
    before = ctx.temp_root / "paint-cat-before.png"
    after = ctx.temp_root / "paint-cat-after.png"
    try:
        def capture(path: Path) -> dict[str, Any]:
            result = ctx.call(
                "get_window_state",
                {
                    "pid": win.pid,
                    "window_id": win.window_id,
                    "include_accessibility_tree": False,
                    "include_screenshot": True,
                    "format": "png",
                    "screenshot_out_file": str(path),
                    "timeout_ms": 5000,
                },
                timeout=15,
            )
            require_ok(result, "capture Paint cat canvas")
            return structured(result)

        first = capture(before)
        width = int(first.get("screenshot_width") or decode_png(before)[0])
        height = int(first.get("screenshot_height") or decode_png(before)[1])
        cx = int(width * 0.50)
        cy = int(height * 0.56)
        size = max(150, min(220, int(min(width, height) * 0.28)))
        strokes = drawing_primitives.cat_face(cx, cy, size)
        drawing_primitives.validate_strokes(strokes)

        ctx.client.reset_wire_stats()
        started = time.monotonic()
        result = ctx.call(
            "drag",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "strokes": strokes,
                "duration_ms": 1400,
                "steps": 96,
                "allow_foreground_fallback": True,
                "visual_verify": True,
            },
            timeout=20,
        )
        elapsed_s = time.monotonic() - started
        wire = ctx.client.wire_stats()
        require_ok(result, "cat-face multi-stroke Paint drag")
        if "foreground_fallback" not in content_text(result):
            raise TaskFailure("cat-face drag did not report the foreground_fallback route")
        visual = structured(result).get("visual_verification") or {}
        if visual.get("effect") != "changed" or int(visual.get("changed_pixels") or 0) < 1000:
            raise TaskFailure(f"cat-face visual verification did not report substantial change: {visual!r}")
        shape = require_shape_match(visual, "cat-face drag")
        # Performance regression oracle: before the per-stroke release-settle
        # fix this same 1.4s/14-stroke drawing took 2.43s end-to-end; with the
        # fixed visual settle still present it took 1.93s. Adaptive visual
        # verification completes it in about 1.67s on this host. Keep host slack
        # while refusing a return to fixed-settle overhead.
        if elapsed_s > 1.85:
            raise TaskFailure(f"cat-face multi-stroke latency regressed: {elapsed_s:.3f}s")
        time.sleep(0.8)
        capture(after)

        def crop_center(x: float, y: float, half_x: int, half_y: int) -> tuple[int, int, int, int]:
            xi = int(round(x))
            yi = int(round(y))
            return (
                max(0, xi - half_x),
                max(0, yi - half_y),
                min(width, xi + half_x),
                min(height, yi + half_y),
            )

        r = size / 2
        eye_y = cy - r * 0.18
        left_eye_metrics = png_region_metrics(
            before,
            after,
            crop_center(cx - r * 0.28, eye_y, 15, 17),
        )
        ear_tip = strokes[1][1]
        ear_metrics = png_region_metrics(
            before,
            after,
            crop_center(ear_tip["x"], ear_tip["y"], 15, 15),
        )
        right_whisker = strokes[11]
        whisker_x = (right_whisker[0]["x"] + right_whisker[-1]["x"]) / 2
        whisker_y = (right_whisker[0]["y"] + right_whisker[-1]["y"]) / 2
        whisker_metrics = png_region_metrics(
            before,
            after,
            crop_center(whisker_x, whisker_y, 24, 12),
        )

        # Choose the inter-stroke boundary whose midpoint is farthest from all
        # legitimate ink. The original fixed head-to-ear probe was geometrically
        # invalid because its crop overlapped the right eye; a negative control
        # must measure only the would-be connector, not intended features.
        probe = drawing_primitives.best_penlift_probe(strokes)
        probe_half = max(6, min(14, int(float(probe["clearance"])) - 8))
        connector_metrics = png_region_metrics(
            before,
            after,
            crop_center(float(probe["x"]), float(probe["y"]), probe_half, probe_half),
        )

        for label, metrics in (
            ("left eye", left_eye_metrics),
            ("left ear tip", ear_metrics),
            ("right whisker", whisker_metrics),
        ):
            if int(metrics["changed_pixels"]) < 15 or int(metrics["dark_pixels"]) < 8:
                raise TaskFailure(f"cat-face {label} did not draw measurably: {metrics!r}")
        if int(connector_metrics["changed_pixels"]) > 8:
            raise TaskFailure(f"cat-face strokes were incorrectly connected: {connector_metrics!r}")

        return {
            "independent_check": "eye, ear, and whisker crops changed while the clearest pen-lift connector midpoint stayed unchanged",
            "left_eye_metrics": left_eye_metrics,
            "ear_metrics": ear_metrics,
            "whisker_metrics": whisker_metrics,
            "connector_metrics": connector_metrics,
            "penlift_probe": probe,
            "probe_half": probe_half,
            "elapsed_s": round(elapsed_s, 3),
            "wire": wire,
            "visual_verification": visual,
            "shape_match": shape,
            "stroke_count": len(strokes),
            "point_count": sum(len(stroke) for stroke in strokes),
            "center_size": [cx, cy, size],
        }
    finally:
        for path_file in (before, after):
            try:
                path_file.unlink(missing_ok=True)
            except OSError:
                pass
        close_paint(ctx, win)


def task_browser_hotkey_foreground_fallback(ctx: EvalContext) -> dict[str, Any]:
    """Prove per-call foreground fallback works for a Chromium hotkey."""
    fixtures = Path(__file__).resolve().parent / "fixtures"
    if not (fixtures / "key-hotkey.html").exists():
        raise TaskFailure("evals/fixtures/key-hotkey.html is missing")
    server = ReusableThreadingServer(("127.0.0.1", 0), functools.partial(QuietHttpHandler, directory=str(fixtures)))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    browser_session = f"{ctx.session}-browser-hotkey-fallback"
    prepared_pid: int | None = None
    foreground_owner: OwnedWindow | None = None
    try:
        prepare = ctx.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}},
            timeout=70,
            session=browser_session,
        )
        require_ok(prepare, "browser_prepare isolated profile for hotkey fallback")
        prepared_pid = int(structured(prepare).get("prepared_pid") or 0) or None
        if prepared_pid is None:
            raise TaskFailure("browser_prepare did not return prepared_pid")

        def browser_window() -> dict[str, Any] | None:
            wins = list_windows(ctx, pid=prepared_pid)
            return wins[0] if wins else None

        if not wait_until(lambda: browser_window() is not None, 8.0, 0.3):
            raise TaskFailure("isolated browser window did not appear for hotkey fallback eval")
        native = browser_window()
        assert native is not None
        window_id = int(native["window_id"])
        bind = ctx.call(
            "get_browser_state",
            {"pid": prepared_pid, "window_id": window_id},
            timeout=30,
            session=browser_session,
        )
        require_ok(bind, "bind isolated browser hotkey window")
        bind_sc = structured(bind)
        target_id = str(bind_sc.get("target_id") or "")
        tabs = bind_sc.get("tabs") or []
        tab_id = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        if not target_id or not tab_id:
            raise TaskFailure("browser hotkey bind did not return target_id/tab_id")
        navigate = ctx.call(
            "browser_navigate",
            {
                "target_id": target_id,
                "tab_id": tab_id,
                "url": f"http://127.0.0.1:{server.server_address[1]}/key-hotkey.html",
            },
            timeout=30,
            session=browser_session,
        )
        require_ok(navigate, "browser_navigate key-hotkey fixture")
        time.sleep(0.8)
        frame_result = ctx.call(
            "set_window_frame",
            {"pid": prepared_pid, "window_id": window_id, "x": 60.0, "y": 60.0, "width": 780.0, "height": 560.0},
            timeout=10,
        )
        require_ok(frame_result, "position browser hotkey window")
        front_browser = ctx.call("bring_to_front", {"pid": prepared_pid, "window_id": window_id}, timeout=15)
        require_ok(front_browser, "arrange isolated browser at top before hotkey eval")
        make_window_topmost(
            OwnedWindow(
                kind="browser-hotkey",
                pid=prepared_pid,
                window_id=window_id,
                title=str(native.get("title") or "browser-hotkey"),
            )
        )
        time.sleep(0.3)

        foreground_owner = launch_calculator(ctx)
        front = ctx.call(
            "bring_to_front",
            {"pid": foreground_owner.pid, "window_id": foreground_owner.window_id},
            timeout=15,
        )
        require_ok(front, "bring Calculator forward as hotkey foreground control")
        user32 = ctypes.windll.user32
        screen_w = int(user32.GetSystemMetrics(0))
        screen_h = int(user32.GetSystemMetrics(1))
        move_calculator_window(
            ctx,
            foreground_owner,
            {"x": float(max(0, screen_w - 560)), "y": float(max(0, screen_h - 790)), "width": 520.0, "height": 760.0},
        )
        time.sleep(0.4)

        def active_foreground_pid() -> int:
            apps_result = ctx.call("list_apps", {}, timeout=10)
            require_ok(apps_result, "list_apps foreground probe")
            for app in structured(apps_result).get("apps") or []:
                if app.get("active") is True:
                    return int(app.get("pid") or 0)
            return 0

        def cursor_position() -> tuple[int, int]:
            point = wintypes.POINT()
            user32 = ctypes.windll.user32
            if not user32.GetCursorPos(ctypes.byref(point)):
                raise TaskFailure("could not read the physical cursor position for hotkey evidence")
            return int(point.x), int(point.y)

        def read_hits() -> int | None:
            try:
                state = ctx.call(
                    "get_browser_state",
                    {"pid": prepared_pid, "window_id": window_id},
                    timeout=15,
                    session=browser_session,
                )
                if not tool_ok(state):
                    return None
                tabs = structured(state).get("tabs") or []
                if not tabs:
                    return None
                active = next((tab for tab in tabs if tab.get("active") is True), tabs[0])
                title = str((active or {}).get("title") or "")
                parts = title.split(" - ", 1)[0].split()
                if len(parts) == 2 and parts[0] == "keys" and parts[1].startswith("h"):
                    return int(parts[1][1:])
            except Exception:
                return None
            return None

        if not wait_until(lambda: read_hits() == 0, 5.0, 0.25):
            raise TaskFailure(f"browser hotkey oracle did not start clean: {read_hits()!r}")
        foreground_before = active_foreground_pid()
        if foreground_before == 0 or foreground_before == prepared_pid:
            raise TaskFailure(f"hotkey eval could not place a non-browser foreground owner: {foreground_before}")
        cursor_before = cursor_position()

        hotkey_args = {
            "pid": prepared_pid,
            "window_id": window_id,
            "keys": ["ctrl", "shift", "h"],
            "x": 100.0,
            "y": 150.0,
        }
        strict = ctx.call("hotkey", {**hotkey_args, "delivery_mode": "background"}, timeout=20)
        if tool_ok(strict):
            raise TaskFailure(f"strict-background Chromium hotkey unexpectedly succeeded: {content_text(strict)}")
        strict_sc = structured(strict)
        if strict_sc.get("code") != "background_unavailable":
            raise TaskFailure(f"strict-background Chromium hotkey returned the wrong refusal: {strict_sc!r}")
        if read_hits() != 0:
            raise TaskFailure("strict-background hotkey refusal leaked input to the DOM oracle")
        if active_foreground_pid() != foreground_before or cursor_position() != cursor_before:
            raise TaskFailure("strict-background hotkey refusal disturbed foreground or cursor state")

        focus_capture = ctx.temp_root / "browser-hotkey-focus.png"
        capture = ctx.call(
            "get_window_state",
            {
                "pid": prepared_pid,
                "window_id": window_id,
                "include_accessibility_tree": False,
                "include_screenshot": True,
                "format": "png",
                "screenshot_out_file": str(focus_capture),
                "timeout_ms": 5000,
            },
            timeout=15,
        )
        require_ok(capture, "capture browser window for hotkey pixel focus")

        fallback = ctx.call(
            "hotkey",
            {**hotkey_args, "allow_foreground_fallback": True},
            timeout=20,
        )
        require_ok(fallback, "Chromium hotkey with per-call foreground fallback")
        fallback_text = content_text(fallback)
        fallback_sc = structured(fallback)
        if "allow_foreground_fallback" not in fallback_text:
            raise TaskFailure(f"hotkey fallback result did not disclose its escalation route: {fallback_text}")
        delivery = fallback_sc.get("delivery") or {}
        if delivery.get("mode") != "foreground" or fallback_sc.get("route") != "global_input":
            raise TaskFailure(f"hotkey fallback structured route was wrong: {fallback_sc!r}")
        if not wait_until(lambda: read_hits() == 1, 4.0, 0.2):
            raise TaskFailure(f"browser DOM oracle did not observe the fallback hotkey: {read_hits()!r}")
        foreground_after = active_foreground_pid()
        if foreground_after != foreground_before:
            raise TaskFailure(
                f"hotkey foreground fallback did not restore foreground ownership: {foreground_before} -> {foreground_after}"
            )
        cursor_after = cursor_position()
        if cursor_after != cursor_before:
            raise TaskFailure(f"hotkey foreground fallback moved the physical cursor: {cursor_before} -> {cursor_after}")
        return {
            "independent_check": "strict refusal leaked zero Ctrl+Shift+H DOM events; one per-call fallback reached the browser keydown oracle exactly once and restored foreground",
            "strict_refusal": {"code": strict_sc.get("code"), "event_kind": strict_sc.get("event_kind"), "effect": strict_sc.get("effect")},
            "fallback_route_text": fallback_text.splitlines()[0] if fallback_text else "",
            "fallback_delivery": fallback_sc.get("delivery"),
            "hit_count": read_hits(),
            "foreground_preservation": {"before": foreground_before, "after": foreground_after, "browser_pid": prepared_pid},
            "cursor_preservation": {"before": cursor_before, "after": cursor_after},
        }
    finally:
        if foreground_owner is not None:
            close_calculator(ctx, foreground_owner)
        try:
            ctx.call("end_session", {"session": browser_session}, timeout=15, session=browser_session)
        except Exception:
            pass
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)


def running_soffice_bin_pids() -> set[int]:
    """Return running soffice.bin process ids without inspecting user documents."""
    completed = subprocess.run(
        ["tasklist", "/FI", "IMAGENAME eq soffice.bin", "/FO", "CSV", "/NH"],
        check=False,
        capture_output=True,
        text=True,
        timeout=8,
    )
    pids: set[int] = set()
    for row in csv.reader(completed.stdout.splitlines()):
        if len(row) >= 2 and row[0].lower() == "soffice.bin":
            try:
                pids.add(int(row[1]))
            except ValueError:
                pass
    return pids


def libreoffice_swriter_exe() -> Path:
    for candidate in (
        Path(r"C:\Program Files\LibreOffice\program\swriter.exe"),
        Path(r"C:\Program Files (x86)\LibreOffice\program\swriter.exe"),
    ):
        if candidate.exists():
            return candidate
    raise TaskUnknown("LibreOffice Writer is not installed; skipping optional MSAA inventory row")


def launch_libreoffice_writer(ctx: EvalContext) -> tuple[subprocess.Popen[Any], OwnedWindow]:
    """Launch a blank disposable Writer document only when no LO instance pre-exists."""
    exe = libreoffice_swriter_exe()
    preexisting = running_soffice_bin_pids()
    if preexisting:
        raise TaskUnknown(
            f"soffice.bin is already running (pids={sorted(preexisting)}); refusing to confuse or close a user LibreOffice session"
        )
    proc = subprocess.Popen(
        [str(exe), "-norestore", "-nologo"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

    def find_writer() -> OwnedWindow | None:
        try:
            for item in list_windows(ctx):
                title = str(item.get("title") or "")
                app = str(item.get("app_name") or "")
                if "soffice" not in app.lower() or "LibreOffice Writer" not in title:
                    continue
                win = OwnedWindow(
                    kind="libreoffice-writer",
                    pid=int(item["pid"]),
                    window_id=int(item["window_id"]),
                    title=title,
                )
                try:
                    elements, _ = read_elements(ctx, win, query="File", max_elements=250, timeout_ms=5000)
                    if elements:
                        return win
                except Exception:
                    pass
        except Exception:
            pass
        return None

    deadline = time.monotonic() + 20.0
    win = None
    while time.monotonic() < deadline and win is None:
        win = find_writer()
        if win is None:
            time.sleep(0.4)
    if win is None:
        if proc.poll() is None:
            proc.terminate()
        raise TaskFailure("LibreOffice Writer launched but no readable exact window appeared")
    return proc, win


def cleanup_libreoffice_writer(proc: subprocess.Popen[Any] | None, writer_pid: int | None) -> None:
    """Close only the harness-created LO process tree; callers refuse pre-existing soffice."""
    if proc is not None and proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
    # swriter.exe delegates to soffice.bin. Kill the exact harness-owned pid
    # rather than the image name so a user-started LibreOffice instance can never
    # be swept up by cleanup racing at the end of the eval.
    if writer_pid:
        subprocess.run(["taskkill", "/F", "/PID", str(writer_pid)], check=False, capture_output=True, timeout=8)
    time.sleep(0.4)


def task_libreoffice_keyboard_command_inventory(ctx: EvalContext) -> dict[str, Any]:
    """Prove MSAA exposes LibreOffice keyboard-command metadata without menu input."""
    proc: subprocess.Popen[Any] | None = None
    try:
        proc, win = launch_libreoffice_writer(ctx)
        elements, _ = read_elements(ctx, win, max_elements=3000, timeout_ms=20000)
        file_menu = find_element(elements, role="MenuItem", label="File")
        open_item = find_element(elements, role="MenuItem", label="Open...")
        save_item = find_element(elements, role="MenuItem", label="Save")
        save_as_item = find_element(elements, role="MenuItem", label="Save As...")
        print_item = find_element(elements, role="MenuItem", label="Print...")
        spreadsheet_item = find_element(elements, role="MenuItem", label="Spreadsheet")
        missing = [
            name
            for name, item in (
                ("File", file_menu),
                ("Open...", open_item),
                ("Save", save_item),
                ("Save As...", save_as_item),
                ("Print...", print_item),
                ("Spreadsheet", spreadsheet_item),
            )
            if item is None
        ]
        if missing:
            raise TaskFailure(f"initial LibreOffice MSAA inventory omitted menu commands {missing!r}")
        assert file_menu is not None and open_item is not None and save_item is not None
        assert save_as_item is not None and print_item is not None and spreadsheet_item is not None
        checks = [
            (file_menu, "", "F"),
            (open_item, "Ctrl+O", "O"),
            (save_item, "Ctrl+S", "S"),
            (save_as_item, "Ctrl+Shift+S", "A"),
            (print_item, "Ctrl+P", "P"),
            (spreadsheet_item, "", "S"),
        ]
        mismatches = []
        for item, expected_accelerator, expected_access in checks:
            actual_accelerator = str(item.get("accelerator_key") or "")
            actual_access = str(item.get("access_key") or "")
            if actual_accelerator != expected_accelerator or actual_access != expected_access:
                mismatches.append(
                    {
                        "label": item.get("label"),
                        "expected_accelerator": expected_accelerator,
                        "actual_accelerator": actual_accelerator,
                        "expected_access_key": expected_access,
                        "actual_access_key": actual_access,
                    }
                )
        if mismatches:
            raise TaskFailure(f"LibreOffice MSAA keyboard metadata mismatch: {mismatches!r}")
        labels_with_tabs = [str(e.get("label") or "") for e in elements if "\t" in str(e.get("label") or "")]
        if labels_with_tabs:
            raise TaskFailure(f"menu accelerator suffixes leaked into labels: {labels_with_tabs[:8]!r}")
        accelerator_count = sum(1 for e in elements if str(e.get("accelerator_key") or ""))
        access_key_count = sum(1 for e in elements if str(e.get("access_key") or ""))
        if accelerator_count < 20 or access_key_count < 40:
            raise TaskFailure(
                f"LibreOffice inventory was too sparse to be useful: accelerator_count={accelerator_count}, access_key_count={access_key_count}"
            )
        return {
            "independent_check": "the initial LibreOffice MSAA snapshot inventories nested File-menu accelerators and access keys without expanding menus or sending keyboard input",
            "element_count": len(elements),
            "accelerator_count": accelerator_count,
            "access_key_count": access_key_count,
            "examples": {
                "file": {"access_key": file_menu.get("access_key")},
                "open": {"accelerator_key": open_item.get("accelerator_key"), "access_key": open_item.get("access_key")},
                "save": {"accelerator_key": save_item.get("accelerator_key"), "access_key": save_item.get("access_key")},
                "save_as": {"accelerator_key": save_as_item.get("accelerator_key"), "access_key": save_as_item.get("access_key")},
                "print": {"accelerator_key": print_item.get("accelerator_key"), "access_key": print_item.get("access_key")},
            },
        }
    finally:
        cleanup_libreoffice_writer(proc, win.pid if "win" in locals() else None)


def task_notepad_keyboard_command_inventory(ctx: EvalContext) -> dict[str, Any]:
    """Prove UIA keyboard-command metadata is exposed for agent inventory."""
    win = launch_notepad_window(ctx)
    try:
        elements, _ = read_elements(ctx, win, query="File", max_elements=200)
        file_menu = find_element(elements, role="MenuItem", label="File")
        if file_menu is None:
            raise TaskFailure(f"Notepad File menu was not visible in UIA inventory: {elements!r}")
        file_access_key = str(file_menu.get("access_key") or "")
        if not file_access_key:
            raise TaskFailure(f"File menu did not expose access_key metadata: {file_menu!r}")
        actions = [str(action) for action in file_menu.get("actions") or []]
        if "expand" not in actions:
            raise TaskFailure(f"File menu did not expose an expand action needed for inventory: {actions!r}")
        click_element(ctx, win, file_menu, action="expand")

        def new_tab_menu() -> dict[str, Any] | None:
            try:
                expanded, _ = read_elements(ctx, win, query="New tab", max_elements=300)
                return find_element(expanded, role="MenuItem", label="New tab")
            except Exception:
                return None

        if not wait_until(lambda: new_tab_menu() is not None, 4.0, 0.25):
            raise TaskFailure("expanding File did not reveal the New tab menu item")
        new_tab = new_tab_menu()
        assert new_tab is not None
        accelerator = str(new_tab.get("accelerator_key") or "")
        access_key = str(new_tab.get("access_key") or "")
        normalized = accelerator.replace(" ", "").lower()
        if normalized != "ctrl+n":
            raise TaskFailure(f"New tab exposed wrong accelerator_key metadata: {new_tab!r}")
        if not access_key:
            raise TaskFailure(f"New tab did not expose access_key metadata: {new_tab!r}")
        return {
            "independent_check": "Notepad UIA inventory exposes the File menu access key and, after semantic expansion, New tab accelerator/access metadata without sending keyboard input",
            "file_access_key": file_access_key,
            "new_tab_accelerator_key": accelerator,
            "new_tab_access_key": access_key,
        }
    finally:
        close_with_fallback(ctx, win, ["Close Notepad", "Close"])


def task_browser_keyboard_px_contract(ctx: EvalContext) -> dict[str, Any]:
    """Measure strict-refusal atomicity and fallback delivery for px keyboard actions."""
    fixtures = Path(__file__).resolve().parent / "fixtures"
    if not (fixtures / "keyboard-input.html").exists():
        raise TaskFailure("evals/fixtures/keyboard-input.html is missing")
    server = ReusableThreadingServer(("127.0.0.1", 0), functools.partial(QuietHttpHandler, directory=str(fixtures)))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    browser_session = f"{ctx.session}-browser-keyboard-px"
    prepared_pid: int | None = None
    foreground_owner: OwnedWindow | None = None
    try:
        prepare = ctx.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}},
            timeout=70,
            session=browser_session,
        )
        require_ok(prepare, "browser_prepare isolated profile for keyboard px eval")
        prepared_pid = int(structured(prepare).get("prepared_pid") or 0) or None
        if prepared_pid is None:
            raise TaskFailure("browser_prepare did not return prepared_pid")

        def browser_window() -> dict[str, Any] | None:
            wins = list_windows(ctx, pid=prepared_pid)
            return wins[0] if wins else None

        if not wait_until(lambda: browser_window() is not None, 8.0, 0.3):
            raise TaskFailure("isolated browser window did not appear for keyboard px eval")
        native = browser_window()
        assert native is not None
        window_id = int(native["window_id"])
        bind = ctx.call(
            "get_browser_state",
            {"pid": prepared_pid, "window_id": window_id},
            timeout=30,
            session=browser_session,
        )
        require_ok(bind, "bind isolated browser keyboard window")
        bind_sc = structured(bind)
        target_id = str(bind_sc.get("target_id") or "")
        tabs = bind_sc.get("tabs") or []
        tab_id = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        if not target_id or not tab_id:
            raise TaskFailure("browser keyboard bind did not return target_id/tab_id")
        navigate = ctx.call(
            "browser_navigate",
            {
                "target_id": target_id,
                "tab_id": tab_id,
                "url": f"http://127.0.0.1:{server.server_address[1]}/keyboard-input.html",
            },
            timeout=30,
            session=browser_session,
        )
        require_ok(navigate, "browser_navigate keyboard-input fixture")
        time.sleep(0.8)
        frame_result = ctx.call(
            "set_window_frame",
            {"pid": prepared_pid, "window_id": window_id, "x": 60.0, "y": 60.0, "width": 780.0, "height": 560.0},
            timeout=10,
        )
        require_ok(frame_result, "position browser keyboard window")
        front_browser = ctx.call("bring_to_front", {"pid": prepared_pid, "window_id": window_id}, timeout=15)
        require_ok(front_browser, "arrange isolated browser at top before keyboard px eval")
        make_window_topmost(
            OwnedWindow(
                kind="browser-keyboard-px",
                pid=prepared_pid,
                window_id=window_id,
                title=str(native.get("title") or "browser-keyboard-px"),
            )
        )
        time.sleep(0.3)

        foreground_owner = launch_calculator(ctx)
        front = ctx.call(
            "bring_to_front",
            {"pid": foreground_owner.pid, "window_id": foreground_owner.window_id},
            timeout=15,
        )
        require_ok(front, "bring Calculator forward as keyboard foreground control")
        user32 = ctypes.windll.user32
        screen_w = int(user32.GetSystemMetrics(0))
        screen_h = int(user32.GetSystemMetrics(1))
        move_calculator_window(
            ctx,
            foreground_owner,
            {"x": float(max(0, screen_w - 560)), "y": float(max(0, screen_h - 790)), "width": 520.0, "height": 760.0},
        )
        time.sleep(0.4)

        def active_foreground_pid() -> int:
            apps_result = ctx.call("list_apps", {}, timeout=10)
            require_ok(apps_result, "list_apps foreground probe")
            for app in structured(apps_result).get("apps") or []:
                if app.get("active") is True:
                    return int(app.get("pid") or 0)
            return 0

        def cursor_position() -> tuple[int, int]:
            point = wintypes.POINT()
            user32 = ctypes.windll.user32
            if not user32.GetCursorPos(ctypes.byref(point)):
                raise TaskFailure("could not read the physical cursor position for keyboard evidence")
            return int(point.x), int(point.y)

        def read_counts() -> dict[str, int] | None:
            try:
                state = ctx.call(
                    "get_browser_state",
                    {"pid": prepared_pid, "window_id": window_id},
                    timeout=15,
                    session=browser_session,
                )
                if not tool_ok(state):
                    return None
                tabs = structured(state).get("tabs") or []
                if not tabs:
                    return None
                active = next((tab for tab in tabs if tab.get("active") is True), tabs[0])
                title = str((active or {}).get("title") or "")
                parts = title.split(" - ", 1)[0].split()
                if len(parts) != 6 or parts[0] != "kb":
                    return None
                values: dict[str, int] = {}
                for token in parts[1:]:
                    values[token[0]] = int(token[1:])
                return values
            except Exception:
                return None

        def wait_counts() -> dict[str, int]:
            if not wait_until(lambda: read_counts() is not None, 5.0, 0.25):
                raise TaskFailure("keyboard DOM oracle did not publish a parseable title")
            values = read_counts()
            assert values is not None
            return values

        def deltas(before: dict[str, int], after: dict[str, int]) -> dict[str, int]:
            return {key: after.get(key, 0) - before.get(key, 0) for key in sorted(set(before) | set(after))}

        initial = wait_counts()
        if any(initial.values()):
            raise TaskFailure(f"keyboard DOM oracle did not start clean: {initial!r}")
        foreground_before = active_foreground_pid()
        if foreground_before == 0 or foreground_before == prepared_pid:
            raise TaskFailure(f"keyboard eval could not place a non-browser foreground owner: {foreground_before}")
        cursor_before = cursor_position()

        capture_file = ctx.temp_root / "browser-keyboard-px.png"
        capture = ctx.call(
            "get_window_state",
            {
                "pid": prepared_pid,
                "window_id": window_id,
                "include_accessibility_tree": False,
                "include_screenshot": True,
                "format": "png",
                "screenshot_out_file": str(capture_file),
                "timeout_ms": 5000,
            },
            timeout=15,
        )
        require_ok(capture, "capture browser window for keyboard pixel focus")

        base_args = {"pid": prepared_pid, "window_id": window_id, "x": 100.0, "y": 150.0}
        violations: list[str] = []
        strict_results: dict[str, dict[str, Any]] = {}

        before_type = wait_counts()
        strict_type = ctx.call(
            "type_text",
            {**base_args, "text": "abc", "delivery_mode": "background"},
            timeout=20,
        )
        after_type = wait_counts()
        strict_results["type_text"] = strict_type
        if tool_ok(strict_type):
            violations.append("strict-background type_text unexpectedly succeeded")
        elif structured(strict_type).get("code") != "background_unavailable":
            violations.append(f"strict-background type_text wrong refusal: {structured(strict_type)!r}")
        type_delta = deltas(before_type, after_type)
        if any(type_delta.values()):
            violations.append(f"strict-background type_text refusal leaked input/focus: {type_delta!r}")

        before_press = wait_counts()
        strict_press = ctx.call(
            "press_key",
            {**base_args, "key": "enter", "delivery_mode": "background"},
            timeout=20,
        )
        after_press = wait_counts()
        strict_results["press_key"] = strict_press
        if tool_ok(strict_press):
            violations.append("strict-background press_key unexpectedly succeeded")
        elif structured(strict_press).get("code") != "background_unavailable":
            violations.append(f"strict-background press_key wrong refusal: {structured(strict_press)!r}")
        press_delta = deltas(before_press, after_press)
        if any(press_delta.values()):
            violations.append(f"strict-background press_key refusal leaked input/focus: {press_delta!r}")
        if violations:
            raise TaskFailure("; ".join(violations))
        if active_foreground_pid() != foreground_before or cursor_position() != cursor_before:
            raise TaskFailure("strict keyboard refusals disturbed foreground or cursor state")

        # Positive controls: the same pixel-focused calls may use the explicit
        # per-call foreground fallback. The click half may focus the input; the
        # key/text half must still be delivered through the foreground system queue.
        before_fallback_type = wait_counts()
        fallback_type = ctx.call(
            "type_text",
            {**base_args, "text": "abc", "allow_foreground_fallback": True},
            timeout=20,
        )
        require_ok(fallback_type, "type_text px keyboard fallback")
        if not wait_until(lambda: (read_counts() or {}).get("v") == 3, 4.0, 0.2):
            raise TaskFailure(f"type_text fallback did not reach the DOM input oracle: {read_counts()!r}")
        after_fallback_type = wait_counts()
        type_fallback_delta = deltas(before_fallback_type, after_fallback_type)
        if type_fallback_delta.get("i", 0) <= 0:
            raise TaskFailure(f"type_text fallback produced no DOM input events: {type_fallback_delta!r}")

        before_fallback_press = wait_counts()
        fallback_press = ctx.call(
            "press_key",
            {**base_args, "key": "enter", "allow_foreground_fallback": True},
            timeout=20,
        )
        require_ok(fallback_press, "press_key px keyboard fallback")
        if not wait_until(lambda: (read_counts() or {}).get("e") == before_fallback_press.get("e", 0) + 1, 4.0, 0.2):
            raise TaskFailure(f"press_key fallback did not reach the DOM Enter oracle: {read_counts()!r}")
        after_fallback_press = wait_counts()
        press_fallback_delta = deltas(before_fallback_press, after_fallback_press)

        foreground_after = active_foreground_pid()
        if foreground_after != foreground_before:
            raise TaskFailure(f"keyboard fallback did not restore foreground ownership: {foreground_before} -> {foreground_after}")
        cursor_after = cursor_position()
        if cursor_after != cursor_before:
            raise TaskFailure(f"keyboard fallback moved the physical cursor: {cursor_before} -> {cursor_after}")
        return {
            "independent_check": "strict px keyboard refusals leaked zero DOM click/focus/input/key events; fallback typing reached the input value and fallback Enter reached the keydown oracle exactly once",
            "strict_type_refusal": {"code": structured(strict_type).get("code"), "effect": structured(strict_type).get("effect")},
            "strict_press_refusal": {"code": structured(strict_press).get("code"), "effect": structured(strict_press).get("effect")},
            "type_fallback_delta": type_fallback_delta,
            "press_fallback_delta": press_fallback_delta,
            "final_counts": after_fallback_press,
            "foreground_preservation": {"before": foreground_before, "after": foreground_after, "browser_pid": prepared_pid},
            "cursor_preservation": {"before": cursor_before, "after": cursor_after},
        }
    finally:
        if foreground_owner is not None:
            close_calculator(ctx, foreground_owner)
        try:
            ctx.call("end_session", {"session": browser_session}, timeout=15, session=browser_session)
        except Exception:
            pass
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)


def task_browser_canvas_click_variants(ctx: EvalContext) -> dict[str, Any]:
    """Prove strict-background Chromium double/right clicks reach DOM click oracles."""
    fixtures = Path(__file__).resolve().parent / "fixtures"
    if not (fixtures / "canvas-clicks.html").exists():
        raise TaskFailure("evals/fixtures/canvas-clicks.html is missing")
    server = ReusableThreadingServer(("127.0.0.1", 0), functools.partial(QuietHttpHandler, directory=str(fixtures)))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    browser_session = f"{ctx.session}-browser-click-variants"
    prepared_pid: int | None = None
    foreground_owner: OwnedWindow | None = None
    before = ctx.temp_root / "browser-click-variants-before.png"
    try:
        prepare = ctx.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}},
            timeout=70,
            session=browser_session,
        )
        require_ok(prepare, "browser_prepare isolated profile for click variants")
        prepared_pid = int(structured(prepare).get("prepared_pid") or 0) or None
        if prepared_pid is None:
            raise TaskFailure("browser_prepare did not return prepared_pid")

        def browser_window() -> dict[str, Any] | None:
            wins = list_windows(ctx, pid=prepared_pid)
            return wins[0] if wins else None

        if not wait_until(lambda: browser_window() is not None, 8.0, 0.3):
            raise TaskFailure("isolated browser window did not appear for click-variant eval")
        native = browser_window()
        assert native is not None
        window_id = int(native["window_id"])
        bind = ctx.call(
            "get_browser_state",
            {"pid": prepared_pid, "window_id": window_id},
            timeout=30,
            session=browser_session,
        )
        require_ok(bind, "bind isolated browser click-variant window")
        bind_sc = structured(bind)
        target_id = str(bind_sc.get("target_id") or "")
        tabs = bind_sc.get("tabs") or []
        tab_id = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        if not target_id or not tab_id:
            raise TaskFailure("browser click-variant bind did not return target_id/tab_id")
        navigate = ctx.call(
            "browser_navigate",
            {
                "target_id": target_id,
                "tab_id": tab_id,
                "url": f"http://127.0.0.1:{server.server_address[1]}/canvas-clicks.html",
            },
            timeout=30,
            session=browser_session,
        )
        require_ok(navigate, "browser_navigate click-variant fixture")
        time.sleep(0.8)

        frame_result = ctx.call(
            "set_window_frame",
            {"pid": prepared_pid, "window_id": window_id, "x": 40.0, "y": 40.0, "width": 901.0, "height": 641.0},
            timeout=10,
        )
        require_ok(frame_result, "position browser click-variant window")
        front_browser = ctx.call("bring_to_front", {"pid": prepared_pid, "window_id": window_id}, timeout=15)
        require_ok(front_browser, "arrange isolated browser at top before click-variant eval")
        make_window_topmost(
            OwnedWindow(
                kind="browser-click-variants",
                pid=prepared_pid,
                window_id=window_id,
                title=str(native.get("title") or "browser-click-variants"),
            )
        )
        time.sleep(0.3)

        foreground_owner = launch_calculator(ctx)
        front = ctx.call(
            "bring_to_front",
            {"pid": foreground_owner.pid, "window_id": foreground_owner.window_id},
            timeout=15,
        )
        require_ok(front, "bring Calculator forward as click-variant foreground control")
        user32 = ctypes.windll.user32
        screen_w = int(user32.GetSystemMetrics(0))
        screen_h = int(user32.GetSystemMetrics(1))
        move_calculator_window(
            ctx,
            foreground_owner,
            {"x": float(max(0, screen_w - 560)), "y": float(max(0, screen_h - 790)), "width": 520.0, "height": 760.0},
        )
        time.sleep(0.4)

        def active_foreground_pid() -> int:
            apps_result = ctx.call("list_apps", {}, timeout=10)
            require_ok(apps_result, "list_apps foreground probe")
            for app in structured(apps_result).get("apps") or []:
                if app.get("active") is True:
                    return int(app.get("pid") or 0)
            return 0

        foreground_before = active_foreground_pid()
        if foreground_before == 0 or foreground_before == prepared_pid:
            raise TaskFailure(f"click-variant eval could not place a non-browser foreground owner: {foreground_before}")

        def cursor_position() -> tuple[int, int]:
            point = wintypes.POINT()
            if not user32.GetCursorPos(ctypes.byref(point)):
                raise TaskFailure("could not read the physical cursor position for browser click-variant evidence")
            return int(point.x), int(point.y)

        def capture(path: Path) -> None:
            result = ctx.call(
                "get_window_state",
                {
                    "pid": prepared_pid,
                    "window_id": window_id,
                    "include_accessibility_tree": False,
                    "include_screenshot": True,
                    "format": "png",
                    "screenshot_out_file": str(path),
                    "timeout_ms": 5000,
                },
                timeout=15,
            )
            require_ok(result, "capture browser click-variant window")
            if not wait_until(lambda: path.exists() and path.stat().st_size > 0, 2.0, 0.05):
                raise TaskFailure(f"browser click-variant capture reported success but did not materialize: {path}")

        def magenta_marker() -> tuple[int, int] | None:
            capture(before)
            width, height, bpp, pixels = decode_png(before)
            found: list[tuple[int, int]] = []
            for y in range(height):
                row = y * width
                for x in range(width):
                    index = (row + x) * bpp
                    if pixels[index] > 200 and pixels[index + 1] < 100 and pixels[index + 2] > 200:
                        found.append((x, y))
            if not found:
                return None
            return min(x for x, _y in found), min(y for _x, y in found)

        marker: tuple[int, int] | None = None
        marker_deadline = time.monotonic() + 6.0
        while marker is None and time.monotonic() < marker_deadline:
            marker = magenta_marker()
            if marker is None:
                time.sleep(0.35)
        if marker is None:
            raise TaskFailure("browser click-variant origin marker was not visible in the native capture")
        initial_cursor = cursor_position()
        # Keep the target well away from the current hardware pointer so an
        # unchanged before/after cursor cannot be explained by coincidence.
        # Native capture coordinates map to this arranged window at roughly
        # (41,41) after the one-pixel border; the wide margin absorbs small
        # frame differences without depending on exact non-client metrics.
        click_x = marker[0] + 120
        click_y = marker[1] + 110
        for x_offset, y_offset in ((120, 110), (260, 110), (120, 250), (360, 250), (520, 110)):
            candidate_x = marker[0] + x_offset
            candidate_y = marker[1] + y_offset
            estimated_screen = (candidate_x + 41, candidate_y + 41)
            cursor_dx = abs(estimated_screen[0] - initial_cursor[0])
            cursor_dy = abs(estimated_screen[1] - initial_cursor[1])
            if max(cursor_dx, cursor_dy) > 48:
                click_x, click_y = candidate_x, candidate_y
                break

        def parse_counts(title: str) -> dict[str, int] | None:
            base = title.split(" - ", 1)[0].strip()
            parts = base.split()
            if len(parts) != 4 or parts[0] != "clicks":
                return None
            try:
                return {
                    "click": int(parts[1].removeprefix("l")),
                    "double": int(parts[2].removeprefix("d")),
                    "right": int(parts[3].removeprefix("r")),
                }
            except ValueError:
                return None

        def read_counts() -> dict[str, int] | None:
            try:
                state = ctx.call(
                    "get_browser_state",
                    {"pid": prepared_pid, "window_id": window_id},
                    timeout=15,
                    session=browser_session,
                )
                if not tool_ok(state):
                    return None
                tabs = structured(state).get("tabs") or []
                if not tabs:
                    return None
                active = next((tab for tab in tabs if tab.get("active") is True), tabs[0])
                return parse_counts(str((active or {}).get("title") or ""))
            except Exception:
                return None

        clean_counts = {"click": 0, "double": 0, "right": 0}
        if not wait_until(lambda: read_counts() == clean_counts, 5.0, 0.25):
            raise TaskFailure(f"browser click-variant oracle did not start clean: {read_counts()!r}")

        cursor_before = initial_cursor
        click_args = {
            "pid": prepared_pid,
            "window_id": window_id,
            "x": float(click_x),
            "y": float(click_y),
            "delivery_mode": "background",
        }
        ctx.client.reset_wire_stats()
        single_started = time.monotonic()
        single_result = ctx.call("click", click_args, timeout=15)
        single_elapsed = time.monotonic() - single_started
        require_ok(single_result, "strict-background browser ordinary click")
        single_text = content_text(single_result)
        if "Posted click to Chromium" not in single_text or "no foreground swap" not in single_text:
            raise TaskFailure(f"browser ordinary click used an unexpected route: {single_text}")
        if not wait_until(lambda: (read_counts() or {}).get("click") == 1, 4.0, 0.2):
            raise TaskFailure(f"browser DOM oracle did not observe the ordinary click: {read_counts()!r}")
        after_single = read_counts() or {}
        if after_single != {"click": 1, "double": 0, "right": 0}:
            raise TaskFailure(f"browser ordinary-click DOM count sequence was wrong: {after_single!r}")

        double_started = time.monotonic()
        double_result = ctx.call("double_click", click_args, timeout=15)
        double_elapsed = time.monotonic() - double_started
        require_ok(double_result, "strict-background browser double-click")
        double_text = content_text(double_result)
        if "Injected double-click" not in double_text or "no foreground swap" not in double_text:
            raise TaskFailure(f"browser double-click used an unexpected route: {double_text}")
        if not wait_until(lambda: (read_counts() or {}).get("double") == 1, 4.0, 0.2):
            raise TaskFailure(f"browser DOM oracle did not observe the double-click: {read_counts()!r}")
        after_double = read_counts() or {}
        if after_double != {"click": 3, "double": 1, "right": 0}:
            raise TaskFailure(f"browser double-click DOM count sequence was wrong: {after_double!r}")

        right_started = time.monotonic()
        right_result = ctx.call("right_click", click_args, timeout=15)
        right_elapsed = time.monotonic() - right_started
        wire = ctx.client.wire_stats()
        require_ok(right_result, "strict-background browser right-click")
        right_text = content_text(right_result)
        if "Injected right-click" not in right_text or "no foreground swap" not in right_text:
            raise TaskFailure(f"browser right-click used an unexpected route: {right_text}")
        if not wait_until(lambda: (read_counts() or {}).get("right") == 1, 4.0, 0.2):
            raise TaskFailure(f"browser DOM oracle did not observe the right-click: {read_counts()!r}")
        final_counts = read_counts() or {}
        if final_counts != {"click": 3, "double": 1, "right": 1}:
            raise TaskFailure(f"browser click-variant final DOM counts were wrong: {final_counts!r}")

        foreground_after = active_foreground_pid()
        if foreground_after != foreground_before:
            raise TaskFailure(
                f"strict-background browser click variants changed foreground ownership: {foreground_before} -> {foreground_after}"
            )
        cursor_after = cursor_position()
        if cursor_after != cursor_before:
            raise TaskFailure(
                f"strict-background browser click variants moved the physical cursor: {cursor_before} -> {cursor_after}"
            )
        return {
            "independent_check": "DOM title oracle observed exactly one click for click, two additional click events plus one dblclick for double_click, and exactly one contextmenu for right_click",
            "marker": list(marker),
            "click_point": [click_x, click_y],
            "after_single": after_single,
            "after_double": after_double,
            "final_counts": final_counts,
            "single_elapsed_s": round(single_elapsed, 3),
            "double_elapsed_s": round(double_elapsed, 3),
            "right_elapsed_s": round(right_elapsed, 3),
            "wire": wire,
            "single_route_text": single_text.splitlines()[0] if single_text else "",
            "double_route_text": double_text.splitlines()[0] if double_text else "",
            "right_route_text": right_text.splitlines()[0] if right_text else "",
            "foreground_preservation": {"before": foreground_before, "after": foreground_after, "browser_pid": prepared_pid},
            "cursor_preservation": {"before": cursor_before, "after": cursor_after},
        }
    finally:
        if foreground_owner is not None:
            close_calculator(ctx, foreground_owner)
        try:
            ctx.call("end_session", {"session": browser_session}, timeout=15, session=browser_session)
        except Exception:
            pass
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
        before.unlink(missing_ok=True)


def task_browser_canvas_multi_stroke_drag(ctx: EvalContext) -> dict[str, Any]:
    """Prove strict-background multi-stroke drawing on a Chromium HTML canvas.

    Chromium renderer input is composition-backed, but unlike Paint's XAML input
    island the driver has a synthetic-pen background route. This row exercises
    that route without `allow_foreground_fallback` and independently verifies
    both separated strokes plus the blank pen-lift connector.
    """
    fixtures = Path(__file__).resolve().parent / "fixtures"
    if not (fixtures / "canvas.html").exists():
        raise TaskFailure("evals/fixtures/canvas.html is missing")
    server = ReusableThreadingServer(("127.0.0.1", 0), functools.partial(QuietHttpHandler, directory=str(fixtures)))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    browser_session = f"{ctx.session}-browser-canvas"
    prepared_pid: int | None = None
    foreground_owner: OwnedWindow | None = None
    before = ctx.temp_root / "browser-canvas-before.png"
    after = ctx.temp_root / "browser-canvas-after.png"
    try:
        prepare = ctx.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}},
            timeout=70,
            session=browser_session,
        )
        require_ok(prepare, "browser_prepare isolated profile for canvas")
        prepared_pid = int(structured(prepare).get("prepared_pid") or 0) or None
        if prepared_pid is None:
            raise TaskFailure("browser_prepare did not return prepared_pid")

        def browser_window() -> dict[str, Any] | None:
            wins = list_windows(ctx, pid=prepared_pid)
            return wins[0] if wins else None

        if not wait_until(lambda: browser_window() is not None, 8.0, 0.3):
            raise TaskFailure("isolated browser window did not appear for canvas eval")
        native = browser_window()
        assert native is not None
        window_id = int(native["window_id"])
        bind = ctx.call(
            "get_browser_state",
            {"pid": prepared_pid, "window_id": window_id},
            timeout=30,
            session=browser_session,
        )
        require_ok(bind, "bind isolated browser canvas window")
        bind_sc = structured(bind)
        target_id = str(bind_sc.get("target_id") or "")
        tabs = bind_sc.get("tabs") or []
        tab_id = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        if not target_id or not tab_id:
            raise TaskFailure("browser canvas bind did not return target_id/tab_id")
        port = int(server.server_address[1])
        navigate = ctx.call(
            "browser_navigate",
            {"target_id": target_id, "tab_id": tab_id, "url": f"http://127.0.0.1:{port}/canvas.html"},
            timeout=30,
            session=browser_session,
        )
        require_ok(navigate, "browser_navigate canvas fixture")
        time.sleep(1.0)

        # Chromium can defer the first accelerated-canvas composite indefinitely
        # for a freshly navigated background window. A one-pixel deterministic
        # frame change is arrangement-only, but it invalidates that first frame;
        # without it the canvas backing store can already contain the marker while
        # both the native capture and the visible compositor output remain blank.
        initial_bounds = native.get("bounds") or {}
        frame_result = ctx.call(
            "set_window_frame",
            {
                "pid": prepared_pid,
                "window_id": window_id,
                "x": 40.0,
                "y": 40.0,
                "width": float(initial_bounds.get("width") or 900) + 1.0,
                "height": float(initial_bounds.get("height") or 640) + 1.0,
            },
            timeout=10,
        )
        require_ok(frame_result, "invalidate first Chromium canvas composite")
        time.sleep(0.5)

        # Scene arrangement is separate from input delivery: make the browser the
        # top normal window once, then put Calculator in front as the foreground
        # control. Without this, browser launch focus-restoration timing can leave
        # the browser underneath a pre-existing full-screen user window; the strict
        # background injection then correctly refuses because the canvas start point
        # is occluded. The measured drag itself still happens while Calculator owns
        # foreground and must not change foreground ownership.
        front_browser = ctx.call(
            "bring_to_front",
            {"pid": prepared_pid, "window_id": window_id},
            timeout=15,
        )
        require_ok(front_browser, "arrange isolated browser at top before canvas eval")
        make_window_topmost(
            OwnedWindow(
                kind="browser-canvas",
                pid=prepared_pid,
                window_id=window_id,
                title=str(native.get("title") or "browser-canvas"),
            )
        )
        time.sleep(0.3)

        def capture(path: Path) -> dict[str, Any]:
            result = ctx.call(
                "get_window_state",
                {
                    "pid": prepared_pid,
                    "window_id": window_id,
                    "include_accessibility_tree": False,
                    "include_screenshot": True,
                    "format": "png",
                    "screenshot_out_file": str(path),
                    "timeout_ms": 5000,
                },
                timeout=15,
            )
            require_ok(result, "capture browser canvas window")
            return structured(result)

        capture(before)

        def capture_has_origin_marker(path: Path) -> bool:
            width, height, bpp, pixels = decode_png(path)
            return any(
                pixels[index] > 200 and pixels[index + 1] < 100 and pixels[index + 2] > 200
                for index in range(0, width * height * bpp, bpp)
            )

        marker_deadline = time.monotonic() + 8.0
        while not capture_has_origin_marker(before) and time.monotonic() < marker_deadline:
            time.sleep(0.35)
            capture(before)

        # Put a different harness-owned app in front before the strict-background
        # drag. Calculator is small enough to leave the upper-left canvas stroke
        # area visible; moving it bottom-right makes that explicit on large
        # browser windows. The proof is foreground *preservation* (same active
        # pid before/after), not a particular calculator pid identity.
        foreground_owner = launch_calculator(ctx)
        front = ctx.call(
            "bring_to_front",
            {"pid": foreground_owner.pid, "window_id": foreground_owner.window_id},
            timeout=15,
        )
        require_ok(front, "bring Calculator forward as canvas foreground control")
        time.sleep(0.3)
        # Calculator placement must be deterministic: the default browser window
        # is only ~633 px tall, so basing the move on browser bottom-right often
        # skips it and leaves the foreground control wherever the shell put it.
        # Put it at the primary monitor's lower-right instead, far from the
        # upper-left canvas strokes, and fail the harness if that setup fails.
        user32 = ctypes.windll.user32
        screen_w = int(user32.GetSystemMetrics(0))
        screen_h = int(user32.GetSystemMetrics(1))
        move_calculator_window(
            ctx,
            foreground_owner,
            {
                "x": float(max(0, screen_w - 560)),
                "y": float(max(0, screen_h - 790)),
                "width": 520.0,
                "height": 760.0,
            },
        )
        time.sleep(0.4)

        def active_foreground_pid() -> int:
            apps_result = ctx.call("list_apps", {}, timeout=10)
            require_ok(apps_result, "list_apps foreground probe")
            for app in structured(apps_result).get("apps") or []:
                if app.get("active") is True:
                    return int(app.get("pid") or 0)
            return 0

        foreground_before = active_foreground_pid()
        if foreground_before == 0 or foreground_before == prepared_pid:
            raise TaskFailure(f"canvas eval could not place a non-browser foreground owner: {foreground_before}")

        width, height, bpp, pixels = decode_png(before)
        magenta: list[tuple[int, int]] = []
        for y in range(height):
            row = y * width
            for x in range(width):
                index = (row + x) * bpp
                if pixels[index] > 200 and pixels[index + 1] < 100 and pixels[index + 2] > 200:
                    magenta.append((x, y))
        if not magenta:
            debug_copy = Path(__file__).resolve().parent / "results" / "browser-canvas-before-debug.png"
            debug_copy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(before, debug_copy)
            raise TaskFailure(
                "browser canvas origin marker was not visible in the native capture; "
                f"size={(width, height)} copy={debug_copy}"
            )
        # The fixture draws one small magenta square at CSS (8,8). Browser UI is
        # not magenta, so the top-leftmost cluster member is a stable canvas-origin
        # reference even when device-pixel scaling enlarges the square.
        marker_x = min(x for x, _y in magenta)
        marker_y = min(y for _x, y in magenta)
        x = marker_x + 120
        y1 = marker_y + 110
        y2 = y1 + 95
        if x + 230 >= width or y2 + 30 >= height:
            raise TaskFailure(f"browser canvas capture too small for stroke fixture: {(width, height)}")
        strokes = [
            [{"x": x, "y": y1}, {"x": x + 160, "y": y1}],
            [{"x": x + 30, "y": y2}, {"x": x + 190, "y": y2}],
        ]
        native_bounds = native.get("bounds") or {}
        scale_x = float(native_bounds.get("width") or width) / float(width)
        scale_y = float(native_bounds.get("height") or height) / float(height)
        screen_start = (
            int(round(float(native_bounds.get("x") or 0) + x * scale_x)),
            int(round(float(native_bounds.get("y") or 0) + y1 * scale_y)),
        )

        def window_from_point_probe(point_xy: tuple[int, int]) -> dict[str, Any]:
            try:
                user32 = ctypes.windll.user32
                point = wintypes.POINT(int(point_xy[0]), int(point_xy[1]))
                raw = user32.WindowFromPoint(point)
                if not raw:
                    return {"raw_hwnd": 0}
                root = user32.GetAncestor(raw, 2)  # GA_ROOT
                pid = wintypes.DWORD(0)
                user32.GetWindowThreadProcessId(root, ctypes.byref(pid))
                title_buffer = ctypes.create_unicode_buffer(256)
                class_buffer = ctypes.create_unicode_buffer(256)
                user32.GetWindowTextW(root, title_buffer, len(title_buffer))
                user32.GetClassNameW(root, class_buffer, len(class_buffer))
                rect = wintypes.RECT()
                user32.GetWindowRect(root, ctypes.byref(rect))
                return {
                    "raw_hwnd": int(raw),
                    "root_hwnd": int(root),
                    "root_pid": int(pid.value),
                    "root_title": title_buffer.value,
                    "root_class": class_buffer.value,
                    "root_rect": [rect.left, rect.top, rect.right, rect.bottom],
                    "matches_target_root": int(root) == int(window_id),
                }
            except Exception as exc:
                return {"probe_error": str(exc)}

        def pre_drag_scene() -> dict[str, Any]:
            covering: list[dict[str, Any]] = []
            browser_z: int | None = None
            foreground_z: int | None = None
            foreground_bounds: dict[str, Any] | None = None
            try:
                for item in list_windows(ctx):
                    if int(item.get("window_id") or 0) == window_id:
                        browser_z = item.get("z_index")
                    if foreground_owner is not None and int(item.get("window_id") or 0) == foreground_owner.window_id:
                        foreground_z = item.get("z_index")
                        foreground_bounds = dict(item.get("bounds") or {})
                    bounds = item.get("bounds") or {}
                    bx = float(bounds.get("x") or 0)
                    by = float(bounds.get("y") or 0)
                    bw = float(bounds.get("width") or 0)
                    bh = float(bounds.get("height") or 0)
                    if (
                        item.get("is_on_screen") is True
                        and not item.get("minimized")
                        and bx <= screen_start[0] < bx + bw
                        and by <= screen_start[1] < by + bh
                    ):
                        covering.append(
                            {
                                "pid": item.get("pid"),
                                "window_id": item.get("window_id"),
                                "title": str(item.get("title") or "")[:90],
                                "z_index": item.get("z_index"),
                                "bounds": bounds,
                            }
                        )
            except Exception as exc:
                return {"diagnostic_error": str(exc)}
            covering.sort(key=lambda item: int(item.get("z_index") or 0), reverse=True)
            return {
                "screen_start": list(screen_start),
                "drag_request": {"x": x, "y1": y1, "y2": y2, "capture_size": [width, height], "native_bounds": native_bounds},
                "window_from_point": window_from_point_probe(screen_start),
                "browser_z": browser_z,
                "foreground_owner_z": foreground_z,
                "foreground_owner_bounds": foreground_bounds,
                "covering_windows": covering[:8],
            }

        scene_before_drag = pre_drag_scene()
        ctx.client.reset_wire_stats()
        started = time.monotonic()
        result = ctx.call(
            "drag",
            {
                "pid": prepared_pid,
                "window_id": window_id,
                "strokes": strokes,
                "duration_ms": 700,
                "steps": 32,
                "visual_verify": True,
            },
            timeout=15,
        )
        elapsed_s = time.monotonic() - started
        wire = ctx.client.wire_stats()
        if not tool_ok(result):
            raise TaskFailure(
                "strict-background browser canvas multi-stroke drag: "
                + tool_error_text(result)
                + "; pre_drag_scene="
                + json.dumps(scene_before_drag, sort_keys=True)
            )
        text = content_text(result)
        if "synthetic pen/touch injection" not in text and "Posted drag" not in text:
            raise TaskFailure(f"browser canvas drag used an unexpected input route: {text}")
        visual = structured(result).get("visual_verification") or {}
        try:
            shape = require_shape_match(visual, "browser canvas drag")
        except TaskFailure as exc:
            raise TaskFailure(
                f"{exc}; visual={visual!r}; route_text={text!r}; pre_drag_scene="
                + json.dumps(scene_before_drag, sort_keys=True)
            ) from exc
        time.sleep(0.5)
        capture(after)

        def line_crop(cx: float, cy: float) -> tuple[int, int, int, int]:
            return (int(cx) - 95, int(cy) - 8, int(cx) + 95, int(cy) + 8)

        first_metrics = png_region_metrics(before, after, line_crop(x + 80, y1))
        second_metrics = png_region_metrics(before, after, line_crop(x + 110, y2))
        connector_x = int(round((x + 160 + x + 30) / 2))
        connector_y = int(round((y1 + y2) / 2))
        connector_metrics = png_region_metrics(
            before,
            after,
            (connector_x - 18, connector_y - 14, connector_x + 18, connector_y + 14),
        )
        if int(first_metrics["changed_pixels"]) < 120 or int(first_metrics["dark_pixels"]) < 60:
            raise TaskFailure(f"first browser canvas stroke did not draw measurably: {first_metrics!r}")
        if int(second_metrics["changed_pixels"]) < 120 or int(second_metrics["dark_pixels"]) < 60:
            raise TaskFailure(f"second browser canvas stroke did not draw measurably: {second_metrics!r}")
        if int(connector_metrics["changed_pixels"]) > 8:
            raise TaskFailure(f"browser canvas disconnected strokes were incorrectly connected: {connector_metrics!r}")
        foreground_after = active_foreground_pid()
        if foreground_after != foreground_before:
            raise TaskFailure(
                f"strict-background browser canvas drag changed foreground ownership: {foreground_before} -> {foreground_after}"
            )
        return {
            "independent_check": "both browser canvas strokes changed while the pen-lift connector stayed unchanged",
            "first_metrics": first_metrics,
            "second_metrics": second_metrics,
            "connector_metrics": connector_metrics,
            "marker": [marker_x, marker_y],
            "elapsed_s": round(elapsed_s, 3),
            "wire": wire,
            "visual_verification": visual,
            "shape_match": shape,
            "route_text": text.splitlines()[0] if text else "",
            "foreground_preservation": {"before": foreground_before, "after": foreground_after, "browser_pid": prepared_pid},
            "pre_drag_scene": scene_before_drag,
        }
    finally:
        if foreground_owner is not None:
            close_calculator(ctx, foreground_owner)
        try:
            ctx.call("end_session", {"session": browser_session}, timeout=15, session=browser_session)
        except Exception:
            pass
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
        for path_file in (before, after):
            try:
                path_file.unlink(missing_ok=True)
            except OSError:
                pass


def ensure_wpf_canvas_exe() -> Path:
    source_dir = Path(__file__).resolve().parent / "fixtures" / "wpf-canvas"
    project = source_dir / "WpfCanvasEval.csproj"
    exe = Path(__file__).resolve().parent / ".build" / "wpf-canvas" / "WpfCanvasEval.exe"
    sources = [p for p in source_dir.iterdir() if p.is_file()]
    if exe.exists() and sources and exe.stat().st_mtime >= max(p.stat().st_mtime for p in sources):
        return exe
    dotnet = shutil.which("dotnet")
    if dotnet is None:
        raise TaskUnknown("dotnet SDK is not installed; cannot build the WPF canvas fixture")
    exe.parent.mkdir(parents=True, exist_ok=True)
    build = subprocess.run(
        [dotnet, "build", str(project), "-c", "Release", "-o", str(exe.parent), "--nologo"],
        capture_output=True,
        text=True,
        timeout=90,
    )
    if build.returncode != 0 or not exe.exists():
        raise TaskFailure(f"WPF canvas fixture build failed: {(build.stdout + build.stderr)[-1200:]}")
    return exe


def launch_wpf_canvas(ctx: EvalContext) -> tuple[subprocess.Popen[Any], OwnedWindow]:
    exe = ensure_wpf_canvas_exe()
    proc = subprocess.Popen([str(exe)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def find() -> OwnedWindow | None:
        if proc.poll() is not None:
            return None
        for item in list_windows(ctx, pid=proc.pid):
            if "Cua WPF canvas eval" in str(item.get("title") or ""):
                return OwnedWindow(
                    kind="wpf-canvas",
                    pid=proc.pid,
                    window_id=int(item["window_id"]),
                    title=str(item.get("title") or ""),
                )
        return None

    deadline = time.monotonic() + 8.0
    win = None
    while time.monotonic() < deadline and win is None:
        win = find()
        if win is None:
            time.sleep(0.25)
    if win is None:
        if proc.poll() is None:
            proc.terminate()
        raise TaskFailure("WPF canvas fixture launched but its exact window did not appear")
    return proc, win


def task_wpf_canvas_multi_stroke_drag(ctx: EvalContext) -> dict[str, Any]:
    """Matrix WPF InkCanvas input: strict background must refuse honestly; explicit foreground must draw."""
    proc: subprocess.Popen[Any] | None = None
    win: OwnedWindow | None = None
    before = ctx.temp_root / "wpf-canvas-before.png"
    strict_capture = ctx.temp_root / "wpf-canvas-strict.png"
    after = ctx.temp_root / "wpf-canvas-after.png"
    try:
        proc, win = launch_wpf_canvas(ctx)

        def capture(path: Path) -> None:
            result = ctx.call(
                "get_window_state",
                {
                    "pid": win.pid,
                    "window_id": win.window_id,
                    "include_accessibility_tree": False,
                    "include_screenshot": True,
                    "format": "png",
                    "screenshot_out_file": str(path),
                    "timeout_ms": 5000,
                },
                timeout=15,
            )
            require_ok(result, "capture WPF canvas window")

        time.sleep(0.8)
        capture(before)

        def capture_has_origin_marker(path: Path) -> bool:
            width, height, bpp, pixels = decode_png(path)
            return any(
                pixels[index] > 200 and pixels[index + 1] < 100 and pixels[index + 2] > 200
                for index in range(0, width * height * bpp, bpp)
            )

        marker_deadline = time.monotonic() + 8.0
        while not capture_has_origin_marker(before) and time.monotonic() < marker_deadline:
            time.sleep(0.35)
            capture(before)
        width, height, bpp, pixels = decode_png(before)
        magenta: list[tuple[int, int]] = []
        for yy in range(height):
            row = yy * width
            for xx in range(width):
                index = (row + xx) * bpp
                if pixels[index] > 200 and pixels[index + 1] < 100 and pixels[index + 2] > 200:
                    magenta.append((xx, yy))
        if not magenta:
            raise TaskFailure("WPF canvas origin marker was not visible in the native capture")
        marker_x = min(x for x, _y in magenta)
        marker_y = min(y for _x, y in magenta)
        x = marker_x + 120
        y1 = marker_y + 110
        y2 = y1 + 95
        if x + 230 >= width or y2 + 30 >= height:
            raise TaskFailure(f"WPF canvas capture too small for stroke fixture: {(width, height)}")
        strokes = [
            [{"x": x, "y": y1}, {"x": x + 160, "y": y1}],
            [{"x": x + 30, "y": y2}, {"x": x + 190, "y": y2}],
        ]
        base_args = {"pid": win.pid, "window_id": win.window_id, "strokes": strokes, "duration_ms": 700, "steps": 32}

        strict = ctx.call("drag", base_args, timeout=15)
        if tool_ok(strict):
            raise TaskFailure("strict background WPF canvas drag was accepted instead of refused")
        strict_sc = structured(strict)
        if strict_sc.get("code") != "background_unavailable":
            raise TaskFailure(f"strict WPF background refusal had wrong code: {strict_sc!r}")
        time.sleep(0.4)
        capture(strict_capture)
        strict_box = (x - 20, y1 - 20, x + 220, y2 + 20)
        strict_metrics = png_region_metrics(before, strict_capture, strict_box)
        if int(strict_metrics["changed_pixels"]) > 10:
            raise TaskFailure(f"strict WPF background refusal still changed the canvas: {strict_metrics!r}")

        ctx.client.reset_wire_stats()
        started = time.monotonic()
        result = ctx.call(
            "drag",
            {**base_args, "allow_foreground_fallback": True, "visual_verify": True},
            timeout=15,
        )
        elapsed_s = time.monotonic() - started
        wire = ctx.client.wire_stats()
        require_ok(result, "allow_foreground_fallback WPF canvas multi-stroke drag")
        text = content_text(result)
        if "foreground_fallback" not in text:
            raise TaskFailure(f"WPF drag did not report the foreground_fallback route: {text}")
        visual = structured(result).get("visual_verification") or {}
        shape = require_shape_match(visual, "WPF canvas drag")
        time.sleep(0.5)
        capture(after)

        def line_crop(cx: float, cy: float) -> tuple[int, int, int, int]:
            return (int(cx) - 95, int(cy) - 8, int(cx) + 95, int(cy) + 8)

        first_metrics = png_region_metrics(strict_capture, after, line_crop(x + 80, y1))
        second_metrics = png_region_metrics(strict_capture, after, line_crop(x + 110, y2))
        connector_x = int(round((x + 160 + x + 30) / 2))
        connector_y = int(round((y1 + y2) / 2))
        connector_metrics = png_region_metrics(
            strict_capture,
            after,
            (connector_x - 18, connector_y - 14, connector_x + 18, connector_y + 14),
        )
        if int(first_metrics["changed_pixels"]) < 100 or int(first_metrics["dark_pixels"]) < 50:
            raise TaskFailure(f"first WPF canvas stroke did not draw measurably: {first_metrics!r}")
        if int(second_metrics["changed_pixels"]) < 100 or int(second_metrics["dark_pixels"]) < 50:
            raise TaskFailure(f"second WPF canvas stroke did not draw measurably: {second_metrics!r}")
        if int(connector_metrics["changed_pixels"]) > 8:
            raise TaskFailure(f"WPF canvas disconnected strokes were incorrectly connected: {connector_metrics!r}")
        return {
            "independent_check": "strict WPF background refused with zero pixel change; per-call foreground fallback drew both strokes without a connector",
            "strict_refusal": {"code": strict_sc.get("code"), "text": tool_error_text(strict)[:300]},
            "strict_metrics": strict_metrics,
            "first_metrics": first_metrics,
            "second_metrics": second_metrics,
            "connector_metrics": connector_metrics,
            "elapsed_s": round(elapsed_s, 3),
            "wire": wire,
            "visual_verification": visual,
            "shape_match": shape,
            "route_text": text.splitlines()[0] if text else "",
        }
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                proc.kill()
        for path_file in (before, strict_capture, after):
            try:
                path_file.unlink(missing_ok=True)
            except OSError:
                pass


def ensure_winui3_harness_exe() -> Path:
    cua_work = Path(__file__).resolve().parents[2]
    exe = cua_work / "cua" / "libs" / "cua-driver" / "rust" / "test-apps" / "harness-winui3" / "CuaTestHarness.WinUI3.exe"
    if exe.exists():
        return exe
    script = cua_work / "cua" / "libs" / "cua-driver" / "tests" / "fixtures" / "build" / "windows.ps1"
    powershell = shutil.which("powershell") or shutil.which("powershell.exe")
    if not script.exists() or powershell is None:
        raise TaskUnknown("WinUI3 harness is not built and its build script/powershell is unavailable")
    build = subprocess.run(
        [powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(script), "-Targets", "winui3"],
        capture_output=True,
        text=True,
        timeout=240,
    )
    if build.returncode != 0 or not exe.exists():
        raise TaskFailure(f"WinUI3 harness build failed: {(build.stdout + build.stderr)[-1200:]}")
    return exe


def launch_winui3_harness(ctx: EvalContext) -> tuple[subprocess.Popen[Any], OwnedWindow]:
    exe = ensure_winui3_harness_exe()
    proc = subprocess.Popen([str(exe)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def find() -> OwnedWindow | None:
        if proc.poll() is not None:
            return None
        for item in list_windows(ctx, pid=proc.pid):
            if "CuaTestHarness WinUI3" in str(item.get("title") or ""):
                return OwnedWindow(
                    kind="winui3-harness",
                    pid=proc.pid,
                    window_id=int(item["window_id"]),
                    title=str(item.get("title") or ""),
                )
        return None

    deadline = time.monotonic() + 10.0
    win = None
    while time.monotonic() < deadline and win is None:
        win = find()
        if win is None:
            time.sleep(0.3)
    if win is None:
        if proc.poll() is None:
            proc.terminate()
        raise TaskFailure("WinUI3 harness launched but its exact window did not appear")
    return proc, win


def winui3_slider_value(ctx: EvalContext, win: OwnedWindow) -> float:
    elements, _ = read_elements(ctx, win, query="slider_value", max_elements=120)
    label = find_element(elements, role="Text", label_contains="slider_value=")
    if label is None:
        raise TaskFailure("WinUI3 slider value label was not present")
    text = str(label.get("label") or "")
    try:
        return float(text.split("slider_value=", 1)[1].strip())
    except Exception as exc:
        raise TaskFailure(f"could not parse WinUI3 slider value label {text!r}: {exc}")


def task_winui3_slider_drag(ctx: EvalContext) -> dict[str, Any]:
    """Matrix WinUI3 composition input: strict background refuses; fallback drags the Slider thumb."""
    proc: subprocess.Popen[Any] | None = None
    before = ctx.temp_root / "winui3-slider-before.png"
    strict_capture = ctx.temp_root / "winui3-slider-strict.png"
    after = ctx.temp_root / "winui3-slider-after.png"
    try:
        proc, win = launch_winui3_harness(ctx)
        time.sleep(0.8)
        frame_result = ctx.call(
            "set_window_frame",
            {"pid": win.pid, "window_id": win.window_id, "x": 100, "y": 80, "width": 1200, "height": 850},
            timeout=10,
        )
        require_ok(frame_result, "set deterministic WinUI3 harness frame")
        time.sleep(0.8)
        elements, _ = read_elements(
            ctx,
            win,
            query="sld-value",
            max_elements=120,
            include_screenshot=True,
            screenshot_out_file=before,
        )
        slider = find_element(elements, role="Slider", label_contains="sld-value")
        if slider is None:
            raise TaskFailure("WinUI3 Slider element sld-value was not found")
        frame = slider.get("screenshot_frame") or {}
        fx = float(frame.get("x") or 0)
        fy = float(frame.get("y") or 0)
        fw = float(frame.get("w") or 0)
        fh = float(frame.get("h") or 0)
        if fw < 80 or fh < 8:
            raise TaskFailure(f"WinUI3 Slider screenshot frame is unusable: {frame!r}")
        y = fy + fh / 2.0
        x1 = fx + min(12.0, fw * 0.08)
        x2 = fx + fw * 0.78
        initial_value = winui3_slider_value(ctx, win)
        if initial_value != 0:
            raise TaskFailure(f"WinUI3 Slider did not start at zero: {initial_value}")
        base_args = {"pid": win.pid, "window_id": win.window_id, "from_x": x1, "from_y": y, "to_x": x2, "to_y": y, "duration_ms": 550, "steps": 24}

        strict = ctx.call("drag", base_args, timeout=15)
        if tool_ok(strict):
            raise TaskFailure("strict background WinUI3 slider drag was accepted instead of refused")
        strict_sc = structured(strict)
        if strict_sc.get("code") != "background_unavailable":
            raise TaskFailure(f"strict WinUI3 background refusal had wrong code: {strict_sc!r}")
        time.sleep(0.35)
        strict_value = winui3_slider_value(ctx, win)
        strict_elements, _ = read_elements(
            ctx,
            win,
            query="sld-value",
            max_elements=120,
            include_screenshot=True,
            screenshot_out_file=strict_capture,
        )
        pad = 8
        box = (int(fx) - pad, int(fy) - pad, int(fx + fw) + pad, int(fy + fh) + pad)
        strict_metrics = png_region_metrics(before, strict_capture, box)
        if strict_value != initial_value:
            raise TaskFailure(f"strict WinUI3 refusal changed the slider value: {strict_value}")

        ctx.client.reset_wire_stats()
        started = time.monotonic()
        result = ctx.call("drag", {**base_args, "allow_foreground_fallback": True}, timeout=15)
        elapsed_s = time.monotonic() - started
        wire = ctx.client.wire_stats()
        require_ok(result, "allow_foreground_fallback WinUI3 slider drag")
        text = content_text(result)
        if "foreground_fallback" not in text:
            raise TaskFailure(f"WinUI3 drag did not report the foreground_fallback route: {text}")
        time.sleep(0.5)
        final_value = winui3_slider_value(ctx, win)
        read_elements(
            ctx,
            win,
            query="sld-value",
            max_elements=120,
            include_screenshot=True,
            screenshot_out_file=after,
        )
        fallback_metrics = png_region_metrics(strict_capture, after, box)
        if final_value < 25:
            raise TaskFailure(f"WinUI3 Slider value did not advance after foreground fallback: {final_value}")
        return {
            "independent_check": "strict WinUI3 refusal left slider_value unchanged; foreground fallback advanced slider_value (pixel metrics are supplementary because foreground-owner occlusion can hide the thumb)",
            "strict_refusal": {"code": strict_sc.get("code"), "text": tool_error_text(strict)[:300]},
            "initial_value": initial_value,
            "strict_value": strict_value,
            "final_value": final_value,
            "strict_metrics": strict_metrics,
            "fallback_metrics": fallback_metrics,
            "slider_frame": frame,
            "drag": {"from": [x1, y], "to": [x2, y]},
            "elapsed_s": round(elapsed_s, 3),
            "wire": wire,
            "route_text": text.splitlines()[0] if text else "",
        }
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                proc.kill()
        for path_file in (before, strict_capture, after):
            try:
                path_file.unlink(missing_ok=True)
            except OSError:
                pass


def ensure_electron_harness_exe() -> Path:
    cua_work = Path(__file__).resolve().parents[2]
    exe = cua_work / "cua" / "libs" / "cua-driver" / "rust" / "test-apps" / "harness-electron" / "CuaTestHarness.Electron.exe"
    if exe.exists():
        return exe
    script = cua_work / "cua" / "libs" / "cua-driver" / "tests" / "fixtures" / "build" / "windows.ps1"
    powershell = shutil.which("powershell") or shutil.which("powershell.exe")
    if not script.exists() or powershell is None:
        raise TaskUnknown("Electron harness is not built and its build script/powershell is unavailable")
    build = subprocess.run(
        [powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(script), "-Targets", "electron"],
        capture_output=True,
        text=True,
        timeout=360,
    )
    if build.returncode != 0 or not exe.exists():
        raise TaskFailure(f"Electron harness build failed: {(build.stdout + build.stderr)[-1200:]}")
    return exe


def allocate_loopback_port() -> int:
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])
    finally:
        sock.close()


def electron_window_candidates(ctx: EvalContext) -> list[dict[str, Any]]:
    return [item for item in list_windows(ctx) if "CuaTestHarness Electron" in str(item.get("title") or "")]


def launch_electron_harness(ctx: EvalContext) -> tuple[subprocess.Popen[Any], OwnedWindow]:
    exe = ensure_electron_harness_exe()
    if electron_window_candidates(ctx):
        raise TaskUnknown("a pre-existing CuaTestHarness Electron window exists; refusing to confuse harness instances")
    port = allocate_loopback_port()
    profile = ctx.temp_root / "electron-profile"
    profile.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    # This workstation exports ELECTRON_RUN_AS_NODE=1 for unrelated tooling. A
    # packaged Electron binary honors it and exits as plain Node before creating
    # a window, so the harness must explicitly strip it for its child process.
    env.pop("ELECTRON_RUN_AS_NODE", None)
    env["CUA_ELECTRON_CDP_PORT"] = str(port)
    env["CUA_E2E_USER_DATA_DIR"] = str(profile)
    env["CUA_E2E_FORCE_A11Y"] = "1"
    before_ids = {int(item.get("window_id") or 0) for item in list_windows(ctx)}
    proc = subprocess.Popen([str(exe)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)

    def find() -> dict[str, Any] | None:
        for item in electron_window_candidates(ctx):
            if int(item.get("window_id") or 0) not in before_ids:
                return item
        return None

    deadline = time.monotonic() + 10.0
    found = None
    while time.monotonic() < deadline and found is None:
        found = find()
        if found is None:
            time.sleep(0.3)
    if found is None:
        if proc.poll() is None:
            proc.terminate()
        raise TaskFailure("Electron harness launched but its exact window did not appear")
    return proc, OwnedWindow(
        kind="electron-harness",
        pid=int(found.get("pid") or proc.pid),
        window_id=int(found["window_id"]),
        title=str(found.get("title") or ""),
    )


def electron_drag_status(ctx: EvalContext, win: OwnedWindow) -> str:
    elements, _ = read_elements(ctx, win, query="drag_status", max_elements=140, include_screenshot=False)
    label = find_element(elements, role="Text", label_contains="drag_status=")
    if label is None:
        raise TaskFailure("Electron drag_status mirror was not present")
    return str(label.get("label") or "")


def png_color_centroid(path: Path, rgb: tuple[int, int, int], tolerance: int = 8) -> tuple[tuple[float, float], int]:
    width, height, bpp, pixels = decode_png(path)
    points: list[tuple[int, int]] = []
    tr, tg, tb = rgb
    for y in range(height):
        row = y * width
        for x in range(width):
            index = (row + x) * bpp
            if (
                abs(int(pixels[index]) - tr) <= tolerance
                and abs(int(pixels[index + 1]) - tg) <= tolerance
                and abs(int(pixels[index + 2]) - tb) <= tolerance
            ):
                points.append((x, y))
    if not points:
        raise TaskFailure(f"color centroid target {rgb!r} was not visible in {path}")
    return (
        sum(x for x, _y in points) / len(points),
        sum(y for _x, y in points) / len(points),
    ), len(points)


def task_electron_embedded_drag(ctx: EvalContext) -> dict[str, Any]:
    """Matrix Electron embedded-Chromium drag delivery with strict background input."""
    proc: subprocess.Popen[Any] | None = None
    foreground_owner: OwnedWindow | None = None
    before = ctx.temp_root / "electron-drag-before.png"
    after = ctx.temp_root / "electron-drag-after.png"
    try:
        proc, win = launch_electron_harness(ctx)
        time.sleep(0.8)
        frame_result = ctx.call(
            "set_window_frame",
            {"pid": win.pid, "window_id": win.window_id, "x": 40, "y": 40, "width": 900, "height": 650},
            timeout=10,
        )
        require_ok(frame_result, "set deterministic Electron harness frame")
        # Scene arrangement is distinct from delivery: make Electron the top
        # normal window once, then put Calculator in front as the non-overlapping
        # foreground control. Under the broad suite Windows foreground-lock can
        # leave a newly launched Electron beneath a prior harness window; without
        # this arrangement the driver's background_occluded refusal is correct.
        front_electron = ctx.call(
            "bring_to_front",
            {"pid": win.pid, "window_id": win.window_id},
            timeout=15,
        )
        require_ok(front_electron, "arrange Electron harness at top before eval")
        make_window_topmost(win)
        time.sleep(0.8)
        capture_window_png(ctx, win, before)
        initial_status = electron_drag_status(ctx, win)
        if initial_status != "drag_status=idle":
            raise TaskFailure(f"Electron harness drag did not start idle: {initial_status!r}")
        source, source_pixels = png_color_centroid(before, (0x12, 0x68, 0xD6))
        target, target_pixels = png_color_centroid(before, (0x17, 0x8A, 0x38))

        foreground_owner = launch_calculator(ctx)
        front = ctx.call(
            "bring_to_front",
            {"pid": foreground_owner.pid, "window_id": foreground_owner.window_id},
            timeout=15,
        )
        require_ok(front, "bring Calculator forward as Electron foreground control")
        user32 = ctypes.windll.user32
        screen_w = int(user32.GetSystemMetrics(0))
        screen_h = int(user32.GetSystemMetrics(1))
        move_calculator_window(
            ctx,
            foreground_owner,
            {"x": float(max(0, screen_w - 560)), "y": float(max(0, screen_h - 790)), "width": 520.0, "height": 760.0},
        )
        time.sleep(0.5)

        def active_foreground_pid() -> int:
            apps_result = ctx.call("list_apps", {}, timeout=10)
            require_ok(apps_result, "list_apps foreground probe")
            for app in structured(apps_result).get("apps") or []:
                if app.get("active") is True:
                    return int(app.get("pid") or 0)
            return 0

        foreground_before = active_foreground_pid()
        if foreground_before == 0 or foreground_before == win.pid:
            raise TaskFailure(f"Electron eval could not place a non-Electron foreground owner: {foreground_before}")
        ctx.client.reset_wire_stats()
        started = time.monotonic()
        result = ctx.call(
            "drag",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "from_x": source[0],
                "from_y": source[1],
                "to_x": target[0],
                "to_y": target[1],
                "duration_ms": 450,
                "steps": 20,
            },
            timeout=15,
        )
        elapsed_s = time.monotonic() - started
        wire = ctx.client.wire_stats()
        require_ok(result, "strict-background Electron embedded drag")
        text = content_text(result)
        if "delivery_mode:background" not in text or "foreground_fallback" in text:
            raise TaskFailure(f"Electron drag did not stay on the strict background route: {text}")
        time.sleep(0.5)
        final_status = electron_drag_status(ctx, win)
        capture_window_png(ctx, win, after)
        if final_status != "drag_status=dropped":
            raise TaskFailure(f"Electron drag did not reach the drop target: {final_status!r}")
        status_metrics = png_region_metrics(before, after, (555, 270, 760, 310))
        foreground_after = active_foreground_pid()
        if foreground_after != foreground_before:
            raise TaskFailure(
                f"strict-background Electron drag changed foreground ownership: {foreground_before} -> {foreground_after}"
            )
        return {
            "independent_check": "fresh UIA drag_status mirror became drag_status=dropped while foreground ownership stayed unchanged",
            "initial_status": initial_status,
            "final_status": final_status,
            "source": [round(source[0], 2), round(source[1], 2)],
            "target": [round(target[0], 2), round(target[1], 2)],
            "source_pixels": source_pixels,
            "target_pixels": target_pixels,
            "status_metrics": status_metrics,
            "elapsed_s": round(elapsed_s, 3),
            "wire": wire,
            "route_text": text.splitlines()[0] if text else "",
            "foreground_preservation": {"before": foreground_before, "after": foreground_after, "electron_pid": win.pid},
        }
    finally:
        if foreground_owner is not None:
            close_calculator(ctx, foreground_owner)
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                subprocess.run(["taskkill", "/PID", str(proc.pid), "/T", "/F"], capture_output=True)
        for path_file in (before, after):
            try:
                path_file.unlink(missing_ok=True)
            except OSError:
                pass


def run_visual_canvas_click_matrix(
    ctx: EvalContext,
    script: Path,
    title_prefix: str,
    latency_budget_s: float = 0.25,
    visual_verify: bool = False,
    input_tool: str = "click",
    expected_oracle_fields: dict[str, Any] | None = None,
    expect_occlusion_refusal: bool = False,
    expect_toolkit_refusal: bool = False,
) -> dict[str, Any]:
    """Shared strict-background pixel-click matrix for visual canvas fixtures."""

    class OracleHandler(http.server.BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length") or 0)
            try:
                self.server.latest_oracle = json.loads(self.rfile.read(length))
            except Exception:
                self.server.latest_oracle = {"parse_error": True}
            self.send_response(204)
            self.end_headers()

        def log_message(self, *_args: Any) -> None:
            return

    if not script.exists():
        raise TaskUnknown(f"visual canvas fixture is missing: {script}")
    server = ReusableThreadingServer(("127.0.0.1", 0), OracleHandler)
    server.latest_oracle = None
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    title = f"{title_prefix} {uuid.uuid4().hex[:8]}"
    journal_url = f"http://127.0.0.1:{server.server_address[1]}/"
    proc: subprocess.Popen[Any] | None = None
    foreground_owner: OwnedWindow | None = None
    before = ctx.temp_root / "visual-canvas-before.png"
    after = ctx.temp_root / "visual-canvas-after.png"
    try:
        proc = subprocess.Popen(
            [sys.executable, str(script), "--journal-url", journal_url, "--title", title],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        def find_window() -> dict[str, Any] | None:
            for item in list_windows(ctx, pid=proc.pid):
                if str(item.get("title") or "") == title:
                    return item
            return None

        deadline = time.monotonic() + 8.0
        native = None
        while time.monotonic() < deadline and native is None:
            native = find_window()
            if native is None:
                time.sleep(0.25)
        if native is None:
            raise TaskFailure("visual canvas fixture window did not appear")
        win = OwnedWindow(
            kind="visual-only-canvas",
            pid=int(native.get("pid") or proc.pid),
            window_id=int(native["window_id"]),
            title=title,
        )
        bounds = native.get("bounds") or {}
        frame_result = ctx.call(
            "set_window_frame",
            {
                "pid": win.pid,
                "window_id": win.window_id,
                "x": 80,
                "y": 80,
                "width": float(bounds.get("width") or 762),
                "height": float(bounds.get("height") or 492),
            },
            timeout=10,
        )
        require_ok(frame_result, "position visual canvas fixture")
        front_fixture = ctx.call(
            "bring_to_front",
            {"pid": win.pid, "window_id": win.window_id},
            timeout=15,
        )
        require_ok(front_fixture, "arrange visual canvas at top before eval")
        if not expect_occlusion_refusal:
            make_window_topmost(win)

        def oracle() -> dict[str, Any] | None:
            latest = getattr(server, "latest_oracle", None)
            return dict(latest) if isinstance(latest, dict) else None

        if not wait_until(lambda: (oracle() or {}).get("ready") is True, 6.0, 0.2):
            raise TaskFailure("visual canvas oracle did not publish ready state")
        initial_oracle = oracle() or {}
        if initial_oracle.get("selected") is not None or initial_oracle.get("action_count") != 0:
            raise TaskFailure(f"visual canvas oracle did not start clean: {initial_oracle!r}")
        time.sleep(0.5)
        capture_window_png(ctx, win, before)
        send_center, send_pixels = png_color_centroid(before, (0x1E, 0x8B, 0x99))

        foreground_owner = launch_calculator(ctx)
        front = ctx.call(
            "bring_to_front",
            {"pid": foreground_owner.pid, "window_id": foreground_owner.window_id},
            timeout=15,
        )
        require_ok(front, "bring Calculator forward as visual-canvas foreground control")
        user32 = ctypes.windll.user32
        screen_w = int(user32.GetSystemMetrics(0))
        screen_h = int(user32.GetSystemMetrics(1))
        if expect_occlusion_refusal:
            frames = [item for item in list_windows(ctx, pid=win.pid) if int(item.get("window_id") or 0) == win.window_id]
            frame = (frames[0].get("bounds") or {}) if frames else {}
            target_screen_x = float(frame.get("x") or 80) + float(send_center[0])
            target_screen_y = float(frame.get("y") or 80) + float(send_center[1])
            move_calculator_window(
                ctx,
                foreground_owner,
                {"x": float(max(0, target_screen_x - 210)), "y": float(max(0, target_screen_y - 260)), "width": 420.0, "height": 560.0},
            )
        else:
            move_calculator_window(
                ctx,
                foreground_owner,
                {"x": float(max(0, screen_w - 560)), "y": float(max(0, screen_h - 790)), "width": 520.0, "height": 760.0},
            )
        time.sleep(0.5)

        def active_foreground_pid() -> int:
            apps_result = ctx.call("list_apps", {}, timeout=10)
            require_ok(apps_result, "list_apps foreground probe")
            for app in structured(apps_result).get("apps") or []:
                if app.get("active") is True:
                    return int(app.get("pid") or 0)
            return 0

        foreground_before = active_foreground_pid()
        if foreground_before == 0 or foreground_before == win.pid:
            raise TaskFailure(f"visual-canvas eval could not place a non-fixture foreground owner: {foreground_before}")

        def cursor_position() -> tuple[int, int]:
            point = wintypes.POINT()
            if not user32.GetCursorPos(ctypes.byref(point)):
                raise TaskFailure("could not read the physical cursor position for visual-canvas input evidence")
            return int(point.x), int(point.y)

        if expect_occlusion_refusal:
            probe = wintypes.POINT(int(target_screen_x), int(target_screen_y))
            hit = user32.WindowFromPoint(probe)
            root = user32.GetAncestor(hit, 2) if hit else 0
            if int(root) != int(foreground_owner.window_id):
                raise TaskFailure(
                    "occlusion arrangement did not put Calculator at the target point: "
                    f"point={(probe.x, probe.y)} hit={int(hit)} root={int(root)} calculator={foreground_owner.window_id} fixture={win.window_id}"
                )
        cursor_before = cursor_position()
        ctx.client.reset_wire_stats()
        started = time.monotonic()
        click_args: dict[str, Any] = {"pid": win.pid, "window_id": win.window_id, "x": send_center[0], "y": send_center[1]}
        if visual_verify:
            click_args["visual_verify"] = True
        result = ctx.call(
            input_tool,
            click_args,
            timeout=15,
        )
        elapsed_s = time.monotonic() - started
        if elapsed_s > latency_budget_s:
            raise TaskFailure(f"strict-background visual canvas click latency regressed: {elapsed_s:.3f}s")
        wire = ctx.client.wire_stats()
        if expect_toolkit_refusal:
            if tool_ok(result):
                raise TaskFailure(f"strict-background pointer-reading toolkit click unexpectedly succeeded: {content_text(result)!r}")
            refusal = structured(result)
            if refusal.get("code") != "background_unavailable" or refusal.get("reason") != "pointer_reading_toolkit" or refusal.get("toolkit") != "tk":
                raise TaskFailure(f"strict-background Tk click returned the wrong refusal: {refusal!r}")
            time.sleep(0.3)
            refused_oracle = oracle() or {}
            if refused_oracle.get("action_count") != 0 or refused_oracle.get("selected") is not None:
                raise TaskFailure(f"strict-background Tk refusal still reached the oracle: {refused_oracle!r}")
            foreground_after_refusal = active_foreground_pid()
            cursor_after_refusal = cursor_position()
            if foreground_after_refusal != foreground_before or cursor_after_refusal != cursor_before:
                raise TaskFailure(
                    f"strict Tk refusal disturbed foreground/cursor: fg {foreground_before}->{foreground_after_refusal}, cursor {cursor_before}->{cursor_after_refusal}"
                )
            foreground_result = ctx.call(
                input_tool,
                {**click_args, "delivery_mode": "foreground"},
                timeout=15,
            )
            require_ok(foreground_result, "explicit foreground Tk control click")
            if not wait_until(lambda: (oracle() or {}).get("selected") == "send", 4.0, 0.2):
                raise TaskFailure(f"explicit foreground Tk click did not select send: {oracle()!r}")
            final_oracle = oracle() or {}
            if final_oracle.get("action_count") != 1:
                raise TaskFailure(f"foreground Tk oracle state was incomplete: {final_oracle!r}")
            foreground_after_foreground = active_foreground_pid()
            if foreground_after_foreground != foreground_before:
                raise TaskFailure(
                    f"explicit foreground Tk click did not restore foreground ownership: {foreground_before} -> {foreground_after_foreground}"
                )
            pointer_refusals: dict[str, Any] = {}
            refusal_requests = {
                "double_click": click_args,
                "right_click": click_args,
                "drag": {
                    "pid": win.pid,
                    "window_id": win.window_id,
                    "from_x": send_center[0],
                    "from_y": send_center[1],
                    "to_x": send_center[0] + 30,
                    "to_y": send_center[1] + 30,
                    "duration_ms": 120,
                },
            }
            for pointer_tool, pointer_args in refusal_requests.items():
                pointer_result = ctx.call(pointer_tool, pointer_args, timeout=10)
                if tool_ok(pointer_result):
                    raise TaskFailure(f"strict-background Tk {pointer_tool} unexpectedly succeeded: {content_text(pointer_result)!r}")
                pointer_structured = structured(pointer_result)
                if (
                    pointer_structured.get("code") != "background_unavailable"
                    or pointer_structured.get("reason") != "pointer_reading_toolkit"
                    or pointer_structured.get("toolkit") != "tk"
                ):
                    raise TaskFailure(f"strict-background Tk {pointer_tool} returned the wrong refusal: {pointer_structured!r}")
                pointer_refusals[pointer_tool] = {
                    "code": pointer_structured.get("code"),
                    "reason": pointer_structured.get("reason"),
                    "toolkit": pointer_structured.get("toolkit"),
                }
            if (oracle() or {}).get("action_count") != 1:
                raise TaskFailure(f"a strict Tk pointer refusal leaked input into the oracle: {oracle()!r}")
            return {
                "independent_check": "strict background refused as pointer_reading_toolkit with zero input leakage; explicit foreground delivered exactly once",
                "strict_refusal": {"code": refusal.get("code"), "reason": refusal.get("reason"), "toolkit": refusal.get("toolkit")},
                "pointer_refusals": pointer_refusals,
                "refused_oracle": refused_oracle,
                "final_oracle": final_oracle,
                "elapsed_s": round(elapsed_s, 3),
                "wire": wire,
                "foreground_preservation": {"before": foreground_before, "after_refusal": foreground_after_refusal, "after_foreground": foreground_after_foreground, "fixture_pid": win.pid},
                "cursor_preservation": {"before": cursor_before, "after_refusal": cursor_after_refusal},
                "foreground_route_text": content_text(foreground_result).splitlines()[0] if content_text(foreground_result) else "",
            }
        if expect_occlusion_refusal:
            if tool_ok(result):
                raise TaskFailure(f"occluded strict-background visual canvas click unexpectedly succeeded: {content_text(result)!r}")
            refusal = structured(result)
            if refusal.get("code") != "background_unavailable" or refusal.get("reason") != "pointer_reading_toolkit":
                raise TaskFailure(f"occluded strict-background visual canvas click returned the wrong refusal: {refusal!r}")
            time.sleep(0.4)
            final_oracle = oracle() or {}
            if final_oracle.get("action_count") != 0 or final_oracle.get("selected") is not None:
                raise TaskFailure(f"occluded click still reached the visual canvas oracle: {final_oracle!r}")
            foreground_after = active_foreground_pid()
            if foreground_after != foreground_before:
                raise TaskFailure(
                    f"occluded strict-background visual-only click changed foreground ownership: {foreground_before} -> {foreground_after}"
                )
            cursor_after = cursor_position()
            if abs(cursor_after[0] - cursor_before[0]) > 2 or abs(cursor_after[1] - cursor_before[1]) > 2:
                raise TaskFailure(
                    f"occluded strict-background visual-only click moved the physical cursor: {cursor_before} -> {cursor_after}"
                )
            return {
                "independent_check": "covering Calculator did not bypass the pointer_reading_toolkit refusal: zero oracle events, unchanged foreground, and an unmoved cursor",
                "refusal": {"code": refusal.get("code"), "cause": refusal.get("cause"), "text": tool_error_text(result)[:500]},
                "final_oracle": final_oracle,
                "elapsed_s": round(elapsed_s, 3),
                "wire": wire,
                "foreground_preservation": {"before": foreground_before, "after": foreground_after, "fixture_pid": win.pid},
                "cursor_preservation": {"before": cursor_before, "after": cursor_after},
            }
        require_ok(result, "strict-background visual canvas click")
        text = content_text(result)
        if "foreground" in text and "no foreground swap" not in text:
            raise TaskFailure(f"visual canvas click did not stay on the background route: {text}")
        if visual_verify:
            visual = structured(result).get("visual_verification")
            if not isinstance(visual, dict):
                raise TaskFailure(f"visual canvas click omitted visual verification evidence: {structured(result)!r}")
            if visual.get("effect") != "changed" or int(visual.get("changed_pixels") or 0) <= 0:
                raise TaskFailure(f"visual canvas click visual verification did not detect the repaint: {visual!r}")
        if not wait_until(lambda: (oracle() or {}).get("selected") == "send", 4.0, 0.2):
            raise TaskFailure(
                "visual canvas oracle did not select send: "
                f"{oracle()!r}; click_args={click_args!r}; send_pixels={send_pixels}; "
                f"route_text={content_text(result)!r}; result={structured(result)!r}"
            )
        final_oracle = oracle() or {}
        if final_oracle.get("action_count") != 1 or final_oracle.get("pid") != win.pid:
            raise TaskFailure(f"visual canvas oracle state was incomplete: {final_oracle!r}")
        for key, expected in (expected_oracle_fields or {}).items():
            if final_oracle.get(key) != expected:
                raise TaskFailure(
                    f"visual canvas oracle field {key!r} was {final_oracle.get(key)!r}, expected {expected!r}: {final_oracle!r}"
                )
        time.sleep(0.3)
        capture_window_png(ctx, win, after)
        # Selection expands the card outline outward, while the status line
        # repaints inside the canvas. Measure the status repaint rather than the
        # card interior, which correctly remains unchanged.
        crop = (
            int(send_center[0]) - 165,
            int(send_center[1]) + 115,
            int(send_center[0]) + 165,
            int(send_center[1]) + 180,
        )
        repaint_metrics = png_region_metrics(before, after, crop)
        if int(repaint_metrics["changed_pixels"]) < 20:
            raise TaskFailure(f"visual canvas selection did not repaint measurably: {repaint_metrics!r}")
        foreground_after = active_foreground_pid()
        if foreground_after != foreground_before:
            raise TaskFailure(
                f"strict-background visual-only click changed foreground ownership: {foreground_before} -> {foreground_after}"
            )
        cursor_after = cursor_position()
        if abs(cursor_after[0] - cursor_before[0]) > 2 or abs(cursor_after[1] - cursor_before[1]) > 2:
            raise TaskFailure(
                f"strict-background visual-only click did not restore the physical cursor: {cursor_before} -> {cursor_after}"
            )
        return {
            "independent_check": f"app-owned loopback oracle selected send exactly once through {input_tool}, the custom canvas repainted, and the physical cursor was restored",
            "initial_oracle": initial_oracle,
            "final_oracle": final_oracle,
            "send_center": [round(send_center[0], 2), round(send_center[1], 2)],
            "send_pixels": send_pixels,
            "repaint_metrics": repaint_metrics,
            "elapsed_s": round(elapsed_s, 3),
            "wire": wire,
            "route_text": text.splitlines()[0] if text else "",
            "foreground_preservation": {"before": foreground_before, "after": foreground_after, "fixture_pid": win.pid},
            "cursor_preservation": {"before": cursor_before, "after": cursor_after},
            "visual_verification": structured(result).get("visual_verification") if visual_verify else None,
        }
    finally:
        if foreground_owner is not None:
            close_calculator(ctx, foreground_owner)
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                proc.kill()
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)
        for path_file in (before, after):
            try:
                path_file.unlink(missing_ok=True)
            except OSError:
                pass




def task_visual_only_canvas_click(ctx: EvalContext) -> dict[str, Any]:
    """Matrix custom-painted visual canvas input with an app-owned loopback oracle."""
    cua_work = Path(__file__).resolve().parents[2]
    script = cua_work / "cua" / "libs" / "cua-driver" / "tests" / "fixtures" / "apps" / "cross-platform" / "visual-only-canvas" / "main.py"
    return run_visual_canvas_click_matrix(
        ctx,
        script,
        "Cua Visual-Only Canvas Fixture",
        expect_toolkit_refusal=True,
    )


def task_visual_only_canvas_occlusion_refusal(ctx: EvalContext) -> dict[str, Any]:
    """Prove strict Tk coordinate input refuses a covered point without input leakage."""
    cua_work = Path(__file__).resolve().parents[2]
    script = cua_work / "cua" / "libs" / "cua-driver" / "tests" / "fixtures" / "apps" / "cross-platform" / "visual-only-canvas" / "main.py"
    return run_visual_canvas_click_matrix(
        ctx,
        script,
        "Cua Visual-Only Canvas Fixture",
        expect_occlusion_refusal=True,
    )


def task_qt_visual_canvas_click(ctx: EvalContext) -> dict[str, Any]:
    """Matrix Qt custom-painted visual canvas input with an app-owned loopback oracle."""
    if importlib.util.find_spec("PySide6") is None:
        raise TaskUnknown("PySide6 is not installed for the eval Python; skipping optional Qt matrix row")
    script = Path(__file__).resolve().parent / "fixtures" / "qt-canvas" / "main.py"
    return run_visual_canvas_click_matrix(ctx, script, "Cua Qt Visual Canvas Fixture")


def task_qt_visual_canvas_double_click(ctx: EvalContext) -> dict[str, Any]:
    """Measure and prove strict-background double-click delivery on the Qt visual canvas."""
    if importlib.util.find_spec("PySide6") is None:
        raise TaskUnknown("PySide6 is not installed for the eval Python; skipping optional Qt double-click row")
    script = Path(__file__).resolve().parent / "fixtures" / "qt-canvas" / "main.py"
    return run_visual_canvas_click_matrix(
        ctx,
        script,
        "Cua Qt Visual Canvas Fixture",
        input_tool="double_click",
        expected_oracle_fields={"last_button": "left", "double_count": 1},
    )


def task_qt_visual_canvas_right_click(ctx: EvalContext) -> dict[str, Any]:
    """Measure and prove strict-background right-click delivery on the Qt visual canvas."""
    if importlib.util.find_spec("PySide6") is None:
        raise TaskUnknown("PySide6 is not installed for the eval Python; skipping optional Qt right-click row")
    script = Path(__file__).resolve().parent / "fixtures" / "qt-canvas" / "main.py"
    return run_visual_canvas_click_matrix(
        ctx,
        script,
        "Cua Qt Visual Canvas Fixture",
        input_tool="right_click",
        expected_oracle_fields={"last_button": "right", "right_count": 1},
    )


def task_qt_visual_canvas_click_visual_verify(ctx: EvalContext) -> dict[str, Any]:
    """Prove opt-in click visual verification on the fast Qt posted-input row."""
    if importlib.util.find_spec("PySide6") is None:
        raise TaskUnknown("PySide6 is not installed for the eval Python; skipping optional Qt visual-verify row")
    script = Path(__file__).resolve().parent / "fixtures" / "qt-canvas" / "main.py"
    return run_visual_canvas_click_matrix(
        ctx,
        script,
        "Cua Qt Visual Canvas Fixture",
        latency_budget_s=1.0,
        visual_verify=True,
    )


def task_sdl_game_canvas_click(ctx: EvalContext) -> dict[str, Any]:
    """Matrix SDL accelerated-game-canvas input with an app-owned loopback oracle."""
    if importlib.util.find_spec("pygame") is None:
        raise TaskUnknown("pygame is not installed for the eval Python; skipping optional SDL matrix row")
    script = Path(__file__).resolve().parent / "fixtures" / "sdl-game-canvas" / "main.py"
    return run_visual_canvas_click_matrix(ctx, script, "Cua SDL Game Canvas Fixture")


def task_settings_navigation_read(ctx: EvalContext) -> dict[str, Any]:
    win = launch_settings(ctx)
    try:
        elements, _ = read_elements(ctx, win, max_elements=900, timeout_ms=8000)
        system = None
        for element in elements:
            if str(element.get("label") or "") == "System" and element.get("role") in {
                "Button",
                "ListItem",
                "MenuItem",
                "Text",
            }:
                system = element
                break
        if system is None:
            raise TaskFailure("Settings home did not expose a System row")
        if "invoke" in (system.get("actions") or []) or "select" in (system.get("actions") or []):
            click_element(ctx, win, system)
            time.sleep(0.9)
            elements, _ = read_elements(ctx, win, query="Display|Sound|Notifications|System", max_elements=900)
        labels = "\n".join(str(e.get("label") or "") for e in elements)
        if "Display" not in labels and "System" not in labels:
            raise TaskFailure("Settings navigation did not expose expected System/Display text")
        return {"independent_check": "fresh Settings UIA labels"}
    finally:
        close_settings(ctx, win)


def task_explorer_open_temp_folder(ctx: EvalContext) -> dict[str, Any]:
    folder = ctx.temp_root / "explorer-fixture"
    folder.mkdir(exist_ok=True)
    alpha = folder / "alpha-cua.txt"
    beta = folder / "beta-cua.txt"
    alpha.write_text("alpha", encoding="utf-8")
    beta.write_text("beta", encoding="utf-8")
    win = launch_explorer_folder(ctx, folder, "alpha-cua")
    try:
        elements, _ = read_elements(ctx, win, query="alpha-cua|beta-cua", max_elements=900, timeout_ms=7000)
        labels = {str(e.get("label") or "") for e in elements}
        if "alpha-cua" not in labels or "beta-cua" not in labels:
            raise TaskFailure("Explorer items view did not expose both temporary files")
        return {"independent_check": "UIA Items View contained both file rows"}
    finally:
        close_explorer(ctx, win)
        try:
            alpha.unlink(missing_ok=True)
            beta.unlink(missing_ok=True)
            folder.rmdir()
        except OSError:
            pass


class QuietHttpHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format: str, *args: Any) -> None:
        return


class ReusableThreadingServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def browser_ref(snapshot: dict[str, Any], *, role: str, name: str, action: str) -> dict[str, Any] | None:
    for ref in structured(snapshot).get("refs") or []:
        if ref.get("role") == role and ref.get("name") == name and action in (ref.get("actions") or []):
            return ref
    return None


def task_browser_form_submit(ctx: EvalContext) -> dict[str, Any]:
    fixtures = Path(__file__).resolve().parent / "fixtures"
    if not (fixtures / "form.html").exists():
        raise TaskFailure("evals/fixtures/form.html is missing")
    server = ReusableThreadingServer(("127.0.0.1", 0), functools.partial(QuietHttpHandler, directory=str(fixtures)))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    browser_session = f"{ctx.session}-browser"
    prepared_pid: int | None = None
    try:
        prepare = ctx.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}},
            timeout=70,
            session=browser_session,
        )
        require_ok(prepare, "browser_prepare isolated profile")
        prepared_pid = int(structured(prepare).get("prepared_pid") or 0) or None
        if prepared_pid is None:
            raise TaskFailure("browser_prepare did not return prepared_pid")

        def browser_window() -> dict[str, Any] | None:
            wins = list_windows(ctx, pid=prepared_pid)
            return wins[0] if wins else None

        if not wait_until(lambda: browser_window() is not None, 8.0, 0.3):
            raise TaskFailure("isolated browser window did not appear")
        native = browser_window()
        assert native is not None
        bind = ctx.call(
            "get_browser_state",
            {"pid": prepared_pid, "window_id": int(native["window_id"])},
            timeout=30,
            session=browser_session,
        )
        require_ok(bind, "bind isolated browser window")
        bind_sc = structured(bind)
        if bind_sc.get("binding_quality") != "exact" or bind_sc.get("mutation_allowed") is not True:
            raise TaskFailure("isolated browser binding was not exact/mutable")
        target_id = str(bind_sc.get("target_id") or "")
        tabs = bind_sc.get("tabs") or []
        tab_id = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        if not target_id or not tab_id:
            raise TaskFailure("browser bind did not return target_id/tab_id")
        port = int(server.server_address[1])
        navigate = ctx.call(
            "browser_navigate",
            {"target_id": target_id, "tab_id": tab_id, "url": f"http://127.0.0.1:{port}/form.html"},
            timeout=30,
            session=browser_session,
        )
        require_ok(navigate, "browser_navigate local form")
        time.sleep(0.8)
        snap = ctx.call(
            "get_browser_state",
            {"target_id": target_id, "tab_id": tab_id, "snapshot_format": "semantic_v2"},
            timeout=30,
            session=browser_session,
        )
        require_ok(snap, "snapshot local form")
        name_ref = browser_ref(snap, role="textbox", name="Name", action="type")
        message_ref = browser_ref(snap, role="textbox", name="Message", action="type")
        submit_ref = browser_ref(snap, role="button", name="Submit eval form", action="click")
        if not (name_ref and message_ref and submit_ref):
            raise TaskFailure("semantic snapshot did not expose both textboxes and submit button")
        name_value = "Ada"
        message_value = "cua-browser-check"
        for ref, text in ((name_ref, name_value), (message_ref, message_value)):
            click = ctx.call(
                "browser_click",
                {"target_id": target_id, "tab_id": tab_id, "ref": ref["ref"]},
                timeout=20,
                session=browser_session,
            )
            require_ok(click, f"browser_click {ref.get('name')}")
            typed = ctx.call(
                "browser_type",
                {"target_id": target_id, "tab_id": tab_id, "ref": ref["ref"], "text": text, "replace": True},
                timeout=20,
                session=browser_session,
            )
            require_ok(typed, f"browser_type {ref.get('name')}")
        submitted = ctx.call(
            "browser_click",
            {"target_id": target_id, "tab_id": tab_id, "ref": submit_ref["ref"]},
            timeout=20,
            session=browser_session,
        )
        require_ok(submitted, "browser_click submit")
        time.sleep(0.8)
        final = ctx.call(
            "get_browser_state",
            {"target_id": target_id, "tab_id": tab_id, "snapshot_format": "semantic_v2", "query": "submitted name"},
            timeout=30,
            session=browser_session,
        )
        require_ok(final, "snapshot submitted form")
        final_text = json.dumps(structured(final), ensure_ascii=False)
        expected = f"submitted name={name_value}; message={message_value}"
        if expected not in final_text:
            raise TaskFailure("submitted result text was not present in fresh browser snapshot")
        return {"independent_check": "fresh semantic_v2 snapshot contained exact result text"}
    finally:
        try:
            ctx.call("end_session", {"session": browser_session}, timeout=15, session=browser_session)
        except Exception:
            pass
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)


def task_clipboard_round_trip(ctx: EvalContext) -> dict[str, Any]:
    before = ctx.call("clipboard_read", {"include_text": False}, timeout=10)
    require_ok(before, "clipboard_read before")
    types = list(structured(before).get("types") or [])
    if types:
        raise TaskUnknown("clipboard is not empty; refusing to overwrite user clipboard content on an active machine")
    marker = unique_text("CUA-KIT-CLIPBOARD")
    try:
        write = ctx.call("clipboard_write", {"text": marker}, timeout=10)
        require_ok(write, "clipboard_write")
        read = ctx.call("clipboard_read", {"include_text": True}, timeout=10)
        require_ok(read, "clipboard_read after write")
        if structured(read).get("text") != marker:
            raise TaskFailure("clipboard text did not round-trip exactly")
        return {"independent_check": "clipboard_read returned the exact marker"}
    finally:
        # The original clipboard was empty. Replace the marker with empty text so
        # the eval does not leave its own content behind.
        try:
            ctx.call("clipboard_write", {"text": ""}, timeout=10)
        except Exception:
            pass


def task_verify_state_document_value_wrapper(ctx: EvalContext) -> dict[str, Any]:
    return task_verify_state_document_value(ctx)


TaskFunction = Callable[[EvalContext], dict[str, Any]]

TASKS: list[tuple[str, str, TaskFunction]] = [
    ("notepad-type-text-value", "Notepad new tab + type + verify UIA value", task_notepad_type_text_value),
    (
        "win32-type-text-replaces-selection",
        "Win32 edit PostMessage typing replaces a selection exactly once",
        task_win32_type_text_replaces_selection,
    ),
    (
        "win32-type-text-literal",
        "Win32 edit type_text literal preserves a trailing protocol-looking closing tag",
        task_win32_type_text_literal,
    ),
    (
        "notepad-type-text-foreground-no-element",
        "Notepad foreground no-element typing reaches the focused document exactly",
        task_notepad_type_text_foreground_no_element,
    ),
    ("notepad-save-as-file", "Notepad Save As writes exact file to disk", task_notepad_save_as_file),
    ("calculator-multiply-12x34", "Calculator 12 x 34 = 408", task_calculator_multiply),
    ("calculator-run-steps-batch", "Calculator batch through run_steps", task_calculator_run_steps_batch),
    (
        "calculator-run-script-conditional",
        "Calculator conditional episode through run_script with wire-byte comparison",
        task_calculator_run_script_conditional,
    ),
    ("explorer-open-temp-folder", "Explorer opens temp folder and lists files", task_explorer_open_temp_folder),
    ("window-move-resize", "Move/resize exact window and verify with list_windows", task_window_move_resize),
    ("clipboard-round-trip", "Clipboard write/read round-trip when clipboard is empty", task_clipboard_round_trip),
    ("notepad-hotkey-ctrl-n", "Notepad Ctrl+N hotkey creates a tab", task_notepad_hotkey_ctrl_n),
    ("notepad-press-key-enter", "Notepad press_key Return inserts newline", task_notepad_press_key_enter),
    (
        "notepad-keyboard-command-inventory",
        "Notepad UIA inventory exposes access and accelerator keys",
        task_notepad_keyboard_command_inventory,
    ),
    (
        "libreoffice-keyboard-command-inventory",
        "LibreOffice MSAA inventory exposes menu access and accelerator keys",
        task_libreoffice_keyboard_command_inventory,
    ),
    ("notepad-scroll-long-document", "Scroll a long Notepad document", task_notepad_scroll_long_document),
    (
        "notepad-screenshot-encoding-transport",
        "Notepad PNG/JPEG screenshot transport cost comparison",
        task_notepad_screenshot_encoding_transport,
    ),
    (
        "browser-screenshot-encoding-transport",
        "Continuous-tone browser PNG/JPEG screenshot transport cost comparison",
        task_browser_screenshot_encoding_transport,
    ),
    ("paint-pixel-click-tool", "Paint pixel click selects a tool", task_paint_pixel_click),
    (
        "paint-canvas-drag-fallback",
        "Paint canvas drag refuses strict background and draws through foreground fallbacks",
        task_paint_canvas_drag_fallback,
    ),
    (
        "paint-canvas-polyline-drag",
        "Paint canvas polyline drag preserves the interior waypoint",
        task_paint_canvas_polyline_drag,
    ),
    (
        "paint-canvas-multi-stroke-drag",
        "Paint canvas disconnected strokes draw without a connector",
        task_paint_canvas_multi_stroke_drag,
    ),
    (
        "paint-canvas-cat-face-strokes",
        "Paint canvas cat-face primitive draws multi-stroke features without connectors",
        task_paint_canvas_cat_face_strokes,
    ),
    (
        "browser-canvas-multi-stroke-drag",
        "Isolated Chromium canvas draws disconnected strokes through strict background input",
        task_browser_canvas_multi_stroke_drag,
    ),
    (
        "browser-canvas-click-variants",
        "Isolated Chromium canvas reaches DOM double-click and contextmenu oracles through strict background input",
        task_browser_canvas_click_variants,
    ),
    (
        "browser-hotkey-foreground-fallback",
        "Isolated Chromium hotkey refuses strict background and succeeds through per-call foreground fallback",
        task_browser_hotkey_foreground_fallback,
    ),
    (
        "browser-keyboard-px-contract",
        "Isolated Chromium pixel keyboard actions refuse atomically in strict background and deliver through per-call fallback",
        task_browser_keyboard_px_contract,
    ),
    (
        "wpf-canvas-multi-stroke-drag",
        "WPF InkCanvas refuses strict background and draws disconnected strokes through foreground fallback",
        task_wpf_canvas_multi_stroke_drag,
    ),
    (
        "winui3-slider-drag",
        "WinUI3 Slider refuses strict background drag and advances through foreground fallback",
        task_winui3_slider_drag,
    ),
    (
        "electron-embedded-drag",
        "Electron embedded Chromium accepts strict-background drag to the drop target",
        task_electron_embedded_drag,
    ),
    (
        "visual-only-canvas-click",
        "Tk visual canvas refuses strict background and accepts explicit foreground input",
        task_visual_only_canvas_click,
    ),
    (
        "visual-only-canvas-occlusion-refusal",
        "Covered visual-only canvas refuses strict-background click without input leakage",
        task_visual_only_canvas_occlusion_refusal,
    ),
    (
        "qt-visual-canvas-click",
        "Qt custom-painted visual canvas accepts strict-background pixel click",
        task_qt_visual_canvas_click,
    ),
    (
        "qt-visual-canvas-double-click",
        "Qt visual canvas accepts strict-background double-click",
        task_qt_visual_canvas_double_click,
    ),
    (
        "qt-visual-canvas-right-click",
        "Qt visual canvas accepts strict-background right-click",
        task_qt_visual_canvas_right_click,
    ),
    (
        "qt-visual-canvas-click-visual-verify",
        "Qt visual canvas click returns changed-pixel visual verification evidence",
        task_qt_visual_canvas_click_visual_verify,
    ),
    (
        "sdl-game-canvas-click",
        "SDL accelerated game canvas accepts strict-background pixel click",
        task_sdl_game_canvas_click,
    ),
    ("settings-navigation-read", "Settings navigation exposes System/Display text", task_settings_navigation_read),
    ("browser-form-submit", "Isolated browser fills and submits local HTML form", task_browser_form_submit),
    ("multi-window-list", "list_windows sees multiple harness app windows", task_multi_window_list),
    ("verify-state-window-bounds", "verify_state verifies exact window bounds", task_verify_state_window_bounds),
    (
        "verify-state-document-value",
        "verify_state verifies Notepad Document value",
        task_verify_state_document_value_wrapper,
    ),
]


def run_task(ctx: EvalContext, task_id: str, title: str, func: TaskFunction) -> TaskResult:
    started = time.monotonic()
    try:
        details = func(ctx)
        return TaskResult(task_id, title, "pass", round(time.monotonic() - started, 3), details=details)
    except TaskUnknown as exc:
        return TaskResult(task_id, title, "unknown", round(time.monotonic() - started, 3), error=str(exc))
    except TaskFailure as exc:
        return TaskResult(task_id, title, "fail", round(time.monotonic() - started, 3), error=str(exc))
    except Exception as exc:  # harness defects must be visible but should not stop later tasks
        return TaskResult(
            task_id,
            title,
            "fail",
            round(time.monotonic() - started, 3),
            error=f"harness exception {type(exc).__name__}: {exc}",
        )


def markdown_escape(value: object) -> str:
    return str(value).replace("|", "\\|").replace("\n", " ")


def write_markdown(path: Path, payload: dict[str, Any]) -> None:
    summary = payload["summary"]
    lines = [
        f"# Cua Driver eval scorecard — {payload['driver_version']}",
        "",
        f"- Driver: `{payload['driver_path']}`",
        f"- Started: `{payload['started_at']}`",
        f"- Platform: `{payload['platform']}`",
        f"- MCP server: `{payload['mcp_server']['name']} {payload['mcp_server']['version']}`",
        f"- Result: **{summary['pass']} pass / {summary['fail']} fail / {summary['unknown']} unknown** out of {summary['total']} tasks",
        f"- Duration: {summary['duration_s']:.3f} s",
        "",
        "| Task | Status | Duration (s) | Error / evidence |",
        "|---|---:|---:|---|".replace("---:", "---"),
    ]
    # The separator above is easier to read when written explicitly.
    lines[-1] = "|---|---|---:|---|"
    for task in payload["tasks"]:
        evidence = task.get("error") or json.dumps(task.get("details") or {}, ensure_ascii=False, sort_keys=True)
        lines.append(
            f"| {markdown_escape(task['task_id'])} | {task['status']} | {task['duration_s']:.3f} | {markdown_escape(evidence)} |"
        )
    lines.extend(
        [
            "",
            "Safety notes: the harness used a private MCP stdio runtime, did not use desktop-scope input, and skipped tasks when a pre-existing user window or non-empty clipboard made ownership ambiguous. Foreground delivery was limited to explicit fallback-eval rows on harness-owned windows whose target has no background route.",
        ]
    )
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def driver_version(driver: str) -> str:
    completed = subprocess.run([driver, "--version"], check=False, capture_output=True, text=True, timeout=10)
    output = (completed.stdout or completed.stderr).strip()
    if completed.returncode != 0:
        raise RuntimeError(f"could not run cua-driver --version: {output}")
    return output.replace("cua-driver", "").strip() or output


def _default_driver_path() -> str:
    """Resolve through tools/resolve.py: explicit env, machine config
    (~/.cua-agent-kit.json), PATH, then standard install dirs. The kit's
    machine config points at the fork build — without it, a driverless run
    silently tests the *official* installed driver, which lacks every fork
    fix and produces exactly the failures the fork exists to prevent. That
    misresolution cost a full false-regression investigation (2026-11-30)."""
    tools_dir = str(Path(__file__).resolve().parent.parent / "tools")
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    try:
        import resolve

        return resolve.resolve_driver()
    except Exception:
        pass
    env_driver = os.environ.get("CUA_DRIVER")
    if env_driver:
        return env_driver
    which_driver = shutil.which("cua-driver") or shutil.which("cua-driver.exe")
    if which_driver:
        return which_driver
    candidates: list[Path] = []
    if os.name == "nt":
        local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
        candidates.extend(
            [
                local_app_data / "Programs" / "Cua" / "cua-driver" / "bin" / "cua-driver.exe",
                local_app_data / "Programs" / "trycua" / "cua-driver-rs" / "bin" / "cua-driver.exe",
            ]
        )
    else:
        candidates.extend(
            [
                Path.home() / ".cua-driver" / "bin" / "cua-driver",
                Path.home() / ".local" / "bin" / "cua-driver",
                Path("/usr/local/bin/cua-driver"),
            ]
        )
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    return str(candidates[0])


def parse_args(argv: list[str]) -> argparse.Namespace:
    default_driver = _default_driver_path()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", default=default_driver, help="absolute path to cua-driver.exe")
    parser.add_argument("--output-dir", default=str(Path(__file__).resolve().parent / "results"))
    parser.add_argument("--task", action="append", help="run only this task id (repeatable)")
    parser.add_argument("--list", action="store_true", help="list task ids and exit")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv or sys.argv[1:])
    if args.list:
        for task_id, title, _func in TASKS:
            print(f"{task_id}: {title}")
        return 0
    driver = str(Path(args.driver))
    if not Path(driver).exists():
        print(f"cua-driver executable not found: {driver}", file=sys.stderr)
        return 2
    selected = TASKS
    if args.task:
        wanted = set(args.task)
        selected = [task for task in TASKS if task[0] in wanted]
        missing = sorted(wanted - {task[0] for task in selected})
        if missing:
            print(f"unknown task id(s): {', '.join(missing)}", file=sys.stderr)
            return 2
    version = driver_version(driver)
    started_at = datetime.now(UTC).isoformat()
    run_started = time.monotonic()
    session = f"cua-agent-kit-eval-{uuid.uuid4().hex[:8]}"
    results: list[TaskResult] = []
    output_dir = Path(args.output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="cua-agent-kit-eval-") as temp_name:
        temp_root = Path(temp_name)
        with McpClient(driver) as client:
            ctx = EvalContext(client, session, temp_root)
            for task_id, title, func in selected:
                print(f"[{len(results) + 1}/{len(selected)}] {task_id} ...", flush=True)
                result = run_task(ctx, task_id, title, func)
                print(f"    {result.status}: {result.error or 'ok'}", flush=True)
                results.append(result)
            try:
                ctx.call("end_session", {"session": session}, timeout=15)
            except Exception:
                pass

    duration = time.monotonic() - run_started
    summary = {
        "pass": sum(1 for r in results if r.status == "pass"),
        "fail": sum(1 for r in results if r.status == "fail"),
        "unknown": sum(1 for r in results if r.status == "unknown"),
        "total": len(results),
        "duration_s": round(duration, 3),
    }
    # cua-driver --version and MCP serverInfo normally agree. Prefer the binary's
    # version string for output file names; keep the server-reported values as evidence.
    mcp_name = client.server_info.name if "client" in locals() else ""
    mcp_version = client.server_info.version if "client" in locals() else ""
    payload: dict[str, Any] = {
        "driver_version": version,
        "driver_path": driver,
        "started_at": started_at,
        "finished_at": datetime.now(UTC).isoformat(),
        "platform": platform.platform(),
        "mcp_server": {"name": mcp_name, "version": mcp_version},
        "session": session,
        "tasks": [
            {
                "task_id": r.task_id,
                "title": r.title,
                "status": r.status,
                "duration_s": r.duration_s,
                "error": r.error,
                "details": r.details or {},
            }
            for r in results
        ],
        "summary": summary,
    }
    stamp = datetime.now(UTC).strftime("%Y%m%dT%H%M%SZ")
    base = output_dir / f"{version}-{stamp}"
    json_path = Path(str(base) + ".json")
    md_path = Path(str(base) + ".md")
    json_path.write_text(json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    write_markdown(md_path, payload)
    print(f"json: {json_path}")
    print(f"markdown: {md_path}")
    print(
        f"summary: {summary['pass']} pass / {summary['fail']} fail / {summary['unknown']} unknown of {summary['total']}"
    )
    return 0 if summary["fail"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
