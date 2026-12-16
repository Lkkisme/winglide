# Security & Safety Architecture

WinGlide runs locally at standard Windows user privileges. Optional vision and transcription features can contact configured network providers.

## Built-In Safety Design

1. **Documented Windows APIs & Standard User Privileges**
   - WinGlide interacts with Windows applications through official UI Automation, `PrintWindow` / Windows Graphics Capture / DXGI, Direct2D, WASAPI, and standard OS input APIs at standard user privileges.
   - WinGlide refuses to write into detected UI Automation password controls (`IsPassword`) and requires manual human entry. Arbitrary foreground keyboard targets and custom-rendered fields cannot always be classified. In `winglide_fast_loop`, pausing for 2FA or CAPTCHA depends on the configured vision model signaling `human_gate` and on human supervision. Detection is not guaranteed.
2. **Human-First Trust Tiers**
   - **`guide`** allows observation and visual guidance but blocks mutating desktop actions.
   - **`review` (default)** confirms every `launch_bg` and recognized high-risk actions, including export and overwrite labels. `Enter` approves; cancellation, timeout or missing approval prevents execution. Label recognition is not exhaustive.
   - **`auto`** permits autonomous actions subject to remaining safeguards.
   - **`--read-only`** blocks mutating desktop operations. Both read-only and Guide leave minimized windows minimized during snapshots and change polling.
   - **Double-`Esc`** latches an emergency stop. The agent cannot reset it. Restart the MCP server after human review to resume.
3. **Sandboxed Script Replay**
   - Local workflow replay uses `rhai` compiled with `no_module` and `no_custom_syntax` inside `#![forbid(unsafe_code)]`, with zero filesystem, network, or process APIs and a 4-slot state-fingerprint loop breaker.
4. **Zero Telemetry & Voice Routing**
   - WinGlide bundles no analytics or telemetry. The orb can discover models on loopback Ollama when opening the Brain menu or selecting an executor. Auto can send requests to a configured visual provider or an installed, signed-in Codex or Claude CLI. CLI prompts are process arguments; the CLI uses its own login and may contact its provider. Choose Steer Only to prevent standalone execution.
5. **Clipboard History Privacy**
   - Transactional paste marks clipboard entries with `ExcludeClipboardContentFromMonitorProcessing` and `CanIncludeInClipboardHistory = 0` and restores your previous plain-text clipboard content afterward so automated text stays out of Windows `Win+V` history.
6. **Input Hook Scope**
   - Orb recording uses `RegisterHotKey` and checks release only while a press is pending. It installs no recording hooks. In-process live automation requires the same emergency-stop and human-yield hooks as the server.
   - Live `winglide --stdio` and `winglide demo` install `WH_KEYBOARD_LL` and `WH_MOUSE_LL` for Double-`Esc` emergency stop, human-input yield and confirmation keys. Hook keystrokes are never logged or transmitted. `--dry-run` installs no hooks.

## Privacy & Data Handling

WinGlide bundles no analytics or telemetry. Screenshots, UIA legends and tool responses may contain sensitive application information. Snapshot images are delivered in memory to the requesting MCP client by default. `save_image:true` or `WINGLIDE_SAVE_CAPTURES=1` also saves JPEGs in `%TEMP%\winglide\captures`; `save_image:false` overrides that preference.

Playbooks are stored under `%LOCALAPPDATA%\winglide\playbooks`. Initialization and uninstall can create `.bak` copies of client configurations. Protect backups like the originals. Review [manual cleanup instructions](README.md#uninstall) before deleting local data.

Set `WINGLIDE_LOCAL_ONLY=1` and `WINGLIDE_PROVIDER=ollama` for local Ollama. Local-only also supports an explicitly configured loopback OpenAI-compatible `WINGLIDE_BASE_URL` instead of Ollama. Local-only blocks remote providers and CLI execution. Without a configured STT endpoint in this mode, Windows Speech runs offline. Force native SAPI 5 with `WINGLIDE_STT_PROVIDER=windows`. SAPI uses a unique temporary WAV deleted when transcription finishes or fails. Transcript logging to stdout requires `WINGLIDE_LOG_TRANSCRIPTS=1`. A server-set `WINGLIDE_PROVIDER` cannot be changed by an MCP caller.

Third-party vision endpoints can receive screenshots, control descriptions, goals and relevant interaction history. Transcription providers can receive audio. Provider and MCP client privacy policies apply independently: local-only does not control what the connected client does with tool responses.

## Code Signing Policy

Windows release binaries are currently unsigned. GitHub Actions builds the release artifacts and provides GitHub Sigstore Build Provenance. Verify the downloaded artifacts using their provenance attestations and the published `SHA256SUMS.txt` checksums.

- Project maintainer: @Lkkisme
- Release reviewer: @Lkkisme
- Release approver: @Lkkisme

## Reporting a Vulnerability

Please report security issues privately via GitHub Security Advisories on this repository rather than opening a public issue.
