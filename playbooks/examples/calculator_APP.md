# Windows Calculator (WinUI / UWP)

- **Target key**: `app/applicationframehost__applicationframewindow`
- **Zero-focus status**: Full background UIA `InvokePattern` + event-driven WGC pixel fallback when occluded.
- **Fastest workflow**:
  1. Launch quietly via `winglide_windows(action="launch_bg", program="calc.exe")`.
  2. Click digits and operators by stable `name` (`"Seven"`, `"Multiply by"`, `"Six"`, `"Equals"`) via `winglide_pipeline` in a single round-trip.
  3. Read back result cleanly from the `CalculatorResults` control (`winglide_snapshot(query="Display is")`).
- **Gotchas**:
  - WinUI Calculator lives inside `ApplicationFrameHost.exe`; always match by window title `"Calculator"` rather than executable name.
