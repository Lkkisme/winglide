//! Per-Monitor DPI v2 coordinate mapping, clean linear `SendInput` dispatch, and Win32
//! `InputArbiter` with Double-`Esc` hardware kill switch, CJK IME sticky-key filtering,
//! and zero-delta wireless-mouse jitter filtering.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::types::{
    now_epoch_ms, MonitorInfo, Point, Rect, WinglideError, WinglideResult,
    WINGLIDE_EXTRA_INFO_MAGIC,
};

pub const DOUBLE_ESC_MIN_MS: u64 = 40;
pub const DOUBLE_ESC_MAX_MS: u64 = 800;

/// Returns `true` when `vk` is a CJK IME sticky mode key (Japanese NLS `VK_DBE_*` `0xF0..=0xF6`
/// or Korean Hangul/Hanja toggle `0x15`/`0x19`) that emits keydown without matching keyup and
/// would otherwise deadlock human-takeover detection.
pub const fn is_cjk_ime_sticky_vk(vk: u16) -> bool {
    matches!(vk, 0x15 | 0x19 | 0xF0..=0xF6)
}

#[derive(Debug, Clone)]
pub struct DpiTransform {
    pub virtual_origin_x: i32,
    pub virtual_origin_y: i32,
    pub virtual_width: u32,
    pub virtual_height: u32,
    pub monitors: Vec<MonitorInfo>,
}

impl Default for DpiTransform {
    fn default() -> Self {
        Self {
            virtual_origin_x: 0,
            virtual_origin_y: 0,
            virtual_width: 1920,
            virtual_height: 1080,
            monitors: vec![MonitorInfo {
                index: 0,
                name: "DISPLAY1".into(),
                bounds: Rect::new(0, 0, 1920, 1080),
                work_area: Rect::new(0, 0, 1920, 1040),
                dpi_x: 96,
                dpi_y: 96,
                is_primary: true,
            }],
        }
    }
}

impl DpiTransform {
    pub fn from_system() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::UI::WindowsAndMessaging::{
                GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
                SM_YVIRTUALSCREEN,
            };
            unsafe {
                let _dpi_guard = crate::capture_uia::ThreadPmv2DpiGuard::enter();
                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32;
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32;
                return Self {
                    virtual_origin_x: vx,
                    virtual_origin_y: vy,
                    virtual_width: vw,
                    virtual_height: vh,
                    monitors: vec![MonitorInfo {
                        index: 0,
                        name: "VIRTUAL_DESKTOP".into(),
                        bounds: Rect::new(vx, vy, vw, vh),
                        work_area: Rect::new(vx, vy, vw, vh),
                        dpi_x: 96,
                        dpi_y: 96,
                        is_primary: true,
                    }],
                };
            }
        }
        #[cfg(not(windows))]
        {
            Self::default()
        }
    }

    pub fn from_virtual_bounds(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            virtual_origin_x: x,
            virtual_origin_y: y,
            virtual_width: width.max(1),
            virtual_height: height.max(1),
            monitors: vec![MonitorInfo {
                index: 0,
                name: "VIRTUAL".into(),
                bounds: Rect::new(x, y, width.max(1), height.max(1)),
                work_area: Rect::new(x, y, width.max(1), height.max(1)),
                dpi_x: 96,
                dpi_y: 96,
                is_primary: true,
            }],
        }
    }

    /// Map a physical screen pixel coordinate into Windows `MOUSEEVENTF_ABSOLUTE | VIRTUALDESK`
    /// normalized `[0, 65535]` integer space (single-rounding affine mapping).
    pub fn to_normalized_virtual(&self, pt: Point) -> WinglideResult<(i32, i32)> {
        let denom_x = (self.virtual_width.saturating_sub(1)).max(1) as f64;
        let denom_y = (self.virtual_height.saturating_sub(1)).max(1) as f64;
        let rx = ((pt.x as i64 - self.virtual_origin_x as i64) as f64 / denom_x).clamp(0.0, 1.0);
        let ry = ((pt.y as i64 - self.virtual_origin_y as i64) as f64 / denom_y).clamp(0.0, 1.0);
        let nx = (rx * 65535.0).round() as i32;
        let ny = (ry * 65535.0).round() as i32;
        Ok((nx, ny))
    }

    pub fn clamp_point(&self, pt: Point) -> Point {
        let max_x = self
            .virtual_origin_x
            .saturating_add(self.virtual_width.saturating_sub(1) as i32);
        let max_y = self
            .virtual_origin_y
            .saturating_add(self.virtual_height.saturating_sub(1) as i32);
        Point::new(
            pt.x.clamp(self.virtual_origin_x, max_x),
            pt.y.clamp(self.virtual_origin_y, max_y),
        )
    }
}

/// Shared human-input yield and Double-`Esc` hardware kill-switch arbiter.
#[derive(Debug)]
pub struct InputArbiter {
    human_active: AtomicBool,
    hard_stopped: AtomicBool,
    generation: AtomicU64,
    last_human_ms: AtomicU64,
    last_esc_down_ms: AtomicU64,
    esc_held: AtomicBool,
    last_mouse_x: AtomicI32,
    last_mouse_y: AtomicI32,
    has_mouse_pos: AtomicBool,
    hooks_started: AtomicBool,
    confirm_gate_active: AtomicBool,
    confirm_gate_state: AtomicU8,
    confirm_swallow_up_vk: AtomicU16,
    hook_init_lock: std::sync::Mutex<()>,
    yield_timeout_ms: u64,
}

impl Default for InputArbiter {
    fn default() -> Self {
        Self::new()
    }
}

impl InputArbiter {
    pub fn new() -> Self {
        Self::with_yield_timeout(1_500)
    }

    pub fn with_yield_timeout(yield_timeout_ms: u64) -> Self {
        Self {
            human_active: AtomicBool::new(false),
            hard_stopped: AtomicBool::new(false),
            generation: AtomicU64::new(1),
            last_human_ms: AtomicU64::new(0),
            last_esc_down_ms: AtomicU64::new(0),
            esc_held: AtomicBool::new(false),
            last_mouse_x: AtomicI32::new(0),
            last_mouse_y: AtomicI32::new(0),
            has_mouse_pos: AtomicBool::new(false),
            hooks_started: AtomicBool::new(false),
            confirm_gate_active: AtomicBool::new(false),
            confirm_gate_state: AtomicU8::new(0),
            confirm_swallow_up_vk: AtomicU16::new(0),
            hook_init_lock: std::sync::Mutex::new(()),
            yield_timeout_ms: yield_timeout_ms.clamp(100, 30_000),
        }
    }

    /// Arms the high-risk confirmation keyboard gate (`Enter` = approve `1`, `Esc` = cancel `2`).
    /// Returns `false` (fail-closed) if keyboard hooks were never started.
    pub fn begin_confirm_gate(&self) -> bool {
        if !self.hooks_started.load(Ordering::Acquire) {
            return false;
        }
        self.confirm_gate_state.store(0, Ordering::Release);
        self.confirm_swallow_up_vk.store(0, Ordering::Release);
        self.confirm_gate_active.store(true, Ordering::Release);
        true
    }

    /// Returns `0` while pending, `1` if approved by `Enter`, or `2` if cancelled by `Esc`.
    pub fn poll_confirm_gate(&self) -> u8 {
        self.confirm_gate_state.load(Ordering::Acquire)
    }

    pub fn end_confirm_gate(&self) {
        self.confirm_gate_active.store(false, Ordering::Release);
        self.confirm_gate_state.store(0, Ordering::Release);
    }

    /// Processes a physical keyboard event against the active confirmation gate (and its paired
    /// `WM_KEYUP`). Returns `true` when the key event must be swallowed without bumping human
    /// takeover generation.
    pub fn intercept_confirm_gate_key(&self, vk: u16, is_down: bool) -> bool {
        if !is_down {
            let pending = self.confirm_swallow_up_vk.load(Ordering::Acquire);
            if pending != 0 && pending == vk {
                self.confirm_swallow_up_vk.store(0, Ordering::Release);
                return true;
            }
        }
        if self.confirm_gate_active.load(Ordering::Acquire) {
            if is_down && vk == 0x0D {
                self.confirm_swallow_up_vk.store(0x0D, Ordering::Release);
                self.confirm_gate_state.store(1, Ordering::Release);
                return true;
            }
            if is_down && vk == 0x1B {
                self.confirm_swallow_up_vk.store(0x1B, Ordering::Release);
                self.confirm_gate_state.store(2, Ordering::Release);
                return true;
            }
            if !is_down && (vk == 0x0D || vk == 0x1B) {
                return true;
            }
        }
        false
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn current_generation(&self) -> u64 {
        self.generation()
    }

    pub fn latch_hard_stop(&self) {
        self.trigger_hard_stop();
    }

    /// Classify an event's `dwExtraInfo`: returns `true` if physical human input (bumping
    /// generation & last_human_ms), or `false` if tagged with `WINGLIDE_EXTRA_INFO_MAGIC`.
    pub fn classify_extra_info(&self, extra_info: usize, now_ms: u64) -> bool {
        if extra_info == WINGLIDE_EXTRA_INFO_MAGIC {
            return false;
        }
        self.last_human_ms.store(now_ms, Ordering::Release);
        self.human_active.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// Fail closed if hard-stopped or within the human-input yield cooldown window.
    pub fn guard_or_abort(&self, now_ms: u64) -> WinglideResult<()> {
        if self.is_hard_stopped() {
            return Err(WinglideError::UserTakeoverActive(
                "hard-stopped by Double-Esc hardware kill switch".into(),
            ));
        }
        let last = self.last_human_ms.load(Ordering::Acquire);
        if last > 0 && now_ms.saturating_sub(last) < self.yield_timeout_ms {
            return Err(WinglideError::UserTakeoverActive(
                "human input yield cooldown active".into(),
            ));
        }
        Ok(())
    }

    pub fn is_human_active(&self) -> bool {
        self.human_active.load(Ordering::Acquire)
    }

    pub fn is_hard_stopped(&self) -> bool {
        self.hard_stopped.load(Ordering::Acquire)
    }

    pub fn clear_hard_stop(&self) {
        self.hard_stopped.store(false, Ordering::Release);
        self.human_active.store(false, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn trigger_hard_stop(&self) {
        self.hard_stopped.store(true, Ordering::Release);
        self.human_active.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Record a physical keyboard event (filtering CJK IME sticky keys and detecting Double-`Esc`).
    /// Returns `true` if Double-`Esc` latched `hard_stopped`.
    pub fn record_physical_key_event(&self, vk: u16, is_key_down: bool, now_ms: u64) -> bool {
        if is_cjk_ime_sticky_vk(vk) {
            return false;
        }
        self.last_human_ms.store(now_ms, Ordering::Release);
        self.human_active.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);

        const VK_ESCAPE: u16 = 0x1B;
        if vk == VK_ESCAPE {
            if is_key_down {
                // Ignore OS key-repeat while Esc stays physically held.
                if self.esc_held.swap(true, Ordering::AcqRel) {
                    return false;
                }
                let prev = self.last_esc_down_ms.swap(now_ms, Ordering::AcqRel);
                if prev > 0 {
                    let dt = now_ms.saturating_sub(prev);
                    if (DOUBLE_ESC_MIN_MS..=DOUBLE_ESC_MAX_MS).contains(&dt) {
                        self.hard_stopped.store(true, Ordering::Release);
                        return true;
                    }
                }
            } else {
                self.esc_held.store(false, Ordering::Release);
            }
        }
        false
    }

    /// Record a physical mouse event, ignoring zero-delta wireless receiver jitter packets.
    /// Returns `true` when real physical movement or click activity was observed.
    pub fn record_physical_mouse_event(&self, x: i32, y: i32, is_button: bool, now_ms: u64) -> bool {
        if !is_button {
            if self.has_mouse_pos.load(Ordering::Acquire) {
                let px = self.last_mouse_x.load(Ordering::Acquire);
                let py = self.last_mouse_y.load(Ordering::Acquire);
                if px == x && py == y {
                    return false;
                }
            } else {
                self.last_mouse_x.store(x, Ordering::Release);
                self.last_mouse_y.store(y, Ordering::Release);
                self.has_mouse_pos.store(true, Ordering::Release);
                return false;
            }
        }
        self.last_mouse_x.store(x, Ordering::Release);
        self.last_mouse_y.store(y, Ordering::Release);
        self.has_mouse_pos.store(true, Ordering::Release);
        self.last_human_ms.store(now_ms, Ordering::Release);
        self.human_active.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        true
    }

    pub fn ensure_not_interrupted(&self, start_gen: u64) -> WinglideResult<()> {
        if self.is_hard_stopped() {
            return Err(WinglideError::UserTakeoverActive(
                "hard-stopped by Double-Esc hardware kill switch".into(),
            ));
        }
        if self.generation() != start_gen {
            return Err(WinglideError::UserTakeoverActive(
                "yielded immediately to physical human input".into(),
            ));
        }
        Ok(())
    }

    pub fn sleep_interruptible(&self, total: Duration, start_gen: u64) -> WinglideResult<()> {
        let deadline = std::time::Instant::now() + total;
        while std::time::Instant::now() < deadline {
            self.ensure_not_interrupted(start_gen)?;
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            std::thread::sleep(rem.min(Duration::from_millis(12)));
        }
        self.ensure_not_interrupted(start_gen)
    }

    pub fn hooks_active(&self) -> bool {
        #[cfg(windows)]
        { self.hooks_started.load(Ordering::Acquire) && win_hooks::hook_thread_live() }
        #[cfg(not(windows))]
        { false }
    }

    /// Start background Win32 low-level keyboard/mouse hooks (`WH_KEYBOARD_LL` + `WH_MOUSE_LL`)
    /// once per arbiter instance, synchronizing on hook installation before setting `hooks_started`.
    /// Safe no-op in dry-run or non-Windows builds.
    pub fn start_hooks(self: &Arc<Self>, dry_run: bool) {
        if dry_run {
            return;
        }
        #[cfg(not(windows))]
        {
            return;
        }
        #[cfg(windows)]
        {
            let Ok(_guard) = self.hook_init_lock.lock() else {
                return;
            };
            if self.hooks_started.load(Ordering::Acquire) {
                return;
            }
            if win_hooks::register_arbiter_hooks(Arc::clone(self)) {
                self.hooks_started.store(true, Ordering::Release);
            }
        }
    }
}

#[cfg(windows)]
mod win_hooks {
    use super::*;
    use std::sync::{Mutex, Weak};
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage,
        UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL,
        WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEMOVE,
        WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    static SUBSCRIBERS: Mutex<Vec<Weak<InputArbiter>>> = Mutex::new(Vec::new());
    static HOOK_THREAD_LIVE: AtomicBool = AtomicBool::new(false);

    pub(super) fn hook_thread_live() -> bool {
        HOOK_THREAD_LIVE.load(Ordering::Acquire)
    }
    static HOOK_THREAD_LOCK: Mutex<()> = Mutex::new(());

    unsafe extern "system" fn kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let is_injected = (info.flags.0 & 0x10) != 0
                || info.dwExtraInfo == WINGLIDE_EXTRA_INFO_MAGIC;
            if !is_injected {
                let msg = wparam.0 as u32;
                let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
                if is_down || is_up {
                    let live: Vec<Arc<InputArbiter>> = SUBSCRIBERS
                        .try_lock()
                        .map(|g| g.iter().filter_map(Weak::upgrade).collect())
                        .unwrap_or_default();
                    let vk = info.vkCode as u16;
                    let now = now_epoch_ms();
                    let mut swallowed = false;
                    for arb in live {
                        if arb.intercept_confirm_gate_key(vk, is_down) {
                            swallowed = true;
                        } else {
                            arb.record_physical_key_event(vk, is_down, now);
                        }
                    }
                    if swallowed {
                        return LRESULT(1);
                    }
                }
            }
        }
        CallNextHookEx(HHOOK::default(), code, wparam, lparam)
    }

    unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam.0 != 0 {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let is_injected = (info.flags & 0x01) != 0
                || info.dwExtraInfo == WINGLIDE_EXTRA_INFO_MAGIC;
            if !is_injected {
                let msg = wparam.0 as u32;
                let is_button = matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN);
                if is_button || msg == WM_MOUSEMOVE {
                    let live: Vec<Arc<InputArbiter>> = SUBSCRIBERS
                        .try_lock()
                        .map(|g| g.iter().filter_map(Weak::upgrade).collect())
                        .unwrap_or_default();
                    let now = now_epoch_ms();
                    for arb in live {
                        arb.record_physical_mouse_event(info.pt.x, info.pt.y, is_button, now);
                    }
                }
            }
        }
        CallNextHookEx(HHOOK::default(), code, wparam, lparam)
    }

    fn ensure_singleton_hook_thread() -> bool {
        if HOOK_THREAD_LIVE.load(Ordering::Acquire) {
            return true;
        }
        let Ok(_lock) = HOOK_THREAD_LOCK.lock() else {
            return false;
        };
        if HOOK_THREAD_LIVE.load(Ordering::Acquire) {
            return true;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let spawned = std::thread::Builder::new()
            .name("winglide-input-arbiter".into())
            .spawn(move || unsafe {
                let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), None, 0);
                let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
                match (kb, ms) {
                    (Ok(kb_h), Ok(ms_h)) => {
                        HOOK_THREAD_LIVE.store(true, Ordering::Release);
                        let _ = tx.send(true);
                        let mut msg = MSG::default();
                        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        HOOK_THREAD_LIVE.store(false, Ordering::Release);
                        let _ = UnhookWindowsHookEx(kb_h);
                        let _ = UnhookWindowsHookEx(ms_h);
                    }
                    (kb_res, ms_res) => {
                        if let Ok(kb_h) = kb_res {
                            let _ = UnhookWindowsHookEx(kb_h);
                        }
                        if let Ok(ms_h) = ms_res {
                            let _ = UnhookWindowsHookEx(ms_h);
                        }
                        let _ = tx.send(false);
                    }
                }
            });
        if spawned.is_err() {
            return false;
        }
        rx.recv_timeout(Duration::from_millis(1_500)).unwrap_or(false)
    }

    pub fn register_arbiter_hooks(arbiter: Arc<InputArbiter>) -> bool {
        if !ensure_singleton_hook_thread() {
            return false;
        }
        let Ok(mut guard) = SUBSCRIBERS.lock() else {
            return false;
        };
        guard.retain(|w| w.strong_count() > 0);
        if !guard.iter().any(|w| w.as_ptr() == Arc::as_ptr(&arbiter)) {
            guard.push(Arc::downgrade(&arbiter));
        }
        true
    }
}

/// Linear smooth desktop input controller using standard Windows `SendInput`.
#[derive(Debug, Clone)]
pub struct DesktopInput {
    pub dry_run: bool,
}

impl DesktopInput {
    pub fn new(dry_run: bool) -> Self {
        Self { dry_run }
    }

    /// Move smoothly along a straight linear path so the user can visually follow where WinGlide
    /// is pointing, yielding instantaneously if physical human input is detected.
    pub fn move_and_click(
        &self,
        dpi: &DpiTransform,
        arbiter: &InputArbiter,
        target: Point,
        button: &str,
        double_click: bool,
    ) -> WinglideResult<String> {
        let clamped = dpi.clamp_point(target);
        if self.dry_run {
            return Ok(format!(
                "dry_run click ({},{}) button={button} double={double_click}",
                clamped.x, clamped.y
            ));
        }
        arbiter.guard_or_abort(now_epoch_ms())?;
        let start_gen = arbiter.generation();
        arbiter.ensure_not_interrupted(start_gen)?;

        let start = current_cursor_pos().unwrap_or(clamped);
        let dx = (clamped.x - start.x) as f64;
        let dy = (clamped.y - start.y) as f64;
        let dist = (dx * dx + dy * dy).sqrt();
        let steps = ((dist / 36.0).ceil() as usize).clamp(4, 24);
        for i in 1..=steps {
            arbiter.ensure_not_interrupted(start_gen)?;
            let t = (i as f64) / (steps as f64);
            let pt = Point::new(
                (start.x as f64 + dx * t).round() as i32,
                (start.y as f64 + dy * t).round() as i32,
            );
            let (nx, ny) = dpi.to_normalized_virtual(pt)?;
            sendinput_mouse_move(nx, ny)?;
            if i < steps {
                std::thread::sleep(Duration::from_millis(6));
            }
        }
        arbiter.ensure_not_interrupted(start_gen)?;
        let (nx, ny) = dpi.to_normalized_virtual(clamped)?;
        sendinput_mouse_click(nx, ny, button)?;
        if double_click {
            arbiter.sleep_interruptible(Duration::from_millis(70), start_gen)?;
            sendinput_mouse_click(nx, ny, button)?;
        }
        Ok(format!(
            "clicked ({},{}) button={button} double={double_click}",
            clamped.x, clamped.y
        ))
    }

    pub fn scroll_at(
        &self,
        dpi: &DpiTransform,
        arbiter: &InputArbiter,
        at: Option<Point>,
        notches: i32,
        horizontal: bool,
    ) -> WinglideResult<String> {
        if self.dry_run {
            return Ok(format!(
                "dry_run scroll notches={notches} horizontal={horizontal}"
            ));
        }
        arbiter.guard_or_abort(now_epoch_ms())?;
        let start_gen = arbiter.generation();
        arbiter.ensure_not_interrupted(start_gen)?;
        if let Some(pt) = at {
            teleport_cursor_tagged(dpi, pt)?;
        }
        let delta = notches.saturating_mul(120);
        sendinput_mouse_wheel(delta, horizontal)?;
        Ok(format!("scrolled notches={notches} horizontal={horizontal}"))
    }

    pub fn send_hotkey(&self, arbiter: &InputArbiter, combo: &str) -> WinglideResult<String> {
        let tokens = parse_hotkey_tokens(combo)?;
        if self.dry_run {
            return Ok(format!("dry_run hotkey {}", tokens.join("+")));
        }
        arbiter.guard_or_abort(now_epoch_ms())?;
        let start_gen = arbiter.generation();
        arbiter.ensure_not_interrupted(start_gen)?;
        sendinput_hotkey_sequence(&tokens)?;
        Ok(format!("sent hotkey {}", tokens.join("+")))
    }

    pub fn type_unicode_text(&self, arbiter: &InputArbiter, text: &str) -> WinglideResult<String> {
        if self.dry_run {
            return Ok(format!("dry_run type {} chars", text.chars().count()));
        }
        arbiter.guard_or_abort(now_epoch_ms())?;
        let start_gen = arbiter.generation();
        arbiter.ensure_not_interrupted(start_gen)?;
        sendinput_unicode_string(text, arbiter, start_gen)?;
        Ok(format!("typed {} chars", text.chars().count()))
    }
}

pub fn parse_hotkey_tokens(combo: &str) -> WinglideResult<Vec<String>> {
    let mut out = Vec::new();
    for raw in combo.split('+') {
        let t = raw.trim().to_ascii_lowercase();
        if t.is_empty() {
            continue;
        }
        let norm = match t.as_str() {
            "ctrl" | "control" => "ctrl".to_string(),
            "alt" | "menu" => "alt".to_string(),
            "shift" => "shift".to_string(),
            "win" | "meta" | "super" | "cmd" => "win".to_string(),
            "esc" | "escape" => "escape".to_string(),
            "ret" | "return" | "enter" => "enter".to_string(),
            "del" | "delete" => "delete".to_string(),
            "bs" | "backspace" => "backspace".to_string(),
            "pgup" | "pageup" => "pageup".to_string(),
            "pgdn" | "pagedown" => "pagedown".to_string(),
            other => other.to_string(),
        };
        out.push(norm);
    }
    if out.is_empty() {
        return Err(WinglideError::InvalidArgument(
            "hotkey combo must not be empty".into(),
        ));
    }
    Ok(out)
}

pub fn map_key_to_vk(key: &str) -> Option<u16> {
    let k = key.trim().to_ascii_lowercase();
    if k.len() == 1 {
        let b = k.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some((b - b'a' + b'A') as u16);
        }
        if b.is_ascii_digit() {
            return Some(b as u16);
        }
    }
    match k.as_str() {
        "ctrl" | "control" => Some(0x11),
        "alt" => Some(0x12),
        "shift" => Some(0x10),
        "win" | "meta" => Some(0x5B),
        "enter" => Some(0x0D),
        "tab" => Some(0x09),
        "escape" => Some(0x1B),
        "space" => Some(0x20),
        "backspace" => Some(0x08),
        "delete" => Some(0x2E),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" => Some(0x21),
        "pagedown" => Some(0x22),
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),
        _ => None,
    }
}

pub fn teleport_cursor_tagged(dpi: &DpiTransform, pt: Point) -> WinglideResult<()> {
    let (nx, ny) = dpi.to_normalized_virtual(dpi.clamp_point(pt))?;
    sendinput_mouse_move(nx, ny)
}

pub fn current_cursor_pos() -> Option<Point> {
    #[cfg(windows)]
    unsafe {
        let _dpi_guard = crate::capture_uia::ThreadPmv2DpiGuard::enter();
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT::default();
        if GetCursorPos(&mut p).is_ok() {
            return Some(Point::new(p.x, p.y));
        }
    }
    None
}

#[cfg(windows)]
fn sendinput_checked(
    inputs: &[windows::Win32::UI::Input::KeyboardAndMouse::INPUT],
    label: &str,
) -> WinglideResult<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT};
    let expected = inputs.len() as u32;
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent != expected {
        return Err(WinglideError::PlatformError(format!(
            "SendInput({label}) injected {sent}/{expected} events (blocked by UIPI or desktop state)"
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn sendinput_mouse_move(nx: i32, ny: i32) -> WinglideResult<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: nx,
                dy: ny,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: WINGLIDE_EXTRA_INFO_MAGIC,
            },
        },
    };
    sendinput_checked(&[input], "mouse_move")
}

#[cfg(not(windows))]
fn sendinput_mouse_move(_nx: i32, _ny: i32) -> WinglideResult<()> {
    Err(WinglideError::PlatformError("SendInput requires Windows".into()))
}

#[cfg(windows)]
fn sendinput_mouse_click(nx: i32, ny: i32, button: &str) -> WinglideResult<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN,
        MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
    };
    let (down_f, up_f) = match button.trim().to_ascii_lowercase().as_str() {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    };
    let base = MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let inputs = [
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: base | down_f,
                    time: 0,
                    dwExtraInfo: WINGLIDE_EXTRA_INFO_MAGIC,
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: base | up_f,
                    time: 0,
                    dwExtraInfo: WINGLIDE_EXTRA_INFO_MAGIC,
                },
            },
        },
    ];
    sendinput_checked(&inputs, "mouse_click")
}

#[cfg(not(windows))]
fn sendinput_mouse_click(_nx: i32, _ny: i32, _button: &str) -> WinglideResult<()> {
    Err(WinglideError::PlatformError("SendInput requires Windows".into()))
}

#[cfg(windows)]
fn sendinput_mouse_wheel(delta: i32, horizontal: bool) -> WinglideResult<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    };
    let flag = if horizontal {
        MOUSEEVENTF_HWHEEL
    } else {
        MOUSEEVENTF_WHEEL
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: WINGLIDE_EXTRA_INFO_MAGIC,
            },
        },
    };
    sendinput_checked(&[input], "mouse_wheel")
}

#[cfg(not(windows))]
fn sendinput_mouse_wheel(_delta: i32, _horizontal: bool) -> WinglideResult<()> {
    Err(WinglideError::PlatformError("SendInput requires Windows".into()))
}

#[cfg(windows)]
fn sendinput_vk(vk: u16, key_up: bool) -> WinglideResult<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
    };
    let flags = if key_up {
        KEYEVENTF_KEYUP
    } else {
        Default::default()
    };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: WINGLIDE_EXTRA_INFO_MAGIC,
            },
        },
    };
    sendinput_checked(&[input], "vk")
}

#[cfg(not(windows))]
fn sendinput_vk(_vk: u16, _key_up: bool) -> WinglideResult<()> {
    Err(WinglideError::PlatformError("SendInput requires Windows".into()))
}

fn sendinput_hotkey_sequence(tokens: &[String]) -> WinglideResult<()> {
    let mut vks = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let vk = map_key_to_vk(tok).ok_or_else(|| {
            WinglideError::InvalidArgument(format!("unknown hotkey token '{tok}'"))
        })?;
        vks.push(vk);
    }
    let mut pressed = Vec::with_capacity(vks.len());
    for &vk in &vks {
        if let Err(e) = sendinput_vk(vk, false) {
            for &p in pressed.iter().rev() {
                let _ = sendinput_vk(p, true);
            }
            return Err(e);
        }
        pressed.push(vk);
    }
    std::thread::sleep(Duration::from_millis(20));
    let mut release_err: Option<WinglideError> = None;
    for &vk in pressed.iter().rev() {
        if let Err(e) = sendinput_vk(vk, true) {
            if release_err.is_none() {
                release_err = Some(e);
            }
        }
    }
    if let Some(e) = release_err {
        return Err(e);
    }
    Ok(())
}

#[cfg(windows)]
fn sendinput_unicode_string(
    text: &str,
    arbiter: &InputArbiter,
    start_gen: u64,
) -> WinglideResult<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
        VIRTUAL_KEY,
    };
    for unit in text.encode_utf16() {
        arbiter.ensure_not_interrupted(start_gen)?;
        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: WINGLIDE_EXTRA_INFO_MAGIC,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: WINGLIDE_EXTRA_INFO_MAGIC,
                    },
                },
            },
        ];
        sendinput_checked(&inputs, "unicode")?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn sendinput_unicode_string(
    _text: &str,
    _arbiter: &InputArbiter,
    _start_gen: u64,
) -> WinglideResult<()> {
    Err(WinglideError::PlatformError(
        "Win32 SendInput unicode typing is only supported on Windows".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_esc_latches_hard_stop_and_ignores_key_repeat() {
        let arb = InputArbiter::new();
        assert!(!arb.record_physical_key_event(0x1B, true, 1_000));
        // Held key-repeat must not trigger double-Esc.
        assert!(!arb.record_physical_key_event(0x1B, true, 1_120));
        assert!(!arb.record_physical_key_event(0x1B, false, 1_150));
        assert!(arb.record_physical_key_event(0x1B, true, 1_260));
        assert!(arb.is_hard_stopped());
        arb.clear_hard_stop();
        assert!(!arb.is_hard_stopped());
    }

    #[test]
    fn cjk_ime_sticky_keys_and_zero_delta_mouse_do_not_trigger_takeover() {
        let arb = InputArbiter::new();
        let g0 = arb.generation();
        // Japanese VK_DBE_KATAKANA (0xF1) and Korean Hangul (0x15) ignored.
        assert!(!arb.record_physical_key_event(0xF1, true, 2_000));
        assert!(!arb.record_physical_key_event(0x15, true, 2_010));
        assert_eq!(arb.generation(), g0);
        // First mouse seed + repeated zero-delta wireless packet ignored.
        assert!(!arb.record_physical_mouse_event(500, 300, false, 2_020));
        assert!(!arb.record_physical_mouse_event(500, 300, false, 2_030));
        assert_eq!(arb.generation(), g0);
        // Real movement triggers immediate yield.
        assert!(arb.record_physical_mouse_event(504, 300, false, 2_040));
        assert!(arb.is_human_active());
    }

    #[test]
    fn negative_multimonitor_dpi_mapping_clamps_cleanly() {
        let dpi = DpiTransform::from_virtual_bounds(-1920, 0, 3840, 1080);
        let (nx, ny) = dpi.to_normalized_virtual(Point::new(-1920, 0)).unwrap();
        assert_eq!((nx, ny), (0, 0));
        let (nx2, ny2) = dpi.to_normalized_virtual(Point::new(1919, 1079)).unwrap();
        assert_eq!((nx2, ny2), (65535, 65535));
    }

    #[test]
    fn confirm_gate_swallows_matching_enter_keyup_after_gate_closes() {
        let arb = InputArbiter::new();
        arb.hooks_started.store(true, Ordering::Release);
        let gen0 = arb.generation();
        assert!(arb.begin_confirm_gate());
        assert!(arb.intercept_confirm_gate_key(0x0D, true));
        assert_eq!(arb.poll_confirm_gate(), 1);
        arb.end_confirm_gate();
        // Enter key-up arrives ~90ms later after the gate already closed: must be swallowed!
        assert!(arb.intercept_confirm_gate_key(0x0D, false));
        assert_eq!(
            arb.generation(),
            gen0,
            "approved Enter key-up must not trip UserTakeoverActive"
        );
        // Subsequent unrelated key-up is not swallowed.
        assert!(!arb.intercept_confirm_gate_key(0x0D, false));
    }
}
