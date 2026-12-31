//! 落在本地 bolloon web 服务的 agent 执行面（/api/chat 与 /api/chat/stop）。
//!
//! 网关只做「把外部消息翻译成一次 chat turn」，不复制 agent/工具/权限逻辑；
//! 所有权限与预算由 bolloon 本进程既有的 Harness/Policy 兜底。

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

use crate::config::LocalConfig;
use crate::text::truncate;

pub struct Engine {
    client: reqwest::Client,
    api_url: String,
    timeout: Duration,
}

impl Engine {
    pub fn new(cfg: &LocalConfig) -> Result<Self> {
        let timeout = Duration::from_secs(cfg.request_timeout_secs.max(5));
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent("bolloon-gateway/0.1")
            .build()
            .context("构建 HTTP client 失败")?;
        Ok(Self {
            client,
            api_url: cfg.api_url.trim_end_matches('/').to_string(),
            timeout,
        })
    }

    pub async fn health(&self) -> Result<Value> {
        let url = format!("{}/api/health", self.api_url);
        let value = self
            .client
            .get(url)
            .timeout(self.timeout)
            .send()
            .await
            .context("调用 /api/health 失败（bolloon web 服务是否在运行？）")?
            .json()
            .await
            .context("解析 /api/health 响应失败")?;
        Ok(value)
    }

    /// 发一次 agent turn；返回模型最终回复文本。
    pub async fn reply(
        &self,
        session_id: &str,
        message: &str,
        agent_id: Option<&str>,
    ) -> Result<String> {
        let body = json!({
            "message": message,
            "session_id": session_id,
            "agent_id": agent_id,
        });
        let resp = self
            .client
            .post(format!("{}/api/chat", self.api_url))
            .json(&body)
            .timeout(self.timeout)
            .send()
            .await
            .context("调用 /api/chat 失败")?;
        let status = resp.status();
        let value: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(anyhow!(
                "/api/chat HTTP {}: {}",
                status,
                truncate(&value.to_string(), 300)
            ));
        }
        value
            .get("reply")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!("/api/chat 响应缺少 reply 字段"))
    }

    /// 取消该会话正在跑的 turn（返回是否有正在运行的）
    pub async fn stop(&self, session_id: &str) -> Result<bool> {
        let body = json!({ "session_id": session_id });
        let resp = self
            .client
            .post(format!("{}/api/chat/stop", self.api_url))
            .json(&body)
            .timeout(self.timeout)
            .send()
            .await
            .context("调用 /api/chat/stop 失败")?;
        let value: Value = resp.json().await.unwrap_or(Value::Null);
        Ok(value
            .get("was_running")
            .and_then(|v| v.as_bool())
            .unwrap_or(false))
    }
}
