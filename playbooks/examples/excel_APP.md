# Microsoft Excel (Win32 / Office 365)

- **Target key**: `app/excel__xlmain`
- **Background support**: UIA supports background interaction with supported ribbon tabs, the Name Box, and dialog controls. Formula Bar edits and keyboard shortcuts such as `Ctrl+G` on bound windows may require approved foreground fallback.
- **Fastest workflow**:
  1. Bind workbook via `winglide_windows(action="bind_bg", title_contains="Excel")`.
  2. Locate the Name Box with `winglide_snapshot(query="Name Box")`, then call `winglide_type(tag_id=<observed Name Box tag>, text="B4", clear_first=true, submit_enter=true)`.
  3. Enter formulas through the Formula Bar rather than clicking fragile pixel coordinates on zoomed sheets.
- **Safety tip**:
  - Review mode prompts for recognized destructive, export and overwrite labels. Confirm the workbook, destination and intended changes manually before overwriting a shared workbook.
