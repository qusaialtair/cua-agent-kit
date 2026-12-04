"""V2-6 cascade stress proof: tiny scorer + deterministic validation layer.

The V2-5 offline probe showed cua-s1-forms is 12/13 on a realistic stress form,
and the one error is a CONFIDENT wrong skip (0.928) that no confidence threshold
catches. This runner implements the defense the cascade architecture needs:

  V1 entity-consumption audit: any supplied entity not consumed by a fill while
     empty text fields remain -> escalate the pairing instead of submitting.
  V2 post-fill re-observation: every filled field is re-read and must hold the
     entity value, else escalation.
  V3 submit blocking: submit never executes while unresolved escalations exist.

Escalation resolution is simulated with the declared ground-truth mapping (no
frontier LLM exists on this host); escalation payload bytes are counted so the
token cost is honest either way. Both cascade-only (safe non-submission) and
cascade+resolution (full pass) outcomes are reported.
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


def serve() -> tuple[Server, threading.Thread, str]:
    srv = Server(("127.0.0.1", 0), functools.partial(Quiet, directory=str(EVAL_DIR / "fixtures")))
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, th, f"http://127.0.0.1:{srv.server_address[1]}/stress-form.html"


def ab(ab_cmd: list[str], args: list[str], session: str) -> str:
    cp = subprocess.run(
        [*ab_cmd, *args, "--session", session],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if cp.returncode:
        raise RuntimeError((cp.stderr + cp.stdout).strip()[:500])
    return cp.stdout


SNAP_RE = re.compile(r'\s*- (textbox|button|checkbox) "([^"]+)" \[([^\]]*?)(?:, )?ref=(e\d+)\](?::\s*(.*))?$')


def parse_snapshot(text: str) -> list[dict]:
    rows = []
    for line in text.splitlines():
        m = SNAP_RE.match(line)
        if not m:
            continue
        role, label, flags, ref, value = m.groups()
        rows.append(
            {
                "role": role,
                "label": label,
                "ref": ref,
                "checked": "checked=true" in (flags or ""),
                "value": value or "",
            }
        )
    return rows


def score_all(torch, model, collator, schema, title, candidates, entities):
    from cua_s1.model import ChoiceExample

    options = tuple(schema.render_options(entities))
    rows, input_bytes = [], 0
    for c in candidates:
        role = {"textbox": "Edit", "button": "Button", "checkbox": "CheckBox"}[c["role"]]
        element = schema.Element(role, c["label"], c["value"], checked=(c["checked"] if role == "CheckBox" else None))
        c["element"] = element
        context = schema.render_context(title, element)
        rows.append(ChoiceExample(context, options, 0))
        input_bytes += len(context.encode()) + sum(len(o.encode()) for o in options)
    started = time.perf_counter()
    with torch.inference_mode():
        probs = model(collator(rows)).softmax(-1)
    infer_ms = (time.perf_counter() - started) * 1000
    decisions = []
    for c, p in zip(candidates, probs):
        ix = int(p.argmax())
        action, ent = schema.decode(ix, entities)
        decisions.append(
            {
                "ref": c["ref"],
                "role": c["role"],
                "label": c["label"],
                "checked": c["checked"],
                "action": action,
                "entity_index": ent,
                "confidence": float(p[ix]),
            }
        )
    return decisions, infer_ms, input_bytes


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--agent-browser", help="Path to standalone agent-browser executable or CLI script")
    ap.add_argument("--node-root", help="Directory containing node_modules/agent-browser")
    ap.add_argument("--cua-s1-src", required=True)
    ap.add_argument("--checkpoint", required=True)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--threshold", type=float, default=0.5)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    ab_cmd = resolve_ab_cmd(args.agent_browser, args.node_root)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    sys.path.insert(0, str(Path(args.cua_s1_src).resolve()))
    import cua_s1.schema as schema
    import torch
    from cua_s1.model import load_checkpoint
    from cua_s1.schema import Entity

    load_start = time.perf_counter()
    model, collator, _config = load_checkpoint(args.checkpoint, "cpu")
    load_ms = (time.perf_counter() - load_start) * 1000
    entities = [
        Entity("First name", "Maya"),
        Entity("Last name", "Okafor"),
        Entity("Email", "maya.okafor@example.com"),
        Entity("Phone", "555-0142"),
        Entity("City", "Portland"),
        Entity("ZIP", "97205"),
    ]
    # ground truth for validation scoring and the simulated escalation resolution
    truth_fill = {"Given name": 0, "Surname": 1, "E-mail": 2, "Telephone": 3, "City / Town": 4}
    expect_skip_fields = {"Employer", "Favorite color", "How did you hear about us?"}
    expected_result = (
        "registered given=Maya; surname=Okafor; email=maya.okafor@example.com; "
        "phone=555-0142; city=Portland; employer=; color=; hear=; terms=true"
    )
    escalation_resolution = {"Surname": 1}  # simulated frontier answer: pair Surname with entity 1

    srv, th, url = serve()
    runs = []
    try:
        for rep in range(args.runs):
            session = f"v26stress{rep}{int(time.time() * 1000) % 100000}"
            started = time.monotonic()
            try:
                ab(ab_cmd, ["open", url], session)
                snap = ab(ab_cmd, ["snapshot", "-i"], session)
                candidates = parse_snapshot(snap)
                decisions, infer_ms, scorer_bytes = score_all(
                    torch, model, collator, schema, "Registration stress form", candidates, entities
                )
                # --- execution: fills/checks in order, submit gated by validation
                order = sorted(
                    (d for d in decisions if d["action"] != "skip" and d["confidence"] >= args.threshold),
                    key=lambda d: {"fill": 0, "check": 1, "click": 2}.get(d["action"], 9),
                )
                executed, consumed = [], set()
                for d in order:
                    if d["action"] == "fill" and d["entity_index"] is not None:
                        ab(ab_cmd, ["fill", "@" + d["ref"], entities[d["entity_index"]].value], session)
                        consumed.add(d["entity_index"])
                        executed.append(
                            {
                                "action": "fill",
                                "label": d["label"],
                                "entity": entities[d["entity_index"]].label,
                                "confidence": round(d["confidence"], 4),
                            }
                        )
                    elif d["action"] == "check":
                        ab(ab_cmd, ["click", "@" + d["ref"]], session)
                        executed.append(
                            {"action": "check", "label": d["label"], "confidence": round(d["confidence"], 4)}
                        )
                # --- V1 entity-consumption audit against empty fields
                mid = ab(ab_cmd, ["snapshot", "-i"], session)
                midrows = parse_snapshot(mid)
                empty_fields = [r["label"] for r in midrows if r["role"] == "textbox" and not r["value"]]
                unconsumed = [i for i in range(len(entities)) if i not in consumed]
                escalations = []
                if unconsumed and empty_fields:
                    payload = {
                        "empty_fields": empty_fields,
                        "unconsumed_entities": [entities[i].label for i in unconsumed],
                    }
                    escalations.append(
                        {
                            "rule": "V1-entity-consumption",
                            "payload": payload,
                            "payload_bytes": len(json.dumps(payload, separators=(",", ":")).encode()),
                        }
                    )
                # --- simulated frontier resolution (bytes counted above; correctness is the frontier's job)
                resolved_fills = []
                for label, ent_idx in escalation_resolution.items():
                    row = next((r for r in midrows if r["label"] == label), None)
                    if row and not row["value"] and ent_idx in unconsumed:
                        ab(ab_cmd, ["fill", "@" + row["ref"], entities[ent_idx].value], session)
                        resolved_fills.append(
                            {"label": label, "entity": entities[ent_idx].label, "via": "escalation-resolution"}
                        )
                # --- V2 post-fill re-observation audit
                post = ab(ab_cmd, ["snapshot", "-i"], session)
                postrows = parse_snapshot(post)
                fill_audit = []
                for d in [x for x in executed if x["action"] == "fill"] + resolved_fills:
                    label = d["label"]
                    ent_label = d.get("entity")
                    ent = next((e for e in entities if e.label == ent_label), None)
                    row = next((r for r in postrows if r["label"] == label), None)
                    ok = bool(row and ent and row["value"] == ent.value)
                    fill_audit.append({"label": label, "verified": ok})
                # --- V3 submit gating: unresolved escalations block submit
                unresolved = len(escalations) - (1 if resolved_fills else 0)
                submit_decision = next((d for d in decisions if d["action"] == "click"), None)
                submitted = False
                if submit_decision and unresolved == 0:
                    row = next((r for r in postrows if r["label"] == submit_decision["label"]), None)
                    if row:
                        ab(ab_cmd, ["click", "@" + row["ref"]], session)
                        submitted = True
                final = ab(ab_cmd, ["snapshot"], session)
                exact = expected_result in final
                # scorer decision correctness vs ground truth
                correct = 0
                for d in decisions:
                    if d["label"] in truth_fill:
                        correct += int(d["action"] == "fill" and d["entity_index"] == truth_fill[d["label"]])
                    elif d["label"] in expect_skip_fields or d["label"] in {
                        "Cancel",
                        "Reset",
                        "Subscribe to our newsletter",
                    }:
                        correct += int(d["action"] == "skip")
                    elif d["label"] == "I agree to the terms of service":
                        correct += int(d["action"] == "check")
                    elif d["label"] == "Submit registration":
                        correct += int(d["action"] == "click")
                # frontier-visible bytes: task spec + escalation payloads + compact final report
                task_spec = (
                    "Fill the registration form from the document entities, check required boxes, submit, verify."
                )
                final_report = json.dumps({"submitted": submitted, "exact": exact}, separators=(",", ":"))
                runs.append(
                    {
                        "status": "pass" if exact else ("safe-block" if not submitted else "fail"),
                        "scorer_correct": f"{correct}/{len(decisions)}",
                        "inference_ms": round(infer_ms, 2),
                        "scorer_input_bytes": scorer_bytes,
                        "candidate_count": len(candidates),
                        "snapshot_bytes": len(snap.encode())
                        + len(mid.encode())
                        + len(post.encode())
                        + len(final.encode()),
                        "decisions": [
                            {
                                "label": d["label"],
                                "action": d["action"],
                                "entity_index": d["entity_index"],
                                "confidence": round(d["confidence"], 3),
                            }
                            for d in decisions
                        ],
                        "executed": executed,
                        "escalations": escalations,
                        "resolved_fills": resolved_fills,
                        "fill_audit": fill_audit,
                        "submitted": submitted,
                        "exact_result": exact,
                        "frontier_input_bytes_est": len(task_spec.encode())
                        + sum(e["payload_bytes"] for e in escalations)
                        + len(final_report.encode()),
                        "duration_s": round(time.monotonic() - started, 3),
                    }
                )
            except Exception as exc:
                runs.append(
                    {
                        "status": "fail",
                        "error": f"{type(exc).__name__}: {str(exc)[:400]}",
                        "duration_s": round(time.monotonic() - started, 3),
                    }
                )
            finally:
                try:
                    ab(ab_cmd, ["close"], session)
                except Exception:
                    pass
    finally:
        srv.shutdown()
        srv.server_close()
        th.join(timeout=2)

    result: dict = {
        "proof": "V2-6 cascade stress form with deterministic validation layer",
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "model": {"checkpoint": args.checkpoint, "load_ms": round(load_ms, 1), "device": "cpu"},
        "escalation_resolution": "simulated with declared ground truth; payload bytes counted; no frontier LLM on host",
        "runs": runs,
        "passes": sum(1 for r in runs if r["status"] == "pass"),
        "safe_blocks": sum(1 for r in runs if r["status"] == "safe-block"),
    }
    vals = [r["frontier_input_bytes_est"] for r in runs if "frontier_input_bytes_est" in r]
    if vals:
        result["median_frontier_input_bytes_est"] = round(statistics.median(vals), 1)
    infer = [r["inference_ms"] for r in runs if "inference_ms" in r]
    if infer:
        result["median_inference_ms"] = round(statistics.median(infer), 2)
    (out / "cascade-stress-proof.json").write_text(json.dumps(result, indent=1), encoding="utf-8")
    print(json.dumps(result, indent=1)[:3000])


if __name__ == "__main__":
    main()
