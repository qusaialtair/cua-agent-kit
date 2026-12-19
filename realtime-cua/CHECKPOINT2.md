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
- a native on-device OCR/change-validation lane for appearing text controls;
- structured OCR fast-path telemetry;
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

The centering circularity is now reduced rather than merely documented. ROI padding is deliberately asymmetric (alternating 25/75 context splits on x/y), and the crop-anchor consistency threshold was tightened to 0.22 crop-normalized units. In a controlled hidden-small-target smoke run, Deixis received a 176×144 asymmetric crop and emitted crop-relative `(614,384)` rather than center `(500,500)`; after crop remapping the click verified (`rt-cua-clicked`). This is evidence of non-center independent localization on one controlled sample, not yet a statistical accuracy claim. The same small-target experiment also showed why the ROI lane matters: a full-frame Deixis attempt once emitted a top-left point consistent with the red browser close control rather than the target and did not verify. The accurate fallback therefore remains **change-ROI Deixis at 512+ image tokens**, with full-frame small-target grounding treated as unreliable.

### Native OCR/change-validation lane, Chrome

The missing middle lane is now implemented. `rt-capture` can run Apple Vision OCR directly on the memory-only BGRA frame: no screenshot file, no subprocess, and no network service. In `--vision-roi` mode the agent first performs a cheap OCR warm/scan, waits briefly for a significant visual-change event instead of sending the hidden baseline to the VLM, OCRs the changed crop first, and only falls back to full-frame OCR or the VLM when needed. The matcher requires a unique exact normalized text match, with a deliberately small one-edit tolerance for OCR truncation. That tolerance was necessary because Vision often read the small fixture's `TARGET` label as `TARGE` while still assigning confidence 1.0.

Initial reliable-profile release run (5 samples + 1 warmup) reached **5/5 verified** with mean **178.8 ms**, p50 **142 ms**, pipeline mean **73.2 ms**, and dispatch mean **58.4 ms**. After ROI upscaling plus the experimental zero-settle/zero-dwell `turbo` input profile, the latest release-binary small spontaneous-target run improved substantially (10 samples + 1 warmup, direct-background input):

- verified clicks: **10/10**
- true appearance-to-click mean: **99.9 ms**
- p50: **77.5 ms**
- min: **56 ms**
- pipeline mean: **14.2 ms**
- dispatch mean: **14.2 ms**
- warm ROI OCR cost: usually **7–11 ms**

Raw artifacts:

- `bench/results/spontaneous-small-native-ocr-roi.json`
- `bench/results/spontaneous-small-native-ocr-turbo.json`

Important interpretation caveats:

- The mean is inflated by the process-per-iteration harness. In rows where the target appeared before or almost before the first capture frame, part of the measured time is process/capture startup rather than continuous-agent reaction. In the latest run most cleanly capturing rows were **56–118 ms** appearance-to-click, with one **277 ms** startup/event-validation outlier.
- OCR is a lane for **appearing text controls**, not proof that an arbitrary pixel region is a button. The ROI path validates that the OCR box is inside the raw visual-change region; the static full-frame fallback requires unique exact text but cannot independently prove role. Treat that fallback as experimental until it is correlated with accessibility geometry or another control detector.
- The OCR lane does not solve icon-only or non-text targets. Those still need Deixis/VLM grounding or a visual control detector.
- First-ever Vision initialization can be expensive on a cold machine/process, but the spontaneous agent warms it on the hidden baseline before the target appears. Warm crop OCR in the benchmark is often only **7–11 ms** after the 2× memory-only crop upscale.
- The 2× upscale is important for small text: without it, some correct change crops produced zero fast-OCR boxes and fell into the 350 ms VLM fallback tail. In the latest controlled run, every measured sample stayed on the OCR lane.
- `turbo` intentionally uses zero pointer-settle and zero click-dwell. It was **10/10 verified** on this controlled Chromium fixture, but that is not cross-application proof. It remains an explicit opt-in profile; `reliable` remains the default.

### Persistent-agent OCR reaction benchmark

The process-per-iteration limitation is now addressed by `fixtures/click-target-cycle.html`, `rtd ocr-react-probe`, and `bench/persistent_react_benchmark.py`. The cycling fixture repeatedly hides and re-shows the small target at randomized positions. The probe keeps one Rust process, one capture stream, one Vision runtime, and one input lane alive across all samples; the first clicked appearance is used as warmup and excluded from measured statistics.

Latest controlled release run, 20 measured samples + 1 warmup, 60 fps capture, `turbo` direct-background input:

- verified clicks: **20/20**
- true DOM shown-to-click-effect mean: **48.7 ms**
- p50: **50.0 ms**
- min/max: **29–64 ms**
- first-memory-frame-to-dispatch mean: **17.0 ms**
- first-memory-frame-to-dispatch p50: **13.9 ms**
- warm input-dispatch mean: **0.16 ms** (p50 **0.054 ms**)

Raw artifact: `bench/results/persistent-ocr-react.json`.

Metric definitions matter:

- **Shown-to-effect** is the honest headline: the fixture records `Date.now()` when the target is shown and again when its click handler runs. It includes browser compositing/display, ScreenCaptureKit delivery, OCR detection, OS input delivery, and application event handling.
- **First-memory-frame-to-dispatch** starts when the changed frame has been copied into the agent's memory and ends when the input posting call returns. It is useful for pipeline attribution but excludes display/capture latency and asynchronous OS input delivery.
- The sub-millisecond warm dispatch number therefore does **not** mean the application observes a click in sub-millisecond time. It means the PID-routed event-posting calls themselves become very cheap after first-use initialization. The end-to-end effect remains the roughly **50 ms** number above.
- This is a controlled Chromium text-target result using the experimental zero-dwell `turbo` profile. It is not yet a cross-application input-compatibility claim.

## Telemetry and cancellation update

`rtd run` can now write structured JSONL telemetry through `--telemetry-jsonl`. Events include target selection, first captured frame, ROI selection, planner steps, executions, stale-observation cancellation, post-action completion, and terminal state. Telemetry deliberately contains timings/metadata only, not screenshots or raw frame bytes.

The vision planner receives the observation ring and cancels the request when the basis frame changes. The llama.cpp backend is now a genuine async streaming client rather than a blocking `ureq` call hidden inside `spawn_blocking`: aborting the planner future drops the HTTP/SSE connection immediately, and `rtd` awaits that task-cancellation boundary before replanning. A hermetic `rt-model` test (`aborted_llama_stream_closes_the_http_connection`) verifies connection closure at the client boundary. Live validation against the bundled llama-server (`version 1.1.1-dev`, build 13085) showed server-side cancellation during prompt/prefill processing: the server logged `cancel task` and released its single slot roughly **57 ms** later. A separate release-binary controlled-target run canceled an in-flight Deixis request and released the slot about **12.6 ms** after the cancellation log. A normal non-cancelled Deixis streaming turn also completed through the new parser (`server total` about **1049.5 ms**, 17 eval tokens), so the async conversion did not break the vision fallback. Session teardown now also aborts trailing streamed final bodies instead of detaching their tasks when the 500 ms metric-collection deadline expires.

Important caveats remain. Cancellation is not time travel: prompt/decoding work already performed is still paid, and connection-close cancellation is a server-version-dependent behavior rather than a universal guarantee for every llama.cpp build. The supported realtime path therefore remains the controlled local llama-server configuration used here. The Ollama backend is still blocking-thread based and does not make the same cancellation claim. The ROI-mode event gate also remains important because it avoids sending hidden baseline frames to the VLM in the first place. A controlled two-slot experiment showed poor scaling on the 8 GB M2 (roughly 45–49 ms/token versus about 12 ms/token uncontended), so parallelism is not a substitute for avoiding stale inference.

## Input and dispatch findings

- Direct PID-routed background click delivery originally cost about **140 ms**, mostly because of a 100 ms hard-coded click dwell.
- Reducing that dwell to **20 ms** reduced benchmark dispatch to about **55–65 ms** while preserving verified clicks on the Safari fixture.
- A serious coordinate bug was found in the PID-routed background lane: `CGEventSetWindowLocation` expects a **window-relative** point, not a screen-global point. Passing screen coordinates introduced an error proportional to the window origin. The large Safari target often tolerated the roughly 38 px vertical offset; the small Chrome target did not. Comparing the MIT-licensed Computah macOS input implementation exposed the correct coordinate convention. After the fix, an exact AX-centered background click on the small Chrome target verified reliably in the controlled probe.
- This is not yet a cross-app compatibility guarantee. It needs testing against native AppKit, Chromium/Electron, canvas, and applications with press-and-hold behavior.
- Direct foreground dispatch measured about **65–115 ms** warm, but it moves the real cursor and pays occlusion/foreground checks.
- Driver accessibility press is precise and semantically validated, but only fast after configuring the dedicated realtime cursor motion session.
- Input timing is now configurable: `reliable` preserves the compatibility-oriented priming sequence, `fast` uses a reference-style shorter move/down/up sequence, `turbo` is an experimental zero-settle/zero-dwell lane, and `traceable` slows choreography for debugging. `--input-settle-ms`, `--input-dwell-ms`, `--cursor-glide-ms`, and `--cursor-dwell-ms` provide explicit overrides.

## Safety and control validation

Validated on this build:

- `rtd input-monitor-probe` observes untagged HID-level key input.
- Two Escape key events within one second increment the abort epoch.
- When sent while a vision planner request was active, the run stopped before dispatch with `stopped before dispatch: double-Esc abort`; the fixture title remained unclicked.
- Accessibility-mode repeated identical `ElementPress` actions are blocked before dispatch instead of double-firing.
- After the completion logic was added, a single-click accessibility task stops after the successful first press rather than planning a second click.
- A coordinate-click task stops after a post-action visual change is observed.
- Tier-1 confirmation flags now enter a tier-2 visible HUD pause instead of terminating immediately. The floating panel exposes **Allow** and **Stop** controls; stale Allow clicks are drained before a new prompt so one confirmation cannot authorize a later action. The countdown is configurable with `--confirmation-timeout-ms` (default 8000 ms).
- Controlled positive validation used the text fixture with `password` as sensitive typed text. Activating the HUD **Allow** button through System Events caused the run to re-verify unchanged target state, type the text through the direct background lane, verify the accessibility value, submit the form, and finish at `rt-cua-text-submitted-password`.
- Controlled timeout validation with no approval produced `tier-2 confirmation rejected: confirmation countdown expired; action not dispatched`; the fixture remained at `rt-cua-text-target`.
- Controlled stop validation with the HUD **Stop** button produced `tier-2 confirmation interrupted by stop/abort; action not dispatched`.
- Controlled re-verification validation reloaded the fixture during the confirmation pause before activating Allow. The post-confirmation executor check returned `Stale — target state changed during the confirmation pause`, prevented that dispatch, and replanned instead of typing into the changed UI.
- `cargo test --workspace` passes.

Caveats: the double-Esc validation used untagged HID-injected events rather than a human physically pressing the keyboard. It validates the monitor/executor path, but a manual hardware-keyboard confirmation should still be performed. The confirmation buttons were likewise activated through System Events/accessibility rather than physical mouse hardware. The tier-2 implementation is currently deterministic escalation-to-human with post-pause re-verification; it is not yet the planned independent reasoning-model safety monitor.

## HUD stop/control update

The macOS HUD is now a real accessory-mode floating panel rather than a prohibited activation-policy process, so its window can actually receive user interaction while remaining outside the Dock/menu bar. It remains `NSWindowSharingNone` by default: the user can see it, but it is excluded from ordinary window capture and therefore does not become observation input. `RT_HUD_CAPTURE_VISIBLE=1` is an explicit local diagnostic override used only for layout validation.

The panel now has visible **Allow** and **Stop** buttons. Both write one-word control messages over the helper's stdout pipe; `rtd` reads them on a dedicated thread. **Stop** raises the same hard-abort epoch as double-Esc without treating it as general physical input. **Allow** is ignored outside an active safety prompt and is drained if stale, so it cannot accidentally authorize a later action. A live controlled run validated Stop through an accessibility `AXPress` while a planner action was pending: the run terminated with `stopped before dispatch: HUD stop` and no click was dispatched. HUD status now includes phase/step state, confirmation countdown text, and post-dispatch status/latency rather than only a static starting message.

Caveat: the Stop and Allow controls were validated through accessibility activation, not physical mouse clicks. The accessibility hierarchy exposes both buttons at the expected panel location and activation reaches the control paths; human hardware clicks should still be manually smoke-tested.

## Experimental typed-steering plumbing

The HUD now contains a bottom steering text field. Submitting non-empty text emits a `steer <text>` control line over the helper stdout pipe; the field also emits editing begin/end notifications. `rtd` reads those events, treats steering as a replacement instruction, invalidates the prior explicit-plan runtime and perception digests, records the steering event in telemetry/action history, and races steering against in-flight planner inference so a stale llama request can be connection-cancelled. HUD editing is deliberately excluded from the physical-input takeover detector, and the editing suppression state is reset if the HUD control stream closes.

This is plumbing, not completed steering semantics. It has passed `cargo check -p rtd -p rt-hud`, but it has **not** yet passed end-to-end controlled validation. In particular, the implementation still needs proof for steering before dispatch, steering during explicit-plan execution/type verification, steering during a tier-2 confirmation countdown, and the exact focus/editing race with physical-input monitoring. Do not treat this as a validated Skydive-parity steering feature yet.

## Architectural conclusions

1. **Semantic-first is the main latency win.** When the target is exposed through accessibility, even the small spontaneous target is clicked in roughly **94 ms** mean true appearance-to-click time. This is the clearest evidence for the Cua+ ladder: native semantics before pixels.
2. **Small VLMs are not magic.** Deixis-0.8B is useful as a fallback, but low image-token budgets silently destroy independent grounding quality. Speed without verified accuracy is meaningless.
3. **Diff/ROI localization is promising but easy to overclaim.** Centered crops can make a center-biased model look accurate. Crops are now asymmetric and anchor-gated, and one controlled sample showed non-center Deixis localization, but distractor motion and a statistical benchmark are still required before this becomes a default lane.
4. **Cancellation now reaches the supported llama.cpp server.** The async llama client drops stale SSE connections, and the current bundled server releases its slot promptly even during prefill. This removes the earlier hidden-frame serialization failure mode for the supported server configuration, although it remains version-dependent and does not refund work already performed.
5. **The driver’s default reliability/visibility behavior can dominate latency.** The agent cursor animation was a larger cost than AX target resolution. Realtime mode needs a dedicated session/motion profile.
6. **Input choreography needs empirical per-surface validation.** The window-relative background-input bug shows that large-target success can hide small-coordinate errors. Small-target probes must be part of input-lane acceptance.
7. **Native OCR is now the third rung of the perception ladder.** Accessibility remains important when available; on-device OCR plus change validation is the fast middle lane for appearing text controls; Deixis/VLM grounding is the expensive fallback for non-text visual targets. In the persistent controlled harness, the OCR lane achieved **20/20 verified clicks** with roughly **50 ms median true shown-to-effect latency**, while VLM spontaneous-target paths remain about **1.4–1.9 s**. OCR is no longer inference-bound; end-to-end latency is dominated by browser/display/capture delivery and small OCR detection cost.

## Remaining Checkpoint 2 / pre-Checkpoint 3 gaps

- No true continuous multimodal model stream yet; the planner still receives one frame per planning turn.
- ROI grounding is experimental and opt-in; asymmetric crops and anchor validation now exist, but distractors, statistical accuracy, and remaining server-stale-request mitigation are still needed before becoming a default.
- No voice, VAD, push-to-talk, or intent debounce.
- No Guide-mode click-through annotation overlay.
- No independent tier-2 reasoning safety monitor; deterministic human confirmation with countdown/re-verification now exists.
- No validated mid-flight typed/voice steering yet; experimental typed-steering plumbing exists, but controlled end-to-end proof is still missing.
- No multi-step planner model capable of reliable `done`/type/scroll reasoning; Deixis is a grounder, not a full task planner.
- No 100-trial acceptance run yet.
- No Windows implementation yet.

## Recommended next implementation order

1. Harden OCR/ROI evaluation: simultaneous distractors, OCR-role correlation, stale-frame adversarial cases, statistical asymmetric-crop accuracy, and no center-biased success credit.
2. Validate `turbo`/`fast` input profiles across native AppKit, Chromium/Electron, canvas, and press-and-hold surfaces before changing the default away from `reliable`.
3. Add a real planner/grounder separation: a small decision planner for action type and completion, with Deixis only for click coordinates.
4. Finish and validate typed mid-flight steering, then proceed to voice/VAD, Guide overlay, and the optional independent reasoning safety monitor.
