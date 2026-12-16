<div align="center">

# WinGlide

**AI shouldn't hijack your mouse.**

Standalone Rust MCP server that automates supported Windows apps in the background via UI Automation — no Python or Electron.

[English](README.md) · [简体中文](README_CN.md) · [SKILL.md](SKILL.md) · [Website](https://lkkisme.github.io/winglide/)

[![CI](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml/badge.svg)](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Lkkisme/winglide?color=2563EB&label=Release)](https://github.com/Lkkisme/winglide/releases)
[![Platform](https://img.shields.io/badge/Windows-10%2F11%20x64%20%7C%20ARM64-2563EB?logo=windows)](https://github.com/Lkkisme/winglide/releases)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-16A34A)](LICENSE-MIT)

**[Download Windows x64 (.exe)](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.exe)** · [ARM64](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-arm64.exe) · [Claude Desktop .mcpb](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.mcpb)

<img src="docs/hero_preview.gif" alt="WinGlide — luminous pearl-white frosted voice orb and autonomous background Windows desktop automation without hijacking your mouse" width="100%" />

</div>

## See it in action

<img src="docs/demo_preview.gif" alt="WinGlide 1x live real-app split-screen demo — dragging a 3D Three.js scene on the left while WinGlide types tiny-skia, searches crates.io, opens the crate, and inspects Dependencies in Microsoft Edge on the right without moving your cursor" width="100%" />

### Measured Real Windows 11 App Support (v0.1.2, unmodified stock apps)

| Real Windows 11 App | Action Tested | Pure Background (`allow_foreground_fallback=false`) | Cursor Moved | Latency | Notes |
| :--- | :--- | :---: | :---: | :---: | :--- |
| **Windows 11 Notepad** | Background text entry (76 chars) | **Pass (`background_uia`)** | **`0 px`** | **`96 ms`** | `0` focus-steal ticks (true silent write) |
| **Windows 11 Calculator** | Click `7 × 6 =` (4/4 buttons) | **Pass (`background_uia`)** | **`0 px`** | **`252–300 ms`** | WinUI briefly self-activates (~90–110 ms), then focus auto-restores |
| **Windows 11 File Explorer** | Toolbar button click (68 tags) | **Pass (`background_uia`)** | **`0 px`** | **`499 ms`** | Auto-restores foreground after brief self-activation |
| **Microsoft Edge** | Live search (`crates.io`), web game (`Tic-Tac-Toe`), circuit simulator (`Falstad`) | **Pass (`background_uia`)** | **`0 px`** | **`193–1079 ms`** | Works on standard web inputs, links, native buttons, and menus exposed in Edge UIA (auto-restores foreground if Edge self-activates) |
| **Microsoft Excel** | Ribbon tab switch / Formula bar typing | **Ribbon: Pass** / **Formula bar: Fallback** | **`0 px`** (Ribbon) / fallback flash | **`512 ms`** (Ribbon) | Ribbon tabs work in background; custom-drawn cells/formula bar require `allow_foreground_fallback=true` (guarded flash-and-restore) |
| **Visual Studio Code** | Sidebar tab click (Electron) | **Requires `allow_foreground_fallback=true`** | Fallback flash-and-restore | `1.62 s` (incl. `900 ms` warning) | Guarded amber countdown + flash-and-restore |

## Quick Start — Ask your AI agent to install it

```text
Read https://raw.githubusercontent.com/Lkkisme/winglide/main/SKILL.md and install WinGlide on this Windows PC.
```

## Try it offline in 10 seconds

Download the executable above into an empty folder and run the offline demo (no network or API key required):

```powershell
Rename-Item -LiteralPath .\winglide-win32-x64.exe -NewName winglide.exe -ErrorAction Stop
.\winglide.exe demo
```

On ARM64, substitute `winglide-win32-arm64.exe`. To verify GitHub Sigstore build provenance or checksums before running (optional, requires network), see [Code Signing & Build Provenance](#code-signing--build-provenance) or [SHA256SUMS.txt](https://github.com/Lkkisme/winglide/releases/latest/download/SHA256SUMS.txt).

**Prefer double-clicking?** Open the executable directly. With no arguments and an interactive console, WinGlide runs the offline demo and waits for Enter before closing. Piped stdin or `--stdio` starts the MCP server instead.

The demo opens a local Win32 window and shows the curved Coach arrow, unfocused background text entry while your mouse stays free, a simulated `Alt+Q` correction demonstrating Revision Fence stale-reply rejection, and the `900 ms` amber takeover countdown (move your mouse to cancel).

```powershell
.\winglide.exe orb               # launch the floating voice / steer orb
.\winglide.exe preview           # render the offline hero illustration
```

Add `--demo-visible-in-capture` to `demo` or `orb` to include the overlays in a recording.

**Measured v0.1.4 release sizes:** `3.89 MiB` x64 / `3.51 MiB` ARM64 (single standalone binary; no Python, Node, or Electron runtime required).

## How it works

WinGlide uses Windows UI Automation, `PrintWindow`, Windows Graphics Capture, DXGI, Direct2D, DirectWrite and WASAPI.

| Background Gliding (`bind_bg`) | Guide Mode (`--mode guide`) | Voice Steer (`Alt+Q`) |
| :---: | :---: | :---: |
| <img src="docs/mode_background.gif" alt="Background Gliding — your cursor stays in main.rs while Export PDF completes in the background" width="100%" /> | <img src="docs/mode_guide.gif" alt="Guide Mode — curved glowing Coach arrow points to Export PDF with zero clicks" width="100%" /> | <img src="docs/mode_voice.gif" alt="Voice Steer Alt+Q — luminous pearl-glass capsule listens for live mid-flight course corrections" width="100%" /> |
| Automate supported controls in the background while your mouse stays yours. | Draw curved Coach arrows and callouts only — zero clicks or state changes. | Hold `Alt+Q` to talk or tap to lock. Steer an active loop or start a standalone task. |

**Background-first control for supported UI Automation controls.**
Bind a window (`bind_bg`) to click, scroll, navigate native menus and enter text with readback verification where supported. WinGlide uses `PrintWindow` or Windows Graphics Capture for off-screen images. Support varies across applications and controls.

For a custom canvas or other unsupported target on a bound window, foreground fallback requires `allow_foreground_fallback=true`. By default, WinGlide shows a 900 ms amber warning. Move the mouse, click a main mouse button or press a key to cancel.

**Guide mode (`--mode guide`): visual navigation without clicks.**
Guide draws Coach arrows and callouts, requests capture exclusion through `WDA_EXCLUDEFROMCAPTURE`, and blocks clicks, keystrokes, launches and mutating script calls.

**DXGI dirty-rect 1:1 crops for 4K screens and small local models.**
Uploading a downscaled 4K screenshot on every step wastes cloud vision tokens and blurs 10 pt labels for local `7B/8B` Ollama models. In foreground `winglide_fast_loop` runs without a bound window, WinGlide reads DXGI hardware dirty rectangles after the first step and can send a native 1:1 crop when the padded change bounds fit within one-third of the screen. Separately, `winglide_snapshot` supports optional `since_epoch` UI control diffs.

**Standalone Voice Orb (`winglide orb`, v0.1.4).**

Hold `Alt+Q` to talk and release to send. A quick tap locks recording hands-free; tap again to send. Left-click the tray icon to toggle recording or press `Esc` to cancel recording or discard a pending transcript. Right-click to choose a microphone, theme or brain and check speech status. The capsule hides while idle, with no recording or animation timer.

Without a configured transcription provider, WinGlide uses the installed Windows Speech recognizer offline through native SAPI 5. Set `WINGLIDE_STT_PROVIDER=windows` to force it. Whisper-compatible endpoints (`WINGLIDE_STT_URL`), Groq, OpenAI and Gemini remain available. Transcript logging to stdout requires `WINGLIDE_LOG_TRANSCRIPTS=1`.

Voice first steers an active `winglide_fast_loop`. Otherwise the tray’s **Brain ▸** menu selects **Auto / BYOK & Ollama / Codex CLI / Claude Code / Steer Only**. Auto prefers the in-process Review-mode loop, discovers installed local Ollama models, then tries signed-in Codex and Claude CLIs in order. Steer Only never starts a standalone task.

---

## Connect your MCP client in one command

Move `winglide.exe` to a stable folder first and open PowerShell there. `init` records the executable's absolute path.

```powershell
.\winglide.exe init all
```

Scans installed MCP clients, saves a `.bak` backup before modifying any file, and registers `winglide --stdio`:

- **Claude Desktop** — standard installer and Microsoft Store MSIX sandbox path (`%LOCALAPPDATA%\Packages\Claude_*\LocalCache\Roaming\Claude\`), or double-click [`winglide-win32-x64.mcpb`](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.mcpb) to install without a terminal.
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
- **Passwords**: WinGlide refuses automated entry into detected password fields. Enter passwords manually.
- **Input hooks**: Live `winglide --stdio` and `winglide demo` use `WH_KEYBOARD_LL` and `WH_MOUSE_LL` for human-input yield, confirmation keys and Double-`Esc` emergency stop. The agent cannot clear the stop; restart after human review. Hook keystrokes are never logged or transmitted. Orb recording uses `RegisterHotKey` and checks release only while the chord is pending. Live in-process automation requires the same safety hooks; dry-run installs no hooks.
- **Snapshots**: The MCP client receives images in memory by default. `save_image:true` or `WINGLIDE_SAVE_CAPTURES=1` also saves JPEGs under `%TEMP%\winglide\captures`. Explicit `save_image:false` overrides the environment.
- **Clipboard privacy**: Transactional paste sets Windows' `ExcludeClipboardContentFromMonitorProcessing` and `CanIncludeInClipboardHistory = 0` flags and restores your previous plain-text clipboard content afterward so pasted text stays out of `Win+V` history.
- **Standard user privileges & zero telemetry**: Runs at standard user integrity level with no bundled analytics or telemetry. See [SECURITY.md](SECURITY.md) for details.

---

## Optional BYOK / local Ollama & voice STT

10 core desktop tools require no API keys. `winglide_fast_loop` requires a configured vision provider: local Ollama or a third-party service with your own key.

```powershell
$env:WINGLIDE_PROVIDER = "ollama"
$env:WINGLIDE_LOCAL_ONLY = "1"
$env:OLLAMA_HOST = "http://127.0.0.1:11434"
$env:WINGLIDE_OLLAMA_MODEL = "qwen2.5vl:7b"
```

`WINGLIDE_LOCAL_ONLY=1` blocks CLI execution and remote providers, restricting vision requests to loopback Ollama or a configured loopback OpenAI-compatible endpoint. Otherwise hosted STT can receive audio, and hosted vision providers can receive desktop images, UI legends and goals. CLI prompts are passed as process arguments; local CLIs use their own login and may contact their providers.

The server must inherit these settings. Restart the GUI client from this shell or set its MCP server environment explicitly. Offline Windows Speech needs no `WINGLIDE_STT_URL`; a loopback STT endpoint is optional. Local-only does not govern the MCP client's own data handling.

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
| `winglide_overlay` | Draw curved Coach arrows, rings, boxes, callouts, or radar highlights with capture exclusion requested by default |
| `winglide_run_script` | Run zero-network / zero-filesystem Rhai recipes (4-slot SHA-256 `LoopGuard`) and `APP.md` playbooks |
| `winglide_fast_loop` | Closed-loop DXGI dirty-rect 1:1 ROI visual loop via BYOK API or local Ollama |
| `winglide_status` | Read trust mode, bound window, human-yield / Double-`Esc` state, and BYOK status |

## App Playbooks (`APP.md`)

WinGlide stores per-app notes in `%LOCALAPPDATA%\winglide\playbooks\app\<exe>__<class>\APP.md` and saved Rhai scripts alongside it in `recipes/<id>.json` (rejecting detected tokens and email addresses in notes and scripts). See [`playbooks/examples/`](playbooks/examples/) for `Notepad`, `Calculator`, and `Excel`.

## Uninstall

Close active WinGlide sessions, then preview or remove client registrations:

```powershell
.\winglide.exe uninstall all --dry-run
.\winglide.exe uninstall all
```

Uninstall removes only WinGlide entries and creates a `.bak` backup before editing each changed configuration. Remove any Claude Desktop `.mcpb` extension separately in Claude Desktop.

After reviewing local playbooks and captures, optionally delete `%LOCALAPPDATA%\winglide`, `%TEMP%\winglide` and `winglide.exe`.

## Code Signing & Build Provenance

Every release includes GitHub Sigstore Build Provenance from the [release workflow](.github/workflows/release.yml) and `SHA256SUMS.txt`. Verify before renaming (or substitute `winglide.exe` afterward):

```powershell
gh attestation verify winglide-win32-x64.exe --repo Lkkisme/winglide
```

Windows binaries are currently unsigned, so Windows SmartScreen may show an unknown-publisher prompt. Verify releases using GitHub Sigstore Build Provenance and the published `SHA256SUMS.txt`. See the [Code Signing & Privacy Policy](SECURITY.md#code-signing-policy).

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.