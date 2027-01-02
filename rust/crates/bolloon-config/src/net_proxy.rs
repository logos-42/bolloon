//! 统一出站代理策略（2027-01-02，A+B 收口）：下沉到最低共享 crate，
//! 让 `bolloon-llm` / `bolloon-agent` / `bolloon-web` 共用同一份策略真源。
//!
//! * `direct`：显式禁用环境代理（`reqwest::ClientBuilder::no_proxy` / `ureq::try_proxy_from_env(false)`）
//! * `system`：沿用系统 HTTP(S)_PROXY/ALL_PROXY
//! * `manual`：使用偏好里的 http(s) 代理 URL
//!
//! 不篡改进程全局环境变量，避免影响并行会话与子进程。缺省/坏文件回退 `system`。

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

pub const PREFS_FILE: &str = "preferences.json";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProxyPolicy {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub url: String,
}

fn default_mode() -> String {
    "system".into()
}

impl Default for ProxyPolicy {
    fn default() -> Self {
        Self {
            mode: default_mode(),
            url: String::new(),
        }
    }
}

/// 偏好文件落盘位置：`<BOLLOON_HOME|HOME/.bolloon>/rust/preferences.json`，
/// 与 `bolloon_agent::home::BolloonHome::resolve().root()` 同口径（不反向依赖 agent crate）。
pub fn preferences_path() -> std::path::PathBuf {
    let base = std::env::var("BOLLOON_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| home_dir().join(".bolloon"));
    base.join("rust").join(PREFS_FILE)
}

fn home_dir() -> std::path::PathBuf {
    if let Ok(h) = std::env::var("HOME") {
        return std::path::PathBuf::from(h);
    }
    if let Ok(h) = std::env::var("USERPROFILE") {
        return std::path::PathBuf::from(h);
    }
    std::path::PathBuf::from(".")
}

#[derive(Debug, Deserialize)]
struct NetworkSection {
    #[serde(default)]
    proxy_mode: Option<String>,
    #[serde(default)]
    proxy_url: Option<String>,
    #[serde(default)]
    connect_timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PrefsFile {
    #[serde(default)]
    network: Option<NetworkSection>,
}

/// 读运行期偏好里的代理策略；缺文件 / 损坏 / 非法值一律回退 `system`。
pub fn from_preferences_file() -> ProxyPolicy {
    from_preferences_path(&preferences_path())
}

pub fn from_preferences_path(path: &Path) -> ProxyPolicy {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return ProxyPolicy::default();
    };
    let Ok(v) = serde_json::from_str::<PrefsFile>(&raw) else {
        return ProxyPolicy::default();
    };
    let net = v.network.unwrap_or(NetworkSection {
        proxy_mode: None,
        proxy_url: None,
        connect_timeout_ms: None,
    });
    let p = ProxyPolicy {
        mode: net.proxy_mode.unwrap_or_else(default_mode),
        url: net.proxy_url.unwrap_or_default(),
    };
    if p.validate().is_ok() {
        p
    } else {
        ProxyPolicy::default()
    }
}

/// 偏好里的连接超时（毫秒），钳制到 1s~60s；供出站 client 复用。
pub fn connect_timeout_from_preferences_file() -> Duration {
    let Ok(raw) = std::fs::read_to_string(preferences_path()) else {
        return Duration::from_secs(10);
    };
    let Ok(v) = serde_json::from_str::<PrefsFile>(&raw) else {
        return Duration::from_secs(10);
    };
    let ms = v
        .network
        .and_then(|n| n.connect_timeout_ms)
        .unwrap_or(10_000)
        .clamp(1_000, 60_000);
    Duration::from_millis(ms)
}

impl ProxyPolicy {
    pub fn new(mode: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            mode: mode.into(),
            url: url.into(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self.mode.as_str() {
            "direct" | "system" => Ok(()),
            "manual" => {
                let u = self.url.trim();
                if !(u.starts_with("http://") || u.starts_with("https://")) {
                    Err("手动代理需要 http:// 或 https:// 地址".into())
                } else {
                    Ok(())
                }
            }
            other => Err(format!("未知代理模式: {other}")),
        }
    }

    pub fn effective_url(&self) -> Option<String> {
        match self.mode.as_str() {
            "direct" => None,
            "manual" => Some(self.url.trim().to_string()).filter(|s| !s.is_empty()),
            _ => system_env_proxy(),
        }
    }

    /// 按策略构造 reqwest client。`direct` 真绕过环境代理；`system` 沿用；`manual` 指定代理。
    pub fn reqwest_client(
        &self,
        connect_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<reqwest::Client, String> {
        self.validate()?;
        let mut b = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(total_timeout);
        match self.mode.as_str() {
            "direct" => b = b.no_proxy(),
            "system" => {}
            "manual" => {
                let proxy = reqwest::Proxy::all(self.url.trim())
                    .map_err(|e| format!("代理地址无效: {e}"))?;
                b = b.proxy(proxy);
            }
            _ => unreachable!("validate 已拒绝"),
        }
        b.build().map_err(|e| format!("HTTP client 构造失败: {e}"))
    }

    /// 按策略构造 ureq Agent。
    pub fn ureq_agent(&self, timeout: Duration) -> Result<ureq::Agent, String> {
        self.validate()?;
        let mut b = ureq::AgentBuilder::new().timeout(timeout);
        match self.mode.as_str() {
            "direct" => b = b.try_proxy_from_env(false),
            "system" => b = b.try_proxy_from_env(true),
            "manual" => {
                let proxy = ureq::Proxy::new(self.url.trim())
                    .map_err(|e| format!("代理地址无效: {e}"))?;
                b = b.proxy(proxy);
            }
            _ => unreachable!("validate 已拒绝"),
        }
        Ok(b.build())
    }
}

pub fn system_env_proxy() -> Option<String> {
    for k in [
        "ALL_PROXY",
        "all_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                return Some(v);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[tokio::test]
    async fn direct_bypasses_dead_env_proxy_and_system_honors_it() {
        use std::io::{Read, Write};
        let _g = ENV_GUARD.lock().unwrap();
        // 本地回显服务：真连验证而非只看 Debug 字符串
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = srv.local_addr().unwrap();
        let th = std::thread::spawn(move || {
            if let Ok((mut s, _)) = srv.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            }
        });
        let prev = std::env::var("HTTP_PROXY").ok();
        unsafe { std::env::set_var("HTTP_PROXY", "http://127.0.0.1:9") };
        let url = format!("http://{addr}/");

        let direct = ProxyPolicy::new("direct", "");
        assert_eq!(direct.effective_url(), None);
        let a = direct.ureq_agent(Duration::from_secs(2)).unwrap();
        assert!(format!("{a:?}").contains("proxy: None"), "{a:?}");
        let c = direct
            .reqwest_client(Duration::from_secs(2), Duration::from_secs(3))
            .unwrap();
        let got = c.get(&url).send().await.unwrap().text().await;
        assert_eq!(got.unwrap(), "ok", "direct 必须真绕过死代理");

        let system = ProxyPolicy::new("system", "");
        let cs = system
            .reqwest_client(Duration::from_secs(2), Duration::from_secs(3))
            .unwrap();
        assert!(cs.get(&url).send().await.is_err(), "system 应走死代理而失败");

        let manual = ProxyPolicy::new("manual", "http://127.0.0.1:9");
        let cm = manual
            .reqwest_client(Duration::from_secs(2), Duration::from_secs(3))
            .unwrap();
        assert!(cm.get(&url).send().await.is_err(), "manual 指向死代理应失败");

        match prev {
            Some(v) => unsafe { std::env::set_var("HTTP_PROXY", v) },
            None => unsafe { std::env::remove_var("HTTP_PROXY") },
        }
        let _ = th.join();
    }

    #[test]
    fn manual_uses_configured_proxy_and_rejects_bad_url() {
        let p = ProxyPolicy::new("manual", "http://127.0.0.1:7890");
        assert_eq!(p.effective_url().as_deref(), Some("http://127.0.0.1:7890"));
        let a = p.ureq_agent(Duration::from_secs(5)).unwrap();
        assert!(format!("{a:?}").contains("port: 7890"), "{a:?}");
        let c = p
            .reqwest_client(Duration::from_secs(5), Duration::from_secs(10))
            .unwrap();
        assert!(format!("{c:?}").contains("127.0.0.1:7890"), "{c:?}");
        assert!(ProxyPolicy::new("manual", "ftp://bad")
            .reqwest_client(Duration::from_secs(1), Duration::from_secs(1))
            .is_err());
        assert!(ProxyPolicy::new("unknown", "").validate().is_err());
    }

    #[test]
    fn reads_preferences_file_and_falls_back_on_corruption() {
        let dir = std::env::temp_dir().join(format!(
            "bolloon-proxy-policy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("prefs.json");
        std::fs::write(
            &f,
            r#"{"network":{"proxy_mode":"direct","proxy_url":"","connect_timeout_ms":7777}}"#,
        )
        .unwrap();
        assert_eq!(from_preferences_path(&f), ProxyPolicy::new("direct", ""));
        std::fs::write(&f, "{bad json").unwrap();
        assert_eq!(from_preferences_path(&f), ProxyPolicy::default());
        assert_eq!(from_preferences_path(&dir.join("missing.json")), ProxyPolicy::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
