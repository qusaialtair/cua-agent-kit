---
name: cua-computer-use
description: Operate real GUI applications through the cua-driver MCP server or CLI when a task genuinely requires desktop application control. Use for clicking, typing, reading window state, window layout, clipboard access, and browser automation on Windows, macOS, or Linux, especially when background operation must not steal the user's pointer or focus.
---

# Cua computer use

Cua Driver (`cua-driver`, from trycua/cua) is an accessibility-first computer-use driver. Prefer an application API, CLI, or file operation when one can satisfy the task. Use GUI control only when the outcome lives in a window.

## Structured refusals are guidance — follow next_call

cua-driver errors are part of the tool contract, not dead ends. When a call is refused with structured fields like `next_call`/`suggestion`, that is the driver telling you the exact safe way to proceed. Example proven in the kit evals: `hotkey` Ctrl+N on modern Notepad fails with `xaml_accelerator_not_found` because XAML targets ignore injected background keys and Notepad advertises no UIA accelerator — the refusal names `allow_foreground_fallback:true` as the explicit per-call opt-in. Retrying with it succeeds (focus is borrowed and restored, reported in the result). Never treat a structured refusal as final failure before reading its recovery fields; equally, never bypass them with your own foreground tricks — the ladder exists to protect the user's focus and prevent double-fired input.

## Setup facts

- MCP command: the **absolute** path to `cua-driver` with args `["mcp"]`. Do not use bare `cua-driver` in GUI-launched agent configs; it is often not on that app's PATH.
- Windows install: `irm https://cua.ai/driver/install.ps1 | iex` (if `cua.ai` is unreachable, `install.ps1` falls back to `trycua/cua` GitHub Releases `cua-driver-rs-v*`).
- macOS/Linux install: `/bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"` (with automatic GitHub Releases fallback in `install.sh`).
- Health checks: `cua-driver --version`, `cua-driver doctor`, `cua-driver list-tools`, `cua-driver describe <tool>`.
- One-shot CLI calls use the daemon (`cua-driver call <tool> '<json>'`). On Windows PowerShell 5.1, pipe JSON via stdin (`'{"pid":1234,"window_id":5678}' | cua-driver call ...`) so quotes are not stripped. A persistent MCP stdio connection can own a private runtime on Windows/Linux and avoids daemon-version mismatch.

## Hybrid application routes

Before driving a complex application with GUI input, run `python tools/cua_preflight.py` (when the kit repo is present) or check whether a `hybrid-*` skill exists for it (`skills/hybrid/<app>/SKILL.md`, e.g., Fusion 360, SolidWorks, Blender, Excel, KiCad, Chromium). If one exists, read that skill before mutating the app:

- use the native channel (MCP, COM, IPC, or CLI) for precise, bulk, or semantic work;
- use `cua-driver` for visual state, dialogs, UI-only controls, and opposite-channel verification;
- for custom-painted toolbars or canvas targets with no UIA rows, use `python tools/cua_vision.py grid <shot.png> <grid.png> --crop x1,y1,x2,y2 --scale 2` to read exact screenshot-space coordinates without guessing, and `cua_vision.py diff before.png after.png` to verify visual change and locate `changed_bbox`;
- fall back to CU-only only when the skill permits it, and report reduced semantic confidence.

## Core loop

1. Discover with `list_windows({app})` or open with `launch_app({...})`. Keep the exact `pid` and `window_id`.
2. Read the exact window narrowly:
   - On **official `cua-driver` (`0.68.0`/`0.69.0`)**, use `get_window_state({pid, window_id, max_elements:250, query:"...", include_screenshot:false})` and incremental `since:"latest"`. Parameters like `detail:"skeleton"` and `drill` are **Cua+ fork extensions** and are rejected by `additionalProperties: false` on official builds — check the tool schema before passing them. Further fork extensions (post-`0.68.0-cua-plus` builds): `include_bounds:true` on `get_window_state` annotates markdown rows with compact bounds `@(x,y wxh)` — the correct answer for `content[]`-only MCP hosts, which otherwise receive no coordinates at all; and `keep_foreground:true` on `click` skips foreground restore after the click, preserving same-process popup menus/dialogs (Qt/Win32) that a focus bounce would dismiss — use it when clicking menu items or toolbar buttons that open popups.
   - Keep `tree_format:"markdown"` (the default) in interactive LLM sessions. `tree_format:"elements"` writes rows only into `structuredContent.elements`, which `content[]`-only MCP hosts omit while still invalidating prior `element_token`s.
   - Pass `include_screenshot:false` when you only need UIA tokens, and note that a tree-only read leaves no screenshot frame for pixel `x,y` actions. Follow with `get_window_state({pid, window_id, include_accessibility_tree:false, screenshot_out_file:"..."})` to capture pixels without invalidating current `element_token`s.
3. Act on row `[N]` with `element_token: "<snapshot_id>:<N>"`. Never invent an index or reuse a token after a newer snapshot of that window.
4. Prefer `run_steps({steps:[...], observe:{}})` for a sequence you already know. It batches actions and returns the changed state. Use `run_script` for loops/branches.
5. Verify the postcondition from fresh state or `verify_state`. `Sent`, `effect:"unverifiable"`, and `unknown` are **not success**. Nuance: `effect:"unverifiable"` with an attached observation that already shows the intended change means the action very likely landed — confirm with one cheap fresh read instead of re-acting (repeating a stateful action can double-fire it). `unverifiable` plus a fresh read showing NO change means the input did not land — see the mouse escalation ladder below.
6. End your lifecycle session with `end_session`; never stop a shared daemon just because your task ended.

## Windows rules that bite

- Modern Windows Store apps need their AUMID. Common examples: Calculator `Microsoft.WindowsCalculator_8wekyb3d8bbwe!App`, Notepad `Microsoft.WindowsNotepad_8wekyb3d8bbwe!App`, Paint `Microsoft.Paint_8wekyb3d8bbwe!App`, Settings `windows.immersivecontrolpanel_cw5n1h2txyewy!Microsoft.Windows.ImmersiveControlPanel`.
- UWP windows often have an inner content HWND and an outer `ApplicationFrameHost` HWND. Trust the `(pid, window_id)` returned by `launch_app` and prove it with `get_window_state`; an inner HWND can have an empty tree.
- Do not pass `start_minimized` for a UWP app you intend to drive visually. A minimized UWP frame can produce an empty tree and unclickable iconic coordinates.
- Win11 Notepad is single-instance and restores prior tabs. Never type into an existing tab. Open a distinguishable new window when possible, click **Add New Tab**, write only there, and close only harness-created tabs without saving.
- `hotkey` on modern XAML/UWP apps works only when an element exposes a matching AcceleratorKey; in Win11 Notepad Ctrl combinations commonly fail. Click the control or menu item instead.
- `verify_state.expect` is a list of predicates, for example `{"element":{"selector":{"role":"Document"},"value_equals":"..."}}` or `{"window":{"bounds":{...,"tolerance_px":5}}}`. `unknown` is not success; Notepad document values currently often report `untrusted_source`.
- Keep `delivery_mode:"background"` (the default). Do not request foreground delivery unless the user explicitly authorized visible control and the driver refused the background route.
- Mouse escalation ladder: composition-hosted XAML canvas drags (Windows 11 Paint, WinUI3/DesktopChildSiteBridge surfaces) cannot land through posted background mouse messages. Cua+ now detects that structure before input: strict `delivery_mode:"background"` returns `background_unavailable` instead of silently reporting a no-op. When the user's task permits brief visible control, do **not** treat Paint drawing as impossible and do not retry identical background input. Prefer `run_steps` with `foreground_fallback:true` for the action batch; the driver tries background first, retries only the impossible step in the foreground inside the same MCP call, and restores focus. For a direct one-off `drag`, pass `allow_foreground_fallback:true` with `delivery_mode` omitted. Reserve explicit `delivery_mode:"foreground"` for cases where you already know foreground is required. Measured proof on the kit eval: strict background 0 px changed; direct fallback drew 1305 changed/948 dark px in 0.553 s; batch fallback drew 1298 changed px in 0.568 s, one MCP call each. For drawing, prefer the `drag` `path` array (complete ordered polyline, including start and end) instead of simulating curves with many separate endpoint drags; the V-path eval changed 170/127 pixels at the interior vertex while the endpoint-chord center changed 0 px. For drawings that need pen lifts, use `strokes`: an ordered array of disconnected polylines, each with its own press/release. The final multi-stroke Paint eval changed both separated line crops (485/323 and 487/322 pixels) while the inter-stroke connector crop changed exactly 0 px in one 0.779 s MCP call. The kit helper `tools/drawing_primitives.py` can generate validated primitive/Bézier/cat-face stroke arrays within those limits; its 14-stroke/93-point cat face passed on Paint in 1.665 s as one MCP call, with eye/ear/whisker crops measurably changed and the geometrically clearest pen-lift probe exactly unchanged. When you need immediate evidence on canvas-like surfaces, pass `visual_verify:true` on `drag`: the driver compares raw before/after window captures and returns stable `evidence` with `kind:"screenshot_comparison"`, machine-readable `visual_verification` metrics (including `shape_match` centerline coverage and unexpected-ink counts when drag geometry is available), and a capture-pixel evidence region cropped around the drag path/stroke union when scale metadata is available. The comparison uses bounded adaptive recapture instead of a fixed post-action sleep: perfect shape evidence can return on the first post-action capture, while imperfect positive evidence is polled briefly for stability. Treat it as evidence, not confirmation; a zero-change result is a strong no-op signal, while nonzero change still needs task-level interpretation.
- Chromium/HTML canvas drags are different from Paint: keep strict `delivery_mode:"background"` first. Cua+ detects Chromium's posted-input drop and uses coordinate-routed synthetic pen/touch injection. Measured isolated-browser proof: two disconnected canvas strokes in 0.711 s, 322/322 shape-centerline samples covered, zero unexpected pixels, zero connector pixels, and the foreground owner pid stayed unchanged. Use `visual_verify:true`; do not foreground merely because the target is a canvas.
- Electron embedded-Chromium drags remain background-capable: the measured harness drag used strict `delivery_mode:background` through synthetic-pen injection in 0.444 s, changed the independent UIA mirror from `drag_status=idle` to `drag_status=dropped`, and preserved foreground ownership. Do not foreground merely because the Chromium surface is embedded in Electron. If a packaged Electron harness/app exits immediately on this workstation, strip the global `ELECTRON_RUN_AS_NODE=1` from its child environment before concluding the app is broken.
- Custom-painted Tk/visual-only canvas clicks can remain strict-background: posted input is ignored, but coordinate-routed synthetic-pen injection works. Cua+ now keeps `WS_EX_NOACTIVATE` armed through asynchronous pen-promotion processing; measured proof selected the Send card exactly once in 0.115 s, repainted 3252 status-region px, and preserved foreground owner pid across four passes. For visual-only surfaces, prefer an app-owned behavioral oracle or fresh screenshot because driver `effect:"unverifiable"` is still honest.
- Scrolls support the same opt-in visual evidence as clicks: pass `visual_verify:true` on `scroll` when the document/custom surface has no semantic scroll-position oracle. Windows compares full-window pixels before/after with bounded adaptive recapture. Focused Notepad proof returned 104,524 changed pixels and the independent PNG diff also passed. As with clicks, this is evidence rather than confirmation.
- Visual evidence now covers the main input primitives: `click`, `double_click`, `right_click`, `drag`, `scroll`, `type_text`, `press_key`, and `hotkey` accept `visual_verify:true` on Windows. The driver compares raw full-window pixels before/after with bounded adaptive recapture (up to 500 ms for deferred effects; stable positive changes usually return sooner). Use semantic/UIA/file/behavioural oracles when available because pixel evidence is not confirmation.
- Pixel clicks now support opt-in visual evidence: pass `visual_verify:true` when a canvas/custom control may not expose a semantic oracle. Windows compares raw full-window captures before/after the click with bounded adaptive recapture and returns `visual_verification` plus screenshot-comparison evidence. Focused Qt proof: strict background input plus evidence completed in 0.418 s, detected 4447 changed pixels, preserved foreground, and the app-owned oracle still proved exactly one Send selection. This is evidence, not confirmation; unchanged pixels are a strong no-op signal, while changed pixels still need task-level interpretation.
- Qt custom-painted widgets are not Tk: ordinary Qt widget clicks can accept strict-background posted mouse input. Measured proof selected Send exactly once in 0.070 s, changed 554 status-region px, and preserved foreground owner pid across four passes. Keep background-first behavior and verify with an app-owned oracle/screenshot; do not foreground merely because a Qt surface is custom-painted.
- The visible agent cursor is cosmetic, not the input actuator. Windows previously let a cross-screen cursor glide add about 1.1 s to direct clicks; Cua+ now caps direct visual synchronization at 250 ms and batch steps at 120 ms while the glide continues. Measured long-lived-suite clicks after prior injection: Tk 0.364 s, Qt 0.317 s, SDL 0.368 s. Prefer `run_steps`/`run_script` for chained actions rather than paying one direct visual synchronization per step.
- SDL/pygame accelerated game-loop surfaces are another distinct case: posted strict-background mouse input works, and Cua+ skips the futile UIA subtree hit-test on `pygame`/`SDL_app` windows. Measured D3D11 proof selected Send exactly once in 0.089 s (versus 1.088-1.113 s before the routing optimization), changed 9360 status-region px, and preserved foreground ownership across four passes.
- WinUI3 composition XAML input is foreground-bound for measured Slider drags: strict background refuses honestly with unchanged value/pixels, while per-call `allow_foreground_fallback:true` uses foreground SendInput. Measured proof: `slider_value` stayed 0 and pixels changed exactly 0 on refusal, then advanced to 79 with 270–310 changed pixels in 0.556–0.569 s across four passes. Separately, tree-only `get_window_state` re-reads now preserve unchanged screenshot coordinate frames on Windows; do not assume a pixel action needs a brand-new screenshot after a cheap tree-only re-read.
- WPF InkCanvas/stylus drags are different again: strict background correctly refuses `background_unavailable` because WPF's Wisp stylus path is foreground-bound. Measured proof: refusal changed exactly 0 px; per-call `allow_foreground_fallback:true` drew two disconnected strokes in 0.730–0.755 s with perfect 322/322 shape evidence and zero connector pixels. Use per-call foreground fallback only when the user authorizes visible control.
- Window identity: the process PID returned at launch can differ from the PID that owns the window you must target (observed with Notepad). Resolve identity by diffing `list_windows` before/after, then use the `(pid, window_id)` pair from the listing — never assume the launch PID owns the window.
- Closing windows: title-bar Close buttons can advertise Invoke yet receive only ineffective PostMessage clicks. Prefer in-app menu paths (File -> Exit / Close window) or verified close flows, and confirm closure with a fresh `list_windows`.
- Custom Qt toolbars & focus-dismissed popup menus: some Qt/desktop toolbars (e.g., Autodesk Fusion's `QATToolBar-0` and `QTABTabBar-0`) are custom-painted without child UIA buttons. Background pixel clicks can switch tabs, while dropdown menus may ignore background `PostMessage`. A single `delivery_mode:"foreground"` click immediately restores the prior foreground window afterward, which sends `WM_ACTIVATE(WA_INACTIVE)` and dismisses the menu before a follow-up step can land. For authorized multi-step menu flows, keep focus across steps with `bring_to_front` (or batch inside `run_steps`), or prefer the app's native API/MCP channel.
- Panel toggles shift coordinates: toggling sidebars (e.g., Fusion's Data Panel) shifts top-bar icons horizontally. Always capture a fresh screenshot before computing new pixel coordinates.

## Browser path

For Chrome/Edge page content, first choose the lane: use `agent-browser` when it is installed and the task is purely DOM/page mutation or extraction (it won the V2-4 local-form bake-off with the smallest agent-readable snapshots); use the typed browser tools below when exact native window identity, visible presentation, browser chrome, permission/download UI, or hybrid GUI verification matters. Never use desktop pointer input as a shortcut for DOM work:

1. Prefer a driver-owned isolated profile when login state is not needed: `browser_prepare({allow_launch:true, profile:{mode:"isolated_new"}, session})`.
2. List the `prepared_pid` windows, then bind with `get_browser_state({pid, window_id, session})`.
3. Snapshot a tab with `snapshot_format:"semantic_v2"`; act on current `refs` using `browser_type`, `browser_click`, `browser_pointer`, or `browser_navigate`.
4. Re-snapshot after navigation or mutation. Refs are session/document/snapshot scoped.
5. `end_session` closes a driver-owned isolated browser.

## Safety

- Do not touch passwords, payments, CAPTCHAs, anti-bot checks, or the user's open work.
- Do not close, type into, resize, or otherwise modify windows you did not open.
- Do not use desktop-scope input as a shortcut around exact-window refusals.
- Do not read or overwrite the clipboard on an active machine unless the user asked for that or you have proven it is empty.
- Confirm before destructive, irreversible, outward-facing actions (send, delete, purchase, publish).

## References

Load these only when needed:

- `references/WORKFLOW.md` — observation, batching, verification, coordinates.
- `references/WINDOWS.md` — Windows UWP/UIA details and failure map.
- `references/BROWSER.md` — exact browser binding and typed actions.
- `references/RUNTIME.md` — CLI versus MCP, sessions, daemon ownership.

This skill is adapted with attribution from the MIT-licensed upstream Cua Driver skill in `trycua/cua` (`libs/cua-driver/rust/Skills/cua-driver/`) and from operational notes in the reference `cua-computer-use` skill by the same project authors.
