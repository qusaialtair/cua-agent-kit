# Cua Driver eval scorecard — 0.68.0

- Driver: `C:\Users\Work\Documents\antigravity\cua-work\cua\libs\cua-driver\rust\target\release\cua-driver.exe`
- Started: `2026-11-30T16:29:17.218293+00:00`
- Platform: `Windows-11-10.0.26200-SP0`
- MCP server: `cua-driver 0.68.0`
- Result: **1 pass / 0 fail / 0 unknown** out of 1 tasks
- Duration: 6.764 s

| Task | Status | Duration (s) | Error / evidence |
|---|---|---:|---|
| verify-state-window-bounds | pass | 6.293 | {"verify_state_status": "satisfied"} |

Safety notes: the harness used a private MCP stdio runtime, did not use desktop-scope input, did not request foreground delivery, and skipped tasks when a pre-existing user window or non-empty clipboard made ownership ambiguous.
