//! Transactional Windows Unicode clipboard helper with `Win+V` history/cloud privacy exclusion.
//!
//! When inserting long or non-ASCII text via clipboard paste, WinGlide snapshots the user's prior
//! clipboard text, writes UTF-16 `CF_UNICODETEXT` alongside Windows' official privacy markers
//! (`ExcludeClipboardContentFromMonitorProcessing` and `CanIncludeInClipboardHistory = 0`),
//! executes the paste closure, and restores the user's original clipboard in all exit paths.

use crate::types::{WinglideError, WinglideResult};

pub trait ClipboardBackend {
    fn snapshot_text(&self) -> WinglideResult<Option<String>>;
    fn set_private_text(&self, text: &str) -> WinglideResult<()>;
    fn clear(&self) -> WinglideResult<()>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Win32ClipboardBackend;

#[cfg(windows)]
mod win_clip {
    use super::*;
    use std::ffi::c_void;
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    };
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardData,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };

    const CF_UNICODETEXT: u32 = 13;

    struct ClipboardOwner(HWND);

    impl ClipboardOwner {
        fn new() -> WinglideResult<Self> {
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(), w!("STATIC"), w!(""), WINDOW_STYLE::default(),
                    0, 0, 0, 0, HWND_MESSAGE, None, None, None,
                )
            }.map_err(|e| WinglideError::PlatformError(format!("create clipboard owner window: {e}")))?;
            Ok(Self(hwnd))
        }
    }

    impl Drop for ClipboardOwner {
        fn drop(&mut self) {
            unsafe { let _ = DestroyWindow(self.0); }
        }
    }

    fn open_clipboard_with_retry(owner: HWND) -> WinglideResult<()> {
        for attempt in 0..8 {
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Ok(());
            }
            if attempt < 7 {
                std::thread::sleep(std::time::Duration::from_millis(12));
            }
        }
        Err(WinglideError::PlatformError(
            "OpenClipboard failed after retries (clipboard locked by another app)".into(),
        ))
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn alloc_global_bytes(bytes: &[u8]) -> WinglideResult<HGLOBAL> {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).map_err(|e| {
                WinglideError::PlatformError(format!("GlobalAlloc clipboard failed: {e}"))
            })?;
            let ptr = GlobalLock(h);
            if ptr.is_null() {
                let _ = GlobalFree(h);
                return Err(WinglideError::PlatformError(
                    "GlobalLock clipboard returned null".into(),
                ));
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            let _ = GlobalUnlock(h);
            Ok(h)
        }
    }

    fn set_registered_dword_zero(format_name: &str) -> WinglideResult<()> {
        let wide: Vec<u16> = format_name.encode_utf16().chain(std::iter::once(0)).collect();
        let fmt = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
        if fmt == 0 {
            return Err(WinglideError::PlatformError(format!(
                "RegisterClipboardFormatW({format_name}) failed"
            )));
        }
        let zero: [u8; 4] = [0, 0, 0, 0];
        let h = alloc_global_bytes(&zero)?;
        if let Err(e) = unsafe { SetClipboardData(fmt, HANDLE(h.0 as *mut c_void)) } {
            unsafe {
                let _ = GlobalFree(h);
            }
            return Err(WinglideError::PlatformError(format!(
                "SetClipboardData({format_name}) failed: {e}"
            )));
        }
        Ok(())
    }

    pub fn snapshot_text() -> WinglideResult<Option<String>> {
        open_clipboard_with_retry(HWND::default())?;
        let _guard = ClipboardGuard;
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
                if CountClipboardFormats() > 0 {
                    return Err(WinglideError::PlatformError(
                        "clipboard holds non-text data (e.g. image/files); refusing destructive overwrite".into(),
                    ));
                }
                return Ok(None);
            }
            let handle = GetClipboardData(CF_UNICODETEXT).map_err(|e| {
                WinglideError::PlatformError(format!("GetClipboardData(CF_UNICODETEXT) failed: {e}"))
            })?;
            if handle.0.is_null() {
                return Err(WinglideError::PlatformError(
                    "GetClipboardData(CF_UNICODETEXT) returned null".into(),
                ));
            }
            let hglobal = HGLOBAL(handle.0);
            let max_units = GlobalSize(hglobal) / std::mem::size_of::<u16>();
            if max_units == 0 {
                return Ok(Some(String::new()));
            }
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return Err(WinglideError::PlatformError(
                    "GlobalLock(CF_UNICODETEXT) returned null".into(),
                ));
            }
            let mut len = 0usize;
            while len < max_units && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hglobal);
            Ok(Some(text))
        }
    }

    pub fn set_text(text: &str, private_history_exclude: bool) -> WinglideResult<()> {
        let owner = ClipboardOwner::new()?;
        open_clipboard_with_retry(owner.0)?;
        let _guard = ClipboardGuard;
        unsafe {
            EmptyClipboard().map_err(|e| {
                WinglideError::PlatformError(format!("EmptyClipboard failed: {e}"))
            })?;
        }
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_slice =
            unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        let h = alloc_global_bytes(byte_slice)?;
        if let Err(e) = unsafe { SetClipboardData(CF_UNICODETEXT, HANDLE(h.0 as *mut c_void)) } {
            unsafe {
                let _ = GlobalFree(h);
            }
            return Err(WinglideError::PlatformError(format!(
                "SetClipboardData(CF_UNICODETEXT) failed: {e}"
            )));
        }
        if private_history_exclude {
            // Standard Windows clipboard privacy markers: keep automated pastes out of Win+V
            // history and Windows cloud clipboard sync. Fail closed and clear if any marker fails.
            let markers = [
                "ExcludeClipboardContentFromMonitorProcessing",
                "CanIncludeInClipboardHistory",
                "CanUploadToCloudClipboard",
            ];
            for marker in markers {
                if let Err(e) = set_registered_dword_zero(marker) {
                    unsafe {
                        let _ = EmptyClipboard();
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    pub fn clear() -> WinglideResult<()> {
        let owner = ClipboardOwner::new()?;
        open_clipboard_with_retry(owner.0)?;
        let _guard = ClipboardGuard;
        unsafe {
            EmptyClipboard().map_err(|e| {
                WinglideError::PlatformError(format!("EmptyClipboard failed: {e}"))
            })?;
        }
        Ok(())
    }
}

impl ClipboardBackend for Win32ClipboardBackend {
    fn snapshot_text(&self) -> WinglideResult<Option<String>> {
        #[cfg(windows)]
        {
            win_clip::snapshot_text()
        }
        #[cfg(not(windows))]
        {
            Err(WinglideError::PlatformError(
                "Win32ClipboardBackend requires Windows".into(),
            ))
        }
    }

    fn set_private_text(&self, text: &str) -> WinglideResult<()> {
        #[cfg(windows)]
        {
            win_clip::set_text(text, true)
        }
        #[cfg(not(windows))]
        {
            let _ = text;
            Err(WinglideError::PlatformError(
                "Win32ClipboardBackend requires Windows".into(),
            ))
        }
    }

    fn clear(&self) -> WinglideResult<()> {
        #[cfg(windows)]
        {
            win_clip::clear()
        }
        #[cfg(not(windows))]
        {
            Err(WinglideError::PlatformError(
                "Win32ClipboardBackend requires Windows".into(),
            ))
        }
    }
}

/// Execute `paste_action` with `payload` temporarily placed in the privacy-marked clipboard,
/// always restoring the caller's original clipboard text afterwards.
pub fn transactional_paste<B, F>(
    backend: &B,
    payload: &str,
    paste_action: F,
) -> WinglideResult<()>
where
    B: ClipboardBackend,
    F: FnOnce() -> WinglideResult<()>,
{
    let prior = backend.snapshot_text()?;
    backend.set_private_text(payload)?;
    let action_res = paste_action();
    // Brief settle so the target app finishes reading CF_UNICODETEXT before restore.
    if action_res.is_ok() {
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
    let restore_res = match prior {
        Some(orig) => backend.set_private_text(&orig),
        None => backend.clear(),
    };
    action_res?;
    restore_res?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockClipboard {
        value: RefCell<Option<String>>,
        private_writes: RefCell<usize>,
    }

    impl ClipboardBackend for MockClipboard {
        fn snapshot_text(&self) -> WinglideResult<Option<String>> {
            Ok(self.value.borrow().clone())
        }
        fn set_private_text(&self, text: &str) -> WinglideResult<()> {
            *self.private_writes.borrow_mut() += 1;
            *self.value.borrow_mut() = Some(text.to_string());
            Ok(())
        }
        fn clear(&self) -> WinglideResult<()> {
            *self.value.borrow_mut() = None;
            Ok(())
        }
    }

    #[test]
    fn transactional_paste_restores_original_text_on_success_and_error() {
        let mock = MockClipboard {
            value: RefCell::new(Some("original user text".into())),
            private_writes: RefCell::new(0),
        };
        let mut observed = String::new();
        transactional_paste(&mock, "automated payload", || {
            observed = mock.value.borrow().clone().unwrap_or_default();
            Ok(())
        })
        .unwrap();
        assert_eq!(observed, "automated payload");
        assert_eq!(mock.value.borrow().as_deref(), Some("original user text"));

        let err = transactional_paste(&mock, "temp", || {
            Err(WinglideError::ActionNoEffect("boom".into()))
        });
        assert!(err.is_err());
        assert_eq!(mock.value.borrow().as_deref(), Some("original user text"));
    }

    #[test]
    fn transactional_paste_clears_when_originally_empty() {
        let mock = MockClipboard {
            value: RefCell::new(None),
            private_writes: RefCell::new(0),
        };
        transactional_paste(&mock, "hello", || Ok(())).unwrap();
        assert_eq!(*mock.value.borrow(), None);
    }
}
