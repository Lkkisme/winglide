#![forbid(unsafe_code)]
//! Desktop-only plain-text application playbooks (`APP.md`) and saved Rhai micro-scripts stored
//! under `%LOCALAPPDATA%\winglide\playbooks\app\<exe>__<class>\`.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use crate::types::{
    contains_unredacted_secret_or_pii, is_win32_reserved_device_stem, now_epoch_ms,
    redact_sensitive_text, sanitize_single_line, WinglideError, WinglideResult,
};

pub const MAX_APP_MD_LINES: usize = 60;
pub const MAX_APP_MD_BYTES: usize = 6 * 1024;
pub const MAX_PLAYBOOK_SCRIPT_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybookBundle {
    pub target_key: String,
    pub app_md_sha256: Option<String>,
    pub app_md: Option<String>,
    pub recipes: Vec<SavedRecipeSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedRecipeSummary {
    pub recipe_id: String,
    pub description: String,
    pub read_only: bool,
    pub verified_runs: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedRecipe {
    pub recipe_id: String,
    pub description: String,
    pub read_only: bool,
    pub verified_runs: u32,
    pub updated_at_ms: u64,
    pub script: String,
}

pub fn default_playbooks_root() -> PathBuf {
    if let Ok(override_dir) = std::env::var("WINGLIDE_PLAYBOOKS_DIR") {
        if !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir.trim());
        }
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        if !local_app.trim().is_empty() {
            return PathBuf::from(local_app).join("winglide").join("playbooks");
        }
    }
    std::env::temp_dir().join("winglide").join("playbooks")
}

pub fn sanitize_slug(raw: &str) -> String {
    let trimmed = raw.trim();
    let has_lossy = !trimmed.is_ascii()
        || trimmed.chars().any(|c| {
            !(c.is_ascii_alphanumeric()
                || c == '_'
                || c == '-'
                || c == '.'
                || c.is_ascii_whitespace())
        });
    let mut out = String::new();
    let mut truncated = false;
    for ch in trimmed.to_ascii_lowercase().chars() {
        if out.len() >= 48 {
            truncated = true;
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let clean = out.trim_matches('_').to_string();
    if !has_lossy && !truncated && !clean.is_empty() && !is_win32_reserved_device_stem(&clean) {
        return clean;
    }
    let digest = sha256_hex(trimmed.as_bytes());
    let short_hash = &digest[..10];
    if clean.is_empty() || is_win32_reserved_device_stem(&clean) {
        format!("s_{short_hash}")
    } else {
        let prefix: String = clean.chars().take(36).collect();
        let prefix = prefix.trim_end_matches('_');
        if prefix.is_empty() {
            format!("s_{short_hash}")
        } else {
            format!("{prefix}_{short_hash}")
        }
    }
}

fn validate_recipe_id(raw: &str) -> WinglideResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WinglideError::InvalidArgument(
            "recipe_id must be non-empty".into(),
        ));
    }
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    if is_win32_reserved_device_stem(trimmed) || is_win32_reserved_device_stem(stem) {
        return Err(WinglideError::InvalidArgument(format!(
            "recipe_id '{trimmed}' is a reserved Windows device name"
        )));
    }
    Ok(sanitize_slug(trimmed))
}

pub fn desktop_target_key(exe_stem: &str, class_name: &str) -> String {
    format!(
        "app/{}__{}",
        sanitize_slug(exe_stem),
        sanitize_slug(class_name)
    )
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn target_dir(root: &Path, target_key: &str) -> WinglideResult<PathBuf> {
    let rest = target_key.strip_prefix("app/").ok_or_else(|| {
        WinglideError::InvalidArgument(format!(
            "target_key must start with 'app/' (desktop-only): '{target_key}'"
        ))
    })?;
    if rest.is_empty()
        || rest.len() > 120
        || !rest
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        || rest.split("__").any(is_win32_reserved_device_stem)
    {
        return Err(WinglideError::InvalidArgument(format!(
            "invalid desktop target_key '{target_key}'"
        )));
    }
    Ok(root.join("app").join(rest))
}

pub fn load_playbook_bundle(root: &Path, target_key: &str) -> WinglideResult<PlaybookBundle> {
    let dir = target_dir(root, target_key)?;
    let md_path = dir.join("APP.md");
    let (app_md, app_md_sha256) = if md_path.is_file() {
        let bytes = std::fs::read(&md_path)
            .map_err(|e| WinglideError::IoError(format!("read APP.md: {e}")))?;
        let text = String::from_utf8_lossy(&bytes).to_string();
        (Some(text), Some(sha256_hex(&bytes)))
    } else {
        (None, None)
    };

    let mut recipes = Vec::new();
    let recipes_dir = dir.join("recipes");
    if recipes_dir.is_dir() {
        let rd = std::fs::read_dir(&recipes_dir)
            .map_err(|e| WinglideError::IoError(format!("read recipes dir: {e}")))?;
        for ent_res in rd {
            let ent = ent_res
                .map_err(|e| WinglideError::IoError(format!("read recipes dir entry: {e}")))?;
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let raw = std::fs::read_to_string(&p)
                .map_err(|e| WinglideError::IoError(format!("read recipe '{}': {e}", p.display())))?;
            let r: SavedRecipe = serde_json::from_str(&raw).map_err(|e| {
                WinglideError::SerializationError(format!("parse recipe '{}': {e}", p.display()))
            })?;
            recipes.push(SavedRecipeSummary {
                recipe_id: r.recipe_id,
                description: r.description,
                read_only: r.read_only,
                verified_runs: r.verified_runs,
            });
        }
    }
    recipes.sort_by(|a, b| a.recipe_id.cmp(&b.recipe_id));
    Ok(PlaybookBundle {
        target_key: target_key.to_string(),
        app_md_sha256,
        app_md,
        recipes,
    })
}

pub fn save_app_md(
    root: &Path,
    target_key: &str,
    content: &str,
    expected_sha256: Option<&str>,
) -> WinglideResult<String> {
    save_app_md_checked(root, target_key, content, expected_sha256, false)
}

pub fn save_app_md_checked(
    root: &Path,
    target_key: &str,
    content: &str,
    expected_sha256: Option<&str>,
    dry_run: bool,
) -> WinglideResult<String> {
    if content.len() > MAX_APP_MD_BYTES {
        return Err(WinglideError::InvalidArgument(format!(
            "APP.md exceeds {MAX_APP_MD_BYTES} bytes"
        )));
    }
    if content.lines().count() > MAX_APP_MD_LINES {
        return Err(WinglideError::InvalidArgument(format!(
            "APP.md exceeds {MAX_APP_MD_LINES} lines"
        )));
    }
    if contains_unredacted_secret_or_pii(content) {
        return Err(WinglideError::InvalidArgument(
            "APP.md rejected: contains unredacted token or email address".into(),
        ));
    }
    let dir = target_dir(root, target_key)?;
    let md_path = dir.join("APP.md");
    if let Some(exp) = expected_sha256 {
        let cur = if md_path.is_file() {
            let b = std::fs::read(&md_path)
                .map_err(|e| WinglideError::IoError(format!("read APP.md: {e}")))?;
            Some(sha256_hex(&b))
        } else {
            None
        };
        if cur.as_deref() != Some(exp) {
            return Err(WinglideError::InvalidArgument(
                "APP.md optimistic lock mismatch (expected_sha256 stale)".into(),
            ));
        }
    }
    let bytes = content.as_bytes();
    if !dry_run {
        std::fs::create_dir_all(&dir)
            .map_err(|e| WinglideError::IoError(format!("create playbook dir: {e}")))?;
        std::fs::write(&md_path, bytes)
            .map_err(|e| WinglideError::IoError(format!("write APP.md: {e}")))?;
    }
    Ok(sha256_hex(bytes))
}

pub fn save_recipe(
    root: &Path,
    target_key: &str,
    recipe_id: &str,
    description: &str,
    script: &str,
    read_only: bool,
) -> WinglideResult<SavedRecipe> {
    save_recipe_checked(root, target_key, recipe_id, description, script, read_only, false)
}

pub fn save_recipe_checked(
    root: &Path,
    target_key: &str,
    recipe_id: &str,
    description: &str,
    script: &str,
    read_only: bool,
    dry_run: bool,
) -> WinglideResult<SavedRecipe> {
    let clean_id = validate_recipe_id(recipe_id)?;
    if script.trim().is_empty() || script.len() > MAX_PLAYBOOK_SCRIPT_BYTES {
        return Err(WinglideError::InvalidArgument(
            "recipe script must be non-empty and <= 16 KB".into(),
        ));
    }
    if contains_unredacted_secret_or_pii(script) {
        return Err(WinglideError::InvalidArgument(
            "recipe script rejected: contains unredacted token or email".into(),
        ));
    }
    let dir = target_dir(root, target_key)?.join("recipes");
    let path = dir.join(format!("{clean_id}.json"));
    // Execution-count conservation: preserve `verified_runs` only when re-saving identical script
    // text; brand-new or modified scripts start at 0 until verified by `run_recipe`.
    let verified_runs = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<SavedRecipe>(&s).ok())
        .filter(|prev| prev.script == script)
        .map(|prev| prev.verified_runs)
        .unwrap_or(0);
    let recipe = SavedRecipe {
        recipe_id: clean_id,
        description: sanitize_single_line(&redact_sensitive_text(description), 160),
        read_only,
        verified_runs,
        updated_at_ms: now_epoch_ms(),
        script: script.to_string(),
    };
    if !dry_run {
        std::fs::create_dir_all(&dir)
            .map_err(|e| WinglideError::IoError(format!("create recipes dir: {e}")))?;
        let json = serde_json::to_string_pretty(&recipe)
            .map_err(|e| WinglideError::SerializationError(e.to_string()))?;
        std::fs::write(&path, json)
            .map_err(|e| WinglideError::IoError(format!("write recipe: {e}")))?;
    }
    Ok(recipe)
}

pub fn load_recipe(root: &Path, target_key: &str, recipe_id: &str) -> WinglideResult<SavedRecipe> {
    let clean_id = validate_recipe_id(recipe_id)?;
    let path = target_dir(root, target_key)?
        .join("recipes")
        .join(format!("{clean_id}.json"));
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| WinglideError::IoError(format!("recipe '{clean_id}' not found: {e}")))?;
    serde_json::from_str(&raw).map_err(|e| WinglideError::SerializationError(e.to_string()))
}

/// Persists a verified execution increment (`verified_runs += 1`) strictly after `run_recipe`
/// finishes with `outcome.ok == true` outside dry-run.
pub fn record_recipe_verified_run(
    root: &Path,
    target_key: &str,
    recipe_id: &str,
) -> WinglideResult<u32> {
    let clean_id = validate_recipe_id(recipe_id)?;
    let path = target_dir(root, target_key)?
        .join("recipes")
        .join(format!("{clean_id}.json"));
    let mut recipe = load_recipe(root, target_key, recipe_id)?;
    recipe.verified_runs = recipe.verified_runs.saturating_add(1);
    recipe.updated_at_ms = now_epoch_ms();
    let json = serde_json::to_string_pretty(&recipe)
        .map_err(|e| WinglideError::SerializationError(e.to_string()))?;
    std::fs::write(&path, json)
        .map_err(|e| WinglideError::IoError(format!("update recipe '{clean_id}': {e}")))?;
    Ok(recipe.verified_runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playbook_roundtrip_and_secret_rejection() {
        let dir = std::env::temp_dir().join(format!("winglide_pb_{}", now_epoch_ms()));
        let key = desktop_target_key("notepad.exe", "Notepad");
        assert!(key.starts_with("app/"));

        let fake_key = concat!("sk-", "1234567890abcdefghijklmnop");
        assert!(save_app_md(&dir, &key, &format!("API key {fake_key}"), None).is_err());
        let h1 = save_app_md(&dir, &key, "# Notepad\n- Use Ctrl+S to save.\n", None).unwrap();
        let bundle = load_playbook_bundle(&dir, &key).unwrap();
        assert_eq!(bundle.app_md_sha256.as_deref(), Some(h1.as_str()));

        let rec = save_recipe(&dir, &key, "export_text", "Read status bar", "snapshot()", true).unwrap();
        assert_eq!(rec.verified_runs, 0);
        assert_eq!(record_recipe_verified_run(&dir, &key, "export_text").unwrap(), 1);
        let loaded = load_recipe(&dir, &key, "export_text").unwrap();
        assert_eq!(loaded.script, "snapshot()");
        assert_eq!(loaded.verified_runs, 1);

        // Distinct Unicode/CJK identifiers stay collision-free; empty & Win32 reserved IDs fail closed.
        assert_ne!(sanitize_slug("导出发票"), sanitize_slug("导出账单"));
        assert!(save_recipe(&dir, &key, "", "Empty", "snapshot()", true).is_err());
        assert!(save_recipe(&dir, &key, "CON", "Reserved", "snapshot()", true).is_err());

        assert!(save_app_md(&dir, "app/D:escaped", "# Traversal", None).is_err());
        assert!(save_app_md(&dir, "app/CON__notepad", "# Reserved", None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
