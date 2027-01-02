//! 统一偏好存储（2027-01-02，用户 5 组设置需求的单一真源）
//!
//! 五组：系统与通知 / 更新与网络 / 连接与内置设置 / 浏览器与数据 / 快捷键。
//! 纪律：
//! - 只存**偏好与轻量元数据**，不存凭据、私钥、浏览历史（那类数据在 secrets/ 或个人目录）
//! - 落盘 `data_dir()/preferences.json`，tmp + rename 原子写；缺省字段用 serde(default) 兼容旧文件
//! - 所有枚举值白名单校验、数值钳制、快捷键冲突检测，拒绝非法输入而非静默吞掉
//! - 壳只读这份偏好，不写第二套存储；Web 与 Tauri 共用

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};

use crate::server::AppState;

pub const PREFS_FILE: &str = "preferences.json";

pub fn prefs_path() -> PathBuf {
    crate::server::data_dir().join(PREFS_FILE)
}

// ────────────────────────── schema ──────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SystemPrefs {
    pub sound_enabled: bool,
    /// default | glass | ping | pop | bell
    pub sound_name: String,
    pub desktop_notify: bool,
    pub desktop_popup: bool,
    /// all | important | mention
    pub notify_level: String,
}

impl Default for SystemPrefs {
    fn default() -> Self {
        Self {
            sound_enabled: true,
            sound_name: "default".into(),
            desktop_notify: true,
            desktop_popup: false,
            notify_level: "important".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpdatePrefs {
    pub app_auto_check: bool,
    /// 15..1440 分钟
    pub check_interval_min: u32,
    pub skill_auto_update: bool,
    pub plugin_auto_update: bool,
    /// 远端技能清单 URL（空 = 无远端源，检查时如实报告，不伪造更新）
    pub skill_feed_url: String,
    /// 远端插件清单 URL（空 = 无远端源）
    pub plugin_feed_url: String,
}

impl Default for UpdatePrefs {
    fn default() -> Self {
        Self {
            app_auto_check: false,
            check_interval_min: 60,
            skill_auto_update: false,
            plugin_auto_update: false,
            skill_feed_url: String::new(),
            plugin_feed_url: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NetworkPrefs {
    /// direct | system | manual
    pub proxy_mode: String,
    pub proxy_url: String,
    pub connect_timeout_ms: u32,
}

impl Default for NetworkPrefs {
    fn default() -> Self {
        Self {
            proxy_mode: "system".into(),
            proxy_url: String::new(),
            connect_timeout_ms: 10_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConnectionPrefs {
    /// zh | en
    pub language: String,
    /// 11..22 px
    pub font_size: u32,
    pub builtin_browser_view: bool,
}

impl Default for ConnectionPrefs {
    fn default() -> Self {
        Self {
            language: "zh".into(),
            font_size: 14,
            builtin_browser_view: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BrowserPrefs {
    /// system | chrome | edge | brave | chromium | safari | firefox | arc | custom
    pub browser_id: String,
    /// browser_id == custom 时的可执行文件路径
    pub browser_path: String,
}

impl Default for BrowserPrefs {
    fn default() -> Self {
        Self {
            browser_id: "system".into(),
            browser_path: String::new(),
        }
    }
}

/// 动作 → 快捷键组合（如 "Ctrl+K"）。动作名是前端分发器的稳定键。
pub type ShortcutMap = BTreeMap<String, String>;

pub fn default_shortcuts() -> ShortcutMap {
    let mut m = ShortcutMap::new();
    m.insert("settings".into(), "Ctrl+,".into());
    m.insert("new_chat".into(), "Ctrl+N".into());
    m.insert("send".into(), "Ctrl+Enter".into());
    m.insert("voice".into(), "Ctrl+Shift+M".into());
    m.insert("notifications".into(), "Ctrl+Shift+N".into());
    m.insert("dashboard".into(), "Ctrl+Shift+D".into());
    m.insert("projects".into(), "Ctrl+Shift+P".into());
    m.insert("search".into(), "Ctrl+K".into());
    m
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Preferences {
    pub system: SystemPrefs,
    pub updates: UpdatePrefs,
    pub network: NetworkPrefs,
    pub connection: ConnectionPrefs,
    pub browser: BrowserPrefs,
    pub shortcuts: ShortcutMap,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            system: SystemPrefs::default(),
            updates: UpdatePrefs::default(),
            network: NetworkPrefs::default(),
            connection: ConnectionPrefs::default(),
            browser: BrowserPrefs::default(),
            shortcuts: default_shortcuts(),
        }
    }
}

// ────────────────────────── 校验 ──────────────────────────

const SOUNDS: &[&str] = &["default", "glass", "ping", "pop", "bell"];
const LEVELS: &[&str] = &["all", "important", "mention"];
const PROXY_MODES: &[&str] = &["direct", "system", "manual"];
const LANGS: &[&str] = &["zh", "en"];
const BROWSERS: &[&str] = &[
    "system", "chrome", "edge", "brave", "chromium", "safari", "firefox", "arc", "custom",
];
pub const SHORTCUT_ACTIONS: &[&str] = &[
    "settings",
    "new_chat",
    "send",
    "voice",
    "notifications",
    "dashboard",
    "projects",
    "search",
];

/// 规范化快捷键组合：修饰键顺序固定 Ctrl / Alt / Shift / Meta，主键大写首字母。
/// 返回 None 表示非法（空主键 / 未知修饰键 / 多主键）。
pub fn normalize_shortcut(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw
        .split('+')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut meta = false;
    let mut keys = Vec::new();
    for p in parts {
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" | "option" => alt = true,
            "shift" => shift = true,
            "meta" | "cmd" | "command" | "super" => meta = true,
            _ => keys.push(p),
        }
    }
    if keys.len() != 1 {
        return None;
    }
    let key = keys[0];
    if key.chars().count() != 1 && !matches!(key.to_ascii_lowercase().as_str(), "enter" | "escape" | "space" | "tab" | "backspace" | "delete") {
        return None;
    }
    // 至少带一个修饰键，避免覆盖普通打字
    if !(ctrl || alt || shift || meta) {
        return None;
    }
    let mut out = String::new();
    if ctrl { out.push_str("Ctrl+"); }
    if alt { out.push_str("Alt+"); }
    if shift { out.push_str("Shift+"); }
    if meta { out.push_str("Meta+"); }
    if key.chars().count() == 1 {
        out.push_str(&key.to_uppercase());
    } else {
        let k = key.to_ascii_lowercase();
        out.push_str(match k.as_str() {
            "enter" => "Enter",
            "escape" => "Esc",
            "space" => "Space",
            "tab" => "Tab",
            "backspace" => "Backspace",
            "delete" => "Delete",
            _ => return None,
        });
    }
    Some(out)
}

/// 校验整份偏好（白名单 / 钳制 / 快捷键去重），返回规范化后的结果。
pub fn validate(mut p: Preferences) -> Result<Preferences, String> {
    if !SOUNDS.contains(&p.system.sound_name.as_str()) {
        return Err(format!("无效提示音: {}", p.system.sound_name));
    }
    if !LEVELS.contains(&p.system.notify_level.as_str()) {
        return Err(format!("无效通知级别: {}", p.system.notify_level));
    }
    if !PROXY_MODES.contains(&p.network.proxy_mode.as_str()) {
        return Err(format!("无效代理模式: {}", p.network.proxy_mode));
    }
    if p.network.proxy_mode == "manual" && !is_http_proxy_url(&p.network.proxy_url) {
        return Err("手动代理需要 http:// 或 https:// 地址".into());
    }
    for feed in [&p.updates.skill_feed_url, &p.updates.plugin_feed_url] {
        if !feed.trim().is_empty() && !is_http_proxy_url(feed) {
            return Err(format!("更新源需要 http:// 或 https:// 地址: {feed}"));
        }
    }
    p.network.connect_timeout_ms = p.network.connect_timeout_ms.clamp(1_000, 60_000);
    if !LANGS.contains(&p.connection.language.as_str()) {
        return Err(format!("无效界面语言: {}", p.connection.language));
    }
    p.connection.font_size = p.connection.font_size.clamp(11, 22);
    if !BROWSERS.contains(&p.browser_id()) {
        return Err(format!("无效浏览器: {}", p.browser_id()));
    }
    if p.browser.browser_id == "custom" && p.browser.browser_path.trim().is_empty() {
        return Err("自定义浏览器需要填写可执行文件路径".into());
    }
    p.updates.check_interval_min = p.updates.check_interval_min.clamp(15, 1440);

    // 快捷键：非法组合、未知动作、重复绑定一律拒绝
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut normalized: ShortcutMap = ShortcutMap::new();
    for (action, raw) in &p.shortcuts {
        if !SHORTCUT_ACTIONS.contains(&action.as_str()) {
            return Err(format!("未知快捷键动作: {action}"));
        }
        let combo = normalize_shortcut(raw)
            .ok_or_else(|| format!("无效快捷键: {action} = {raw}"))?;
        if let Some(prev) = seen.get(&combo) {
            return Err(format!("快捷键冲突: {combo} 同时绑定 {prev} 与 {action}"));
        }
        seen.insert(combo.clone(), action.clone());
        normalized.insert(action.clone(), combo);
    }
    p.shortcuts = normalized;
    Ok(p)
}

pub fn is_http_proxy_url(u: &str) -> bool {
    let t = u.trim();
    (t.starts_with("http://") || t.starts_with("https://"))
        && t.len() > "http://".len()
        && !t.chars().any(|c| c.is_whitespace())
}

impl Preferences {
    pub fn browser_id(&self) -> &str {
        &self.browser.browser_id
    }
}

// ────────────────────────── 磁盘 IO ──────────────────────────

pub fn load() -> Preferences {
    load_from(&prefs_path())
}

pub fn load_from(path: &Path) -> Preferences {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Preferences::default();
    };
    match serde_json::from_str::<Preferences>(&raw) {
        Ok(p) => validate(p).unwrap_or_default(),
        Err(_) => Preferences::default(),
    }
}

pub fn save(p: &Preferences) -> Result<(), String> {
    save_to(&prefs_path(), p)
}

pub fn save_to(path: &Path, p: &Preferences) -> Result<(), String> {
    let p = validate(p.clone())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(&p).map_err(|e| format!("序列化: {e}"))?;
    let mut f = std::fs::File::create(&tmp).map_err(|e| format!("写临时文件: {e}"))?;
    f.write_all(body.as_bytes()).map_err(|e| format!("写入: {e}"))?;
    f.sync_all().map_err(|e| format!("刷盘: {e}"))?;
    drop(f);
    std::fs::rename(&tmp, path).map_err(|e| format!("原子替换: {e}"))?;
    Ok(())
}

/// 局部合并：只覆盖请求里出现的字段，保留其余偏好（避免前端半量提交抹掉设置）。
pub fn merge(current: &Preferences, patch: &serde_json::Value) -> Preferences {
    let mut next = current.clone();
    if let Some(v) = patch.get("system").and_then(|x| x.as_object()) {
        if let Some(x) = v.get("sound_enabled").and_then(|x| x.as_bool()) { next.system.sound_enabled = x; }
        if let Some(x) = v.get("sound_name").and_then(|x| x.as_str()) { next.system.sound_name = x.into(); }
        if let Some(x) = v.get("desktop_notify").and_then(|x| x.as_bool()) { next.system.desktop_notify = x; }
        if let Some(x) = v.get("desktop_popup").and_then(|x| x.as_bool()) { next.system.desktop_popup = x; }
        if let Some(x) = v.get("notify_level").and_then(|x| x.as_str()) { next.system.notify_level = x.into(); }
    }
    if let Some(v) = patch.get("updates").and_then(|x| x.as_object()) {
        if let Some(x) = v.get("app_auto_check").and_then(|x| x.as_bool()) { next.updates.app_auto_check = x; }
        if let Some(x) = v.get("check_interval_min").and_then(|x| x.as_u64()) { next.updates.check_interval_min = x as u32; }
        if let Some(x) = v.get("skill_auto_update").and_then(|x| x.as_bool()) { next.updates.skill_auto_update = x; }
        if let Some(x) = v.get("plugin_auto_update").and_then(|x| x.as_bool()) { next.updates.plugin_auto_update = x; }
        if let Some(x) = v.get("skill_feed_url").and_then(|x| x.as_str()) { next.updates.skill_feed_url = x.into(); }
        if let Some(x) = v.get("plugin_feed_url").and_then(|x| x.as_str()) { next.updates.plugin_feed_url = x.into(); }
    }
    if let Some(v) = patch.get("network").and_then(|x| x.as_object()) {
        if let Some(x) = v.get("proxy_mode").and_then(|x| x.as_str()) { next.network.proxy_mode = x.into(); }
        if let Some(x) = v.get("proxy_url").and_then(|x| x.as_str()) { next.network.proxy_url = x.into(); }
        if let Some(x) = v.get("connect_timeout_ms").and_then(|x| x.as_u64()) { next.network.connect_timeout_ms = x as u32; }
    }
    if let Some(v) = patch.get("connection").and_then(|x| x.as_object()) {
        if let Some(x) = v.get("language").and_then(|x| x.as_str()) { next.connection.language = x.into(); }
        if let Some(x) = v.get("font_size").and_then(|x| x.as_u64()) { next.connection.font_size = x as u32; }
        if let Some(x) = v.get("builtin_browser_view").and_then(|x| x.as_bool()) { next.connection.builtin_browser_view = x; }
    }
    if let Some(v) = patch.get("browser").and_then(|x| x.as_object()) {
        if let Some(x) = v.get("browser_id").and_then(|x| x.as_str()) { next.browser.browser_id = x.into(); }
        if let Some(x) = v.get("browser_path").and_then(|x| x.as_str()) { next.browser.browser_path = x.into(); }
    }
    if let Some(v) = patch.get("shortcuts").and_then(|x| x.as_object()) {
        // null 表示恢复该动作默认快捷键
        for (k, val) in v {
            if val.is_null() {
                if let Some(def) = default_shortcuts().get(k) {
                    next.shortcuts.insert(k.clone(), def.clone());
                }
            } else if let Some(s) = val.as_str() {
                next.shortcuts.insert(k.clone(), s.into());
            }
        }
    }
    next
}

// ────────────────────────── HTTP ──────────────────────────

pub async fn get(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let p = load();
    Json(serde_json::json!({ "ok": true, "preferences": p, "shortcut_actions": SHORTCUT_ACTIONS }))
}

pub async fn post(
    State(_st): State<AppState>,
    Json(patch): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    if patch.get("reset").and_then(|x| x.as_bool()) == Some(true) {
        let p = Preferences::default();
        return match save(&p) {
            Ok(()) => Json(serde_json::json!({ "ok": true, "preferences": p })),
            Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
        };
    }
    let next = merge(&load(), &patch);
    match validate(next) {
        Ok(p) => match save(&p) {
            Ok(()) => Json(serde_json::json!({ "ok": true, "preferences": p })),
            Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
        },
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bolloon-prefs-{}-{}", std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&dir).unwrap();
        let p = prefs_path_from(&dir);
        let d = Preferences::default();
        assert_eq!(validate(d.clone()).unwrap(), d);
        save_to(&p, &d).unwrap();
        assert_eq!(load_from(&p), d);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn prefs_path_from(dir: &Path) -> PathBuf {
        dir.join(PREFS_FILE)
    }

    #[test]
    fn merge_partial_keeps_others_and_reset_default() {
        let base = Preferences::default();
        let next = merge(&base, &serde_json::json!({
            "connection": { "font_size": 18, "language": "en" },
            "system": { "desktop_popup": true }
        }));
        let next = validate(next).unwrap();
        assert_eq!(next.connection.font_size, 18);
        assert_eq!(next.connection.language, "en");
        assert!(next.system.desktop_popup);
        assert!(next.system.sound_enabled); // 未触碰字段保留
        let merged = merge(&next, &serde_json::json!({ "shortcuts": { "search": null } }));
        assert_eq!(merged.shortcuts["search"], "Ctrl+K");
    }

    #[test]
    fn validation_rejects_bad_enums_conflicts_and_clamps() {
        assert!(normalize_shortcut("K").is_none()); // 无修饰键
        assert_eq!(normalize_shortcut("ctrl+shift+k"), Some("Ctrl+Shift+K".into()));
        assert_eq!(normalize_shortcut("cmd+,"), Some("Meta+,".into()));
        let mut p = Preferences::default();
        p.network.proxy_mode = "manual".into();
        p.network.proxy_url = "ftp://bad".into();
        assert!(validate(p).is_err());
        let mut p = Preferences::default();
        p.shortcuts.insert("search".into(), "Ctrl+,".into()); // 与 settings 撞
        assert!(validate(p).unwrap_err().contains("冲突"));
        let mut p = Preferences::default();
        p.connection.font_size = 99;
        p.updates.check_interval_min = 1;
        let p = validate(p).unwrap();
        assert_eq!(p.connection.font_size, 22);
        assert_eq!(p.updates.check_interval_min, 15);
    }
}
