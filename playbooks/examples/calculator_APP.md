# Windows Calculator (WinUI / UWP)

- **Typical Windows 11 target key**: `app/applicationframehost__applicationframewindow`
- **Background support**: Accessible Calculator controls can use UIA `InvokePattern`, with WGC pixel capture when available.
- **Workflow**:
  1. Launch with `winglide_windows(action="launch_bg", program="calc.exe")`.
  2. Verify the Calculator binding, explicitly bind the correct window if discovery failed, then run `winglide_snapshot()`.
  3. Click the observed digit and operator names through `winglide_pipeline` in a single MCP request.
  4. Read the result with `winglide_snapshot(query="Display is")`.
- **Gotchas**: Host process, control names and localized labels may vary.
