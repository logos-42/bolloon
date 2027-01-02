//! 几个远程连接（2027-01-02）：多远端预设、连通性真探测、打开
//!
//! 支持四类连接：
//! * `bolloon` — 远端 bolloon 服务 URL，用既有 `native::peer_json` 真探测 `/api/version`
//!   （启用 DIAP 时自动优先走 QUIC 隧道），并可一键接入好友/设备同步
//! * `ssh` — `user@host[:port]`，仅做 TCP 端口真探测 + 给出命令行，不代管密码/私钥
//! * `vnc` / `rdp` — URL 形式，TCP 探测后交系统打开器
//! * `http` — 通用网页地址，走统一浏览器打开器
//!
//! 存储 `data_dir()/remote-connections.json`，不存任何凭据。

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};

use crate::server::{AppState, data_dir};

const FILE: &str = "remote-connections.json";
pub const KINDS: &[&str] = &["bolloon", "ssh", "vnc", "rdp", "http"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemoteConnection {
    pub id: String,
    pub name: String,
    /// bolloon/http/vnc/rdp 为 URL；ssh 为 user@host[:port]
    pub target: String,
    pub kind: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub last_ok_ms: u64,
    #[serde(default)]
    pub last_status: String,
}

impl Default for RemoteConnection {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            target: String::new(),
            kind: "bolloon".into(),
            group: String::new(),
            last_ok_ms: 0,
            last_status: String::new(),
        }
    }
}

fn path() -> std::path::PathBuf {
    data_dir().join(FILE)
}

pub fn load() -> Vec<RemoteConnection> {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<RemoteConnection>>(&s).ok())
        .unwrap_or_default()
}

fn save(items: &[RemoteConnection]) -> Result<(), String> {
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("json.tmp");
    let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    f.write_all(serde_json::to_string_pretty(items).unwrap().as_bytes())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, p).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn validate(c: &RemoteConnection) -> Result<RemoteConnection, String> {
    let mut c = c.clone();
    c.name = c.name.trim().to_string();
    c.target = c.target.trim().to_string();
    c.group = c.group.trim().to_string();
    if c.name.is_empty() || c.target.is_empty() {
        return Err("名称与地址不能为空".into());
    }
    if !KINDS.contains(&c.kind.as_str()) {
        return Err(format!("未知连接类型: {}", c.kind));
    }
    if c.kind == "bolloon" || c.kind == "http" || c.kind == "vnc" || c.kind == "rdp" {
        if !(c.target.starts_with("http://") || c.target.starts_with("https://") || c.target.starts_with("vnc://") || c.target.starts_with("rdp://")) {
            return Err("该类型需要 http(s):// / vnc:// / rdp:// 地址".into());
        }
    }
    if c.id.is_empty() {
        c.id = format!(
            "rc-{}-{}",
            chrono::Utc::now().timestamp_millis(),
            &c.name.chars().filter(|ch| ch.is_ascii_alphanumeric()).take(4).collect::<String>()
        );
    }
    Ok(c)
}

pub async fn get(State(_st): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true, "connections": load(), "kinds": KINDS }))
}

#[derive(Debug, Deserialize)]
pub struct SaveRequest {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub target: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub group: String,
}
fn default_kind() -> String { "bolloon".into() }

/// POST /api/remote/connections — 新增或按 id 更新
pub async fn save_conn(
    State(_st): State<AppState>,
    Json(req): Json<SaveRequest>,
) -> Json<serde_json::Value> {
    let mut c = match validate(&RemoteConnection {
        id: req.id,
        name: req.name,
        target: req.target,
        kind: req.kind,
        group: req.group,
        ..Default::default()
    }) {
        Ok(c) => c,
        Err(e) => return Json(serde_json::json!({ "ok": false, "error": e })),
    };
    let mut items = load();
    if let Some(old) = items.iter().find(|x| x.id == c.id) {
        c.last_ok_ms = old.last_ok_ms;
        c.last_status = old.last_status.clone();
        if let Some(slot) = items.iter_mut().find(|x| x.id == c.id) {
            *slot = c.clone();
        }
    } else {
        items.push(c.clone());
    }
    match save(&items) {
        Ok(()) => Json(serde_json::json!({ "ok": true, "connection": c, "connections": items })),
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

#[derive(Debug, Deserialize)]
pub struct IdRequest {
    pub id: String,
}

pub async fn remove(
    State(_st): State<AppState>,
    Json(req): Json<IdRequest>,
) -> Json<serde_json::Value> {
    let mut items = load();
    let before = items.len();
    items.retain(|x| x.id != req.id);
    if items.len() == before {
        return Json(serde_json::json!({ "ok": false, "error": "未找到该连接" }));
    }
    match save(&items) {
        Ok(()) => Json(serde_json::json!({ "ok": true, "connections": items })),
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

fn host_port(raw: &str, default_port: u16) -> Option<(String, u16)> {
    let s = raw.trim().trim_start_matches("https://").trim_start_matches("http://")
        .trim_start_matches("vnc://").trim_start_matches("rdp://");
    let s = s.trim_end_matches('/');
    // user@host:port → host:port
    let host_part = s.rsplit('@').next().unwrap_or(s);
    if let Some((h, p)) = host_part.rsplit_once(':') {
        let port = p.parse().ok()?;
        Some((h.trim_matches(['[', ']']).to_string(), port))
    } else {
        Some((host_part.trim_matches(['[', ']']).to_string(), default_port))
    }
}

/// TCP 连通性探测（带超时，供 ssh/vnc/rdp）
pub fn tcp_probe(target: &str, default_port: u16) -> Result<u64, String> {
    let (host, port) = host_port(target, default_port)
        .ok_or_else(|| format!("无法解析地址: {target}"))?;
    let start = Instant::now();
    let addrs: Vec<_> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("解析 {host} 失败: {e}"))?
        .collect();
    let mut last = String::new();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
            Ok(_) => return Ok(start.elapsed().as_millis() as u64),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("{host}:{port} 不可达 ({last})"))
}

/// 真探测一条连接，并把状态写回文件
pub async fn test_conn(_st: &AppState, c: &RemoteConnection) -> serde_json::Value {
    let start = Instant::now();
    let res = match c.kind.as_str() {
        "bolloon" => {
            let url = format!("{}/api/version", c.target.trim_end_matches('/'));
            match crate::native::peer_json("GET", url, None).await {
                Ok(v) => Ok(format!("bolloon 可达: {}", v["version"].as_str().unwrap_or("ok"))),
                Err(e) => Err(e),
            }
        }
        "ssh" => tcp_probe(&c.target, 22).map(|ms| format!("SSH 端口可达 ({ms}ms)")),
        "vnc" => tcp_probe(&c.target, 5900).map(|ms| format!("VNC 端口可达 ({ms}ms)")),
        "rdp" => tcp_probe(&c.target, 3389).map(|ms| format!("RDP 端口可达 ({ms}ms)")),
        "http" => tcp_probe(&c.target, if c.target.starts_with("https://") { 443 } else { 80 })
            .map(|ms| format!("HTTP 端口可达 ({ms}ms)")),
        _ => Err("未知类型".into()),
    };
    let ms = start.elapsed().as_millis() as u64;
    let mut items = load();
    for item in &mut items {
        if item.id == c.id {
            item.last_status = match &res {
                Ok(s) => s.clone(),
                Err(e) => format!("不可达: {e}"),
            };
            if res.is_ok() {
                item.last_ok_ms = chrono::Utc::now().timestamp_millis() as u64;
            }
        }
    }
    let _ = save(&items);
    match res {
        Ok(msg) => serde_json::json!({ "ok": true, "id": c.id, "ms": ms, "message": msg }),
        Err(e) => serde_json::json!({ "ok": false, "id": c.id, "ms": ms, "error": e }),
    }
}

pub async fn test(
    State(st): State<AppState>,
    Json(req): Json<IdRequest>,
) -> Json<serde_json::Value> {
    let Some(c) = load().into_iter().find(|x| x.id == req.id) else {
        return Json(serde_json::json!({ "ok": false, "error": "未找到该连接" }));
    };
    Json(test_conn(&st, &c).await)
}

/// 真打开：http/vnc/rdp 走统一浏览器打开器；ssh 只给命令（不代管凭据、不自动起终端）
pub async fn open(
    State(_st): State<AppState>,
    Json(req): Json<IdRequest>,
) -> Json<serde_json::Value> {
    let Some(c) = load().into_iter().find(|x| x.id == req.id) else {
        return Json(serde_json::json!({ "ok": false, "error": "未找到该连接" }));
    };
    if c.kind == "ssh" {
        let cmd = if c.target.contains('@') {
            format!("ssh {}", c.target)
        } else {
            format!("ssh {}", c.target)
        };
        return Json(serde_json::json!({ "ok": true, "action": "command", "command": cmd, "note": "不代管凭据，复制到终端执行" }));
    }
    let url = if c.kind == "bolloon" {
        format!("{}/?app=desktop", c.target.trim_end_matches('/'))
    } else {
        c.target.clone()
    };
    match crate::browser_data::open_url(&url) {
        Ok(msg) => Json(serde_json::json!({ "ok": true, "action": "opened", "url": url, "detail": msg })),
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_and_host_port() {
        let c = validate(&RemoteConnection {
            name: "实验室".into(),
            target: "http://127.0.0.1:54188".into(),
            kind: "bolloon".into(),
            ..Default::default()
        }).unwrap();
        assert!(c.id.starts_with("rc-"));
        assert!(validate(&RemoteConnection {
            name: "坏".into(), target: "ftp://x".into(), kind: "bolloon".into(), ..Default::default()
        }).is_err());
        assert_eq!(host_port("root@10.0.0.5:2222", 22), Some(("10.0.0.5".into(), 2222)));
        assert_eq!(host_port("vnc://10.0.0.5", 5900), Some(("10.0.0.5".into(), 5900)));
    }
}
