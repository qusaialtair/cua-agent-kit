# cua-agent-kit — CUA+ & Open Skydive

**CUA+ Open Skydive** (`realtime-cua/`) is a clean-room, local-first, cross-platform Rust real-time desktop agent inspired by OpenAI Skydive — built on continuous damage-gated screen capture, speculative streaming `DesktopCommand` execution, a click-through Guide Mode annotation overlay, an interactive floating control pill (`WDA_EXCLUDEFROMCAPTURE` / `NSWindowSharingNone` + `NonRudeHWND`), physical mouse/keyboard takeover + Double-`Esc` kill switch, single-use screen-epoch-bound approvals, and pre-dispatch action journaling.

### Open Skydive Quickstart (Windows & macOS)

```bash
cd realtime-cua
cargo build --release -p rtd -p rt-hud -p rt-sim -p rt-bench
# Optional: enable live cpal microphone + speaker + <1ms VAD barge-in
cargo build --release -p rtd --features live-audio

# 1. Open the Open Skydive Launcher & Control Center desktop app window (plus 1-click Floating Pill)
./target/release/rtd launcher
# On Windows, double-click `Open Skydive` on the Desktop or run `.\launch-skydive.ps1`

# 2. Run the 8-scenario full-stack E2E simulator (zero live desktop side effects)
cargo run --release -p rt-sim

# 3. Check local LLM (Qwen4-35B-A3B on :8080), native video_url + ffmpeg, DXGI/SCK capture, hook & HUD
./target/release/rtd skydive-doctor

# 4. Launch unified local Open Skydive directly (Brain + Body + Floating Pill HUD + Click-Through Overlay)
#    Defaults to 960px sharp capture with visual-first speculative KV pre-warming (~127ms TTFA)
#    and `--vision-mode auto` (single-frame image_url on Turn 1 -> native H.264 video_url on multi-step turns).
./target/release/rtd skydive --qwen4-port 8080 --vision-mode auto --speed fast

# Force native Qwen4 video_url micro-clips or attach cua-driver / agent-browser semantic fast-path
./target/release/rtd skydive --vision-mode video --video-fps 1.0 --browser-fast-path cua-driver

# Guide Mode only (draws glowing circles/arrows/labels with hover-X dismiss; zero clicks)
./target/release/rtd skydive --guide-mode --goal "Circle the active window and explain what is open"

# Run the live 12-task Open Skydive image_url vs native video_url benchmark against local Qwen4
./target/release/skydive-bench --port 8080            # temporal tasks via native video_url
./target/release/skydive-bench --port 8080 --no-video # pure image_url baseline
./target/release/skydive-bench --port 8080 --all-video # all 12 tasks via native video_url micro-clips

# Split Thin-Body (e.g. M2 MacBook Air) / Fat-Brain (RTX 5080 PC) over LAN or Tailscale
./target/release/rtd brain --bind-host 0.0.0.0 --bind-port 9444 --qwen4-port 8080 --vision-mode auto
./target/release/rtd body  --brain-host <pc-lan-ip> --brain-port 9444 --speed balanced
```

See [`OPEN_SKYDIVE_PLAN.md`](OPEN_SKYDIVE_PLAN.md), [`ARCHITECTURE.md`](ARCHITECTURE.md), and [`docs/IMPLEMENTATION_PLAYBOOK.md`](docs/IMPLEMENTATION_PLAYBOOK.md) for the full architecture and work orders (`WO-01`–`WO-17`).

---

## Cua+ Kit (MCP Driver, Installers, Hybrid Skills & Evals)

**Cua+** is also a computer-use framework for coding agents: a hardened fork of [trycua/cua](https://github.com/trycua/cua)'s cua-driver (element_index targeting, working verify_state on native documents, a keyboard fallback chain, action auto-observe), this installable kit, a hybrid MCP+computer-use skills network, and a reproducible Windows eval harness.

The measured result on the kit's 16-task Windows eval: **14 pass / 0 fail / 2 unknown for Cua+ vs 8/6/2 for the official 0.68.0 driver** — the two unknowns are intentional ownership refusals (non-empty clipboard, pre-existing Settings window), every number reproducible with `evals/run.py`.

Cua+ v2 adds a measured token-efficiency and local-model story on top of the driver work: progressive skeleton/drill-down snapshots (64% smaller payloads on dense apps), machine-readable error dispositions with retry guidance, opt-in bounded auto-wait, an evidence-ranked browser-lane bake-off (agent-browser wins DOM/page work), a proven hybrid COM+GUI Excel pattern, and a small-model decision cascade — a 706K-parameter CPU scorer plus a local 3B VLM sidekick that provably completes forms end-to-end while the frontier model sees up to **88% fewer bytes** per task.

The kit has these parts:

1. **Installers** for Windows PowerShell and macOS/Linux shells that configure supported agents without clobbering existing MCP config.
2. **Skills**: `cua-computer-use` with operational references, `hybrid-chromium-browser` for lane routing, and `small-model-cascade` for tiered decision-making.
3. **`tools/cascade_form.py`** — the invocable two-phase cascade tool: tiny-model mass execution, compact escalation questions for the frontier, submit hard-blocked until escalations are answered.
4. **A deterministic GUI evaluation harness** (`uv run evals/run.py`) with scripted tasks and independent postconditions, plus reproducible lane/cascade proofs under `evals/` with committed evidence in `evals/results/`.
5. **A committed baseline scorecard** for the official cua-driver 0.68.0 Windows release.

The goal is not to hype GUI automation. It is to make the reliable path explicit: exact windows, narrow accessibility reads, fresh element tokens, typed browser actions, independent verification, and conservative cleanup.

## Why Cua Driver

Cua Driver's useful differentiators are concrete:

- cross-platform driver (Windows, macOS, Linux) rather than a Windows-only script;
- accessibility-tree-first actions with `element_token` snapshot binding;
- exact `(pid, window_id)` targeting rather than desktop-only coordinates;
- background-input design intended to avoid stealing pointer/focus;
- typed browser binding and browser actions when exact browser targets are available;
- explicit sessions/lifecycles for driver-owned browser profiles;
- structured `verify_state` predicates and batching through `run_steps`/`run_script`.

The honest limitations matter too. On Windows, UWP window structure, hotkey delivery, scrolling, clipboard privacy, and `verify_state` trust boundaries can make some operations fail or report `unknown`. The eval harness records those results instead of hiding them.

## Quick start

### Windows

```powershell
git clone <this-repo>
cd cua-agent-kit
.\install.ps1 -Agents antigravity,claude,codex,cursor,gemini
```

Include optional hybrid app skills (e.g. `fusion360`, `excel`, or `all`):

```powershell
.\install.ps1 -Agents antigravity -HybridSkills fusion360,excel
```

Preview first:

```powershell
.\install.ps1 -DryRun -Agents claude,codex
```

### macOS / Linux

```bash
git clone <this-repo>
cd cua-agent-kit
chmod +x install.sh
./install.sh --agents claude,codex,cursor --hybrid-skills fusion360
```

Preview first:

```bash
./install.sh --dry-run --agents claude,codex
```

The installer:

- installs cua-driver with the official installer when it is missing (falling back automatically to `trycua/cua` GitHub Releases if `cua.ai` is unreachable);
- resolves the **absolute** driver path;
- merges an MCP entry named `cua-driver` without deleting other servers (handling empty/whitespace JSON configs safely and refusing non-object JSON);
- writes a timestamped backup before changing an existing config;
- is idempotent;
- copies the skill/rules into agent-appropriate locations (including Antigravity's `~/.gemini/config/skills/` global discovery root alongside `~/.agents/skills/`);
- detects `agent-browser` on `PATH` or standalone binary locations (no Node.js required if using the standalone Windows release binary `agent-browser-win32-x64.exe`);
- prints manual Devin instructions instead of guessing an unverified schema.

Supported agent flags: `antigravity`, `claude`, `codex`, `cursor`, `gemini`, `devin`. When `-Agents`/`--agents` is omitted, the installer tries to detect installed agents. Devin config is not written automatically because this project does not use or install the Devin CLI and could not verify its current schema.

After installation, restart the agent and ask it to use `cua-driver`. Health checks:

```bash
cua-driver --version
cua-driver doctor
cua-driver list-tools
```

## Config shape

Most JSON MCP clients receive this shape:

```json
{
  "mcpServers": {
    "cua-driver": {
      "command": "C:/Users/you/AppData/Local/Programs/Cua/cua-driver/bin/cua-driver.exe",
      "args": ["mcp"],
      "type": "stdio"
    }
  }
}
```

Codex receives a TOML section:

```toml
[mcp_servers.cua-driver]
command = "C:/Users/you/AppData/Local/Programs/Cua/cua-driver/bin/cua-driver.exe"
args = ["mcp"]
```

Use the absolute executable path. A bare `cua-driver` often is not on the PATH of GUI-launched agent processes.

## Using the skill

The skill lives at [`skills/cua-computer-use/SKILL.md`](skills/cua-computer-use/SKILL.md). It is intentionally short; detailed notes are in its `references/` files:

- workflow, batching, verification, and coordinates;
- Windows UWP/UIA behavior and failure map;
- typed browser binding;
- CLI/MCP runtime, sessions, and daemon ownership.

The material is adapted with attribution from the MIT-licensed upstream Cua Driver skill in `trycua/cua` (`libs/cua-driver/rust/Skills/cua-driver/`) plus operational observations made against the official 0.68.0 driver.

## Hybrid skills network

Some apps expose a native channel — an MCP server, a COM/scripting API, a CLI — alongside their GUI. The fastest correct way to drive them is *both at once*: the native channel for precise, bulk and semantic work, computer use for UI-only features, dialogs and visual truth, with each side verifying the other. This kit ships that methodology and per-app hybrid skills so agents use the most efficient channel immediately instead of rediscovering it per session:

- [`docs/hybrid/methodology.md`](docs/hybrid/methodology.md) — the two-channel model, the decision matrix, the cross-verification loop, recovery ladder, runtime channel discovery;
- [`docs/hybrid/skill-template.md`](docs/hybrid/skill-template.md) — how a hybrid skill is written;
- [`skills/hybrid/`](skills/hybrid/) — per-app skills (Fusion 360, SolidWorks, Excel, Blender, KiCad, Chromium), each naming its native channel and what each channel cannot do. App coverage is a starting set, not a boundary — the template is the point.

Status: methodology and skills are documented and statically validated; live per-app validation is tracked in the roadmap.

## Eval harness

Requirements: Python 3.13+, `uv`, Windows 11 for the committed task set, and cua-driver.

```bash
uv run evals/run.py
uv run evals/run.py --list
uv run evals/run.py --task browser-form-submit
```

The harness starts a private `cua-driver mcp` stdio runtime. It does not use the shared daemon or desktop-scope input. It launches only the windows it needs, tracks exact `(pid, window_id)` ownership, writes temporary files under a temporary directory, and cleans up harness-created artifacts. Foreground input is limited to explicit fallback-eval rows on harness-owned windows whose target has no background route.

Current tasks cover:

- Notepad typing, Save As, Ctrl+N, Return key, and long-document scrolling;
- Calculator direct clicks and a `run_steps` batch;
- Explorer file listing;
- window move/resize;
- clipboard round-trip when the clipboard is provably empty;
- Paint pixel clicking using screenshot-space coordinates, plus composition-XAML straight, polyline, and disconnected multi-stroke and primitive cat-face canvas drag fallback with exact pixel evidence plus opt-in driver-returned cropped screenshot-comparison and stroke-shape evidence;
- Settings navigation;
- isolated browser form filling/submission;
- multi-window enumeration;
- `verify_state` window bounds and Document value predicates.

Statuses are `pass`, `fail`, or `unknown`. `unknown` means the task could not be run or judged safely/conclusively; it is never counted as success. On an active workstation, clipboard and apps with pre-existing windows may deliberately return `unknown` rather than touching user state.

Outputs are written to `evals/results/<driver-version>-<timestamp>.json` and `.md`. The committed baseline is [`evals/results/baseline-0.68.0.md`](evals/results/baseline-0.68.0.md).

### Why evals can fail on a healthy installation

The harness is an honest measurement of driver capability, not a demo script. Some failures are driver/platform limitations. For example, modern Notepad hotkeys may not expose UIA accelerators, posted scroll messages may not move a XAML document, and `verify_state` may return `unknown`/`unsatisfied` depending on trust and coordinate semantics. A failure is useful evidence; read the error column in the scorecard.

## Comparison with nearby projects

This is a factual orientation, not a benchmark claim:

- **CursorTouch/Windows-MCP** — MIT, Python, Windows-only, distributed as `uvx windows-mcp`; broad Windows UI/input tools and direct system access. Simple to start, but its documentation foregrounds the risk of unsandboxed destructive actions.
- **sbroenne/mcp-windows** — MIT, .NET/UIA, Windows-focused; emphasizes stable control identifiers rather than raw coordinates and provides MCP/CLI access.
- **iFurySt/open-computer-use** — MIT, npm-distributed, cross-platform MCP server with a compact set of computer-use tools.
- **Cua Driver** — cross-platform driver with exact-window accessibility actions, background-input design, typed browser control, sessions, verification, and a broader runtime/tooling surface.

Which is best depends on the host and task. This kit exists because Cua Driver's cross-platform/browser/session model is strong, but Windows operational details need explicit documentation and evidence.

## Safety rules for agents

Copy or adapt [`rules/AGENTS.md`](rules/AGENTS.md). The short version: exact windows only, background input by default, no desktop-scope shortcut, never mutate pre-existing user windows, prefer isolated browser profiles, never overwrite a non-empty clipboard, and verify outcomes independently.

## Repository layout

```text
install.ps1                 Windows installer
install.sh                  macOS/Linux installer
skills/cua-computer-use/    agent skill and references
skills/hybrid/              per-app hybrid skills (native channel + computer use)
docs/hybrid/                hybrid methodology, template, pairing design
rules/AGENTS.md             pasteable agent rules
evals/run.py                deterministic GUI eval harness
evals/fixtures/form.html    local browser form fixture
evals/results/              scorecards, including committed baseline
tests/                      installer and harness unit tests
```

## License

Apache-2.0. See [`LICENSE`](LICENSE). Upstream Cua Driver material is MIT-licensed and attributed where adapted.
