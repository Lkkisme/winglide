---
name: winglide
description: Install and configure WinGlide, a standalone ~3.9 MiB Rust Windows 10/11 desktop automation MCP server with UI Automation background control, visual Guide arrows (capture exclusion requested by default), DXGI dirty-rect 1:1 crops, and a translucent liquid-glass voice orb.
---

# WinGlide — Agent Installation & Usage Guide (Windows 10/11)

Install and connect **WinGlide** (`Lkkisme/winglide`) for your user in under 30 seconds — zero Python, zero Node.js, zero Electron.

## 1. Download & Verify Latest Release

Detect CPU architecture (`x64` or `arm64`) and download the latest standalone binary + checksums from GitHub Releases into `%LOCALAPPDATA%\WinGlide\winglide.exe`:

```powershell
$arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "x64" }
$dir = Join-Path $env:LOCALAPPDATA "WinGlide"
New-Item -ItemType Directory -Path $dir -Force | Out-Null
$base = "https://github.com/Lkkisme/winglide/releases/latest/download"
Invoke-WebRequest -Uri "$base/winglide-win32-$arch.exe" -OutFile (Join-Path $dir "winglide.exe")
Invoke-WebRequest -Uri "$base/SHA256SUMS.txt" -OutFile (Join-Path $dir "SHA256SUMS.txt")

# Verify SHA-256 checksum
$expected = (Get-Content (Join-Path $dir "SHA256SUMS.txt") | Select-String "winglide-win32-$arch\.exe").ToString().Split()[0].ToLower()
$actual = (Get-FileHash (Join-Path $dir "winglide.exe") -Algorithm SHA256).Hash.ToLower()
if ($actual -ne $expected) { throw "SHA-256 mismatch: expected $expected, got $actual" }
Write-Host "Verified WinGlide SHA-256: $actual"
```

Optional Sigstore provenance verification (if `gh` CLI is installed):

```powershell
gh attestation verify (Join-Path $dir "winglide.exe") --repo Lkkisme/winglide
```

## 2. Register with Installed MCP Clients

`winglide init all` automatically detects Claude Desktop (standard & MSIX), Claude Code (`~/.claude.json`), OpenAI Codex CLI (`~/.codex/config.toml`), Cursor (`~/.cursor/mcp.json`), and VS Code (`%APPDATA%\Code\User\mcp.json`), creating `.bak` backups before editing:

```powershell
& (Join-Path $env:LOCALAPPDATA "WinGlide\winglide.exe") init all
& (Join-Path $env:LOCALAPPDATA "WinGlide\winglide.exe") doctor
```

To install into a single client only, pass `claude`, `claude-code`, `codex`, `cursor`, or `vscode` instead of `all`.

## 3. Core MCP Workflow Rules

1. **Prefer background binding first**: Call `winglide_windows(action="list")` -> `winglide_windows(action="bind_bg", hwnd=...)` -> `winglide_snapshot(format="compact")` -> `winglide_click` / `winglide_type` / `winglide_scroll_hotkey`.
2. **Respect Trust Modes**: Default mode is `review` (prompts the user with `Enter` confirmation for launches and high-risk labels like Delete/Pay/Export/Overwrite). Use `mode="guide"` when you only want to draw Coach arrows (capture exclusion requested by default) showing the user where to click.
3. **Never touch passwords**: WinGlide refuses detected password fields (`IsPassword` / masked bullets); ask the user to enter credentials manually.
4. **Optional voice steering**: `winglide orb` lives in the Windows system tray. Tap `Alt+Q` once to start listening, tap again to stop and send, or press `Esc` to cancel. With voice transcription configured, it steers an active `winglide_fast_loop` session hands-free.
5. **Clean uninstall**: Run `winglide uninstall all` to remove only WinGlide entries from client configs (creating a `.bak` backup before editing).
