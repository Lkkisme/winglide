//! Luminous White Liquid Frosted Glass Orb & Morphing Capsule (`Windows.UI.Composition` +
//! Direct2D + DirectWrite + Spring Physics + Zero-Hook Recording Toggle).
//!
//! Aesthetic & engineering invariants:
//! - Default = Luminous Pearl White Liquid Frosted Glass (auto-adapting to Windows Light/Dark
//!   theme via `HKCU\...\Themes\Personalize\AppsUseLightTheme`).
//! - Uses official `DWMWA_USE_HOSTBACKDROPBRUSH` + `Windows.UI.Composition` `HostBackdropBrush`
//!   for native backdrop sampling when supported; otherwise uses the palette fallback.
//! - Prefers integrated low-power GPU (`DXGI_GPU_PREFERENCE_MINIMUM_POWER`, WARP fallback) so
//!   laptop discrete GPUs stay asleep; sleeps on `GetMessageW` at `0.000%` CPU when idle.
//! - Recording uses RegisterHotKey, active-only chord checks and Esc during capture/transcription.
//!   Live automation separately requires emergency-stop and human-yield hooks.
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

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum OrbBrainPreference {
    #[default]
    Auto,
    FastLoop,
    CodexCli,
    ClaudeCli,
    SteerOnly,
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct OrbPrefs {
    mic_device_id: Option<String>,
    theme: Option<String>,
    #[serde(default)]
    brain: OrbBrainPreference,
}

#[cfg(any(windows, test))]
impl OrbPrefs {
    fn normalized(mut self) -> Self {
        self.mic_device_id = self.mic_device_id.filter(|id| crate::voice_input::valid_capture_device_id(id));
        self
    }
}

#[cfg(any(windows, test))]
fn initial_theme_preference(cli: GlassThemePreference, prefs: &OrbPrefs) -> GlassThemePreference {
    if cli != GlassThemePreference::Auto {
        return cli;
    }
    prefs.theme.as_deref()
        .and_then(|raw| GlassThemePreference::from_arg(raw).ok())
        .unwrap_or(GlassThemePreference::Auto)
}

#[cfg(windows)]
fn orb_prefs_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    if base.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(base).join("WinGlide").join("orb_prefs.json"))
}

#[cfg(windows)]
fn load_orb_prefs() -> OrbPrefs {
    let Some(path) = orb_prefs_path() else { return OrbPrefs::default() };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return OrbPrefs::default(),
        Err(e) => {
            eprintln!("Unable to read orb preferences: {e}");
            return OrbPrefs::default();
        }
    };
    match serde_json::from_slice::<OrbPrefs>(&bytes) {
        Ok(prefs) => prefs.normalized(),
        Err(e) => {
            eprintln!("Invalid orb preferences: {e}");
            OrbPrefs::default()
        }
    }
}

#[cfg(windows)]
fn save_orb_prefs(prefs: &OrbPrefs) {
    let Some(path) = orb_prefs_path() else {
        eprintln!("Cannot save orb preferences: LOCALAPPDATA is unavailable");
        return;
    };
    let Some(parent) = path.parent() else {
        eprintln!("Cannot resolve orb preferences directory");
        return;
    };
    let bytes = match serde_json::to_vec_pretty(prefs) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("Cannot serialize orb preferences: {e}");
            return;
        }
    };
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(parent)?;
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, &path)
    })();
    if let Err(e) = result {
        eprintln!("Cannot save orb preferences: {e}");
        if let Err(cleanup) = std::fs::remove_file(&temp) {
            if cleanup.kind() != std::io::ErrorKind::NotFound {
                eprintln!("Cannot clean up orb preference temporary file: {cleanup}");
            }
        }
    }
}

#[cfg(any(windows, test))]
fn truncate_menu_label(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut shortened: String = text.chars().take(max_chars - 1).collect();
    shortened.push('…');
    shortened
}

#[cfg(any(windows, test))]
fn escape_menu_label(text: &str) -> String {
    text.replace('&', "&&")
}

#[cfg(any(windows, test))]
fn device_menu_label(name: &str) -> String {
    let clean = name.replace(['\0', '\t', '\r', '\n'], " ");
    escape_menu_label(&truncate_menu_label(clean.trim(), 36))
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
    /// Animation endpoint (`44 × 20`), hidden once settled.
    IdleDot,
    /// Listening pill (`258 × 42`) with audio-reactive pearl and waveform.
    Listening {
        loudness: f32,
        dead_mic_warn: bool,
    },
    /// Transcription or standalone execution.
    Gliding {
        label: String,
        pulse: f32,
        cancellable: bool,
    },
    /// Brief subtle confirmation pill (`268 × 38`, e.g. `Human priority` or `Sent`).
    Notice { label: String },
}

impl CapsuleVisualState {
    /// Target `(width_dip, height_dip, radius_dip)` for each state.
    pub fn target_geometry(&self) -> (f32, f32, f32) {
        match self {
            Self::IdleDot => (44.0, 20.0, 10.0),
            Self::Listening { .. } => (258.0, 42.0, 21.0),
            Self::Gliding { .. } | Self::Notice { .. } => (300.0, 38.0, 19.0),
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
    let l = if loudness.is_finite() { loudness.clamp(0.0, 1.0) } else { 0.0 };
    let t = if t.is_finite() { t } else { 0.0 };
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
    let l = if loudness.is_finite() { loudness.clamp(0.0, 1.0) } else { 0.0 };
    let t = if t.is_finite() { t } else { 0.0 };
    let weights = [0.58f32, 0.86, 1.0, 0.82, 0.54];
    let phases = [0.0f32, 1.15, 2.3, 3.45, 4.6];
    let mut out = [0.2f32; 5];
    for i in 0..5 {
        let osc = 0.5 + 0.5 * (t * (6.2 + i as f32 * 0.85) + phases[i]).sin();
        let active = 0.20 + 0.80 * l * weights[i] * (0.45 + 0.55 * osc);
        out[i] = if active.is_finite() { active.clamp(0.18, 1.0) } else { 0.20 };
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

fn pearl_lobes(pal: GlassPalette, t: f32, active: bool) -> [PearlLobe; 4] {
    let phase = t * if active { 1.15 } else { 0.24 };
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

fn pearl_rim_stops(pal: GlassPalette, t: f32) -> [(f32, Rgba8); 6] {
    let alpha = if pal.is_light { 72 } else { 52 };
    let sky = Rgba8(144, 213, 231, alpha);
    let champagne = Rgba8(242, 213, 174, alpha);
    let shift = 0.085 * (t * 0.95).sin();
    [
        (0.0, transparent(sky)),
        (0.16 + shift, sky),
        (0.39 + shift, Rgba8(179, 182, 238, alpha)),
        (0.64 + shift, Rgba8(235, 177, 207, alpha)),
        (0.85 + shift, champagne),
        (1.0, transparent(champagne)),
    ]
}

fn pearl_layout(width: f32, height: f32) -> (f32, f32, f32) {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return (0.0, 0.0, 0.0);
    }
    let progress = ((width - 44.0) / (188.0 - 44.0)).clamp(0.0, 1.0);
    let blend = progress * progress * (3.0 - 2.0 * progress);
    let center = width * 0.5;
    let left = height * 0.52;
    let expanded_radius = height * (12.2 / 42.0);
    let radius = 5.5 + (expanded_radius - 5.5) * blend;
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

/// Launch the floating voice and steering capsule (`winglide orb`).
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
            "stt_provider": stt.as_ref().map_or("windows_sapi", |s| s.provider.as_str()),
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
        let film = linear((r, 1.0), (fw - r, 1.0), &pearl_rim_stops(pal, 0.0))?;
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
    for l in pearl_lobes(pal, time, true) {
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
    label(&mut pm, "WinGlide · Windows MCP", [90, 468, 447, 46], 17.0, SemiBold, ink, true)?;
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
    label(&mut pm, "Quarterly Report", [1032, 335, 300, 40], 19.0, SemiBold, ink, false)?;
    for (i, (title, subtitle)) in [
        ("Q4 Revenue Summary", "Finance · Updated today"),
        ("Regional Breakdown", "Deck · Ready to export"),
        ("Executive Appendix", "PDF · Final layout"),
    ].into_iter().enumerate() {
        let y = 392 + i as i32 * 60;
        panel(&mut pm, [1040.0, y as f32, 434.0, 52.0], 10.0, Rgba8(244, 247, 252, 255))?;
        panel(&mut pm, [1055.0, y as f32 + 14.0, 19.0, 24.0], 3.0, blue)?;
        for dy in [21, 26, 31] {
            panel(&mut pm, [1059.0, (y + dy) as f32, 11.0, 1.5], 0.7, Rgba8(255, 255, 255, 255))?;
        }
        label(&mut pm, title, [1088, y + 3, 365, 24], 16.0, SemiBold, ink, false)?;
        label(&mut pm, subtitle, [1088, y + 26, 365, 20], 13.0, Regular, slate, false)?;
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
            label(pm, "Listening", [x as i32 + 119, y as i32, 178, h as i32], 20.0, SemiBold, pal.text_primary, true)?;
            panel(pm, [x + w - 72.0, y + dy - 14.0, 52.0, 28.0], 14.0, pal.badge_bg)?;
            label(pm, "Alt+Q", [(x + w) as i32 - 72, y as i32, 52, h as i32], 14.0, Medium, pal.badge_text, true)?;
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
    use crate::voice_input::{capture_device_name_for, list_capture_devices, SttProvider};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    use std::sync::{mpsc, OnceLock};
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    use crate::byok_client::{ByokEndpointConfig, ByokProvider, local_only_enabled};
    use crate::input::InputArbiter;
    use crate::mcp_server::{ServerConfig, WinglideServer};
    use crate::types::TrustMode;
    use crate::voice_input::{transcribe_wav_windows_sapi, TriggerState};
    use windows::Graphics::SizeInt32;
    use std::time::{Duration, Instant};
    use windows::core::{w, Interface, HSTRING, PCWSTR};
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
        D2D1_PRIMITIVE_BLEND_COPY, D2D1_PRIMITIVE_BLEND_SOURCE_OVER,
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
        IDWriteTextLayout, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE,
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
        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
        GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
        VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    use windows::Win32::UI::Shell::{
        ShellExecuteW, Shell_NotifyIconW, NOTIFYICONDATAW, NIF_ICON, NIF_MESSAGE, NIF_TIP,
        NIM_ADD, NIM_DELETE, NIM_MODIFY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CheckMenuRadioItem, MF_BYCOMMAND,
        AppendMenuW, CopyIcon, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
        GetSystemMetrics, LoadIconW, LoadImageW, RegisterWindowMessageW, SetForegroundWindow,
        TrackPopupMenu, HICON, HMENU, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR,
        SetMenuDefaultItem, MENU_ITEM_FLAGS, MF_CHECKED, MF_POPUP, SW_SHOWNORMAL,
        TPM_LEFTALIGN, TPM_BOTTOMALIGN,
        MF_GRAYED, MF_SEPARATOR, MF_STRING, SM_CXSMICON, SM_CYSMICON, SW_HIDE,
        TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_LBUTTONUP,
        WM_NULL, WM_RBUTTONUP,
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
        GetMessageW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
        SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, TranslateMessage,
        HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, MSG, SWP_NOACTIVATE, SW_SHOWNOACTIVATE,
        WM_APP, WM_CLOSE, WM_DESTROY, WM_DWMCOMPOSITIONCHANGED, WM_HOTKEY, WM_MOUSEACTIVATE,
        WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const HOTKEY_MAIN_ID: i32 = 41;
    const HOTKEY_ESC_ID: i32 = 42;
    const TIMER_ANIM_ID: usize = 7;
    const SHADOW_PAD_DIP: f32 = 16.0;
    const WM_APP_THEME_REFRESH: u32 = WM_APP + 1;
    const WM_APP_TRAY_ICON: u32 = WM_APP + 2;
    const WM_APP_TRAY_TOGGLE: u32 = WM_APP + 3;
    const WM_APP_TRAY_MENU: u32 = WM_APP + 4;
    const WM_APP_TASKBAR_CREATED: u32 = WM_APP + 5;
    const TRAY_ICON_ID: u32 = 1;
    const MENU_TOGGLE: usize = 1;
    const MENU_QUIT: usize = 4;
    const MENU_MIC_DEFAULT: usize = 10;
    const MENU_SOUND_SETTINGS: usize = 11;
    const MENU_THEME_AUTO: usize = 20;
    const MENU_THEME_LIGHT: usize = 21;
    const MENU_THEME_DARK: usize = 22;
    const MENU_STT_STATUS: usize = 30;
    const WM_APP_MENU_READY: u32 = WM_APP + 6;
    const MENU_BRAIN_AUTO: usize = 40;
    const MENU_BRAIN_FAST_LOOP: usize = 41;
    const MENU_BRAIN_CODEX: usize = 42;
    const MENU_BRAIN_CLAUDE: usize = 43;
    const MENU_BRAIN_STEER_ONLY: usize = 44;
    const MENU_RUN_DEMO: usize = 31;
    const MENU_MIC_BASE: usize = 100;
    const MAX_MENU_MICS: usize = 24;
    static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();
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
        dwrite: IDWriteFactory,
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
                dwrite,
                text_badge_fmt,
                text_primary_fmt,
                _d2d: d2d,
                d2d_factory,
                _d3d: d3d,
                _dq: dq,
            })
        }
    }

    unsafe fn measure_text(
        dev: &CompDevice, text: &str, format: &IDWriteTextFormat, width: f32, height: f32,
    ) -> windows::core::Result<(IDWriteTextLayout, f32)> {
        let utf16: Vec<_> = text.encode_utf16().collect();
        let layout = dev.dwrite.CreateTextLayout(&utf16, format, width, height)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut metrics)?;
        Ok((layout, metrics.width))
    }

    struct GlassVisualTree {
        hotkey_label: String,
        hotkey_width: f32,
        label_layout: Option<(String, f32, IDWriteTextLayout)>,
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
            (surf_w, surf_h): (u32, u32),
            center_x_in_window: f32,
            pretty: &str,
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
            let _ = root.Children().and_then(|k| k.InsertAtTop(&island));

            let backdrop = c.CreateSpriteVisual().map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            backdrop.SetClip(&clip)
                .map_err(|e| WinglideError::PlatformError(format!("Clip capsule backdrop: {e}")))?;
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

            let (_, width) = measure_text(dev, pretty, &dev.text_badge_fmt, 258.0, 22.0)
                .map_err(|e| WinglideError::PlatformError(format!("Measure hotkey: {e}")))?;
            let hotkey_width = if width.is_finite() { (width + 10.0).max(46.0) } else { 46.0 };
            let mut tree = Self {
                hotkey_label: pretty.to_owned(),
                hotkey_width,
                label_layout: None,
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

        unsafe fn update_geometry(
            &self, cw: f32, ch: f32, radius: f32, dpi_scale: f32,
        ) -> windows::core::Result<()> {
            if ![cw, ch, radius, dpi_scale].into_iter().all(|v| v.is_finite() && v > 0.0) {
                return Err(windows::Win32::Foundation::E_INVALIDARG.into());
            }
            let pad = SHADOW_PAD_DIP * dpi_scale;
            let body = Vector2 { X: cw * dpi_scale, Y: ch * dpi_scale };
            let padded = Vector2 { X: body.X + 2.0 * pad, Y: body.Y + 2.0 * pad };
            self.island.SetSize(padded)?;
            self.content.SetSize(padded)?;
            self.backdrop.SetOffset(Vector3 { X: pad, Y: pad, Z: 0.0 })?;
            self.backdrop.SetSize(body)?;
            self.geo.SetSize(body)?;
            self.geo.SetCornerRadius(Vector2 { X: radius * dpi_scale, Y: radius * dpi_scale })?;
            Ok(())
        }

        unsafe fn paint(
            &mut self,
            dev: &CompDevice,
            pal: GlassPalette,
            dpi_scale: f32,
            (cw_dip, ch_dip): (f32, f32),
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
                M31: offset.x as f32 + SHADOW_PAD_DIP * dpi_scale,
                M32: offset.y as f32 + SHADOW_PAD_DIP * dpi_scale,
            });
            ctx.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            ctx.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));

            // Top-lit overhead lens depth sheen + crisp 1px specular glass border
            let hairline_dip = 1.0 / dpi_scale;
            let half = 0.5 * hairline_dip;
            let r = ch_dip * 0.5;
            let body_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: half, top: half, right: cw_dip - half, bottom: ch_dip - half,
                },
                radiusX: r - half,
                radiusY: r - half,
            };

            let listening = matches!(state, CapsuleVisualState::Listening { .. });
            let active = listening || matches!(state, CapsuleVisualState::Gliding { .. });
            let (is_dot, loudness, label, badge) = match state {
                CapsuleVisualState::IdleDot => (true, 0.05, "", None),
                CapsuleVisualState::Listening { loudness, dead_mic_warn } => {
                    let label = if *dead_mic_warn { "Mic silent?" } else { "Listening" };
                    (false, *loudness, label, Some(self.hotkey_label.as_str()))
                }
                CapsuleVisualState::Gliding { label, pulse, cancellable } => {
                    let pulse = if pulse.is_finite() { pulse.clamp(0.15, 0.45) } else { 0.15 };
                    (false, pulse, label.as_str(), cancellable.then_some("Esc"))
                }
                CapsuleVisualState::Notice { label } => {
                    (false, 0.12, label.as_str(), None)
                }
            };

            let loudness = if loudness.is_finite() { loudness.clamp(0.0, 1.0) } else { 0.0 };
            let effective_loudness = if listening {
                loudness.max(0.20 + 0.08 * (t * 2.4).sin())
            } else {
                loudness
            };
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

                let shadow_layers = [
                    (5.0f32, 10.0f32, 5u8),
                    (4.0, 8.0, 8),
                    (3.0, 6.0, 12),
                    (1.5, 4.0, 18),
                ];
                let shadow_brush = ctx.CreateSolidColorBrush(&d2d_color(Rgba8(15, 23, 42, 5)), None)?;
                for (spread, drop_y, alpha) in shadow_layers {
                    shadow_brush.SetColor(&d2d_color(Rgba8(15, 23, 42, alpha)));
                    let layer = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: -spread,
                            top: drop_y - spread,
                            right: cw_dip + spread,
                            bottom: ch_dip + drop_y + spread,
                        },
                        radiusX: r + spread,
                        radiusY: r + spread,
                    };
                    ctx.FillRoundedRectangle(&layer, &shadow_brush);
                }

                let aura_stops = [
                    stop((0.0, Rgba8(135, 226, 244, 16))),
                    stop((0.50, Rgba8(182, 171, 248, 14))),
                    stop((1.0, Rgba8(248, 181, 213, 14))),
                ];
                let aura_collection = rt.CreateGradientStopCollection(
                    &aura_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP,
                )?;
                let aura = ctx.CreateLinearGradientBrush(
                    &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                        startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 },
                        endPoint: D2D_POINT_2F { x: cw_dip, y: ch_dip },
                    },
                    None, &aura_collection,
                )?;
                let aura_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: -3.0, top: -2.5, right: cw_dip + 3.0, bottom: ch_dip + 3.0,
                    },
                    radiusX: r + 3.0,
                    radiusY: r + 3.0,
                };
                ctx.FillRoundedRectangle(&aura_rr, &aura);

                let clear_brush = ctx.CreateSolidColorBrush(&d2d_color(Rgba8(0, 0, 0, 0)), None)?;
                let interior = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: 0.0, top: 0.0, right: cw_dip, bottom: ch_dip },
                    radiusX: r,
                    radiusY: r,
                };
                ctx.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
                ctx.FillRoundedRectangle(&interior, &clear_brush);
                ctx.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
                if self.host_backdrop_active {
                    ctx.FillRoundedRectangle(&body_rr, &vertical(pal.glass_top, pal.glass_bottom)?);
                }
                let sheen = if pal.is_light { 0.16 } else { 0.06 };
                let white = Rgba8(255, 255, 255, (255.0 * sheen) as u8);
                ctx.FillRoundedRectangle(&body_rr, &vertical(white, transparent(white))?);
                let hairline = ctx.CreateSolidColorBrush(&d2d_color(pal.rim_hairline), None)?;
                ctx.DrawRoundedRectangle(&body_rr, &hairline, hairline_dip, None);
                let inset = 1.5 * hairline_dip;
                let inner = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: inset, top: inset, right: cw_dip - inset, bottom: ch_dip - inset,
                    },
                    radiusX: r - inset, radiusY: r - inset,
                };
                let rim = vertical(pal.rim_specular, transparent(pal.rim_specular))?;
                ctx.DrawRoundedRectangle(&inner, &rim, hairline_dip, None);
                if active {
                    let film_stops = pearl_rim_stops(pal, t).map(stop);
                    let sc = rt.CreateGradientStopCollection(&film_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
                    let start = D2D_POINT_2F { x: r, y: hairline_dip };
                    let end = D2D_POINT_2F { x: cw_dip - r, y: hairline_dip };
                    let film = ctx.CreateLinearGradientBrush(
                        &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: start, endPoint: end },
                        None, &sc,
                    )?;
                    ctx.DrawLine(start, end, &film, hairline_dip, None);
                }

                let pts = liquid_orb_contour(ox, oy, orb_r, effective_loudness, t, 44);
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
                for lobe in pearl_lobes(pal, t, active) {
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
            let badge_width = if listening { self.hotkey_width } else if badge.is_some() { 36.0 } else { 12.0 };
            let content_left = ox + orb_r + 12.0;
            let text_left = content_left + wave_width;
            let text_right = cw_dip - badge_width - 14.0;
            if !is_dot && text_right >= text_left + 20.0 {
                if listening {
                    let wave_colors = pearl_wave_colors(pal);
                    let bars = waveform_bar_heights(effective_loudness, t);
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
                            let raw_height = max_h * bh_n;
                            if !raw_height.is_finite() {
                                continue;
                            }
                            let bh = raw_height.max(3.5);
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

                let (width, height, _) = state.target_geometry();
                let (x, _, radius) = pearl_layout(width, height);
                let available = width - badge_width - 26.0 - x - radius - wave_width;
                if available.is_finite() && available > 2.0 {
                    if !self.label_layout.as_ref().is_some_and(|(s, w, _)| s == label && *w == available) {
                        let measured = measure_text(dev, label, &dev.text_primary_fmt, available, height);
                        self.label_layout = measured.and_then(|(layout, measured_width)| {
                            if measured_width.is_finite() && measured_width > available - 2.0 {
                                let range = DWRITE_TEXT_RANGE {
                                    startPosition: 0, length: u32::MAX,
                                };
                                layout.SetFontSize(14.5 * (available - 2.0) / measured_width, range)?;
                            }
                            Ok((label.to_owned(), available, layout))
                        }).ok();
                    }
                    if let (Some((_, _, layout)), Ok(tbrush)) = (
                        &self.label_layout, ctx.CreateSolidColorBrush(&d2d_color(pal.text_primary), None),
                    ) {
                        ctx.PushAxisAlignedClip(&D2D_RECT_F {
                            left: text_left, top: 2.0, right: text_right, bottom: ch_dip - 2.0,
                        }, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                        ctx.DrawTextLayout(
                            D2D_POINT_2F { x: text_left, y: (ch_dip - height) * 0.5 },
                            layout, &tbrush, D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                        ctx.PopAxisAlignedClip();
                    }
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

    fn mic_device_label(raw: Option<&str>) -> &str {
        raw.map(str::trim).filter(|name| !name.is_empty()).unwrap_or("None detected")
    }

    fn stt_label(cfg: Option<&SttConfig>) -> &'static str {
        match cfg.map(|s| &s.provider) {
            None | Some(SttProvider::WindowsSapi) => "Windows Speech (Offline)",
            Some(SttProvider::Groq) => "Ready (Groq)",
            Some(SttProvider::Gemini) => "Ready (Gemini)",
            Some(SttProvider::OpenAiCompat) if cfg.is_some_and(|s| crate::byok_client::is_loopback_url(&s.endpoint_url)) => "Ready (Local)",
            Some(SttProvider::OpenAiCompat) => "Ready (OpenAI)",
        }
    }

    fn tray_tooltip(pretty: &str, mic: Option<&str>, cfg: Option<&SttConfig>) -> String {
        let mic = mic_device_label(mic);
        let stt = stt_label(cfg);
        let full = format!("WinGlide Orb ({pretty}) · Mic: {mic} · STT: {stt}");
        if full.encode_utf16().count() <= 127 {
            full
        } else {
            format!("Mic: {mic}")
        }
    }

    fn tooltip_buffer(text: &str) -> [u16; 128] {
        let mut result = [0; 128];
        let mut used = 0;
        for ch in text.chars() {
            if ch == '\0' || used + ch.len_utf16() > 127 {
                break;
            }
            used += ch.encode_utf16(&mut result[used..]).len();
        }
        result
    }

    struct TrayIconGuard {
        nid: NOTIFYICONDATAW,
    }

    impl TrayIconGuard {
        unsafe fn new(hwnd: HWND, hinst: HINSTANCE, tooltip: &str) -> WinglideResult<Self> {
            let icon = match LoadImageW(
                hinst, PCWSTR(std::ptr::without_provenance(1)), IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), LR_DEFAULTCOLOR,
            ) {
                Ok(handle) => HICON(handle.0),
                Err(_) => {
                    let shared = LoadIconW(None, IDI_APPLICATION)
                        .map_err(|e| WinglideError::PlatformError(format!("LoadIconW: {e}")))?;
                    CopyIcon(shared)
                        .map_err(|e| WinglideError::PlatformError(format!("CopyIcon: {e}")))?
                }
            };
            let guard = Self {
                nid: NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: TRAY_ICON_ID,
                    uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                    uCallbackMessage: WM_APP_TRAY_ICON,
                    hIcon: icon,
                    szTip: tooltip_buffer(tooltip),
                    ..Default::default()
                },
            };
            guard.add()?;
            Ok(guard)
        }

        unsafe fn add(&self) -> WinglideResult<()> {
            if !Shell_NotifyIconW(NIM_ADD, &self.nid).as_bool() {
                return Err(WinglideError::PlatformError("Shell_NotifyIconW(NIM_ADD) failed".into()));
            }
            Ok(())
        }

        unsafe fn update_tip(&mut self, tooltip: &str, explorer_restarted: bool) {
            self.nid.szTip = tooltip_buffer(tooltip);
            if explorer_restarted || !Shell_NotifyIconW(NIM_MODIFY, &self.nid).as_bool() {
                if let Err(e) = self.add() {
                    eprintln!("Tray icon refresh failed: {e}");
                }
            }
        }
    }

    impl Drop for TrayIconGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.nid);
                let _ = DestroyIcon(self.nid.hIcon);
            }
        }
    }

    struct PopupMenuGuard(HMENU);

    impl Drop for PopupMenuGuard {
        fn drop(&mut self) {
            unsafe { let _ = DestroyMenu(self.0); }
        }
    }

    impl PopupMenuGuard {
        unsafe fn new() -> WinglideResult<Self> {
            CreatePopupMenu().map(Self)
                .map_err(|e| WinglideError::PlatformError(format!("CreatePopupMenu: {e}")))
        }

        unsafe fn append(&self, flags: MENU_ITEM_FLAGS, id: usize, text: &str) -> WinglideResult<()> {
            let wide = to_wide(text);
            AppendMenuW(self.0, flags, id, PCWSTR(wide.as_ptr()))
                .map_err(|e| WinglideError::PlatformError(format!("AppendMenuW: {e}")))
        }

        unsafe fn attach(&self, child: PopupMenuGuard, label: &str) -> WinglideResult<()> {
            self.append(MF_POPUP, child.0.0 as usize, label)?;
            // DestroyMenu on the parent now destroys the attached submenu.
            std::mem::forget(child);
            Ok(())
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum TrayMenuCommand {
        None,
        Toggle,
        SelectMic(Option<String>),
        SelectTheme(GlassThemePreference),
        SelectBrain(OrbBrainPreference),
        OpenSoundSettings,
        RunDemo,
        Quit,
    }

    fn checked_menu_flags(checked: bool) -> MENU_ITEM_FLAGS {
        if checked { MF_STRING | MF_CHECKED } else { MF_STRING }
    }

    unsafe fn show_tray_menu(
        hwnd: HWND, pretty: &str, listening: bool, selected_mic_id: Option<&str>,
        active_theme_pref: GlassThemePreference, cfg: Option<&SttConfig>,
        preference: OrbBrainPreference, detection: usize,
    ) -> WinglideResult<TrayMenuCommand> {
        let devices = list_capture_devices();
        let menu = PopupMenuGuard::new()?;
        let shortcut = escape_menu_label(pretty);
        let toggle = if listening {
            format!("Stop && Send\t{shortcut}")
        } else {
            format!("Start Listening\t{shortcut}")
        };
        menu.append(MF_STRING, MENU_TOGGLE, &toggle)?;
        SetMenuDefaultItem(menu.0, MENU_TOGGLE as u32, 0)
            .map_err(|e| WinglideError::PlatformError(format!("SetMenuDefaultItem: {e}")))?;
        menu.append(MF_SEPARATOR, 0, "")?;

        let microphone = PopupMenuGuard::new()?;
        microphone.append(checked_menu_flags(selected_mic_id.is_none()), MENU_MIC_DEFAULT, "System Default")?;
        if !devices.is_empty() {
            microphone.append(MF_SEPARATOR, 0, "")?;
            for (index, device) in devices.iter().take(MAX_MENU_MICS).enumerate() {
                microphone.append(
                    checked_menu_flags(selected_mic_id == Some(device.id.as_str())),
                    MENU_MIC_BASE + index, &device_menu_label(&device.name),
                )?;
            }
        }
        microphone.append(MF_SEPARATOR, 0, "")?;
        microphone.append(MF_STRING, MENU_SOUND_SETTINGS, "Open Sound Settings…")?;
        menu.attach(microphone, "Microphone")?;

        let theme = PopupMenuGuard::new()?;
        for (id, preference, label) in [
            (MENU_THEME_AUTO, GlassThemePreference::Auto, "Auto (Windows)"),
            (MENU_THEME_LIGHT, GlassThemePreference::Light, "Pearl White Glass"),
            (MENU_THEME_DARK, GlassThemePreference::Dark, "Frosted Graphite"),
        ] {
            theme.append(checked_menu_flags(active_theme_pref == preference), id, label)?;
        }
        menu.attach(theme, "Theme")?;

        let brain = PopupMenuGuard::new()?;
        let blocked = local_only();
        let cli_status = |installed| if blocked { "Blocked · local only" } else if installed { "Installed" } else { "Not found" };
        let fast = match detection {
            1 => "BYOK configured", 2 => "Ollama detected", 3 => "Invalid configuration", _ => "Not detected",
        };
        let mut selected = MENU_BRAIN_AUTO;
        for (id, pref, name, status) in [
            (MENU_BRAIN_AUTO, OrbBrainPreference::Auto, "Auto", ""),
            (MENU_BRAIN_FAST_LOOP, OrbBrainPreference::FastLoop, "BYOK && Ollama", fast),
            (MENU_BRAIN_CODEX, OrbBrainPreference::CodexCli, "Codex CLI", cli_status(!blocked && cli_path(true).is_some())),
            (MENU_BRAIN_CLAUDE, OrbBrainPreference::ClaudeCli, "Claude Code", cli_status(!blocked && cli_path(false).is_some())),
            (MENU_BRAIN_STEER_ONLY, OrbBrainPreference::SteerOnly, "Steer Only", ""),
        ] {
            if pref == preference { selected = id; }
            let flags = if blocked && matches!(id, MENU_BRAIN_CODEX | MENU_BRAIN_CLAUDE) {
                MF_STRING | MF_GRAYED
            } else { MF_STRING };
            brain.append(flags, id, &format!("{name}\t{status}"))?;
        }
        CheckMenuRadioItem(brain.0, MENU_BRAIN_AUTO as u32, MENU_BRAIN_STEER_ONLY as u32, selected as u32, MF_BYCOMMAND.0)
            .map_err(|e| WinglideError::PlatformError(format!("CheckMenuRadioItem: {e}")))?;
        menu.attach(brain, "Brain")?;
        menu.append(MF_STRING | MF_GRAYED, MENU_STT_STATUS, &format!("Voice STT: {}", stt_label(cfg)))?;
        menu.append(MF_STRING, MENU_RUN_DEMO, "Run 10s Visual Demo")?;
        menu.append(MF_SEPARATOR, 0, "")?;
        menu.append(MF_STRING, MENU_QUIT, "Quit WinGlide")?;

        let mut cursor = POINT::default();
        GetCursorPos(&mut cursor)
            .map_err(|e| WinglideError::PlatformError(format!("GetCursorPos: {e}")))?;
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu.0, TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
            cursor.x, cursor.y, 0, hwnd, None,
        ).0 as usize;
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        Ok(match command {
            MENU_TOGGLE => TrayMenuCommand::Toggle,
            MENU_MIC_DEFAULT => TrayMenuCommand::SelectMic(None),
            MENU_THEME_AUTO => TrayMenuCommand::SelectTheme(GlassThemePreference::Auto),
            MENU_THEME_LIGHT => TrayMenuCommand::SelectTheme(GlassThemePreference::Light),
            MENU_THEME_DARK => TrayMenuCommand::SelectTheme(GlassThemePreference::Dark),
            MENU_BRAIN_AUTO => TrayMenuCommand::SelectBrain(OrbBrainPreference::Auto),
            MENU_BRAIN_FAST_LOOP => TrayMenuCommand::SelectBrain(OrbBrainPreference::FastLoop),
            MENU_BRAIN_CODEX => TrayMenuCommand::SelectBrain(OrbBrainPreference::CodexCli),
            MENU_BRAIN_CLAUDE => TrayMenuCommand::SelectBrain(OrbBrainPreference::ClaudeCli),
            MENU_BRAIN_STEER_ONLY => TrayMenuCommand::SelectBrain(OrbBrainPreference::SteerOnly),
            MENU_SOUND_SETTINGS => TrayMenuCommand::OpenSoundSettings,
            MENU_RUN_DEMO => TrayMenuCommand::RunDemo,
            MENU_QUIT => TrayMenuCommand::Quit,
            id if (MENU_MIC_BASE..MENU_MIC_BASE + MAX_MENU_MICS).contains(&id) => {
                match devices.get(id - MENU_MIC_BASE) {
                    Some(device) => TrayMenuCommand::SelectMic(Some(device.id.clone())),
                    None => TrayMenuCommand::None,
                }
            }
            _ => TrayMenuCommand::None,
        })
    }

    unsafe fn position_capsule(
        hwnd: HWND, tree: &mut GlassVisualTree, current_size: (i32, i32), max_size_dip: (f32, f32),
    ) -> WinglideResult<(f32, i32, i32)> {
        let (win_w_px, win_h_px) = current_size;
        let (max_w_dip, max_h_dip) = max_size_dip;
        let (wx, wy, ww) = foreground_work_area()?;
        SetWindowPos(
            hwnd, HWND_TOPMOST, wx + (ww - win_w_px).div_euclid(2), wy,
            win_w_px, win_h_px, SWP_NOACTIVATE,
        ).map_err(|e| WinglideError::PlatformError(format!("Move capsule: {e}")))?;
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let new_w = (max_w_dip * scale).ceil() as i32;
        let new_h = (max_h_dip * scale).ceil() as i32;
        let left = wx + (ww - new_w).div_euclid(2);
        let top = wy + (12.0 * scale).round() as i32;
        if (new_w, new_h) != current_size {
            tree.surface.Resize(SizeInt32 { Width: new_w, Height: new_h })
                .map_err(|e| WinglideError::PlatformError(format!("Resize capsule surface: {e}")))?;
        }
        SetWindowPos(hwnd, HWND_TOPMOST, left, top, new_w, new_h, SWP_NOACTIVATE)
            .map_err(|e| WinglideError::PlatformError(format!("SetWindowPos: {e}")))?;
        tree.island.SetOffset(Vector3 {
            X: (wx - left) as f32 + ww as f32 * 0.5, Y: 0.0, Z: 0.0,
        }).map_err(|e| WinglideError::PlatformError(format!("Set capsule center: {e}")))?;
        Ok((scale, new_w, new_h))
    }

    unsafe fn ensure_capsule_visible(
        hwnd: HWND, window_visible: &mut bool, timer_active: &mut bool,
    ) -> WinglideResult<()> {
        if !*timer_active {
            if SetTimer(hwnd, TIMER_ANIM_ID, 16, None) == 0 {
                return Err(WinglideError::PlatformError("Unable to start capsule animation timer".into()));
            }
            *timer_active = true;
        }
        if !*window_visible {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            *window_visible = true;
        }
        Ok(())
    }

    unsafe fn foreground_work_area() -> WinglideResult<(i32, i32, i32)> {
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return Err(WinglideError::PlatformError("GetMonitorInfoW failed".into()));
        }
        let width = info.rcWork.right - info.rcWork.left;
        if width <= 0 {
            return Err(WinglideError::PlatformError("Invalid monitor work area".into()));
        }
        Ok((info.rcWork.left, info.rcWork.top, width))
    }

    unsafe extern "system" fn capsule_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if TASKBAR_CREATED.get().copied() == Some(msg) {
            let _ = PostMessageW(hwnd, WM_APP_TASKBAR_CREATED, WPARAM(0), LPARAM(0));
            return LRESULT(0);
        }
        match msg {
            WM_APP_TRAY_ICON if wparam.0 == TRAY_ICON_ID as usize => {
                let queued = match lparam.0 as u32 {
                    WM_LBUTTONUP => Some(WM_APP_TRAY_TOGGLE),
                    WM_RBUTTONUP => Some(WM_APP_TRAY_MENU),
                    _ => None,
                };
                if let Some(message) = queued {
                    let _ = PostMessageW(hwnd, message, WPARAM(0), LPARAM(0));
                }
                return LRESULT(0);
            }
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_SETTINGCHANGE | WM_DWMCOMPOSITIONCHANGED => {
                // Nonqueued (sent) broadcast messages bypass GetMessageW's MSG queue; repost a
                // queued WM_APP message so the main orb loop refreshes palette & repaints cleanly.
                let _ = PostMessageW(hwnd, WM_APP_THEME_REFRESH, WPARAM(0), LPARAM(0));
            }
            WM_CLOSE => {
                PostQuitMessage(0);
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
        let mut prefs = load_orb_prefs();
        let mut selected_mic_id = prefs.mic_device_id.clone();
        let mut active_theme_pref = initial_theme_preference(theme_pref, &prefs);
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

            let (wx, wy, ww) = foreground_work_area()?;
            let max_w_dip = 300.0 + 2.0 * SHADOW_PAD_DIP;
            let max_h_dip = 48.0 + 2.0 * SHADOW_PAD_DIP;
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
                wx + (ww - max_w_dip as i32).div_euclid(2),
                wy + 12,
                max_w_dip as i32,
                max_h_dip as i32,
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
            let mut dpi_scale = dpi_px / 96.0;
            let mut win_w_px = (max_w_dip * dpi_scale).ceil() as i32;
            let mut win_h_px = (max_h_dip * dpi_scale).ceil() as i32;
            let window_left = wx + (ww - win_w_px).div_euclid(2);
            let window_top = wy + (12.0 * dpi_scale).round() as i32;
            let center_x_in_window = (wx - window_left) as f32 + ww as f32 * 0.5;
            SetWindowPos(
                hwnd, HWND_TOPMOST, window_left, window_top,
                win_w_px, win_h_px, SWP_NOACTIVATE,
            ).map_err(|e| WinglideError::PlatformError(format!("SetWindowPos: {e}")))?;

            let dev = CompDevice::new()?;
            let mut palette = GlassPalette::resolve(active_theme_pref);
            let mut tree = GlassVisualTree::new(
                &dev,
                hwnd,
                palette,
                (win_w_px as u32, win_h_px as u32),
                center_x_in_window,
                pretty,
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
            let taskbar_created = RegisterWindowMessageW(windows::core::w!("TaskbarCreated"));
            if taskbar_created == 0 {
                return Err(WinglideError::PlatformError("RegisterWindowMessageW(TaskbarCreated) failed".into()));
            }
            let _ = TASKBAR_CREATED.set(taskbar_created);
            let mut mic_name = capture_device_name_for(selected_mic_id.as_deref());
            let mut tray = TrayIconGuard::new(
                hwnd, HINSTANCE::from(hinst),
                &tray_tooltip(pretty, mic_name.as_deref(), stt_cfg.as_ref()),
            )?;

            let mut state = CapsuleVisualState::IdleDot;
            let (iw, ih, ir) = state.target_geometry();
            let mut sp_w = Spring1D::new(iw);
            let mut sp_h = Spring1D::new(ih);
            let mut sp_r = Spring1D::new(ir);
            let mut window_visible = false;

            let mut trigger = DualModeTrigger::new();
            let mut mic: Option<MicCaptureHandle> = None;
            let mut loudness = LoudnessTracker::new();
            let mut watch = SignalWatch::new();
            let mut session_id: u64 = 0;
            let mut steer_pause: Option<SteerPause> = None;
            let mut esc_registered = false;
            let mut timer_active = false;
            let mut notice_until: Option<Instant> = None;
            let mut opening_mic: Option<OpeningMic> = None;
            let mut transcribing = None;
            let mut speech_workers = SpeechWorkers(Vec::new());
            let standalone_busy = Arc::new(AtomicBool::new(false));
            let mut brain = BrainWorker {
                emergency_stopped: Arc::new(AtomicBool::new(false)),
                shutdown: Arc::new(AtomicBool::new(false)),
                active_arbiter: Arc::new(std::sync::Mutex::new(None)),
                worker: None,
            };
            let (brain_tx, brain_rx) = mpsc::channel::<(u64, Result<String, String>)>();
            let mut next_run_id = 0u64;
            let mut active_run: Option<(u64, String)> = None;
            let mut pending_completion = None;
            let (stt_tx, stt_rx) = mpsc::channel::<(u64, Result<RecordedAudio, String>)>();
            let mut animation_time = 0.0f32;
            let mut last_tick = Instant::now();

            println!(
                "WinGlide Orb in the system tray (hold {pretty} to talk · tap to lock · Esc cancels recording)."
            );

            let mut msg = MSG::default();
            loop {
                match GetMessageW(&mut msg, None, 0, 0).0 {
                    -1 => return Err(WinglideError::PlatformError(format!(
                        "GetMessageW: {}", windows::core::Error::from_win32()
                    ))),
                    0 => break,
                    _ => {}
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
                let mut refresh_theme = msg.message == WM_APP_THEME_REFRESH;
                let mut restart_mic = false;
                if matches!(msg.message, WM_APP_TASKBAR_CREATED | WM_APP_TRAY_MENU) {
                    if mic.is_none() {
                        mic_name = capture_device_name_for(selected_mic_id.as_deref());
                    }
                    tray.update_tip(
                        &tray_tooltip(pretty, mic_name.as_deref(), stt_cfg.as_ref()),
                        msg.message == WM_APP_TASKBAR_CREATED,
                    );
                }
                if msg.message == WM_APP_TRAY_MENU {
                    let target = hwnd.0 as usize;
                    if std::thread::Builder::new().spawn(move || {
                        let status = match ByokEndpointConfig::standalone_endpoint() {
                            Ok(Some(cfg)) if cfg.provider == ByokProvider::Ollama => 2,
                            Ok(Some(_)) => 1, Ok(None) => 0, Err(_) => 3,
                        };
                        let _ = PostMessageW(HWND(target as *mut _), WM_APP_MENU_READY, WPARAM(status), LPARAM(0));
                    }).is_err() {
                        let _ = PostMessageW(hwnd, WM_APP_MENU_READY, WPARAM(0), LPARAM(0));
                    }
                }
                if msg.message == WM_APP_MENU_READY {
                    let command = match show_tray_menu(
                        hwnd, pretty, trigger.state() != TriggerState::Idle, selected_mic_id.as_deref(),
                        active_theme_pref, stt_cfg.as_ref(), prefs.brain, msg.wParam.0,
                    ) {
                        Ok(command) => command,
                        Err(e) => {
                            eprintln!("Tray menu failed: {e}");
                            TrayMenuCommand::None
                        }
                    };
                    match command {
                        TrayMenuCommand::None => {}
                        TrayMenuCommand::Toggle => {
                            if let Err(e) = PostMessageW(hwnd, WM_APP_TRAY_TOGGLE, WPARAM(0), LPARAM(0)) {
                                eprintln!("Post tray toggle failed: {e}");
                            }
                        }
                        TrayMenuCommand::SelectMic(next_id) => {
                            if selected_mic_id != next_id {
                                selected_mic_id = next_id;
                                prefs.mic_device_id = selected_mic_id.clone();
                                save_orb_prefs(&prefs);
                                restart_mic = trigger.state() != TriggerState::Idle;
                                drop(mic.take());
                            }
                            if mic.is_none() {
                                mic_name = capture_device_name_for(selected_mic_id.as_deref());
                                tray.update_tip(&tray_tooltip(pretty, mic_name.as_deref(), stt_cfg.as_ref()), false);
                            }
                        }
                        TrayMenuCommand::SelectTheme(next_pref) => {
                            active_theme_pref = next_pref;
                            prefs.theme = Some(next_pref.as_str().to_owned());
                            save_orb_prefs(&prefs);
                            refresh_theme = true;
                        }
                        TrayMenuCommand::SelectBrain(next) => {
                            prefs.brain = next;
                            save_orb_prefs(&prefs);
                        }
                        TrayMenuCommand::OpenSoundSettings => {
                            let result = ShellExecuteW(
                                None, w!("open"), w!("ms-settings:sound"), None, None, SW_SHOWNORMAL,
                            );
                            let code = result.0 as isize;
                            if code <= 32 {
                                eprintln!("Open Sound Settings failed: ShellExecuteW {code}");
                            }
                        }
                        TrayMenuCommand::RunDemo => {
                            let result = std::env::current_exe().and_then(|exe| {
                                Command::new(exe)
                                    .arg("demo")
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::null())
                                    .stderr(Stdio::null())
                                    .creation_flags(CREATE_NO_WINDOW.0)
                                    .spawn()
                            });
                            match result {
                                Ok(child) => drop(child),
                                Err(e) => eprintln!("Unable to launch WinGlide demo: {e}"),
                            }
                        }
                        TrayMenuCommand::Quit => PostQuitMessage(0),
                    }
                }

                if refresh_theme {
                    let next_palette = GlassPalette::resolve(active_theme_pref);
                    match tree.apply_palette(&dev, next_palette) {
                        Ok(()) => {
                            palette = next_palette;
                            let visual_state = &state;
                            if window_visible && !tree.paint(&dev, palette, dpi_scale, (sp_w.x, sp_h.x), visual_state, animation_time) {
                                eprintln!("Capsule theme repaint failed");
                            }
                        }
                        Err(e) => eprintln!("Capsule backdrop refresh failed: {e}"),
                    }
                }

                let animation_tick = timer_active && msg.message == WM_TIMER && msg.wParam.0 == TIMER_ANIM_ID;
                let cancel_requested = msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_ESC_ID;
                let action = if msg.message == WM_APP_TRAY_TOGGLE {
                    trigger.on_tray_toggle()
                } else if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_MAIN_ID {
                    trigger.on_hotkey_press_at(Instant::now())
                } else if animation_tick && matches!(trigger.state(), TriggerState::PendingHoldOrTap { .. })
                    && !hotkey_chord_down(mods, vk)
                {
                    trigger.on_hotkey_release_at(Instant::now())
                } else { TriggerAction::None };
                let start_requested = action == TriggerAction::StartListening;
                if start_requested && !window_visible {
                    (dpi_scale, win_w_px, win_h_px) = position_capsule(
                        hwnd, &mut tree, (win_w_px, win_h_px), (max_w_dip, max_h_dip),
                    )?;
                    sp_w = Spring1D::new(iw);
                    sp_h = Spring1D::new(ih);
                    sp_r = Spring1D::new(ir);
                    animation_time = 0.0;
                    tree.update_geometry(iw, ih, ir, dpi_scale)
                        .map_err(|e| WinglideError::PlatformError(format!("Initial capsule geometry: {e}")))?;
                    if !tree.paint(&dev, palette, dpi_scale, (iw, ih), &CapsuleVisualState::IdleDot, 0.0) {
                        return Err(WinglideError::PlatformError("Initial capsule paint failed".into()));
                    }
                }
                if start_requested || restart_mic {
                    ensure_capsule_visible(hwnd, &mut window_visible, &mut timer_active)?;
                    notice_until = None;
                    transcribing = None;
                    session_id = session_id.wrapping_add(1);
                    loudness = LoudnessTracker::new();
                    watch = SignalWatch::new();
                    state = CapsuleVisualState::Listening { loudness: 0.08, dead_mic_warn: false };
                    if !esc_registered {
                        esc_registered = RegisterHotKey(hwnd, HOTKEY_ESC_ID, HOT_KEY_MODIFIERS(0x4000), 0x1B).is_ok();
                    }
                    let id = selected_mic_id.clone();
                    let (mic_tx, mic_rx) = mpsc::channel();
                    let stop = Arc::new(AtomicBool::new(false));
                    opening_mic = Some(OpeningMic { sid: session_id, rx: mic_rx, stop: Some(stop.clone()) });
                    if let Err(e) = std::thread::Builder::new().spawn(move || {
                        let _ = mic_tx.send(MicCaptureHandle::open_for_device(id.as_deref(), stop));
                    }) { eprintln!("Microphone worker failed: {e}"); }
                    if start_requested {
                        steer_pause.take();
                        // Pipe recycling can take longer than a tap. Wait only after release.
                        steer_pause = match std::thread::Builder::new().spawn(|| {
                            send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::EditingStarted).is_ok()
                        }) {
                            Ok(worker) => Some(SteerPause { worker: Some(worker), committed: false, active: false }),
                            Err(e) => { eprintln!("Unable to start steering pause: {e}"); None }
                        };
                    }
                    last_tick = Instant::now();
                } else if action == TriggerAction::CommitAndStop {
                    opening_mic = None;
                    if let Some(handle) = mic.take() {
                        let (pcm, sr) = handle.finish();
                        let sid = session_id;
                        let cfg = stt_cfg.clone();
                        let tx = stt_tx.clone();
                        transcribing = Some(sid);
                        state = CapsuleVisualState::Gliding {
                            label: "Transcribing…".into(), pulse: 0.35, cancellable: esc_registered,
                        };
                        speech_workers.0.retain(|worker| !worker.is_finished());
                        let is_local_sapi = cfg.is_none()
                            || matches!(cfg.as_ref().map(|c| &c.provider), Some(SttProvider::WindowsSapi));
                        match std::thread::Builder::new().spawn(move || {
                            let res = process_recorded_audio(pcm, sr, cfg.as_ref());
                            let _ = tx.send((sid, res));
                        }) {
                            Ok(worker) => {
                                if is_local_sapi {
                                    speech_workers.0.push(worker);
                                }
                            }
                            Err(_) => { let _ = stt_tx.send((sid, Err("Speech worker unavailable".into()))); }
                        }
                    } else {
                        steer_pause.take();
                        state = CapsuleVisualState::Notice { label: "No audio captured".into() };
                        notice_until = Some(Instant::now() + Duration::from_millis(1600));
                    }
                } else if cancel_requested && (trigger.state() != TriggerState::Idle || transcribing.is_some()) {
                    trigger.on_cancel();
                    opening_mic = None;
                    mic.take();
                    transcribing = None;
                    session_id = session_id.wrapping_add(1);
                    steer_pause.take();
                    state = CapsuleVisualState::Notice { label: "Cancelled".into() };
                    notice_until = Some(Instant::now() + Duration::from_millis(1500));
                }

                if let Some(opening) = &mut opening_mic {
                    match opening.rx.try_recv() {
                        Err(mpsc::TryRecvError::Empty) => {}
                        Ok(Ok(handle)) if opening.sid == session_id && trigger.state() != TriggerState::Idle => {
                            opening.stop.take();
                            mic_name = handle.device_name().map(str::to_owned);
                            mic = Some(handle);
                            opening_mic = None;
                            tray.update_tip(&tray_tooltip(pretty, mic_name.as_deref(), stt_cfg.as_ref()), false);
                        }
                        _ => {
                            opening_mic = None;
                            trigger.on_cancel();
                            steer_pause.take();
                            state = CapsuleVisualState::Notice { label: "Microphone unavailable".into() };
                            notice_until = Some(Instant::now() + Duration::from_millis(1600));
                        }
                    }
                }
                while let Ok((sid, res)) = stt_rx.try_recv() {
                    if transcribing != Some(sid) { continue; }
                    transcribing = None;
                    let label = match res {
                        Ok(RecordedAudio::Transcript(text)) => {
                            let preview: String = text.chars().take(24).collect();
                            if log_transcripts(std::env::var("WINGLIDE_LOG_TRANSCRIPTS").ok().as_deref()) {
                                println!("[winglide orb transcript] {}", text.trim());
                            }
                            if let Some(pause) = &mut steer_pause { pause.wait_started(); }
                            match send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::Committed { text: text.clone() }) {
                                Ok(()) => {
                                    if let Some(pause) = &mut steer_pause { pause.committed = true; }
                                    format!("Steered: {preview}")
                                }
                                Err(e) if e.kind() != std::io::ErrorKind::NotFound => "Steering delivery failed".into(),
                                Err(_) if prefs.brain == OrbBrainPreference::SteerOnly => "No active session".into(),
                                Err(_) if active_run.is_some() || standalone_busy.compare_exchange(
                                    false, true, Ordering::AcqRel, Ordering::Acquire).is_err() => {
                                    "Busy · finish or cancel current task".into()
                                }
                                Err(_) => {
                                    steer_pause.take();
                                    let guard = BusyGuard(standalone_busy.clone());
                                    next_run_id = next_run_id.wrapping_add(1);
                                    let run = next_run_id;
                                    let tx = brain_tx.clone();
                                    let pref = prefs.brain;
                                    let emergency = brain.emergency_stopped.clone();
                                    let shutdown = brain.shutdown.clone();
                                    let active_arbiter = brain.active_arbiter.clone();
                                    let done = preview.clone();
                                    match std::thread::Builder::new().spawn(move || {
                                        let _guard = guard;
                                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                            execute_goal(&text, pref, emergency, shutdown, active_arbiter)
                                        })).unwrap_or_else(|_| Err("Task worker failed".into()));
                                        let _ = tx.send((run, result.map(|_| done)));
                                    }) {
                                        Ok(worker) => {
                                            brain.worker = Some(worker);
                                            state = running(&preview);
                                            active_run = Some((run, preview));
                                            notice_until = None;
                                            continue;
                                        }
                                        Err(_) => "Could not start task".into(),
                                    }
                                }
                            }
                        }
                        Ok(RecordedAudio::Silence) => "No speech heard".into(),
                        Err(err) => err,
                    };
                    steer_pause.take();
                    state = CapsuleVisualState::Notice { label };
                    notice_until = Some(Instant::now() + Duration::from_millis(2200));
                }
                let recording = trigger.state() != TriggerState::Idle || transcribing.is_some();
                if !recording && esc_registered {
                    let _ = UnregisterHotKey(hwnd, HOTKEY_ESC_ID);
                    esc_registered = false;
                }
                while let Ok((run, result)) = brain_rx.try_recv() {
                    if active_run.as_ref().map(|r| r.0) != Some(run) { continue; }
                    active_run = None;
                    let label = match result { Ok(preview) => format!("Done: {preview}"), Err(message) => message };
                    if recording || notice_until.is_some() {
                        pending_completion = Some(label);
                    } else {
                        state = CapsuleVisualState::Notice { label };
                        notice_until = Some(Instant::now() + Duration::from_millis(2200));
                    }
                }
                if animation_tick {
                    let now = Instant::now();
                    let elapsed = now.duration_since(last_tick).as_secs_f32();
                    last_tick = now;
                    if !elapsed.is_finite() {
                        continue;
                    }
                    let dt = elapsed.clamp(0.001, 0.1);
                    let spring_dt = dt.min(1.0 / 30.0);

                    if let (Some(handle), CapsuleVisualState::Listening { loudness: l_out, dead_mic_warn }) =
                        (&mic, &mut state)
                    {
                        *l_out = loudness.update(handle.live_rms(), dt);
                        *dead_mic_warn = watch.observe(handle.live_peak(), dt);
                    }

                    if !recording && notice_until.is_none_or(|until| now >= until) {
                        notice_until = None;
                        if let Some(label) = pending_completion.take() {
                            state = CapsuleVisualState::Notice { label };
                            notice_until = Some(now + Duration::from_millis(2200));
                        } else if let Some((_, preview)) = &active_run {
                            if !matches!(state, CapsuleVisualState::Gliding { .. }) { state = running(preview); }
                        } else {
                            state = CapsuleVisualState::IdleDot;
                        }
                    }
                    let visual_state = &state;
                    let (tw, th, tr) = visual_state.target_geometry();
                    sp_w.set_target(tw);
                    sp_h.set_target(th);
                    sp_r.set_target(tr);
                    let settled = sp_w.step(spring_dt) & sp_h.step(spring_dt) & sp_r.step(spring_dt);
                    animation_time += dt;
                    tree.update_geometry(
                        sp_w.x, sp_h.x, sp_r.x, dpi_scale,
                    ).map_err(|e| WinglideError::PlatformError(format!("Animated capsule geometry: {e}")))?;
                    if !tree.paint(&dev, palette, dpi_scale, (sp_w.x, sp_h.x), visual_state, animation_time) {
                        eprintln!("Capsule animation paint failed");
                    }

                    if settled && matches!(state, CapsuleVisualState::IdleDot) && active_run.is_none()
                        && opening_mic.is_none() && transcribing.is_none() && pending_completion.is_none()
                    {
                        if window_visible {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                            window_visible = false;
                        }
                        KillTimer(hwnd, TIMER_ANIM_ID)
                            .map_err(|e| WinglideError::PlatformError(format!("KillTimer: {e}")))?;
                        timer_active = false;
                    }
                }
            }
            if window_visible {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            drop(tray);
            drop(_hk_guard);
            drop(opening_mic);
            drop(steer_pause);
            drop(mic);
            drop(brain);
            drop(speech_workers);
            Ok(serde_json::json!({ "ok": true, "status": "exited" }))
        }
    }

    unsafe fn hotkey_chord_down(mods: u32, vk: u32) -> bool {
        let down = |key: u32| GetAsyncKeyState(key as i32) as u16 & 0x8000 != 0;
        down(vk)
            && (mods & MOD_ALT.0 == 0 || down(VK_MENU.0 as u32))
            && (mods & MOD_CONTROL.0 == 0 || down(VK_CONTROL.0 as u32))
            && (mods & MOD_SHIFT.0 == 0 || down(VK_SHIFT.0 as u32))
            && (mods & MOD_WIN.0 == 0 || down(VK_LWIN.0 as u32) || down(VK_RWIN.0 as u32))
    }

    struct OpeningMic {
        sid: u64,
        rx: mpsc::Receiver<WinglideResult<MicCaptureHandle>>,
        stop: Option<Arc<AtomicBool>>,
    }

    impl Drop for OpeningMic {
        fn drop(&mut self) {
            if let Some(stop) = &self.stop { stop.store(true, Ordering::Release); }
        }
    }

    struct BrainWorker {
        emergency_stopped: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
        active_arbiter: Arc<std::sync::Mutex<Option<Arc<InputArbiter>>>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for BrainWorker {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            if let Ok(mut slot) = self.active_arbiter.lock() {
                if let Some(arbiter) = slot.take() {
                    arbiter.latch_hard_stop();
                }
            }
            if let Some(worker) = self.worker.take() {
                if worker.join().is_err() { eprintln!("Task worker failed"); }
            }
        }
    }

    struct ActiveArbiterGuard {
        arbiter: Arc<InputArbiter>,
        emergency_stopped: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
        slot: Arc<std::sync::Mutex<Option<Arc<InputArbiter>>>>,
    }

    impl Drop for ActiveArbiterGuard {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.slot.lock() {
                guard.take();
            }
            if self.arbiter.is_hard_stopped() && !self.shutdown.load(Ordering::Acquire) {
                self.emergency_stopped.store(true, Ordering::Release);
            }
        }
    }

    struct BusyGuard(Arc<AtomicBool>);
    impl Drop for BusyGuard {
        fn drop(&mut self) { self.0.store(false, Ordering::Release); }
    }

    struct SpeechWorkers(Vec<std::thread::JoinHandle<()>>);
    impl Drop for SpeechWorkers {
        fn drop(&mut self) {
            for worker in self.0.drain(..) {
                if worker.join().is_err() { eprintln!("Speech worker failed"); }
            }
        }
    }

    fn running(preview: &str) -> CapsuleVisualState {
        CapsuleVisualState::Gliding { label: format!("Running: {preview}"), pulse: 0.4, cancellable: false }
    }

    fn local_only() -> bool {
        local_only_enabled(std::env::var("WINGLIDE_LOCAL_ONLY").ok().as_deref())
    }

    fn cli_path(codex: bool) -> Option<std::path::PathBuf> {
        let path = std::env::var_os("PATH")?;
        let names: &[&str] = if codex { &["codex.exe", "codex.cmd"] } else { &["claude.exe"] };
        names.iter().find_map(|name| std::env::split_paths(&path)
            .filter(|p| p.is_absolute()).map(|p| p.join(name)).find(|p| p.is_file()))
    }

    fn run_cli(
        exe: &Path, args: &[&str], limit: Duration, arbiter: &InputArbiter, shutdown: &AtomicBool,
    ) -> Result<bool, String> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{Foundation::HANDLE, System::JobObjects::*};
        if local_only() || arbiter.is_hard_stopped() || shutdown.load(Ordering::Acquire) {
            return Err("CLI execution disabled".into());
        }
        let deadline = Instant::now() + limit;
        let batch = exe.extension().is_some_and(|s| s.eq_ignore_ascii_case("cmd"));
        if batch && args.iter().any(|arg| arg.contains(['\r', '\n', '"', '%', '!', '^', '&', '|', '<', '>', '(', ')'])) {
            return Err("Unsafe batch argument · use codex.exe".into());
        }
        // Omit JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE so normal CLI exit keeps user-requested GUI apps alive,
        // while timeout / emergency stop / shutdown still terminates the entire CLI process tree explicitly.
        let job = unsafe {
            windows::core::Owned::new(CreateJobObjectW(None, None).map_err(|_| "Cannot create CLI job")?)
        };
        let mut command = Command::new(exe);
        for key in ["WINGLIDE_API_KEY", "WINGLIDE_STT_API_KEY", "OPENAI_API_KEY", "GROQ_API_KEY", "ANTHROPIC_API_KEY",
                    "ANTHROPIC_AUTH_TOKEN", "GEMINI_API_KEY", "CODEX_API_KEY"] {
            command.env_remove(key);
        }
        let mut child = command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0).spawn().map_err(|_| "CLI launch failed")?;
        let error = if unsafe { AssignProcessToJobObject(*job, HANDLE(child.as_raw_handle())) }.is_err() {
            "CLI job assignment failed"
        } else {
            loop {
                if arbiter.is_hard_stopped() || shutdown.load(Ordering::Acquire) { break "Emergency stop"; }
                match child.try_wait() {
                    Ok(Some(status)) => return Ok(status.success()),
                    Ok(None) => {}
                    Err(_) => break "CLI wait failed",
                }
                if Instant::now() >= deadline { break "CLI timed out"; }
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        unsafe { let _ = TerminateJobObject(*job, 1); }
        drop(job);
        let _ = child.kill();
        child.wait().map_err(|_| "CLI cleanup failed")?;
        Err(error.into())
    }

    enum ResolvedBrain {
        FastLoop(ByokEndpointConfig),
        Codex(std::path::PathBuf),
        Claude(std::path::PathBuf),
    }

    fn resolve_brain(
        pref: OrbBrainPreference, blocked: bool, arbiter: &InputArbiter, shutdown: &AtomicBool,
    ) -> Result<ResolvedBrain, String> {
        use OrbBrainPreference::*;
        if matches!(pref, Auto | FastLoop) {
            if let Some(endpoint) = ByokEndpointConfig::standalone_endpoint().map_err(|_| "Invalid BYOK configuration")? {
                return Ok(ResolvedBrain::FastLoop(endpoint));
            }
            if pref == FastLoop { return Err("No BYOK or Ollama model".into()); }
        }
        if blocked { return Err("Local only · CLI blocked · configure local model".into()); }
        for (kind, status) in [(CodexCli, ["login", "status"]), (ClaudeCli, ["auth", "status"])] {
            if pref != Auto && pref != kind { continue; }
            let Some(path) = cli_path(kind == CodexCli) else { continue };
            match run_cli(&path, &status, Duration::from_secs(5), arbiter, shutdown) {
                Ok(true) => return Ok(if kind == CodexCli { ResolvedBrain::Codex(path) } else { ResolvedBrain::Claude(path) }),
                Err(e) if pref != Auto => return Err(e),
                Ok(false) if pref != Auto => return Err("CLI login required".into()),
                _ => continue,
            }
        }
        Err("No brain · start Ollama, set API key, or install Codex/Claude".into())
    }

    fn loop_outcome(value: &serde_json::Value) -> Result<(), String> {
        let message = match value["status"].as_str() {
            Some("done") if value["ok"] == true => return Ok(()),
            Some("human_gate") => "Human input required",
            Some("max_steps_reached") => "Step limit reached",
            Some("escalated_to_caller") => "Additional assistance required",
            Some("hard_stopped_double_esc") => "Emergency stop",
            Some("steer_edit_timeout_or_stopped") => "Steering timed out or stopped",
            _ => "Task failed",
        };
        Err(message.into())
    }

    fn execute_goal(
        text: &str,
        pref: OrbBrainPreference,
        emergency_stopped: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
        active_arbiter: Arc<std::sync::Mutex<Option<Arc<InputArbiter>>>>,
    ) -> Result<(), String> {
        if emergency_stopped.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
            return Err("Emergency stop".into());
        }
        let arbiter = Arc::new(InputArbiter::new());
        if let Ok(mut slot) = active_arbiter.lock() {
            *slot = Some(arbiter.clone());
        }
        let _active_guard = ActiveArbiterGuard {
            arbiter: arbiter.clone(),
            emergency_stopped: emergency_stopped.clone(),
            shutdown: shutdown.clone(),
            slot: active_arbiter,
        };
        if shutdown.load(Ordering::Acquire) {
            return Err("Emergency stop".into());
        }
        let brain = resolve_brain(pref, local_only(), &arbiter, &shutdown)?;
        if arbiter.is_hard_stopped() || shutdown.load(Ordering::Acquire) {
            return Err("Emergency stop".into());
        }
        let prompt = format!(
            "Fulfill this Windows desktop request using your configured WinGlide MCP tools when available. \
             Respect confirmations and safety controls. Keep the response concise. Request: {text}"
        );
        let limit = Duration::from_secs(300);
        let success = match brain {
            ResolvedBrain::FastLoop(endpoint) => {
                let cfg = ServerConfig { trust_mode: TrustMode::Review, ..Default::default() };
                let mut server = WinglideServer::with_arbiter(cfg, arbiter).with_standalone_endpoint(endpoint);
                let result = server.run_standalone_goal(text, TrustMode::Review).map_err(|_| "Fast loop failed")?;
                return loop_outcome(&result);
            }
            ResolvedBrain::Codex(path) => {
                arbiter.start_hooks(false);
                run_cli(&path, &["exec", "--ephemeral", "--skip-git-repo-check", &prompt], limit, &arbiter, &shutdown)?
            }
            ResolvedBrain::Claude(path) => {
                arbiter.start_hooks(false);
                run_cli(&path, &["-p", &prompt], limit, &arbiter, &shutdown)?
            }
        };
        if success { Ok(()) } else { Err("CLI exited unsuccessfully".into()) }
    }

    fn log_transcripts(value: Option<&str>) -> bool { value == Some("1") }

    #[test]
    fn standalone_goal_policy() {
        use serde_json::json;
        let shutdown = AtomicBool::new(false);
        for pref in [OrbBrainPreference::CodexCli, OrbBrainPreference::ClaudeCli] {
            assert!(resolve_brain(pref, true, &InputArbiter::new(), &shutdown).is_err());
        }
        assert!(loop_outcome(&json!({"ok":true,"status":"done"})).is_ok());
        for status in ["human_gate", "max_steps_reached", "escalated_to_caller", "hard_stopped_double_esc", "steer_edit_timeout_or_stopped", ""] {
            assert!(loop_outcome(&json!({"ok":true,"status":status})).is_err());
        }
        assert!(loop_outcome(&json!({"ok":false,"status":"done"})).is_err());
        assert!(!log_transcripts(None) && !log_transcripts(Some("true")) && log_transcripts(Some("1")));
    }

    struct SteerPause {
        worker: Option<std::thread::JoinHandle<bool>>,
        active: bool,
        committed: bool,
    }

    impl SteerPause {
        fn wait_started(&mut self) {
            if let Some(worker) = self.worker.take() {
                self.active = worker.join().unwrap_or(false);
            }
        }
    }

    impl Drop for SteerPause {
        fn drop(&mut self) {
            self.wait_started();
            if self.active && !self.committed {
                if let Err(e) = send_steer_message_pipe(STEER_PIPE_NAME, &SteerMessage::EditingCancelled) {
                    eprintln!("Unable to cancel steering edit: {e}");
                }
            }
        }
    }

    enum RecordedAudio {
        Silence,
        Transcript(String),
    }

    fn process_recorded_audio(
        pcm: Vec<f32>,
        sr: u32,
        stt_cfg: Option<&SttConfig>,
    ) -> Result<RecordedAudio, String> {
        let mono16 = resample_to_16k_mono(&pcm, sr);
        let Some(trimmed) = trim_silence_p10(&mono16) else {
            return Ok(RecordedAudio::Silence);
        };
        let wav = encode_wav_pcm16_mono(&trimmed, TARGET_STT_SAMPLE_RATE);
        let text = match stt_cfg {
            Some(cfg) => transcribe_wav_bytes(cfg, &wav).map_err(|e| match e {
                WinglideError::IoError(_) => format!("{} STT request failed", cfg.provider.as_str()),
                WinglideError::PlatformError(message) if cfg.provider == SttProvider::WindowsSapi => message,
                other => other.to_string(),
            })?,
            None => transcribe_wav_windows_sapi(&wav)?,
        };
        if text.trim().is_empty() {
            Ok(RecordedAudio::Silence)
        } else {
            Ok(RecordedAudio::Transcript(text.trim().to_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_labels_are_unicode_safe_and_bounded() {
        assert_eq!(truncate_menu_label("", 36), "");
        assert_eq!(truncate_menu_label("Mic", 36), "Mic");
        assert_eq!(truncate_menu_label("abcd", 4), "abcd");
        assert_eq!(truncate_menu_label("abcdef", 4), "abc…");
        assert_eq!(truncate_menu_label("abcdef", 1), "…");
        assert_eq!(truncate_menu_label("abcdef", 0), "");
        assert_eq!(truncate_menu_label("麦克风设备", 4), "麦克风…");
        assert_eq!(truncate_menu_label("🎙️设备名称", 4), "🎙️设…");
        let result = truncate_menu_label(&"麦".repeat(80), 36);
        assert_eq!(result.chars().count(), 36);
        assert!(result.ends_with('…'));
    }

    #[test]
    fn tray_menu_labels_escape_win32_mnemonics() {
        assert_eq!(escape_menu_label("USB & Audio"), "USB && Audio");
        assert_eq!(escape_menu_label("A&&B"), "A&&&&B");
        assert_eq!(device_menu_label("Mic\t&\nSpeaker"), "Mic && Speaker");
        let label = device_menu_label(&format!("{}&XYZ", "a".repeat(34)));
        assert_eq!(label, format!("{}&&…", "a".repeat(34)));
    }

    #[test]
    fn orb_preferences_round_trip_empty_and_populated() {
        let empty = OrbPrefs::default();
        assert_eq!(serde_json::from_str::<OrbPrefs>("{}").unwrap(), empty);
        use OrbBrainPreference::*;
        let legacy: OrbPrefs = serde_json::from_str(r#"{"mic_device_id":"mic","theme":"dark"}"#).unwrap();
        assert_eq!(legacy.brain, Auto);
        assert_eq!(legacy.mic_device_id.as_deref(), Some("mic"));
        assert_eq!(legacy.theme.as_deref(), Some("dark"));
        for (brain, name) in [(Auto,"auto"), (FastLoop,"fast_loop"), (CodexCli,"codex_cli"),
            (ClaudeCli,"claude_cli"), (SteerOnly,"steer_only")] {
            let value = serde_json::to_value(OrbPrefs { brain, ..legacy.clone() }).unwrap();
            assert_eq!(value["brain"], name);
            assert_eq!(serde_json::from_value::<OrbPrefs>(value).unwrap().brain, brain);
        }
        for prefs in [empty, OrbPrefs {
            mic_device_id: Some("{capture-endpoint-α}".into()), theme: Some("dark".into()),
            brain: OrbBrainPreference::FastLoop,
        }] {
            let encoded = serde_json::to_string(&prefs).unwrap();
            let restored: OrbPrefs = serde_json::from_str(&encoded).unwrap();
            assert_eq!(restored.normalized(), prefs);
        }
    }

    #[test]
    fn orb_preferences_discard_only_invalid_ids() {
        for id in ["", "   ", "mic\0other"] {
            let json = serde_json::json!({"mic_device_id": id, "theme": "light", "brain":"steer_only"});
            let prefs = serde_json::from_value::<OrbPrefs>(json).unwrap().normalized();
            assert_eq!(prefs.mic_device_id, None);
            assert_eq!(prefs.brain, OrbBrainPreference::SteerOnly);
            assert_eq!(prefs.theme.as_deref(), Some("light"));
        }
    }

    #[test]
    fn orb_theme_precedence_preserves_explicit_cli_overrides() {
        use GlassThemePreference::{Auto, Dark, Light};
        let saved = OrbPrefs { mic_device_id: Some("capture-id".into()), theme: Some("dark".into()), ..Default::default() };
        assert_eq!(initial_theme_preference(Auto, &saved), Dark);
        assert_eq!(initial_theme_preference(Light, &saved), Light);
        let invalid = OrbPrefs { theme: Some("invalid-theme".into()), ..saved };
        assert_eq!(initial_theme_preference(Auto, &invalid), Auto);
        assert_eq!(initial_theme_preference(Light, &invalid), Light);
        assert_eq!(invalid.mic_device_id.as_deref(), Some("capture-id"));
    }

    #[test]
    fn glass_theme_canonical_names_round_trip() {
        use GlassThemePreference::{Auto, Dark, Light};
        for preference in [Auto, Light, Dark] {
            assert_eq!(GlassThemePreference::from_arg(preference.as_str()).unwrap(), preference);
        }
    }

    #[test]
    fn spring_expands_smoothly_and_collapses_critically_without_overshoot() {
        let idle = CapsuleVisualState::IdleDot.target_geometry().0;
        let expanded = CapsuleVisualState::Listening {
            loudness: 0.0, dead_mic_warn: false,
        }.target_geometry().0;
        assert_eq!(idle, 44.0);
        assert_eq!(expanded, 258.0);

        let mut sp = Spring1D::new(idle);
        sp.set_target(expanded);
        let mut max_seen = idle;
        let mut settled = false;
        for _ in 0..120 {
            settled = sp.step(1.0 / 60.0);
            assert!(sp.x.is_finite());
            max_seen = max_seen.max(sp.x);
            if settled {
                break;
            }
        }
        assert!(settled, "expand spring must settle");
        assert!(
            max_seen > expanded && max_seen < expanded + (expanded - idle) * 0.10,
            "subtle <10% organic bloom: {max_seen}"
        );

        sp.set_target(idle);
        let mut min_seen = expanded;
        for _ in 0..120 {
            let done = sp.step(1.0 / 60.0);
            assert!(sp.x.is_finite());
            min_seen = min_seen.min(sp.x);
            if done {
                break;
            }
        }
        assert!(min_seen >= idle - 0.5, "critically damped collapse must never overshoot: {min_seen}");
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
