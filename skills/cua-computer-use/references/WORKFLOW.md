# Cua Driver workflow reference

Adapted with attribution from the MIT-licensed upstream Cua Driver skill in `trycua/cua`.

## Observe narrowly

`get_window_state` is the authoritative read. Always pass the exact `pid` and `window_id`. Start bounded:

```json
{"pid":1234,"window_id":5678,"query":"Save|Cancel","tree_format":"markdown","max_elements":250,"include_screenshot":false}
```

`query` is case-insensitive; `|` means OR. It is a projection of the same snapshot, not a guarantee that the whole window was searched. Rows `[N]` are addressed as `<snapshot_id>:<N>`. `tree_format:"markdown"` (the default) prints rows directly in `content[]` text for LLM MCP hosts; `tree_format:"elements"` places structured rows only in `structuredContent.elements` (useful for programmatic harnesses like `evals/run.py`, but omitted by `content[]`-only MCP hosts); `both` roughly doubles output.

Note that `detail:"skeleton"` and `drill` are Cua+ fork extensions — official `cua-driver` (`0.68.0`/`0.69.0`) rejects unknown keys with `additionalProperties: false`. Check the tool schema before using them.

To capture pixels after a tree-only read without invalidating existing `element_token`s, call `get_window_state` with `include_accessibility_tree:false` and `screenshot_out_file`.

Screenshot transport defaults to lossless PNG. On Cua+ fork builds, pass `format:"jpeg"` (optionally `quality:1..95`, default 85) when image bytes dominate latency or token/transport cost. Geometry, `capture_id`, and pixel coordinates are unchanged; check `screenshot_mime_type` rather than assuming PNG. Measured on a 1366px Explorer observation: JPEG was 50.7% of PNG bytes; local release-mode encode latency can be slightly higher, so use JPEG when transport/context size matters and PNG when lossless fidelity or minimal local encode cost matters.

Use `since` for incremental work: `latest` means only what changed since your previous read of that exact window/session; a revision number resumes from a known revision. Empty or degraded trees can be transient in a newly opened packaged app: retry once with the read's bounded `timeout_ms` (or a `wait_for`/`verify_state` predicate) before falling back. Do not insert arbitrary agent-side sleeps; let the driver bounded-wait internally.

## Act

Prefer UIA/actions through element tokens:

```json
{"pid":1234,"window_id":5678,"element_token":"s12345678:4"}
```

Use an action when the row exposes one (`select`, `expand`, `invoke`). `type_text` with an element token targets that editable control; `set_value` is useful for deterministic form or dialog fields. `press_key` is single-key input; `hotkey` is chord input and is platform/application dependent.

Do not repeat a click just because the result says `effect:"unverifiable"`. Read first; a repeat can toggle or double-fire.

## Batch known sequences

`run_steps` executes up to 64 steps against one window. Steps may use fresh tokens or scoped selectors (`role`, `name`, `nth`) and may include `wait_for` or `expect`. End with `observe` instead of making a separate read:

```json
{
  "pid":1234,
  "window_id":5678,
  "steps":[{"tool":"click","args":{"element_token":"s12345678:4"}}],
  "observe":{"include_screenshot":false,"tree_format":"markdown","max_elements":80}
}
```

Use `run_script` when a loop, branch, or repeat-until would otherwise cost many round trips. Keep `run_steps` as the default for a fixed sequence: it is simpler, deterministic, and exposes each step. In the Cua+ calculator conditional eval, one `run_script` episode collapsed two corrective `run_steps` round trips into one MCP call and used 45.7% of the direct wire bytes (3919 vs 8569 in that probe); treat this as evidence for conditional episodes, not as a reason to script fixed linear batches.

Cua+ batch/script reports classify nested operations coarsely as `observe` (read-only), `access` (UIA/DOM action), `input` (synthetic input), `clipboard`, `app` (system/window operation), or `batch`. Use these classes to judge risk and verification cost: pure `observe` episodes need no mutation postcondition; `input` and `clipboard` classes deserve the strongest fresh-state verification. A mixed episode keeps top-level `action_class:"batch"` and exposes the distinct classes in `action_classes`.

## Verify

Verification must be independent of the action's send result:

- document text: fresh Document value or `verify_state` element predicate;
- window geometry: `list_windows` bounds or `verify_state` window predicate;
- file save: the file exists and bytes/content match;
- browser form: fresh `semantic_v2` snapshot contains the result text;
- visual state: compare window screenshots or inspect a trusted UIA selected state.

`verify_state` takes one to eight predicates. Results are `satisfied`, `unsatisfied`, or `unknown`; `unknown` is not success. On Windows, document values may be `unknown` with `untrusted_source` even when direct UIA reads succeed.

## Coordinates

Use pixel coordinates only when no usable element token exists. Window-local coordinates are in the coordinate space of the returned screenshot, not necessarily physical screen pixels. Elements can carry both physical `frame` and screenshot-space `screenshot_frame`; use `screenshot_frame` when deriving x/y. Take a fresh screenshot after moving or resizing and before coordinate input.
