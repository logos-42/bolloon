//! 网络代理 / 直连（2027-01-02）：三模式统一出站代理
//!
//! * `direct`：显式 `try_proxy_from_env(false)`，**真绕过**系统 HTTP(S)_PROXY/ALL_PROXY
//! * `system`：沿用环境变量（ureq `try_proxy_from_env(true)`）
//! * `manual`：使用偏好里的 http/https 代理 URL
//!
//! 单一真源 = `bolloon_config::net_proxy::ProxyPolicy`（读 `preferences::network`）。
//! 已下沉到共享 crate，供 LLM / ASR / 验证 / 钱包 / 链上 / 更新器 / 网络工具共用；
//! 不篡改进程全局环境变量（避免影响并行会话与子进程）。

use std::time::{Duration, Instant};

use axum::{Json, extract::Query, extract::State};
use serde::Deserialize;

use crate::preferences::{self, NetworkPrefs};
use crate::server::AppState;

const PROBE_URL: &str = "https://bolloon.cn/";

fn policy_of(p: &NetworkPrefs) -> bolloon_config::net_proxy::ProxyPolicy {
    bolloon_config::net_proxy::ProxyPolicy::new(&p.proxy_mode, &p.proxy_url)
}

/// 当前模式下实际会走哪个代理（纯函数，便于前端展示与单测）
pub fn effective_proxy(p: &NetworkPrefs) -> Option<String> {
    policy_of(p).effective_url()
}

pub fn system_env_proxy() -> Option<String> {
    bolloon_config::net_proxy::system_env_proxy()
}

/// 按偏好构造 ureq Agent（直连模式禁用环境代理探测）
pub fn agent_for(p: &NetworkPrefs) -> Result<ureq::Agent, String> {
    let timeout = Duration::from_millis(p.connect_timeout_ms.clamp(1_000, 60_000) as u64);
    policy_of(p).ureq_agent(timeout)
}

/// 按偏好构造 reqwest Client（站内出站统一入口）
pub fn reqwest_client(p: &NetworkPrefs, total_timeout: Duration) -> Result<reqwest::Client, String> {
    let connect = Duration::from_millis(p.connect_timeout_ms.clamp(1_000, 60_000) as u64);
    policy_of(p).reqwest_client(connect, total_timeout)
}

/// 从偏好文件读当前策略构造 reqwest Client（异步端点便捷入口）
pub fn reqwest_client_from_file(total_timeout: Duration) -> Result<reqwest::Client, String> {
    let policy = bolloon_config::net_proxy::from_preferences_file();
    let connect = bolloon_config::net_proxy::connect_timeout_from_preferences_file();
    policy.reqwest_client(connect, total_timeout)
}

/// 全局便捷出站（供自动更新等模块使用）
pub fn outbound_get(url: &str) -> Result<String, String> {
    let p = preferences::load().network;
    let agent = agent_for(&p)?;
    let resp = agent
        .get(url)
        .set("User-Agent", "bolloon/0.7")
        .call()
        .map_err(|e| format!("请求失败 ({}): {e}", p.proxy_mode))?;
    resp.into_string()
        .map_err(|e| format!("读取响应失败: {e}"))
}

#[derive(Debug, Deserialize)]
pub struct ProbeQuery {
    #[serde(default)]
    pub url: Option<String>,
}

/// GET /api/network/proxy?probe=1
pub async fn get(
    State(_st): State<AppState>,
    Query(q): Query<ProbeQuery>,
) -> Json<serde_json::Value> {
    let p = preferences::load().network;
    let mut out = serde_json::json!({
        "ok": true,
        "mode": p.proxy_mode,
        "proxy_url": p.proxy_url,
        "effective_proxy": effective_proxy(&p),
        "system_env_proxy": system_env_proxy(),
        "connect_timeout_ms": p.connect_timeout_ms,
    });
    if q.url.as_deref() == Some("probe") {
        out["probe"] = probe(&p, PROBE_URL);
    }
    Json(out)
}

/// 真探测当前模式出站连通性（同步短请求，不阻塞长连接）
pub fn probe(p: &NetworkPrefs, url: &str) -> serde_json::Value {
    let start = Instant::now();
    match agent_for(p).and_then(|a| {
        a.head(url)
            .call()
            .map(|r| r.status())
            .map_err(|e| format!("{e}"))
    }) {
        Ok(status) => serde_json::json!({
            "ok": true, "status": status, "ms": start.elapsed().as_millis(),
            "url": url, "via": effective_proxy(p),
        }),
        Err(e) => serde_json::json!({
            "ok": false, "error": e, "ms": start.elapsed().as_millis(),
            "url": url, "via": effective_proxy(p),
        }),
    }
}

#[derive(Debug, Deserialize)]
pub struct ProbeRequest {
    #[serde(default)]
    pub url: Option<String>,
}

/// POST /api/network/proxy/probe
pub async fn probe_endpoint(
    State(_st): State<AppState>,
    Json(req): Json<ProbeRequest>,
) -> Json<serde_json::Value> {
    let p = preferences::load().network;
    let url = req.url.as_deref().unwrap_or(PROBE_URL);
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Json(serde_json::json!({ "ok": false, "error": "探测地址需 http(s)://" }));
    }
    Json(probe(&p, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_ignores_env_proxy_and_manual_uses_config() {
        let mut p = NetworkPrefs::default();
        p.proxy_mode = "direct".into();
        let a = agent_for(&p).unwrap();
        assert!(format!("{a:?}").contains("proxy: None"), "{a:?}");
        assert_eq!(effective_proxy(&p), None);

        p.proxy_mode = "manual".into();
        p.proxy_url = "http://127.0.0.1:7890".into();
        let a = agent_for(&p).unwrap();
        let dbg = format!("{a:?}");
        assert!(dbg.contains("server: \"127.0.0.1\"") && dbg.contains("port: 7890"), "{dbg}");
        assert_eq!(effective_proxy(&p).as_deref(), Some("http://127.0.0.1:7890"));

        p.proxy_url = "ftp://bad".into();
        assert!(agent_for(&p).is_err());
    }
}
