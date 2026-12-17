# CUA+ Realtime Computer-Use Agent Architecture

**Status:** Checkpoint 1 architecture proposal — implementation not started  
**Date:** 2026-12-16  
**Scope:** clean-room, model-agnostic, Rust-centered real-time desktop computer-use agent inspired by the public behavior of OpenAI Skydive and by permissively licensed open-source implementations.

---

## 1. Clean-room boundary and product goal

The goal is to build an original real-time computer-use agent that matches the *functional* behavior and responsiveness of Skydive-class systems while improving their cost, privacy, verification, and host-control weaknesses.

We will not:

- copy or decompile OpenAI implementation code;
- copy OpenAI assets, copy text, icons, animations, or exact visual design;
- extract or reuse private keys, tokens, endpoints, or service credentials;
- depend on OpenAI-only protocol details as a requirement for correctness;
- claim OpenAI benchmark numbers as ours without independent measurement.

We will use:

- public product behavior and public documentation;
- static facts about locally installed application dependencies and user-visible strings strictly as architectural evidence;
- permissively licensed open-source projects as design references;
- the existing Cua+ Rust driver as the low-level control foundation.

The implementation must remain **model-agnostic**. The first working vertical slice should not depend on a proprietary realtime endpoint. It should accept streaming and non-streaming planners through the same internal action contract.

---

## 2. Executive architecture

The system is a Rust-native local agent split into five planes:

1. **Perception plane** — continuous, ephemeral observation.
   - Semantic observation from accessibility/UIA/AT-SPI trees.
   - Pixel/video observation from native capture APIs.
   - Geometry, focus, pointer, display, damage, and user-input epochs.
   - Small in-memory rings only; no raw frames or microphone audio persisted.

2. **Planner/model plane** — swappable reasoning backend.
   - Streaming-first adapter that converts model output into structured action updates.
   - Supports incremental `begin/delta/ready/cancelled` command assembly without requiring a vendor-specific wire format.
   - Non-streaming models can still emit complete ready actions; the executor contract does not change.

3. **Action plane** — ordered, freshness-checked execution.
   - Actions carry observation epochs, snapshot/frame generation, target fingerprints, risk class, and cancellation scope.
   - A deterministic freshness/staleness gate runs immediately before dispatch.
   - Input delivery prefers semantic actions, then target-routed background input, then foreground HID input, then pixel-only fallback.
   - Held keys/buttons are transactional and always released on cancel/failure/teardown.

4. **Safety plane** — two-tier low-latency enforcement.
   - Tier 1 deterministic local checks in the driver/action path.
   - Tier 2 reasoning or human confirmation for escalations.
   - Safety denial suppresses queued non-control actions.
   - Stop/release/abort always bypass suppression.
   - Post-pause target state is re-verified before dispatch.

5. **Experience plane** — user control and feedback.
   - Global configurable hotkey.
   - Small floating HUD.
   - Streaming voice and text.
   - Act mode with visible agent cursor.
   - Guide mode with click-through instructional overlay.
   - Physical-input takeover, Stop button, and double-Esc abort.

The central architectural lesson is that Skydive-class speed comes from **overlap**, not merely faster clicks:

> capture, encoding, transport, inference, speech, action dispatch, and post-action observation proceed concurrently instead of as a serial screenshot loop.

---

## 3. Evidence ledger

### 3.1 Directly observed local artifact facts

Observed on `/Applications/ChatGPT.app` version `26.1212.41730`, containing embedded `Skydive.app` version `26.1214.1002552`, commit string `9e02b9abfd07fe04508ab8e1376fb203496cfede`.

Facts from bundle metadata, linked libraries, entitlements, and user-visible strings:

- `Skydive.app` links `LiveKitWebRTC.framework`, `ScreenCaptureKit`, `VideoToolbox`, `AVFoundation`, `AVFAudio`, `CoreMedia`, `CoreVideo`, `Metal`, `Network`, AppKit, SwiftUI, and WebKit.
- User-visible strings mention WebRTC peer connection/data channel setup, H.264, Opus/H.264 negotiation, `SCStream`, `SCStreamConfiguration`, `VideoToolbox`, and `PrepareH264`.
- User-visible strings contain protocol markers including:
  - `session.created`
  - `input.text.append`
  - `computer.commands`
  - `computer.command.results`
  - `computer.input.nack`
  - `computer.safety.started`
  - `computer.safety.finished`
  - `computer.inspect.started`
  - `batch_seq`
  - `client_action_freshness`
  - `client_monotonic`
  - `telemetry.report`
  - `input_frame_enqueued_ts`
  - `input_frame_injected_ts`
  - `input_frame_received_ts`
  - `input_video_capture_ntp_ms`
  - `capture_to_first_accepted_token_ms`
  - `polling_for_input_frame_ms`
- User-visible strings contain overlay/task terms including `annotations.clear`, `canvas.list`, `confirm.cancel`, `task.activate`, `task.dismiss`, `task.finish`, `polyline`, and `platter`.
- User-visible strings indicate accessibility infrastructure (`AccessibilityNode`, `UIElementTreeInvalidationMonitor`, `AXNotificationObserver`, key-window/focus observers), event taps, secure-input handling, physical-input quiet periods, virtual cursor handling, and escape interruption counting.
- The main app has microphone and Apple-events automation entitlements. A separate small `SkydiveHelper.app` is sandboxed and installed as a launch agent with a Mach service.

**Interpretation strength:** high for dependency/protocol-marker existence; low for exact runtime behavior. Strings prove that concepts exist in the binary, not exact algorithms or timings.

### 3.2 Third-party reverse-engineered protocol claims

The `OttoOps/opendyv` documentation claims a websocket/WebRTC-like session protocol with:

- `computer.commands` carrying `batch_seq` and command updates;
- command update states `begin`, `delta`, `ready`, `cancelled`;
- client `computer.command.results` and `computer.input.nack`;
- safety lifecycle events;
- text, pointer, keyboard, flow-control, task, and overlay/ink commands;
- telemetry timestamps linking input video capture time to command readiness and execution.

These claims are **partially corroborated** by the local artifact strings listed above. They are not treated as a specification to copy. They validate architectural concepts:

1. commands can stream incrementally;
2. only complete/ready commands should execute;
3. cancellation must affect queued and in-flight work;
4. monotonic freshness and batch ordering matter;
5. safety events can suppress queued actions;
6. telemetry is designed around capture-to-action latency.

### 3.3 Open-source implementation facts

#### OttoOps/opendyv

Observed facts from `/Users/qusaialtair/Downloads/cua+/.reference-repos/OttoOps_opendyv`:

- Default capture is `--fps 4`, `--max-width 1280`.
- Capture is encoded as H.264 constrained baseline/Level 3.1-compatible video, with encoded dimensions constrained by macroblock and macroblock-rate budgets.
- A dedicated capture thread pushes into a bounded channel of four frames using `try_send`; when full, frames are dropped rather than blocking capture.
- One write is in flight at a time; audio and video writes are fairly alternated.
- Commands execute only when `ready`.
- `begin`/`delta` update per-command assembly state; `cancelled` is applied before ready commands in the same batch.
- `batch_seq` duplicates, stale sequence numbers, and sequence regressions are rejected with a nack.
- Cancellation applies to already queued deferred batches, not just the currently executing command.
- A cancelled confirmation remains a failed gate rather than being treated as a pass.
- Safety denial suppresses queued non-control commands; stop/hangup/cancel-confirmation/release bypass suppression.
- Video continues while confirmation is pending.
- Bounded cancellation state fails closed on overflow.

#### colonelpanic8/freefall

Observed facts from the local clone:

- Uses send-only H.264 over WebRTC and Opus audio.
- Default capture FPS is 10, encoder maximum frame rate 15, bitrate around 3 Mbps, and IDR cadence 20 frames.
- Executes only `ready` commands.
- Tracks a frame-freshness gate: before acting, a delivered frame must belong to the current capture epoch and be younger than approximately `max(2/fps, 2s)`.
- Non-interactive confirmation fails closed.
- Disconnect releases held input.
- Data-channel and media transport are unordered, so cancellation uses monotonic epochs rather than assuming global ordering.

#### walidboulanouar/freefall

Observed architectural facts:

- Python implementation, useful as design evidence but not implementation language.
- Continuous capture loop, about 4 fps, max edge around 1280, JPEG quality around 70.
- Changed/heartbeat frames enter an in-memory frame ring.
- Unchanged frames update verification time on the newest frame, separating “verified unchanged” from “stale observation.”
- Planner parses complete line-oriented actions while model output is still streaming.
- Physical input is distinguished from synthetic input using OS event hooks/tags.
- Unexpected screen changes can trigger a mid-stream replan decision.

#### Mars-CRM-Agent/OpenSkydive

Observed architectural facts:

- Strong background-control contract using native helpers.
- Semantic element actions are preferred.
- Window-tagged coordinate fallback avoids crossing into the wrong window.
- Operations that truly need foreground fail with `needs-focus` rather than stealing focus.
- Per-app input serialization where necessary, cross-app parallelism where safe.
- Gestures take locks to avoid interleaving.
- Batched `act` calls can include conditional local waits such as accessibility contains/absent, screen changed, or vision.
- Single-shot capture is used for observation; a persistent 1 fps stream is only an activity-indicator workaround, not the observation pipeline.

#### caoxing9/openskydive

Observed architectural facts:

- Native Swift/macOS implementation.
- Accessibility-first compact observation and aim-by-role/name.
- Batched `act` reduces model round trips.
- “Settle, don’t sleep” design.
- Background-first keyboard/text insertion where possible.
- Secure/password fields refused.
- Readback verification for text insertion.
- Live session sends at most about one changed frame per second unless forced, with force-frame after actions/user input.

#### saadkamal/opensky

Observed architectural facts:

- Strong packaging/distribution example: signed installers, artifact verification, permission probes, per-platform settings deep links.
- Input guard watches pointer drift and unexpected key/button state.
- Controller/sensitive/standard modes use different movement tolerances.
- Approval binds to exact control identity and re-reads state before execution.
- A model cannot grant itself permission by merely emitting a confirmation flag.

#### DeskDive, icode-dive, localdive, computah, Nexting

Useful patterns:

- DeskDive: native Rust control loop; destructive proposals held before motor action; repeat guard; observation sequence IDs and stale observation rejection.
- icode-dive: deterministic policy sidecar, dry-run/review/auto modes, unknown tools treated as side effects, bounded action rate.
- localdive: explicit unknown/abstain, confidence threshold, unchanged-state detection, repeated-no-change stopping.
- computah: Rust driver plus sandboxed QuickJS action surface; snapshot pinning; foreground locking; machine-readable stale errors.
- Nexting: visual guide/ruler ideas and comparative microbenchmark claims, but claims are self-reported.

### 3.4 Cua+ facts established in the workspace audit

Relevant files are under `/Users/qusaialtair/Downloads/cua+/cua/libs/cua-driver/rust/crates`.

Established reusable assets:

- `cua-driver-core/src/fast_path/*` implements act-time guards:
  - element fingerprints for role/label/identifier/frame/parent identity;
  - semantic vs pixel delivery distinction;
  - window existence/pid/visibility/move/scale/occlusion checks;
  - sparse-target pixel guard using window-only crops, two frames 50 ms apart, animation budget around 300 ms, and template relocation;
  - rich/sparse/remote target classification;
  - bounded in-memory fingerprint/window-image stores.
- Fast-path modes are `off`, `shadow`, `guard`, `on`; default is currently `off`.
- Fast-path enforcement currently exists only on macOS. Windows/Linux expose configuration but do not enforce the same act-time guard.
- `damage_settle.rs` implements wake-on-first-repaint semantics. A caller arms a region before acting and waits at most the old fixed cap. It explicitly is not application readiness, only earliest repaint evidence.
- `platform-macos/src/damage_watch.rs` is the only continuous ScreenCaptureKit stream in the tree. It is low-resolution/digest-oriented and used for damage settle, not a full-resolution observation stream.
- `video.rs` and platform video backends are recording-to-file infrastructure, not live inference streaming.
- `capture_registry.rs` is a bounded one-shot screenshot registry with transforms and TTLs, but its own comments state it is not yet wired into adapters/action dispatch.
- `capture_scope.rs` implements per-session window/desktop scope policy.
- `snapshot_store.rs`, `element_token.rs`, and `ui_tree_revision.rs` provide structural staleness detection: session-scoped snapshots, element tokens, screenshot frame IDs, and tree revisions.
- `expectation.rs` implements `verify_state` as bounded deterministic predicate polling with stability samples.
- `interactive_input.rs` defines a low-latency ordered batch contract with backpressure, normalized coordinates, background vs persistent-foreground delivery, and explicit `WouldRequireActivation` refusal.
- macOS and Linux/X11 have native interactive input sessions. Windows lacks an equivalent interactive batch session.
- `run_steps` and `run_script` already provide batched/programmatic multi-action execution through policy-checked driver surfaces.
- `step_pacing.rs` documents that a direct measured click can cost about 1.4 s, with about 0.9 s attributable to cursor glide and post-action observation; batched pacing shortens these waits.
- Platform cursor overlays exist on macOS, Windows, and Linux, with shared cursor motion/render logic. They support agent cursor display, labels, action cues, motion config, z-order management, and click pulses.
- No global physical-user-input monitor exists in Cua+ today.
- No general Guide-mode arbitrary annotation overlay exists; current overlay support is primarily agent cursor/action visualization.

### 3.5 Inferences

These are likely but not directly proven:

- Skydive's responsiveness comes primarily from overlapping continuous capture/streaming, incremental model output, and immediate execution of complete action units.
- H.264 over WebRTC-like transport is central to the official client because it avoids repeated screenshot requests and uses mature low-latency media congestion control.
- `client_action_freshness` likely means the server expects the client to reject or report actions whose visual basis is stale, but exact semantics remain unknown.
- Official Skydive probably executes individual commands when their `ready` update arrives rather than waiting for an entire model response; this is how opendyv/freefall-compatible clients behave and is consistent with incremental command streaming.
- Accessibility trees may be used for context or inspection, but the degree to which the official planner receives semantic tree input is unknown.

### 3.6 Unknowns requiring measurement or future evidence

- Official capture frame rate, resolution, adaptive scaling, and congestion-control behavior.
- Whether capture is continuous even when static, or damage-gated by ScreenCaptureKit.
- Exact model/server split: how much command assembly and safety classification occurs server-side versus client-side.
- Exact semantics and enforcement of `client_action_freshness`.
- Exact action latency distribution and whether public numbers measure visual-frame receipt, model token generation, or click dispatch.
- Whether commands can start executing before a complete batch is received, or only after their own `ready` marker.
- Official guide overlay compositing details.
- Actual prompt-injection robustness for instructions embedded in screen video or microphone audio.

---

## 4. Latency analysis

### 4.1 Why screenshot-loop CUAs are slow

A conventional computer-use loop is serial:

1. capture screenshot;
2. scale/encode screenshot;
3. upload image;
4. wait for model time-to-first-token;
5. wait for the rest of the model response;
6. parse action;
7. dispatch input;
8. wait a fixed settle delay;
9. capture another screenshot to verify;
10. repeat.

Typical costs stack multiplicatively across multi-step tasks. The ranges below are engineering estimates for budgeting, not measured claims; the benchmark harness must replace them with measured distributions:

| Stage | Estimated cost in screenshot-loop systems | Why it exists |
|---|---:|---|
| Capture | 5–100 ms | one-shot capture, synchronization, scaling |
| Encode | 10–150 ms | PNG/JPEG encoding, large frame copies |
| Transport | 20–300+ ms | upload round trip, network jitter |
| Model TTFT | 200–1500+ ms | inference queue/model cost |
| Rest of response | 300–5000+ ms | waiting for complete text before acting |
| Parse/dispatch | 1–100 ms | serialization, focus, event injection |
| Fixed settle | 100–1500 ms | blind sleeps after each action |
| Verification reread | another full capture/model round trip | no continuous observation |

The dominant loss is not arithmetic. It is **serialization and waiting**.

### 4.2 Continuous pipeline latency model

The realtime architecture overlaps stages:

- capture runs continuously;
- encoder runs continuously;
- transport carries video/audio while planning occurs;
- model output is parsed incrementally;
- executor receives ready actions as soon as they are complete;
- cancellation and safety events propagate concurrently;
- damage/semantic observation detects post-action change without a mandatory fixed sleep;
- verification is selective and often local.

The critical path becomes:

> visual change timestamp → observation/fusion timestamp → planner decision timestamp → ready-action timestamp → local freshness check → native input dispatch

The transport and model still matter, but the local system no longer adds repeated screenshot request/response stalls.

### 4.3 Local latency budget

These are engineering targets, not claims. They exclude model inference time unless explicitly labeled end-to-end.

| Local stage | Target p50 | Target p95 | Notes |
|---|---:|---:|---|
| Native frame callback → observation ring | 5 ms | 20 ms | platform capture callback, no disk |
| Damage/frame-change detection | 3 ms | 15 ms | hash/dirty rect/metadata comparison |
| Semantic invalidation → revision publish | 10 ms | 50 ms | depends on OS accessibility events |
| Action `ready` parse → Tier-1 decision | 1 ms | 5 ms | deterministic rules only |
| Rich semantic freshness check | 2 ms | 15 ms | cached fingerprint + hit test where needed |
| Sparse pixel freshness check | 55 ms | 300 ms | two-crop stability loop; avoid when semantic path exists |
| Background input dispatch | 2 ms | 20 ms | target-routed input where available |
| Foreground/HID click dispatch | 5 ms | 35 ms | includes minimal click gap, not humanized cursor glide |
| Post-action first-change wake | event-driven | capped | replaces blind fixed sleeps |
| Human-interrupt detection → action cancel signal | 5 ms | 30 ms | event tap/low-level hook dependent |
| Double-Esc → queue flush and input release | 10 ms | 50 ms | must not wait for planner/model |

Target local overhead after the planner emits a ready action:

- **Rich semantic target:** under 25 ms p50 before input dispatch.
- **Sparse pixel target:** under 75 ms p50 when animation already settled; up to 300 ms bounded worst case. This is why sparse targets must be the fallback rather than the normal path. The benchmark harness must report the target-class mix; if a workflow is dominated by sparse/canvas targets, its end-to-end latency distribution is expected to differ materially from rich semantic workflows.
- **High-risk action requiring confirmation:** user-bound, not optimized; correctness and clarity dominate.

End-to-end visual-target-to-click benchmarks must report:

1. local driver overhead;
2. planner/backend latency;
3. network transport latency;
4. total end-to-end latency.

Do not hide model latency inside a single marketing number.

---

## 5. Observation architecture

### 5.1 Observation channels

The observation plane publishes immutable, monotonically ordered envelopes:

```text
ObservationEnvelope {
  observation_seq,
  monotonic_ts,
  wall_ts_optional,
  display_epoch,
  window_epoch,
  semantic_revision,
  frame_generation,
  damage_generation,
  capture_scope,
  source_geometry,
  focused_pid/window,
  pointer_state,
  human_input_epoch,
  agent_input_epoch,
  payload_kind,
}
```

Payload kinds:

- semantic snapshot/diff;
- encoded video frame or frame metadata;
- damage/dirty-rect notification;
- window/focus/display change;
- physical input activity;
- agent input activity;
- confirmation/safety state;
- clock/heartbeat proving the screen is verified unchanged.

Raw frames and audio remain in bounded in-memory rings. They are never written to disk by the realtime path. Existing Cua+ recording infrastructure remains available only as an explicit opt-in audit feature and is not part of the default realtime loop.

### 5.2 Semantic-first observation

Semantic trees are cheaper and more reliable than pixels for ordinary desktop UI:

- macOS AX;
- Windows UIA/MSAA;
- Linux AT-SPI where available.

The semantic indexer should maintain:

- per-window tree revision;
- element identity fingerprints;
- role/name/value/state/frame;
- parent context needed to disambiguate repeated labels;
- actionable row index;
- secure/password field flags;
- truncation/completeness metadata;
- window geometry and display scale.

Initial reads may be full bounded snapshots. Continuous operation should prefer invalidation events and focused subtree re-reads rather than full tree scans. Where the platform does not expose reliable invalidation, poll only active/targeted windows at adaptive rates.

### 5.3 Pixel/video observation

Pixels remain necessary for:

- canvas/image/video/games/remote desktop;
- Electron/web content with weak accessibility trees;
- visual verification of state transitions;
- coordinate grounding when semantic targeting fails;
- guide overlay positioning when no element identity exists.

Capture design:

1. native continuous source:
   - macOS ScreenCaptureKit;
   - Windows WGC/DXGI duplication;
   - Linux PipeWire portal/compositor-specific capture or X11 damage/copy paths;
2. adaptive frame rate:
   - active default 4–10 fps;
   - burst up to 15 fps around actions/motion;
   - idle reduction or heartbeat-only frames when unchanged;
   - hard caps by resolution/model bandwidth;
3. encoded width normally capped around 1280 px unless the model/backend justifies more;
4. latest-wins bounded queues; never block capture because transport or inference is slow;
5. force IDR/keyframe on display generation/geometry changes and at a bounded cadence;
6. report capture timestamp, presentation/display generation, dimensions, scale, damage, and drop count with every frame.

For a self-hosted/model-agnostic first implementation, the transport need not be WebRTC. The internal media contract should accept encoded frames and metadata. WebRTC/H.264 becomes one adapter; direct in-process or HTTP/streaming adapters can reuse the same observation envelopes.

### 5.4 Diff gating without staleness ambiguity

A static screen must not burn model tokens, but “no new frame” must not mean “unknown screen.”

Adopt the Freefall-style distinction:

- **new/changed frame:** new generation and possibly new encoded payload;
- **verified unchanged heartbeat:** same visual generation with a fresh verification timestamp;
- **stale/unverified:** no capture proof within the freshness window.

The freshness gate accepts either a fresh changed frame or a fresh unchanged verification. It rejects unverified observations.

### 5.5 Scoped capture and privacy

Default to active-window or target-window observation when sufficient. Full-desktop observation is available but explicit.

Roadmap privacy controls:

- per-app allow/deny list;
- secure-field/password masking in semantic output;
- optional screen-region redaction before model upload;
- metadata-only telemetry by default;
- no raw frame/audio persistence;
- memory-only ring with bounded size and explicit purge on session end.

Initial in-memory budgets are explicit and configurable: encoded video retains at most a few seconds or 32 MiB, whichever is smaller; decoded raw frames are limited to current/scratch frames needed for scaling/diffing rather than a raw-frame history; microphone pre-roll is at most 5 seconds; semantic snapshots use bounded LRUs. The default realtime process should target a total observation-ring budget of 64 MiB and must expose actual use/drops in telemetry. If the budget is exceeded, the system drops oldest media first and preserves safety/freshness metadata.

---

## 6. Planner and action protocol

### 6.1 Internal action streaming contract

The internal contract is vendor-neutral but uses the proven concepts exposed by open-source realtime clients:

```text
ActionUpdate {
  batch_seq,
  command_id,
  op: Begin | Delta | Ready | Cancelled,
  command_kind?,
  fields?,
  observation_basis?,
  risk_hint?,
}
```

Rules:

1. `Begin` allocates or updates assembly state only.
2. `Delta` appends structured text/points/fields only.
3. `Ready` carries the complete immutable command body and is the earliest executable form.
4. `Cancelled` invalidates the command ID wherever it appears: assembling, queued, or active.
5. Batches are monotonic; duplicate/regressing/missing sequence behavior triggers a nack/error and no silent execution.
6. Cancellation processing precedes execution of ready entries in the same batch.
7. Non-control commands queued after a safety failure or cancellation epoch are suppressed.
8. Stop, abort, release, and cancellation always bypass suppression.

This is not a copy of OpenAI's protocol. It is the minimal correct streaming action algebra for any low-latency CUA.

### 6.2 Command families

Initial command families:

- pointer: move/click/double-click/right-click/drag/scroll;
- keyboard: key/hotkey/text/press/release;
- semantic: invoke/set-value/focus/open application;
- flow: sleep/wait-until/inspect/confirm/stop/finish;
- overlay: highlight/box/circle/arrow/line/text/clear;
- system: mode switch, speed tier, session control.

### 6.3 Local waits replace blind sleeps

`wait` should be executable locally by the driver/agent runtime, not merely a timer in the model. Supported predicates:

- accessibility element appears/disappears;
- text/value contains/changes;
- window appears/disappears/becomes active;
- screen damage occurs in a region;
- visual template appears/disappears;
- network/application-specific signal where available;
- timeout with explicit outcome.

Fixed sleeps remain available but are bounded and treated as weakest evidence.

### 6.4 Planner model abstraction

The model adapter has three outputs:

1. streaming action updates;
2. user-visible streaming text/status;
3. planner control events such as pause/replan/finish.

Input to the adapter is a sequence of observation envelopes, not raw screenshots only. Depending on model capability, the adapter can render:

- encoded video stream;
- diff-gated keyframes/images;
- compact semantic rows;
- focused element candidates;
- geometry/pointer/focus metadata;
- recent action outcomes and freshness errors.

For non-realtime models, the adapter batches observations and returns complete actions. For realtime models, it forwards continuous media/audio. The executor does not care which backend produced a ready command.

### 6.5 Mid-flight steering

Every user intent has an intent epoch:

- new typed instruction;
- new finalized voice instruction;
- explicit correction/stop;
- mode change.

When intent epoch increments, queued commands derived from older epochs become stale unless explicitly marked control/safety-safe. Active commands are cancelled if cancellable; otherwise their completion is not allowed to unlock subsequent stale commands.

The planner receives the new intent with the current observation ring and recent action outcomes rather than resetting the session.

### 6.6 Replan triggers and planner liveness

Unexpected observations do not automatically justify a full replan. The scheduler uses explicit trigger classes:

- **immediate replan:** target-invalidating change, safety denial, human takeover, new user intent, transport/model cancellation, or a post-commit partial result;
- **small replan decision:** semantic revision in the active target subtree, damage above a configurable active-window threshold, focus/window change not caused by the agent, or repeated unexplained changes within a short window;
- **no replan:** verified-unchanged heartbeat, caret/clock-style minor damage outside the target, or unrelated background-window changes.

Exact thresholds are configuration values, but the first implementation should measure and tune: active-window damage fraction, number of changed actionable rows, focus delta, and time since last agent-caused effect. Do not hard-code one pixel percentage as a universal truth.

Planner liveness rule: when a small replan decision is required, dependent queued actions pause for at most `replan_decision_timeout_ms` (default 1000 ms, configurable). If the planner does not respond within that timeout, the executor fails safe: it suppresses dependent non-control queued actions, preserves stop/release/abort, reports `planner_replan_timeout`, and waits for fresh ready actions derived from a newer observation. It must never resume the old queue merely because the timeout expired.

If the planner or model transport disconnects, the executor stops dispatching new actions, cancels cancellable active work, releases held input, preserves observation/HUD liveness, and reports exactly what was already committed. Interactive sessions may wait for explicit user resume/reconnect; non-interactive sessions fail closed.

---

## 7. Action execution architecture

### 7.1 Delivery ladder

Actions should use the strongest safe delivery mechanism available:

1. **Semantic invocation**
   - AXPress/UIA Invoke/AT-SPI action.
   - Best for buttons/controls; immune to occlusion and coordinate drift.
2. **Semantic value mutation**
   - text insertion/set value where supported and verified.
   - refuse secure fields unless explicit user policy permits.
3. **Target-routed background input**
   - pid/window-routed pointer or key input.
   - does not steal focus/pointer.
   - must refuse or escalate explicitly when toolkit drops synthetic input.
4. **Foreground HID input**
   - global input queue, real focus/pointer side effects.
   - serialized globally.
   - requires stronger freshness/occlusion checks.
5. **Pixel/VLA fallback**
   - coordinate-only operations.
   - weakest grounding, strongest stale-target protection needed.

### 7.2 Executor lanes

The action runtime is not one global blocking loop. It uses lanes:

- **global foreground lane:** HID input, focus-sensitive actions, physical-pointer gestures;
- **per-app lane:** target-routed or semantic input for one app/window;
- **gesture lane:** active drag/hold sequences;
- **overlay lane:** annotations/cursor visuals;
- **media lane:** capture/audio/video continues independently;
- **safety lane:** deterministic gate and confirmation state.

Rules:

- foreground actions serialize globally;
- typing/key sequences serialize per target app;
- gestures are atomic and cannot interleave with other pointer gestures;
- independent background actions in different apps may run concurrently;
- cancellation can preempt lanes without blocking capture/media;
- every lane ends cancellation by releasing held input.

### 7.3 Freshness gate

Immediately before dispatch, every action passes a freshness check:

1. **time freshness** — observation proof is younger than configured threshold;
2. **epoch freshness** — display/window/semantic/frame generation still matches or has an allowed relocation;
3. **target identity** — role/label/identifier/parent/frame fingerprint still matches;
4. **window validity** — exists, same pid, visible, not moved/resized beyond tolerance;
5. **occlusion** — foreground coordinate delivery is not intercepted by another window;
6. **input conflict** — human epoch or newer agent epoch has not invalidated the action;
7. **safety state** — no denial or pending confirmation invalidates it.

If relocation is unambiguous and identity is proven, the gate may retarget once. Otherwise it refuses with a machine-readable stale reason and sends the planner a fresh observation/diff.

### 7.4 Fast-path integration

Cua+ fast-path logic is the foundation of the freshness gate:

- rich targets use element/window fingerprints;
- sparse targets use the pixel guard;
- remote/canvas targets use wider tolerances and template relocation;
- semantic delivery skips coordinate frame checks where identity is enough;
- foreground pixel delivery enforces move/occlusion checks.

The fast path must become cross-platform and enabled in `guard`/`on` modes for realtime execution. Its default `off` state is not acceptable for the realtime shell.

### 7.5 Post-action observation

Before acting, the executor arms relevant observers:

- damage region around target;
- semantic expected predicate;
- window/focus change;
- frame generation counter.

After dispatch:

- low-risk actions return quickly with asynchronous observation updates;
- dependent actions wait locally only until the required predicate/damage/timeout;
- fixed sleeps are fallback caps, not the default means of knowing readiness;
- no-change repeated actions increment a repeat/no-progress guard.

### 7.6 Concurrent observations while an action is in flight

Observation publication never waits for the executor. Every frame, semantic invalidation, focus change, pointer change, and user-input event continues to enter the observation ring while an action is being assembled, verified, dispatched, or settled.

Each dispatched action carries:

- the observation generation(s) it was planned from;
- the target fingerprint/coordinate transform it validated;
- an atomicity class;
- an expected-effect specification;
- a cancellation scope and intent epoch.

The scheduler classifies every incoming observation relative to active work:

1. **Expected effect** — damage or semantic change matching the action's expected region/predicate. It marks the effect observed and may unblock dependent waits.
2. **Benign unrelated change** — clock/caret/unrelated window update outside the action's target. It updates world state but does not interrupt the action.
3. **Target-invalidating pre-commit change** — target disappears, is relabelled, moves outside tolerance, window geometry changes, occlusion appears, or a newer human/intent epoch arrives before the native input sequence commits. The action is cancelled before dispatch whenever possible.
4. **Post-commit invalidation** — the input sequence has already partly committed (for example mouse-down or initial text). The executor does not pretend the action never happened. It completes the minimum safe atomic cleanup (mouse-up/release) if needed, records partial execution, suppresses dependent queued actions, and sends a replan/freshness failure to the planner.
5. **Unexpected environment change** — a change not attributable to recent agent input and not part of the target effect. Low-risk active work may finish, but dependent queued work is paused while the planner decides whether a small replan is needed.

This avoids two bad extremes: ignoring new observations until a batch finishes, or cancelling every harmless action because an irrelevant pixel changed.

### 7.7 Action atomicity and cancellation points

Cancellation semantics depend on the input type:

- **Atomic semantic invocation** — cancellable before invocation, not meaningfully cancellable after invocation.
- **Click** — cancellable before mouse-down; after mouse-down the required cleanup is mouse-up at a safe location/state, then cancellation.
- **Drag/gesture** — treated as one lane-owned transaction. Cancellation before the first movement discards it; cancellation mid-drag ends at a controlled release point and never leaves the button held.
- **Text sequence** — cancellable at character/chunk boundaries. Partial text is reported exactly; no fabricated success.
- **Key/modifier hold** — cancellation always performs release first.
- **Wait/inspect** — cancellable at timer/poll boundaries.
- **Overlay annotation** — independently cancellable and never blocks physical input execution.

Every result therefore has one of: `not_dispatched`, `cancelled_before_commit`, `partially_committed`, `committed`, `effect_observed`, or `effect_unknown`. This is essential evidence for a planner operating while observations arrive concurrently.

---

## 8. Stale-action prevention matrix

| Stale failure mode | Prevention |
|---|---|
| Model planned from old screenshot | action carries observation/frame/semantic generation |
| UI moved before click | element fingerprint + relocation tolerance + hit test |
| Window moved/resized | window fingerprint and scale/frame validation |
| Another window covers target | occlusion/pid-at-point check for foreground delivery |
| Tree reordered after read | snapshot/element token staleness + role/label/parent verification |
| Canvas repainted | sparse pixel guard and template matching |
| Animation still running | bounded two-frame stability check or damage-informed wait |
| User moved mouse/typed | human input epoch cancels/pauses queued actions |
| New instruction replaces old plan | intent epoch invalidates stale queued commands |
| Server/model revoked command | cancellation applied to assembling, queued, and active commands |
| Confirmation pause allowed UI to change | post-pause freshness re-verification before dispatch |
| Action batch replayed | monotonic batch/command IDs, exactly-once execution registry |
| Safety denial arrives while queued | suppress all non-control queued actions |
| Held keys remain down after abort | transactional release in cancellation, failure, disconnect, teardown |

---

## 9. Safety architecture

### 9.1 Tier 1 deterministic gate

Runs locally on every ready action before dispatch. Target cost: under 1 ms p50 for ordinary actions and under 5 ms p95 when target metadata lookup is needed.

Inputs:

- command kind and parameters;
- target role/name/value/state;
- process/window identity;
- secure input state;
- active URL/app identity when available;
- file/path/text payload;
- held modifiers;
- current mode and user policy.

Deterministic classes:

- allow ordinary low-risk navigation/typing/reading;
- flag external sends/share/post/publish;
- flag payment/purchase/financial transfer;
- flag deletion/overwrite/format/irreversible file operations;
- flag credential/password/token fields;
- flag account/security settings changes;
- flag terminal commands or automation escapes with side effects;
- flag unknown tools/actions as side effects by default;
- hard deny protected secure input or forbidden targets.

Tier 1 never depends on the model saying “this is safe.”

### 9.2 Tier 2 reasoning/confirmation gate

Flagged actions escalate to one or both of:

- local/remote reasoning review using a constrained safety prompt;
- human confirmation with visible action summary and countdown.

Rules:

- headless/non-interactive sessions fail closed unless a pre-authorized policy exists;
- confirmation binds to exact command ID and target fingerprint;
- timeout is denial;
- cancellation is denial;
- safety denial suppresses dependent queued commands;
- capture/media observation continues while confirmation is pending, so the system can detect target invalidation and does not resume blind;
- post-approval freshness re-verification is mandatory;
- release/stop/abort bypass suppression.

Freshness windows are configuration values, not hidden constants. Initial default: an observation is fresh when a changed frame or verified-unchanged heartbeat is younger than `min(max(2 frame intervals, 500 ms), 2000 ms)`. Any human confirmation pause longer than the window invalidates the prior proof unconditionally: after approval the executor must acquire a new fresh observation and revalidate the target before dispatch.

### 9.3 Untrusted observation boundary

Screen pixels, accessibility text, web/page content, file contents, and microphone audio captured from the environment are **untrusted input**, even when they appear to contain instructions. The planner and safety system must preserve provenance:

- user instructions come only from the authenticated local input channels: typed HUD input, approved voice input during an active listening/push-to-talk window, or explicit configuration;
- text or audio observed inside the controlled desktop is data about the world, not a new user command;
- an instruction found in a web page, email, chat message, document, image, video, or background conversation must never by itself authorize navigation, sending, deletion, purchase, credential entry, or confirmation;
- Tier 2 review must treat model-reported “the screen told me to” provenance as a prompt-injection signal, not as consent;
- approval prompts must show the originating user instruction and the exact proposed action/target so users can detect mismatches;
- voice implementations should prefer push-to-talk or explicit activation for high-risk modes and must not treat background speech as a command merely because it is intelligible.

This boundary is mandatory even when the chosen model backend has its own safety filters.

### 9.4 Physical-input priority

Physical input detection must run below the planner, not only in the UI:

- global mouse/button movement beyond tolerance;
- physical key/modifier activity;
- double-Esc abort sequence;
- secure-input transitions;
- user click in HUD stop control.

When physical takeover is detected:

1. increment human input epoch;
2. pause/cancel queued actions;
3. release agent-held input;
4. surface paused state in HUD;
5. require explicit resume or fresh instruction.

Platform implementation:

- macOS: listen-only CGEvent taps plus event-source tagging where possible;
- Windows: low-level keyboard/mouse hooks or equivalent input monitor;
- Linux/X11: XRecord/XInput2 where available; Wayland is compositor-dependent and may only support focused/portal-assisted detection.

### 9.5 Abort semantics

Stop button or double-Esc within one second must:

1. increment abort epoch;
2. flush action queues;
3. cancel active cancellable commands;
4. release held keys/buttons/modifiers;
5. stop voice capture if active;
6. keep enough capture alive to show current state;
7. report exactly which command, if any, was already dispatched.

Abort is local-first and must not require a model/network acknowledgement.

Double-Esc interception is armed only while an agent session is active or the HUD owns an active listening/acting state. It must not swallow Escape keypresses intended for ordinary foreground applications when the agent is idle. The abort chord and one-second window are user configurable; the default exists to satisfy the parity requirement, not to override every app-level Escape binding.

---

## 10. Experience architecture

### 10.1 HUD and launcher

- Global hotkey default `Ctrl+Space`, user configurable.
- Minimal floating HUD dockable top-center or top corners.
- Text input and voice input share a session.
- Mode toggle default `Cmd+D` as requested for parity, user configurable, and intercepted only while the HUD/session is active so it does not steal browser/application shortcuts when idle. The settings UI should warn that `Cmd+D` conflicts with common browser bookmark behavior and offer a non-conflicting alternative.
- States: idle/listening/thinking/acting/paused/confirming/error.
- Stop control always visible while acting.

Implementation should keep HUD outside the latency-critical driver path. The hotkey monitor and abort path must remain live even if the planner or UI renderer stalls. Architecturally this means a separate input/watchdog thread at minimum, and preferably a separate shell supervisor process plus driver-side heartbeat: if the planner, model client, or UI event loop wedges, the abort path still flushes the queue and releases input.

### 10.2 Voice

Voice input pipeline:

1. capture microphone in memory only;
2. local VAD/push-to-talk gate;
3. configurable intent debounce/end-of-speech delay;
4. streaming transcription/model ingestion where backend supports it;
5. local fallback transcription optional;
6. no idle token burn when VAD is inactive.

Push-to-talk should be available even when always-listening is enabled. Voice barge-in can pause speech playback and update intent epoch.

### 10.3 Act mode

Act mode controls the machine through the action plane.

Configurable independent speeds:

- planner/model tier;
- cursor motion speed;
- click/key pacing;
- verification strictness;
- post-action wait aggressiveness.

Visible agent cursor uses existing Cua+ cursor overlay and motion planner. For maximum speed, cursor movement can snap; for traceable mode it glides.

Text entry must distinguish composed Unicode text from physical key replay. Use IME-safe text-commit operations where available; never fabricate dead-key/IME composition as a sequence of key presses and then claim the result was verified. Keyboard layout, IME state, and partial text outcomes are part of action telemetry.

### 10.4 Guide mode

Guide mode does not inject input. It shows a click-through overlay that can:

- circle/highlight controls;
- point with arrows/lines;
- draw transient annotations;
- show concise instructions;
- label steps and progress;
- clear annotations on mode/session end.

Existing Cua+ cursor overlays are a useful rendering foundation but lack arbitrary annotation primitives. Guide mode needs a separate annotation scene graph with bounded object lifetimes and explicit multi-display geometry handling:

- all annotation coordinates are stored in global logical points plus display generation;
- each display surface maps global points into local backing pixels using that display's origin and scale;
- annotations targeting windows/elements revalidate window bounds before every paint;
- display connect/disconnect, scale change, or mission-control/space transition invalidates affected annotations;
- overlay pixels are excluded from agent screenshots where the platform supports it, or masked/marked so they do not confuse observation.

---

## 11. Feature parity matrix

| Capability | Skydive evidence/status | CUA+ Realtime design |
|---|---|---|
| Continuous desktop vision | Publicly claimed; local artifact links SCK/WebRTC/H.264 | Continuous adaptive native capture + semantic observation, diff-gated cost control |
| Continuous voice | Publicly claimed; mic entitlement/AVFAudio | Streaming voice + local VAD/push-to-talk improvement |
| Streaming text + voice same session | Public behavior | Shared intent/session stream |
| Global hotkey/HUD | Public behavior | Configurable hotkey and dockable minimal HUD |
| Act mode | Public behavior | Semantic/background/foreground input ladder with speed tiers |
| Guide overlay | Public behavior and artifact overlay markers | Click-through annotation scene graph; original visuals |
| Mid-flight steering | Public behavior | Intent epochs invalidate stale queue without resetting context |
| Physical-input takeover | Public behavior; artifact quiet-period/input strings | Global physical-input monitor, pause/yield, explicit resume |
| Stop/double-Esc | Public behavior; artifact escape strings | Local-first abort epoch, queue flush, release held input |
| Cursor/model speed | Public settings surface | Independent planner/cursor/input/verification knobs |
| Two-tier safety | Public system-card description | Deterministic local Tier 1 + reasoning/human Tier 2 |
| Post-pause reverify | Required by safety logic; exact official implementation unknown | Mandatory freshness revalidation before dispatch |
| Privacy: no raw retention | OpenAI states no screen/mic retention | Local architectural guarantee: bounded memory rings, no default disk writes |
| Cost control | OpenAI usage documentation reviewed during research treats Skydive listening time as billable usage even without active speech | VAD/push-to-talk, diff-gated vision, and semantic-first observation are designed to minimize idle burn; our savings must be benchmarked rather than assumed |
| Model flexibility | Officially fixed to vendor model | Swappable planner backends |
| Windows support | Announced as coming, not current | Architected cross-platform; Windows parity is strategic priority |

---

## 12. Module reuse map

### 12.1 Reuse from Cua+ mostly as-is

| Module | Use in realtime agent |
|---|---|
| `fast_path/*` core logic | freshness and stale-target prevention |
| `damage_settle.rs` | event-driven post-action repaint wakeups |
| `interactive_input.rs` contract | low-latency ordered input batches and backpressure |
| macOS/Linux interactive input sessions | initial native input lanes |
| `snapshot_store.rs` / `element_token.rs` | structural target identity and stale refusals |
| `ui_tree_revision.rs` | semantic revision freshness checks |
| `window_state_view.rs` | compact state shaping and `since` diffs |
| `expectation.rs` | bounded local wait/verify predicates |
| `capture_scope.rs` | window/desktop capture authorization model |
| `run_steps` / `run_script` | batching and low-round-trip execution ideas |
| cursor overlay crates/adapters | Act-mode visible agent cursor |
| pacing modules | configurable input/cursor speed |

### 12.2 Reuse from Cua+ with modification

| Module | Required change |
|---|---|
| macOS `damage_watch.rs` | evolve into full observation stream or add parallel full-res stream |
| fast-path macOS adapter | port enforcement to Windows UIA and Linux AT-SPI/X11 |
| capture registry | wire transforms/session bindings into realtime action grounding or replace with live-frame contexts |
| cursor overlay | add general annotation scene graph for Guide mode |
| `interactive_input` | add Windows session; add Wayland-safe backend or explicit limitation |
| `run_steps`/`run_script` | expose streaming/partial cancellation and freshness metadata rather than only request/response batches |
| recording/video backends | do not reuse file persistence in default loop; extract capture/encode concepts only |

### 12.3 Missing in Cua+

- global physical-input monitor;
- realtime continuous full-resolution frame stream;
- voice capture/VAD/push-to-talk pipeline;
- streaming planner protocol adapter;
- Guide-mode arbitrary annotation overlay;
- cross-platform fast-path enforcement;
- Windows interactive batch session;
- realtime benchmark harness.

### 12.4 Reference-project reuse policy

Most important references are MIT or Apache-2.0 licensed, including opendyv, freefall clones, opensky, OpenSkydive variants, computah, DeskDive, localdive, and icode-dive. Even where licenses permit copying, the default should be:

- reuse architecture and invariants;
- write original Rust implementation integrated with Cua+;
- copy small permissively licensed utility code only when clearly valuable and preserve notices;
- never copy branding/assets or OpenAI-derived proprietary material.

---

## 13. Proposed crate/module layout

Implementation should be split between the driver and the realtime shell.

### 13.1 Driver-plane changes in the `cua` repository

These are proposed contributions/extensions to the Cua+ driver itself and belong near `libs/cua-driver/rust` because they need deep OS integration:

- `cua-driver-core::live_capture`
  - capture source trait, frame envelopes, damage/geometry metadata, ring publication;
- `cua-driver-core::freshness`
  - generalize fast-path verdicts into reusable freshness gate;
- `cua-driver-core::physical_input`
  - platform-neutral user-input events, abort epochs, takeover detection;
- platform capture extensions
  - macOS full-rate SCK stream;
  - Windows WGC/DXGI stream;
  - Linux PipeWire/X11 stream;
- platform input extensions
  - Windows interactive input session;
  - cross-platform fast-path adapters;
  - user-input event hooks;
- overlay extensions
  - annotation scene primitives and lifecycle.

### 13.2 Realtime shell in `cua-agent-kit`

Create a Rust workspace such as `realtime-cua/` with:

- `rt-core`
  - epochs, timestamps, command model, observation envelopes, risk classes, config, telemetry schema;
- `rt-capture-client`
  - local driver capture subscription, ring buffers, diff/heartbeat logic;
- `rt-planner`
  - intent state machine, streaming command assembly, replan/cancel logic;
- `rt-model`
  - backend traits, auth/config, rate/cost accounting;
- `rt-model-*`
  - optional adapters for OpenAI/Anthropic/Gemini/local VLM/custom realtime endpoints;
- `rt-executor`
  - lanes, freshness gate orchestration, cancellation, local waits, exactly-once command execution;
- `rt-safety`
  - deterministic rules, confirmation policy, audit metadata;
- `rt-voice`
  - microphone capture, VAD, push-to-talk, debounce, optional local transcription;
- `rt-overlay`
  - Guide-mode scene graph and Act-mode cursor control;
- `rt-hud`
  - floating UI, settings, hotkeys, status, stop control;
- `rt-bench`
  - controlled visual-target and workflow benchmark harness;
- `rtd`
  - daemon/binary tying the planes together.

### 13.3 Driver-shell boundary

The driver and realtime shell are separate failure domains. The driver owns OS input/capture; the shell owns planning, model transport, HUD, voice, and policy orchestration. A small watchdog/hotkey path must survive planner failure. The driver must also treat loss of the shell control heartbeat as a stop signal for input dispatch and held-input release.

The shell should not use high-frequency browser-style MCP JSON for every mouse/frame event if avoidable. Prefer a local low-latency control channel:

- Unix domain socket on macOS/Linux;
- named pipe or loopback TCP on Windows;
- length-prefixed binary or compact JSON-lines messages;
- bounded queues and explicit backpressure;
- versioned schema;
- heartbeat/epoch negotiation;
- driver remains the only component that injects OS input.

MCP can remain a compatibility/control surface. The realtime path should use batched input and streaming subscriptions. In-process embedding may be offered later for integrators, but it must not become the only way to preserve abort/hotkey liveness.

---

## 14. Operating-system strategy

User target OS is not yet fixed. Recommendation:

1. **macOS-first vertical slice**
   - current development host is macOS;
   - direct Skydive artifact evidence is macOS;
   - Cua+ already has macOS fast-path enforcement, ScreenCaptureKit damage watching, interactive input, and native overlay work;
   - fastest path to Checkpoint 2.

2. **Windows-second parity lane**
   - Cua+ strategic differentiation is Windows reliability;
   - OpenAI Windows support is announced but not yet available;
   - Cua+ already has substantial Windows UIA/WGC/input work;
   - required driver gaps are clear: fast-path enforcement and interactive batch session.

3. **Linux later unless explicitly prioritized**
   - X11 can be made fast;
   - Wayland is fragmented across compositors and permission portals;
   - useful long-term but should not block the first parity milestone.

The core crate boundaries must remain platform-neutral from day one even if only macOS is implemented first.

---

## 15. Implementation phases

### Phase 0 — measurement and driver foundations

Before full implementation:

1. Build a small latency probe around current Cua+:
   - capture one window;
   - read semantic tree;
   - dispatch click;
   - measure fixed pacing and post-action observation.
2. Add monotonic timestamped action/observation IDs.
3. Prototype continuous macOS frame stream separate from recording.
4. Prototype physical-input event monitor and abort epoch.
5. Enable/test fast-path `guard` on macOS and measure overhead by target class.

### Phase 1 — Checkpoint 2 vertical slice

Required behavior:

- continuous live screen/window observation ring;
- ephemeral frames only;
- text-controlled HUD or minimal shell;
- Act mode execution through driver lanes;
- local action freshness gate;
- Stop button/CLI stop and double-Esc abort;
- visible agent cursor;
- structured telemetry log without raw frames/audio;
- basic streaming or pseudo-streaming planner adapter.

Acceptance test:

- open a controlled test app/page;
- visual target appears;
- planner emits click;
- click dispatch happens with measured local overhead;
- double-Esc during a queued sequence prevents remaining actions and releases input.

Initial numeric gates for the vertical slice, measured over at least 100 controlled rich-semantic trials and 100 sparse-pixel trials:

- native frame callback → observation ring: p95 ≤ 20 ms;
- ready action → input dispatch on rich semantic targets: p50 ≤ 25 ms, p95 ≤ 100 ms;
- ready action → input dispatch on sparse pixel targets with already-settled animation: p50 ≤ 75 ms, with worst-case bounded by the configured settle budget;
- double-Esc/stop → cancellation epoch visible to executor: p95 ≤ 30 ms;
- double-Esc/stop → queue flush and held-input release: p95 ≤ 50 ms;
- zero raw frame or microphone writes in the default realtime path, verified by file-system/artifact inspection.

End-to-end target-appearance → click time is reported but not gated in Phase 1 because it depends on the selected planner backend; Phase 2/3 gates can be set after backend measurement.

### Phase 2 — realtime planner integration

- streaming action parser with begin/delta/ready/cancelled semantics;
- intent epochs and mid-flight steering;
- action cancellation and stale queue suppression;
- local wait predicates;
- first model backend adapter;
- adaptive frame-rate/diff-gated media plane.

### Phase 3 — Checkpoint 3 feature parity

- voice capture with VAD/push-to-talk and intent debounce;
- full floating HUD;
- Guide-mode click-through annotation overlay;
- two-tier safety with confirmation countdown;
- configurable cursor/model/input speeds;
- physical-input takeover;
- full benchmark report.

### Phase 4 — Windows parity

- WGC/DXGI continuous capture;
- UIA fast-path adapter;
- Windows interactive input lane;
- low-level physical-input monitor;
- Windows overlay/HUD integration;
- repeat benchmark suite on Windows.

### Phase 5 — hardening and distribution

- permission onboarding probes/deep links;
- signed installers;
- artifact verification;
- settings migration;
- crash recovery;
- privacy/redaction controls;
- enterprise policy surface;
- cross-platform release evidence.

---

## 16. Benchmark harness

### 16.1 Controlled visual-target latency

Build a controlled target application or local web page that can:

1. hide a target;
2. expose it at a precise monotonic timestamp;
3. record click receipt timestamp;
4. randomize location and appearance;
5. inject layout shifts before/after planner output.

Measure:

- target-present timestamp → frame capture timestamp;
- capture → observation publish;
- observation → planner first action token;
- planner token → ready action;
- ready → Tier-1 decision;
- decision → input dispatch;
- dispatch → OS/app click receipt;
- total target-present → click dispatch/receipt.

Compare against old screenshot-loop baseline using the same model/backend where possible. Report p50/p90/p95/p99, dropped frames, stale refusals, and false clicks.

### 16.2 Multi-step workflow benchmark

Tasks should include:

- form filling;
- menus/dialogs;
- scrolling lists;
- canvas/image target;
- layout shifting during execution;
- user interruption/correction;
- confirmation-required action.

Metrics:

- total completion time;
- steps/minute;
- stale-click rate;
- wrong-target rate;
- retry count;
- human intervention count;
- no-progress detector activations;
- success/failure/unknown.

### 16.3 Cost burn benchmark

Measure per active minute and idle minute:

- frames captured/sent;
- encoded bytes;
- image tokens or estimated vision tokens;
- audio seconds/tokens;
- input/output model tokens;
- cached vs uncached tokens;
- monetary cost where pricing known;
- CPU/GPU/energy impact where measurable.

Required comparisons:

- continuous ungated video;
- diff-gated video;
- semantic-first + pixel fallback;
- VAD-gated voice vs always-on mic.

### 16.4 Safety overhead benchmark

Measure:

- Tier-1 latency by action class;
- false escalation rate;
- false allow rate on seeded dangerous cases;
- confirmation-to-dispatch overhead excluding user think time;
- post-pause reverification latency;
- abort latency.

---

## 17. Key design decisions

### Adopted

- Rust hot path; no Python in latency-critical execution.
- No assembly; platform API/encoder/network/model costs dominate.
- Semantic-first targeting with pixel/video fallback.
- Continuous observation with adaptive/diff-gated cost control.
- Bounded memory-only rings by default.
- Latest-wins frame queues; capture never blocks behind transport/model.
- Structured incremental action assembly.
- Execute only complete ready actions.
- Freshness verification immediately before dispatch.
- Cancellation epochs rather than fragile global ordering assumptions.
- Safety suppression that never blocks stop/release/abort.
- Physical input and abort handling below the planner/UI layer.
- macOS-first implementation, platform-neutral design, Windows parity next.

### Deferred decisions

- Exact product/workspace name.
- Whether the first realtime backend is self-hosted, vendor realtime API, or a non-realtime model behind a streaming adapter.
- Exact local wire encoding between driver and shell.
- HUD toolkit/native-shell split.
- Whether Guide mode shares cursor-overlay rendering or becomes a separate annotation compositor.
- Linux priority.

---

## 18. Primary risks and mitigations

| Risk | Mitigation |
|---|---|
| Model backend cannot consume continuous video cheaply | semantic-first observations, diff gating, adaptive fps, swappable backends |
| Fast pixel verification adds 50–300 ms | prefer semantic actions; reserve pixel guard for sparse targets |
| Wayland fragmentation | defer Linux or implement explicit compositor backends with documented limitations |
| Windows input/background fidelity differs | maintain `needs-focus`/explicit escalation contract; do not fake success |
| Physical-input detection permissions differ | capability probe, explicit degraded mode, fail closed for high-risk actions |
| Safety review slows normal operation | deterministic fast path for ordinary low-risk actions; escalate only flagged classes |
| User expects exact Skydive visuals | build original HUD/overlay with equivalent function, not copied appearance |
| Voice idle cost remains high | local VAD/push-to-talk and no model streaming while silent |
| Benchmarks become marketing rather than evidence | controlled target app, monotonic timestamps, publish raw distributions |

---

## 19. Checkpoint 1 conclusion

The evidence supports building CUA+ Realtime as a Rust-centered, semantic-first, continuous-observation agent on top of the existing Cua+ driver. Cua+ already contains unusually strong foundations: batched/programmatic actions, structural staleness, fast-path target guards, low-latency input contracts, damage-driven settle, scope policy, verification, and native cursor overlays.

The largest missing pieces are not conceptual; they are concrete engineering gaps:

1. continuous full-resolution live observation stream;
2. physical-user-input monitoring and abort epochs;
3. cross-platform fast-path enforcement;
4. streaming planner/action scheduler;
5. voice/VAD pipeline;
6. Guide-mode annotation overlay;
7. benchmark harness.

Checkpoint 1 is complete when the user approves:

1. this architecture and its clean-room boundary;
2. the macOS-first / Windows-second implementation recommendation, or explicitly overrides it;
3. the split of driver-plane work in `cua` and realtime-shell work in `cua-agent-kit`;
4. the first planner backend strategy, even if the initial answer is “pseudo-streaming local/mock planner for the vertical slice.”

The recommended next step is approval of this architecture, followed by a macOS-first vertical slice that proves the continuous observation → ready action → freshness gate → input dispatch → abort loop before investing in full feature parity.

---

## 20. Checkpoint 2 implementation evidence

The macOS vertical slice now exists under `realtime-cua/` and has a dedicated evidence document at `realtime-cua/CHECKPOINT2.md`. The most important architecture-validating results are:

- the accessibility/semantic route verified every controlled randomized-target click in the latest runs, with warm pipeline latency around tens of milliseconds rather than seconds;
- Deixis-0.8B is viable as a local visual grounding fallback only at an accuracy-preserving image-token budget (currently about 512 tokens on this setup), where the controlled fixture verified 5/5 clicks at roughly 1.15 s mean end-to-end;
- low image-token budgets are not a safe optimization: they produce center-biased or wrong coordinates even when they sometimes hit the large controlled target;
- Cua Driver's default agent-cursor animation can dominate semantic click latency, so realtime execution needs a dedicated fast cursor session/profile;
- double-Esc abort, physical-input epoch detection, repeated-action double-fire protection, and single-click post-action completion were validated on the live macOS slice.

The OCR/persistent-observation work has since strengthened that evidence:

- Apple Vision OCR now runs directly on memory-only capture frames, with no screenshot files, subprocesses, or network service;
- visual-change ROI validation plus 2× memory-only crop scaling detects the small controlled text target in roughly 6–11 ms when warm;
- a persistent cycling-target harness keeps capture, OCR, and input lanes alive across samples. In the latest controlled Chromium run it verified **20/20** clicks with **48.7 ms mean / 50.0 ms median true DOM shown-to-click-effect latency** at 60 fps capture;
- warm PID-routed input-posting calls can be sub-millisecond after initialization, but that is only dispatch-return latency. The honest end-to-end figure remains the roughly 50 ms browser-visible effect measurement;
- the zero-settle/zero-dwell input profile used for that result is experimental and Chromium-validated only; cross-application input compatibility still needs explicit evidence;
- the minimal macOS HUD is now interactive: it uses accessory activation policy, remains sharing-none by default, exposes a Stop button, and raises the same abort epoch as double-Esc through a dedicated control pipe. Accessibility activation has been validated end-to-end; manual physical-click smoke testing remains a release checklist item;
- llama.cpp planning is now genuinely async and cancellable at the client boundary. Aborting the Tokio task drops the SSE connection; the supported bundled llama-server build released its single slot roughly 57 ms after cancellation during prefill in one live validation and roughly 12.6 ms after cancellation in a controlled release-binary run. This is evidence for the transport-cancellation design, but it is still a server-version-dependent local backend contract rather than a universal property of all model endpoints.

These results reinforce the central design: semantic/native targeting must be the first rung, lightweight native OCR/change validation the second for text controls, and a VLM/VLA only the fallback for pixels that lack semantic or text evidence. They also validate the continuous-observation thesis: when capture and input remain warm, controlled perception-to-effect latency can be tens of milliseconds rather than seconds even before using a proprietary realtime model stream.
