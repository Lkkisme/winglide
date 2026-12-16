//! Pure-Rust stdio JSON-RPC 2.0 MCP server exposing 11 desktop-native `winglide_*` tools.
//!
//! Safety & architecture invariants:
//! - Universal official Windows control: operates any Windows app (Excel, Chrome, Edge, WeChat,
//!   VS Code, Explorer, Notepad, CAD, etc.) through official Win32 UI Automation,
//!   PrintWindow/WGC/DXGI, and standard OS input.
//! - Default `TrustMode::Review`: high-risk actions require explicit fail-closed Enter confirmation.
//! - `--read-only` physically blocks every mutating desktop action and mutating Rhai verb.
//! - Zero background threads until actually needed (hooks start lazily on live server startup;
//!   `SteerChannel` Named Pipe exists strictly during `winglide_fast_loop`).

use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bg_desktop::{
    capture_window_background_with_options, describe_window, exe_basename_stem, foreground_and_cursor,
    is_live_window, launch_app_background, query_process_image_path, BgActionOutcome,
    BgWindowBinding, DeliveryMode, ForegroundRestoreGuard, UiaBackgroundActor,
};
use crate::byok_client::{
    parse_fast_step_action, post_byok_fast_turn, ByokEndpointConfig, FastMicroEpochSession,
    FastTurnInput,
};
use crate::capture_uia::{dxgi_probe_change, ScreenCapturer, UiaSnapshotter, WindowManager};
use crate::clipboard::{transactional_paste, Win32ClipboardBackend};
use crate::input::{DesktopInput, DpiTransform, InputArbiter};
use crate::overlay::{
    confirm_high_risk_action, parse_takeover_warn_ms, OverlayController, OverlayRequest,
    OverlayShape, TakeoverHudGuard, DEFAULT_HIGH_RISK_CONFIRM_MS,
};
use crate::playbook::{
    default_playbooks_root, desktop_target_key, load_playbook_bundle, load_recipe,
    record_recipe_verified_run, save_app_md_checked, save_recipe_checked,
};
use crate::script_sandbox::{run_sandbox_script, ScriptHostBridge};
use crate::snapshot_delta::{
    assign_stable_keys, compute_delta_payload_with_format, filter_and_rank_records, EpochSnapshot,
    LegendFormat, SnapshotFilter, SnapshotHistoryRing,
};
use crate::steer_bar::SteerChannel;
use crate::types::{
    collapse_ws_lower, now_epoch_ms, Rect, SomTag, TagNativeIdentity, TrustMode, WinglideError,
    WinglideResult,
};
use crate::vision_som::{ActionDiffGate, SomRenderer};

pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const SERVER_NAME: &str = "winglide";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_RETAINED_CAPTURES: usize = 24;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub dry_run: bool,
    pub read_only: bool,
    pub trust_mode: TrustMode,
    pub playbooks_root: Option<PathBuf>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            dry_run: false,
            read_only: false,
            trust_mode: TrustMode::Review,
            playbooks_root: None,
        }
    }
}

pub struct WinglideServer {
    cfg: ServerConfig,
    arbiter: Arc<InputArbiter>,
    input: DesktopInput,
    capturer: ScreenCapturer,
    uia: UiaSnapshotter,
    windows: WindowManager,
    overlay: OverlayController,
    bound_window: Option<BgWindowBinding>,
    history: SnapshotHistoryRing,
    last_tags: BTreeMap<u32, (SomTag, TagNativeIdentity)>,
    last_tags_hwnd: Option<u64>,
    last_viewport: Option<(Option<u64>, Rect)>,
    last_frame: Option<(Option<u64>, image::RgbaImage)>,
    last_som_frame: Option<(Option<u64>, image::RgbaImage)>,
    pending_mcp_image: Option<Vec<u8>>,
    standalone_endpoint: Option<ByokEndpointConfig>,
    capture_dir: PathBuf,
    playbooks_root: PathBuf,
}

impl WinglideServer {
    pub fn new(cfg: ServerConfig) -> Self {
        Self::with_arbiter(cfg, Arc::new(InputArbiter::new()))
    }

    pub(crate) fn with_arbiter(cfg: ServerConfig, arbiter: Arc<InputArbiter>) -> Self {
        arbiter.start_hooks(cfg.dry_run);
        let input = DesktopInput::new(cfg.dry_run);
        let capturer = ScreenCapturer::new(cfg.dry_run);
        let playbooks_root = cfg
            .playbooks_root
            .clone()
            .unwrap_or_else(default_playbooks_root);
        let capture_dir = std::env::temp_dir().join("winglide").join("captures");
        Self {
            cfg,
            arbiter,
            input,
            capturer,
            uia: UiaSnapshotter::new(2_500),
            windows: WindowManager::new(),
            overlay: OverlayController::new(),
            bound_window: None,
            history: SnapshotHistoryRing::new(),
            last_tags: BTreeMap::new(),
            last_tags_hwnd: None,
            last_viewport: None,
            last_frame: None,
            last_som_frame: None,
            pending_mcp_image: None,
            standalone_endpoint: None,
            capture_dir,
            playbooks_root,
        }
    }

    pub fn with_mock_windows(mut self, mock: Vec<crate::types::WindowInfo>) -> Self {
        self.windows = WindowManager::with_mock_windows(mock);
        self
    }

    pub fn arbiter(&self) -> &Arc<InputArbiter> {
        &self.arbiter
    }

    pub fn serve_stdio(&mut self) -> io::Result<()> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut out = io::BufWriter::new(stdout.lock());
        for line in stdin.lock().lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(resp) = self.handle_json_line(trimmed) {
                serde_json::to_writer(&mut out, &resp)?;
                out.write_all(b"\n")?;
                out.flush()?;
            }
        }
        Ok(())
    }

    pub fn handle_json_line(&mut self, line: &str) -> Option<Value> {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                }));
            }
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        if method.starts_with("notifications/") || id.is_none() {
            return None;
        }
        let id = id.unwrap_or(Value::Null);
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match self.dispatch_tool(name, &args) {
                    Ok(payload) => json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": { "content": self.response_content(payload), "isError": false }
                    }),
                    Err(err) => {
                        self.pending_mcp_image = None;
                        let payload = json!({
                            "ok": false, "error": err.to_string(), "error_kind": error_kind(&err),
                        });
                        json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": { "content": self.response_content(payload), "isError": true }
                        })
                    }
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };
        Some(resp)
    }

    pub fn dispatch_tool(&mut self, name: &str, args: &Value) -> WinglideResult<Value> {
        self.pending_mcp_image = None;
        match name {
            "winglide_windows" => self.tool_windows(args),
            "winglide_snapshot" => self.tool_snapshot(args, true),
            "winglide_click" => self.tool_click(args),
            "winglide_type" => self.tool_type(args),
            "winglide_scroll_hotkey" => self.tool_scroll_hotkey(args),
            "winglide_wait_change" => self.tool_wait_change(args),
            "winglide_pipeline" => self.tool_pipeline(args),
            "winglide_overlay" => self.tool_overlay(args),
            "winglide_run_script" => self.tool_run_script(args),
            "winglide_fast_loop" => self.tool_fast_loop(args, None),
            "winglide_status" => self.tool_status(),
            other => Err(WinglideError::InvalidArgument(format!(
                "unknown tool '{other}'"
            ))),
        }
    }

    fn ensure_live_hooks_ready(&self) -> WinglideResult<()> {
        if !self.cfg.dry_run && !self.arbiter.hooks_active() {
            return Err(WinglideError::PlatformError(
                "Emergency-stop and human-yield hooks failed to initialize; refusing live mutating action.".into(),
            ));
        }
        Ok(())
    }

    fn require_writable(&self, action: &str) -> WinglideResult<()> {
        if self.cfg.read_only {
            return Err(WinglideError::ReadOnlyBlocked(format!(
                "server started with --read-only; mutating action '{action}' is blocked"
            )));
        }
        if self.cfg.trust_mode == TrustMode::Guide {
            return Err(WinglideError::ReadOnlyBlocked(format!(
                "server is pinned to TrustMode::Guide; mutating action '{action}' is blocked"
            )));
        }
        if self.arbiter.is_hard_stopped() {
            return Err(WinglideError::UserTakeoverActive(
                "Double-Esc emergency stop is latched; restart the WinGlide MCP server after human review to resume".into(),
            ));
        }
        self.ensure_live_hooks_ready()
    }

    fn effective_trust_mode(&self, args: &Value) -> WinglideResult<TrustMode> {
        let rank = |m: TrustMode| match m {
            TrustMode::Guide => 0u8,
            TrustMode::Review => 1u8,
            TrustMode::Auto => 2u8,
        };
        if let Some(m) = args.get("mode").and_then(Value::as_str) {
            let requested = TrustMode::from_arg(m)?;
            // Monotonic trust narrowing only: per-call arguments may tighten safety (e.g.
            // Auto -> Review -> Guide) but can NEVER escalate past the server's configured ceiling.
            if rank(requested) > rank(self.cfg.trust_mode) {
                return Err(WinglideError::ReadOnlyBlocked(format!(
                    "server is pinned to TrustMode::{:?}; cannot escalate per-call mode to '{}'",
                    self.cfg.trust_mode,
                    requested.as_str()
                )));
            }
            return Ok(requested);
        }
        Ok(self.cfg.trust_mode)
    }

    fn check_high_risk_gate(
        &self,
        mode: TrustMode,
        explicit_risk: bool,
        label: &str,
        target_rect: Option<Rect>,
    ) -> WinglideResult<()> {
        if mode != TrustMode::Review {
            return Ok(());
        }
        let risky = explicit_risk || is_likely_high_risk_label(label);
        if !risky {
            return Ok(());
        }
        let approved = confirm_high_risk_action(
            &self.arbiter,
            label,
            target_rect,
            DEFAULT_HIGH_RISK_CONFIRM_MS,
            self.cfg.dry_run,
        )?;
        if !approved {
            return Err(WinglideError::UserTakeoverActive(
                "high-risk action was not confirmed (Review mode fails closed)".into(),
            ));
        }
        Ok(())
    }

    fn prune_capture_dir(&self) {
        let Ok(rd) = std::fs::read_dir(&self.capture_dir) else {
            return;
        };
        let mut entries: Vec<(u64, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let m = e
                    .metadata()
                    .ok()?
                    .modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?
                    .as_millis() as u64;
                Some((m, p))
            })
            .collect();
        if entries.len() <= MAX_RETAINED_CAPTURES {
            return;
        }
        entries.sort_by_key(|(m, _)| *m);
        let remove_n = entries.len().saturating_sub(MAX_RETAINED_CAPTURES);
        for (_, p) in entries.into_iter().take(remove_n) {
            let _ = std::fs::remove_file(p);
        }
    }

    fn response_content(&mut self, payload: Value) -> Vec<Value> {
        let mut content = vec![json!({ "type": "text", "text": payload.to_string() })];
        if let Some(jpeg) = self.pending_mcp_image.take() {
            content.push(json!({
                "type": "image", "mimeType": "image/jpeg",
                "data": base64::engine::general_purpose::STANDARD.encode(jpeg),
            }));
        }
        content
    }

    fn write_capture_jpeg(&self, prefix: &str, bytes: &[u8]) -> WinglideResult<String> {
        use std::io::Write;
        std::fs::create_dir_all(&self.capture_dir)
            .map_err(|e| WinglideError::IoError(format!("create capture directory: {e}")))?;
        let mut stamp = now_epoch_ms();
        loop {
            let path = self.capture_dir.join(format!("{prefix}_{}_{stamp}.jpg", std::process::id()));
            let mut file = match std::fs::File::create_new(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    stamp += 1;
                    continue;
                }
                Err(e) => return Err(WinglideError::IoError(format!("create capture JPEG: {e}"))),
            };
            file.write_all(bytes).map_err(|e| WinglideError::IoError(format!("write capture JPEG: {e}")))?;
            drop(file);
            self.prune_capture_dir();
            return Ok(path.to_string_lossy().into_owned());
        }
    }

    fn current_playbook_key(&self) -> Option<String> {
        let bw = self.bound_window.as_ref()?;
        let exe = query_process_image_path(bw.pid)
            .map(|p| exe_basename_stem(&p))
            .unwrap_or_else(|| bw.class_name.clone());
        Some(desktop_target_key(&exe, &bw.class_name))
    }

    fn playbook_key_for_target(&self, target_hwnd: Option<u64>) -> Option<String> {
        let Some(hwnd) = target_hwnd else {
            return self.current_playbook_key();
        };
        if let Some(ref bw) = self.bound_window {
            if bw.hwnd == hwnd {
                let exe = query_process_image_path(bw.pid)
                    .map(|p| exe_basename_stem(&p))
                    .unwrap_or_else(|| bw.class_name.clone());
                return Some(desktop_target_key(&exe, &bw.class_name));
            }
        }
        if self.cfg.dry_run {
            let wins = self.windows.list_windows().ok()?;
            let found = wins.into_iter().find(|w| w.hwnd == hwnd)?;
            let exe = query_process_image_path(found.pid)
                .map(|p| exe_basename_stem(&p))
                .unwrap_or_else(|| found.class_name.clone());
            return Some(desktop_target_key(&exe, &found.class_name));
        }
        let desc = describe_window(hwnd).ok()?;
        let exe = query_process_image_path(desc.pid)
            .map(|p| exe_basename_stem(&p))
            .unwrap_or_else(|| desc.class_name.clone());
        Some(desktop_target_key(&exe, &desc.class_name))
    }

    fn foreground_viewport_rect(&self) -> Rect {
        self.last_viewport
            .filter(|(owner, _)| owner.is_none())
            .map(|(_, r)| r)
            .unwrap_or_else(|| {
                if self.cfg.dry_run {
                    Rect::new(0, 0, 1280, 720)
                } else {
                    let (w, h) = ScreenCapturer::primary_screen_size();
                    Rect::new(0, 0, w, h)
                }
            })
    }

    fn active_target_hwnd(&mut self) -> WinglideResult<Option<u64>> {
        if let Some(ref bw) = self.bound_window {
            if self.cfg.dry_run || is_live_window(bw.hwnd) {
                return Ok(Some(bw.hwnd));
            }
            let dead_hwnd = bw.hwnd;
            let dead_title = bw.title.clone();
            // Keep `self.bound_window` pinned so EVERY subsequent call fails closed until an
            // explicit `winglide_windows(action='unbind_bg')` or `bind_bg` clears or replaces it.
            self.last_tags.clear();
            self.last_tags_hwnd = None;
            return Err(WinglideError::ActionNoEffect(format!(
                "bound background window {dead_hwnd:#x} ('{dead_title}') is no longer live; call winglide_windows(action='unbind_bg') or bind_bg on a new window before touching the foreground desktop"
            )));
        }
        Ok(None)
    }

    /// Executes a brief foreground flash against a bound background window wrapped inside
    /// `ForegroundRestoreGuard` + `TakeoverHudGuard` + verified `focus_window(hwnd)`.
    /// Fails closed if focusing the target window fails so input NEVER lands in the user's active window.
    fn with_guarded_foreground_flash<T, F>(
        &self,
        hwnd: u64,
        warn_ms: u64,
        op: F,
    ) -> WinglideResult<T>
    where
        F: FnOnce(&DesktopInput, &InputArbiter) -> WinglideResult<T>,
    {
        if self.cfg.dry_run {
            return op(&self.input, &self.arbiter);
        }
        let title = self
            .bound_window
            .as_ref()
            .map(|b| b.title.clone())
            .unwrap_or_else(|| "Background Window".into());
        let (prev_fg_hwnd, _) = foreground_and_cursor();
        let _hud = if prev_fg_hwnd == hwnd || warn_ms == 0 {
            self.arbiter.guard_or_abort(now_epoch_ms())?;
            TakeoverHudGuard::noop()
        } else {
            TakeoverHudGuard::arm_with_countdown(
                &self.arbiter,
                &title,
                prev_fg_hwnd,
                warn_ms,
                self.cfg.dry_run,
            )?
        };
        let _guard = ForegroundRestoreGuard::arm(hwnd);
        if !_guard.target_was_foreground() && !self.windows.focus_window(hwnd)? {
            return Err(WinglideError::PlatformError(format!(
                "failed to focus bound window {hwnd:#x} during guarded foreground flash; aborted to protect user foreground"
            )));
        }
        op(&self.input, &self.arbiter)
    }

    fn tool_windows(&mut self, args: &Value) -> WinglideResult<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("list")
            .trim()
            .to_ascii_lowercase();
        match action.as_str() {
            "list" => {
                let query = args.get("query").and_then(Value::as_str);
                let wins = if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
                    self.windows.find_by_title_substring(q)?
                } else {
                    self.windows.list_windows()?
                };
                Ok(json!({
                    "ok": true,
                    "bound_window": self.bound_window,
                    "count": wins.len(),
                    "windows": wins,
                }))
            }
            "bind_bg" => {
                let hwnd = if let Some(h) = args.get("hwnd").and_then(Value::as_u64) {
                    h
                } else if let Some(q) = args.get("title_contains").and_then(Value::as_str) {
                    let matches = self.windows.find_by_title_substring(q)?;
                    matches
                        .first()
                        .map(|w| w.hwnd)
                        .ok_or_else(|| {
                            WinglideError::InvalidArgument(format!(
                                "no visible window matched title_contains '{q}'"
                            ))
                        })?
                } else {
                    return Err(WinglideError::InvalidArgument(
                        "bind_bg requires 'hwnd' or 'title_contains'".into(),
                    ));
                };
                let binding = if self.cfg.dry_run {
                    let wins = self.windows.list_windows()?;
                    let found = wins
                        .into_iter()
                        .find(|w| w.hwnd == hwnd)
                        .unwrap_or(crate::types::WindowInfo {
                            hwnd,
                            pid: 1000,
                            title: "Mock Desktop App".into(),
                            class_name: "MockClass".into(),
                            bounds: Rect::new(0, 0, 1280, 720),
                            is_visible: true,
                            is_minimized: false,
                            is_maximized: false,
                            is_hung: false,
                            is_foreground: false,
                            is_dialog_like: None,
                        });
                    BgWindowBinding {
                        hwnd: found.hwnd,
                        pid: found.pid,
                        title: found.title,
                        class_name: found.class_name,
                    }
                } else {
                    describe_window(hwnd)?
                };
                self.bound_window = Some(binding.clone());
                self.last_tags.clear();
                self.last_tags_hwnd = None;
                self.last_viewport = None;
                let playbook = self
                    .current_playbook_key()
                    .and_then(|k| load_playbook_bundle(&self.playbooks_root, &k).ok());
                Ok(json!({
                    "ok": true,
                    "bound_window": binding,
                    "playbook": playbook,
                }))
            }
            "unbind_bg" => {
                self.bound_window = None;
                self.last_tags.clear();
                self.last_tags_hwnd = None;
                self.last_viewport = None;
                Ok(json!({ "ok": true, "bound_window": Value::Null }))
            }
            "launch_bg" => {
                self.require_writable("launch_bg")?;
                let mode = self.effective_trust_mode(args)?;
                if mode == TrustMode::Guide {
                    return Err(WinglideError::ReadOnlyBlocked("launch_bg is blocked in Guide mode".into()));
                }
                let program = args
                    .get("program")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| WinglideError::InvalidArgument("launch_bg requires 'program'".into()))?;
                let prog_args = args.get("args").and_then(Value::as_str).unwrap_or("");
                if mode == TrustMode::Review {
                    self.check_high_risk_gate(
                        mode, true, &format!("Launch app: {}", format!("{program} {prog_args}").trim()), None,
                    )?;
                }
                let wait_ms = args
                    .get("wait_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(4_000)
                    .clamp(200, 10_000);
                if self.cfg.dry_run {
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "program": program,
                    }));
                }
                self.require_writable("launch_bg")?;
                self.bound_window = None;
                self.last_tags.clear();
                self.last_tags_hwnd = None;
                self.last_viewport = None;
                self.last_frame = None;
                self.last_som_frame = None;
                let res = launch_app_background(program, prog_args, wait_ms)?;
                if let Some(h) = res.hwnd {
                    if let Ok(binding) = describe_window(h) {
                        self.bound_window = Some(binding);
                    }
                }
                Ok(json!({
                    "ok": true,
                    "launch": res,
                    "bound_window": self.bound_window,
                }))
            }
            "focus" => {
                self.require_writable("focus")?;
                if self.effective_trust_mode(args)? == TrustMode::Guide {
                    return Err(WinglideError::ReadOnlyBlocked("focus is blocked in Guide mode".into()));
                }
                let hwnd = args
                    .get("hwnd")
                    .and_then(Value::as_u64)
                    .or_else(|| self.bound_window.as_ref().map(|b| b.hwnd))
                    .ok_or_else(|| WinglideError::InvalidArgument("focus requires 'hwnd'".into()))?;
                let focused = if self.cfg.dry_run {
                    true
                } else {
                    self.windows.focus_window(hwnd)?
                };
                Ok(json!({ "ok": focused, "hwnd": hwnd }))
            }
            other => Err(WinglideError::InvalidArgument(format!(
                "unsupported winglide_windows action '{other}'; expected list|bind_bg|unbind_bg|launch_bg|focus"
            ))),
        }
    }

    fn tool_snapshot(&mut self, args: &Value, emit_mcp_image: bool) -> WinglideResult<Value> {
        self.last_som_frame = None;
        let save_image = capture_requested(args, std::env::var("WINGLIDE_SAVE_CAPTURES").ok().as_deref())?;
        let filter = SnapshotFilter::from_args(args)?;
        let legend_format = LegendFormat::from_args(args)?;
        let include_image = args
            .get("include_image")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let since_epoch = args.get("since_epoch").and_then(Value::as_u64);
        let target_hwnd = match args.get("hwnd").and_then(Value::as_u64) {
            Some(h) => Some(h),
            None => self.active_target_hwnd()?,
        };

        let (frame_opt, viewport, capture_mode, pixel_unavailable) = if self.cfg.dry_run {
            let rect = Rect::new(0, 0, 1280, 720);
            let img = image::RgbaImage::new(rect.width, rect.height);
            let mode = if target_hwnd.is_some() {
                "background_dry_run"
            } else {
                "foreground_dry_run"
            };
            (Some(img), rect, mode, false)
        } else if let Some(hwnd) = target_hwnd {
            let allow_unminimize = !self.cfg.read_only && self.cfg.trust_mode != TrustMode::Guide;
            let bg = capture_window_background_with_options(hwnd, allow_unminimize)?;
            (
                bg.image,
                bg.window_bounds,
                if bg.pixel_capture_unavailable {
                    "background_uia_only"
                } else {
                    "background_window"
                },
                bg.pixel_capture_unavailable,
            )
        } else {
            let (img, rect) = self.capturer.capture_primary()?;
            (Some(img), rect, "foreground_primary", false)
        };

        let (raw_nodes, uia_error): (Vec<crate::types::EnrichedUiNode>, Option<String>) =
            if self.cfg.dry_run {
                (
                    vec![crate::types::EnrichedUiNode::from(crate::types::UiElement {
                        tag_id: 1,
                        name: "Export CSV".into(),
                        control_type: "Button".into(),
                        automation_id: "btnExport".into(),
                        class_name: "Button".into(),
                        bounds: Rect::new(viewport.x + 120, viewport.y + 80, 140, 36),
                        is_enabled: true,
                        is_offscreen: false,
                        hwnd: target_hwnd.unwrap_or(0),
                    })],
                    None,
                )
            } else {
                match self.uia.snapshot_enriched_raw_nodes(target_hwnd, false, false) {
                    Ok(nodes) => (nodes, None),
                    Err(e) => {
                        if frame_opt.is_none() {
                            return Err(e);
                        }
                        (Vec::new(), Some(e.to_string()))
                    }
                }
            };

        let filtered_nodes = UiaSnapshotter::filter_and_assign_tags_enriched(raw_nodes, viewport);
        let ui_elems: Vec<crate::types::UiElement> =
            filtered_nodes.iter().map(|n| n.element.clone()).collect();
        let som_tag_map = SomRenderer::compute_tags_in_viewport(&ui_elems, viewport);
        let som_tags_vec: Vec<SomTag> = som_tag_map.values().cloned().collect();

        let mut identities_map: BTreeMap<u32, TagNativeIdentity> = BTreeMap::new();
        let mut checked_states: BTreeMap<u32, bool> = BTreeMap::new();
        for node in &filtered_nodes {
            if let Some(is_checked) = parse_checked_marker(&node.element.class_name) {
                checked_states.insert(node.element.tag_id, is_checked);
            }
            identities_map.insert(
                node.element.tag_id,
                TagNativeIdentity {
                    win32_hwnd: node
                        .native_hwnd
                        .or_else(|| (node.element.hwnd != 0).then_some(node.element.hwnd)),
                    automation_id: node.element.automation_id.clone(),
                    uia_runtime_id: node.runtime_id.clone(),
                    uia_pattern_mask: node.pattern_mask,
                    value_preview: node.value_preview.clone(),
                    expanded: node.expanded,
                    context: None,
                    is_password: node.is_password,
                },
            );
        }
        let records = assign_stable_keys(&som_tags_vec, &identities_map, &checked_states, target_hwnd);

        self.last_tags.clear();
        let scope_key = target_hwnd
            .map(|h| format!("hwnd:{h:#x}"))
            .unwrap_or_else(|| "foreground".to_string());
        let (epoch_opt, delta_payload) = if uia_error.is_some() {
            self.last_tags_hwnd = None;
            (None, None)
        } else {
            for tag in &som_tags_vec {
                let ident = identities_map.get(&tag.tag_id).cloned().unwrap_or_default();
                self.last_tags.insert(tag.tag_id, (tag.clone(), ident));
            }
            self.last_tags_hwnd = target_hwnd;
            let epoch = self.history.allocate_epoch(0);
            let snap = EpochSnapshot {
                epoch,
                surface_key: scope_key.clone(),
                scope_hwnd: target_hwnd,
                records: records.clone(),
            };
            let delta = since_epoch.map(|se| {
                compute_delta_payload_with_format(
                    &self.history,
                    &snap,
                    Some(se),
                    &filter,
                    legend_format,
                )
            });
            self.history.push(snap);
            (Some(epoch), delta)
        };
        self.last_viewport = Some((target_hwnd, viewport));

        let mut uncapped_filter = filter.clone();
        uncapped_filter.max_nodes = None;
        let all_matched = filter_and_rank_records(&records, &uncapped_filter);
        let total_matched = all_matched.len();
        let limit = filter.max_nodes.unwrap_or(usize::MAX);
        let truncated = total_matched > limit;
        let legend: Vec<Value> = all_matched
            .iter()
            .take(limit)
            .map(|r| r.to_legend_value(legend_format))
            .collect();

        self.last_frame = frame_opt.as_ref().map(|img| (target_hwnd, img.clone()));
        let mut som_jpg_path = None;
        if include_image {
            if let Some(base) = frame_opt.as_ref() {
                let (som_img, _) = SomRenderer::render_som_overlay_in_viewport(base, &ui_elems, viewport)?;
                if !self.cfg.dry_run && (save_image || emit_mcp_image) {
                    let jpeg = ScreenCapturer::encode_jpeg_bytes(&som_img, 84)?;
                    if save_image {
                        som_jpg_path = Some(self.write_capture_jpeg("som", &jpeg)?);
                    }
                    if emit_mcp_image {
                        self.pending_mcp_image = Some(jpeg);
                    }
                }
                self.last_som_frame = Some((target_hwnd, som_img));
            }
        }

        let playbook = self
            .playbook_key_for_target(target_hwnd)
            .and_then(|k| load_playbook_bundle(&self.playbooks_root, &k).ok())
            .filter(|b| b.app_md.is_some() || !b.recipes.is_empty());

        Ok(json!({
            "ok": true,
            "epoch": epoch_opt,
            "scope": scope_key,
            "capture_mode": capture_mode,
            "pixel_capture_unavailable": pixel_unavailable,
            "uia_error": uia_error,
            "viewport": viewport,
            "som_jpg_path": som_jpg_path,
            "total_tags": records.len(),
            "matched_tags": total_matched,
            "truncated": truncated,
            "legend": legend,
            "delta": delta_payload,
            "playbook": playbook,
        }))
    }

    fn resolve_tag(
        &self,
        tag_id: Option<u32>,
        name: Option<&str>,
        expected_hwnd: Option<u64>,
    ) -> WinglideResult<(SomTag, TagNativeIdentity)> {
        if !self.last_tags.is_empty() && self.last_tags_hwnd != expected_hwnd {
            return Err(WinglideError::InvalidArgument(format!(
                "snapshot tag scope mismatch: latest snapshot targeted {:?}, active execution target is {:?}; call winglide_snapshot on the active target first",
                self.last_tags_hwnd, expected_hwnd
            )));
        }
        if let Some(id) = tag_id {
            return self.last_tags.get(&id).cloned().ok_or_else(|| {
                WinglideError::InvalidArgument(format!(
                    "tag_id {id} not found in latest snapshot; call winglide_snapshot first"
                ))
            });
        }
        if let Some(q) = name.map(str::trim).filter(|s| !s.is_empty()) {
            let ql = collapse_ws_lower(q);
            let mut exact: Vec<&(SomTag, TagNativeIdentity)> = self
                .last_tags
                .values()
                .filter(|(t, _)| collapse_ws_lower(&t.name) == ql)
                .collect();
            if exact.is_empty() {
                exact = self
                    .last_tags
                    .values()
                    .filter(|(t, _)| collapse_ws_lower(&t.name).contains(&ql))
                    .collect();
            }
            if let Some(first) = exact.first() {
                return Ok((*first).clone());
            }
            return Err(WinglideError::ActionNoEffect(format!(
                "no control matching name '{q}' in latest snapshot"
            )));
        }
        Err(WinglideError::InvalidArgument(
            "requires 'tag_id' or 'name'".into(),
        ))
    }

    fn tool_click(&mut self, args: &Value) -> WinglideResult<Value> {
        let mode = self.effective_trust_mode(args)?;
        let button = args.get("button").and_then(Value::as_str).unwrap_or("left");
        let double_click = args
            .get("double_click")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let explicit_risk = args
            .get("high_risk")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let delivery = DeliveryMode::from_arg(args.get("delivery_mode").and_then(Value::as_str))?;
        let allow_fg = args
            .get("allow_foreground_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let warn_ms = parse_takeover_warn_ms(args.get("takeover_warn_ms"))
            .map_err(|(_, m)| WinglideError::InvalidArgument(m.into()))?;

        // Native menu path traversal (`["File", "Export"]`).
        if let Some(menu_arr) = args.get("menu_path").and_then(Value::as_array) {
            let segments: Vec<String> = menu_arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let label = format!("Menu: {}", segments.join(" > "));
            if mode == TrustMode::Guide {
                self.overlay.draw(
                    OverlayRequest {
                        shapes: Vec::new(),
                        banner: Some(format!("Guide mode: open {label}")),
                        ttl_ms: 5_000,
                        dismissible: true,
                    },
                    self.cfg.dry_run,
                );
                return Ok(json!({ "ok": true, "mode": "guide", "guided": label }));
            }
            self.require_writable("click_menu")?;
            self.check_high_risk_gate(mode, explicit_risk, &label, None)?;
            let hwnd = self.active_target_hwnd()?.ok_or_else(|| {
                WinglideError::InvalidArgument("menu_path requires a bound window (bind_bg)".into())
            })?;
            if self.cfg.dry_run {
                return Ok(json!({ "ok": true, "dry_run": true, "menu_path": segments }));
            }
            let outcome = UiaBackgroundActor::bg_invoke_menu_path(hwnd, &segments)?;
            let ok = matches!(
                outcome,
                BgActionOutcome::Verified { .. }
            );
            return Ok(json!({ "ok": ok, "delivery": "background_uia", "outcome": outcome }));
        }

        let target_hwnd = self.active_target_hwnd()?;
        let tag_id = args.get("tag_id").and_then(Value::as_u64).map(|v| v as u32);
        let name = args.get("name").and_then(Value::as_str);
        let (tag, ident) = self.resolve_tag(tag_id, name, target_hwnd)?;
        let action_label = format!("Click {} \"{}\"", tag.control_type, tag.name);

        if mode == TrustMode::Guide {
            let status = self.overlay.draw(
                OverlayRequest {
                    shapes: vec![
                        OverlayShape::RectBox {
                            x: tag.target_rect.x as f32,
                            y: tag.target_rect.y as f32,
                            width: tag.target_rect.width as f32,
                            height: tag.target_rect.height as f32,
                            color: "#2563EB".into(),
                            stroke_width: 3.5,
                            label: Some(action_label.clone()),
                        },
                        OverlayShape::Arrow {
                            x1: (tag.target_center.x - 90) as f32,
                            y1: (tag.target_center.y - 60) as f32,
                            x2: (tag.target_center.x - 14) as f32,
                            y2: (tag.target_center.y - 10) as f32,
                            color: "#2563EB".into(),
                            stroke_width: 4.0,
                            label: None,
                        },
                    ],
                    banner: Some(format!("WinGlide Guide · {action_label}")),
                    ttl_ms: 6_000,
                    dismissible: true,
                },
                self.cfg.dry_run,
            );
            return Ok(json!({
                "ok": true,
                "mode": "guide",
                "guided_tag": tag.tag_id,
                "label": action_label,
                "overlay": status,
            }));
        }

        self.require_writable("click")?;
        if target_hwnd.is_none() && delivery == DeliveryMode::Background {
            return Err(WinglideError::InvalidArgument(
                "delivery_mode='background' requires a bound window; call winglide_windows(action='bind_bg') first".into(),
            ));
        }
        self.check_high_risk_gate(mode, explicit_risk, &action_label, Some(tag.target_rect))?;

        if let Some(hwnd) = target_hwnd {
            if delivery != DeliveryMode::Foreground {
                if self.cfg.dry_run {
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "delivery": "background_uia",
                        "tag_id": tag.tag_id,
                    }));
                }
                match UiaBackgroundActor::bg_click_element(
                    hwnd,
                    &ident,
                    &tag,
                    button,
                    double_click,
                )? {
                    BgActionOutcome::Verified {
                        pattern_used,
                        verification,
                        detail,
                        ..
                    } => {
                        return Ok(json!({
                            "ok": true,
                            "delivery": "background_uia",
                            "pattern_used": pattern_used,
                            "verification": verification,
                            "detail": detail,
                            "tag_id": tag.tag_id,
                        }));
                    }
                    BgActionOutcome::NeedsForegroundFallback { reason } => {
                        if !allow_fg || delivery == DeliveryMode::Background {
                            return Ok(json!({
                                "ok": false,
                                "delivery": "background_uia",
                                "needs_foreground_fallback": true,
                                "reason": reason,
                                "hint": "Pass allow_foreground_fallback=true to permit a guarded foreground flash-and-restore click",
                            }));
                        }
                        let note = self.with_guarded_foreground_flash(hwnd, warn_ms, |inp, arb| {
                            let dpi = DpiTransform::from_system();
                            inp.move_and_click(&dpi, arb, tag.target_center, button, double_click)
                        })?;
                        return Ok(json!({
                            "ok": true,
                            "delivery": "foreground_flash",
                            "fallback_reason": reason,
                            "detail": note,
                            "tag_id": tag.tag_id,
                        }));
                    }
                }
            } else {
                // Explicit `delivery_mode="foreground"` on a bound window MUST still use the
                // guarded foreground flash-and-restore path so it never blind-clicks the user's window.
                if !allow_fg {
                    return Ok(json!({
                        "ok": false,
                        "delivery": "background_uia",
                        "needs_foreground_fallback": true,
                        "reason": "foreground_delivery_requires_allow_foreground_fallback",
                        "hint": "Pass allow_foreground_fallback=true to permit a guarded foreground flash-and-restore click",
                    }));
                }
                let note = self.with_guarded_foreground_flash(hwnd, warn_ms, |inp, arb| {
                    let dpi = DpiTransform::from_system();
                    inp.move_and_click(&dpi, arb, tag.target_center, button, double_click)
                })?;
                return Ok(json!({
                    "ok": true,
                    "delivery": "foreground_flash",
                    "detail": note,
                    "tag_id": tag.tag_id,
                }));
            }
        }

        let dpi = DpiTransform::from_system();
        let note = self.input.move_and_click(
            &dpi,
            &self.arbiter,
            tag.target_center,
            button,
            double_click,
        )?;
        Ok(json!({
            "ok": true,
            "delivery": "foreground",
            "detail": note,
            "tag_id": tag.tag_id,
        }))
    }

    fn tool_type(&mut self, args: &Value) -> WinglideResult<Value> {
        let mode = self.effective_trust_mode(args)?;
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| WinglideError::InvalidArgument("winglide_type requires 'text'".into()))?;
        let clear_first = args
            .get("clear_first")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let submit_enter = args
            .get("submit_enter")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let use_clipboard = args
            .get("use_clipboard")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| text.chars().count() > 24 || !text.is_ascii());
        let explicit_risk = args
            .get("high_risk")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let target_hwnd = self.active_target_hwnd()?;
        let tid_opt = args.get("tag_id").and_then(Value::as_u64).map(|v| v as u32);
        let nm_opt = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tag_opt = if tid_opt.is_some() || nm_opt.is_some() {
            Some(self.resolve_tag(tid_opt, nm_opt, target_hwnd)?)
        } else {
            None
        };

        if mode == TrustMode::Guide {
            let mut shapes = Vec::new();
            if let Some((ref tag, _)) = tag_opt {
                shapes.push(OverlayShape::RectBox {
                    x: tag.target_rect.x as f32,
                    y: tag.target_rect.y as f32,
                    width: tag.target_rect.width as f32,
                    height: tag.target_rect.height as f32,
                    color: "#22D3EE".into(),
                    stroke_width: 3.5,
                    label: Some("Type here".into()),
                });
            }
            self.overlay.draw(
                OverlayRequest {
                    shapes,
                    banner: Some(format!(
                        "WinGlide Guide · Type {} chars",
                        text.chars().count()
                    )),
                    ttl_ms: 5_000,
                    dismissible: true,
                },
                self.cfg.dry_run,
            );
            return Ok(json!({ "ok": true, "mode": "guide", "chars": text.chars().count() }));
        }

        self.require_writable("type")?;
        if let Some((_, ident)) = tag_opt.as_ref() {
            crate::bg_desktop::require_non_password_target(ident.is_password)?;
        }
        if submit_enter || explicit_risk {
            let label = tag_opt
                .as_ref()
                .map(|(t, _)| format!("Type & Submit into \"{}\"", t.name))
                .unwrap_or_else(|| "Type & Submit".into());
            self.check_high_risk_gate(
                mode,
                explicit_risk,
                &label,
                tag_opt.as_ref().map(|(t, _)| t.target_rect),
            )?;
        }

        let allow_fg = args
            .get("allow_foreground_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let warn_ms = parse_takeover_warn_ms(args.get("takeover_warn_ms"))
            .map_err(|(_, m)| WinglideError::InvalidArgument(m.into()))?;

        if let Some(hwnd) = target_hwnd {
            if let Some((tag, ident)) = tag_opt.as_ref() {
                if self.cfg.dry_run {
                    return Ok(json!({
                        "ok": true,
                        "dry_run": true,
                        "delivery": "background_uia",
                        "chars": text.chars().count(),
                    }));
                }
                let outcome = UiaBackgroundActor::bg_type_into_element(
                    hwnd,
                    ident,
                    tag,
                    text,
                    clear_first,
                    submit_enter,
                )?;
                if let BgActionOutcome::NeedsForegroundFallback { ref reason } = outcome {
                    if !allow_fg {
                        return Ok(json!({
                            "ok": false,
                            "delivery": "background_uia",
                            "needs_foreground_fallback": true,
                            "outcome": outcome,
                            "hint": "Pass allow_foreground_fallback=true to run inside the guarded foreground flash-and-restore window",
                        }));
                    }
                    let enter_only = reason == "bg_submit_enter_requires_foreground";
                    let center = tag.target_center;
                    let detail = self.with_guarded_foreground_flash(hwnd, warn_ms, |inp, arb| {
                        let dpi = DpiTransform::from_system();
                        let _ = inp.move_and_click(&dpi, arb, center, "left", false)?;
                        if enter_only {
                            return inp.send_hotkey(arb, "enter");
                        }
                        if clear_first {
                            let _ = inp.send_hotkey(arb, "ctrl+a")?;
                            let _ = inp.send_hotkey(arb, "backspace")?;
                        }
                        let d = if use_clipboard {
                            let backend = Win32ClipboardBackend;
                            transactional_paste(&backend, text, || {
                                inp.send_hotkey(arb, "ctrl+v").map(|_| ())
                            })?;
                            format!("pasted {} chars with Win+V privacy flags", text.chars().count())
                        } else {
                            inp.type_unicode_text(arb, text)?
                        };
                        if submit_enter {
                            let _ = inp.send_hotkey(arb, "enter")?;
                        }
                        Ok(d)
                    })?;
                    return Ok(json!({
                        "ok": true,
                        "delivery": "foreground_flash",
                        "detail": detail,
                        "fallback_reason": reason,
                    }));
                }
                let ok = matches!(
                    outcome,
                    BgActionOutcome::Verified { read_only, .. } if read_only != Some(true)
                );
                return Ok(json!({
                    "ok": ok,
                    "delivery": "background_uia",
                    "outcome": outcome,
                }));
            }
            if !allow_fg {
                return Ok(json!({
                    "ok": false,
                    "delivery": "background_uia",
                    "needs_foreground_fallback": true,
                    "reason": "type_without_tag_on_bound_window_requires_allow_foreground_fallback",
                    "hint": "Provide tag_id/name for background-first UIA typing, or pass allow_foreground_fallback=true for a guarded foreground flash",
                }));
            }
            let dry_run = self.cfg.dry_run;
            let detail = self.with_guarded_foreground_flash(hwnd, warn_ms, |inp, arb| {
                if clear_first {
                    let _ = inp.send_hotkey(arb, "ctrl+a")?;
                    let _ = inp.send_hotkey(arb, "backspace")?;
                }
                let d = if use_clipboard && !dry_run {
                    let backend = Win32ClipboardBackend;
                    transactional_paste(&backend, text, || inp.send_hotkey(arb, "ctrl+v").map(|_| ()))?;
                    format!("pasted {} chars with Win+V privacy flags", text.chars().count())
                } else {
                    inp.type_unicode_text(arb, text)?
                };
                if submit_enter {
                    let _ = inp.send_hotkey(arb, "enter")?;
                }
                Ok(d)
            })?;
            return Ok(json!({ "ok": true, "delivery": "foreground_flash", "detail": detail }));
        }

        if let Some((ref tag, _)) = tag_opt {
            let dpi = DpiTransform::from_system();
            let _ = self
                .input
                .move_and_click(&dpi, &self.arbiter, tag.target_center, "left", false)?;
        }
        if clear_first {
            let _ = self.input.send_hotkey(&self.arbiter, "ctrl+a")?;
            let _ = self.input.send_hotkey(&self.arbiter, "backspace")?;
        }
        let detail = if use_clipboard && !self.cfg.dry_run {
            let backend = Win32ClipboardBackend;
            transactional_paste(&backend, text, || {
                self.input.send_hotkey(&self.arbiter, "ctrl+v").map(|_| ())
            })?;
            format!("pasted {} chars with Win+V privacy flags", text.chars().count())
        } else {
            self.input.type_unicode_text(&self.arbiter, text)?
        };
        if submit_enter {
            let _ = self.input.send_hotkey(&self.arbiter, "enter")?;
        }
        Ok(json!({ "ok": true, "delivery": "foreground", "detail": detail }))
    }

    fn tool_scroll_hotkey(&mut self, args: &Value) -> WinglideResult<Value> {
        let mode = self.effective_trust_mode(args)?;
        let explicit_risk = args
            .get("high_risk")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_fg = args
            .get("allow_foreground_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let warn_ms = parse_takeover_warn_ms(args.get("takeover_warn_ms"))
            .map_err(|(_, m)| WinglideError::InvalidArgument(m.into()))?;
        if let Some(combo) = args.get("hotkey").and_then(Value::as_str) {
            if mode == TrustMode::Guide {
                self.overlay.draw(
                    OverlayRequest {
                        shapes: Vec::new(),
                        banner: Some(format!("WinGlide Guide · Press {combo}")),
                        ttl_ms: 4_000,
                        dismissible: true,
                    },
                    self.cfg.dry_run,
                );
                return Ok(json!({ "ok": true, "mode": "guide", "hotkey": combo }));
            }
            self.require_writable("hotkey")?;
            self.check_high_risk_gate(mode, explicit_risk, &format!("Hotkey {combo}"), None)?;
            if let Some(hwnd) = self.active_target_hwnd()? {
                if !allow_fg {
                    return Ok(json!({
                        "ok": false,
                        "delivery": "background_uia",
                        "needs_foreground_fallback": true,
                        "reason": "hotkey_on_bound_window_requires_allow_foreground_fallback",
                        "hint": "Global hotkeys require foreground focus; pass allow_foreground_fallback=true to run inside the guarded foreground flash-and-restore window",
                    }));
                }
                let note = self.with_guarded_foreground_flash(hwnd, warn_ms, |inp, arb| {
                    inp.send_hotkey(arb, combo)
                })?;
                return Ok(json!({ "ok": true, "delivery": "foreground_flash", "detail": note }));
            }
            let note = self.input.send_hotkey(&self.arbiter, combo)?;
            return Ok(json!({ "ok": true, "delivery": "foreground", "detail": note }));
        }

        let notches = args
            .get("notches")
            .and_then(Value::as_i64)
            .unwrap_or(-3)
            .clamp(-20, 20) as i32;
        let horizontal = args
            .get("horizontal")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if notches == 0 {
            return Err(WinglideError::InvalidArgument(
                "notches must be non-zero".into(),
            ));
        }
        if mode == TrustMode::Guide {
            return Ok(json!({ "ok": true, "mode": "guide", "scroll_notches": notches }));
        }
        self.require_writable("scroll")?;
        self.check_high_risk_gate(mode, explicit_risk, &format!("Scroll {notches} notches"), None)?;
        if let Some(hwnd) = self.active_target_hwnd()? {
            if self.cfg.dry_run {
                return Ok(json!({ "ok": true, "dry_run": true, "delivery": "background_uia", "notches": notches }));
            }
            let outcome = UiaBackgroundActor::bg_scroll_window(hwnd, None, notches, horizontal)?;
            if let BgActionOutcome::NeedsForegroundFallback { ref reason } = outcome {
                if !allow_fg {
                    return Ok(json!({
                        "ok": false,
                        "delivery": "background_uia",
                        "needs_foreground_fallback": true,
                        "outcome": outcome,
                        "hint": "Pass allow_foreground_fallback=true to scroll inside the guarded foreground flash-and-restore window",
                    }));
                }
                let (rect, _) = crate::bg_desktop::window_bounds_background(hwnd)?;
                let pt = rect.center();
                let note = self.with_guarded_foreground_flash(hwnd, warn_ms, |inp, arb| {
                    let dpi = DpiTransform::from_system();
                    inp.scroll_at(&dpi, arb, Some(pt), notches, horizontal)
                })?;
                return Ok(json!({
                    "ok": true,
                    "delivery": "foreground_flash",
                    "detail": note,
                    "fallback_reason": reason,
                }));
            }
            return Ok(json!({
                "ok": matches!(
                    outcome,
                    BgActionOutcome::Verified { .. }
                ),
                "delivery": "background_uia",
                "outcome": outcome,
            }));
        }
        let pt = self.foreground_viewport_rect().center();
        let dpi = DpiTransform::from_system();
        let note = self
            .input
            .scroll_at(&dpi, &self.arbiter, Some(pt), notches, horizontal)?;
        Ok(json!({ "ok": true, "delivery": "foreground", "detail": note }))
    }

    fn tool_wait_change(&mut self, args: &Value) -> WinglideResult<Value> {
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(2_500)
            .clamp(100, 15_000);
        if self.cfg.dry_run {
            return Ok(json!({ "ok": true, "changed": true, "method": "dry_run", "elapsed_ms": 1 }));
        }
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(timeout_ms);
        let hwnd_opt = self.active_target_hwnd()?;

        if let Some(hwnd) = hwnd_opt {
            let allow_unminimize = !self.cfg.read_only && self.cfg.trust_mode != TrustMode::Guide;
            let before = match self.last_frame.as_ref() {
                Some((owner, img)) if *owner == Some(hwnd) => img.clone(),
                _ => capture_window_background_with_options(hwnd, allow_unminimize)?
                    .image
                    .ok_or_else(|| WinglideError::VisionError("window pixels unavailable".into()))?,
            };
            let mut successful_probes = 0usize;
            let mut last_err: Option<WinglideError> = None;
            while Instant::now() < deadline {
                match capture_window_background_with_options(hwnd, allow_unminimize) {
                    Ok(bg) => match bg.image {
                        Some(after) => {
                            if after.dimensions() != before.dimensions() {
                                let (bw, bh) = before.dimensions();
                                let (aw, ah) = after.dimensions();
                                self.last_frame = Some((Some(hwnd), after));
                                return Ok(json!({
                                    "ok": true,
                                    "changed": true,
                                    "method": "background_resize",
                                    "before_size": [bw, bh],
                                    "after_size": [aw, ah],
                                    "elapsed_ms": t0.elapsed().as_millis() as u64,
                                }));
                            }
                            let gate = ActionDiffGate {
                                per_pixel_threshold: 12,
                                min_changed_ratio: 0.002,
                            };
                            match gate.compare(&before, &after) {
                                Ok(diff) => {
                                    successful_probes += 1;
                                    if diff.ui_changed {
                                        self.last_frame = Some((Some(hwnd), after));
                                        return Ok(json!({
                                            "ok": true,
                                            "changed": true,
                                            "method": "background_diff",
                                            "elapsed_ms": t0.elapsed().as_millis() as u64,
                                            "diff": diff,
                                        }));
                                    }
                                }
                                Err(e) => last_err = Some(e),
                            }
                        }
                        None => {
                            last_err = Some(WinglideError::VisionError(
                                "background window pixels unavailable during wait_change".into(),
                            ));
                        }
                    },
                    Err(e) => last_err = Some(e),
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            if successful_probes == 0 {
                return Err(last_err.unwrap_or_else(|| {
                    WinglideError::VisionError("background wait_change completed zero valid probes".into())
                }));
            }
            return Ok(json!({
                "ok": true,
                "changed": false,
                "method": "background_diff",
                "probes": successful_probes,
                "elapsed_ms": t0.elapsed().as_millis() as u64,
            }));
        }

        let target = self.foreground_viewport_rect();
        let mut successful_probes = 0usize;
        let mut last_err: Option<WinglideError> = None;
        while Instant::now() < deadline {
            match dxgi_probe_change(&target, 120, 16) {
                Ok(sample) => {
                    successful_probes += 1;
                    if sample.changed {
                        return Ok(json!({
                            "ok": true,
                            "changed": true,
                            "method": "dxgi_dirty_rect",
                            "dirty_roi": sample.dirty_roi,
                            "emit_roi_crop": sample.emit_roi_crop,
                            "elapsed_ms": t0.elapsed().as_millis() as u64,
                        }));
                    }
                }
                Err(e) => last_err = Some(e),
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        if successful_probes == 0 {
            return Err(last_err.unwrap_or_else(|| {
                WinglideError::VisionError("dxgi_probe_change completed zero valid probes".into())
            }));
        }
        Ok(json!({
            "ok": true,
            "changed": false,
            "method": "dxgi_dirty_rect",
            "probes": successful_probes,
            "elapsed_ms": t0.elapsed().as_millis() as u64,
        }))
    }

    fn tool_pipeline(&mut self, args: &Value) -> WinglideResult<Value> {
        let steps = args
            .get("steps")
            .and_then(Value::as_array)
            .ok_or_else(|| WinglideError::InvalidArgument("winglide_pipeline requires 'steps' array".into()))?;
        if steps.len() > 32 {
            return Err(WinglideError::InvalidArgument(
                "pipeline supports at most 32 steps per call".into(),
            ));
        }
        let return_snapshot = args
            .get("return_snapshot")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut results = Vec::with_capacity(steps.len());
        for (idx, step) in steps.iter().enumerate() {
            let op = step
                .get("op")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    WinglideError::InvalidArgument(format!("pipeline step {idx} missing 'op'"))
                })?;
            let res = match op {
                "click_tag" | "click_name" | "click" => self.tool_click(step)?,
                "type" => self.tool_type(step)?,
                "hotkey" | "scroll" => self.tool_scroll_hotkey(step)?,
                "wait_change" => self.tool_wait_change(step)?,
                "sleep" => {
                    let ms = step
                        .get("ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(150)
                        .clamp(10, 5_000);
                    if !self.cfg.dry_run {
                        let g = self.arbiter.generation();
                        self.arbiter
                            .sleep_interruptible(Duration::from_millis(ms), g)?;
                    }
                    json!({ "ok": true, "slept_ms": ms })
                }
                "snapshot" => self.tool_snapshot(&pipeline_snapshot_args(args, step), false)?,
                other => {
                    return Err(WinglideError::InvalidArgument(format!(
                        "unsupported pipeline op '{other}'"
                    )));
                }
            };
            let step_ok = res.get("ok").and_then(Value::as_bool).unwrap_or(true);
            results.push(json!({ "step": idx, "op": op, "result": res }));
            if !step_ok {
                return Ok(json!({
                    "ok": false,
                    "completed_steps": results.len(),
                    "results": results,
                }));
            }
        }
        let final_snapshot = if return_snapshot {
            let snapshot_args = pipeline_snapshot_args(args, &json!({ "include_image": true }));
            Some(self.tool_snapshot(&snapshot_args, true)?)
        } else {
            None
        };
        Ok(json!({
            "ok": true,
            "completed_steps": results.len(),
            "results": results,
            "snapshot": final_snapshot,
        }))
    }

    fn tool_overlay(&mut self, args: &Value) -> WinglideResult<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("status")
            .trim()
            .to_ascii_lowercase();
        match action.as_str() {
            "status" => Ok(json!({ "ok": true, "overlay": self.overlay.status() })),
            "clear" => Ok(json!({ "ok": true, "overlay": self.overlay.clear() })),
            "radar" => {
                let target = if let Some(tid) = args.get("tag_id").and_then(Value::as_u64) {
                    let expected_hwnd = self.active_target_hwnd()?;
                    self.resolve_tag(Some(tid as u32), None, expected_hwnd)?
                        .0
                        .target_rect
                } else {
                    Rect::new(
                        args.get("x").and_then(Value::as_i64).unwrap_or(100) as i32,
                        args.get("y").and_then(Value::as_i64).unwrap_or(100) as i32,
                        args.get("width").and_then(Value::as_u64).unwrap_or(120) as u32,
                        args.get("height").and_then(Value::as_u64).unwrap_or(40) as u32,
                    )
                };
                let label = args.get("label").and_then(Value::as_str).unwrap_or("Target");
                let ttl_ms = args.get("ttl_ms").and_then(Value::as_u64).unwrap_or(2_500);
                let st = self.overlay.radar(target, label, ttl_ms, self.cfg.dry_run);
                Ok(json!({ "ok": true, "overlay": st }))
            }
            "draw" => {
                let req: OverlayRequest = serde_json::from_value(args.clone()).map_err(|e| {
                    WinglideError::InvalidArgument(format!("invalid overlay draw request: {e}"))
                })?;
                let st = self.overlay.draw(req, self.cfg.dry_run);
                Ok(json!({ "ok": true, "overlay": st }))
            }
            other => Err(WinglideError::InvalidArgument(format!(
                "unsupported overlay action '{other}'; expected draw|radar|clear|status"
            ))),
        }
    }

    fn tool_run_script(&mut self, args: &Value) -> WinglideResult<Value> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("run")
            .trim()
            .to_ascii_lowercase();
        match action.as_str() {
            "load_playbook" => {
                let key = args
                    .get("target_key")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| self.current_playbook_key())
                    .ok_or_else(|| {
                        WinglideError::InvalidArgument(
                            "load_playbook requires 'target_key' or a bound window".into(),
                        )
                    })?;
                let bundle = load_playbook_bundle(&self.playbooks_root, &key)?;
                Ok(json!({ "ok": true, "playbook": bundle }))
            }
            "save_app_md" => {
                self.require_writable("save_app_md")?;
                let key = args
                    .get("target_key")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| self.current_playbook_key())
                    .ok_or_else(|| {
                        WinglideError::InvalidArgument("save_app_md requires 'target_key'".into())
                    })?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| WinglideError::InvalidArgument("missing 'content'".into()))?;
                let expected = args.get("expected_sha256").and_then(Value::as_str);
                let sha = save_app_md_checked(
                    &self.playbooks_root,
                    &key,
                    content,
                    expected,
                    self.cfg.dry_run,
                )?;
                Ok(json!({ "ok": true, "dry_run": self.cfg.dry_run, "target_key": key, "sha256": sha }))
            }
            "save_recipe" => {
                self.require_writable("save_recipe")?;
                let key = args
                    .get("target_key")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| self.current_playbook_key())
                    .ok_or_else(|| {
                        WinglideError::InvalidArgument("save_recipe requires 'target_key'".into())
                    })?;
                let recipe_id = args
                    .get("recipe_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| WinglideError::InvalidArgument("missing 'recipe_id'".into()))?;
                let desc = args
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("Desktop automation recipe");
                let script = args
                    .get("script")
                    .and_then(Value::as_str)
                    .ok_or_else(|| WinglideError::InvalidArgument("missing 'script'".into()))?;
                let ro = args.get("read_only").and_then(Value::as_bool).unwrap_or(false);
                let rec = save_recipe_checked(
                    &self.playbooks_root,
                    &key,
                    recipe_id,
                    desc,
                    script,
                    ro,
                    self.cfg.dry_run,
                )?;
                Ok(json!({ "ok": true, "dry_run": self.cfg.dry_run, "recipe": rec }))
            }
            "run" | "run_recipe" => {
                let eff_mode = self.effective_trust_mode(args)?;
                let caller_ro = args.get("read_only").and_then(Value::as_bool).unwrap_or(false);
                let mut ran_recipe_key_id: Option<(String, String)> = None;
                let (source, ro_flag) = if action == "run_recipe" {
                    let key = args
                        .get("target_key")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| self.current_playbook_key())
                        .ok_or_else(|| {
                            WinglideError::InvalidArgument("run_recipe requires 'target_key'".into())
                        })?;
                    let rid = args
                        .get("recipe_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| WinglideError::InvalidArgument("missing 'recipe_id'".into()))?;
                    let rec = load_recipe(&self.playbooks_root, &key, rid)?;
                    ran_recipe_key_id = Some((key, rid.to_string()));
                    (
                        rec.script,
                        rec.read_only
                            || caller_ro
                            || self.cfg.read_only
                            || eff_mode == TrustMode::Guide,
                    )
                } else {
                    let s = args
                        .get("script")
                        .and_then(Value::as_str)
                        .ok_or_else(|| WinglideError::InvalidArgument("missing 'script'".into()))?
                        .to_string();
                    let ro = caller_ro || self.cfg.read_only || eff_mode == TrustMode::Guide;
                    (s, ro)
                };
                if !ro_flag { self.require_writable(&action)?; }
                let mut bridge = McpScriptBridge {
                    server: self,
                    mode: eff_mode,
                };
                let outcome = run_sandbox_script(&mut bridge, &source, ro_flag)?;
                if outcome.ok
                    && !ro_flag
                    && !self.cfg.dry_run
                    && !self.cfg.read_only
                    && eff_mode != TrustMode::Guide
                {
                    if let Some((ref key, ref rid)) = ran_recipe_key_id {
                        let _ = record_recipe_verified_run(&self.playbooks_root, key, rid)?;
                    }
                }
                Ok(json!({ "ok": outcome.ok, "outcome": outcome }))
            }
            other => Err(WinglideError::InvalidArgument(format!(
                "unsupported winglide_run_script action '{other}'"
            ))),
        }
    }

    #[cfg(windows)]
    pub(crate) fn with_standalone_endpoint(mut self, endpoint: ByokEndpointConfig) -> Self {
        self.standalone_endpoint = Some(endpoint);
        self
    }

    pub fn run_standalone_goal(&mut self, goal: &str, mode: TrustMode) -> WinglideResult<Value> {
        self.pending_mcp_image = None;
        let args = json!({"goal":goal, "mode":mode.as_str(), "max_steps":12});
        self.validate_loop(&args)?;
        let endpoint = if self.cfg.dry_run {
            None
        } else if let Some(endpoint) = &self.standalone_endpoint {
            Some(endpoint.clone())
        } else {
            Some(ByokEndpointConfig::standalone_endpoint()?.ok_or_else(||
                WinglideError::VisionError("No BYOK or local Ollama model available".into()))?)
        };
        self.tool_fast_loop(&args, endpoint)
    }

    fn validate_loop<'a>(&self, args: &'a Value) -> WinglideResult<(&'a str, TrustMode)> {
        let goal = args
            .get("goal")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| WinglideError::InvalidArgument("winglide_fast_loop requires 'goal'".into()))?;
        let mode = self.effective_trust_mode(args)?;
        if mode != TrustMode::Guide { self.ensure_live_hooks_ready()?; }
        Ok((goal, mode))
    }

    fn tool_fast_loop(&mut self, args: &Value, resolved_endpoint: Option<ByokEndpointConfig>) -> WinglideResult<Value> {
        let (goal, mode) = self.validate_loop(args)?;
        let max_steps = args
            .get("max_steps")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 30) as usize;
        let provider_ov = args.get("provider").and_then(Value::as_str);
        let model_ov = args.get("model").and_then(Value::as_str);
        let strong_ov = args.get("strong_model").and_then(Value::as_str);

        if self.cfg.dry_run {
            return Ok(json!({
                "ok": true,
                "dry_run": true,
                "goal": goal,
                "mode": mode.as_str(),
                "steps": 0,
                "status": "dry_run_ready",
            }));
        }

        let byok = match resolved_endpoint {
            Some(endpoint) => endpoint,
            None => ByokEndpointConfig::from_env(provider_ov, model_ov, strong_ov)?,
        };
        let steer = SteerChannel::start_ephemeral(Some(Arc::clone(&self.arbiter)), self.cfg.dry_run);
        let mut session = FastMicroEpochSession::new(goal, self.active_target_hwnd()?);
        let mut trace: Vec<Value> = Vec::new();
        let mut active_model = byok.model.clone();
        let mut consecutive_no_effect: usize = 0;
        let mut last_feedback: Option<String> = None;

        for step_idx in 1..=max_steps {
            if self.arbiter.is_hard_stopped() {
                return Ok(json!({
                    "ok": false,
                    "status": "hard_stopped_double_esc",
                    "steps": trace.len(),
                    "trace": trace,
                }));
            }
            if !steer.wait_while_editing(&self.arbiter, 60_000) {
                return Ok(json!({
                    "ok": false,
                    "status": "steer_edit_timeout_or_stopped",
                    "steps": trace.len(),
                    "trace": trace,
                }));
            }

            let cur_hwnd = self.active_target_hwnd()?;
            session.maybe_roll_epoch(cur_hwnd);

            // Probe DXGI hardware dirty rectangles BEFORE `tool_snapshot` acquires the next frame
            // so the previous action's dirty ROI is preserved for adaptive 1:1 high-res cropping.
            let pre_dirty_roi = if cur_hwnd.is_none() && step_idx > 1 {
                let fg_vp = self.foreground_viewport_rect();
                dxgi_probe_change(&fg_vp, 60, 16)
                    .ok()
                    .filter(|s| s.emit_roi_crop)
                    .and_then(|s| s.dirty_roi)
            } else {
                None
            };

            let snap_val = self.tool_snapshot(&json!({
                "include_image": true,
                "save_image": false,
                "format": "compact",
            }), false)?;

            // Adaptive DXGI dirty-rect 1:1 high-res ROI crop when unoccluded foreground window
            // changed <= 1/3 area; otherwise full Set-of-Mark annotated window frame so the VLM
            // sees exact `[1]..[N]` anchors matching the legend while `last_frame` stays raw.
            let mut view_desc = format!(
                "window={} mode={}",
                cur_hwnd
                    .map(|h| format!("{h:#x}"))
                    .unwrap_or_else(|| "foreground".into()),
                mode.as_str()
            );
            let mut img_for_vlm = self
                .last_som_frame
                .as_ref()
                .filter(|(owner, _)| *owner == cur_hwnd)
                .or_else(|| {
                    self.last_frame
                        .as_ref()
                        .filter(|(owner, _)| *owner == cur_hwnd)
                })
                .map(|(_, img)| img.clone())
                .ok_or_else(|| {
                    WinglideError::VisionError("no frame available for visual fast_loop".into())
                })?;
            if let Some(roi) = pre_dirty_roi {
                let vp = self.foreground_viewport_rect();
                let rx = (roi.x - vp.x).max(0) as u32;
                let ry = (roi.y - vp.y).max(0) as u32;
                let rw = roi.width.min(img_for_vlm.width().saturating_sub(rx));
                let rh = roi.height.min(img_for_vlm.height().saturating_sub(ry));
                if rw >= 32 && rh >= 32 {
                    img_for_vlm =
                        image::imageops::crop_imm(&img_for_vlm, rx, ry, rw, rh).to_image();
                    view_desc = format!("dxgi_dirty_roi({}x{} at {},{})", rw, rh, roi.x, roi.y);
                }
            }

            let jpeg_bytes = ScreenCapturer::encode_jpeg_bytes(&img_for_vlm, 80)?;
            let img_b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
            let legend_lines: Vec<String> = snap_val
                .get("legend")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let legend_block = legend_lines.join("\n");

            // Atomically wait until `editing == false` and capture `(rev_at_req, queued)` under
            // SteerChannel's single state mutex immediately before pushing the VLM user turn.
            let Some((rev_at_req, queued)) = steer.wait_and_snapshot_rev_drain(&self.arbiter, 60_000) else {
                return Ok(json!({
                    "ok": false,
                    "status": "steer_edit_timeout_or_stopped",
                    "steps": trace.len(),
                    "trace": trace,
                }));
            };
            if !queued.is_empty() {
                session.queue_steer_notes(&queued);
            }
            let _user_text = session.push_user_turn(&FastTurnInput {
                image_mime: "image/jpeg",
                image_b64: &img_b64,
                view_desc: &view_desc,
                legend_block: &legend_block,
                step_index: step_idx,
                last_feedback: last_feedback.as_deref(),
            });

            let (raw_reply, timings) = match post_byok_fast_turn(&byok, &active_model, &session) {
                Ok(v) => v,
                Err(err) => {
                    session.rollback_last_user_turn();
                    if let Some(ref fb) = byok.fallback_model {
                        if active_model != *fb {
                            active_model = fb.clone();
                            session.reset_epoch_for_handoff(cur_hwnd, Some("switched to fallback model"));
                            continue;
                        }
                    }
                    return Err(err);
                }
            };

            // Revision Fence: discard stale in-flight decision if user hit Alt+Q while HTTP was in flight.
            if !steer.allow_dispatch_for_rev(rev_at_req) {
                session.rollback_last_user_turn();
                trace.push(json!({
                    "step": step_idx,
                    "discarded_by_revision_fence": true,
                    "rev_at_request": rev_at_req,
                    "rev_live": steer.current_rev(),
                }));
                continue;
            }

            let action = parse_fast_step_action(&raw_reply)?;
            session.record_assistant_reply(&raw_reply, &format!("{}: {}", action.act, action.note));

            match action.act.as_str() {
                "done" => {
                    trace.push(json!({ "step": step_idx, "act": "done", "note": action.note, "timings": timings }));
                    return Ok(json!({
                        "ok": true,
                        "status": "done",
                        "note": action.note,
                        "provider": byok.provider.as_str(),
                        "model": active_model,
                        "steps": trace.len(),
                        "trace": trace,
                    }));
                }
                "human_gate" => {
                    return Ok(json!({
                        "ok": true,
                        "status": "human_gate",
                        "note": action.note,
                        "steps": trace.len(),
                        "trace": trace,
                    }));
                }
                "escalate" => {
                    if let Some(ref strong) = byok.strong_model {
                        if active_model != *strong {
                            active_model = strong.clone();
                            session.reset_epoch_for_handoff(cur_hwnd, Some("escalated to strong model"));
                            trace.push(json!({ "step": step_idx, "escalated_to": active_model, "note": action.note }));
                            continue;
                        }
                    }
                    return Ok(json!({
                        "ok": false,
                        "status": "escalated_to_caller",
                        "note": action.note,
                        "steps": trace.len(),
                        "trace": trace,
                    }));
                }
                "click" | "type" | "scroll" | "hotkey" => {
                    let act_kind = action.act.as_str();
                    let res = match act_kind {
                        "click" => self.tool_click(&json!({
                            "tag_id": action.tag,
                            "high_risk": action.risk,
                            "mode": mode.as_str(),
                        })),
                        "type" => self.tool_type(&json!({
                            "tag_id": action.tag,
                            "text": action.text.unwrap_or_default(),
                            "high_risk": action.risk,
                            "mode": mode.as_str(),
                        })),
                        "scroll" => {
                            let notches = match action.dir.as_deref() {
                                Some("up") => action.notches.unwrap_or(3).abs(),
                                Some("down") | None => -action.notches.unwrap_or(3).abs(),
                                Some("left") => -action.notches.unwrap_or(3).abs(),
                                Some("right") => action.notches.unwrap_or(3).abs(),
                                _ => -3,
                            };
                            let horiz = matches!(action.dir.as_deref(), Some("left" | "right"));
                            self.tool_scroll_hotkey(&json!({
                                "notches": notches,
                                "horizontal": horiz,
                                "high_risk": action.risk,
                                "mode": mode.as_str(),
                            }))
                        }
                        "hotkey" => self.tool_scroll_hotkey(&json!({
                            "hotkey": action.keys.unwrap_or_default(),
                            "high_risk": action.risk,
                            "mode": mode.as_str(),
                        })),
                        _ => unreachable!(),
                    };
                    match res {
                        Ok(v) => {
                            let step_ok = v.get("ok").and_then(Value::as_bool).unwrap_or(true);
                            if step_ok {
                                consecutive_no_effect = 0;
                                last_feedback = Some(format!("ok ({act_kind})"));
                            } else {
                                consecutive_no_effect += 1;
                                let reason = v
                                    .get("reason")
                                    .and_then(Value::as_str)
                                    .unwrap_or("action_not_applied");
                                last_feedback = Some(format!("failed ({act_kind}): {reason}"));
                            }
                            trace.push(json!({ "step": step_idx, "act": act_kind, "result": v, "timings": timings }));
                        }
                        Err(WinglideError::ActionNoEffect(msg)) => {
                            consecutive_no_effect += 1;
                            last_feedback = Some(format!("no_effect ({act_kind}): {msg}"));
                            trace.push(json!({ "step": step_idx, "act": act_kind, "no_effect": msg }));
                        }
                        Err(e) => return Err(e),
                    }
                    if consecutive_no_effect >= 2 {
                        if let Some(ref strong) = byok.strong_model {
                            if active_model != *strong {
                                active_model = strong.clone();
                                session.reset_epoch_for_handoff(
                                    cur_hwnd,
                                    Some("2x no-effect escalation to strong model"),
                                );
                            }
                        }
                    }
                }
                other => {
                    trace.push(json!({ "step": step_idx, "unknown_act": other, "note": action.note }));
                }
            }
        }

        Ok(json!({
            "ok": true,
            "status": "max_steps_reached",
            "steps": trace.len(),
            "trace": trace,
        }))
    }

    fn tool_status(&self) -> WinglideResult<Value> {
        let byok_ready = ByokEndpointConfig::from_env(None, None, None)
            .ok()
            .map(|c| {
                json!({
                    "provider": c.provider.as_str(),
                    "model": c.model,
                    "strong_model": c.strong_model,
                })
            });
        Ok(json!({
            "ok": true,
            "version": SERVER_VERSION,
            "trust_mode": self.cfg.trust_mode.as_str(),
            "read_only": self.cfg.read_only,
            "dry_run": self.cfg.dry_run,
            "bound_window": self.bound_window,
            "human_active": self.arbiter.is_human_active(),
            "hard_stopped": self.arbiter.is_hard_stopped(),
            "hooks_active": self.arbiter.hooks_active(),
            "arbiter_generation": self.arbiter.generation(),
            "overlay": self.overlay.status(),
            "byok": byok_ready,
        }))
    }
}

fn check_script_action_ok(v: Value) -> WinglideResult<String> {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        let reason = v
            .get("reason")
            .or_else(|| v.pointer("/outcome/NeedsForegroundFallback/reason"))
            .or_else(|| v.get("outcome"))
            .or_else(|| v.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("desktop action reported ok=false");
        return Err(WinglideError::ActionNoEffect(reason.to_string()));
    }
    Ok(v.to_string())
}

struct McpScriptBridge<'a> {
    server: &'a mut WinglideServer,
    mode: TrustMode,
}

impl<'a> ScriptHostBridge for McpScriptBridge<'a> {
    fn snapshot_tags(&mut self, query: Option<&str>) -> WinglideResult<(String, Vec<SomTag>)> {
        let _ = self.server.tool_snapshot(&json!({
            "include_image": false,
            "query": query,
        }), false)?;
        let title = self
            .server
            .bound_window
            .as_ref()
            .map(|b| b.title.clone())
            .unwrap_or_else(|| "foreground".into());
        let filter = SnapshotFilter {
            query: query.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            roles: Vec::new(),
            max_nodes: None,
        };
        let tags: Vec<SomTag> = if let Some(latest) = self.server.history.latest() {
            let matched = filter_and_rank_records(&latest.records, &filter);
            matched
                .into_iter()
                .filter_map(|r| self.server.last_tags.get(&r.tag_id).map(|(t, _)| t.clone()))
                .collect()
        } else {
            let mut all: Vec<SomTag> = self
                .server
                .last_tags
                .values()
                .map(|(t, _)| t.clone())
                .collect();
            all.sort_by_key(|t| t.tag_id);
            all
        };
        Ok((title, tags))
    }

    fn state_fingerprint(&mut self) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let target_hwnd = if self.server.cfg.dry_run {
            None
        } else {
            self.server.active_target_hwnd().ok()?
        };
        let title = self
            .server
            .bound_window
            .as_ref()
            .map(|b| b.title.as_str())
            .unwrap_or("foreground");
        // Read-only UIA probe so post-action LoopGuard NEVER overwrites `last_tags`,
        // evicts `SnapshotHistoryRing` epochs, or captures discarded bitmaps mid-script.
        let mut items: Vec<String> = if self.server.cfg.dry_run {
            self.server
                .last_tags
                .values()
                .map(|(tag, ident)| {
                    format!(
                        "{}|{}|{}|{}|None|{:?}|{}",
                        tag.control_type.to_ascii_lowercase(),
                        tag.name.trim().to_ascii_lowercase(),
                        tag.target_center.x.div_euclid(8),
                        tag.target_center.y.div_euclid(8),
                        ident.expanded,
                        ident.value_preview.as_deref().unwrap_or(""),
                    )
                })
                .collect()
        } else {
            let raw_nodes = self
                .server
                .uia
                .snapshot_enriched_raw_nodes(target_hwnd, false, false)
                .ok()?;
            let viewport = ScreenCapturer::virtual_desktop_rect();
            let filtered = UiaSnapshotter::filter_and_assign_tags_enriched(raw_nodes, viewport);
            filtered
                .iter()
                .map(|n| {
                    let center = n.element.bounds.center();
                    let checked = parse_checked_marker(&n.element.class_name);
                    format!(
                        "{}|{}|{}|{}|{:?}|{:?}|{}",
                        n.element.control_type.to_ascii_lowercase(),
                        n.element.name.trim().to_ascii_lowercase(),
                        center.x.div_euclid(8),
                        center.y.div_euclid(8),
                        checked,
                        n.expanded,
                        n.value_preview.as_deref().unwrap_or(""),
                    )
                })
                .collect()
        };
        items.sort();
        items.dedup();
        let mut h = Sha256::new();
        h.update(title.as_bytes());
        h.update(b"\n");
        for it in items {
            h.update(it.as_bytes());
            h.update(b"\n");
        }
        Some(h.finalize().into())
    }

    fn click_tag(&mut self, tag_id: u32) -> WinglideResult<String> {
        let v = self
            .server
            .tool_click(&json!({ "tag_id": tag_id, "mode": self.mode.as_str() }))?;
        check_script_action_ok(v)
    }

    fn click_name(&mut self, name: &str) -> WinglideResult<String> {
        let v = self
            .server
            .tool_click(&json!({ "name": name, "mode": self.mode.as_str() }))?;
        check_script_action_ok(v)
    }

    fn type_text(&mut self, text: &str, clear_first: bool) -> WinglideResult<String> {
        let v = self.server.tool_type(&json!({
            "text": text,
            "clear_first": clear_first,
            "mode": self.mode.as_str()
        }))?;
        check_script_action_ok(v)
    }

    fn type_into_tag(&mut self, tag_id: u32, text: &str, clear_first: bool) -> WinglideResult<String> {
        let v = self.server.tool_type(&json!({
            "tag_id": tag_id,
            "text": text,
            "clear_first": clear_first,
            "mode": self.mode.as_str()
        }))?;
        check_script_action_ok(v)
    }

    fn hotkey(&mut self, combo: &str) -> WinglideResult<String> {
        let v = self
            .server
            .tool_scroll_hotkey(&json!({ "hotkey": combo, "mode": self.mode.as_str() }))?;
        check_script_action_ok(v)
    }

    fn scroll(&mut self, notches: i32, horizontal: bool) -> WinglideResult<String> {
        let v = self.server.tool_scroll_hotkey(&json!({
            "notches": notches,
            "horizontal": horizontal,
            "mode": self.mode.as_str()
        }))?;
        check_script_action_ok(v)
    }

    fn sleep_ms(&mut self, ms: u64) -> WinglideResult<()> {
        if !self.server.cfg.dry_run {
            let g = self.server.arbiter.generation();
            self.server
                .arbiter
                .sleep_interruptible(Duration::from_millis(ms.min(5_000)), g)?;
        }
        Ok(())
    }

    fn is_hard_stopped(&self) -> bool {
        self.server.arbiter.is_hard_stopped()
    }
}

fn parse_checked_marker(class_name: &str) -> Option<bool> {
    if class_name.contains("checked=true") {
        Some(true)
    } else if class_name.contains("checked=false") {
        Some(false)
    } else {
        None
    }
}

pub fn is_likely_high_risk_label(label: &str) -> bool {
    let low = label.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "export", "overwrite", "导出", "覆盖",
        "delete",
        "remove",
        "erase",
        "uninstall",
        "format",
        "wipe",
        "pay",
        "purchase",
        "checkout",
        "buy now",
        "place order",
        "transfer",
        "wire",
        "send",
        "publish",
        "submit",
        "shutdown",
        "restart",
        "删除",
        "付款",
        "支付",
        "转账",
        "发送",
        "卸载",
        "格式化",
    ];
    KEYWORDS.iter().any(|k| low.contains(k))
}

fn pipeline_snapshot_args(pipeline: &Value, step: &Value) -> Value {
    let mut snapshot = step.clone();
    if snapshot.get("save_image").is_none_or(Value::is_null) {
        if let Some(value) = pipeline.get("save_image").filter(|v| !v.is_null()) {
            snapshot["save_image"] = value.clone();
        }
    }
    snapshot
}

fn capture_requested(args: &Value, preference: Option<&str>) -> WinglideResult<bool> {
    match args.get("save_image") {
        Some(Value::Bool(b)) => Ok(*b),
        None | Some(Value::Null) => Ok(preference.is_some_and(|v| v.trim() == "1")),
        Some(_) => Err(WinglideError::InvalidArgument(
            "save_image must be a boolean".into(),
        )),
    }
}

fn error_kind(err: &WinglideError) -> &'static str {
    match err {
        WinglideError::InvalidArgument(_) => "invalid_argument",
        WinglideError::UserTakeoverActive(_) => "user_takeover_active",
        WinglideError::Timeout(_) => "timeout",
        WinglideError::PlatformError(_) => "platform_error",
        WinglideError::VisionError(_) => "vision_error",
        WinglideError::IoError(_) => "io_error",
        WinglideError::SerializationError(_) => "serialization_error",
        WinglideError::ActionNoEffect(_) => "action_no_effect",
        WinglideError::ReadOnlyBlocked(_) => "read_only_blocked",
    }
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "winglide_windows",
            "description": "List desktop windows, bind supported windows for background UI Automation (`bind_bg`), launch an app in the background (`launch_bg`, confirmed in Review mode), unbind (`unbind_bg`), or focus a window.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "bind_bg", "unbind_bg", "launch_bg", "focus"] },
                    "mode": { "type": "string", "enum": ["guide", "review", "auto"] },
                    "query": { "type": "string" },
                    "hwnd": { "type": "integer" },
                    "title_contains": { "type": "string" },
                    "program": { "type": "string" },
                    "args": { "type": "string" },
                    "wait_ms": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "winglide_snapshot",
            "description": "Capture a Set-of-Mark `[1]..[N]` screenshot and UI Automation control legend for the bound background window (PrintWindow + event-driven WGC fallback) or primary monitor, supporting token-saving epoch deltas (`since_epoch`) and search filtering (`query`, `role`, `limit`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "hwnd": { "type": "integer" },
                    "query": { "type": "string" },
                    "role": { "type": "string" },
                    "limit": { "type": "integer" },
                    "format": { "type": "string", "enum": ["compact", "json"] },
                    "since_epoch": { "type": "integer" },
                    "save_image": { "type": "boolean", "description": "Opt into disk storage independently of the MCP image response." },
                    "include_image": { "type": "boolean" }
                }
            }
        }),
        json!({
            "name": "winglide_click",
            "description": "Click a control by `[tag_id]` or `name`, or walk a native Win32 menu (`menu_path`). Runs background-first via UIA on bound windows (optional warning-guarded foreground flash via `allow_foreground_fallback=true`). Respects `TrustMode` (`guide` draws Coach arrows; `review` confirms high-risk clicks).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tag_id": { "type": "integer" },
                    "name": { "type": "string" },
                    "menu_path": { "type": "array", "items": { "type": "string" } },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double_click": { "type": "boolean" },
                    "delivery_mode": { "type": "string", "enum": ["auto", "background", "foreground"] },
                    "allow_foreground_fallback": { "type": "boolean" },
                    "takeover_warn_ms": { "type": "integer" },
                    "high_risk": { "type": "boolean" },
                    "mode": { "type": "string", "enum": ["guide", "review", "auto"] }
                }
            }
        }),
        json!({
            "name": "winglide_type",
            "description": "Enter text into a desktop control via background-first UIA ValuePattern/WM_SETTEXT with readback verification, or transactional Win+V-private clipboard paste / Unicode input.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tag_id": { "type": "integer" },
                    "name": { "type": "string" },
                    "text": { "type": "string" },
                    "clear_first": { "type": "boolean" },
                    "submit_enter": { "type": "boolean" },
                    "use_clipboard": { "type": "boolean" },
                    "allow_foreground_fallback": { "type": "boolean" },
                    "takeover_warn_ms": { "type": "integer" },
                    "high_risk": { "type": "boolean" },
                    "mode": { "type": "string", "enum": ["guide", "review", "auto"] }
                },
                "required": ["text"]
            }
        }),
        json!({
            "name": "winglide_scroll_hotkey",
            "description": "Scroll a bound window via UIA ScrollPattern or send a keyboard shortcut (`ctrl+s`, `alt+f4`, etc.).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "hotkey": { "type": "string" },
                    "notches": { "type": "integer" },
                    "horizontal": { "type": "boolean" },
                    "allow_foreground_fallback": { "type": "boolean" },
                    "takeover_warn_ms": { "type": "integer" },
                    "high_risk": { "type": "boolean" },
                    "mode": { "type": "string", "enum": ["guide", "review", "auto"] }
                }
            }
        }),
        json!({
            "name": "winglide_wait_change",
            "description": "Wait for visual UI change using DXGI hardware dirty rectangles (foreground) or background PrintWindow/WGC pixel diffing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "timeout_ms": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "winglide_pipeline",
            "description": "Execute a predictable sequence of up to 32 desktop steps (`click_tag`, `click_name`, `type`, `hotkey`, `scroll`, `wait_change`, `sleep`, `snapshot`) in a single MCP request.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "steps": { "type": "array", "items": { "type": "object" } },
                    "save_image": { "type": "boolean" },
                    "return_snapshot": { "type": "boolean" }
                },
                "required": ["steps"]
            }
        }),
        json!({
            "name": "winglide_overlay",
            "description": "Draw anti-aliased glowing Coach shapes and radar boxes (capture exclusion requested by default).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["draw", "radar", "clear", "status"] },
                    "shapes": { "type": "array", "items": { "type": "object" } },
                    "banner": { "type": "string" },
                    "ttl_ms": { "type": "integer" },
                    "dismissible": { "type": "boolean" },
                    "tag_id": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "width": { "type": "integer" },
                    "height": { "type": "integer" },
                    "label": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "winglide_run_script",
            "description": "Run a zero-network, zero-filesystem Rhai desktop micro-script with 4-slot SHA-256 LoopGuard, or load/save local `%LOCALAPPDATA%\\winglide\\playbooks\\` `APP.md` guides and recipes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["run", "load_playbook", "save_app_md", "save_recipe", "run_recipe"] },
                    "script": { "type": "string" },
                    "read_only": { "type": "boolean" },
                    "mode": { "type": "string", "enum": ["guide", "review", "auto"] },
                    "target_key": { "type": "string" },
                    "content": { "type": "string" },
                    "expected_sha256": { "type": "string" },
                    "recipe_id": { "type": "string" },
                    "description": { "type": "string" }
                }
            }
        }),
        json!({
            "name": "winglide_fast_loop",
            "description": "Run a visual desktop task with DXGI region cropping, 5-turn context history, Alt+Q Revision Fence and Double-Esc emergency stop. Requires a configured vision provider (local Ollama or BYOK).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": { "type": "string" },
                    "max_steps": { "type": "integer" },
                    "provider": { "type": "string", "enum": ["openai", "ollama", "anthropic", "gemini"] },
                    "model": { "type": "string" },
                    "strong_model": { "type": "string" },
                    "mode": { "type": "string", "enum": ["guide", "review", "auto"] }
                },
                "required": ["goal"]
            }
        }),
        json!({
            "name": "winglide_status",
            "description": "Inspect WinGlide trust mode, bound window, human-yield, Double-Esc emergency-stop state, overlay status, and configured BYOK provider.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::WindowInfo;

    fn dry_server(read_only: bool, trust_mode: TrustMode) -> WinglideServer {
        let pb = std::env::temp_dir().join(format!("winglide_srv_test_{}", now_epoch_ms()));
        WinglideServer::new(ServerConfig {
            dry_run: true,
            read_only,
            trust_mode,
            playbooks_root: Some(pb),
        })
        .with_mock_windows(vec![
            WindowInfo {
                hwnd: 0x1001,
                pid: 4242,
                title: "Invoice.xlsx - Excel".into(),
                class_name: "XLMAIN".into(),
                bounds: Rect::new(0, 0, 1280, 720),
                is_visible: true,
                is_minimized: false,
                is_maximized: false,
                is_hung: false,
                is_foreground: false,
                is_dialog_like: None,
            },
            WindowInfo {
                hwnd: 0x2002,
                pid: 4243,
                title: "Google Chrome".into(),
                class_name: "Chrome_WidgetWin_1".into(),
                bounds: Rect::new(0, 0, 1280, 720),
                is_visible: true,
                is_minimized: false,
                is_maximized: false,
                is_hung: false,
                is_foreground: false,
                is_dialog_like: None,
            },
        ])
    }

    #[test]
    fn jsonrpc_initialize_and_tools_list_return_11_desktop_tools() {
        let mut srv = dry_server(false, TrustMode::Review);
        let init = srv
            .handle_json_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "winglide");

        let list = srv
            .handle_json_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#)
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 11);
    }

    #[test]
    fn read_only_blocks_mutating_calls_while_allowing_snapshot_and_overlay() {
        let mut srv = dry_server(true, TrustMode::Auto);
        let snap = srv.dispatch_tool("winglide_snapshot", &json!({})).unwrap();
        assert_eq!(snap["ok"], true);
        let ov = srv
            .dispatch_tool("winglide_overlay", &json!({ "action": "status" }))
            .unwrap();
        assert_eq!(ov["ok"], true);

        let click_err = srv
            .dispatch_tool("winglide_click", &json!({ "tag_id": 1 }))
            .unwrap_err();
        assert!(matches!(click_err, WinglideError::ReadOnlyBlocked(_)));
    }

    #[test]
    fn review_mode_fails_closed_on_high_risk_labels_and_guide_mode_never_clicks() {
        let mut srv = dry_server(false, TrustMode::Review);
        srv.dispatch_tool("winglide_snapshot", &json!({})).unwrap();
        // Exercise label-driven high-risk gating WITHOUT passing `"high_risk": true`.
        let delete_tag = SomTag {
            tag_id: 2,
            name: "Delete Account".into(),
            control_type: "Button".into(),
            target_rect: Rect::new(280, 80, 140, 36),
            target_center: crate::types::Point::new(350, 98),
            label_rect: Rect::new(280, 80, 22, 16),
        };
        srv.last_tags.insert(2, (delete_tag, TagNativeIdentity::default()));
        let label_err = srv
            .dispatch_tool("winglide_click", &json!({ "tag_id": 2 }))
            .unwrap_err();
        assert!(matches!(label_err, WinglideError::UserTakeoverActive(_)));

        // Explicit `"high_risk": true` also fails closed on non-destructive labels and scroll.
        let err = srv
            .dispatch_tool("winglide_click", &json!({ "tag_id": 1, "high_risk": true }))
            .unwrap_err();
        assert!(matches!(err, WinglideError::UserTakeoverActive(_)));
        let scroll_err = srv
            .dispatch_tool("winglide_scroll_hotkey", &json!({ "notches": -3, "high_risk": true }))
            .unwrap_err();
        assert!(matches!(scroll_err, WinglideError::UserTakeoverActive(_)));

        let mut guide_srv = dry_server(false, TrustMode::Guide);
        guide_srv.dispatch_tool("winglide_snapshot", &json!({})).unwrap();
        let guided = guide_srv
            .dispatch_tool("winglide_click", &json!({ "tag_id": 1 }))
            .unwrap();
        assert_eq!(guided["mode"], "guide");

        // Monotonic trust narrowing: Review cannot escalate per-call to Auto,
        // and Guide blocks launch_bg/focus.
        let esc_err = srv
            .dispatch_tool("winglide_click", &json!({ "tag_id": 1, "mode": "auto" }))
            .unwrap_err();
        assert!(matches!(esc_err, WinglideError::ReadOnlyBlocked(_)));
        let launch_err = guide_srv
            .dispatch_tool("winglide_windows", &json!({ "action": "launch_bg", "program": "notepad.exe" }))
            .unwrap_err();
        assert!(matches!(launch_err, WinglideError::ReadOnlyBlocked(_)));
        let focus_err = guide_srv
            .dispatch_tool("winglide_windows", &json!({ "action": "focus", "hwnd": 0x1001 }))
            .unwrap_err();
        assert!(matches!(focus_err, WinglideError::ReadOnlyBlocked(_)));

        // Unbound `delivery_mode="background"` must fail closed rather than clicking foreground.
        let bg_err = srv
            .dispatch_tool(
                "winglide_click",
                &json!({ "tag_id": 1, "delivery_mode": "background" }),
            )
            .unwrap_err();
        assert!(matches!(bg_err, WinglideError::InvalidArgument(_)));

        // Per-snapshot `hwnd` override followed by unbound click must reject scope mismatch.
        srv.dispatch_tool("winglide_snapshot", &json!({ "hwnd": 0x1001 }))
            .unwrap();
        let scope_err = srv
            .dispatch_tool("winglide_click", &json!({ "tag_id": 1 }))
            .unwrap_err();
        assert!(matches!(scope_err, WinglideError::InvalidArgument(_)));

        // Typing with explicit `"tag_id": null` must not fail tag resolution.
        let typed = srv
            .dispatch_tool("winglide_type", &json!({ "tag_id": Value::Null, "text": "hello" }))
            .unwrap();
        assert_eq!(typed["ok"], true);
    }

    #[test]
    fn bind_bg_accepts_desktop_and_browser_windows() {
        let mut srv = dry_server(false, TrustMode::Auto);
        let ok = srv
            .dispatch_tool("winglide_windows", &json!({ "action": "bind_bg", "hwnd": 0x1001 }))
            .unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["bound_window"]["class_name"], "XLMAIN");

        let browser_bind = srv
            .dispatch_tool("winglide_windows", &json!({ "action": "bind_bg", "hwnd": 0x2002 }))
            .unwrap();
        assert_eq!(browser_bind["ok"], true);
        assert_eq!(browser_bind["bound_window"]["class_name"], "Chrome_WidgetWin_1");
        assert_eq!(browser_bind["bound_window"]["title"], "Google Chrome");

        let browser_ok = srv
            .dispatch_tool(
                "winglide_windows",
                &json!({ "action": "launch_bg", "program": "chrome.exe" }),
            )
            .unwrap();
        assert_eq!(browser_ok["ok"], true);
        assert_eq!(browser_ok["program"], "chrome.exe");
    }

    #[test]
    fn status_cannot_clear_human_emergency_stop() {
        let mut srv = dry_server(false, TrustMode::Auto);
        srv.arbiter().latch_hard_stop();
        let status = srv.dispatch_tool("winglide_status", &json!({"clear_hard_stop":true})).unwrap();
        assert_eq!(status["hard_stopped"], true);
        assert!(srv.arbiter().is_hard_stopped());
        assert!(matches!(srv.require_writable("launch_bg"), Err(WinglideError::UserTakeoverActive(_))));
        assert!(!tool_definitions().iter().any(|t| t.to_string().contains("clear_hard_stop")));
    }

    #[test]
    fn windows_respect_narrower_modes() {
        let mut srv = dry_server(false, TrustMode::Auto);
        for action in ["launch_bg", "focus"] {
            assert!(matches!(srv.tool_windows(&json!({"action":action,"mode":"guide"})), Err(WinglideError::ReadOnlyBlocked(_))));
        }
        let err = srv.tool_windows(&json!({"action":"launch_bg","mode":"review","program":"app","args":"private"})).unwrap_err();
        assert!(matches!(err, WinglideError::UserTakeoverActive(_)));
        assert!(!err.to_string().contains("private"));
        for label in ["Export", "OVERWRITE", "导出", "覆盖"] {
            assert!(is_likely_high_risk_label(label));
        }
        assert!(!is_likely_high_risk_label("View"));
    }

    #[test]
    fn pipeline_snapshot_inherits_capture_policy_without_overriding_step() {
        let pipeline = json!({"save_image":false, "steps":[{"op":"snapshot"}]});
        let step = &pipeline["steps"][0];
        let inherited = pipeline_snapshot_args(&pipeline, step);
        assert_eq!(inherited["save_image"], false);
        assert!(!capture_requested(&inherited, Some("1")).unwrap());
        let explicit = pipeline_snapshot_args(&pipeline, &json!({"op":"snapshot","save_image":true}));
        assert!(capture_requested(&explicit, None).unwrap());
        assert!(capture_requested(&pipeline_snapshot_args(&json!({}), step), Some("1")).unwrap());
        let null = pipeline_snapshot_args(&pipeline, &json!({"op":"snapshot","save_image":null}));
        assert_eq!(null["save_image"], false);
        assert!(!capture_requested(&null, Some("1")).unwrap());
        let invalid = pipeline_snapshot_args(&pipeline, &json!({"op":"snapshot","save_image":"invalid"}));
        assert!(capture_requested(&invalid, Some("1")).is_err());
    }

    #[test]
    fn live_mutations_fail_closed_without_hooks() {
        let mut srv = dry_server(false, TrustMode::Review);
        assert!(!srv.arbiter().hooks_active());
        assert!(srv.ensure_live_hooks_ready().is_ok());
        assert_eq!(srv.tool_status().unwrap()["hooks_active"], false);
        srv.cfg.dry_run = false;
        for result in [
            srv.ensure_live_hooks_ready().map(|_| Value::Null),
            srv.tool_click(&json!({"menu_path":["File"]})),
            srv.tool_type(&json!({"text":"Inspect"})),
            srv.tool_scroll_hotkey(&json!({"hotkey":"ctrl+c"})),
            srv.tool_run_script(&json!({"script":"let value = 1;"})),
            srv.dispatch_tool("winglide_fast_loop", &json!({"goal":"Inspect"})),
        ] {
            assert!(matches!(&result, Err(WinglideError::PlatformError(message))
                if message == "Emergency-stop and human-yield hooks failed to initialize; refusing live mutating action."), "{result:?}");
        }
    }

    #[test]
    fn standalone_goal_reuses_fast_loop_and_trust_ceiling() {
        let mut srv = dry_server(false, TrustMode::Review);
        let out = srv.run_standalone_goal("Inspect the current window", TrustMode::Review).unwrap();
        assert_eq!(out["status"], "dry_run_ready");
        assert_eq!(out["mode"], "review");
        assert_eq!(out["steps"], 0);
        assert!(srv.run_standalone_goal("", TrustMode::Review).is_err());
        assert!(srv.run_standalone_goal("Inspect", TrustMode::Auto).is_err());
    }

    #[test]
    fn pipeline_only_delivers_a_requested_final_snapshot() {
        let mut srv = dry_server(false, TrustMode::Auto);
        for requested in [false, true] {
            let result = srv.dispatch_tool("winglide_pipeline", &json!({
                "steps": [{"op":"snapshot"}], "return_snapshot":requested, "save_image":false,
            })).unwrap();
            assert!(result["results"][0]["result"].is_object());
            assert_eq!(result["snapshot"].is_object(), requested);
            assert!(srv.pending_mcp_image.is_none());
        }
        let result = srv.dispatch_tool("winglide_pipeline", &json!({
            "steps": [{"op":"snapshot"}, {"op":"invalid"}], "return_snapshot":true,
        }));
        assert!(result.is_err());
        assert!(srv.pending_mcp_image.is_none());
    }

    #[test]
    fn image_delivery_is_request_scoped() {
        let mut srv = dry_server(false, TrustMode::Auto);
        let rpc = srv.handle_json_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"winglide_snapshot"}}"#).unwrap();
        let blocks = rpc["result"]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        let payload: Value = serde_json::from_str(blocks[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload.get("som_jpg_path"), Some(&Value::Null));
        assert!(!capture_requested(&json!({}), None).unwrap());
        assert!(capture_requested(&json!({}), Some("1")).unwrap());
        assert!(capture_requested(&json!({"save_image": null}), Some("1")).unwrap());
        assert!(!capture_requested(&json!({"save_image": null}), None).unwrap());
        assert!(!capture_requested(&json!({"save_image":false}), Some("1")).unwrap());
        let (_, som) = srv.last_som_frame.as_ref().unwrap();
        let jpeg = ScreenCapturer::encode_jpeg_bytes(som, 84).unwrap();
        srv.pending_mcp_image = Some(jpeg.clone());
        let content = srv.response_content(json!({}));
        assert_eq!(content[1]["mimeType"], "image/jpeg");
        let data = base64::engine::general_purpose::STANDARD.decode(content[1]["data"].as_str().unwrap()).unwrap();
        assert_eq!(data, jpeg);
        assert!(image::load_from_memory(&data).is_ok());
        assert_eq!(srv.response_content(json!({})).len(), 1);
        for name in ["bad", "winglide_status", "winglide_snapshot"] {
            srv.pending_mcp_image = Some(jpeg.clone());
            let result = srv.dispatch_tool(name, &json!({"include_image":false}));
            assert_eq!(result.is_err(), name == "bad");
            assert!(srv.pending_mcp_image.is_none());
        }
        srv.capture_dir = std::env::current_exe().unwrap();
        assert!(srv.write_capture_jpeg("som", &jpeg).is_err());
    }

    #[test]
    fn rhai_script_runs_and_enforces_read_only() {
        let mut srv = dry_server(true, TrustMode::Review);
        let ok = srv
            .dispatch_tool(
                "winglide_run_script",
                &json!({ "action": "run", "script": "let tags = snapshot(\"\"); tags.len()" }),
            )
            .unwrap();
        assert_eq!(ok["ok"], true);
        let blocked = srv
            .dispatch_tool(
                "winglide_run_script",
                &json!({ "action": "run", "script": "click_tag(1)" }),
            )
            .unwrap_err();
        assert!(matches!(blocked, WinglideError::ReadOnlyBlocked(_)));

        // Per-call mode narrowing (`Auto` -> `Review`) must propagate through `McpScriptBridge`.
        let mut auto_srv = dry_server(false, TrustMode::Auto);
        auto_srv.dispatch_tool("winglide_snapshot", &json!({})).unwrap();
        let delete_tag = SomTag {
            tag_id: 2,
            name: "Delete Account".into(),
            control_type: "Button".into(),
            target_rect: Rect::new(280, 80, 140, 36),
            target_center: crate::types::Point::new(350, 98),
            label_rect: Rect::new(280, 80, 22, 16),
        };
        auto_srv
            .last_tags
            .insert(2, (delete_tag, TagNativeIdentity::default()));
        let narrowed = auto_srv
            .dispatch_tool(
                "winglide_run_script",
                &json!({ "action": "run", "mode": "review", "script": "click_tag(2)" }),
            )
            .unwrap_err();
        assert!(
            narrowed.to_string().contains("Review mode fails closed"),
            "expected Review mode fail-closed error, got: {narrowed}"
        );
    }

    #[test]
    fn unbound_foreground_type_refuses_detected_password_tag() {
        let mut srv = dry_server(false, TrustMode::Auto);
        let pw_tag = SomTag {
            tag_id: 3,
            name: "Password".into(),
            control_type: "Edit".into(),
            target_rect: Rect::new(100, 100, 200, 32),
            target_center: crate::types::Point::new(200, 116),
            label_rect: Rect::new(100, 100, 22, 16),
        };
        let pw_ident = TagNativeIdentity {
            is_password: true,
            ..Default::default()
        };
        srv.last_tags.insert(3, (pw_tag, pw_ident));
        let err = srv
            .dispatch_tool("winglide_type", &json!({ "tag_id": 3, "text": "secret" }))
            .unwrap_err();
        assert!(
            matches!(err, WinglideError::UserTakeoverActive(ref m) if m.contains("password field")),
            "expected password refusal on unbound foreground tag, got: {err}"
        );
    }
}
