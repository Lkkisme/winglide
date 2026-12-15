<div align="center">

# WinGlide

**A 3.5 MB Rust MCP server & white-glass voice orb that gives Claude, Codex, Cursor, or local Ollama Windows desktop hands without hijacking your mouse.**

[English](README.md) · [简体中文](README_CN.md)

[![CI](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml/badge.svg)](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Lkkisme/winglide?color=2563EB&label=Release)](https://github.com/Lkkisme/winglide/releases)
[![Platform](https://img.shields.io/badge/Windows-10%2F11%20x64%20%7C%20ARM64-2563EB?logo=windows)](https://github.com/Lkkisme/winglide/releases)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-16A34A)](LICENSE-MIT)

<br/>
<img src="docs/hero_preview.png" alt="WinGlide pearl-white frosted glass orb, live waveform, curved optical-blue Coach arrow, and Windows Dark Mode adaptation" width="100%" />

</div>

OpenAI's Skydive launched macOS-only ($100/mo+ plans). On Windows, if you already use Claude Desktop, Codex, Cursor, VS Code, or local Ollama, you shouldn't need another platform subscription, a Python/Node runtime, or an agent that yanks your mouse away mid-sentence.

**WinGlide** is a single **3.5 MB** Rust executable for Windows 10/11 (`x64` and `ARM64`) built on official Windows APIs (UI Automation, `PrintWindow`, Windows Graphics Capture, DXGI, Direct2D, and WASAPI).

---

## How it works

**Unfocused background control where UIA supports it, polite countdown where it doesn't.**
Bind any window (`bind_bg`) and WinGlide drives standard UI Automation controls (`Invoke`, `Value`, `Scroll`, native menus, readback-verified typing) plus off-screen `PrintWindow` / event-driven `Windows.Graphics.Capture` in the background while your mouse and active window stay untouched. That covers Excel, Explorer, Notepad, standard dialogs, Win32/WPF/WinUI controls, and accessible browser UI.

When a surface does not expose background UIA click targets (custom canvases in Photoshop, CAD viewports, or owner-drawn widgets), WinGlide lights a `900 ms` warm-amber perimeter border before briefly switching focus. Moving your mouse or pressing any key cancels immediately in under `30 ms`.

**Guide mode (`--mode guide`): curved arrows your eyes see and AI screenshots don't.**
When you want visual navigation help without letting an agent click anything, `--mode guide` draws anti-aliased curved Coach arrows and callout pills on a `WDA_EXCLUDEFROMCAPTURE` layered window (so screenshots never capture WinGlide's own overlays) while blocking all clicks, keystrokes, window launches, and mutating Rhai script calls.

**DXGI dirty-rect 1:1 crops for 4K screens and small local models.**
Uploading a downscaled 4K screenshot on every step wastes cloud vision tokens and blurs 10 pt labels for local `7B/8B` Ollama models. WinGlide reads DXGI hardware dirty rectangles: when less than a third of the monitor changes, it crops only the changed region at native 1:1 sharpness alongside epoch UI control diffs (`since_epoch`).

**White frosted-glass voice & steer orb (`winglide orb`).**
Hold `Alt+Q` to speak a course correction, or tap once to lock hands-free (`Esc` cancels). Rendered natively via Windows 11 `DWMWA_USE_HOSTBACKDROPBRUSH` + `Windows.UI.Composition` `HostBackdropBrush` + Direct2D/DirectWrite and event-driven WASAPI. Default is luminous pearl-white frosted glass that follows Windows Light/Dark theme changes, stops its render timer and audio stream when idle, and connects to local Whisper-compatible HTTP endpoints (`WINGLIDE_STT_URL`), Groq, OpenAI, or Gemini.

---

## Try it offline in 10 seconds (no API key)

Download [`winglide-win32-x64.exe`](https://github.com/Lkkisme/winglide/releases/latest) (or ARM64) and run the built-in sandbox from PowerShell:

```powershell
.\winglide.exe demo
```

It opens a local Win32 window and runs through the curved Coach arrow, unfocused background text entry while your mouse stays free, the `Alt+Q` Revision Fence dropping a stale in-flight decision, and the `900 ms` amber takeover countdown (move your mouse to cancel).

```powershell
.\winglide.exe orb               # launch floating white frosted-glass voice / steer orb
.\winglide.exe preview           # render local PNG preview of orb & Coach states
```

*(Add `--demo-visible-in-capture` when recording screen demos so capture-invisible overlays appear in your recording.)*

---

## Connect your MCP client in one command

```powershell
.\winglide.exe init all
```

Scans installed MCP clients, saves a `.bak` backup before modifying any file, and registers `winglide --stdio`:

- **Claude Desktop** — standard installer and Microsoft Store MSIX sandbox path (`%LOCALAPPDATA%\Packages\Claude_*\LocalCache\Roaming\Claude\`), or double-click [`winglide-win32-x64.mcpb`](https://github.com/Lkkisme/winglide/releases/latest) to install without a terminal.
- **Claude Code** (`~/.claude.json`), **OpenAI Codex CLI** (`~/.codex/config.toml`), **Cursor** (`~/.cursor/mcp.json`), and **VS Code** (`%APPDATA%\Code\User\mcp.json`).

Run `.\winglide.exe doctor` to check detected clients, or build from source:

```powershell
git clone https://github.com/Lkkisme/winglide.git
cd winglide
cargo build --release
.\target\release\winglide.exe init all
```

---

## Architecture & safety controls

<img src="docs/architecture.svg" alt="WinGlide Architecture" width="100%" />

- **Trust modes (enforced across MCP tools and Rhai scripts)**:
  - **`guide`**: Draws Coach arrows only; blocks clicks, typing, window launches, and mutating scripts.
  - **`review`** *(default)*: Routine steps run normally; high-risk labels (`Delete`, `Pay`, `Send`, `Submit`) pause behind a fail-closed `Enter` confirmation (`Esc`, mouse move, or timeout cancels).
  - **`auto`**: Runs inside bound windows with `< 30 ms` mouse-yield, Double-`Esc` kill switch, and `Alt+Q` Revision Fence always active.
  - **`--read-only`**: Enforces a read-only ceiling across all tools and scripts.
- **Input hook scope**: `winglide orb` uses `RegisterHotKey` only. The live MCP server (`winglide --stdio`) installs `WH_KEYBOARD_LL` and `WH_MOUSE_LL` strictly for the Double-`Esc` kill switch and `< 30 ms` mouse-yield (`--dry-run` installs no hooks; keystrokes are never logged or transmitted).
- **Clipboard privacy**: Transactional paste sets Windows' `ExcludeClipboardContentFromMonitorProcessing` and `CanIncludeInClipboardHistory = 0` flags and restores your previous clipboard afterward so pasted text stays out of `Win+V` history.
- **Standard user privileges & zero telemetry**: Runs at standard user integrity level with zero bundled analytics or background cloud traffic. See [SECURITY.md](SECURITY.md) for details.

---

## Optional BYOK / local Ollama & voice STT

All 11 MCP tools work with zero API keys when driven by Claude Desktop, Cursor, Codex, or VS Code. For the built-in `winglide_fast_loop` or voice transcription in `winglide orb`:

```powershell
# Local zero-cloud vision (Ollama)
$env:OLLAMA_HOST = "http://127.0.0.1:11434"
$env:WINGLIDE_OLLAMA_MODEL = "qwen2.5vl:7b"

# Or BYOK: OPENAI_API_KEY / ANTHROPIC_API_KEY / GEMINI_API_KEY
# Voice STT (`winglide orb`): WINGLIDE_STT_URL (local Whisper HTTP), GROQ_API_KEY, OPENAI_API_KEY, or GEMINI_API_KEY
```

---

## 11 MCP tools

| Tool | What it does |
| :--- | :--- |
| `winglide_windows` | List windows, bind any Windows app in the background (`bind_bg`), launch quietly (`launch_bg`), unbind, or focus |
| `winglide_snapshot` | Set-of-Mark `[1]..[N]` screenshot + compact UIA control legend + epoch diffs (`since_epoch`) |
| `winglide_click` | Unfocused UIA click or native `menu_path` traversal, with optional `900 ms` foreground-flash countdown |
| `winglide_type` | Readback-verified background text entry or `Win+V`-private transactional clipboard paste |
| `winglide_scroll_hotkey` | UIA `ScrollPattern` scrolling or keyboard shortcuts |
| `winglide_wait_change` | Wait for DXGI hardware dirty rects or background frame pixel changes |
| `winglide_pipeline` | Batch up to 32 deterministic UI steps into one round-trip |
| `winglide_overlay` | Draw capture-invisible curved Coach arrows, rings, boxes, callouts, or radar highlights |
| `winglide_run_script` | Run zero-network / zero-filesystem Rhai recipes (4-slot SHA-256 `LoopGuard`) and `APP.md` playbooks |
| `winglide_fast_loop` | Closed-loop DXGI dirty-rect 1:1 ROI visual loop via BYOK API or local Ollama |
| `winglide_status` | Read trust mode, bound window, human-yield / Double-`Esc` state, and BYOK status |

## App Playbooks (`APP.md`)

WinGlide stores lightweight per-app notes and reusable Rhai snippets in `%LOCALAPPDATA%\winglide\playbooks\app\<exe>__<class>\APP.md` (redacting tokens/emails on write). See [`playbooks/examples/`](playbooks/examples/) for `Notepad`, `Calculator`, and `Excel`.

## Code Signing & Build Provenance

All release binaries are built on GitHub-hosted runners via [`.github/workflows/release.yml`](.github/workflows/release.yml) and carry **Sigstore Build Provenance**:

```powershell
gh attestation verify winglide-win32-x64.exe --repo Lkkisme/winglide
```

Free Windows Authenticode code signing is provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (enrollment in progress for upcoming signed releases; see our [Code Signing & Privacy Policy](SECURITY.md#code-signing-policy)). Until signed builds ship, Windows SmartScreen may show an unknown-publisher warning on raw `.exe` downloads — verify the Sigstore attestation above or compile directly from source with `cargo build --release`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
