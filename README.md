<div align="center">

# WinGlide

**A Windows desktop MCP server written in Rust, with visual guidance and an optional voice orb for Claude, Codex, Cursor and local Ollama workflows.**

[English](README.md) · [简体中文](README_CN.md)

[![CI](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml/badge.svg)](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Lkkisme/winglide?color=2563EB&label=Release)](https://github.com/Lkkisme/winglide/releases)
[![Platform](https://img.shields.io/badge/Windows-10%2F11%20x64%20%7C%20ARM64-2563EB?logo=windows)](https://github.com/Lkkisme/winglide/releases)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-16A34A)](LICENSE-MIT)

<br/>
<img src="docs/hero_preview.png" alt="WinGlide pearl-white frosted glass orb, live waveform, curved optical-blue Coach arrow, and Windows Dark Mode adaptation" width="100%" />

</div>

Connect Claude Desktop, Codex, Cursor or VS Code to Windows applications without installing a Python or Node runtime.

**WinGlide** is written in Rust and distributed as a standalone Windows 10/11 executable (about 3.66 MiB x64 / estimated 3.2 MiB ARM64). It uses UI Automation, `PrintWindow`, Windows Graphics Capture, DXGI, Direct2D and WASAPI.

---

## How it works

**Background-first control for supported UI Automation controls.**
Bind a window (`bind_bg`) to click, scroll, navigate native menus and enter text with readback verification where supported. WinGlide uses `PrintWindow` or Windows Graphics Capture for off-screen images. Support varies across applications and controls.

For a custom canvas or other unsupported target on a bound window, foreground fallback requires `allow_foreground_fallback=true`. WinGlide warns you 900 ms in advance by default and checks for human mouse and keyboard input during the countdown.

**Guide mode (`--mode guide`): visual navigation without clicks.**
Guide draws Coach arrows and callouts, requests capture exclusion through `WDA_EXCLUDEFROMCAPTURE`, and blocks clicks, keystrokes, launches and mutating script calls.

**DXGI dirty-rect 1:1 crops for 4K screens and small local models.**
Uploading a downscaled 4K screenshot on every step wastes cloud vision tokens and blurs 10 pt labels for local `7B/8B` Ollama models. WinGlide reads DXGI hardware dirty rectangles: when less than a third of the monitor changes, it crops only the changed region at native 1:1 sharpness alongside epoch UI control diffs (`since_epoch`).

**White frosted-glass voice & steer orb (`winglide orb`).**
Hold `Alt+Q` to speak a course correction, or tap once to lock hands-free (`Esc` cancels). Rendered natively via Windows 11 `DWMWA_USE_HOSTBACKDROPBRUSH` + `Windows.UI.Composition` `HostBackdropBrush` + Direct2D/DirectWrite and event-driven WASAPI. Default is luminous pearl-white frosted glass that follows Windows Light/Dark theme changes, stops its render timer and audio stream when idle, and connects to local Whisper-compatible HTTP endpoints (`WINGLIDE_STT_URL`), Groq, OpenAI, or Gemini.

---

## Try it offline in 10 seconds (no API key)

Download [`winglide-win32-x64.exe`](https://github.com/Lkkisme/winglide/releases/latest) and run these commands in PowerShell from the download folder. On ARM64 substitute `winglide-win32-arm64.exe`.

```powershell
Rename-Item -LiteralPath .\winglide-win32-x64.exe -NewName winglide.exe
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

Move `winglide.exe` to a stable folder first and open PowerShell there. `init` records the executable's absolute path.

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
cargo build --release --locked
.\target\release\winglide.exe init all
```

---

## Architecture & safety controls

<img src="docs/architecture.svg" alt="WinGlide Architecture" width="100%" />

- **Trust modes (enforced across MCP tools and Rhai scripts)**:
  - **`guide`**: Draws Coach arrows only; blocks clicks, typing, window launches, and mutating scripts.
  - **`review`** *(default)*: Confirms every background launch and recognized high-risk actions such as Delete, Pay, Export and Overwrite. Press `Enter` to approve; cancellation or timeout blocks execution.
  - **`auto`**: Permits autonomous actions subject to remaining safeguards.
  - **`--read-only`**: Blocks desktop changes. Like Guide, it leaves minimized windows minimized during snapshots.
- **Input hooks**: Live `winglide --stdio` and `winglide demo` use `WH_KEYBOARD_LL` and `WH_MOUSE_LL` for human-input yield, confirmation keys and Double-`Esc` emergency stop. The agent cannot clear the stop; restart after human review. Hook keystrokes are never logged or transmitted. `orb` uses `RegisterHotKey` only; dry-run installs no hooks.
- **Snapshots**: The MCP client receives images in memory by default. `save_image:true` or `WINGLIDE_SAVE_CAPTURES=1` also saves JPEGs under `%TEMP%\winglide\captures`. Explicit `save_image:false` overrides the environment.
- **Clipboard privacy**: Transactional paste sets Windows' `ExcludeClipboardContentFromMonitorProcessing` and `CanIncludeInClipboardHistory = 0` flags and restores your previous clipboard afterward so pasted text stays out of `Win+V` history.
- **Standard user privileges & zero telemetry**: Runs at standard user integrity level with zero bundled analytics or background cloud traffic. See [SECURITY.md](SECURITY.md) for details.

---

## Optional BYOK / local Ollama & voice STT

10 core desktop tools require no API keys. `winglide_fast_loop` requires a configured vision provider: local Ollama or a third-party service with your own key.

```powershell
$env:WINGLIDE_PROVIDER = "ollama"
$env:WINGLIDE_LOCAL_ONLY = "1"
$env:OLLAMA_HOST = "http://127.0.0.1:11434"
$env:WINGLIDE_OLLAMA_MODEL = "qwen2.5vl:7b"
```

The server must inherit these settings. Restart the GUI client from this shell or set its MCP server environment explicitly. Local-only voice transcription needs a separate loopback `WINGLIDE_STT_URL`. Local-only does not govern the MCP client's own data handling.

For cloud vision instead, remove both pins and configure `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` or `GEMINI_API_KEY`. Voice transcription can use Groq (`GROQ_API_KEY`), OpenAI or Gemini. See [data handling](SECURITY.md#privacy--data-handling).

---

## 11 MCP tools

| Tool | What it does |
| :--- | :--- |
| `winglide_windows` | List windows, bind supported windows (`bind_bg`), launch (`launch_bg`, confirmed in Review), unbind or focus |
| `winglide_snapshot` | Set-of-Mark `[1]..[N]` screenshot + compact UIA control legend + epoch diffs (`since_epoch`) |
| `winglide_click` | Background-first UIA clicks or native menus, with opt-in foreground fallback |
| `winglide_type` | Readback-verified background text entry or `Win+V`-private transactional clipboard paste |
| `winglide_scroll_hotkey` | UIA `ScrollPattern` scrolling or keyboard shortcuts |
| `winglide_wait_change` | Wait for DXGI hardware dirty rects or background frame pixel changes |
| `winglide_pipeline` | Batch up to 32 desktop steps in a single MCP request |
| `winglide_overlay` | Draw capture-invisible curved Coach arrows, rings, boxes, callouts, or radar highlights |
| `winglide_run_script` | Run zero-network / zero-filesystem Rhai recipes (4-slot SHA-256 `LoopGuard`) and `APP.md` playbooks |
| `winglide_fast_loop` | Closed-loop DXGI dirty-rect 1:1 ROI visual loop via BYOK API or local Ollama |
| `winglide_status` | Read trust mode, bound window, human-yield / Double-`Esc` state, and BYOK status |

## App Playbooks (`APP.md`)

WinGlide stores lightweight per-app notes and reusable Rhai snippets in `%LOCALAPPDATA%\winglide\playbooks\app\<exe>__<class>\APP.md` (redacting tokens/emails on write). See [`playbooks/examples/`](playbooks/examples/) for `Notepad`, `Calculator`, and `Excel`.

## Uninstall

Close active WinGlide sessions, then preview or remove client registrations:

```powershell
.\winglide.exe uninstall all --dry-run
.\winglide.exe uninstall all
```

Uninstall removes only WinGlide entries and creates a `.bak` backup before editing each changed configuration. Remove any Claude Desktop `.mcpb` extension separately in Claude Desktop.

After reviewing local playbooks and captures, optionally delete `%LOCALAPPDATA%\winglide`, `%TEMP%\winglide` and `winglide.exe`.

## Code Signing & Build Provenance

Current Windows releases are unsigned and include GitHub Sigstore Build Provenance from the [release workflow](.github/workflows/release.yml). Verify before renaming, or substitute `winglide.exe` afterward:

```powershell
gh attestation verify winglide-win32-x64.exe --repo Lkkisme/winglide
```

Free Authenticode signing through [SignPath Foundation](https://signpath.org/) is pending enrollment. Windows SmartScreen may display an unknown-publisher warning. See the [Code Signing & Privacy Policy](SECURITY.md#code-signing-policy).

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
