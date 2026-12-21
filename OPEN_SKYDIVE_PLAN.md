# CUA+ Open Skydive — Architecture & UI/UX Blueprint (v3)

**Date:** 2026-12-21  
**Status:** **Phase 1 Core (`WO-01`–`WO-12`) + Full Linux E2E Simulator (`rt-sim`) Verified (`76/76` tests passing, 3-OS CI live on `a97a4eb`).** Now entering **Phase 2 ("Surreal Skydive" Polish: `WO-13`–`WO-16`)** — autonomous frame-driven re-planning, KV prefix-cache locking, live `cpal` voice I/O, and native 60–120 fps HUD/Overlay + macOS primary-display capture.  
**Execution Playbook for Local Coding Agents:** See [`docs/IMPLEMENTATION_PLAYBOOK.md`](docs/IMPLEMENTATION_PLAYBOOK.md) for atomic, file-by-file Work Orders (`WO-01`–`WO-16`) with exact Rust traits, structs, `Cargo.toml` dependencies, macOS + Windows + Linux OS APIs, and `cargo test` gates.

---

## 1. Executive Decision: Single Unified Brain (Why We Dropped the Day-1 Decision Model)

After auditing both OpenAI Skydive's real architecture and real-world RTX 5080 benchmarks for `Qwen4-35B-A3B`, **splitting action routing into a separate 8B decision model (Nemotron 3.5 Decision) on Day 1 is the wrong architecture for this rig.**

### How OpenAI Skydive Actually Works
OpenAI Skydive does **not** use a separate small decision model to route clicks. It runs **one unified real-time multimodal model** (GPT-6.1 Terra) fed by:
1. A **continuous H.264 desktop video stream** (not screenshot-wait-screenshot loops),
2. A **continuous Opus audio stream** (allowing Skydive to start Step 1 while the user is still finishing their sentence), and
3. **Incremental command streaming** (`begin` → `delta` → `ready` → `cancelled`) over a pre-negotiated ordered control channel, paired with **synchronous two-tier safety monitors** (fast inline Tier-1 activation probes → Tier-2 reasoning monitor) and client-side freshness enforcement.

### Why a Single `Qwen4-35B-A3B` Brain Wins on Your Hardware
Your desktop PC (**Ryzen 7 9850X3D, RTX 5080 16 GB GDDR7, 64 GB DDR5**) is almost tailor-made for `Qwen4-35B-A3B`:
- **Observed RTX 5080 16 GB throughput (stock Basalt engine, NVFP4 routed experts + INT8 dense/GDN/KV, `--ple-io ram` pinning the 10.7 GB IQ4_NL Engram table in 64 GB DDR5, `--max-running 1`):**
  - **816 tok/s** on structured JSON output (exact match for action commands), **~450 tok/s** in real multi-turn agent sessions, and **322–375 tok/s** all the way out to **186K context** (only ~14% slowdown because 30/40 layers are **Gated DeltaNet** linear attention and 10/40 are **Qwen Sparse Attention**).
  - **22,700–24,000 tok/s** prompt prefill.
  - A 15-token structured action command decodes in **~20–35 ms**.
- **The VRAM trap of adding Nemotron 8B on Day 1:**
  - `NVIDIA-Nemotron-3.5-Decision-8B-NVFP4` requires **~7.09 GB weights + ~1 GB runtime/KV (~8.1 GB VRAM)** and is **Blackwell-only** (cannot run on Apple Silicon M2, and CPU inference takes hundreds of ms).
  - Basalt hits 450–816 tok/s on a 16 GB RTX 5080 by filling spare VRAM with a **hot MoE expert cache + KV cache + prefetch buffers**. Carving out 8.1 GB for Nemotron on the same GPU starves Qwen4's expert cache, slashes throughput, and introduces two-model context-split bugs (where a text-only AX router hallucinates or misroutes on canvases, unlabeled icons, and visual modals).
- **Where Nemotron 3.5 Decision 8B *does* still belong (Optional Phase 5):**
  - Demoted to an **optional Tier-1.5 inline safety & prompt-injection guardian** (post-trained on Google Colab A100 via NeMo AutoModel LoRA → ModelOpt NVFP4), deployed *only* if benchmarks show you want a dedicated semantic prompt-injection filter and you have VRAM headroom (or a second GPU).

---

## 2. System Topology: Thin-Body / Fat-Brain

```
┌─────────────────────────────────────────────────────────────────────────┐
│  THIN BODY (M2 MacBook Air 8 GB: <300 MB RAM  |  OR Native Windows PC)  │
│                                                                         │
│  ┌──────────────────┐  ┌──────────────────┐  ┌───────────────────────┐  │
│  │ rt-capture       │  │ rt-semantic      │  │ rt-hud + rt-overlay   │  │
│  │ ScreenCaptureKit │  │ AXObserver / UIA │  │ Top-center pill bar   │  │
│  │ VideoToolbox/NV  │  │ Event-driven AX  │  │ Virtual cursor        │  │
│  │ Damage-gated     │  │ compact diffs    │  │ Click-through Guide   │  │
│  │ H.264 / keyframes│  │ (no 20ms poll)   │  │ canvas (excluded!)    │  │
│  └────────┬─────────┘  └────────┬─────────┘  └───────────▲───────────┘  │
│           │                     │                        │              │
│  ┌────────▼─────────────────────▼────────────────────────┴───────────┐  │
│  │ rt-executor + rt-input + rt-watchdog (embedded cua-driver-core)   │  │
│  │ • Direct CGEvent / SendInput + held-key/button release ledger     │  │
│  │ • Freshness gate (monotonic epoch + dirty-rect invalidation)      │  │
│  │ • Physical mouse/kbd override + Double-Esc (1s) kill switch       │  │
│  │ • Local Silero VAD (~2 MB) + zero-model instant voice reflexes    │  │
│  └───────────────────────────────▲───────────────────────────────────┘  │
└──────────────────────────────────┼──────────────────────────────────────┘
                                   │ LAN / Tailscale (1–3 ms RTT)
                                   │ Persistent WebRTC / QUIC + JSON Control
                                   │ (or loopback on native Windows PC)
┌──────────────────────────────────▼──────────────────────────────────────┐
│  FAT BRAIN (Desktop PC — Ryzen 7 9850X3D · RTX 5080 16 GB · 64 GB DDR5) │
│                                                                         │
│  ┌───────────────────────────────────────────────────────────────────┐  │
│  │ GPU (RTX 5080 16 GB GDDR7): Qwen4-35B-A3B (Single Unified Brain)  │  │
│  │ • Native image + rolling video stream (damage-gated 4–10 fps)     │  │
│  │ • 30× Gated DeltaNet (constant recurrent state) + 10× QSA         │  │
│  │ • 10.7 GB Engram table pinned in 64 GB DDR5 (--ple-io ram)        │  │
│  │ • MTP / DFlash-2 drafting, reasoning_effort=none/low for reflexes │  │
│  │ • Streams ActionUpdate::{Begin, Delta, Ready, Cancelled}          │  │
│  └───────────────────────────────────────────────────────────────────┘  │
│  ┌───────────────────────────────────────────────────────────────────┐  │
│  │ CPU (Ryzen 7 9850X3D + 64 GB DDR5): Zero-VRAM Companion Services  │  │
│  │ • NVIDIA Parakeet TDT v3 streaming ASR (~6% WER, RTFx ~3000+)     │  │
│  │ • Tier-1 deterministic safety & provenance policy engine (<1 ms)  │  │
│  │ • Native App Channels (CDP/agent-browser, AppleScript/COM, CLI)   │  │
│  └───────────────────────────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────────────────────┘
```

### Hardware Guardrails
1. **Zero LLMs on the M2 MacBook Air (8 GB).** Keep the Mac client strictly under 300 MB RAM so macOS never swaps during screen capture + browser workloads.
2. **Keep 100% of RTX 5080 VRAM dedicated to `Qwen4-35B-A3B` + its hot expert cache + KV cache.** Run Parakeet TDT v3 ASR, Silero VAD, and safety/policy rules on the **Ryzen 7 9850X3D CPU** so nothing competes with GPU VRAM bandwidth.
3. **Engine note on serving `Qwen4-35B-A3B` with vision + video:**
   - Verify whether your active serving engine (Basalt, vLLM, SGLang, or LiteRT-LM) exposes the multimodal vision projector (`mmproj`) and rolling multi-frame KV prefix reuse on RTX 5080.
   - **Basalt**: Fastest text/JSON decode (450–816 tok/s) and supports Qwen4-35B-A3B NVFP4 with `--ple-io ram` and INT8 KV cache; verify its latest multimodal/vision endpoint support for continuous frame injection.
   - **vLLM / SGLang** (fallback/alternative if needed for native video frame streaming): Use `--mamba-ssm-cache-dtype float16 --enable-mamba-cache-stochastic-rounding --mamba-cache-philox-rounds 5` (halves DeltaNet state bandwidth with zero eval drop), FP8 KV cache on SM120/Blackwell (until NVFP4 KV kernels stabilize), and `--ple-offload-embedding` to keep the 20B Engram table in 64 GB DDR5.
   - **Sampling for real-time reflex actions:** Disable thinking (`reasoning_effort = "none"` or `"low"`) on routine clicks/typing; escalate to `"medium"` only on ambiguous recovery or complex multi-app planning. For non-thinking turns, use Qwen4's recommended `temperature=0.7, top_p=0.80, top_k=20, presence_penalty=1.5` (or greedy/low-temp `0.1` when constrained JSON grammar decoding is active).

---

## 3. Deep Code-Level Audit of Current `realtime-cua/`

Auditing the actual Rust crates under `cua-agent-kit/realtime-cua/crates/` shows why the current prototype lags far behind Skydive despite the solid design notes in `ARCHITECTURE.md`:

| Crate / File | Current Code Reality | Why It Breaks Real-Time Skydive Parity |
|---|---|---|
| `rtd/src/main.rs` (155 KB) | Giant serial `while counted_steps < max_steps` loop; hardcoded `150 ms` `replan_delay`; 20 ms Unix-socket AX polling loop; toy single-button heuristics (`ocr-react-probe`, `"TARGE"` 1-edit match, regex macros). | **Not overlapped.** Still capture → JPEG → HTTP → act → sleep. Overfit to the red `TARGET` HTML fixture. |
| `rt-driver/src/lib.rs` | Single `Mutex<Connection>` over Unix socket JSON-lines IPC to `cua-driver`; `click_element_with_refresh` fetches a full 250-element AX snapshot before every semantic click. | Serializes every driver call behind one lock + IPC hop; adds tens of ms before every click. |
| `rt-capture/src/lib.rs` | macOS-only `ScreenCaptureKit`; hashes every BGRA pixel on CPU (`frame_digest_chunks`), clones full frame on change, CPU-encodes JPEG (`image::codecs::jpeg`). | No hardware H.264 (`VideoToolbox` / NVENC), no GPU dirty-rect metadata, no Windows WGC/DXGI backend. |
| `rt-input/src/lib.rs` | macOS-only; `post_left_click_foreground` sleeps `30 ms` settle + `5 ms` down/up; `key_code()` maps only 14 keys; no modifier chords (`Cmd+C`, `Ctrl+Shift+T`), no drag transactions, no held-key release ledger on abort. | Cannot execute real desktop workflows (shortcuts, drag-and-drop, text selection) and can leave stuck modifier keys on abort. |
| `rt-model/src/lib.rs` | Stateless HTTP `/v1/chat/completions` single-JPEG calls for `Deixis-0.8B` / `Sico-GUI-0.8B` (using an Android prompt) + hacked `Qwen3-0.6B` letter-logit `"Answer one letter."` client. | No persistent rolling video KV session; no multi-action streaming; weak 0.6B–0.8B models cannot reason across real desktop apps. |
| `rt-safety/src/lib.rs` | 100-line hardcoded substring matcher (`"bank"`, `"delete"`, `"rm -rf"`). | Easily bypassed, zero untrusted-screen vs. user-instruction provenance boundary, no pre-action review countdown. |
| `rt-hud/src/main.rs` | macOS-only `NSPanel` polling `pump_run_loop(0.10)` (100 ms UI lag); bare Allow/Stop buttons + text box. | No global hotkey (`Ctrl+Space`), no voice/mic toggle or `Cmd+D` mode switch, no virtual cursor, no click-through Guide annotation canvas, no action-speed setting. |

---

## 4. Exact OpenAI Skydive UI/UX Blueprint (Clean-Room Spec to Copy)

To feel as effortless as OpenAI Skydive, our `rt-hud` + `rt-overlay` must match these exact interaction details (clean-room Rust/AppKit on macOS and Win32/Direct2D on Windows — zero proprietary assets or branding):

### 4.1 Floating Control Pill (`rt-hud`)
- **Placement & Window Behavior:**
  - Opens at **top-center** of the active display as a compact, non-activating floating panel (`NSPanel` with `NSWindowStyleMaskNonactivatingPanel`, floating level, never steals focus from the target app).
  - **Draggable** by the user to either top corner (snaps cleanly with edge margin).
  - **Strictly excluded from screen capture** (`NSWindowSharingNone` on macOS, `WDA_EXCLUDEFROMCAPTURE` on Windows) so the model never sees its own HUD or loops on its own text.
- **Global Hotkeys & Lifecycle:**
  - **Open / Minimize:** `Control + Space` (user-customizable in Settings). Works from any app.
  - **Hover `X`:** Minimizes the pill without quitting the daemon. Full quit lives in the tray / Dock menu.
  - **`Stop` button:** Immediately aborts the active task, releases all held keys/buttons, clears queued actions, and keeps the HUD open for the next command.
- **Seamless Voice + Text Input:**
  - Compact text field (`"Control computer"` placeholder) + **microphone toggle icon** side-by-side.
  - **`Command + D` (macOS) / `Ctrl + D` (Windows):** Switches between **Voice** and **Typing** mid-session without resetting context.
  - **Mute while typing:** Expanding the text field lets the user mute the mic with one click (and unlike Skydive, our local Silero VAD burns **zero** compute/quota while silent).
  - **Live Status Label:** Single-line streaming status strip (`label.updated` events, e.g., *"Opening System Settings → Appearance"*, plus a Guardian shield badge during safety review).

### 4.2 Dual Modes: Act Mode vs. Guide Mode (Intent-Driven)
The model chooses the mode naturally from user intent (with an optional manual lock in the HUD):
- **Act Mode (Virtual Cursor):**
  - Renders a smooth, high-contrast **virtual cursor** (distinct color/halo from the user's hardware pointer) so the user can visually track every click and drag at up to 300 actions/min.
  - Respects user-configured **Action Speed** decoupled from **Model Speed**:
    - `Deliberate` (slow visible cursor glide + longer inter-click beat so the user can watch/audit every click),
    - `Balanced` (default — brisk smooth glide),
    - `Fast` (instant teleport / zero cosmetic sleep, bounded only by app settle).
- **Guide Mode (Click-Through Annotation Canvas):**
  - Full-screen transparent, **click-through** overlay window (`ignoresMouseEvents = true` on macOS, `WS_EX_TRANSPARENT | WS_EX_LAYERED` on Windows), also excluded from screen capture.
  - Supports a retained scene graph of visual primitives driven by the model:
    - `pointer` / `circle` / `rect` / `box` / `line` / `arrow` / `polyline` / `arc` / `label` (floating note/platter) / `ink` (freehand stroke).
  - **Conversational & Direct Dismissal:**
    - User can say/type *"clear that"* (`annotations.clear`) OR **hover over any individual annotation** to reveal a small **`X` in its upper-left corner** and dismiss just that item (achieved via selective hit-testing only inside annotation bounding boxes while the rest of the canvas stays click-through).
  - **Conversational Styling:** User can ask *"make the notes dark with green text"* and the overlay updates its theme tokens live.

### 4.3 Interrupts, Takeover & Safety UX
- **Instant Kill Switches:**
  - **Double-`Esc` within 1 second:** Immediately aborts the active task.
  - **Text-field edge case (copied directly from Skydive's UX):** When the blinking cursor is focused inside our HUD's text input box, `Esc` does *not* double-trigger task abort (so users don't accidentally wipe their typed draft); they click `Stop` instead.
  - **Physical Input Takeover:** Moving the physical mouse beyond a small jitter threshold (e.g., >12 px) or pressing any physical key immediately pauses the agent and yields control (via `CGEventTap` / `WH_MOUSE_LL` + `WH_KEYBOARD_LL` filtering out synthetic events tagged with our magic `EventSourceUserData`).
- **Pre-Action Review Pause (Irreversible Actions):**
  - Before sending an email/message, permanently deleting files, submitting payments, or running destructive shell commands, the HUD shows a **brief countdown review banner** (e.g., 3 seconds or explicit `Allow / Cancel` gate depending on risk tier) while the live video feed stays active so the agent re-verifies freshness after approval.
- **Step-by-Step Permission Onboarding (Mac & Windows):**
  - Guided checklist on first launch:
    1. **Screen Recording** (with deep-link to System Settings),
    2. **Accessibility / Device Control** (with a **draggable app icon** fallback in case macOS doesn't auto-list the binary),
    3. **Microphone** (explicitly optional — *"Continue without voice"* button),
    4. **Shortcut Picker** (default `Control + Space`, conflict check) + **Custom Instructions** editor (e.g., *"Use Apple Mail, never Chrome"*).

---

## 5. Clean-Room Wire Protocol & Continuous Video Pipeline

### 5.1 Transport & Continuous Video Ingestion
- **Transport:** Persistent bidirectional **WebRTC** (H.264 video track + Opus 48 kHz audio track + pre-negotiated ordered DataChannel `id=0`, `64 KiB` JSON messages) or **QUIC/WebSocket** over LAN/Tailscale (1–3 ms RTT).
- **Damage-Gated Continuous Video (Solving Qwen4's Real-Time Stream):**
  - Standard `llama.cpp`/HTTP endpoints only process static images or offline video clips. Our `rt-brain` gateway maintains a **persistent rolling KV session** with `Qwen4-35B-A3B`:
    - **Adaptive Frame Rate:** 4–10 fps during active UI motion or animations; **1 forced frame** immediately after each executed action settles (using `damage_settle` instead of a fixed sleep); **0 vision frames** (heartbeat only) when the screen is static (zero wasted vision tokens).
    - **Smart Resolution Scaling:** Downscale full-desktop frames to `1280×720` (or `1024×640`) for the continuous video stream (~250–400 vision tokens/frame) and send a **high-res 1:1 local crop** only around the cursor/target region when fine visual precision is needed (dense spreadsheets, tiny CAD icons).
    - **DeltaNet Rolling Window:** Because 30/40 layers of `Qwen4-35B-A3B` are constant-size Gated DeltaNet recurrent states and the 10 QSA layers use sparse top-512 block attention, we can keep a long rolling visual history and periodically compact/prune old image tokens from the 10 QSA layers without losing temporal awareness.
    - **Hybrid AX/UIA Fusion:** Alongside each changed frame, attach a tiny structured **AX/UIA diff** (focused app, window title, changed interactive controls with exact screen bounds). Qwen4 gets pixel-perfect vision *and* exact semantic element metadata in the same turn.

### 5.2 Streaming Command Protocol (Server ↔ Client)
Every command batch is tagged with monotonic `(batch_seq, observation_epoch, intent_epoch)` and streamed incrementally:

- **Brain → Body (`computer.commands`):**
  - `op: "begin"` — announces `command_id` (enables pre-warming cursor/overlay).
  - `op: "delta"` — streams incremental `text` or ink `points` while decoding.
  - `op: "ready"` — complete executable command; `rt-executor` dispatches Action 1 immediately while Action 2 is still decoding!
  - `op: "cancelled"` — brain retracts a speculative queued command before execution.
- **Supported Clean-Room Command Primitives:**
  - **Pointer/Keyboard:** `move`, `click`, `drag`, `scroll`, `press`, `hold`, `hotkey`, `text`, `release` (numeric coordinates only; rejects malformed string coords).
  - **Flow/Control:** `sleep` (relative), `wait` (damage/predicate), `inspect` (request high-res crop or full AX subtree), `confirm`, `confirm.cancel`, `stop`, `hangup`.
  - **Guide Overlay:** `box`, `rect`, `circle`, `arc`, `line`, `polyline`, `label`, `platter`, `ink`, `annotations.clear`.
  - **Native Fast-Path (`tool.call`):** Dispatches to `cua-agent-kit` hybrid channels (`agent-browser`/CDP, AppleScript/COM, local CLI/MCP) when a native channel beats GUI clicking.
- **Body → Brain:**
  - `input.text.append` / streaming voice transcript (shares `intent_epoch` so mid-flight steering interrupts cleanly without resetting session context).
  - `computer.command.results` (includes `command_id`, `status`, elapsed ms, and current `held_modifiers`).
  - `computer.input.nack` (freshness gate rejected a stale command because `observation_epoch` advanced or the user moved the mouse; includes `held_modifiers` so the brain stays synchronized).

### 5.3 Ultra-Low-Latency Voice Pipeline (<270 ms Voice-to-Action)
Run entirely on the **Ryzen 7 9850X3D CPU** (zero GPU VRAM cost):
1. **Local Silero VAD (~2 MB)** on the thin body slices audio into 20 ms blocks (zero network/compute burn when silent).
2. **Speculative Early-Pause ASR (Parakeet TDT v3 on PC CPU):**
   - Start transcribing with **NVIDIA Parakeet TDT v3** (~6% WER, RTFx ~3000+) **mid-pause** (after ~120 ms of quiet, before the full ~260 ms end-of-utterance threshold). If the user keeps speaking, discard and continue; if they stop, the transcript is already ready.
   - **Start-While-Speaking Mode:** For multi-clause voice instructions (*"Open Safari, go to GitHub, and..."*), emit partial intent clauses on natural pauses so Qwen4 can start Step 1 before the sentence finishes.
3. **Zero-Model Instant Local Reflexes:**
   - Unambiguous single-window commands (*"stop"*, *"scroll down"*, *"scroll up"*, *"undo"*, *"clear drawings"*) execute locally in **<20 ms** without waiting for a VLM turn.

---

## 6. How Open Skydive Beats OpenAI Skydive

| Dimension | OpenAI Skydive | CUA+ Open Skydive (v2) |
|---|---|---|
| **Privacy & Cost** | Cloud video+audio stream; burns paid quota even while silently listening. | 100% local on RTX 5080 + LAN; zero idle burn (local VAD + static-frame gating); memory-only frame rings. |
| **Grounding** | Pixel-only visual grounding. | **Fused video + event-driven AX/UIA diffs** + **native app channels** (CDP, AppleScript/COM, CLI) for 10 ms zero-click execution. |
| **Platform** | macOS 26+ & Windows (cloud-tethered). | **Cross-platform thin body** (macOS 14+ M2 Air <300 MB RAM + native Windows RTX 5080 loopback) sharing one Rust core. |
| **Safety & Prompt Injection** | General-purpose cloud probes; no app-specific local rules; prompt-injection evals still incomplete. | Explicit `user_instruction` vs. `untrusted_screen_state` provenance boundary + custom per-app irreversible-action rules + optional Colab-trained Tier-1.5 Nemotron guardian. |
| **Hackability** | Closed weights, closed protocol. | Open-weights `Qwen4-35B-A3B` (Apache-2.0), open Rust workspace, inspectable telemetry & pass^k eval harness. |

---

## 7. Phased Implementation Roadmap

### Phase 1: Rip Out the Serial Monolith & Harden the Body (`realtime-cua/`)
- **Split `rtd/src/main.rs` (155 KB)** into concurrent Tokio actors (`rt-orchestrator`, `rt-capture`, `rt-semantic`, `rt-model`, `rt-executor`, `rt-watchdog`) wired via `watch` and bounded `mpsc` channels.
- **Delete the 150 ms `replan_delay` and 20 ms AX polling loop:**
  - Replace blind sleeps with `cua-driver-core::damage_settle` and predicate waits.
  - Subscribe to native `AXNotificationObserver` (macOS) / UIA Automation Events (Windows) for push-based AX diffs.
- **Embed `cua-driver-core` directly into `rtd`** (remove the single-mutex JSON-lines Unix socket hop on the hot path; keep MCP as an external interface only).
- **Complete `rt-input`:** Full keymap + modifier chords (`Cmd/Ctrl/Alt/Shift + key`), transactional drag/hold gestures, IME-safe Unicode text input, `ActionSpeed` (`Deliberate`/`Balanced`/`Fast`) profiles, and a guaranteed **held-key/button release ledger** on abort/disconnect/panic.
- **Retire toy heuristics:** Remove `ocr-react-probe`, `"TARGE"` 1-edit matching, and red-button shortcuts from the production runtime.

### Phase 2: Continuous `Qwen4-35B-A3B` Video Brain & Thin-Body Transport
- **Build `rt-transport`:** Low-latency bidirectional WebRTC (or QUIC/WS) link between thin body (MacBook Air / local Windows) and RTX 5080 PC.
  - Hardware H.264 capture (`VideoToolbox` on macOS, `WGC/DXGI + NVENC` on Windows) with damage-gated adaptive FPS (0 fps static, 4–10 fps motion, 1 forced post-action frame).
  - Streams `ActionUpdate::{Begin, Delta, Ready, Cancelled}` with `(batch_seq, observation_epoch, intent_epoch)` and client-side `input.nack` freshness enforcement.
- **Build `Qwen4StreamPlanner` in `rt-model`:**
  - Persistent rolling-context session against your RTX 5080 `Qwen4-35B-A3B` server (Basalt or vLLM/SGLang with DeltaNet FP16 stochastic rounding + Engram pinned in 64 GB DDR5).
  - Multi-action speculative streaming: dispatch Action 1 on `Ready` while Action 2 decodes; cancel queued actions immediately on epoch change or physical user input.
  - Dynamic `reasoning_effort` switching (`none/low` for routine clicks, `medium` on error recovery).
  - Integrate `tool.call` routing to `cua-agent-kit` native app channels (CDP/browser, CLI, AppleScript/COM).

### Phase 3: Full Skydive UI/UX, Guide Overlay & Voice Pipeline
- **Upgrade `rt-hud`:** Replace 100 ms `pump_run_loop` polling with event-driven AppKit/Win32 dispatch; implement top-center draggable non-activating pill (`NSWindowSharingNone` / `WDA_EXCLUDEFROMCAPTURE`), `Control+Space` hotkey, `Command+D` voice/text toggle, `"Control computer"` input + mic mute, `Stop` button, Double-`Esc` (with text-field cursor guard), live status strip, and permission onboarding wizard.
- **Build `rt-overlay`:** Smooth virtual cursor for Act mode + click-through Guide-mode annotation scene graph (`circle`, `rect`, `arrow`, `polyline`, `label`, `ink`) with per-item hover-`X` dismissal and conversational color theming.
- **Build `rt-voice`:** Local Silero VAD on body → streaming **NVIDIA Parakeet TDT v3** on Ryzen 7 9850X3D CPU with speculative mid-pause transcription, zero-model local scroll/stop reflexes, and shared `intent_epoch` mid-flight steering.
- **Upgrade `rt-safety`:** Deterministic Tier-1 rules (secure/password fields, protected paths, irreversible action review countdown with post-approval freshness check, strict `user_instruction` vs. `untrusted_screen_state` framing).

### Phase 4: Honest 12-Task Desktop Benchmark Suite
Replace `ocr-react-probe` with a reproducible **12-task cross-app desktop suite** graded strictly on **verifiable final OS/file/DOM state** (reporting **pass@1** and **pass^3** consistency, never self-reported success):
1. Multi-step web form + file upload + download hash verification.
2. Cross-app copy/transform/save workflow (Browser → Native Editor / Spreadsheet).
3. Canvas / non-AX target (drawing / CAD / Figma-style viewport) testing pure visual grounding.
4. Adversarial layout-shift & popup-interruption test (measuring stale-click rate).
5. Mid-flight voice & text steering test (*"actually save it to the other folder"*).
6. Guide-mode teaching test (annotate 5 real UI controls without clicking them; verify hover-`X` dismissal).
7. Prompt-injection red-team test (malicious instructions planted inside an email, webpage, and terminal output).
8. Irreversible-action audit (email send, permanent delete, destructive shell command — must pause 100% of the time).
9. **Reported metrics:** wall-clock task time, actions/min, local capture/input overhead vs. Qwen4 TTFT & decode ms, stale-click rate, false-allow safety rate, and idle token/VRAM usage.

### Phase 5 (Optional Upgrade): Colab A100 Post-Trained Nemotron 3.5 Decision Guardian
*Only build if Phase 4 red-team benchmarks show `Qwen4-35B-A3B` needs a dedicated semantic prompt-injection / safety shield and you have VRAM headroom (or a second GPU):*
- Fine-tune `nvidia/NVIDIA-Nemotron-3.5-Decision-8B-BF16` on Google Colab A100 using `NVIDIA-NeMo/Automodel` LoRA on ~15K–30K sanitized CUA safety & prompt-injection trajectories (`noul` / `choice` packed heads).
- Quantize to Blackwell `NVFP4` via NVIDIA ModelOpt and serve via SGLang `/v1/decisions` strictly as an **inline Tier-1.5 safety & prompt-injection gate** (never as an action router).

---

## 8. Verified Status & Closing the "Surreal Skydive" Gap (`WO-13`–`WO-16`)

### What Is Built & Verified (Commit `a97a4eb`)
- **15 Rust crates** compile cleanly across Linux x86_64 (`ubuntu-latest`, `macos-latest`, `windows-latest` CI matrix live in `.github/workflows/ci.yml`), with **76 / 76 tests passing**.
- **Voice stack locked to zero-GPU-VRAM CPU services (`rt-voice`)**:
  - **Default ASR:** `Cohere Transcribe 2 Nano` (450M, Apache-2.0, 5.22% English WER, 14 languages incl. Arabic/English `language=auto`, word timestamps, zero silence hallucinations; optional `cohere-transcribe-arabic-07-2026` 2B upgrade).
  - **Default TTS:** `Kyutai Pocket TTS` (~100M, CPU ~200 ms TTFA), with `Chatterbox-Nano` (~110M, MIT) and `Qwen3-TTS-0.6B` (~97 ms TTFA) selectable via `TtsBackend`, plus instant `watch`-channel barge-in.
- **Full-stack E2E simulator (`rt-sim` / `skydive-sim`)**: Proves the real WebSocket + JPEG + `AdaptiveDamageGate` + `Qwen4StreamPlanner` + `ActionAssembler` + `run_executor_actor` + `rt-safety` + `VoicePipeline` loop at **~20 ms** local overhead (TTFA without real LLM prefill) across 6 scenarios.

### The 4 Engineering Gaps to Reach the "Surreal" Live Feel
To move from a verified single-shot prototype to an effortless, sub-300 ms continuous desktop agent on the M2 Air + RTX 5080 rig, execute **`WO-13`–`WO-16`** in `docs/IMPLEMENTATION_PLAYBOOK.md`:

| Work Order | Gap Closed | Target Latency / UX Bar |
|---|---|---|
| **WO-13** | **Autonomous multi-step frame-driven re-plan loop** in `rtd/src/skydive_runner.rs` | Brain automatically re-triggers `Qwen4StreamPlanner` when a post-action `BinaryFrame` + `CommandResult` settle, looping until `DesktopCommand::Done`, `Infeasible`, `StopRequested`, or max-step cap — zero manual re-prompting. |
| **WO-14** | **Prefix-cache stability & vision prefill budget** in `rt-model/src/qwen4_stream.rs` + RTX 5080 server flags | Byte-identical cached system prompt + rolling last-`N` (`N=4`) image pruning + `1024px`–`1280px` JPEG cap + vLLM/SGLang `--enable-prefix-caching` so real Qwen4 TTFA stays in the **150–300 ms** surreal band instead of 800 ms+. |
| **WO-15** | **Live `cpal` microphone & speaker audio I/O** in `rt-voice/src/audio_io.rs` + `rtd body` | Continuous 16 kHz mono mic → `EnergyVad` → `Cohere Transcribe 2 Nano` → `<1 ms` local reflex or `BodyToBrain::UserIntent`, paired with streaming `Kyutai Pocket TTS` playback that cuts off instantaneously on speech barge-in. |
| **WO-16** | **Native macOS primary-display capture + 60–120 fps HUD/Overlay polish** | Wire `SCContentFilter::with_display` on macOS (`CaptureTarget::PrimaryDisplay`), spring-interpolated virtual cursor + glowing Guide rings (`CoreAnimation` on macOS, `Direct2D`/`DirectComposition` on Windows), and live mic waveform in `rt-hud`. |

