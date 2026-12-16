//! Event-driven WASAPI hold-to-talk and tap-lock capture, relative loudness tracking,
//! P10 adaptive silence trimming and HTTP or native offline Windows speech recognition.
//!
//! Design invariants:
//! - Zero external audio crates (`cpal`/`hound`) and zero bundled ML weights (`<150 KB` footprint).
//! - Reads the Windows audio device's native mix format (`GetMixFormat`) so Realtek/Bluetooth/RDP
//!   devices never record digital silence from forced format mismatches.
//! - Microphone is opened ONLY while actively speaking and unconditionally stopped in `Drop`.
//! - Relative loudness `L_t = clamp((s_t - b_t)/(s_t + b_t + 1e-5), 0, 1)` works across both 0 dB
//!   studio mics and high-gain headsets without hardcoded dB floors.

use crate::types::{WinglideError, WinglideResult};
use base64::Engine as _;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Target sample rate for compact speech-to-text upload (16 kHz mono 16-bit PCM WAV).
pub const TARGET_STT_SAMPLE_RATE: u32 = 16_000;
/// Maximum single recorded utterance duration to bound RAM (120 seconds).
pub const MAX_UTTERANCE_SECS: usize = 120;
/// Dead-mic signal threshold (`-65 dBFS`, above quiet room thermal floor, catches all-zero streams).
pub const DEAD_MIC_PEAK_THRESHOLD: f32 = 0.00056;
/// Continuous dead-mic duration before surfacing a gentle "Mic muted?" notice.
pub const DEAD_MIC_WARN_SECS: f32 = 3.0;

/// Gain-invariant relative loudness envelope for 60 fps liquid orb animation.
///
/// Tracks a fast-attack / slow-release speech envelope `s_t` against a slow 0.8s ambient baseline
/// `b_t`, emitting `L_t = clamp((s_t - b_t) / (s_t + b_t + 1e-5), 0, 1)`.
#[derive(Debug, Clone)]
pub struct LoudnessTracker {
    fast: f32,
    baseline: f32,
    initialized: bool,
}

impl Default for LoudnessTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl LoudnessTracker {
    pub fn new() -> Self {
        Self {
            fast: 0.0,
            baseline: 0.0,
            initialized: false,
        }
    }

    pub fn update(&mut self, rms: f32, dt_secs: f32) -> f32 {
        if !rms.is_finite() || !dt_secs.is_finite() { return 0.0; }
        let e = rms.max(0.0);
        let dt = dt_secs.clamp(0.001, 0.25);
        if !self.initialized {
            self.fast = e;
            self.baseline = e;
            self.initialized = true;
            return 0.0;
        }
        let tau_s = if e > self.fast { 0.03 } else { 0.16 };
        let alpha_s = 1.0 - (-dt / tau_s).exp();
        self.fast += alpha_s * (e - self.fast);

        let alpha_b = 1.0 - (-dt / 0.80).exp();
        self.baseline += alpha_b * (e - self.baseline);

        ((self.fast - self.baseline) / (self.fast + self.baseline + 1e-5)).clamp(0.0, 1.0)
    }
}

/// Detects muted or unauthorized microphones cleanly without false-alarming quiet rooms.
#[derive(Debug, Clone)]
pub struct SignalWatch {
    silent_secs: f32,
    ever_heard: bool,
}

impl Default for SignalWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalWatch {
    pub fn new() -> Self {
        Self {
            silent_secs: 0.0,
            ever_heard: false,
        }
    }

    /// Returns `true` when the microphone appears muted/dead (`peak < -65 dBFS` for >= 3.0s).
    pub fn observe(&mut self, peak: f32, dt_secs: f32) -> bool {
        if !peak.is_finite() || !dt_secs.is_finite() { return false; }
        if peak >= DEAD_MIC_PEAK_THRESHOLD {
            self.ever_heard = true;
            self.silent_secs = 0.0;
            return false;
        }
        if self.ever_heard {
            return false;
        }
        self.silent_secs += dt_secs.max(0.0);
        self.silent_secs >= DEAD_MIC_WARN_SECS
    }
}

pub const HOLD_TO_TALK_THRESHOLD_MS: u64 = 280;

/// Zero-hook hold-to-talk and hands-free lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerState {
    Idle,
    PendingHoldOrTap { pressed_at: Instant },
    HandsFreeLocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerAction {
    None,
    StartListening,
    CommitAndStop,
    Cancel,
}

#[derive(Debug, Clone)]
pub struct DualModeTrigger {
    state: TriggerState,
}

impl Default for DualModeTrigger {
    fn default() -> Self {
        Self::new()
    }
}

impl DualModeTrigger {
    pub fn new() -> Self {
        Self {
            state: TriggerState::Idle,
        }
    }

    pub fn state(&self) -> TriggerState {
        self.state
    }

    pub fn on_hotkey_press_at(&mut self, now: Instant) -> TriggerAction {
        match self.state {
            TriggerState::Idle => {
                self.state = TriggerState::PendingHoldOrTap { pressed_at: now };
                TriggerAction::StartListening
            }
            TriggerState::PendingHoldOrTap { .. } => TriggerAction::None,
            TriggerState::HandsFreeLocked => self.on_tray_toggle(),
        }
    }

    pub fn on_hotkey_release_at(&mut self, now: Instant) -> TriggerAction {
        let TriggerState::PendingHoldOrTap { pressed_at } = self.state else {
            return TriggerAction::None;
        };
        if now.saturating_duration_since(pressed_at) >= Duration::from_millis(HOLD_TO_TALK_THRESHOLD_MS) {
            self.state = TriggerState::Idle;
            TriggerAction::CommitAndStop
        } else {
            self.state = TriggerState::HandsFreeLocked;
            TriggerAction::None
        }
    }

    pub fn on_tray_toggle(&mut self) -> TriggerAction {
        if self.state == TriggerState::Idle {
            self.state = TriggerState::HandsFreeLocked;
            TriggerAction::StartListening
        } else {
            self.state = TriggerState::Idle;
            TriggerAction::CommitAndStop
        }
    }

    pub fn on_cancel(&mut self) -> TriggerAction {
        if self.state != TriggerState::Idle {
            self.state = TriggerState::Idle;
            TriggerAction::Cancel
        } else {
            TriggerAction::None
        }
    }
}

/// Resample mono `f32` samples from `src_rate` to `16 kHz`.
/// Uses exact `[1, 2, 1]/4` anti-aliasing decimation for the 90%+ common 48 kHz desktop mix rate,
/// and clean linear interpolation for arbitrary device sample rates (e.g. 44.1 kHz, 16 kHz, 96 kHz).
pub fn resample_to_16k_mono(samples: &[f32], src_rate: u32) -> Vec<f32> {
    if samples.is_empty() || src_rate == 0 {
        return Vec::new();
    }
    if src_rate == TARGET_STT_SAMPLE_RATE {
        return samples.to_vec();
    }
    if src_rate == 48_000 {
        let out_len = samples.len() / 3;
        let mut out = Vec::with_capacity(out_len);
        for n in 0..out_len {
            let c = n * 3;
            let prev = if c > 0 { samples[c - 1] } else { samples[c] };
            let cur = samples[c];
            let next = samples.get(c + 1).copied().unwrap_or(cur);
            out.push(0.25 * prev + 0.5 * cur + 0.25 * next);
        }
        return out;
    }
    let ratio = src_rate as f64 / TARGET_STT_SAMPLE_RATE as f64;
    let out_len = ((samples.len() as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for n in 0..out_len {
        let pos = (n as f64) * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = samples[idx.min(samples.len() - 1)];
        let b = samples[(idx + 1).min(samples.len() - 1)];
        out.push(a + (b - a) * frac);
    }
    out
}

/// Zero-weight P10 adaptive silence trimmer (eliminates Whisper silence hallucinations & shrinks
/// uploads 3-6x while preserving 300ms leading / 450ms trailing natural speech margins).
///
/// Returns `None` when fewer than 8 active 30ms frames (`240ms`) exceed the adaptive threshold
/// `tau = clamp(3.0 * P10, 0.0015, 0.020)`.
pub fn trim_silence_p10(samples_16k: &[f32]) -> Option<Vec<f32>> {
    const FRAME_SAMPLES: usize = 480; // 30ms at 16 kHz
    const MIN_SPEECH_FRAMES: usize = 8; // 240ms
    const LEAD_MARGIN_FRAMES: usize = 10; // 300ms
    const TRAIL_MARGIN_FRAMES: usize = 15; // 450ms

    let num_frames = samples_16k.len() / FRAME_SAMPLES;
    if num_frames < MIN_SPEECH_FRAMES {
        return None;
    }
    let mut rms_frames = Vec::with_capacity(num_frames);
    for k in 0..num_frames {
        let frame = &samples_16k[k * FRAME_SAMPLES..(k + 1) * FRAME_SAMPLES];
        let sq: f32 = frame.iter().map(|&x| x * x).sum();
        if !sq.is_finite() { return None; }
        rms_frames.push((sq / FRAME_SAMPLES as f32).sqrt());
    }
    let mut sorted = rms_frames.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let p10_idx = ((sorted.len() as f32 * 0.10).floor() as usize).min(sorted.len() - 1);
    // Cap ambient noise floor at 0.0035 so tight Push-to-Talk speech with <10% dead air on a
    // 0 dB studio mic (RMS ~0.012) is never raised into the silence-rejection threshold.
    let noise_floor = sorted[p10_idx].min(0.0035);
    let tau = (3.0 * noise_floor).clamp(0.0015, 0.0105);

    let mut active_count = 0usize;
    let mut first_active: Option<usize> = None;
    let mut last_active: usize = 0;
    for (k, &r) in rms_frames.iter().enumerate() {
        if r > tau {
            active_count += 1;
            if first_active.is_none() {
                first_active = Some(k);
            }
            last_active = k;
        }
    }
    if active_count < MIN_SPEECH_FRAMES {
        return None;
    }
    let start_frame = first_active.unwrap().saturating_sub(LEAD_MARGIN_FRAMES);
    let end_frame = (last_active + 1 + TRAIL_MARGIN_FRAMES).min(num_frames);
    let start_idx = start_frame * FRAME_SAMPLES;
    let end_idx = (end_frame * FRAME_SAMPLES).min(samples_16k.len());
    Some(samples_16k[start_idx..end_idx].to_vec())
}

/// 20-line pure-Rust 44-byte RIFF/WAV encoder (16 kHz, mono, 16-bit signed PCM).
pub fn encode_wav_pcm16_mono(samples_16k: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples_16k.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * 2;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes()); // Block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples_16k {
        let s = if s.is_finite() { s } else { 0.0 };
        let clamped = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        wav.extend_from_slice(&clamped.to_le_bytes());
    }
    wav
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttProvider {
    OpenAiCompat,
    Groq,
    Gemini,
    WindowsSapi,
}

impl SttProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAiCompat => "openai_compat",
            Self::Groq => "groq",
            Self::Gemini => "gemini",
            Self::WindowsSapi => "windows_sapi",
        }
    }
}

#[derive(Clone)]
pub struct SttConfig {
    pub provider: SttProvider,
    pub endpoint_url: String,
    pub api_key: String,
    pub model: String,
}

impl std::fmt::Debug for SttConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = if self.api_key.is_empty() { "" } else { "[REDACTED]" };
        f.debug_struct("SttConfig")
            .field("provider", &self.provider)
            .field("api_key", &key)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl SttConfig {
    /// `WINGLIDE_STT_PROVIDER=windows` forces offline recognition. Otherwise prefer:
    /// 1. `WINGLIDE_STT_URL` (local zero-cloud `whisper-server`/`speaches` or custom OpenAI-compat)
    /// 2. `GROQ_API_KEY` (`whisper-large-v3-turbo`, ~300ms latency)
    /// 3. `OPENAI_API_KEY` (`gpt-4o-mini-transcribe`)
    /// 4. `GEMINI_API_KEY` (`gemini-3.5-flash-lite` inline audio)
    pub fn from_env() -> WinglideResult<Option<Self>> {
        Self::resolve(|k| std::env::var(k).ok())
    }

    fn resolve(env: impl Fn(&str) -> Option<String>) -> WinglideResult<Option<Self>> {
        let local_only = crate::byok_client::local_only_enabled(env("WINGLIDE_LOCAL_ONLY").as_deref());
        let nonempty = |k: &str| {
            env(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        if nonempty("WINGLIDE_STT_PROVIDER").is_some_and(|s| s.eq_ignore_ascii_case("windows")) {
            return Ok(Some(Self {
                provider: SttProvider::WindowsSapi,
                endpoint_url: String::new(), api_key: String::new(), model: String::new(),
            }));
        }
        let model = |default: &str| nonempty("WINGLIDE_STT_MODEL").unwrap_or_else(|| default.into());
        let endpoint = |url: &str| {
            let base = url.trim().trim_end_matches('/');
            if base.ends_with("/audio/transcriptions") {
                base.to_owned()
            } else if base.ends_with("/v1") {
                format!("{base}/audio/transcriptions")
            } else {
                format!("{base}/v1/audio/transcriptions")
            }
        };
        if let Some(url) = nonempty("WINGLIDE_STT_URL") {
            let endpoint_url = endpoint(&url);
            if local_only && !crate::byok_client::is_loopback_url(&endpoint_url) {
                return Err(WinglideError::VisionError(
                    "WINGLIDE_LOCAL_ONLY requires a loopback WINGLIDE_STT_URL".into(),
                ));
            }
            // Never leak `OPENAI_API_KEY` to custom/local `WINGLIDE_STT_URL` endpoints.
            return Ok(Some(Self {
                provider: SttProvider::OpenAiCompat,
                endpoint_url,
                api_key: nonempty("WINGLIDE_STT_API_KEY").unwrap_or_default(),
                model: model("whisper-1"),
            }));
        }
        if local_only {
            return Ok(None);
        }
        if let Some(key) = nonempty("GROQ_API_KEY") {
            return Ok(Some(Self {
                provider: SttProvider::Groq,
                endpoint_url: "https://api.groq.com/openai/v1/audio/transcriptions".into(),
                api_key: key.trim().into(),
                model: model("whisper-large-v3-turbo"),
            }));
        }
        if let Some(key) = nonempty("OPENAI_API_KEY") {
            let base = nonempty("OPENAI_BASE_URL").unwrap_or_else(|| "https://api.openai.com/v1".into());
            let endpoint_url = endpoint(&base);
            let api_key = if crate::byok_client::is_loopback_url(&endpoint_url) {
                String::new()
            } else {
                key.trim().into()
            };
            return Ok(Some(Self {
                provider: SttProvider::OpenAiCompat,
                endpoint_url,
                api_key,
                model: model("gpt-4o-mini-transcribe"),
            }));
        }
        if let Some(key) = nonempty("GEMINI_API_KEY") {
            let model = model("gemini-3.5-flash-lite");
            crate::byok_client::validate_gemini_model_id(&model)?;
            return Ok(Some(Self {
                provider: SttProvider::Gemini,
                endpoint_url: format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"),
                api_key: key,
                model,
            }));
        }
        Ok(None)
    }
}

fn shared_stt_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .redirects(0)
            .timeout_connect(Duration::from_secs(15))
            // Exceeds MAX_UTTERANCE_SECS (120s) + slow local CPU whisper-server latency.
            .timeout_read(Duration::from_secs(300))
            .timeout_write(Duration::from_secs(60))
            .build()
    })
}

/// Transcribe a compact 16 kHz mono WAV via native Windows Speech or the configured HTTP endpoint.
pub fn transcribe_wav_bytes(cfg: &SttConfig, wav_bytes: &[u8]) -> WinglideResult<String> {
    match cfg.provider {
        SttProvider::WindowsSapi => transcribe_wav_windows_sapi(wav_bytes)
            .map_err(WinglideError::PlatformError),
        SttProvider::OpenAiCompat | SttProvider::Groq => {
            let agent = shared_stt_agent();
            let boundary = format!("----WinGlideAudioBoundary{}", crate::types::now_epoch_ms());
            let mut body = Vec::with_capacity(wav_bytes.len() + 512);
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{}\r\n",
                    cfg.model
                )
                .as_bytes(),
            );
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\njson\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(wav_bytes);
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

            let mut req = agent
                .post(&cfg.endpoint_url)
                .set("Content-Type", &format!("multipart/form-data; boundary={boundary}"));
            if !cfg.api_key.is_empty() {
                req = req.set("Authorization", &format!("Bearer {}", cfg.api_key));
            }
            let resp = req.send_bytes(&body).map_err(|e| {
                WinglideError::IoError(format!("STT request failed ({}): {e}", cfg.provider.as_str()))
            })?;
            if resp.status() >= 300 {
                return Err(WinglideError::VisionError(format!("unexpected STT HTTP status {}", resp.status())));
            }
            let val: Value = resp.into_json().map_err(|e| {
                WinglideError::SerializationError(format!("parse STT JSON: {e}"))
            })?;
            let text = val
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    WinglideError::SerializationError(
                        "STT response JSON missing string 'text' field".into(),
                    )
                })?;
            Ok(text.trim().to_string())
        }
        SttProvider::Gemini => {
            let agent = shared_stt_agent();
            let b64 = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
            let payload = serde_json::json!({
                "contents": [{
                    "role": "user",
                    "parts": [
                        { "text": "Transcribe the user's spoken desktop command verbatim. Output ONLY the plain transcript text with no quotes or explanation." },
                        { "inlineData": { "mimeType": "audio/wav", "data": b64 } }
                    ]
                }],
                "generationConfig": { "temperature": 0.0 }
            });
            let resp = agent
                .post(&cfg.endpoint_url)
                .set("x-goog-api-key", &cfg.api_key)
                .send_json(payload)
                .map_err(|e| WinglideError::IoError(format!("Gemini STT failed: {e}")))?;
            if resp.status() >= 300 {
                return Err(WinglideError::VisionError(format!(
                    "unexpected Gemini STT HTTP status {}",
                    resp.status()
                )));
            }
            let val: Value = resp.into_json().map_err(|e| {
                WinglideError::SerializationError(format!("parse Gemini STT JSON: {e}"))
            })?;
            let text = val
                .pointer("/candidates/0/content/parts/0/text")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    WinglideError::SerializationError(
                        "Gemini STT response JSON missing candidates[0].content.parts[0].text"
                            .into(),
                    )
                })?;
            Ok(text.trim().to_string())
        }
    }
}

#[cfg(not(windows))]
pub fn transcribe_wav_windows_sapi(_: &[u8]) -> Result<String, String> {
    Err("Windows Speech requires Windows".into())
}

#[cfg(windows)]
pub use win_sapi::transcribe_wav_windows_sapi;

#[cfg(windows)]
struct TaskMemString(windows::core::PWSTR);

#[cfg(windows)]
impl Drop for TaskMemString {
    fn drop(&mut self) {
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(self.0.as_ptr().cast())) };
    }
}

#[cfg(windows)]
mod win_sapi {
    use super::{Duration, Instant, TaskMemString};
    use std::{fs::OpenOptions, io::Write, os::windows::ffi::OsStrExt, path::PathBuf};
    use windows::core::{Error, Interface, IUnknown, HRESULT, PCWSTR, PWSTR};
    use windows::Win32::{Foundation::RPC_S_CALLPENDING, Media::Speech::*, System::Com::*};

    struct CoUninitGuard;
    impl Drop for CoUninitGuard {
        fn drop(&mut self) { unsafe { CoUninitialize() } }
    }

    struct TempWavGuard(PathBuf);
    impl Drop for TempWavGuard {
        fn drop(&mut self) {
            if let Err(e) = std::fs::remove_file(&self.0) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("Temporary speech audio cleanup failed: {e}");
                }
            }
        }
    }

    const NO_PACK: &str = "No Windows Speech pack · set GROQ_API_KEY or WINGLIDE_STT_URL";
    fn speech_error(e: Error) -> String { format!("Windows Speech: {e}") }
    fn recognizer_error(e: Error) -> String {
        match e.code().0 as u32 {
            0x8004503a | 0x80045077 | 0x80040154 | 0x80070002 | 0x80070003 => NO_PACK.into(),
            _ => speech_error(e),
        }
    }

    pub fn transcribe_wav_windows_sapi(wav_bytes: &[u8]) -> Result<String, String> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().map_err(speech_error)?;
            let _com = CoUninitGuard;
            let id = CoCreateGuid().map_err(speech_error)?;
            let path = std::env::temp_dir().join(format!("winglide-speech-{id:?}.wav"));
            let mut file = OpenOptions::new().write(true).create_new(true).open(&path)
                .map_err(|e| format!("Create temporary speech audio: {e}"))?;
            let wav = TempWavGuard(path);
            let written = file.write_all(wav_bytes);
            drop(file);
            written.map_err(|e| format!("Write temporary speech audio: {e}"))?;

            let recognizer: ISpRecognizer = CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_INPROC_SERVER)
                .map_err(recognizer_error)?;
            let category: ISpObjectTokenCategory = CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_INPROC_SERVER)
                .map_err(recognizer_error)?;
            category.SetId(SPCAT_RECOGNIZERS, false).map_err(recognizer_error)?;
            let id = TaskMemString(category.GetDefaultTokenId().map_err(recognizer_error)?);
            if id.0.is_null() { return Err(NO_PACK.into()); }
            let token: ISpObjectToken = CoCreateInstance(&SpObjectToken, None, CLSCTX_INPROC_SERVER)
                .map_err(recognizer_error)?;
            token.SetId(PCWSTR::null(), PCWSTR(id.0.as_ptr()), false).map_err(recognizer_error)?;
            recognizer.SetRecognizer(&token).map_err(recognizer_error)?;
            let wide: Vec<_> = wav.0.as_os_str().encode_wide().chain([0]).collect();
            let stream: ISpStream = CoCreateInstance(&SpStream, None, CLSCTX_INPROC_SERVER).map_err(speech_error)?;
            stream.BindToFile(PCWSTR(wide.as_ptr()), SPFM_OPEN_READONLY, None, None, 0).map_err(speech_error)?;
            recognizer.SetInput(&stream, true).map_err(speech_error)?;
            let context = recognizer.CreateRecoContext().map_err(speech_error)?;
            let interest = (1u64 << SPEI_RESERVED1.0) | (1u64 << SPEI_RESERVED2.0)
                | (1u64 << SPEI_RECOGNITION.0) | (1u64 << SPEI_END_SR_STREAM.0);
            context.SetInterest(interest, interest).map_err(speech_error)?;
            context.SetNotifyWin32Event().map_err(speech_error)?;
            let grammar = context.CreateGrammar(1).map_err(speech_error)?;
            grammar.LoadDictation(PCWSTR::null(), SPLO_STATIC).map_err(recognizer_error)?;
            grammar.SetDictationState(SPRS_ACTIVE).map_err(speech_error)?;
            let result = collect_phrases(&context);
            let _ = grammar.SetDictationState(SPRS_INACTIVE);
            let _ = recognizer.SetInput(None, false);
            let _ = stream.Close();
            drop((grammar, context, recognizer, stream, token, category));
            result
        }
    }

    unsafe fn collect_phrases(context: &ISpRecoContext) -> Result<String, String> {
        const TIMEOUT: &str = "Windows Speech timed out";
        let deadline = Instant::now() + Duration::from_secs(15);
        let notify = context.GetNotifyEventHandle();
        let mut phrases = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { return Err(TIMEOUT.into()); }
            let ms = left.as_millis().max(1) as u32;
            match CoWaitForMultipleHandles(COWAIT_DEFAULT.0 as u32, ms, &[notify]) {
                Ok(_) => {}
                Err(e) if e.code() == RPC_S_CALLPENDING => return Err(TIMEOUT.into()),
                Err(e) => return Err(speech_error(e)),
            }
            loop {
                if Instant::now() >= deadline { return Err(TIMEOUT.into()); }
                let mut event = SPEVENT::default();
                let mut fetched = 0;
                context.GetEvents(1, &mut event, &mut fetched).map_err(speech_error)?;
                if fetched == 0 { break; }
                let bits = event._bitfield as u32;
                let id = SPEVENTENUM((bits & 0xffff) as i32);
                if id == SPEI_END_SR_STREAM {
                    HRESULT(event.lParam.0 as i32).ok().map_err(speech_error)?;
                    return Ok(phrases.join(" "));
                }
                // SpClearEvent ownership: consume the transferred reference exactly once.
                let kind = SPEVENTLPARAMTYPE((bits >> 16) as i32);
                let ptr = event.lParam.0 as *mut std::ffi::c_void;
                let object = match kind {
                    SPET_LPARAM_IS_OBJECT | SPET_LPARAM_IS_TOKEN if !ptr.is_null() => Some(IUnknown::from_raw(ptr)),
                    SPET_LPARAM_IS_POINTER | SPET_LPARAM_IS_STRING => { CoTaskMemFree(Some(ptr)); None }
                    _ => None,
                };
                if id != SPEI_RECOGNITION { continue; }
                let object = object.filter(|_| kind == SPET_LPARAM_IS_OBJECT)
                    .ok_or("Windows Speech returned an invalid recognition event")?;
                let phrase: ISpPhrase = object.cast().map_err(speech_error)?;
                let mut text = TaskMemString(PWSTR::null());
                phrase.GetText(0, SPPR_ALL_ELEMENTS.0 as u32, true, &mut text.0, None).map_err(speech_error)?;
                if !text.0.is_null() {
                    let value = text.0.to_string().map_err(|e| format!("Windows Speech text: {e}"))?;
                    if !value.trim().is_empty() { phrases.push(value.trim().to_owned()); }
                }
            }
        }
    }
}

#[cfg(windows)]
type CaptureInitResult = Result<(u32, Option<String>), String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[cfg(any(windows, test))]
fn sort_capture_devices(devices: &mut [CaptureDeviceInfo]) {
    devices.sort_by(|a, b| {
        b.is_default.cmp(&a.is_default)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(any(windows, test))]
pub(crate) fn valid_capture_device_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.contains('\0')
}

#[cfg(windows)]
pub fn list_capture_devices() -> Vec<CaptureDeviceInfo> {
    win_wasapi::list_capture_devices()
}

#[cfg(not(windows))]
pub fn list_capture_devices() -> Vec<CaptureDeviceInfo> {
    Vec::new()
}

#[cfg(windows)]
pub fn capture_device_name_for(device_id: Option<&str>) -> Option<String> {
    win_wasapi::capture_device_name_for(device_id)
}

#[cfg(not(windows))]
pub fn capture_device_name_for(_device_id: Option<&str>) -> Option<String> {
    None
}

/// Live shared-mode WASAPI microphone session.
///
/// Opens the microphone strictly on `start()` and guarantees `IAudioClient::Stop()` in `Drop`.
pub struct MicCaptureHandle {
    device_name: Option<String>,
    stop: Arc<AtomicBool>,
    live_rms_bits: Arc<AtomicU32>,
    live_peak_bits: Arc<AtomicU32>,
    samples: Arc<Mutex<Vec<f32>>>,
    sample_rate: Arc<AtomicU32>,
    worker: Option<std::thread::JoinHandle<()>>,
    started_at: Instant,
}

impl MicCaptureHandle {
    pub fn start() -> WinglideResult<Self> {
        Self::start_for_device(None)
    }

    pub fn start_for_device(device_id: Option<&str>) -> WinglideResult<Self> {
        Self::open_for_device(device_id, Arc::new(AtomicBool::new(false)))
    }

    pub(crate) fn open_for_device(device_id: Option<&str>, stop: Arc<AtomicBool>) -> WinglideResult<Self> {
        let live_rms_bits = Arc::new(AtomicU32::new(0));
        let live_peak_bits = Arc::new(AtomicU32::new(0));
        let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(48_000 * 5)));
        let sample_rate = Arc::new(AtomicU32::new(48_000));

        #[cfg(windows)]
        let (worker, device_name) = {
            let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<CaptureInitResult>(1);
            let stop_t = Arc::clone(&stop);
            let rms_t = Arc::clone(&live_rms_bits);
            let peak_t = Arc::clone(&live_peak_bits);
            let buf_t = Arc::clone(&samples);
            let sr_t = Arc::clone(&sample_rate);
            let preferred_device_id = device_id.filter(|id| valid_capture_device_id(id)).map(str::to_owned);
            let h = std::thread::Builder::new()
                .name("winglide-wasapi-mic".into())
                .spawn(move || {
                    win_wasapi::run_capture_loop(
                        stop_t, rms_t, peak_t, buf_t, sr_t, init_tx, preferred_device_id,
                    );
                })
                .map_err(|e| WinglideError::PlatformError(format!("spawn WASAPI thread: {e}")))?;
            match init_rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok((sr, device_name))) => {
                    sample_rate.store(sr, Ordering::Release);
                    (Some(h), device_name)
                }
                Ok(Err(msg)) => {
                    stop.store(true, Ordering::Release);
                    let _ = h.join();
                    return Err(WinglideError::PlatformError(msg));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    stop.store(true, Ordering::Release);
                    let _ = h.join();
                    return Err(WinglideError::PlatformError(
                        "WASAPI microphone thread exited unexpectedly".into(),
                    ));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // Do NOT call `h.join()` on timeout — a hung Bluetooth/USB audio driver would
                    // freeze the orb message thread forever. Signal stop and detach cleanly.
                    stop.store(true, Ordering::Release);
                    drop(h);
                    return Err(WinglideError::Timeout("WASAPI microphone open timed out".into()));
                }
            }
        };
        #[cfg(not(windows))]
        {
            let _ = (device_id, stop, live_rms_bits, live_peak_bits, samples, sample_rate);
            return Err(WinglideError::PlatformError(
                "WASAPI microphone capture is only supported on Windows".into(),
            ));
        }

        #[cfg(windows)]
        Ok(Self {
            device_name,
            stop,
            live_rms_bits,
            live_peak_bits,
            samples,
            sample_rate,
            worker,
            started_at: Instant::now(),
        })
    }

    pub fn device_name(&self) -> Option<&str> {
        self.device_name.as_deref()
    }

    pub fn live_rms(&self) -> f32 {
        f32::from_bits(self.live_rms_bits.load(Ordering::Acquire))
    }

    pub fn live_peak(&self) -> f32 {
        f32::from_bits(self.live_peak_bits.load(Ordering::Acquire))
    }

    pub fn elapsed_secs(&self) -> f32 {
        self.started_at.elapsed().as_secs_f32()
    }

    /// Stop the microphone immediately and return `(mono_samples, native_sample_rate)`.
    pub fn finish(mut self) -> (Vec<f32>, u32) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        let sr = self.sample_rate.load(Ordering::Acquire);
        let pcm = self
            .samples
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        (pcm, sr)
    }
}

impl Drop for MicCaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[cfg(windows)]
mod win_wasapi {
    use super::*;
    use windows::core::{Interface, BSTR, GUID, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, WAIT_OBJECT_0};
    use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
        IMMEndpoint, DEVICE_STATE_ACTIVE,
        MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00aa00389b71}
    const SUBTYPE_IEEE_FLOAT: [u8; 16] = [
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];

    const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };

    fn capture_device_name(device: &IMMDevice) -> Option<String> {
        unsafe {
            let store = device.OpenPropertyStore(STGM_READ).ok()?;
            let value = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
            let raw = BSTR::try_from(&value).ok()?;
            let name = String::from_utf16(raw.as_wide()).ok()?;
            let name = name.trim();
            (!name.is_empty()).then(|| name.to_owned())
        }
    }

    fn init_query_com() -> windows::core::Result<Option<ComMtaGuard>> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(None);
        }
        hr.ok()?;
        Ok(Some(ComMtaGuard))
    }

    fn endpoint_id(device: &IMMDevice) -> Option<String> {
        unsafe {
            let owned = TaskMemString(device.GetId().ok()?);
            if owned.0.is_null() {
                return None;
            }
            let id = owned.0.to_string().ok()?;
            valid_capture_device_id(&id).then_some(id)
        }
    }

    pub(super) fn list_capture_devices() -> Vec<CaptureDeviceInfo> {
        match enumerate_capture_devices() {
            Ok(devices) => devices,
            Err(e) => {
                eprintln!("WASAPI capture enumeration failed: {e}");
                Vec::new()
            }
        }
    }

    fn enumerate_capture_devices() -> windows::core::Result<Vec<CaptureDeviceInfo>> {
        let _com = init_query_com()?;
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let default_id = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)
                .ok().and_then(|device| endpoint_id(&device));
            let collection = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            let count = collection.GetCount()?;
            let mut devices = Vec::with_capacity(count as usize);
            for index in 0..count {
                let device = match collection.Item(index) {
                    Ok(device) => device,
                    Err(e) => {
                        eprintln!("WASAPI capture endpoint {index}: {e}");
                        continue;
                    }
                };
                let Some(id) = endpoint_id(&device) else { continue };
                let Some(name) = capture_device_name(&device) else { continue };
                devices.push(CaptureDeviceInfo {
                    is_default: default_id.as_deref() == Some(id.as_str()),
                    id,
                    name,
                });
            }
            sort_capture_devices(&mut devices);
            Ok(devices)
        }
    }

    fn preferred_capture_device(
        enumerator: &IMMDeviceEnumerator, device_id: Option<&str>,
    ) -> Option<IMMDevice> {
        let id = device_id.filter(|id| valid_capture_device_id(id))?;
        let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let device = enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()?;
            if device.GetState().ok()? != DEVICE_STATE_ACTIVE {
                return None;
            }
            let endpoint: IMMEndpoint = device.cast().ok()?;
            if endpoint.GetDataFlow().ok()? != eCapture {
                return None;
            }
            Some(device)
        }
    }

    fn resolve_capture_device(
        enumerator: &IMMDeviceEnumerator, device_id: Option<&str>,
    ) -> windows::core::Result<IMMDevice> {
        if let Some(device) = preferred_capture_device(enumerator, device_id) {
            return Ok(device);
        }
        unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }
    }

    pub(super) fn capture_device_name_for(device_id: Option<&str>) -> Option<String> {
        let _com = init_query_com().ok()?;
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = resolve_capture_device(&enumerator, device_id).ok()?;
            capture_device_name(&device)
        }
    }

    struct ComMtaGuard;
    impl Drop for ComMtaGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    struct AudioStopGuard {
        client: IAudioClient,
    }
    impl Drop for AudioStopGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
            }
        }
    }

    pub fn run_capture_loop(
        stop: Arc<AtomicBool>,
        live_rms: Arc<AtomicU32>,
        live_peak: Arc<AtomicU32>,
        samples: Arc<Mutex<Vec<f32>>>,
        sample_rate_out: Arc<AtomicU32>,
        init_tx: std::sync::mpsc::SyncSender<CaptureInitResult>,
        preferred_device_id: Option<String>,
    ) {
        unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                let _ = init_tx.send(Err("WASAPI CoInitializeEx failed".into()));
                return;
            }
            let _com = ComMtaGuard;

            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(e) => e,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("MMDeviceEnumerator: {e}")));
                        return;
                    }
                };
            let device = match resolve_capture_device(&enumerator, preferred_device_id.as_deref()) {
                Ok(d) => d,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("No available capture microphone: {e}")));
                    return;
                }
            };
            let device_name = capture_device_name(&device);
            let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("IAudioClient Activate: {e}")));
                    return;
                }
            };
            let fmt_ptr = match client.GetMixFormat() {
                Ok(p) => p,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("GetMixFormat: {e}")));
                    return;
                }
            };

            let fmt: WAVEFORMATEX = *fmt_ptr;
            let channels = fmt.nChannels.max(1) as usize;
            let sr = fmt.nSamplesPerSec.max(8_000);
            let bits = fmt.wBitsPerSample;
            let bytes_per_sample = (bits as usize) / 8;
            let frame_bytes = fmt.nBlockAlign as usize;
            let is_float = if fmt.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
                true
            } else if fmt.wFormatTag == WAVE_FORMAT_EXTENSIBLE && fmt.cbSize >= 22 {
                // In WAVEFORMATEXTENSIBLE, SubFormat GUID starts at byte offset 24 (18 + 6).
                let raw = std::slice::from_raw_parts(fmt_ptr as *const u8, 40);
                raw[24..40] == SUBTYPE_IEEE_FLOAT
            } else {
                fmt.wFormatTag != WAVE_FORMAT_PCM && bits == 32
            };
            let sample_supported =
                (is_float && bits == 32) || (!is_float && matches!(bits, 16 | 24 | 32));
            let format_valid =
                sample_supported && frame_bytes >= channels.saturating_mul(bytes_per_sample);
            if !format_valid {
                CoTaskMemFree(Some(fmt_ptr as *const _));
                let _ = init_tx.send(Err(format!(
                    "Unsupported WASAPI mix format (channels={channels}, bits={bits}, block_align={frame_bytes})"
                )));
                return;
            }

            let ev = match CreateEventW(None, false, false, None) {
                Ok(h) => h,
                Err(e) => {
                    CoTaskMemFree(Some(fmt_ptr as *const _));
                    let _ = init_tx.send(Err(format!("CreateEventW: {e}")));
                    return;
                }
            };
            // Declare HandleGuard BEFORE AudioStopGuard so Rust drops AudioStopGuard (`Stop()`)
            // and `capture` BEFORE closing `ev`.
            let _ev_guard = HandleGuard(ev);

            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                1_000_000, // 100ms buffer
                0,
                fmt_ptr,
                None,
            );
            CoTaskMemFree(Some(fmt_ptr as *const _));
            if let Err(e) = init_res {
                let _ = init_tx.send(Err(format!("IAudioClient::Initialize: {e}")));
                return;
            }
            if let Err(e) = client.SetEventHandle(ev) {
                let _ = init_tx.send(Err(format!("SetEventHandle: {e}")));
                return;
            }
            let capture: IAudioCaptureClient = match client.GetService() {
                Ok(c) => c,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("GetService(IAudioCaptureClient): {e}")));
                    return;
                }
            };
            if stop.load(Ordering::Acquire) {
                return;
            }
            if let Err(e) = client.Start() {
                let _ = init_tx.send(Err(format!("IAudioClient::Start: {e}")));
                return;
            }
            let _stop_guard = AudioStopGuard { client };
            sample_rate_out.store(sr, Ordering::Release);
            let _ = init_tx.send(Ok((sr, device_name)));

            let max_samples = (sr as usize) * MAX_UTTERANCE_SECS;
            while !stop.load(Ordering::Acquire) {
                let w = WaitForSingleObject(ev, 40);
                if w != WAIT_OBJECT_0 {
                    live_rms.store(0.0f32.to_bits(), Ordering::Release);
                    live_peak.store(0.0f32.to_bits(), Ordering::Release);
                    continue;
                }
                while !stop.load(Ordering::Acquire) {
                    let Ok(pkt_frames) = capture.GetNextPacketSize() else {
                        live_rms.store(0.0f32.to_bits(), Ordering::Release);
                        live_peak.store(0.0f32.to_bits(), Ordering::Release);
                        break;
                    };
                    if pkt_frames == 0 {
                        break;
                    }
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    if capture
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                        .is_err()
                    {
                        live_rms.store(0.0f32.to_bits(), Ordering::Release);
                        live_peak.store(0.0f32.to_bits(), Ordering::Release);
                        break;
                    }
                    let nf = num_frames as usize;
                    if nf == 0 {
                        let _ = capture.ReleaseBuffer(0);
                        break;
                    }
                    let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                    let mut chunk = Vec::with_capacity(nf);
                    let mut sq_sum = 0.0f32;
                    let mut peak = 0.0f32;

                    if silent || data_ptr.is_null() {
                        chunk.resize(nf, 0.0);
                    } else {
                        // Byte-level unaligned decoding via `from_le_bytes` + `nBlockAlign` stride
                        // avoids Rust pointer-alignment UB across arbitrary WASAPI driver buffers.
                        let bytes = std::slice::from_raw_parts(data_ptr, nf * frame_bytes);
                        for frame in bytes.chunks_exact(frame_bytes) {
                            let mut sum = 0.0f32;
                            if is_float && bits == 32 {
                                for ch in 0..channels {
                                    let o = ch * 4;
                                    sum += f32::from_le_bytes([
                                        frame[o],
                                        frame[o + 1],
                                        frame[o + 2],
                                        frame[o + 3],
                                    ]);
                                }
                            } else if bits == 16 {
                                for ch in 0..channels {
                                    let o = ch * 2;
                                    let v = i16::from_le_bytes([frame[o], frame[o + 1]]);
                                    sum += v as f32 / 32768.0;
                                }
                            } else if bits == 32 {
                                for ch in 0..channels {
                                    let o = ch * 4;
                                    let v = i32::from_le_bytes([
                                        frame[o],
                                        frame[o + 1],
                                        frame[o + 2],
                                        frame[o + 3],
                                    ]);
                                    sum += v as f32 / 2_147_483_648.0;
                                }
                            } else if bits == 24 {
                                for ch in 0..channels {
                                    let o = ch * 3;
                                    let raw = ((frame[o] as i32) << 8)
                                        | ((frame[o + 1] as i32) << 16)
                                        | ((frame[o + 2] as i32) << 24);
                                    sum += (raw >> 8) as f32 / 8_388_608.0;
                                }
                            }
                            let mono = sum / (channels as f32);
                            let mono = if mono.is_finite() { mono.clamp(-1.0, 1.0) } else { 0.0 };
                            sq_sum += mono * mono;
                            peak = peak.max(mono.abs());
                            chunk.push(mono);
                        }
                    }

                    let _ = capture.ReleaseBuffer(num_frames);
                    let rms = (sq_sum / nf as f32).sqrt();
                    live_rms.store(rms.to_bits(), Ordering::Release);
                    live_peak.store(peak.to_bits(), Ordering::Release);
                    if let Ok(mut g) = samples.lock() {
                        if g.len() < max_samples {
                            let take = (max_samples - g.len()).min(chunk.len());
                            g.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_stt_policy() {
        let forced = SttConfig::resolve(|k| Some(if k == "WINGLIDE_STT_PROVIDER" {
            "WINDOWS".into()
        } else { "configured".into() })).unwrap().unwrap();
        assert_eq!(forced.provider, SttProvider::WindowsSapi);
        let resolve = |url: Option<&str>| SttConfig::resolve(|k| {
            match k {
                "WINGLIDE_LOCAL_ONLY" => Some("yes"),
                "WINGLIDE_STT_URL" => url,
                "WINGLIDE_STT_API_KEY" | "OPENAI_API_KEY" => Some("dummy-key"),
                _ => None,
            }.map(str::to_owned)
        });
        assert!(resolve(None).unwrap().is_none());
        assert!(resolve(Some("https://example.org")).is_err());
        let cfg = resolve(Some("http://localhost:9000")).unwrap().unwrap();
        assert!(!format!("{cfg:?}").contains("dummy-key"));
    }

    use super::*;

    #[test]
    fn capture_device_order_is_default_first_then_name_then_id() {
        let mut devices = [("b", "USB", false), ("z", "Z Studio", true),
            ("a", "USB", false), ("c", "Analog", false)]
            .map(|(id, name, is_default)| CaptureDeviceInfo {
                id: id.into(), name: name.into(), is_default,
            });
        sort_capture_devices(&mut devices);
        assert_eq!(devices.each_ref().map(|d| d.id.as_str()), ["z", "c", "a", "b"]);
    }

    #[test]
    fn capture_device_ids_reject_empty_and_embedded_nul() {
        assert!(!valid_capture_device_id(""));
        assert!(!valid_capture_device_id("   "));
        assert!(!valid_capture_device_id("capture\0other"));
        assert!(valid_capture_device_id("{capture-endpoint}"));
        assert!(valid_capture_device_id("设备-🎙"));
    }

    #[test]
    fn capture_device_sort_handles_no_default_or_no_devices() {
        let mut empty = Vec::new();
        sort_capture_devices(&mut empty);
        assert!(empty.is_empty());
        let mut devices = [
            CaptureDeviceInfo { id: "2".into(), name: "Studio".into(), is_default: false },
            CaptureDeviceInfo { id: "1".into(), name: "Desk".into(), is_default: false },
        ];
        sort_capture_devices(&mut devices);
        assert_eq!(devices[0].id, "1");
        assert_eq!(devices[1].id, "2");
    }

    #[test]
    fn loudness_tracker_is_gain_invariant_for_0db_studio_mics() {
        let mut quiet_mic = LoudnessTracker::new();
        let mut hot_mic = LoudnessTracker::new();
        for _ in 0..30 {
            quiet_mic.update(0.0008, 0.016);
            hot_mic.update(0.008, 0.016);
        }
        let l_quiet = quiet_mic.update(0.012, 0.016);
        let l_hot = hot_mic.update(0.12, 0.016);
        assert!(l_quiet > 0.35, "0dB mic speech must lift orb: {l_quiet}");
        assert!(
            (l_quiet - l_hot).abs() < 0.08,
            "gain scaling should remain comparable: {l_quiet} vs {l_hot}"
        );
    }

    #[test]
    fn p10_trim_rejects_silence_and_keeps_speech_with_margins() {
        let silence = vec![0.0002f32; 16_000 * 2];
        assert!(trim_silence_p10(&silence).is_none());

        // 2s leading silence + 0.6s speech + 2s trailing silence
        let mut pcm = vec![0.0003f32; 16_000 * 2];
        for i in 0..(16_000 * 6 / 10) {
            pcm.push(0.15 * ((i as f32) * 0.1).sin());
        }
        pcm.extend(std::iter::repeat_n(0.0003f32, 16_000 * 2));
        let trimmed = trim_silence_p10(&pcm).expect("speech must survive trim");
        assert!(trimmed.len() < pcm.len() / 2, "must trim bulk silence");
        // Tight Push-to-Talk speech on a 0 dB studio mic (RMS ~0.012, <10% silence) must survive!
        let mut tight_ptt = vec![0.0002f32; 800]; // 50ms lead
        for i in 0..16_000 {
            tight_ptt.push(0.017 * ((i as f32) * 0.13).sin()); // RMS ~0.012
        }
        tight_ptt.extend(std::iter::repeat_n(0.0002f32, 800)); // 50ms trail
        let kept = trim_silence_p10(&tight_ptt).expect("tight 0dB PTT speech must not be dropped");
        assert!(kept.len() >= 14_000);
    }

    #[test]
    fn resample_48k_and_wav_encoder_produce_valid_riff() {
        let src = vec![0.25f32; 48_000];
        let mono16 = resample_to_16k_mono(&src, 48_000);
        assert_eq!(mono16.len(), 16_000);
        let wav = encode_wav_pcm16_mono(&mono16, TARGET_STT_SAMPLE_RATE);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 16_000 * 2);
    }

    #[test]
    fn signal_watch_alerts_on_3s_dead_mic_and_clears_on_voice() {
        let mut w = SignalWatch::new();
        for _ in 0..180 {
            w.observe(0.0, 0.016);
        }
        assert!(w.observe(0.0, 0.2));
        assert!(!w.observe(0.02, 0.016));
        assert!(!w.observe(0.0, 4.0));
    }

    #[test]
    fn dual_mode_hold() {
        for ms in [280, 281, 1000] {
            let t = Instant::now();
            let mut tr = DualModeTrigger::new();
            assert_eq!(tr.on_hotkey_press_at(t), TriggerAction::StartListening);
            assert_eq!(tr.on_hotkey_press_at(t + Duration::from_millis(100)), TriggerAction::None);
            assert_eq!(tr.state(), TriggerState::PendingHoldOrTap { pressed_at: t });
            assert_eq!(tr.on_hotkey_release_at(t + Duration::from_millis(ms)), TriggerAction::CommitAndStop);
            assert_eq!(tr.state(), TriggerState::Idle);
            assert_eq!(tr.on_hotkey_release_at(t), TriggerAction::None);
        }
    }

    #[test]
    fn dual_mode_tap() {
        let t = Instant::now() + Duration::from_secs(1);
        for ms in [0, 1, 100, 279, -1i32] {
            let mut tr = DualModeTrigger::new();
            tr.on_hotkey_press_at(t);
            let release = t + Duration::from_millis((ms + 1) as u64) - Duration::from_millis(1);
            assert_eq!(tr.on_hotkey_release_at(release), TriggerAction::None);
            assert_eq!(tr.state(), TriggerState::HandsFreeLocked);
            assert_eq!(tr.on_hotkey_press_at(t + Duration::from_secs(1)), TriggerAction::CommitAndStop);
            assert_eq!(tr.on_hotkey_release_at(t), TriggerAction::None);
        }
    }

    #[test]
    fn dual_mode_tray_and_cancel() {
        let mut tr = DualModeTrigger::new();
        let t = Instant::now();
        assert_eq!(tr.on_tray_toggle(), TriggerAction::StartListening);
        assert_eq!(tr.state(), TriggerState::HandsFreeLocked);
        assert_eq!(tr.on_tray_toggle(), TriggerAction::CommitAndStop);
        tr.on_hotkey_press_at(t);
        assert_eq!(tr.on_tray_toggle(), TriggerAction::CommitAndStop);
        assert_eq!(tr.on_hotkey_release_at(t), TriggerAction::None);
        tr.on_hotkey_press_at(t);
        assert_eq!(tr.on_cancel(), TriggerAction::Cancel);
        tr.on_tray_toggle();
        assert_eq!(tr.on_cancel(), TriggerAction::Cancel);
        assert_eq!(tr.state(), TriggerState::Idle);
        assert_eq!(tr.on_cancel(), TriggerAction::None);
    }
}
