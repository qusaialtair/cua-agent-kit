"""Live V2-5 cascade proof: L0 browser extraction + cua-s1-forms tiny scorer.

Compares a direct agent-browser loop with a cascade loop where the frontier
model does not inspect or decide each micro-action. The tiny scorer runs locally
on CPU and chooses fill/click/skip decisions; agent-browser is only the action
lane. This is a proof prototype, not a claim of broad form-domain coverage.
"""

from __future__ import annotations

import argparse
import functools
import http.server
import json
import os
import re
import shutil
import socketserver
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

EVAL_DIR = Path(__file__).resolve().parent


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args: object) -> None:
        pass


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


def resolve_ab_cmd(agent_browser: str | None = None, node_root: str | None = None) -> list[str]:
    tools_dir = str(EVAL_DIR.parent / "tools")
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    try:
        from resolve import resolve_agent_browser_cmd

        return resolve_agent_browser_cmd(agent_browser, node_root=node_root)
    except ImportError:
        pass

    explicit = agent_browser or os.environ.get("CUA_AGENT_BROWSER")
    if explicit:
        path = Path(explicit)
        if not path.is_file():
            raise FileNotFoundError(f"agent-browser not found: {path}")
        return ["node", str(path)] if path.suffix.lower() in {".js", ".mjs", ".cjs"} else [str(path)]

    if node_root:
        cli = Path(node_root) / "node_modules" / "agent-browser" / "bin" / "agent-browser.js"
        if cli.is_file():
            return ["node", str(cli)]
        raise FileNotFoundError(f"agent-browser.js not found under --node-root: {cli}")

    which = shutil.which("agent-browser")
    if which:
        return [which]

    local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
    standalone = local_app_data / "Programs" / "agent-browser" / "agent-browser.exe"
    if standalone.is_file():
        return [str(standalone)]

    env_root = os.environ.get("CUA_BROWSER_NODE_ROOT")
    if env_root:
        cli = Path(env_root) / "node_modules" / "agent-browser" / "bin" / "agent-browser.js"
        if cli.is_file():
            return ["node", str(cli)]

    raise FileNotFoundError("agent-browser not found; pass --agent-browser, --node-root, or install on PATH")


def serve_fixtures() -> tuple[Server, threading.Thread, str]:
    srv = Server(("127.0.0.1", 0), functools.partial(Quiet, directory=str(EVAL_DIR / "fixtures")))
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, th, f"http://127.0.0.1:{srv.server_address[1]}/form.html"


def ab(ab_cmd: list[str], args: list[str], session: str) -> str:
    cp = subprocess.run(
        [*ab_cmd, *args, "--session", session],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if cp.returncode:
        raise RuntimeError((cp.stderr + cp.stdout).strip()[:600])
    return cp.stdout


def parse_interactive_snapshot(text: str) -> list[dict]:
    rows = []
    for line in text.splitlines():
        m = re.match(r'\s*- (textbox|button|checkbox) "([^"]+)" \[ref=(e\d+)\](?::\s*(.*))?$', line)
        if not m:
            continue
        role, label, ref, value = m.groups()
        rows.append({"role": role, "label": label, "ref": ref, "value": value or ""})
    return rows


def load_scorer(cua_s1_src: str, checkpoint: str):
    sys.path.insert(0, str(Path(cua_s1_src).resolve()))
    import torch
    from cua_s1.model import load_checkpoint

    started = time.perf_counter()
    model, collator, config = load_checkpoint(checkpoint, "cpu")
    load_ms = (time.perf_counter() - started) * 1000
    return torch, model, collator, config, load_ms


def score_elements(torch, model, collator, schema, form_title, candidates, entities):
    from cua_s1.model import ChoiceExample

    rows = []
    input_bytes = 0
    for candidate in candidates:
        role = {"textbox": "Edit", "button": "Button", "checkbox": "CheckBox"}[candidate["role"]]
        element = schema.Element(role, candidate["label"], candidate["value"])
        candidate["element"] = element
        options = tuple(schema.render_options(entities))
        context = schema.render_context(form_title, element)
        rows.append(ChoiceExample(context, options, 0))
        input_bytes += len(context.encode()) + sum(len(option.encode()) for option in options)
    batch = collator(rows)
    started = time.perf_counter()
    with torch.inference_mode():
        probabilities = model(batch).softmax(-1)
    inference_ms = (time.perf_counter() - started) * 1000
    decisions = []
    for candidate, probs in zip(candidates, probabilities):
        index = int(probs.argmax())
        action, entity_index = schema.decode(index, entities)
        decisions.append(
            {
                "ref": candidate["ref"],
                "role": candidate["role"],
                "label": candidate["label"],
                "element": candidate["element"],
                "action": action,
                "entity_index": entity_index,
                "confidence": float(probs[index]),
            }
        )
    return decisions, inference_ms, input_bytes


def direct_run(ab_cmd: list[str], url: str, run_id: int) -> dict:
    session = f"v25direct{run_id}{int(time.time() * 1000) % 100000}"
    expected = "submitted name=Ada; message=cua-browser-check"
    try:
        ab(ab_cmd, ["open", url], session)
        snap = ab(ab_cmd, ["snapshot", "-i"], session)
        rows = parse_interactive_snapshot(snap)
        refs = {row["label"]: row["ref"] for row in rows}
        receipt_bytes = 0
        receipt_bytes += len(ab(ab_cmd, ["fill", "@" + refs["Name"], "Ada"], session).encode())
        receipt_bytes += len(ab(ab_cmd, ["fill", "@" + refs["Message"], "cua-browser-check"], session).encode())
        receipt_bytes += len(ab(ab_cmd, ["click", "@" + refs["Submit eval form"]], session).encode())
        final = ab(ab_cmd, ["snapshot"], session)
        ok = expected in final
        return {
            "status": "pass" if ok else "fail",
            "decision_snapshot_bytes": len(snap.encode()),
            "verification_snapshot_bytes": len(final.encode()),
            "snapshot_bytes": len(snap.encode()) + len(final.encode()),
            "action_receipt_bytes": receipt_bytes,
            "candidate_count": len(rows),
            "error": "" if ok else "final snapshot missing exact result",
        }
    finally:
        try:
            ab(ab_cmd, ["close"], session)
        except Exception:
            pass


def cascade_run(ab_cmd: list[str], url: str, run_id: int, scorer, entities, threshold: float) -> dict:
    torch, model, collator, _config, schema = scorer
    session = f"v25cascade{run_id}{int(time.time() * 1000) % 100000}"
    expected = "submitted name=Ada; message=cua-browser-check"
    try:
        ab(ab_cmd, ["open", url], session)
        snap = ab(ab_cmd, ["snapshot", "-i"], session)
        candidates = parse_interactive_snapshot(snap)
        decisions, inference_ms, scorer_input_bytes = score_elements(
            torch, model, collator, schema, "Cua Driver eval form", candidates, entities
        )
        chosen = [d for d in decisions if d["action"] != "skip" and d["confidence"] >= threshold]
        escalated = [
            {"label": d["label"], "action": d["action"], "confidence": round(d["confidence"], 4)}
            for d in decisions
            if d["action"] != "skip" and d["confidence"] < threshold
        ]
        chosen.sort(key=lambda d: {"fill": 0, "check": 1, "click": 2}.get(d["action"], 9))
        executed = []
        for decision in chosen:
            if decision["action"] == "fill" and decision["entity_index"] is not None:
                value = entities[decision["entity_index"]].value
                ab(ab_cmd, ["fill", "@" + decision["ref"], value], session)
                executed.append(
                    {"action": "fill", "label": decision["label"], "confidence": round(decision["confidence"], 4)}
                )
            elif decision["action"] == "click" and "submit" in decision["label"].casefold():
                ab(ab_cmd, ["click", "@" + decision["ref"]], session)
                executed.append(
                    {"action": "click", "label": decision["label"], "confidence": round(decision["confidence"], 4)}
                )
        final = ab(ab_cmd, ["snapshot"], session)
        ok = expected in final
        decision_summary = json.dumps(executed, separators=(",", ":"))
        verification_report = "verified exact submit result" if ok else "verification failed"
        return {
            "status": "pass" if ok else "fail",
            "extraction_snapshot_bytes": len(snap.encode()),
            "verification_snapshot_bytes": len(final.encode()),
            "snapshot_bytes": len(snap.encode()) + len(final.encode()),
            "candidate_count": len(candidates),
            "scorer_input_bytes": scorer_input_bytes,
            "inference_ms": round(inference_ms, 3),
            "decisions": [
                {
                    k: (round(v, 4) if k == "confidence" else v)
                    for k, v in d.items()
                    if k in {"label", "role", "action", "entity_index", "confidence"}
                }
                for d in decisions
            ],
            "executed": executed,
            "escalated": escalated,
            "decision_summary_bytes": len(decision_summary.encode()),
            "verification_report_bytes": len(verification_report.encode()),
            "error": "" if ok else "final snapshot missing exact result",
        }
    finally:
        try:
            ab(ab_cmd, ["close"], session)
        except Exception:
            pass


def summarize(rows: list[dict]) -> dict:
    ok = [r for r in rows if r["status"] == "pass"]
    out: dict = {"runs": rows, "passes": len(ok)}
    if ok:
        out["median_duration_s"] = round(statistics.median(r["duration_s"] for r in ok), 3)
        for key in [
            "snapshot_bytes",
            "scorer_input_bytes",
            "inference_ms",
            "decision_snapshot_bytes",
            "decision_summary_bytes",
        ]:
            vals = [r[key] for r in ok if key in r]
            if vals:
                out["median_" + key] = round(statistics.median(vals), 3)
    return out


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--agent-browser", help="Path to standalone agent-browser executable or CLI script")
    ap.add_argument("--node-root", help="Directory containing node_modules/agent-browser")
    ap.add_argument("--cua-s1-src", required=True, help="Path to libs/cua-s1/python/src")
    ap.add_argument("--checkpoint", required=True, help="cua-s1-forms safetensors path")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--threshold", type=float, default=0.5)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    ab_cmd = resolve_ab_cmd(args.agent_browser, args.node_root)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    sys.path.insert(0, str(Path(args.cua_s1_src).resolve()))
    import cua_s1.schema as schema
    from cua_s1.schema import Entity

    torch, model, collator, config, load_ms = load_scorer(args.cua_s1_src, args.checkpoint)
    entities = [Entity("Name", "Ada"), Entity("Message", "cua-browser-check")]
    srv, th, url = serve_fixtures()
    direct_rows: list[dict] = []
    cascade_rows: list[dict] = []
    try:
        for i in range(args.runs):
            for rows, fn in (
                (direct_rows, lambda idx=i: direct_run(ab_cmd, url, idx)),
                (
                    cascade_rows,
                    lambda idx=i: cascade_run(
                        ab_cmd, url, idx, (torch, model, collator, config, schema), entities, args.threshold
                    ),
                ),
            ):
                started = time.monotonic()
                try:
                    row = fn()
                except Exception as exc:
                    row = {"status": "fail", "error": f"{type(exc).__name__}: {str(exc)[:500]}"}
                row["duration_s"] = round(time.monotonic() - started, 3)
                rows.append(row)
    finally:
        srv.shutdown()
        srv.server_close()
        th.join(timeout=2)

    # Proxy metric, not an API meter: bytes a frontier agent would need to see.
    # Direct includes the decision snapshot, action receipts, verification snapshot,
    # and this fixed task specification. Cascade includes only the task spec,
    # compact executed-decision summary, and final verification report; extraction
    # and scorer bytes are reported separately rather than hidden.
    task_spec = "Fill Name=Ada and Message=cua-browser-check in the local form, submit it, and verify the exact result."
    task_bytes = len(task_spec.encode())
    for row in direct_rows:
        if row["status"] == "pass":
            row["frontier_input_bytes_est"] = (
                task_bytes
                + row.get("decision_snapshot_bytes", 0)
                + row.get("verification_snapshot_bytes", 0)
                + row.get("action_receipt_bytes", 0)
            )
    for row in cascade_rows:
        if row["status"] == "pass":
            row["frontier_input_bytes_est"] = (
                task_bytes + row.get("decision_summary_bytes", 0) + row.get("verification_report_bytes", 0)
            )
    result = {
        "proof": "V2-5 L0 extraction + cua-s1-forms cascade on local form",
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "task_spec_bytes": task_bytes,
        "threshold": args.threshold,
        "model": {
            "checkpoint": args.checkpoint,
            "config": config,
            "load_ms": round(load_ms, 1),
            "parameter_count": 706048,
            "device": "cpu",
        },
        "direct": summarize(direct_rows),
        "cascade": summarize(cascade_rows),
    }
    for key in ("direct", "cascade"):
        vals = [r["frontier_input_bytes_est"] for r in result[key]["runs"] if r.get("frontier_input_bytes_est")]
        if vals:
            result[key]["median_frontier_input_bytes_est"] = round(statistics.median(vals), 1)
    if "median_frontier_input_bytes_est" in result["direct"] and "median_frontier_input_bytes_est" in result["cascade"]:
        result["frontier_byte_reduction"] = round(
            1
            - result["cascade"]["median_frontier_input_bytes_est"]
            / result["direct"]["median_frontier_input_bytes_est"],
            4,
        )
    (out / "cascade-form-proof.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
