#![forbid(unsafe_code)]
//! Control-tree query filtering and incremental delta snapshots.
//!
//! Every snapshot is reduced to `SnapshotTagRecord`s carrying a deterministic `stable_key`
//! (UIA runtime id, automation id, or a role/name/position signature) so two
//! epochs can be diffed even though `tag_id`s are renumbered on every capture.

use crate::types::{
    canonical_control_role, collapse_ws_lower, WinglideError, Point, Rect, SomTag, TagNativeIdentity,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Rect edge movement (physical px) at or below which a control counts as unmoved.
pub const RECT_JITTER_TOLERANCE_PX: i32 = 6;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFilter {
    pub query: Option<String>,
    pub roles: Vec<String>,
    pub max_nodes: Option<usize>,
}

impl SnapshotFilter {
    /// Parses optional `query` (string), `roles` (string or string array) and `max_nodes`
    /// (positive integer) from MCP tool arguments, rejecting wrongly-typed values.
    pub fn from_args(args: &Value) -> Result<Self, WinglideError> {
        let query = match args.get("query") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
            Some(_) => {
                return Err(WinglideError::InvalidArgument("query must be a string".into()));
            }
        };
        let roles_val = args
            .get("roles")
            .filter(|v| !v.is_null())
            .or_else(|| args.get("role"));
        let roles = match roles_val {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(s)) => s
                .split([',', '|'])
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(String::from)
                .collect(),
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for v in arr {
                    let s = v.as_str().ok_or_else(|| {
                        WinglideError::InvalidArgument("roles must be an array of strings".into())
                    })?;
                    if !s.trim().is_empty() {
                        out.push(s.trim().to_string());
                    }
                }
                out
            }
            Some(_) => {
                return Err(WinglideError::InvalidArgument(
                    "roles must be a string or an array of strings".into(),
                ));
            }
        };
        let max_nodes_val = args
            .get("max_nodes")
            .filter(|v| !v.is_null())
            .or_else(|| args.get("limit"));
        let max_nodes = match max_nodes_val {
            None | Some(Value::Null) => None,
            Some(v) => {
                let n = v
                    .as_u64()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| {
                        WinglideError::InvalidArgument("max_nodes must be a positive integer".into())
                    })?;
                Some(usize::try_from(n).unwrap_or(usize::MAX))
            }
        };
        Ok(Self {
            query,
            roles,
            max_nodes,
        })
    }

    /// True when the filter neither restricts nor caps anything.
    pub fn is_noop(&self) -> bool {
        self.query_clauses().is_empty() && self.canonical_roles().is_empty() && self.max_nodes.is_none()
    }

    /// OR-clauses of AND-tokens: `"save as | export"` -> `[["save", "as"], ["export"]]`.
    fn query_clauses(&self) -> Vec<Vec<String>> {
        self.query
            .as_deref()
            .unwrap_or("")
            .split('|')
            .map(|clause| {
                clause
                    .split_whitespace()
                    .map(str::to_lowercase)
                    .collect::<Vec<String>>()
            })
            .filter(|tokens| !tokens.is_empty())
            .collect()
    }

    fn canonical_roles(&self) -> BTreeSet<String> {
        self.roles
            .iter()
            .map(|r| canonical_control_role(r))
            .filter(|r| !r.is_empty())
            .collect()
    }

    /// Whether `rec` passes the role filter and at least one query OR-clause.
    pub fn matches(&self, rec: &SnapshotTagRecord) -> bool {
        self.match_rank(rec).is_some()
    }

    /// `None` when `rec` is filtered out; otherwise the best (lowest) name-match tier across the
    /// matching OR-clauses: exact name `0`, leading prefix `1`, any other match `2`.
    fn match_rank(&self, rec: &SnapshotTagRecord) -> Option<u8> {
        let role = canonical_control_role(&rec.control_type);
        let roles = self.canonical_roles();
        if !roles.is_empty() && !roles.contains(&role) {
            return None;
        }
        let clauses = self.query_clauses();
        if clauses.is_empty() {
            return Some(2);
        }
        let name_norm = collapse_ws_lower(&rec.name);
        let haystacks = [
            name_norm.clone(),
            rec.automation_id.to_lowercase(),
            rec.control_type.to_lowercase(),
            role,
            rec.value_preview.as_deref().unwrap_or("").to_lowercase(),
            rec.context.as_deref().unwrap_or("").to_lowercase(),
        ];
        clauses
            .iter()
            .filter(|tokens| {
                tokens
                    .iter()
                    .all(|tok| haystacks.iter().any(|h| h.contains(tok.as_str())))
            })
            .map(|tokens| {
                let clause_norm = tokens.join(" ");
                if name_norm == clause_norm {
                    0
                } else if name_norm.starts_with(&clause_norm) {
                    1
                } else {
                    2
                }
            })
            .min()
    }
}

/// Legend serialization tier for `winglide_snapshot`:
/// - `Compact` (default): single-line text entries (`[69] Button "Checkout" (2144,781)`) cutting
///   context tokens ~3x while preserving every tag id, role, name, state, card context, and center.
/// - `Json`: legacy structured JSON object per tag (`{"tag_id": ..., "center": ...}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LegendFormat {
    #[default]
    Compact,
    Json,
}

impl LegendFormat {
    pub fn from_arg(raw: Option<&str>) -> Result<Self, WinglideError> {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("compact") | Some("text") => Ok(Self::Compact),
            Some("json") | Some("structured") => Ok(Self::Json),
            Some(other) => Err(WinglideError::InvalidArgument(format!(
                "invalid legend_format '{other}': expected 'compact' or 'json'"
            ))),
        }
    }

    /// Parses `legend_format` (or its short alias `format`) from MCP tool arguments.
    pub fn from_args(args: &Value) -> Result<Self, WinglideError> {
        let fmt_val = args
            .get("legend_format")
            .filter(|v| !v.is_null())
            .or_else(|| args.get("format"));
        match fmt_val {
            None | Some(Value::Null) => Ok(Self::Compact),
            Some(v) => {
                let s = v.as_str().ok_or_else(|| {
                    WinglideError::InvalidArgument("legend_format must be a string".into())
                })?;
                Self::from_arg(Some(s))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotTagRecord {
    pub tag_id: u32,
    pub stable_key: String,
    pub name: String,
    pub control_type: String,
    pub automation_id: String,
    pub rect: Rect,
    pub center: Point,
    pub checked: Option<bool>,
    pub expanded: Option<bool>,
    pub value_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

fn compact_quote(raw: &str) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    serde_json::to_string(&collapsed).unwrap_or_else(|_| "\"\"".to_string())
}

impl SnapshotTagRecord {
    /// Structured JSON legend entry (used when `legend_format == "json"` and by delta/script APIs).
    pub fn to_legend_entry(&self) -> Value {
        let mut entry = json!({
            "tag_id": self.tag_id,
            "name": self.name,
            "control_type": self.control_type,
            "center": { "x": self.center.x, "y": self.center.y },
        });
        if let Some(is_checked) = self.checked {
            entry["checked"] = Value::Bool(is_checked);
        }
        if let Some(is_expanded) = self.expanded {
            entry["expanded"] = Value::Bool(is_expanded);
        }
        if let Some(ref preview) = self.value_preview {
            entry["value_preview"] = Value::String(preview.clone());
        }
        if let Some(ref ctx) = self.context {
            if !ctx.trim().is_empty() {
                entry["context"] = Value::String(ctx.clone());
            }
        }
        entry
    }

    /// Compact single-line text legend entry:
    /// `[69] Button "Checkout" (2144,781)`
    /// `[14] Button "Remove" (1751,656) in "Upgrade & Extend 12M"`
    pub fn to_compact_legend_line(&self) -> String {
        let mut line = format!(
            "[{}] {} {}",
            self.tag_id,
            self.control_type,
            compact_quote(&self.name)
        );
        if let Some(is_checked) = self.checked {
            line.push_str(if is_checked { " [checked]" } else { " [unchecked]" });
        }
        if let Some(is_expanded) = self.expanded {
            line.push_str(if is_expanded { " [expanded]" } else { " [collapsed]" });
        }
        if let Some(ref preview) = self.value_preview {
            if !preview.trim().is_empty() {
                line.push_str(&format!(" val={}", compact_quote(preview)));
            }
        }
        line.push_str(&format!(" ({},{})", self.center.x, self.center.y));
        if let Some(ref ctx) = self.context {
            if !ctx.trim().is_empty() {
                line.push_str(&format!(" in {}", compact_quote(ctx)));
            }
        }
        line
    }

    pub fn to_legend_value(&self, format: LegendFormat) -> Value {
        match format {
            LegendFormat::Compact => Value::String(self.to_compact_legend_line()),
            LegendFormat::Json => self.to_legend_entry(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochSnapshot {
    pub epoch: u64,
    pub surface_key: String,
    pub scope_hwnd: Option<u64>,
    pub records: Vec<SnapshotTagRecord>,
}

/// Bounded ring of the most recent full (unfiltered) snapshots, oldest first.
#[derive(Debug, Clone)]
pub struct SnapshotHistoryRing {
    capacity: usize,
    epochs: VecDeque<EpochSnapshot>,
    last_epoch: Option<u64>,
}

impl Default for SnapshotHistoryRing {
    fn default() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }
}

impl SnapshotHistoryRing {
    pub const DEFAULT_CAPACITY: usize = 8;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            epochs: VecDeque::with_capacity(capacity),
            last_epoch: None,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.epochs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.epochs.is_empty()
    }

    /// Reserves the epoch for the next snapshot: the backend's own tag epoch when it advanced,
    /// otherwise the previous epoch plus one, so epochs are unique and strictly increasing even
    /// for backends that never advance their epoch.
    pub fn allocate_epoch(&mut self, backend_epoch: u64) -> u64 {
        let epoch = match self.last_epoch {
            Some(last) if backend_epoch <= last => last.saturating_add(1),
            _ => backend_epoch,
        };
        self.last_epoch = Some(epoch);
        epoch
    }

    /// Appends `snapshot`, evicting the oldest epoch once `capacity` is exceeded.
    pub fn push(&mut self, snapshot: EpochSnapshot) {
        self.last_epoch = Some(self.last_epoch.map_or(snapshot.epoch, |l| l.max(snapshot.epoch)));
        while self.epochs.len() >= self.capacity {
            self.epochs.pop_front();
        }
        self.epochs.push_back(snapshot);
    }

    pub fn latest(&self) -> Option<&EpochSnapshot> {
        self.epochs.back()
    }

    pub fn find_epoch(&self, epoch: u64) -> Option<&EpochSnapshot> {
        self.epochs.iter().rev().find(|s| s.epoch == epoch)
    }

    /// Most recent snapshot strictly older than `before_epoch`, regardless of surface.
    fn latest_before(&self, before_epoch: u64) -> Option<&EpochSnapshot> {
        self.epochs.iter().rev().find(|s| s.epoch < before_epoch)
    }

    /// Most recent snapshot strictly older than `before_epoch` on the same surface and window.
    pub fn latest_matching_before(
        &self,
        before_epoch: u64,
        surface_key: &str,
        scope_hwnd: Option<u64>,
    ) -> Option<&EpochSnapshot> {
        self.epochs.iter().rev().find(|s| {
            s.epoch < before_epoch && s.surface_key == surface_key && s.scope_hwnd == scope_hwnd
        })
    }
}

fn base_stable_key(
    tag: &SomTag,
    ident: Option<&TagNativeIdentity>,
    scope_hwnd: Option<u64>,
) -> String {
    let role = canonical_control_role(&tag.control_type);
    let hwnd = ident
        .and_then(|i| i.win32_hwnd)
        .or(scope_hwnd)
        .unwrap_or(0);
    if let Some(ident) = ident {
        if !ident.uia_runtime_id.is_empty() {
            let parts: Vec<String> = ident.uia_runtime_id.iter().map(i32::to_string).collect();
            return format!("uia_rt:{hwnd}:{}", parts.join("."));
        }
        let aid = ident.automation_id.trim();
        if !aid.is_empty() {
            return format!("aid:{hwnd}:{role}:{aid}");
        }
    }
    format!(
        "sig:{hwnd}:{role}:{}:{}:{}",
        collapse_ws_lower(&tag.name),
        tag.target_rect.x.div_euclid(8),
        tag.target_rect.y.div_euclid(8)
    )
}

/// Builds one record per tag (reading order = ascending `tag_id`) with a deterministic stable
/// key. Priority: `uia_rt:{hwnd}:{r0}.{r1}...` >
/// `aid:{hwnd}:{role}:{automation_id}` > `sig:{hwnd}:{role}:{name}:{x/8}:{y/8}`. Keys shared by
/// several controls in the same epoch get `#0`, `#1`, ... suffixes in reading order.
pub fn assign_stable_keys(
    tags: &[SomTag],
    identities: &BTreeMap<u32, TagNativeIdentity>,
    checked_states: &BTreeMap<u32, bool>,
    scope_hwnd: Option<u64>,
) -> Vec<SnapshotTagRecord> {
    let mut ordered: Vec<&SomTag> = tags.iter().collect();
    ordered.sort_by_key(|t| t.tag_id);

    let base_keys: Vec<String> = ordered
        .iter()
        .map(|t| base_stable_key(t, identities.get(&t.tag_id), scope_hwnd))
        .collect();
    let mut totals: BTreeMap<&str, usize> = BTreeMap::new();
    for key in &base_keys {
        *totals.entry(key.as_str()).or_insert(0) += 1;
    }
    // Pre-seed `used` with every unique base key so a disambiguated `{base}#{ordinal}` suffix can
    // never collide with a distinct control whose literal `automation_id` already ends in `#0`.
    let mut used: BTreeSet<String> = totals
        .iter()
        .filter(|(_, &count)| count == 1)
        .map(|(&k, _)| k.to_string())
        .collect();
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();

    ordered
        .iter()
        .zip(&base_keys)
        .map(|(tag, base)| {
            let stable_key = if totals.get(base.as_str()).copied().unwrap_or(0) > 1 {
                let ordinal = seen.entry(base.as_str()).or_insert(0);
                let mut key = format!("{base}#{ordinal}");
                while !used.insert(key.clone()) {
                    *ordinal += 1;
                    key = format!("{base}#{ordinal}");
                }
                *ordinal += 1;
                key
            } else {
                base.clone()
            };
            let ident = identities.get(&tag.tag_id);
            SnapshotTagRecord {
                tag_id: tag.tag_id,
                stable_key,
                name: tag.name.clone(),
                control_type: tag.control_type.clone(),
                automation_id: ident.map(|i| i.automation_id.clone()).unwrap_or_default(),
                rect: tag.target_rect,
                center: tag.target_center,
                checked: checked_states.get(&tag.tag_id).copied(),
                expanded: ident.and_then(|i| i.expanded),
                value_preview: ident.and_then(|i| i.value_preview.clone()),
                context: ident.and_then(|i| i.context.clone()),
            }
        })
        .collect()
}

fn is_actionable_role(control_type: &str) -> bool {
    matches!(
        canonical_control_role(control_type).as_str(),
        "button"
            | "menuitem"
            | "link"
            | "option"
            | "radio"
            | "checkbox"
            | "combobox"
            | "tab"
            | "treeitem"
            | "textbox"
            | "slider"
            | "spinner"
    )
}

fn record_rank_key(
    rec: &SnapshotTagRecord,
    filter: &SnapshotFilter,
    has_query: bool,
) -> Option<(u8, u8, u32)> {
    let name_tier = filter.match_rank(rec)?;
    let key = if has_query {
        let role_tier = if is_actionable_role(&rec.control_type) { 0 } else { 1 };
        (name_tier, role_tier, rec.tag_id)
    } else {
        (0, 0, rec.tag_id)
    };
    Some(key)
}

/// Applies `filter` to `records`. With a query, results are ranked exact-name < prefix <
/// substring, then actionable roles before containers, then reading order; without one, reading
/// order is kept. `max_nodes` caps the result after ranking.
pub fn filter_and_rank_records(
    records: &[SnapshotTagRecord],
    filter: &SnapshotFilter,
) -> Vec<SnapshotTagRecord> {
    let has_query = !filter.query_clauses().is_empty();
    let mut ranked: Vec<((u8, u8, u32), &SnapshotTagRecord)> = records
        .iter()
        .filter_map(|rec| Some((record_rank_key(rec, filter, has_query)?, rec)))
        .collect();
    ranked.sort_by_key(|(key, _)| *key);
    let cap = filter.max_nodes.unwrap_or(usize::MAX);
    ranked
        .into_iter()
        .take(cap)
        .map(|(_, rec)| rec.clone())
        .collect()
}

/// Field-level differences between two observations of the same control, as `[old, new]` pairs.
fn diff_record_fields(prev: &SnapshotTagRecord, cur: &SnapshotTagRecord) -> Map<String, Value> {
    let mut changes = Map::new();
    if prev.name != cur.name {
        changes.insert("name".into(), json!([prev.name, cur.name]));
    }
    if prev.control_type != cur.control_type {
        changes.insert(
            "control_type".into(),
            json!([prev.control_type, cur.control_type]),
        );
    }
    if prev.checked != cur.checked {
        changes.insert("checked".into(), json!([prev.checked, cur.checked]));
    }
    if prev.expanded != cur.expanded {
        changes.insert("expanded".into(), json!([prev.expanded, cur.expanded]));
    }
    if prev.value_preview != cur.value_preview {
        changes.insert(
            "value_preview".into(),
            json!([prev.value_preview, cur.value_preview]),
        );
    }
    if prev.context != cur.context {
        changes.insert("context".into(), json!([prev.context, cur.context]));
    }
    if cur.rect.max_edge_delta(&prev.rect) > RECT_JITTER_TOLERANCE_PX {
        let rect_json = |r: &Rect| json!({ "x": r.x, "y": r.y, "width": r.width, "height": r.height });
        changes.insert(
            "rect".into(),
            json!([rect_json(&prev.rect), rect_json(&cur.rect)]),
        );
    }
    changes
}

/// Position-signature (`sig:`) keys embed an 8px bucket, so sub-tolerance jitter across a bucket
/// boundary would otherwise surface as a spurious remove + add. Pairs such leftovers 1:1 (reading
/// order) when role and name are identical and the rect moved within the jitter tolerance.
fn pair_jittered_signature_records<'a>(
    removed: &mut Vec<&'a SnapshotTagRecord>,
    added: &mut Vec<&'a SnapshotTagRecord>,
) -> Vec<(&'a SnapshotTagRecord, &'a SnapshotTagRecord)> {
    let mut pairs = Vec::new();
    let mut remaining_added: Vec<&SnapshotTagRecord> = Vec::with_capacity(added.len());
    for cur in added.drain(..) {
        let matched_idx = cur.stable_key.starts_with("sig:").then(|| {
            removed.iter().position(|prev| {
                prev.stable_key.starts_with("sig:")
                    && canonical_control_role(&prev.control_type)
                        == canonical_control_role(&cur.control_type)
                    && collapse_ws_lower(&prev.name) == collapse_ws_lower(&cur.name)
                    && cur.rect.max_edge_delta(&prev.rect) <= RECT_JITTER_TOLERANCE_PX
            })
        });
        match matched_idx.flatten() {
            Some(idx) => pairs.push((removed.remove(idx), cur)),
            None => remaining_added.push(cur),
        }
    }
    *added = remaining_added;
    pairs
}

fn full_baseline_payload(
    cur: &EpochSnapshot,
    filter: &SnapshotFilter,
    reason: &str,
    format: LegendFormat,
) -> Value {
    let legend: Vec<Value> = filter_and_rank_records(&cur.records, filter)
        .iter()
        .map(|r| r.to_legend_value(format))
        .collect();
    json!({
        "delta_mode": "full_baseline",
        "delta_fallback_reason": reason,
        "snapshot_epoch": cur.epoch,
        "total_node_count": cur.records.len(),
        "returned_node_count": legend.len(),
        "legend": legend,
    })
}

/// Diffs `cur` against a baseline from `history` using structured JSON entries (`LegendFormat::Json`).
pub fn compute_delta_payload(
    history: &SnapshotHistoryRing,
    cur: &EpochSnapshot,
    since_epoch: Option<u64>,
    filter: &SnapshotFilter,
) -> Value {
    compute_delta_payload_with_format(history, cur, since_epoch, filter, LegendFormat::Json)
}

/// Diffs `cur` against a baseline from `history`: the exact `since_epoch` when given, else the
/// most recent older snapshot on the same `(surface_key, scope_hwnd)`. Falls back to a
/// `full_baseline` payload (filtered legend) when no comparable baseline exists, formatting
/// `legend` and incremental `delta.added` according to `format`.
pub fn compute_delta_payload_with_format(
    history: &SnapshotHistoryRing,
    cur: &EpochSnapshot,
    since_epoch: Option<u64>,
    filter: &SnapshotFilter,
    format: LegendFormat,
) -> Value {
    let same_scope =
        |s: &EpochSnapshot| s.surface_key == cur.surface_key && s.scope_hwnd == cur.scope_hwnd;
    let baseline = match since_epoch {
        Some(epoch) => match history.find_epoch(epoch).filter(|s| s.epoch < cur.epoch) {
            None => return full_baseline_payload(cur, filter, "since_epoch_not_found", format),
            Some(s) if !same_scope(s) => {
                return full_baseline_payload(cur, filter, "surface_or_window_changed", format);
            }
            Some(s) => s,
        },
        None => match history.latest_matching_before(cur.epoch, &cur.surface_key, cur.scope_hwnd)
        {
            Some(s) => s,
            None => {
                let reason = if history.latest_before(cur.epoch).is_some() {
                    "surface_or_window_changed"
                } else {
                    "no_baseline_snapshot"
                };
                return full_baseline_payload(cur, filter, reason, format);
            }
        },
    };

    let prev_by_key: BTreeMap<&str, &SnapshotTagRecord> = baseline
        .records
        .iter()
        .map(|r| (r.stable_key.as_str(), r))
        .collect();
    let cur_keys: BTreeSet<&str> = cur.records.iter().map(|r| r.stable_key.as_str()).collect();

    let mut matched: Vec<(&SnapshotTagRecord, &SnapshotTagRecord)> = Vec::new();
    let mut added: Vec<&SnapshotTagRecord> = Vec::new();
    for rec in &cur.records {
        match prev_by_key.get(rec.stable_key.as_str()) {
            Some(prev) => matched.push((prev, rec)),
            None => added.push(rec),
        }
    }
    let mut removed: Vec<&SnapshotTagRecord> = baseline
        .records
        .iter()
        .filter(|r| !cur_keys.contains(r.stable_key.as_str()))
        .collect();
    matched.extend(pair_jittered_signature_records(&mut removed, &mut added));
    matched.sort_by_key(|(_, cur_rec)| cur_rec.tag_id);

    let has_query = !filter.query_clauses().is_empty();
    let cap = filter.max_nodes.unwrap_or(usize::MAX);
    let mut truncated = false;
    let mut unchanged_count = 0usize;

    let mut ranked_changed: Vec<((u8, u8, u32), &SnapshotTagRecord, &SnapshotTagRecord, Map<String, Value>)> =
        Vec::new();
    for (prev, cur_rec) in matched {
        let changes = diff_record_fields(prev, cur_rec);
        if changes.is_empty() {
            unchanged_count += 1;
            continue;
        }
        let rank_key = match (
            record_rank_key(cur_rec, filter, has_query),
            record_rank_key(prev, filter, has_query),
        ) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => continue,
        };
        ranked_changed.push((rank_key, prev, cur_rec, changes));
    }
    ranked_changed.sort_by_key(|(key, _, _, _)| *key);
    if ranked_changed.len() > cap {
        truncated = true;
    }
    let changed_out: Vec<Value> = ranked_changed
        .into_iter()
        .take(cap)
        .map(|(_, prev, cur_rec, changes)| {
            let mut entry = cur_rec.to_legend_entry();
            if prev.tag_id != cur_rec.tag_id {
                entry["prev_tag_id"] = Value::from(prev.tag_id);
            }
            entry["changes"] = Value::Object(changes);
            entry
        })
        .collect();

    let mut ranked_added: Vec<((u8, u8, u32), &SnapshotTagRecord)> = added
        .into_iter()
        .filter_map(|rec| Some((record_rank_key(rec, filter, has_query)?, rec)))
        .collect();
    ranked_added.sort_by_key(|(key, _)| *key);
    if ranked_added.len() > cap {
        truncated = true;
    }
    let added_out: Vec<Value> = ranked_added
        .into_iter()
        .take(cap)
        .map(|(_, rec)| rec.to_legend_value(format))
        .collect();

    let mut ranked_removed: Vec<((u8, u8, u32), &SnapshotTagRecord)> = removed
        .into_iter()
        .filter_map(|rec| Some((record_rank_key(rec, filter, has_query)?, rec)))
        .collect();
    ranked_removed.sort_by_key(|(key, _)| *key);
    if ranked_removed.len() > cap {
        truncated = true;
    }
    let removed_out: Vec<Value> = ranked_removed
        .into_iter()
        .take(cap)
        .map(|(_, rec)| {
            json!({
                "prev_tag_id": rec.tag_id,
                "name": rec.name,
                "control_type": rec.control_type,
            })
        })
        .collect();

    let mut payload = json!({
        "delta_mode": "incremental",
        "snapshot_epoch": cur.epoch,
        "delta_base_epoch": baseline.epoch,
        "total_node_count": cur.records.len(),
        "unchanged_count": unchanged_count,
        "delta": {
            "added": added_out,
            "changed": changed_out,
            "removed": removed_out,
        },
    });
    if truncated {
        payload["delta_truncated"] = Value::Bool(true);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(tag_id: u32, name: &str, control_type: &str, x: i32, y: i32) -> SomTag {
        let rect = Rect::new(x, y, 80, 24);
        SomTag {
            tag_id,
            label_rect: Rect::new(x, y, 16, 12),
            target_rect: rect,
            target_center: rect.center(),
            name: name.to_string(),
            control_type: control_type.to_string(),
        }
    }

    fn ident_aid(aid: &str) -> TagNativeIdentity {
        TagNativeIdentity {
            win32_hwnd: Some(0x10),
            automation_id: aid.to_string(),
            ..Default::default()
        }
    }

    fn ident_rt(rt: &[i32]) -> TagNativeIdentity {
        TagNativeIdentity {
            win32_hwnd: Some(0x10),
            uia_runtime_id: rt.to_vec(),
            ..Default::default()
        }
    }

    fn records_of(
        tags: &[SomTag],
        idents: &[(u32, TagNativeIdentity)],
        checked: &[(u32, bool)],
    ) -> Vec<SnapshotTagRecord> {
        let identities: BTreeMap<u32, TagNativeIdentity> = idents.iter().cloned().collect();
        let checked_states: BTreeMap<u32, bool> = checked.iter().copied().collect();
        assign_stable_keys(tags, &identities, &checked_states, Some(0x10))
    }

    fn snap(epoch: u64, surface: &str, hwnd: Option<u64>, records: Vec<SnapshotTagRecord>) -> EpochSnapshot {
        EpochSnapshot {
            epoch,
            surface_key: surface.to_string(),
            scope_hwnd: hwnd,
            records,
        }
    }

    fn names(v: &Value) -> Vec<String> {
        v.as_array()
            .expect("array")
            .iter()
            .map(|e| e["name"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn sample_records() -> Vec<SnapshotTagRecord> {
        records_of(
            &[
                tag(1, "File", "MenuItem", 0, 0),
                tag(2, "Save As...", "Button", 100, 40),
                tag(3, "Save", "Button", 200, 40),
                tag(4, "Autosave settings", "Pane", 300, 40),
                tag(5, "Export PDF", "Hyperlink", 400, 40),
                tag(6, "File name", "Edit", 0, 80),
                tag(7, "Don't save", "Button", 100, 80),
            ],
            &[(6, ident_aid("fileNameBox"))],
            &[],
        )
    }

    #[test]
    fn stable_key_priority_and_duplicate_suffixes() {
        let recs = records_of(
            &[
                tag(1, "Rt Button", "Button", 0, 60),
                tag(2, "Aid Button", "SplitButton", 0, 90),
                tag(3, "  Plain   Label ", "Button", 17, 121),
                tag(4, "Edit", "Button", 40, 200),
                tag(5, "Edit", "Button", 44, 203),
            ],
            &[
                (1, ident_rt(&[42, 7, 9])),
                (2, ident_aid("btnAid")),
            ],
            &[],
        );
        let keys: Vec<&str> = recs.iter().map(|r| r.stable_key.as_str()).collect();
        assert_eq!(keys[0], "uia_rt:16:42.7.9");
        assert_eq!(keys[1], "aid:16:button:btnAid");
        assert_eq!(keys[2], "sig:16:button:plain label:2:15");
        assert_eq!(keys[3], "sig:16:button:edit:5:25#0");
        assert_eq!(keys[4], "sig:16:button:edit:5:25#1");
        let unique: BTreeSet<&str> = keys.iter().copied().collect();
        assert_eq!(unique.len(), recs.len(), "sibling controls must never collide");
    }

    #[test]
    fn filter_multi_token_and_or_query() {
        let recs = sample_records();
        let and_filter = SnapshotFilter {
            query: Some("save as".into()),
            ..Default::default()
        };
        let got = filter_and_rank_records(&recs, &and_filter);
        assert_eq!(got.iter().map(|r| r.tag_id).collect::<Vec<_>>(), vec![2]);

        let or_filter = SnapshotFilter {
            query: Some("export | FILENAMEBOX".into()),
            ..Default::default()
        };
        let got = filter_and_rank_records(&recs, &or_filter);
        assert_eq!(got.iter().map(|r| r.tag_id).collect::<Vec<_>>(), vec![5, 6]);

        let role_token = SnapshotFilter {
            query: Some("link".into()),
            ..Default::default()
        };
        let got = filter_and_rank_records(&recs, &role_token);
        assert_eq!(got.iter().map(|r| r.tag_id).collect::<Vec<_>>(), vec![5]);
    }

    #[test]
    fn filter_canonical_roles_ranking_and_max_nodes() {
        let recs = sample_records();
        let ranked = filter_and_rank_records(
            &recs,
            &SnapshotFilter {
                query: Some("save".into()),
                ..Default::default()
            },
        );
        // exact "Save" (3) < prefix "Save As..." (2) < substring: actionable "Don't save" (7)
        // before container "Autosave settings" (4).
        assert_eq!(
            ranked.iter().map(|r| r.tag_id).collect::<Vec<_>>(),
            vec![3, 2, 7, 4]
        );

        let capped = filter_and_rank_records(
            &recs,
            &SnapshotFilter {
                query: Some("save".into()),
                max_nodes: Some(2),
                ..Default::default()
            },
        );
        assert_eq!(capped.iter().map(|r| r.tag_id).collect::<Vec<_>>(), vec![3, 2]);

        // "textbox" canonicalizes to the same role as UIA "Edit"; "link" matches "Hyperlink".
        let by_role = filter_and_rank_records(
            &recs,
            &SnapshotFilter {
                roles: vec!["TextBox".into(), "link".into()],
                ..Default::default()
            },
        );
        assert_eq!(by_role.iter().map(|r| r.tag_id).collect::<Vec<_>>(), vec![5, 6]);

        let role_and_query = filter_and_rank_records(
            &recs,
            &SnapshotFilter {
                query: Some("save".into()),
                roles: vec!["button".into()],
                max_nodes: None,
            },
        );
        assert_eq!(
            role_and_query.iter().map(|r| r.tag_id).collect::<Vec<_>>(),
            vec![3, 2, 7]
        );
        assert!(SnapshotFilter::default().is_noop());
        assert_eq!(
            filter_and_rank_records(&recs, &SnapshotFilter::default()).len(),
            recs.len()
        );
    }

    #[test]
    fn filter_from_args_validates_types() {
        let f = SnapshotFilter::from_args(&json!({
            "query": "  next ", "roles": ["Button", " "], "max_nodes": 5
        }))
        .expect("valid");
        assert_eq!(f.query.as_deref(), Some("next"));
        assert_eq!(f.roles, vec!["Button".to_string()]);
        assert_eq!(f.max_nodes, Some(5));
        let f = SnapshotFilter::from_args(&json!({ "roles": "button, link" })).expect("valid");
        assert_eq!(f.roles, vec!["button".to_string(), "link".to_string()]);
        assert!(SnapshotFilter::from_args(&json!({})).expect("valid").is_noop());
        assert!(SnapshotFilter::from_args(&json!({ "query": 5 })).is_err());
        assert!(SnapshotFilter::from_args(&json!({ "roles": [1] })).is_err());
        assert!(SnapshotFilter::from_args(&json!({ "max_nodes": 0 })).is_err());
        assert!(SnapshotFilter::from_args(&json!({ "max_nodes": "3" })).is_err());
    }

    #[test]
    fn delta_matches_stable_keys_across_renumbered_tags() {
        let mut ring = SnapshotHistoryRing::new();
        let base = records_of(
            &[
                tag(1, "Back", "Button", 0, 0),
                tag(2, "Next", "Button", 100, 0),
                tag(3, "Agree", "CheckBox", 0, 40),
                tag(4, "Legacy", "Button", 0, 80),
            ],
            &[
                (1, ident_rt(&[1, 1])),
                (2, ident_rt(&[1, 2])),
                (3, ident_rt(&[1, 3])),
                (4, ident_rt(&[1, 4])),
            ],
            &[(3, false)],
        );
        ring.push(snap(1, "desktop", Some(0x10), base));

        // A banner was inserted on top: every surviving control is renumbered.
        let next = records_of(
            &[
                tag(1, "Banner", "Hyperlink", 0, -30),
                tag(2, "Back", "Button", 0, 0),
                tag(3, "Next", "Button", 100, 0),
                tag(4, "Agree", "CheckBox", 0, 40),
            ],
            &[
                (1, ident_rt(&[1, 9])),
                (2, ident_rt(&[1, 1])),
                (3, ident_rt(&[1, 2])),
                (4, ident_rt(&[1, 3])),
            ],
            &[(4, true)],
        );
        let cur = snap(2, "desktop", Some(0x10), next);
        ring.push(cur.clone());

        let out = compute_delta_payload(&ring, &cur, None, &SnapshotFilter::default());
        assert_eq!(out["delta_mode"], "incremental");
        assert_eq!(out["snapshot_epoch"], 2);
        assert_eq!(out["delta_base_epoch"], 1);
        assert_eq!(out["total_node_count"], 4);
        assert_eq!(out["unchanged_count"], 2);
        assert_eq!(names(&out["delta"]["added"]), vec!["Banner"]);
        assert_eq!(names(&out["delta"]["removed"]), vec!["Legacy"]);
        assert_eq!(out["delta"]["removed"][0]["prev_tag_id"], 4);
        let changed = &out["delta"]["changed"];
        assert_eq!(names(changed), vec!["Agree"]);
        assert_eq!(changed[0]["tag_id"], 4);
        assert_eq!(changed[0]["prev_tag_id"], 3);
        assert_eq!(changed[0]["changes"]["checked"], json!([false, true]));
        assert!(changed[0]["changes"].get("rect").is_none());
    }

    #[test]
    fn delta_jitter_tolerance_and_field_changes() {
        let mut ring = SnapshotHistoryRing::new();
        let idents = [
            (1, ident_aid("a")),
            (2, ident_aid("b")),
            (3, ident_aid("c")),
            (4, ident_aid("d")),
        ];
        let mut base = records_of(
            &[
                tag(1, "Steady", "Button", 10, 10),
                tag(2, "Mover", "Button", 10, 50),
                tag(3, "Path", "Edit", 10, 90),
                tag(4, "Advanced", "TreeItem", 10, 130),
            ],
            &idents,
            &[],
        );
        base[2].value_preview = Some("C:\\old".into());
        base[3].expanded = Some(false);
        ring.push(snap(5, "background_window", Some(0x10), base));

        let mut next = records_of(
            &[
                tag(1, "Steady", "Button", 16, 10),  // 6px: ignored
                tag(2, "Mover", "Button", 17, 50),   // 7px: reported
                tag(3, "Path", "Edit", 10, 90),
                tag(4, "Advanced options", "TreeItem", 10, 130),
            ],
            &idents,
            &[],
        );
        next[2].value_preview = Some("C:\\new".into());
        next[3].expanded = Some(true);
        let cur = snap(6, "background_window", Some(0x10), next);
        ring.push(cur.clone());

        let out = compute_delta_payload(&ring, &cur, Some(5), &SnapshotFilter::default());
        assert_eq!(out["delta_mode"], "incremental");
        assert_eq!(out["unchanged_count"], 1);
        assert!(out["delta"]["added"].as_array().expect("added").is_empty());
        assert!(out["delta"]["removed"].as_array().expect("removed").is_empty());
        let changed = out["delta"]["changed"].as_array().expect("changed");
        assert_eq!(changed.len(), 3);
        assert_eq!(changed[0]["name"], "Mover");
        assert_eq!(changed[0]["changes"]["rect"][0]["x"], 10);
        assert_eq!(changed[0]["changes"]["rect"][1]["x"], 17);
        assert_eq!(
            changed[1]["changes"]["value_preview"],
            json!(["C:\\old", "C:\\new"])
        );
        assert_eq!(changed[1]["value_preview"], "C:\\new");
        assert_eq!(changed[2]["changes"]["expanded"], json!([false, true]));
        assert_eq!(
            changed[2]["changes"]["name"],
            json!(["Advanced", "Advanced options"])
        );

        // A filter keeps a changed control when either its old or new state matches.
        let filtered = compute_delta_payload(
            &ring,
            &cur,
            Some(5),
            &SnapshotFilter {
                query: Some("options | path".into()),
                ..Default::default()
            },
        );
        assert_eq!(names(&filtered["delta"]["changed"]), vec!["Path", "Advanced options"]);
        assert_eq!(filtered["unchanged_count"], 1);
    }

    #[test]
    fn delta_signature_keys_ignore_jitter_across_bucket_boundary() {
        let mut ring = SnapshotHistoryRing::new();
        // x = 15 -> bucket 1, x = 17 -> bucket 2: a 2px jitter that flips the `sig:` key.
        let base = records_of(&[tag(1, "OK", "Button", 15, 15)], &[], &[]);
        let next = records_of(&[tag(1, "OK", "Button", 17, 15)], &[], &[]);
        assert_ne!(base[0].stable_key, next[0].stable_key);
        ring.push(snap(1, "desktop", None, base));
        let cur = snap(2, "desktop", None, next);
        ring.push(cur.clone());
        let out = compute_delta_payload(&ring, &cur, None, &SnapshotFilter::default());
        assert_eq!(out["delta_mode"], "incremental");
        assert_eq!(out["unchanged_count"], 1);
        assert!(out["delta"]["added"].as_array().expect("added").is_empty());
        assert!(out["delta"]["removed"].as_array().expect("removed").is_empty());

        // Beyond the tolerance the old position is removed and the new one is added.
        let far = records_of(&[tag(1, "OK", "Button", 300, 15)], &[], &[]);
        let cur_far = snap(3, "desktop", None, far);
        ring.push(cur_far.clone());
        let out = compute_delta_payload(&ring, &cur_far, None, &SnapshotFilter::default());
        assert_eq!(names(&out["delta"]["added"]), vec!["OK"]);
        assert_eq!(names(&out["delta"]["removed"]), vec!["OK"]);
    }

    #[test]
    fn delta_falls_back_to_full_baseline() {
        let mut ring = SnapshotHistoryRing::with_capacity(2);
        let recs = || records_of(&[tag(1, "Go", "Button", 0, 0), tag(2, "Stop", "Button", 0, 40)], &[], &[]);

        // First snapshot ever: nothing to diff against.
        let first = snap(1, "desktop", Some(0x10), recs());
        ring.push(first.clone());
        let out = compute_delta_payload(&ring, &first, None, &SnapshotFilter::default());
        assert_eq!(out["delta_mode"], "full_baseline");
        assert_eq!(out["delta_fallback_reason"], "no_baseline_snapshot");
        assert_eq!(out["snapshot_epoch"], 1);
        assert_eq!(out["total_node_count"], 2);
        assert_eq!(out["returned_node_count"], 2);
        assert_eq!(names(&out["legend"]), vec!["Go", "Stop"]);

        // Different window on the same surface.
        let other_hwnd = snap(2, "desktop", Some(0x20), recs());
        ring.push(other_hwnd.clone());
        let out = compute_delta_payload(&ring, &other_hwnd, None, &SnapshotFilter::default());
        assert_eq!(out["delta_mode"], "full_baseline");
        assert_eq!(out["delta_fallback_reason"], "surface_or_window_changed");

        // Explicit `since_epoch` pointing at another surface.
        let other_surface = snap(3, "bound_window_alt", Some(0x20), recs());
        ring.push(other_surface.clone());
        let out = compute_delta_payload(&ring, &other_surface, Some(2), &SnapshotFilter::default());
        assert_eq!(out["delta_fallback_reason"], "surface_or_window_changed");

        // Epoch 1 was evicted by the capacity-2 ring; the filtered legend is still returned.
        assert_eq!(ring.len(), 2);
        assert!(ring.find_epoch(1).is_none());
        let filter = SnapshotFilter {
            query: Some("stop".into()),
            ..Default::default()
        };
        let out = compute_delta_payload(&ring, &other_surface, Some(1), &filter);
        assert_eq!(out["delta_mode"], "full_baseline");
        assert_eq!(out["delta_fallback_reason"], "since_epoch_not_found");
        assert_eq!(out["total_node_count"], 2);
        assert_eq!(out["returned_node_count"], 1);
        assert_eq!(names(&out["legend"]), vec!["Stop"]);

        // `since_epoch` naming the current epoch itself is not a usable baseline.
        let out = compute_delta_payload(&ring, &other_surface, Some(3), &SnapshotFilter::default());
        assert_eq!(out["delta_fallback_reason"], "since_epoch_not_found");
    }

    #[test]
    fn ring_epochs_are_unique_and_monotonic() {
        let mut ring = SnapshotHistoryRing::new();
        assert_eq!(ring.capacity(), SnapshotHistoryRing::DEFAULT_CAPACITY);
        assert!(ring.is_empty());
        // A backend that never advances its epoch still yields distinct snapshot epochs.
        let e0 = ring.allocate_epoch(0);
        ring.push(snap(e0, "desktop", None, Vec::new()));
        let e1 = ring.allocate_epoch(0);
        ring.push(snap(e1, "desktop", None, Vec::new()));
        assert_eq!((e0, e1), (0, 1));
        // A backend epoch that jumped ahead is adopted as-is.
        let e2 = ring.allocate_epoch(40);
        assert_eq!(e2, 40);
        ring.push(snap(e2, "desktop", None, Vec::new()));
        assert_eq!(ring.allocate_epoch(40), 41);
        assert_eq!(ring.latest().map(|s| s.epoch), Some(40));
        for i in 0..20 {
            let e = ring.allocate_epoch(0);
            ring.push(snap(e, "desktop", None, Vec::new()));
            assert!(ring.len() <= ring.capacity(), "iteration {i}");
        }
        assert_eq!(ring.len(), SnapshotHistoryRing::DEFAULT_CAPACITY);
    }

    #[test]
    fn delta_max_nodes_caps_each_list_and_flags_truncation() {
        let mut ring = SnapshotHistoryRing::new();
        ring.push(snap(1, "desktop", None, Vec::new()));
        let recs = records_of(
            &[
                tag(1, "A", "Button", 0, 0),
                tag(2, "B", "Button", 0, 40),
                tag(3, "C", "Button", 0, 80),
            ],
            &[],
            &[],
        );
        let cur = snap(2, "desktop", None, recs);
        ring.push(cur.clone());
        let out = compute_delta_payload(
            &ring,
            &cur,
            None,
            &SnapshotFilter {
                max_nodes: Some(2),
                ..Default::default()
            },
        );
        assert_eq!(names(&out["delta"]["added"]), vec!["A", "B"]);
        assert_eq!(out["delta_truncated"], true);
        assert_eq!(out["total_node_count"], 3);
    }

    #[test]
    fn delta_max_nodes_ranks_exact_query_match_before_earlier_substring_container() {
        let mut ring = SnapshotHistoryRing::new();
        let prev = snap(
            1,
            "desktop",
            Some(0x10),
            records_of(
                &[
                    tag(1, "Autosave settings", "Pane", 0, 0),
                    tag(2, "Save", "Button", 0, 40),
                    tag(3, "Old autosave panel", "Pane", 0, 80),
                    tag(4, "Save", "Button", 0, 120),
                ],
                &[
                    (1, ident_aid("p1")),
                    (2, ident_aid("b_save_changed")),
                    (3, ident_aid("p_rem")),
                    (4, ident_aid("b_rem")),
                ],
                &[],
            ),
        );
        ring.push(prev);

        // Epoch 2:
        // - changed: tag 1 (container substring) AND tag 2 (exact button "Save") both moved
        // - added: tag 5 (container substring) AND tag 6 (exact button "Save")
        // - removed: tag 3 (container substring) AND tag 4 (exact button "Save")
        let cur = snap(
            2,
            "desktop",
            Some(0x10),
            records_of(
                &[
                    tag(1, "Autosave settings", "Pane", 30, 0),
                    tag(2, "Save", "Button", 30, 40),
                    tag(5, "Autosave banner", "Pane", 0, 160),
                    tag(6, "Save", "Button", 0, 200),
                ],
                &[
                    (1, ident_aid("p1")),
                    (2, ident_aid("b_save_changed")),
                    (5, ident_aid("p_add")),
                    (6, ident_aid("b_add")),
                ],
                &[],
            ),
        );
        ring.push(cur.clone());

        let out = compute_delta_payload(
            &ring,
            &cur,
            None,
            &SnapshotFilter {
                query: Some("Save".into()),
                max_nodes: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(out["delta_mode"], "incremental");
        assert_eq!(out["delta_truncated"], true);
        assert_eq!(names(&out["delta"]["added"]), vec!["Save"]);
        assert_eq!(names(&out["delta"]["changed"]), vec!["Save"]);
        assert_eq!(names(&out["delta"]["removed"]), vec!["Save"]);
    }

    #[test]
    fn duplicate_stable_key_disambiguation_never_collides_with_literal_hash_suffix() {
        let recs = records_of(
            &[
                tag(1, "First", "Button", 0, 0),
                tag(2, "Second", "Button", 0, 40),
                tag(3, "LiteralZero", "Button", 0, 80),
            ],
            &[
                (1, ident_aid("btn")),
                (2, ident_aid("btn")),
                (3, ident_aid("btn#0")),
            ],
            &[],
        );
        let unique: BTreeSet<&str> = recs.iter().map(|r| r.stable_key.as_str()).collect();
        assert_eq!(
            unique.len(),
            3,
            "all 3 controls must get distinct stable keys, got: {:?}",
            recs.iter().map(|r| &r.stable_key).collect::<Vec<_>>()
        );
    }
}
