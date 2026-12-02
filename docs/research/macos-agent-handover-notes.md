# macOS agent handover notes

**Date:** 2026-12-02  
**Purpose:** hand the next phase to an agent running on a real macOS host.

The canonical technical handover now lives in the driver repository at
`libs/cua-driver/docs/macos-agent-handover.md`. Keep that document with the
driver source because it names the macOS implementation files and audit order.
These kit notes record the evidence state from the Windows validation line.

## Evidence state at handoff

Driver head when the handover was added: `83f6539` (`docs(cua-driver): add macOS agent handover`).
The preceding product head was `894d6eb` (`fix(cua-driver): disclose drag cursor restoration uncertainty`).

Validated facts:

- Windows platform suite after `894d6eb`: **424 passed / 0 failed / 9 ignored**.
- Exact installed Windows binary SHA-256: `39efc300134176aa6b659aa91fedc91a96ce1ced655d9b22add3fd606387137c`.
- Exact-binary pen-drag cursor proof passed on the installed binary:
  - normal synthetic pen drag restored `[2480,1360] -> [2480,1360]`;
  - deliberate mid-stroke movement to `[2480,80]` was preserved rather than overwritten.
- Debug browser multi-stroke drag and Electron embedded drag rows passed before the workstation display topology changed.

Artifacts:

- `evals/results/dragrestore-debug/` — passing debug-browser/Electron evidence before the display-topology change.
- `evals/results/dragrestore-final/pen-drag-cursor-proof.json` — exact-binary pen cursor-ownership proof.
- `evals/results/dragrestore-final/` — exact-release browser/Electron matrix that failed after the host moved into a multi-monitor topology with a negative virtual-desktop origin.
- `evals/results/dragrestore-envcontrol/` — the previously passing debug binary failed identically after that topology change, which initially kept the failure ambiguous.
- `evals/results/touch-topology-probe/` — pre-fix exact-binary failure showing synthetic touch injection missing both Chromium and Qt oracles.
- `evals/results/virtualorigin-debug/` and `evals/results/virtualorigin-final/` — post-fix focused matrix passes.
- `evals/results/virtualorigin-repeat/` — exact-binary repeat of the historically timing-sensitive browser/Qt click rows.

## Windows caveat resolved after handoff

The browser/Electron focused-matrix failure was root-caused after the first handoff. It was not a macOS signal and not a regression in the drag-disclosure patch. `InjectSyntheticPointerInput` interprets `ptPixelLocation` relative to the top-left of the virtual desktop, while ordinary Win32 screen coordinates use the primary monitor as `(0,0)`. Once this workstation had a monitor at negative X, injected touch/pen input landed `SM_XVIRTUALSCREEN` pixels away on the wrong monitor.

Driver commit `51dc2620` adapts upstream `74b578af` (#9041, refs #1981) to this branch: taps and every drag sample are converted into injection coordinates, while cursor-ownership restoration remains in ordinary screen coordinates. Validation after the fix:

- Windows platform suite: **428 passed / 0 failed / 9 ignored**.
- Exact installed Windows binary SHA-256: `9f3deb7c037963700ff4445cfa9283f4dd3600e92b6ad5581f441efdfbef490b`.
- Exact-binary focused matrix: **4 pass / 0 fail / 0 unknown** for browser click variants, Qt double-click, browser multi-stroke drag, and Electron embedded drag.
- Exact-binary repeat: browser click variants and Qt double-click passed again.
- Exact-binary pen-drag cursor proof still passed: ordinary restoration returned the parked cursor and deliberate mid-stroke user movement was preserved.

Do not carry the pre-fix failure into macOS conclusions. macOS work still needs native macOS evidence.

## Mac-agent operating instructions

1. Work on a real macOS host; do not infer macOS behavior from Windows evidence.
2. Start from the driver handover document and the existing `macos-background-input-v1-plan.md`.
3. Use exact-window oracles and record exact commit/binary hashes.
4. Audit one behavior at a time. The recommended first milestone is ownership-aware cursor restoration for desktop/foreground clicks.
5. Include a negative control such as deliberate user cursor movement, an occluded window, or a same-process sibling window.
6. Do not copy Windows implementation details; only the correctness contract transfers.

## Why this handoff exists

The user asked for the Windows line to be pushed and for a macOS handover so another agent on a Mac can contribute pull requests. The immediate goal is not to claim macOS parity; it is to make the next macOS agent start with the correct architecture map, evidence rules, and priority order.
