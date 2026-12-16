//! Windows true background desktop control across every Windows application.
//!
//! Drives any bound top-level window (native Win32/WPF/WinUI, Electron, Office, chat apps, or web
//! browsers) via 100% official Windows OS APIs without ever focusing it: `PrintWindow` +
//! event-driven `Windows.Graphics.Capture` (WGC) pixel capture, no-activate app launch, and UI
//! Automation (`UiaBackgroundActor`) pattern execution whose every action is closed-loop verified.
//! Any action with no observable effect is reported as `BgActionOutcome::NeedsForegroundFallback`
//! instead of a silent success, so the caller can run an atomic foreground flash guarded by
//! `ForegroundRestoreGuard`.

use crate::input::DpiTransform;
use crate::types::{WinglideError, Point, Rect, SomTag, TagNativeIdentity};
use image::RgbaImage;
use serde::{Deserialize, Serialize};

pub type WinglideResult<T> = Result<T, WinglideError>;

/// `ShowWindow` command that shows a window without activating it.
pub const SW_SHOWNOACTIVATE: u16 = 4;
/// Upper bound for any single background UIA worker (a hung app can never freeze MCP stdio).
pub const BG_WORKER_TIMEOUT_MS: u64 = 2500;
/// One-off extension granted only while a dispatched pattern call is verifiably still executing
/// inside the provider: classic Win32 button proxies need ~2-2.5s to land a click on an inactive
/// window, and giving up early would report failure for an action that then happens anyway.
pub const BG_IN_FLIGHT_GRACE_MS: u64 = 2500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BgWindowBinding {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub class_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DeliveryMode {
    /// Background first on a bound background window, foreground elsewhere.
    #[default]
    Auto,
    /// UIA background delivery (falls back to a foreground flash only when allowed).
    Background,
    /// Skip UIA and deliver through the foreground (flash-and-restore on a bound window).
    Foreground,
}

impl DeliveryMode {
    pub fn from_arg(raw: Option<&str>) -> WinglideResult<Self> {
        let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::Auto);
        };
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "background" => Ok(Self::Background),
            "foreground" => Ok(Self::Foreground),
            other => Err(WinglideError::InvalidArgument(format!(
                "delivery_mode must be 'auto', 'background' or 'foreground' (got {other:?})"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Background => "background",
            Self::Foreground => "foreground",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BgWindowCapture {
    pub image: Option<RgbaImage>,
    pub window_bounds: Rect,
    pub pixel_capture_unavailable: bool,
    pub unminimized_in_background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BgLaunchResult {
    pub pid: u32,
    pub hwnd: Option<u64>,
    pub title: Option<String>,
    pub class_name: Option<String>,
    pub self_activation_suppressed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BgActionOutcome {
    Verified {
        pattern_used: String,
        verification: String,
        detail: String,
        post_value: Option<String>,
        read_only: Option<bool>,
    },
    NeedsForegroundFallback {
        reason: String,
    },
}

impl BgActionOutcome {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn verified(pattern_used: &str, verification: &str, detail: impl Into<String>) -> Self {
        Self::Verified {
            pattern_used: pattern_used.to_string(),
            verification: verification.to_string(),
            detail: detail.into(),
            post_value: None,
            read_only: None,
        }
    }

    fn needs_foreground(reason: impl Into<String>) -> Self {
        Self::NeedsForegroundFallback {
            reason: reason.into(),
        }
    }
}

/// Lowercased executable basename without a trailing `.exe`.
pub fn exe_basename_stem(exe_path: &str) -> String {
    let leaf = exe_path
        .trim()
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    leaf.strip_suffix(".exe").unwrap_or(&leaf).to_string()
}

/// Samples a 16x16 grid; `true` when every sampled pixel is pure black (a `PrintWindow` call that
/// produced no real content, e.g. a GPU surface that ignores `WM_PRINT`).
pub fn is_effectively_blank_frame(img: &RgbaImage) -> bool {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return true;
    }
    const GRID: u32 = 16;
    for gy in 0..GRID {
        for gx in 0..GRID {
            let x = ((gx * 2 + 1) as u64 * w as u64 / (GRID as u64 * 2)).min(w as u64 - 1) as u32;
            let y = ((gy * 2 + 1) as u64 * h as u64 / (GRID as u64 * 2)).min(h as u64 - 1) as u32;
            let px = img.get_pixel(x, y).0;
            if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                return false;
            }
        }
    }
    true
}

/// Normalized comparison key for a Win32 menu / button caption: drops the accelerator column
/// (`"\tCtrl+S"`), East-Asian `(&X)` mnemonic groups and single `&` mnemonic markers, unescapes
/// `&&`, collapses whitespace and lowercases (`"E&xport..."` -> `"export..."`).
pub fn strip_win32_mnemonic(raw: &str) -> String {
    let caption = raw.split('\t').next().unwrap_or("");
    let chars: Vec<char> = caption.chars().collect();
    let mut out = String::with_capacity(caption.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '(' && i + 3 < chars.len() && chars[i + 1] == '&' && chars[i + 3] == ')' {
            i += 4;
            continue;
        }
        if c == '&' {
            if chars.get(i + 1) == Some(&'&') {
                out.push('&');
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    crate::types::collapse_ws_lower(&out)
}

/// Whether a live menu caption matches a requested `menu_path` segment: mnemonic-insensitive
/// equality, also tolerating a trailing ellipsis on either side (`"Export"` vs `"E&xport..."`).
pub fn menu_segment_matches(candidate: &str, segment: &str) -> bool {
    fn core(s: &str) -> String {
        strip_win32_mnemonic(s)
            .trim_end_matches(['.', '\u{2026}'])
            .trim_end()
            .to_string()
    }
    let want = core(segment);
    !want.is_empty() && core(candidate) == want
}

/// Resolves `hwnd` into a binding (title / class / pid) via direct Win32 queries.
pub fn describe_window(hwnd: u64) -> WinglideResult<BgWindowBinding> {
    #[cfg(windows)]
    {
        win::describe_window(hwnd)
    }
    #[cfg(not(windows))]
    {
        Err(WinglideError::InvalidArgument(format!(
            "window handle {hwnd:#x} not found"
        )))
    }
}

/// Validates `hwnd`, restores it from the minimized state without activating it (behind every
/// other window), and returns its screen bounds plus whether it had to be un-minimized.
pub fn window_bounds_background(hwnd: u64) -> WinglideResult<(Rect, bool)> {
    #[cfg(windows)]
    {
        win::window_bounds_background(hwnd)
    }
    #[cfg(not(windows))]
    {
        Err(WinglideError::PlatformError(format!(
            "background window bounds for {hwnd:#x} require Windows"
        )))
    }
}

/// Captures `hwnd` through `PrintWindow` or WGC, allowing background restoration.
/// Unavailable pixels are reported with `image: None`.
pub fn capture_window_background(hwnd: u64) -> WinglideResult<BgWindowCapture> {
    capture_window_background_with_options(hwnd, true)
}

pub fn capture_window_background_with_options(
    hwnd: u64,
    allow_unminimize: bool,
) -> WinglideResult<BgWindowCapture> {
    #[cfg(windows)]
    {
        win::capture_window_background(hwnd, allow_unminimize)
    }
    #[cfg(not(windows))]
    {
        let _ = allow_unminimize;
        Err(WinglideError::PlatformError(format!(
            "background window capture for {hwnd:#x} requires Windows"
        )))
    }
}

/// Launches `program` without activating its window, waits up to `wait_hwnd_ms` for the new
/// top-level window, pushes it behind the user's windows and undoes any self-activation.
pub fn launch_app_background(
    program: &str,
    args: &str,
    wait_hwnd_ms: u64,
) -> WinglideResult<BgLaunchResult> {
    let clean_prog = program.trim().trim_matches('"');
    if clean_prog.is_empty() {
        return Err(WinglideError::InvalidArgument(
            "launch_bg requires a non-empty program".into(),
        ));
    }
    #[cfg(windows)]
    {
        win::launch_app_background(clean_prog, args, wait_hwnd_ms)
    }
    #[cfg(not(windows))]
    {
        let _ = (args, wait_hwnd_ms);
        Err(WinglideError::PlatformError(
            "background app launch requires Windows".into(),
        ))
    }
}

/// Visible top-level window handles owned by `pid`, front-to-back (includes untitled popups).
pub fn list_same_pid_visible_hwnds(pid: u32) -> Vec<u64> {
    #[cfg(windows)]
    {
        win::list_same_pid_visible_hwnds(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        Vec::new()
    }
}

/// Current foreground window handle (`0` when none) and physical cursor position.
pub fn foreground_and_cursor() -> (u64, Option<Point>) {
    #[cfg(windows)]
    {
        win::foreground_and_cursor()
    }
    #[cfg(not(windows))]
    {
        (0, None)
    }
}

/// Resolves the full executable path for `pid` via `QueryFullProcessImageNameW` (zero elevation).
pub fn query_process_image_path(pid: u32) -> Option<String> {
    #[cfg(windows)]
    {
        win::query_process_image_path_win32(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

/// Returns `true` if `hwnd` currently refers to a live Win32 window.
pub fn is_live_window(hwnd: u64) -> bool {
    #[cfg(windows)]
    {
        win::is_live_window(hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        false
    }
}

/// UIA background semantic executor. Every entry point runs its COM work on a worker thread
/// bounded by `BG_WORKER_TIMEOUT_MS` and never focuses, raises or sends global input.
pub struct UiaBackgroundActor;

impl UiaBackgroundActor {
    /// Clicks the control behind `tag` through its UIA pattern with closed-loop verification.
    pub fn bg_click_element(
        target_hwnd: u64,
        ident: &TagNativeIdentity,
        tag: &SomTag,
        button: &str,
        double_click: bool,
    ) -> WinglideResult<BgActionOutcome> {
        if !button.eq_ignore_ascii_case("left") || double_click {
            return Ok(BgActionOutcome::needs_foreground(
                "right_click_or_double_click_requires_mouse",
            ));
        }
        #[cfg(windows)]
        {
            win::bg_click_element(target_hwnd, ident.clone(), tag.clone())
        }
        #[cfg(not(windows))]
        {
            let _ = (target_hwnd, ident, tag);
            Err(WinglideError::PlatformError(
                "UIA background click requires Windows".into(),
            ))
        }
    }

    /// Walks a native menu path (`["File", "Export"]`) without focusing the window.
    pub fn bg_invoke_menu_path(
        target_hwnd: u64,
        menu_path: &[String],
    ) -> WinglideResult<BgActionOutcome> {
        let segments: Vec<String> = menu_path
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if segments.is_empty() {
            return Err(WinglideError::InvalidArgument(
                "menu_path must contain at least one non-empty segment".into(),
            ));
        }
        #[cfg(windows)]
        {
            win::bg_invoke_menu_path(target_hwnd, segments)
        }
        #[cfg(not(windows))]
        {
            let _ = target_hwnd;
            Err(WinglideError::PlatformError(
                "UIA background menu traversal requires Windows".into(),
            ))
        }
    }

    /// Writes `text` into the control behind `tag` (`ValuePattern` or Win32 `WM_SETTEXT`) with
    /// value readback. Detected password fields require manual entry.
    pub fn bg_type_into_element(
        target_hwnd: u64,
        ident: &TagNativeIdentity,
        tag: &SomTag,
        text: &str,
        clear_first: bool,
        submit_enter: bool,
    ) -> WinglideResult<BgActionOutcome> {
        #[cfg(windows)]
        {
            win::bg_type_into_element(
                target_hwnd,
                ident.clone(),
                tag.clone(),
                text.to_string(),
                clear_first,
                submit_enter,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (target_hwnd, ident, tag, text, clear_first, submit_enter);
            Err(WinglideError::PlatformError(
                "UIA background text input requires Windows".into(),
            ))
        }
    }

    /// Scrolls the targeted control (or the largest scrollable descendant of the window) through
    /// `ScrollPattern`, verifying the scroll percentage moved.
    pub fn bg_scroll_window(
        target_hwnd: u64,
        target: Option<(&TagNativeIdentity, &SomTag)>,
        delta_notches: i32,
        horizontal: bool,
    ) -> WinglideResult<BgActionOutcome> {
        if delta_notches == 0 {
            return Err(WinglideError::InvalidArgument(
                "delta_notches must be non-zero".into(),
            ));
        }
        #[cfg(windows)]
        {
            win::bg_scroll_window(
                target_hwnd,
                target.map(|(i, t)| (i.clone(), t.clone())),
                delta_notches,
                horizontal,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (target_hwnd, target, horizontal);
            Err(WinglideError::PlatformError(
                "UIA background scroll requires Windows".into(),
            ))
        }
    }
}

/// RAII guard for an atomic foreground flash on `target_hwnd`. Records the user's foreground
/// window, target PID, and cursor on creation; on drop it pushes `target_hwnd` back behind when
/// it was not already foreground, and—unless the user deliberately switched to a third window
/// mid-flash—restores the cursor via an Agent-tagged `SendInput` move (never tripping the
/// `InputArbiter` human-movement detector) and hands focus back to the previous foreground window.
pub struct ForegroundRestoreGuard {
    target_hwnd: u64,
    #[cfg(windows)]
    target_pid: u32,
    prev_fg_hwnd: u64,
    prev_cursor: Option<Point>,
}

impl ForegroundRestoreGuard {
    pub fn arm(target_hwnd: u64) -> Self {
        let (prev_fg_hwnd, prev_cursor) = foreground_and_cursor();
        Self {
            target_hwnd,
            #[cfg(windows)]
            target_pid: win::window_pid_pub(target_hwnd),
            prev_fg_hwnd,
            prev_cursor,
        }
    }

    /// `true` when the target already was the user's foreground window (nothing to restore
    /// besides the cursor).
    pub fn target_was_foreground(&self) -> bool {
        self.prev_fg_hwnd != 0 && self.prev_fg_hwnd == self.target_hwnd
    }
}

impl Drop for ForegroundRestoreGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        let mut user_switched_elsewhere = false;

        #[cfg(windows)]
        {
            if !self.target_was_foreground() {
                let fg_now = win::current_foreground_hwnd_raw();
                user_switched_elsewhere = fg_now != 0
                    && fg_now != self.target_hwnd
                    && fg_now != self.prev_fg_hwnd
                    && !(self.target_pid != 0 && win::window_pid_pub(fg_now) == self.target_pid);
            }
        }
        #[cfg(windows)]
        let restore_cursor = !user_switched_elsewhere;
        #[cfg(not(windows))]
        let restore_cursor = true;

        if restore_cursor {
            if let Some(pt) = self.prev_cursor {
                let _ = crate::input::teleport_cursor_tagged(&DpiTransform::from_system(), pt);
            }
        }
        #[cfg(windows)]
        {
            if !self.target_was_foreground() {
                if !user_switched_elsewhere
                    && self.prev_fg_hwnd != 0
                    && win::is_live_window(self.prev_fg_hwnd)
                {
                    let fg_now = win::current_foreground_hwnd_raw();
                    if fg_now != self.prev_fg_hwnd {
                        let _ = crate::capture_uia::WindowManager::new()
                            .focus_window(self.prev_fg_hwnd);
                    }
                    win::place_window_behind(self.target_hwnd, self.prev_fg_hwnd);
                } else {
                    let fg_now = win::current_foreground_hwnd_raw();
                    win::place_window_behind(self.target_hwnd, fg_now);
                }
            }
        }
    }
}

pub(crate) fn require_non_password_target(is_password: bool) -> WinglideResult<()> {
    if is_password {
        return Err(WinglideError::UserTakeoverActive(
            "refusing to automate password field; manual human entry required".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn password_targets_require_manual_entry() {
    assert!(matches!(require_non_password_target(true), Err(WinglideError::UserTakeoverActive(msg))
        if msg == "refusing to automate password field; manual human entry required"));
    assert!(require_non_password_target(crate::types::is_masked_password_bullets("••••")).is_err());
    assert!(require_non_password_target(false).is_ok());
}

#[cfg(windows)]
mod win {
    use super::{
        require_non_password_target,
        exe_basename_stem, is_effectively_blank_frame, menu_segment_matches, BgActionOutcome,
        BgLaunchResult, BgWindowBinding, BgWindowCapture, WinglideResult, BG_IN_FLIGHT_GRACE_MS,
        BG_WORKER_TIMEOUT_MS, SW_SHOWNOACTIVATE,
    };
    use crate::capture_uia::{
        read_window_title_nonblocking, uia_control_type_name,
        uia_element_runtime_id, variant_i32_array, ComApartmentGuard, ThreadPmv2DpiGuard,
        WindowManager,
    };
    use crate::types::verify_input_readback_outcome;
    use crate::types::{
        canonical_control_role, collapse_ws_lower, is_masked_password_bullets,
        truncate_utf8_preview, WinglideError, Point, Rect, SomTag, TagNativeIdentity,
    };
    use crate::vision_som::ActionDiffGate;
    use image::RgbaImage;
    use std::collections::BTreeSet;
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};
    use windows::core::{BSTR, VARIANT};
    use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded,
        ExpandCollapseState_LeafNode, ExpandCollapseState_PartiallyExpanded, IUIAutomation,
        IUIAutomationElement, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
        IUIAutomationLegacyIAccessiblePattern, IUIAutomationScrollPattern,
        IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationValuePattern,
        ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement,
        ScrollAmount_NoAmount, ScrollAmount_SmallDecrement, ScrollAmount_SmallIncrement,
        TreeScope_Children, TreeScope_Descendants, UIA_AutomationIdPropertyId,
        UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_ExpandCollapsePatternId,
        UIA_InvokePatternId, UIA_IsEnabledPropertyId, UIA_IsScrollPatternAvailablePropertyId,
        UIA_LegacyIAccessiblePatternId, UIA_NamePropertyId, UIA_ScrollPatternId,
        UIA_SelectionItemPatternId, UIA_TogglePatternId, UIA_ValuePatternId, UIA_PROPERTY_ID,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetCursorPos, GetForegroundWindow, GetWindowLongW,
        GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow,
        IsWindowVisible, PostMessageW, SendMessageTimeoutW, SetWindowPos, ShowWindowAsync,
        ES_PASSWORD, ES_READONLY, GWL_EXSTYLE, GWL_STYLE, HWND_BOTTOM, SHOW_WINDOW_CMD,
        SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WM_GETTEXT, WM_GETTEXTLENGTH,
        WM_KEYDOWN, WM_KEYUP, WM_SETTEXT, WS_EX_TOPMOST,
    };

    const UIA_RUNTIME_ID_PROP: UIA_PROPERTY_ID = UIA_PROPERTY_ID(30000);
    const UIA_MENU_ITEM_CONTROL_TYPE: i32 = 50011;
    const MAX_POST_VALUE_PREVIEW_CHARS: usize = 256;
    /// How long a single pattern call may block before the worker stops waiting on it (a Win32
    /// `Invoke` that opens a modal dialog only returns once that dialog closes).
    const FIRE_WAIT_MS: u64 = 300;
    /// Slice of the worker timeout reserved for building the result after verification.
    const VERIFY_MARGIN_MS: u64 = 250;

    fn hwnd_of(raw: u64) -> HWND {
        HWND(raw as *mut core::ffi::c_void)
    }

    fn com_err(context: &str, e: windows::core::Error) -> WinglideError {
        WinglideError::PlatformError(format!("{context} failed: {e}"))
    }

    // -----------------------------------------------------------------------
    // Plain Win32 helpers
    // -----------------------------------------------------------------------

    pub(super) fn is_live_window(hwnd: u64) -> bool {
        hwnd != 0 && unsafe { IsWindow(hwnd_of(hwnd)).as_bool() }
    }

    pub(super) fn current_foreground_hwnd_raw() -> u64 {
        unsafe { GetForegroundWindow().0 as u64 }
    }

    pub(super) fn window_pid_pub(hwnd: u64) -> u32 {
        window_pid(hwnd)
    }

    pub(super) fn push_window_to_bottom(hwnd: u64) {
        if !is_live_window(hwnd) {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd_of(hwnd),
                HWND_BOTTOM,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Places `hwnd` directly beneath `anchor_hwnd` in the same Z-order band (without activating)
    /// so side-by-side split-screen windows stay visible instead of vanishing behind unrelated
    /// maximized apps. Never crosses the `WS_EX_TOPMOST` band boundary (preventing non-topmost
    /// targets from being promoted to Always-on-Top or topmost targets from being demoted), and
    /// falls back to `HWND_BOTTOM` for non-topmost targets when no visible, non-minimized anchor
    /// is available.
    pub(super) fn place_window_behind(hwnd: u64, anchor_hwnd: u64) {
        if !is_live_window(hwnd) {
            return;
        }
        let target_h = hwnd_of(hwnd);
        let target_topmost =
            unsafe { (GetWindowLongW(target_h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) != 0 };

        let anchor_valid = anchor_hwnd != 0
            && anchor_hwnd != hwnd
            && is_live_window(anchor_hwnd)
            && unsafe {
                let ah = hwnd_of(anchor_hwnd);
                IsWindowVisible(ah).as_bool() && !IsIconic(ah).as_bool()
            };

        if !anchor_valid {
            if !target_topmost {
                push_window_to_bottom(hwnd);
            }
            return;
        }

        let anchor_h = hwnd_of(anchor_hwnd);
        let anchor_topmost =
            unsafe { (GetWindowLongW(anchor_h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) != 0 };
        if target_topmost != anchor_topmost {
            // Non-topmost targets are already strictly below any topmost anchor; topmost targets
            // must not lose their user-pinned WS_EX_TOPMOST band.
            return;
        }

        unsafe {
            if SetWindowPos(
                target_h,
                anchor_h,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
            .is_err()
                && !target_topmost
            {
                let _ = SetWindowPos(
                    target_h,
                    HWND_BOTTOM,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    pub(super) fn foreground_and_cursor() -> (u64, Option<Point>) {
        unsafe {
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let fg = GetForegroundWindow().0 as u64;
            let mut pt = POINT::default();
            let cursor = GetCursorPos(&mut pt)
                .is_ok()
                .then(|| Point::new(pt.x, pt.y));
            (fg, cursor)
        }
    }

    fn window_pid(hwnd: u64) -> u32 {
        let mut pid: u32 = 0;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd_of(hwnd), Some(&mut pid));
        }
        pid
    }

    fn window_class_name(hwnd: u64) -> String {
        let mut buf = [0u16; 256];
        let len = unsafe { GetClassNameW(hwnd_of(hwnd), &mut buf) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..len.min(buf.len())])
    }

    fn ensure_responsive_window(hwnd: u64) -> WinglideResult<()> {
        unsafe {
            let h = hwnd_of(hwnd);
            if h.0.is_null() || !IsWindow(h).as_bool() {
                return Err(WinglideError::InvalidArgument(format!(
                    "window handle {hwnd:#x} not found"
                )));
            }
            if IsHungAppWindow(h).as_bool() {
                return Err(WinglideError::Timeout(format!(
                    "window handle {hwnd:#x} is hung or unresponsive"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn describe_window(hwnd: u64) -> WinglideResult<BgWindowBinding> {
        unsafe {
            let h = hwnd_of(hwnd);
            if h.0.is_null() || !IsWindow(h).as_bool() {
                return Err(WinglideError::InvalidArgument(format!(
                    "window handle {hwnd:#x} not found"
                )));
            }
            Ok(BgWindowBinding {
                hwnd,
                pid: window_pid(hwnd),
                title: read_window_title_nonblocking(h),
                class_name: window_class_name(hwnd),
            })
        }
    }

    pub(super) fn list_same_pid_visible_hwnds(pid: u32) -> Vec<u64> {
        struct EnumState {
            pid: u32,
            out: Vec<u64>,
        }
        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let state = &mut *(lparam.0 as *mut EnumState);
            if IsWindowVisible(hwnd).as_bool() {
                let mut pid: u32 = 0;
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == state.pid {
                    state.out.push(hwnd.0 as u64);
                }
            }
            BOOL(1)
        }
        if pid == 0 {
            return Vec::new();
        }
        let mut state = EnumState {
            pid,
            out: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(
                Some(enum_proc),
                LPARAM(&mut state as *mut EnumState as isize),
            );
        }
        state.out
    }

    pub(super) fn window_bounds_background(hwnd: u64) -> WinglideResult<(Rect, bool)> {
        let bounds = capture_bounds(hwnd, true)?;
        Ok((bounds.rect, bounds.unminimized))
    }

    struct CaptureBounds {
        rect: Rect,
        unminimized: bool,
        minimized: bool,
    }

    fn capture_bounds(hwnd: u64, allow_unminimize: bool) -> WinglideResult<CaptureBounds> {
        let _dpi_guard = ThreadPmv2DpiGuard::enter();
        ensure_responsive_window(hwnd)?;
        unsafe {
            let h = hwnd_of(hwnd);
            let mut unminimized = false;
            if !allow_unminimize && IsIconic(h).as_bool() {
                use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
                use windows::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, WINDOWPLACEMENT, GWL_EXSTYLE, WS_EX_TOOLWINDOW};
                let mut placement = WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                GetWindowPlacement(h, &mut placement).map_err(|e| com_err("GetWindowPlacement", e))?;
                let wr = placement.rcNormalPosition;
                let width = wr.right.saturating_sub(wr.left);
                let height = wr.bottom.saturating_sub(wr.top);
                if !(1..=16_384).contains(&width) || !(1..=16_384).contains(&height) {
                    return Err(WinglideError::PlatformError("minimized window has unusable restored bounds".into()));
                }
                let (mut x, mut y) = (wr.left, wr.top);
                if GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0 {
                    let mut info = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut info)
                        .ok().map_err(|e| com_err("GetMonitorInfoW", e))?;
                    x += info.rcWork.left - info.rcMonitor.left;
                    y += info.rcWork.top - info.rcMonitor.top;
                }
                return Ok(CaptureBounds {
                    rect: Rect::new(x, y, width as u32, height as u32),
                    unminimized: false,
                    minimized: true,
                });
            }
            if allow_unminimize && IsIconic(h).as_bool() {
                let raw_prev_fg = GetForegroundWindow();
                let prev_fg = if !raw_prev_fg.0.is_null() && !IsIconic(raw_prev_fg).as_bool() {
                    raw_prev_fg
                } else {
                    HWND::default()
                };
                let target_pid = window_pid(hwnd);
                if !ShowWindowAsync(h, SHOW_WINDOW_CMD(SW_SHOWNOACTIVATE as i32)).as_bool() {
                    return Err(WinglideError::PlatformError(format!(
                        "ShowWindowAsync(SW_SHOWNOACTIVATE) rejected for minimized window {hwnd:#x}"
                    )));
                }
                let restore_deadline =
                    Instant::now() + Duration::from_millis(BG_WORKER_TIMEOUT_MS.min(1_000));
                while IsIconic(h).as_bool() {
                    if !is_live_window(hwnd) {
                        return Err(WinglideError::InvalidArgument(format!(
                            "window {hwnd:#x} closed while un-minimizing in background"
                        )));
                    }
                    if Instant::now() >= restore_deadline {
                        return Err(WinglideError::PlatformError(format!(
                            "window {hwnd:#x} remained minimized after ShowWindowAsync(SW_SHOWNOACTIVATE)"
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                // `!IsIconic(h)` now holds: push behind the user's windows and watch briefly in case
                // the restored process self-activates asynchronously under `ForegroundLockTimeout=0`.
                for tick in 0..3 {
                    let _ = SetWindowPos(
                        h,
                        HWND_BOTTOM,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                    let fg_now = GetForegroundWindow();
                    if !prev_fg.0.is_null()
                        && is_live_window(prev_fg.0 as u64)
                        && !IsIconic(prev_fg).as_bool()
                        && fg_now != prev_fg
                        && (fg_now == h
                            || (target_pid != 0 && window_pid(fg_now.0 as u64) == target_pid))
                    {
                        let _ = WindowManager::new().focus_window(prev_fg.0 as u64);
                        let _ = SetWindowPos(
                            h,
                            HWND_BOTTOM,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    } else if tick > 0 {
                        break;
                    }
                    if tick < 2 {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                unminimized = true;
            }
            if IsIconic(h).as_bool() {
                return Err(WinglideError::PlatformError(format!(
                    "window {hwnd:#x} is minimized; refusing off-screen iconic bounds"
                )));
            }
            let mut wr = RECT::default();
            GetWindowRect(h, &mut wr)
                .map_err(|e| com_err(&format!("GetWindowRect({hwnd:#x})"), e))?;
            if IsIconic(h).as_bool() {
                return Err(WinglideError::PlatformError(format!(
                    "window {hwnd:#x} re-minimized during GetWindowRect; refusing iconic bounds"
                )));
            }
            let w = (wr.right - wr.left).max(0) as u32;
            let hgt = (wr.bottom - wr.top).max(0) as u32;
            if w == 0 || hgt == 0 || w > 16_384 || hgt > 16_384 {
                return Err(WinglideError::PlatformError(format!(
                    "window {hwnd:#x} has unusable bounds {w}x{hgt} for background capture"
                )));
            }
            Ok(CaptureBounds {
                rect: Rect::new(wr.left, wr.top, w, hgt),
                unminimized,
                minimized: false,
            })
        }
    }

    /// `PrintWindow` into a top-down 32-bit DIB. `Ok(None)` when both `PW_RENDERFULLCONTENT` and
    /// the legacy flag set are refused by the window.
    unsafe fn print_window_rgba(hwnd: u64, width: u32, height: u32) -> WinglideResult<Option<RgbaImage>> {
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
            SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC,
            HGDIOBJ,
        };
        #[link(name = "user32")]
        extern "system" {
            fn PrintWindow(hwnd: isize, hdc_blt: isize, flags: u32) -> i32;
        }
        const PW_RENDERFULLCONTENT: u32 = 0x2;

        struct GdiScope {
            hdc_screen: HDC,
            hdc_mem: HDC,
            hbmp: HBITMAP,
            old_obj: HGDIOBJ,
        }
        impl Drop for GdiScope {
            fn drop(&mut self) {
                unsafe {
                    if !self.hdc_mem.is_invalid() {
                        if !self.old_obj.is_invalid() {
                            SelectObject(self.hdc_mem, self.old_obj);
                        }
                        let _ = DeleteDC(self.hdc_mem);
                    }
                    if !self.hbmp.is_invalid() {
                        let _ = DeleteObject(self.hbmp);
                    }
                    if !self.hdc_screen.is_invalid() {
                        ReleaseDC(None, self.hdc_screen);
                    }
                }
            }
        }

        let hdc_screen = GetDC(None);
        if hdc_screen.is_invalid() {
            return Err(WinglideError::PlatformError("GetDC(None) failed".into()));
        }
        let mut scope = GdiScope {
            hdc_screen,
            hdc_mem: HDC::default(),
            hbmp: HBITMAP::default(),
            old_obj: HGDIOBJ::default(),
        };
        scope.hdc_mem = CreateCompatibleDC(hdc_screen);
        if scope.hdc_mem.is_invalid() {
            return Err(WinglideError::PlatformError("CreateCompatibleDC failed".into()));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        scope.hbmp = CreateDIBSection(scope.hdc_mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| com_err("CreateDIBSection", e))?;
        if bits.is_null() {
            return Err(WinglideError::PlatformError(
                "CreateDIBSection returned no pixel buffer".into(),
            ));
        }
        scope.old_obj = SelectObject(scope.hdc_mem, scope.hbmp);

        let hwnd_raw = hwnd as isize;
        let hdc_raw = scope.hdc_mem.0 as isize;
        if PrintWindow(hwnd_raw, hdc_raw, PW_RENDERFULLCONTENT) == 0
            && PrintWindow(hwnd_raw, hdc_raw, 0) == 0
        {
            return Ok(None);
        }
        let byte_len = (width as usize) * (height as usize) * 4;
        let mut buf = std::slice::from_raw_parts(bits as *const u8, byte_len).to_vec();
        // BGRA -> RGBA with opaque alpha (GDI leaves the reserved byte undefined).
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        RgbaImage::from_raw(width, height, buf)
            .map(Some)
            .ok_or_else(|| WinglideError::PlatformError("RgbaImage::from_raw failed".into()))
    }

    pub(super) fn query_process_image_path_win32(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(handle);
            if ok && len > 0 {
                Some(String::from_utf16_lossy(&buf[..len as usize]))
            } else {
                None
            }
        }
    }

    /// Event-driven single-window Windows Graphics Capture (`WGC`) fallback for hardware-accelerated
    /// / WinUI 3 / Electron windows whose off-screen `PrintWindow` frame is blank.
    /// Waits for `FrameArrived` while retaining the standard Windows capture indicator.
    fn capture_window_wgc_rgba(hwnd: u64) -> Option<RgbaImage> {
        use windows::core::{IInspectable, Interface};
        use windows::Foundation::TypedEventHandler;
        use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
        use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
        use windows::Graphics::DirectX::DirectXPixelFormat;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
            D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
            D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        };
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;
        use windows::Win32::System::WinRT::Direct3D11::{
            CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
        };
        use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
        use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

        struct RoGuard(bool);
        impl Drop for RoGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe {
                        RoUninitialize();
                    }
                }
            }
        }

        let ro_ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED).is_ok() };
        let _ro_guard = RoGuard(ro_ok);

        let mut d3d_dev: Option<ID3D11Device> = None;
        let mut d3d_ctx: Option<ID3D11DeviceContext> = None;
        let feature_levels = [D3D_FEATURE_LEVEL_11_0];
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d_dev),
                None,
                Some(&mut d3d_ctx),
            )
            .ok()?;
        }
        let d3d_dev = d3d_dev?;
        let d3d_ctx = d3d_ctx?;
        let dxgi_dev: IDXGIDevice = d3d_dev.cast().ok()?;
        let winrt_dev_inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_dev).ok()? };
        let winrt_dev: IDirect3DDevice = winrt_dev_inspectable.cast().ok()?;

        let interop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().ok()?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForWindow(hwnd_of(hwnd)).ok()? };
        let size = item.Size().ok()?;
        if size.Width <= 0 || size.Height <= 0 {
            return None;
        }

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_dev,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            size,
        )
        .ok()?;
        let session = frame_pool.CreateCaptureSession(&item).ok()?;
        let _ = session.SetIsCursorCaptureEnabled(false);

        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |_, _| {
                let _ = tx.try_send(());
                Ok(())
            },
        );
        let token = frame_pool.FrameArrived(&handler).ok()?;
        if session.StartCapture().is_err() {
            let _ = frame_pool.RemoveFrameArrived(token);
            let _ = session.Close();
            let _ = frame_pool.Close();
            return None;
        }

        let arrived = rx.recv_timeout(Duration::from_millis(750)).is_ok();
        let frame_opt = if arrived {
            frame_pool.TryGetNextFrame().ok()
        } else {
            None
        };
        let _ = frame_pool.RemoveFrameArrived(token);
        let _ = session.Close();

        let result = frame_opt.and_then(|frame| {
            let surface = frame.Surface().ok()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast().ok()?;
            let tex: ID3D11Texture2D = unsafe { access.GetInterface().ok()? };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };
            let w = desc.Width;
            let h = desc.Height;
            if w == 0 || h == 0 {
                return None;
            }
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: desc.SampleDesc,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            unsafe {
                d3d_dev
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .ok()?;
            }
            let staging = staging?;
            unsafe {
                d3d_ctx.CopyResource(&staging, &tex);
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                d3d_ctx
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .ok()?;
            }
            let row_pitch = mapped.RowPitch as usize;
            let row_bytes = (w as usize) * 4;
            let mut rgba = vec![0u8; row_bytes * (h as usize)];
            if !mapped.pData.is_null() && row_pitch >= row_bytes {
                let src_base = mapped.pData as *const u8;
                for y in 0..(h as usize) {
                    let src = unsafe { std::slice::from_raw_parts(src_base.add(y * row_pitch), row_bytes) };
                    let dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = 255;
                    }
                }
            }
            unsafe {
                d3d_ctx.Unmap(&staging, 0);
            }
            let _ = frame.Close();
            RgbaImage::from_raw(w, h, rgba)
        });

        let _ = frame_pool.Close();
        result
    }

    pub(super) fn capture_window_background(hwnd: u64, allow_unminimize: bool) -> WinglideResult<BgWindowCapture> {
        // `PrintWindow` sends a synchronous `WM_PRINT`; bound it so a window that hangs mid-call
        // cannot stall the caller. Win `try_begin_dispatch` before `capture_bounds` so
        // an abandoned worker never un-minimizes/reorders the window after caller timeout.
        run_bounded("background window capture", BG_WORKER_TIMEOUT_MS, move |gate| {
            gate.try_begin_dispatch()?;
            let bounds = capture_bounds(hwnd, allow_unminimize)?;
            let window_bounds = bounds.rect;
            let unminimized_in_background = bounds.unminimized;
            if bounds.minimized {
                return Ok(BgWindowCapture {
                    image: None,
                    pixel_capture_unavailable: true,
                    window_bounds,
                    unminimized_in_background: false,
                });
            }
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let frame =
                unsafe { print_window_rgba(hwnd, window_bounds.width, window_bounds.height)? };
            let mut image = frame.filter(|img| !is_effectively_blank_frame(img));
            if image.is_none() {
                // Hardware-accelerated / WinUI 3 windows often return blank frames under
                // PrintWindow when occluded; fall back to single-window event-driven WGC.
                image = capture_window_wgc_rgba(hwnd)
                    .filter(|img| !is_effectively_blank_frame(img));
            }
            Ok(BgWindowCapture {
                pixel_capture_unavailable: image.is_none(),
                image,
                window_bounds,
                unminimized_in_background,
            })
        })
    }

    pub(super) fn launch_app_background(
        program: &str,
        args: &str,
        wait_hwnd_ms: u64,
    ) -> WinglideResult<BgLaunchResult> {
        let prev_fg = unsafe { GetForegroundWindow().0 as u64 };
        let manager = WindowManager::new();
        let pre_existing: BTreeSet<u64> = manager
            .list_windows()?
            .into_iter()
            .map(|w| w.hwnd)
            .collect();
        let pid = WindowManager::launch_process_with_show(
            program,
            args,
            false,
            Some(SW_SHOWNOACTIVATE),
        )?;
        let want_stem = exe_basename_stem(program);

        let mut result = BgLaunchResult {
            pid,
            hwnd: None,
            title: None,
            class_name: None,
            self_activation_suppressed: false,
        };
        let deadline = Instant::now() + Duration::from_millis(wait_hwnd_ms.clamp(200, 10_000));
        loop {
            let wins = manager.list_windows().unwrap_or_default();
            // Prefer the spawned pid; otherwise accept a launcher hand-off to a process running
            // the same executable.
            let found = wins
                .iter()
                .filter(|w| !pre_existing.contains(&w.hwnd) && !w.is_minimized)
                .find(|w| pid != 0 && w.pid == pid)
                .or_else(|| {
                    wins.iter()
                        .filter(|w| !pre_existing.contains(&w.hwnd) && !w.is_minimized)
                        .find(|w| {
                            !want_stem.is_empty()
                                && query_process_image_path_win32(w.pid)
                                    .is_some_and(|exe| exe_basename_stem(&exe) == want_stem)
                        })
                });
            if let Some(w) = found {
                result.hwnd = Some(w.hwnd);
                result.title = Some(w.title.clone());
                result.class_name = Some(w.class_name.clone());
                if result.pid == 0 {
                    result.pid = w.pid;
                }
                break;
            }
            if Instant::now() >= deadline {
                return Ok(result);
            }
            std::thread::sleep(Duration::from_millis(60));
        }

        if let Some(new_hwnd) = result.hwnd {
            // Apps often call SetForegroundWindow a few frames after showing their window; watch
            // briefly and hand the foreground straight back to the user each time.
            for _ in 0..5 {
                push_window_to_bottom(new_hwnd);
                let fg_now = unsafe { GetForegroundWindow().0 as u64 };
                if fg_now == new_hwnd && prev_fg != 0 && prev_fg != new_hwnd {
                    if manager.focus_window(prev_fg).unwrap_or(false) {
                        result.self_activation_suppressed = true;
                    }
                }
                std::thread::sleep(Duration::from_millis(60));
            }
        }
        Ok(result)
    }

    // -----------------------------------------------------------------------
    // Bounded worker plumbing
    // -----------------------------------------------------------------------

    /// One-way latch shared by a worker and its waiting caller: the worker must win
    /// `try_begin_dispatch` before any state-changing call, and a caller that timed out first
    /// wins `cancel_before_dispatch`, so an abandoned worker can never act late.
    pub(super) struct DispatchGate {
        state: AtomicU8,
        created: Instant,
        timeout_ms: u64,
        /// Set once a dispatched pattern call outlived `FIRE_WAIT_MS` inside the provider.
        in_flight: AtomicBool,
    }

    impl DispatchGate {
        const PENDING: u8 = 0;
        const DISPATCHED: u8 = 1;
        const CANCELLED: u8 = 2;

        fn new(timeout_ms: u64) -> Self {
            Self {
                state: AtomicU8::new(Self::PENDING),
                created: Instant::now(),
                timeout_ms,
                in_flight: AtomicBool::new(false),
            }
        }

        /// Marks a dispatched call as still executing in the provider, which earns the worker
        /// `BG_IN_FLIGHT_GRACE_MS` on top of its timeout. Returns when waiting for it must stop.
        fn mark_in_flight(&self) -> Instant {
            self.in_flight.store(true, Ordering::Release);
            self.created
                + Duration::from_millis(
                    (self.timeout_ms + BG_IN_FLIGHT_GRACE_MS).saturating_sub(VERIFY_MARGIN_MS),
                )
        }

        fn is_in_flight(&self) -> bool {
            self.in_flight.load(Ordering::Acquire)
        }

        fn try_begin_dispatch(&self) -> WinglideResult<()> {
            match self.state.compare_exchange(
                Self::PENDING,
                Self::DISPATCHED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) | Err(Self::DISPATCHED) => Ok(()),
                Err(_) => Err(WinglideError::Timeout(
                    "background action cancelled before dispatch".into(),
                )),
            }
        }

        fn cancel_before_dispatch(&self) -> bool {
            self.state
                .compare_exchange(
                    Self::PENDING,
                    Self::CANCELLED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        }
    }

    fn run_bounded<T, F>(label: &str, timeout_ms: u64, work: F) -> WinglideResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&DispatchGate) -> WinglideResult<T> + Send + 'static,
    {
        let gate = Arc::new(DispatchGate::new(timeout_ms));
        let gate_worker = Arc::clone(&gate);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(work(&gate_worker));
        });
        let first_wait = rx.recv_timeout(Duration::from_millis(timeout_ms));
        let outcome = match first_wait {
            Err(mpsc::RecvTimeoutError::Timeout) if gate.is_in_flight() => {
                rx.recv_timeout(Duration::from_millis(BG_IN_FLIGHT_GRACE_MS))
            }
            other => other,
        };
        match outcome {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if gate.cancel_before_dispatch() {
                    Err(WinglideError::Timeout(format!(
                        "{label} timed out after {timeout_ms}ms before dispatch (target busy or hung); nothing was sent"
                    )))
                } else {
                    Err(WinglideError::Timeout(format!(
                        "{label} was dispatched but verification did not finish within {timeout_ms}ms; capture a fresh winglide_snapshot before retrying"
                    )))
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(WinglideError::PlatformError(format!(
                "{label} worker thread panicked"
            ))),
        }
    }

    /// Background actions must leave the user's foreground window alone, but a provider may
    /// activate its own window while handling a pattern call. The sentinel remembers the
    /// foreground before the action and, if a window of the target's process took it, pushes
    /// the target back behind and hands the foreground straight back to the user.
    struct ForegroundSentinel {
        target_hwnd: u64,
        target_pid: u32,
        prev_fg: u64,
    }

    impl ForegroundSentinel {
        fn arm(target_hwnd: u64) -> Self {
            Self {
                target_hwnd,
                target_pid: window_pid(target_hwnd),
                prev_fg: unsafe { GetForegroundWindow().0 as u64 },
            }
        }

        /// `true` when the target had taken the foreground and it was given back.
        fn restore_if_stolen(&self) -> bool {
            let now = unsafe { GetForegroundWindow().0 as u64 };
            // Nothing to restore when the foreground is unchanged, was already the target's own
            // process, or moved somewhere else (the user switched windows themselves).
            if now == self.prev_fg
                || self.prev_fg == 0
                || self.target_pid == 0
                || window_pid(self.prev_fg) == self.target_pid
                || window_pid(now) != self.target_pid
                || !is_live_window(self.prev_fg)
            {
                return false;
            }
            let restored = WindowManager::new()
                .focus_window(self.prev_fg)
                .unwrap_or(false);
            place_window_behind(self.target_hwnd, self.prev_fg);
            restored
        }

        /// Restores the foreground if needed and records that fact on a verified outcome.
        fn finish(&self, res: WinglideResult<BgActionOutcome>) -> WinglideResult<BgActionOutcome> {
            const NOTE: &str =
                "; target activated itself during the action and the user's foreground window was restored";
            let restored = self.restore_if_stolen();
            match res {
                Ok(BgActionOutcome::Verified {
                    pattern_used,
                    verification,
                    detail,
                    post_value,
                    read_only,
                }) if restored => Ok(BgActionOutcome::Verified {
                    pattern_used,
                    verification,
                    detail: format!("{detail}{NOTE}"),
                    post_value,
                    read_only,
                }),
                other => other,
            }
        }
    }

    /// Carries a COM interface into a helper thread. UIA client objects created from an MTA are
    /// free-threaded, and every thread that touches them enters the MTA first.
    struct MtaShared<T>(T);
    unsafe impl<T> Send for MtaShared<T> {}

    enum FireResult {
        Completed,
        Failed(String),
        StillPending,
    }

    /// A pattern call running on a helper thread, so a provider that blocks inside it (a Win32
    /// `Invoke` that opens a modal dialog returns only once that dialog closes) cannot stall the
    /// worker.
    struct FiredCall(mpsc::Receiver<Result<(), String>>);

    impl FiredCall {
        fn start<T, F>(pattern: T, call: F) -> Self
        where
            T: 'static,
            F: FnOnce(&T) -> windows::core::Result<()> + Send + 'static,
        {
            let shared = MtaShared(pattern);
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let res = unsafe {
                    match ComApartmentGuard::enter_mta() {
                        Some(_com) => {
                            // Bind `shared` inside the `Some(_com)` scope so `IUnknown::Release()`
                            // always runs while COM is initialized (both on normal return and panic
                            // unwind), strictly before `_com` calls `CoUninitialize()`.
                            let shared = shared;
                            let out = call(&shared.0).map_err(|e| e.to_string());
                            drop(shared);
                            out
                        }
                        None => {
                            // Never invoke `IUnknown::Release()` without an initialized apartment.
                            std::mem::forget(shared);
                            Err("CoInitializeEx(COINIT_MULTITHREADED) failed".to_string())
                        }
                    }
                };
                let _ = tx.send(res);
            });
            Self(rx)
        }

        /// Waits up to `wait_ms` for the call to return.
        fn wait(&self, wait_ms: u64) -> FireResult {
            match self.0.recv_timeout(Duration::from_millis(wait_ms)) {
                Ok(Ok(())) => FireResult::Completed,
                Ok(Err(e)) => FireResult::Failed(e),
                Err(mpsc::RecvTimeoutError::Timeout) => FireResult::StillPending,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    FireResult::Failed("pattern call thread ended without a result".into())
                }
            }
        }

        /// Waits `FIRE_WAIT_MS`; if the call is still executing, returns how long its effect may
        /// keep being awaited (the in-flight grace), else `quick_ms`.
        fn settle(&self, gate: &DispatchGate, quick_ms: u64) -> (FireResult, u64) {
            match self.wait(FIRE_WAIT_MS) {
                FireResult::StillPending => {
                    let until = gate.mark_in_flight();
                    let left = until.saturating_duration_since(Instant::now()).as_millis() as u64;
                    (FireResult::StillPending, left.max(quick_ms))
                }
                other => (other, quick_ms),
            }
        }
    }

    struct UiaSession {
        automation: IUIAutomation,
        _com: ComApartmentGuard,
    }

    impl UiaSession {
        unsafe fn open() -> WinglideResult<Self> {
            let com = ComApartmentGuard::enter_mta().ok_or_else(|| {
                WinglideError::PlatformError("CoInitializeEx(COINIT_MULTITHREADED) failed".into())
            })?;
            let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_ALL)
                .map_err(|e| com_err("CoCreateInstance(CUIAutomation)", e))?;
            Ok(Self {
                automation,
                _com: com,
            })
        }

        unsafe fn window_root(&self, hwnd: u64) -> WinglideResult<IUIAutomationElement> {
            ensure_responsive_window(hwnd)?;
            self.automation
                .ElementFromHandle(hwnd_of(hwnd))
                .map_err(|e| com_err(&format!("ElementFromHandle({hwnd:#x})"), e))
        }
    }

    // -----------------------------------------------------------------------
    // Live element re-acquisition
    // -----------------------------------------------------------------------

    struct LiveNode {
        elem: IUIAutomationElement,
        control_type: i32,
        name: String,
        automation_id: String,
        bounds: Rect,
        enabled: bool,
        runtime_id: Vec<i32>,
    }

    /// All control-view descendants of `root` with identity properties read from a single
    /// `FindAllBuildCache` round-trip.
    unsafe fn collect_live_nodes(
        session: &UiaSession,
        root: &IUIAutomationElement,
    ) -> WinglideResult<Vec<LiveNode>> {
        let cond = session
            .automation
            .ControlViewCondition()
            .map_err(|e| com_err("UIA ControlViewCondition", e))?;
        let req = session
            .automation
            .CreateCacheRequest()
            .map_err(|e| com_err("UIA CreateCacheRequest", e))?;
        for prop in [
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_RUNTIME_ID_PROP,
        ] {
            req.AddProperty(prop)
                .map_err(|e| com_err("UIA CacheRequest.AddProperty", e))?;
        }
        let all = root
            .FindAllBuildCache(TreeScope_Descendants, &cond, &req)
            .map_err(|e| com_err("UIA FindAllBuildCache", e))?;
        let count = all
            .Length()
            .map_err(|e| com_err("UIA ElementArray.Length", e))?
            .max(0);
        let mut nodes = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(elem) = all.GetElement(i) else {
                continue;
            };
            let br = elem.CachedBoundingRectangle().unwrap_or_default();
            let mut runtime_id = elem
                .GetCachedPropertyValue(UIA_RUNTIME_ID_PROP)
                .map(|v| variant_i32_array(&v))
                .unwrap_or_default();
            if runtime_id.is_empty() {
                runtime_id = uia_element_runtime_id(&elem);
            }
            nodes.push(LiveNode {
                control_type: elem.CachedControlType().map(|c| c.0).unwrap_or(0),
                name: elem.CachedName().map(|s| s.to_string()).unwrap_or_default(),
                automation_id: elem
                    .CachedAutomationId()
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
                bounds: Rect::new(
                    br.left,
                    br.top,
                    (br.right - br.left).max(0) as u32,
                    (br.bottom - br.top).max(0) as u32,
                ),
                enabled: elem.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false),
                runtime_id,
                elem,
            });
        }
        Ok(nodes)
    }

    fn describe_tag(tag: &SomTag) -> String {
        format!("tag_id {} ({} {:?})", tag.tag_id, tag.control_type, tag.name)
    }

    /// Re-acquires the live element for `expected_tag` inside `target_hwnd`:
    /// 1. exact UIA runtime-id match, else
    /// 2. the unique enabled descendant with the same role and `(automation_id, name)` (or the
    ///    one still anchored at the snapshot rect when several share that identity).
    ///
    /// `Err(ActionNoEffect)` when the control is gone; `Ok(Err(NeedsForegroundFallback))` when it
    /// cannot be resolved uniquely.
    unsafe fn locate_live_element(
        session: &UiaSession,
        target_hwnd: u64,
        ident: &TagNativeIdentity,
        expected_tag: &SomTag,
    ) -> WinglideResult<Result<IUIAutomationElement, BgActionOutcome>> {
        let root = session.window_root(target_hwnd)?;
        let nodes = collect_live_nodes(session, &root)?;

        if !ident.uia_runtime_id.is_empty() {
            if let Some(hit) = nodes.iter().find(|n| n.runtime_id == ident.uia_runtime_id) {
                return Ok(Ok(hit.elem.clone()));
            }
        }

        let want_role = canonical_control_role(&expected_tag.control_type);
        let want_name = collapse_ws_lower(&expected_tag.name);
        let want_aid = ident.automation_id.trim();
        let ident_hwnd = ident.win32_hwnd.unwrap_or(0);

        let anchored_rect = |bounds: &Rect| {
            bounds.max_edge_delta(&expected_tag.target_rect) <= 4
                || bounds.iou(&expected_tag.target_rect) >= 0.55
        };
        let match_in_nodes = |pool: &[LiveNode]| -> Option<Result<IUIAutomationElement, BgActionOutcome>> {
            if !ident.uia_runtime_id.is_empty() {
                if let Some(hit) = pool.iter().find(|n| n.runtime_id == ident.uia_runtime_id) {
                    return Some(Ok(hit.elem.clone()));
                }
            }
            let matches: Vec<&LiveNode> = pool
                .iter()
                .filter(|n| {
                    if !n.enabled || n.bounds.width < 2 || n.bounds.height < 2 {
                        return false;
                    }
                    if canonical_control_role(uia_control_type_name(n.control_type)) != want_role {
                        return false;
                    }
                    if !want_aid.is_empty() {
                        n.automation_id.trim() == want_aid
                            && (want_name.is_empty() || collapse_ws_lower(&n.name) == want_name)
                    } else if !want_name.is_empty() {
                        collapse_ws_lower(&n.name) == want_name
                    } else {
                        anchored_rect(&n.bounds)
                    }
                })
                .collect();
            match matches.len() {
                0 => None,
                1 => Some(Ok(matches[0].elem.clone())),
                _ => {
                    if ident_hwnd != 0 {
                        let exact_hwnd: Vec<&&LiveNode> = matches
                            .iter()
                            .filter(|n| {
                                n.elem
                                    .CurrentNativeWindowHandle()
                                    .map(|h| h.0 as u64 == ident_hwnd)
                                    .unwrap_or(false)
                            })
                            .collect();
                        if exact_hwnd.len() == 1 {
                            return Some(Ok(exact_hwnd[0].elem.clone()));
                        }
                    }
                    let still_anchored: Vec<&&LiveNode> = matches
                        .iter()
                        .filter(|n| anchored_rect(&n.bounds))
                        .collect();
                    if still_anchored.len() == 1 {
                        Some(Ok(still_anchored[0].elem.clone()))
                    } else {
                        Some(Err(BgActionOutcome::needs_foreground(
                            "uia_element_not_uniquely_resolved",
                        )))
                    }
                }
            }
        };

        // Direct child / same-PID popup HWND fallback when the snapshot captured a distinct
        // native Win32 handle outside the main root (or whose runtime-id was absent).
        if ident_hwnd != 0
            && ident_hwnd != target_hwnd
            && is_live_window(ident_hwnd)
            && window_pid(ident_hwnd) == window_pid(target_hwnd)
        {
            if let Ok(elem) = session.automation.ElementFromHandle(hwnd_of(ident_hwnd)) {
                let direct_match = if !ident.uia_runtime_id.is_empty() {
                    uia_element_runtime_id(&elem) == ident.uia_runtime_id
                } else {
                    let enabled_ok = elem.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(false);
                    let role_ok = elem
                        .CurrentControlType()
                        .map(|ct| canonical_control_role(uia_control_type_name(ct.0)) == want_role)
                        .unwrap_or(false);
                    let aid_cur = elem
                        .CurrentAutomationId()
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    let name_cur = elem.CurrentName().map(|s| s.to_string()).unwrap_or_default();
                    let bounds_rect = elem.CurrentBoundingRectangle().ok().map(|br| {
                        Rect::new(
                            br.left,
                            br.top,
                            (br.right - br.left).max(0) as u32,
                            (br.bottom - br.top).max(0) as u32,
                        )
                    });
                    let has_visible_bounds =
                        bounds_rect.is_some_and(|r| r.width >= 2 && r.height >= 2);
                    let identity_ok = if !want_aid.is_empty() {
                        aid_cur.trim() == want_aid
                            && (want_name.is_empty() || collapse_ws_lower(&name_cur) == want_name)
                    } else if !want_name.is_empty() {
                        collapse_ws_lower(&name_cur) == want_name
                    } else {
                        bounds_rect.is_some_and(|r| anchored_rect(&r))
                    };
                    enabled_ok && has_visible_bounds && role_ok && identity_ok
                };
                if direct_match {
                    return Ok(Ok(elem));
                }
                // Otherwise `ident_hwnd` is a same-PID popup container; search its live subtree
                // with the exact same runtime-id and `(role, automation_id, name, anchor)` rules.
                if let Ok(popup_nodes) = collect_live_nodes(session, &elem) {
                    if let Some(found) = match_in_nodes(&popup_nodes) {
                        return Ok(found);
                    }
                }
            }
        }

        match match_in_nodes(&nodes) {
            Some(found) => Ok(found),
            None => Err(WinglideError::ActionNoEffect(format!(
                "{} detached or disappeared from window {target_hwnd:#x}; capture a fresh winglide_snapshot",
                describe_tag(expected_tag)
            ))),
        }
    }

    unsafe fn ensure_enabled(elem: &IUIAutomationElement, what: &str) -> WinglideResult<()> {
        let enabled = elem
            .CurrentIsEnabled()
            .map_err(|e| com_err("UIA CurrentIsEnabled", e))?
            .as_bool();
        if enabled {
            Ok(())
        } else {
            Err(WinglideError::ActionNoEffect(format!(
                "{what} is disabled; nothing was sent"
            )))
        }
    }

    // -----------------------------------------------------------------------
    // Post-effect evidence (anti silent no-op)
    // -----------------------------------------------------------------------

    struct EffectEvidence {
        hwnds: BTreeSet<u64>,
        fingerprint: Option<(i32, u64)>,
        frame: Option<RgbaImage>,
    }

    /// Structural fingerprint of the window's control view: element count plus a hash of role,
    /// name, enabled, toggle, selection and expand state. Values are deliberately excluded so no
    /// field content (including passwords) is ever read for verification.
    unsafe fn uia_tree_fingerprint(session: &UiaSession, hwnd: u64) -> Option<(i32, u64)> {
        if !is_live_window(hwnd) {
            return None;
        }
        let root = session.automation.ElementFromHandle(hwnd_of(hwnd)).ok()?;
        let cond = session.automation.ControlViewCondition().ok()?;
        let req = session.automation.CreateCacheRequest().ok()?;
        const STATE_PROPS: [UIA_PROPERTY_ID; 3] = [
            UIA_PROPERTY_ID(30086), // ToggleToggleState
            UIA_PROPERTY_ID(30079), // SelectionItemIsSelected
            UIA_PROPERTY_ID(30070), // ExpandCollapseExpandCollapseState
        ];
        for prop in [
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_IsEnabledPropertyId,
        ]
        .into_iter()
        .chain(STATE_PROPS)
        {
            req.AddProperty(prop).ok()?;
        }
        let all = root
            .FindAllBuildCache(TreeScope_Descendants, &cond, &req)
            .ok()?;
        let count = all.Length().ok()?.max(0);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for i in 0..count {
            let Ok(elem) = all.GetElement(i) else {
                continue;
            };
            elem.CachedControlType().map(|c| c.0).unwrap_or(0).hash(&mut hasher);
            elem.CachedName()
                .map(|s| s.to_string())
                .unwrap_or_default()
                .hash(&mut hasher);
            elem.CachedIsEnabled()
                .map(|b| b.as_bool())
                .unwrap_or(false)
                .hash(&mut hasher);
            for prop in STATE_PROPS {
                let state = elem
                    .GetCachedPropertyValue(prop)
                    .ok()
                    .and_then(|v| i32::try_from(&v).ok().or_else(|| bool::try_from(&v).ok().map(i32::from)))
                    .unwrap_or(-1);
                state.hash(&mut hasher);
            }
        }
        Some((count, hasher.finish()))
    }

    /// `true` when two same-size frames differ by at least 6 pixels (absolute floor, so small
    /// state changes on large windows still count).
    fn frames_differ(before: &RgbaImage, after: &RgbaImage) -> bool {
        if before.dimensions() != after.dimensions() {
            return true;
        }
        let gate = ActionDiffGate {
            per_pixel_threshold: 8,
            min_changed_ratio: 0.0,
        };
        gate.compare(before, after)
            .is_ok_and(|report| report.changed_pixels >= 6)
    }

    unsafe fn capture_evidence(session: &UiaSession, target_hwnd: u64, pid: u32) -> EffectEvidence {
        let first = capture_window_background(target_hwnd, true)
            .ok()
            .and_then(|cap| cap.image);
        // A window that already repaints on its own (video, spinner) makes pixel deltas
        // meaningless as proof of effect: drop the frame so only structural evidence counts.
        let frame = first.and_then(|a| {
            std::thread::sleep(Duration::from_millis(30));
            let b = capture_window_background(target_hwnd, true).ok()?.image?;
            (!frames_differ(&a, &b)).then_some(b)
        });
        EffectEvidence {
            hwnds: list_same_pid_visible_hwnds(pid).into_iter().collect(),
            fingerprint: uia_tree_fingerprint(session, target_hwnd),
            frame,
        }
    }

    /// Structural post-effects: the target closed, or the process opened / closed a window or
    /// popup. Conclusive even while the provider is still inside the pattern call.
    fn detect_structural_effect(
        target_hwnd: u64,
        pid: u32,
        pre: &EffectEvidence,
    ) -> Option<(&'static str, String)> {
        if !is_live_window(target_hwnd) {
            return Some((
                "target_window_closed",
                format!("window {target_hwnd:#x} closed after the action"),
            ));
        }
        let now_hwnds: BTreeSet<u64> = list_same_pid_visible_hwnds(pid).into_iter().collect();
        if now_hwnds != pre.hwnds {
            let opened = now_hwnds.difference(&pre.hwnds).count();
            let closed = pre.hwnds.difference(&now_hwnds).count();
            return Some((
                "same_pid_window_set_changed",
                format!("{opened} window(s)/popup(s) opened, {closed} closed"),
            ));
        }
        None
    }

    /// Returns `(verification, detail)` for the first real post-effect observed, if any:
    /// structural change, control-tree change, or changed window pixels.
    unsafe fn detect_effect(
        session: &UiaSession,
        target_hwnd: u64,
        pid: u32,
        pre: &EffectEvidence,
    ) -> Option<(&'static str, String)> {
        if let Some(hit) = detect_structural_effect(target_hwnd, pid, pre) {
            return Some(hit);
        }
        if let (Some(before), Some(after)) = (pre.fingerprint, uia_tree_fingerprint(session, target_hwnd)) {
            if before != after {
                return Some((
                    "uia_tree_changed",
                    format!("control tree changed ({} -> {} nodes)", before.0, after.0),
                ));
            }
        }
        if let Some(ref before) = pre.frame {
            if let Some(after) = capture_window_background(target_hwnd, true).ok().and_then(|c| c.image) {
                if frames_differ(before, &after) {
                    return Some(("pixel_diff", "window pixels changed after the action".into()));
                }
            }
        }
        None
    }

    /// Checks for a post-effect after 40 / 80 / 120ms (240ms total).
    unsafe fn poll_effect(
        session: &UiaSession,
        target_hwnd: u64,
        pid: u32,
        pre: &EffectEvidence,
    ) -> Option<(&'static str, String)> {
        for wait_ms in [40u64, 80, 120] {
            std::thread::sleep(Duration::from_millis(wait_ms));
            if let Some(hit) = detect_effect(session, target_hwnd, pid, pre) {
                return Some(hit);
            }
        }
        None
    }

    fn pending_without_effect(pattern: &str) -> WinglideError {
        WinglideError::Timeout(format!(
            "{pattern} call is still pending with no observable effect (target busy); not retried in the foreground to avoid a double action"
        ))
    }

    // -----------------------------------------------------------------------
    // Pattern dispatch
    // -----------------------------------------------------------------------

    /// Polls `read` every 25ms for up to `budget_ms` until it returns `Some`.
    fn poll_until<T>(budget_ms: u64, mut read: impl FnMut() -> Option<T>) -> Option<T> {
        let deadline = Instant::now() + Duration::from_millis(budget_ms);
        loop {
            if let Some(v) = read() {
                return Some(v);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    unsafe fn toggle_verified(
        gate: &DispatchGate,
        pat: IUIAutomationTogglePattern,
    ) -> WinglideResult<BgActionOutcome> {
        let Ok(pre) = pat.CurrentToggleState() else {
            return Ok(BgActionOutcome::needs_foreground("uia_toggle_state_unreadable"));
        };
        gate.try_begin_dispatch()?;
        let (fired, budget_ms) =
            FiredCall::start(pat.clone(), |p| unsafe { p.Toggle() }).settle(gate, 150);
        if let FireResult::Failed(e) = fired {
            return Ok(BgActionOutcome::needs_foreground(format!(
                "uia_toggle_failed: {e}"
            )));
        }
        let post = poll_until(budget_ms, || {
            unsafe { pat.CurrentToggleState() }.ok().filter(|s| *s != pre)
        });
        match (post, fired) {
            (Some(post), _) => Ok(BgActionOutcome::verified(
                "TogglePattern",
                "toggle_state_changed",
                format!("toggle state {} -> {}", pre.0, post.0),
            )),
            (None, FireResult::StillPending) => Err(pending_without_effect("TogglePattern.Toggle")),
            (None, _) => Ok(BgActionOutcome::needs_foreground("uia_toggle_no_state_change")),
        }
    }

    unsafe fn select_verified(
        gate: &DispatchGate,
        pat: IUIAutomationSelectionItemPattern,
    ) -> WinglideResult<BgActionOutcome> {
        let Ok(pre_selected) = pat.CurrentIsSelected() else {
            return Ok(BgActionOutcome::needs_foreground("uia_select_state_unreadable"));
        };
        if pre_selected.as_bool() {
            return Ok(BgActionOutcome::verified(
                "SelectionItemPattern",
                "already_selected",
                "item was already selected; nothing was sent",
            ));
        }
        gate.try_begin_dispatch()?;
        let (fired, budget_ms) =
            FiredCall::start(pat.clone(), |p| unsafe { p.Select() }).settle(gate, 150);
        if let FireResult::Failed(e) = fired {
            return Ok(BgActionOutcome::needs_foreground(format!(
                "uia_select_failed: {e}"
            )));
        }
        let selected = poll_until(budget_ms, || {
            unsafe { pat.CurrentIsSelected() }
                .ok()
                .filter(|b| b.as_bool())
        });
        match (selected, fired) {
            (Some(_), _) => Ok(BgActionOutcome::verified(
                "SelectionItemPattern",
                "selection_state_changed",
                "item is now selected",
            )),
            (None, FireResult::StillPending) => {
                Err(pending_without_effect("SelectionItemPattern.Select"))
            }
            (None, _) => Ok(BgActionOutcome::needs_foreground("uia_select_no_state_change")),
        }
    }

    unsafe fn expand_collapse_verified(
        gate: &DispatchGate,
        pat: IUIAutomationExpandCollapsePattern,
    ) -> WinglideResult<Option<BgActionOutcome>> {
        let Ok(pre) = pat.CurrentExpandCollapseState() else {
            return Ok(None);
        };
        if pre == ExpandCollapseState_LeafNode {
            return Ok(None);
        }
        let expanding = pre == ExpandCollapseState_Collapsed;
        debug_assert!(
            expanding
                || pre == ExpandCollapseState_Expanded
                || pre == ExpandCollapseState_PartiallyExpanded
        );
        gate.try_begin_dispatch()?;
        let (fired, budget_ms) = FiredCall::start(pat.clone(), move |p| unsafe {
            if expanding {
                p.Expand()
            } else {
                p.Collapse()
            }
        })
        .settle(gate, 180);
        if let FireResult::Failed(e) = fired {
            return Ok(Some(BgActionOutcome::needs_foreground(format!(
                "uia_expand_collapse_failed: {e}"
            ))));
        }
        let post = poll_until(budget_ms, || {
            unsafe { pat.CurrentExpandCollapseState() }
                .ok()
                .filter(|s| *s != pre)
        });
        match (post, fired) {
            (Some(post), _) => Ok(Some(BgActionOutcome::verified(
                "ExpandCollapsePattern",
                "expand_state_changed",
                format!("expand state {} -> {}", pre.0, post.0),
            ))),
            (None, FireResult::StillPending) => {
                Err(pending_without_effect("ExpandCollapsePattern"))
            }
            (None, _) => Ok(Some(BgActionOutcome::needs_foreground(
                "uia_expand_collapse_no_change",
            ))),
        }
    }

    /// `InvokePattern` (or `LegacyIAccessible::DoDefaultAction`) with pre/post evidence: a call
    /// that changes nothing observable is reported as `uia_invoke_verified_no_effect`.
    unsafe fn invoke_verified(
        gate: &DispatchGate,
        session: &UiaSession,
        target_hwnd: u64,
        elem: &IUIAutomationElement,
    ) -> WinglideResult<BgActionOutcome> {
        let invoke_pat = elem
            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .ok();
        let legacy_pat = if invoke_pat.is_some() {
            None
        } else {
            elem.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                UIA_LegacyIAccessiblePatternId,
            )
            .ok()
            .filter(|p| {
                p.CurrentDefaultAction()
                    .is_ok_and(|action| !action.to_string().trim().is_empty())
            })
        };
        if invoke_pat.is_none() && legacy_pat.is_none() {
            return Ok(BgActionOutcome::needs_foreground("no_actionable_uia_pattern"));
        }

        let pid = window_pid(target_hwnd);
        let pre = capture_evidence(session, target_hwnd, pid);
        gate.try_begin_dispatch()?;
        let (pattern_used, call) = match (invoke_pat, legacy_pat) {
            (Some(pat), _) => (
                "InvokePattern",
                FiredCall::start(pat, |p| unsafe { p.Invoke() }),
            ),
            (None, Some(pat)) => (
                "LegacyIAccessiblePattern",
                FiredCall::start(pat, |p| unsafe { p.DoDefaultAction() }),
            ),
            (None, None) => unreachable!("checked above that one pattern is present"),
        };
        let mut fired = call.wait(FIRE_WAIT_MS);
        if matches!(fired, FireResult::StillPending) {
            // The provider is still inside the call. Only structural evidence is conclusive now
            // (a modal dialog keeps the call blocked until it closes); a repaint may be nothing
            // more than the button's pressed state, so keep waiting for the call to return.
            let until = gate.mark_in_flight();
            while Instant::now() < until {
                if let Some((verification, detail)) =
                    detect_structural_effect(target_hwnd, pid, &pre)
                {
                    return Ok(BgActionOutcome::verified(pattern_used, verification, detail));
                }
                fired = call.wait(100);
                if !matches!(fired, FireResult::StillPending) {
                    break;
                }
            }
        }
        match fired {
            FireResult::Failed(e) => Ok(BgActionOutcome::needs_foreground(format!(
                "uia_invoke_failed: {e}"
            ))),
            FireResult::StillPending => Err(pending_without_effect(pattern_used)),
            FireResult::Completed => Ok(match poll_effect(session, target_hwnd, pid, &pre) {
                Some((verification, detail)) => {
                    BgActionOutcome::verified(pattern_used, verification, detail)
                }
                None => BgActionOutcome::needs_foreground("uia_invoke_verified_no_effect"),
            }),
        }
    }

    /// Chooses the semantic pattern for a left click on `elem` and verifies its effect.
    unsafe fn dispatch_click_patterns(
        gate: &DispatchGate,
        session: &UiaSession,
        target_hwnd: u64,
        elem: &IUIAutomationElement,
    ) -> WinglideResult<BgActionOutcome> {
        let ct = elem.CurrentControlType().map(|c| c.0).unwrap_or(0);
        // CheckBox / toggle Button / checkable MenuItem.
        if matches!(ct, 50002 | 50000 | 50011) {
            if let Ok(pat) =
                elem.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            {
                return toggle_verified(gate, pat);
            }
        }
        // RadioButton / TabItem / ListItem / TreeItem.
        if matches!(ct, 50013 | 50019 | 50007 | 50024) {
            if let Ok(pat) = elem.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                UIA_SelectionItemPatternId,
            ) {
                return select_verified(gate, pat);
            }
        }
        // ComboBox / SplitButton / TreeItem / sub-menu MenuItem.
        if matches!(ct, 50003 | 50031 | 50024 | 50011) {
            if let Ok(pat) = elem.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            ) {
                if let Some(outcome) = expand_collapse_verified(gate, pat)? {
                    return Ok(outcome);
                }
            }
        }
        invoke_verified(gate, session, target_hwnd, elem)
    }

    pub(super) fn bg_click_element(
        target_hwnd: u64,
        ident: TagNativeIdentity,
        tag: SomTag,
    ) -> WinglideResult<BgActionOutcome> {
        let sentinel = ForegroundSentinel::arm(target_hwnd);
        sentinel.finish(run_bounded(
            "UIA background click",
            BG_WORKER_TIMEOUT_MS,
            move |gate| unsafe {
                let session = UiaSession::open()?;
                let elem = match locate_live_element(&session, target_hwnd, &ident, &tag)? {
                    Ok(e) => e,
                    Err(outcome) => return Ok(outcome),
                };
                ensure_enabled(&elem, &describe_tag(&tag))?;
                dispatch_click_patterns(gate, &session, target_hwnd, &elem)
            },
        ))
    }

    // -----------------------------------------------------------------------
    // Native menu-path traversal
    // -----------------------------------------------------------------------

    enum MenuStep {
        Expanded,
        Final(BgActionOutcome),
    }

    /// `MenuItem` descendants of `root` whose caption matches `segment`.
    unsafe fn find_menu_items(
        session: &UiaSession,
        root: &IUIAutomationElement,
        segment: &str,
    ) -> Vec<IUIAutomationElement> {
        let Ok(cond) = session.automation.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &VARIANT::from(UIA_MENU_ITEM_CONTROL_TYPE),
        ) else {
            return Vec::new();
        };
        let Ok(req) = session.automation.CreateCacheRequest() else {
            return Vec::new();
        };
        if req.AddProperty(UIA_NamePropertyId).is_err() {
            return Vec::new();
        }
        let Ok(all) = root.FindAllBuildCache(TreeScope_Descendants, &cond, &req) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for i in 0..all.Length().unwrap_or(0).max(0) {
            let Ok(elem) = all.GetElement(i) else {
                continue;
            };
            let name = elem.CachedName().map(|s| s.to_string()).unwrap_or_default();
            if menu_segment_matches(&name, segment) {
                out.push(elem);
            }
        }
        out
    }

    /// Locates `segment` in the popups this traversal opened (front-to-back), then in the target
    /// window itself. `Err(reason)` when it is missing or ambiguous within the first root that
    /// contains it.
    unsafe fn locate_menu_segment(
        session: &UiaSession,
        target_hwnd: u64,
        pid: u32,
        baseline_hwnds: &BTreeSet<u64>,
        segment: &str,
    ) -> Result<IUIAutomationElement, String> {
        let mut roots: Vec<u64> = list_same_pid_visible_hwnds(pid)
            .into_iter()
            .filter(|h| *h != target_hwnd && !baseline_hwnds.contains(h))
            .collect();
        // Native `#32768` popup menus first, then any other popup opened since traversal began.
        roots.sort_by_key(|h| window_class_name(*h) != "#32768");
        roots.push(target_hwnd);
        for root_hwnd in roots {
            let Ok(root) = session.automation.ElementFromHandle(hwnd_of(root_hwnd)) else {
                continue;
            };
            let mut hits = find_menu_items(session, &root, segment);
            match hits.len() {
                0 => continue,
                1 => return Ok(hits.remove(0)),
                n => return Err(format!("menu_segment_ambiguous: {segment:?} matched {n} items")),
            }
        }
        Err(format!("menu_segment_not_found: {segment:?}"))
    }

    unsafe fn menu_segment_step(
        gate: &DispatchGate,
        target_hwnd: u64,
        baseline_hwnds: &BTreeSet<u64>,
        segment: &str,
        is_final: bool,
    ) -> WinglideResult<Result<MenuStep, String>> {
        let session = UiaSession::open()?;
        ensure_responsive_window(target_hwnd)?;
        let pid = window_pid(target_hwnd);
        let elem = match locate_menu_segment(&session, target_hwnd, pid, baseline_hwnds, segment) {
            Ok(e) => e,
            Err(reason) => return Ok(Err(reason)),
        };
        ensure_enabled(&elem, &format!("menu item {segment:?}"))?;
        if is_final {
            return dispatch_click_patterns(gate, &session, target_hwnd, &elem)
                .map(|outcome| Ok(MenuStep::Final(outcome)));
        }

        let hwnds_before: BTreeSet<u64> = list_same_pid_visible_hwnds(pid).into_iter().collect();
        let expand_pat = elem
            .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
            .ok();
        let already_expanded = expand_pat.as_ref().is_some_and(|p| {
            p.CurrentExpandCollapseState()
                .is_ok_and(|s| s == ExpandCollapseState_Expanded)
        });
        let mut open_budget_ms = 400;
        if !already_expanded {
            gate.try_begin_dispatch()?;
            let call = if let Some(pat) = expand_pat.clone() {
                FiredCall::start(pat, |p| unsafe { p.Expand() })
            } else if let Ok(pat) =
                elem.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            {
                FiredCall::start(pat, |p| unsafe { p.Invoke() })
            } else if let Ok(pat) = elem
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                    UIA_LegacyIAccessiblePatternId,
                )
            {
                FiredCall::start(pat, |p| unsafe { p.DoDefaultAction() })
            } else {
                return Ok(Err(format!("menu_segment_not_expandable: {segment:?}")));
            };
            let (fired, budget_ms) = call.settle(gate, 400);
            if let FireResult::Failed(e) = fired {
                return Ok(Err(format!("menu_segment_expand_failed: {segment:?}: {e}")));
            }
            open_budget_ms = budget_ms;
        }
        let child_cond = session
            .automation
            .CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_MENU_ITEM_CONTROL_TYPE),
            )
            .map_err(|e| com_err("UIA CreatePropertyCondition", e))?;
        // Wait (400ms, or the in-flight grace of a still-executing call) for the submenu: a new
        // same-pid popup, the expanded state, or child items.
        let opened = already_expanded
            || poll_until(open_budget_ms, || {
                let now: BTreeSet<u64> = list_same_pid_visible_hwnds(pid).into_iter().collect();
                let popup_opened = now.difference(&hwnds_before).next().is_some();
                let state_expanded = expand_pat.as_ref().is_some_and(|p| {
                    unsafe { p.CurrentExpandCollapseState() }
                        .is_ok_and(|s| s == ExpandCollapseState_Expanded)
                });
                let has_children =
                    unsafe { elem.FindFirst(TreeScope_Children, &child_cond) }.is_ok();
                (popup_opened || state_expanded || has_children).then_some(())
            })
            .is_some();
        if opened {
            Ok(Ok(MenuStep::Expanded))
        } else {
            Ok(Err(format!("menu_segment_expand_no_effect: {segment:?}")))
        }
    }

    /// Best-effort collapse of the root menu after a failed traversal so the app is not left in
    /// menu mode behind the user's back.
    fn collapse_menu_root(target_hwnd: u64, baseline_hwnds: BTreeSet<u64>, root_segment: String) {
        let _ = run_bounded("menu collapse", 1000, move |gate| unsafe {
            let session = UiaSession::open()?;
            let pid = window_pid(target_hwnd);
            let Ok(elem) =
                locate_menu_segment(&session, target_hwnd, pid, &baseline_hwnds, &root_segment)
            else {
                return Ok(());
            };
            if let Ok(pat) = elem.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            ) {
                if pat
                    .CurrentExpandCollapseState()
                    .is_ok_and(|s| s != ExpandCollapseState_Collapsed)
                {
                    gate.try_begin_dispatch()?;
                    let _ = FiredCall::start(pat, |p| p.Collapse()).wait(FIRE_WAIT_MS);
                }
            }
            Ok(())
        });
    }

    pub(super) fn bg_invoke_menu_path(
        target_hwnd: u64,
        segments: Vec<String>,
    ) -> WinglideResult<BgActionOutcome> {
        let sentinel = ForegroundSentinel::arm(target_hwnd);
        sentinel.finish(invoke_menu_path_segments(target_hwnd, segments))
    }

    fn invoke_menu_path_segments(
        target_hwnd: u64,
        segments: Vec<String>,
    ) -> WinglideResult<BgActionOutcome> {
        ensure_responsive_window(target_hwnd)?;
        let pid = window_pid(target_hwnd);
        let baseline_hwnds: BTreeSet<u64> =
            list_same_pid_visible_hwnds(pid).into_iter().collect();
        let last_idx = segments.len() - 1;
        for (idx, segment) in segments.iter().enumerate() {
            let is_final = idx == last_idx;
            let seg = segment.clone();
            let baseline = baseline_hwnds.clone();
            // One bounded worker per segment keeps every COM round-trip under the worker cap.
            let step = run_bounded(
                "UIA background menu traversal",
                BG_WORKER_TIMEOUT_MS,
                move |gate| unsafe { menu_segment_step(gate, target_hwnd, &baseline, &seg, is_final) },
            );
            let step = match step {
                Ok(step) => step,
                Err(e) => {
                    if idx > 0 {
                        collapse_menu_root(target_hwnd, baseline_hwnds.clone(), segments[0].clone());
                    }
                    return Err(e);
                }
            };
            match step {
                Ok(MenuStep::Expanded) => continue,
                Ok(MenuStep::Final(outcome)) => {
                    if matches!(outcome, BgActionOutcome::NeedsForegroundFallback { .. }) && idx > 0 {
                        collapse_menu_root(target_hwnd, baseline_hwnds.clone(), segments[0].clone());
                    }
                    return Ok(outcome);
                }
                Err(reason) => {
                    if idx > 0 {
                        collapse_menu_root(target_hwnd, baseline_hwnds.clone(), segments[0].clone());
                    }
                    return Ok(BgActionOutcome::needs_foreground(reason));
                }
            }
        }
        Ok(BgActionOutcome::needs_foreground("menu_path_incomplete"))
    }

    // -----------------------------------------------------------------------
    // Background text input
    // -----------------------------------------------------------------------

    fn send_message_timeout(hwnd: HWND, msg: u32, wparam: usize, lparam: isize) -> Option<usize> {
        let mut result: usize = 0;
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd,
                msg,
                WPARAM(wparam),
                LPARAM(lparam),
                SMTO_ABORTIFHUNG,
                250,
                Some(&mut result),
            )
        };
        (ok.0 != 0).then_some(result)
    }

    fn win32_edit_text(hwnd: HWND) -> Option<String> {
        let len = send_message_timeout(hwnd, WM_GETTEXTLENGTH, 0, 0).filter(|l| *l <= 262_144)?;
        let mut buf: Vec<u16> = vec![0u16; len + 1];
        let copied = send_message_timeout(hwnd, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize)?;
        Some(String::from_utf16_lossy(&buf[..copied.min(len)]))
    }

    fn win32_set_edit_text(hwnd: HWND, text: &str) -> bool {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        send_message_timeout(hwnd, WM_SETTEXT, 0, wide.as_ptr() as isize).is_some_and(|r| r != 0)
    }

    struct EditTarget {
        elem: IUIAutomationElement,
        /// The control's own Win32 `HWND` (0 for windowless WPF / WinUI / Qt controls).
        child_hwnd: u64,
        is_win32_edit: bool,
        is_password: bool,
    }

    unsafe fn classify_edit_target(elem: IUIAutomationElement, target_hwnd: u64) -> EditTarget {
        let class_lc = elem
            .CurrentClassName()
            .map(|s| s.to_string().to_ascii_lowercase())
            .unwrap_or_default();
        let native = elem
            .CurrentNativeWindowHandle()
            .map(|h| h.0 as u64)
            .unwrap_or(0);
        let child_hwnd = if native != 0 && native != target_hwnd && is_live_window(native) {
            native
        } else {
            0
        };
        let is_win32_edit = child_hwnd != 0 && (class_lc == "edit" || class_lc.starts_with("richedit"));
        // Fail closed: an unreadable IsPassword property is treated as a password field.
        let mut is_password = elem.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true)
            || class_lc.contains("password");
        if !is_password && is_win32_edit {
            let h = hwnd_of(child_hwnd);
            let style = GetWindowLongW(h, GWL_STYLE) as u32;
            // EM_GETPASSWORDCHAR (0x00D2) catches runtime masks set without ES_PASSWORD.
            is_password = (style & (ES_PASSWORD as u32)) != 0
                || send_message_timeout(h, 0x00D2, 0, 0).is_some_and(|c| c != 0);
        }
        EditTarget {
            elem,
            child_hwnd,
            is_win32_edit,
            is_password,
        }
    }

    /// Posts Enter to the control's own `HWND` and requires an observable effect. Global
    /// `SendInput(VK_RETURN)` is never used here: it would land in the user's foreground window.
    unsafe fn submit_enter_verified(
        gate: &DispatchGate,
        session: &UiaSession,
        target_hwnd: u64,
        target: &EditTarget,
        written: BgActionOutcome,
    ) -> WinglideResult<BgActionOutcome> {
        let enter_fallback_reason = "bg_submit_enter_requires_foreground";
        if target.child_hwnd == 0 {
            return Ok(BgActionOutcome::needs_foreground(enter_fallback_reason));
        }
        const VK_RETURN: usize = 0x0D;
        let child = hwnd_of(target.child_hwnd);
        let pid = window_pid(target_hwnd);
        let pre = capture_evidence(session, target_hwnd, pid);
        let pre_len = send_message_timeout(child, WM_GETTEXTLENGTH, 0, 0);
        gate.try_begin_dispatch()?;
        let posted = PostMessageW(child, WM_KEYDOWN, WPARAM(VK_RETURN), LPARAM(0x001C_0001)).is_ok()
            && PostMessageW(
                child,
                WM_KEYUP,
                WPARAM(VK_RETURN),
                LPARAM(0xC01C_0001_u32 as i32 as isize),
            )
            .is_ok();
        if !posted {
            return Ok(BgActionOutcome::needs_foreground(enter_fallback_reason));
        }
        let mut effect = None;
        for wait_ms in [40u64, 80, 120] {
            std::thread::sleep(Duration::from_millis(wait_ms));
            // Text length (never the text itself) shows a submit that cleared the field.
            // Require both pre and post queries to succeed so a transient SendMessageTimeout
            // failure (`None`) is never mistaken for a real text-length change.
            let now_len = send_message_timeout(child, WM_GETTEXTLENGTH, 0, 0);
            if is_live_window(target.child_hwnd)
                && matches!((pre_len, now_len), (Some(before), Some(after)) if before != after)
            {
                effect = Some(("value_changed_after_enter", "field length changed after Enter".to_string()));
                break;
            }
            if let Some(hit) = detect_effect(session, target_hwnd, pid, &pre) {
                effect = Some((hit.0, hit.1));
                break;
            }
        }
        let Some((verification, effect_detail)) = effect else {
            return Ok(BgActionOutcome::needs_foreground(enter_fallback_reason));
        };
        Ok(match written {
            BgActionOutcome::Verified {
                pattern_used,
                detail,
                read_only,
                ..
            } => BgActionOutcome::Verified {
                pattern_used,
                verification: format!("value_readback_match+enter:{verification}"),
                detail: format!("{detail}; Enter posted to control: {effect_detail}"),
                // The field may have been cleared by the submit; do not echo a stale value.
                post_value: None,
                read_only,
            },
            other => other,
        })
    }

    /// Writes `text` into `target` without focusing it. A control with its own Win32 Edit /
    /// RichEdit `HWND` is written with `WM_SETTEXT`: the UIA proxy's `ValuePattern.SetValue` for
    /// those classes focuses the control first, which activates the whole window. Windowless
    /// controls (WPF / WinUI / Qt) go through `ValuePattern`.
    unsafe fn write_text(
        gate: &DispatchGate,
        target: &EditTarget,
        text: &str,
        clear_first: bool,
    ) -> WinglideResult<BgActionOutcome> {
        require_non_password_target(target.is_password)?;
        let edit_hwnd = target.is_win32_edit.then(|| hwnd_of(target.child_hwnd));
        let win32_read_only = edit_hwnd
            .map(|h| (GetWindowLongW(h, GWL_STYLE) as u32 & (ES_READONLY as u32)) != 0);
        let value_pat = if edit_hwnd.is_some() {
            None
        } else {
            target
                .elem
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .ok()
        };
        let pat_read_only = value_pat
            .as_ref()
            .map(|p| p.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true));

        let read_only_rejected = |pattern: &str| BgActionOutcome::Verified {
            pattern_used: pattern.to_string(),
            verification: "read_only_rejected".into(),
            detail: "target control is read-only; nothing was written".into(),
            post_value: None,
            read_only: Some(true),
        };

        let readback = |pattern: &str, pre: &str, post: &str| {
            if verify_input_readback_outcome(text, Some(pre), post, clear_first) {
                BgActionOutcome::Verified {
                    pattern_used: pattern.to_string(),
                    verification: "value_readback_match".into(),
                    detail: format!(
                        "value length {} -> {}",
                        pre.chars().count(),
                        post.chars().count()
                    ),
                    post_value: Some(truncate_utf8_preview(post, MAX_POST_VALUE_PREVIEW_CHARS)),
                    read_only: Some(false),
                }
            } else {
                BgActionOutcome::needs_foreground("uia_set_value_readback_mismatch")
            }
        };
        let desired = |pre: &str| {
            if clear_first {
                text.to_string()
            } else {
                format!("{pre}{text}")
            }
        };
        // A value that reads back as password bullets is treated as a secret, whatever the
        // control claims: never rewrite or echo it from the background.

        if let Some(h) = edit_hwnd {
            if win32_read_only == Some(true) {
                return Ok(read_only_rejected("WM_SETTEXT"));
            }
            let Some(pre_val) = win32_edit_text(h) else {
                return Ok(BgActionOutcome::needs_foreground("win32_get_text_timeout"));
            };
            require_non_password_target(is_masked_password_bullets(&pre_val))?;
            gate.try_begin_dispatch()?;
            if !win32_set_edit_text(h, &desired(&pre_val)) {
                return Ok(BgActionOutcome::needs_foreground("win32_set_text_rejected"));
            }
            let Some(post_val) = win32_edit_text(h) else {
                return Ok(BgActionOutcome::needs_foreground("win32_get_text_timeout"));
            };
            return Ok(readback("WM_SETTEXT", &pre_val, &post_val));
        }
        if let Some(pat) = value_pat.as_ref() {
            if pat_read_only == Some(true) {
                return Ok(read_only_rejected("ValuePattern"));
            }
            let pre_val = pat
                .CurrentValue()
                .map_err(|e| com_err("ValuePattern.CurrentValue", e))?
                .to_string();
            require_non_password_target(is_masked_password_bullets(&pre_val))?;
            gate.try_begin_dispatch()?;
            if let Err(e) = pat.SetValue(&BSTR::from(desired(&pre_val).as_str())) {
                return Ok(BgActionOutcome::needs_foreground(format!(
                    "uia_set_value_failed: {e}"
                )));
            }
            std::thread::sleep(Duration::from_millis(30));
            let post_val = pat
                .CurrentValue()
                .map_err(|e| com_err("ValuePattern.CurrentValue", e))?
                .to_string();
            return Ok(readback("ValuePattern", &pre_val, &post_val));
        }
        Ok(BgActionOutcome::needs_foreground(
            "no_writable_uia_value_pattern",
        ))
    }

    pub(super) fn bg_type_into_element(
        target_hwnd: u64,
        ident: TagNativeIdentity,
        tag: SomTag,
        text: String,
        clear_first: bool,
        submit_enter: bool,
    ) -> WinglideResult<BgActionOutcome> {
        let sentinel = ForegroundSentinel::arm(target_hwnd);
        sentinel.finish(run_bounded("UIA background text input", BG_WORKER_TIMEOUT_MS, move |gate| unsafe {
            let session = UiaSession::open()?;
            let elem = match locate_live_element(&session, target_hwnd, &ident, &tag)? {
                Ok(e) => e,
                Err(outcome) => return Ok(outcome),
            };
            ensure_enabled(&elem, &describe_tag(&tag))?;
            let target = classify_edit_target(elem, target_hwnd);
            let written = write_text(gate, &target, &text, clear_first)?;
            let wrote_ok = match &written {
                BgActionOutcome::Verified { read_only, .. } => *read_only != Some(true),
                BgActionOutcome::NeedsForegroundFallback { .. } => false,
            };
            if submit_enter && wrote_ok {
                return submit_enter_verified(gate, &session, target_hwnd, &target, written);
            }
            Ok(written)
        }))
    }

    // -----------------------------------------------------------------------
    // Background scroll
    // -----------------------------------------------------------------------

    /// `ScrollPattern` of `elem` or of its nearest ancestor inside `root` (stops at `root` so
    /// traversal never escapes into the desktop tree).
    unsafe fn scroll_pattern_at_or_above(
        session: &UiaSession,
        root: &IUIAutomationElement,
        elem: &IUIAutomationElement,
    ) -> Option<IUIAutomationScrollPattern> {
        let walker = session.automation.ControlViewWalker().ok()?;
        let desktop_root = session.automation.GetRootElement().ok();
        let mut visited_rts: BTreeSet<Vec<i32>> = BTreeSet::new();
        let mut cur = elem.clone();
        loop {
            if let Ok(pat) =
                cur.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
            {
                return Some(pat);
            }
            if session
                .automation
                .CompareElements(&cur, root)
                .is_ok_and(|b| b.as_bool())
            {
                break;
            }
            if let Some(ref desk) = desktop_root {
                if session
                    .automation
                    .CompareElements(&cur, desk)
                    .is_ok_and(|b| b.as_bool())
                {
                    break;
                }
            }
            let rt = uia_element_runtime_id(&cur);
            if !rt.is_empty() && !visited_rts.insert(rt) {
                break;
            }
            let Ok(parent) = walker.GetParentElement(&cur) else {
                break;
            };
            if session
                .automation
                .CompareElements(&parent, &cur)
                .is_ok_and(|b| b.as_bool())
            {
                break;
            }
            cur = parent;
        }
        None
    }

    /// Largest enabled scrollable element in the window (the root itself included).
    unsafe fn largest_scrollable(
        session: &UiaSession,
        root: &IUIAutomationElement,
    ) -> Option<IUIAutomationScrollPattern> {
        let mut best: Option<(u64, IUIAutomationScrollPattern)> = None;
        let mut consider = |elem: &IUIAutomationElement| {
            if !elem.CurrentIsEnabled().is_ok_and(|b| b.as_bool()) {
                return;
            }
            let Ok(pat) =
                elem.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
            else {
                return;
            };
            let br = elem.CurrentBoundingRectangle().unwrap_or_default();
            let area = (br.right - br.left).max(0) as u64 * (br.bottom - br.top).max(0) as u64;
            if best.as_ref().is_none_or(|(best_area, _)| area > *best_area) {
                best = Some((area, pat));
            }
        };
        consider(root);
        // Official UIA_IsScrollPatternAvailablePropertyId (30034).
        if let Ok(cond) = session
            .automation
            .CreatePropertyCondition(UIA_IsScrollPatternAvailablePropertyId, &VARIANT::from(true))
        {
            if let Ok(all) = root.FindAll(TreeScope_Descendants, &cond) {
                for i in 0..all.Length().unwrap_or(0).max(0) {
                    if let Ok(elem) = all.GetElement(i) {
                        consider(&elem);
                    }
                }
            }
        }
        best.map(|(_, pat)| pat)
    }

    pub(super) fn bg_scroll_window(
        target_hwnd: u64,
        target: Option<(TagNativeIdentity, SomTag)>,
        delta_notches: i32,
        horizontal: bool,
    ) -> WinglideResult<BgActionOutcome> {
        // Sole caller `UiaBackgroundActor::bg_scroll_window` rejects `delta_notches == 0` up front.
        let sentinel = ForegroundSentinel::arm(target_hwnd);
        sentinel.finish(run_bounded("UIA background scroll", BG_WORKER_TIMEOUT_MS, move |gate| unsafe {
            let session = UiaSession::open()?;
            let root = session.window_root(target_hwnd)?;
            let pat = match target {
                Some((ident, tag)) => {
                    let elem = match locate_live_element(&session, target_hwnd, &ident, &tag)? {
                        Ok(e) => e,
                        Err(outcome) => return Ok(outcome),
                    };
                    scroll_pattern_at_or_above(&session, &root, &elem)
                }
                None => largest_scrollable(&session, &root),
            };
            let Some(pat) = pat else {
                return Ok(BgActionOutcome::needs_foreground("no_uia_scroll_pattern"));
            };
            let read_percent = |p: &IUIAutomationScrollPattern| {
                if horizontal {
                    p.CurrentHorizontalScrollPercent()
                } else {
                    p.CurrentVerticalScrollPercent()
                }
            };
            let scrollable = if horizontal {
                pat.CurrentHorizontallyScrollable()
            } else {
                pat.CurrentVerticallyScrollable()
            }
            .is_ok_and(|b| b.as_bool());
            let Ok(pre) = read_percent(&pat) else {
                return Ok(BgActionOutcome::needs_foreground("uia_scroll_no_effect"));
            };
            // UIA_ScrollPatternNoScroll (-1) marks an axis that cannot scroll.
            if !scrollable || pre < 0.0 {
                return Ok(BgActionOutcome::needs_foreground("uia_scroll_no_effect"));
            }
            // Wheel convention: vertical negative = down (increment); horizontal positive = right (increment).
            let increment = if horizontal {
                delta_notches > 0
            } else {
                delta_notches < 0
            };
            let axis = if horizontal { "horizontal" } else { "vertical" };
            if (increment && pre >= 100.0) || (!increment && pre <= 0.0) {
                return Ok(BgActionOutcome::verified(
                    "ScrollPattern",
                    "already_at_boundary",
                    format!("{axis} scroll already at {pre:.1}% in the requested direction"),
                ));
            }
            let magnitude = delta_notches.unsigned_abs();
            let large_steps = magnitude / 3;
            let small_steps = magnitude % 3;
            let large_amt = if increment {
                ScrollAmount_LargeIncrement
            } else {
                ScrollAmount_LargeDecrement
            };
            let small_amt = if increment {
                ScrollAmount_SmallIncrement
            } else {
                ScrollAmount_SmallDecrement
            };
            gate.try_begin_dispatch()?;
            let mut executed = 0u32;
            'scroll: for (amt, count) in [(large_amt, large_steps), (small_amt, small_steps)] {
                for _ in 0..count {
                    let res = if horizontal {
                        pat.Scroll(amt, ScrollAmount_NoAmount)
                    } else {
                        pat.Scroll(ScrollAmount_NoAmount, amt)
                    };
                    if let Err(e) = res {
                        if executed == 0 {
                            return Ok(BgActionOutcome::needs_foreground(format!(
                                "uia_scroll_failed: {e}"
                            )));
                        }
                        break 'scroll;
                    }
                    executed += 1;
                    std::thread::sleep(Duration::from_millis(20));
                    if let Ok(cur) = read_percent(&pat) {
                        if (increment && cur >= 100.0) || (!increment && cur <= 0.0) {
                            break 'scroll;
                        }
                    }
                }
            }
            let moved = poll_until(150, || {
                read_percent(&pat)
                    .ok()
                    .filter(|post| (post - pre).abs() > f64::EPSILON)
            });
            Ok(match moved {
                Some(post) => BgActionOutcome::verified(
                    "ScrollPattern",
                    "scroll_percent_changed",
                    format!("{axis} scroll {pre:.1}% -> {post:.1}%"),
                ),
                None => BgActionOutcome::needs_foreground("uia_scroll_no_effect"),
            })
        }))
    }
}
