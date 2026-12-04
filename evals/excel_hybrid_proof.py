"""Owned-scratch Excel COM+CUA bidirectional proof."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

EVAL_DIR = Path(__file__).resolve().parent


def resolve_driver_path(explicit: str | None = None) -> str:
    tools_dir = str(EVAL_DIR.parent / "tools")
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    try:
        from resolve import resolve_driver

        return resolve_driver(explicit)
    except ImportError:
        pass

    candidate = explicit or os.environ.get("CUA_DRIVER")
    if candidate:
        if Path(candidate).is_file():
            return str(Path(candidate).resolve())
        raise FileNotFoundError(f"cua-driver not found: {candidate}")
    which = shutil.which("cua-driver")
    if which:
        return which
    local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
    for path in (
        local_app_data / "Programs" / "Cua" / "cua-driver" / "bin" / "cua-driver.exe",
        local_app_data / "Programs" / "trycua" / "cua-driver-rs" / "bin" / "cua-driver.exe",
    ):
        if path.is_file():
            return str(path)
    raise FileNotFoundError("cua-driver not found; pass --driver or set CUA_DRIVER")


def excel_running() -> bool:
    cp = subprocess.run(
        ["tasklist", "/FI", "IMAGENAME eq EXCEL.EXE", "/NH"],
        check=False,
        capture_output=True,
        text=True,
        timeout=10,
    )
    return "EXCEL.EXE" in cp.stdout.upper()


def main() -> None:
    if str(EVAL_DIR) not in sys.path:
        sys.path.insert(0, str(EVAL_DIR))
    from cua_mcp import McpClient, content_text, structured, tool_error_text, tool_ok
    from run import EvalContext, list_app_windows

    parser = argparse.ArgumentParser(
        description="Owned-scratch Excel COM+CUA bidirectional proof. Refuses to run if Excel is already open."
    )
    parser.add_argument("--driver", help="Path to cua-driver executable (or set CUA_DRIVER)")
    parser.add_argument(
        "--out", default=str(EVAL_DIR / "results" / "v2-3-excel-hybrid"), help="Evidence/output directory"
    )
    args = parser.parse_args()

    driver = resolve_driver_path(args.driver)
    root = Path(args.out).resolve()
    root.mkdir(parents=True, exist_ok=True)
    com_ps1 = EVAL_DIR / "excel_hybrid_com.ps1"
    create_ps1 = EVAL_DIR / "create_excel_scratch_xlsx.ps1"
    out_path = root / "hybrid-excel-proof.json"
    session = "v23-excel-proof"
    stamp = str(int(time.time()))
    api_marker = "API-TO-CU-" + stamp
    cu_marker = "CU-TO-API-" + stamp
    set_marker = "SET-ONLY-" + stamp

    def com(action: str, value: str = "", timeout: int = 30) -> dict:
        out_file = root / f"com-{action}.json"
        cmd = [
            "powershell",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            str(com_ps1),
            "-Action",
            action,
            "-OutFile",
            str(out_file),
        ]
        if value:
            cmd += ["-Value", value]
        last = None
        for _ in range(12):
            cp = subprocess.run(cmd, check=False, capture_output=True, text=True, timeout=timeout)
            if cp.returncode == 0 and out_file.exists():
                return json.loads(out_file.read_text(encoding="utf-8"))
            last = (cp.stderr or cp.stdout).strip()
            time.sleep(0.8)
        raise AssertionError(f"COM {action} failed: {last}")

    def close_excel() -> None:
        subprocess.run(
            ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(com_ps1), "-Action", "close"],
            check=False,
            capture_output=True,
            timeout=20,
        )

    if excel_running():
        raise SystemExit(
            "refusing Excel hybrid proof: an Excel process already exists; "
            "close all Excel windows so the proof owns the instance"
        )

    scratch = root / "hybrid-proof-scratch.xlsx"
    scratch.unlink(missing_ok=True)
    create = subprocess.run(
        [
            "powershell",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            str(create_ps1),
            "-Path",
            str(scratch),
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=45,
    )
    if create.returncode != 0 or not scratch.exists():
        raise AssertionError("could not create scratch xlsx: " + (create.stderr or create.stdout))
    subprocess.Popen(["cmd", "/c", "start", "", "excel.exe", str(scratch)], shell=False)
    client = McpClient(driver)
    client.start()
    evidence: dict = {
        "markers": {"api": api_marker, "cu": cu_marker, "set_only": set_marker},
        "driver": driver,
        "driver_sha256": hashlib.sha256(Path(driver).read_bytes()).hexdigest(),
        "ownership": {
            "preflight_no_excel_process": True,
            "agent_created_scratch_workbook": str(scratch),
            "proof_closes_only_owned_instance": True,
        },
    }
    try:
        with tempfile.TemporaryDirectory() as td:
            ctx = EvalContext(client, session, Path(td))
            wins = []
            deadline = time.time() + 25
            last_id = None
            stable_reads = 0
            while time.time() < deadline:
                wins = list_app_windows(ctx, "Excel")
                if wins:
                    current_id = int(wins[0]["window_id"])
                    stable_reads = stable_reads + 1 if current_id == last_id else 0
                    last_id = current_id
                    if stable_reads >= 2:
                        break
                time.sleep(0.8)
            if not wins:
                raise AssertionError("Excel window did not appear")
            w = wins[0]
            base = {"pid": int(w["pid"]), "window_id": int(w["window_id"]), "session": session}
            evidence["window"] = {"pid": base["pid"], "window_id": base["window_id"], "title": w.get("title")}

            def read_elements() -> list[dict]:
                r = ctx.call(
                    "get_window_state",
                    {
                        **base,
                        "include_screenshot": False,
                        "full_output": True,
                        "max_elements": 1200,
                        "timeout_ms": 10000,
                    },
                    timeout=35,
                )
                if not tool_ok(r):
                    detail = (content_text(r) or tool_error_text(r) or json.dumps(r))[:500]
                    raise AssertionError("Excel read failed: " + detail)
                return structured(r).get("elements") or []

            def cell(label: str) -> dict | None:
                return next(
                    (e for e in read_elements() if e.get("label") == label and e.get("role") == "DataItem"),
                    None,
                )

            # Direction 1: native COM mutates the workbook; CU verifies exact visible UIA state.
            evidence["com_write"] = com("write_a1", api_marker)
            time.sleep(0.7)
            a1 = cell("A1")
            evidence["direction1"] = {
                "cell": a1,
                "pass": bool(a1 and a1.get("value") == api_marker and a1.get("selected") is True),
            }

            # Formula/formatting semantics: COM exposes Formula/Value2/Text distinctly; UIA exposes presentation.
            sem = com("write_semantics")
            time.sleep(0.7)
            b1 = cell("B1")
            c1 = cell("C1")
            evidence["formula_format_semantics"] = {
                "com": sem,
                "uia_b1": b1,
                "uia_c1": c1,
                "b1_uia_matches_text": bool(b1 and b1.get("value") == sem.get("b1Text")),
                "c1_uia_matches_text": bool(c1 and c1.get("value") == sem.get("c1Text")),
            }
            evidence["formula_format_semantics"]["pass"] = (
                evidence["formula_format_semantics"]["b1_uia_matches_text"]
                and evidence["formula_format_semantics"]["c1_uia_matches_text"]
            )

            # Direction 2: CU clicks the cell and types into Excel; COM independently verifies committed workbook state.
            a2 = cell("A2")
            if not a2 or not a2.get("element_token"):
                raise AssertionError("A2 cell token missing")
            click = ctx.call("click", {**base, "element_token": a2["element_token"]}, timeout=20)
            time.sleep(0.4)
            typed = ctx.call("type_text", {**base, "text": cu_marker + "\r"}, timeout=20)
            time.sleep(1.0)
            scan_after_type = com("scan")
            uia_a2 = cell("A2")
            evidence["direction2"] = {
                "click_ok": tool_ok(click),
                "type_ok": tool_ok(typed),
                "click_effect": (structured(click) or {}).get("effect"),
                "type_effect": (structured(typed) or {}).get("effect"),
                "com_scan": scan_after_type,
                "uia_a2": uia_a2,
                "pass": f"R2C1={cu_marker}" in scan_after_type.get("cells", "")
                and bool(uia_a2 and uia_a2.get("value") == cu_marker),
            }

            # Negative/validation boundary: UIA ValuePattern on a grid DataItem can produce a convincing
            # same-channel readback without committing workbook state. This must stay documented.
            a4 = cell("A4")
            if not a4 or not a4.get("element_token"):
                raise AssertionError("A4 cell token missing")
            set_result = ctx.call(
                "set_value", {**base, "element_token": a4["element_token"], "value": set_marker}, timeout=20
            )
            time.sleep(0.6)
            uia_a4 = cell("A4")
            scan_after_set = com("scan")
            evidence["set_value_boundary"] = {
                "tool_ok": tool_ok(set_result),
                "effect": (structured(set_result) or {}).get("effect"),
                "uia_value": uia_a4.get("value") if uia_a4 else None,
                "com_cells": scan_after_set.get("cells", ""),
                "uia_shows_uncommitted_value": bool(
                    uia_a4 and uia_a4.get("value") == set_marker and set_marker not in scan_after_set.get("cells", "")
                ),
            }
            evidence["pass"] = (
                evidence["direction1"]["pass"]
                and evidence["formula_format_semantics"]["pass"]
                and evidence["direction2"]["pass"]
                and evidence["set_value_boundary"]["uia_shows_uncommitted_value"]
            )
            out_path.write_text(json.dumps(evidence, indent=2), encoding="utf-8")
            print(
                json.dumps(
                    {
                        k: evidence[k]
                        for k in [
                            "pass",
                            "direction1",
                            "formula_format_semantics",
                            "direction2",
                            "set_value_boundary",
                        ]
                    },
                    indent=2,
                )[:5000]
            )
            if not evidence["pass"]:
                raise SystemExit(1)
    finally:
        try:
            close_excel()
        finally:
            client.close()


if __name__ == "__main__":
    main()
