# Microsoft Excel (Win32 / Office 365)

- **Target key**: `app/excel__xlmain`
- **Zero-focus status**: Ribbon tabs, Name Box, Formula Bar, and dialog buttons work via background UIA; grid cells are fastest via the Name Box (`Ctrl+G` or Name Box `ValuePattern`) + Formula Bar.
- **Fastest workflow**:
  1. Bind workbook via `winglide_windows(action="bind_bg", title_contains="Excel")`.
  2. Jump to any cell cleanly by targeting the Name Box (`winglide_snapshot(query="Name Box")`) and typing `"B4"` with `submit_enter=true`.
  3. Enter formulas through the Formula Bar rather than clicking fragile pixel coordinates on zoomed sheets.
- **Safety tip**:
  - Keep `TrustMode::Review` (default) enabled when exporting or overwriting shared workbooks so destructive confirmation prompts always require explicit `Enter` approval.
