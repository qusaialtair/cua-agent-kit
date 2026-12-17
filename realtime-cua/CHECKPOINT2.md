# Checkpoint 2 review — realtime CUA vertical slice

Date: 2026-12-17
Platform under test: macOS on Apple M2, 8 GB RAM, Safari window `1690`, local `cua-driver-local`.

## Status

Checkpoint 2 is **implemented enough for review**, but it is not full Skydive parity and it is not yet a production-ready computer-use agent.

The current vertical slice has:

- continuous memory-only window capture;
- a minimal macOS HUD process;
- exact-window target selection;
- an accessibility/semantic fast path;
- a Deixis-0.8B vision fallback through local llama.cpp;
- streaming action assembly for click coordinates;
- tier-1 deterministic safety checks, including semantic element labels;
- stale-generation/frame-region protection for coordinate clicks;
- direct foreground/background input lanes plus driver accessibility press;
- physical-input monitoring and double-Esc abort;
- repeated-identical-action double-fire protection;
- single-click post-action completion detection;
- a controlled randomized-target benchmark harness.

Major features still missing are listed at the end.

## Important measurement correction

The first static-fixture accessibility numbers (~35–80 ms) were directionally promising but partly invalid as a controlled measurement: the fixture title did not change across reloads, so the harness could continue before Safari had actually finished reloading. After randomizing target position and adding a generation-bearing title, the reset is synchronized. The fast path is still real, but only after accounting for the driver's cursor-animation cost.

A second hidden bottleneck was found in Cua Driver: element clicks animate the session agent cursor before dispatch. With the default motion settings this cost roughly **260–275 ms** per element click on the fixture. Configuring the dedicated realtime cursor session to fixed 10 ms glides reduced the semantic dispatch cost back to roughly tens of milliseconds.

## Controlled benchmark results

The fixture button is large (about 275×169 logical px) and randomly repositioned on every reload. These are warm-path measurements after warmup. They measure encode + planner/semantic resolution + dispatch after process launch; they do **not** yet measure a target spontaneously appearing while an already-running agent is idle.

### Accessibility/semantic fast path

Latest release-binary run, 5 samples + 1 warmup:

- verified clicks: **5/5**
- perceive-to-click mean: **70.1 ms**
- p50: **67.3 ms**
- p95: **91.9 ms**
- planner/semantic resolution mean: **25.2 ms**
- dispatch mean: **44.8 ms**
- encode: **0 ms** because no JPEG/VLM frame is needed

A prior 10-sample run before the final timing-instrumentation cleanup showed the same range: mean **69.9 ms**, p50 **68.6 ms**, verified **10/10**.

### Deixis vision fallback, accurate 512-token configuration

Configuration: Deixis-0.8B Q4_K_M text model, F16 mmproj, image tokens fixed at 512, direct-background click delivery.

Latest run, 5 samples + 1 warmup:

- verified clicks: **5/5**
- perceive-to-click mean: **1156.2 ms**
- p50: **1154.4 ms**
- planner mean: **1081.1 ms**
- JPEG encode mean: **15.6 ms**
- dispatch mean: **59.6 ms**
- normalized coordinate error on the large target: mean about **0.035**, max **0.071**

### Deixis low-resolution token configurations

At 128–256 image tokens, latency was better but accuracy was not acceptable:

- latest 5-sample run: **2/5 verified**, mean **787.5 ms**
- prior 10-sample run: **8/10 verified** only because the target is very large
- outputs often collapsed toward `x=500` even when the target was far left or right

At 256–384 tokens: **7/10 verified**, mean **1097 ms**, so it was both slower and still unreliable.

Single-image probe on a far-right target:

- 320/384/448 tokens: incorrect `x=500`-style center-biased output
- 512 tokens: correct output near the target (`{"x":674,"y":769}`)
- 1024 tokens: also correct (`{"x":664,"y":770}`) but cost roughly 2–3 s

Conclusion: **512 image tokens is currently the minimum trustworthy Deixis configuration on this setup**. Lower budgets can be used only as an experimental speed mode, never as the default.

### qwen3-vl comparison

qwen3-vl:2b remained slower and did not provide better practical accuracy on this fixture. In a small low-resolution randomized run it was 4/5 verified, with normalized coordinate errors up to about 0.094; prior non-contended latency measurements put its end-to-end click path around **1.7–2.0 s**. Deixis at 512 tokens is therefore the better local vision fallback despite its own limitations.

## Input and dispatch findings

- Direct PID-routed background click delivery originally cost about **140 ms**, mostly because of a 100 ms hard-coded click dwell.
- Reducing that dwell to **20 ms** reduced benchmark dispatch to about **55–65 ms** while preserving verified clicks on the Safari fixture.
- This is not yet a cross-app compatibility guarantee. It needs testing against native AppKit, Chromium/Electron, canvas, and applications with press-and-hold behavior.
- Direct foreground dispatch measured about **65–115 ms** warm, but it moves the real cursor and pays occlusion/foreground checks.
- Driver accessibility press is precise and semantically validated, but only fast after configuring the dedicated realtime cursor motion session.

## Safety and control validation

Validated on this build:

- `rtd input-monitor-probe` observes untagged HID-level key input.
- Two Escape key events within one second increment the abort epoch.
- When sent while a vision planner request was active, the run stopped before dispatch with `stopped before dispatch: double-Esc abort`; the fixture title remained unclicked.
- Accessibility-mode repeated identical `ElementPress` actions are blocked before dispatch instead of double-firing.
- After the completion logic was added, a single-click accessibility task stops after the successful first press rather than planning a second click.
- A coordinate-click task stops after a post-action visual change is observed.
- `cargo test --workspace` passes.

Caveat: the double-Esc validation used untagged HID-injected events rather than a human physically pressing the keyboard. It validates the monitor/executor path, but a manual hardware-keyboard confirmation should still be performed.

## Architectural conclusions

1. **Semantic-first is the main latency win.** When the target is exposed through accessibility, the system avoids JPEG encoding, vision prefill, and vision decode entirely.
2. **Small VLMs are not magic.** Deixis-0.8B is useful as a fallback, but low image-token budgets silently destroy grounding quality. Speed without verified accuracy is meaningless.
3. **The driver’s default reliability/visibility behavior can dominate latency.** The agent cursor animation was a larger cost than AX target resolution. Realtime mode needs a dedicated session/motion profile.
4. **Input choreography needs empirical per-surface validation.** The 20 ms synthetic-click dwell is promising but must not be generalized yet.
5. **The next vision optimization should be ROI/crop-based, not blind token starvation.** Cropping browser chrome and inactive regions, or using change-driven regions of interest, should preserve resolution while reducing prefill cost.

## Remaining Checkpoint 2 / pre-Checkpoint 3 gaps

- No true continuous multimodal model stream yet; the planner still receives one frame per planning turn.
- No spontaneous-target benchmark yet; the current metric starts after reset/process launch rather than timing target appearance while the agent is already running.
- No HUD stop button yet.
- No structured runtime JSONL telemetry yet; benchmark output is structured, but live session telemetry is still terminal text.
- No voice, VAD, push-to-talk, or intent debounce.
- No Guide-mode click-through annotation overlay.
- No tier-2 reasoning safety monitor or confirmation countdown.
- No mid-flight typed/voice steering.
- No configurable cursor-speed CLI yet; fast cursor motion is currently hard-coded for the realtime driver session.
- No multi-step planner model capable of reliable `done`/type/scroll reasoning; Deixis is a grounder, not a full task planner.
- No small-target accuracy benchmark yet; the current fixture button is deliberately large.
- No 100-trial acceptance run yet.
- No Windows implementation yet.

## Recommended next implementation order

1. Add a true spontaneous-target benchmark with monotonic target-appearance and click-receipt timestamps.
2. Implement structured JSONL telemetry without raw frame/audio persistence.
3. Add a small-target fixture and report coordinate error separately from click success.
4. Implement ROI/change-driven visual grounding before further model swaps.
5. Add a real planner/grounder separation: a small decision planner for action type and completion, with Deixis only for click coordinates.
6. Add configurable cursor speed and input dwell profiles.
7. Add HUD stop and richer HUD state.
8. Then proceed to voice/VAD, Guide overlay, tier-2 safety, and steering.
