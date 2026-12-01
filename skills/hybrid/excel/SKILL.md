---
name: hybrid-excel
description: Use when operating Microsoft Excel through both cua-driver computer use and the native Excel COM object model. Covers attach-first workbook automation, formula/value/display verification, visible-sheet cross-checks, dialogs, the Excel set_value trap, and safe save/export behavior.
metadata:
  app_id: excel
  native_channel_type: com-api
  validation: live-validated-windows-xlsx-scratch
  platforms: windows-validated-macos-unvalidated
---

# Hybrid Excel

Excel is the low-risk validation example for COM-based hybrid automation: the object model is mature and semantically authoritative, while cua-driver proves what the user-visible window actually shows and handles UI surfaces COM cannot safely dismiss.

**Live validation changed two important assumptions:**

1. Excel grid cells are not inherently invisible to UIA. In the validated scratch `.xlsx`, visible cells appeared as `DataItem` elements with labels such as `A1` and displayed values. Earlier zero-cell reads were truncation/depth/budget artifacts, not proof that the grid is unavailable.
2. `set_value` on an Excel grid `DataItem` is dangerous as a write path. It can return success, and a fresh UIA read can then show the value, while COM proves the workbook never committed it. Never treat that same-channel UIA readback as workbook truth.

## Validated evidence baseline

Validated on this Windows host with the Cua+ driver (`0.68.0-cua-plus`, contract `0.13.0`) using an agent-owned scratch `.xlsx`:

- COM wrote a unique marker to `A1`; cua-driver read visible `DataItem "A1"` with exactly that value.
- COM wrote `B1.Formula = "=LEN(A1)"` and `C1.Value2 = 0.125` with `C1.NumberFormat = "0.0%"`.
  - COM distinguished `B1.Formula`, `B1.Value2`, and `B1.Text`.
  - COM distinguished `C1.Value2 = 0.125` from `C1.Text = "12.5%"`.
  - UIA showed `B1` as `"20"` and `C1` as `"12.5%"` — the displayed `Text`, not the raw `Value2`.
- cua-driver clicked `A2` and typed a unique marker plus Enter; COM independently read committed `R2C1=<marker>`, and a fresh UIA read also showed it.
- cua-driver `set_value` on `A4` returned success with honest `effect:"unverifiable"`; a fresh UIA read showed the marker, but COM's used-range scan did not contain it. This is a proven uncommitted-write/false-positive readback boundary.

Canonical evidence and rerunnable proof:

- `evals/results/v2-3-excel-hybrid/hybrid-excel-proof.json`
- `evals/results/v2-3-excel-hybrid/proof-output.log`
- `evals/excel_hybrid_proof.py`
- `evals/excel_hybrid_com.ps1`

The proof is deliberately conservative: it refuses to run if any Excel process already exists, because Excel/COM instance ownership is ambiguous otherwise. Run only when all Excel windows are closed:

```bash
python evals/excel_hybrid_proof.py --driver /path/to/cua-driver.exe
```

## Scope and ownership

Classify workbooks as agent-owned scratch, user-open attached, or unknown. Never save over, close, delete, overwrite exports, change external links/connections, enable macros, or interact with add-ins without explicit confirmation.

Excel often behaves as a shared application instance. Before attaching or closing anything, establish whether the running instance is user-owned. Prefer attach-first for user work; create/start Excel only for proof-owned scratch work. Never close arbitrary user Excel windows.

## Channels and what each proves

### Native channel: Excel COM object model

Attach-first PowerShell shape:

```powershell
$excel = [Runtime.InteropServices.Marshal]::GetActiveObject("Excel.Application")
$wb = $excel.ActiveWorkbook
$ws = $wb.ActiveSheet
```

Attach/create Python shape (`pywin32` required):

```python
import win32com.client
excel = win32com.client.GetActiveObject("Excel.Application")  # attach if running
# Dispatch("Excel.Application") can create/start an instance; use only for owned scratch work.
wb = excel.ActiveWorkbook
ws = wb.ActiveSheet
```

COM is authoritative for committed workbook semantics:

- `Range.Formula`: formula text, if present;
- `Range.Value2`: underlying calculated/stored value;
- `Range.Text`: formatted displayed text, closest to what the user sees;
- workbook/sheet identity, used range, hidden rows/columns, protection, calculation state, dirty/saved state.

COM does **not** prove exact visible presentation: occlusion, dialogs, active window state, rendering, scroll position, or whether the user can actually see the value.

### CU channel: cua-driver

- Bind exact `EXCEL.EXE` window `(pid, window_id)`; re-enumerate after startup because Excel can replace its initial window handle while opening a workbook.
- Use `get_window_state` with enough depth/element budget (`full_output:true` and a sufficient `max_elements`) when looking for grid `DataItem`s. Shallow/default reads can stop at chrome before the grid.
- Visible cells may be exposed as `DataItem` elements such as `A1`, with `value` equal to formatted display text. Treat this as viewport/presentation evidence, not committed workbook semantics.
- Excel grids are virtualized. Even when visible cells are exposed, do not infer off-screen or hidden cell state from UIA.
- Use CU for protected-view banners, dialogs, sync/protection prompts, visible formatting, exact-window screenshots, and user-visible workflow steps.
- Expect protected-view banners, update-links prompts, password/macro warnings, save-as dialogs, coauthoring/sync state, and recovery panes.

### Critical CU write rule

Do not use `set_value` on an Excel grid `DataItem` as a workbook write. The action list may advertise `set_value`, and the tool may return success, but validation proved a case where UIA showed the value while COM proved it was absent from the workbook. If a GUI-path cell edit is required:

1. click/select the target cell;
2. use `type_text` with the value plus Enter/newline to commit;
3. independently verify through COM (`Formula`, `Value2`, `Text` as appropriate);
4. optionally use fresh UIA as presentation evidence.

The driver may honestly report `effect:"unverifiable"` for click/type. That is expected; hybrid correctness comes from the opposite-channel verification, not from pretending the input tool proved the workbook mutation.

## Capability map

| Capability | Native COM | CU | Preferred | Evidence/status |
|---|---:|---:|---|---|
| Attach/read active workbook/sheet identity | yes | window title only | native + CU binding | validated pattern |
| Exact cell formula/value write | yes | click+type possible for small edits | native | validated both directions |
| Bulk rows/tables/format operations | yes | slow/fragile | native | validated principle; bulk not benchmarked |
| Formula/calculation inspection | yes | displayed result only | native | validated |
| Displayed formatted value inspection | `Text` | yes | cross-check both | validated |
| Visible grid/rendered presentation | limited | yes | CU + native `Text` | validated for visible simple `.xlsx` grid |
| Off-screen/hidden cell state | yes | no/weak | native only | UIA virtualization boundary |
| Save/export | yes | dialogs | native only when path authorized | high risk; not proof-covered |
| Protected view/password/macro/update prompts | limited/not safe | yes | CU + user consent | never bypass |
| Charts/pivots/objects | yes, broad | visual verification | native mutation + CU verification | not yet live-validated |
| Coauthoring/cloud sync state | partially exposed | yes | case-by-case | not yet live-validated |

Explicit COM cannot-do/not-proven:

- cannot prove what is visible in the exact window, including occlusion, dialogs, active window state, or rendering;
- cannot safely bypass passwords/protection/permission prompts;
- can trigger macros/events or external-link behavior depending on workbook and settings; assess risk before mutation.

Explicit CU cannot-do/not-proven:

- cannot prove exact formula, underlying `Value2`, dirty state, hidden data, or committed workbook state by itself;
- displayed text can be rounded/formatted differently from `Value2`;
- grid exposure is viewport-dependent and may be truncated by read depth/budget;
- `set_value` on grid cells is not a reliable committed write path even when UIA later displays the value.

## Verification pairs

| Mutation | Same-channel readback | Opposite-channel verification | Failure meaning |
|---|---|---|---|
| COM cell value/formula write | read workbook/sheet identity plus `Value2`, `Formula`, `Text` | CU exact-window grid/screenshot shows expected display and no dialog | wrong sheet/cell, hidden area, stale calculation, formatting mismatch, blocked prompt |
| COM bulk edit | row/cell counts and sampled values | CU visual spot-check of visible first/last rows | partial write/wrong range/presentation problem |
| COM calculate/save/export (authorized) | calculation/save/file result | filesystem evidence + CU dialog state if visible | prompt blocked, wrong path, sync/protection issue |
| CU warning/banner action | fresh CU state shows banner/dialog changed | COM workbook/calculation/link state query | UI dismissed but operation did not complete |
| CU click+type cell edit | fresh CU state shows displayed cell text | COM `Formula`/`Value2`/`Text` query proves commit | visible typing did not commit or wrong cell |
| CU `set_value` cell edit | none — do not use | none — invalid proof pattern | same-channel UIA can show uncommitted state |

## Recommended operating loop

1. **Bind identity:** exact CU `(pid, window_id)` and exact COM application/workbook/worksheet. Re-enumerate Excel windows after startup or document-open transitions.
2. **Choose the mutation lane:**
   - formulas, exact values, bulk writes, formatting, hidden/off-screen data: COM;
   - dialogs, protected-view/user-consent surfaces, visual checks, exact-window presentation: CU;
   - small visible cell edit only when GUI behavior itself matters: CU click+type, never `set_value` as proof;
   - keyboard-first CU for visible navigation/editing when COM is unavailable or inappropriate: prefer verified Excel shortcuts or `get_window_state` `accelerator_key`/`access_key` metadata (for example Ctrl+Arrow navigation, Ctrl+PgDn/PgUp sheet switching, F2 edit, Enter commit, F4 repeat, Ctrl+1 Format Cells, and version-correct Alt/KeyTip ribbon sequences) over scrolling and pixel hunting. Treat shortcut maps as version/localization-dependent and verify the effect through COM or fresh visible state.
3. **Read back in the mutation channel:** COM `Formula`/`Value2`/`Text` or fresh CU visible state.
4. **Verify in the opposite channel:** CU presentation for COM mutations; COM committed state for CU mutations.
5. **Reconcile before retrying:** wrong sheet/workbook, formatted display mismatch, hidden rows/columns, calculation mode, virtualized/off-screen cells, blocked dialogs, or uncommitted input.
6. **Do not blind-replay input:** if opposite-channel verification fails, inspect identity and state first.

## Safety notes

- COM is full application automation and can mutate/overwrite files.
- Macros, external links, connections, and protected content are security-sensitive. Do not enable or bypass them.
- Ask before saving, overwriting, changing calculation mode globally, or closing Excel.
- Prefer scratch files and unique marker values in validation. Clean up only instances/workbooks the agent created.

## Validation limits

The live proof covers a simple visible `.xlsx` scratch workbook on one Windows host. It does not yet prove very large/virtualized sheets, hidden rows/columns, merged cells, charts/pivots, coauthoring/cloud-synced files, protected workbooks, save/export prompts, or macOS Excel. Treat those as unvalidated lanes until separately proven.

## Sources

- Excel VBA object model reference: <https://learn.microsoft.com/en-us/office/vba/api/overview/excel/object-model>
- Excel `Range` object reference: <https://learn.microsoft.com/en-us/office/vba/api/excel.range(object)>
- Excel `Application` object reference: <https://learn.microsoft.com/en-us/office/vba/api/excel.application(object)>
