#!/usr/bin/env python3
"""cua_preflight — non-launching hybrid channel & environment readiness report.

Implements the read-only install/runtime channel discovery principles from
docs/hybrid/pairing-with-cua-plus.md without launching any heavy desktop apps
or editing user configuration files.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any


def _load_resolvers() -> tuple[Any, Any]:
    tools_dir = str(Path(__file__).resolve().parent)
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    from resolve import resolve_agent_browser_cmd, resolve_driver

    return resolve_driver, resolve_agent_browser_cmd


def _run_version(cmd: list[str]) -> str:
    try:
        cp = subprocess.run([*cmd, "--version"], check=False, capture_output=True, text=True, timeout=8)
        out = (cp.stdout or cp.stderr).strip()
        return out.splitlines()[0] if out else f"exit {cp.returncode}"
    except Exception as exc:
        return f"error: {exc}"


def _detect_driver_flavor(driver_path: str) -> str:
    try:
        cp = subprocess.run(
            [driver_path, "describe", "get_window_state"],
            check=False,
            capture_output=True,
            text=True,
            timeout=8,
        )
        text = cp.stdout + "\n" + cp.stderr
        if '"detail"' in text and '"drill"' in text:
            return "cua-plus"
        return "official"
    except Exception:
        return "unknown"


def _detect_git() -> dict[str, Any]:
    git = shutil.which("git")
    source = "PATH" if git else None
    if not git and os.name == "nt":
        local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
        gh_desktop = local_app_data / "GitHubDesktop"
        if gh_desktop.is_dir():
            hits = sorted(gh_desktop.glob("app-*/resources/app/git/cmd/git.exe"), reverse=True)
            if hits:
                git = str(hits[0])
                source = "GitHubDesktop"
    gh = shutil.which("gh")
    return {
        "git": git,
        "git_source": source,
        "gh": gh,
    }


def _detect_fusion360() -> dict[str, Any]:
    local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
    app_data = Path(os.environ.get("APPDATA") or (Path.home() / "AppData" / "Roaming"))
    prod = local_app_data / "Autodesk" / "webdeploy" / "production"
    exes = sorted(prod.glob("*/Fusion360.exe")) if prod.is_dir() else []
    pythons = sorted(prod.glob("*/Python/python.exe")) if prod.is_dir() else []
    api_root = app_data / "Autodesk" / "Autodesk Fusion 360" / "API"
    defs_dir = api_root / "Python" / "defs" / "adsk"
    scripts_dir = api_root / "Scripts"
    mcp_manifest = api_root / "AddIns" / "Fusion360MCP" / "Fusion360MCP.manifest"

    if not exes and not defs_dir.is_dir():
        return {"status": "not-detected", "evidence": {}, "recommendation": "Fusion 360 not found on this host."}

    evidence: dict[str, Any] = {
        "executable": str(exes[-1]) if exes else None,
        "bundled_python": str(pythons[-1]) if pythons else None,
        "api_defs": str(defs_dir) if defs_dir.is_dir() else None,
        "scripts_dir": str(scripts_dir) if scripts_dir.is_dir() else None,
        "fusion360_mcp_addin": str(mcp_manifest) if mcp_manifest.is_file() else None,
    }
    if mcp_manifest.is_file():
        status = "native-needs-setup"
        rec = "Fusion360MCP add-in found; start it inside Fusion and verify MCP SDK <2 compatibility."
    elif defs_dir.is_dir() and scripts_dir.is_dir():
        status = "native-ready"
        rec = "Fusion Python API (adsk.core/adsk.fusion) and Scripts folder ready for native script/add-in hybrid automation."
    else:
        status = "cu-only"
        rec = "Fusion detected without local API defs; use cua-driver CU lane."
    return {"status": status, "evidence": evidence, "recommendation": rec}


def _detect_simple_app(
    paths: list[Path],
    which_names: list[str],
    native_note: str,
    cu_note: str,
    *,
    has_builtin_native: bool = False,
) -> dict[str, Any]:
    found = next((str(p) for p in paths if p.exists()), None)
    if not found:
        for name in which_names:
            w = shutil.which(name)
            if w:
                found = w
                break
    if not found:
        return {"status": "not-detected", "evidence": {}, "recommendation": "Application not detected."}
    return {
        "status": "native-ready" if has_builtin_native else "cu-only",
        "evidence": {"path": found},
        "recommendation": native_note if has_builtin_native else cu_note,
    }


def collect_preflight() -> dict[str, Any]:
    resolve_driver, resolve_agent_browser_cmd = _load_resolvers()
    driver_info: dict[str, Any]
    try:
        drv = resolve_driver()
        driver_info = {
            "installed": True,
            "path": drv,
            "version": _run_version([drv]),
            "flavor": _detect_driver_flavor(drv),
        }
    except FileNotFoundError as exc:
        driver_info = {"installed": False, "error": str(exc)}

    ab_info: dict[str, Any]
    try:
        ab_cmd = resolve_agent_browser_cmd()
        ab_info = {
            "installed": True,
            "command": ab_cmd,
            "version": _run_version(ab_cmd),
        }
    except FileNotFoundError as exc:
        ab_info = {"installed": False, "error": str(exc)}

    pf = Path(os.environ.get("ProgramFiles") or r"C:\Program Files")
    pf86 = Path(os.environ.get("ProgramFiles(x86)") or r"C:\Program Files (x86)")
    apps = {
        "fusion360": _detect_fusion360(),
        "excel": _detect_simple_app(
            [
                pf / "Microsoft Office" / "root" / "Office16" / "EXCEL.EXE",
                pf86 / "Microsoft Office" / "root" / "Office16" / "EXCEL.EXE",
            ],
            ["excel"],
            "Excel COM object model available alongside cua-driver.",
            "Excel detected.",
            has_builtin_native=(os.name == "nt"),
        ),
        "solidworks": _detect_simple_app(
            [pf / "SOLIDWORKS Corp" / "SOLIDWORKS" / "SLDWORKS.exe"],
            ["SLDWORKS"],
            "SolidWorks COM ProgID available alongside cua-driver.",
            "SolidWorks detected.",
            has_builtin_native=(os.name == "nt"),
        ),
        "blender": _detect_simple_app(
            [pf / "Blender Foundation" / "Blender 4.2" / "blender.exe"],
            ["blender"],
            "Blender Python API built in; MCP requires add-on setup.",
            "Blender detected; use CU or configure Blender MCP.",
        ),
        "kicad": _detect_simple_app(
            [pf / "KiCad" / "9.0" / "bin" / "kicad-cli.exe"],
            ["kicad-cli", "kicad"],
            "KiCad CLI/IPC available when enabled in Preferences > Plugins.",
            "KiCad detected.",
        ),
        "chromium": _detect_simple_app(
            [
                pf / "Google" / "Chrome" / "Application" / "chrome.exe",
                pf86 / "Microsoft" / "Edge" / "Application" / "msedge.exe",
            ],
            ["chrome", "chromium", "msedge", "google-chrome"],
            "Use agent-browser for DOM work and cua-driver typed browser tools for OS-window chrome.",
            "Chromium browser detected.",
            has_builtin_native=True,
        ),
    }

    return {
        "cua_driver": driver_info,
        "agent_browser": ab_info,
        "apps": apps,
        "git": _detect_git(),
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Non-launching Cua+ preflight and hybrid channel detector.")
    ap.add_argument("--json", action="store_true", dest="as_json", help="emit JSON report")
    args = ap.parse_args()

    report = collect_preflight()
    if args.as_json:
        print(json.dumps(report, indent=2))
        return

    drv = report["cua_driver"]
    if drv.get("installed"):
        print(f"cua-driver    : {drv['version']} [{drv['flavor']}] ({drv['path']})")
    else:
        print(f"cua-driver    : MISSING ({drv.get('error')})")

    ab = report["agent_browser"]
    if ab.get("installed"):
        print(f"agent-browser : {ab['version']} ({' '.join(ab['command'])})")
    else:
        print("agent-browser : not installed (optional DOM lane)")

    git_info = report["git"]
    print(f"git           : {git_info['git'] or 'not found'} ({git_info['git_source'] or 'none'})")
    print(f"gh            : {git_info['gh'] or 'not found'}")
    print("")
    print("Hybrid channels (read-only detection, no apps launched):")
    for app, info in report["apps"].items():
        print(f"  {app:12s} {info['status']:18s} {info['recommendation']}")


if __name__ == "__main__":
    main()
