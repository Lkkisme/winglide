#![forbid(unsafe_code)]
//! Standard official BYOK & local-Ollama vision fast-loop client over `ureq` persistent TLS.
//!
//! Supported providers (all configured explicitly via standard environment variables or options):
//! - **OpenAI-compatible** (`OPENAI_API_KEY` / `WINGLIDE_API_KEY` + optional `OPENAI_BASE_URL` /
//!   `WINGLIDE_BASE_URL` — works with OpenAI, OpenRouter, DeepSeek, DashScope, vLLM, LM Studio)
//! - **Local Ollama** (`OLLAMA_HOST`, default `http://127.0.0.1:11434/v1/chat/completions` — 100%
//!   zero-cloud local inference)
//! - **Anthropic Messages API** (`ANTHROPIC_API_KEY`)
//! - **Google Gemini API** (`GEMINI_API_KEY`)
//!
//! Zero undocumented consumer OAuth endpoints, zero bundled telemetry, zero heavy async runtimes.

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::types::{now_epoch_ms, WinglideError, WinglideResult};

pub const FAST_LOOP_MICRO_EPOCH_TURNS: usize = 5;

pub const FAST_LOOP_SYSTEM_PROMPT: &str = r#"You are a fast, precise Windows desktop automation controller.
Respond with ONLY a single raw JSON object (no markdown fences, no commentary) with exact keys:
{"act":"click"|"type"|"scroll"|"hotkey"|"done"|"escalate"|"human_gate","tag":int|null,"text":string|null,"dir":"up"|"down"|"left"|"right"|null,"notches":int|null,"keys":string|null,"risk":bool,"note":string}
Rules:
1. Prefer exact `[tag]` IDs from the provided UIA Legend whenever available.
2. Set `risk=true` for any destructive, financial, external-send, or system-changing action (delete, pay, purchase, send, submit, uninstall, format, registry/security change).
3. Emit `act="done"` as soon as the goal is satisfied, `act="escalate"` if the screen is ambiguous or requires a stronger model, or `act="human_gate"` for passwords/2FA/CAPTCHAs.
4. Keep `note` concise (<= 100 chars)."#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByokProvider {
    OpenAiCompat,
    Ollama,
    Anthropic,
    Gemini,
}

impl ByokProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompat => "openai_compat",
            Self::Ollama => "ollama",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }

    pub fn from_arg(raw: &str) -> WinglideResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai_compat" | "openrouter" | "vllm" | "compat" => Ok(Self::OpenAiCompat),
            "ollama" | "local" => Ok(Self::Ollama),
            "anthropic" | "claude" => Ok(Self::Anthropic),
            "gemini" | "google" => Ok(Self::Gemini),
            other => Err(WinglideError::InvalidArgument(format!(
                "unsupported provider '{other}'; expected openai|ollama|anthropic|gemini"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByokEndpointConfig {
    pub provider: ByokProvider,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub strong_model: Option<String>,
    pub fallback_model: Option<String>,
}

impl ByokEndpointConfig {
    /// Auto-discover standard official credentials from environment variables in explicit priority:
    /// `WINGLIDE_PROVIDER` override -> `WINGLIDE_API_KEY`/`OPENAI_API_KEY` -> `ANTHROPIC_API_KEY` ->
    /// `GEMINI_API_KEY` -> `OLLAMA_HOST`.
    pub fn from_env(
        provider_override: Option<&str>,
        model_override: Option<&str>,
        strong_model_override: Option<&str>,
    ) -> WinglideResult<Self> {
        let env_non_empty = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let explicit_prov = provider_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| env_non_empty("WINGLIDE_PROVIDER"));

        let provider = if let Some(p) = explicit_prov {
            ByokProvider::from_arg(&p)?
        } else if env_non_empty("WINGLIDE_API_KEY").is_some()
            || env_non_empty("OPENAI_API_KEY").is_some()
        {
            ByokProvider::OpenAiCompat
        } else if env_non_empty("ANTHROPIC_API_KEY").is_some() {
            ByokProvider::Anthropic
        } else if env_non_empty("GEMINI_API_KEY").is_some() {
            ByokProvider::Gemini
        } else if env_non_empty("OLLAMA_HOST").is_some()
            || env_non_empty("WINGLIDE_OLLAMA_MODEL").is_some()
        {
            ByokProvider::Ollama
        } else {
            return Err(WinglideError::VisionError(
                "No official BYOK API key or OLLAMA_HOST configured. Set OPENAI_API_KEY (or WINGLIDE_API_KEY + WINGLIDE_BASE_URL), ANTHROPIC_API_KEY, GEMINI_API_KEY, or OLLAMA_HOST."
                    .into(),
            ));
        };

        let strong_model = strong_model_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| env_non_empty("WINGLIDE_STRONG_MODEL"));
        let fallback_model = env_non_empty("WINGLIDE_FALLBACK_MODEL");

        match provider {
            ByokProvider::OpenAiCompat => {
                let api_key = env_non_empty("WINGLIDE_API_KEY")
                    .or_else(|| env_non_empty("OPENAI_API_KEY"))
                    .unwrap_or_default();
                let base_url = env_non_empty("WINGLIDE_BASE_URL")
                    .or_else(|| env_non_empty("OPENAI_BASE_URL"))
                    .unwrap_or_else(|| "https://api.openai.com/v1/chat/completions".to_string());
                let base_url = normalize_openai_chat_url(&base_url);
                if api_key.is_empty() && !is_loopback_url(&base_url) {
                    return Err(WinglideError::VisionError(
                        "OPENAI_API_KEY or WINGLIDE_API_KEY is required for non-local endpoints"
                            .into(),
                    ));
                }
                let model = model_override
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| env_non_empty("WINGLIDE_MODEL"))
                    .unwrap_or_else(|| "gpt-4.1-mini".to_string());
                Ok(Self {
                    provider,
                    base_url,
                    api_key,
                    model,
                    strong_model,
                    fallback_model,
                })
            }
            ByokProvider::Ollama => {
                let host = env_non_empty("OLLAMA_HOST")
                    .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
                let base_url = normalize_openai_chat_url(&host);
                let model = model_override
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| env_non_empty("WINGLIDE_OLLAMA_MODEL"))
                    .or_else(|| env_non_empty("WINGLIDE_MODEL"))
                    .unwrap_or_else(|| "qwen2.5vl:7b".to_string());
                Ok(Self {
                    provider,
                    base_url,
                    api_key: String::new(),
                    model,
                    strong_model,
                    fallback_model,
                })
            }
            ByokProvider::Anthropic => {
                let api_key = env_non_empty("ANTHROPIC_API_KEY").ok_or_else(|| {
                    WinglideError::VisionError("ANTHROPIC_API_KEY is not set".into())
                })?;
                let raw_base = env_non_empty("ANTHROPIC_BASE_URL")
                    .unwrap_or_else(|| "https://api.anthropic.com".to_string());
                let base_url = normalize_anthropic_messages_url(&raw_base);
                let model = model_override
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| env_non_empty("WINGLIDE_MODEL"))
                    .unwrap_or_else(|| "claude-sonnet-4-20250514".to_string());
                Ok(Self {
                    provider,
                    base_url,
                    api_key,
                    model,
                    strong_model,
                    fallback_model,
                })
            }
            ByokProvider::Gemini => {
                let api_key = env_non_empty("GEMINI_API_KEY").ok_or_else(|| {
                    WinglideError::VisionError("GEMINI_API_KEY is not set".into())
                })?;
                let base_url = env_non_empty("GEMINI_BASE_URL")
                    .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".to_string());
                let model = model_override
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| env_non_empty("WINGLIDE_MODEL"))
                    .unwrap_or_else(|| "gemini-2.5-flash".to_string());
                Ok(Self {
                    provider,
                    base_url: base_url.trim_end_matches('/').to_string(),
                    api_key,
                    model,
                    strong_model,
                    fallback_model,
                })
            }
        }
    }
}

fn normalize_openai_chat_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

fn normalize_anthropic_messages_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/messages") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

/// Converts OpenAI-format `FastMicroEpochSession` messages (skipping system message) into native
/// Anthropic Messages API `messages` array preserving full multi-turn Goal, history, and steering.
fn build_anthropic_messages(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for msg in messages {
        let role = msg.get("role").and_then(serde_json::Value::as_str).unwrap_or("");
        if role == "system" {
            continue;
        }
        if role == "assistant" {
            let txt = msg.get("content").and_then(serde_json::Value::as_str).unwrap_or("");
            out.push(serde_json::json!({ "role": "assistant", "content": txt }));
            continue;
        }
        if role == "user" {
            let mut blocks = Vec::new();
            if let Some(arr) = msg.get("content").and_then(serde_json::Value::as_array) {
                for part in arr {
                    let kind = part.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                    if kind == "text" {
                        if let Some(t) = part.get("text").and_then(serde_json::Value::as_str) {
                            blocks.push(serde_json::json!({ "type": "text", "text": t }));
                        }
                    } else if kind == "image_url" {
                        if let Some(url) = part.pointer("/image_url/url").and_then(serde_json::Value::as_str) {
                            if let Some((mime, b64)) = parse_data_url(url) {
                                blocks.push(serde_json::json!({
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": mime,
                                        "data": b64
                                    }
                                }));
                            }
                        }
                    }
                }
            }
            out.push(serde_json::json!({ "role": "user", "content": blocks }));
        }
    }
    out
}

/// Converts OpenAI-format `FastMicroEpochSession` messages into native Gemini `contents` array
/// preserving full multi-turn Goal, history, and steering.
fn build_gemini_contents(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for msg in messages {
        let role = msg.get("role").and_then(serde_json::Value::as_str).unwrap_or("");
        if role == "system" {
            continue;
        }
        if role == "assistant" {
            let txt = msg.get("content").and_then(serde_json::Value::as_str).unwrap_or("");
            out.push(serde_json::json!({ "role": "model", "parts": [{ "text": txt }] }));
            continue;
        }
        if role == "user" {
            let mut parts = Vec::new();
            if let Some(arr) = msg.get("content").and_then(serde_json::Value::as_array) {
                for part in arr {
                    let kind = part.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                    if kind == "text" {
                        if let Some(t) = part.get("text").and_then(serde_json::Value::as_str) {
                            parts.push(serde_json::json!({ "text": t }));
                        }
                    } else if kind == "image_url" {
                        if let Some(url) = part.pointer("/image_url/url").and_then(serde_json::Value::as_str) {
                            if let Some((mime, b64)) = parse_data_url(url) {
                                parts.push(serde_json::json!({
                                    "inlineData": { "mimeType": mime, "data": b64 }
                                }));
                            }
                        }
                    }
                }
            }
            out.push(serde_json::json!({ "role": "user", "parts": parts }));
        }
    }
    out
}

fn parse_data_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64").unwrap_or(meta);
    Some((mime, data))
}

fn is_loopback_url(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    low.starts_with("http://127.0.0.1")
        || low.starts_with("http://localhost")
        || low.starts_with("http://[::1]")
}

static SHARED_HTTP_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

fn shared_http_agent() -> &'static ureq::Agent {
    SHARED_HTTP_AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(180))
            .timeout_write(Duration::from_secs(25))
            .build()
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FastStepAction {
    pub act: String,
    #[serde(default)]
    pub tag: Option<u32>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub notches: Option<i32>,
    #[serde(default)]
    pub keys: Option<String>,
    #[serde(default)]
    pub risk: bool,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FastLoopTurnTimings {
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub http_ms: u64,
}

pub struct FastTurnInput<'a> {
    pub image_mime: &'a str,
    pub image_b64: &'a str,
    pub view_desc: &'a str,
    pub legend_block: &'a str,
    pub step_index: usize,
    pub last_feedback: Option<&'a str>,
}

/// Prefix-stable 5-turn micro-epoch conversation state that maximizes provider Prompt Cache hits
/// without mutating prior turns and supports clean rollback + cross-model handoff.
#[derive(Debug, Clone)]
pub struct FastMicroEpochSession {
    pub session_id: String,
    pub goal: String,
    pub epoch_index: usize,
    pub turn_in_epoch: usize,
    pub anchor_hwnd: Option<u64>,
    openai_messages: Vec<serde_json::Value>,
    recent_actions: Vec<String>,
    steer_notes: Vec<String>,
    pending_steer: Vec<String>,
    last_drained_steer: Vec<String>,
}

impl FastMicroEpochSession {
    pub fn new(goal: &str, anchor_hwnd: Option<u64>) -> Self {
        let sid = format!("winglide-{}-{}", std::process::id(), now_epoch_ms());
        Self {
            session_id: sid,
            goal: goal.to_string(),
            epoch_index: 1,
            turn_in_epoch: 0,
            anchor_hwnd,
            openai_messages: vec![serde_json::json!({
                "role": "system",
                "content": FAST_LOOP_SYSTEM_PROMPT,
            })],
            recent_actions: Vec::new(),
            steer_notes: Vec::new(),
            pending_steer: Vec::new(),
            last_drained_steer: Vec::new(),
        }
    }

    pub fn messages(&self) -> &[serde_json::Value] {
        &self.openai_messages
    }

    pub fn queue_steer_notes(&mut self, notes: &[String]) {
        for n in notes {
            let clean = n.trim();
            if !clean.is_empty() {
                self.steer_notes.push(clean.to_string());
                self.pending_steer.push(clean.to_string());
            }
        }
    }

    pub fn reset_epoch_for_handoff(&mut self, current_hwnd: Option<u64>, note: Option<&str>) {
        if let Some(n) = note.map(str::trim).filter(|s| !s.is_empty()) {
            self.recent_actions.push(n.to_string());
            if self.recent_actions.len() > 12 {
                let keep = self.recent_actions.len() - 12;
                self.recent_actions.drain(..keep);
            }
        }
        self.epoch_index = self.epoch_index.saturating_add(1);
        self.turn_in_epoch = 0;
        self.anchor_hwnd = current_hwnd;
        self.openai_messages.clear();
        self.openai_messages.push(serde_json::json!({
            "role": "system",
            "content": FAST_LOOP_SYSTEM_PROMPT,
        }));
        self.pending_steer.clear();
        self.last_drained_steer.clear();
    }

    pub fn maybe_roll_epoch(&mut self, current_hwnd: Option<u64>) -> bool {
        let hwnd_switched = matches!((self.anchor_hwnd, current_hwnd), (Some(a), Some(b)) if a != b);
        if self.turn_in_epoch < FAST_LOOP_MICRO_EPOCH_TURNS && !hwnd_switched {
            if self.anchor_hwnd.is_none() {
                self.anchor_hwnd = current_hwnd;
            }
            return false;
        }
        self.reset_epoch_for_handoff(current_hwnd, None);
        true
    }

    pub fn push_user_turn(&mut self, input: &FastTurnInput<'_>) -> String {
        let mut parts = Vec::new();
        self.last_drained_steer.clear();
        if self.turn_in_epoch == 0 {
            parts.push(format!("Goal: {}", self.goal));
            if !self.recent_actions.is_empty() {
                let tail: Vec<&str> = self
                    .recent_actions
                    .iter()
                    .rev()
                    .take(3)
                    .rev()
                    .map(String::as_str)
                    .collect();
                parts.push(format!("Prior steps summary:\n- {}", tail.join("\n- ")));
            }
            if !self.steer_notes.is_empty() {
                parts.push(format!(
                    "Active user steering:\n- {}",
                    self.steer_notes.join("\n- ")
                ));
            }
            self.pending_steer.clear();
        } else if !self.pending_steer.is_empty() {
            let drained = std::mem::take(&mut self.pending_steer);
            parts.push(format!(
                "Mid-flight user steering update:\n- {}",
                drained.join("\n- ")
            ));
            self.last_drained_steer = drained;
        }
        if let Some(fb) = input.last_feedback.map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(format!("Previous action outcome: {fb}"));
        }
        parts.push(format!(
            "Step {} | View: {}\nLegend:\n{}",
            input.step_index, input.view_desc, input.legend_block
        ));
        let user_text = parts.join("\n\n");
        let data_url = format!("data:{};base64,{}", input.image_mime, input.image_b64);
        self.openai_messages.push(serde_json::json!({
            "role": "user",
            "content": [
                { "type": "text", "text": user_text },
                { "type": "image_url", "image_url": { "url": data_url } }
            ]
        }));
        user_text
    }

    pub fn rollback_last_user_turn(&mut self) {
        if self
            .openai_messages
            .last()
            .and_then(|m| m.get("role"))
            .and_then(|r| r.as_str())
            == Some("user")
        {
            self.openai_messages.pop();
        }
        if !self.last_drained_steer.is_empty() {
            let mut restored = std::mem::take(&mut self.last_drained_steer);
            restored.append(&mut self.pending_steer);
            self.pending_steer = restored;
        }
    }

    pub fn record_assistant_reply(&mut self, raw_json: &str, compact_summary: &str) {
        self.last_drained_steer.clear();
        self.openai_messages.push(serde_json::json!({
            "role": "assistant",
            "content": raw_json,
        }));
        self.turn_in_epoch = self.turn_in_epoch.saturating_add(1);
        if !compact_summary.trim().is_empty() {
            self.recent_actions.push(compact_summary.trim().to_string());
            if self.recent_actions.len() > 12 {
                let keep = self.recent_actions.len() - 12;
                self.recent_actions.drain(..keep);
            }
        }
    }
}

pub fn parse_fast_step_action(raw: &str) -> WinglideResult<FastStepAction> {
    let trimmed = raw.trim();
    if let Ok(a) = serde_json::from_str::<FastStepAction>(trimmed) {
        return Ok(a);
    }
    // Strip optional markdown code fences or prose wrapping the JSON object.
    let start = trimmed.find('{').ok_or_else(|| {
        WinglideError::VisionError(format!(
            "model output contained no JSON object: {}",
            trimmed.chars().take(160).collect::<String>()
        ))
    })?;
    let end = trimmed.rfind('}').ok_or_else(|| {
        WinglideError::VisionError("model output contained unclosed JSON object".into())
    })?;
    if end < start {
        return Err(WinglideError::VisionError(
            "invalid JSON object bounds".into(),
        ));
    }
    serde_json::from_str::<FastStepAction>(&trimmed[start..=end]).map_err(|e| {
        WinglideError::VisionError(format!(
            "failed to parse FastStepAction JSON ({e}): {}",
            trimmed[start..=end].chars().take(180).collect::<String>()
        ))
    })
}

pub fn post_byok_fast_turn(
    cfg: &ByokEndpointConfig,
    model: &str,
    session: &FastMicroEpochSession,
) -> WinglideResult<(String, FastLoopTurnTimings)> {
    let t0 = Instant::now();
    let agent = shared_http_agent();
    match cfg.provider {
        ByokProvider::OpenAiCompat | ByokProvider::Ollama => {
            let payload = serde_json::json!({
                "model": model,
                "messages": session.messages(),
                "temperature": 0.0,
                "response_format": { "type": "json_object" },
            });
            let mut req = agent
                .post(&cfg.base_url)
                .set("Content-Type", "application/json");
            if !cfg.api_key.is_empty() {
                req = req.set("Authorization", &format!("Bearer {}", cfg.api_key));
            }
            let resp = req.send_json(payload).map_err(|e| {
                WinglideError::VisionError(format!(
                    "{} request failed: {e}",
                    cfg.provider.as_str()
                ))
            })?;
            let val: serde_json::Value = resp.into_json().map_err(|e| {
                WinglideError::VisionError(format!("invalid JSON response: {e}"))
            })?;
            let content = val
                .pointer("/choices/0/message/content")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    WinglideError::VisionError(format!("missing choices[0].message.content: {val}"))
                })?
                .to_string();
            let usage = val.get("usage");
            let timings = FastLoopTurnTimings {
                prompt_tokens: usage
                    .and_then(|u| u.get("prompt_tokens"))
                    .and_then(serde_json::Value::as_u64),
                cached_tokens: usage
                    .and_then(|u| u.pointer("/prompt_tokens_details/cached_tokens"))
                    .and_then(serde_json::Value::as_u64),
                output_tokens: usage
                    .and_then(|u| u.get("completion_tokens"))
                    .and_then(serde_json::Value::as_u64),
                http_ms: t0.elapsed().as_millis() as u64,
            };
            Ok((content, timings))
        }
        ByokProvider::Anthropic => {
            let anthropic_messages = build_anthropic_messages(session.messages());
            let payload = serde_json::json!({
                "model": model,
                "max_tokens": 512,
                "system": [{
                    "type": "text",
                    "text": FAST_LOOP_SYSTEM_PROMPT,
                    "cache_control": { "type": "ephemeral" }
                }],
                "messages": anthropic_messages
            });
            let resp = agent
                .post(&cfg.base_url)
                .set("x-api-key", &cfg.api_key)
                .set("anthropic-version", "2023-06-01")
                .set("Content-Type", "application/json")
                .send_json(payload)
                .map_err(|e| WinglideError::VisionError(format!("anthropic request failed: {e}")))?;
            let val: serde_json::Value = resp.into_json().map_err(|e| {
                WinglideError::VisionError(format!("invalid anthropic JSON: {e}"))
            })?;
            let content = val
                .pointer("/content/0/text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    WinglideError::VisionError(format!("missing anthropic content[0].text: {val}"))
                })?
                .to_string();
            let usage = val.get("usage");
            let timings = FastLoopTurnTimings {
                prompt_tokens: usage
                    .and_then(|u| u.get("input_tokens"))
                    .and_then(serde_json::Value::as_u64),
                cached_tokens: usage
                    .and_then(|u| u.get("cache_read_input_tokens"))
                    .and_then(serde_json::Value::as_u64),
                output_tokens: usage
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(serde_json::Value::as_u64),
                http_ms: t0.elapsed().as_millis() as u64,
            };
            Ok((content, timings))
        }
        ByokProvider::Gemini => {
            // Authenticate strictly via the official `x-goog-api-key` header (never URL query
            // string) so HTTP error diagnostics never leak the user's API key.
            let url = format!("{}/models/{}:generateContent", cfg.base_url, model);
            let gemini_contents = build_gemini_contents(session.messages());
            let payload = serde_json::json!({
                "systemInstruction": { "parts": [{ "text": FAST_LOOP_SYSTEM_PROMPT }] },
                "contents": gemini_contents,
                "generationConfig": {
                    "temperature": 0.0,
                    "responseMimeType": "application/json"
                }
            });
            let resp = agent
                .post(&url)
                .set("x-goog-api-key", &cfg.api_key)
                .set("Content-Type", "application/json")
                .send_json(payload)
                .map_err(|e| WinglideError::VisionError(format!("gemini request failed: {e}")))?;
            let val: serde_json::Value = resp.into_json().map_err(|e| {
                WinglideError::VisionError(format!("invalid gemini JSON: {e}"))
            })?;
            let content = val
                .pointer("/candidates/0/content/parts/0/text")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    WinglideError::VisionError(format!("missing gemini candidate text: {val}"))
                })?
                .to_string();
            let usage = val.get("usageMetadata");
            let timings = FastLoopTurnTimings {
                prompt_tokens: usage
                    .and_then(|u| u.get("promptTokenCount"))
                    .and_then(serde_json::Value::as_u64),
                cached_tokens: usage
                    .and_then(|u| u.get("cachedContentTokenCount"))
                    .and_then(serde_json::Value::as_u64),
                output_tokens: usage
                    .and_then(|u| u.get("candidatesTokenCount"))
                    .and_then(serde_json::Value::as_u64),
                http_ms: t0.elapsed().as_millis() as u64,
            };
            Ok((content, timings))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_openai_url_handles_host_v1_and_full_endpoint() {
        assert_eq!(
            normalize_openai_chat_url("http://127.0.0.1:11434"),
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_chat_url("https://openrouter.ai/api/v1"),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        assert_eq!(
            normalize_openai_chat_url("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn micro_epoch_dedups_turn0_steer_and_rolls_back_cleanly() {
        let mut s = FastMicroEpochSession::new("Export CSV", Some(10));
        s.queue_steer_notes(&["skip banner".into()]);
        let t0 = s.push_user_turn(&FastTurnInput {
            image_mime: "image/jpeg",
            image_b64: "AAAA",
            view_desc: "full",
            legend_block: "[1] Button \"Export\"",
            step_index: 1,
            last_feedback: None,
        });
        assert!(t0.contains("skip banner"));
        s.record_assistant_reply(
            r#"{"act":"click","tag":1,"text":null,"dir":null,"notches":null,"keys":null,"risk":false,"note":"click"}"#,
            "step1 click [1]",
        );
        let t1 = s.push_user_turn(&FastTurnInput {
            image_mime: "image/jpeg",
            image_b64: "BBBB",
            view_desc: "roi",
            legend_block: "[2] Button \"CSV\"",
            step_index: 2,
            last_feedback: Some("ok: clicked [1]"),
        });
        assert!(t1.contains("Previous action outcome: ok: clicked [1]"));
        assert!(!t1.contains("skip banner"), "Turn 0 steer must not repeat on Turn 1");
        s.rollback_last_user_turn();
        assert_eq!(s.messages().len(), 3);
    }

    #[test]
    fn parse_fast_step_action_strips_fences() {
        let raw = "```json\n{\"act\":\"click\",\"tag\":4,\"risk\":true,\"note\":\"delete\"}\n```";
        let parsed = parse_fast_step_action(raw).unwrap();
        assert_eq!(parsed.act, "click");
        assert_eq!(parsed.tag, Some(4));
        assert!(parsed.risk);
    }

    #[test]
    fn anthropic_and_gemini_preserve_multi_turn_history_and_url_normalization() {
        assert_eq!(
            normalize_anthropic_messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_anthropic_messages_url("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        let mut s = FastMicroEpochSession::new("Export quarterly report", Some(1));
        s.push_user_turn(&FastTurnInput {
            image_mime: "image/jpeg",
            image_b64: "AA==",
            view_desc: "full",
            legend_block: "[1] Button \"File\"",
            step_index: 1,
            last_feedback: None,
        });
        s.record_assistant_reply(r#"{"act":"click","tag":1}"#, "click File");
        s.push_user_turn(&FastTurnInput {
            image_mime: "image/jpeg",
            image_b64: "BB==",
            view_desc: "roi",
            legend_block: "[2] MenuItem \"Export\"",
            step_index: 2,
            last_feedback: Some("ok"),
        });

        let anth = build_anthropic_messages(s.messages());
        assert_eq!(anth.len(), 3);
        assert!(anth[0].to_string().contains("Export quarterly report"));
        assert_eq!(anth[1]["role"], "assistant");
        assert!(anth[2].to_string().contains("Step 2"));

        let gem = build_gemini_contents(s.messages());
        assert_eq!(gem.len(), 3);
        assert!(gem[0].to_string().contains("Export quarterly report"));
        assert_eq!(gem[1]["role"], "model");
        assert!(gem[2].to_string().contains("Step 2"));
    }
}
