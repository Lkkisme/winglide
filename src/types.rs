use serde::{Deserialize, Serialize};
use std::fmt;

/// Magic tag stamped into `dwExtraInfo` by WinGlide's `SendInput` calls so `InputArbiter`
/// reliably distinguishes synthetic actions from physical human mouse/keyboard activity.
pub const WINGLIDE_EXTRA_INFO_MAGIC: usize = 0x5747_4C44; // "WGLD"

pub type WinglideResult<T> = Result<T, WinglideError>;

/// User-facing safety trust level for desktop automation (`Guide` < `Review` < `Auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustMode {
    /// Visual Coach only: draws arrows/rings/callouts on screen without clicking or typing.
    Guide,
    /// Default safe mode: executes routine actions and pauses with a fail-closed on-screen
    /// confirmation overlay before high-risk actions (delete, send, pay, submit, settings).
    #[default]
    Review,
    /// Full autonomous execution inside bound desktop windows (Double-Esc hardware kill switch,
    /// instant human mouse/key yield, and Alt+Q Revision Fence always stay active).
    Auto,
}

impl TrustMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Guide => "guide",
            Self::Review => "review",
            Self::Auto => "auto",
        }
    }

    pub fn from_arg(raw: &str) -> Result<Self, WinglideError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "guide" | "coach" => Ok(Self::Guide),
            "review" | "safe" | "confirm" => Ok(Self::Review),
            "auto" | "autonomous" => Ok(Self::Auto),
            other => Err(WinglideError::InvalidArgument(format!(
                "unsupported trust mode '{other}'; expected guide|review|auto"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn right(&self) -> i32 {
        let sum = (self.x as i64) + (self.width as i64);
        if sum > i32::MAX as i64 {
            i32::MAX
        } else if sum < i32::MIN as i64 {
            i32::MIN
        } else {
            sum as i32
        }
    }

    pub const fn bottom(&self) -> i32 {
        let sum = (self.y as i64) + (self.height as i64);
        if sum > i32::MAX as i64 {
            i32::MAX
        } else if sum < i32::MIN as i64 {
            i32::MIN
        } else {
            sum as i32
        }
    }

    pub const fn center(&self) -> Point {
        let cx = (self.x as i64) + ((self.width / 2) as i64);
        let cy = (self.y as i64) + ((self.height / 2) as i64);
        Point {
            x: if cx > i32::MAX as i64 {
                i32::MAX
            } else if cx < i32::MIN as i64 {
                i32::MIN
            } else {
                cx as i32
            },
            y: if cy > i32::MAX as i64 {
                i32::MAX
            } else if cy < i32::MIN as i64 {
                i32::MIN
            } else {
                cy as i32
            },
        }
    }

    pub const fn area(&self) -> u64 {
        (self.width as u64) * (self.height as u64)
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.x < self.right() && p.y >= self.y && p.y < self.bottom()
    }

    pub fn intersects(&self, other: &Rect) -> bool {
        if self.width == 0 || self.height == 0 || other.width == 0 || other.height == 0 {
            return false;
        }
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    pub fn max_edge_delta(&self, other: &Rect) -> i32 {
        let dl = (self.x as i64 - other.x as i64).abs();
        let dt = (self.y as i64 - other.y as i64).abs();
        let dr = (self.right() as i64 - other.right() as i64).abs();
        let db = (self.bottom() as i64 - other.bottom() as i64).abs();
        let m = dl.max(dt).max(dr).max(db);
        if m > i32::MAX as i64 {
            i32::MAX
        } else {
            m as i32
        }
    }

    pub fn iou(&self, other: &Rect) -> f64 {
        let ix1 = self.x.max(other.x);
        let iy1 = self.y.max(other.y);
        let ix2 = self.right().min(other.right());
        let iy2 = self.bottom().min(other.bottom());
        if ix2 <= ix1 || iy2 <= iy1 {
            return 0.0;
        }
        let inter = ((ix2 as i64 - ix1 as i64) as f64) * ((iy2 as i64 - iy1 as i64) as f64);
        let union = (self.area() as f64) + (other.area() as f64) - inter;
        if union <= 0.0 {
            0.0
        } else {
            inter / union
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagNativeIdentity {
    pub win32_hwnd: Option<u64>,
    pub automation_id: String,
    /// UIA `RuntimeId` captured in the same `FindAllBuildCache` round-trip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uia_runtime_id: Vec<i32>,
    /// Bitmask of `UIA_PAT_*` pattern-availability flags.
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub uia_pattern_mask: u16,
    /// Bounded `ValuePattern` preview; never populated for password controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    /// Optional nearest enclosing panel / heading / row label for disambiguating controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// True when UI Automation reports `IsPassword` or the control class identifies a password box.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_password: bool,
}

fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}

pub const UIA_PAT_INVOKE: u16 = 1 << 0;
pub const UIA_PAT_TOGGLE: u16 = 1 << 1;
pub const UIA_PAT_SELECTION_ITEM: u16 = 1 << 2;
pub const UIA_PAT_EXPAND_COLLAPSE: u16 = 1 << 3;
pub const UIA_PAT_VALUE: u16 = 1 << 4;
pub const UIA_PAT_RANGE_VALUE: u16 = 1 << 5;
pub const UIA_PAT_SCROLL: u16 = 1 << 6;
pub const UIA_PAT_LEGACY_IACCESSIBLE: u16 = 1 << 7;

pub const fn uia_pattern_mask_has(mask: u16, flag: u16) -> bool {
    flag != 0 && (mask & flag) == flag
}

pub fn collapse_ws_lower(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn canonical_control_role(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hyperlink" | "link" => "link".to_string(),
        "edit" | "textbox" | "searchbox" => "textbox".to_string(),
        "radiobutton" | "radio" => "radio".to_string(),
        "checkbox" | "switch" | "menuitemcheckbox" => "checkbox".to_string(),
        "combobox" | "listbox" => "combobox".to_string(),
        "tabitem" | "tab" => "tab".to_string(),
        "listitem" | "option" => "option".to_string(),
        "menuitem" | "menuitemradio" => "menuitem".to_string(),
        "splitbutton" | "button" => "button".to_string(),
        "spinner" | "spinbutton" => "spinner".to_string(),
        "slider" => "slider".to_string(),
        "calendar" => "calendar".to_string(),
        "scrollbar" => "scrollbar".to_string(),
        "treeitem" | "tree_item" => "treeitem".to_string(),
        "dataitem" => "dataitem".to_string(),
        "statictext" | "text" | "labeltext" => "text".to_string(),
        "document" => "document".to_string(),
        "window" => "window".to_string(),
        "pane" => "pane".to_string(),
        "custom" | "group" => "custom".to_string(),
        other => other.to_string(),
    }
}

pub fn truncate_utf8_preview(raw: &str, max_chars: usize) -> String {
    let count = raw.chars().count();
    if count <= max_chars {
        return raw.to_string();
    }
    let prefix: String = raw.chars().take(max_chars).collect();
    format!("{prefix}...[truncated, total_chars={count}]")
}

pub fn is_masked_password_bullets(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && trimmed.chars().all(|c| matches!(c, '•' | '●' | '∙'))
}

pub fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (idx, ch) in collapsed.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

pub fn is_win32_reserved_device_stem(stem: &str) -> bool {
    let up = stem.trim().to_ascii_uppercase();
    matches!(
        up.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Mask common secrets (API keys, bearer tokens, emails) before storing plain-text desktop
/// playbooks on disk. Advances a monotonic cursor past short false-positive prefixes (e.g.
/// `task-list`) and inspects whitespace-separated tokens while preserving newlines and ignoring
/// scoped package identifiers such as `@playwright/mcp`.
pub fn redact_sensitive_text(raw: &str) -> String {
    let mut out = raw.to_string();
    for prefix in ["sk-", "ghp_", "gho_", "AIza", "xoxb-", "xoxp-"] {
        let mut cursor = 0usize;
        while cursor < out.len() {
            let Some(rel) = out[cursor..].find(prefix) else {
                break;
            };
            let start = cursor + rel;
            let leading_ok = start == 0
                || !out[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            if !leading_ok {
                cursor = start + prefix.len();
                continue;
            }
            let end = out[start..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .map(|r| start + r)
                .unwrap_or(out.len());
            if end - start >= 16 {
                out.replace_range(start..end, "[REDACTED_TOKEN]");
                cursor = start + "[REDACTED_TOKEN]".len();
            } else {
                cursor = end.max(start + prefix.len());
            }
        }
    }
    // Redact case-insensitive `Bearer <token>` authorization values.
    {
        let mut cursor = 0usize;
        while cursor < out.len() {
            let lower_slice = out[cursor..].to_ascii_lowercase();
            let Some(rel) = lower_slice.find("bearer") else {
                break;
            };
            let start = cursor + rel;
            let leading_ok = start == 0
                || !out[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let after_kw = start + "bearer".len();
            if !leading_ok {
                cursor = after_kw;
                continue;
            }
            let ws_len = out[after_kw..]
                .chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .map(char::len_utf8)
                .sum::<usize>();
            if ws_len == 0 {
                cursor = after_kw;
                continue;
            }
            let tok_start = after_kw + ws_len;
            let tok_end = out[tok_start..]
                .find(|c: char| {
                    !(c.is_ascii_alphanumeric()
                        || matches!(c, '-' | '_' | '.' | '+' | '/' | '='))
                })
                .map(|r| tok_start + r)
                .unwrap_or(out.len());
            let tok = &out[tok_start..tok_end];
            if tok.len() >= 12 && tok != "[REDACTED_TOKEN]" {
                out.replace_range(tok_start..tok_end, "[REDACTED_TOKEN]");
                cursor = tok_start + "[REDACTED_TOKEN]".len();
            } else {
                cursor = tok_end.max(tok_start);
            }
        }
    }
    // Redact email addresses token-by-token while preserving exact whitespace, newlines,
    // and surrounding prose punctuation (e.g. `<user@example.com>`, `alice@example.com.`).
    let mut rebuilt = String::with_capacity(out.len());
    let mut idx = 0usize;
    let bytes = out.as_bytes();
    let is_wrap_punct = |c: char| {
        matches!(
            c,
            '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\'' | ',' | ';' | ':' | '.'
        )
    };
    while idx < bytes.len() {
        let ch = out[idx..].chars().next().unwrap();
        if ch.is_whitespace() {
            rebuilt.push(ch);
            idx += ch.len_utf8();
            continue;
        }
        let tok_start = idx;
        while idx < bytes.len() {
            let c = out[idx..].chars().next().unwrap();
            if c.is_whitespace() {
                break;
            }
            idx += c.len_utf8();
        }
        let tok = &out[tok_start..idx];
        let lead_len: usize = tok
            .chars()
            .take_while(|&c| is_wrap_punct(c))
            .map(char::len_utf8)
            .sum();
        let after_lead = &tok[lead_len..];
        let trail_len: usize = after_lead
            .chars()
            .rev()
            .take_while(|&c| is_wrap_punct(c))
            .map(char::len_utf8)
            .sum();
        let core_end = after_lead.len().saturating_sub(trail_len);
        let core = &after_lead[..core_end];
        let is_email = if let Some(at) = core.find('@') {
            let local = &core[..at];
            let domain = &core[at + 1..];
            !local.is_empty()
                && !domain.is_empty()
                && domain.contains('.')
                && !core.contains("://")
                && !local.contains('/')
                && !domain.contains('/')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        } else {
            false
        };
        if is_email {
            rebuilt.push_str(&tok[..lead_len]);
            rebuilt.push_str("[REDACTED_EMAIL]");
            rebuilt.push_str(&after_lead[core_end..]);
        } else {
            rebuilt.push_str(tok);
        }
    }
    rebuilt
}

fn canonicalize_decimal_number(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped: String = trimmed
        .chars()
        .filter(|c| !matches!(c, ',' | ' ' | '\u{00a0}'))
        .collect();
    if stripped.is_empty() {
        return None;
    }
    let (neg, body) = if let Some(rest) = stripped.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = stripped.strip_prefix('+') {
        (false, rest)
    } else {
        (false, stripped.as_str())
    };
    if body.is_empty() || !body.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let mut parts = body.split('.');
    let int_part = parts.next()?;
    let frac_part = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if int_part.is_empty() && frac_part.map_or(true, str::is_empty) {
        return None;
    }
    let norm_int = int_part.trim_start_matches('0');
    let norm_int = if norm_int.is_empty() { "0" } else { norm_int };
    let norm_frac = frac_part.unwrap_or("").trim_end_matches('0');
    let is_zero = norm_int == "0" && norm_frac.is_empty();
    let sign = if neg && !is_zero { "-" } else { "" };
    if norm_frac.is_empty() {
        Some(format!("{sign}{norm_int}"))
    } else {
        Some(format!("{sign}{norm_int}.{norm_frac}"))
    }
}

pub fn contains_unredacted_secret_or_pii(raw: &str) -> bool {
    redact_sensitive_text(raw) != raw
}

/// Verify whether an edit control's text after typing/pasting matches the requested value.
pub fn verify_input_readback_outcome(
    expected: &str,
    before: Option<&str>,
    after: &str,
    clear_first: bool,
) -> bool {
    if expected.is_empty() {
        return clear_first && after.is_empty();
    }
    let exp_norm = expected.replace("\r\n", "\n");
    let aft_norm = after.replace("\r\n", "\n");
    if !clear_first {
        if let Some(prev) = before {
            let prev_norm = prev.replace("\r\n", "\n");
            // Exact parameter-free insertion conservation: `after` must preserve 100% of `before`
            // with `expected` inserted at some UTF-8 char boundary `k` (caret 0, middle, or end).
            if aft_norm.len() != prev_norm.len() + exp_norm.len() {
                return false;
            }
            for k in 0..=prev_norm.len() {
                if !prev_norm.is_char_boundary(k) || !aft_norm.is_char_boundary(k) {
                    continue;
                }
                let tail_start = k + exp_norm.len();
                if aft_norm.is_char_boundary(tail_start)
                    && aft_norm.starts_with(&prev_norm[..k])
                    && aft_norm[k..].starts_with(&exp_norm)
                    && aft_norm[tail_start..] == prev_norm[k..]
                {
                    return true;
                }
            }
            return false;
        }
        return aft_norm.contains(&exp_norm);
    }
    if after == expected || aft_norm == exp_norm {
        return true;
    }
    // Numeric controls often insert locale grouping commas or trailing zero decimals (e.g. `1000` -> `1,000.00`).
    match (
        canonicalize_decimal_number(&exp_norm),
        canonicalize_decimal_number(&aft_norm),
    ) {
        (Some(e), Some(a)) => e == a,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub bounds: Rect,
    pub work_area: Rect,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElement {
    pub tag_id: u32,
    pub name: String,
    pub control_type: String,
    pub automation_id: String,
    pub class_name: String,
    pub bounds: Rect,
    pub is_enabled: bool,
    pub is_offscreen: bool,
    pub hwnd: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrichedUiNode {
    pub element: UiElement,
    /// Control's own Win32 `CurrentNativeWindowHandle` (distinct from owning `element.hwnd`
    /// top-level window when the control is a child HWND or hosted inside a same-PID popup).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_hwnd: Option<u64>,
    #[serde(default)]
    pub runtime_id: Vec<i32>,
    #[serde(default)]
    pub pattern_mask: u16,
    #[serde(default)]
    pub value_preview: Option<String>,
    #[serde(default)]
    pub expanded: Option<bool>,
    #[serde(default)]
    pub is_password: bool,
}

impl From<UiElement> for EnrichedUiNode {
    fn from(element: UiElement) -> Self {
        Self {
            element,
            native_hwnd: None,
            runtime_id: Vec::new(),
            pattern_mask: 0,
            value_preview: None,
            expanded: None,
            is_password: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SomTag {
    pub tag_id: u32,
    pub label_rect: Rect,
    pub target_rect: Rect,
    pub target_center: Point,
    pub name: String,
    pub control_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffReport {
    pub changed_pixels: u64,
    pub total_pixels: u64,
    pub changed_ratio: f64,
    pub bounding_box: Option<Rect>,
    pub ui_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_roi_changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_changed: Option<bool>,
    pub diagnostic: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
    pub class_name: String,
    pub bounds: Rect,
    pub is_visible: bool,
    pub is_minimized: bool,
    pub is_maximized: bool,
    pub is_hung: bool,
    pub is_foreground: bool,
    #[serde(default)]
    pub is_dialog_like: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WinglideError {
    InvalidArgument(String),
    UserTakeoverActive(String),
    Timeout(String),
    PlatformError(String),
    VisionError(String),
    IoError(String),
    SerializationError(String),
    ActionNoEffect(String),
    ReadOnlyBlocked(String),
}

impl fmt::Display for WinglideError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument(s) => write!(f, "InvalidArgument: {s}"),
            Self::UserTakeoverActive(s) => write!(f, "UserTakeoverActive: {s}"),
            Self::Timeout(s) => write!(f, "Timeout: {s}"),
            Self::PlatformError(s) => write!(f, "PlatformError: {s}"),
            Self::VisionError(s) => write!(f, "VisionError: {s}"),
            Self::IoError(s) => write!(f, "IoError: {s}"),
            Self::SerializationError(s) => write!(f, "SerializationError: {s}"),
            Self::ActionNoEffect(s) => write!(f, "ActionNoEffect: {s}"),
            Self::ReadOnlyBlocked(s) => write!(f, "ReadOnlyBlocked: {s}"),
        }
    }
}

impl std::error::Error for WinglideError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_mode_defaults_to_review_and_parses_aliases() {
        assert_eq!(TrustMode::default(), TrustMode::Review);
        assert_eq!(TrustMode::from_arg("guide").unwrap(), TrustMode::Guide);
        assert_eq!(TrustMode::from_arg("review").unwrap(), TrustMode::Review);
        assert_eq!(TrustMode::from_arg("auto").unwrap(), TrustMode::Auto);
        assert!(TrustMode::from_arg("yolo").is_err());
    }

    #[test]
    fn redact_sensitive_text_masks_tokens_and_emails_only() {
        let fake_key = concat!("sk-", "1234567890abcdefghij");
        let s = format!("Use key {fake_key} and email alice@example.com on port 8080");
        let r = redact_sensitive_text(&s);
        assert!(r.contains("[REDACTED_TOKEN]"), "{r}");
        assert!(r.contains("[REDACTED_EMAIL]"), "{r}");
        assert!(r.contains("8080"), "{r}");
        assert!(contains_unredacted_secret_or_pii(&s));
        assert!(!contains_unredacted_secret_or_pii("Click Save button in Notepad"));

        // Short false-positive prefix ("task-list") and long hyphenated words containing "sk-"
        // ("task-scheduler-service") must NOT trigger false-positive redaction or halt scanning.
        let benign_hyphen = "Open task-scheduler-service and disk-management-utility";
        assert_eq!(redact_sensitive_text(benign_hyphen), benign_hyphen);
        assert!(!contains_unredacted_secret_or_pii(benign_hyphen));
        let tricky = format!("Open task-list then paste {fake_key}");
        assert!(redact_sensitive_text(&tricky).contains("[REDACTED_TOKEN]"));
        assert!(contains_unredacted_secret_or_pii(&tricky));

        // Bearer token and sentence-punctuated emails must be redacted while preserving punctuation.
        let bearer_and_punct = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig; Contact <alice@example.com>.";
        let r_bp = redact_sensitive_text(bearer_and_punct);
        assert!(r_bp.contains("Bearer [REDACTED_TOKEN]"), "{r_bp}");
        assert!(r_bp.contains("<[REDACTED_EMAIL]>."), "{r_bp}");

        // Scoped npm package on multiline notes must NOT trigger false-positive email redaction.
        let pkg_note = "Use @playwright/mcp\nv1.0 for web pages";
        assert_eq!(redact_sensitive_text(pkg_note), pkg_note);
        assert!(!contains_unredacted_secret_or_pii(pkg_note));
    }

    #[test]
    fn verify_input_readback_rejects_noop_append() {
        assert!(!verify_input_readback_outcome(
            "hello",
            Some("foo hello"),
            "foo hello",
            false
        ));
        assert!(verify_input_readback_outcome("1000", None, "1,000.00", true));
        assert!(!verify_input_readback_outcome(
            "hello, world",
            None,
            "helloworld",
            true
        ));
        assert!(verify_input_readback_outcome(
            " world",
            Some("hello"),
            "hello world",
            false
        ));
        assert!(verify_input_readback_outcome(
            "hello",
            Some("hello"),
            "hello",
            true
        ));
    }
}
