# Claude Code vs Codex computer use — best-of-both analysis (2026-11-30)

## Evidence base

Local shipped-artifact evidence, no live vendor traffic:

- Codex desktop MSIX `OpenAI.Codex_26.1120.6357.0_x64__2p2nqsd0c76g0`:
  - `app/resources/codex.exe` embedded model catalog, extracted to `D:\rea-work\codex-agent-prompts\embedded-model-catalog.pretty.json`.
  - `app/resources/cua_node` / local mirror under `%LOCALAPPDATA%\OpenAI\Codex\runtimes\cua_node`, especially `@oai/cua/docs/tinysky-alt-core-cua-repl-windows.md` and `@oai/cua-repl/instructions/`.
  - `.codex/plugins/cache/openai-bundled/computer-use/26.1120.50957/` and `unified-computer-use/26.1120.50957/.mcp.json`.
- Claude Code npm `@anthropic-ai/claude-code` 2.1.309, `bin/claude.exe` SHA-256 `5441781f2b6bbd07354b4a74560ee88c68c9bf05d6db3c7e24c452c91673dc53`:
  - extracted computer-use MCP instruction block at `D:\rea-work\claude-code\claude-computer-use-prompt.txt`.
  - related binary strings at `D:\rea-work\claude-code\claude-computer-related-strings.txt`.
  - retired installed skill copy at `.claude/skills/.trash/.../computer-use/SKILL.md`.

## How the two harnesses actually work

### Codex

Codex's fast path is not a collection of one-shot MCP actions. It is:

```text
agent → cua_repl.js tool → persistent JavaScript runtime → cua/sky service → native Windows helper
```

The important hidden pieces are:

1. **A generated tool prompt, not only a visible skill.** `@oai/cua-repl/dist/.../environment.js` composes modular Markdown files from `instructions/` into `NODE_REPL_TOOL_OVERRIDES`. The generated `js` description is the real operating manual the model sees. The installed unified plugin's `.mcp.json` contains the rendered version.
2. **Programmatic episodes.** One `js` call can select a window, act, re-observe, branch, and return only distilled output. This is the largest architectural advantage over one-action-per-round-trip APIs.
3. **State included at binding time.** `getApp`, `getTab`, and `createBrowserTab` return bindings plus initial UI state, so target selection and the first observation share a round trip.
4. **Internal waits and diffed trees.** The core docs say `getAXState`, `getScreenshot`, and `getAXStateAndScreenshot` wait internally; agents are explicitly told not to insert `setTimeout`. Accessibility reads default to diffs, with full re-reads only when needed.
5. **Actions and verification can share a call.** The current unified docs explicitly instruct batching deterministic actions plus the resulting `getAXState()` into one JavaScript call.
6. **Policy is model-catalog infrastructure.** The embedded catalog in `codex.exe` carries per-model `confirmation_policies.browser_use` and `.computer_use` plus `guardian_v2.classifier_instructions`. Guardian classifies the current course of action using the previous five and likely next two actions. This is contextual risk review, not a static tool-name allowlist.
7. **Completion is part of the control protocol.** The hidden instructions require an explicit completion summary after the observed final CUA outcome, which prevents open-ended browser/computer activities from leaking into later unrelated turns.

### Claude Code / Claude desktop computer use

Claude's computer-use design is more permission-centric:

1. **Per-app access grants.** `request_access` or `computer_resolve_access` + `computer_request_access` precedes control. Apps are tiered: browsers are read-only, terminals/IDEs click-only, everything else full.
2. **Background versus full-screen tool split.** Newer instructions distinguish `app_*` background tools from full-screen tools such as `computer_batch`, clipboard access, and raw screenshot/click/type. Background operation is preferred unless the user or a tool error requires full control.
3. **Native batch actions exist.** The tool inventory includes `computer_batch` and `app_batch`, so Claude is not purely one-action-per-call either.
4. **Actions are classified semantically.** Binary evidence shows categories `observe`, `access`, `press`, `mouse_hold`, `move`, `keyboard`, `clipboard`, `app`, and `batch`. Batch calls are reduced to `observe` when every nested action is observational. This is a good machine-readable risk model.
5. **But the default interactive posture is heavier.** Binary evidence includes the rule that desktop-acting calls are reviewed per call and allow rules/hooks/plugins cannot approve them. Combined with frontmost-app tier enforcement and explicit grants, this makes Claude safer but operationally slower and more interruptive than Codex.
6. **Routing guidance is unusually clear.** Claude's hidden instruction block uses the ladder dedicated app MCP → DOM-aware browser tools → computer use, and says not to fall through to pixels merely because no dedicated MCP exists. It also says to look at live state before asserting what an app can do.

## What Codex is better at

- Persistent programmable episodes (fewest model/tool round trips).
- Documentation generated close to the runtime and returned when needed.
- Internal waits, AX diffing, initial-state-on-bind, screenshot IDs for transient-window image sets.
- Contextual guardian/auto-review rather than blanket per-action interruption.
- Confirmation policy taxonomy embedded into model configuration.

## What Claude is better at

- Explicit background/full-screen modality separation.
- Machine-readable action classes, including nested batch classification.
- Per-app least-privilege tiers and explicit foreground/background consent semantics.
- Clear anti-pixel routing guidance and live-state epistemics.
- Rich small action vocabulary (`hover`, mouse down/up, zoom, scroll_to, batch).

## Where cua-driver already stands

The fork has already absorbed much of the Codex shape, so the old adaptation list needs correction:

- `run_steps` already batches actions, `wait_for`/`expect` checks, named targets, and one terminal `observe` read.
- `run_script` already exists and executes a JavaScript program against driver calls, the direct analogue of Codex's programmatic episode lane.
- WGC capture sessions are persistent after commit `8bef9f3`.
- Skeleton/drill-down, diff reads, bounded observations, machine-readable refusals, and batch nudges are already present.

Therefore “copy Codex batching” is no longer the correct work item. The correct work is to **prove, measure, and finish the remaining gaps**.

## Best-of-both adaptation list (updated)

B1. **Finish screenshot encoding end-to-end.** Add `format:"png"|"jpeg"` and JPEG quality to window/desktop observations, update output contracts beyond PNG-only, and measure encode latency plus bytes. The implementation must avoid a hidden PNG-first transcode where possible; the win Codex gets is direct encode plus smaller transport, not merely smaller transport.

B2. **Make `run_script` the measured conditional lane.** Keep `run_steps` as the deterministic default; use `run_script` when branching, loops, intermediate reads, or distilled return values are needed. Add one eval row that proves the round-trip and byte reduction against equivalent direct calls.

B3. **Add Claude-style action classification to batch reports.** Classify steps as observe/access/input/clipboard/app/batch in structured output. This is useful independent of policy because evals and agents can price verification and risk without parsing prose.

B4. **Preserve Codex-style internal waits.** Do not add arbitrary sleeps in agent guidance. Tune bounded pre-action and observation waits inside the driver, then measure them.

B5. **Keep Claude's background-first modality, but without Claude's interactive tax.** cua-driver already prefers background delivery. Where a foreground escalation is needed, errors should carry machine-readable `next_call` guidance rather than requiring a separate user-visible choreography.

B6. **Fix the rect semantics mismatch before optimization claims.** `set_window_frame` and `verify_state` must use the same visible-frame definition. Otherwise geometry eval rows measure a contract bug, not performance.

B7. **Do not copy restrictive policy blindly.** Claude's per-app tiers and confirmation gates are evidence of a good safety model for a consumer product, but this fork is personal-use infrastructure. Reuse the taxonomy and machine-readable classification; do not import per-call interruption.

## Immediate technical consequence

The next implementation slice should be small and evidence-backed:

1. Implement and test JPEG screenshot format support with explicit MIME output.
2. Add a measurement probe comparing PNG/JPEG bytes and encode latency.
3. Add one eval demonstrating `run_script` collapsing a conditional multi-step episode.
4. Fix the bounds rect mismatch.
5. Update the kit skill so agents choose `run_steps` for deterministic sequences and `run_script` only when control flow is needed.

## 2026-11-30 addendum: Codex Paint drag gap closed

The remaining visible capability gap was not batching or screenshot encoding: it was real input delivery to composition-hosted XAML canvas surfaces. Reverse engineering Codex's Windows desktop lane showed that its helper does not make posted background input work either. It wins because full-desktop mode uses real system-queue input (`SendInput` through the Swift helper) with an explicit mouse-down/move/mouse-up drag protocol, plus lock-screen/secure-desktop refusal and physical-Escape interruption.

Windows 11 Paint is not the exact `WinUIDesktopWin32WindowClass` shape the driver previously detected. Its top-level class is `MSPaintApp`, with a `Microsoft.UI.Content.DesktopChildSiteBridge` child and hidden `InputSiteWindowClass`. Posted `WM_*BUTTON`/`WM_MOUSEMOVE` sequences are accepted but never become canvas strokes. Cua+ now detects that composition input island structurally, refuses strict background drags instead of returning false success, supports direct `allow_foreground_fallback:true`, and works with the existing `run_steps foreground_fallback:true` retry lane. The SendInput drag path also gained lock/secure-desktop preflight and physical-Escape interruption.

Measured Windows 11 Paint canvas proof (1456×819 screenshot, crop 477×212, drag `(509,450)→(946,622)`, 30 steps, 500 ms):

| lane | result | wall time | MCP wire | pixel evidence |
|---|---:|---:|---:|---:|
| strict background | `background_unavailable`, nothing sent | 0.005 s | — | 0 changed / 0 dark px |
| direct `allow_foreground_fallback` | drew stroke | 0.570 s | 1135 bytes | 1307 changed / 946 dark px |
| `run_steps foreground_fallback` | drew stroke, internal retry | 0.571 s | 1128 bytes | 1304 changed px |
| Codex Swift helper drag probe | drew stroke | 11.163 s for 32 sequential JSON-RPC input calls | — | 1362 changed / 999 dark px |

The Codex wall-time comparison is not a claim that Codex's production agent always takes 11 seconds for every stroke; it is the measured cost of its shipped high-level drag protocol when driven directly: `desktop_mouse_down`, 30 awaited `desktop_move` calls, and `desktop_mouse_up`. Cua+ interpolates the stroke inside one driver call, so it is both simpler for the agent and much faster on this lane.

Repeated final-binary trials (`evals/results/paint-drag-repeat-summary.json`, 4/4 pass) were stable: strict background changed exactly 0 pixels every time; direct fallback median 0.569 s (range 0.559–0.570), 1307 changed/946 dark pixels every trial, median 1135 wire bytes; `run_steps` fallback median 0.5665 s (range 0.563–0.571), 1304 changed/1876 dark pixels every trial, median 1128 wire bytes.


### Polyline/path follow-up (2026-11-30)

The first interpolated-drag implementation had a hidden fidelity bug even though straight Paint strokes passed: the Windows foreground lane pre-positioned the cursor with `SetCursorPos` before every injected absolute `MOUSEEVENTF_MOVE`. That made each injected move a no-op, so composition canvas targets effectively observed the press/release chord. Straight lines could not expose the bug because their chord is the intended path. A V-shaped eval did expose it: the interior vertex initially changed 0 pixels while the endpoint chord drew.

The fix removes the redundant per-sample `SetCursorPos`; the `SendInput` move itself owns cursor motion. Final Paint evidence (`evals/results/paint-path-final/0.68.0-20261130T203549Z.json`): legacy direct fallback 1305 changed/948 dark pixels in 0.553 s; `run_steps` fallback 1298 changed pixels in 0.568 s; polyline path `[(509,450),(727,638),(946,450)]` produced 170 changed/127 dark pixels at the bottom vertex while the horizontal chord-center crop changed exactly 0 pixels, in 0.727 s and 1142 MCP wire bytes. The driver now accepts a complete ordered `path` polyline (2–64 points) on `drag`; endpoints may be omitted or must match the path endpoints when supplied. A follow-up `visual_verify:true` option compares raw before/after window captures in a padded capture-pixel region around the drag path and publishes stable `screenshot_comparison` evidence plus typed `visual_verification` metrics in the closed action contract. Final debug Paint evidence: 2305/193800 region pixels changed, region [688,606,1334,906], bounds [706,624,1316,888], while the independent vertex crop changed 170/127 pixels and the chord center changed exactly 0. It deliberately does not upgrade the action effect to `confirmed`: pixel change is delivery evidence, not proof that the intended shape or application state is correct.

### Multi-stroke drawing follow-up (2026-11-30)

`drag` now also accepts `strokes`, an ordered array of disconnected polylines. Each stroke gets its own press/release, so the pointer lifts instead of drawing a connector. Schema bounds are 1–16 strokes, 2–64 points per stroke, and 256 total points; endpoints must be omitted because the compatibility projection derives legacy outer endpoints from the first and last strokes. `duration_ms` remains an exact total movement-time budget and `steps` an approximate total movement-event budget, both distributed across strokes by arc length. The same stroke collection is wired through posted-message, synthetic pen/touch injection, foreground SendInput, desktop-scope, and overlay-cursor paths. Background non-client hit-testing now checks every stroke start, not only the first.

Final release-binary Paint evidence (`evals/results/multi-stroke-final/0.68.0-20261130T214625Z.json`): two horizontal strokes in one MCP call produced 485 changed/323 dark pixels in the first independent line crop and 487 changed/322 dark pixels in the second, while the diagonal inter-stroke connector crop changed exactly 0 pixels. Elapsed time was 1.131 s and total wire cost was 2089 bytes. The driver-returned visual evidence compared a 303×289 union region around both strokes and reported 1350/87567 pixels changed with bounds [645,545,912,798]. The legacy straight-line and V-polyline rows remained green in the same final run.

### Primitive cat-face proof (2026-11-30)

The kit now includes `tools/drawing_primitives.py`, a small validated geometry layer that emits JSON-ready stroke arrays for lines, polygons, ellipses, and a 14-stroke/93-point cat face inside the driver limits. This is the first agent-facing shape-generation layer above raw `drag` input.

The cat-face eval initially exposed a harness bug rather than a driver bug: the fixed negative probe between the head and ear overlapped legitimate right-eye ink, so it falsely appeared that strokes were connected. The root-cause fix adds `best_penlift_probe`, which scores every consecutive stroke-boundary midpoint by clearance from all legitimate segments and selects the safest negative control. Final release-binary evidence (`evals/results/cat-face-final/0.68.0-20261130T215943Z.json`): cat face passed in one MCP call, 2.431 s, 3906 wire bytes. Independent crops changed measurably for the left eye (249/188 pixels), ear tip (83/63), and right whisker (192/147), while the selected pen-lift probe between strokes 2 and 3 (clearance 25.43 px) changed exactly 0 pixels. Driver visual evidence reported 6926/137157 pixels changed in a 393×349 union region. Polyline and simple multi-stroke regression rows passed in the same focused run. The full 21-task broad gate then passed 19 rows with zero failures and two deliberate active-machine clipboard/Settings unknowns (`evals/results/broad-cat-final/0.68.0-20261130T220430Z.json`).

### Shape-aware visual verification follow-up (2026-11-30)

`visual_verify:true` now compares the before/after capture against the expected stroke geometry rather than only reporting that some pixels changed. The contract carries optional `visual_verification.shape_match` metrics: densely sampled centerline coverage (`expected_samples`, `covered_samples`, `coverage_permille`) plus changed pixels outside the stroke tolerance mask (`unexpected_changed_pixels`, `unexpected_permille`, `tolerance_px`). Coverage deliberately samples the centerline instead of measuring the whole dilated mask: an area-mask implementation marked even a correct thin stroke low because most of the tolerance slack is legitimately blank. Unexpected ink still uses the tolerance mask, so connectors and off-path marks are visible without confusing brush-width slack for failure.

The metrics are plumbed through the closed action output contract, dispatch projection, generated contract manifest, and Python/TypeScript UniFFI records. They remain evidence rather than confirmation and never upgrade the action effect. Final release-binary Paint evidence (`evals/results/shape-final-strict/0.68.0-20261130T223724Z.json`): polyline 804/804 centerline samples covered, 0 unexpected pixels, independent vertex 170/127 changed/dark px and chord exactly 0 px; disconnected multi-stroke 448/448 covered, 0 unexpected, both line crops changed and connector exactly 0 px; cat face 2544/2544 covered, 0 unexpected, feature crops changed and the clearance-aware pen-lift probe exactly 0 px. All three rows passed in one release-binary focused eval.

### Posted-click settle optimization rejected (2026-12-01)

An experiment removed the 50 ms post-burst settle whenever `WS_EX_NOACTIVATE` was successfully applied. This was reverted before commit: the settle is not merely an observation delay. Posted mouse messages are asynchronous, and the guard must remain armed while the target thread processes them; dropping it immediately after `PostMessage` can reopen the click-activation race even though posting itself succeeded. A safe optimization must instead keep the guard alive through actual asynchronous processing or prove activation cannot occur by another mechanism.

### Multi-stroke latency follow-up (2026-11-30)

Profiling the shape-aware cat-face result showed that the Windows SendInput drag path slept 40 ms after every stroke release even when no modifiers were held. That settle exists to protect live modifier key state while a target handles button-up; with no modifiers it was pure per-pen-lift latency. The driver now skips it only when the modifier-release set is empty, preserving the 40 ms behavior for modified drags.

Final release-binary evidence (`evals/results/latency-final/0.68.0-20261130T225038Z.json`): V polyline 1.028→0.996 s, disconnected multi-stroke 1.112→1.029 s, and cat face 2.427→1.931 s (20.4% faster). Shape fidelity did not regress: centerline coverage remained 804/804, 448/448, and 2544/2544 with zero unexpected pixels, and every independent negative control stayed exactly unchanged. The eval now has a cat-face latency oracle rejecting a return to the old overhead.


### Adaptive visual verification follow-up (2026-11-30)

The fixed 250 ms post-drag visual-verification wait is now replaced by bounded adaptive recapture. After input, the driver first waits best-effort for target input idle, captures the post-action window, and returns immediately when shape evidence is already perfect (1000 permille centerline coverage and exactly zero unexpected changed pixels). Imperfect positive evidence is recaptured briefly until consecutive diffs are stable; unchanged evidence never exits early, because a slow target may not have processed input yet. The polling budget remains bounded at 250 ms, so the worst-case settle budget is unchanged while the common correct-stroke path avoids the blind wait.

Final release-binary evidence (`evals/results/adaptive-final/0.68.0-20261130T233606Z.json`): V polyline 0.996→0.746 s, disconnected multi-stroke 1.029→0.779 s, and cat face 1.931→1.665 s. Against the original shape-aware baseline, the cat face improved 2.427→1.665 s (31.4% faster). Shape fidelity stayed perfect: 804/804, 448/448, and 2544/2544 centerline samples, all with exactly zero unexpected pixels; every independent negative control stayed exactly unchanged. The eval latency oracle is tightened to reject cat-face elapsed time above 1.85 s, so a regression to fixed-settle overhead fails. The broad final gate (`evals/results/broad-adaptive-final/0.68.0-20261130T233957Z.json`) passed 19 rows with zero failures and two deliberate active-machine clipboard/Settings unknowns; its Paint rows retained perfect shape evidence at 0.746 s polyline, 0.777 s multi-stroke, and 1.666 s cat face.

The earlier continued-activation experiment is deliberately not retained. It skipped repeated activation/hit-test setup after the first stroke, but batch-debug evidence showed no improvement (multi-stroke 1.046 s versus the committed 1.029 s; cat face 1.958 s versus 1.931 s) because those already-foreground checks are cheap. The measured fixed cost was visual verification, not input lifecycle re-entry. Multi-stroke lifecycle batching is therefore rejected as a latency optimization unless future profiling shows a different dominant cost; per-stroke interruption, exact-target validation, release, and cursor restoration remain unchanged.

This wave also exposed a harness cleanup bug rather than a driver regression: the old Paint close helper retried Close while the unsaved-changes modal was already open and used an over-constrained element query that missed `Don’t save`. The eval now triggers Close once, treats prompt appearance as an intermediate state, reads the full dialog tree, and clicks the negative button from a fresh snapshot. That removed the intermittent 55-second teardown and leftover-Paint failures without hiding driver errors behind a sleep.


### Input-surface compatibility matrix: first expansion beyond Paint (2026-11-30)

The matrix now has a measured Chromium HTML canvas entry. This is deliberately different from Paint: Chromium silently drops posted input, but Cua+ can use coordinate-routed synthetic pen/touch injection without foreground escalation because Chromium is pointer-aware. The new eval fixture (`evals/fixtures/canvas.html`) is a full-viewport canvas with a deterministic magenta origin marker; the eval draws two disconnected horizontal strokes with strict default background delivery, no `allow_foreground_fallback`, and independent before/after PNG crops.

Focused evidence (`evals/results/browser-canvas-placement-fix/0.68.0-20261201T000934Z.json`): pass in 0.711 s, one MCP call, 322/322 centerline samples covered, zero unexpected pixels. Both stroke crops changed 652 pixels (649 dark), the pen-lift connector crop changed exactly 0 pixels, and the active foreground owner pid remained 1972 before and after the stroke while the browser pid was 32832. Three pre-foreground-proof repeats also passed with stable drag times 0.697–0.700 s and identical pixel metrics (`evals/results/browser-canvas-repeat/`).

The first broad-matrix attempts also exposed an eval scene bug, not a driver regression: an earlier calculator frame row left Calculator positioned at visible x=180/y=140, whose real `ApplicationFrameWindow` root rect began at x=173 and covered the canvas start point (175,245). The driver's occlusion refusal was correct. `WindowFromPoint` evidence identified Calculator as the occluder; the eval now arranges browser z-order explicitly and moves Calculator deterministically to the primary monitor's lower-right before measuring strict-background input.

Current measured canvas matrix:

| Surface | Strict background result | Escalation path | Evidence |
|---|---|---|---|
| Windows 11 Paint composition-XAML canvas | Honest `background_unavailable`; posted input produces exactly 0 changed pixels | Explicit foreground fallback draws correctly | Paint eval rows above |
| Chromium HTML canvas | Works through synthetic pen/touch injection; foreground owner preserved in measured proof | Foreground not needed merely because target is a canvas | `browser-canvas-multi-stroke-drag` |
| WPF InkCanvas/stylus surface | Honest `background_unavailable`; strict refusal changed exactly 0 px | Per-call `allow_foreground_fallback:true` draws correctly | `wpf-canvas-multi-stroke-drag` |
| WinUI3 composition XAML Slider | Honest `background_unavailable`; strict refusal left value and pixels unchanged | Per-call `allow_foreground_fallback:true` uses foreground SendInput and advances the thumb | `winui3-slider-drag` |
| Electron embedded Chromium drag surface | Works through synthetic pen/touch injection with `delivery_mode:background`; foreground owner preserved | Foreground not needed merely because Chromium is embedded in Electron | `electron-embedded-drag` |
| Tk/custom-painted visual-only canvas | Strict `delivery_mode:background` refuses honestly as `pointer_reading_toolkit`; posted input is ignored and synthetic pen/touch can falsely report success | Explicit `delivery_mode:"foreground"` when the user authorizes visible control | `visual-only-canvas-click` |
| Qt custom-painted visual canvas | Works through posted background mouse input; foreground owner preserved | Foreground not needed for ordinary Qt widget clicks | `qt-visual-canvas-click` |
| SDL/D3D11 accelerated game-loop canvas | Works through posted background mouse input; foreground owner preserved | Foreground not needed; driver skips futile UIA subtree hit-tests on SDL classes | `sdl-game-canvas-click` |

Driver commit `420bfdd` closes the ergonomics gap: WPF is recognized as categorically foreground-bound before the doomed synthetic-injection attempt, so direct `drag allow_foreground_fallback:true` now uses the foreground SendInput rung instead of returning `background_unavailable`. Chromium/GTK still attempt background injection first. WPF matrix evidence (`evals/results/wpf-fallback-debug/0.68.0-20261201T002949Z.json` plus a fallback repeat): the minimal InkCanvas fixture refuses strict background with `background_unavailable` and exactly 0 changed pixels, then per-call `allow_foreground_fallback:true` uses foreground SendInput and draws both disconnected strokes in 0.730–0.755 s. Both stroke crops changed 652 px, the connector crop stayed exactly 0 px, and shape evidence was perfect (322/322 samples, zero unexpected pixels) in every repeat. This confirms the driver's documented WPF/Wisp background boundary while proving the foreground capability path.

WPF broad evidence (`evals/results/broad-wpf-fallback-final2/0.68.0-20261201T003834Z.json`): **21 pass / 0 fail / 2 unknown of 23**, with the WPF row passing inside the full suite; the two unknowns remain deliberate clipboard/Settings active-machine refusals.

WinUI3 matrix evidence (`evals/results/winui3-slider-debug3/0.68.0-20261201T004942Z.json` plus three repeats): strict background drag on the harness Slider refuses with `background_unavailable`, leaves `slider_value` at 0, and changes exactly 0 pixels in the padded slider crop. Per-call `allow_foreground_fallback:true` reports `delivery_mode:foreground_fallback`, advances `slider_value` to 79, and changes 270–310 pixels in 0.556–0.569 s across four passes. This uses the existing driver harness rather than a kit-owned InkCanvas because WinUI3 composition input is already represented structurally by the Slider surface.

The WinUI3 eval exposed and fixed a broader Windows snapshot bug: a tree-only `get_window_state` re-read previously discarded the screenshot coordinate frame even when the window size was unchanged, causing the next pixel action to fail with `screenshot_context_missing`. Windows now publishes sized snapshot metadata like macOS, so unchanged tree-only re-reads preserve the pixel frame; a WPF harness regression guard exercises pixel action after such a re-read.

Electron embedded-Chromium matrix evidence (`evals/results/electron-drag-zfix/0.68.0-20261201T011320Z.json`): strict default `delivery_mode:background` drags from the blue drag source to the green drop target through synthetic-pen injection in 0.444 s, with no foreground fallback. The independent UIA mirror changed from `drag_status=idle` to `drag_status=dropped`, the status pixel crop changed 615 px, and foreground owner pid 1972 remained unchanged while Electron pid 59196 received input. This is the same pointer-aware Chromium family behavior as the browser canvas, now proven inside an embedded Electron host. The harness must strip this workstation's global `ELECTRON_RUN_AS_NODE=1`, otherwise packaged Electron exits as plain Node before creating a window. The first broad run correctly refused with `background_occluded` because Windows foreground-lock could leave the newly launched harness below a prior harness window; like the browser-canvas row, the eval now makes Electron the top normal window once and then installs Calculator as a geometrically non-overlapping foreground control. Final broad evidence (`evals/results/broad-electron-final/0.68.0-20261201T011734Z.json`): **23 pass / 0 fail / 2 unknown of 25**, with the Electron row passing inside the full suite and the two unknowns remaining deliberate clipboard/Settings active-machine refusals.


Visual-only custom canvas evidence (`evals/results/visual-canvas-fixed-debug/0.68.0-20261201T013911Z.json` plus `visual-canvas-repeat1..3`): the Tkinter fixture is a 760x460 purely painted surface with no semantic controls and an app-owned loopback oracle. Posted `WM_LBUTTONDOWN/UP` input is accepted by Win32 but ignored by Tk because it derives button transitions from live key state. Strict `delivery_mode:background` therefore uses coordinate-routed synthetic-pen injection. The measured click selected the Send card exactly once (`selected=send`, `action_count=1`) in 0.115 s, one MCP response, 869-873 wire bytes; the status repaint crop changed 3252 px, and foreground owner pid 1972 remained unchanged across all four passes.

This entry exposed and fixed a real driver contract violation rather than a fixture limitation. `WS_EX_NOACTIVATE` was previously dropped as soon as injection returned, but legacy pen-to-mouse promotion applies click activation asynchronously tens of milliseconds later. The driver now keeps the no-activate guard armed through a bounded 65 ms settle and restores the prior foreground only if the target itself won the race, never overriding a third-party foreground change. Driver commit `1eec8e6`; broad visual-matrix evidence (`evals/results/broad-visual-final/0.68.0-20261201T014427Z.json`): **24 pass / 0 fail / 2 unknown of 26**, with only deliberate clipboard/Settings active-machine refusals.


Qt visual-canvas evidence (`evals/results/qt-canvas-debug/0.68.0-20261201T014922Z.json` plus `qt-canvas-repeat1..3`): unlike Tk, an ordinary Qt custom-painted widget accepts posted `WM_LBUTTONDOWN/UP` input. Strict `delivery_mode:background` selected Send exactly once in 0.070 s, one MCP response / 779 wire bytes, with 554 status-repaint pixels changed and foreground owner pid unchanged across four passes. This makes Qt a third distinct legacy/custom-input outcome: Tk requires pen injection because posted input is ignored; Qt accepts posted input directly; composition XAML remains foreground-bound. The optional eval row reports `unknown` when PySide6 is absent rather than failing on machines without the large Qt dependency.


SDL/D3D11 game-canvas evidence (`evals/results/sdl-optimized-debug/0.68.0-20261201T020621Z.json` plus `sdl-optimized-repeat1..3`): the pygame fixture uses `pygame._sdl2.video.Renderer(accelerated=True)` with `SDL_RENDER_DRIVER=direct3d11`. Strict `delivery_mode:background` posted input selected Send exactly once, changed 9360 status-repaint pixels, and preserved foreground ownership across four passes. The first implementation took 1.088-1.113 s because pixel click dispatch performed a futile UIA subtree hit-test on the custom-rendered SDL surface before the expected miss. Driver commit `68e53bd` detects `pygame`/`SDL_app` window classes and skips that hit-test because posted input reaches the SDL event loop directly; final latency is 0.089 s, about 12.3x faster, with one MCP response / 754 wire bytes. Focused repeats are stable at the optimized latency. Broad final evidence (`evals/results/broad-sdl-final2/0.68.0-20261201T022308Z.json`): **26 pass / 0 fail / 2 unknown of 28**, with only deliberate clipboard/Settings active-machine refusals. In that broad long-lived-driver scene all three visual-canvas rows remained correct but click latency was about 1.1 s. Root-caused follow-up: the residual slowdown was not SDL, UIA, posted input, or window churn. It was the cosmetic agent-cursor glide. Windows awaited cursor arrival without the shared batch/direct pacing caps used by the other adapters, so a cross-screen visual glide serialized the input action. The driver now caps direct cosmetic-glide synchronization at 250 ms and batch steps at the existing 120 ms shared budget; the cursor glide itself continues visually. Release-binary follow-up evidence (`evals/results/glide-cap-release/0.68.0-20261201T025001Z.json`) after an Electron injection row: visual-only Tk 0.364 s, Qt 0.319 s, and SDL 0.359 s, all passing the restored 0.6 s visual-click latency oracle. Final broad evidence (`evals/results/broad-glide-cap-final2/0.68.0-20261201T025854Z.json`): **26 pass / 0 fail / 2 unknown of 28**; visual-only/Qt/SDL clicks measured 0.366/0.316/0.357 s inside the full suite.

Cursor-decoupling follow-up: even the 250 ms cap was still cosmetic serialization for background input because the visible agent cursor is not the actuator. Driver commits `032bffc` and `60f2fb3` now start the cursor glide fire-and-forget for background pixel/element clicks, double/right clicks, drags, keyboard input, and value writes, while explicit foreground actions and desktop-scope foreground input keep the legible blocking handoff. Input correctness and foreground restoration are unchanged. Release-binary broad evidence (`evals/results/broad-input-sync-final/0.68.0-20261201T051153Z.json`): **29 pass / 0 fail / 2 unknown of 31**, with only deliberate clipboard/Settings active-machine refusals. Inside that full suite the visual click rows measured visual-only Tk 0.113 s, Qt 0.067 s, and SDL/D3D11 0.080 s; Qt double/right clicks measured 0.137/0.058 s with exact app-owned `double_count=1` / `right_count=1` oracle evidence and unchanged foreground ownership. Qt click with `visual_verify:true` measured 0.149 s and still returned 4447 changed pixels. Browser-canvas multi-stroke drawing remained green at 0.705 s. The installed release driver hash for this wave is `bb93e45a40de20febcd34b7d940214f620601b1cca8ff4b82adae34ddc1237d5`.

### Visual-settle latency follow-up (2026-12-01)

Driver commit `e04b47a` reduces visual-verification latency without changing the public evidence contract. The investigation first disproved the suspected fixed input-idle cost: an instrumented release probe on Notepad measured `WaitForInputIdle` at 0 ms and the actual type/press actions at 6–9 ms. Warm WGC before-captures were about 3 ms, while the first cold capture for a fresh XAML window remained 240–284 ms. The remaining controllable cost was adaptive completion plus full-window diffing.

A controlled completion-mode comparison on the same release binary showed why exact metric stability was the wrong completion condition for dynamic text surfaces. Warm Notepad `type_text` with `visual_verify:true` took 0.241 s when requiring identical consecutive diff metrics, versus 0.089 s when requiring positive evidence to persist across two consecutive captures; the final optimized driver measured 0.076 s in the same warm-window probe. Exact stability often never occurs because the text caret, focus animation, and antialiasing keep inconsequential pixels moving. Persistence still filters one-frame noise but does not claim semantic confirmation; the returned pixel metrics remain exact for the capture they describe.

A faster first-positive prototype was deliberately rejected. It returned in 5–10 ms but could capture only caret-strip noise before the typed text or newline had rendered — for example 331 changed pixels confined to bottom-strip bounds rather than the document text. That experiment is why the shipped policy requires persistence across two consecutive positive captures rather than returning the first nonzero diff.

The full-window pixel scan was also optimized row-wise with an unchanged-pixel fast path. A release microbenchmark comparing the old reference loop and the shipped implementation on a 1908×1017 sparse diff produced identical metrics/checksums and improved best-of-12 scan time from 2413 µs to 721 µs (about 3.35x). This affects evidence computation only; capture semantics and output fields are unchanged.

Focused final evidence (`evals/results/visual-latency-final/0.68.0-20261201T055916Z.json`): 4/4 pass. Fresh-window visual-action latencies were type 0.419 s, Ctrl+N 0.291 s, Return 0.213 s, and scroll 0.197 s; the type row still includes the one-time cold XAML capture for that fresh window. Focused visual-family evidence (`evals/results/visual-settle-focused/0.68.0-20261201T055201Z.json`): 6/6 pass across Notepad type/hotkey/press/scroll, Paint multi-stroke shape evidence, and Qt click evidence. Final broad evidence (`evals/results/broad-visual-settle/0.68.0-20261201T055805Z.json`): **29 pass / 0 fail / 2 unknown of 31**, with only deliberate clipboard/Settings active-machine refusals. In that suite Qt visual-verify click measured 0.156 s with 4447 changed pixels; Paint multi-stroke measured 0.764 s with perfect 448/448 shape coverage and zero unexpected pixels; cat-face measured 1.651 s with perfect 2544/2544 coverage. Core suite: 1469 passed / 0 failed / 2 ignored. Platform suite: 400 passed / 0 failed / 9 ignored. Installed release hash: `44ebaf024c6e1c7e9c8a7083d164243bc0b6dda4addbf7409589f8aa914b1688`.

### WGC cold-capture latency follow-up (2026-12-01)

Driver commit `8b646f4` attacks the cold-capture cost left by `e04b47a`. Instrumentation on a fresh Notepad window showed the breakdown clearly: D3D11 device creation took 226 ms of 277 ms measured capture-session setup; WinRT device wrapping was below millisecond resolution, capture-item lookup brought the cumulative total to 261 ms, pool/session start brought it to 277 ms, and the first compositor frame then arrived in 4 ms with a 1 ms copy. The bottleneck was device creation, not frame wait or input delivery.

The driver now shares one hardware and one WARP D3D11/WinRT device process-wide while still creating the per-window capture item, frame pool, and session on demand. Interactive runtime admission starts a best-effort hardware-device prewarm on a worker thread, hiding that cost behind startup, window launch, and agent planning. Very early captures can still wait for the remaining prewarm; failure is ignored there so the real capture path retries synchronously and returns the actionable error. Sessions are now keyed by hwnd plus driver kind, which also fixes the fallback correctness flaw where a software WARP retry could reuse the failed hardware session. Copy failure invalidates that driver class so the next capture does not reuse a removed device.

Visual evidence semantics are unchanged. Unchanged evidence still cannot exit early, positive evidence still needs consecutive persistence, shape evidence keeps its strict perfect-match fast path, and pixel metrics remain evidence rather than confirmation. The optimization changes capture setup/latency only.

Focused final evidence (`evals/results/wgc-prewarm-final/0.68.0-20261201T063648Z.json`): 4/4 pass, with the new 0.3 s first-visual typing latency gate enforced. Against the prior focused visual-latency run, fresh-window type improved 0.419 → 0.212 s and Return improved 0.213 → 0.185 s; scroll stayed flat at 0.197 → 0.201 s because that row already performs an explicit before screenshot. Ctrl+N measured 0.413 s in that single focused run, but repeat runs (`evals/results/wgc-hotkey-repeat1..3/`) measured 0.234/0.276/0.316 s and the broad suite measured 0.288 s, consistent with foreground/XAML timing noise rather than a systematic regression.

Broad final evidence (`evals/results/broad-wgc-prewarm/0.68.0-20261201T063311Z.json`): **29 pass / 0 fail / 2 unknown of 31**, with only deliberate clipboard/Settings active-machine refusals. In the full suite: type 0.193 s, Ctrl+N 0.288 s, Return 0.122 s, scroll 0.183 s, Qt visual-verify click 0.170 s with 4447 changed pixels, browser multi-stroke drag 0.703 s, Paint multi-stroke drag 0.783 s with perfect 448/448 shape coverage and zero unexpected pixels, and cat-face 1.653 s with perfect 2544/2544 coverage. Installed-binary smoke (`evals/results/wgc-prewarm-installed-smoke/0.68.0-20261201T064648Z.json`) passed with type visual verification in 0.190 s. Installed release hash: `df5c6a58e029b2252b0dd37160cffaab3667224be1519f03186c511ee7b9514e`.

Verification on the semantic diff: core suite 1469 passed / 0 failed / 2 ignored; platform suite 400 passed / 0 failed / 9 ignored; `cargo check -p platform-windows -p cua-driver-sdk` passes on the final formatted source. The only post-test edit was rustfmt-only whitespace in `wgc.rs`, so the earlier release evidence remains applicable.

### WGC device lifecycle hardening and per-window cost boundary (2026-12-01)

The delayed independent review of `8b646f4` did return after that closeout, and it found a real production-safety defect in the first shared-device implementation. A GPU reset/driver update could remove the cached D3D11 device while WGC stopped producing frames; frame-pool errors were indistinguishable from an empty queue, so a warm session could keep returning its retained pre-reset pixels indefinitely. Even when sessions aged out, new sessions would reuse the same dead process-wide device. Driver commit `f24298a` fixes that lifecycle: cached devices are checked with `GetDeviceRemovedReason` before reuse and on warm captures, the whole driver class is invalidated/rebuilt when removal is detected, real `TryGetNextFrame` errors are distinguished from the successful-null empty-queue projection and propagated instead of treated as no frame, capture sessions/pools are closed deterministically, and prewarm thread creation no longer risks poisoning the startup `Once`. The empty-queue versus failure classifier has focused unit coverage. Live GPU removal was not forcibly triggered on the active workstation; validation is the exact classifier test plus full regression evidence.

Post-prewarm temporary profiling on a fresh Notepad window (`evals/results/wgc-shared-profile/wgc-prof.log`) measured the remaining boundary precisely: capture-item lookup 34 ms, no additional shared-device cost, frame-pool/session startup cumulative 50 ms, first copy 2 ms, and warm copies 2 ms. Thus the 226 ms device cost is gone, while the remaining cold per-window cost is dominated by the supported `IGraphicsCaptureItemInterop::CreateForWindow` path. A tree-only-read prewarm prototype was deliberately rejected because `include_screenshot:false` is documented as opting out of the grab entirely; starting a capture session there would violate read semantics. `GraphicsCaptureItem::TryCreateFromWindowId` is not a safe shortcut either: Microsoft documents a programmatic-capture capability requirement, and HWND/`WindowId.Value` equivalence is not a guaranteed contract. Further latency work should target adaptive polling/evidence use rather than hidden capture or undocumented capture-item creation.

Focused final evidence (`evals/results/wgc-lifecycle-focused/0.68.0-20261201T071951Z.json`): **4 pass / 0 fail / 0 unknown**. Broad final evidence (`evals/results/broad-wgc-lifecycle/0.68.0-20261201T072457Z.json`): **29 pass / 0 fail / 2 unknown of 31**, with only deliberate clipboard/Settings active-machine refusals. Full-suite visual rows remained in the improved envelope: type 0.195 s, Ctrl+N 0.264 s, Return 0.240 s, scroll 0.188 s, Qt visual-verify click 0.143 s with 4447 changed pixels. Installed-binary smoke (`evals/results/wgc-lifecycle-installed-smoke/0.68.0-20261201T072529Z.json`) passed. Platform suite: **401 passed / 0 failed / 9 ignored**. Installed release hash: `f5fdb22bf8f9fd8ad94cb8b4cb335e49b21dd237bee6a0a952781094c028f60f`.

Broad final evidence (`evals/results/broad-canvas-matrix-final3/0.68.0-20261201T001350Z.json`): **20 pass / 0 fail / 2 unknown of 22**. The browser-canvas row passed inside the full suite with perfect shape evidence and unchanged foreground ownership; the two unknowns remain deliberate active-machine clipboard/Settings safety refusals. Focused repeat evidence remains in `evals/results/browser-canvas-repeat/`; the final focused placement-fixed row is `evals/results/browser-canvas-placement-fix/0.68.0-20261201T000934Z.json`.

Agent guidance consequence: do not report Paint drawing as impossible. Keep background-first behavior, but for a canvas drag use `run_steps foreground_fallback:true` (preferred) or direct `allow_foreground_fallback:true` when the user's task permits brief visible control. Strict `delivery_mode:"background"` remains the no-focus guarantee and now fails honestly.


### Adaptive visual polling boundary and input-idle cleanup (2026-12-01)

Fine-grained instrumentation (`evals/results/visual-poll-profile/visual-poll-profile.log`) showed that the remaining adaptive-verification cost is dominated by the intentional positive-persistence interval, not hidden input-idle work. Representative release rows measured: type before-capture 66 ms, input 6 ms, input-idle wait 0 ms, first positive capture at 8 ms, fixed persistence sleep 51 ms, second positive at 64 ms; Qt visual click before-capture 8 ms, input 61 ms, first positive capture 20 ms, persistence sleep 50 ms, second positive at 86 ms. Because the two-capture persistent-positive rule is what filters caret/focus noise, shortening that interval blindly would weaken evidence rather than optimize it.

The investigation also rejected a repeated `WaitForInputIdle` settle as a correctness mechanism: Microsoft documents that it waits only once for a process to become idle and subsequent calls return immediately whether the process is idle or busy. A prototype removed that ineffective duplicate wait before adaptive polling, but it was reverted after broad certification exposed an independent input-fixture regression; the shipped driver still contains the bounded wait. Adaptive polling remains the authority: unchanged evidence never exits early, positive evidence still requires two consecutive positive post-action captures, perfect drag-shape evidence can still complete on the first capture, and pixel evidence remains evidence rather than semantic confirmation. Posted-click activation settle remains in place as well; Windows provides no supported cross-process completion callback for an arbitrary posted mouse message, and asynchronous removal of `WS_EX_NOACTIVATE` would reopen the foreground-activation race.

Focused release evidence for the reverted prototype (`evals/results/visual-idle-removal-focused/0.68.0-20261201T080145Z.json`): **4 pass / 0 fail / 0 unknown**; Qt visual-verify click 0.144 s with 9188 changed pixels, Notepad Return 0.172 s, scroll 0.217 s, and fresh-window type 0.276 s. The prototype removal is not shipped. The apparently independent SDL/Tk/Electron failures were later reproduced as transient active-machine interference rather than a driver regression: after restoring the clean driver, all four affected rows passed (`evals/results/affected-after-restore/0.68.0-20261201T082136Z.json`), the SDL row passed with exact oracle event coordinates (`evals/results/sdl-coordinate-instrumented/0.68.0-20261201T082031Z.json`), and the following broad run had no input-matrix failures. The remaining broad Notepad save failure also passed on focused repro (`evals/results/notepad-save-repro/0.68.0-20261201T082657Z.json`).


### Downstream integrator reverse-engineering route (2026-12-01)

The user identified Grok Bot plus open-source Hermes Agent and OpenBot as useful reverse-engineering comparisons. Initial source/doc mining confirms that Hermes Agent and OpenBot are direct downstream `cua-driver` integrators, while Grok Bot teardowns expose a different cloud-VM/noVNC/approval-guard architecture.

Actionable downstream facts already extracted:

- Both Hermes and OpenBot spawn `cua-driver` with `CUA_DRIVER_RS_TELEMETRY_ENABLED=0`; OpenBot also sets `CUA_DRIVER_RS_UPDATE_CHECK=0` because it pins the driver and vendor analytics/update checks were not user-selected. The eval harness now does the same for its private MCP runtime (`evals/cua_mcp.py`), with smoke evidence `evals/results/privacy-env-smoke/0.68.0-20261201T083608Z.json`.
- Hermes bounds the driver's accessibility walk (`ax_max_elements`, default 200) rather than merely trimming the model response, because unbounded collection is latency the model never benefits from. This validates the driver's existing `max_elements`/compact-read direction.
- Hermes treats schema support as live evidence: it probes whether `delivery_mode` and enum values such as `tree_format:"elements"` exist before using them and refuses foreground escalation on older drivers instead of silently downgrading to background. That is a contract-stability requirement for any downstream client.
- OpenBot starts one long-lived `serve` daemon and gives providers short-lived MCP proxies. It deliberately uses a private runtime directory, a stable random Windows pipe name, a pinned hash-checked binary, `CUA_DRIVER_EMBEDDED=1`, and no driver overlay; it draws per-display cursors itself. Our driver already uses a current-user ACL and first-instance pipe reservation, but stable endpoint ownership/rotation remains an integration concern rather than a reason to expose the fixed pipe broadly.
- OpenBot removes cursor-control tools when running with `--no-overlay` and reimplements cursor placement from `run_steps` plus screenshot-width geometry. This independently validates the fork's treatment of the visible cursor as cosmetic rather than an input actuator.
- OpenBot documents upstream platform workarounds worth keeping on the comparison matrix: macOS `ax_window_unresolved` screenshot-only reads, X11 foreground rewriting because background input creates a persistent master input device, iPhone Mirroring desktop-scope HID input, and a 60 ms click gap for mirror/report-rate reasons. They are not Windows gaps, but they are exactly the kind of evidence-backed platform adaptation this fork should preserve rather than paper over.
- Grok Bot public teardowns describe a thin local client plus remote cloud computer: the interesting local engineering is the approval guard and the boundary between user machine and assistant machine. That is a different trust model from cua-driver's local exact-window authorization; comparisons should focus on guard UX, credential handoff, remote display/input evidence, and hidden-window stale-frame failure modes rather than copying its architecture.

Implemented consequence: driver commit `f7776ee` makes telemetry and update checks opt-in in this downstream-personal fork rather than merely disabled by integrators. Validation: release build passed, cua-driver binary unit suite passed 386/386, and installed hash `1a01db9e9703980bf0633c2dbb54e885181009d0d98a1eef645843e760f74b51` matches the exact release target binary. Remaining candidates: evaluate stable random pipe endpoint support for embedded downstreams and compare Hermes/OpenBot approval/capture-after ergonomics against the kit skill without weakening exact-window authorization.



### Occlusion diagnostics (2026-12-01)

Driver commit `9e40f9b` makes strict-background coordinate-injection refusals identify the hit-test winner instead of reporting only an anonymous occlusion. The structured `cause` now includes the occluder HWND, pid, class, and a bounded whitespace-normalized title for clicks and drags. Live controlled proof (`evals/results/occluder-diagnostic-smoke/tk-occluded-click.json`): a harness-owned Calculator covering a Tk visual-only Send control produced `code=background_occluded`, `effect=refused`, safe retry disposition, and cause `occluder hwnd=0xe1044 pid=1972 class='ApplicationFrameWindow' title='Calculator'`. Focused injection/delivery unit tests pass **17/17** (plus one intentionally ignored interactive virtual-desktop test). This is diagnostic-only: successful input routing and strict foreground semantics are unchanged.

### Adaptive WGC freshness-window deduplication (2026-12-01)

Driver commit `9633404` removes a duplicated compositor-freshness wait inside adaptive visual verification. The first post-action capture still uses WGC's normal late-frame wait because no outer timing window has elapsed. Later captures may reuse queued/retained warm-session evidence only after measured time since the previous capture is at least WGC's 48 ms compositor-race window; the invariant is measured at runtime rather than inferred from the nominal 50 ms poll interval, so a budget-clipped final poll cannot accidentally weaken freshness. Normal screenshots and first adaptive captures keep the conservative behavior.

Evidence semantics are unchanged: unchanged evidence never exits early, positive evidence still requires two consecutive positive post-action captures, exact pixel drift is tolerated only after positivity is already established, perfect shape evidence can still complete on the first capture, and visual evidence remains evidence rather than semantic confirmation.

Focused final evidence (`evals/results/visual-freshness-final/0.68.0-20261201T091352Z.json`): **5 pass / 0 fail / 0 unknown**. Broad final evidence (`evals/results/broad-visual-freshness/0.68.0-20261201T091859Z.json`): **29 pass / 0 fail / 2 unknown of 31**, with only deliberate clipboard/Settings active-machine refusals. Broad-suite visual latencies were type 0.203 s, Return 0.140 s, scroll 0.189 s, Qt visual-verify click 0.149 s; Ctrl+N remained noisy at 0.382 s because it takes the foreground-escalation path. Platform suite: **403 passed / 0 failed / 9 ignored**. Installed release hash: `512ceda7f45e9600ae3869ed905d078976e20e52059c02101c96909b68c8d468`.

The privacy-opt-in baseline before this change was also green (`evals/results/broad-privacy-optin-baseline/0.68.0-20261201T085229Z.json`): **29 pass / 0 fail / 2 unknown of 31** on driver commit `f7776ee`.


### Automatic-update opt-in is now user-configurable (2026-12-01)

Driver commit `9eac91c` closes the contract gap left by commit `f7776ee`: automatic update checks remain privacy-preserving off by default, but users can now opt in through the ordinary persistent config surface rather than hand-editing JSON or setting process environment. `set_config` / `get_config` expose `update_check_enabled` on Windows, Linux, and macOS; the CLI documents `cua-driver config set update_check_enabled true`; and `config reset` restores the opt-out default. Explicit `check-update` remains user-initiated and independent of the background-check preference.

Validation: `cargo check` passed for `cua-driver-core`, `platform-windows`, `platform-linux`, `platform-macos`, and `cua-driver`; the cua-driver binary unit suite passed **386/386**; `protocol_tools_call_test` passed **3/3** with the new true/false persistence assertions; and an isolated-HOME release-binary MCP smoke proved `set_config(update_check_enabled=true)` wrote `.cua-driver/config.json`, `get_config` reported true, and resetting false round-tripped. The installed release binary hash is `843bf1b51ffd314cf48fb5be7ee64960c1aa200bf4127730b89e8f1d9e04c801`, matching the exact target binary.

Known unrelated validation caveat: `protocol_schema_test::tools_list_schema_shape` still rejects the pre-existing top-level drag `anyOf` under its Bedrock-schema lint. That failure is independent of this config change and does not involve `set_config`.


### Drag schema Bedrock compatibility (2026-12-01)

Driver commit `177fcfa` removes the drag tool's top-level `anyOf` input-schema combinator because the shared protocol schema lint rejects top-level combinators for Bedrock compatibility. Runtime normalization still owns and enforces the endpoint/path/strokes shape constraints, including mutual exclusion and endpoint consistency, so behavior is unchanged while `tools/list` is consumable by stricter model-tooling runtimes.

Validation: drag unit tests **17/17**, full `protocol_schema_test` **3/3** including `tools_list_schema_shape`, and `schema_consistency_test` **4/4** all pass. Release build passed; installed hash `025d7f6c804b37af605263ad725a708ecd29b4456740c3d2db6d2a444f6c6cd3` matches the exact target binary.


### Canonical update-config path consistency (2026-12-01)

Driver commit `b2446b9` makes the update checker read the same canonical `~/.cua-driver/config.json` that `set_config` writes, rather than resolving a separate installation-namespace config in explicitly installed source builds. The unit seam now injects the config path explicitly, so tests prove the true/false opt-in semantics without relying on process-global environment mutation.

Validation: full cua-driver binary unit suite **386/386**, targeted true/false config tests pass, and release build passed. Installed hash `7f5c33765539038d00a276b458a0982b2a9cdeeb5cdba63d76a78b6012127294` matches the exact target binary. GUI regression evidence remains `evals/results/broad-post-schema-config/0.68.0-20261201T100505Z.json` (**29 pass / 0 fail / 2 intentional unknown of 31**) because this change affects update-check configuration only, not input/capture paths.

### Second-pass downstream ranking and screenshot transport measurement (2026-12-01)

Second-pass ranking of the Grok/Hermes/OpenBot leads:

1. **Privacy/update ownership** — highest confidence and already shipped (`f7776ee`, `9eac91c`, `b2446b9`).
2. **Stable private embedded endpoints** — mostly already present in this fork through private runtime endpoints, first-instance reservation, and current-user ACLs. The remaining work is integrator documentation, not loosening fixed-pipe security.
3. **Screenshot transport economics** — worth measuring before copying grokbot-cdp's JPEG default. Hermes deduplicates after receipt for model-token cost; grokbot-cdp uses JPEG because its websocket screenshot transport is reliability-sensitive. Those are related but different problems.
4. **Cursor overlay ownership** — the fork already treats the cursor as cosmetic and input-independent; no driver change is indicated beyond the documentation already shipped.
5. **Display-sleep ownership** — important for macOS OpenBot, not a Windows-specific gap in the current fork.
6. **Approval/credential UX** — useful product lessons, but not primitive driver behavior: cua-driver should keep exact-window authorization and must not infer that arbitrary typed text is a shell command or secret.

New measured evidence has two endpoints. For a flat 1200x640 Notepad window, exact MCP wire cost is near parity: **48,897 bytes PNG** versus **46,385 bytes JPEG quality 85** in the final repeated run (ratio **0.949**), after an earlier flat capture measured **45,115** versus **45,151** (ratio **1.001**). JPEG is therefore not a universal smaller-screenshot default: flat UI/text often compresses at least as well as PNG and PNG remains exact. For a visibly rendered 1200x856 continuous-tone browser canvas, the same wire measurement was **2,464,622 bytes PNG** versus **214,869 bytes JPEG quality 85** (ratio **0.087**, about **11.5x smaller**). JPEG is therefore strongly appropriate for continuous-tone/photographic content where lossy compression is acceptable. The `notepad-screenshot-encoding-transport` and `browser-screenshot-encoding-transport` eval rows keep both endpoints executable rather than folklore (`evals/results/encoding-transport-final2/0.68.0-20261201T111741Z.json`).

Driver schema guidance has been corrected from that evidence in `e0eff04`: Windows `format` and macOS `screenshot_format` descriptions now say PNG is exact and often as small or smaller for flat UI/text, while JPEG is lossy but can be much smaller for continuous-tone or photographic content. Platform differences are preserved: Windows JPEG still mints/keeps capture identity behavior documented as unchanged, while macOS JPEG drops alpha and mints no `capture_id`. Focused schema tests pin the content-dependent wording, `protocol_schema_test` passes **3/3**, and release-binary evidence against the installed schema build is `evals/results/encoding-schema-final/0.68.0-20261201T112515Z.json` (**2 pass / 0 fail / 0 unknown**). The installed release binary hash after this schema-only change is `b652c82c9e28798fb50efe02a9d14bff848944676d6c5a31f59a59a5f69abefe`, matching the exact release target.

A driver-side screenshot-digest/deduplication feature was considered and deferred: capture identity already exists for action admission, while transcript-level image suppression is client policy (as Hermes implements) rather than driver semantics. Adding another hash to every screenshot response would cost driver time without solving the model-context policy problem.

### SDL high-DPI eval coordinate-space fix (2026-12-01)

The repeated SDL failure was a fixture environment bug, not a driver input regression. On the current high-DPI workstation the pygame/SDL window was physically about 1140 px wide while the fixture oracle still interpreted mouse positions in its 760-wide logical coordinate space. A click at screenshot x=389.5 reached SDL as x=259, selecting Save instead of Send. Forcing SDL per-monitor-v2 DPI awareness before pygame initialization makes logical and physical pixels match. Final proof (`evals/results/sdl-dpi-fix-final/0.68.0-20261201T103355Z.json`): strict-background click selected Send exactly once at oracle position `[393,220]`, changed 9360 repaint pixels, preserved foreground owner pid, and completed in **0.098 s**. The negative unawareness experiment remained misscaled, confirming DPI awareness rather than input routing as the cause.

### Tk strict-background SendInput routing and visual-harness rendering stability (2026-12-01)

The repeated Tk visual-only zero-event failure was not explained by occlusion, coordinate translation, or a missing activation guard. Controlled low-level evidence showed synthetic pen/touch injection reporting success while the Tk oracle emitted zero `ButtonPress` events and no promoted mouse input was observable. Tk's retained-mode input path depends on live mouse-button state, so successful synthetic pointer injection is not sufficient evidence of a legacy click. The visual-only fixture was also made per-monitor-DPI-aware because DPI virtualization had earlier made physical screenshot coordinates land on the wrong card.

The driver therefore now uses a narrow Tk-only strict-background route: hit-test the exact visible point, refuse occlusion rather than raising the target, arm `WS_EX_NOACTIVATE`, perform the real SendInput click, and restore the user's cursor before returning. It does not use the older temporary-topmost compatibility path. Focused final evidence (`evals/results/input-surfaces-strict-final/0.68.0-20261201T134905Z.json`) passed browser canvas, Electron, Tk, Qt, and SDL **5/5**; Tk selected Send exactly once in 0.068 s at oracle `[393,219]` with foreground ownership unchanged. Cursor-preservation proof (`evals/results/tk-cursor-restore-proof/0.68.0-20261201T135107Z.json`) passed with the physical cursor exactly unchanged at `[1494,594]` and elapsed input latency 0.085 s. The result text and skill documentation explicitly disclose the momentary in-call real-cursor borrow; this is a Tk-specific transport tradeoff, not a general background-input pattern.

Two rendering flakes were harness/environment facts rather than input regressions. Chromium can defer the first accelerated-canvas composite for a freshly navigated background window: the canvas backing store may contain content while the native capture remains blank. The eval now performs a deterministic one-pixel frame change to invalidate that first composite. WPF hardware composition can produce a blank client area when the workstation is near its GPU memory limit; the fixture now opts into software rendering because GPU composition is irrelevant to the input contract being measured. Focused final candidate proof (`evals/results/final-candidate-smoke/0.68.0-20261201T140638Z.json`) passed browser canvas, WPF canvas, and Tk visual-only rows **3/3** on the exact installed release binary. Permanent negative-control evidence (`evals/results/tk-occlusion-control4/0.68.0-20261201T142245Z.json`) covers the Tk target with Calculator and proves `background_occluded`, zero oracle events, unchanged foreground, and an unmoved cursor. Positive Tk/Electron regression remains **2/2** (`evals/results/occlusion-row-regression/0.68.0-20261201T142311Z.json`). Final broad evidence (`evals/results/broad-strict-background-recert/0.68.0-20261201T141158Z.json`) passed **31 pass / 0 fail / 2 unknown of 33**; the two unknowns remain deliberate clipboard/Settings active-machine safety refusals. Installed driver SHA-256 `79b95262475e8bc2b4bc20b136d2560e234d4f616da0b2498379d7368ebe7368` matches the exact release target binary.

### Cross-platform contract correction: Tk strict background must refuse (2026-12-01)

Independent review of the Tk SendInput prototype found a decisive cross-platform contract: macOS already classifies Tk as a pointer-reading toolkit, strict background must never move the real pointer, and restoration after a temporary borrow does not make the disturbance background-safe. The Windows SendInput route was therefore a semantic violation even though its endpoint cursor/foreground proofs passed. It also lacked global serialization and continuous disturbance evidence.

The corrected Windows behavior is honest refusal: strict/preferred background clicks, click variants, and drags on Tk return structured `background_unavailable` with `reason:"pointer_reading_toolkit"` and `toolkit:"tk"`, while explicit `delivery_mode:"foreground"` remains the supported escalation. The eval contract now requires zero oracle input, unchanged foreground/cursor across the refusal, exactly one successful foreground delivery after explicit escalation, and matching click/double-click/right-click/drag refusals. The earlier SendInput/occlusion evidence remains useful negative evidence about transport behavior but is not a valid strict-background certification.

Focused pre-final certification (`evals/results/tk-contract-focused/0.68.0-20261201T144704Z.json`) passed **7/7**: browser canvas, WPF fallback, the corrected Tk contract, the Tk occlusion control, and Qt click/double-click/right-click rows. The Tk row recorded `code=background_unavailable`, `reason=pointer_reading_toolkit`, and `toolkit=tk` for click, double-click, right-click, and drag; zero input reached the oracle during strict refusals; explicit foreground delivery selected Send exactly once at `[393,219]`; and foreground/cursor ownership remained unchanged across the refusal path. The focused occlusion-control rerun (`evals/results/tk-occlusion-focused-final/0.68.0-20261201T144838Z.json`) also passed. The platform unit suite passed **406 passed / 0 failed / 9 ignored**.

Exact final installed-binary certification (`evals/results/tk-contract-final-binary/0.68.0-20261201T145555Z.json`) passed **7/7** on SHA-256 `00d1d25ae3ae9b95ceabe456464dd3db77d36aebbb2ad4a0614dffbd43fb6b04`; the installed `dist/cua-driver-0.68.0-cua-plus.exe` hash exactly matches the release target binary.


### MSAA/LibreOffice strict-background semantics (2026-12-01)

The same pointer-reading contract audit exposed a narrower MSAA violation: LibreOffice/VCL element clicks used a coordinate SendInput fallback even when the caller had not authorized foreground delivery. The corrected driver now invokes retained MSAA elements through `accDoDefaultAction` for strict/preferred background default clicks. That semantic route neither moves the hardware cursor nor depends on target z-order. MSAA split-button `action:"expand"` is different: expansion has no background-safe accessible action, so strict background now returns structured `background_unavailable` instead of borrowing the hardware pointer. Explicit `delivery_mode:"foreground"` remains the supported coordinate route for the dropdown half.

Exact installed-binary evidence: both LibreOffice harness rows passed against `dist/cua-driver-0.68.0-cua-plus.exe` (`evals/results/msaa-lo-exact-release-tests.log`). The strict Font Color expansion refusal returned `code=background_unavailable`, opened no window, and preserved cursor/foreground; the strict File→New→Spreadsheet MSAA action opened Calc while preserving cursor and foreground; explicit foreground expansion opened the Font Color picker. Focused Tk regression evidence on the same binary (`evals/results/msaa-tk-contract-final/0.68.0-20261201T153826Z.json`) passed **2/2**. `protocol_schema_test` passed **3/3** and `schema_consistency_test` passed **4/4**. Installed driver SHA-256 `51dc557767ea4afc0caf1bce89949051f6c50d28920b1de2708ad21ea511b181` matches the release target binary exactly.

### Chromium click-variant routing audit and dead SendInput cleanup (2026-12-01)

The next pointer-contract audit concerned Chromium/Electron `double_click` and `right_click`: both tools still carried a legacy `chromium_click_short_circuit` that routed through nonactivating real-pointer `SendInput`. Code inspection showed that the newer `would_be_silently_dropped` branch runs first for every window recognized by the same Chromium predicate and uses synthetic-pointer injection instead. Before treating that as proof, the behavior was measured with a DOM oracle.

The new permanent `browser-canvas-click-variants` eval serves `evals/fixtures/canvas-clicks.html` over loopback HTTP, publishes click/double-click/contextmenu counts in the tab title, selects a target away from the current hardware cursor, and uses explicit `delivery_mode:"background"`. Exact final evidence (`evals/results/chromium-click-cleanup-final/0.68.0-20261201T161045Z.json`) passed **5 pass / 0 fail / 0 unknown**. The browser row observed exactly `click=2, double=1` for one double-click and then `right=1` for one right-click; route text was synthetic injection with no foreground swap; Calculator foreground owner pid 1972 remained unchanged; and the hardware cursor stayed at `[169,245]` while input landed at screen `[309,245]`. Browser multi-stroke drag, Electron embedded drag, the Tk pointer-reading refusal/foreground-escalation contract, and the Tk occlusion negative control all passed in the same exact-binary matrix.

Because the measurement proved the legacy branch unreachable and unnecessary, driver commit `25f2121` removes `chromium_click_short_circuit`, the nonactivating `send_click_synthesized`/`send_click_synthesized_mods` wrappers, and the `ClickMode::NonActivating` z-order/cursor-borrow machinery. This is a preventive contract cleanup rather than a behavior change: strict/preferred background Chromium click variants use synthetic injection, while explicit foreground SendInput and desktop-scope click behavior remain intact. Platform validation passed **406 passed / 0 failed / 9 ignored**, `cargo check -p platform-windows` passed, and the release build passed. Installed driver SHA-256 `aa483359db41a7a96a23fb75cb1bcf186cd860a18ac0be1f88eb487906c5d850` matches the exact release target binary.

### Chromium hotkey foreground fallback and transactional pixel focus (2026-12-01)

The keyboard audit found that non-XAML `hotkey` advertised `allow_foreground_fallback` but the legacy Win32/Chromium branch ignored it: drop-prone background chords returned `background_unavailable` before the SendInput decision, which was gated only on explicit `delivery_mode:"foreground"`. The same branch also performed an x/y focus click before deciding that a strict-background chord was impossible, so a refusal could leak the click half of an action whose hotkey half never ran.

Driver commit `cbaffea` preflights the hotkey capability before any pixel focus click. Strict background still refuses with `background_unavailable` and leaks zero input; preferred background with `allow_foreground_fallback:true` may use the existing foreground SendInput/focus-borrow transaction, and the result text explicitly says `allow_foreground_fallback`. The permanent `browser-hotkey-foreground-fallback` eval serves `evals/fixtures/key-hotkey.html`, uses a DOM keydown oracle in the tab title, and captures a fresh screenshot before the pixel-focused fallback. It first failed against the prior installed binary with `background_unavailable` even when fallback was requested (`evals/results/browser-hotkey-prefail/0.68.0-20261201T162029Z.json`), then passed on the corrected build.

Exact final evidence (`evals/results/browser-hotkey-final/0.68.0-20261201T163209Z.json` and focused matrix `evals/results/hotkey-focused-final/0.68.0-20261201T163315Z.json`) passed **5 pass / 0 fail / 0 unknown**. The browser row observed zero Ctrl+Shift+H DOM events during strict refusal, exactly one DOM keydown after the per-call fallback, route text `SendInput (allow_foreground_fallback)`, focus borrowed for 18 ms in the exact final proof and restored, Calculator foreground ownership unchanged, and the hardware cursor unchanged at `[169,245]`. Notepad type/hotkey/press regressions and the Chromium click-variant row passed in the same exact installed-binary matrix. Platform validation after adding the routing unit test passed **407 passed / 0 failed / 9 ignored**; schema suites passed **3/3** and **4/4**. Installed driver SHA-256 `aedd6f1c69fb3e2ef29eb7d34b5a4a5c2b492f662039b070e6e93c8b5c2a4ea2` matches the exact release target binary.
