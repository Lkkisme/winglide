//! Fast Screen/Window Capture, Timeout-Protected COM `IUIAutomation`
//! Tree Snapshotter, and Window/Process Manager.

use crate::types::{
    is_masked_password_bullets, EnrichedUiNode, Rect, UiElement, WindowInfo, WinglideError,
};
use image::RgbaImage;
use std::sync::mpsc;
use std::time::Duration;

#[cfg(windows)]
pub(crate) struct ThreadPmv2DpiGuard(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);

#[cfg(windows)]
impl ThreadPmv2DpiGuard {
    pub(crate) fn enter() -> Self {
        use windows::Win32::UI::HiDpi::{
            SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let prev = unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
        };
        Self(prev)
    }
}

#[cfg(windows)]
impl Drop for ThreadPmv2DpiGuard {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe {
                let _ = windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

#[cfg(windows)]
struct DxgiOutputSession {
    monitor_key: isize,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    dupl: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    staging: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    desktop_bounds: Rect,
    is_bgra: bool,
    has_valid_frame: bool,
    last_used: std::time::Instant,
    /// Reusable 4-byte-aligned buffer for DXGI `GetFrameMoveRects` / `GetFrameDirtyRects` metadata.
    meta_buf: Vec<u32>,
    /// Cached previous target-window RGBA frame for O(Area(R)) fake-dirty overlay pixel filtering.
    prev_target_rect: Option<Rect>,
    prev_target_rgba: Vec<u8>,
}

/// Hardware change-detection sample produced by `dxgi_probe_change` (`GetFrameDirtyRects` +
/// `GetFrameMoveRects` + `CopySubresourceRegion` + row-wise byte diff).
#[derive(Debug, Clone)]
pub struct DxgiChangeSample {
    pub changed: bool,
    pub cursor_only: bool,
    pub dirty_roi: Option<Rect>,
    pub emit_roi_crop: bool,
    pub capture_ms: f64,
}

/// Pure closed-form geometry rule for DXGI change region & adaptive ROI crop routing:
/// `R = clamp(bbox((D U M_dst) intersect V) + pad, V)` and `emit_roi_crop = Area(R) / Area(V) <= 1/3`.
pub fn compute_dirty_roi_and_flag(
    dirty_rects: &[Rect],
    move_dst_rects: &[Rect],
    target_rect: Rect,
    pad_px: u32,
) -> (Option<Rect>, bool) {
    if target_rect.width == 0 || target_rect.height == 0 {
        return (None, false);
    }
    let v_left = target_rect.x;
    let v_top = target_rect.y;
    let v_right = target_rect.right();
    let v_bottom = target_rect.bottom();

    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;

    for r in dirty_rects.iter().chain(move_dst_rects.iter()) {
        if r.width == 0 || r.height == 0 {
            continue;
        }
        let ix0 = r.x.max(v_left);
        let iy0 = r.y.max(v_top);
        let ix1 = r.right().min(v_right);
        let iy1 = r.bottom().min(v_bottom);
        if ix1 > ix0 && iy1 > iy0 {
            min_x = min_x.min(ix0);
            min_y = min_y.min(iy0);
            max_x = max_x.max(ix1);
            max_y = max_y.max(iy1);
        }
    }
    if min_x >= max_x || min_y >= max_y {
        return (None, false);
    }
    let pad = pad_px as i32;
    let rx0 = min_x.saturating_sub(pad).clamp(v_left, v_right);
    let ry0 = min_y.saturating_sub(pad).clamp(v_top, v_bottom);
    let rx1 = max_x.saturating_add(pad).clamp(v_left, v_right);
    let ry1 = max_y.saturating_add(pad).clamp(v_top, v_bottom);
    if rx1 <= rx0 || ry1 <= ry0 {
        return (None, false);
    }
    let roi = Rect::new(rx0, ry0, (rx1 - rx0) as u32, (ry1 - ry0) as u32);
    let roi_area = (roi.width as u64).saturating_mul(roi.height as u64);
    let target_area = (target_rect.width as u64).saturating_mul(target_rect.height as u64);
    let emit_roi_crop = target_area > 0 && roi_area.saturating_mul(3) <= target_area;
    (Some(roi), emit_roi_crop)
}

/// Compare and patch `roi` rows inside `prev_rgba` (sized for `target_rect`), returning `(changed, roi_rgba)`.
/// Eliminates `WDA_EXCLUDEFROMCAPTURE` DWM fake-dirty self-oscillation in O(Area(R)) time.
pub fn diff_and_patch_roi_rgba(
    prev_rgba: &mut [u8],
    target_rect: Rect,
    roi: Rect,
    new_roi_rgba: &[u8],
) -> bool {
    let tw = target_rect.width as usize;
    let rw = roi.width as usize;
    let rh = roi.height as usize;
    let ox = roi.x.saturating_sub(target_rect.x) as usize;
    let oy = roi.y.saturating_sub(target_rect.y) as usize;
    if rw == 0
        || rh == 0
        || ox + rw > tw
        || oy + rh > target_rect.height as usize
        || new_roi_rgba.len() != rw * rh * 4
        || prev_rgba.len() != tw * (target_rect.height as usize) * 4
    {
        return true;
    }
    let row_bytes = rw * 4;
    let mut any_diff = false;
    for row in 0..rh {
        let src = &new_roi_rgba[row * row_bytes..(row + 1) * row_bytes];
        let dst_start = ((oy + row) * tw + ox) * 4;
        let dst = &mut prev_rgba[dst_start..dst_start + row_bytes];
        if dst != src {
            any_diff = true;
            dst.copy_from_slice(src);
        }
    }
    any_diff
}

#[cfg(test)]
mod dxgi_dirty_tests {
    use super::*;

    #[test]
    fn dirty_roi_unions_dirty_and_move_rects_and_enforces_one_third_rule() {
        let target = Rect::new(100, 100, 1200, 900); // area = 1,080,000
        let dirty = [Rect::new(200, 200, 100, 80), Rect::new(50, 50, 40, 40)]; // second outside target
        let moves = [Rect::new(260, 220, 100, 100)];
        let (roi_opt, emit) = compute_dirty_roi_and_flag(&dirty, &moves, target, 16);
        let roi = roi_opt.expect("roi present");
        assert_eq!(roi, Rect::new(184, 184, 192, 152));
        assert!(emit, "small local ROI (<= 1/3 area) should emit high-res crop");

        // Large page-wide dirty rect (> 1/3 area) suppresses redundant ROI crop.
        let large = [Rect::new(100, 100, 900, 700)];
        let (roi2, emit2) = compute_dirty_roi_and_flag(&large, &[], target, 0);
        assert_eq!(roi2, Some(Rect::new(100, 100, 900, 700)));
        assert!(!emit2, "large dirty area (> 1/3) must not double-send full+ROI");
    }

    #[test]
    fn diff_and_patch_suppresses_fake_dirty_overlay_oscillation() {
        let target = Rect::new(0, 0, 10, 10);
        let mut prev = vec![42u8; 10 * 10 * 4];
        let roi = Rect::new(2, 3, 4, 3);
        let identical = vec![42u8; 4 * 3 * 4];
        // Identical bytes (DWM fake-dirty from WDA_EXCLUDEFROMCAPTURE overlay) => false!
        assert!(!diff_and_patch_roi_rgba(&mut prev, target, roi, &identical));

        // Real single-pixel change inside ROI => true and patched in-place.
        let mut changed_buf = identical;
        changed_buf[0] = 99;
        assert!(diff_and_patch_roi_rgba(&mut prev, target, roi, &changed_buf));
        assert_eq!(prev[(3 * 10 + 2) * 4], 99);
        // Repeat identical frame => false again.
        assert!(!diff_and_patch_roi_rgba(&mut prev, target, roi, &changed_buf));
    }
}

#[cfg(windows)]
unsafe impl Send for DxgiOutputSession {}

#[cfg(windows)]
#[derive(Default)]
struct DxgiCacheState {
    sessions: Vec<DxgiOutputSession>,
    negative_until: Vec<(isize, std::time::Instant)>,
}

#[cfg(windows)]
const MAX_DXGI_MONITOR_SESSIONS: usize = 4;
#[cfg(windows)]
const DXGI_NEGATIVE_COOLDOWN: Duration = Duration::from_secs(10);

#[cfg(windows)]
fn dxgi_cache_state() -> &'static std::sync::Mutex<DxgiCacheState> {
    static STATE: std::sync::OnceLock<std::sync::Mutex<DxgiCacheState>> =
        std::sync::OnceLock::new();
    STATE.get_or_init(|| std::sync::Mutex::new(DxgiCacheState::default()))
}

#[cfg(windows)]
fn resolve_single_monitor_for_rect(
    rect: &Rect,
) -> Result<(windows::Win32::Graphics::Gdi::HMONITOR, Rect), WinglideError> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONULL,
    };

    let win_rect = RECT {
        left: rect.x,
        top: rect.y,
        right: rect.right(),
        bottom: rect.bottom(),
    };
    unsafe {
        let hmon = MonitorFromRect(&win_rect, MONITOR_DEFAULTTONULL);
        if hmon.is_invalid() {
            return Err(WinglideError::PlatformError(
                "rect does not map to an active display monitor".into(),
            ));
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return Err(WinglideError::PlatformError("GetMonitorInfoW failed".into()));
        }
        let rc = mi.rcMonitor;
        let mw = (rc.right - rc.left).max(0) as u32;
        let mh = (rc.bottom - rc.top).max(0) as u32;
        if mw == 0 || mh == 0 {
            return Err(WinglideError::PlatformError("monitor bounds empty".into()));
        }
        let mon_bounds = Rect::new(rc.left, rc.top, mw, mh);
        if rect.x < mon_bounds.x
            || rect.y < mon_bounds.y
            || rect.right() > mon_bounds.right()
            || rect.bottom() > mon_bounds.bottom()
        {
            return Err(WinglideError::PlatformError(
                "rect spans multiple monitors; using GDI virtual-desktop BitBlt".into(),
            ));
        }
        Ok((hmon, mon_bounds))
    }
}

#[cfg(windows)]
fn init_dxgi_session_for_monitor(
    target_hmon: windows::Win32::Graphics::Gdi::HMONITOR,
    expected_bounds: Rect,
) -> Result<DxgiOutputSession, WinglideError> {
    use windows::core::Interface as _;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, DXGI_ADAPTER_FLAG_SOFTWARE,
        DXGI_ERROR_NOT_FOUND,
    };

    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|e| WinglideError::PlatformError(format!("CreateDXGIFactory1: {e}")))?;

        let mut adapter_idx = 0u32;
        loop {
            let adapter1 = match factory.EnumAdapters1(adapter_idx) {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => {
                    return Err(WinglideError::PlatformError(format!("EnumAdapters1: {e}")));
                }
            };
            adapter_idx += 1;

            if let Ok(desc1) = adapter1.GetDesc1() {
                if (desc1.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                    continue;
                }
            }

            // Enumerate outputs owned directly by this adapter first. Once the adapter owning
            // `target_hmon` is found, we MUST return immediately (either `Ok` or `Err`) and NEVER
            // continue onto subsequent adapters -- preventing hybrid-GPU laptops from waking a
            // sleeping discrete GPU when the integrated display uses HDR/10-bit/rotation.
            let mut output_idx = 0u32;
            loop {
                let output = match adapter1.EnumOutputs(output_idx) {
                    Ok(o) => o,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                output_idx += 1;

                let Ok(out_desc) = output.GetDesc() else {
                    continue;
                };
                if !out_desc.AttachedToDesktop.as_bool() || out_desc.Monitor != target_hmon {
                    continue;
                }

                let dc = out_desc.DesktopCoordinates;
                let ow = (dc.right - dc.left).max(0) as u32;
                let oh = (dc.bottom - dc.top).max(0) as u32;
                if ow == 0 || oh == 0 {
                    return Err(WinglideError::PlatformError(
                        "DXGI output has zero desktop dimensions".into(),
                    ));
                }
                let out_bounds = Rect::new(dc.left, dc.top, ow, oh);
                if out_bounds != expected_bounds {
                    return Err(WinglideError::PlatformError(
                        "DXGI output bounds differed from PMv2 monitor bounds".into(),
                    ));
                }

                let base_adapter = adapter1.cast::<IDXGIAdapter>().map_err(|e| {
                    WinglideError::PlatformError(format!("cast IDXGIAdapter: {e}"))
                })?;
                let output1 = output.cast::<IDXGIOutput1>().map_err(|e| {
                    WinglideError::PlatformError(format!("cast IDXGIOutput1: {e}"))
                })?;

                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                let feature_levels = [D3D_FEATURE_LEVEL_11_0];
                D3D11CreateDevice(
                    Some(&base_adapter),
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| WinglideError::PlatformError(format!("D3D11CreateDevice: {e}")))?;
                let (Some(dev), Some(ctx)) = (device, context) else {
                    return Err(WinglideError::PlatformError(
                        "D3D11CreateDevice returned null device/context".into(),
                    ));
                };
                let dupl = output1.DuplicateOutput(&dev).map_err(|e| {
                    WinglideError::PlatformError(format!("IDXGIOutput1::DuplicateOutput: {e}"))
                })?;
                let dupl_desc = dupl.GetDesc();
                if dupl_desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                    && dupl_desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
                {
                    return Err(WinglideError::PlatformError(
                        "DXGI output is rotated; falling back to GDI".into(),
                    ));
                }
                let fmt = dupl_desc.ModeDesc.Format;
                let is_bgra = match fmt {
                    DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => true,
                    DXGI_FORMAT_R8G8B8A8_UNORM => false,
                    _ => {
                        return Err(WinglideError::PlatformError(format!(
                            "DXGI output format {:?} (e.g. HDR/10-bit) uses GDI fallback",
                            fmt
                        )));
                    }
                };
                if dupl_desc.ModeDesc.Width != ow || dupl_desc.ModeDesc.Height != oh {
                    return Err(WinglideError::PlatformError(
                        "DXGI mode dimensions mismatch desktop coordinates".into(),
                    ));
                }
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: ow,
                    Height: oh,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: fmt,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging_opt: Option<ID3D11Texture2D> = None;
                dev.CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))
                    .map_err(|e| WinglideError::PlatformError(format!("CreateTexture2D: {e}")))?;
                let Some(staging) = staging_opt else {
                    return Err(WinglideError::PlatformError(
                        "CreateTexture2D returned null staging texture".into(),
                    ));
                };
                return Ok(DxgiOutputSession {
                    monitor_key: target_hmon.0 as isize,
                    context: ctx,
                    dupl,
                    staging,
                    desktop_bounds: out_bounds,
                    is_bgra,
                    has_valid_frame: false,
                    last_used: std::time::Instant::now(),
                    meta_buf: Vec::new(),
                    prev_target_rect: None,
                    prev_target_rgba: Vec::new(),
                });
            }
        }
        Err(WinglideError::PlatformError(
            "no compatible DXGI Desktop Duplication output matched target HMONITOR".into(),
        ))
    }
}

#[cfg(windows)]
fn dxgi_capture_rect_cached(rect: &Rect) -> Result<RgbaImage, WinglideError> {
    use windows::core::Interface as _;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO,
    };

    let (target_hmon, mon_bounds) = resolve_single_monitor_for_rect(rect)?;
    let monitor_key = target_hmon.0 as isize;
    let now = std::time::Instant::now();

    let mut state = dxgi_cache_state()
        .lock()
        .map_err(|_| WinglideError::PlatformError("DXGI session mutex poisoned".into()))?;

    state.negative_until.retain(|(_, until)| *until > now);
    if state.negative_until.iter().any(|(k, _)| *k == monitor_key) {
        return Err(WinglideError::PlatformError(
            "DXGI monitor in negative-cache cooldown; using GDI".into(),
        ));
    }

    state
        .sessions
        .retain(|s| s.monitor_key != monitor_key || s.desktop_bounds == mon_bounds);
    let sess_idx = match state
        .sessions
        .iter()
        .position(|s| s.monitor_key == monitor_key)
    {
        Some(idx) => idx,
        None => match init_dxgi_session_for_monitor(target_hmon, mon_bounds) {
            Ok(new_sess) => {
                if state.sessions.len() >= MAX_DXGI_MONITOR_SESSIONS {
                    if let Some((lru_idx, _)) = state
                        .sessions
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, s)| s.last_used)
                    {
                        state.sessions.swap_remove(lru_idx);
                    }
                }
                state.sessions.push(new_sess);
                state.sessions.len() - 1
            }
            Err(init_err) => {
                state
                    .negative_until
                    .push((monitor_key, now + DXGI_NEGATIVE_COOLDOWN));
                return Err(init_err);
            }
        },
    };

    let sess = &mut state.sessions[sess_idx];
    sess.last_used = now;
    let wait_ms = if sess.has_valid_frame { 0u32 } else { 35u32 };

    unsafe {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res: Option<IDXGIResource> = None;
        match sess
            .dupl
            .AcquireNextFrame(wait_ms, &mut frame_info, &mut desktop_res)
        {
            Ok(()) => {
                let copy_ok = if let Some(res) = desktop_res {
                    if frame_info.LastPresentTime != 0 {
                        if let Ok(tex) = res.cast::<ID3D11Texture2D>() {
                            sess.context.CopyResource(&sess.staging, &tex);
                            sess.has_valid_frame = true;
                            // Consuming a fresh DXGI frame invalidates any prior change-probe
                            // baseline so `dxgi_probe_change` never diffs against an older frame.
                            sess.prev_target_rect = None;
                            sess.prev_target_rgba.clear();
                            true
                        } else {
                            sess.has_valid_frame
                        }
                    } else {
                        sess.has_valid_frame
                    }
                } else {
                    sess.has_valid_frame
                };
                let _ = sess.dupl.ReleaseFrame();
                if !copy_ok {
                    return Err(WinglideError::PlatformError(
                        "DXGI initial frame held cursor-only update".into(),
                    ));
                }
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if !sess.has_valid_frame {
                    return Err(WinglideError::PlatformError(
                        "DXGI initial frame timed out; falling back to GDI".into(),
                    ));
                }
            }
            Err(e)
                if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL =>
            {
                state.sessions.swap_remove(sess_idx);
                return Err(WinglideError::PlatformError(format!(
                    "DXGI access lost ({e}); falling back to GDI"
                )));
            }
            Err(e) => {
                state.sessions.swap_remove(sess_idx);
                state
                    .negative_until
                    .push((monitor_key, now + DXGI_NEGATIVE_COOLDOWN));
                return Err(WinglideError::PlatformError(format!("DXGI AcquireNextFrame: {e}")));
            }
        }

        let sess = &state.sessions[sess_idx];
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if let Err(e) = sess
            .context
            .Map(&sess.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        {
            state.sessions.swap_remove(sess_idx);
            return Err(WinglideError::PlatformError(format!(
                "D3D11 staging Map failed: {e}"
            )));
        }

        let rel_x = (rect.x - sess.desktop_bounds.x) as usize;
        let rel_y = (rect.y - sess.desktop_bounds.y) as usize;
        let w = rect.width as usize;
        let h = rect.height as usize;
        let row_bytes = w * 4;
        let pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData as *const u8;
        let is_bgra = sess.is_bgra;

        if src_base.is_null() || pitch < (rel_x + w) * 4 {
            sess.context.Unmap(&sess.staging, 0);
            return Err(WinglideError::PlatformError(
                "D3D11 mapped staging pitch invalid".into(),
            ));
        }

        let mut out = vec![0u8; row_bytes * h];
        for row in 0..h {
            let src_row = std::slice::from_raw_parts(
                src_base.add((rel_y + row) * pitch + rel_x * 4),
                row_bytes,
            );
            let dst_row = &mut out[row * row_bytes..(row + 1) * row_bytes];
            dst_row.copy_from_slice(src_row);
            if is_bgra {
                for px in dst_row.chunks_exact_mut(4) {
                    px.swap(0, 2);
                    px[3] = 255;
                }
            } else {
                for px in dst_row.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }
        sess.context.Unmap(&sess.staging, 0);
        // Reseed change-probe baseline with the exact fresh frame we just extracted so a
        // subsequent `dxgi_probe_change(&vp, ...)` runs real dirty-rect + fake-dirty filtering.
        let sess_mut = &mut state.sessions[sess_idx];
        sess_mut.prev_target_rect = Some(*rect);
        sess_mut.prev_target_rgba = out.clone();

        RgbaImage::from_raw(rect.width, rect.height, out)
            .ok_or_else(|| WinglideError::PlatformError("DXGI RgbaImage::from_raw failed".into()))
    }
}

/// Hardware-accelerated change-driven DXGI probe (`GetFrameMoveRects` + `GetFrameDirtyRects` +
/// `CopySubresourceRegion` + O(Area(R)) pixel byte diff) that returns `changed = false` with
/// zero GPU copies on timeouts/cursor-only updates and suppresses DWM fake-dirty overlay flashes.
#[cfg(windows)]
pub fn dxgi_probe_change(
    target_rect: &Rect,
    wait_ms: u32,
    pad_px: u32,
) -> Result<DxgiChangeSample, WinglideError> {
    use windows::core::Interface as _;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Texture2D, D3D11_BOX, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
    };

    let t0 = std::time::Instant::now();
    let _dpi_guard = ThreadPmv2DpiGuard::enter();
    let (target_hmon, mon_bounds) = resolve_single_monitor_for_rect(target_rect)?;
    let monitor_key = target_hmon.0 as isize;
    let now = std::time::Instant::now();
    let clamped_wait = wait_ms.min(50);

    let mut state = dxgi_cache_state()
        .lock()
        .map_err(|_| WinglideError::PlatformError("DXGI session mutex poisoned".into()))?;
    state.negative_until.retain(|(_, until)| *until > now);
    if state.negative_until.iter().any(|(k, _)| *k == monitor_key) {
        return Err(WinglideError::PlatformError(
            "DXGI monitor in negative-cache cooldown".into(),
        ));
    }
    state
        .sessions
        .retain(|s| s.monitor_key != monitor_key || s.desktop_bounds == mon_bounds);
    let sess_idx = match state
        .sessions
        .iter()
        .position(|s| s.monitor_key == monitor_key)
    {
        Some(idx) => idx,
        None => match init_dxgi_session_for_monitor(target_hmon, mon_bounds) {
            Ok(new_sess) => {
                if state.sessions.len() >= MAX_DXGI_MONITOR_SESSIONS {
                    if let Some((lru_idx, _)) = state
                        .sessions
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, s)| s.last_used)
                    {
                        state.sessions.swap_remove(lru_idx);
                    }
                }
                state.sessions.push(new_sess);
                state.sessions.len() - 1
            }
            Err(init_err) => {
                state
                    .negative_until
                    .push((monitor_key, now + DXGI_NEGATIVE_COOLDOWN));
                return Err(init_err);
            }
        },
    };

    let sess = &mut state.sessions[sess_idx];
    sess.last_used = now;
    let need_seed = sess.prev_target_rect != Some(*target_rect)
        || sess.prev_target_rgba.len() != (target_rect.width as usize) * (target_rect.height as usize) * 4;

    unsafe {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res: Option<IDXGIResource> = None;
        match sess
            .dupl
            .AcquireNextFrame(clamped_wait, &mut frame_info, &mut desktop_res)
        {
            Ok(()) => {
                if frame_info.LastPresentTime == 0 {
                    let _ = sess.dupl.ReleaseFrame();
                    return Ok(DxgiChangeSample {
                        changed: false,
                        cursor_only: true,
                        dirty_roi: None,
                        emit_roi_crop: false,
                        capture_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    });
                }

                let mut dirty_rects = Vec::<Rect>::new();
                let mut move_rects = Vec::<Rect>::new();
                let mut meta_ok = false;

                if !need_seed && frame_info.TotalMetadataBufferSize > 0 {
                    let meta_sz = frame_info.TotalMetadataBufferSize as usize;
                    let words_needed = meta_sz.div_ceil(4).max(1);
                    if sess.meta_buf.len() < words_needed {
                        sess.meta_buf.resize(words_needed, 0);
                    }
                    let buf_bytes = (sess.meta_buf.len() * 4) as u32;
                    let mut move_bytes = 0u32;
                    let move_res = sess.dupl.GetFrameMoveRects(
                        buf_bytes,
                        sess.meta_buf.as_mut_ptr() as *mut DXGI_OUTDUPL_MOVE_RECT,
                        &mut move_bytes,
                    );
                    if move_res.is_ok() {
                        let m_cnt = (move_bytes as usize)
                            / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                        let slice = std::slice::from_raw_parts(
                            sess.meta_buf.as_ptr() as *const DXGI_OUTDUPL_MOVE_RECT,
                            m_cnt,
                        );
                        for m in slice {
                            let r = m.DestinationRect;
                            let w = (r.right - r.left).max(0) as u32;
                            let h = (r.bottom - r.top).max(0) as u32;
                            if w > 0 && h > 0 {
                                move_rects.push(Rect::new(
                                    sess.desktop_bounds.x + r.left,
                                    sess.desktop_bounds.y + r.top,
                                    w,
                                    h,
                                ));
                            }
                        }
                        let mut dirty_bytes = 0u32;
                        let dirty_res = sess.dupl.GetFrameDirtyRects(
                            buf_bytes,
                            sess.meta_buf.as_mut_ptr() as *mut RECT,
                            &mut dirty_bytes,
                        );
                        if dirty_res.is_ok() {
                            let d_cnt = (dirty_bytes as usize) / std::mem::size_of::<RECT>();
                            let dslice = std::slice::from_raw_parts(
                                sess.meta_buf.as_ptr() as *const RECT,
                                d_cnt,
                            );
                            for r in dslice {
                                let w = (r.right - r.left).max(0) as u32;
                                let h = (r.bottom - r.top).max(0) as u32;
                                if w > 0 && h > 0 {
                                    dirty_rects.push(Rect::new(
                                        sess.desktop_bounds.x + r.left,
                                        sess.desktop_bounds.y + r.top,
                                        w,
                                        h,
                                    ));
                                }
                            }
                            meta_ok = true;
                        }
                    }
                }

                // Conservative fallback: if initial seed or metadata failed on a real present
                // frame, inspect the entire target_rect.
                let (roi, emit_roi_crop) = if need_seed || !meta_ok {
                    (*target_rect, false)
                } else {
                    match compute_dirty_roi_and_flag(&dirty_rects, &move_rects, *target_rect, pad_px) {
                        (Some(r), emit) => (r, emit),
                        (None, _) => {
                            // Desktop presented outside `target_rect`: `sess.staging` is now stale
                            // relative to the live monitor, so invalidate `has_valid_frame`.
                            sess.has_valid_frame = false;
                            let _ = sess.dupl.ReleaseFrame();
                            return Ok(DxgiChangeSample {
                                changed: false,
                                cursor_only: false,
                                dirty_roi: None,
                                emit_roi_crop: false,
                                capture_ms: t0.elapsed().as_secs_f64() * 1000.0,
                            });
                        }
                    }
                };

                let Some(res) = desktop_res else {
                    sess.has_valid_frame = false;
                    let _ = sess.dupl.ReleaseFrame();
                    return Err(WinglideError::PlatformError("DXGI missing desktop resource".into()));
                };
                let tex = match res.cast::<ID3D11Texture2D>() {
                    Ok(t) => t,
                    Err(e) => {
                        sess.has_valid_frame = false;
                        let _ = sess.dupl.ReleaseFrame();
                        return Err(WinglideError::PlatformError(format!("DXGI cast texture: {e}")));
                    }
                };

                let src_left = (roi.x - sess.desktop_bounds.x).max(0) as u32;
                let src_top = (roi.y - sess.desktop_bounds.y).max(0) as u32;
                let copy_box = D3D11_BOX {
                    left: src_left,
                    top: src_top,
                    front: 0,
                    right: (src_left + roi.width).min(sess.desktop_bounds.width),
                    bottom: (src_top + roi.height).min(sess.desktop_bounds.height),
                    back: 1,
                };
                sess.context.CopySubresourceRegion(
                    &sess.staging,
                    0,
                    src_left,
                    src_top,
                    0,
                    &tex,
                    0,
                    Some(&copy_box),
                );
                // Partial ROI copy leaves the rest of `sess.staging` older than the released frame,
                // so only a full-desktop copy may mark `has_valid_frame = true`.
                sess.has_valid_frame = roi == sess.desktop_bounds;
                let _ = sess.dupl.ReleaseFrame();

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if let Err(e) = sess
                    .context
                    .Map(&sess.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                {
                    state.sessions.swap_remove(sess_idx);
                    return Err(WinglideError::PlatformError(format!("D3D11 Map failed: {e}")));
                }

                let rw = roi.width as usize;
                let rh = roi.height as usize;
                let row_bytes = rw * 4;
                let pitch = mapped.RowPitch as usize;
                let src_base = mapped.pData as *const u8;
                let is_bgra = sess.is_bgra;
                if src_base.is_null() || pitch < (src_left as usize + rw) * 4 {
                    sess.context.Unmap(&sess.staging, 0);
                    return Err(WinglideError::PlatformError(
                        "D3D11 mapped staging pitch invalid".into(),
                    ));
                }

                let mut roi_rgba = vec![0u8; row_bytes * rh];
                for row in 0..rh {
                    let src_row = std::slice::from_raw_parts(
                        src_base.add((src_top as usize + row) * pitch + (src_left as usize) * 4),
                        row_bytes,
                    );
                    let dst_row = &mut roi_rgba[row * row_bytes..(row + 1) * row_bytes];
                    dst_row.copy_from_slice(src_row);
                    if is_bgra {
                        for px in dst_row.as_chunks_mut::<4>().0 {
                            px.swap(0, 2);
                            px[3] = 255;
                        }
                    } else {
                        for px in dst_row.as_chunks_mut::<4>().0 {
                            px[3] = 255;
                        }
                    }
                }
                sess.context.Unmap(&sess.staging, 0);

                let changed = if need_seed {
                    sess.prev_target_rect = Some(*target_rect);
                    sess.prev_target_rgba = roi_rgba.clone();
                    true
                } else {
                    diff_and_patch_roi_rgba(
                        &mut sess.prev_target_rgba,
                        *target_rect,
                        roi,
                        &roi_rgba,
                    )
                };

                if !changed {
                    return Ok(DxgiChangeSample {
                        changed: false,
                        cursor_only: false,
                        dirty_roi: Some(roi),
                        emit_roi_crop: false,
                        capture_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    });
                }

                Ok(DxgiChangeSample {
                    changed: true,
                    cursor_only: false,
                    dirty_roi: Some(roi),
                    emit_roi_crop,
                    capture_ms: t0.elapsed().as_secs_f64() * 1000.0,
                })
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(DxgiChangeSample {
                changed: false,
                cursor_only: false,
                dirty_roi: None,
                emit_roi_crop: false,
                capture_ms: t0.elapsed().as_secs_f64() * 1000.0,
            }),
            Err(e)
                if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL =>
            {
                state.sessions.swap_remove(sess_idx);
                Err(WinglideError::PlatformError(format!("DXGI access lost: {e}")))
            }
            Err(e) => {
                state.sessions.swap_remove(sess_idx);
                state
                    .negative_until
                    .push((monitor_key, now + DXGI_NEGATIVE_COOLDOWN));
                Err(WinglideError::PlatformError(format!(
                    "DXGI AcquireNextFrame: {e}"
                )))
            }
        }
    }
}

#[cfg(not(windows))]
pub fn dxgi_probe_change(
    _target_rect: &Rect,
    _wait_ms: u32,
    _pad_px: u32,
) -> Result<DxgiChangeSample, WinglideError> {
    Err(WinglideError::PlatformError(
        "DXGI probe requires Windows".into(),
    ))
}

// ---------------------------------------------------------------------------
// ScreenCapturer
// ---------------------------------------------------------------------------

pub struct ScreenCapturer {
    pub allow_synthetic_fallback: bool,
}

impl Default for ScreenCapturer {
    fn default() -> Self {
        Self {
            allow_synthetic_fallback: false,
        }
    }
}

impl ScreenCapturer {
    pub fn new(allow_synthetic_fallback: bool) -> Self {
        Self {
            allow_synthetic_fallback,
        }
    }

    pub fn capture_rect(&self, rect: Rect) -> Result<RgbaImage, WinglideError> {
        if rect.width == 0 || rect.height == 0 {
            return Err(WinglideError::InvalidArgument(
                "zero capture dimensions".into(),
            ));
        }
        if rect.width > 16384 || rect.height > 16384 {
            return Err(WinglideError::InvalidArgument(
                "capture dimensions exceed 16384px limit".into(),
            ));
        }

        #[cfg(windows)]
        {
            if let Ok(img) = self.capture_rect_dxgi(&rect) {
                return Ok(img);
            }
            match self.capture_rect_gdi(&rect) {
                Ok(img) => return Ok(img),
                Err(e) => {
                    if self.allow_synthetic_fallback {
                        return Ok(Self::synthesize_test_canvas(rect.width, rect.height));
                    }
                    return Err(e);
                }
            }
        }

        #[cfg(not(windows))]
        {
            if self.allow_synthetic_fallback {
                Ok(Self::synthesize_test_canvas(rect.width, rect.height))
            } else {
                Err(WinglideError::PlatformError(
                    "screen capture not available on this platform".into(),
                ))
            }
        }
    }

    #[cfg(windows)]
    fn capture_rect_dxgi(&self, rect: &Rect) -> Result<RgbaImage, WinglideError> {
        let _dpi_guard = ThreadPmv2DpiGuard::enter();
        dxgi_capture_rect_cached(rect)
    }

    #[cfg(windows)]
    fn capture_rect_gdi(&self, rect: &Rect) -> Result<RgbaImage, WinglideError> {
        use windows::Win32::Graphics::Gdi::{
            BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
            GetDC, GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
            DIB_RGB_COLORS, SRCCOPY,
        };

        unsafe {
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let hdc_screen = GetDC(None);
            if hdc_screen.is_invalid() {
                return Err(WinglideError::PlatformError("GetDC(None) failed".into()));
            }

            let hdc_mem = CreateCompatibleDC(hdc_screen);
            if hdc_mem.is_invalid() {
                ReleaseDC(None, hdc_screen);
                return Err(WinglideError::PlatformError("CreateCompatibleDC failed".into()));
            }

            let w = rect.width as i32;
            let h = rect.height as i32;

            let hbm = CreateCompatibleBitmap(hdc_screen, w, h);
            if hbm.is_invalid() {
                let _ = DeleteDC(hdc_mem);
                ReleaseDC(None, hdc_screen);
                return Err(WinglideError::PlatformError(
                    "CreateCompatibleBitmap failed".into(),
                ));
            }

            let old_bm = SelectObject(hdc_mem, hbm);

            let ok = BitBlt(hdc_mem, 0, 0, w, h, hdc_screen, rect.x, rect.y, SRCCOPY);
            if ok.is_err() {
                SelectObject(hdc_mem, old_bm);
                let _ = DeleteObject(hbm);
                let _ = DeleteDC(hdc_mem);
                ReleaseDC(None, hdc_screen);
                return Err(WinglideError::PlatformError("BitBlt failed".into()));
            }

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0 as u32,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut buf: Vec<u8> = vec![0u8; (w as usize) * (h as usize) * 4];

            // Win32 GDI precondition: deselect `hbm` from `hdc_mem` before calling `GetDIBits`.
            SelectObject(hdc_mem, old_bm);

            let lines = GetDIBits(
                hdc_mem,
                hbm,
                0,
                h as u32,
                Some(buf.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );

            let _ = DeleteObject(hbm);
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);

            if lines <= 0 || lines as u32 != rect.height {
                return Err(WinglideError::PlatformError(format!(
                    "GetDIBits returned {lines} lines, expected {}",
                    rect.height
                )));
            }

            // BGRA -> RGBA (force opaque alpha=255 because GDI BI_RGB leaves rgbReserved=0)
            for pixel in buf.chunks_exact_mut(4) {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }

            RgbaImage::from_raw(rect.width, rect.height, buf).ok_or_else(|| {
                WinglideError::PlatformError("RgbaImage::from_raw failed".into())
            })
        }
    }

    fn synthesize_test_canvas(width: u32, height: u32) -> RgbaImage {
        let mut img = RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let r = ((x * 7 + y * 13) % 256) as u8;
                let g = ((x * 11 + y * 3) % 256) as u8;
                let b = ((x * 5 + y * 17) % 256) as u8;
                img.put_pixel(x, y, image::Rgba([r, g, b, 255]));
            }
        }
        img
    }

    pub fn capture_primary(&self) -> Result<(RgbaImage, Rect), WinglideError> {
        let (w, h) = Self::primary_screen_size();
        let rect = Rect::new(0, 0, w, h);
        let img = self.capture_rect(rect)?;
        Ok((img, rect))
    }

    #[cfg(windows)]
    pub fn virtual_desktop_rect() -> Rect {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        unsafe {
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if w > 0 && h > 0 {
                Rect::new(x, y, w as u32, h as u32)
            } else {
                let (pw, ph) = Self::primary_screen_size();
                Rect::new(0, 0, pw, ph)
            }
        }
    }

    #[cfg(not(windows))]
    pub fn virtual_desktop_rect() -> Rect {
        let (pw, ph) = Self::primary_screen_size();
        Rect::new(0, 0, pw, ph)
    }

    #[cfg(windows)]
    pub fn primary_screen_size() -> (u32, u32) {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
        unsafe {
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let cx = GetSystemMetrics(SM_CXSCREEN);
            let cy = GetSystemMetrics(SM_CYSCREEN);
            if cx > 0 && cy > 0 {
                (cx as u32, cy as u32)
            } else {
                (1920, 1080)
            }
        }
    }

    #[cfg(not(windows))]
    pub fn primary_screen_size() -> (u32, u32) {
        (1920, 1080)
    }

    pub fn encode_png_bytes(img: &RgbaImage) -> Result<Vec<u8>, WinglideError> {
        let mut buf = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new_with_quality(
            &mut buf,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Sub,
        );
        image::ImageEncoder::write_image(
            encoder,
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| WinglideError::IoError(format!("PNG encode failed: {e}")))?;
        Ok(buf)
    }

    pub fn encode_png_base64(img: &RgbaImage) -> Result<String, WinglideError> {
        use base64::Engine;
        let bytes = Self::encode_png_bytes(img)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(&bytes))
    }

    pub fn encode_jpeg_bytes(img: &RgbaImage, quality: u8) -> Result<Vec<u8>, WinglideError> {
        let (w, h) = (img.width(), img.height());
        let src = img.as_raw();
        let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for px in src.chunks_exact(4) {
            let a = px[3] as u32;
            if a == 255 {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(px[2]);
            } else {
                let inv = 255 - a;
                rgb.push(((px[0] as u32 * a + 255 * inv + 127) / 255) as u8);
                rgb.push(((px[1] as u32 * a + 255 * inv + 127) / 255) as u8);
                rgb.push(((px[2] as u32 * a + 255 * inv + 127) / 255) as u8);
            }
        }
        let mut buf = Vec::new();
        let encoder =
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(10, 100));
        image::ImageEncoder::write_image(
            encoder,
            &rgb,
            w,
            h,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| WinglideError::IoError(format!("JPEG encode failed: {e}")))?;
        Ok(buf)
    }

    /// Fast 8-bit fixed-point (`1/256` subpixel) 4-channel RGBA8 bilinear resizer (avoids
    /// two-pass floating-point `FilterType::Triangle` overhead and 16MB `f32` heap allocations).
    pub fn resize_rgba_bilinear_fast(img: &RgbaImage, nw: u32, nh: u32) -> RgbaImage {
        let (sw, sh) = (img.width(), img.height());
        let dw = nw.max(1);
        let dh = nh.max(1);
        if sw == 0 || sh == 0 {
            return RgbaImage::new(dw, dh);
        }
        if sw == dw && sh == dh {
            return img.clone();
        }
        let src = img.as_raw();
        let src_stride = (sw as usize) * 4;
        let mut dst = vec![0u8; (dw as usize) * (dh as usize) * 4];

        let mut x_tab: Vec<(usize, usize, u32)> = Vec::with_capacity(dw as usize);
        for dx in 0..dw {
            let src_fp = (((dx as u128) * 2 + 1) * (sw as u128) * 128) / (dw as u128);
            let center = src_fp.saturating_sub(128);
            let x0 = ((center >> 8) as usize).min((sw - 1) as usize);
            let x1 = (x0 + 1).min((sw - 1) as usize);
            let wx = if src_fp < 128 { 0 } else { (center & 0xFF) as u32 };
            x_tab.push((x0 * 4, x1 * 4, wx));
        }

        for dy in 0..dh {
            let src_fp = (((dy as u128) * 2 + 1) * (sh as u128) * 128) / (dh as u128);
            let center = src_fp.saturating_sub(128);
            let y0 = ((center >> 8) as usize).min((sh - 1) as usize);
            let y1 = (y0 + 1).min((sh - 1) as usize);
            let wy = if src_fp < 128 { 0 } else { (center & 0xFF) as u32 };
            let inv_wy = 256 - wy;

            let row0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
            let row1 = &src[y1 * src_stride..(y1 + 1) * src_stride];
            let dst_row_start = (dy as usize) * (dw as usize) * 4;
            let dst_row = &mut dst[dst_row_start..dst_row_start + (dw as usize) * 4];

            for (dx, &(ox0, ox1, wx)) in x_tab.iter().enumerate() {
                let inv_wx = 256 - wx;
                let w00 = inv_wx * inv_wy;
                let w10 = wx * inv_wy;
                let w01 = inv_wx * wy;
                let w11 = wx * wy;
                let out_off = dx * 4;
                for c in 0..4 {
                    let v = (row0[ox0 + c] as u32) * w00
                        + (row0[ox1 + c] as u32) * w10
                        + (row1[ox0 + c] as u32) * w01
                        + (row1[ox1 + c] as u32) * w11;
                    dst_row[out_off + c] = ((v + 32768) >> 16) as u8;
                }
            }
        }

        RgbaImage::from_raw(dw, dh, dst).unwrap_or_else(|| img.clone())
    }
}

// ---------------------------------------------------------------------------
// UiaSnapshotter
// ---------------------------------------------------------------------------

const DEFAULT_TIMEOUT_MS: u64 = 1500;
const MAX_UIA_NODES: usize = 800;

pub struct UiaSnapshotter {
    pub timeout_ms: u64,
}

impl Default for UiaSnapshotter {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }
    }
}

impl UiaSnapshotter {
    pub fn new(timeout_ms: u64) -> Self {
        Self { timeout_ms }
    }

    /// Raw (unfiltered, untruncated, untagged) UIA nodes, optionally scoped to one top-level
    /// window. Callers must scope/filter first and then run `filter_and_assign_tags`.
    pub fn snapshot_raw_nodes(&self, target_hwnd: Option<u64>) -> Result<Vec<UiElement>, WinglideError> {
        self.snapshot_raw_nodes_internal(target_hwnd, true, false)
    }

    /// Raw (unfiltered, untagged) UIA nodes enriched with `RuntimeId`, pattern-availability
    /// mask, bounded non-password value preview and expand state, all read from the same
    /// `FindAllBuildCache` round-trip. Scoping to `target_hwnd` never focuses or raises it.
    pub fn snapshot_enriched_raw_nodes(
        &self,
        target_hwnd: Option<u64>,
        include_behind_fg: bool,
        include_text: bool,
    ) -> Result<Vec<EnrichedUiNode>, WinglideError> {
        #[cfg(windows)]
        {
            self.run_uia_walk_worker(move |budget_ms, cancel| {
                Self::uia_walk_windows_scoped_enriched(
                    budget_ms,
                    target_hwnd,
                    include_behind_fg,
                    include_text,
                    Some(cancel),
                )
            })
        }

        #[cfg(not(windows))]
        {
            let _ = (target_hwnd, include_behind_fg, include_text);
            Ok(Vec::new())
        }
    }

    fn snapshot_raw_nodes_internal(
        &self,
        target_hwnd: Option<u64>,
        include_behind_fg: bool,
        include_text: bool,
    ) -> Result<Vec<UiElement>, WinglideError> {
        #[cfg(windows)]
        {
            self.run_uia_walk_worker(move |budget_ms, cancel| {
                Self::uia_walk_windows_scoped(
                    budget_ms,
                    target_hwnd,
                    include_behind_fg,
                    include_text,
                    Some(cancel),
                )
            })
        }

        #[cfg(not(windows))]
        {
            let _ = (target_hwnd, include_behind_fg, include_text);
            Ok(Vec::new())
        }
    }

    /// Runs a UIA walk on a detached worker thread bounded by `self.timeout_ms`, so a hung
    /// provider can never freeze the caller.
    #[cfg(windows)]
    fn run_uia_walk_worker<T, F>(&self, walk: F) -> Result<Vec<T>, WinglideError>
    where
        T: Send + 'static,
        F: FnOnce(
                u64,
                std::sync::Arc<std::sync::atomic::AtomicBool>,
            ) -> Result<Vec<T>, WinglideError>
            + Send
            + 'static,
    {
        {
            // The worker gets a strictly smaller budget than the caller's wait so a heavy app
            // that hits the worker deadline still delivers its partial node list in time.
            let worker_budget_ms = self.timeout_ms.saturating_sub(100).max(50);
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cancel_worker = std::sync::Arc::clone(&cancel);
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let nodes = walk(worker_budget_ms, cancel_worker);
                let _ = tx.send(nodes);
            });
            match rx.recv_timeout(Duration::from_millis(self.timeout_ms.saturating_add(50))) {
                Ok(nodes) => nodes,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    Err(WinglideError::Timeout(format!(
                        "UIA snapshot timed out after {}ms",
                        self.timeout_ms
                    )))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    Err(WinglideError::PlatformError("UIA worker thread panicked".into()))
                }
            }
        }
    }

    pub fn snapshot_with_provider<F>(&self, provider: F) -> Result<Vec<UiElement>, WinglideError>
    where
        F: FnOnce() -> Vec<UiElement> + Send + 'static,
    {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_worker = std::sync::Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if cancel_worker.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let nodes = provider();
            if !cancel_worker.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = tx.send(nodes);
            }
        });

        let raw = rx
            .recv_timeout(Duration::from_millis(self.timeout_ms))
            .map_err(|e| {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                match e {
                    mpsc::RecvTimeoutError::Timeout => WinglideError::Timeout(format!(
                        "UIA snapshot timed out after {}ms",
                        self.timeout_ms
                    )),
                    mpsc::RecvTimeoutError::Disconnected => {
                        WinglideError::PlatformError("UIA worker thread panicked".into())
                    }
                }
            })?;

        let viewport = Rect::new(-32768, -32768, i32::MAX as u32, i32::MAX as u32);
        Ok(Self::filter_and_assign_tags(raw, viewport))
    }

    pub fn filter_and_assign_tags(raw_nodes: Vec<UiElement>, viewport: Rect) -> Vec<UiElement> {
        Self::filter_and_assign_tags_enriched(
            raw_nodes.into_iter().map(EnrichedUiNode::from).collect(),
            viewport,
        )
        .into_iter()
        .map(|n| n.element)
        .collect()
    }

    /// Filter / dedup / IoU-suppress / reading-order / tag assignment shared by plain and
    /// enriched snapshots; each node's UIA metadata travels with its `element` untouched.
    pub fn filter_and_assign_tags_enriched(
        raw_nodes: Vec<EnrichedUiNode>,
        viewport: Rect,
    ) -> Vec<EnrichedUiNode> {
        let mut filtered: Vec<EnrichedUiNode> = raw_nodes
            .into_iter()
            .filter(|n| {
                let n = &n.element;
                if !n.is_enabled {
                    return false;
                }
                if n.is_offscreen {
                    return false;
                }
                let b = &n.bounds;
                if b.width < 4 || b.height < 4 {
                    return false;
                }
                if b.area() == 0 {
                    return false;
                }
                if !viewport.intersects(b) {
                    return false;
                }
                true
            })
            .collect();

        // Deduplicate by (hwnd, bounds), preferring leaf actionable controls over container wrappers
        // (e.g. Document/ListItem/Custom) and preferring nodes that carry a name or automation_id.
        // Selectable item cards (`ListItem`/`DataItem`/`TreeItem` implementing `SelectionItemPattern`
        // or carrying explicit `checked=` state) are excluded from disposable-wrapper ordering and
        // never collapsed away by an identical-bounds non-selectable leaf.
        let is_container_wrapper = |ct: &str, no_label: bool| {
            let lc = ct.to_ascii_lowercase();
            matches!(
                lc.as_str(),
                "document"
                    | "list"
                    | "datagrid"
                    | "table"
                    | "tree"
                    | "listitem"
                    | "treeitem"
                    | "dataitem"
                    | "row"
                    | "toolbar"
                    | "menubar"
                    | "unknown"
            ) || (lc == "custom" && no_label)
                || lc == "text"
        };
        let is_item_card = |ct: &str| {
            matches!(
                ct.to_ascii_lowercase().as_str(),
                "listitem" | "dataitem" | "treeitem" | "row"
            )
        };
        let checked_state_of = |cls: &str| -> Option<bool> {
            if cls.contains("checked=true") {
                Some(true)
            } else if cls.contains("checked=false") {
                Some(false)
            } else {
                None
            }
        };
        let checked_rank = |cls: &str| -> u8 {
            match checked_state_of(cls) {
                Some(true) => 0,
                Some(false) => 1,
                None => 2,
            }
        };
        let has_selection_state = |cls: &str| checked_state_of(cls).is_some();
        let is_selectable_item_card = |node: &EnrichedUiNode| {
            (is_item_card(node.element.control_type.as_str())
                || node.element.control_type.eq_ignore_ascii_case("gridcell"))
                && (has_selection_state(&node.element.class_name)
                    || (node.pattern_mask & crate::types::UIA_PAT_SELECTION_ITEM) != 0)
        };
        filtered.sort_by_key(|node| {
            let n = &node.element;
            let selectable_card = is_selectable_item_card(node);
            let no_label = n.name.trim().is_empty() && n.automation_id.trim().is_empty();
            let disposable_wrapper =
                is_container_wrapper(n.control_type.as_str(), no_label) && !selectable_card;
            (
                n.hwnd,
                n.bounds.x,
                n.bounds.y,
                n.bounds.width,
                n.bounds.height,
                disposable_wrapper,
                !selectable_card,
                checked_rank(&n.class_name),
                no_label,
                n.name.trim().is_empty(),
                n.automation_id.trim().is_empty(),
            )
        });
        filtered.dedup_by(|a, b| {
            a.element.hwnd == b.element.hwnd
                && a.element.bounds == b.element.bounds
                && is_selectable_item_card(a) == is_selectable_item_card(b)
                && (checked_state_of(&a.element.class_name).is_none()
                    || checked_state_of(&a.element.class_name)
                        == checked_state_of(&b.element.class_name))
        });

        // Order leaf actionable controls ahead of disposable container wrappers (`ListItem`,
        // `DataItem`, etc.) before IoU suppression so enclosing wrappers at `(y - 1)` never
        // shadow inner leaf controls.
        filtered.sort_by_key(|node| {
            let n = &node.element;
            let selectable_card = is_selectable_item_card(node);
            let no_label = n.name.trim().is_empty() && n.automation_id.trim().is_empty();
            let disposable_wrapper =
                is_container_wrapper(n.control_type.as_str(), no_label) && !selectable_card;
            (
                n.hwnd,
                disposable_wrapper,
                !selectable_card,
                checked_rank(&n.class_name),
                no_label,
                n.name.trim().is_empty(),
                n.automation_id.trim().is_empty(),
                n.bounds.area(),
            )
        });

        // Suppress same-HWND redundant overlaps while strictly preserving selectable cards:
        // 1. High-overlap (`IoU >= 3/4`) disposable container wrapper over a kept leaf, or
        //    identical-role/label duplicate accessibility node whose selection/checked metadata
        //    is already represented on the kept node.
        // 2. Enclosing `ListItem`/`DataItem`/`TreeItem` WITHOUT SelectionItem/`checked` state when
        //    either an inner kept leaf matches its exact non-empty normalized name OR the clipped
        //    areas of inner kept actionable leaves cover `>= 60%` of the wrapper's area (so large
        //    clickable cards containing only a tiny `<15%` info icon are NEVER dropped).
        // Exact 2D union area of axis-aligned rectangles via coordinate-compressed sweep-line,
        // preventing overlapping sibling leaves inside a large card from double-counting toward
        // the `>= 60%` coverage threshold.
        fn rect_union_area(rects: &[Rect]) -> u128 {
            if rects.is_empty() {
                return 0;
            }
            let mut xs: Vec<i32> = Vec::with_capacity(rects.len() * 2);
            for r in rects {
                xs.push(r.x);
                xs.push(r.right());
            }
            xs.sort_unstable();
            xs.dedup();
            let mut area: u128 = 0;
            let mut ys: Vec<(i32, i32)> = Vec::new();
            for win in xs.windows(2) {
                let (x0, x1) = (win[0], win[1]);
                let dx = (x1 as i64 - x0 as i64).max(0) as u128;
                if dx == 0 {
                    continue;
                }
                ys.clear();
                for r in rects {
                    if r.x <= x0 && r.right() >= x1 {
                        ys.push((r.y, r.bottom()));
                    }
                }
                if ys.is_empty() {
                    continue;
                }
                ys.sort_unstable();
                let mut cur_y0 = ys[0].0;
                let mut cur_y1 = ys[0].1;
                let mut covered_y: u128 = 0;
                for &(y0, y1) in &ys[1..] {
                    if y0 <= cur_y1 {
                        cur_y1 = cur_y1.max(y1);
                    } else {
                        covered_y = covered_y
                            .saturating_add((cur_y1 as i64 - cur_y0 as i64).max(0) as u128);
                        cur_y0 = y0;
                        cur_y1 = y1;
                    }
                }
                covered_y =
                    covered_y.saturating_add((cur_y1 as i64 - cur_y0 as i64).max(0) as u128);
                area = area.saturating_add(dx.saturating_mul(covered_y));
            }
            area
        }

        let mut deduped: Vec<EnrichedUiNode> = Vec::with_capacity(filtered.len());
        for cand_node in filtered {
            let cand = &cand_node.element;
            let cand_no_label =
                cand.name.trim().is_empty() && cand.automation_id.trim().is_empty();
            let cand_selectable_card = is_selectable_item_card(&cand_node);
            let cand_checked = checked_state_of(&cand.class_name);
            let cand_is_wrapper =
                is_container_wrapper(cand.control_type.as_str(), cand_no_label)
                    && !cand_selectable_card;
            let cand_label = cand.name.trim();
            let is_redundant_overlap = deduped.iter().any(|kept_node| {
                let kept = &kept_node.element;
                if kept.hwnd != cand.hwnd {
                    return false;
                }
                let ix1 = kept.bounds.x.max(cand.bounds.x);
                let iy1 = kept.bounds.y.max(cand.bounds.y);
                let ix2 = kept.bounds.right().min(cand.bounds.right());
                let iy2 = kept.bounds.bottom().min(cand.bounds.bottom());
                if ix2 <= ix1 || iy2 <= iy1 {
                    return false;
                }
                let inter =
                    ((ix2 as i64 - ix1 as i64) as u128) * ((iy2 as i64 - iy1 as i64) as u128);
                let union = (kept.bounds.area() as u128)
                    .saturating_add(cand.bounds.area() as u128)
                    .saturating_sub(inter);
                if union == 0 || inter * 4 < union * 3 {
                    return false;
                }
                let kept_no_label =
                    kept.name.trim().is_empty() && kept.automation_id.trim().is_empty();
                let kept_is_leaf =
                    !is_container_wrapper(kept.control_type.as_str(), kept_no_label);
                let kept_selectable_card = is_selectable_item_card(kept_node);
                let kept_checked = checked_state_of(&kept.class_name);
                (cand_is_wrapper && kept_is_leaf && !cand_selectable_card)
                    || (cand.control_type.eq_ignore_ascii_case(&kept.control_type)
                        && !cand_label.is_empty()
                        && cand_label == kept.name.trim()
                        && (kept_selectable_card || !cand_selectable_card)
                        && (cand_checked.is_none() || kept_checked == cand_checked))
            });
            let is_covered_item_wrapper = if !is_redundant_overlap
                && is_item_card(cand.control_type.as_str())
                && !cand_selectable_card
            {
                let cand_area = cand.bounds.area() as u128;
                let cand_norm = crate::types::collapse_ws_lower(cand_label);
                let mut exact_inner_name = false;
                let mut inner_clipped_rects: Vec<Rect> = Vec::new();
                for kept_node in &deduped {
                    let kept = &kept_node.element;
                    if kept.hwnd != cand.hwnd {
                        continue;
                    }
                    let kept_no_label =
                        kept.name.trim().is_empty() && kept.automation_id.trim().is_empty();
                    if is_container_wrapper(kept.control_type.as_str(), kept_no_label) {
                        continue;
                    }
                    if !cand.bounds.contains(kept.bounds.center()) {
                        continue;
                    }
                    if !cand_norm.is_empty()
                        && crate::types::collapse_ws_lower(kept.name.trim()) == cand_norm
                    {
                        exact_inner_name = true;
                        break;
                    }
                    let ix1 = kept.bounds.x.max(cand.bounds.x);
                    let iy1 = kept.bounds.y.max(cand.bounds.y);
                    let ix2 = kept.bounds.right().min(cand.bounds.right());
                    let iy2 = kept.bounds.bottom().min(cand.bounds.bottom());
                    if ix2 > ix1 && iy2 > iy1 {
                        inner_clipped_rects.push(Rect::new(
                            ix1,
                            iy1,
                            (ix2 - ix1) as u32,
                            (iy2 - iy1) as u32,
                        ));
                    }
                }
                let union_area = if exact_inner_name {
                    0
                } else {
                    rect_union_area(&inner_clipped_rects)
                };
                exact_inner_name
                    || (cand_area > 0 && union_area.saturating_mul(100) >= cand_area.saturating_mul(60))
            } else {
                false
            };
            if !is_redundant_overlap && !is_covered_item_wrapper {
                deduped.push(cand_node);
            }
        }
        let mut filtered = deduped;

        // Reading order: first sort strictly by (y, x), then group only vertically overlapping
        // controls within `row_band` into visual rows and sort each visual row left-to-right.
        let row_band: i32 = if viewport.height > 0 && viewport.height <= 10_000 {
            ((viewport.height as i32) * 16 / 1080).clamp(12, 64)
        } else {
            16
        };
        filtered.sort_by(|a, b| {
            let (a, b) = (&a.element.bounds, &b.element.bounds);
            a.y.cmp(&b.y).then(a.x.cmp(&b.x))
        });
        let mut row_start = 0usize;
        while row_start < filtered.len() {
            let first_b = filtered[row_start].element.bounds;
            let row_top = first_b.y;
            let mut row_bottom = first_b.bottom();
            let mut row_end = row_start + 1;
            while row_end < filtered.len() {
                let nb = filtered[row_end].element.bounds;
                let overlaps_vertically = nb.y < row_bottom;
                let within_band = (nb.y - row_top) <= row_band;
                if overlaps_vertically && within_band {
                    row_bottom = row_bottom.max(nb.bottom());
                    row_end += 1;
                } else {
                    break;
                }
            }
            filtered[row_start..row_end].sort_by(|a, b| {
                let (a, b) = (&a.element.bounds, &b.element.bounds);
                a.x.cmp(&b.x).then(a.y.cmp(&b.y))
            });
            row_start = row_end;
        }

        // Cap
        filtered.truncate(MAX_UIA_NODES);

        // Assign sequential tag_id 1..=N and strip internal synthetic tab markers
        for (i, node) in filtered.iter_mut().enumerate() {
            node.element.tag_id = (i + 1) as u32;
        }

        filtered
    }

    #[cfg(windows)]
    fn uia_walk_windows_scoped(
        timeout_ms: u64,
        target_hwnd: Option<u64>,
        include_behind_fg: bool,
        include_text: bool,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Vec<UiElement>, WinglideError> {
        Self::uia_walk_windows_scoped_enriched(
            timeout_ms,
            target_hwnd,
            include_behind_fg,
            include_text,
            cancel,
        )
        .map(|v| v.into_iter().map(|n| n.element).collect())
    }

    #[cfg(windows)]
    fn uia_walk_windows_scoped_enriched(
        timeout_ms: u64,
        target_hwnd: Option<u64>,
        include_behind_fg: bool,
        include_text: bool,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Vec<EnrichedUiNode>, WinglideError> {
        use crate::types::{
            truncate_utf8_preview, UIA_PAT_EXPAND_COLLAPSE, UIA_PAT_INVOKE,
            UIA_PAT_LEGACY_IACCESSIBLE, UIA_PAT_RANGE_VALUE, UIA_PAT_SCROLL,
            UIA_PAT_SELECTION_ITEM, UIA_PAT_TOGGLE, UIA_PAT_VALUE,
        };
        use windows::core::{BSTR, VARIANT};
        use windows::Win32::Foundation::{HWND, POINT};
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
        use windows::Win32::UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationCondition,
            IUIAutomationElement, IUIAutomationSelectionItemPattern, IUIAutomationTextPattern,
            IUIAutomationTogglePattern, IUIAutomationValuePattern, ToggleState_Off, ToggleState_On,
            TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId,
            UIA_ButtonControlTypeId, UIA_CalendarControlTypeId, UIA_CheckBoxControlTypeId,
            UIA_ClassNamePropertyId, UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId,
            UIA_CustomControlTypeId, UIA_DataItemControlTypeId, UIA_DocumentControlTypeId,
            UIA_EditControlTypeId, UIA_ExpandCollapseExpandCollapseStatePropertyId,
            UIA_HyperlinkControlTypeId, UIA_IsEnabledPropertyId,
            UIA_IsExpandCollapsePatternAvailablePropertyId,
            UIA_IsInvokePatternAvailablePropertyId, UIA_IsKeyboardFocusablePropertyId,
            UIA_IsLegacyIAccessiblePatternAvailablePropertyId, UIA_IsOffscreenPropertyId,
            UIA_IsPasswordPropertyId, UIA_IsRangeValuePatternAvailablePropertyId,
            UIA_IsReadOnlyAttributeId, UIA_IsScrollPatternAvailablePropertyId,
            UIA_IsSelectionItemPatternAvailablePropertyId,
            UIA_IsTextEditPatternAvailablePropertyId, UIA_IsTogglePatternAvailablePropertyId,
            UIA_IsValuePatternAvailablePropertyId, UIA_ListItemControlTypeId,
            UIA_MenuItemControlTypeId, UIA_NamePropertyId, UIA_NativeWindowHandlePropertyId,
            UIA_RadioButtonControlTypeId, UIA_RuntimeIdPropertyId,
            UIA_SelectionItemIsSelectedPropertyId, UIA_SelectionItemPatternId,
            UIA_SliderControlTypeId, UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId,
            UIA_TabItemControlTypeId, UIA_TextControlTypeId, UIA_TextPatternId,
            UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId, UIA_TreeItemControlTypeId,
            UIA_ValueIsReadOnlyPropertyId, UIA_ValuePatternId, UIA_ValueValuePropertyId,
            UIA_PROPERTY_ID,
        };
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetAncestor, GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
            GetWindowRect, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, WindowFromPoint,
            GA_ROOT, GA_ROOTOWNER, GWL_EXSTYLE, GW_HWNDPREV, WS_EX_TRANSPARENT,
        };

        unsafe {
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let _com_guard = ComApartmentGuard::enter_mta().ok_or_else(|| {
                WinglideError::PlatformError("CoInitializeEx(COINIT_MULTITHREADED) failed".into())
            })?;

            let automation: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_ALL)
                .map_err(|e| {
                    WinglideError::PlatformError(format!("CoCreateInstance(CUIAutomation) failed: {e}"))
                })?;

            let true_cond = automation.CreateTrueCondition().map_err(|e| {
                WinglideError::PlatformError(format!("UIA CreateTrueCondition failed: {e}"))
            })?;

            let mut interactive_types: Vec<i32> = vec![
                UIA_ButtonControlTypeId.0,
                UIA_CalendarControlTypeId.0,
                UIA_CheckBoxControlTypeId.0,
                UIA_ComboBoxControlTypeId.0,
                UIA_CustomControlTypeId.0,
                UIA_DataItemControlTypeId.0,
                // Retain `Document` so Win11 Notepad (`RichEditD2DPT`), WordPad, Word, and
                // editable rich-text surfaces remain discoverable; read-only Chromium webpage
                // `Document` wrappers are dropped inside `walk_root` using cached `ValueIsReadOnly`.
                UIA_DocumentControlTypeId.0,
                UIA_EditControlTypeId.0,
                UIA_HyperlinkControlTypeId.0,
                UIA_ListItemControlTypeId.0,
                UIA_MenuItemControlTypeId.0,
                UIA_RadioButtonControlTypeId.0,
                UIA_SliderControlTypeId.0,
                UIA_SpinnerControlTypeId.0,
                UIA_SplitButtonControlTypeId.0,
                UIA_TabItemControlTypeId.0,
                UIA_TreeItemControlTypeId.0,
            ];
            if target_hwnd.is_some() || include_text {
                interactive_types.push(UIA_TextControlTypeId.0);
            }

            // Push the interactive filter into the provider-side UIA condition so the 2400 cap
            // below only counts enabled, on-screen controls (`Text` is included only when
            // `target_hwnd.is_some()` or `include_text` is explicitly requested, and excluded
            // during global desktop walks).
            let build_interactive_cond = || -> windows::core::Result<IUIAutomationCondition> {
                let enabled = automation
                    .CreatePropertyCondition(UIA_IsEnabledPropertyId, &VARIANT::from(true))?;
                let onscreen = automation
                    .CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(false))?;
                let mut type_cond: Option<IUIAutomationCondition> = None;
                for ct_id in &interactive_types {
                    let c = automation
                        .CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(*ct_id))?;
                    type_cond = Some(match type_cond {
                        None => c,
                        Some(prev) => automation.CreateOrCondition(&prev, &c)?,
                    });
                }
                let state = automation.CreateAndCondition(&enabled, &onscreen)?;
                match type_cond {
                    Some(t) => automation.CreateAndCondition(&state, &t),
                    None => Ok(state),
                }
            };
            let find_cond: IUIAutomationCondition =
                build_interactive_cond().unwrap_or_else(|_| true_cond.clone());

            // Batch all per-element properties & state patterns into a single cross-process
            // `FindAllBuildCache` IPC round-trip per window using compile-time-verified Win32
            // `UIA_*PropertyId` constants instead of raw numeric IDs.
            const PATTERN_AVAILABILITY_PROPS: [(UIA_PROPERTY_ID, u16); 8] = [
                (UIA_IsInvokePatternAvailablePropertyId, UIA_PAT_INVOKE),
                (UIA_IsTogglePatternAvailablePropertyId, UIA_PAT_TOGGLE),
                (UIA_IsSelectionItemPatternAvailablePropertyId, UIA_PAT_SELECTION_ITEM),
                (UIA_IsExpandCollapsePatternAvailablePropertyId, UIA_PAT_EXPAND_COLLAPSE),
                (UIA_IsValuePatternAvailablePropertyId, UIA_PAT_VALUE),
                (UIA_IsRangeValuePatternAvailablePropertyId, UIA_PAT_RANGE_VALUE),
                (UIA_IsScrollPatternAvailablePropertyId, UIA_PAT_SCROLL),
                (UIA_IsLegacyIAccessiblePatternAvailablePropertyId, UIA_PAT_LEGACY_IACCESSIBLE),
            ];
            const MAX_VALUE_PREVIEW_CHARS: usize = 120;
            let build_cache_req = || -> windows::core::Result<IUIAutomationCacheRequest> {
                let req = automation.CreateCacheRequest()?;
                for prop_id in [
                    UIA_ControlTypePropertyId,
                    UIA_IsEnabledPropertyId,
                    UIA_IsOffscreenPropertyId,
                    UIA_BoundingRectanglePropertyId,
                    UIA_NamePropertyId,
                    UIA_ClassNamePropertyId,
                    UIA_AutomationIdPropertyId,
                    UIA_NativeWindowHandlePropertyId,
                    UIA_SelectionItemIsSelectedPropertyId,
                    UIA_ToggleToggleStatePropertyId,
                    UIA_RuntimeIdPropertyId,
                    UIA_IsKeyboardFocusablePropertyId,
                    UIA_IsPasswordPropertyId,
                    UIA_ValueValuePropertyId,
                    UIA_ValueIsReadOnlyPropertyId,
                    UIA_ExpandCollapseExpandCollapseStatePropertyId,
                    UIA_IsTextEditPatternAvailablePropertyId,
                ] {
                    req.AddProperty(prop_id)?;
                }
                for (prop_id, _) in PATTERN_AVAILABILITY_PROPS {
                    req.AddProperty(prop_id)?;
                }
                req.AddPattern(UIA_TogglePatternId)?;
                req.AddPattern(UIA_SelectionItemPatternId)?;
                Ok(req)
            };
            let cache_req_opt = build_cache_req().ok();

            let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
            const MAX_RAW_UIA_NODES: usize = MAX_UIA_NODES * 8;
            let is_cancelled = || {
                cancel
                    .as_ref()
                    .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    || std::time::Instant::now() >= deadline
            };
            let append_toggle_state = |class_name: &mut String, checked: bool| {
                if class_name.contains("checked=true") || class_name.contains("checked=false") {
                    return;
                }
                let tag = if checked { "checked=true" } else { "checked=false" };
                if class_name.is_empty() {
                    class_name.push_str(tag);
                } else {
                    class_name.push(' ');
                    class_name.push_str(tag);
                }
            };

            let walk_root = |top_level_hwnd: u64,
                             needs_hit_test: bool,
                             populated_roots: &std::collections::HashSet<u64>,
                             root_el: &IUIAutomationElement,
                             nodes: &mut Vec<EnrichedUiNode>| {
                if is_cancelled() {
                    return;
                }
                let mut root_is_chromium = false;
                if top_level_hwnd != 0 {
                    let h_wnd = HWND(top_level_hwnd as *mut core::ffi::c_void);
                    let mut cls_buf = [0u16; 128];
                    let cls_len = GetClassNameW(h_wnd, &mut cls_buf);
                    if cls_len > 0 {
                        let root_cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
                        root_is_chromium = root_cls.starts_with("Chrome_WidgetWin_");
                    }
                }
                let (all, used_cache) = match cache_req_opt.as_ref() {
                    Some(req) => match root_el.FindAllBuildCache(TreeScope_Descendants, &find_cond, req) {
                        Ok(a) => (a, true),
                        Err(_) => match root_el.FindAll(TreeScope_Descendants, &find_cond) {
                            Ok(a) => (a, false),
                            Err(_) => return,
                        },
                    },
                    None => match root_el.FindAll(TreeScope_Descendants, &find_cond) {
                        Ok(a) => (a, false),
                        Err(_) => return,
                    },
                };
                let count = all.Length().unwrap_or(0).min(2400);
                for i in 0..count {
                    if nodes.len() >= MAX_RAW_UIA_NODES || is_cancelled() {
                        break;
                    }
                    let elem = match all.GetElement(i) {
                        Ok(e) => e,
                        Err(_) => continue,
                    };
                    let ct = if used_cache {
                        elem.CachedControlType().or_else(|_| elem.CurrentControlType())
                    } else {
                        elem.CurrentControlType()
                    }
                    .unwrap_or_default();
                    if !interactive_types.contains(&ct.0) {
                        continue;
                    }
                    let is_enabled = if used_cache {
                        elem.CachedIsEnabled().or_else(|_| elem.CurrentIsEnabled())
                    } else {
                        elem.CurrentIsEnabled()
                    }
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                    let is_offscreen = if used_cache {
                        elem.CachedIsOffscreen().or_else(|_| elem.CurrentIsOffscreen())
                    } else {
                        elem.CurrentIsOffscreen()
                    }
                    .map(|b| b.as_bool())
                    .unwrap_or(true);
                    if !is_enabled || is_offscreen {
                        continue;
                    }
                    let br = match if used_cache {
                        elem.CachedBoundingRectangle().or_else(|_| elem.CurrentBoundingRectangle())
                    } else {
                        elem.CurrentBoundingRectangle()
                    } {
                        Ok(r) => r,
                        Err(_) => continue,
                    };
                    let w_px = (br.right - br.left).max(0) as u32;
                    let h_px = (br.bottom - br.top).max(0) as u32;
                    if w_px < 4 || h_px < 4 {
                        continue;
                    }
                    // Any window with potential occluders in front of it drops covered controls,
                    // while still preserving owned untitled popups (e.g. Chromium `<select>`
                    // `Chrome_WidgetWin_2` whose AX nodes live under `fg_hwnd` rather than emitting
                    // their own standalone UIA root).
                    if needs_hit_test && top_level_hwnd != 0 {
                        let pt = POINT {
                            x: br.left + (w_px as i32) / 2,
                            y: br.top + (h_px as i32) / 2,
                        };
                        let hit_wnd = WindowFromPoint(pt);
                        let hit_root = GetAncestor(hit_wnd, GA_ROOT);
                        let hit_u64 = hit_root.0 as u64;
                        let same_or_owned_unpopulated_popup = hit_u64 == top_level_hwnd
                            || (!populated_roots.contains(&hit_u64)
                                && (GetAncestor(hit_wnd, GA_ROOTOWNER).0 as u64) == top_level_hwnd);
                        if hit_root.0.is_null() || !same_or_owned_unpopulated_popup {
                            continue;
                        }
                    }
                    let name = if used_cache {
                        elem.CachedName().or_else(|_| elem.CurrentName())
                    } else {
                        elem.CurrentName()
                    }
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                    let mut class_name = if used_cache {
                        elem.CachedClassName().or_else(|_| elem.CurrentClassName())
                    } else {
                        elem.CurrentClassName()
                    }
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                    if ct.0 == UIA_DocumentControlTypeId.0 && root_is_chromium {
                        if class_name == "Chrome_RenderWidgetHostHWND" {
                            continue;
                        }
                        let read_cached_bool = |prop: UIA_PROPERTY_ID| -> Option<bool> {
                            if used_cache {
                                elem.GetCachedPropertyValue(prop)
                                    .ok()
                                    .and_then(|v| bool::try_from(&v).ok())
                            } else {
                                elem.GetCurrentPropertyValue(prop)
                                    .ok()
                                    .and_then(|v| bool::try_from(&v).ok())
                            }
                        };
                        // Gate `UIA_ValueIsReadOnlyPropertyId` strictly on `IsValuePatternAvailable`
                        // because Win32 `GetCachedPropertyValue` / `GetCurrentPropertyValue`
                        // substitutes default `VARIANT_TRUE` (`true`) whenever `ValuePattern` is unimplemented!
                        let has_val_pat = if used_cache {
                            read_cached_bool(UIA_IsValuePatternAvailablePropertyId) == Some(true)
                        } else {
                            read_cached_bool(UIA_IsValuePatternAvailablePropertyId) == Some(true)
                                || elem
                                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(
                                        UIA_ValuePatternId,
                                    )
                                    .is_ok()
                        };
                        let val_ro = if has_val_pat {
                            read_cached_bool(UIA_ValueIsReadOnlyPropertyId)
                        } else {
                            None
                        };
                        if val_ro == Some(true) {
                            continue;
                        }
                        // When `ValuePattern` is absent (`val_ro.is_none()`), preserve writable
                        // rich-text / `contenteditable="true"` editors (Gmail, Notion, Slack,
                        // ProseMirror/Slate/Quill/Electron) that expose keyboard focus + writable
                        // `TextEditPattern` or `TextPattern` (`IsReadOnly == false`), while dropping
                        // non-editable page `Document` wrappers.
                        if val_ro.is_none() {
                            let kbd_ok =
                                read_cached_bool(UIA_IsKeyboardFocusablePropertyId).unwrap_or(false);
                            let has_text_edit =
                                read_cached_bool(UIA_IsTextEditPatternAvailablePropertyId)
                                    .unwrap_or(false);
                            // Query `TextPattern::DocumentRange::GetAttributeValue(UIA_IsReadOnlyAttributeId)`
                            // FIRST (before `has_text_edit`), because Chromium's `AXPlatformNodeTextProviderWin`
                            // exposes `ITextEditProvider` (`30149`) on read-only `RootWebArea` documents for
                            // IME while reporting `UIA_IsReadOnlyAttributeId == true`!
                            let tp_ro = if kbd_ok {
                                elem.GetCurrentPatternAs::<IUIAutomationTextPattern>(
                                    UIA_TextPatternId,
                                )
                                .ok()
                                .and_then(|tp| tp.DocumentRange().ok())
                                .and_then(|dr| {
                                    dr.GetAttributeValue(UIA_IsReadOnlyAttributeId).ok()
                                })
                                .and_then(|v| bool::try_from(&v).ok())
                            } else {
                                Some(true)
                            };
                            let text_pat_writable = kbd_ok
                                && tp_ro != Some(true)
                                && (tp_ro == Some(false) || has_text_edit);
                            if !text_pat_writable {
                                continue;
                            }
                        }
                    }
                    // Cached pattern check: when `used_cache` is true, `GetCachedPatternAs`
                    // returning `Err` means this element does NOT implement the pattern (skipping
                    // cross-process `GetCurrentPatternAs`), while `CachedToggleState` /
                    // `CachedIsSelected` read from the cache buffer first with `Current*` fallback
                    // only if a provider left the cached state property unpopulated.
                    if matches!(ct.0, 50000 | 50002 | 50011 | 50025) {
                        let toggle_opt = if used_cache {
                            elem.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                                .ok()
                                .and_then(|pat| {
                                    pat.CachedToggleState()
                                        .or_else(|_| pat.CurrentToggleState())
                                        .ok()
                                })
                        } else {
                            elem.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                                .ok()
                                .and_then(|pat| pat.CurrentToggleState().ok())
                        };
                        if toggle_opt == Some(ToggleState_On) {
                            append_toggle_state(&mut class_name, true);
                        } else if toggle_opt == Some(ToggleState_Off) {
                            append_toggle_state(&mut class_name, false);
                        }
                    }
                    if matches!(ct.0, 50007 | 50013 | 50019 | 50024 | 50029) {
                        let selected_opt = if used_cache {
                            elem.GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(
                                UIA_SelectionItemPatternId,
                            )
                            .ok()
                            .and_then(|pat| {
                                pat.CachedIsSelected()
                                    .or_else(|_| pat.CurrentIsSelected())
                                    .ok()
                            })
                            .map(|b| b.as_bool())
                        } else {
                            elem.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                                UIA_SelectionItemPatternId,
                            )
                            .ok()
                            .and_then(|pat| pat.CurrentIsSelected().ok())
                            .map(|b| b.as_bool())
                        };
                        if selected_opt == Some(true) {
                            append_toggle_state(&mut class_name, true);
                        } else if selected_opt == Some(false)
                            && matches!(ct.0, 50007 | 50013 | 50024 | 50029)
                        {
                            append_toggle_state(&mut class_name, false);
                        }
                    }
                    let auto_id = if used_cache {
                        elem.CachedAutomationId().or_else(|_| elem.CurrentAutomationId())
                    } else {
                        elem.CurrentAutomationId()
                    }
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                    if ct.0 == UIA_CustomControlTypeId.0
                        && name.trim().is_empty()
                        && auto_id.trim().is_empty()
                    {
                        continue;
                    }
                    let hwnd_raw = if used_cache {
                        elem.CachedNativeWindowHandle()
                            .or_else(|_| elem.CurrentNativeWindowHandle())
                    } else {
                        elem.CurrentNativeWindowHandle()
                    }
                    .unwrap_or_default();

                    let control_type_str = uia_control_type_name(ct.0);

                    // Enrichment is read purely from the cache buffer (zero extra COM RPCs); the
                    // uncached `FindAll` fallback only resolves `RuntimeId` so a degraded provider
                    // never costs a dozen cross-process calls per control.
                    let mut runtime_id: Vec<i32> = Vec::new();
                    let mut pattern_mask: u16 = 0;
                    let mut value_preview: Option<String> = None;
                    let mut expanded: Option<bool> = None;
                    // Fail closed: an unreadable `IsPassword` is treated as a password field.
                    let is_password = if used_cache {
                        elem.CachedIsPassword()
                            .or_else(|_| elem.CurrentIsPassword())
                            .map(|b| b.as_bool())
                            .unwrap_or(true)
                    } else {
                        elem.CurrentIsPassword()
                            .map(|b| b.as_bool())
                            .unwrap_or(true)
                    } || class_name.to_ascii_lowercase().contains("password");
                    if used_cache {
                        if let Ok(v) = elem.GetCachedPropertyValue(UIA_RuntimeIdPropertyId) {
                            runtime_id = variant_i32_array(&v);
                        }
                        for (prop_id, flag) in PATTERN_AVAILABILITY_PROPS {
                            let available = elem
                                .GetCachedPropertyValue(prop_id)
                                .ok()
                                .and_then(|v| bool::try_from(&v).ok())
                                .unwrap_or(false);
                            if available {
                                pattern_mask |= flag;
                            }
                        }
                        if !is_password && (pattern_mask & UIA_PAT_VALUE) != 0 {
                            let raw_value = elem
                                .GetCachedPropertyValue(UIA_ValueValuePropertyId)
                                .ok()
                                .and_then(|v| BSTR::try_from(&v).ok())
                                .map(|b| b.to_string())
                                .unwrap_or_default();
                            // RichEdit reports a trailing paragraph mark ("\r"), even when empty.
                            let shown = raw_value.trim_end_matches(['\r', '\n']);
                            if !shown.trim().is_empty() && !is_masked_password_bullets(shown) {
                                value_preview =
                                    Some(truncate_utf8_preview(shown, MAX_VALUE_PREVIEW_CHARS));
                            }
                        }
                        if (pattern_mask & UIA_PAT_EXPAND_COLLAPSE) != 0 {
                            // ExpandCollapseState: Collapsed=0, Expanded=1, PartiallyExpanded=2, LeafNode=3.
                            expanded = elem
                                .GetCachedPropertyValue(
                                    UIA_ExpandCollapseExpandCollapseStatePropertyId,
                                )
                                .ok()
                                .and_then(|v| i32::try_from(&v).ok())
                                .and_then(|state| match state {
                                    0 => Some(false),
                                    1 | 2 => Some(true),
                                    _ => None,
                                });
                        }
                    }
                    if runtime_id.is_empty() {
                        runtime_id = uia_element_runtime_id(&elem);
                    }

                    nodes.push(EnrichedUiNode {
                        element: UiElement {
                            tag_id: 0,
                            name,
                            control_type: control_type_str.into(),
                            automation_id: auto_id,
                            class_name,
                            bounds: Rect::new(br.left, br.top, w_px, h_px),
                            is_enabled,
                            is_offscreen,
                            // Attribute every child control to its owning top-level window while
                            // preserving the control's own native HWND separately on `EnrichedUiNode`.
                            hwnd: if top_level_hwnd != 0 {
                                top_level_hwnd
                            } else {
                                hwnd_raw.0 as u64
                            },
                        },
                        native_hwnd: {
                            let h = hwnd_raw.0 as u64;
                            (h != 0).then_some(h)
                        },
                        runtime_id,
                        pattern_mask,
                        value_preview,
                        expanded,
                        is_password,
                    });
                }
            };

            let mut nodes = Vec::new();

            if let Some(h) = target_hwnd {
                let target = HWND(h as *mut core::ffi::c_void);
                if !target.0.is_null() {
                    if !IsWindow(target).as_bool() {
                        return Ok(Vec::new());
                    }
                    if IsHungAppWindow(target).as_bool() {
                        return Err(WinglideError::Timeout(format!("target window {h:#x} is hung")));
                    }
                    let el = automation.ElementFromHandle(target).map_err(|e| {
                        WinglideError::PlatformError(format!("ElementFromHandle({h:#x}) failed: {e}"))
                    })?;
                    let empty_roots = std::collections::HashSet::new();
                    walk_root(h, false, &empty_roots, &el, &mut nodes);
                }
                return Ok(nodes);
            }

            // `target_roots` stores `(hwnd, needs_hit_test, root_el)` in front-to-back Z-order.
            let mut target_roots: Vec<(u64, bool, IUIAutomationElement)> = Vec::new();
            let fg_hwnd = GetForegroundWindow();
            let fg_u64 = fg_hwnd.0 as u64;
            let mut fg_covers_rect: Option<Rect> = None;
            let mut fg_elem_opt: Option<IUIAutomationElement> = None;
            if !fg_hwnd.0.is_null() && !IsHungAppWindow(fg_hwnd).as_bool() {
                if let Ok(el) = automation.ElementFromHandle(fg_hwnd) {
                    fg_elem_opt = Some(el);
                    let mut wr = std::mem::zeroed();
                    if GetWindowRect(fg_hwnd, &mut wr).is_ok() {
                        fg_covers_rect = Some(Rect::new(
                            wr.left,
                            wr.top,
                            (wr.right - wr.left).max(0) as u32,
                            (wr.bottom - wr.top).max(0) as u32,
                        ));
                    }
                }
            }

            // Walk actual Win32 Z-order upward from `fg_hwnd` via `GetWindow(..., GW_HWNDPREV)`,
            // preserving exact Z-order across both titled windows and visible untitled popups
            // (`#32768` context menus, `ComboLBox`, dropdowns) omitted from `WindowManager::list_windows`.
            let mut above_fg_hwnds = std::collections::HashSet::new();
            let mut above_fg_ordered: Vec<u64> = Vec::new();
            let mut untitled_popup_candidates: Vec<HWND> = Vec::new();
            let mut untitled_popup_map: std::collections::HashMap<u64, IUIAutomationElement> =
                std::collections::HashMap::new();
            let mut any_visible_occluder_above_fg = false;
            if !fg_hwnd.0.is_null() {
                let mut cur = fg_hwnd;
                for _ in 0..8192 {
                    let prev = match GetWindow(cur, GW_HWNDPREV) {
                        Ok(h) if !h.0.is_null() => h,
                        _ => break,
                    };
                    let prev_u64 = prev.0 as u64;
                    if !above_fg_hwnds.insert(prev_u64) {
                        break;
                    }
                    above_fg_ordered.push(prev_u64);
                    if IsWindowVisible(prev).as_bool() && !IsIconic(prev).as_bool() {
                        let ex_style = GetWindowLongPtrW(prev, GWL_EXSTYLE) as u32;
                        let is_click_through = (ex_style & WS_EX_TRANSPARENT.0) != 0;
                        if !is_click_through {
                            let mut wr_prev = std::mem::zeroed();
                            if GetWindowRect(prev, &mut wr_prev).is_ok()
                                && (wr_prev.right - wr_prev.left) >= 4
                                && (wr_prev.bottom - wr_prev.top) >= 4
                            {
                                let prev_hung = IsHungAppWindow(prev).as_bool();
                                let is_cloaked = if !prev_hung {
                                    let mut cloaked: u32 = 0;
                                    DwmGetWindowAttribute(
                                        prev,
                                        DWMWA_CLOAKED,
                                        &mut cloaked as *mut u32 as *mut core::ffi::c_void,
                                        std::mem::size_of::<u32>() as u32,
                                    )
                                    .is_ok()
                                        && cloaked != 0
                                } else {
                                    false
                                };
                                if !is_cloaked {
                                    let overlaps_fg = fg_covers_rect.is_none_or(|fg_r| {
                                        wr_prev.left < fg_r.right()
                                            && wr_prev.right > fg_r.x
                                            && wr_prev.top < fg_r.bottom()
                                            && wr_prev.bottom > fg_r.y
                                    });
                                    if overlaps_fg {
                                        any_visible_occluder_above_fg = true;
                                    }
                                    if !prev_hung {
                                        untitled_popup_candidates.push(prev);
                                    }
                                }
                            }
                        }
                    }
                    cur = prev;
                }
            }
            // `GW_HWNDPREV` walked bottom-to-top above `fg_hwnd`; reverse into front-to-back Z-order
            // BEFORE populating `untitled_popup_map` (`< 3`) so the topmost `#32768` context menu /
            // submenu is always prioritized over lower auxiliary layered windows.
            above_fg_ordered.reverse();
            for prev in untitled_popup_candidates.into_iter().rev() {
                if untitled_popup_map.len() >= 3 {
                    break;
                }
                if !read_window_title_nonblocking(prev).is_empty() {
                    continue;
                }
                let mut cbuf = [0u16; 128];
                let clen = GetClassNameW(prev, &mut cbuf).max(0) as usize;
                let cname = String::from_utf16_lossy(&cbuf[..clen.min(cbuf.len())]);
                if cname != "Shell_TrayWnd"
                    && cname != "Shell_SecondaryTrayWnd"
                    && cname != "Progman"
                    && cname != "WorkerW"
                {
                    if let Ok(el) = automation.ElementFromHandle(prev) {
                        untitled_popup_map.insert(prev.0 as u64, el);
                    }
                }
            }

            if let Ok(win_list) = WindowManager::new().list_windows() {
                let mut front_above_map: std::collections::HashMap<u64, IUIAutomationElement> =
                    std::collections::HashMap::new();
                let mut behind_fg: Vec<(u64, IUIAutomationElement)> = Vec::new();
                let mut null_fg_fallback: Option<(u64, IUIAutomationElement)> = None;

                for w in win_list {
                    if w.hwnd == fg_u64 || w.is_minimized || w.is_hung {
                        continue;
                    }
                    // When `GetForegroundWindow()` is transiently NULL during popup destruction or
                    // activation handoff, promote the topmost visible window in Z-order so
                    // foreground-only snapshots never return 0 roots.
                    if !include_behind_fg
                        && fg_elem_opt.is_none()
                        && null_fg_fallback.is_none()
                        && w.is_visible
                    {
                        let h = HWND(w.hwnd as *mut core::ffi::c_void);
                        if let Ok(el) = automation.ElementFromHandle(h) {
                            null_fg_fallback = Some((w.hwnd, el));
                            continue;
                        }
                    }
                    if above_fg_hwnds.contains(&w.hwnd) {
                        if front_above_map.len() < 3 {
                            let h = HWND(w.hwnd as *mut core::ffi::c_void);
                            if let Ok(el) = automation.ElementFromHandle(h) {
                                front_above_map.insert(w.hwnd, el);
                            }
                        }
                    } else if include_behind_fg {
                        if behind_fg.len() >= 3 {
                            continue;
                        }
                        let covered_behind_fg = if w.is_dialog_like == Some(true) {
                            false
                        } else if let Some(fg_r) = fg_covers_rect {
                            let ix1 = w.bounds.x.max(fg_r.x);
                            let iy1 = w.bounds.y.max(fg_r.y);
                            let ix2 = w.bounds.right().min(fg_r.right());
                            let iy2 = w.bounds.bottom().min(fg_r.bottom());
                            let inter_area = if ix2 > ix1 && iy2 > iy1 {
                                (ix2 - ix1) as u64 * (iy2 - iy1) as u64
                            } else {
                                0
                            };
                            let w_area = w.bounds.area().max(1);
                            inter_area * 10 >= w_area * 9
                        } else {
                            false
                        };
                        if !covered_behind_fg {
                            let h = HWND(w.hwnd as *mut core::ffi::c_void);
                            if let Ok(el) = automation.ElementFromHandle(h) {
                                behind_fg.push((w.hwnd, el));
                            }
                        }
                    }
                }

                let fg_needs_hit_test = any_visible_occluder_above_fg
                    || !untitled_popup_map.is_empty()
                    || !front_above_map.is_empty();
                for wh in &above_fg_ordered {
                    if let Some(el) = untitled_popup_map
                        .remove(wh)
                        .or_else(|| front_above_map.remove(wh))
                    {
                        target_roots.push((*wh, true, el));
                    }
                }
                if let Some(fg_el) = fg_elem_opt.take() {
                    target_roots.push((fg_u64, fg_needs_hit_test, fg_el));
                } else if let Some((fb_h, fb_el)) = null_fg_fallback {
                    target_roots.push((fb_h, fg_needs_hit_test, fb_el));
                }
                for (wh, el) in behind_fg {
                    target_roots.push((wh, true, el));
                }
            } else {
                for wh in &above_fg_ordered {
                    if let Some(el) = untitled_popup_map.remove(wh) {
                        target_roots.push((*wh, true, el));
                    }
                }
                if let Some(fg_el) = fg_elem_opt.take() {
                    target_roots.push((fg_u64, any_visible_occluder_above_fg, fg_el));
                }
            }

            let mut populated_roots = std::collections::HashSet::new();
            for (top_level_hwnd, needs_hit_test, root_el) in target_roots {
                if nodes.len() >= MAX_RAW_UIA_NODES || std::time::Instant::now() >= deadline {
                    break;
                }
                let before_len = nodes.len();
                walk_root(
                    top_level_hwnd,
                    needs_hit_test,
                    &populated_roots,
                    &root_el,
                    &mut nodes,
                );
                if nodes.len() > before_len && top_level_hwnd != 0 {
                    populated_roots.insert(top_level_hwnd);
                }
            }

            Ok(nodes)
        }
    }
}

/// Snapshot `control_type` label for a `UIA_*ControlTypeId` (shared by the snapshot walker and
/// the background actor so live re-acquisition compares identical role strings).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn uia_control_type_name(control_type_id: i32) -> &'static str {
    match control_type_id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50007 => "ListItem",
        50008 => "List",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50036 => "Table",
        _ => "Unknown",
    }
}

/// RAII owner of a COM-allocated `SAFEARRAY` (e.g. `IUIAutomationElement::GetRuntimeId`).
#[cfg(windows)]
pub(crate) struct SafeArrayGuard(pub(crate) *mut windows::Win32::System::Com::SAFEARRAY);

#[cfg(windows)]
impl Drop for SafeArrayGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = windows::Win32::System::Ole::SafeArrayDestroy(self.0);
            }
        }
    }
}

/// Copies a one-dimensional `VT_I4` `SAFEARRAY` (bounded to 64 elements) without taking ownership.
#[cfg(windows)]
unsafe fn copy_i32_safearray(psa: *mut windows::Win32::System::Com::SAFEARRAY) -> Vec<i32> {
    use windows::Win32::System::Ole::{
        SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    };
    let mut out = Vec::new();
    if psa.is_null() || SafeArrayGetDim(psa) != 1 {
        return out;
    }
    if let (Ok(lb), Ok(ub)) = (SafeArrayGetLBound(psa, 1), SafeArrayGetUBound(psa, 1)) {
        for idx in lb..=ub.min(lb.saturating_add(63)) {
            let mut val: i32 = 0;
            if SafeArrayGetElement(psa, &idx, &mut val as *mut i32 as *mut core::ffi::c_void)
                .is_ok()
            {
                out.push(val);
            }
        }
    }
    out
}

/// Reads a `VT_I4 | VT_ARRAY` property `VARIANT` (e.g. cached `UIA_RuntimeIdPropertyId`); the
/// `VARIANT` keeps ownership of its array and releases it on drop.
#[cfg(windows)]
pub(crate) unsafe fn variant_i32_array(v: &windows::core::VARIANT) -> Vec<i32> {
    const VT_I4_ARRAY: u16 = 0x2000 | 3;
    let raw = v.as_raw();
    if raw.Anonymous.Anonymous.vt != VT_I4_ARRAY {
        return Vec::new();
    }
    copy_i32_safearray(
        raw.Anonymous.Anonymous.Anonymous.parray as *mut windows::Win32::System::Com::SAFEARRAY,
    )
}

/// Live `GetRuntimeId()` of `elem` as an owned vector, freeing the COM array via RAII.
#[cfg(windows)]
pub(crate) unsafe fn uia_element_runtime_id(
    elem: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> Vec<i32> {
    match elem.GetRuntimeId() {
        Ok(psa) if !psa.is_null() => {
            let _guard = SafeArrayGuard(psa);
            copy_i32_safearray(psa)
        }
        _ => Vec::new(),
    }
}

#[cfg(windows)]
pub(crate) struct ComApartmentGuard(bool);

#[cfg(windows)]
impl ComApartmentGuard {
    pub(crate) unsafe fn enter_mta() -> Option<Self> {
        use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_ok() {
            Some(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Some(Self(false))
        } else {
            None
        }
    }
}

#[cfg(windows)]
impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// WindowManager
// ---------------------------------------------------------------------------

pub struct WindowManager {
    pub mock_windows: Option<Vec<WindowInfo>>,
}

impl Default for WindowManager {
    fn default() -> Self {
        Self {
            mock_windows: None,
        }
    }
}

const SECRET_KEYS: &[&str] = &[
    "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GROQ_API_KEY",
    "WINGLIDE_API_KEY", "WINGLIDE_STT_API_KEY",
];

#[cfg(windows)]
fn encode_sanitized_env(vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut entries: Vec<_> = vars.into_iter().filter(|(key, _)| {
        !SECRET_KEYS.iter().any(|s| key.eq_ignore_ascii_case(std::ffi::OsStr::new(s)))
    }).collect();
    entries.sort_by_cached_key(|(key, _)| key.to_string_lossy().to_uppercase());
    let mut block = Vec::new();
    for (key, value) in entries {
        block.extend(key.encode_wide());
        block.push(b'=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(windows)]
fn build_sanitized_env_block() -> Vec<u16> {
    encode_sanitized_env(std::env::vars_os())
}

#[cfg(any(windows, test))]
fn executable_token(command_line: &str) -> &str {
    let cmd = command_line.trim_start();
    if let Some(quoted) = cmd.strip_prefix('"') {
        return quoted.split_once('"').map(|(exe, _)| exe).unwrap_or("<invalid executable>");
    }
    cmd.split_whitespace().next().unwrap_or("<unknown executable>")
}

impl WindowManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_mock_windows(windows: Vec<WindowInfo>) -> Self {
        Self {
            mock_windows: Some(windows),
        }
    }

    pub fn list_windows(&self) -> Result<Vec<WindowInfo>, WinglideError> {
        if let Some(ref mocks) = self.mock_windows {
            return Ok(mocks.clone());
        }
        #[cfg(windows)]
        {
            self.enumerate_windows_win32()
        }

        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    #[cfg(windows)]
    fn enumerate_windows_win32(&self) -> Result<Vec<WindowInfo>, WinglideError> {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
        use windows::Win32::UI::WindowsAndMessaging::{
            EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect,
            GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindowVisible, IsZoomed,
        };

        unsafe {
            let _dpi_guard = ThreadPmv2DpiGuard::enter();
            let fg = GetForegroundWindow();
            let mut windows: Vec<WindowInfo> = Vec::new();
            let windows_ptr = &mut windows as *mut Vec<WindowInfo> as isize;

            unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
                let windows = &mut *(lparam.0 as *mut Vec<WindowInfo>);
                if !IsWindowVisible(hwnd).as_bool() {
                    return BOOL(1);
                }
                let is_hung = IsHungAppWindow(hwnd).as_bool();
                // Exclude DWM-cloaked windows (suspended UWP apps, other virtual desktops),
                // skipping DWM IPC on already-hung windows so hung apps surface without stalling.
                if !is_hung {
                    let mut cloaked: u32 = 0;
                    if DwmGetWindowAttribute(
                        hwnd,
                        DWMWA_CLOAKED,
                        &mut cloaked as *mut u32 as *mut core::ffi::c_void,
                        std::mem::size_of::<u32>() as u32,
                    )
                    .is_ok()
                        && cloaked != 0
                    {
                        return BOOL(1);
                    }
                }
                let title = read_window_title_nonblocking(hwnd);
                if title.is_empty() {
                    return BOOL(1);
                }

                let mut class_buf = [0u16; 256];
                let class_len = GetClassNameW(hwnd, &mut class_buf).max(0);
                let class_end = (class_len as usize).min(class_buf.len());
                let class_name = OsString::from_wide(&class_buf[..class_end])
                    .to_string_lossy()
                    .to_string();

                let mut rect = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut rect).is_err() {
                    return BOOL(1);
                }

                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));

                let bounds = Rect::new(
                    rect.left,
                    rect.top,
                    (rect.right - rect.left).max(0) as u32,
                    (rect.bottom - rect.top).max(0) as u32,
                );

                let is_dialog_like =
                    query_hwnd_is_dialog_like(hwnd.0 as u64, pid, &class_name);

                windows.push(WindowInfo {
                    hwnd: hwnd.0 as u64,
                    pid,
                    title,
                    class_name,
                    bounds,
                    is_visible: true,
                    is_minimized: IsIconic(hwnd).as_bool(),
                    is_maximized: IsZoomed(hwnd).as_bool(),
                    is_hung,
                    is_foreground: false,
                    is_dialog_like,
                });

                BOOL(1)
            }

            let _ = EnumWindows(Some(enum_proc), LPARAM(windows_ptr));

            for w in &mut windows {
                w.is_foreground = w.hwnd == fg.0 as u64;
            }

            Ok(windows)
        }
    }

    pub fn focus_window(&self, hwnd: u64) -> Result<bool, WinglideError> {
        if let Some(ref mocks) = self.mock_windows {
            if mocks.iter().any(|w| w.hwnd == hwnd) {
                return Ok(true);
            } else {
                return Err(WinglideError::InvalidArgument(format!(
                    "window handle {hwnd} not found"
                )));
            }
        }
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{
                GetLastError, SetLastError, HWND, LPARAM, WIN32_ERROR, WPARAM,
            };
            use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
            use windows::Win32::UI::WindowsAndMessaging::{
                BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsHungAppWindow,
                IsIconic, IsWindow, SendMessageTimeoutW, SetForegroundWindow, ShowWindowAsync,
                SMTO_ABORTIFHUNG, SMTO_BLOCK, SW_RESTORE, WM_NULL,
            };
            struct AttachInputGuard {
                cur_tid: u32,
                fg_tid: u32,
                attached: bool,
            }
            impl Drop for AttachInputGuard {
                fn drop(&mut self) {
                    if self.attached {
                        unsafe {
                            let _ = AttachThreadInput(self.cur_tid, self.fg_tid, false);
                        }
                    }
                }
            }
            unsafe {
                let h = HWND(hwnd as *mut core::ffi::c_void);
                if h.0.is_null() || !IsWindow(h).as_bool() {
                    return Err(WinglideError::InvalidArgument(format!(
                        "window handle {hwnd} not found"
                    )));
                }
                if IsHungAppWindow(h).as_bool() {
                    return Err(WinglideError::Timeout(format!(
                        "window handle {hwnd} is hung or unresponsive"
                    )));
                }
                let mut probe_res: usize = 0;
                SetLastError(WIN32_ERROR(0));
                if SendMessageTimeoutW(
                    h,
                    WM_NULL,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG | SMTO_BLOCK,
                    150,
                    Some(&mut probe_res),
                )
                .0 == 0
                {
                    let win_err = GetLastError().0;
                    if !IsWindow(h).as_bool() || win_err == 1400 {
                        return Err(WinglideError::InvalidArgument(format!(
                            "window handle {hwnd} not found"
                        )));
                    }
                    if win_err != 5 {
                        return Err(WinglideError::Timeout(format!(
                            "window handle {hwnd} is hung or unresponsive"
                        )));
                    }
                }
                if IsIconic(h).as_bool() {
                    let _ = ShowWindowAsync(h, SW_RESTORE);
                }
                if SetForegroundWindow(h).as_bool() && GetForegroundWindow() == h {
                    return Ok(true);
                }
                let fg = GetForegroundWindow();
                let fg_tid = GetWindowThreadProcessId(fg, None);
                let cur_tid = GetCurrentThreadId();
                let fg_responsive = !fg.0.is_null()
                    && !IsHungAppWindow(fg).as_bool()
                    && SendMessageTimeoutW(
                        fg,
                        WM_NULL,
                        WPARAM(0),
                        LPARAM(0),
                        SMTO_ABORTIFHUNG | SMTO_BLOCK,
                        100,
                        Some(&mut probe_res),
                    )
                    .0 != 0;
                let attached = if fg_responsive && fg_tid != 0 && fg_tid != cur_tid {
                    AttachThreadInput(cur_tid, fg_tid, true).as_bool()
                } else {
                    false
                };
                let _guard = AttachInputGuard {
                    cur_tid,
                    fg_tid,
                    attached,
                };
                let _ = BringWindowToTop(h);
                let ok = SetForegroundWindow(h).as_bool();
                Ok(ok || GetForegroundWindow() == h)
            }
        }

        #[cfg(not(windows))]
        {
            Err(WinglideError::InvalidArgument(format!(
                "window handle {hwnd} not found"
            )))
        }
    }

    pub fn find_by_title_substring(&self, query: &str) -> Result<Vec<WindowInfo>, WinglideError> {
        let all = self.list_windows()?;
        let query_lower = query.to_lowercase();
        Ok(all
            .into_iter()
            .filter(|w| w.title.to_lowercase().contains(&query_lower))
            .collect())
    }

    pub fn is_current_process_elevated() -> bool {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::Security::{
                GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
            };
            use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

            unsafe {
                let mut token = Default::default();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                    return false;
                }
                let mut elevation = TOKEN_ELEVATION::default();
                let mut ret_len = 0u32;
                let ok = GetTokenInformation(
                    token,
                    TokenElevation,
                    Some(&mut elevation as *mut _ as *mut _),
                    std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                    &mut ret_len,
                );
                let _ = CloseHandle(token);
                ok.is_ok() && elevation.TokenIsElevated != 0
            }
        }

        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Spawn a command line explicitly attached to `WinSta0\Default` via `CreateProcessW`.
    /// When the caller is already elevated (`High IL`), the child inherits `High IL` on `WinSta0\Default`.
    fn spawn_process_with_hresult(
        command_line: &str,
        hidden: bool,
        show_cmd: Option<u16>,
    ) -> Result<u32, (WinglideError, Option<i32>)> {
        if command_line.contains('\0') {
            return Err((WinglideError::InvalidArgument("command line contains NUL".into()), None));
        }
        if command_line.trim().is_empty() {
            return Err((
                WinglideError::InvalidArgument(
                    "spawn_process_direct requires non-empty command_line".into(),
                ),
                None,
            ));
        }

        #[cfg(windows)]
        {
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            use windows::core::PWSTR;
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Threading::{
                CreateProcessW, CREATE_NEW_CONSOLE, CREATE_NO_WINDOW, PROCESS_INFORMATION,
                CREATE_UNICODE_ENVIRONMENT,
                STARTF_USESHOWWINDOW, STARTUPINFOW,
            };

            fn to_wide_mut(s: &str) -> Vec<u16> {
                OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
            }

            let mut cmd_w = to_wide_mut(command_line);
            let env_block = build_sanitized_env_block();
            let program = executable_token(command_line);

            unsafe {
                let mut si = STARTUPINFOW::default();
                si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
                if hidden {
                    si.dwFlags = STARTF_USESHOWWINDOW;
                    si.wShowWindow = 0; // SW_HIDE
                } else if let Some(sc) = show_cmd {
                    si.dwFlags = STARTF_USESHOWWINDOW;
                    si.wShowWindow = sc;
                }
                let mut pi = PROCESS_INFORMATION::default();
                let flags = if hidden {
                    CREATE_NO_WINDOW
                } else {
                    CREATE_NEW_CONSOLE
                };

                CreateProcessW(
                    None,
                    PWSTR(cmd_w.as_mut_ptr()),
                    None,
                    None,
                    false,
                    flags | CREATE_UNICODE_ENVIRONMENT,
                    Some(env_block.as_ptr().cast()),
                    None,
                    &si,
                    &mut pi,
                )
                .map_err(|e| {
                    (
                        WinglideError::IoError(format!("CreateProcessW({program}) failed: {e}")),
                        Some(e.code().0),
                    )
                })?;

                let pid = pi.dwProcessId;
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
                Ok(pid)
            }
        }

        #[cfg(not(windows))]
        {
            let _ = (hidden, show_cmd);
            Ok(0)
        }
    }

    pub fn spawn_process_direct(
        command_line: &str,
        hidden: bool,
    ) -> Result<u32, WinglideError> {
        Self::spawn_process_with_hresult(command_line, hidden, None)
            .map_err(|(e, _)| e)
    }

    /// Launch a desktop application with standard user privileges (`"open"` verb only).
    /// Uses `CreateProcessW` first, falling back to timeout-bounded
    /// `ShellExecuteExW(verb="open", SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC)` for bare App Paths
    /// (e.g., `notepad.exe`, `calc.exe`) or registered shell documents.
    /// Shell fallback cannot supply a sanitized environment and is disabled when API keys are present.
    pub fn launch_process_with_show(
        program: &str,
        args: &str,
        hidden: bool,
        show_cmd: Option<u16>,
    ) -> Result<u32, WinglideError> {
        let clean_prog = program.trim().trim_matches('"');
        if clean_prog.contains(['\0', '"']) || args.contains('\0') {
            return Err(WinglideError::InvalidArgument("invalid program or arguments".into()));
        }
        let shell_allowed = !SECRET_KEYS.iter().any(|key| std::env::var_os(key).is_some());
        if clean_prog.is_empty() {
            return Err(WinglideError::InvalidArgument(
                "launch_process requires non-empty program".into(),
            ));
        }

        let is_uri = {
            if let Some(colon) = clean_prog.find(':') {
                colon >= 2
                    && clean_prog[..colon]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            } else {
                false
            }
        };

        let should_fallback_shell_execute = |prog: &str| -> bool {
            if is_uri {
                return true;
            }
            if !prog.contains('\\') && !prog.contains('/') {
                return true;
            }
            let lower = prog.to_ascii_lowercase();
            let is_direct_pe_or_batch = [".exe", ".com", ".cmd", ".bat"]
                .iter()
                .any(|ext| lower.ends_with(ext));
            !is_direct_pe_or_batch
                && std::path::Path::new(prog)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| !e.is_empty())
        };

        if !is_uri {
            let full_cmd = if args.trim().is_empty() {
                format!("\"{clean_prog}\"")
            } else {
                format!("\"{clean_prog}\" {}", args.trim())
            };
            match Self::spawn_process_with_hresult(&full_cmd, hidden, show_cmd) {
                Ok(pid) => return Ok(pid),
                Err((create_err, _)) => {
                    if !shell_allowed || !should_fallback_shell_execute(clean_prog) {
                        return Err(create_err);
                    }
                }
            }
        }

        if !shell_allowed {
            return Err(WinglideError::InvalidArgument(
                "shell launch cannot isolate configured API credentials".into(),
            ));
        }
        #[cfg(windows)]
        {
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
            use windows::Win32::System::Com::{
                CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            };
            use windows::Win32::System::Threading::GetProcessId;

            #[repr(C)]
            struct ShellExecuteInfoW {
                cb_size: u32,
                f_mask: u32,
                hwnd: isize,
                lp_verb: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show: i32,
                h_inst_app: isize,
                lp_id_list: *mut core::ffi::c_void,
                lp_class: *const u16,
                hkey_class: isize,
                dw_hot_key: u32,
                h_icon_or_monitor: isize,
                h_process: isize,
            }

            #[link(name = "shell32")]
            extern "system" {
                fn ShellExecuteExW(pexecinfo: *mut ShellExecuteInfoW) -> i32;
            }

            const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
            const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
            const SEE_MASK_FLAG_NO_UI: u32 = 0x0000_0400;
            const SW_HIDE: i32 = 0;
            const SW_SHOWNORMAL: i32 = 1;

            fn to_wide(s: &str) -> Vec<u16> {
                OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
            }

            let prog_owned = clean_prog.to_string();
            let args_owned = args.to_string();
            let timeout_secs = 10;
            let (tx, rx) = std::sync::mpsc::sync_channel::<Result<u32, WinglideError>>(1);

            std::thread::spawn(move || unsafe {
                let co_hr = CoInitializeEx(
                    None,
                    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                );
                let verb_w = to_wide("open");
                let file_w = to_wide(&prog_owned);
                let params_w = to_wide(&args_owned);

                let mut sei = ShellExecuteInfoW {
                    cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
                    f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
                    hwnd: 0,
                    lp_verb: verb_w.as_ptr(),
                    lp_file: file_w.as_ptr(),
                    lp_parameters: if args_owned.is_empty() {
                        std::ptr::null()
                    } else {
                        params_w.as_ptr()
                    },
                    lp_directory: std::ptr::null(),
                    n_show: if hidden {
                        SW_HIDE
                    } else {
                        show_cmd.map_or(SW_SHOWNORMAL, i32::from)
                    },
                    h_inst_app: 0,
                    lp_id_list: std::ptr::null_mut(),
                    lp_class: std::ptr::null(),
                    hkey_class: 0,
                    dw_hot_key: 0,
                    h_icon_or_monitor: 0,
                    h_process: 0,
                };

                let res = if ShellExecuteExW(&mut sei) == 0 {
                    let win_err = GetLastError().0;
                    Err(WinglideError::IoError(format!(
                        "ShellExecuteExW(verb=open, program={prog_owned}) failed (win32_error={win_err})"
                    )))
                } else {
                    let mut pid = 0u32;
                    if sei.h_process != 0 && sei.h_process != -1isize {
                        let h = HANDLE(sei.h_process as *mut core::ffi::c_void);
                        pid = GetProcessId(h);
                        let _ = CloseHandle(h);
                    }
                    Ok(pid)
                };

                if co_hr.is_ok() {
                    CoUninitialize();
                }
                let _ = tx.send(res);
            });

            match rx.recv_timeout(std::time::Duration::from_secs(timeout_secs)) {
                Ok(res) => res,
                Err(_) => Err(WinglideError::Timeout(format!(
                    "ShellExecuteExW(program={clean_prog}) timed out after {timeout_secs}s"
                ))),
            }
        }

        #[cfg(not(windows))]
        {
            let _ = (args, hidden, show_cmd);
            Ok(0)
        }
    }
}

/// Pure Win32 structural check for whether `hwnd_raw` is a dialog / owned modal popup rather than
/// an unowned top-level application, shell desktop, taskbar, or floating tool/no-activate overlay.
/// Returns `None` when `hwnd_raw` is not a live OS window matching `expected_pid` (e.g. unit-test mocks).
pub fn query_hwnd_is_dialog_like(
    hwnd_raw: u64,
    expected_pid: u32,
    class_name: &str,
) -> Option<bool> {
    if class_name == "#32770" {
        return Some(true);
    }
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetShellWindow, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow,
            GWL_EXSTYLE, GWL_STYLE, GW_OWNER, WS_DLGFRAME, WS_EX_DLGMODALFRAME, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_THICKFRAME,
        };
        if hwnd_raw == 0 {
            return None;
        }
        unsafe {
            let h = HWND(hwnd_raw as *mut core::ffi::c_void);
            if h.0.is_null() || !IsWindow(h).as_bool() {
                return None;
            }
            if expected_pid != 0 {
                let mut actual_pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut actual_pid));
                if actual_pid != expected_pid {
                    return None;
                }
            }
            let shell = GetShellWindow();
            if !shell.0.is_null() && h == shell {
                return Some(false);
            }
            let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
            let ex_style = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            if (ex_style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0)) != 0 {
                return Some(false);
            }
            let has_owner = GetWindow(h, GW_OWNER)
                .map(|owner| !owner.0.is_null())
                .unwrap_or(false);
            let has_modal_ex = (ex_style & WS_EX_DLGMODALFRAME.0) != 0;
            let is_fixed_dialog_frame = (style & WS_DLGFRAME.0) != 0
                && (style & (WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0)) == 0;
            Some(has_owner || has_modal_ex || is_fixed_dialog_frame)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd_raw, expected_pid);
        None
    }
}

/// Reads a window's kernel-cached title via `user32!InternalGetWindowText` so enumerating
/// same-process or hung top-level windows NEVER sends synchronous `WM_GETTEXT` messages.
#[cfg(windows)]
pub(crate) unsafe fn read_window_title_nonblocking(
    hwnd: windows::Win32::Foundation::HWND,
) -> String {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "user32")]
    extern "system" {
        fn InternalGetWindowText(hwnd: isize, pString: *mut u16, cchMaxCount: i32) -> i32;
    }
    if hwnd.0.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 1024];
    let len = InternalGetWindowText(hwnd.0 as isize, buf.as_mut_ptr(), buf.len() as i32).max(0)
        as usize;
    OsString::from_wide(&buf[..len.min(buf.len())])
        .to_string_lossy()
        .to_string()
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn child_environment_is_sorted_and_sanitized() {
        let mut vars: Vec<_> = SECRET_KEYS.iter().map(|k| (k.to_ascii_lowercase().into(), "secret".into())).collect();
        for (k, v) in [("TEMP", ""), ("PATH", "a=b"), ("SystemRoot", "Windows"), ("WINGLIDE_PROVIDER", "local"), ("名", "值"), ("OpenAI_API_Key", "secret")] {
            vars.push((k.into(), v.into()));
        }
        assert_eq!(String::from_utf16(&encode_sanitized_env(vars)).unwrap(),
            "PATH=a=b\0SystemRoot=Windows\0TEMP=\0WINGLIDE_PROVIDER=local\0名=值\0\0");
        assert_eq!(encode_sanitized_env([]), [0, 0]);
    }

    #[test]
    fn launch_errors_only_name_the_executable() {
        assert_eq!(executable_token("  app.exe private"), "app.exe");
        assert_eq!(executable_token("\"a b.exe\" private"), "a b.exe");
        assert_eq!(executable_token("\"a b.exe private"), "<invalid executable>");
    }

    use super::*;

    #[test]
    fn test_synthetic_canvas_dimensions() {
        let sc = ScreenCapturer::new(true);
        let rect = Rect::new(0, 0, 320, 240);
        let img = sc.capture_rect(rect).unwrap();
        assert_eq!(img.width(), 320);
        assert_eq!(img.height(), 240);
    }

    #[test]
    fn test_zero_rect_error() {
        let sc = ScreenCapturer::new(true);
        let rect = Rect::new(0, 0, 0, 100);
        assert!(sc.capture_rect(rect).is_err());
    }

    #[test]
    fn test_resize_rgba_bilinear_fast_preserves_alpha_and_dimensions() {
        let mut img = RgbaImage::new(4, 4);
        for y in 0..4 {
            for x in 0..4 {
                let alpha = if x < 2 { 0u8 } else { 200u8 };
                img.put_pixel(x, y, image::Rgba([100, 150, 200, alpha]));
            }
        }
        let down = ScreenCapturer::resize_rgba_bilinear_fast(&img, 2, 2);
        assert_eq!(down.dimensions(), (2, 2));
        assert_eq!(down.get_pixel(0, 0).0, [100, 150, 200, 0]);
        assert_eq!(down.get_pixel(1, 0).0, [100, 150, 200, 200]);

        let empty = RgbaImage::new(0, 4);
        let resized_empty = ScreenCapturer::resize_rgba_bilinear_fast(&empty, 3, 2);
        assert_eq!(resized_empty.dimensions(), (3, 2));
    }

    fn raw_node(name: &str, control_type: &str, x: i32, y: i32, w: u32, h: u32) -> UiElement {
        UiElement {
            tag_id: 0,
            name: name.into(),
            control_type: control_type.into(),
            automation_id: String::new(),
            class_name: String::new(),
            bounds: Rect::new(x, y, w, h),
            is_enabled: true,
            is_offscreen: false,
            hwnd: 7,
        }
    }

    #[test]
    fn test_enriched_filter_matches_plain_filter_and_keeps_metadata_aligned() {
        let viewport = Rect::new(0, 0, 1920, 1080);
        let mut disabled = raw_node("Disabled", "Button", 10, 400, 80, 24);
        disabled.is_enabled = false;
        let raw = vec![
            raw_node("Second row", "Button", 300, 200, 80, 24),
            raw_node("Wrapper", "ListItem", 99, 99, 82, 26),
            raw_node("Link", "Hyperlink", 100, 100, 80, 24),
            raw_node("First", "Edit", 10, 20, 200, 24),
            raw_node("Tiny", "Button", 5, 5, 2, 2),
            disabled,
            raw_node("Offscreen", "Button", 5000, 5000, 80, 24),
            raw_node("First", "Edit", 10, 20, 200, 24),
        ];
        // Tag every raw node with a runtime id derived from its original position.
        let enriched: Vec<EnrichedUiNode> = raw
            .iter()
            .cloned()
            .enumerate()
            .map(|(i, element)| EnrichedUiNode {
                native_hwnd: None,
                runtime_id: vec![42, i as i32],
                pattern_mask: 1 << (i % 8),
                value_preview: Some(format!("value of {}", element.name)),
                expanded: Some(i % 2 == 0),
                is_password: false,
                element,
            })
            .collect();

        let plain = UiaSnapshotter::filter_and_assign_tags(raw.clone(), viewport);
        let rich = UiaSnapshotter::filter_and_assign_tags_enriched(enriched, viewport);

        // Identical filtering, dedup, wrapper suppression, reading order and tag numbering.
        let rich_elements: Vec<UiElement> = rich.iter().map(|n| n.element.clone()).collect();
        assert_eq!(plain, rich_elements);
        assert_eq!(
            plain.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            vec!["First", "Link", "Second row"]
        );
        assert_eq!(
            plain.iter().map(|n| n.tag_id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        // Each survivor still carries the metadata of the raw node it came from.
        for node in &rich {
            let source_idx = node.runtime_id[1] as usize;
            assert_eq!(raw[source_idx].name, node.element.name);
            assert_eq!(raw[source_idx].bounds, node.element.bounds);
            assert_eq!(
                node.value_preview.as_deref(),
                Some(format!("value of {}", node.element.name).as_str())
            );
            assert_eq!(node.pattern_mask, 1 << (source_idx % 8));
        }
        assert_eq!(uia_control_type_name(50004), "Edit");
        assert_eq!(uia_control_type_name(50011), "MenuItem");
        assert_eq!(uia_control_type_name(1), "Unknown");
    }
}
