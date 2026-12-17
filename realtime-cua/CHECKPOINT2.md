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
- observation-driven client-side replanning when the basis frame changes;
- structured JSONL telemetry without raw frame persistence;
- experimental opt-in change-ROI vision encoding;
- a controlled randomized spontaneous-target benchmark harness, including a small-target fixture.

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

## Spontaneous-target update

The fixture now starts hidden, randomizes its position and generation, waits before appearing, and publishes the appearance timestamp in its title. The benchmark compares that timestamp with the executor's wall-clock dispatch timestamp. This is closer to the Skydive-style metric than the original static process-launch benchmark, although the current harness still starts one `rtd` process per iteration rather than keeping a long-lived agent idle for hours.

A semantic matcher bug was also fixed: the long Safari tab title merely containing `TARGET` was previously accepted as the target element. The matcher now rejects long metadata-like labels when a short control label is requested.

### Large spontaneous target, Safari

These runs used the first version of the spontaneous fixture, with a 450–899 ms appearance delay:

| mode | verified | true appearance-to-click mean | pipeline mean | notes |
|---|---:|---:|---:|---|
| accessibility-only | **8/8** | **199.6 ms** | **56.0 ms** | p50 174 ms; min 84 ms |
| auto semantic-first hybrid | **5/5** | **215.0 ms** | **73.6 ms** | semantic lane wins when exposed |
| Deixis full-frame 512 | **5/5** | **1428.4 ms** | **1179.0 ms** | planner mean 1097 ms; dispatch mean 65 ms |

Raw artifacts:

- `bench/results/spontaneous-large-accessibility.json`
- `bench/results/spontaneous-large-auto-hybrid.json`
- `bench/results/spontaneous-large-deixis-512.json`

### Small spontaneous target, Chrome

The small fixture button is about **48×28 logical px**. These runs use the current longer 850–1399 ms appearance delay so capture normally has a hidden baseline before the target appears.

| mode | verified | true appearance-to-click mean | normalized coordinate error | interpretation |
|---|---:|---:|---:|---|
| accessibility-only | **5/5** | **93.6 ms** | n/a | strong semantic-first result |
| Deixis full-frame 512 | **4/5** | **1785.6 ms** | mean **0.016**, max **0.044** | real grounding, but slow and still not exact enough |
| Deixis change-ROI 512 | **5/5** | **1905.4 ms** | mean **0.003**, max **0.004** | accurate crop localization, but no latency win at 512 tokens |
| Deixis change-ROI 192–256 | **5/5** | **1160.6 ms** | mean **0.004**, max **0.006** | experimental; see circularity caveat below |

Raw artifacts:

- `bench/results/spontaneous-small-accessibility.json`
- `bench/results/spontaneous-small-deixis-full-512.json`
- `bench/results/spontaneous-small-deixis-roi-512.json`
- `bench/results/spontaneous-small-deixis-roi-192-256-experimental.json`

**Important ROI caveat:** in the 192–256-token run the raw planner emitted exactly `{"x":500,"y":500}` on every sample. Because the experimental crop is constructed around the changed region, a center-biased click often lands on the target even if the model contributes little or no independent localization. Therefore the low-token ROI result is evidence that change detection plus crop geometry can localize an appearing target; it is **not** evidence that Deixis is accurately grounding at 192–256 tokens. A valid ROI evaluation needs asymmetric crops and simultaneous distractor changes.

The ROI path now has a conservative anchor-consistency gate: if the model's crop-relative click is far from the changed-region anchor, the action is rejected and the next turn falls back to full-frame grounding. In a post-gate smoke run this correctly prevented browser-chrome change crops from dispatching top-left clicks. It also showed the remaining cost of that conservative design: the full-frame fallback sometimes missed the small target, so a rejected bad ROI can become a task failure rather than a successful recovery. Change-density telemetry was added, but density alone did not distinguish solid browser-chrome repaints from the solid red fixture button; it must not be treated as a semantic target classifier.

## Telemetry and cancellation update

`rtd run` can now write structured JSONL telemetry through `--telemetry-jsonl`. Events include target selection, first captured frame, ROI selection, planner steps, executions, stale-observation cancellation, post-action completion, and terminal state. Telemetry deliberately contains timings/metadata only, not screenshots or raw frame bytes.

The vision planner now receives the observation ring and cancels the client-side request when the basis frame changes. This prevents obviously stale coordinate clicks from being dispatched, but it is **not** sufficient as a latency optimization: the local llama.cpp server can continue occupying its single inference slot after the client aborts. Server-side cancellation, multiple slots, or avoiding unnecessary hidden-frame inference remains an open performance blocker.

## Input and dispatch findings

- Direct PID-routed background click delivery originally cost about **140 ms**, mostly because of a 100 ms hard-coded click dwell.
- Reducing that dwell to **20 ms** reduced benchmark dispatch to about **55–65 ms** while preserving verified clicks on the Safari fixture.
- A serious coordinate bug was found in the PID-routed background lane: `CGEventSetWindowLocation` expects a **window-relative** point, not a screen-global point. Passing screen coordinates introduced an error proportional to the window origin. The large Safari target often tolerated the roughly 38 px vertical offset; the small Chrome target did not. Comparing the MIT-licensed Computah macOS input implementation exposed the correct coordinate convention. After the fix, an exact AX-centered background click on the small Chrome target verified reliably in the controlled probe.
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

1. **Semantic-first is the main latency win.** When the target is exposed through accessibility, even the small spontaneous target is clicked in roughly **94 ms** mean true appearance-to-click time. This is the clearest evidence for the Cua+ ladder: native semantics before pixels.
2. **Small VLMs are not magic.** Deixis-0.8B is useful as a fallback, but low image-token budgets silently destroy independent grounding quality. Speed without verified accuracy is meaningless.
3. **Diff/ROI localization is promising but easy to overclaim.** Centered crops can make a center-biased model look accurate. Future ROI benchmarks need asymmetric crop placement, distractor motion, and a crop-anchor consistency gate.
4. **Client-side cancellation is not server-side cancellation.** Aborting a stale HTTP request does not reliably free llama.cpp's single slot, so stale hidden-frame or wrong-ROI inference can serialize in front of the correct request.
5. **The driver’s default reliability/visibility behavior can dominate latency.** The agent cursor animation was a larger cost than AX target resolution. Realtime mode needs a dedicated session/motion profile.
6. **Input choreography needs empirical per-surface validation.** The window-relative background-input bug shows that large-target success can hide small-coordinate errors. Small-target probes must be part of input-lane acceptance.
7. **Native OCR is a promising missing middle lane.** Both Computah and OpenSkydive use OS-native OCR. OCR-validated change regions could handle appearing text/buttons without paying a VLM round trip, especially when the accessibility tree is thin.

## Remaining Checkpoint 2 / pre-Checkpoint 3 gaps

- No true continuous multimodal model stream yet; the planner still receives one frame per planning turn.
- The spontaneous benchmark is still process-per-iteration rather than a persistent long-lived agent session.
- ROI grounding is experimental and opt-in; it needs asymmetric crops, distractors, crop-anchor validation, and server-stale-request mitigation before becoming a default.
- No native OCR lane yet.
- No HUD stop button yet.
- No voice, VAD, push-to-talk, or intent debounce.
- No Guide-mode click-through annotation overlay.
- No tier-2 reasoning safety monitor or confirmation countdown.
- No mid-flight typed/voice steering.
- No configurable cursor-speed CLI yet; fast cursor motion is currently hard-coded for the realtime driver session.
- No multi-step planner model capable of reliable `done`/type/scroll reasoning; Deixis is a grounder, not a full task planner.
- No 100-trial acceptance run yet.
- No Windows implementation yet.

## Recommended next implementation order

1. Harden ROI evaluation: asymmetric crop placement, simultaneous distractors, crop-anchor consistency, and no center-biased success credit.
2. Add a native OCR/change lane so appearing text controls can be validated without a VLM round trip.
3. Solve llama.cpp stale-request serialization through real server cancellation, a second slot, or avoidance of low-value hidden-frame inference.
4. Add a real planner/grounder separation: a small decision planner for action type and completion, with Deixis only for click coordinates.
5. Convert the benchmark to a persistent long-lived agent/session harness rather than one process per iteration.
6. Add configurable cursor speed and input dwell profiles.
7. Add HUD stop and richer HUD state.
8. Then proceed to voice/VAD, Guide overlay, tier-2 safety, and steering.
