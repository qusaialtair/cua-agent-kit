# Cua Driver eval scorecard — 0.68.0

- Driver: `C:\Users\Work\Documents\antigravity\cua-work\cua\libs\cua-driver\rust\target\release\cua-driver.exe`
- Started: `2026-11-30T16:29:56.576510+00:00`
- Platform: `Windows-11-10.0.26200-SP0`
- MCP server: `cua-driver 0.68.0`
- Result: **15 pass / 0 fail / 2 unknown** out of 17 tasks
- Duration: 159.447 s

| Task | Status | Duration (s) | Error / evidence |
|---|---|---:|---|
| notepad-type-text-value | pass | 12.814 | {"effect": "confirmed", "independent_check": "get_window_state Document value exact match", "route": "accessibility"} |
| notepad-save-as-file | pass | 16.747 | {"bytes": 38, "independent_check": "file existed on disk with exact content"} |
| calculator-multiply-12x34 | pass | 10.733 | {"display": "Display is 408", "independent_check": "fresh UIA display row"} |
| calculator-run-steps-batch | pass | 8.451 | {"executed": 4, "independent_check": "run_steps observe output"} |
| calculator-run-script-conditional | pass | 13.538 | {"direct_elapsed_s": 3.671, "direct_mcp_calls": 2, "direct_wire": {"request_bytes": 1225, "response_bytes": 7380, "response_messages": 2, "total_bytes": 8605}, "display": "Display is 56", "independent_check": "fresh UIA display row plus exact MCP wire byte comparison", "script_action_class": "batch", "script_action_classes": ["observe", "access"], "script_driver_calls": 13, "script_elapsed_s": 3.606, "script_mcp_calls": 1, "script_wire": {"request_bytes": 960, "response_bytes": 2974, "response_messages": 1, "total_bytes": 3934}, "wire_byte_ratio": 0.457} |
| explorer-open-temp-folder | pass | 3.305 | {"independent_check": "UIA Items View contained both file rows"} |
| window-move-resize | pass | 6.954 | {"bounds": {"height": 760, "width": 520, "x": 180, "y": 140}, "independent_check": "list_windows exact window bounds"} |
| clipboard-round-trip | unknown | 0.004 | clipboard is not empty; refusing to overwrite user clipboard content on an active machine |
| notepad-hotkey-ctrl-n | pass | 15.411 | {"foreground_escalation": true, "tab_count_after": 3, "tab_count_before": 2} |
| notepad-press-key-enter | pass | 13.824 | {"independent_check": "document value gained a line break after the marker"} |
| notepad-scroll-long-document | pass | 15.474 | {"changed_fraction": 0.039139, "height": 640, "independent_check": "window PNG changed after scroll", "mean_abs_delta": 2.9441, "sampled_pixels": 170496, "width": 1200} |
| paint-pixel-click-tool | pass | 5.679 | {"independent_check": "fresh UIA selected state after x/y click", "route": "accessibility", "tool": "Pencil", "x": 285.0, "y": 102.0} |
| settings-navigation-read | unknown | 0.019 | settings already has a window; refusing to drive a pre-existing window |
| browser-form-submit | pass | 6.700 | {"independent_check": "fresh semantic_v2 snapshot contained exact result text"} |
| multi-window-list | pass | 9.632 | {"calculator": true, "independent_check": "list_windows exact ids for both owning pids", "paint": true} |
| verify-state-window-bounds | pass | 6.520 | {"verify_state_status": "satisfied"} |
| verify-state-document-value | pass | 13.091 | {"verify_state_status": "satisfied"} |

Safety notes: the harness used a private MCP stdio runtime, did not use desktop-scope input, did not request foreground delivery, and skipped tasks when a pre-existing user window or non-empty clipboard made ownership ambiguous.
