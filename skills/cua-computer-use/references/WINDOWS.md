# Windows notes for Cua Driver

Adapted with attribution from the MIT-licensed upstream Cua Driver skill in `trycua/cua`.

## Launching packaged apps

Packaged Windows apps usually require an AUMID:

| App | AUMID |
|---|---|
| Calculator | `Microsoft.WindowsCalculator_8wekyb3d8bbwe!App` |
| Notepad | `Microsoft.WindowsNotepad_8wekyb3d8bbwe!App` |
| Paint | `Microsoft.Paint_8wekyb3d8bbwe!App` |
| Settings | `windows.immersivecontrolpanel_cw5n1h2txyewy!Microsoft.Windows.ImmersiveControlPanel` |
| Edge | `Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe!MicrosoftEdge` |

Use `list_apps` when the exact AUMID is unknown. For a Win32 executable use `path`; `additional_arguments` is the reliable argument field.

## HWNDs and ownership

A UWP app can expose an outer `ApplicationFrameHost` window and an inner app/CoreWindow window. They can belong to different process ids. `launch_app` normally returns the frame HWND, but always prove the exact `(pid, window_id)` with `get_window_state` before acting. `list_windows` may attribute only the inner content window to the app name. `debug_window_info({pid})` helps distinguish the owning executable and its HWNDs; it does not accept `window_id`.

Do not assume a launched process id owns the visible window. Explorer is especially prone to reusing an existing explorer process. When opening a folder, diff the exact window ids before and after launch and refuse the task if no new window is distinguishable.

`kill_app` in standard permission mode can refuse processes not proven to have been launched by that runtime. Prefer normal Close controls, Close Tab, or `end_session` cleanup for driver-owned browser sessions.

## UWP tree pitfalls

- A newly launched UWP tree can be empty or `ax_tree_empty` for a short time. Retry once with a bounded `timeout_ms` read or a `wait_for`/`verify_state` predicate rather than an arbitrary agent-side sleep.
- A minimized UWP frame can produce iconic coordinates and an empty tree. Do not use `start_minimized` for visual driving.
- Maximized UWP windows may have negative outer-frame coordinates or frames larger than the visible screenshot. Use `screenshot_frame` for pixel input.
- Standard mode can produce fewer rows than full UIAccess mode. Do not silently treat fewer rows as application absence.

## Background occlusion diagnostics

When strict background coordinate injection is refused as `background_occluded`, read the structured `cause`: it now identifies the hit-test winner with `occluder hwnd`, pid, class, and title when Windows can resolve them. Use that to distinguish a harness/user window covering the point from a surface-routing refusal. Do not raise the target implicitly; either remove/move the occluder with explicit authorization or retry the same action with `delivery_mode:"foreground"` when foreground borrowing is allowed.

## Screenshot encoding

`format:"png"` remains the safe default for text/flat UI and exact pixel evidence. Measured MCP wire cost was near parity for a flat 1200x640 Notepad window, but JPEG q85 was about 11.5x smaller on a visibly rendered continuous-tone 1200x856 browser canvas. Use `format:"jpeg"` only when lossy continuous-tone compression is acceptable; use `screenshot_out_file` when embedded base64 transport is unnecessary.

## App-specific notes

### Windows 11 Notepad

Notepad is single-instance and restores session tabs. Safe automation requires ownership boundaries:

1. Enumerate existing window ids.
2. Open a distinguishable new window; if Notepad only focuses an existing window, stop rather than typing into user work.
3. Verify the new window starts as one blank Untitled tab.
4. Click **Add New Tab** and verify the tab count increases before writing.
5. Write only in that fresh document. Close harness-created tabs and then the harness-created window; do not touch pre-existing windows or tabs.

The modern Document control exposes the complete text through UIA, including text outside the visible viewport. Therefore document value alone does not prove scrolling.

Ctrl hotkeys in modern Notepad often fail because the XAML controls do not expose matching AcceleratorKey patterns. Prefer clicking **Add New Tab** or File-menu rows. `press_key` may also be undeliverable depending on focus/caret ownership even after a successful ValuePattern write.

Chromium/Electron modifier hotkeys are a separate measured case. Posted background chords are classified as silently dropped; strict `delivery_mode:"background"` returns `background_unavailable` before performing any pixel focus click. If brief visible control is authorized, omit `delivery_mode` and pass `allow_foreground_fallback:true`; use fresh-screenshot page x/y when focus is uncertain. The driver reports the `SendInput (allow_foreground_fallback)` route and restores the prior foreground.

Pixel-focused `type_text` and `press_key` use the same rule. Strict background must return `background_unavailable` before the focus click; a refusal that clicks or focuses the page violates the contract. With explicit per-call fallback, the focus click may happen, but the text/key half must still use foreground SendInput on Chromium rather than posted input.

### Keyboard-first legacy operation

When a legacy or line-of-business app has no MCP/native API and no precise UIA Invoke/Value action, do not default to scrolling and pixel hunting. First inventory its keyboard surface: visible menu shortcut labels, UIA/MSAA `accelerator_key` / `access_key` properties in `get_window_state`, Alt/KeyTip ribbon sequences, vendor shortcut documentation, dialog mnemonics, and navigation keys. Prefer semantic menu invocation when a stable path exists; use vendor documentation or a brief KeyTip reveal to learn ribbon sequences rather than guessing. Keyboard commands are often faster and more robust because they bypass coordinate layout, scroll position, occlusion, and visual styling. Use `hotkey` or `press_key` background-first; if the driver returns `background_unavailable`, use the explicit foreground/fallback ladder only with authorization and verify through an app-owned oracle. LibreOffice/VCL is measured: the initial MSAA snapshot inventories nested menu commands such as Open `Ctrl+O` / access `O`, Save `Ctrl+S` / access `S`, and Print `Ctrl+P` / access `P` without expanding menus; menu access keys are contextual mnemonics, not necessarily global Alt chords.

### Save dialogs

Notepad Save As opens a separate top-level dialog in the same process. It is a new window id; diff windows rather than reusing the main window id. Set the `File name:` Edit value, invoke Save, and verify the file bytes on disk.

### Scroll

Windows scroll commonly uses posted scroll messages and may be `effect:"unverifiable"` or have no effect in some XAML surfaces. Because UIA Document values include off-screen text, use before/after window screenshots or another visual/control-row change as independent evidence.

### Clipboard

`clipboard_read` redacts text unless `include_text` is true, and even then can omit text when the clipboard contains richer types. Do not overwrite a non-empty clipboard on a machine someone is using. If clipboard ownership cannot be proven, skip the check and report unknown.

## Input routing

The default is background delivery. Foreground delivery is an explicit fallback requiring user authorization and driver permission; it can steal focus or move the pointer. On an active workstation, do not front merely on a guess.

Composition-hosted XAML canvas drags are the one measured exception to "try the same posted input again": Windows 11 Paint exposes an `MSPaintApp` top-level window with a `Microsoft.UI.Content.DesktopChildSiteBridge` / `InputSiteWindowClass` input island. Posted `WM_*BUTTON`/`WM_MOUSEMOVE` sequences are accepted but never become a canvas stroke. Cua+ detects that structure and refuses strict background drags with `background_unavailable` instead of lying about success. When the task permits brief visible control, use `run_steps` with `foreground_fallback:true` (preferred; the driver retries only impossible steps inside one MCP call) or direct `drag` with `allow_foreground_fallback:true`. Do not report Paint drawing as impossible: the measured eval stroke drew 1305 changed/948 dark pixels in 0.553 s direct and 1298 changed pixels in 0.568 s through `run_steps`. `drag` also accepts a complete ordered `path` polyline; the measured V stroke put 170 changed/127 dark pixels at the interior vertex while the horizontal endpoint-chord center stayed exactly unchanged. For pen lifts, `drag` also accepts `strokes`: up to 16 disconnected polylines (2–64 points each, 256 total), with endpoints omitted and `duration_ms`/`steps` treated as total budgets distributed by arc length. The final eval drew both separated strokes (485/323 and 487/322 changed/dark pixels) while the connector crop stayed exactly 0 px. The kit helper `tools/drawing_primitives.py` generates validated primitive/Bézier/cat-face stroke arrays; the 14-stroke/93-point cat face passed on Paint in 1.665 s with intended feature crops changed and the safest pen-lift probe unchanged. For canvas-like actions, `drag` accepts `visual_verify:true`; it returns `evidence[].kind:"screenshot_comparison"` plus machine-readable `visual_verification` metrics and, when scale metadata is available, crops the comparison to a padded capture-pixel region around the drag path/stroke union. The comparison uses bounded adaptive recapture instead of a fixed post-action sleep: perfect shape evidence can return on the first post-action capture, while imperfect positive evidence is polled briefly for stability. This is evidence rather than proof of the intended shape: use it to distinguish delivery from no-op and to catch missing stroke segments or ink outside the intended stroke tolerance, then read a screenshot when semantic shape matters.

Chromium/HTML canvas input has a different matrix entry. Posted input is still wrong, but strict background does **not** need foreground fallback: Cua+ detects the Chromium posted-input drop and uses coordinate-routed synthetic pen/touch injection while holding the target non-activatable. The isolated-browser canvas eval drew both disconnected strokes in 0.711 s with 322/322 shape-centerline coverage, zero unexpected pixels, exactly zero connector pixels, and the foreground owner pid unchanged before/after. Keep background-first behavior and use `visual_verify:true` for canvas evidence.

Chromium click variants use the same background-capable injection family. The explicit strict-background DOM oracle observed exactly one `click` event for one ordinary `click`, exactly two click events plus one `dblclick` for one `double_click`, then exactly one `contextmenu` for one `right_click`. The hardware cursor and foreground owner remained unchanged, and the injected point was deliberately separated from the physical cursor so cursor preservation could not be coincidental. Do not foreground merely for Chromium double-clicks or right-clicks.

Synthetic-pointer device choice is deliberate on Windows. Primary injected taps use synthetic touch rather than pen so they do not arm Windows Shell Handwriting capture; barrel/right taps remain pen because touch has no secondary-button equivalent. The Shell Handwriting canvas can transiently become the fullscreen hit-test winner while Windows decides whether pen input is handwriting. Cua+ waits through that bounded pass-through window before coordinate injection rather than injecting into the shell canvas; persistent activation still refuses as `background_occluded`. Controlled exact-binary proof (`evals/shell_handwriting_settle_proof.py`) used a real hit-testable fullscreen window with the production class prefix: hiding it mid-wait allowed exactly one right-click, while keeping it visible produced a bounded refusal after about 2.2 s with zero DOM events.

Electron embedded-Chromium input is a fourth measured matrix entry. Strict default `delivery_mode:background` drag uses coordinate-routed synthetic pen/touch injection, not foreground fallback: the harness drag completed in 0.444 s, the independent UIA mirror changed from `drag_status=idle` to `drag_status=dropped`, the status crop changed 615 px, and foreground owner pid 1972 stayed unchanged. Treat Electron as pointer-aware Chromium unless a specific app proves otherwise. On this workstation, strip global `ELECTRON_RUN_AS_NODE=1` when launching packaged Electron harnesses; otherwise the binary runs as plain Node and exits before creating a window.

Custom-painted visual-only Tk canvas pointer input is a fifth measured matrix entry and an explicit platform limitation. Posted mouse messages are ignored by Tk, and synthetic pen/touch can report successful injection while Tk emits zero `ButtonPress` events because Tk reads live pointer/mouse-button state. Strict `delivery_mode:background` therefore refuses clicks, click variants, and drags with structured `background_unavailable`, `reason:"pointer_reading_toolkit"`, and `toolkit:"tk"` rather than borrowing the real cursor or reporting false success. Explicit `delivery_mode:"foreground"` is the supported escalation when the user authorizes visible control; drag may use per-call `allow_foreground_fallback:true` when fallback is authorized. Verify through an app-owned oracle or screenshot.

Qt custom-painted visual canvas input is a sixth measured matrix entry and differs from Tk: ordinary Qt widgets accept posted background mouse input. Measured strict-background proof selected Send exactly once in 0.070 s, changed 554 status-region pixels, and preserved foreground ownership across four passes. The eval is optional when PySide6 is not installed.

MSAA-backed LibreOffice/VCL element clicks use `accDoDefaultAction` for strict-background default invocation, so they do not move the hardware cursor or require foreground. MSAA split-button expansion has no equivalent background-safe action: strict background returns `background_unavailable`, while explicit `delivery_mode:"foreground"` may use the coordinate dropdown route after user authorization. Live LibreOffice evidence proved a background File→New→Spreadsheet invoke opened Calc with cursor and foreground unchanged, strict Font Color expansion refused without side effects, and explicit foreground expansion opened the picker.

Pixel-click visual verification is now available through `visual_verify:true`. Unlike drag verification, click verification intentionally compares the full target window because click effects can appear in status bars, selection chrome, dialogs, or app-wide state rather than only beneath the pointer. Focused release proof on Qt: one strict-background click with evidence completed in 0.170 s, detected 4447 changed pixels, preserved foreground ownership, and the app-owned oracle still proved exactly one Send selection. Use it when no semantic oracle exists; it remains evidence rather than confirmation.

Scroll visual verification is also available through `visual_verify:true`. It uses the same full-window before/after comparison as click verification and is useful when an application does not expose scroll position through UIA. Focused Notepad proof returned 104,524 changed pixels, with independent PNG evidence also passing. Treat nonzero change as evidence rather than proof that the intended document region scrolled.

The visual verification family now covers `click`, `double_click`, `right_click`, `drag`, `scroll`, `type_text`, `press_key`, and `hotkey`. The post-action adaptive budget is 500 ms because deferred commands such as Ctrl+N can publish their visual effect after input returns; persistent positive diffs exit after the second consecutive positive capture; exact pixel identity is not required because caret/focus animation can keep inconsequential pixels moving. Focused Ctrl+N proof was initially flaky at 250 ms, then passed repeated release runs with exactly 507 changed tab-strip pixels and foreground escalation correctly reported. Prefer semantic oracles when available.

Cold XAML/WGC capture setup is also reduced. Interactive runtimes start a best-effort hardware-device prewarm, hardware/WARP devices are shared process-wide, and per-window capture sessions are still created on demand. Fresh-window Notepad visual typing improved from 0.419 s to 0.212 s in focused release proof (0.193 s inside the broad suite); Return improved from 0.213 s to 0.122–0.185 s across measured runs, while scroll evidence remained about 0.18–0.20 s. This changes latency only: unchanged evidence still cannot exit early, positive diffs still need consecutive persistence, and pixel evidence remains evidence rather than confirmation. Shared WGC devices are also lifecycle-hardened: device removal is checked and rebuilt, real frame-pool failures propagate instead of masquerading as empty queues, and capture sessions close deterministically so GPU/reset failures cannot reuse stale pixels indefinitely.

The visible agent cursor is cosmetic rather than the input actuator. Background pixel/element clicks, double/right clicks, drags, keyboard input, and value writes now start the cursor glide fire-and-forget instead of waiting for visual arrival; explicit foreground actions and desktop-scope foreground input keep visual synchronization. Measured release clicks: Tk 0.121 s, Qt 0.068 s, SDL 0.097 s; Qt double/right-click proof measured 0.138/0.057 s with exact app-owned button oracle, all with foreground ownership unchanged. Prefer `run_steps`/`run_script` for chained actions.

SDL/D3D11 accelerated game-loop input is a seventh measured matrix entry. Posted strict-background mouse input reaches the SDL event loop; Cua+ skips futile UIA subtree hit-tests on `pygame`/`SDL_app` windows. Measured proof selected Send exactly once in 0.089 s (versus 1.088-1.113 s before the optimization), changed 9360 status-region pixels, and preserved foreground ownership across four passes.

WinUI3 composition XAML input is another measured matrix entry. Strict background drag on the harness Slider refuses honestly with `background_unavailable`, leaving `slider_value` at 0 and exactly 0 changed pixels; per-call `allow_foreground_fallback:true` uses foreground SendInput, advances `slider_value` to 79, and changes 270–310 slider-crop pixels in 0.556–0.569 s across four passes. The eval also exposed a fixed Windows snapshot bug: unchanged tree-only `get_window_state` re-reads now preserve the screenshot coordinate frame instead of forcing `screenshot_context_missing` before the next pixel action.

WPF InkCanvas/stylus input is a third distinct matrix entry. Strict background drag refuses honestly with `background_unavailable`; this is correct because WPF's Wisp stylus stack only processes injection while foreground. The measured minimal InkCanvas fixture changed exactly 0 px on refusal, then per-call `allow_foreground_fallback:true` drew both disconnected strokes in 0.730–0.755 s with 322/322 shape-centerline coverage, zero unexpected pixels, and exactly zero connector pixels. Unlike Paint, do not frame this as composition-XAML fallback; use per-call foreground fallback only with user authorization.

### Custom Qt toolbars and popup menus

Custom-painted Qt toolbars (`QATToolBar-0`, `QTABTabBar-0`, `ToolbarFramework::QTView`) often expose only container `Group` nodes without child UIA buttons. When targeting them by pixel coordinates:

- Background pixel clicks can still switch tabs cleanly without stealing focus.
- Dropdown menus opened from custom toolbars often ignore background `PostMessage`, and single-call `delivery_mode:"foreground"` restores the previous foreground window right after clicking, sending `WM_ACTIVATE(WA_INACTIVE)` and immediately closing the popup menu.
- If a multi-step menu sequence is authorized and unavoidable, hold foreground across steps with `bring_to_front` (or batch in `run_steps`) and restore afterward, or route through the application's native API/MCP channel instead.
- Side-panel toggles shift top-bar icon positions horizontally; always re-capture a fresh screenshot before the next pixel click.
