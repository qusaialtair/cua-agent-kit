# Cua Driver eval scorecard — 0.68.0

- Driver: `C:\Users\Work\Documents\antigravity\cua-work\cua\libs\cua-driver\rust\target\release\cua-driver.exe`
- Started: `2026-11-30T16:21:44.912069+00:00`
- Platform: `Windows-11-10.0.26200-SP0`
- MCP server: `cua-driver 0.68.0`
- Result: **1 pass / 0 fail / 0 unknown** out of 1 tasks
- Duration: 13.761 s

| Task | Status | Duration (s) | Error / evidence |
|---|---|---:|---|
| calculator-run-script-conditional | pass | 13.280 | {"direct_elapsed_s": 3.637, "direct_mcp_calls": 2, "direct_wire": {"request_bytes": 1223, "response_bytes": 7378, "response_messages": 2, "total_bytes": 8601}, "display": "Display is 56", "independent_check": "fresh UIA display row plus exact MCP wire byte comparison", "script_action_class": "batch", "script_action_classes": ["observe", "access"], "script_driver_calls": 13, "script_elapsed_s": 3.173, "script_mcp_calls": 1, "script_wire": {"request_bytes": 959, "response_bytes": 2971, "response_messages": 1, "total_bytes": 3930}, "wire_byte_ratio": 0.457} |

Safety notes: the harness used a private MCP stdio runtime, did not use desktop-scope input, did not request foreground delivery, and skipped tasks when a pre-existing user window or non-empty clipboard made ownership ambiguous.
