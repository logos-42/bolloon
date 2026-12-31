//! Telegram Bot API 客户端（长轮询 getUpdates + 发送）。
//!
//! 刻意不用任何 telegram crate：只需 getUpdates/sendMessage/sendChatAction/getMe 三个动作，
//! 并且 URL 里带 token，本模块的所有错误都不带 URL，避免 token 进日志。

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub struct TelegramApi {
    client: reqwest::Client,
    base: String,
    token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Update {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<Message>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub message_id: i64,
    #[serde(default)]
    pub from: Option<User>,
    pub chat: Chat,
    #[serde(default)]
    pub date: i64,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Me {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Serialize)]
struct GetUpdatesArgs {
    offset: i64,
    timeout: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_updates: Option<Vec<&'static str>>,
}

#[derive(Debug, Serialize)]
struct SendMessageArgs<'a> {
    chat_id: i64,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to_message_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct SentMessage {
    pub message_id: i64,
}

impl TelegramApi {
    pub fn new(cfg: &crate::config::TelegramConfig, token: String) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent("bolloon-gateway/0.1")
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .context("构建 Telegram HTTP client 失败")?;
        Ok(Self {
            client,
            base: cfg.api_base_url.trim_end_matches('/').to_string(),
            token,
        })
    }

    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.base, self.token, method)
    }

    /// 长轮询：超时 30s 级别；429/5xx/网络错误内部重试最多 3 次。
    pub async fn get_updates(&self, offset: i64, timeout_secs: u64) -> Result<Vec<Update>> {
        let body = GetUpdatesArgs {
            offset,
            timeout: timeout_secs,
            allowed_updates: Some(vec!["message"]),
        };
        let mut last_err = None;
        for attempt in 0..3 {
            match self
                .request::<GetUpdatesArgs, Vec<Update>>("getUpdates", Some(&body))
                .await
            {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let retry = e.retry_after.unwrap_or(if attempt == 0 { 1 } else { 2 });
                    last_err = Some(e);
                    tracing::warn!(
                        attempt = attempt + 1,
                        retry_after = retry,
                        error = %last_err.as_ref().map(|e| e.message.clone()).unwrap_or_default(),
                        "Telegram getUpdates 失败，等待后重试"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(retry)).await;
                }
            }
        }
        Err(match last_err {
            Some(e) => anyhow!(e.message),
            None => anyhow!("getUpdates 失败"),
        })
    }

    pub async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
    ) -> Result<SentMessage> {
        let body = SendMessageArgs {
            chat_id,
            text,
            reply_to_message_id: reply_to,
        };
        self.request::<SendMessageArgs<'_>, SentMessage>("sendMessage", Some(&body))
            .await
            .map_err(anyhow::Error::from)
    }

    pub async fn send_chat_action(&self, chat_id: i64, action: &str) -> Result<()> {
        #[derive(Serialize)]
        struct Args<'a> {
            chat_id: i64,
            action: &'a str,
        }
        let body = Args { chat_id, action };
        self.request::<Args<'_>, serde_json::Value>("sendChatAction", Some(&body))
            .await
            .map_err(anyhow::Error::from)?;
        Ok(())
    }

    pub async fn get_me(&self) -> Result<Me> {
        let me: Me = self.request::<serde_json::Value, Me>("getMe", None).await?;
        Ok(me)
    }

    /// 通用请求：POST（有 body）或 GET（无 body），解析 {ok, result}。
    /// 错误统一成 TelegramFailure，消息里不含 URL/token。
    async fn request<B: Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        body: Option<&B>,
    ) -> std::result::Result<R, TelegramFailure> {
        let url = self.url(method);
        let request = match body {
            Some(b) => self.client.post(&url).json(b),
            None => self.client.get(&url),
        };
        let resp = request
            .send()
            .await
            .map_err(|_| TelegramFailure::network("网络请求失败"))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(TelegramFailure::http(status.as_u16(), truncate(&text, 300)));
        }
        let value: serde_json::Value = resp
            .json()
            .await
            .map_err(|_| TelegramFailure::network("响应不是 JSON"))?;

        if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let code = value
                .get("error_code")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let desc = value
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let retry_after = value
                .pointer("/parameters/retry_after")
                .and_then(|v| v.as_u64());
            return Err(TelegramFailure::api(code, desc, retry_after));
        }
        let result = value
            .get("result")
            .cloned()
            .ok_or_else(|| TelegramFailure::api(0, "响应缺少 result", None))?;
        serde_json::from_value(result).map_err(|_| TelegramFailure::parse("result 类型不符"))
    }
}

#[derive(Debug)]
pub struct TelegramFailure {
    pub message: String,
    pub retry_after: Option<u64>,
}

impl TelegramFailure {
    fn network(msg: &str) -> Self {
        Self {
            message: msg.to_string(),
            retry_after: None,
        }
    }
    fn http(status: u16, body: String) -> Self {
        Self {
            message: format!("HTTP {status}: {}", truncate(&body, 200)),
            retry_after: None,
        }
    }
    fn api(code: i64, desc: &str, retry_after: Option<u64>) -> Self {
        let retry_after = if code == 429 { retry_after } else { None };
        Self {
            message: format!("API {code}: {desc}"),
            retry_after,
        }
    }
    fn parse(msg: &str) -> Self {
        Self {
            message: msg.to_string(),
            retry_after: None,
        }
    }
}

impl std::fmt::Display for TelegramFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TelegramFailure {}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}
