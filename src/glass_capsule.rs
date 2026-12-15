//! Luminous White Liquid Frosted Glass Orb & Morphing Capsule (`Windows.UI.Composition` +
//! Direct2D + DirectWrite + Spring Physics + Zero-Hook Push-to-Talk).
//!
//! Aesthetic & engineering invariants:
//! - Default = Luminous Pearl White Liquid Frosted Glass (auto-adapting to Windows Light/Dark
//!   theme via `HKCU\...\Themes\Personalize\AppsUseLightTheme`, never neon dark slop).
//! - Uses official `DWMWA_USE_HOSTBACKDROPBRUSH` + `Windows.UI.Composition` `HostBackdropBrush`
//!   so the floating capsule renders TRUE live frosted glass blur even when unfocused
//!   (`WS_EX_NOACTIVATE`) and morphing with rounded corners.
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
    /// subtle 1px specular top rim, deep charcoal ink, and luminous optical-blue liquid orb.
    pub fn pearl_light() -> Self {
        Self {
            is_light: true,
            glass_top: Rgba8(255, 255, 255, 196),
            glass_bottom: Rgba8(242, 246, 252, 224),
            solid_fallback: Rgba8(248, 250, 253, 244),
            rim_specular: Rgba8(255, 255, 255, 242),
            rim_hairline: Rgba8(15, 23, 42, 28),
            text_primary: Rgba8(17, 24, 39, 255),
            text_secondary: Rgba8(100, 116, 139, 255),
            orb_core: Rgba8(147, 213, 255, 255),
            orb_mid: Rgba8(37, 128, 255, 248),
            orb_outer: Rgba8(29, 78, 216, 225),
            wave_bar: Rgba8(37, 99, 235, 220),
            badge_bg: Rgba8(15, 23, 42, 16),
            badge_text: Rgba8(71, 85, 105, 240),
        }
    }

    /// Refined Warm Frosted Graphite Glass — used strictly when Windows Dark Mode is active or
    /// explicitly requested via `--theme dark`.
    pub fn frosted_dark() -> Self {
        Self {
            is_light: false,
            glass_top: Rgba8(44, 48, 56, 178),
            glass_bottom: Rgba8(28, 31, 38, 212),
            solid_fallback: Rgba8(32, 35, 42, 242),
            rim_specular: Rgba8(255, 255, 255, 58),
            rim_hairline: Rgba8(255, 255, 255, 24),
            text_primary: Rgba8(248, 250, 252, 255),
            text_secondary: Rgba8(156, 163, 175, 255),
            orb_core: Rgba8(186, 230, 253, 255),
            orb_mid: Rgba8(59, 130, 246, 248),
            orb_outer: Rgba8(37, 99, 235, 225),
            wave_bar: Rgba8(147, 197, 253, 230),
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
    let stt = SttConfig::from_env();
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

/// Renders a crisp 1120×640 visual preview showcase PNG of the Luminous White Liquid Frosted
/// Glass Capsule (Idle Dot, Compact Gliding Pill, Listening Orb + 5 Bars, Coach Curved Arrow,
/// and Dark Adaptive Strip) on a bright modern desktop wallpaper so developers and reviewers can
/// visually inspect glass contrast, orb curvature, and typography directly.
pub fn render_capsule_preview_sheet_png(out_path: &Path) -> WinglideResult<()> {
    use tiny_skia::{
        Color, FillRule, GradientStop, LineCap, LinearGradient, Paint, PathBuilder, Pixmap, Point,
        RadialGradient, SpreadMode, Stroke, Transform,
    };

    let w = 1120u32;
    let h = 640u32;
    let mut pm = Pixmap::new(w, h)
        .ok_or_else(|| WinglideError::PlatformError("allocate preview pixmap".into()))?;

    // 1. Bright sunlit macOS/Win11-style soft sky + warm sand wallpaper backdrop (top 440px)
    //    and clean dark desktop backdrop strip (bottom 200px) to prove real frosted contrast.
    if let Some(bg_rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, w as f32, 440.0) {
        let mut p = Paint::default();
        p.shader = LinearGradient::new(
            Point::from_xy(0.0, 0.0),
            Point::from_xy(w as f32, 440.0),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(226, 238, 252, 255)),
                GradientStop::new(0.45, Color::from_rgba8(242, 245, 251, 255)),
                GradientStop::new(0.78, Color::from_rgba8(236, 229, 246, 255)),
                GradientStop::new(1.0, Color::from_rgba8(249, 237, 228, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap();
        pm.fill_rect(bg_rect, &p, Transform::identity(), None);
    }
    // Soft ambient pastel orbs in wallpaper so frosted translucency is visibly perceptible.
    for (cx, cy, rad, col) in [
        (240.0f32, 160.0f32, 180.0f32, Color::from_rgba8(147, 197, 253, 82)),
        (860.0, 190.0, 210.0, Color::from_rgba8(196, 181, 253, 72)),
        (560.0, 350.0, 170.0, Color::from_rgba8(253, 186, 116, 62)),
    ] {
        if let Some(path) = PathBuilder::from_circle(cx, cy, rad) {
            let mut p = Paint { anti_alias: true, ..Default::default() };
            p.shader = RadialGradient::new(
                Point::from_xy(cx, cy),
                Point::from_xy(cx, cy),
                rad,
                vec![
                    GradientStop::new(0.0, col),
                    GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .unwrap();
            pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
        }
    }
    // Subtle mock desktop document window cards behind the light pills
    for (rx, ry, rw, rh) in [(64.0f32, 62.0f32, 430.0f32, 326.0f32), (618.0, 74.0, 438.0, 314.0)] {
        if let Some(p_card) = rounded_rect_path(rx, ry, rw, rh, 16.0) {
            let mut paint = Paint { anti_alias: true, ..Default::default() };
            paint.set_color(Color::from_rgba8(255, 255, 255, 148));
            pm.fill_path(&p_card, &paint, FillRule::Winding, Transform::identity(), None);
            let mut stroke_p = Paint { anti_alias: true, ..Default::default() };
            stroke_p.set_color(Color::from_rgba8(148, 163, 184, 58));
            pm.stroke_path(&p_card, &stroke_p, &Stroke { width: 1.0, ..Default::default() }, Transform::identity(), None);
        }
        // Subtle mock UI window chrome dots + content lines so frosted blur reads immediately
        for (idx, col) in [
            Color::from_rgba8(248, 113, 113, 130),
            Color::from_rgba8(251, 191, 36, 130),
            Color::from_rgba8(74, 222, 128, 130),
        ]
        .iter()
        .enumerate()
        {
            if let Some(dot) = PathBuilder::from_circle(rx + 22.0 + idx as f32 * 15.0, ry + 20.0, 4.2) {
                let mut dp = Paint { anti_alias: true, ..Default::default() };
                dp.set_color(*col);
                pm.fill_path(&dot, &dp, FillRule::Winding, Transform::identity(), None);
            }
        }
        for line_i in 0..4 {
            let lw = [190.0f32, 260.0, 210.0, 150.0][line_i];
            if let Some(bar) = rounded_rect_path(rx + 26.0, ry + 56.0 + line_i as f32 * 22.0, lw, 8.0, 4.0) {
                let mut bp = Paint { anti_alias: true, ..Default::default() };
                bp.set_color(Color::from_rgba8(148, 163, 184, 48));
                pm.fill_path(&bar, &bp, FillRule::Winding, Transform::identity(), None);
            }
        }
    }
    // Dark adaptive strip at bottom (y=440..640)
    if let Some(dark_rect) = tiny_skia::Rect::from_xywh(0.0, 440.0, w as f32, 200.0) {
        let mut p = Paint::default();
        p.shader = LinearGradient::new(
            Point::from_xy(0.0, 440.0),
            Point::from_xy(w as f32, 640.0),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(22, 25, 34, 255)),
                GradientStop::new(1.0, Color::from_rgba8(32, 37, 50, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap();
        pm.fill_rect(dark_rect, &p, Transform::identity(), None);
    }

    let light = GlassPalette::pearl_light();
    let dark = GlassPalette::frosted_dark();

    // Helper: draw one complete Liquid Frosted Glass Capsule onto `pm`
    let draw_capsule = |pm: &mut Pixmap,
                        x: f32,
                        y: f32,
                        cw: f32,
                        ch: f32,
                        pal: GlassPalette,
                        orb_l: f32,
                        orb_t: f32,
                        show_bars: bool,
                        show_dot_only: bool,
                        label: &str,
                        badge: Option<&str>| {
        let r = ch * 0.5;
        // Silky continuous 8-pass ambient drop shadow (zero concentric ring steps)
        for (spread, dy, alpha) in [
            (18.0f32, 13.0f32, 3u8),
            (14.0, 10.0, 4),
            (11.0, 8.0, 5),
            (8.5, 6.0, 6),
            (6.0, 4.5, 7),
            (4.0, 3.0, 7),
            (2.2, 1.8, 8),
            (1.0, 0.8, 6),
        ] {
            if let Some(sp) = rounded_rect_path(
                x - spread * 0.5,
                y + dy - spread * 0.35,
                cw + spread,
                ch + spread * 0.72,
                r + spread * 0.5,
            ) {
                let mut spaint = Paint { anti_alias: true, ..Default::default() };
                let sa = if pal.is_light { alpha } else { alpha.saturating_mul(2) };
                spaint.set_color(Color::from_rgba8(15, 23, 42, sa));
                pm.fill_path(&sp, &spaint, FillRule::Winding, Transform::identity(), None);
            }
        }
        // Top-lit frosted pearl/graphite vertical gradient body
        if let Some(body) = rounded_rect_path(x, y, cw, ch, r) {
            let mut bpaint = Paint { anti_alias: true, ..Default::default() };
            bpaint.shader = LinearGradient::new(
                Point::from_xy(x, y),
                Point::from_xy(x, y + ch),
                vec![
                    GradientStop::new(
                        0.0,
                        Color::from_rgba8(pal.glass_top.0, pal.glass_top.1, pal.glass_top.2, pal.glass_top.3),
                    ),
                    GradientStop::new(
                        1.0,
                        Color::from_rgba8(
                            pal.glass_bottom.0,
                            pal.glass_bottom.1,
                            pal.glass_bottom.2,
                            pal.glass_bottom.3,
                        ),
                    ),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .unwrap();
            pm.fill_path(&body, &bpaint, FillRule::Winding, Transform::identity(), None);

            // Outer hairline + crisp top specular rim
            let mut hpaint = Paint { anti_alias: true, ..Default::default() };
            hpaint.set_color(Color::from_rgba8(
                pal.rim_hairline.0,
                pal.rim_hairline.1,
                pal.rim_hairline.2,
                pal.rim_hairline.3,
            ));
            pm.stroke_path(&body, &hpaint, &Stroke { width: 1.0, ..Default::default() }, Transform::identity(), None);
        }
        if let Some(inner) = rounded_rect_path(x + 1.0, y + 1.0, cw - 2.0, ch - 2.0, (r - 1.0).max(1.0)) {
            let mut rpaint = Paint { anti_alias: true, ..Default::default() };
            rpaint.shader = LinearGradient::new(
                Point::from_xy(x, y),
                Point::from_xy(x, y + ch * 0.65),
                vec![
                    GradientStop::new(
                        0.0,
                        Color::from_rgba8(
                            pal.rim_specular.0,
                            pal.rim_specular.1,
                            pal.rim_specular.2,
                            pal.rim_specular.3,
                        ),
                    ),
                    GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .unwrap();
            pm.stroke_path(&inner, &rpaint, &Stroke { width: 1.25, ..Default::default() }, Transform::identity(), None);
        }

        // Liquid Optical-Blue Glass Jewel Orb
        let orb_r = if show_dot_only { 6.2 } else { ch * 0.30 };
        let ox = if show_dot_only { x + cw * 0.5 } else { x + ch * 0.54 };
        let oy = y + ch * 0.5;
        // Soft luminous aura behind orb
        if let Some(aura) = PathBuilder::from_circle(ox, oy, orb_r * 1.65) {
            let mut ap = Paint { anti_alias: true, ..Default::default() };
            ap.shader = RadialGradient::new(
                Point::from_xy(ox, oy),
                Point::from_xy(ox, oy),
                orb_r * 1.65,
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(59, 130, 246, 76)),
                    GradientStop::new(0.55, Color::from_rgba8(96, 165, 250, 28)),
                    GradientStop::new(1.0, Color::from_rgba8(59, 130, 246, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .unwrap();
            pm.fill_path(&aura, &ap, FillRule::Winding, Transform::identity(), None);
        }
        let pts = liquid_orb_contour(ox, oy, orb_r, orb_l, orb_t, 44);
        if let Some(orb_path) = closed_smooth_path(&pts) {
            let mut op = Paint { anti_alias: true, ..Default::default() };
            op.shader = RadialGradient::new(
                Point::from_xy(ox - orb_r * 0.28, oy - orb_r * 0.32),
                Point::from_xy(ox, oy),
                orb_r * 1.38,
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(pal.orb_core.0, pal.orb_core.1, pal.orb_core.2, 255)),
                    GradientStop::new(0.48, Color::from_rgba8(pal.orb_mid.0, pal.orb_mid.1, pal.orb_mid.2, 248)),
                    GradientStop::new(1.0, Color::from_rgba8(pal.orb_outer.0, pal.orb_outer.1, pal.orb_outer.2, 236)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .unwrap();
            pm.fill_path(&orb_path, &op, FillRule::Winding, Transform::identity(), None);
        }
        // Soft radial top-left optical specular sheen (never a flat hard sticker circle)
        if let Some(spec) = PathBuilder::from_circle(ox - orb_r * 0.26, oy - orb_r * 0.28, orb_r * 0.56) {
            let mut sp = Paint { anti_alias: true, ..Default::default() };
            sp.shader = RadialGradient::new(
                Point::from_xy(ox - orb_r * 0.28, oy - orb_r * 0.30),
                Point::from_xy(ox - orb_r * 0.26, oy - orb_r * 0.28),
                orb_r * 0.56,
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(255, 255, 255, 220)),
                    GradientStop::new(0.45, Color::from_rgba8(224, 242, 254, 110)),
                    GradientStop::new(1.0, Color::from_rgba8(255, 255, 255, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .unwrap();
            pm.fill_path(&spec, &sp, FillRule::Winding, Transform::identity(), None);
        }
        // Bottom-right internal caustic bounce glow (real spherical lens refraction)
        if let Some(caustic) = PathBuilder::from_circle(ox + orb_r * 0.26, oy + orb_r * 0.30, orb_r * 0.48) {
            let mut cp = Paint { anti_alias: true, ..Default::default() };
            cp.shader = RadialGradient::new(
                Point::from_xy(ox + orb_r * 0.26, oy + orb_r * 0.30),
                Point::from_xy(ox + orb_r * 0.26, oy + orb_r * 0.30),
                orb_r * 0.48,
                vec![
                    GradientStop::new(0.0, Color::from_rgba8(186, 230, 253, 128)),
                    GradientStop::new(1.0, Color::from_rgba8(186, 230, 253, 0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
            .unwrap();
            pm.fill_path(&caustic, &cp, FillRule::Winding, Transform::identity(), None);
        }

        // Delicate 5-bar waveform & crisp typography inside Listening / Gliding pills
        if show_bars {
            let bars = waveform_bar_heights(orb_l, orb_t);
            let bx0 = ox + orb_r + 18.0;
            let max_bh = ch * 0.44;
            for (i, &bh_norm) in bars.iter().enumerate() {
                let bh = (max_bh * bh_norm).max(4.0);
                let bx = bx0 + (i as f32) * 7.5;
                let mut pb = PathBuilder::new();
                pb.move_to(bx, oy - bh * 0.5);
                pb.line_to(bx, oy + bh * 0.5);
                if let Some(p) = pb.finish() {
                    let mut bp = Paint { anti_alias: true, ..Default::default() };
                    bp.set_color(Color::from_rgba8(
                        pal.wave_bar.0,
                        pal.wave_bar.1,
                        pal.wave_bar.2,
                        pal.wave_bar.3,
                    ));
                    pm.stroke_path(
                        &p,
                        &bp,
                        &Stroke {
                            width: 3.2,
                            line_cap: LineCap::Round,
                            ..Default::default()
                        },
                        Transform::identity(),
                        None,
                    );
                }
            }
            let tx = bx0 + 48.0;
            let badge_w = 50.0;
            let badge_h = 24.0;
            let bx = x + cw - badge_w - 14.0;
            let by = oy - badge_h * 0.5;
            if let Some(bp) = rounded_rect_path(bx, by, badge_w, badge_h, 12.0) {
                let mut bgp = Paint { anti_alias: true, ..Default::default() };
                bgp.set_color(Color::from_rgba8(pal.badge_bg.0, pal.badge_bg.1, pal.badge_bg.2, pal.badge_bg.3));
                pm.fill_path(&bp, &bgp, FillRule::Winding, Transform::identity(), None);
            }
            draw_preview_text(
                pm,
                label,
                tx as i32,
                (y + 2.0) as i32,
                (bx - tx - 8.0).max(40.0) as i32,
                (ch - 4.0) as i32,
                16,
                pal.text_primary,
                false,
            );
            if let Some(btxt) = badge {
                draw_preview_text(
                    pm,
                    btxt,
                    bx as i32,
                    by as i32,
                    badge_w as i32,
                    badge_h as i32,
                    12,
                    pal.badge_text,
                    true,
                );
            }
        } else if !show_dot_only {
            let tx = ox + orb_r + 14.0;
            if let Some(stop_pill) = rounded_rect_path(x + cw - 34.0, oy - 11.0, 22.0, 22.0, 11.0) {
                let mut sp = Paint { anti_alias: true, ..Default::default() };
                sp.set_color(Color::from_rgba8(pal.badge_bg.0, pal.badge_bg.1, pal.badge_bg.2, pal.badge_bg.3));
                pm.fill_path(&stop_pill, &sp, FillRule::Winding, Transform::identity(), None);
            }
            if let Some(sq) = rounded_rect_path(x + cw - 26.5, oy - 3.5, 7.0, 7.0, 1.5) {
                let mut sp = Paint { anti_alias: true, ..Default::default() };
                sp.set_color(Color::from_rgba8(pal.text_primary.0, pal.text_primary.1, pal.text_primary.2, 210));
                pm.fill_path(&sq, &sp, FillRule::Winding, Transform::identity(), None);
            }
            draw_preview_text(
                pm,
                label,
                tx as i32,
                (y + 2.0) as i32,
                (x + cw - 42.0 - tx).max(40.0) as i32,
                (ch - 4.0) as i32,
                15,
                pal.text_primary,
                false,
            );
        }
    };

    // Row 1 (Light Pearl Glass): Idle Dot, Compact Gliding Pill, Full Listening Voice Pill
    draw_preview_text(&mut pm, "Luminous Pearl White Glass (Default)", 70, 20, 380, 26, 13, Rgba8(71, 85, 105, 220), false);
    draw_capsule(&mut pm, 535.0, 34.0, 50.0, 22.0, light, 0.08, 0.4, false, true, "", None);
    draw_capsule(&mut pm, 462.0, 106.0, 196.0, 40.0, light, 0.32, 1.2, false, false, "Gliding", None);
    draw_capsule(&mut pm, 388.0, 196.0, 344.0, 52.0, light, 0.78, 2.4, true, false, "Listening…", Some("Esc"));

    // Coach Soft-Halo + Self-Avoiding Curved Optical-Blue Arrow with crisp arrowhead (y=292..392)
    if let Some(callout) = rounded_rect_path(430.0, 294.0, 132.0, 32.0, 16.0) {
        let mut cp = Paint { anti_alias: true, ..Default::default() };
        cp.set_color(Color::from_rgba8(255, 255, 255, 236));
        pm.fill_path(&callout, &cp, FillRule::Winding, Transform::identity(), None);
        let mut cb = Paint { anti_alias: true, ..Default::default() };
        cb.set_color(Color::from_rgba8(37, 99, 235, 110));
        pm.stroke_path(&callout, &cb, &Stroke { width: 1.2, ..Default::default() }, Transform::identity(), None);
    }
    draw_preview_text(&mut pm, "Click Export", 430, 294, 132, 32, 13, Rgba8(17, 24, 39, 245), true);

    if let Some(btn) = rounded_rect_path(724.0, 322.0, 152.0, 44.0, 12.0) {
        let mut fill = Paint { anti_alias: true, ..Default::default() };
        fill.set_color(Color::from_rgba8(255, 255, 255, 232));
        pm.fill_path(&btn, &fill, FillRule::Winding, Transform::identity(), None);
        let mut halo = Paint { anti_alias: true, ..Default::default() };
        halo.set_color(Color::from_rgba8(37, 99, 235, 42));
        pm.stroke_path(&btn, &halo, &Stroke { width: 10.0, ..Default::default() }, Transform::identity(), None);
        let mut core = Paint { anti_alias: true, ..Default::default() };
        core.set_color(Color::from_rgba8(37, 99, 235, 225));
        pm.stroke_path(&btn, &core, &Stroke { width: 2.4, ..Default::default() }, Transform::identity(), None);
    }
    draw_preview_text(&mut pm, "Export PDF", 724, 322, 152, 44, 14, Rgba8(30, 41, 59, 240), true);

    let (ax, ay) = (566.0f32, 310.0f32);
    let (cx, cy) = (648.0f32, 296.0f32);
    let (bx, by) = (716.0f32, 342.0f32);
    let (tx, ty) = (bx - cx, by - cy);
    let tlen = (tx * tx + ty * ty).sqrt().max(1.0);
    let (ux, uy) = (tx / tlen, ty / tlen);
    let (px, py) = (-uy, ux);
    let head_len = 13.5f32;
    let head_half_w = 5.4f32;
    let (base_x, base_y) = (bx - ux * head_len, by - uy * head_len);
    let mut arc = PathBuilder::new();
    arc.move_to(ax, ay);
    arc.quad_to(cx, cy, base_x, base_y);
    if let Some(ap) = arc.finish() {
        let mut glow = Paint { anti_alias: true, ..Default::default() };
        glow.set_color(Color::from_rgba8(37, 99, 235, 48));
        pm.stroke_path(&ap, &glow, &Stroke { width: 8.5, line_cap: LineCap::Round, ..Default::default() }, Transform::identity(), None);
        let mut line = Paint { anti_alias: true, ..Default::default() };
        line.set_color(Color::from_rgba8(37, 99, 235, 238));
        pm.stroke_path(&ap, &line, &Stroke { width: 3.0, line_cap: LineCap::Round, ..Default::default() }, Transform::identity(), None);
    }
    let mut head = PathBuilder::new();
    head.move_to(bx, by);
    head.line_to(base_x + px * head_half_w, base_y + py * head_half_w);
    head.line_to(base_x - px * head_half_w, base_y - py * head_half_w);
    head.close();
    if let Some(hp) = head.finish() {
        let mut hp_paint = Paint { anti_alias: true, ..Default::default() };
        hp_paint.set_color(Color::from_rgba8(37, 99, 235, 242));
        pm.fill_path(&hp, &hp_paint, FillRule::Winding, Transform::identity(), None);
    }

    // Row 2 (Dark Adaptive Strip): Compact Gliding + Full Listening in Frosted Graphite
    draw_preview_text(&mut pm, "Auto-Adaptive Dark Mode (Windows Dark Theme)", 70, 458, 420, 26, 13, Rgba8(148, 163, 184, 210), false);
    draw_capsule(&mut pm, 220.0, 514.0, 196.0, 40.0, dark, 0.30, 1.0, false, false, "Gliding", None);
    draw_capsule(&mut pm, 500.0, 508.0, 344.0, 52.0, dark, 0.72, 2.1, true, false, "Listening…", Some("Esc"));

    pm.save_png(out_path)
        .map_err(|e| WinglideError::IoError(format!("save preview png {}: {e}", out_path.display())))
}

/// Renders crisp anti-aliased Segoe UI text onto `pm` using Win32 GDI alpha masking (no-op on non-Windows).
fn draw_preview_text(
    pm: &mut tiny_skia::Pixmap,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    px_height: i32,
    color: Rgba8,
    center: bool,
) {
    if text.is_empty() || w <= 2 || h <= 2 {
        return;
    }
    #[cfg(windows)]
    unsafe {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
            GdiFlush, SelectObject, SetBkMode, SetTextColor, ANTIALIASED_QUALITY, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
            DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
            FF_SWISS, FW_SEMIBOLD, OUT_TT_PRECIS, TRANSPARENT,
        };
        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(hdc);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(hdc);
            return;
        }
        let old_bmp = SelectObject(hdc, hbmp);
        let slice = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        slice.fill(0);
        let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
        let hfont = CreateFontW(
            -px_height,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(face.as_ptr()),
        );
        let old_font = if !hfont.is_invalid() {
            Some(SelectObject(hdc, hfont))
        } else {
            None
        };
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x00FF_FFFF));
        let mut rc = RECT { left: 0, top: 0, right: w, bottom: h };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let align = if center { DT_CENTER } else { DT_LEFT };
        let _ = DrawTextW(
            hdc,
            &mut wide,
            &mut rc,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        let _ = GdiFlush();
        let pm_w = pm.width() as i32;
        let pm_h = pm.height() as i32;
        let dst = pm.data_mut();
        for sy in 0..h {
            let dy = y + sy;
            if dy < 0 || dy >= pm_h {
                continue;
            }
            for sx in 0..w {
                let dx = x + sx;
                if dx < 0 || dx >= pm_w {
                    continue;
                }
                let src_off = ((sy * w + sx) * 4) as usize;
                let cov = slice[src_off].max(slice[src_off + 1]).max(slice[src_off + 2]);
                if cov == 0 {
                    continue;
                }
                let a = ((cov as u32 * color.3 as u32 + 127) / 255) as f32 / 255.0;
                let inv = 1.0 - a;
                let dst_off = ((dy * pm_w + dx) * 4) as usize;
                let sr = color.0 as f32 * a;
                let sg = color.1 as f32 * a;
                let sb = color.2 as f32 * a;
                dst[dst_off] = (sr + dst[dst_off] as f32 * inv).clamp(0.0, 255.0) as u8;
                dst[dst_off + 1] = (sg + dst[dst_off + 1] as f32 * inv).clamp(0.0, 255.0) as u8;
                dst[dst_off + 2] = (sb + dst[dst_off + 2] as f32 * inv).clamp(0.0, 255.0) as u8;
                dst[dst_off + 3] = (255.0 * a + dst[dst_off + 3] as f32 * inv).clamp(0.0, 255.0) as u8;
            }
        }
        if let Some(of) = old_font {
            SelectObject(hdc, of);
        }
        if !hfont.is_invalid() {
            let _ = DeleteObject(hfont);
        }
        SelectObject(hdc, old_bmp);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(hdc);
    }
    #[cfg(not(windows))]
    {
        let _ = (pm, text, x, y, w, h, px_height, color, center);
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<tiny_skia::Path> {
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.5);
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
        D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP,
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

    fn d2d_color(c: Rgba8) -> D2D1_COLOR_F {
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

            let family = HSTRING::from("Segoe UI Variable");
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
        tint: SpriteVisual,
        content: SpriteVisual,
        surface: CompositionDrawingSurface,
    }

    impl GlassVisualTree {
        unsafe fn new(dev: &CompDevice, hwnd: HWND, pal: GlassPalette, surf_w: u32, surf_h: u32) -> WinglideResult<Self> {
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
            let tint = c.CreateSpriteVisual().map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let _ = tint.SetRelativeSizeAdjustment(full);
            let content = c.CreateSpriteVisual().map_err(|e| WinglideError::PlatformError(e.to_string()))?;
            let _ = content.SetSize(Vector2 {
                X: surf_w as f32,
                Y: surf_h as f32,
            });

            if let Ok(kids) = island.Children() {
                let _ = kids.InsertAtTop(&backdrop);
                let _ = kids.InsertAtTop(&tint);
                let _ = kids.InsertAtTop(&content);
            }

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
                tint,
                content,
                surface,
            };
            tree.apply_palette(dev, pal);
            Ok(tree)
        }

        unsafe fn apply_palette(&mut self, dev: &CompDevice, pal: GlassPalette) {
            let c = &dev.compositor;
            if system_transparency_enabled() {
                if let Ok(hb) = c.CreateHostBackdropBrush() {
                    if let Ok(br) = hb.cast::<CompositionBrush>() {
                        let _ = self.backdrop.SetBrush(&br);
                    }
                }
                if let Ok(tb) = c.CreateColorBrushWithColor(ui_color(pal.glass_top)) {
                    if let Ok(br) = tb.cast::<CompositionBrush>() {
                        let _ = self.tint.SetBrush(&br);
                    }
                }
            } else {
                let _ = self.backdrop.SetBrush(None::<&CompositionBrush>);
                if let Ok(tb) = c.CreateColorBrushWithColor(ui_color(pal.solid_fallback)) {
                    if let Ok(br) = tb.cast::<CompositionBrush>() {
                        let _ = self.tint.SetBrush(&br);
                    }
                }
            }
        }

        unsafe fn update_geometry(&self, win_w: f32, cw: f32, ch: f32, radius: f32) {
            let ox = ((win_w - cw) * 0.5).max(0.0);
            let _ = self.island.SetOffset(Vector3 { X: ox, Y: 0.0, Z: 0.0 });
            let _ = self.island.SetSize(Vector2 { X: cw, Y: ch });
            let _ = self.geo.SetSize(Vector2 { X: cw, Y: ch });
            let _ = self.geo.SetCornerRadius(Vector2 { X: radius, Y: radius });
            let _ = self.content.SetSize(Vector2 { X: cw, Y: ch });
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
            let stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: if pal.is_light { 0.24 } else { 0.08 },
                    },
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: if pal.is_light { 0.03 } else { 0.14 },
                    },
                },
            ];
            let rt_grad = ctx.cast::<ID2D1RenderTarget>().ok();
            if let Some(sc) = rt_grad
                .as_ref()
                .and_then(|rt| rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok())
            {
                if let Ok(grad) = ctx.CreateLinearGradientBrush(
                    &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                        startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 },
                        endPoint: D2D_POINT_2F { x: 0.0, y: ch_dip },
                    },
                    None,
                    &sc,
                ) {
                    ctx.FillRoundedRectangle(&body_rr, &grad);
                }
            }
            if let Ok(rim) = ctx.CreateSolidColorBrush(&d2d_color(pal.rim_specular), None) {
                ctx.DrawRoundedRectangle(&body_rr, &rim, 1.15, None);
            }

            // Liquid plasma orb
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
                    (false, (*pulse).clamp(0.15, 0.45), label.clone(), Some("Esc×2"))
                }
                CapsuleVisualState::Notice { label } => {
                    (false, 0.12, label.clone(), None)
                }
            };

            let orb_r = if is_dot { 5.5 } else { ch_dip * 0.28 };
            let ox = if is_dot { cw_dip * 0.5 } else { ch_dip * 0.52 };
            let oy = ch_dip * 0.5;
            let pts = liquid_orb_contour(ox, oy, orb_r, loudness, t, 28);
            if let Ok(path) = build_d2d_closed_path(&dev.d2d_factory, &pts) {
                let orb_stops = [
                    D2D1_GRADIENT_STOP { position: 0.0, color: d2d_color(pal.orb_core) },
                    D2D1_GRADIENT_STOP { position: 0.55, color: d2d_color(pal.orb_mid) },
                    D2D1_GRADIENT_STOP { position: 1.0, color: d2d_color(pal.orb_outer) },
                ];
                if let Some(sc) = rt_grad
                    .as_ref()
                    .and_then(|rt| rt.CreateGradientStopCollection(&orb_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok())
                {
                    if let Ok(rbrush) = ctx.CreateRadialGradientBrush(
                        &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                            center: D2D_POINT_2F { x: ox, y: oy },
                            gradientOriginOffset: D2D_POINT_2F {
                                x: -orb_r * 0.30,
                                y: -orb_r * 0.32,
                            },
                            radiusX: orb_r * 1.25,
                            radiusY: orb_r * 1.25,
                        },
                        None,
                        &sc,
                    ) {
                        ctx.FillGeometry(&path, &rbrush, None);
                    }
                }
            }
            // Soft radial top-left specular sheen + bottom-right caustic refraction (zero flat sticker dot)
            let spec_stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.85 },
                },
                D2D1_GRADIENT_STOP {
                    position: 0.45,
                    color: D2D1_COLOR_F { r: 0.88, g: 0.95, b: 1.0, a: 0.42 },
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.0 },
                },
            ];
            if let Some(sc) = rt_grad
                .as_ref()
                .and_then(|rt| rt.CreateGradientStopCollection(&spec_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok())
            {
                let sx = ox - orb_r * 0.26;
                let sy = oy - orb_r * 0.28;
                let sr = orb_r * 0.54;
                if let Ok(sb) = ctx.CreateRadialGradientBrush(
                    &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                        center: D2D_POINT_2F { x: sx, y: sy },
                        gradientOriginOffset: D2D_POINT_2F { x: 0.0, y: 0.0 },
                        radiusX: sr,
                        radiusY: sr,
                    },
                    None,
                    &sc,
                ) {
                    ctx.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: D2D_POINT_2F { x: sx, y: sy },
                            radiusX: sr,
                            radiusY: sr,
                        },
                        &sb,
                    );
                }
            }
            let caustic_stops = [
                D2D1_GRADIENT_STOP {
                    position: 0.0,
                    color: D2D1_COLOR_F { r: 0.73, g: 0.90, b: 0.99, a: 0.50 },
                },
                D2D1_GRADIENT_STOP {
                    position: 1.0,
                    color: D2D1_COLOR_F { r: 0.73, g: 0.90, b: 0.99, a: 0.0 },
                },
            ];
            if let Some(sc) = rt_grad
                .as_ref()
                .and_then(|rt| rt.CreateGradientStopCollection(&caustic_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok())
            {
                let cx = ox + orb_r * 0.26;
                let cy = oy + orb_r * 0.30;
                let cr = orb_r * 0.46;
                if let Ok(cb) = ctx.CreateRadialGradientBrush(
                    &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                        center: D2D_POINT_2F { x: cx, y: cy },
                        gradientOriginOffset: D2D_POINT_2F { x: 0.0, y: 0.0 },
                        radiusX: cr,
                        radiusY: cr,
                    },
                    None,
                    &sc,
                ) {
                    ctx.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: D2D_POINT_2F { x: cx, y: cy },
                            radiusX: cr,
                            radiusY: cr,
                        },
                        &cb,
                    );
                }
            }

            if !is_dot {
                let mut text_x = ox + orb_r + 12.0;
                if matches!(state, CapsuleVisualState::Listening { .. }) {
                    let bars = waveform_bar_heights(loudness, t);
                    if let (Ok(wbrush), Ok(style)) = (
                        ctx.CreateSolidColorBrush(&d2d_color(pal.wave_bar), None),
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
                            let bh = (max_h * bh_n).max(3.5);
                            let bx = text_x + (i as f32) * 6.5;
                            ctx.DrawLine(
                                D2D_POINT_2F { x: bx, y: oy - bh * 0.5 },
                                D2D_POINT_2F { x: bx, y: oy + bh * 0.5 },
                                &wbrush,
                                2.8,
                                &style,
                            );
                        }
                    }
                    text_x += 42.0;
                }

                let badge_w = if badge.is_some() { 52.0 } else { 12.0 };
                let text_right = (cw_dip - badge_w - 14.0).max(text_x + 20.0);
                if let Ok(tbrush) = ctx.CreateSolidColorBrush(&d2d_color(pal.text_primary), None) {
                    let wide = to_wide(&label);
                    let slice = &wide[..wide.len().saturating_sub(1)];
                    ctx.DrawText(
                        slice,
                        &dev.text_primary_fmt,
                        &D2D_RECT_F {
                            left: text_x,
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
                    let bx = cw_dip - badge_w - 10.0;
                    let by = (ch_dip - 22.0) * 0.5;
                    if let Ok(bb) = ctx.CreateSolidColorBrush(&d2d_color(pal.badge_bg), None) {
                        ctx.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT {
                                rect: D2D_RECT_F {
                                    left: bx,
                                    top: by,
                                    right: bx + badge_w,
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
                                right: bx + badge_w,
                                bottom: by + 22.0,
                            },
                            &bt,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                }
            }

            let _ = interop.EndDraw();
            true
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
                    (mi.rcWork.right - mi.rcWork.left).max(640),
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
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                (&on as *const BOOL).cast(),
                std::mem::size_of::<BOOL>() as u32,
            );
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
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                wx + (ww - win_w_px) / 2,
                wy + (12.0 * dpi_scale).round() as i32,
                win_w_px,
                win_h_px,
                SWP_NOACTIVATE,
            );

            let dev = CompDevice::new()?;
            let mut palette = GlassPalette::resolve(theme_pref);
            let mut tree = GlassVisualTree::new(
                &dev,
                hwnd,
                palette,
                win_w_px as u32,
                win_h_px as u32,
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
            tree.update_geometry(win_w_px as f32, iw * dpi_scale, ih * dpi_scale, ir * dpi_scale);
            tree.paint(&dev, palette, dpi_scale, iw, ih, &state, 0.0);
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
            let t0 = Instant::now();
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
                    palette = GlassPalette::resolve(theme_pref);
                    tree.apply_palette(&dev, palette);
                    let _ = tree.paint(
                        &dev,
                        palette,
                        dpi_scale,
                        sp_w.x,
                        sp_h.x,
                        &state,
                        t0.elapsed().as_secs_f32(),
                    );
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
                                    let _ = SetTimer(hwnd, TIMER_ANIM_ID, 16, None);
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
                    let dt = last_tick.elapsed().as_secs_f32().clamp(0.001, 0.1);
                    last_tick = Instant::now();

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
                    let settled = sp_w.step(dt) & sp_h.step(dt) & sp_r.step(dt);

                    let t = t0.elapsed().as_secs_f32();
                    tree.update_geometry(
                        win_w_px as f32,
                        sp_w.x * dpi_scale,
                        sp_h.x * dpi_scale,
                        sp_r.x * dpi_scale,
                    );
                    let _ = tree.paint(&dev, palette, dpi_scale, sp_w.x, sp_h.x, &state, t);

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
    }
}
