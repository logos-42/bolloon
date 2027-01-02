//! 技能 / 插件自动更新（2027-01-02）
//!
//! 真源不另造：`skills.json` 同时是技能栏与插件栏的注册表（见 `plugins.rs`）。
//! 本模块只额外落一份**来源水位** `remote-update-state.json`：
//! - 记录每条远端安装项的 (feed → name → body hash)
//! - 只有「当前本地正文 hash == 该 feed 记录的水位」时才允许远端覆盖更新
//! - 本地手写 / 经验提炼的同名技能绝不被动覆盖（skipped_local）
//! - 未配置 `skill_feed_url` / `plugin_feed_url` 时如实报 `source: none`，不伪造更新
//!
//! 后台 tick 只做「检查 + 更新注册表 + 通知」，**不自动替换运行中的 App**（避免打断会话）。
//! 所有远端 HTTP 走 `net_proxy::outbound_get`，即遵循直连/系统/手动代理设置。

use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::preferences;
use crate::server::{AppState, data_dir};

const STATE_FILE: &str = "remote-update-state.json";
const TICK_SECS: u64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct RemoteState {
    #[serde(default)]
    skills: BTreeMap<String, BTreeMap<String, String>>, // feed -> name -> hash
    #[serde(default)]
    plugins: BTreeMap<String, BTreeMap<String, String>>,
}

fn state_path() -> std::path::PathBuf {
    data_dir().join(STATE_FILE)
}

fn load_state() -> RemoteState {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(s: &RemoteState) -> Result<(), String> {
    let path = state_path();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    f.write_all(serde_json::to_string_pretty(s).unwrap().as_bytes())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn body_hash(s: &str) -> String {
    let h = Sha256::digest(s.as_bytes());
    hex(&h)
}

fn hex(b: &[u8]) -> String {
    const C: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for x in b {
        out.push(C[(x >> 4) as usize] as char);
        out.push(C[(x & 0xf) as usize] as char);
    }
    out
}

#[derive(Debug, Clone, Deserialize)]
pub struct FeedItem {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub body: String,
}

fn parse_feed(raw: &str) -> Result<Vec<FeedItem>, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| format!("清单不是合法 JSON: {e}"))?;
    let arr = v.get("skills")
        .or_else(|| v.get("plugins"))
        .or_else(|| v.get("items"))
        .or(Some(&v));
    let items = arr
        .and_then(|x| x.as_array())
        .ok_or_else(|| "清单需要数组或含 skills/plugins 数组的对象".to_string())?;
    let mut out = Vec::new();
    for it in items {
        if let Ok(item) = serde_json::from_value::<FeedItem>(it.clone()) {
            if !item.name.trim().is_empty() && !item.body.trim().is_empty() {
                out.push(item);
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub kind: String,
    pub source: String,
    pub checked: usize,
    pub added: usize,
    pub updated: usize,
    pub skipped_local: usize,
    pub error: Option<String>,
}

/// 对单一 feed 执行真检查与更新
pub async fn check_kind(st: &AppState, kind: &str) -> CheckResult {
    let p = preferences::load();
    let url = if kind == "skills" {
        p.updates.skill_feed_url.trim()
    } else {
        p.updates.plugin_feed_url.trim()
    };
    let mut r = CheckResult {
        kind: kind.into(),
        source: if url.is_empty() { "none".into() } else { url.into() },
        checked: 0,
        added: 0,
        updated: 0,
        skipped_local: 0,
        error: None,
    };
    if url.is_empty() {
        return r;
    }
    let url_owned = url.to_string();
    let raw = match tokio::task::spawn_blocking(move || super::net_proxy::outbound_get(&url_owned)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            r.error = Some(e);
            return r;
        }
        Err(e) => {
            r.error = Some(e.to_string());
            return r;
        }
    };
    let items = match parse_feed(&raw) {
        Ok(x) => x,
        Err(e) => {
            r.error = Some(e);
            return r;
        }
    };
    let mut rs = load_state();
    let water = match kind {
        "skills" => rs.skills.entry(url.to_string()).or_default(),
        _ => rs.plugins.entry(url.to_string()).or_default(),
    };
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let mut ev = st.skills.lock().await;
    let disabled = crate::plugins::disabled_plugins();
    let mut changed = false;
    for item in items {
        r.checked += 1;
        if disabled.contains(&item.name) {
            r.skipped_local += 1;
            continue;
        }
        let fresh = body_hash(&item.body);
        let cur_body = ev
            .registry
            .entries()
            .into_iter()
            .find(|s| s.name == item.name)
            .map(|s| s.body.clone());
        match cur_body {
            None => {
                if ev.registry.register(&item.name, &item.description, &item.body, now).is_ok() {
                    water.insert(item.name.clone(), fresh);
                    r.added += 1;
                    changed = true;
                }
            }
            Some(cur) => {
                let owned_before = water
                    .get(&item.name)
                    .map(|h| h == &body_hash(&cur))
                    .unwrap_or(false);
                if owned_before && cur != item.body {
                    // 同一来源更新；绕过 register 的去重哈希（同名覆盖）
                    ev.registry.remove(&item.name);
                    if ev.registry.register(&item.name, &item.description, &item.body, now).is_ok() {
                        water.insert(item.name.clone(), fresh);
                        r.updated += 1;
                        changed = true;
                    }
                } else {
                    r.skipped_local += 1;
                }
            }
        }
    }
    if changed {
        let _ = ev.save_json(&data_dir().join("skills.json"));
    }
    drop(ev);
    if changed {
        let _ = save_state(&rs);
    }
    r
}

#[derive(Debug, Deserialize)]
pub struct CheckRequest {
    /// skills | plugins | all
    #[serde(default = "default_kind")]
    pub kind: String,
}
fn default_kind() -> String { "all".into() }

/// POST /api/updates/check
pub async fn check(
    State(st): State<AppState>,
    Json(req): Json<CheckRequest>,
) -> Json<serde_json::Value> {
    let mut results = Vec::new();
    if req.kind == "all" || req.kind == "skills" {
        results.push(check_kind(&st, "skills").await);
    }
    if req.kind == "all" || req.kind == "plugins" {
        results.push(check_kind(&st, "plugins").await);
    }
    let total_added: usize = results.iter().map(|r| r.added).sum();
    let total_updated: usize = results.iter().map(|r| r.updated).sum();
    Json(serde_json::json!({
        "ok": true,
        "results": results,
        "added": total_added,
        "updated": total_updated,
    }))
}

/// GET /api/updates/status — 上次自动检查摘要（不触发网络）
pub async fn status(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let p = preferences::load();
    let rs = load_state();
    Json(serde_json::json!({
        "ok": true,
        "updates": p.updates,
        "remote_tracked": {
            "skills": rs.skills.values().map(|m| m.len()).sum::<usize>(),
            "plugins": rs.plugins.values().map(|m| m.len()).sum::<usize>(),
        }
    }))
}

/// 后台自动更新循环（30s tick，由偏好开关与间隔控制）
pub fn spawn(st: AppState) {
    tokio::spawn(async move {
        let mut last = Instant::now() - Duration::from_secs(3600);
        let mut last_app_check = Instant::now() - Duration::from_secs(3600);
        loop {
            tokio::time::sleep(Duration::from_secs(TICK_SECS)).await;
            let p = preferences::load();
            let want_skill = p.updates.skill_auto_update;
            let want_plugin = p.updates.plugin_auto_update;
            if !(p.updates.app_auto_check || want_skill || want_plugin) {
                continue;
            }
            let interval = Duration::from_secs(p.updates.check_interval_min as u64 * 60);
            let mut notes = Vec::new();

            // A1: app_auto_check 接真——只检查并提醒，不自动替换运行中的 App
            if p.updates.app_auto_check && last_app_check.elapsed() >= interval {
                last_app_check = Instant::now();
                let st_app = st.clone();
                let fut = tokio::task::spawn_blocking(move || {
                    crate::native::native_update_info(&st_app)
                });
                if let Ok(Ok(info)) = tokio::time::timeout(Duration::from_secs(5), fut).await {
                    if info["available"].as_bool() == Some(true) {
                        notes.push(format!(
                            "发现新版本 {}",
                            info["latest"].as_str().unwrap_or("?")
                        ));
                    }
                }
                // 离线 / 超时静默落日志，不打扰用户
            }

            if (want_skill || want_plugin) && last.elapsed() >= interval {
                last = Instant::now();
                if want_skill && !p.updates.skill_feed_url.trim().is_empty() {
                    let r = check_kind(&st, "skills").await;
                    if r.added + r.updated > 0 {
                        notes.push(format!("技能 +{} / 更新 {}", r.added, r.updated));
                    }
                }
                if want_plugin && !p.updates.plugin_feed_url.trim().is_empty() {
                    let r = check_kind(&st, "plugins").await;
                    if r.added + r.updated > 0 {
                        notes.push(format!("插件 +{} / 更新 {}", r.added, r.updated));
                    }
                }
            }
            if !notes.is_empty() {
                let _ = crate::system_notify::emit(
                    State(st.clone()),
                    Json(crate::system_notify::EmitRequest {
                        level: "important".into(),
                        title: "自动更新完成".into(),
                        body: notes.join("；"),
                        mode: "all".into(),
                        force: false,
                    }),
                )
                .await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_parse_accepts_both_shapes_and_rejects_junk() {
        let a = parse_feed(r#"[{"name":"a","body":"hello"}]"#).unwrap();
        assert_eq!(a.len(), 1);
        let b = parse_feed(r#"{"plugins":[{"name":"b","body":"world"}]}"#).unwrap();
        assert_eq!(b[0].name, "b");
        assert!(parse_feed("not json").is_err());
        assert_eq!(body_hash("abc").len(), 64);
    }
}
