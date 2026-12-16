#![forbid(unsafe_code)]
//! Zero-network, zero-filesystem Rhai desktop micro-script sandbox with runtime read-only
//! enforcement and a 4-slot SHA-256 UI state-fingerprint `LoopGuard` (stagnation & 2-cycle
//! oscillation breaker).

use rhai::{Dynamic, Engine, EvalAltResult, Map, Scope};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::mpsc;

use crate::types::{SomTag, WinglideError, WinglideResult};

pub const MAX_SCRIPT_SOURCE_BYTES: usize = 16 * 1024;
pub const MAX_SCRIPT_OPERATIONS: u64 = 50_000;
pub const MAX_UI_ACTIONS_PER_SCRIPT: usize = 200;
pub const MAX_SCRIPT_TOTAL_SLEEP_MS: u64 = 30_000;

/// Host callback bridge invoked by sandboxed desktop micro-scripts.
pub trait ScriptHostBridge {
    fn snapshot_tags(&mut self, query: Option<&str>) -> WinglideResult<(String, Vec<SomTag>)>;
    /// Optional enriched state fingerprint incorporating control `checked`, `expanded`, and
    /// password-redacted `value_preview` states so multi-step form/checkbox scripts do not trip
    /// false stagnation bails. Defaults to hashing `snapshot_tags(None)`.
    fn state_fingerprint(&mut self) -> Option<[u8; 32]> {
        self.snapshot_tags(None)
            .ok()
            .map(|(title, tags)| LoopGuard::compute_state_hash(&title, &tags))
    }
    fn click_tag(&mut self, tag_id: u32) -> WinglideResult<String>;
    fn click_name(&mut self, name: &str) -> WinglideResult<String>;
    fn type_text(&mut self, text: &str, clear_first: bool) -> WinglideResult<String>;
    fn type_into_tag(&mut self, tag_id: u32, text: &str, clear_first: bool) -> WinglideResult<String> {
        let _ = tag_id;
        self.type_text(text, clear_first)
    }
    fn hotkey(&mut self, combo: &str) -> WinglideResult<String>;
    fn scroll(&mut self, notches: i32, horizontal: bool) -> WinglideResult<String>;
    fn sleep_ms(&mut self, ms: u64) -> WinglideResult<()>;
    fn is_hard_stopped(&self) -> bool;
}

/// Zero-parameter 4-slot SHA-256 ring buffer catching:
/// - Stagnation: `h_t == h_{t-1} == h_{t-2}`
/// - 2-cycle oscillation (`A -> B -> A -> B`): `h_t == h_{t-2} && h_{t-1} == h_{t-3} && h_t != h_{t-1}`
#[derive(Debug, Default, Clone)]
pub struct LoopGuard {
    ring: Vec<[u8; 32]>,
}

impl LoopGuard {
    pub fn compute_state_hash(title: &str, tags: &[SomTag]) -> [u8; 32] {
        let mut items: Vec<String> = tags
            .iter()
            .map(|t| {
                format!(
                    "{}|{}|{}|{}",
                    t.control_type.to_ascii_lowercase(),
                    t.name.trim().to_ascii_lowercase(),
                    t.target_center.x.div_euclid(8),
                    t.target_center.y.div_euclid(8),
                )
            })
            .collect();
        items.sort();
        items.dedup();
        let mut h = Sha256::new();
        h.update(title.as_bytes());
        h.update(b"\n");
        for it in items {
            h.update(it.as_bytes());
            h.update(b"\n");
        }
        h.finalize().into()
    }

    pub fn push_and_check(&mut self, hash: [u8; 32]) -> Option<&'static str> {
        self.ring.push(hash);
        if self.ring.len() > 4 {
            self.ring.remove(0);
        }
        let n = self.ring.len();
        if n >= 3 && self.ring[n - 1] == self.ring[n - 2] && self.ring[n - 2] == self.ring[n - 3] {
            return Some("stagnation_3_identical_states");
        }
        if n == 4
            && self.ring[3] == self.ring[1]
            && self.ring[2] == self.ring[0]
            && self.ring[3] != self.ring[2]
        {
            return Some("two_cycle_oscillation_abab");
        }
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptRunOutcome {
    pub ok: bool,
    pub bailed: bool,
    pub bail_reason: Option<String>,
    pub actions_executed: usize,
    pub return_value: serde_json::Value,
}

pub fn new_sandbox_engine() -> Engine {
    let mut engine = Engine::new();
    engine.on_print(|_| {});
    engine.on_debug(|_, _, _| {});
    engine.set_max_operations(MAX_SCRIPT_OPERATIONS);
    engine.set_max_call_levels(24);
    engine.set_max_expr_depths(32, 32);
    engine.set_max_string_size(64 * 1024);
    engine.set_max_array_size(4096);
    engine.set_max_map_size(1024);
    engine.disable_symbol("eval");
    engine
}

pub fn check_script_preflight(source: &str) -> WinglideResult<()> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err(WinglideError::InvalidArgument(
            "script source must not be empty".into(),
        ));
    }
    if trimmed.len() > MAX_SCRIPT_SOURCE_BYTES {
        return Err(WinglideError::InvalidArgument(format!(
            "script exceeds {} bytes",
            MAX_SCRIPT_SOURCE_BYTES
        )));
    }
    Ok(())
}

enum HostReq {
    Snapshot(Option<String>, mpsc::SyncSender<WinglideResult<(String, Vec<SomTag>)>>),
    StateFingerprint(mpsc::SyncSender<Option<[u8; 32]>>),
    ClickTag(u32, mpsc::SyncSender<WinglideResult<String>>),
    ClickName(String, mpsc::SyncSender<WinglideResult<String>>),
    TypeText(String, bool, mpsc::SyncSender<WinglideResult<String>>),
    TypeIntoTag(u32, String, bool, mpsc::SyncSender<WinglideResult<String>>),
    Hotkey(String, mpsc::SyncSender<WinglideResult<String>>),
    Scroll(i32, bool, mpsc::SyncSender<WinglideResult<String>>),
    SleepMs(u64, mpsc::SyncSender<WinglideResult<()>>),
    IsHardStopped(mpsc::SyncSender<bool>),
}

fn rhai_err(msg: impl Into<String>) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        msg.into().into(),
        rhai::Position::NONE,
    ))
}

pub fn run_sandbox_script<H: ScriptHostBridge>(
    host: &mut H,
    source: &str,
    read_only: bool,
) -> WinglideResult<ScriptRunOutcome> {
    check_script_preflight(source)?;

    let (req_tx, req_rx) = mpsc::channel::<HostReq>();
    let src_owned = source.to_string();

    std::thread::scope(|scope| {
        let worker = scope.spawn(move || -> WinglideResult<ScriptRunOutcome> {
            let mut engine = new_sandbox_engine();
            let actions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let total_sleep_ms = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let loop_guard = std::sync::Arc::new(std::sync::Mutex::new(LoopGuard::default()));

            let run_snap = |tx: &mpsc::Sender<HostReq>, query: Option<String>| -> Result<rhai::Array, Box<EvalAltResult>> {
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx.send(HostReq::Snapshot(query, rtx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                let (_title, tags) = rrx
                    .recv()
                    .map_err(|_| rhai_err("host disconnected"))?
                    .map_err(|e| rhai_err(e.to_string()))?;
                Ok(tags
                    .into_iter()
                    .map(|t| {
                        let mut m = Map::new();
                        m.insert("tag_id".into(), Dynamic::from(t.tag_id as i64));
                        m.insert("name".into(), Dynamic::from(t.name));
                        m.insert("role".into(), Dynamic::from(t.control_type));
                        Dynamic::from_map(m)
                    })
                    .collect())
            };

            let check_post_action_loop =
                |tx: &mpsc::Sender<HostReq>,
                 lg: &std::sync::Arc<std::sync::Mutex<LoopGuard>>|
                 -> Result<(), Box<EvalAltResult>> {
                    let (stx, srx) = mpsc::sync_channel(1);
                    if tx.send(HostReq::StateFingerprint(stx)).is_ok() {
                        if let Ok(Some(h)) = srx.recv() {
                            if let Ok(mut guard) = lg.lock() {
                                if let Some(reason) = guard.push_and_check(h) {
                                    return Err(rhai_err(format!("BAIL:loop_guard:{reason}")));
                                }
                            }
                        }
                    }
                    Ok(())
                };

            let tx_snap0 = req_tx.clone();
            engine.register_fn("snapshot", move || -> Result<rhai::Array, Box<EvalAltResult>> {
                run_snap(&tx_snap0, None)
            });

            let tx_snap1 = req_tx.clone();
            engine.register_fn("snapshot", move |query: &str| -> Result<rhai::Array, Box<EvalAltResult>> {
                let q = if query.trim().is_empty() {
                    None
                } else {
                    Some(query.to_string())
                };
                run_snap(&tx_snap1, q)
            });

            let guard_mutating_action =
                move |verb: &str,
                      tx: &mpsc::Sender<HostReq>,
                      act_ctr: &std::sync::Arc<std::sync::atomic::AtomicUsize>|
                      -> Result<(), Box<EvalAltResult>> {
                    if read_only {
                        return Err(rhai_err(format!("READ_ONLY_BLOCKED:{verb}")));
                    }
                    if act_ctr.load(std::sync::atomic::Ordering::Acquire)
                        >= MAX_UI_ACTIONS_PER_SCRIPT
                    {
                        return Err(rhai_err("BAIL:action_budget_exceeded"));
                    }
                    let (htx, hrx) = mpsc::sync_channel(1);
                    tx.send(HostReq::IsHardStopped(htx))
                        .map_err(|_| rhai_err("host disconnected"))?;
                    if hrx.recv().unwrap_or(true) {
                        return Err(rhai_err("BAIL:hard_stopped_double_esc"));
                    }
                    act_ctr.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    Ok(())
                };

            let tx_click = req_tx.clone();
            let a_click = std::sync::Arc::clone(&actions);
            let lg_click = std::sync::Arc::clone(&loop_guard);
            engine.register_fn("click_tag", move |tag_id: i64| -> Result<String, Box<EvalAltResult>> {
                guard_mutating_action("click_tag", &tx_click, &a_click)?;
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx_click
                    .send(HostReq::ClickTag(tag_id.max(0) as u32, rtx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                let msg = rrx.recv().map_err(|_| rhai_err("host disconnected"))?.map_err(|e| rhai_err(e.to_string()))?;
                check_post_action_loop(&tx_click, &lg_click)?;
                Ok(msg)
            });

            let tx_cname = req_tx.clone();
            let a_cname = std::sync::Arc::clone(&actions);
            let lg_cname = std::sync::Arc::clone(&loop_guard);
            engine.register_fn("click_name", move |name: &str| -> Result<String, Box<EvalAltResult>> {
                guard_mutating_action("click_name", &tx_cname, &a_cname)?;
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx_cname
                    .send(HostReq::ClickName(name.to_string(), rtx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                let msg = rrx.recv().map_err(|_| rhai_err("host disconnected"))?.map_err(|e| rhai_err(e.to_string()))?;
                check_post_action_loop(&tx_cname, &lg_cname)?;
                Ok(msg)
            });

            let tx_type = req_tx.clone();
            let a_type = std::sync::Arc::clone(&actions);
            let lg_type = std::sync::Arc::clone(&loop_guard);
            engine.register_fn("type_text", move |text: &str, clear_first: bool| -> Result<String, Box<EvalAltResult>> {
                guard_mutating_action("type_text", &tx_type, &a_type)?;
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx_type
                    .send(HostReq::TypeText(text.to_string(), clear_first, rtx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                let msg = rrx.recv().map_err(|_| rhai_err("host disconnected"))?.map_err(|e| rhai_err(e.to_string()))?;
                check_post_action_loop(&tx_type, &lg_type)?;
                Ok(msg)
            });

            let tx_type_tag = req_tx.clone();
            let a_type_tag = std::sync::Arc::clone(&actions);
            let lg_type_tag = std::sync::Arc::clone(&loop_guard);
            engine.register_fn("type_into_tag", move |tag_id: i64, text: &str, clear_first: bool| -> Result<String, Box<EvalAltResult>> {
                guard_mutating_action("type_into_tag", &tx_type_tag, &a_type_tag)?;
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx_type_tag
                    .send(HostReq::TypeIntoTag(tag_id.max(0) as u32, text.to_string(), clear_first, rtx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                let msg = rrx.recv().map_err(|_| rhai_err("host disconnected"))?.map_err(|e| rhai_err(e.to_string()))?;
                check_post_action_loop(&tx_type_tag, &lg_type_tag)?;
                Ok(msg)
            });

            let tx_hk = req_tx.clone();
            let a_hk = std::sync::Arc::clone(&actions);
            let lg_hk = std::sync::Arc::clone(&loop_guard);
            engine.register_fn("hotkey", move |combo: &str| -> Result<String, Box<EvalAltResult>> {
                guard_mutating_action("hotkey", &tx_hk, &a_hk)?;
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx_hk
                    .send(HostReq::Hotkey(combo.to_string(), rtx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                let msg = rrx.recv().map_err(|_| rhai_err("host disconnected"))?.map_err(|e| rhai_err(e.to_string()))?;
                check_post_action_loop(&tx_hk, &lg_hk)?;
                Ok(msg)
            });

            let tx_sc = req_tx.clone();
            let a_sc = std::sync::Arc::clone(&actions);
            let lg_sc = std::sync::Arc::clone(&loop_guard);
            engine.register_fn("scroll", move |notches: i64, horizontal: bool| -> Result<String, Box<EvalAltResult>> {
                guard_mutating_action("scroll", &tx_sc, &a_sc)?;
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx_sc
                    .send(HostReq::Scroll(notches as i32, horizontal, rtx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                let msg = rrx.recv().map_err(|_| rhai_err("host disconnected"))?.map_err(|e| rhai_err(e.to_string()))?;
                check_post_action_loop(&tx_sc, &lg_sc)?;
                Ok(msg)
            });

            let tx_sl = req_tx.clone();
            let a_sl = std::sync::Arc::clone(&actions);
            let sl_budget = std::sync::Arc::clone(&total_sleep_ms);
            engine.register_fn("sleep_ms", move |ms: i64| -> Result<(), Box<EvalAltResult>> {
                if a_sl.load(std::sync::atomic::Ordering::Acquire) >= MAX_UI_ACTIONS_PER_SCRIPT {
                    return Err(rhai_err("BAIL:action_budget_exceeded"));
                }
                let (htx, hrx) = mpsc::sync_channel(1);
                tx_sl
                    .send(HostReq::IsHardStopped(htx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                if hrx.recv().unwrap_or(true) {
                    return Err(rhai_err("BAIL:hard_stopped_double_esc"));
                }
                let clamped = ms.clamp(0, 5_000) as u64;
                let prev = sl_budget.fetch_add(clamped, std::sync::atomic::Ordering::AcqRel);
                if prev.saturating_add(clamped) > MAX_SCRIPT_TOTAL_SLEEP_MS {
                    return Err(rhai_err("BAIL:sleep_budget_exceeded"));
                }
                a_sl.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let (rtx, rrx) = mpsc::sync_channel(1);
                tx_sl
                    .send(HostReq::SleepMs(clamped, rtx))
                    .map_err(|_| rhai_err("host disconnected"))?;
                rrx.recv().map_err(|_| rhai_err("host disconnected"))?.map_err(|e| rhai_err(e.to_string()))
            });

            engine.register_fn("bail", |reason: &str| -> Result<(), Box<EvalAltResult>> {
                Err(rhai_err(format!("BAIL:{reason}")))
            });

            drop(req_tx);
            let mut rhai_scope = Scope::new();
            let eval_res = engine.eval_with_scope::<Dynamic>(&mut rhai_scope, &src_owned);
            drop(engine);

            let count = actions.load(std::sync::atomic::Ordering::Acquire);
            match eval_res {
                Ok(val) => {
                    let json_val = rhai::serde::from_dynamic::<serde_json::Value>(&val)
                        .unwrap_or_else(|_| serde_json::Value::String(val.to_string()));
                    Ok(ScriptRunOutcome {
                        ok: true,
                        bailed: false,
                        bail_reason: None,
                        actions_executed: count,
                        return_value: json_val,
                    })
                }
                Err(err) => {
                    let msg = err.to_string();
                    if let Some(idx) = msg.find("READ_ONLY_BLOCKED:") {
                        let verb = msg[idx + 18..].trim();
                        return Err(WinglideError::ReadOnlyBlocked(format!(
                            "read-only script cannot call mutating verb '{verb}'"
                        )));
                    }
                    if let Some(idx) = msg.find("BAIL:") {
                        let reason = msg[idx + 5..].trim().to_string();
                        return Ok(ScriptRunOutcome {
                            ok: false,
                            bailed: true,
                            bail_reason: Some(reason),
                            actions_executed: count,
                            return_value: serde_json::Value::Null,
                        });
                    }
                    Err(WinglideError::InvalidArgument(format!(
                        "rhai sandbox error: {msg}"
                    )))
                }
            }
        });

        while let Ok(req) = req_rx.recv() {
            match req {
                HostReq::Snapshot(q, rtx) => {
                    let _ = rtx.send(host.snapshot_tags(q.as_deref()));
                }
                HostReq::StateFingerprint(rtx) => {
                    let _ = rtx.send(host.state_fingerprint());
                }
                HostReq::ClickTag(id, rtx) => {
                    let _ = rtx.send(host.click_tag(id));
                }
                HostReq::ClickName(name, rtx) => {
                    let _ = rtx.send(host.click_name(&name));
                }
                HostReq::TypeText(text, clear, rtx) => {
                    let _ = rtx.send(host.type_text(&text, clear));
                }
                HostReq::TypeIntoTag(id, text, clear, rtx) => {
                    let _ = rtx.send(host.type_into_tag(id, &text, clear));
                }
                HostReq::Hotkey(combo, rtx) => {
                    let _ = rtx.send(host.hotkey(&combo));
                }
                HostReq::Scroll(n, horiz, rtx) => {
                    let _ = rtx.send(host.scroll(n, horiz));
                }
                HostReq::SleepMs(ms, rtx) => {
                    let _ = rtx.send(host.sleep_ms(ms));
                }
                HostReq::IsHardStopped(rtx) => {
                    let _ = rtx.send(host.is_hard_stopped());
                }
            }
        }

        worker
            .join()
            .unwrap_or_else(|_| Err(WinglideError::PlatformError("rhai sandbox worker panicked".into())))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn sandbox_output_does_not_disrupt_evaluation() {
        let engine = new_sandbox_engine();
        assert_eq!(engine.eval::<rhai::INT>(r#"print("hello"); debug("x"); 42"#).unwrap(), 42);
    }

    use super::*;
    use crate::types::{Point, Rect};

    struct DummyHost {
        title: String,
        tags: Vec<SomTag>,
        clicks: usize,
    }

    impl ScriptHostBridge for DummyHost {
        fn snapshot_tags(&mut self, _query: Option<&str>) -> WinglideResult<(String, Vec<SomTag>)> {
            Ok((self.title.clone(), self.tags.clone()))
        }
        fn click_tag(&mut self, _tag_id: u32) -> WinglideResult<String> {
            self.clicks += 1;
            Ok("clicked".into())
        }
        fn click_name(&mut self, _name: &str) -> WinglideResult<String> {
            self.clicks += 1;
            Ok("clicked_name".into())
        }
        fn type_text(&mut self, _text: &str, _clear_first: bool) -> WinglideResult<String> {
            Ok("typed".into())
        }
        fn hotkey(&mut self, _combo: &str) -> WinglideResult<String> {
            Ok("hotkey".into())
        }
        fn scroll(&mut self, _notches: i32, _horizontal: bool) -> WinglideResult<String> {
            Ok("scrolled".into())
        }
        fn sleep_ms(&mut self, _ms: u64) -> WinglideResult<()> {
            Ok(())
        }
        fn is_hard_stopped(&self) -> bool {
            false
        }
    }

    #[test]
    fn loop_guard_detects_stagnation_and_abab_oscillation() {
        let mut g = LoopGuard::default();
        let a = [1u8; 32];
        let b = [2u8; 32];
        assert!(g.push_and_check(a).is_none());
        assert!(g.push_and_check(b).is_none());
        assert!(g.push_and_check(a).is_none());
        assert_eq!(g.push_and_check(b), Some("two_cycle_oscillation_abab"));

        let mut g2 = LoopGuard::default();
        assert!(g2.push_and_check(a).is_none());
        assert!(g2.push_and_check(a).is_none());
        assert_eq!(g2.push_and_check(a), Some("stagnation_3_identical_states"));
    }

    #[test]
    fn sandbox_blocks_read_only_mutation_and_bails_on_stagnant_clicks() {
        let mut host = DummyHost {
            title: "Mock".into(),
            tags: vec![SomTag {
                tag_id: 1,
                label_rect: Rect::new(0, 0, 20, 20),
                target_rect: Rect::new(0, 0, 80, 30),
                target_center: Point::new(40, 15),
                name: "Save".into(),
                control_type: "Button".into(),
            }],
            clicks: 0,
        };
        assert!(matches!(
            run_sandbox_script(&mut host, "click_tag(1);", true),
            Err(WinglideError::ReadOnlyBlocked(_))
        ));
        let res = run_sandbox_script(&mut host, "click_tag(1); click_tag(1); click_tag(1);", false).unwrap();
        assert!(res.bailed);
        assert!(
            res.bail_reason
                .as_deref()
                .unwrap_or("")
                .contains("loop_guard:stagnation_3_identical_states"),
            "{res:?}"
        );
    }
}
