# Notepad (Windows 11 / Classic Win32)

- **Target key**: `app/notepad__notepad`
- **Background support**: Supported edits use `WM_SETTEXT` or UIA `ValuePattern`.
- **Workflow**:
  1. Bind the intended window with `winglide_windows(action="bind_bg", title_contains="Notepad")`.
  2. Run `winglide_snapshot(role="document")` and identify the current document's `tag_id`.
  3. Use `winglide_type(tag_id=<returned tag_id>, text="...", clear_first=true)` with that snapshot's tag.
  4. Use the supported native menu path for Save As, or send `Ctrl+S` via `winglide_scroll_hotkey` with `allow_foreground_fallback=true` on a bound window.
- **Gotchas**:
  - Windows 11 tabbed Notepad hosts the text surface inside a `RichEditD2DPT` / `Document` node; prefer `winglide_snapshot(role="document")` when multiple tabs exist.
