//! Full-screen click-through takeover warning HUD (`overlay`).
//!
//! When a background desktop action (`BackgroundWindow` / `delivery_mode="background"`) encounters
//! a custom-painted widget that cannot be driven via UIA and must briefly flash the window to the
//! foreground, this module renders an OS-level layered border + top-center pill banner on the
//! monitor the user is currently looking at:
//!
//! 1. **Warning countdown (`takeover_warn_ms`, default `900ms`)**: glowing amber perimeter border
//!    + top-center dark pill showing live countdown and target window name. Any human mouse move
//!    or keystroke detected by `InputArbiter` cancels the takeover immediately (`<30ms`), briefly
//!    flashes an emerald `"Yielded to human"` confirmation, and returns `UserTakeoverActive`.
//! 2. **Active flash (`~80-120ms`)**: switches the border to Autopilot cyan while the atomic
//!    foreground flash executes, then vanishes immediately upon RAII drop after restoring the
//!    user's original window and cursor.
//!
//! Zero interference invariants:
//! - `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//!   -> never steals focus, never blocks clicks, never appears in taskbar or UIA control trees.
//! - `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` -> visible to the human user's eyes
//!   yet 100% invisible to DXGI/GDI screenshots, SoM snapshots, and `ActionDiffGate` pixel diffs
//!   (unless explicitly opted in via CLI `--demo-visible-in-capture` for screen recording).

use crate::input::InputArbiter;
use crate::types::{Rect, WinglideError};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool as StdAtomicBool, Ordering as StdOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub type WinglideResult<T> = Result<T, WinglideError>;

/// CLI-only opt-in switch (`--demo-visible-in-capture`) allowing screen recorders to capture
/// WinGlide's Coach and Takeover HUD overlays.
/// Defaults to `false` (strict `WDA_EXCLUDEFROMCAPTURE` invisibility in production MCP sessions).
static DEMO_VISIBLE_IN_CAPTURE: StdAtomicBool = StdAtomicBool::new(false);

pub fn set_demo_visible_in_capture(visible: bool) {
    DEMO_VISIBLE_IN_CAPTURE.store(visible, StdOrdering::Release);
}

pub fn is_demo_visible_in_capture() -> bool {
    DEMO_VISIBLE_IN_CAPTURE.load(StdOrdering::Acquire)
}

/// Default full-screen warning countdown before an automatic foreground flash (ms).
pub const DEFAULT_TAKEOVER_WARN_MS: u64 = 900;
/// Hard upper bound for `takeover_warn_ms` so callers cannot stall MCP stdio.
pub const MAX_TAKEOVER_WARN_MS: u64 = 5_000;
/// Brief confirmation flash duration when the human cancels a pending takeover (ms).
const CANCELLED_FLASH_MS: u64 = 260;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudPhase {
    Warning { remaining_ms: u64 },
    Active,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl HudPhase {
    pub fn accent_color(self) -> RgbColor {
        match self {
            // Refined warm amber (#D97706)
            Self::Warning { .. } => RgbColor {
                r: 217,
                g: 119,
                b: 6,
            },
            // Luminous optical blue (#2563EB)
            Self::Active => RgbColor {
                r: 37,
                g: 99,
                b: 235,
            },
            // Crisp human-priority emerald (#16A34A)
            Self::Cancelled => RgbColor {
                r: 22,
                g: 163,
                b: 74,
            },
        }
    }

    pub fn banner_text(self, target_title: &str) -> String {
        match self {
            Self::Warning { remaining_ms } => {
                let label = sanitize_banner_title(target_title);
                let secs = (remaining_ms as f64 / 1000.0).max(0.1);
                format!(
                    "⚡ Foreground flash ({secs:.1}s) → {label} · Move mouse or press any key to cancel"
                )
            }
            Self::Active => {
                let label = sanitize_banner_title(target_title);
                format!("⚡ Executing action → {label} · Restoring your focus next")
            }
            Self::Cancelled => "✓ Takeover cancelled (Human priority)".to_string(),
        }
    }
}

/// Parses optional `takeover_warn_ms`: returns `DEFAULT_TAKEOVER_WARN_MS` when omitted/null,
/// rejects negative or non-integer values with `-32602`, and clamps unsigned values to
/// `0..=MAX_TAKEOVER_WARN_MS`.
pub fn parse_takeover_warn_ms(raw: Option<&serde_json::Value>) -> Result<u64, (i32, &'static str)> {
    match raw {
        None | Some(serde_json::Value::Null) => Ok(DEFAULT_TAKEOVER_WARN_MS),
        Some(v) => v
            .as_u64()
            .map(|ms| ms.min(MAX_TAKEOVER_WARN_MS))
            .ok_or((-32602, "Invalid params")),
    }
}

/// Sanitizes and bounds the target window title shown inside the top-center pill banner.
pub fn sanitize_banner_title(raw: &str) -> String {
    let collapsed: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return "Background Window".to_string();
    }
    const MAX_CHARS: usize = 36;
    if collapsed.chars().count() <= MAX_CHARS {
        collapsed
    } else {
        let prefix: String = collapsed.chars().take(MAX_CHARS - 1).collect();
        format!("{prefix}…")
    }
}

/// Geometry of the top-center translucent pill inside a monitor of size `(width, height)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PillLayout {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub radius: u32,
}

pub fn compute_pill_layout(screen_w: u32, screen_h: u32) -> PillLayout {
    let margin = 48u32.min(screen_w / 8);
    let max_w = screen_w.saturating_sub(margin.saturating_mul(2)).max(120);
    let width = max_w.min(860);
    let height = 58u32.min(screen_h.saturating_sub(24).max(32));
    let x = screen_w.saturating_sub(width) / 2;
    let y = 20u32.min(screen_h.saturating_sub(height));
    let radius = (height / 2).min(18);
    PillLayout {
        x,
        y,
        width,
        height,
        radius,
    }
}

/// Premultiplies `(r, g, b, a)` into Windows `AC_SRC_ALPHA` BGRA pixel order.
#[inline]
pub fn premul_bgra(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    let alpha = a as u32;
    let pb = ((b as u32 * alpha + 127) / 255) as u8;
    let pg = ((g as u32 * alpha + 127) / 255) as u8;
    let pr = ((r as u32 * alpha + 127) / 255) as u8;
    [pb, pg, pr, a]
}

/// Tests whether pixel `(px, py)` lies inside the rounded rectangle `(0..w, 0..h)` of corner
/// radius `r`, returning `(inside, on_border)` for a 2px accent rim.
pub fn rounded_rect_membership(px: u32, py: u32, w: u32, h: u32, r: u32) -> (bool, bool) {
    if px >= w || py >= h || w == 0 || h == 0 {
        return (false, false);
    }
    let rad = r.min(w / 2).min(h / 2) as i64;
    let x = px as i64;
    let y = py as i64;
    let wi = w as i64;
    let hi = h as i64;

    let dist_from_edge = |dx: i64, dy: i64| -> (bool, bool) {
        let dist_sq = dx * dx + dy * dy;
        let outer_sq = rad * rad;
        if dist_sq > outer_sq {
            return (false, false);
        }
        let inner_r = (rad - 2).max(0);
        let on_border = dist_sq >= inner_r * inner_r;
        (true, on_border)
    };

    if x < rad && y < rad {
        return dist_from_edge(rad - 1 - x, rad - 1 - y);
    }
    if x >= wi - rad && y < rad {
        return dist_from_edge(x - (wi - rad), rad - 1 - y);
    }
    if x < rad && y >= hi - rad {
        return dist_from_edge(rad - 1 - x, y - (hi - rad));
    }
    if x >= wi - rad && y >= hi - rad {
        return dist_from_edge(x - (wi - rad), y - (hi - rad));
    }
    let on_border = x < 2 || y < 2 || x >= wi - 2 || y >= hi - 2;
    (true, on_border)
}

/// Renders a luminous frosted pearl-white (or adaptive dark-graphite) top-center pill BGRA32
/// surface with subtle top-lit vertical glass sheen and crisp accent rim.
pub fn render_pill_backdrop(pill: PillLayout, phase: HudPhase) -> Vec<u8> {
    let w = pill.width as usize;
    let h = pill.height as usize;
    let mut buf = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
    if pill.width == 0 || pill.height == 0 {
        return buf;
    }
    let light = crate::glass_capsule::system_uses_light_theme();
    let accent = phase.accent_color();
    let pill_rim = if light {
        premul_bgra(accent.r, accent.g, accent.b, 165)
    } else {
        premul_bgra(accent.r, accent.g, accent.b, 210)
    };
    let max_y = pill.height.saturating_sub(1).max(1) as f32;
    for py in 0..pill.height {
        let t = (py as f32) / max_y;
        let fill = if light {
            let r = (255.0 - 11.0 * t).round() as u8;
            let g = (255.0 - 8.0 * t).round() as u8;
            let b = (255.0 - 4.0 * t).round() as u8;
            premul_bgra(r, g, b, 236)
        } else {
            let r = (40.0 - 12.0 * t).round() as u8;
            let g = (44.0 - 13.0 * t).round() as u8;
            let b = (52.0 - 14.0 * t).round() as u8;
            premul_bgra(r, g, b, 232)
        };
        for px in 0..pill.width {
            let (inside, on_border) =
                rounded_rect_membership(px, py, pill.width, pill.height, pill.radius);
            if inside {
                let off = ((py as usize) * w + (px as usize)) * 4;
                buf[off..off + 4].copy_from_slice(if on_border { &pill_rim } else { &fill });
            }
        }
    }
    buf
}

/// Renders the full-screen perimeter glow and top-center pill backdrop into a top-down
/// premultiplied BGRA32 buffer (`width * height * 4` bytes). Interior pixels remain `(0,0,0,0)`
/// so `UpdateLayeredWindow` makes them 100% transparent.
pub fn render_takeover_hud_backdrop(width: u32, height: u32, phase: HudPhase) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut buf = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
    if width == 0 || height == 0 {
        return buf;
    }

    let accent = phase.accent_color();
    const RIM_PX: u32 = 6;
    const GLOW_PX: u32 = 16;

    // 1. Perimeter rim + smooth inward alpha glow (only touch edge bands; skip center).
    let paint_border_pixel = |buf: &mut [u8], x: u32, y: u32| {
        let d_edge = x
            .min(y)
            .min(width - 1 - x)
            .min(height - 1 - y);
        if d_edge >= GLOW_PX {
            return;
        }
        let alpha = if d_edge < RIM_PX {
            238u8
        } else {
            let step = d_edge - RIM_PX;
            let span = (GLOW_PX - RIM_PX).max(1);
            let frac = (span - step) as f64 / (span as f64);
            (frac * frac * 135.0).round() as u8
        };
        if alpha == 0 {
            return;
        }
        let off = ((y as usize) * w + (x as usize)) * 4;
        buf[off..off + 4].copy_from_slice(&premul_bgra(accent.r, accent.g, accent.b, alpha));
    };

    let top_band = GLOW_PX.min(height);
    let bot_start = height.saturating_sub(GLOW_PX).max(top_band);
    for y in 0..top_band {
        for x in 0..width {
            paint_border_pixel(&mut buf, x, y);
        }
    }
    for y in bot_start..height {
        for x in 0..width {
            paint_border_pixel(&mut buf, x, y);
        }
    }
    let side_band = GLOW_PX.min(width);
    let right_start = width.saturating_sub(GLOW_PX).max(side_band);
    for y in top_band..bot_start {
        for x in 0..side_band {
            paint_border_pixel(&mut buf, x, y);
        }
        for x in right_start..width {
            paint_border_pixel(&mut buf, x, y);
        }
    }

    // 2. Top-center luminous pearl-white (or adaptive frosted-graphite) glass pill with subtle rim.
    let pill = compute_pill_layout(width, height);
    let pill_buf = render_pill_backdrop(pill, phase);
    let pw = pill.width as usize;
    for py in 0..pill.height {
        let sy = pill.y + py;
        if sy >= height {
            break;
        }
        for px in 0..pill.width {
            let sx = pill.x + px;
            if sx >= width {
                break;
            }
            let so = ((py as usize) * pw + (px as usize)) * 4;
            if pill_buf[so + 3] > 0 {
                let off = ((sy as usize) * w + (sx as usize)) * 4;
                buf[off..off + 4].copy_from_slice(&pill_buf[so..so + 4]);
            }
        }
    }

    buf
}

/// RAII guard holding the live takeover overlay window during the brief foreground flash.
/// Dropping the guard immediately destroys the overlay window cleanly.
pub struct TakeoverHudGuard {
    #[cfg(windows)]
    inner: Option<win::HudSession>,
    pub warn_ms_used: u64,
}

impl TakeoverHudGuard {
    /// Inactive no-op guard (used in dry-run, `takeover_warn_ms == 0`, or when the target
    /// window is already the user's foreground window).
    pub fn noop() -> Self {
        Self {
            #[cfg(windows)]
            inner: None,
            warn_ms_used: 0,
        }
    }

    /// Runs the takeover warning countdown on the monitor hosting `prev_fg_hwnd` while monitoring
    /// `arbiter` every 30ms.
    ///
    /// - If the human moves the mouse or presses a key during the countdown, flashes the green
    ///   cancellation pill (`CANCELLED_FLASH_MS`), destroys the HUD, and returns
    ///   `Err(WinglideError::UserTakeoverActive(...))`.
    /// - If the countdown finishes undisturbed, switches the HUD to `HudPhase::Active` (Autopilot
    ///   cyan) and returns the RAII guard to hold across the foreground flash.
    pub fn arm_with_countdown(
        arbiter: &InputArbiter,
        target_title: &str,
        prev_fg_hwnd: u64,
        warn_ms: u64,
        dry_run: bool,
    ) -> WinglideResult<Self> {
        let base_gen = arbiter.current_generation();
        Self::arm_with_countdown_since_gen(
            arbiter,
            target_title,
            prev_fg_hwnd,
            warn_ms,
            dry_run,
            base_gen,
        )
    }

    /// Variant of [`Self::arm_with_countdown`] that anchors preemption detection to a `base_gen`
    /// captured earlier by the caller (e.g., right after `wait_for_brief_human_pause`), so human
    /// input arriving during pre-countdown window queries (`describe_window`) cancels immediately
    /// before any overlay is shown. Also verifies `arbiter.guard_or_abort` clears before switching
    /// the HUD to `HudPhase::Active` (Autopilot cyan).
    pub fn arm_with_countdown_since_gen(
        arbiter: &InputArbiter,
        target_title: &str,
        prev_fg_hwnd: u64,
        warn_ms: u64,
        dry_run: bool,
        base_gen: u64,
    ) -> WinglideResult<Self> {
        let clamped_warn = warn_ms.min(MAX_TAKEOVER_WARN_MS);
        if dry_run || clamped_warn == 0 {
            return Ok(Self::noop());
        }
        if arbiter.current_generation() != base_gen {
            return Err(WinglideError::UserTakeoverActive(
                "foreground takeover cancelled by human before takeover warning countdown started"
                    .into(),
            ));
        }

        #[cfg(not(windows))]
        {
            let _ = (prev_fg_hwnd, target_title);
            return Err(WinglideError::PlatformError(
                "takeover warning HUD requires Windows; aborting foreground flash".into(),
            ));
        }

        #[cfg(windows)]
        let session = win::HudSession::spawn(prev_fg_hwnd, target_title, clamped_warn).ok_or_else(
            || {
                WinglideError::PlatformError(
                    "failed to create visible takeover warning HUD; aborting foreground flash"
                        .into(),
                )
            },
        )?;

        // Anchor countdown strictly AFTER the live HUD window has painted and shown its initial
        // warning frame so the user always receives the full `clamped_warn` reaction window.
        let started = Instant::now();
        let deadline = started + Duration::from_millis(clamped_warn);

        let mut last_bucket = u64::MAX;
        loop {
            if arbiter.current_generation() != base_gen {
                #[cfg(windows)]
                {
                    if session.update(HudPhase::Cancelled) {
                        std::thread::sleep(Duration::from_millis(CANCELLED_FLASH_MS));
                    }
                }
                return Err(WinglideError::UserTakeoverActive(
                    "foreground takeover cancelled by human during takeover warning countdown".into(),
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let rem_ms = deadline.saturating_duration_since(now).as_millis() as u64;
            let bucket = (rem_ms + 99) / 100;
            if bucket != last_bucket {
                last_bucket = bucket;
                #[cfg(windows)]
                if !session.update(HudPhase::Warning {
                    remaining_ms: rem_ms,
                }) {
                    return Err(WinglideError::PlatformError(
                        "takeover warning HUD exited prematurely during countdown; aborting foreground flash"
                            .into(),
                    ));
                }
            }
            let sleep_ms = 30u64.min(rem_ms.max(1));
            std::thread::sleep(Duration::from_millis(sleep_ms));
        }

        // Verify the arbiter cooldown actually cleared (tolerating up to 150ms of SystemTime vs
        // Instant rounding skew without new human input) BEFORE switching the HUD to cyan Active.
        let skew_deadline = Instant::now() + Duration::from_millis(150);
        loop {
            if arbiter.current_generation() != base_gen {
                #[cfg(windows)]
                {
                    if session.update(HudPhase::Cancelled) {
                        std::thread::sleep(Duration::from_millis(CANCELLED_FLASH_MS));
                    }
                }
                return Err(WinglideError::UserTakeoverActive(
                    "foreground takeover cancelled by human during takeover warning countdown".into(),
                ));
            }
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            match arbiter.guard_or_abort(now_ms) {
                Ok(()) => break,
                Err(err) => {
                    if Instant::now() >= skew_deadline {
                        #[cfg(windows)]
                        {
                            if session.update(HudPhase::Cancelled) {
                                std::thread::sleep(Duration::from_millis(CANCELLED_FLASH_MS));
                            }
                        }
                        return Err(err);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        #[cfg(windows)]
        if !session.update(HudPhase::Active) {
            return Err(WinglideError::PlatformError(
                "takeover warning HUD exited prematurely before active phase; aborting foreground flash"
                    .into(),
            ));
        }

        let _ = (prev_fg_hwnd, target_title);
        Ok(Self {
            #[cfg(windows)]
            inner: Some(session),
            warn_ms_used: started.elapsed().as_millis() as u64,
        })
    }
}

#[cfg(windows)]
impl Drop for TakeoverHudGuard {
    fn drop(&mut self) {
        if let Some(session) = self.inner.take() {
            session.close();
        }
    }
}

/// Computes the active monitor bounds hosting `anchor_hwnd` (or primary monitor fallback).
#[cfg(windows)]
fn resolve_monitor_rect_for_hwnd(anchor_hwnd: u64) -> Rect {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    unsafe {
        let _dpi_guard = crate::capture_uia::ThreadPmv2DpiGuard::enter();
        let hmon = MonitorFromWindow(
            HWND(anchor_hwnd as *mut core::ffi::c_void),
            MONITOR_DEFAULTTOPRIMARY,
        );
        if !hmon.is_invalid() {
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let rc = mi.rcMonitor;
                let w = (rc.right - rc.left).max(0) as u32;
                let h = (rc.bottom - rc.top).max(0) as u32;
                if w >= 320 && h >= 200 {
                    return Rect::new(rc.left, rc.top, w, h);
                }
            }
        }
        let cx = GetSystemMetrics(SM_CXSCREEN).max(640) as u32;
        let cy = GetSystemMetrics(SM_CYSCREEN).max(480) as u32;
        Rect::new(0, 0, cx, cy)
    }
}

#[cfg(windows)]
mod win {
    use super::{
        compute_pill_layout, premul_bgra, render_takeover_hud_backdrop, resolve_monitor_rect_for_hwnd,
        rounded_rect_membership, HudPhase, PillLayout,
    };
    use crate::capture_uia::{ThreadPmv2DpiGuard};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::{mpsc, OnceLock};
    use std::thread::JoinHandle;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
        GetDC, ReleaseDC, SelectObject, SetBkColor, SetBkMode, SetTextColor, AC_SRC_ALPHA,
        AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
        DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_SEMIBOLD, HDC,
        HGDIOBJ, OPAQUE, OUT_DEFAULT_PRECIS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
        RegisterClassW, ShowWindow, TranslateMessage, UpdateLayeredWindow, MSG, PM_REMOVE,
        SW_SHOWNOACTIVATE, ULW_ALPHA, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;

    #[link(name = "user32")]
    extern "system" {
        fn SetWindowDisplayAffinity(hwnd: isize, dwaffinity: u32) -> i32;
    }

    enum HudCmd {
        Update(HudPhase),
        Close,
    }

    pub(super) struct HudSession {
        tx: mpsc::Sender<HudCmd>,
        handle: Option<JoinHandle<()>>,
    }

    impl HudSession {
        pub(super) fn spawn(
            prev_fg_hwnd: u64,
            target_title: &str,
            initial_warn_ms: u64,
        ) -> Option<Self> {
            Self::spawn_with_phase(
                prev_fg_hwnd,
                target_title,
                HudPhase::Warning {
                    remaining_ms: initial_warn_ms,
                },
            )
        }

        pub(super) fn spawn_with_phase(
            prev_fg_hwnd: u64,
            target_title: &str,
            initial_phase: HudPhase,
        ) -> Option<Self> {
            let (tx, rx) = mpsc::channel::<HudCmd>();
            let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);
            let title = target_title.to_string();
            let handle = std::thread::Builder::new()
                .name("winglide-takeover-hud".into())
                .spawn(move || {
                    run_hud_thread(prev_fg_hwnd, &title, initial_phase, rx, ready_tx);
                })
                .ok()?;
            match ready_rx.recv_timeout(std::time::Duration::from_millis(1_500)) {
                Ok(true) => Some(Self {
                    tx,
                    handle: Some(handle),
                }),
                _ => {
                    let _ = tx.send(HudCmd::Close);
                    let _ = handle.join();
                    None
                }
            }
        }

        pub(super) fn update(&self, phase: HudPhase) -> bool {
            self.tx.send(HudCmd::Update(phase)).is_ok()
        }

        pub(super) fn close(self) {
            drop(self);
        }
    }

    impl Drop for HudSession {
        fn drop(&mut self) {
            let _ = self.tx.send(HudCmd::Close);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    fn ensure_hud_class_registered() -> PCWSTR {
        static CLASS_NAME: OnceLock<Vec<u16>> = OnceLock::new();
        let wide = CLASS_NAME.get_or_init(|| {
            let w = to_wide("WinGlideTakeoverHud");
            unsafe {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(hud_wnd_proc),
                    lpszClassName: PCWSTR(w.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
            }
            w
        });
        PCWSTR(wide.as_ptr())
    }

    /// Draws crisp anti-aliased banner text onto an opaque `#0F172A` scratch DIB of pill size,
    /// then composites interior pixels cleanly into `surface` with premultiplied alpha so GDI
    /// text rendering never zeroes out the layered alpha channel.
    unsafe fn composite_pill_text(
        hdc_screen: HDC,
        surface: &mut [u8],
        surf_w: u32,
        surf_h: u32,
        pill: PillLayout,
        text: &str,
    ) {
        if pill.width < 40 || pill.height < 20 {
            return;
        }
        let hdc_txt = CreateCompatibleDC(hdc_screen);
        if hdc_txt.is_invalid() {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: pill.width as i32,
                biHeight: -(pill.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(hdc_txt, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(hdc_txt);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(hdc_txt);
            return;
        }
        let old_bmp = SelectObject(hdc_txt, hbmp);

        let light = crate::glass_capsule::system_uses_light_theme();
        let (bg_r, bg_g, bg_b) = if light { (250u8, 251u8, 253u8) } else { (34u8, 38u8, 46u8) };
        let px_slice = std::slice::from_raw_parts_mut(
            bits as *mut u8,
            (pill.width as usize) * (pill.height as usize) * 4,
        );
        for px in px_slice.chunks_exact_mut(4) {
            px[0] = bg_b;
            px[1] = bg_g;
            px[2] = bg_r;
            px[3] = 255;
        }

        let font_name = to_wide("Segoe UI");
        let hfont = CreateFontW(
            -19,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(font_name.as_ptr()),
        );
        let old_font = if !hfont.is_invalid() {
            SelectObject(hdc_txt, hfont)
        } else {
            HGDIOBJ::default()
        };

        // COLORREF is 0x00BBGGRR: crisp deep charcoal ink (#111827) on pearl white glass,
        // or snow ink (#F8FAFC) on adaptive frosted graphite.
        let (fg_r, fg_g, fg_b) = if light { (17u8, 24u8, 39u8) } else { (248u8, 250u8, 252u8) };
        let fg_ref = COLORREF((fg_r as u32) | ((fg_g as u32) << 8) | ((fg_b as u32) << 16));
        let bg_ref = COLORREF((bg_r as u32) | ((bg_g as u32) << 8) | ((bg_b as u32) << 16));
        let _ = SetTextColor(hdc_txt, fg_ref);
        let _ = SetBkColor(hdc_txt, bg_ref);
        let _ = SetBkMode(hdc_txt, OPAQUE);

        let mut draw_rc = RECT {
            left: 16,
            top: 2,
            right: (pill.width as i32).saturating_sub(16),
            bottom: (pill.height as i32).saturating_sub(2),
        };
        let mut text_w = to_wide(text);
        if text_w.last() == Some(&0) {
            text_w.pop();
        }
        let _ = DrawTextW(
            hdc_txt,
            &mut text_w,
            &mut draw_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        let _ = windows::Win32::Graphics::Gdi::GdiFlush();

        // Porter-Duff source-over composite glyph strokes & anti-aliased fringes directly onto the
        // existing premultiplied backdrop in `surface` without overwriting untouched background pixels.
        let cov = |p: u8, bg: u8, fg: u8| -> f32 {
            let denom = (fg as f32 - bg as f32).abs();
            if denom < 1.0 {
                0.0
            } else {
                ((p as f32 - bg as f32).abs() / denom).clamp(0.0, 1.0)
            }
        };
        let sw = surf_w as usize;
        for py in 0..pill.height {
            let sy = pill.y + py;
            if sy >= surf_h {
                break;
            }
            for px in 0..pill.width {
                let sx = pill.x + px;
                if sx >= surf_w {
                    break;
                }
                let (inside, on_border) =
                    rounded_rect_membership(px, py, pill.width, pill.height, pill.radius);
                if inside && !on_border {
                    let src_off = ((py as usize) * (pill.width as usize) + (px as usize)) * 4;
                    let b = px_slice[src_off];
                    let g = px_slice[src_off + 1];
                    let r = px_slice[src_off + 2];
                    if r == bg_r && g == bg_g && b == bg_b {
                        continue;
                    }
                    let t = cov(r, bg_r, fg_r)
                        .max(cov(g, bg_g, fg_g))
                        .max(cov(b, bg_b, fg_b));
                    if t <= 0.0 {
                        continue;
                    }
                    let inv_t = 1.0 - t;
                    let dst_off = ((sy as usize) * sw + (sx as usize)) * 4;
                    surface[dst_off] = (fg_b as f32 * t + surface[dst_off] as f32 * inv_t)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    surface[dst_off + 1] = (fg_g as f32 * t + surface[dst_off + 1] as f32 * inv_t)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    surface[dst_off + 2] = (fg_r as f32 * t + surface[dst_off + 2] as f32 * inv_t)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    surface[dst_off + 3] = (255.0 * t + surface[dst_off + 3] as f32 * inv_t)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }

        if !old_font.is_invalid() {
            SelectObject(hdc_txt, old_font);
        }
        if !hfont.is_invalid() {
            let _ = DeleteObject(hfont);
        }
        SelectObject(hdc_txt, old_bmp);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(hdc_txt);
    }

    /// Composite a compact colored badge label (for `OverlayShape::Callout` and shape `label`s)
    /// using `auto_contrast_text_color(bg_rgb)` so text stays razor-sharp on any color.
    pub(super) unsafe fn composite_label_badge_pub(
        hdc_screen: HDC,
        surface: &mut [u8],
        surf_w: u32,
        surf_h: u32,
        anchor_x: i32,
        anchor_y: i32,
        text: &str,
        bg_rgb: super::RgbColor,
    ) {
        let clean = super::sanitize_banner_title(text);
        if clean.is_empty() || surf_w < 80 || surf_h < 40 {
            return;
        }
        let char_est = clean.chars().map(|c| if c.is_ascii() { 9u32 } else { 16u32 }).sum::<u32>();
        let badge_w = (char_est + 22).clamp(64, (surf_w / 3).max(80));
        let badge_h = 26u32;
        let bx = anchor_x.clamp(4, surf_w.saturating_sub(badge_w + 4) as i32) as u32;
        let by = anchor_y.clamp(4, surf_h.saturating_sub(badge_h + 4) as i32) as u32;

        let hdc_txt = CreateCompatibleDC(hdc_screen);
        if hdc_txt.is_invalid() {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: badge_w as i32,
                biHeight: -(badge_h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(hdc_txt, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(hdc_txt);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(hdc_txt);
            return;
        }
        let old_bmp = SelectObject(hdc_txt, hbmp);
        let px_slice = std::slice::from_raw_parts_mut(
            bits as *mut u8,
            (badge_w as usize) * (badge_h as usize) * 4,
        );
        for px in px_slice.as_chunks_mut::<4>().0 {
            px[0] = bg_rgb.b;
            px[1] = bg_rgb.g;
            px[2] = bg_rgb.r;
            px[3] = 255;
        }

        let font_name = to_wide("Microsoft YaHei UI");
        let hfont = CreateFontW(
            -15,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(font_name.as_ptr()),
        );
        let old_font = if !hfont.is_invalid() {
            SelectObject(hdc_txt, hfont)
        } else {
            HGDIOBJ::default()
        };

        let fg = super::auto_contrast_text_color(bg_rgb);
        let fg_ref = COLORREF((fg.r as u32) | ((fg.g as u32) << 8) | ((fg.b as u32) << 16));
        let bg_ref =
            COLORREF((bg_rgb.r as u32) | ((bg_rgb.g as u32) << 8) | ((bg_rgb.b as u32) << 16));
        let _ = SetTextColor(hdc_txt, fg_ref);
        let _ = SetBkColor(hdc_txt, bg_ref);
        let _ = SetBkMode(hdc_txt, OPAQUE);

        let mut draw_rc = RECT {
            left: 8,
            top: 1,
            right: (badge_w as i32).saturating_sub(8),
            bottom: (badge_h as i32).saturating_sub(1),
        };
        let mut text_w = to_wide(&clean);
        if text_w.last() == Some(&0) {
            text_w.pop();
        }
        let _ = DrawTextW(
            hdc_txt,
            &mut text_w,
            &mut draw_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let _ = windows::Win32::Graphics::Gdi::GdiFlush();

        let sw = surf_w as usize;
        for py in 0..badge_h {
            let sy = by + py;
            if sy >= surf_h {
                break;
            }
            for px in 0..badge_w {
                let sx = bx + px;
                if sx >= surf_w {
                    break;
                }
                let (inside, _) = rounded_rect_membership(px, py, badge_w, badge_h, 6);
                if inside {
                    let src_off = ((py as usize) * (badge_w as usize) + (px as usize)) * 4;
                    let b = px_slice[src_off];
                    let g = px_slice[src_off + 1];
                    let r = px_slice[src_off + 2];
                    let is_glyph = (r as i32 - bg_rgb.r as i32).abs()
                        + (g as i32 - bg_rgb.g as i32).abs()
                        + (b as i32 - bg_rgb.b as i32).abs()
                        > 12;
                    let alpha = if is_glyph { 252 } else { 232 };
                    let dst_off = ((sy as usize) * sw + (sx as usize)) * 4;
                    surface[dst_off..dst_off + 4].copy_from_slice(&premul_bgra(r, g, b, alpha));
                }
            }
        }

        if !old_font.is_invalid() {
            SelectObject(hdc_txt, old_font);
        }
        if !hfont.is_invalid() {
            let _ = DeleteObject(hfont);
        }
        SelectObject(hdc_txt, old_bmp);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(hdc_txt);
    }

    pub(super) unsafe fn composite_pill_text_pub(
        hdc_screen: HDC,
        surface: &mut [u8],
        surf_w: u32,
        surf_h: u32,
        pill: PillLayout,
        text: &str,
    ) {
        composite_pill_text(hdc_screen, surface, surf_w, surf_h, pill, text);
    }

    unsafe fn push_layered_frame(
        hwnd: HWND,
        mon: crate::types::Rect,
        phase: HudPhase,
        target_title: &str,
    ) {
        let hdc_screen = GetDC(None);
        if hdc_screen.is_invalid() {
            return;
        }
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        if hdc_mem.is_invalid() {
            ReleaseDC(None, hdc_screen);
            return;
        }
        let local_pill = compute_pill_layout(mon.width, mon.height);
        let (surf_x, surf_y, surf_w, surf_h, mut surface) = (
            mon.x,
            mon.y,
            mon.width,
            mon.height,
            render_takeover_hud_backdrop(mon.width, mon.height, phase),
        );
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: surf_w as i32,
                biHeight: -(surf_h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(hdc_mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            return;
        }
        let old_bmp: HGDIOBJ = SelectObject(hdc_mem, hbmp);

        let text = phase.banner_text(target_title);
        composite_pill_text(hdc_screen, &mut surface, surf_w, surf_h, local_pill, &text);

        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, surface.len());
        dst.copy_from_slice(&surface);

        let pt_dst = POINT {
            x: surf_x,
            y: surf_y,
        };
        let sz = SIZE {
            cx: surf_w as i32,
            cy: surf_h as i32,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            hdc_screen,
            Some(&pt_dst),
            Some(&sz),
            hdc_mem,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        SelectObject(hdc_mem, old_bmp);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);
    }

    fn run_hud_thread(
        prev_fg_hwnd: u64,
        target_title: &str,
        initial_phase: HudPhase,
        rx: mpsc::Receiver<HudCmd>,
        ready_tx: mpsc::SyncSender<bool>,
    ) {
        unsafe {
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let mon = resolve_monitor_rect_for_hwnd(prev_fg_hwnd);
            let (win_x, win_y, win_w, win_h) = (mon.x, mon.y, mon.width as i32, mon.height as i32);
            let class_name = ensure_hud_class_registered();
            let ex_style = WS_EX_TOPMOST
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let Ok(hwnd) = CreateWindowExW(
                ex_style,
                class_name,
                PCWSTR::null(),
                WS_POPUP,
                win_x,
                win_y,
                win_w,
                win_h,
                None,
                None,
                None,
                None,
            ) else {
                let _ = ready_tx.send(false);
                return;
            };
            if hwnd.0.is_null() {
                let _ = ready_tx.send(false);
                return;
            }
            // Fail closed: visible to the human user's eyes, invisible to DXGI/GDI screen capture
            // & diff checks unless CLI explicitly enabled `--demo-visible-in-capture`.
            if !super::is_demo_visible_in_capture()
                && SetWindowDisplayAffinity(hwnd.0 as isize, WDA_EXCLUDEFROMCAPTURE) == 0
            {
                let _ = DestroyWindow(hwnd);
                let _ = ready_tx.send(false);
                return;
            }

            push_layered_frame(hwnd, mon, initial_phase, target_title);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = ready_tx.send(true);

            let mut last_phase = initial_phase;
            loop {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let mut latest_update: Option<HudPhase> = None;
                let mut should_close = false;
                match rx.recv_timeout(std::time::Duration::from_millis(20)) {
                    Ok(HudCmd::Update(p)) => latest_update = Some(p),
                    Ok(HudCmd::Close) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        should_close = true;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                // Drain burst updates so we always render only the freshest countdown frame.
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        HudCmd::Update(p) => latest_update = Some(p),
                        HudCmd::Close => should_close = true,
                    }
                }
                if should_close {
                    break;
                }
                if let Some(p) = latest_update {
                    if p != last_phase {
                        push_layered_frame(hwnd, mon, p, target_title);
                        last_phase = p;
                    }
                }
            }
            let _ = SetWindowDisplayAffinity(hwnd.0 as isize, 0);
            let _ = DestroyWindow(hwnd);
        }
    }
}

// ===========================================================================
// Coach & Radar Overlay (`winglide_overlay`) + Fail-Closed High-Risk Confirmation
// + Occupied Label Collision Avoidance
// ===========================================================================

/// Geometric collision-avoidance placer (`occupied` list) so Coach labels never overlap each
/// other or clip outside the monitor viewport `(surf_w, surf_h)`.
pub fn resolve_non_overlapping_labels(
    anchors: &[(i32, i32, String, RgbColor)],
    surf_w: u32,
    surf_h: u32,
) -> Vec<(i32, i32, String, RgbColor)> {
    let badge_h = 26i32;
    let margin = 8i32;
    let max_badge_w = (surf_w / 3).max(80) as i32;
    let mut occupied: Vec<Rect> = Vec::with_capacity(anchors.len());
    let mut placed: Vec<(i32, i32, String, RgbColor)> = Vec::with_capacity(anchors.len());

    for (ax, ay, lbl, bg_rgb) in anchors {
        let char_est: i32 = lbl
            .chars()
            .map(|c| if c.is_ascii() { 9 } else { 15 })
            .sum();
        let bw = (char_est + 22).clamp(64, max_badge_w);
        let max_x = (surf_w as i32 - bw - margin).max(margin);
        let max_y = (surf_h as i32 - badge_h - margin).max(margin);

        let candidates = [
            (*ax, *ay),
            (*ax, *ay + badge_h + 12),
            (*ax + bw / 2 + 12, *ay),
            (*ax - bw - 12, *ay),
            (*ax, *ay - badge_h - 10),
            (*ax, *ay + (badge_h + 10) * 2),
            (*ax, *ay + (badge_h + 10) * 3),
        ];

        let mut chosen = Rect::new(
            (*ax).clamp(margin, max_x),
            (*ay).clamp(margin, max_y),
            bw as u32,
            badge_h as u32,
        );
        let mut found_clear = false;
        for (cx, cy) in candidates {
            let cand = Rect::new(
                cx.clamp(margin, max_x),
                cy.clamp(margin, max_y),
                bw as u32,
                badge_h as u32,
            );
            if !occupied.iter().any(|o| o.intersects(&cand)) {
                chosen = cand;
                found_clear = true;
                break;
            }
        }
        if !found_clear {
            // Bidirectional vertical sweep (upward and downward) without collapsing distinct
            // steps onto clamped top/bottom viewport edges.
            let stride = badge_h + 6;
            for step in 1..=16 {
                for dy in [-step * stride, step * stride] {
                    let ny = chosen.y + dy;
                    if ny < margin || ny > max_y {
                        continue;
                    }
                    let cand = Rect::new(chosen.x, ny, bw as u32, badge_h as u32);
                    if !occupied.iter().any(|o| o.intersects(&cand)) {
                        chosen = cand;
                        found_clear = true;
                        break;
                    }
                }
                if found_clear {
                    break;
                }
            }
        }
        if !found_clear {
            // Full-viewport row/column grid fallback when all local vertical slots are occupied.
            let step_x = (bw + 8).max(40);
            let step_y = badge_h + 6;
            'grid: for gy in (margin..=max_y).step_by(step_y as usize) {
                for gx in (margin..=max_x).step_by(step_x as usize) {
                    let cand = Rect::new(gx, gy, bw as u32, badge_h as u32);
                    if !occupied.iter().any(|o| o.intersects(&cand)) {
                        chosen = cand;
                        break 'grid;
                    }
                }
            }
        }
        occupied.push(chosen);
        placed.push((chosen.x, chosen.y, lbl.clone(), *bg_rgb));
    }
    placed
}

/// Default fail-closed high-risk action confirmation timeout (ms).
pub const DEFAULT_HIGH_RISK_CONFIRM_MS: u64 = 3_000;
/// Hard ceiling for high-risk confirmation timeout (ms).
pub const MAX_HIGH_RISK_CONFIRM_MS: u64 = 10_000;
/// Maximum TTL for persistent coach overlays before auto-clear (ms).
pub const MAX_OVERLAY_TTL_MS: u64 = 120_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OverlayShape {
    Circle {
        cx: f32,
        cy: f32,
        radius: f32,
        #[serde(default = "default_overlay_color")]
        color: String,
        #[serde(default = "default_stroke_width")]
        stroke_width: f32,
        #[serde(default)]
        label: Option<String>,
    },
    #[serde(alias = "rect")]
    RectBox {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        #[serde(default = "default_overlay_color")]
        color: String,
        #[serde(default = "default_stroke_width")]
        stroke_width: f32,
        #[serde(default)]
        label: Option<String>,
    },
    Arrow {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        #[serde(default = "default_overlay_color")]
        color: String,
        #[serde(default = "default_stroke_width")]
        stroke_width: f32,
        #[serde(default)]
        label: Option<String>,
    },
    Callout {
        x: f32,
        y: f32,
        text: String,
        #[serde(default = "default_overlay_color")]
        color: String,
    },
}

fn default_overlay_color() -> String {
    "#EF4444".to_string()
}

fn default_stroke_width() -> f32 {
    3.5
}

pub fn parse_hex_color(hex: &str) -> RgbColor {
    let s = hex.trim().trim_start_matches('#');
    if s.len() == 6 && s.is_ascii() {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        ) {
            return RgbColor { r, g, b };
        }
    }
    match s.to_ascii_lowercase().as_str() {
        "cyan" | "blue" => RgbColor { r: 56, g: 189, b: 248 },
        "green" | "emerald" => RgbColor { r: 34, g: 197, b: 94 },
        "amber" | "yellow" | "orange" => RgbColor { r: 245, g: 158, b: 11 },
        _ => RgbColor { r: 239, g: 68, b: 68 },
    }
}

/// Relative luminance contrast selector (`0.299 R + 0.587 G + 0.114 B`): returns black text on
/// bright fills and white text on dark fills.
pub fn auto_contrast_text_color(bg: RgbColor) -> RgbColor {
    let lum = 0.299 * (bg.r as f32) + 0.587 * (bg.g as f32) + 0.114 * (bg.b as f32);
    if lum >= 150.0 {
        RgbColor { r: 15, g: 23, b: 42 }
    } else {
        RgbColor { r: 248, g: 250, b: 252 }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OverlayDrawResult {
    pub bgra: Vec<u8>,
    pub shape_bbox: Option<Rect>,
    pub dismiss_anchor: Option<(i32, i32)>,
    /// Monitor-local `(x, y, text, badge_bg_rgb)` anchors rendered onto the layered surface.
    pub label_anchors: Vec<(i32, i32, String, RgbColor)>,
}

/// Pure-Rust `tiny-skia` anti-aliased coach/radar renderer (zero COM/Direct2D dependencies).
/// Returns premultiplied BGRA pixels + shape bbox + label/dismiss anchors.
pub fn render_coach_overlay_bgra(
    mon_x: i32,
    mon_y: i32,
    width: u32,
    height: u32,
    shapes: &[OverlayShape],
) -> OverlayDrawResult {
    use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

    let Some(mut pixmap) = Pixmap::new(width.max(1), height.max(1)) else {
        return OverlayDrawResult::default();
    };
    let mut min_x = width as f32;
    let mut min_y = height as f32;
    let mut max_x = 0.0_f32;
    let mut max_y = 0.0_f32;
    let mut label_anchors: Vec<(i32, i32, String, RgbColor)> = Vec::new();
    let mut expand_bbox = |x0: f32, y0: f32, x1: f32, y1: f32| {
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    };

    for shape in shapes {
        match shape {
            OverlayShape::Circle {
                cx,
                cy,
                radius,
                color,
                stroke_width,
                label,
            } => {
                let c = parse_hex_color(color);
                let lx = *cx - mon_x as f32;
                let ly = *cy - mon_y as f32;
                let r = radius.clamp(6.0, 800.0);
                let sw = stroke_width.clamp(1.5, 16.0);
                if let Some(path) = PathBuilder::from_circle(lx, ly, r) {
                    let mut halo = Paint {
                        anti_alias: true,
                        ..Default::default()
                    };
                    halo.set_color(Color::from_rgba8(c.r, c.g, c.b, 64));
                    let halo_stroke = Stroke {
                        width: sw + 5.0,
                        ..Default::default()
                    };
                    pixmap.stroke_path(&path, &halo, &halo_stroke, Transform::identity(), None);

                    let mut paint = Paint {
                        anti_alias: true,
                        ..Default::default()
                    };
                    paint.set_color(Color::from_rgba8(c.r, c.g, c.b, 245));
                    let stroke = Stroke {
                        width: sw,
                        ..Default::default()
                    };
                    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                    let pad = r + sw + 8.0;
                    expand_bbox(lx - pad, ly - pad, lx + pad, ly + pad);
                    if let Some(lbl) = label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        label_anchors.push(((lx - r) as i32, (ly - r - 30.0) as i32, lbl.to_string(), c));
                    }
                }
            }
            OverlayShape::RectBox {
                x,
                y,
                width: rw,
                height: rh,
                color,
                stroke_width,
                label,
            } => {
                let c = parse_hex_color(color);
                let lx = *x - mon_x as f32;
                let ly = *y - mon_y as f32;
                let w = rw.clamp(4.0, width as f32);
                let h = rh.clamp(4.0, height as f32);
                let sw = stroke_width.clamp(1.5, 14.0);
                if let Some(r) = tiny_skia::Rect::from_xywh(lx, ly, w, h) {
                    let path = PathBuilder::from_rect(r);
                    let mut fill = Paint {
                        anti_alias: true,
                        ..Default::default()
                    };
                    fill.set_color(Color::from_rgba8(c.r, c.g, c.b, 38));
                    pixmap.fill_path(
                        &path,
                        &fill,
                        tiny_skia::FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                    let mut paint = Paint {
                        anti_alias: true,
                        ..Default::default()
                    };
                    paint.set_color(Color::from_rgba8(c.r, c.g, c.b, 245));
                    let stroke = Stroke {
                        width: sw,
                        line_join: LineJoin::Round,
                        ..Default::default()
                    };
                    pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                    let pad = sw + 6.0;
                    expand_bbox(lx - pad, ly - pad, lx + w + pad, ly + h + pad);
                    if let Some(lbl) = label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        label_anchors.push((lx as i32, (ly - 30.0) as i32, lbl.to_string(), c));
                    }
                }
            }
            OverlayShape::Arrow {
                x1,
                y1,
                x2,
                y2,
                color,
                stroke_width,
                label,
            } => {
                let c = parse_hex_color(color);
                let ax = *x1 - mon_x as f32;
                let ay = *y1 - mon_y as f32;
                let bx = *x2 - mon_x as f32;
                let by = *y2 - mon_y as f32;
                let dx = bx - ax;
                let dy = by - ay;
                let len = (dx * dx + dy * dy).sqrt();
                if len >= 4.0 {
                    // Self-avoiding quadratic Bezier arc bowing 20% toward viewport center so
                    // corner targets stay elegantly framed inside the monitor work area.
                    let mx = (ax + bx) * 0.5;
                    let my = (ay + by) * 0.5;
                    let vcx = width as f32 * 0.5;
                    let vcy = height as f32 * 0.5;
                    let n1x = -dy / len;
                    let n1y = dx / len;
                    let dot_center = (vcx - mx) * n1x + (vcy - my) * n1y;
                    let sign = if dot_center >= 0.0 { 1.0 } else { -1.0 };
                    let bow = (len * 0.20).clamp(8.0, 96.0);
                    let cx = (mx + sign * n1x * bow).clamp(16.0, (width as f32 - 16.0).max(16.0));
                    let cy = (my + sign * n1y * bow).clamp(16.0, (height as f32 - 16.0).max(16.0));

                    // Exact arrival tangent at u=1 of quadratic Bezier is (P1 - C).
                    let tx = bx - cx;
                    let ty = by - cy;
                    let tlen = (tx * tx + ty * ty).sqrt().max(1.0);
                    let ux = tx / tlen;
                    let uy = ty / tlen;
                    let sw = stroke_width.clamp(2.0, 14.0);
                    let head_len = (sw * 4.0).clamp(13.0, len * 0.65);
                    let head_half_w = head_len * 0.40;
                    let tip_ext = sw * 0.5 + 1.0;
                    let tip_x = bx + ux * tip_ext;
                    let tip_y = by + uy * tip_ext;
                    let base_x = tip_x - ux * head_len;
                    let base_y = tip_y - uy * head_len;
                    let px = -uy;
                    let py = ux;

                    let mut halo_paint = Paint {
                        anti_alias: true,
                        ..Default::default()
                    };
                    halo_paint.set_color(Color::from_rgba8(c.r, c.g, c.b, 58));

                    let mut paint = Paint {
                        anti_alias: true,
                        ..Default::default()
                    };
                    paint.set_color(Color::from_rgba8(c.r, c.g, c.b, 242));

                    let mut shaft = PathBuilder::new();
                    shaft.move_to(ax, ay);
                    shaft.quad_to(cx, cy, base_x, base_y);
                    if let Some(sp) = shaft.finish() {
                        pixmap.stroke_path(
                            &sp,
                            &halo_paint,
                            &Stroke {
                                width: sw * 2.6,
                                line_cap: LineCap::Round,
                                ..Default::default()
                            },
                            Transform::identity(),
                            None,
                        );
                        pixmap.stroke_path(
                            &sp,
                            &paint,
                            &Stroke {
                                width: sw,
                                line_cap: LineCap::Round,
                                ..Default::default()
                            },
                            Transform::identity(),
                            None,
                        );
                    }
                    let mut head = PathBuilder::new();
                    head.move_to(tip_x, tip_y);
                    head.line_to(base_x + px * head_half_w, base_y + py * head_half_w);
                    head.line_to(base_x - px * head_half_w, base_y - py * head_half_w);
                    head.close();
                    if let Some(hp) = head.finish() {
                        pixmap.fill_path(
                            &hp,
                            &paint,
                            tiny_skia::FillRule::Winding,
                            Transform::identity(),
                            None,
                        );
                    }
                    let pad = head_half_w + sw * 2.0 + 6.0;
                    expand_bbox(
                        ax.min(tip_x).min(cx) - pad,
                        ay.min(tip_y).min(cy) - pad,
                        ax.max(tip_x).max(cx) + pad,
                        ay.max(tip_y).max(cy) + pad,
                    );
                    if let Some(lbl) = label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        label_anchors.push((ax as i32, (ay - 28.0) as i32, lbl.to_string(), c));
                    }
                }
            }
            OverlayShape::Callout { x, y, text, color } => {
                let c = parse_hex_color(color);
                let lx = *x - mon_x as f32;
                let ly = *y - mon_y as f32;
                if let Some(dot) = PathBuilder::from_circle(lx, ly, 7.0) {
                    let mut paint = Paint {
                        anti_alias: true,
                        ..Default::default()
                    };
                    paint.set_color(Color::from_rgba8(c.r, c.g, c.b, 245));
                    pixmap.fill_path(
                        &dot,
                        &paint,
                        tiny_skia::FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                    expand_bbox(lx - 12.0, ly - 12.0, lx + 180.0, ly + 28.0);
                    if !text.trim().is_empty() {
                        label_anchors.push(((lx + 12.0) as i32, (ly - 13.0) as i32, text.trim().to_string(), c));
                    }
                }
            }
        }
    }

    // Convert tiny-skia premultiplied RGBA -> Win32 premultiplied BGRA.
    let mut bgra = pixmap.take();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }

    let shape_bbox = if max_x > min_x && max_y > min_y {
        let rx0 = (min_x.floor() as i32).clamp(0, width as i32);
        let ry0 = (min_y.floor() as i32).clamp(0, height as i32);
        let rx1 = (max_x.ceil() as i32).clamp(rx0, width as i32);
        let ry1 = (max_y.ceil() as i32).clamp(ry0, height as i32);
        if rx1 > rx0 && ry1 > ry0 {
            Some(Rect::new(rx0, ry0, (rx1 - rx0) as u32, (ry1 - ry0) as u32))
        } else {
            None
        }
    } else {
        None
    };

    let dismiss_anchor = shape_bbox.map(|r| {
        let ax = (mon_x + r.right() + 6).min(mon_x + width as i32 - 34);
        let ay = (mon_y + r.y - 6).max(mon_y + 6);
        (ax, ay)
    });

    OverlayDrawResult {
        bgra,
        shape_bbox,
        dismiss_anchor,
        label_anchors,
    }
}

/// Pure-Rust vector `X` dismiss button bitmap (`28×28` premultiplied BGRA, zero font glyph fallback).
pub fn render_vector_dismiss_button_bgra(size: u32) -> Vec<u8> {
    use tiny_skia::{Color, LineCap, Paint, PathBuilder, Pixmap, Stroke, Transform};
    let s = size.clamp(20, 48);
    let Some(mut pixmap) = Pixmap::new(s, s) else {
        return vec![0u8; (s * s * 4) as usize];
    };
    let half = s as f32 * 0.5;
    if let Some(bg) = PathBuilder::from_circle(half, half, half - 1.0) {
        let light = crate::glass_capsule::system_uses_light_theme();
        let mut p = Paint {
            anti_alias: true,
            ..Default::default()
        };
        p.set_color(if light {
            Color::from_rgba8(250, 251, 253, 240)
        } else {
            Color::from_rgba8(34, 38, 46, 236)
        });
        pixmap.fill_path(&bg, &p, tiny_skia::FillRule::Winding, Transform::identity(), None);
        let mut border = Paint {
            anti_alias: true,
            ..Default::default()
        };
        border.set_color(if light {
            Color::from_rgba8(148, 163, 184, 175)
        } else {
            Color::from_rgba8(255, 255, 255, 72)
        });
        pixmap.stroke_path(
            &bg,
            &border,
            &Stroke {
                width: 1.4,
                ..Default::default()
            },
            Transform::identity(),
            None,
        );
    }
    let m = s as f32 * 0.30;
    let mut cross = PathBuilder::new();
    cross.move_to(m, m);
    cross.line_to(s as f32 - m, s as f32 - m);
    cross.move_to(s as f32 - m, m);
    cross.line_to(m, s as f32 - m);
    if let Some(cp) = cross.finish() {
        let light = crate::glass_capsule::system_uses_light_theme();
        let mut xp = Paint {
            anti_alias: true,
            ..Default::default()
        };
        xp.set_color(if light {
            Color::from_rgba8(30, 41, 59, 235)
        } else {
            Color::from_rgba8(248, 250, 252, 245)
        });
        pixmap.stroke_path(
            &cp,
            &xp,
            &Stroke {
                width: 2.2,
                line_cap: LineCap::Round,
                ..Default::default()
            },
            Transform::identity(),
            None,
        );
    }
    let mut bgra = pixmap.take();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    bgra
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayRequest {
    pub shapes: Vec<OverlayShape>,
    #[serde(default)]
    pub banner: Option<String>,
    #[serde(default = "default_overlay_ttl_ms")]
    pub ttl_ms: u64,
    #[serde(default = "default_true")]
    pub dismissible: bool,
}

fn default_overlay_ttl_ms() -> u64 {
    8_000
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayStatus {
    pub active: bool,
    pub shape_count: usize,
    pub banner: Option<String>,
}

/// Thread-safe handle managing the optional capture-invisible Coach/Radar overlay.
/// Spawns zero Win32 windows when idle (`0 B` RAM/GPU overhead) and destroys windows on clear/TTL.
pub struct OverlayController {
    #[cfg(windows)]
    inner: Mutex<Option<win_overlay::CoachOverlaySession>>,
    state: Mutex<OverlayStatus>,
}

impl Default for OverlayController {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayController {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            inner: Mutex::new(None),
            state: Mutex::new(OverlayStatus {
                active: false,
                shape_count: 0,
                banner: None,
            }),
        }
    }

    pub fn draw(&self, req: OverlayRequest, dry_run: bool) -> OverlayStatus {
        let clamped_ttl = req.ttl_ms.clamp(200, MAX_OVERLAY_TTL_MS);
        let status = OverlayStatus {
            active: !req.shapes.is_empty() || req.banner.as_deref().is_some_and(|b| !b.trim().is_empty()),
            shape_count: req.shapes.len(),
            banner: req.banner.clone(),
        };
        if let Ok(mut st) = self.state.lock() {
            *st = status.clone();
        }
        #[cfg(windows)]
        if !dry_run {
            if let Ok(mut guard) = self.inner.lock() {
                if let Some(old) = guard.take() {
                    old.close();
                }
                if status.active {
                    *guard = win_overlay::CoachOverlaySession::spawn(
                        req.shapes,
                        req.banner,
                        clamped_ttl,
                        req.dismissible,
                    );
                }
            }
        }
        let _ = (dry_run, clamped_ttl);
        status
    }

    pub fn radar(&self, target: Rect, label: &str, ttl_ms: u64, dry_run: bool) -> OverlayStatus {
        self.draw(
            OverlayRequest {
                shapes: vec![OverlayShape::RectBox {
                    x: target.x as f32,
                    y: target.y as f32,
                    width: target.width as f32,
                    height: target.height as f32,
                    color: "#38BDF8".into(),
                    stroke_width: 3.5,
                    label: Some(label.to_string()),
                }],
                banner: Some(format!("🎯 {label}")),
                ttl_ms: ttl_ms.clamp(250, 5_000),
                dismissible: false,
            },
            dry_run,
        )
    }

    pub fn clear(&self) -> OverlayStatus {
        #[cfg(windows)]
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(old) = guard.take() {
                old.close();
            }
        }
        let status = OverlayStatus {
            active: false,
            shape_count: 0,
            banner: None,
        };
        if let Ok(mut st) = self.state.lock() {
            *st = status.clone();
        }
        status
    }

    pub fn status(&self) -> OverlayStatus {
        #[cfg(windows)]
        if let Ok(mut guard) = self.inner.lock() {
            if guard.as_ref().is_some_and(|s| !s.is_alive()) {
                *guard = None;
                if let Ok(mut st) = self.state.lock() {
                    st.active = false;
                    st.shape_count = 0;
                    st.banner = None;
                }
            }
        }
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or(OverlayStatus {
                active: false,
                shape_count: 0,
                banner: None,
            })
    }
}

impl Drop for OverlayController {
    fn drop(&mut self) {
        let _ = self.clear();
    }
}

/// Fail-closed foreground confirmation dialog for high-risk actions (Send / Delete / Pay / Submit).
/// Returns `Ok(true)` ONLY on explicit human `Enter` confirmation; timeout, `Esc`, or mouse move
/// all fail closed with `Ok(false)` (never defaults to approve on timeout!).
pub fn confirm_high_risk_action(
    arbiter: &InputArbiter,
    action_label: &str,
    target_rect: Option<Rect>,
    timeout_ms: u64,
    dry_run: bool,
) -> WinglideResult<bool> {
    let clamped = timeout_ms.clamp(500, MAX_HIGH_RISK_CONFIRM_MS);
    if dry_run {
        // Fail-closed in dry-run: requires explicit confirmation in live sessions.
        return Ok(false);
    }
    if arbiter.is_hard_stopped() {
        return Ok(false);
    }
    let controller = OverlayController::new();
    let mut shapes = Vec::new();
    if let Some(r) = target_rect {
        shapes.push(OverlayShape::RectBox {
            x: r.x as f32,
            y: r.y as f32,
            width: r.width as f32,
            height: r.height as f32,
            color: "#EF4444".into(),
            stroke_width: 4.5,
            label: Some(action_label.to_string()),
        });
    }
    let banner = format!(
        "⚠ Confirm high-risk action ({:.1}s auto-cancel): {} · Enter to approve / Esc to cancel",
        clamped as f64 / 1000.0,
        sanitize_banner_title(action_label)
    );
    controller.draw(
        OverlayRequest {
            shapes,
            banner: Some(banner),
            ttl_ms: clamped + 500,
            dismissible: true,
        },
        false,
    );

    let deadline = Instant::now() + Duration::from_millis(clamped);
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        struct ConfirmGateGuard<'a>(&'a InputArbiter);
        impl Drop for ConfirmGateGuard<'_> {
            fn drop(&mut self) {
                self.0.end_confirm_gate();
            }
        }
        // Arm intercepting WH_KEYBOARD_LL gate so `Enter` is cleanly consumed without leaking
        // into the foreground app or triggering InputArbiter's 3s human-preemption lock!
        // Fail closed immediately if the keyboard hook is not active.
        if !arbiter.begin_confirm_gate() {
            controller.clear();
            return Ok(false);
        }
        let _gate = ConfirmGateGuard(arbiter);
        let mut start_pt = POINT::default();
        let has_start_pt = unsafe { GetCursorPos(&mut start_pt).is_ok() };

        while Instant::now() < deadline {
            if arbiter.is_hard_stopped() {
                controller.clear();
                return Ok(false);
            }
            if !controller.status().active {
                // User clicked the per-instance `X` dismiss mini-HWND.
                return Ok(false);
            }
            match arbiter.poll_confirm_gate() {
                1 => {
                    controller.clear();
                    return Ok(true);
                }
                2 => {
                    controller.clear();
                    return Ok(false);
                }
                _ => {}
            }
            if has_start_pt {
                let mut cur_pt = POINT::default();
                if unsafe { GetCursorPos(&mut cur_pt).is_ok() } {
                    let dx = (cur_pt.x - start_pt.x) as f64;
                    let dy = (cur_pt.y - start_pt.y) as f64;
                    if dx.hypot(dy) >= 36.0 {
                        controller.clear();
                        return Ok(false);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = deadline;
    controller.clear();
    // Fail-closed on timeout!
    Ok(false)
}

#[cfg(windows)]
mod win_overlay {
    use super::*;
    use crate::capture_uia::{ThreadPmv2DpiGuard};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
        MonitorFromPoint, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HGDIOBJ, MONITORINFO,
        MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
        GetWindowLongPtrW, PeekMessageW, RegisterClassW, SetWindowLongPtrW, ShowWindow,
        TranslateMessage, UpdateLayeredWindow, GWLP_USERDATA, MSG, PM_REMOVE, SW_SHOWNOACTIVATE,
        ULW_ALPHA, WM_LBUTTONDOWN, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const WDA_NONE: u32 = 0x0000_0000;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;

    #[link(name = "user32")]
    extern "system" {
        fn SetWindowDisplayAffinity(hwnd: isize, dw_affinity: u32) -> i32;
    }

    pub struct CoachOverlaySession {
        tx: mpsc::Sender<()>,
        alive: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl CoachOverlaySession {
        pub fn spawn(
            shapes: Vec<OverlayShape>,
            banner: Option<String>,
            ttl_ms: u64,
            dismissible: bool,
        ) -> Option<Self> {
            let (tx, rx) = mpsc::channel();
            let alive = Arc::new(AtomicBool::new(true));
            let alive_t = Arc::clone(&alive);
            let join = std::thread::Builder::new()
                .name("winglide-coach-overlay".into())
                .spawn(move || {
                    run_overlay_thread(shapes, banner, ttl_ms, dismissible, rx);
                    alive_t.store(false, Ordering::Release);
                })
                .ok()?;
            Some(Self {
                tx,
                alive,
                join: Some(join),
            })
        }

        pub fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Acquire)
        }

        pub fn close(mut self) {
            let _ = self.tx.send(());
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    unsafe extern "system" fn dismiss_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_LBUTTONDOWN {
            let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const AtomicBool;
            if !raw.is_null() {
                (*raw).store(true, Ordering::Release);
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    fn ensure_dismiss_class() -> PCWSTR {
        use std::sync::OnceLock;
        static NAME: OnceLock<Vec<u16>> = OnceLock::new();
        let wide = NAME.get_or_init(|| {
            let w: Vec<u16> = "WinGlideCoachDismissBtn\0".encode_utf16().collect();
            unsafe {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(dismiss_wnd_proc),
                    lpszClassName: PCWSTR(w.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
            }
            w
        });
        PCWSTR(wide.as_ptr())
    }

    unsafe extern "system" fn canvas_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    fn ensure_canvas_class() -> PCWSTR {
        use std::sync::OnceLock;
        static NAME: OnceLock<Vec<u16>> = OnceLock::new();
        let wide = NAME.get_or_init(|| {
            let w: Vec<u16> = "WinGlideCoachCanvas\0".encode_utf16().collect();
            unsafe {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(canvas_wnd_proc),
                    lpszClassName: PCWSTR(w.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
            }
            w
        });
        PCWSTR(wide.as_ptr())
    }

    /// Resolve the monitor containing the first shape (supporting multi-monitor targets), falling
    /// back to the monitor under the cursor when drawing banner-only overlays.
    unsafe fn monitor_rect_for_shapes(shapes: &[OverlayShape]) -> Rect {
        let pt = match shapes.first() {
            Some(OverlayShape::Circle { cx, cy, .. }) => POINT {
                x: cx.round() as i32,
                y: cy.round() as i32,
            },
            Some(OverlayShape::RectBox {
                x,
                y,
                width,
                height,
                ..
            }) => POINT {
                x: (x + width * 0.5).round() as i32,
                y: (y + height * 0.5).round() as i32,
            },
            Some(OverlayShape::Arrow { x2, y2, .. }) => POINT {
                x: x2.round() as i32,
                y: y2.round() as i32,
            },
            Some(OverlayShape::Callout { x, y, .. }) => POINT {
                x: x.round() as i32,
                y: y.round() as i32,
            },
            None => {
                let mut cur = POINT::default();
                let _ = GetCursorPos(&mut cur);
                cur
            }
        };
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let rc = mi.rcMonitor;
            let w = (rc.right - rc.left).max(1) as u32;
            let h = (rc.bottom - rc.top).max(1) as u32;
            return Rect::new(rc.left, rc.top, w, h);
        }
        Rect::new(0, 0, 1920, 1080)
    }

    unsafe fn upload_bgra_layered(hwnd: HWND, x: i32, y: i32, w: u32, h: u32, bgra: &[u8]) {
        let hdc_screen = GetDC(None);
        if hdc_screen.is_invalid() {
            return;
        }
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        if hdc_mem.is_invalid() {
            ReleaseDC(None, hdc_screen);
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(hdc_mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            return;
        }
        let old_bmp: HGDIOBJ = SelectObject(hdc_mem, hbmp);
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, bgra.len());
        dst.copy_from_slice(bgra);

        let pt_dst = POINT { x, y };
        let sz = SIZE {
            cx: w as i32,
            cy: h as i32,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            hdc_screen,
            Some(&pt_dst),
            Some(&sz),
            hdc_mem,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        SelectObject(hdc_mem, old_bmp);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);
    }

    fn run_overlay_thread(
        shapes: Vec<OverlayShape>,
        banner: Option<String>,
        ttl_ms: u64,
        dismissible: bool,
        rx: mpsc::Receiver<()>,
    ) {
        unsafe {
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let dismissed = Arc::new(AtomicBool::new(false));
            let mon = monitor_rect_for_shapes(&shapes);

            let mut rendered = render_coach_overlay_bgra(mon.x, mon.y, mon.width, mon.height, &shapes);
            let hdc_s = GetDC(None);
            if !hdc_s.is_invalid() {
                // Render Callout text and shape labels with collision-avoided placement.
                let placed_labels = super::resolve_non_overlapping_labels(
                    &rendered.label_anchors,
                    mon.width,
                    mon.height,
                );
                for (ax, ay, lbl, bg_rgb) in &placed_labels {
                    super::win::composite_label_badge_pub(
                        hdc_s,
                        &mut rendered.bgra,
                        mon.width,
                        mon.height,
                        *ax,
                        *ay,
                        lbl,
                        *bg_rgb,
                    );
                }
                let pill = compute_pill_layout(mon.width, mon.height);
                if let Some(ref text) = banner {
                    if !text.trim().is_empty() {
                        let pill_bg =
                            super::render_pill_backdrop(pill, HudPhase::Active);
                        let pw = pill.width as usize;
                        let ph = pill.height as usize;
                        let sw = mon.width as usize;
                        for py in 0..ph {
                            let sy = pill.y as usize + py;
                            if sy >= mon.height as usize {
                                break;
                            }
                            for px in 0..pw {
                                let sx = pill.x as usize + px;
                                if sx >= sw {
                                    break;
                                }
                                let so = (py * pw + px) * 4;
                                if pill_bg[so + 3] > 0 {
                                    let doff = (sy * sw + sx) * 4;
                                    rendered.bgra[doff..doff + 4]
                                        .copy_from_slice(&pill_bg[so..so + 4]);
                                }
                            }
                        }
                        super::win::composite_pill_text_pub(
                            hdc_s,
                            &mut rendered.bgra,
                            mon.width,
                            mon.height,
                            pill,
                            text,
                        );
                        if rendered.dismiss_anchor.is_none() {
                            rendered.dismiss_anchor = Some((
                                mon.x + pill.x as i32 + pill.width as i32 + 6,
                                mon.y + pill.y as i32 + 4,
                            ));
                        }
                    }
                }
                ReleaseDC(None, hdc_s);
            }

            let canvas_ex = WS_EX_TOPMOST
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let Ok(canvas_hwnd) = CreateWindowExW(
                canvas_ex,
                ensure_canvas_class(),
                PCWSTR::null(),
                WS_POPUP,
                mon.x,
                mon.y,
                mon.width as i32,
                mon.height as i32,
                None,
                None,
                None,
                None,
            ) else {
                return;
            };
            if canvas_hwnd.0.is_null()
                || (!super::is_demo_visible_in_capture()
                    && SetWindowDisplayAffinity(canvas_hwnd.0 as isize, WDA_EXCLUDEFROMCAPTURE)
                        == 0)
            {
                let _ = DestroyWindow(canvas_hwnd);
                return;
            }
            upload_bgra_layered(
                canvas_hwnd,
                mon.x,
                mon.y,
                mon.width,
                mon.height,
                &rendered.bgra,
            );
            let _ = ShowWindow(canvas_hwnd, SW_SHOWNOACTIVATE);

            // Dual-HWND split: per-instance dismiss button with private Arc<AtomicBool> via GWLP_USERDATA.
            let mut dismiss_hwnd: Option<(HWND, *const AtomicBool)> = None;
            if dismissible {
                if let Some((bx, by)) = rendered.dismiss_anchor {
                    let btn_sz = 28u32;
                    let btn_ex = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
                    if let Ok(bh) = CreateWindowExW(
                        btn_ex,
                        ensure_dismiss_class(),
                        PCWSTR::null(),
                        WS_POPUP,
                        bx,
                        by,
                        btn_sz as i32,
                        btn_sz as i32,
                        None,
                        None,
                        None,
                        None,
                    ) {
                        if !bh.0.is_null()
                            && (super::is_demo_visible_in_capture()
                                || SetWindowDisplayAffinity(bh.0 as isize, WDA_EXCLUDEFROMCAPTURE)
                                    != 0)
                        {
                            let raw_flag = Arc::into_raw(Arc::clone(&dismissed));
                            let _ = SetWindowLongPtrW(bh, GWLP_USERDATA, raw_flag as isize);
                            let btn_bgra = render_vector_dismiss_button_bgra(btn_sz);
                            upload_bgra_layered(bh, bx, by, btn_sz, btn_sz, &btn_bgra);
                            let _ = ShowWindow(bh, SW_SHOWNOACTIVATE);
                            dismiss_hwnd = Some((bh, raw_flag));
                        } else {
                            let _ = DestroyWindow(bh);
                        }
                    }
                }
            }

            let deadline = Instant::now() + Duration::from_millis(ttl_ms);
            while Instant::now() < deadline {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if dismissed.load(Ordering::Acquire) {
                    break;
                }
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }

            if let Some((bh, raw_flag)) = dismiss_hwnd {
                let _ = SetWindowLongPtrW(bh, GWLP_USERDATA, 0);
                let _ = SetWindowDisplayAffinity(bh.0 as isize, WDA_NONE);
                let _ = DestroyWindow(bh);
                drop(Arc::from_raw(raw_flag));
            }
            let _ = SetWindowDisplayAffinity(canvas_hwnd.0 as isize, WDA_NONE);
            let _ = DestroyWindow(canvas_hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn six_byte_non_ascii_color_is_rejected() {
        assert_eq!(parse_hex_color("你好"), parse_hex_color("invalid"));
        assert_eq!(parse_hex_color("#aA00Ff"), RgbColor { r: 170, g: 0, b: 255 });
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn parse_takeover_warn_ms_clamps_and_validates() {
        assert_eq!(parse_takeover_warn_ms(None).unwrap(), DEFAULT_TAKEOVER_WARN_MS);
        assert_eq!(parse_takeover_warn_ms(Some(&json!(0))).unwrap(), 0);
        assert_eq!(parse_takeover_warn_ms(Some(&json!(1500))).unwrap(), 1500);
        assert_eq!(
            parse_takeover_warn_ms(Some(&json!(99_999))).unwrap(),
            MAX_TAKEOVER_WARN_MS
        );
        assert!(parse_takeover_warn_ms(Some(&json!(-5))).is_err());
        assert!(parse_takeover_warn_ms(Some(&json!("fast"))).is_err());
    }

    #[test]
    fn sanitize_banner_title_strips_controls_and_truncates() {
        assert_eq!(sanitize_banner_title("   \n\t "), "Background Window");
        assert_eq!(sanitize_banner_title("Character\tMap"), "Character Map");
        let long = "Very Long Application Window Title Exceeding Thirty Six Characters Indeed";
        let out = sanitize_banner_title(long);
        assert!(out.chars().count() <= 36);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn render_takeover_hud_backdrop_paints_edges_and_pill_while_keeping_center_transparent() {
        let (w, h) = (800, 600);
        let buf = render_takeover_hud_backdrop(w, h, HudPhase::Warning { remaining_ms: 900 });
        assert_eq!(buf.len(), (w * h * 4) as usize);

        // Top-left corner rim must match refined warm amber premultiplied BGRA (alpha >= 230).
        let rim = &buf[0..4];
        let expected_amber = premul_bgra(217, 119, 6, rim[3]);
        assert!(rim[3] >= 230, "rim alpha should be vivid: {rim:?}");
        assert_eq!(rim, &expected_amber, "rim pixel must be premultiplied amber");

        // Screen center must be 100% transparent so the user's workspace is unobstructed.
        let center_off = ((300 * w + 400) * 4) as usize;
        assert_eq!(&buf[center_off..center_off + 4], &[0, 0, 0, 0]);

        // Pill interior center must match adaptive luminous pearl white or frosted graphite glass.
        let pill = compute_pill_layout(w, h);
        let pill_cx = pill.x + pill.width / 2;
        let pill_cy = pill.y + pill.height / 2;
        let pill_off = ((pill_cy * w + pill_cx) * 4) as usize;
        let pill_px = &buf[pill_off..pill_off + 4];
        assert!(pill_px[3] >= 230, "pill interior should be opaque frosted glass: {pill_px:?}");
        if crate::glass_capsule::system_uses_light_theme() {
            assert!(pill_px[0] > 215 && pill_px[1] > 215 && pill_px[2] > 215, "light pill must be pearl white: {pill_px:?}");
        } else {
            assert!(pill_px[0] < 60 && pill_px[1] < 60 && pill_px[2] < 60, "dark pill must be frosted graphite: {pill_px:?}");
        }

        // Active phase switches accent to luminous optical blue (#2563EB).
        let active_buf = render_takeover_hud_backdrop(w, h, HudPhase::Active);
        assert_eq!(
            &active_buf[0..4],
            &premul_bgra(37, 99, 235, active_buf[3]),
            "active rim must be premultiplied luminous optical blue"
        );
    }

    #[test]
    fn noop_bypasses_succeed_immediately() {
        let arbiter = InputArbiter::with_yield_timeout(3000);
        // Zero-warn bypass succeeds immediately without spawning a HUD thread.
        let t0 = Instant::now();
        let g = TakeoverHudGuard::arm_with_countdown(&arbiter, "Notepad", 0, 0, false).unwrap();
        assert_eq!(g.warn_ms_used, 0);
        assert!(t0.elapsed() < Duration::from_millis(50));

        // Dry-run bypass succeeds immediately.
        let t1 = Instant::now();
        let g_dry =
            TakeoverHudGuard::arm_with_countdown(&arbiter, "Notepad", 0, 900, true).unwrap();
        assert_eq!(g_dry.warn_ms_used, 0);
        assert!(t1.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn countdown_cancels_immediately_when_human_input_arrives() {
        use std::sync::Arc;

        let arbiter = Arc::new(InputArbiter::with_yield_timeout(3000));
        // 1. Pre-existing generation mismatch cancels immediately (<50ms) without showing HUD.
        let stale_gen = arbiter.current_generation();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        arbiter.classify_extra_info(0, now_ms);
        let t_stale = Instant::now();
        let stale_res = TakeoverHudGuard::arm_with_countdown_since_gen(
            &arbiter, "Notepad", 0, 1500, false, stale_gen,
        );
        assert!(matches!(stale_res, Err(WinglideError::UserTakeoverActive(_))));
        assert!(
            t_stale.elapsed() < Duration::from_millis(150),
            "stale generation must fail fast, took {:?}",
            t_stale.elapsed()
        );

        // 2. Mid-countdown human input cancels far earlier than the full 1500ms countdown
        //    and synchronously joins/tears down the HUD thread via `HudSession::drop`.
        let arbiter2 = Arc::new(InputArbiter::with_yield_timeout(3000));
        let bg = Arc::clone(&arbiter2);
        let hitter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            bg.classify_extra_info(0, ts);
        });
        let t0 = Instant::now();
        let res = TakeoverHudGuard::arm_with_countdown(&arbiter2, "Notepad", 0, 1500, false);
        let elapsed = t0.elapsed();
        let _ = hitter.join();
        assert!(matches!(res, Err(WinglideError::UserTakeoverActive(_))));
        assert!(
            elapsed < Duration::from_millis(850),
            "mid-countdown cancel should finish well before 1500ms, took {:?}",
            elapsed
        );
    }

    #[test]
    fn coach_overlay_renders_shapes_and_dirty_rect_and_vector_dismiss() {
        let shapes = vec![
            OverlayShape::Circle {
                cx: 200.0,
                cy: 150.0,
                radius: 30.0,
                color: "#EF4444".into(),
                stroke_width: 4.0,
                label: Some("Click here".into()),
            },
            OverlayShape::Arrow {
                x1: 100.0,
                y1: 80.0,
                x2: 175.0,
                y2: 135.0,
                color: "#38BDF8".into(),
                stroke_width: 4.0,
                label: None,
            },
        ];
        let res = render_coach_overlay_bgra(0, 0, 640, 480, &shapes);
        assert_eq!(res.bgra.len(), 640 * 480 * 4);
        let bbox = res.shape_bbox.expect("shape bbox computed");
        assert!(bbox.width > 60 && bbox.height > 60);
        assert!(bbox.width < 640 && bbox.height < 480);
        assert_eq!(res.label_anchors.len(), 1);
        assert_eq!(res.label_anchors[0].2, "Click here");
        // Verify schema alias `kind: "rect"` deserializes cleanly into `OverlayShape::RectBox`.
        let parsed_rect: OverlayShape = serde_json::from_str(
            r#"{"kind":"rect","x":10,"y":20,"width":100,"height":40,"label":"Export"}"#,
        )
        .expect("alias 'rect' must deserialize");
        assert!(matches!(parsed_rect, OverlayShape::RectBox { .. }));
        // Verify Callout text emits a label anchor.
        let callout_res = render_coach_overlay_bgra(
            0,
            0,
            640,
            480,
            &[OverlayShape::Callout {
                x: 200.0,
                y: 120.0,
                text: "Export here".into(),
                color: "#22C55E".into(),
            }],
        );
        assert_eq!(callout_res.label_anchors.len(), 1);
        assert_eq!(callout_res.label_anchors[0].2, "Export here");
        // Far corner remains 100% transparent
        assert_eq!(&res.bgra[0..4], &[0, 0, 0, 0]);
        // Non-zero premultiplied alpha painted along circle rim
        let rim_off = ((150 * 640 + 230) * 4) as usize;
        assert!(res.bgra[rim_off + 3] > 100);

        let btn = render_vector_dismiss_button_bgra(28);
        assert_eq!(btn.len(), 28 * 28 * 4);
        let center_off = ((14 * 28 + 14) * 4) as usize;
        assert!(btn[center_off + 3] > 200, "vector X center must be opaque");
    }

    #[test]
    fn confirm_high_risk_action_fails_closed_when_dry_run_or_hard_stopped() {
        let arbiter = InputArbiter::with_yield_timeout(1000);
        assert!(!confirm_high_risk_action(&arbiter, "Delete", None, 500, true).unwrap());
        arbiter.latch_hard_stop();
        assert!(!confirm_high_risk_action(&arbiter, "Delete", None, 500, false).unwrap());
    }

    #[test]
    fn label_collision_avoidance_separates_identical_anchors_and_clamps_to_viewport() {
        let cyan = RgbColor { r: 34, g: 211, b: 238 };
        let anchors = vec![
            (100, 100, "Step 1: Open".to_string(), cyan),
            (100, 100, "Step 2: Export".to_string(), cyan),
            (-50, -20, "Clipped Left".to_string(), cyan),
        ];
        let placed = resolve_non_overlapping_labels(&anchors, 1280, 720);
        assert_eq!(placed.len(), 3);
        assert_ne!(
            (placed[0].0, placed[0].1),
            (placed[1].0, placed[1].1),
            "colliding coach labels must be separated"
        );
        assert!(placed[2].0 >= 8 && placed[2].1 >= 8, "labels must clamp inside viewport");

        // Crowded bottom-edge taskbar anchors must sweep upward cleanly rather than piling up at max_y.
        let bottom_anchors: Vec<(i32, i32, String, RgbColor)> = (0..10)
            .map(|i| (600, 700, format!("Bottom {i}"), cyan))
            .collect();
        let bottom_placed = resolve_non_overlapping_labels(&bottom_anchors, 1280, 720);
        assert_eq!(bottom_placed.len(), 10);
        for i in 0..bottom_placed.len() {
            for j in (i + 1)..bottom_placed.len() {
                assert_ne!(
                    (bottom_placed[i].0, bottom_placed[i].1),
                    (bottom_placed[j].0, bottom_placed[j].1),
                    "bottom-edge labels {i} and {j} must not collide"
                );
            }
        }
    }
}
