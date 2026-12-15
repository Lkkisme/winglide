# Security & Safety Architecture

WinGlide is a strictly local, standard-privilege Windows desktop automation tool built on documented Windows OS APIs.

## Built-In Safety Design

1. **Documented Windows APIs & Standard User Privileges**
   - WinGlide interacts with Windows applications through official UI Automation, `PrintWindow` / Windows Graphics Capture / DXGI, Direct2D, WASAPI, and standard OS input APIs at standard user privileges.
   - When passwords, 2FA prompts, or human verification steps appear, WinGlide pauses for the user.
2. **Human-First Trust Tiers**
   - **`guide` mode**: Draws visual Coach arrows and callouts only — all input and mutating script verbs are blocked.
   - **`review` mode (default)**: High-risk actions (`delete`, `send`, `pay`, `submit`, system settings) pause behind a fail-closed confirmation overlay (`Enter` approves; `Esc`, mouse movement, or timeout cancels).
   - **`auto` mode**: Operates within bound desktop windows with an always-on **Double-`Esc` kill switch**, `< 30 ms` **mouse/keyboard human yield**, and **`Alt+Q` Revision Fence** that discards stale in-flight responses.
   - **`--read-only` flag**: Disables all mutating MCP tools and Rhai script verbs at startup.
3. **Sandboxed Script Replay**
   - Local workflow replay uses `rhai` compiled with `no_module` and `no_custom_syntax` inside `#![forbid(unsafe_code)]`, with zero filesystem, network, or process APIs and a 4-slot state-fingerprint loop breaker.
4. **Zero Telemetry & User-Configured Endpoints Only**
   - WinGlide includes zero analytics or telemetry. Optional visual/STT requests go solely to endpoints explicitly configured by the user (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `GROQ_API_KEY`, `WINGLIDE_STT_URL`, or local `OLLAMA_HOST`).
5. **Clipboard History Privacy**
   - Transactional paste marks clipboard entries with `ExcludeClipboardContentFromMonitorProcessing` and `CanIncludeInClipboardHistory = 0` and restores the previous clipboard afterward so automated text stays out of Windows `Win+V` history.
6. **Input Hook Scope**
   - `winglide orb` uses official `RegisterHotKey` only and installs zero global keyboard/mouse hooks.
   - The live MCP server (`winglide --stdio`) installs `WH_KEYBOARD_LL` and `WH_MOUSE_LL` strictly for the Double-`Esc` kill switch and `< 30 ms` physical mouse-yield. Keystrokes are never recorded, buffered, written to disk, or transmitted over the network; `--dry-run` installs zero hooks.

## Code Signing Policy

- **Build Pipeline**: Official release binaries are built exclusively from immutable Git tags by GitHub Actions (`.github/workflows/release.yml`) and attested with GitHub Sigstore Build Provenance.
- **Privacy Policy**: This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.
- **Project Governance**: Maintainer, committer, and release approver: `@Lkkisme`. Free Windows Authenticode code signing via [SignPath.io](https://signpath.io/) with certificate by [SignPath Foundation](https://signpath.org/).

## Reporting a Vulnerability

Please report security issues privately via GitHub Security Advisories on this repository rather than opening a public issue.
