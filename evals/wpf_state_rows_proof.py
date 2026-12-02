import argparse
import json
import re
import subprocess
import time
import traceback
from pathlib import Path

from cua_mcp import McpClient, structured, tool_ok


def row_containing(tree: str, needle: str) -> str:
    return next((line.strip() for line in tree.splitlines() if needle in line), "")


def snapshot_tree(client: McpClient, pid: int, window_id: int) -> tuple[dict, str]:
    result = client.call(
        "get_window_state",
        {
            "pid": pid,
            "window_id": window_id,
            "include_accessibility_tree": True,
            "include_screenshot": False,
            "tree_format": "markdown",
            "max_elements": 500,
        },
        timeout=20,
    )
    if not tool_ok(result):
        raise RuntimeError("get_window_state failed for the WPF harness")
    data = structured(result)
    tree = str(data.get("tree_markdown") or "")
    if not tree:
        raise RuntimeError("get_window_state returned no tree_markdown")
    return data, tree


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--driver", required=True)
    parser.add_argument("--harness", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    proc = subprocess.Popen([args.harness])
    client = McpClient(args.driver)
    result: dict[str, object] = {"harness_pid": proc.pid}
    try:
        client.start()
        window_id = 0
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline and not window_id:
            rows = structured(client.call("list_windows", {"pid": proc.pid}, timeout=10)).get("windows") or []
            if rows:
                window_id = int(rows[0].get("window_id") or 0)
            if not window_id:
                time.sleep(0.2)
        if not window_id:
            raise RuntimeError("driver did not list the WPF harness window")
        front = client.call("bring_to_front", {"pid": proc.pid, "window_id": window_id}, timeout=15)
        if not tool_ok(front):
            raise RuntimeError("bring_to_front failed for the WPF harness")
        time.sleep(0.3)
        before_data, before_tree = snapshot_tree(client, proc.pid, window_id)
        checkbox_before = row_containing(before_tree, "id=chk-agreed")
        label_before = row_containing(before_tree, "id=lbl-chk-state")
        match = re.search(r"^- \[(\d+)\] .*id=chk-agreed", checkbox_before)
        if not match:
            raise RuntimeError(f"checkbox row missing actionable index or id: {checkbox_before}")
        if "selected=false" not in checkbox_before:
            raise RuntimeError(f"unchecked checkbox row lacks selected=false: {checkbox_before}")
        if not label_before:
            raise RuntimeError("display-only checkbox state label lacks id=lbl-chk-state")
        snapshot_id = str(before_data.get("snapshot_id") or "")
        if not snapshot_id:
            raise RuntimeError("snapshot_id missing")
        token = f"{snapshot_id}:{match.group(1)}"
        click = client.call(
            "click",
            {
                "pid": proc.pid,
                "window_id": window_id,
                "element_token": token,
                "delivery_mode": "foreground",
            },
            timeout=20,
        )
        if not tool_ok(click):
            raise RuntimeError("foreground checkbox click failed")
        time.sleep(0.4)
        _after_data, after_tree = snapshot_tree(client, proc.pid, window_id)
        checkbox_after = row_containing(after_tree, "id=chk-agreed")
        label_after = row_containing(after_tree, "id=lbl-chk-state")
        if "selected=true" not in checkbox_after:
            raise RuntimeError(f"checked checkbox row lacks selected=true: {checkbox_after}")
        if not label_after:
            raise RuntimeError("post-click display-only checkbox state label lacks id=lbl-chk-state")
        result.update(
            {
                "status": "pass",
                "window_id": window_id,
                "checkbox_before": checkbox_before,
                "checkbox_after": checkbox_after,
                "label_before": label_before,
                "label_after": label_after,
                "click_text": str((click.get("content") or [{}])[0].get("text") or ""),
            }
        )
        return 0
    except Exception as exc:
        result.update({"status": "fail", "error": str(exc), "traceback": traceback.format_exc()})
        return 1
    finally:
        try:
            client.close()
        except Exception:
            pass
        try:
            proc.terminate()
            proc.wait(timeout=2)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass
        out.write_text(json.dumps(result, indent=2), encoding="utf-8")


if __name__ == "__main__":
    raise SystemExit(main())
