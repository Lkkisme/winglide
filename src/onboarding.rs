//! 30-second client setup (`winglide init`), environment diagnostics (`winglide doctor`),
//! and 10-second zero-API-key interactive Windows sandbox showcase (`winglide demo`).

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::byok_client::ByokEndpointConfig;
use crate::capture_uia::WindowManager;
use crate::input::{DpiTransform, InputArbiter};
use crate::overlay::{
    set_demo_visible_in_capture, OverlayController, OverlayRequest, OverlayShape, TakeoverHudGuard,
};
use crate::steer_bar::{SteerChannel, SteerMessage};
use crate::types::{WinglideError, WinglideResult};

#[derive(Debug, Clone)]
pub struct InitTarget {
    pub name: String,
    pub path: PathBuf,
    pub format: ConfigFormat,
    /// Optional marker directory confirming the client is actually installed (used when `path`
    /// lives directly inside `%USERPROFILE%`, which always exists).
    pub installed_marker: Option<PathBuf>,
}

impl InitTarget {
    pub fn is_detected_installed(&self) -> bool {
        if self.path.is_file() {
            return true;
        }
        if let Some(ref marker) = self.installed_marker {
            return marker.is_dir();
        }
        self.path.parent().is_some_and(Path::is_dir)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFormat {
    JsonMcpServers,
    JsonVsCodeServers,
    TomlCodex,
}

/// Discovers standard + Microsoft Store MSIX sandboxed MCP host configuration files.
pub fn discover_init_targets(which: &str) -> WinglideResult<Vec<InitTarget>> {
    let sel = which.trim().to_ascii_lowercase();
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let localappdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let userprofile = std::env::var("USERPROFILE").unwrap_or_default();

    let mut targets = Vec::new();
    let want = |k: &str| sel.is_empty() || sel == "all" || sel == k;

    if want("claude") || want("claude-desktop") {
        // 1. Standard Win32 installer Claude Desktop path
        if !appdata.is_empty() {
            targets.push(InitTarget {
                name: "Claude Desktop (Standard)".into(),
                path: PathBuf::from(&appdata)
                    .join("Claude")
                    .join("claude_desktop_config.json"),
                format: ConfigFormat::JsonMcpServers,
                installed_marker: None,
            });
        }
        // 2. Microsoft Store MSIX sandboxed Claude Desktop path (`%LOCALAPPDATA%\Packages\Claude_*\...`)
        if !localappdata.is_empty() {
            let pkg_root = PathBuf::from(&localappdata).join("Packages");
            if let Ok(rd) = std::fs::read_dir(&pkg_root) {
                for ent in rd.flatten() {
                    let fname = ent.file_name().to_string_lossy().to_string();
                    if fname.starts_with("Claude_") {
                        targets.push(InitTarget {
                            name: format!("Claude Desktop (MSIX {fname})"),
                            path: ent
                                .path()
                                .join("LocalCache")
                                .join("Roaming")
                                .join("Claude")
                                .join("claude_desktop_config.json"),
                            format: ConfigFormat::JsonMcpServers,
                            installed_marker: Some(ent.path()),
                        });
                    }
                }
            }
        }
    }

    if want("claude-code") && !userprofile.is_empty() {
        targets.push(InitTarget {
            name: "Claude Code CLI".into(),
            path: PathBuf::from(&userprofile).join(".claude.json"),
            format: ConfigFormat::JsonMcpServers,
            installed_marker: Some(PathBuf::from(&userprofile).join(".claude")),
        });
    }

    if want("codex") && !userprofile.is_empty() {
        targets.push(InitTarget {
            name: "OpenAI Codex CLI".into(),
            path: PathBuf::from(&userprofile).join(".codex").join("config.toml"),
            format: ConfigFormat::TomlCodex,
            installed_marker: None,
        });
    }

    if want("cursor") && !userprofile.is_empty() {
        targets.push(InitTarget {
            name: "Cursor".into(),
            path: PathBuf::from(&userprofile).join(".cursor").join("mcp.json"),
            format: ConfigFormat::JsonMcpServers,
            installed_marker: None,
        });
    }

    if want("vscode") && !appdata.is_empty() {
        targets.push(InitTarget {
            name: "VS Code".into(),
            path: PathBuf::from(&appdata)
                .join("Code")
                .join("User")
                .join("mcp.json"),
            format: ConfigFormat::JsonVsCodeServers,
            installed_marker: None,
        });
    }

    if targets.is_empty() {
        return Err(WinglideError::InvalidArgument(format!(
            "unknown init target '{which}'; expected all|claude|claude-code|codex|cursor|vscode"
        )));
    }
    Ok(targets)
}

pub fn merge_json_mcp_config(
    existing_raw: Option<&str>,
    exe_path: &str,
    root_key: &str,
) -> WinglideResult<String> {
    let mut doc: Value = match existing_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => serde_json::from_str(raw).map_err(|e| {
            WinglideError::SerializationError(format!("existing JSON config is invalid: {e}"))
        })?,
        None => json!({}),
    };
    let obj = doc.as_object_mut().ok_or_else(|| {
        WinglideError::SerializationError("root JSON config must be an object".into())
    })?;
    let servers = obj
        .entry(root_key.to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| {
            WinglideError::SerializationError(format!("'{root_key}' must be a JSON object"))
        })?;
    servers.insert(
        "winglide".to_string(),
        json!({
            "command": exe_path,
            "args": ["--stdio"]
        }),
    );
    serde_json::to_string_pretty(&doc)
        .map_err(|e| WinglideError::SerializationError(e.to_string()))
}

fn strip_toml_inline_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return line[..idx].trim(),
                _ => {}
            }
        }
    }
    line.trim()
}

pub fn merge_codex_toml_config(existing_raw: Option<&str>, exe_path: &str) -> String {
    let escaped = exe_path.replace('\\', "\\\\");
    let block = format!(
        "\n[mcp_servers.winglide]\ncommand = \"{escaped}\"\nargs = [\"--stdio\"]\n"
    );
    let base = existing_raw.unwrap_or("");
    let mut out = String::new();
    let mut skipping = false;
    for line in base.lines() {
        let header = strip_toml_inline_comment(line);
        let is_table_header = header.starts_with('[') && header.ends_with(']');
        if is_table_header {
            let inner = header.trim_matches(|c| c == '[' || c == ']').trim();
            if inner == "mcp_servers.winglide" || inner.starts_with("mcp_servers.winglide.") {
                skipping = true;
                continue;
            }
            if skipping {
                skipping = false;
            }
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if out.trim().is_empty() {
        block.trim_start().to_string()
    } else {
        format!("{}{}", out.trim_end(), block)
    }
}

pub fn run_init(which: &str, dry_run: bool) -> WinglideResult<Value> {
    let exe = std::env::current_exe()
        .map_err(|e| WinglideError::IoError(format!("resolve current_exe: {e}")))?
        .to_string_lossy()
        .to_string();
    let targets = discover_init_targets(which)?;
    let mut updated = Vec::new();
    for t in targets {
        let exists = t.path.is_file();
        // When `which == "all"`, only configure detected installed hosts unless explicitly named.
        if (which.is_empty() || which.eq_ignore_ascii_case("all")) && !t.is_detected_installed() {
            continue;
        }
        let existing = if exists {
            Some(
                std::fs::read_to_string(&t.path)
                    .map_err(|e| WinglideError::IoError(format!("read {}: {e}", t.path.display())))?,
            )
        } else {
            None
        };
        let next = match t.format {
            ConfigFormat::JsonMcpServers => {
                merge_json_mcp_config(existing.as_deref(), &exe, "mcpServers")?
            }
            ConfigFormat::JsonVsCodeServers => {
                merge_json_mcp_config(existing.as_deref(), &exe, "servers")?
            }
            ConfigFormat::TomlCodex => merge_codex_toml_config(existing.as_deref(), &exe),
        };
        if !dry_run {
            if let Some(parent) = t.path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    WinglideError::IoError(format!("create dir {}: {e}", parent.display()))
                })?;
            }
            if exists {
                let bak = t.path.with_extension("bak");
                std::fs::copy(&t.path, &bak).map_err(|e| {
                    WinglideError::IoError(format!(
                        "backup {} -> {}: {e}",
                        t.path.display(),
                        bak.display()
                    ))
                })?;
            }
            std::fs::write(&t.path, next.as_bytes()).map_err(|e| {
                WinglideError::IoError(format!("write {}: {e}", t.path.display()))
            })?;
        }
        updated.push(json!({
            "client": t.name,
            "path": t.path.to_string_lossy(),
            "dry_run": dry_run,
            "backup_created": exists && !dry_run,
        }));
    }
    Ok(json!({
        "ok": true,
        "executable": exe,
        "configured_count": updated.len(),
        "clients": updated,
    }))
}

pub fn run_doctor() -> WinglideResult<Value> {
    let exe_path = std::env::current_exe().ok();
    let exe_size_bytes = exe_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());
    let dpi = DpiTransform::from_system();
    let wm = WindowManager::new();
    let win_count = wm.list_windows().map(|v| v.len()).unwrap_or(0);
    let elevated = WindowManager::is_current_process_elevated();
    let byok = ByokEndpointConfig::from_env(None, None, None)
        .ok()
        .map(|c| {
            json!({
                "configured": true,
                "provider": c.provider.as_str(),
                "model": c.model,
            })
        })
        .unwrap_or_else(|| json!({ "configured": false }));
    let discovered = discover_init_targets("all").unwrap_or_default();
    let installed_clients: Vec<String> = discovered
        .into_iter()
        .filter(|t| t.is_detected_installed())
        .map(|t| format!("{} ({})", t.name, t.path.display()))
        .collect();

    Ok(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "executable": exe_path.map(|p| p.to_string_lossy().to_string()),
        "binary_size_mb": exe_size_bytes.map(|b| ((b as f64) / (1024.0 * 1024.0) * 100.0).round() / 100.0),
        "virtual_desktop": {
            "x": dpi.virtual_origin_x,
            "y": dpi.virtual_origin_y,
            "width": dpi.virtual_width,
            "height": dpi.virtual_height,
        },
        "visible_windows": win_count,
        "elevated": elevated,
        "byok": byok,
        "detected_mcp_clients": installed_clients,
    }))
}

/// 10-second ZERO-API-KEY, ZERO-NETWORK interactive Win32 sandbox demonstration.
/// Showcases:
/// 1. Glowing anti-aliased Coach arrow + collision-avoided labels (`Guide` mode)
/// 2. True zero-focus background text entry into a live Win32 sandbox window
/// 3. `Alt+Q` mid-flight Revision Fence discarding a stale in-flight decision
/// 4. `900ms` Amber takeover warning HUD (wiggle mouse to see instant Emerald human yield!)
pub fn run_demo(dry_run: bool, demo_visible_in_capture: bool) -> WinglideResult<Value> {
    set_demo_visible_in_capture(demo_visible_in_capture);
    let arbiter = std::sync::Arc::new(InputArbiter::new());
    arbiter.start_hooks(dry_run);

    // Step 3 verification works both headless (`--dry-run`) and live!
    let steer = SteerChannel::in_memory(Some(std::sync::Arc::clone(&arbiter)));
    let rev_before = steer.current_rev();
    steer.apply_message(SteerMessage::EditingStarted);
    let blocked_while_editing = !steer.allow_dispatch_for_rev(rev_before);
    steer.apply_message(SteerMessage::Committed {
        text: "Switch Save -> Export CSV".into(),
    });
    let stale_reply_discarded = !steer.allow_dispatch_for_rev(rev_before);
    if !(blocked_while_editing && stale_reply_discarded) {
        return Err(WinglideError::PlatformError(format!(
            "revision fence self-check failed (blocked_while_editing={blocked_while_editing}, stale_reply_discarded={stale_reply_discarded})"
        )));
    }
    let revision_fence = json!({
        "blocked_while_editing": blocked_while_editing,
        "stale_reply_discarded": stale_reply_discarded,
        "rev_after": steer.current_rev(),
    });

    if dry_run {
        return Ok(json!({
            "ok": true,
            "mode": "demo_dry_run",
            "demo_visible_in_capture": demo_visible_in_capture,
            "stages": [
                "white_glass_orb_ready",
                "coach_overlay_ready",
                "background_win32_sandbox_ready",
                "revision_fence_verified",
                "takeover_guard_ready"
            ],
            "revision_fence": revision_fence,
        }));
    }

    #[cfg(windows)]
    {
        win_demo::run_live_sandbox_demo(&arbiter, demo_visible_in_capture, revision_fence)
    }
    #[cfg(not(windows))]
    {
        Err(WinglideError::PlatformError(
            "live interactive demo requires Windows (use --dry-run on non-Windows)".into(),
        ))
    }
}

#[cfg(windows)]
mod win_demo {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowRect,
        PeekMessageW, RegisterClassW, SendMessageW, ShowWindow, TranslateMessage, MSG, PM_REMOVE,
        SW_SHOWNOACTIVATE, WM_SETTEXT, WNDCLASSW, WS_BORDER, WS_CHILD,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn demo_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn run_live_sandbox_demo(
        arbiter: &std::sync::Arc<InputArbiter>,
        demo_visible: bool,
        revision_fence: Value,
    ) -> WinglideResult<Value> {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_t = std::sync::Arc::clone(&stop);
        let (tx, rx) = mpsc::channel::<(u64, u64, (i32, i32, i32, i32))>();

        let win_thread = std::thread::spawn(move || unsafe {
            let _dpi_guard = crate::capture_uia::ThreadPmv2DpiGuard::enter();
            let cls = wide("WinGlideDemoSandboxWindow");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(demo_wnd_proc),
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let title = wide("WinGlide Sandbox (Zero-Focus Background Target)");
            let Ok(hwnd) = CreateWindowExW(
                Default::default(),
                PCWSTR(cls.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                140,
                140,
                560,
                320,
                None,
                None,
                None,
                None,
            ) else {
                return;
            };
            let edit_cls = wide("EDIT");
            let init_txt = wide("Waiting for zero-focus background automation...");
            let edit_hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(edit_cls.as_ptr()),
                PCWSTR(init_txt.as_ptr()),
                WS_CHILD | WS_VISIBLE | WS_BORDER,
                24,
                32,
                490,
                110,
                hwnd,
                None,
                None,
                None,
            )
            .unwrap_or_default();

            let btn_cls = wide("BUTTON");
            let btn_txt = wide("Export CSV");
            let _btn_hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(btn_cls.as_ptr()),
                PCWSTR(btn_txt.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                24,
                168,
                150,
                38,
                hwnd,
                None,
                None,
                None,
            );

            // Show WITHOUT stealing focus from the user's terminal/editor!
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let mut rc = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rc);
            let _ = tx.send((
                hwnd.0 as u64,
                edit_hwnd.0 as u64,
                (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top),
            ));

            let mut msg = MSG::default();
            while !stop_t.load(Ordering::Acquire) {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(16));
            }
            let _ = DestroyWindow(hwnd);
        });

        let (hwnd_raw, edit_raw, (wx, wy, ww, wh)) = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| WinglideError::PlatformError("demo sandbox window failed to start".into()))?;

        let overlay = OverlayController::new();

        // Stage 1: Glowing Cyan Coach Arrow + Collision-Avoided Labels
        println!("[1/4] Guide Mode: Glowing anti-aliased Coach overlay (capture_visible={demo_visible})...");
        overlay.draw(
            OverlayRequest {
                shapes: vec![
                    OverlayShape::RectBox {
                        x: (wx + 24) as f32,
                        y: (wy + 58) as f32,
                        width: 490.0,
                        height: 110.0,
                        color: "#2563EB".into(),
                        stroke_width: 3.5,
                        label: Some("1. Zero-Focus Input Field".into()),
                    },
                    OverlayShape::Arrow {
                        x1: (wx + ww + 60) as f32,
                        y1: (wy + 120) as f32,
                        x2: (wx + 190) as f32,
                        y2: (wy + 205) as f32,
                        color: "#2563EB".into(),
                        stroke_width: 4.0,
                        label: Some("2. Export CSV Action".into()),
                    },
                ],
                banner: Some("WinGlide Demo [1/4] · Glowing Vector Coach (Zero Clicks)".into()),
                ttl_ms: 2_600,
                dismissible: true,
            },
            false,
        );
        std::thread::sleep(Duration::from_millis(2_200));

        // Stage 2: Zero-Focus Background Typing (cursor & user foreground untouched!)
        println!("[2/4] Zero-Focus Background Typing: Watch the Sandbox update while your mouse stays free...");
        overlay.draw(
            OverlayRequest {
                shapes: vec![OverlayShape::RectBox {
                    x: wx as f32,
                    y: wy as f32,
                    width: ww as f32,
                    height: wh as f32,
                    color: "#2563EB".into(),
                    stroke_width: 3.0,
                    label: Some("Background Control Active".into()),
                }],
                banner: Some("WinGlide Demo [2/4] · Typing in Background (Your Mouse Is Free!)".into()),
                ttl_ms: 2_600,
                dismissible: false,
            },
            false,
        );
        let steps = [
            "WinGlide writing in background...",
            "WinGlide writing in background... your mouse was NEVER stolen!",
            "WinGlide verified: Export CSV ready (0 focus stolen, 0 API keys).",
        ];
        for text in steps {
            let wtxt = wide(text);
            unsafe {
                let _ = SendMessageW(
                    HWND(edit_raw as *mut _),
                    WM_SETTEXT,
                    WPARAM(0),
                    LPARAM(wtxt.as_ptr() as isize),
                );
            }
            std::thread::sleep(Duration::from_millis(750));
        }

        // Stage 3: Alt+Q Mid-Flight Revision Fence visualization
        println!("[3/4] Alt+Q Revision Fence: Discarding stale in-flight decision on live user redirect...");
        overlay.draw(
            OverlayRequest {
                shapes: vec![OverlayShape::Callout {
                    x: (wx + 40) as f32,
                    y: (wy + wh + 18) as f32,
                    text: "Alt+Q Revision Fence: rev 1 -> rev 2 (stale reply dropped 100%)".into(),
                    color: "#10B981".into(),
                }],
                banner: Some("WinGlide Demo [3/4] · Alt+Q Revision Fence Protected".into()),
                ttl_ms: 2_200,
                dismissible: false,
            },
            false,
        );
        std::thread::sleep(Duration::from_millis(2_000));
        overlay.clear();

        // Stage 4: 900ms Amber Takeover Countdown (move mouse -> instant Emerald yield!)
        println!("[4/4] 900ms Takeover Guard: Move your mouse during the amber countdown to cancel in <30ms!");
        let yielded = match TakeoverHudGuard::arm_with_countdown(
            arbiter,
            "WinGlide Sandbox",
            0,
            1_400,
            false,
        ) {
            Ok(_guard) => {
                std::thread::sleep(Duration::from_millis(450));
                false
            }
            Err(WinglideError::UserTakeoverActive(_)) => true,
            Err(e) => return Err(e),
        };

        stop.store(true, Ordering::Release);
        let _ = win_thread.join();

        println!(
            "Demo complete! (human_yielded={yielded}, double_esc_latched={})",
            arbiter.is_hard_stopped()
        );
        Ok(json!({
            "ok": true,
            "mode": "demo_live",
            "sandbox_hwnd": hwnd_raw,
            "human_yielded_during_countdown": yielded,
            "double_esc_latched": arbiter.is_hard_stopped(),
            "revision_fence": revision_fence,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_json_mcp_config_preserves_existing_servers() {
        let prev = r#"{"mcpServers":{"playwright":{"command":"npx","args":["@playwright/mcp"]}}}"#;
        let next = merge_json_mcp_config(Some(prev), r"C:\Tools\winglide.exe", "mcpServers").unwrap();
        let val: Value = serde_json::from_str(&next).unwrap();
        assert_eq!(val["mcpServers"]["playwright"]["command"], "npx");
        assert_eq!(val["mcpServers"]["winglide"]["command"], r"C:\Tools\winglide.exe");
        assert_eq!(val["mcpServers"]["winglide"]["args"][0], "--stdio");
    }

    #[test]
    fn merge_codex_toml_updates_idempotently() {
        let prev = "model = \"gpt-5\"\n\n[mcp_servers.winglide] # desktop agent\ncommand = \"old.exe\"\nargs = []\n\n[mcp_servers.playwright] # web agent\ncommand = \"npx\"\n";
        let next = merge_codex_toml_config(Some(prev), r"C:\Tools\winglide.exe");
        assert!(
            next.contains("[mcp_servers.playwright] # web agent"),
            "trailing comment on following header must not wipe user config: {next}"
        );
        assert!(next.contains("command = \"npx\""));
        assert!(next.contains(r#"command = "C:\\Tools\\winglide.exe""#));
        assert_eq!(next.matches("[mcp_servers.winglide]").count(), 1);
    }

    #[test]
    fn demo_dry_run_verifies_revision_fence_zero_network() {
        let out = run_demo(true, false).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["revision_fence"]["blocked_while_editing"], true);
        assert_eq!(out["revision_fence"]["stale_reply_discarded"], true);
    }
}
