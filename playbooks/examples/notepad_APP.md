# Notepad (Windows 11 / Classic Win32)

- **Target key**: `app/notepad__notepad`
- **Zero-focus status**: Full background UIA + `WM_SETTEXT` / `ValuePattern` support.
- **Fastest workflow**:
  1. Bind via `winglide_windows(action="bind_bg", title_contains="Notepad")`.
  2. Use `winglide_type(tag_id=<Document>, text="...", clear_first=true)` for instant background editing without moving the mouse.
  3. Trigger save dialogs via native menu path `winglide_click(menu_path=["File", "Save as"])` or `Ctrl+S`.
- **Gotchas**:
  - Windows 11 tabbed Notepad hosts the text surface inside a `RichEditD2DPT` / `Document` node; prefer `winglide_snapshot(role="document")` when multiple tabs exist.
