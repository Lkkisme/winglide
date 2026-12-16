//! Luminous White Liquid Frosted Glass Orb & Morphing Capsule (`Windows.UI.Composition` +
//! Direct2D + DirectWrite + Spring Physics + Zero-Hook Push-to-Talk).
//!
//! Aesthetic & engineering invariants:
//! - Default = Luminous Pearl White Liquid Frosted Glass (auto-adapting to Windows Light/Dark
//!   theme via `HKCU\...\Themes\Personalize\AppsUseLightTheme`).
//! - Uses official `DWMWA_USE_HOSTBACKDROPBRUSH` + `Windows.UI.Composition` `HostBackdropBrush`
//!   for native backdrop sampling when supported; otherwise uses the palette fallback.
//! - Prefers integrated low-power GPU (`DXGI_GPU_PREFERENCE_MINIMUM_POWER`, WARP fallback) so
//!   laptop discrete GPUs stay asleep; sleeps on `GetMessageW` at `0.000%` CPU when idle.
//! - Zero `WH_KEYBOARD_LL` hooks: idle uses official `RegisterHotKey` only; bare `Esc` is
//!   dynamically registered strictly while active (`Listening`/`Gliding`) and unregistered on idle.
//! - Respects `WDA_EXCLUDEFROMCAPTURE` by default (`--demo-visible-in-capture` opt-in for demos).

use crate::overlay::is_demo_visible_in_capture;
use crate::steer_bar::{parse_global_hotkey, send_steer_message_pipe, SteerMessage, STEER_PIPE_NAME};
use crate::types::{WinglideError, WinglideResult};
use crate::voice_input::{
    encode_wav_pcm16_mono, resample_to_16k_mono, transcribe_wav_bytes, trim_silence_p10,
    DualModeTrigger, LoudnessTracker, MicCaptureHandle, SignalWatch, SttConfig, TriggerAction,
    TARGET_STT_SAMPLE_RATE,
};
use std::f32::consts::TAU;
use std::path::Path;

/// Theme mode selector for the floating liquid glass capsule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GlassThemePreference {
    /// Auto-follow Windows `AppsUseLightTheme` (defaults to Luminous Pearl White Glass).
    #[default]
    Auto,
    /// Force Luminous Pearl White Liquid Frosted Glass.
    Light,
    /// Force Warm Frosted Graphite Glass.
    Dark,
}

impl GlassThemePreference {
    pub fn from_arg(raw: &str) -> WinglideResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Ok(Self::Auto),
            "light" | "white" | "pearl" => Ok(Self::Light),
            "dark" | "graphite" => Ok(Self::Dark),
            other => Err(WinglideError::InvalidArgument(format!(
                "invalid theme '{other}': expected auto|light|dark"
            ))),
        }
    }
}

/// RGBA color tuple `(r, g, b, a)` in `0..=255`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba8(pub u8, pub u8, pub u8, pub u8);

/// Complete surface & ink palette for the floating liquid glass capsule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlassPalette {
    pub is_light: bool,
    pub glass_top: Rgba8,
    pub glass_bottom: Rgba8,
    pub solid_fallback: Rgba8,
    pub rim_specular: Rgba8,
    pub rim_hairline: Rgba8,
    pub text_primary: Rgba8,
    pub text_secondary: Rgba8,
    pub orb_core: Rgba8,
    pub orb_mid: Rgba8,
    pub orb_outer: Rgba8,
    pub wave_bar: Rgba8,
    pub badge_bg: Rgba8,
    pub badge_text: Rgba8,
}

impl GlassPalette {
    /// Luminous Pearl White Liquid Frosted Glass — crisp alabaster glass lit softly from above,
    /// subtle 1px specular top rim, deep charcoal ink, and an opalescent pearl orb.
    pub fn pearl_light() -> Self {
        Self {
            is_light: true,
            glass_top: Rgba8(255, 255, 255, 114),
            glass_bottom: Rgba8(242, 247, 255, 138),
            solid_fallback: Rgba8(248, 250, 253, 232),
            rim_specular: Rgba8(255, 255, 255, 250),
            rim_hairline: Rgba8(15, 23, 42, 24),
            text_primary: Rgba8(17, 24, 39, 255),
            text_secondary: Rgba8(100, 116, 139, 255),
            orb_core: Rgba8(255, 254, 251, 244),
            orb_mid: Rgba8(228, 236, 249, 182),
            orb_outer: Rgba8(178, 193, 221, 162),
            wave_bar: Rgba8(102, 126, 193, 230),
            badge_bg: Rgba8(15, 23, 42, 16),
            badge_text: Rgba8(71, 85, 105, 240),
        }
    }

    /// Refined Warm Frosted Graphite Glass — used strictly when Windows Dark Mode is active or
    /// explicitly requested via `--theme dark`.
    pub fn frosted_dark() -> Self {
        Self {
            is_light: false,
            glass_top: Rgba8(40, 45, 56, 128),
            glass_bottom: Rgba8(24, 28, 36, 158),
            solid_fallback: Rgba8(32, 35, 42, 242),
            rim_specular: Rgba8(255, 255, 255, 76),
            rim_hairline: Rgba8(255, 255, 255, 24),
            text_primary: Rgba8(248, 250, 252, 255),
            text_secondary: Rgba8(156, 163, 175, 255),
            orb_core: Rgba8(247, 250, 255, 238),
            orb_mid: Rgba8(204, 218, 241, 178),
            orb_outer: Rgba8(151, 166, 199, 146),
            wave_bar: Rgba8(175, 196, 241, 235),
            badge_bg: Rgba8(255, 255, 255, 22),
            badge_text: Rgba8(203, 213, 225, 240),
        }
    }

    pub fn resolve(pref: GlassThemePreference) -> Self {
        match pref {
            GlassThemePreference::Light => Self::pearl_light(),
            GlassThemePreference::Dark => Self::frosted_dark(),
            GlassThemePreference::Auto => {
                if system_uses_light_theme() {
                    Self::pearl_light()
                } else {
                    Self::frosted_dark()
                }
            }
        }
    }
}

/// Reads Windows `AppsUseLightTheme` (`true` = Light mode / default when unavailable).
pub fn system_uses_light_theme() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::core::w;
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
        let mut v = 1u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let r = RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut v as *mut u32).cast()),
            Some(&mut len),
        );
        r.is_err() || v != 0
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Reads Windows `EnableTransparency` (`true` when DWM glass transparency is enabled).
pub fn system_transparency_enabled() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows::core::w;
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
        let mut v = 1u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let r = RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut v as *mut u32).cast()),
            Some(&mut len),
        );
        r.is_err() || v != 0
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Four-state morphing visual state machine for the floating top-center capsule.
#[derive(Debug, Clone, PartialEq)]
pub enum CapsuleVisualState {
    /// Ultra-minimal translucent top-center breathing dot (`50 × 22`, click-through, 0.000% CPU).
    IdleDot,
    /// Listening pill (`344 × 52`) with 60 fps audio-reactive liquid orb & 5 smooth micro-bars.
    Listening {
        loudness: f32,
        hands_free: bool,
        status: String,
        dead_mic_warn: bool,
    },
    /// Compact unobtrusive execution pill (`196 × 40`, e.g. `Gliding · Esc×2`).
    Gliding {
        label: String,
        pulse: f32,
    },
    /// Brief subtle confirmation pill (`232 × 40`, e.g. `Human priority` or `Sent`).
    Notice { label: String },
}

impl CapsuleVisualState {
    /// Target `(width_dip, height_dip, radius_dip)` for each state.
    pub fn target_geometry(&self) -> (f32, f32, f32) {
        match self {
            Self::IdleDot => (50.0, 22.0, 11.0),
            Self::Listening { .. } => (344.0, 52.0, 26.0),
            Self::Gliding { .. } => (196.0, 40.0, 20.0),
            Self::Notice { .. } => (232.0, 40.0, 20.0),
        }
    }
}

/// Second-order damped harmonic oscillator with asymmetric expand/collapse feel:
/// - Expand: `f = 3.4 Hz, zeta = 0.78` (subtle <10% organic bloom)
/// - Collapse: `f = 7.0 Hz, zeta = 1.00` (critically damped, zero overshoot)
#[derive(Debug, Clone, Copy)]
pub struct Spring1D {
    pub x: f32,
    pub v: f32,
    pub target: f32,
}

impl Spring1D {
    pub fn new(initial: f32) -> Self {
        Self {
            x: initial,
            v: 0.0,
            target: initial,
        }
    }

    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// Advances the spring using sub-steps `h <= 1/240 s` for identical feel at 60/144/240 Hz.
    /// Returns `true` once settled (`|x - target| < 0.2 && |v| < 3.0`).
    pub fn step(&mut self, dt: f32) -> bool {
        let expanding = self.target > self.x;
        let (freq, zeta) = if expanding { (3.4f32, 0.78f32) } else { (7.0f32, 1.0f32) };
        let omega = TAU * freq;
        let clamped_dt = dt.clamp(0.0, 0.1);
        let substeps = ((clamped_dt * 240.0).ceil() as usize).max(1);
        let h = clamped_dt / substeps as f32;
        for _ in 0..substeps {
            let acc = -omega * omega * (self.x - self.target) - 2.0 * zeta * omega * self.v;
            self.v += acc * h;
            self.x += self.v * h;
        }
        if (self.x - self.target).abs() < 0.2 && self.v.abs() < 3.0 {
            self.x = self.target;
            self.v = 0.0;
            true
        } else {
            false
        }
    }
}

/// Computes `N` 2π-periodic polar contour points `(x, y)` for the audio-reactive liquid orb:
/// `r(theta, t) = R0 * (1 + 0.22 * L + 0.035 * sin(1.8 * t)) + R0 * L * (0.08 * sin(2*theta + 3.1*t) + 0.05 * cos(3*theta - 4.3*t))`
pub fn liquid_orb_contour(cx: f32, cy: f32, base_r: f32, loudness: f32, t: f32, samples: usize) -> Vec<(f32, f32)> {
    let n = samples.max(12);
    let l = loudness.clamp(0.0, 1.0);
    let breath = 0.035 * (1.8 * t).sin();
    let mut pts = Vec::with_capacity(n);
    for i in 0..n {
        let theta = TAU * (i as f32) / (n as f32);
        let ripple = 0.08 * (2.0 * theta + 3.1 * t).sin() + 0.05 * (3.0 * theta - 4.3 * t).cos();
        let r = base_r * (1.0 + 0.22 * l + breath) + base_r * l * ripple;
        pts.push((cx + r * theta.cos(), cy + r * theta.sin()));
    }
    pts
}

/// Computes 5 normalized bar heights `[0.18..1.0]` for the delicate equalizer micro-bars.
pub fn waveform_bar_heights(loudness: f32, t: f32) -> [f32; 5] {
    let l = loudness.clamp(0.0, 1.0);
    let weights = [0.58f32, 0.86, 1.0, 0.82, 0.54];
    let phases = [0.0f32, 1.15, 2.3, 3.45, 4.6];
    let mut out = [0.2f32; 5];
    for i in 0..5 {
        let osc = 0.5 + 0.5 * (t * (6.2 + i as f32 * 0.85) + phases[i]).sin();
        let active = (0.20 + 0.80 * l * (0.45 + 0.55 * osc)) * weights[i];
        out[i] = active.clamp(0.18, 1.0);
    }
    out
}

#[derive(Clone, Copy)]
struct PearlLobe {
    x: f32,
    y: f32,
    radius: f32,
    color: Rgba8,
}

fn pearl_lobes(pal: GlassPalette, t: f32) -> [PearlLobe; 4] {
    let phase = t * 0.24;
    let colors = if pal.is_light {
        [
            Rgba8(137, 217, 235, 104),
            Rgba8(173, 164, 238, 104),
            Rgba8(243, 174, 201, 86),
            Rgba8(250, 211, 165, 80),
        ]
    } else {
        [
            Rgba8(151, 223, 239, 104),
            Rgba8(180, 176, 245, 108),
            Rgba8(234, 184, 215, 82),
            Rgba8(242, 214, 188, 72),
        ]
    };
    std::array::from_fn(|i| {
        let angle = phase + i as f32 * TAU * 0.25 - 2.55;
        let distance = [0.61, 0.65, 0.59, 0.63][i];
        PearlLobe {
            x: distance * angle.cos(),
            y: distance * angle.sin(),
            radius: [0.94, 0.96, 0.90, 0.92][i],
            color: colors[i],
        }
    })
}

fn pearl_wave_colors(pal: GlassPalette) -> [Rgba8; 5] {
    if pal.is_light {
        [
            Rgba8(76, 143, 177, 232),
            Rgba8(87, 135, 190, 232),
            pal.wave_bar,
            Rgba8(137, 113, 182, 232),
            Rgba8(167, 101, 154, 232),
        ]
    } else {
        [
            Rgba8(151, 211, 228, 235),
            Rgba8(161, 202, 238, 235),
            pal.wave_bar,
            Rgba8(201, 184, 239, 235),
            Rgba8(231, 179, 211, 235),
        ]
    }
}

fn transparent(c: Rgba8) -> Rgba8 {
    Rgba8(c.0, c.1, c.2, 0)
}

fn pearl_rim_stops(pal: GlassPalette) -> [(f32, Rgba8); 6] {
    let alpha = if pal.is_light { 72 } else { 52 };
    let sky = Rgba8(144, 213, 231, alpha);
    let champagne = Rgba8(242, 213, 174, alpha);
    [
        (0.0, transparent(sky)),
        (0.16, sky),
        (0.39, Rgba8(179, 182, 238, alpha)),
        (0.64, Rgba8(235, 177, 207, alpha)),
        (0.85, champagne),
        (1.0, transparent(champagne)),
    ]
}

fn pearl_layout(width: f32, height: f32) -> (f32, f32, f32) {
    let progress = ((width - 50.0) / (196.0 - 50.0)).clamp(0.0, 1.0);
    let blend = progress * progress * (3.0 - 2.0 * progress);
    let center = width * 0.5;
    let left = height * 0.52;
    let radius = 5.5 + (height * 0.28 - 5.5) * blend;
    (center + (left - center) * blend, height * 0.5, radius)
}

fn pearl_crescent(ox: f32, oy: f32, radius: f32) -> Vec<(f32, f32)> {
    let mut points = Vec::with_capacity(34);
    for i in 0..=16 {
        let u = i as f32 / 16.0;
        let angle = 3.36 + 1.27 * u;
        let r = radius * 0.83;
        points.push((ox + r * angle.cos(), oy + r * angle.sin()));
    }
    for i in (0..=16).rev() {
        let u = i as f32 / 16.0;
        let angle = 3.36 + 1.27 * u;
        let thickness = 0.135 * (std::f32::consts::PI * u).sin();
        let r = radius * (0.83 - thickness);
        points.push((ox + r * angle.cos(), oy + r * angle.sin()));
    }
    points
}

/// Configuration for `winglide orb` (floating White Liquid Glass Voice + Steer Capsule).
#[derive(Debug, Clone)]
pub struct GlassOrbConfig {
    pub hotkey: String,
    pub theme: GlassThemePreference,
    pub dry_run: bool,
    pub demo_visible_in_capture: bool,
}

impl Default for GlassOrbConfig {
    fn default() -> Self {
        Self {
            hotkey: "alt+q".into(),
            theme: GlassThemePreference::Auto,
            dry_run: false,
            demo_visible_in_capture: false,
        }
    }
}

/// Launch the zero-hook White Liquid Frosted Glass floating voice/steer capsule (`winglide orb`).
pub fn run_glass_orb(cfg: &GlassOrbConfig) -> WinglideResult<serde_json::Value> {
    crate::overlay::set_demo_visible_in_capture(cfg.demo_visible_in_capture);
    let (mods, vk, pretty) = parse_global_hotkey(&cfg.hotkey)
        .map_err(WinglideError::InvalidArgument)?;
    let palette = GlassPalette::resolve(cfg.theme);
    let stt = SttConfig::from_env()?;
    if cfg.dry_run {
        return Ok(serde_json::json!({
            "ok": true,
            "mode": "glass_orb_dry_run",
            "hotkey": pretty,
            "theme": if palette.is_light { "pearl_light" } else { "frosted_dark" },
            "stt_provider": stt.as_ref().map(|s| s.provider.as_str()),
            "zero_keyboard_hooks": true,
        }));
    }
    #[cfg(windows)]
    {
        win_capsule::run_live_orb_loop(mods, vk, &pretty, cfg.theme, stt)
    }
    #[cfg(not(windows))]
    {
        let _ = (mods, vk);
        Err(WinglideError::PlatformError(
            "WinGlide Glass Orb requires Windows 10/11".into(),
        ))
    }
}

use tiny_skia::{Color, FillRule, GradientStop, LineCap, LinearGradient, Paint, PathBuilder, Pixmap,
    Point, RadialGradient, SpreadMode, Stroke, Transform};

fn box_blur_axis(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize, horizontal: bool) {
    let (lines, len, stride, step) = if horizontal { (h, w, w * 4, 4) } else { (w, h, 4, w * 4) };
    let divisor = (2 * r + 1) as u64;
    for line in 0..lines {
        let base = line * stride;
        let mut sum = [0u64; 4];
        for tap in 0..=2 * r {
            let i = base + tap.saturating_sub(r).min(len - 1) * step;
            for c in 0..4 { sum[c] += src[i + c] as u64; }
        }
        for pos in 0..len {
            let out = base + pos * step;
            let remove = base + pos.saturating_sub(r) * step;
            let add = base + (pos + r + 1).min(len - 1) * step;
            for c in 0..4 {
                dst[out + c] = ((sum[c] + divisor / 2) / divisor) as u8;
                sum[c] -= src[remove + c] as u64;
                sum[c] += src[add + c] as u64;
            }
        }
    }
}

fn blur_region_rgba(pm: &Pixmap, rx: u32, ry: u32, rw: u32, rh: u32, radius: u32) -> WinglideResult<Pixmap> {
    let invalid = || WinglideError::PlatformError("Invalid preview blur region".into());
    let right = rx.checked_add(rw).ok_or_else(invalid)?;
    let bottom = ry.checked_add(rh).ok_or_else(invalid)?;
    if rw == 0 || rh == 0 || right > pm.width() || bottom > pm.height()
        || radius > pm.width().max(pm.height()) || radius > u32::MAX - 2 {
        return Err(invalid());
    }
    let crop = |source: &Pixmap, x: u32, y: u32, w, h| {
        tiny_skia::IntRect::from_xywh(x as i32, y as i32, w, h)
            .and_then(|rect| source.clone_rect(rect)).ok_or_else(invalid)
    };
    let x = rx.saturating_sub(radius);
    let y = ry.saturating_sub(radius);
    let w = right.saturating_add(radius).min(pm.width()) - x;
    let h = bottom.saturating_add(radius).min(pm.height()) - y;
    let mut area = crop(pm, x, y, w, h)?;
    if radius == 0 { return Ok(area); }
    let mut scratch = vec![0; area.data().len()];
    for r in [radius / 3, (radius + 1) / 3, radius.div_ceil(3)] {
        if r == 0 { continue; }
        box_blur_axis(area.data(), &mut scratch, w as usize, h as usize, r as usize, true);
        box_blur_axis(&scratch, area.data_mut(), w as usize, h as usize, r as usize, false);
    }
    crop(&area, rx - x, ry - y, rw, rh)
}

fn invalid_shape() -> WinglideError {
    WinglideError::PlatformError("Invalid preview geometry or gradient".into())
}

fn solid(c: Rgba8) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(c.0, c.1, c.2, c.3);
    paint
}

fn stops(colors: &[(f32, Rgba8)]) -> Vec<GradientStop> {
    colors.iter().map(|&(t, c)| GradientStop::new(t, Color::from_rgba8(c.0, c.1, c.2, c.3))).collect()
}

fn linear(start: (f32, f32), end: (f32, f32), colors: &[(f32, Rgba8)]) -> WinglideResult<Paint<'static>> {
    let shader = LinearGradient::new(Point::from_xy(start.0, start.1), Point::from_xy(end.0, end.1),
        stops(colors), SpreadMode::Pad, Transform::identity()).ok_or_else(invalid_shape)?;
    Ok(Paint { shader, ..Default::default() })
}

fn fill(pm: &mut Pixmap, path: &tiny_skia::Path, paint: &Paint<'_>) {
    pm.fill_path(path, paint, FillRule::Winding, Transform::identity(), None);
}

fn stroke(pm: &mut Pixmap, path: &tiny_skia::Path, paint: &Paint<'_>, width: f32) {
    pm.stroke_path(path, paint, &Stroke { width, line_cap: LineCap::Round, ..Default::default() },
        Transform::identity(), None);
}

fn panel(pm: &mut Pixmap, [x, y, w, h]: [f32; 4], r: f32, c: Rgba8) -> WinglideResult<()> {
    let path = rounded_rect_path(x, y, w, h, r).ok_or_else(invalid_shape)?;
    fill(pm, &path, &solid(c));
    Ok(())
}

fn shadow(pm: &mut Pixmap, [x, y, w, h]: [f32; 4], r: f32, scale: f32) -> WinglideResult<()> {
    for i in 1..=16 {
        let d = i as f32 * scale;
        panel(pm, [x - d, y - d * 0.28, w + d * 2.0, h + d * 2.0], r + d,
            Rgba8(31, 52, 90, 1 + (16 - i) / 4))?;
    }
    Ok(())
}

fn draw_preview_glass(pm: &mut Pixmap, bounds: [u32; 4], r: f32, pal: GlassPalette, blur: u32) -> WinglideResult<()> {
    let [x, y, w, h] = bounds;
    let blurred = blur_region_rgba(pm, x, y, w, h, blur)?;
    let (fw, fh) = (w as f32, h as f32);
    let body = rounded_rect_path(0.0, 0.0, fw, fh, r).ok_or_else(invalid_shape)?;
    let mut mask = tiny_skia::Mask::new(w, h).ok_or_else(invalid_shape)?;
    mask.fill_path(&body, FillRule::Winding, true, Transform::identity());
    let mut layer = Pixmap::new(w, h).ok_or_else(invalid_shape)?;
    let paint = tiny_skia::PixmapPaint::default();
    layer.draw_pixmap(0, 0, blurred.as_ref(), &paint, Transform::identity(), Some(&mask));
    fill(&mut layer, &body, &linear((0.0, 0.0), (0.0, fh), &[(0.0, pal.glass_top), (1.0, pal.glass_bottom)])?);
    stroke(&mut layer, &body, &solid(pal.rim_hairline), 1.8);
    let rim = rounded_rect_path(1.0, 1.0, fw - 2.0, fh - 2.0, r - 1.0).ok_or_else(invalid_shape)?;
    stroke(&mut layer, &rim, &linear((0.0, 0.0), (0.0, fh * 0.75),
        &[(0.0, pal.rim_specular), (1.0, transparent(pal.rim_specular))])?, 1.5);
    if fw > r * 2.0 {
        let film = linear((r, 1.0), (fw - r, 1.0), &pearl_rim_stops(pal))?;
        let line = rounded_rect_path(r, 1.0, fw - r * 2.0, 1.2, 0.6).ok_or_else(invalid_shape)?;
        fill(&mut layer, &line, &film);
    }
    shadow(pm, bounds.map(|v| v as f32), r, 0.52)?;
    pm.draw_pixmap(x as i32, y as i32, layer.as_ref(), &paint, Transform::identity(), None);
    Ok(())
}

fn glow(pm: &mut Pixmap, path: &tiny_skia::Path, x: f32, y: f32, r: f32, c: Rgba8) -> WinglideResult<()> {
    let center = Point::from_xy(x, y);
    let shader = RadialGradient::new(center, center, r, stops(&[(0.0, c),
        (0.55, Rgba8(c.0, c.1, c.2, c.3 / 2)), (1.0, transparent(c))]),
        SpreadMode::Pad, Transform::identity()).ok_or_else(invalid_shape)?;
    fill(pm, path, &Paint { shader, ..Default::default() });
    Ok(())
}

fn draw_preview_pearl(pm: &mut Pixmap, (x, y): (f32, f32), r: f32, pal: GlassPalette,
                      loudness: f32, time: f32) -> WinglideResult<()> {
    if ![x, y, r, loudness, time].into_iter().all(f32::is_finite) || r <= 0.0 { return Err(invalid_shape()); }
    let halo = PathBuilder::from_circle(x, y, r * 1.7).ok_or_else(invalid_shape)?;
    glow(pm, &halo, x, y, r * 1.7, Rgba8(131, 159, 238, 114))?;
    let orb = closed_smooth_path(&liquid_orb_contour(x, y, r, loudness, time, 44)).ok_or_else(invalid_shape)?;
    let shader = RadialGradient::new(Point::from_xy(x - r * 0.12, y - r * 0.16), Point::from_xy(x, y),
        r * 1.16, stops(&[(0.0, pal.orb_core), (0.56, pal.orb_mid), (1.0, pal.orb_outer)]),
        SpreadMode::Pad, Transform::identity()).ok_or_else(invalid_shape)?;
    fill(pm, &orb, &Paint { shader, ..Default::default() });
    for l in pearl_lobes(pal, time) {
        glow(pm, &orb, x + l.x * r, y + l.y * r, r * l.radius, l.color)?;
    }
    glow(pm, &orb, x - 0.08 * r, y - 0.12 * r, r * 0.62, Rgba8(255, 254, 250, 136))?;
    glow(pm, &orb, x + 0.45 * r, y + 0.49 * r, r * 0.43, Rgba8(255, 224, 211, 108))?;
    stroke(pm, &orb, &solid(Rgba8(255, 255, 255, 174)), 0.8);
    let crescent = closed_smooth_path(&pearl_crescent(x, y, r)).ok_or_else(invalid_shape)?;
    fill(pm, &crescent, &solid(Rgba8(255, 255, 255, 226)));
    Ok(())
}

fn draw_coach(pm: &mut Pixmap) -> WinglideResult<()> {
    let button = rounded_rect_path(1286.0, 594.0, 179.0, 48.0, 13.0).ok_or_else(invalid_shape)?;
    let (x, y) = (1274.0f32, 618.0f32);
    let (cx, cy) = (1136.0, 620.0);
    let len = (x - cx).hypot(y - cy);
    if !len.is_finite() || len <= 0.0 { return Err(invalid_shape()); }
    let (u, v) = ((x - cx) / len, (y - cy) / len);
    let mut curve = PathBuilder::new();
    curve.move_to(996.0, 496.0);
    curve.cubic_to(1090.0, 492.0, cx, cy, x, y);
    for wing in [-7.0, 7.0] {
        curve.move_to(x, y);
        curve.line_to(x - u * 13.0 - v * wing, y - v * 13.0 + u * wing);
    }
    let arrow = curve.finish().ok_or_else(invalid_shape)?;
    for (width, alpha) in [(16.0, 18), (10.0, 34), (5.0, 78), (3.0, 245)] {
        let blue = solid(Rgba8(36, 113, 251, alpha));
        stroke(pm, &button, &blue, width * 0.8);
        stroke(pm, &arrow, &blue, width);
    }
    draw_preview_glass(pm, [835, 473, 161, 43], 21.5, GlassPalette::pearl_light(), 18)
}

fn desktop_window(pm: &mut Pixmap, bounds: [f32; 4]) -> WinglideResult<()> {
    let [x, y, w, h] = bounds;
    shadow(pm, bounds, 18.0, 1.25)?;
    let frame = rounded_rect_path(x, y, w, h, 18.0).ok_or_else(invalid_shape)?;
    fill(pm, &frame, &solid(Rgba8(237, 242, 251, 255)));
    panel(pm, [x, y + 41.0, w, h - 41.0], 18.0, Rgba8(255, 255, 255, 255))?;
    panel(pm, [x, y + 41.0, w, 20.0], 0.0, Rgba8(255, 255, 255, 255))?;
    stroke(pm, &frame, &solid(Rgba8(76, 96, 133, 45)), 1.0);
    // Authentic Windows 11 top-right window caption glyphs (-, [], x)
    let glyph = solid(Rgba8(100, 116, 139, 178));
    let cy = y + 20.5;
    let mut min_pb = PathBuilder::new();
    min_pb.move_to(x + w - 82.0, cy);
    min_pb.line_to(x + w - 71.0, cy);
    if let Some(p) = min_pb.finish() { stroke(pm, &p, &glyph, 1.35); }
    if let Some(max_p) = rounded_rect_path(x + w - 55.0, cy - 5.0, 10.0, 10.0, 1.6) {
        stroke(pm, &max_p, &glyph, 1.35);
    }
    let mut cls_pb = PathBuilder::new();
    cls_pb.move_to(x + w - 28.0, cy - 4.8);
    cls_pb.line_to(x + w - 18.4, cy + 4.8);
    cls_pb.move_to(x + w - 18.4, cy - 4.8);
    cls_pb.line_to(x + w - 28.0, cy + 4.8);
    if let Some(p) = cls_pb.finish() { stroke(pm, &p, &glyph, 1.35); }
    Ok(())
}

/// Render the deterministic 1600×900 offline liquid-glass hero.
pub fn render_capsule_preview_sheet_png(out_path: &Path) -> WinglideResult<()> {
    use PreviewWeight::*;
    let mut pm = Pixmap::new(1600, 900).ok_or_else(|| WinglideError::PlatformError("allocate preview pixmap".into()))?;
    let text = PreviewTextRenderer::new()?;
    let light = GlassPalette::pearl_light();
    let dark = GlassPalette::frosted_dark();
    let ink = Rgba8(15, 23, 42, 255);
    let slate = Rgba8(71, 85, 105, 255);
    let blue = Rgba8(32, 92, 194, 255);
    let label = |pm: &mut Pixmap, string: &str, bounds, size, weight, color, centered| {
        text.draw(pm, PreviewText { text: string, bounds, size, weight, display: false,
            centered, ink: PreviewInk::Solid(color) })
    };
    let canvas = rounded_rect_path(0.0, 0.0, 1600.0, 900.0, 0.0).ok_or_else(invalid_shape)?;
    fill(&mut pm, &canvas, &linear((0.0, 0.0), (1600.0, 900.0), &[
        (0.0, Rgba8(238, 246, 255, 255)), (0.5, Rgba8(250, 251, 253, 255)), (1.0, Rgba8(255, 243, 236, 255)),
    ])?);
    glow(&mut pm, &canvas, 890.0, 225.0, 440.0, Rgba8(125, 211, 252, 58))?;
    glow(&mut pm, &canvas, 1335.0, 580.0, 460.0, Rgba8(220, 169, 218, 49))?;

    let (level, time) = (0.68, 1.2);
    draw_preview_pearl(&mut pm, (119.0, 203.0), 40.0, light, level, time)?;
    let title = PreviewText { text: "AI shouldn't hijack", bounds: [76, 273, 635, 86], size: 68.0,
        weight: Bold, display: true, centered: false, ink: PreviewInk::Solid(ink) };
    let accent = PreviewText { text: "your mouse.", bounds: [76, 350, 425, 86],
        ink: PreviewInk::Horizontal(Rgba8(59, 98, 133, 255), Rgba8(124, 88, 122, 255)), ..title };
    let size = title.size;
    #[cfg(windows)]
    let size = [title, accent].into_iter().try_fold(size, |current, row| -> WinglideResult<f32> {
        let width = text.width(row)?;
        let available = row.bounds[2] as f32 - 4.0;
        let fitted = row.size * available / width;
        if !current.is_finite() || !fitted.is_finite() { return Err(invalid_shape()); }
        Ok(current.min(fitted))
    })?;
    for row in [title, accent] { text.draw(&mut pm, PreviewText { size, ..row })?; }
    draw_preview_glass(&mut pm, [76, 468, 475, 46], 23.0, light, 18)?;
    label(&mut pm, "WinGlide · ~3.7 MiB Rust MCP Server for Windows", [90, 468, 447, 46], 17.0, SemiBold, ink, true)?;
    label(&mut pm, "Background Windows UI Automation · Visual Guide Arrows", [78, 548, 620, 34], 19.0, Regular, slate, false)?;
    label(&mut pm, "Zero Python or Electron · MIT / Apache-2.0", [78, 581, 620, 34], 19.0, Regular, slate, false)?;

    desktop_window(&mut pm, [757.0, 226.0, 515.0, 374.0])?;
    panel(&mut pm, [859.0, 233.0, 181.0, 34.0], 8.0, Rgba8(134, 192, 255, 230))?;
    panel(&mut pm, [767.0, 280.0, 46.0, 307.0], 10.0, Rgba8(241, 245, 251, 255))?;
    for i in 0..5 {
        panel(&mut pm, [781.0, 299.0 + i as f32 * 36.0, 18.0, 18.0], 5.0,
            if i == 0 { Rgba8(101, 158, 250, 255) } else { Rgba8(201, 213, 231, 255) })?;
    }
    let tokens = [Rgba8(148, 120, 224, 190), Rgba8(72, 150, 244, 180),
        Rgba8(55, 178, 144, 170), Rgba8(117, 139, 169, 135)];
    for (row, indent) in [0, 1, 1, 2, 2, 1, 0, 0, 1, 2, 1, 0].into_iter().enumerate() {
        let mut x = 838.0 + indent as f32 * 21.0;
        for col in 0..[3, 4, 2, 4, 2, 1][row % 6] {
            let width = [38.0, 69.0, 32.0, 86.0, 52.0][(row + col * 2) % 5];
            panel(&mut pm, [x, 296.0 + row as f32 * 24.0, width, 8.0], 4.0, tokens[(row + col) % 4])?;
            x += width + 10.0;
        }
    }
    desktop_window(&mut pm, [1012.0, 334.0, 492.0, 350.0])?;
    label(&mut pm, "Ops", [1044, 388, 145, 44], 26.0, Bold, ink, false)?;
    panel(&mut pm, [1362.0, 395.0, 110.0, 32.0], 16.0, Rgba8(217, 249, 235, 255))?;
    label(&mut pm, "✓  Verified", [1362, 395, 110, 32], 15.0, SemiBold, Rgba8(8, 117, 84, 255), true)?;
    for (x, name, value, bg) in [(1044, "Completed", "128", Rgba8(237, 245, 255, 255)),
                                (1264, "Success rate", "98.4%", Rgba8(243, 240, 255, 255))] {
        panel(&mut pm, [x as f32, 448.0, 208.0, 78.0], 12.0, bg)?;
        label(&mut pm, name, [x + 17, 455, 175, 24], 14.0, Medium, slate, false)?;
        label(&mut pm, value, [x + 17, 477, 175, 39], 24.0, SemiBold, ink, false)?;
    }
    for (i, height) in [17.0, 23.0, 12.0, 28.0, 20.0, 33.0, 26.0, 39.0, 32.0, 43.0].into_iter().enumerate() {
        panel(&mut pm, [1268.0 + i as f32 * 21.0, 579.0 - height, 13.0, height], 4.0, Rgba8(191, 207, 231, 205))?;
    }
    draw_coach(&mut pm)?;
    label(&mut pm, "Export PDF", [1286, 594, 179, 48], 18.0, SemiBold, blue, true)?;
    label(&mut pm, "Click Export", [835, 473, 161, 43], 17.0, SemiBold, blue, true)?;

    let swatch = rounded_rect_path(931.0, 739.0, 574.0, 95.0, 24.0).ok_or_else(invalid_shape)?;
    fill(&mut pm, &swatch, &linear((931.0, 739.0), (1505.0, 834.0), &[
        (0.0, Rgba8(34, 43, 61, 255)), (0.32, Rgba8(63, 63, 91, 255)), (1.0, Rgba8(27, 31, 42, 255)),
    ])?);
    glow(&mut pm, &swatch, 999.0, 816.0, 113.0, Rgba8(104, 165, 255, 116))?;
    label(&mut pm, "Auto-adapts to Windows Dark Mode", [1152, 739, 336, 95], 17.0, Medium, dark.text_primary, true)?;

    let capsule = |pm: &mut Pixmap, bounds: [u32; 4], pal, listening| -> WinglideResult<()> {
        let [x, y, w, h] = bounds.map(|v| v as f32);
        draw_preview_glass(pm, bounds, h * 0.5, pal, 18)?;
        let (dx, dy, radius) = pearl_layout(w, h);
        draw_preview_pearl(pm, (x + dx, y + dy), radius, pal, level, time)?;
        if w == h { return Ok(()); }
        if listening {
            let colors = pearl_wave_colors(pal);
            for (i, bar) in waveform_bar_heights(level, time).into_iter().enumerate() {
                let height = h * 0.44 * bar;
                if !height.is_finite() { return Err(invalid_shape()); }
                let height = height.max(4.0);
                panel(pm, [x + dx + radius + 18.0 + i as f32 * 7.5, y + dy - height * 0.5, 3.6, height], 1.8, colors[i])?;
            }
            label(pm, "Listening…", [x as i32 + 119, y as i32, 178, h as i32], 20.0, SemiBold, pal.text_primary, true)?;
            panel(pm, [x + w - 72.0, y + dy - 14.0, 52.0, 28.0], 14.0, pal.badge_bg)?;
            label(pm, "Esc", [(x + w) as i32 - 72, y as i32, 52, h as i32], 14.0, Medium, pal.badge_text, true)?;
        } else {
            label(pm, "Gliding", [x as i32 + 40, y as i32, w as i32 - 80, h as i32], 17.0, Medium, pal.text_primary, true)?;
            panel(pm, [x + w - 36.0, y + dy - 11.0, 22.0, 22.0], 11.0, pal.badge_bg)?;
            panel(pm, [x + w - 29.0, y + dy - 4.0, 8.0, 8.0], 2.0, pal.badge_text)?;
        }
        Ok(())
    };
    capsule(&mut pm, [898, 106, 34, 34], light, false)?;
    capsule(&mut pm, [952, 101, 210, 44], light, false)?;
    capsule(&mut pm, [932, 194, 390, 60], light, true)?;
    capsule(&mut pm, [951, 763, 184, 47], dark, false)?;
    pm.save_png(out_path)
        .map_err(|e| WinglideError::IoError(format!("save preview png {}: {e}", out_path.display())))
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<tiny_skia::Path> {
    if ![x, y, w, h, radius].into_iter().all(f32::is_finite) || w <= 0.0 || h <= 0.0 || radius < 0.0 {
        return None;
    }
    let r = radius.min(w * 0.5).min(h * 0.5);
    let k = r * 0.5522848;
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn closed_smooth_path(pts: &[(f32, f32)]) -> Option<tiny_skia::Path> {
    if pts.len() < 3 {
        return None;
    }
    let mut pb = tiny_skia::PathBuilder::new();
    let n = pts.len();
    let mid = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) * 0.5, (a.1 + b.1) * 0.5);
    let start = mid(pts[n - 1], pts[0]);
    pb.move_to(start.0, start.1);
    for i in 0..n {
        let p = pts[i];
        let next = pts[(i + 1) % n];
        let m = mid(p, next);
        pb.quad_to(p.0, p.1, m.0, m.1);
    }
    pb.close();
    pb.finish()
}

#[derive(Clone, Copy)]
enum PreviewWeight { Regular, Medium, SemiBold, Bold }

#[derive(Clone, Copy)]
enum PreviewInk { Solid(Rgba8), Horizontal(Rgba8, Rgba8) }

#[derive(Clone, Copy)]
struct PreviewText<'a> {
    text: &'a str,
    bounds: [i32; 4],
    size: f32,
    weight: PreviewWeight,
    display: bool,
    centered: bool,
    ink: PreviewInk,
}

#[cfg(not(windows))]
struct PreviewTextRenderer;

#[cfg(not(windows))]
impl PreviewTextRenderer {
    fn new() -> WinglideResult<Self> { Ok(Self) }

    fn draw(&self, _: &mut Pixmap, spec: PreviewText<'_>) -> WinglideResult<()> {
        let _ = (spec.text, spec.bounds, spec.size, spec.weight, spec.display, spec.centered);
        match spec.ink {
            PreviewInk::Solid(c) => { let _ = c; }
            PreviewInk::Horizontal(a, b) => { let _ = (a, b); }
        }
        Ok(())
    }
}

#[cfg(windows)]
use preview_type::{resolve_dwrite_family, PreviewTextRenderer};

#[cfg(windows)]
mod preview_type {
    use super::{win_capsule::d2d_color, Pixmap, PreviewInk, PreviewText, PreviewWeight, WinglideError, WinglideResult};
    use windows::core::{Interface, HSTRING};
    use windows::Win32::Foundation::{BOOL, E_FAIL, E_INVALIDARG, RECT};
    use windows::Win32::Graphics::{
        Direct2D::{Common::*, *}, DirectWrite::*, Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        Gdi::{CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject,
              BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ},
    };

    pub(super) fn resolve_dwrite_family(factory: &IDWriteFactory, preferred: &str) -> HSTRING {
        let mut collection = None;
        unsafe {
            if factory.GetSystemFontCollection(&mut collection, false).is_ok() {
                if let Some(fonts) = collection {
                    for family in [preferred, "Segoe UI Variable", "Segoe UI"] {
                        let name = HSTRING::from(family);
                        let (mut index, mut exists) = (0, BOOL(0));
                        if fonts.FindFamilyName(&name, &mut index, &mut exists).is_ok() && exists.as_bool() {
                            return name;
                        }
                    }
                }
            }
        }
        HSTRING::from("Segoe UI")
    }

    #[derive(Default)]
    struct Dib {
        dc: HDC,
        bitmap: HBITMAP,
        previous: HGDIOBJ,
    }

    impl Drop for Dib {
        fn drop(&mut self) {
            unsafe {
                if !self.previous.is_invalid() { SelectObject(self.dc, self.previous); }
                if !self.bitmap.is_invalid() { let _ = DeleteObject(self.bitmap); }
                if !self.dc.is_invalid() { let _ = DeleteDC(self.dc); }
            }
        }
    }

    pub(super) struct PreviewTextRenderer {
        dwrite: IDWriteFactory,
        d2d: ID2D1Factory,
        display_family: HSTRING,
        text_family: HSTRING,
    }

    fn text_error(e: windows::core::Error) -> WinglideError {
        WinglideError::PlatformError(format!("Preview typography: {e}"))
    }

    impl PreviewTextRenderer {
        pub(super) fn new() -> WinglideResult<Self> {
            unsafe {
                let dwrite = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(text_error)?;
                let d2d = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).map_err(text_error)?;
                Ok(Self {
                    display_family: resolve_dwrite_family(&dwrite, "Segoe UI Variable Display"),
                    text_family: resolve_dwrite_family(&dwrite, "Segoe UI Variable Text"),
                    dwrite, d2d,
                })
            }
        }

        unsafe fn format(&self, spec: PreviewText<'_>) -> windows::core::Result<IDWriteTextFormat> {
            let family = if spec.display { &self.display_family } else { &self.text_family };
            let weight = match spec.weight {
                PreviewWeight::Regular => DWRITE_FONT_WEIGHT_REGULAR,
                PreviewWeight::Medium => DWRITE_FONT_WEIGHT_MEDIUM,
                PreviewWeight::SemiBold => DWRITE_FONT_WEIGHT_SEMI_BOLD,
                PreviewWeight::Bold => DWRITE_FONT_WEIGHT_BOLD,
            };
            let format = self.dwrite.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL, spec.size, &HSTRING::from("en-US"))?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            format.SetTextAlignment(if spec.centered { DWRITE_TEXT_ALIGNMENT_CENTER } else { DWRITE_TEXT_ALIGNMENT_LEADING })?;
            Ok(format)
        }

        pub(super) fn width(&self, spec: PreviewText<'_>) -> WinglideResult<f32> {
            unsafe {
                let format = self.format(spec).map_err(text_error)?;
                let utf16: Vec<_> = spec.text.encode_utf16().collect();
                let layout = self.dwrite.CreateTextLayout(&utf16, &format, spec.bounds[2] as f32,
                    spec.bounds[3] as f32).map_err(text_error)?;
                let mut metrics = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut metrics).map_err(text_error)?;
                if !metrics.width.is_finite() || metrics.width <= 0.0 { return Err(text_error(E_FAIL.into())); }
                Ok(metrics.width)
            }
        }

        pub(super) fn draw(&self, pm: &mut Pixmap, spec: PreviewText<'_>) -> WinglideResult<()> {
            let [x, y, w, h] = spec.bounds;
            if !spec.size.is_finite() || spec.size <= 0.0 || x < 0 || y < 0 || w <= 0 || h <= 0
                || x as u32 + w as u32 > pm.width() || y as u32 + h as u32 > pm.height() {
                return Err(text_error(E_INVALIDARG.into()));
            }
            let extent = match spec.ink {
                PreviewInk::Horizontal(..) => self.width(spec)?,
                PreviewInk::Solid(_) => w as f32,
            };
            unsafe { self.rasterize(pm, spec, extent).map_err(text_error) }
        }

        unsafe fn rasterize(&self, pm: &mut Pixmap, spec: PreviewText<'_>, extent: f32) -> windows::core::Result<()> {
            let [x, y, w, h] = spec.bounds;
            let len = (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4))
                .filter(|&n| n <= isize::MAX as usize).ok_or(E_INVALIDARG)?;
            let mut dib = Dib { dc: CreateCompatibleDC(None), ..Default::default() };
            if dib.dc.is_invalid() { return Err(E_FAIL.into()); }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            dib.bitmap = CreateDIBSection(dib.dc, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            dib.previous = SelectObject(dib.dc, dib.bitmap);
            if bits.is_null() || dib.previous.is_invalid() { return Err(E_FAIL.into()); }
            let stride = pm.width() as usize * 4;
            let origin = y as usize * stride + x as usize * 4;
            let offset = |i: usize| origin + i / w as usize * stride + i % w as usize * 4;
            for (i, pixel) in std::slice::from_raw_parts_mut(bits.cast::<[u8; 4]>(), len / 4).iter_mut().enumerate() {
                let j = offset(i);
                pixel.copy_from_slice(&pm.data()[j..j + 4]);
                pixel.swap(0, 2);
            }
            let target = self.d2d.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.0, dpiY: 96.0, ..Default::default()
            })?;
            target.BindDC(dib.dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
            let format = self.format(spec)?;
            let brush: ID2D1Brush = match spec.ink {
                PreviewInk::Solid(c) => target.CreateSolidColorBrush(&d2d_color(c), None)?.cast()?,
                PreviewInk::Horizontal(a, b) => {
                    let stops = target.CreateGradientStopCollection(&[
                        D2D1_GRADIENT_STOP { position: 0.0, color: d2d_color(a) },
                        D2D1_GRADIENT_STOP { position: 1.0, color: d2d_color(b) },
                    ], D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
                    target.CreateLinearGradientBrush(&D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                        startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 },
                        endPoint: D2D_POINT_2F { x: extent, y: 0.0 },
                    }, None, &stops)?.cast()?
                }
            };
            let layout = D2D_RECT_F { left: 0.0, top: 0.0, right: w as f32, bottom: h as f32 };
            let utf16: Vec<_> = spec.text.encode_utf16().collect();
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            target.BeginDraw();
            target.DrawText(&utf16, &format, &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            target.EndDraw(None, None)?;
            GdiFlush().ok()?;
            for (i, pixel) in std::slice::from_raw_parts(bits.cast::<[u8; 4]>(), len / 4).iter().enumerate() {
                let j = offset(i);
                pm.data_mut()[j..j + 4].copy_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
mod win_capsule {
    use super::*;
    use crate::capture_uia::ThreadPmv2DpiGuard;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use windows::core::{Interface, HSTRING, PCWSTR};
    use windows::Foundation::Numerics::{Matrix3x2, Vector2, Vector3};
    use windows::Foundation::Size;
    use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
    use windows::System::DispatcherQueueController;
    use windows::UI::Color as UiColor;
    use windows::UI::Composition::Desktop::DesktopWindowTarget;
    use windows::UI::Composition::{
        CompositionBrush, CompositionDrawingSurface, CompositionGraphicsDevice,
        CompositionRoundedRectangleGeometry, CompositionStretch, Compositor, ContainerVisual,
        SpriteVisual,
    };
    use windows::Win32::Foundation::{
        BOOL, COLORREF, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_GRADIENT_STOP,
        D2D_POINT_2F, D2D_RECT_F,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1PathGeometry,
        ID2D1RenderTarget, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_CAP_STYLE_ROUND,
        D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
        D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_EXTEND_MODE_CLAMP,
        D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
        D2D1_LINE_JOIN_ROUND, D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT,
        D2D1_STROKE_STYLE_PROPERTIES1,
    };
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0,
        D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
        DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_MEDIUM,
        DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_WORD_WRAPPING_NO_WRAP,
    };
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_HOSTBACKDROPBRUSH};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, IDXGIAdapter1, IDXGIDevice, IDXGIFactory6, DXGI_CREATE_FACTORY_FLAGS,
        DXGI_GPU_PREFERENCE_MINIMUM_POWER,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::WinRT::Composition::{
        ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop, ICompositorInterop,
    };
    use windows::Win32::System::WinRT::{
        CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_NONE,
        DQTYPE_THREAD_CURRENT,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
        GetMessageW, KillTimer, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW,
        SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, TranslateMessage,
        HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, MSG, PM_REMOVE, SWP_NOACTIVATE, SW_SHOWNOACTIVATE,
        WM_APP, WM_CLOSE, WM_DESTROY, WM_DWMCOMPOSITIONCHANGED, WM_HOTKEY, WM_MOUSEACTIVATE,
        WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const HOTKEY_MAIN_ID: i32 = 41;
    const HOTKEY_ESC_ID: i32 = 42;
    const TIMER_ANIM_ID: usize = 7;
    const WM_APP_THEME_REFRESH: u32 = WM_APP + 1;
    const WDA_NONE: u32 = 0x0000_0000;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;

    #[link(name = "user32")]
    extern "system" {
        fn SetWindowDisplayAffinity(hwnd: isize, dw_affinity: u32) -> i32;
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn ui_color(c: Rgba8) -> UiColor {
        UiColor {
            A: c.3,
            R: c.0,
            G: c.1,
            B: c.2,
        }
    }

    pub(super) fn d2d_color(c: Rgba8) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: c.0 as f32 / 255.0,
            g: c.1 as f32 / 255.0,
            b: c.2 as f32 / 255.0,
            a: c.3 as f32 / 255.0,
        }
    }

    // Drop order matters: WinRT composition objects MUST drop before the D2D/D3D devices and
    // DispatcherQueueController that back them.
    struct CompDevice {
        graphics: CompositionGraphicsDevice,
        compositor: Compositor,
        text_badge_fmt: IDWriteTextFormat,
        text_primary_fmt: IDWriteTextFormat,
        _d2d: ID2D1Device,
        d2d_factory: ID2D1Factory1,
        _d3d: ID3D11Device,
        _dq: DispatcherQueueController,
    }

    impl CompDevice {
        unsafe fn new() -> WinglideResult<Self> {
            // WinRT ABI rule: DQTYPE_THREAD_CURRENT strictly requires DQTAT_COM_NONE
            // (passing DQTAT_COM_STA returns E_INVALIDARG / 0x80070057).
            let dq = CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })
            .map_err(|e| WinglideError::PlatformError(format!("CreateDispatcherQueueController: {e}")))?;

            let levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let mut d3d_opt: Option<ID3D11Device> = None;
            let hw_ok = CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|f| f.EnumAdapterByGpuPreference::<IDXGIAdapter1>(0, DXGI_GPU_PREFERENCE_MINIMUM_POWER))
                .and_then(|adapter| {
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&levels),
                        D3D11_SDK_VERSION,
                        Some(&mut d3d_opt),
                        None,
                        None,
                    )
                })
                .is_ok();
            if !hw_ok || d3d_opt.is_none() {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_opt),
                    None,
                    None,
                )
                .map_err(|e| WinglideError::PlatformError(format!("D3D11CreateDevice(WARP): {e}")))?;
            }
            let d3d = d3d_opt.ok_or_else(|| WinglideError::PlatformError("D3D11 device null".into()))?;
            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                    .map_err(|e| WinglideError::PlatformError(format!("D2D1CreateFactory: {e}")))?;
            let dxgi_dev: IDXGIDevice = d3d
                .cast()
                .map_err(|e| WinglideError::PlatformError(format!("cast IDXGIDevice: {e}")))?;
            let d2d = d2d_factory
                .CreateDevice(&dxgi_dev)
                .map_err(|e| WinglideError::PlatformError(format!("D2D CreateDevice: {e}")))?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| WinglideError::PlatformError(format!("DWriteCreateFactory: {e}")))?;

            let family = super::resolve_dwrite_family(&dwrite, "Segoe UI Variable Text");
            let locale = HSTRING::from("en-US");
            let text_primary_fmt = dwrite
                .CreateTextFormat(
                    &family,
                    None,
                    DWRITE_FONT_WEIGHT_MEDIUM,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    14.5,
                    &locale,
                )
                .map_err(|e| WinglideError::PlatformError(format!("CreateTextFormat: {e}")))?;
            let _ = text_primary_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let _ = text_primary_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = text_primary_fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);

            let text_badge_fmt = dwrite
                .CreateTextFormat(
                    &family,
                    None,
                    DWRITE_FONT_WEIGHT_MEDIUM,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    11.5,
                    &locale,
                )
                .map_err(|e| WinglideError::PlatformError(format!("CreateTextFormat badge: {e}")))?;
            let _ = text_badge_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = text_badge_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = text_badge_fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);

            let compositor = Compositor::new()
                .map_err(|e| WinglideError::PlatformError(format!("Compositor::new: {e}")))?;
            let interop: ICompositorInterop = compositor
                .cast()
                .map_err(|e| WinglideError::PlatformError(format!("ICompositorInterop: {e}")))?;
            let graphics = interop
                .CreateGraphicsDevice(&d2d)
                .map_err(|e| WinglideError::PlatformError(format!("CreateGraphicsDevice: {e}")))?;

            Ok(Self {
                graphics,
                compositor,
                text_badge_fmt,
                text_primary_fmt,
                _d2d: d2d,
                d2d_factory,
                _d3d: d3d,
                _dq: dq,
            })
        }
    }

    struct GlassVisualTree {
        _target: DesktopWindowTarget,
        island: ContainerVisual,
        geo: CompositionRoundedRectangleGeometry,
        backdrop: SpriteVisual,
        host_backdrop_supported: bool,
        host_backdrop_active: bool,
        content: SpriteVisual,
        surface: CompositionDrawingSurface,
    }

    impl GlassVisualTree {
        unsafe fn new(
            dev: &CompDevice, hwnd: HWND, pal: GlassPalette,
            surf_w: u32, surf_h: u32, center_x_in_window: f32,
            host_backdrop_supported: bool,
        ) -> WinglideResult<Self> {
            let c = &dev.compositor;
            let desktop_interop: ICompositorDesktopInterop = c
                .cast()
                .map_err(|e| WinglideError::PlatformError(format!("ICompositorDesktopInterop: {e}")))?;
            let target = desktop_interop
                .CreateDesktopWindowTarget(hwnd, true)
                .map_err(|e| WinglideError::PlatformError(format!("CreateDesktopWindowTarget: {e}")))?;

            let root = c.CreateContainerVisual().map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let _ = root.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 });
            let _ = target.SetRoot(&root);

            let island = c.CreateContainerVisual().map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            island.SetAnchorPoint(Vector2 { X: 0.5, Y: 0.0 })
                .map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            island.SetOffset(Vector3 { X: center_x_in_window, Y: 0.0, Z: 0.0 })
                .map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let geo = c
                .CreateRoundedRectangleGeometry()
                .map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let clip = c
                .CreateGeometricClipWithGeometry(&geo)
                .map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let _ = island.SetClip(&clip);
            let _ = root.Children().and_then(|k| k.InsertAtTop(&island));

            let full = Vector2 { X: 1.0, Y: 1.0 };
            let backdrop = c.CreateSpriteVisual().map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let _ = backdrop.SetRelativeSizeAdjustment(full);
            let content = c.CreateSpriteVisual().map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let _ = content.SetSize(Vector2 {
                X: surf_w as f32,
                Y: surf_h as f32,
            });

            island.Children().and_then(|kids| {
                kids.InsertAtTop(&backdrop)?;
                kids.InsertAtTop(&content)
            }).map_err(|e| WinglideError::PlatformError(format!("Attach capsule visuals: {e}")))?;

            let surface = dev
                .graphics
                .CreateDrawingSurface(
                    Size {
                        Width: surf_w.max(1) as f32,
                        Height: surf_h.max(1) as f32,
                    },
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    DirectXAlphaMode::Premultiplied,
                )
                .map_err(|e| WinglideError::PlatformError(format!("CreateDrawingSurface: {e}")))?;
            let sbrush = c
                .CreateSurfaceBrushWithSurface(&surface)
                .map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let _ = sbrush.SetStretch(CompositionStretch::None);
            let _ = sbrush.SetHorizontalAlignmentRatio(0.0);
            let _ = sbrush.SetVerticalAlignmentRatio(0.0);
            let _ = content.SetBrush(&sbrush);

            let mut tree = Self {
                _target: target,
                island,
                geo,
                backdrop,
                host_backdrop_supported,
                host_backdrop_active: false,
                content,
                surface,
            };
            tree.apply_palette(dev, pal)
                .map_err(|e| WinglideError::PlatformError(format!("Apply capsule backdrop: {e}")))?;
            Ok(tree)
        }

        unsafe fn apply_palette(&mut self, dev: &CompDevice, pal: GlassPalette) -> windows::core::Result<()> {
            let c = &dev.compositor;
            if self.host_backdrop_supported && system_transparency_enabled() {
                let native = c.CreateHostBackdropBrush()
                    .and_then(|b| b.cast::<CompositionBrush>())
                    .and_then(|b| self.backdrop.SetBrush(&b));
                if native.is_ok() {
                    self.host_backdrop_active = true;
                    return Ok(());
                }
            }
            let fallback = c.CreateColorBrushWithColor(ui_color(pal.solid_fallback))?;
            self.backdrop.SetBrush(&fallback.cast::<CompositionBrush>()?)?;
            self.host_backdrop_active = false;
            Ok(())
        }

        unsafe fn update_geometry(&self, cw: f32, ch: f32, radius: f32) -> windows::core::Result<()> {
            if ![cw, ch, radius].into_iter().all(|v| v.is_finite() && v > 0.0) {
                return Err(windows::Win32::Foundation::E_INVALIDARG.into());
            }
            let size = Vector2 { X: cw, Y: ch };
            self.island.SetSize(size)?;
            self.geo.SetSize(size)?;
            self.geo.SetCornerRadius(Vector2 { X: radius, Y: radius })?;
            self.content.SetSize(size)
        }

        unsafe fn paint(
            &self,
            dev: &CompDevice,
            pal: GlassPalette,
            dpi_scale: f32,
            cw_dip: f32,
            ch_dip: f32,
            state: &CapsuleVisualState,
            t: f32,
        ) -> bool {
            if ![cw_dip, ch_dip, dpi_scale].into_iter().all(|v| v.is_finite() && v > 0.0) || !t.is_finite() {
                return false;
            }
            let Ok(interop) = self.surface.cast::<ICompositionDrawingSurfaceInterop>() else {
                return false;
            };
            let mut offset = POINT::default();
            let Ok(ctx) = interop.BeginDraw::<ID2D1DeviceContext>(None, &mut offset) else {
                return false;
            };
            ctx.SetTransform(&Matrix3x2 {
                M11: dpi_scale,
                M12: 0.0,
                M21: 0.0,
                M22: dpi_scale,
                M31: offset.x as f32,
                M32: offset.y as f32,
            });
            ctx.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            ctx.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));

            // Top-lit overhead lens depth sheen + crisp 1px specular glass border
            let r = ch_dip * 0.5;
            let body_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 0.5,
                    top: 0.5,
                    right: (cw_dip - 0.5).max(1.0),
                    bottom: (ch_dip - 0.5).max(1.0),
                },
                radiusX: r,
                radiusY: r,
            };

            let listening = matches!(state, CapsuleVisualState::Listening { .. });
            let active = listening || matches!(state, CapsuleVisualState::Gliding { .. });
            let (is_dot, loudness, label, badge) = match state {
                CapsuleVisualState::IdleDot => (true, 0.05, String::new(), None),
                CapsuleVisualState::Listening {
                    loudness,
                    hands_free,
                    status,
                    dead_mic_warn,
                } => {
                    let msg = if *dead_mic_warn {
                        "Mic muted or quiet?".to_string()
                    } else if status.is_empty() {
                        if *hands_free { "Listening (Tap to send)" } else { "Listening…" }.to_string()
                    } else {
                        status.clone()
                    };
                    (false, *loudness, msg, Some(if *hands_free { "Esc" } else { "Hold" }))
                }
                CapsuleVisualState::Gliding { label, pulse } => {
                    let pulse = if pulse.is_finite() { pulse.clamp(0.15, 0.45) } else { 0.15 };
                    (false, pulse, label.clone(), Some("Esc×2"))
                }
                CapsuleVisualState::Notice { label } => {
                    (false, 0.12, label.clone(), None)
                }
            };

            let loudness = if loudness.is_finite() { loudness.clamp(0.0, 1.0) } else { 0.0 };
            let (ox, oy, orb_r) = pearl_layout(cw_dip, ch_dip);
            let paint_glass_and_pearl = || -> windows::core::Result<()> {
                let rt = ctx.cast::<ID2D1RenderTarget>()?;
                let stop = |(position, color)| D2D1_GRADIENT_STOP { position, color: d2d_color(color) };
                let vertical = |top, bottom| {
                    let stops = rt.CreateGradientStopCollection(
                        &[stop((0.0, top)), stop((1.0, bottom))], D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP,
                    )?;
                    ctx.CreateLinearGradientBrush(&D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                        startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 },
                        endPoint: D2D_POINT_2F { x: 0.0, y: ch_dip },
                    }, None, &stops)
                };
                if self.host_backdrop_active {
                    ctx.FillRoundedRectangle(&body_rr, &vertical(pal.glass_top, pal.glass_bottom)?);
                }
                let sheen = if pal.is_light { 0.16 } else { 0.06 };
                let white = Rgba8(255, 255, 255, (255.0 * sheen) as u8);
                ctx.FillRoundedRectangle(&body_rr, &vertical(white, transparent(white))?);
                let hairline = ctx.CreateSolidColorBrush(&d2d_color(pal.rim_hairline), None)?;
                ctx.DrawRoundedRectangle(&body_rr, &hairline, 1.0, None);
                let inner = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: 1.5, top: 1.5, right: cw_dip - 1.5, bottom: ch_dip - 1.5 },
                    radiusX: r - 1.0, radiusY: r - 1.0,
                };
                let rim = vertical(pal.rim_specular, transparent(pal.rim_specular))?;
                ctx.DrawRoundedRectangle(&inner, &rim, 1.15, None);
                if active {
                    let film_stops = pearl_rim_stops(pal).map(stop);
                    let sc = rt.CreateGradientStopCollection(&film_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
                    let start = D2D_POINT_2F { x: r, y: 1.0 };
                    let end = D2D_POINT_2F { x: cw_dip - r, y: 1.0 };
                    let film = ctx.CreateLinearGradientBrush(
                        &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: start, endPoint: end },
                        None, &sc,
                    )?;
                    ctx.DrawLine(start, end, &film, 0.85, None);
                }

                let pts = liquid_orb_contour(ox, oy, orb_r, loudness, t, 44);
                let path = build_d2d_closed_path(&dev.d2d_factory, &pts)?;
                let fill_radial = |dx: f32, dy: f32, origin_x: f32, origin_y: f32,
                                   scale: f32, stops: [(f32, Rgba8); 3]| -> windows::core::Result<()> {
                    let collection = rt.CreateGradientStopCollection(
                        &stops.map(stop), D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP,
                    )?;
                    let brush = ctx.CreateRadialGradientBrush(
                        &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                            center: D2D_POINT_2F { x: ox + orb_r * dx, y: oy + orb_r * dy },
                            gradientOriginOffset: D2D_POINT_2F { x: orb_r * origin_x, y: orb_r * origin_y },
                            radiusX: orb_r * scale,
                            radiusY: orb_r * scale,
                        },
                        None, &collection,
                    )?;
                    ctx.FillGeometry(&path, &brush, None);
                    Ok(())
                };
                fill_radial(
                    0.0, 0.0, -0.12, -0.16, 1.16,
                    [(0.0, pal.orb_core), (0.56, pal.orb_mid), (1.0, pal.orb_outer)],
                )?;
                let glow = |dx: f32, dy: f32, scale: f32, c: Rgba8| {
                    fill_radial(dx, dy, 0.0, 0.0, scale, [
                        (0.0, c),
                        (0.55, Rgba8(c.0, c.1, c.2, c.3 / 2)),
                        (1.0, transparent(c)),
                    ])
                };
                for lobe in pearl_lobes(pal, t) {
                    glow(lobe.x, lobe.y, lobe.radius, lobe.color)?;
                }
                glow(-0.08, -0.12, 0.62, Rgba8(255, 254, 250, 136))?;
                glow(0.45, 0.49, 0.43, Rgba8(255, 224, 211, 108))?;
                let rim = ctx.CreateSolidColorBrush(&d2d_color(Rgba8(255, 255, 255, 174)), None)?;
                ctx.DrawGeometry(&path, &rim, 0.8, None);
                let crescent = build_d2d_closed_path(&dev.d2d_factory, &pearl_crescent(ox, oy, orb_r))?;
                let spec = ctx.CreateSolidColorBrush(&d2d_color(Rgba8(255, 255, 255, 226)), None)?;
                ctx.FillGeometry(&crescent, &spec, None);
                Ok(())
            };
            if let Err(error) = paint_glass_and_pearl() {
                let _ = interop.EndDraw();
                eprintln!("Direct2D pearl rendering failed: {error}");
                return false;
            }

            let wave_width = if listening { 42.0 } else { 0.0 };
            let badge_width = if badge.is_some() { 52.0 } else { 12.0 };
            let content_left = ox + orb_r + 12.0;
            let text_left = content_left + wave_width;
            let text_right = cw_dip - badge_width - 14.0;
            if !is_dot && text_right >= text_left + 20.0 {
                if listening {
                    let wave_colors = pearl_wave_colors(pal);
                    let bars = waveform_bar_heights(loudness, t);
                    if let (Ok(wbrush), Ok(style)) = (
                        ctx.CreateSolidColorBrush(&d2d_color(wave_colors[0]), None),
                        dev.d2d_factory.CreateStrokeStyle(
                            &D2D1_STROKE_STYLE_PROPERTIES1 {
                                startCap: D2D1_CAP_STYLE_ROUND,
                                endCap: D2D1_CAP_STYLE_ROUND,
                                lineJoin: D2D1_LINE_JOIN_ROUND,
                                ..Default::default()
                            },
                            None,
                        ),
                    ) {
                        let max_h = ch_dip * 0.42;
                        for (i, &bh_n) in bars.iter().enumerate() {
                            wbrush.SetColor(&d2d_color(wave_colors[i]));
                            let bh = (max_h * bh_n).max(3.5);
                            let bx = content_left + (i as f32) * 6.5;
                            ctx.DrawLine(
                                D2D_POINT_2F { x: bx, y: oy - bh * 0.5 },
                                D2D_POINT_2F { x: bx, y: oy + bh * 0.5 },
                                &wbrush,
                                2.8,
                                &style,
                            );
                        }
                    }
                }

                if let Ok(tbrush) = ctx.CreateSolidColorBrush(&d2d_color(pal.text_primary), None) {
                    let wide = to_wide(&label);
                    let slice = &wide[..wide.len().saturating_sub(1)];
                    ctx.DrawText(
                        slice,
                        &dev.text_primary_fmt,
                        &D2D_RECT_F {
                            left: text_left,
                            top: 2.0,
                            right: text_right,
                            bottom: ch_dip - 2.0,
                        },
                        &tbrush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }

                if let Some(btxt) = badge {
                    let bx = cw_dip - badge_width - 10.0;
                    let by = (ch_dip - 22.0) * 0.5;
                    if let Ok(bb) = ctx.CreateSolidColorBrush(&d2d_color(pal.badge_bg), None) {
                        ctx.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: bx,
                                    top: by,
                                    right: bx + badge_width,
                                    bottom: by + 22.0,
                                },
                                radiusX: 11.0,
                                radiusY: 11.0,
                            },
                            &bb,
                        );
                    }
                    if let Ok(bt) = ctx.CreateSolidColorBrush(&d2d_color(pal.badge_text), None) {
                        let wide = to_wide(btxt);
                        let slice = &wide[..wide.len().saturating_sub(1)];
                        ctx.DrawText(
                            slice,
                            &dev.text_badge_fmt,
                            &D2D_RECT_F {
                                left: bx,
                                top: by,
                                right: bx + badge_width,
                                bottom: by + 22.0,
                            },
                            &bt,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                }
            }

            interop.EndDraw().is_ok()
        }
    }

    unsafe fn build_d2d_closed_path(
        factory: &ID2D1Factory1,
        pts: &[(f32, f32)],
    ) -> windows::core::Result<ID2D1PathGeometry> {
        let geo = factory.CreatePathGeometry()?;
        let sink = geo.Open()?;
        sink.BeginFigure(D2D_POINT_2F { x: pts[0].0, y: pts[0].1 }, D2D1_FIGURE_BEGIN_FILLED);
        for &(x, y) in &pts[1..] {
            sink.AddLine(D2D_POINT_2F { x, y });
        }
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
        Ok(geo.into())
    }

    unsafe extern "system" fn capsule_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_SETTINGCHANGE | WM_DWMCOMPOSITIONCHANGED => {
                // Nonqueued (sent) broadcast messages bypass GetMessageW's MSG queue; repost a
                // queued WM_APP message so the main orb loop refreshes palette & repaints cleanly.
                let _ = PostMessageW(hwnd, WM_APP_THEME_REFRESH, WPARAM(0), LPARAM(0));
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// Runs the floating Luminous White Liquid Frosted Glass Voice/Steer Orb loop (`winglide orb`).
    /// Zero `WH_KEYBOARD_LL` hooks; sleeps on `GetMessageW` at `0.000%` CPU when idle.
    pub fn run_live_orb_loop(
        mods: u32,
        vk: u32,
        pretty: &str,
        theme_pref: GlassThemePreference,
        stt_cfg: Option<SttConfig>,
    ) -> WinglideResult<serde_json::Value> {
        let _dpi = ThreadPmv2DpiGuard::enter();
        unsafe {
            let com_owned = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
            struct ComStaGuard(bool);
            impl Drop for ComStaGuard {
                fn drop(&mut self) {
                    if self.0 {
                        unsafe { CoUninitialize() };
                    }
                }
            }
            let _com = ComStaGuard(com_owned);

            let hinst = GetModuleHandleW(None)
                .map_err(|e| WinglideError::PlatformError(format!("GetModuleHandleW: {e}")))?;
            let cls = to_wide("WinGlideGlassOrbWindow");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(capsule_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let fg = GetForegroundWindow();
            let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let (wx, wy, ww) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                (
                    mi.rcWork.left,
                    mi.rcWork.top,
                    mi.rcWork.right - mi.rcWork.left,
                )
            } else {
                (0, 0, 1920)
            };

            let max_w_dip = 360.0f32;
            let max_h_dip = 60.0f32;
            let win_title = to_wide("WinGlide Glass Orb");
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_NOREDIRECTIONBITMAP
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                PCWSTR(cls.as_ptr()),
                PCWSTR(win_title.as_ptr()),
                WS_POPUP,
                wx + (ww - 360) / 2,
                wy + 12,
                360,
                60,
                None,
                None,
                HINSTANCE::from(hinst),
                None,
            )
            .map_err(|e| WinglideError::PlatformError(format!("CreateWindowExW: {e}")))?;

            // Guarantee HWND cleanup on every early error return (`CompDevice`, `GlassVisualTree`, `RegisterHotKey`).
            struct HwndGuard(HWND);
            impl Drop for HwndGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
            let _hwnd_guard = HwndGuard(hwnd);

            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let on = BOOL(1);
            let host_backdrop_supported = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                (&on as *const BOOL).cast(),
                std::mem::size_of::<BOOL>() as u32,
            ).is_ok();
            let affinity = if is_demo_visible_in_capture() {
                WDA_NONE
            } else {
                WDA_EXCLUDEFROMCAPTURE
            };
            let _ = SetWindowDisplayAffinity(hwnd.0 as isize, affinity);

            let dpi_px = GetDpiForWindow(hwnd).max(96) as f32;
            let dpi_scale = dpi_px / 96.0;
            let win_w_px = (max_w_dip * dpi_scale).ceil() as i32;
            let win_h_px = (max_h_dip * dpi_scale).ceil() as i32;
            let window_left = wx + (ww - win_w_px).div_euclid(2);
            let window_top = wy + (12.0 * dpi_scale).round() as i32;
            let center_x_in_window = (wx - window_left) as f32 + ww as f32 * 0.5;
            SetWindowPos(
                hwnd, HWND_TOPMOST, window_left, window_top,
                win_w_px, win_h_px, SWP_NOACTIVATE,
            ).map_err(|e| WinglideError::PlatformError(format!("SetWindowPos: {e}")))?;

            let dev = CompDevice::new()?;
            let mut palette = GlassPalette::resolve(theme_pref);
            let mut tree = GlassVisualTree::new(
                &dev,
                hwnd,
                palette,
                win_w_px as u32,
                win_h_px as u32,
                center_x_in_window,
                host_backdrop_supported,
            )?;

            RegisterHotKey(hwnd, HOTKEY_MAIN_ID, HOT_KEY_MODIFIERS(mods), vk).map_err(|e| {
                WinglideError::PlatformError(format!("RegisterHotKey({pretty}): {e}"))
            })?;

            struct HotkeyGuard(HWND);
            impl Drop for HotkeyGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = UnregisterHotKey(self.0, HOTKEY_MAIN_ID);
                        let _ = UnregisterHotKey(self.0, HOTKEY_ESC_ID);
                    }
                }
            }
            let _hk_guard = HotkeyGuard(hwnd);

            let mut state = CapsuleVisualState::IdleDot;
            let (iw, ih, ir) = state.target_geometry();
            let mut sp_w = Spring1D::new(iw);
            let mut sp_h = Spring1D::new(ih);
            let mut sp_r = Spring1D::new(ir);
            tree.update_geometry(iw * dpi_scale, ih * dpi_scale, ir * dpi_scale)
                .map_err(|e| WinglideError::PlatformError(format!("Initial capsule geometry: {e}")))?;
            if !tree.paint(&dev, palette, dpi_scale, iw, ih, &state, 0.0) {
                return Err(WinglideError::PlatformError("Initial capsule paint failed".into()));
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            let mut trigger = DualModeTrigger::new();
            let mut mic: Option<MicCaptureHandle> = None;
            let mut loudness = LoudnessTracker::new();
            let mut watch = SignalWatch::new();
            let mut session_id: u64 = 0;
            let mut steer_paused = false;
            let mut esc_registered = false;
            let mut timer_active = false;
            let mut notice_until: Option<Instant> = None;
            let (stt_tx, stt_rx) = mpsc::channel::<(u64, Result<String, String>)>();
            let mut animation_time = 0.0f32;
            let mut last_tick = Instant::now();

            println!(
                "WinGlide White Liquid Glass Orb active ({pretty} hold to talk / tap to lock · Esc cancels · Ctrl+C to exit)."
            );

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);

                let now_ms = crate::types::now_epoch_ms();
                if msg.message == WM_APP_THEME_REFRESH {
                    let next_palette = GlassPalette::resolve(theme_pref);
                    match tree.apply_palette(&dev, next_palette) {
                        Ok(()) => {
                            palette = next_palette;
                            if !tree.paint(&dev, palette, dpi_scale, sp_w.x, sp_h.x, &state, animation_time) {
                                eprintln!("Capsule theme repaint failed");
                            }
                        }
                        Err(e) => eprintln!("Capsule backdrop refresh failed: {e}"),
                    }
                }

                if msg.message == WM_HOTKEY {
                    let id = msg.wParam.0 as i32;
                    if id == HOTKEY_MAIN_ID {
                        match trigger.on_hotkey_press(now_ms) {
                            TriggerAction::StartListening => {
                                notice_until = None;
                                session_id = session_id.wrapping_add(1);
                                loudness = LoudnessTracker::new();
                                watch = SignalWatch::new();
                                match MicCaptureHandle::start() {
                                    Ok(h) => {
                                        let key_still_down =
                                            (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0;
                                        let hands_free = trigger.mark_capture_ready(
                                            crate::types::now_epoch_ms(),
                                            key_still_down,
                                        );
                                        if send_steer_message_pipe(
                                            STEER_PIPE_NAME,
                                            &SteerMessage::EditingStarted,
                                        )
                                        .is_ok()
                                        {
                                            steer_paused = true;
                                        }
                                        mic = Some(h);
                                        state = CapsuleVisualState::Listening {
                                            loudness: 0.08,
                                            hands_free,
                                            status: String::new(),
                                            dead_mic_warn: false,
                                        };
                                        if !esc_registered {
                                            esc_registered = RegisterHotKey(
                                                hwnd,
                                                HOTKEY_ESC_ID,
                                                HOT_KEY_MODIFIERS(0x4000),
                                                0x1B,
                                            )
                                            .is_ok();
                                        }
                                    }
                                    Err(_) => {
                                        if steer_paused {
                                            let _ = send_steer_message_pipe(
                                                STEER_PIPE_NAME,
                                                &SteerMessage::EditingCancelled,
                                            );
                                            steer_paused = false;
                                        }
                                        state = CapsuleVisualState::Notice {
                                            label: "No microphone found".into(),
                                        };
                                        notice_until =
                                            Some(Instant::now() + Duration::from_millis(1600));
                                        trigger.on_cancel();
                                    }
                                }
                                if !timer_active {
                                    last_tick = Instant::now();
                                    if SetTimer(hwnd, TIMER_ANIM_ID, 16, None) == 0 {
                                        return Err(WinglideError::PlatformError(
                                            "Unable to start capsule animation timer".into(),
                                        ));
                                    }
                                    timer_active = true;
                                }
                            }
                            TriggerAction::CommitAndStop => {
                                if let Some(handle) = mic.take() {
                                    let (pcm, sr) = handle.finish();
                                    let sid = session_id;
                                    let cfg_clone = stt_cfg.clone();
                                    let tx_c = stt_tx.clone();
                                    state = CapsuleVisualState::Gliding {
                                        label: "Transcribing…".into(),
                                        pulse: 0.35,
                                    };
                                    std::thread::spawn(move || {
                                        let res = process_recorded_audio(pcm, sr, cfg_clone.as_ref());
                                        let _ = tx_c.send((sid, res));
                                    });
                                }
                            }
                            _ => {}
                        }
                    } else if id == HOTKEY_ESC_ID {
                        trigger.on_cancel();
                        mic.take();
                        session_id = session_id.wrapping_add(1);
                        let _ = send_steer_message_pipe(
                            STEER_PIPE_NAME,
                            &SteerMessage::EditingCancelled,
                        );
                        steer_paused = false;
                        state = CapsuleVisualState::Notice {
                            label: "Cancelled".into(),
                        };
                        notice_until = Some(Instant::now() + Duration::from_millis(850));
                        if esc_registered {
                            let _ = UnregisterHotKey(hwnd, HOTKEY_ESC_ID);
                            esc_registered = false;
                        }
                    }
                }

                // Drain completed STT worker replies guarded by monotonic `session_id`
                while let Ok((sid, res)) = stt_rx.try_recv() {
                    if sid != session_id {
                        continue;
                    }
                    if esc_registered {
                        let _ = UnregisterHotKey(hwnd, HOTKEY_ESC_ID);
                        esc_registered = false;
                    }
                    match res {
                        Ok(text) if !text.trim().is_empty() => {
                            let preview: String = text.chars().take(24).collect();
                            match send_steer_message_pipe(
                                STEER_PIPE_NAME,
                                &SteerMessage::Committed { text: text.clone() },
                            ) {
                                Ok(()) => {
                                    steer_paused = false;
                                    state = CapsuleVisualState::Notice {
                                        label: format!("Sent: {preview}"),
                                    };
                                }
                                Err(_) => {
                                    steer_paused = false;
                                    println!("[winglide orb transcript] {}", text.trim());
                                    state = CapsuleVisualState::Notice {
                                        label: format!("Heard: {preview}"),
                                    };
                                }
                            }
                        }
                        Ok(_) => {
                            let _ = send_steer_message_pipe(
                                STEER_PIPE_NAME,
                                &SteerMessage::EditingCancelled,
                            );
                            steer_paused = false;
                            state = CapsuleVisualState::Notice {
                                label: "No speech heard".into(),
                            };
                        }
                        Err(err) => {
                            let _ = send_steer_message_pipe(
                                STEER_PIPE_NAME,
                                &SteerMessage::EditingCancelled,
                            );
                            steer_paused = false;
                            state = CapsuleVisualState::Notice {
                                label: err.chars().take(28).collect(),
                            };
                        }
                    }
                    notice_until = Some(Instant::now() + Duration::from_millis(1400));
                }

                if msg.message == WM_TIMER && msg.wParam.0 == TIMER_ANIM_ID {
                    let now = Instant::now();
                    let elapsed = now.duration_since(last_tick).as_secs_f32();
                    last_tick = now;
                    let dt = elapsed.clamp(0.001, 0.1);
                    let spring_dt = dt.min(1.0 / 30.0);

                    // Zero-hook hold-release detection strictly during active Listening frames
                    if matches!(trigger.state(), crate::voice_input::TriggerState::Holding { .. }) {
                        let key_down = (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0;
                        if !key_down {
                            match trigger.on_hotkey_release(now_ms) {
                                TriggerAction::EnterHandsFree => {
                                    if let CapsuleVisualState::Listening { hands_free, .. } = &mut state {
                                        *hands_free = true;
                                    }
                                }
                                TriggerAction::CommitAndStop => {
                                    if let Some(handle) = mic.take() {
                                        let (pcm, sr) = handle.finish();
                                        let sid = session_id;
                                        let cfg_clone = stt_cfg.clone();
                                        let tx_c = stt_tx.clone();
                                        state = CapsuleVisualState::Gliding {
                                            label: "Transcribing…".into(),
                                            pulse: 0.35,
                                        };
                                        std::thread::spawn(move || {
                                            let res = process_recorded_audio(pcm, sr, cfg_clone.as_ref());
                                            let _ = tx_c.send((sid, res));
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }

                    if let (Some(ref handle), CapsuleVisualState::Listening { loudness: l_out, dead_mic_warn, .. }) =
                        (&mic, &mut state)
                    {
                        let l = loudness.update(handle.live_rms(), dt);
                        *l_out = l;
                        *dead_mic_warn = watch.observe(handle.live_peak(), dt);
                    }

                    if let Some(until) = notice_until {
                        if Instant::now() >= until {
                            notice_until = None;
                            state = CapsuleVisualState::IdleDot;
                            if esc_registered {
                                let _ = UnregisterHotKey(hwnd, HOTKEY_ESC_ID);
                                esc_registered = false;
                            }
                        }
                    }

                    let (tw, th, tr) = state.target_geometry();
                    sp_w.set_target(tw);
                    sp_h.set_target(th);
                    sp_r.set_target(tr);
                    let settled = sp_w.step(spring_dt) & sp_h.step(spring_dt) & sp_r.step(spring_dt);
                    animation_time += spring_dt;
                    tree.update_geometry(
                        sp_w.x * dpi_scale,
                        sp_h.x * dpi_scale,
                        sp_r.x * dpi_scale,
                    ).map_err(|e| WinglideError::PlatformError(format!("Animated capsule geometry: {e}")))?;
                    if !tree.paint(&dev, palette, dpi_scale, sp_w.x, sp_h.x, &state, animation_time) {
                        eprintln!("Capsule animation paint failed");
                    }

                    // Sleep cleanly at 0.000% CPU as soon as IdleDot spring finishes!
                    if settled && matches!(state, CapsuleVisualState::IdleDot) && timer_active {
                        let _ = KillTimer(hwnd, TIMER_ANIM_ID);
                        timer_active = false;
                    }
                }
            }
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE);
            Ok(serde_json::json!({ "ok": true, "status": "exited" }))
        }
    }

    fn process_recorded_audio(
        pcm: Vec<f32>,
        sr: u32,
        stt_cfg: Option<&SttConfig>,
    ) -> Result<String, String> {
        let mono16 = resample_to_16k_mono(&pcm, sr);
        let Some(trimmed) = trim_silence_p10(&mono16) else {
            return Ok(String::new());
        };
        let Some(cfg) = stt_cfg else {
            return Err("Set GROQ_API_KEY / OPENAI_API_KEY / WINGLIDE_STT_URL".into());
        };
        let wav = encode_wav_pcm16_mono(&trimmed, TARGET_STT_SAMPLE_RATE);
        transcribe_wav_bytes(cfg, &wav).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_expands_smoothly_and_collapses_critically_without_overshoot() {
        let mut sp = Spring1D::new(50.0);
        sp.set_target(344.0);
        let mut max_seen = 50.0f32;
        let mut settled = false;
        for _ in 0..120 {
            settled = sp.step(1.0 / 60.0);
            max_seen = max_seen.max(sp.x);
            if settled {
                break;
            }
        }
        assert!(settled, "expand spring must settle");
        assert!(max_seen > 344.0 && max_seen < 375.0, "subtle <10% organic bloom: {max_seen}");

        sp.set_target(50.0);
        let mut min_seen = 344.0f32;
        for _ in 0..120 {
            let done = sp.step(1.0 / 60.0);
            min_seen = min_seen.min(sp.x);
            if done {
                break;
            }
        }
        assert!(min_seen >= 49.5, "critically damped collapse must never overshoot: {min_seen}");
    }

    #[test]
    fn liquid_orb_and_waveform_stay_finite_and_bounded() {
        let pts = liquid_orb_contour(100.0, 50.0, 14.0, 0.75, 1.5, 32);
        assert_eq!(pts.len(), 32);
        assert!(pts.iter().all(|(x, y)| x.is_finite() && y.is_finite()));
        let bars = waveform_bar_heights(0.6, 2.0);
        assert!(bars.iter().all(|&b| (0.18..=1.0).contains(&b)));
    }

    #[test]
    fn pearl_light_palette_is_luminous_white_glass() {
        let p = GlassPalette::pearl_light();
        assert!(p.is_light);
        assert!(p.glass_top.0 >= 245 && p.glass_top.1 >= 245 && p.glass_top.2 >= 245);
        assert!(p.text_primary.0 < 30 && p.text_primary.1 < 30);
        assert!(p.glass_top.3 < 150);
        assert!(p.glass_bottom.3 < 160);
        assert!(p.solid_fallback.3 > p.glass_bottom.3);
    }

    #[test]
    fn dark_glass_is_translucent_and_has_a_readable_fallback() {
        let p = GlassPalette::frosted_dark();
        assert!(!p.is_light);
        assert!(p.glass_top.3 < 150);
        assert!(p.glass_bottom.3 < 170);
        assert!(p.solid_fallback.3 > p.glass_bottom.3);
    }

    #[test]
    fn preview_png_is_a_nonblank_1600_by_900_hero() {
        let path = std::env::temp_dir().join(format!("winglide-hero-{}-{}.png", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        render_capsule_preview_sheet_png(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).unwrap().to_rgba8();
        assert_eq!(image.dimensions(), (1600, 900));
        let first = *image.get_pixel(0, 0);
        assert!(image.pixels().any(|pixel| *pixel != first));
        let (mut darkest, mut brightest) = (u16::MAX, 0u16);
        for pixel in image.pixels() {
            let [r, g, b, a] = pixel.0;
            assert_eq!(a, 255);
            let brightness = r as u16 + g as u16 + b as u16;
            darkest = darkest.min(brightness);
            brightest = brightest.max(brightness);
        }
        assert!(brightest - darkest > 300);
    }

    #[test]
    fn preview_blur_softens_a_real_edge_and_preserves_uniform_color() {
        let mut pm = Pixmap::new(64, 32).unwrap();
        pm.fill(Color::WHITE);
        for row in pm.pixels_mut().as_chunks_mut::<64>().0 {
            for pixel in &mut row[..32] {
                *pixel = tiny_skia::PremultipliedColorU8::from_rgba(0, 0, 0, 255).unwrap();
            }
        }
        let original = pm.data().to_vec();
        let blurred = blur_region_rgba(&pm, 8, 4, 48, 24, 12).unwrap();
        assert_eq!(pm.data(), original.as_slice());
        let channel = |x: usize| blurred.data()[(12 * 48 + x) * 4];
        assert_eq!(channel(0), 0);
        assert_eq!(channel(47), 255);
        assert!(channel(23) > 0 && channel(24) < 255 && channel(23) <= channel(24));
        assert!(blurred.pixels().iter().all(|p| p.alpha() == 255));
        assert_eq!(blur_region_rgba(&pm, 0, 0, 64, 32, 0).unwrap().data(), original);
        let corner = blur_region_rgba(&pm, 0, 0, 8, 8, 12).unwrap();
        assert!(corner.pixels().iter().all(|p| *p == pm.pixels()[0]));
        assert!(blur_region_rgba(&pm, 32, 0, 1, 1, 12).unwrap().data()[0] < 255);
        for (x, y, w, h) in [(0, 0, 0, 1), (0, 0, 1, 0), (63, 31, 2, 2), (u32::MAX, 0, 1, 1)] {
            assert!(blur_region_rgba(&pm, x, y, w, h, 1).is_err());
        }
    }
}
