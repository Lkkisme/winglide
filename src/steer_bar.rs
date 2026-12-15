//! Opt-in single-instance Windows `Alt+Q` floating steering bar, overlapped Named Pipe
//! (`\\.\pipe\winglide-steer`), and monotonic mid-flight Revision Fence (`rev_live == rev_reply`).
//!
//! - `--stdio` MCP server spawns ZERO background hotkey threads; `SteerChannel` opens
//!   `\\.\pipe\winglide-steer` strictly for the duration of `winglide_fast_loop` and tears it down
//!   deterministically on `Drop`.
//! - `winglide autopilot` registers the global hotkey (`Alt+Q` by default; rejects raw `Ctrl+Space`
//!   so CJK IME switching is never broken) and opens a lightweight (`<5 MB`) native Win32 `EDIT` bar
//!   with full native Chinese/Japanese/Korean IME cursor support.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::input::InputArbiter;
use crate::types::{WinglideError, WinglideResult};

pub const STEER_PIPE_NAME: &str = r"\\.\pipe\winglide-steer";
#[cfg(windows)]
const AUTOPILOT_MUTEX_NAME: &str = "Local\\WinGlideAutopilotSingleInstance\0";
#[cfg(windows)]
const AUTOPILOT_WAKE_EVENT_NAME: &str = "Local\\WinGlideAutopilotWakeEvent\0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SteerMessage {
    /// User opened the `Alt+Q` bar -> immediately pause next action dispatch.
    EditingStarted,
    /// User dismissed the bar without committing -> resume dispatch cleanly.
    EditingCancelled,
    /// User committed a steering instruction -> bump `rev_live`, discard stale in-flight replies.
    Committed { text: String },
    /// Emergency stop from the steering bar -> latches `InputArbiter::hard_stopped`.
    HardStop,
}

#[derive(Debug)]
pub(crate) struct SteerState {
    pub(crate) editing: bool,
    pub(crate) rev_live: u64,
    pub(crate) queued_notes: Vec<String>,
}

/// Revision-fenced in-process steering coordinator shared by `winglide_fast_loop`.
pub struct SteerChannel {
    state: Arc<Mutex<SteerState>>,
    stop_flag: Arc<AtomicBool>,
    arbiter: Option<Arc<InputArbiter>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl SteerChannel {
    pub fn in_memory(arbiter: Option<Arc<InputArbiter>>) -> Self {
        Self {
            state: Arc::new(Mutex::new(SteerState {
                editing: false,
                rev_live: 1,
                queued_notes: Vec::new(),
            })),
            stop_flag: Arc::new(AtomicBool::new(false)),
            arbiter,
            worker: None,
        }
    }

    pub fn start_ephemeral(arbiter: Option<Arc<InputArbiter>>, dry_run: bool) -> Self {
        let mut ch = Self::in_memory(arbiter);
        if dry_run {
            return ch;
        }
        #[cfg(windows)]
        {
            let state = Arc::clone(&ch.state);
            let stop_flag = Arc::clone(&ch.stop_flag);
            let arb = ch.arbiter.clone();
            if let Ok(handle) = std::thread::Builder::new()
                .name("winglide-steer-pipe".into())
                .spawn(move || {
                    win_pipe::run_steer_pipe_server(STEER_PIPE_NAME, state, stop_flag, arb);
                })
            {
                ch.worker = Some(handle);
            }
        }
        ch
    }

    pub fn current_rev(&self) -> u64 {
        self.state.lock().map(|s| s.rev_live).unwrap_or(0)
    }

    pub fn is_editing(&self) -> bool {
        self.state.lock().map(|s| s.editing).unwrap_or(false)
    }

    /// Revision Fence invariant: `allow_dispatch ⇔ ¬editing ∧ rev_live == rev_reply`.
    pub fn allow_dispatch_for_rev(&self, rev_at_request: u64) -> bool {
        self.state
            .lock()
            .map(|s| !s.editing && s.rev_live == rev_at_request)
            .unwrap_or(false)
    }

    pub fn apply_message(&self, msg: SteerMessage) {
        Self::apply_message_shared(&self.state, self.arbiter.as_deref(), msg);
    }

    pub(crate) fn apply_message_shared(
        state: &Mutex<SteerState>,
        arbiter: Option<&InputArbiter>,
        msg: SteerMessage,
    ) {
        match msg {
            SteerMessage::EditingStarted => {
                if let Ok(mut st) = state.lock() {
                    st.editing = true;
                }
            }
            SteerMessage::EditingCancelled => {
                if let Ok(mut st) = state.lock() {
                    st.editing = false;
                }
            }
            SteerMessage::Committed { text } => {
                let clean = text.trim().to_string();
                if let Ok(mut st) = state.lock() {
                    if !clean.is_empty() {
                        st.queued_notes.push(clean);
                        st.rev_live = st.rev_live.saturating_add(1);
                    }
                    st.editing = false;
                }
            }
            SteerMessage::HardStop => {
                // Latch `arbiter` BEFORE releasing `state` (`editing = false`) so any waiter
                // waking from `wait_and_snapshot_rev_drain` / `wait_while_editing` always sees
                // `is_hard_stopped() == true` and never snapshots the post-HardStop revision.
                if let Some(a) = arbiter {
                    a.trigger_hard_stop();
                }
                if let Ok(mut st) = state.lock() {
                    st.editing = false;
                    st.rev_live = st.rev_live.saturating_add(1);
                }
            }
        }
    }

    pub fn drain_queued_notes(&self) -> Vec<String> {
        if let Ok(mut st) = self.state.lock() {
            std::mem::take(&mut st.queued_notes)
        } else {
            Vec::new()
        }
    }

    /// Atomically waits until `editing == false` and snapshots `(rev_live, queued_notes)` under
    /// `SteerChannel`'s single state mutex, eliminating any TOCTOU window between `EditingStarted`,
    /// `Committed`, and VLM turn creation. Returns `None` on hard stop or wait timeout.
    pub fn wait_and_snapshot_rev_drain(
        &self,
        arbiter: &InputArbiter,
        max_wait_ms: u64,
    ) -> Option<(u64, Vec<String>)> {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        loop {
            if arbiter.is_hard_stopped() {
                return None;
            }
            if let Ok(mut st) = self.state.lock() {
                if !st.editing {
                    if arbiter.is_hard_stopped() {
                        return None;
                    }
                    let notes = std::mem::take(&mut st.queued_notes);
                    return Some((st.rev_live, notes));
                }
            } else {
                return None;
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn wait_while_editing(&self, arbiter: &InputArbiter, max_wait_ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        while self.is_editing() {
            if arbiter.is_hard_stopped() || Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        !arbiter.is_hard_stopped()
    }
}

impl Drop for SteerChannel {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(STEER_PIPE_NAME) {
                let _ = f.write_all(b"\n");
                let _ = f.flush();
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

pub fn send_steer_message_pipe(pipe_name: &str, msg: &SteerMessage) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::System::Pipes::WaitNamedPipeW;
        let line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        let pipe_w: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut last_err = String::new();
        for attempt in 0..3 {
            match std::fs::OpenOptions::new().write(true).open(pipe_name) {
                Ok(mut f) => {
                    f.write_all(format!("{line}\n").as_bytes())
                        .map_err(|e| format!("write steer pipe: {e}"))?;
                    let _ = f.flush();
                    return Ok(());
                }
                Err(e) => {
                    // Win32 ERROR_PIPE_BUSY (231): pipe server is recycling between connections.
                    if e.raw_os_error() == Some(231) && attempt < 2 {
                        unsafe {
                            let _ = WaitNamedPipeW(PCWSTR(pipe_w.as_ptr()), 500);
                        }
                        continue;
                    }
                    last_err = format!("open steer pipe {pipe_name}: {e}");
                    break;
                }
            }
        }
        Err(last_err)
    }
    #[cfg(not(windows))]
    {
        let _ = (pipe_name, msg);
        Err("Named Pipe steering requires Windows".into())
    }
}

/// Parse a global hotkey spec like `"Alt+Q"` or `"Ctrl+Shift+F9"`.
/// Rejects bare `Ctrl+Space` so Windows CJK IME switching is never stolen.
pub fn parse_global_hotkey(spec: &str) -> Result<(u32, u32, String), String> {
    const MOD_ALT: u32 = 0x0001;
    const MOD_CONTROL: u32 = 0x0002;
    const MOD_SHIFT: u32 = 0x0004;
    const MOD_WIN: u32 = 0x0008;
    const MOD_NOREPEAT: u32 = 0x4000;

    let mut mods: u32 = MOD_NOREPEAT;
    let mut vk: Option<u32> = None;
    let mut pretty = Vec::new();
    for part in spec.split('+') {
        let p = part.trim().to_ascii_lowercase();
        if p.is_empty() {
            return Err(format!("empty hotkey token in '{spec}'"));
        }
        match p.as_str() {
            "alt" => {
                mods |= MOD_ALT;
                pretty.push("Alt".to_string());
            }
            "ctrl" | "control" => {
                mods |= MOD_CONTROL;
                pretty.push("Ctrl".to_string());
            }
            "shift" => {
                mods |= MOD_SHIFT;
                pretty.push("Shift".to_string());
            }
            "win" | "super" | "meta" => {
                mods |= MOD_WIN;
                pretty.push("Win".to_string());
            }
            other => {
                if vk.is_some() {
                    return Err(format!("multiple key tokens in '{spec}'"));
                }
                let code = crate::input::map_key_to_vk(other)
                    .ok_or_else(|| format!("unsupported hotkey key '{other}'"))?;
                vk = Some(code as u32);
                pretty.push(other.to_ascii_uppercase());
            }
        }
    }
    if mods == MOD_NOREPEAT {
        return Err("hotkey requires at least one modifier (Alt/Ctrl/Shift/Win)".into());
    }
    let key_vk = vk.ok_or_else(|| "hotkey requires a key".to_string())?;
    if mods == (MOD_NOREPEAT | MOD_CONTROL) && key_vk == 0x20 {
        return Err("raw Ctrl+Space is reserved for Windows IME switching".into());
    }
    Ok((mods, key_vk, pretty.join("+")))
}

#[derive(Debug, Clone)]
pub struct AutopilotBarConfig {
    pub hotkey: String,
    pub dry_run: bool,
}

impl Default for AutopilotBarConfig {
    fn default() -> Self {
        Self {
            hotkey: "Alt+Q".to_string(),
            dry_run: false,
        }
    }
}

pub fn run_autopilot_bar(cfg: &AutopilotBarConfig) -> WinglideResult<serde_json::Value> {
    let (mods, vk, pretty) = parse_global_hotkey(&cfg.hotkey).map_err(WinglideError::InvalidArgument)?;
    if cfg.dry_run {
        return Ok(serde_json::json!({
            "mode": "autopilot_bar_dry_run",
            "hotkey": pretty,
            "pipe": STEER_PIPE_NAME,
            "ok": true
        }));
    }
    #[cfg(windows)]
    {
        win_bar::run_bar_loop(mods, vk, &pretty)
    }
    #[cfg(not(windows))]
    {
        let _ = (mods, vk, pretty);
        Err(WinglideError::PlatformError(
            "autopilot bar requires Windows".into(),
        ))
    }
}

#[cfg(windows)]
mod win_pipe {
    use super::*;
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{ReadFile, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_INBOUND};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
        PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    pub fn run_steer_pipe_server(
        pipe_name: &str,
        state: Arc<Mutex<SteerState>>,
        stop_flag: Arc<AtomicBool>,
        arbiter: Option<Arc<InputArbiter>>,
    ) {
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        // Create ONE persistent named pipe handle + manual-reset event outside the accept loop so
        // rapid back-to-back IPC messages (e.g. EditingStarted -> Committed) never hit a zero-instance
        // pipe gap between iterations.
        let pipe = loop {
            if stop_flag.load(Ordering::Acquire) {
                return;
            }
            let h = unsafe {
                CreateNamedPipeW(
                    PCWSTR(wide.as_ptr()),
                    PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    4,
                    4096,
                    4096,
                    0,
                    None,
                )
            };
            if h != INVALID_HANDLE_VALUE {
                break h;
            }
            std::thread::sleep(Duration::from_millis(80));
        };
        let ev = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(HANDLE(pipe.0 as *mut c_void));
                }
                return;
            }
        };
        while !stop_flag.load(Ordering::Acquire) {
            unsafe {
                let _ = ResetEvent(ev);
            }
            let mut ov = OVERLAPPED {
                hEvent: ev,
                ..Default::default()
            };
            let connected = match unsafe { ConnectNamedPipe(pipe, Some(&mut ov)) } {
                Ok(_) => true,
                Err(_) => {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_PIPE_CONNECTED {
                        true
                    } else if err == ERROR_IO_PENDING {
                        let mut signaled = false;
                        loop {
                            if stop_flag.load(Ordering::Acquire) {
                                break;
                            }
                            let w = unsafe { WaitForSingleObject(ev, 100) };
                            if w.0 == 0 {
                                signaled = true;
                                break;
                            }
                        }
                        if signaled && !stop_flag.load(Ordering::Acquire) {
                            let mut transferred = 0u32;
                            unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, false).is_ok() }
                        } else {
                            // Cancel pending kernel IRP and wait for completion BEFORE unwinding stack `ov`.
                            unsafe {
                                let _ = CancelIoEx(pipe, Some(&ov as *const OVERLAPPED));
                                let mut dummy = 0u32;
                                let _ = GetOverlappedResult(pipe, &ov, &mut dummy, true);
                            }
                            false
                        }
                    } else {
                        false
                    }
                }
            };
            if connected && !stop_flag.load(Ordering::Acquire) {
                let mut acc = Vec::new();
                let mut chunk = [0u8; 512];
                loop {
                    unsafe {
                        let _ = ResetEvent(ev);
                    }
                    let mut read_n = 0u32;
                    let mut rov = OVERLAPPED {
                        hEvent: ev,
                        ..Default::default()
                    };
                    let ok = unsafe { ReadFile(pipe, Some(&mut chunk), Some(&mut read_n), Some(&mut rov)) };
                    let bytes = if ok.is_ok() {
                        read_n as usize
                    } else if unsafe { GetLastError() } == ERROR_IO_PENDING {
                        let w = unsafe { WaitForSingleObject(ev, 200) };
                        if w.0 == 0 {
                            let mut tr = 0u32;
                            if unsafe { GetOverlappedResult(pipe, &rov, &mut tr, false) }.is_ok() {
                                tr as usize
                            } else {
                                0
                            }
                        } else {
                            // Cancel pending ReadFile IRP and wait before unwinding stack `rov` & `chunk`.
                            unsafe {
                                let _ = CancelIoEx(pipe, Some(&rov as *const OVERLAPPED));
                                let mut tr = 0u32;
                                let _ = GetOverlappedResult(pipe, &rov, &mut tr, true);
                            }
                            0
                        }
                    } else {
                        0
                    };
                    if bytes == 0 {
                        break;
                    }
                    acc.extend_from_slice(&chunk[..bytes]);
                }
                let text = String::from_utf8_lossy(&acc);
                for line in text.lines() {
                    let t = line.trim();
                    if t.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<SteerMessage>(t) {
                        Ok(msg) => {
                            SteerChannel::apply_message_shared(&state, arbiter.as_deref(), msg);
                        }
                        Err(_) => {
                            // Fail-safe: never leave `wait_while_editing` wedged on malformed IPC.
                            if let Ok(mut st) = state.lock() {
                                st.editing = false;
                            }
                        }
                    }
                }
            }
            unsafe {
                let _ = DisconnectNamedPipe(pipe);
            }
        }
        unsafe {
            let _ = CloseHandle(ev);
            let _ = CloseHandle(HANDLE(pipe.0 as *mut c_void));
        }
    }
}

#[cfg(windows)]
mod win_bar {
    use super::*;
    use crate::capture_uia::ThreadPmv2DpiGuard;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT,
        WAIT_OBJECT_0, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, ResetEvent, SetEvent, EVENT_MODIFY_STATE,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, SetFocus, UnregisterHotKey, HOT_KEY_MODIFIERS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetSystemMetrics,
        GetWindowTextLengthW, GetWindowTextW, MsgWaitForMultipleObjects, PeekMessageW,
        PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowTextW, ShowWindow,
        TranslateMessage, ES_AUTOHSCROLL, MSG, PM_REMOVE, QS_ALLINPUT, SM_CXSCREEN, SM_CYSCREEN,
        SW_HIDE, SW_SHOW, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WNDCLASSW,
        WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_TOPMOST, WS_EX_TOOLWINDOW, WS_POPUP, WS_SYSMENU,
        WS_VISIBLE,
    };

    const HOTKEY_ID: i32 = 1;
    const ID_EDIT: i32 = 101;
    const ID_SEND: i32 = 102;
    const ID_STOP: i32 = 103;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;

    #[link(name = "user32")]
    extern "system" {
        fn SetWindowDisplayAffinity(hwnd: isize, dwaffinity: u32) -> i32;
    }

    static BAR_EDIT_HWND: AtomicU64 = AtomicU64::new(0);
    static BAR_VISIBLE: AtomicBool = AtomicBool::new(false);

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn show_and_focus_bar(hwnd: HWND) {
        let _ = send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::EditingStarted);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let eh = HWND(BAR_EDIT_HWND.load(Ordering::Acquire) as *mut core::ffi::c_void);
        if !eh.0.is_null() {
            let _ = SetFocus(eh);
        }
        BAR_VISIBLE.store(true, Ordering::Release);
    }

    unsafe fn hide_and_cancel_bar(hwnd: HWND) {
        let was_vis = BAR_VISIBLE.swap(false, Ordering::AcqRel);
        let _ = ShowWindow(hwnd, SW_HIDE);
        if was_vis {
            let _ = send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::EditingCancelled);
        }
    }

    unsafe fn commit_edit_and_hide(hwnd: HWND) {
        let eh = HWND(BAR_EDIT_HWND.load(Ordering::Acquire) as *mut core::ffi::c_void);
        let len = GetWindowTextLengthW(eh);
        let mut buf = vec![0u16; (len.max(0) as usize) + 2];
        let got = GetWindowTextW(eh, &mut buf);
        let text = String::from_utf16_lossy(&buf[..got as usize]).trim().to_string();
        if text.is_empty() {
            let _ = ShowWindow(hwnd, SW_HIDE);
            BAR_VISIBLE.store(false, Ordering::Release);
            let _ = send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::EditingCancelled);
            return;
        }
        match send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::Committed { text }) {
            Ok(()) => {
                let empty = to_wide("");
                let _ = SetWindowTextW(eh, PCWSTR(empty.as_ptr()));
                let _ = ShowWindow(hwnd, SW_HIDE);
                BAR_VISIBLE.store(false, Ordering::Release);
            }
            Err(_) => {
                // Preserve user text and stay visible instead of silently dropping the command.
                let err_title = to_wide("WinGlide Steer · No active session (Esc to close)");
                let _ = SetWindowTextW(hwnd, PCWSTR(err_title.as_ptr()));
                BAR_VISIBLE.store(true, Ordering::Release);
            }
        }
    }

    unsafe extern "system" fn bar_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_HOTKEY => {
                if BAR_VISIBLE.load(Ordering::Acquire) {
                    hide_and_cancel_bar(hwnd);
                } else {
                    show_and_focus_bar(hwnd);
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                if id == ID_SEND {
                    commit_edit_and_hide(hwnd);
                    return LRESULT(0);
                }
                if id == ID_STOP {
                    match send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::HardStop) {
                        Ok(()) => {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                            BAR_VISIBLE.store(false, Ordering::Release);
                        }
                        Err(_) => {
                            let err_title = to_wide("WinGlide Steer · No active session to stop (Esc to close)");
                            let _ = SetWindowTextW(hwnd, PCWSTR(err_title.as_ptr()));
                            BAR_VISIBLE.store(true, Ordering::Release);
                        }
                    }
                    return LRESULT(0);
                }
            }
            WM_KEYDOWN => {
                if wparam.0 == 0x1B {
                    hide_and_cancel_bar(hwnd);
                    return LRESULT(0);
                }
                if wparam.0 == 0x0D {
                    commit_edit_and_hide(hwnd);
                    return LRESULT(0);
                }
            }
            WM_CLOSE => {
                // Closing via titlebar X hides and cancels cleanly without stalling fast_loop.
                hide_and_cancel_bar(hwnd);
                return LRESULT(0);
            }
            WM_DESTROY => {
                if BAR_VISIBLE.swap(false, Ordering::AcqRel) {
                    let _ = send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::EditingCancelled);
                }
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn run_bar_loop(mods: u32, vk: u32, pretty: &str) -> WinglideResult<serde_json::Value> {
        let _dpi = ThreadPmv2DpiGuard::enter();
        unsafe {
            let mutex_w = to_wide(AUTOPILOT_MUTEX_NAME.trim_end_matches('\0'));
            let wake_w = to_wide(AUTOPILOT_WAKE_EVENT_NAME.trim_end_matches('\0'));
            let hmutex = CreateMutexW(None, false, PCWSTR(mutex_w.as_ptr()))
                .map_err(|e| WinglideError::PlatformError(format!("CreateMutexW: {e}")))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wake_w.as_ptr())) {
                    let _ = SetEvent(ev);
                    let _ = CloseHandle(ev);
                }
                let _ = CloseHandle(hmutex);
                return Ok(serde_json::json!({
                    "status": "woke_existing_instance",
                    "hotkey": pretty
                }));
            }
            struct BarResources {
                hmutex: HANDLE,
                wake: Option<HANDLE>,
                bg: HBRUSH,
                hwnd: Option<HWND>,
                hotkey_registered: bool,
            }
            impl Drop for BarResources {
                fn drop(&mut self) {
                    unsafe {
                        if let Some(h) = self.hwnd.take() {
                            if self.hotkey_registered {
                                let _ = UnregisterHotKey(h, HOTKEY_ID);
                            }
                            let _ = DestroyWindow(h);
                        }
                        if !self.bg.is_invalid() {
                            let _ = DeleteObject(self.bg);
                        }
                        if let Some(w) = self.wake.take() {
                            let _ = CloseHandle(w);
                        }
                        let _ = CloseHandle(self.hmutex);
                    }
                }
            }

            let wake = CreateEventW(None, true, false, PCWSTR(wake_w.as_ptr())).ok();
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = to_wide("WinGlideSteerBarWindow");
            let bg: HBRUSH = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0014_0F0F));
            let mut res = BarResources {
                hmutex,
                wake,
                bg,
                hwnd: None,
                hotkey_registered: false,
            };
            let wc = WNDCLASSW {
                lpfnWndProc: Some(bar_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: PCWSTR(cls.as_ptr()),
                hbrBackground: res.bg,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let sw = GetSystemMetrics(SM_CXSCREEN).max(800);
            let sh = GetSystemMetrics(SM_CYSCREEN).max(600);
            let bw = 560;
            let bh = 88;
            let title = to_wide(&format!("WinGlide Steer ({pretty}) — Enter to steer, Esc to cancel"));
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(cls.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_BORDER,
                (sw - bw) / 2,
                (sh / 5).max(80),
                bw,
                bh,
                None,
                None,
                hinst,
                None,
            )
            .map_err(|e| WinglideError::PlatformError(format!("CreateWindowExW steer bar: {e}")))?;
            res.hwnd = Some(hwnd);
            let _ = SetWindowDisplayAffinity(hwnd.0 as isize, WDA_EXCLUDEFROMCAPTURE);

            let edit_cls = to_wide("EDIT");
            let btn_cls = to_wide("BUTTON");
            let send_lbl = to_wide("Steer");
            let stop_lbl = to_wide("Stop");
            let edit_hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(edit_cls.as_ptr()),
                None,
                WS_CHILD | WS_VISIBLE | WS_BORDER | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                10,
                12,
                390,
                30,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_EDIT as *mut core::ffi::c_void),
                hinst,
                None,
            )
            .map_err(|e| WinglideError::PlatformError(format!("create EDIT: {e}")))?;
            BAR_EDIT_HWND.store(edit_hwnd.0 as u64, Ordering::Release);
            let _ = CreateWindowExW(
                Default::default(),
                PCWSTR(btn_cls.as_ptr()),
                PCWSTR(send_lbl.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                408,
                12,
                64,
                30,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_SEND as *mut core::ffi::c_void),
                hinst,
                None,
            );
            let _ = CreateWindowExW(
                Default::default(),
                PCWSTR(btn_cls.as_ptr()),
                PCWSTR(stop_lbl.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                478,
                12,
                64,
                30,
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(ID_STOP as *mut core::ffi::c_void),
                hinst,
                None,
            );

            RegisterHotKey(hwnd, HOTKEY_ID, HOT_KEY_MODIFIERS(mods), vk).map_err(|e| {
                WinglideError::PlatformError(format!(
                    "RegisterHotKey({pretty}) failed (already bound by another app?): {e}"
                ))
            })?;
            res.hotkey_registered = true;
            eprintln!("[winglide] Steer bar listening on {pretty} -> {STEER_PIPE_NAME}");
            let mut msg = MSG::default();
            loop {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                        return Ok(serde_json::json!({ "status": "exited", "hotkey": pretty }));
                    }
                    // Intercept Enter / Esc directly for the child EDIT box so they commit/cancel.
                    if msg.message == WM_KEYDOWN && msg.hwnd == edit_hwnd {
                        if msg.wParam.0 == 0x0D {
                            commit_edit_and_hide(hwnd);
                            continue;
                        }
                        if msg.wParam.0 == 0x1B {
                            hide_and_cancel_bar(hwnd);
                            continue;
                        }
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if let Some(wake_h) = res.wake {
                    let handles = [wake_h];
                    let w = MsgWaitForMultipleObjects(Some(&handles), false, 50, QS_ALLINPUT);
                    if w == WAIT_OBJECT_0 {
                        let _ = ResetEvent(wake_h);
                        show_and_focus_bar(hwnd);
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steer_channel_enforces_revision_fence_and_hard_stop() {
        let arbiter = Arc::new(InputArbiter::new());
        let ch = SteerChannel::in_memory(Some(Arc::clone(&arbiter)));
        let r0 = ch.current_rev();
        assert!(ch.allow_dispatch_for_rev(r0));
        ch.apply_message(SteerMessage::EditingStarted);
        assert!(!ch.allow_dispatch_for_rev(r0));
        ch.apply_message(SteerMessage::Committed {
            text: "Export CSV instead".into(),
        });
        assert!(!ch.allow_dispatch_for_rev(r0));
        let r1 = ch.current_rev();
        assert!(r1 > r0 && ch.allow_dispatch_for_rev(r1));
        assert_eq!(ch.drain_queued_notes(), vec!["Export CSV instead".to_string()]);
        ch.apply_message(SteerMessage::HardStop);
        assert!(arbiter.is_hard_stopped());
    }

    #[test]
    fn parse_global_hotkey_protects_cjk_ime_ctrl_space() {
        assert!(parse_global_hotkey("alt+q").is_ok());
        assert!(parse_global_hotkey("ctrl+space").is_err());
        assert!(parse_global_hotkey("ctrl+alt+space").is_ok());
    }
}
