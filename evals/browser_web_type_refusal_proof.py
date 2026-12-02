import argparse
import functools
import json
import threading
import time
import traceback
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from cua_mcp import McpClient, structured, tool_ok


class QuietHttpHandler(SimpleHTTPRequestHandler):
    def log_message(self, _format, *args):
        pass


def snapshot_elements(client: McpClient, pid: int, window_id: int) -> list[dict]:
    result = client.call(
        "get_window_state",
        {
            "pid": pid,
            "window_id": window_id,
            "include_accessibility_tree": True,
            "include_screenshot": False,
            "tree_format": "elements",
            "max_elements": 1000,
        },
        timeout=25,
    )
    if not tool_ok(result):
        raise RuntimeError("get_window_state failed for isolated browser")
    return structured(result).get("elements") or []


def editor_row(elements: list[dict]) -> dict:
    candidates = []
    for element in elements:
        role = str(element.get("role") or "").lower()
        label = " ".join(str(element.get(key) or "") for key in ("label", "name"))
        if element.get("in_web_content") and "edit" in role and element.get("element_token"):
            candidates.append(element)
            if "payload editor" in label.lower():
                return element
    if candidates:
        return candidates[0]
    roles = [(e.get("role"), e.get("label"), e.get("name"), e.get("in_web_content")) for e in elements[:80]]
    raise RuntimeError(f"payload editor not found in web content; first roles={roles}")


def fresh_editor(client: McpClient, pid: int, window_id: int) -> dict:
    deadline = time.monotonic() + 10
    last_error = None
    while time.monotonic() < deadline:
        try:
            return editor_row(snapshot_elements(client, pid, window_id))
        except Exception as exc:
            last_error = exc
            time.sleep(0.25)
    raise RuntimeError(str(last_error))


def browser_text(client: McpClient, target_id: str, tab_id: str, session: str) -> str:
    result = client.call(
        "get_browser_state",
        {"target_id": target_id, "tab_id": tab_id, "snapshot_format": "semantic_v2"},
        timeout=30,
        session=session,
    )
    if not tool_ok(result):
        raise RuntimeError("get_browser_state failed")
    return json.dumps(structured(result), ensure_ascii=False, sort_keys=True)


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
    session = f"web-type-refusal-{int(time.time() * 1000)}"
    client = McpClient(args.driver)
    raw_call = client.call

    def call_with_session(tool, arguments=None, *, timeout=30, session=None):
        arguments = dict(arguments or {})
        if session is not None:
            arguments.setdefault("session", session)
        return raw_call(tool, arguments, timeout=timeout)

    client.call = call_with_session
    result: dict[str, object] = {}
    try:
        client.start()
        prepare = client.call(
            "browser_prepare",
            {"allow_launch": True, "profile": {"mode": "isolated_new"}},
            timeout=70,
            session=session,
        )
        if not tool_ok(prepare):
            raise RuntimeError("browser_prepare failed")
        pid = int(structured(prepare).get("prepared_pid") or 0)
        if not pid:
            raise RuntimeError("browser_prepare returned no prepared_pid")
        window_id = 0
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline and not window_id:
            rows = structured(client.call("list_windows", {"pid": pid}, timeout=10, session=session)).get("windows") or []
            if rows:
                window_id = int(rows[0].get("window_id") or 0)
            if not window_id:
                time.sleep(0.2)
        if not window_id:
            raise RuntimeError("isolated browser window did not appear")
        bind = client.call("get_browser_state", {"pid": pid, "window_id": window_id}, timeout=30, session=session)
        if not tool_ok(bind):
            raise RuntimeError("get_browser_state bind failed")
        bind_data = structured(bind)
        target_id = str(bind_data.get("target_id") or "")
        tabs = bind_data.get("tabs") or []
        tab_id = str((tabs[0] or {}).get("tab_id") or "") if tabs else ""
        if not target_id or not tab_id:
            raise RuntimeError("browser binding did not expose target_id/tab_id")
        port = int(server.server_address[1])
        nav = client.call(
            "browser_navigate",
            {"target_id": target_id, "tab_id": tab_id, "url": f"http://127.0.0.1:{port}/web-type-refusal.html"},
            timeout=30,
            session=session,
        )
        if not tool_ok(nav):
            raise RuntimeError("browser_navigate failed")
        time.sleep(0.8)
        first = fresh_editor(client, pid, window_id)
        for value in ("seed", ""):
            assigned = client.call(
                "set_value",
                {
                    "pid": pid,
                    "window_id": window_id,
                    "element_token": first["element_token"],
                    "value": value,
                },
                timeout=20,
                session=session,
            )
            if not tool_ok(assigned):
                raise RuntimeError(f"explicit set_value {value!r} failed")
            first = fresh_editor(client, pid, window_id)
        initial_state_text = browser_text(client, target_id, tab_id, session)
        refused = client.call(
            "type_text",
            {
                "pid": pid,
                "window_id": window_id,
                "element_token": first["element_token"],
                "text": "typed-payload",
                "delivery_mode": "background",
            },
            timeout=20,
            session=session,
        )
        refused_structured = structured(refused)
        refusal_code = str(refused_structured.get("code") or (refused_structured.get("refusal") or {}).get("code") or "")
        if not refused.get("isError") or refusal_code != "background_unavailable":
            raise RuntimeError(f"strict web type_text did not refuse as background_unavailable: {refused}")
        after = fresh_editor(client, pid, window_id)
        after_value = str(after.get("value") or "")
        if after_value:
            raise RuntimeError(f"refused web type_text mutated the input value to {after_value!r}")
        refused_state_text = browser_text(client, target_id, tab_id, session)
        if "typed-payload" in refused_state_text or "payload=typed" in refused_state_text:
            raise RuntimeError("refused web type_text reached DOM state or input-event payload")
        assigned = client.call(
            "set_value",
            {
                "pid": pid,
                "window_id": window_id,
                "element_token": after["element_token"],
                "value": "assigned",
            },
            timeout=20,
            session=session,
        )
        if not tool_ok(assigned):
            raise RuntimeError("post-refusal explicit set_value failed")
        assigned_row = fresh_editor(client, pid, window_id)
        if str(assigned_row.get("value") or "") != "assigned":
            raise RuntimeError("post-refusal explicit set_value did not produce exact value")
        fallback = client.call(
            "type_text",
            {
                "pid": pid,
                "window_id": window_id,
                "element_token": assigned_row["element_token"],
                "text": "-fg",
                "allow_foreground_fallback": True,
            },
            timeout=25,
            session=session,
        )
        fallback_ok = tool_ok(fallback)
        final_text = browser_text(client, target_id, tab_id, session)
        fallback_payload = "payload=-fg" in final_text
        result.update(
            {
                "status": "pass" if fallback_ok and fallback_payload else "fail",
                "pid": pid,
                "window_id": window_id,
                "editor_before": {k: first.get(k) for k in ("role", "label", "value", "in_web_content", "actions")},
                "initial_state_contains_payload_empty": "payload=" in initial_state_text,
                "refusal_code": refusal_code,
                "after_refusal_value": after_value,
                "post_assignment_value": assigned_row.get("value"),
                "fallback_ok": fallback_ok,
                "fallback_payload_present": fallback_payload,
                "final_state_excerpt": final_text[-1200:],
            }
        )
        if not fallback_ok:
            result["error"] = "allow_foreground_fallback type_text did not use the real-input fallback"
            return 1
        if not fallback_payload:
            result["error"] = "foreground fallback text did not reach the input-event payload"
            return 1
        return 0
    except Exception as exc:
        result.update({"status": "fail", "error": str(exc), "traceback": traceback.format_exc()})
        return 1
    finally:
        try:
            client.call("end_session", {"session": session}, timeout=10, session=session)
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
