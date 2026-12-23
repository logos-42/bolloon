//! QQ 机器人（QQ Bot Open Platform v2）：WebSocket 网关收消息，REST 发送。
//!
//! 协议对齐 Hermes `qqbot` 插件（adapter.py / send.py）：
//! - token：POST https://bots.qq.com/app/getAppAccessToken {"appId","clientSecret"} -> access_token
//! - 网关：GET {api}/gateway（Authorization: QQBot <token>）-> {"url": "wss://..."}
//! - WS：op 10 Hello -> op 2 Identify（intents/shard/properties）或 op 6 Resume
//! - 事件：op 0 READY 存 session_id；C2C_MESSAGE_CREATE / GROUP_MESSAGE_CREATE /
//!   GROUP_AT_MESSAGE_CREATE 转 Inbound；op 11 ACK；op 7 服务器要求重连；op 9 会话失效
//! - 发送：POST {api}/v2/users/{openid}/messages（私聊）或
//!   /v2/groups/{guild}/messages（群），body {"msg_type":0,"content":...,"msg_seq":u64}
//!
//! 限制：纯文本（图片/文件/语音/markdown 暂不支持），不处理 guild 频道消息。
//!
//! 注意：tokio-tungstenite 默认特征不含 TLS，wss 需要 Cargo.toml 开启
//!   `features = ["rustls-tls-webpki-roots"]`（否则连接失败 TlsFeatureNotEnabled）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

use crate::config::{Config, QqConfig};
use crate::dispatcher::{Dispatcher, Platform};
use crate::protocol::{ChatType, Inbound, MessageSender, SentMessage};
use crate::state::AppState;

/// access token 接口：官方固定域名，不随 api_base 变化。
const TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";

/// 配置里未显式指定时的网关（不作为回退用）。
const DEFAULT_GATEWAY_URL: &str = "wss://api.sgroup.qq.com/gateway";

/// 网关重连退避：2,5,10,30,60s，之后固定 60s（永久重连，像 Python 适配器一样）。
const RECONNECT_BACKOFF: &[u64] = &[2, 5, 10, 30, 60];

/// 拒绝未授权用户/群时的回复。
const DENIED_MESSAGE: &str = "抱歉，你的账号未被这个机器人允许使用。";

/// 开启的 intents：C2C 私聊消息、群 @ 消息、群消息、互动（与 Python 适配器一致）。
const INTENTS: u64 = (1u64 << 25) | (1u64 << 30) | (1u64 << 12) | (1u64 << 26);

/// 需要处理的群事件：GROUP_AT_MESSAGE_CREATE 含 @，GROUP_MESSAGE_CREATE 含全部群消息。
const GROUP_EVENTS: [&str; 2] = ["GROUP_MESSAGE_CREATE", "GROUP_AT_MESSAGE_CREATE"];

/// 私聊事件。
const C2C_EVENT: &str = "C2C_MESSAGE_CREATE";

/// READY 后心跳的默认间隔（毫秒），Hello 会用服务端的值覆盖。
const DEFAULT_HEARTBEAT_MS: u64 = 30_000;

/// 心跳发送间隔 = Hello interval * 0.8（与 Python 适配器一致）。
const HEARTBEAT_RATIO_NUM: u32 = 4;
const HEARTBEAT_RATIO_DEN: u32 = 5;

// ───────────────────────────── Token / HTTP ─────────────────────────────

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at: Instant,
}

/// QQ 共享客户端：access token 缓存（静态 token 或 bots.qq.com 换取）、
/// 网关地址、chat_id → 是否群（MessageSender 接口没有 chat_type）。
struct QqClient {
    api_base: String,
    app_id: String,
    client_secret: String,
    static_token: Option<String>,
    http: reqwest::Client,
    token_lock: Mutex<Option<CachedToken>>,
    chat_kinds: Mutex<HashMap<String, bool>>,
}

impl QqClient {
    fn new(qq: &QqConfig, static_token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("bolloon-gateway")
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            api_base: qq.api_base_url.trim_end_matches('/').to_string(),
            app_id: qq.app_id.trim().to_string(),
            client_secret: qq.client_secret.clone(),
            static_token: static_token
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
            http,
            token_lock: Mutex::new(None),
            chat_kinds: Mutex::new(HashMap::new()),
        }
    }

    /// 静态 token：qq.token 优先，其次环境变量 qq.token_env。
    fn static_token(qq: &QqConfig) -> Option<String> {
        let from_config = qq
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if from_config.is_some() {
            return from_config;
        }
        std::env::var(&qq.token_env)
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    }

    /// 可用的 access token：静态 token 或缓存/换取的 app access token。
    async fn access_token(&self) -> Result<String> {
        if let Some(token) = &self.static_token {
            return Ok(token.clone());
        }
        let mut guard = self.token_lock.lock().await;
        if let Some(cached) = guard.as_ref() {
            if cached.expires_at > Instant::now() + Duration::from_secs(60) {
                return Ok(cached.token.clone());
            }
        }
        let body = json!({
            "appId": self.app_id,
            "clientSecret": self.client_secret,
        });
        let resp = self
            .http
            .post(TOKEN_URL)
            .json(&body)
            .send()
            .await
            .context("qq 请求 access token 失败（网络）")?;
        let status = resp.status();
        let data: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(anyhow!(
                "qq 请求 access token 失败 HTTP {status}: {}",
                qq_error_text(&data)
            ));
        }
        let token = data
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "qq access token 响应缺少 access_token: {}",
                    qq_error_text(&data)
                )
            })?;
        let expires_in = data
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(7200);
        *guard = Some(CachedToken {
            token: token.to_string(),
            expires_at: Instant::now() + Duration::from_secs(expires_in),
        });
        Ok(token.to_string())
    }

    /// GET {api}/gateway，返回 wss 地址。
    async fn gateway_url(&self, token: &str) -> Result<String> {
        let url = format!("{}/gateway", self.api_base);
        let resp = self
            .http
            .get(&url)
            .header("Authorization", format!("QQBot {token}"))
            .send()
            .await
            .context("qq 获取 gateway URL 失败（网络）")?;
        let status = resp.status();
        let data: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(anyhow!(
                "qq 获取 gateway URL 失败 HTTP {status}: {}",
                qq_error_text(&data)
            ));
        }
        data.get("url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("qq gateway 响应缺少 url: {}", qq_error_text(&data)))
    }

    /// 登记 chat_id 类型：MessageSender::send 没有 chat_type 参数，而 QQ 群/私聊
    /// 端点不同（/v2/groups vs /v2/users），所以由平台在收到每条消息时登记；
    /// 未登记的（本进程内没有收到过）按私聊处理。
    async fn register_chat(&self, chat_id: &str, is_group: bool) {
        self.chat_kinds
            .lock()
            .await
            .insert(chat_id.to_string(), is_group);
    }

    /// 发送一条纯文本。`reply_to` 给出时加 message_reference（被动回复）。
    async fn send_text(
        &self,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<SentMessage> {
        if chat_id.trim().is_empty() {
            return Err(anyhow!("qq 发送消息：chat_id 为空"));
        }
        let is_group = self
            .chat_kinds
            .lock()
            .await
            .get(chat_id)
            .copied()
            .unwrap_or(false);
        let token = self.access_token().await?;
        let url = messages_path(&self.api_base, chat_id, is_group);
        let body = text_body(text, next_msg_seq(), reply_to);
        let resp = self
            .http
            .post(&url)
            .header("Authorization", format!("QQBot {token}"))
            .json(&body)
            .send()
            .await
            .with_context(|| format!("qq 发送消息失败 (chat={chat_id})"))?;
        let status = resp.status();
        let data: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(anyhow!(
                "qq 发送消息失败 HTTP {status} (chat={chat_id}): {}",
                qq_error_text(&data)
            ));
        }
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(SentMessage { id })
    }
}

/// 错误响应里的 message（不含任何凭据）。
fn qq_error_text(data: &Value) -> String {
    data.get("message")
        .and_then(Value::as_str)
        .or_else(|| data.get("msg").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| data.to_string())
}

/// 发送文本的 REST 路径：私聊 /v2/users/{openid}/messages，群 /v2/groups/{guild}/messages。
fn messages_path(api_base: &str, chat_id: &str, is_group: bool) -> String {
    let kind = if is_group { "groups" } else { "users" };
    format!(
        "{}/v2/{}/{}/messages",
        api_base.trim_end_matches('/'),
        kind,
        chat_id
    )
}

/// 发文本 body：msg_type 0（text）+ content + msg_seq；reply_to 时加 message_reference。
fn text_body(content: &str, msg_seq: u64, reply_to: Option<&str>) -> Value {
    let mut body = json!({
        "msg_type": 0,
        "content": content,
        "msg_seq": msg_seq,
    });
    if let Some(reply_to) = reply_to.filter(|r| !r.is_empty()) {
        body["message_reference"] = json!({ "message_id": reply_to });
    }
    body
}

/// msg_seq：时间戳（ms）与进程内自增序混合，u64，单连接内唯一。
fn next_msg_seq() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    now ^ (seq << 32)
}

// ───────────────────────────── 发送（MessageSender） ─────────────────────────────

/// QQ 纯文本发送：REST POST /v2/{users|groups}/{id}/messages，msg_type 0。
pub struct QqSender {
    client: Arc<QqClient>,
}

#[async_trait::async_trait]
impl MessageSender for QqSender {
    async fn send(
        &self,
        platform: &str,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<SentMessage> {
        if platform != "qq" {
            return Err(anyhow!("QqSender 无法发送 {platform} 消息"));
        }
        self.client.send_text(chat_id, text, reply_to).await
    }

    async fn typing(&self, _platform: &str, _chat_id: &str) -> Result<()> {
        // QQ Bot 的 input notify 需要绑定消息上下文，且本适配器只处理文本；不发。
        Ok(())
    }
}

// ───────────────────────────── 平台（WebSocket） ─────────────────────────────

#[derive(Clone)]
struct SessionState {
    session_id: String,
    seq: u64,
}

enum FrameAction {
    None,
    /// 需要发往当前 websocket 的身份/心跳帧。
    Send(Value),
    /// 关闭当前连接，由 run 循环重连（Hello 时 Resume 或 Identify）。
    Reconnect,
}

pub struct QqPlatform {
    client: Arc<QqClient>,
    sender: Arc<dyn MessageSender>,
    allowed_chat_ids: Vec<String>,
    allowed_user_ids: Vec<String>,
    session: Mutex<Option<SessionState>>,
    /// 显式配置了非默认 gateway_url 时，GET /gateway 失败的回退。
    fallback_gateway: Option<String>,
}

/// op 2 Identify：没有 session 时在 Hello 后发出。
fn identify_frame(token: &str) -> Value {
    json!({
        "op": 2,
        "d": {
            "token": format!("QQBot {token}"),
            "intents": INTENTS,
            "shard": [0, 1],
            "properties": {
                "$os": "Linux",
                "$browser": "bolloon-gateway",
                "$device": "bolloon-gateway",
            },
        },
    })
}

/// op 6 Resume：连接时已知 session_id/seq 时发出。
fn resume_frame(token: &str, session_id: &str, seq: u64) -> Value {
    json!({
        "op": 6,
        "d": {
            "token": format!("QQBot {token}"),
            "session_id": session_id,
            "seq": seq,
        },
    })
}

impl QqPlatform {
    fn new(client: Arc<QqClient>, sender: Arc<dyn MessageSender>, qq: &QqConfig) -> Self {
        let fallback = {
            let url = qq.gateway_url.trim();
            if url.is_empty() || url == DEFAULT_GATEWAY_URL {
                None
            } else {
                Some(url.to_string())
            }
        };
        Self {
            client,
            sender,
            allowed_chat_ids: qq.allowed_chat_ids.clone(),
            allowed_user_ids: qq.allowed_user_ids.clone(),
            session: Mutex::new(None),
            fallback_gateway: fallback,
        }
    }

    /// allowlist：两边都为空允许所有；否则 chat 与 user 须同时匹配（类 Telegram）。
    fn allowed(&self, inbound: &Inbound) -> bool {
        let chats = &self.allowed_chat_ids;
        let users = &self.allowed_user_ids;
        if chats.is_empty() && users.is_empty() {
            return true;
        }
        let chat_ok = chats.is_empty() || chats.iter().any(|id| id == &inbound.chat_id);
        let user_ok = users.is_empty() || users.iter().any(|id| id == &inbound.user_id);
        chat_ok && user_ok
    }

    async fn handle_inbound(
        &self,
        event: &str,
        d: &Value,
        dispatcher: &Arc<Dispatcher>,
        state: &Arc<AppState>,
    ) -> Result<()> {
        let Some(inbound) = qq_inbound(event, d) else {
            return Ok(());
        };
        let is_group = inbound.chat_type == ChatType::Group;
        // 先登记，拒绝/回复都用正确的 endpoint。
        self.client.register_chat(&inbound.chat_id, is_group).await;

        if !self.allowed(&inbound) {
            tracing::warn!(
                chat_id = %inbound.chat_id,
                user_id = %inbound.user_id,
                "qq 拒绝未授权的消息"
            );
            // 也推进去重，重连/重放不会反复回复。
            let _ = self
                .sender
                .send("qq", &inbound.chat_id, DENIED_MESSAGE, None)
                .await;
            let _ = state.record_update("qq", inbound.update_key, None).await;
            return Ok(());
        }

        let update_key = inbound.update_key.clone();
        match dispatcher.dispatch(inbound).await {
            Ok(()) => {
                if let Err(err) = state.record_update("qq", update_key, None).await {
                    tracing::warn!(error = %err, "qq 记录 cursor 失败");
                }
            }
            Err(err) => {
                // 失败不推进：重连/重放后可能重收同一条（at-least-once，不保证去重）。
                tracing::error!(error = %err, "qq dispatch 失败，不推进 cursor");
            }
        }
        Ok(())
    }

    /// 处理一个 websocket 帧；返回需要发送的身份帧或是否需要重连。
    #[allow(clippy::too_many_arguments)]
    async fn on_frame(
        &self,
        payload: &Value,
        token: &str,
        dispatcher: &Arc<Dispatcher>,
        state: &Arc<AppState>,
        connected: &mut bool,
        heartbeat: &mut Duration,
        next_heartbeat: &mut Instant,
    ) -> Result<FrameAction> {
        let op = payload.get("op").and_then(Value::as_u64).unwrap_or(0);
        match op {
            10 => {
                // Hello：有 session 就 Resume，否则 Identify。
                let interval_ms = payload
                    .pointer("/d/heartbeat_interval")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_HEARTBEAT_MS);
                *heartbeat = Duration::from_millis(interval_ms.max(10_000));
                *next_heartbeat =
                    Instant::now() + *heartbeat * HEARTBEAT_RATIO_NUM / HEARTBEAT_RATIO_DEN;
                let session = self.session.lock().await.clone();
                let frame = match &session {
                    Some(s) if !s.session_id.is_empty() => {
                        resume_frame(token, &s.session_id, s.seq)
                    }
                    _ => identify_frame(token),
                };
                tracing::debug!(resumed = session.is_some(), "qq 发送 Identify/Resume");
                Ok(FrameAction::Send(frame))
            }
            0 => match payload.get("t").and_then(Value::as_str).unwrap_or("") {
                "READY" => {
                    if let Some(session_id) =
                        payload.pointer("/d/session_id").and_then(Value::as_str)
                    {
                        let seq = payload
                            .get("s")
                            .and_then(Value::as_u64)
                            .or_else(|| payload.pointer("/d/seq").and_then(Value::as_u64))
                            .unwrap_or(0);
                        *self.session.lock().await = Some(SessionState {
                            session_id: session_id.to_string(),
                            seq,
                        });
                        *connected = true;
                        tracing::info!(%session_id, seq, "qq READY，开始接收消息");
                    }
                    Ok(FrameAction::None)
                }
                "RESUMED" => {
                    *connected = true;
                    tracing::info!("qq 会话恢复");
                    Ok(FrameAction::None)
                }
                event @ ("C2C_MESSAGE_CREATE"
                | "GROUP_MESSAGE_CREATE"
                | "GROUP_AT_MESSAGE_CREATE") => {
                    if let Some(d) = payload.get("d") {
                        self.handle_inbound(event, d, dispatcher, state).await?;
                    }
                    Ok(FrameAction::None)
                }
                _ => Ok(FrameAction::None),
            },
            11 => {
                // heartbeat ACK
                Ok(FrameAction::None)
            }
            7 => {
                tracing::warn!("qq 服务器要求重连 (op 7)");
                Ok(FrameAction::Reconnect)
            }
            9 => {
                // 会话失效：d=true 仍可 Resume，d=false 必须重 Identify；统一清掉并重连，
                // 重新 Hello 时会按是否有 session 选择 Resume/Identify。
                let resumable = payload.get("d").and_then(Value::as_bool).unwrap_or(false);
                if !resumable {
                    *self.session.lock().await = None;
                    tracing::warn!("qq 会话失效 (op 9, 不可恢复)：清 session 后重连并 Identify");
                } else {
                    tracing::warn!("qq 会话失效 (op 9, 可恢复)：重连后 Resume");
                }
                Ok(FrameAction::Reconnect)
            }
            _ => {
                tracing::debug!(op, "qq 忽略未知 op");
                Ok(FrameAction::None)
            }
        }
    }

    /// 常驻：连接 → 读循环 → 断开/错误后按退避重连。收到 SIGINT 退出。
    async fn run_loop(&self, dispatcher: Arc<Dispatcher>, state: Arc<AppState>) -> Result<()> {
        let mut backoff_idx = 0usize;
        loop {
            let connected = match self.session_loop(&dispatcher, &state).await {
                Ok(connected) => connected,
                Err(err) => {
                    tracing::error!(error = %err, "qq websocket 循环异常");
                    false
                }
            };
            let delay = RECONNECT_BACKOFF[backoff_idx];
            if connected {
                // 曾成功建立/收到消息：重置退避（像 Python 适配器那样在稳定连接上重置）。
                backoff_idx = 0;
            } else {
                backoff_idx = (backoff_idx + 1).min(RECONNECT_BACKOFF.len().saturating_sub(1));
            }
            tracing::warn!(delay_secs = delay, "qq 断开，等待后重连");
            let slept =
                tokio::time::timeout(Duration::from_secs(delay), tokio::signal::ctrl_c()).await;
            if slept.is_ok() {
                tracing::info!("qq 收到 SIGINT，退出");
                return Ok(());
            }
        }
    }

    /// 单次连接：token → gateway URL → websocket → 读/心跳循环。
    /// 返回值表示本次连接是否曾 READY（用于重置退避）。
    async fn session_loop(
        &self,
        dispatcher: &Arc<Dispatcher>,
        state: &Arc<AppState>,
    ) -> Result<bool> {
        let token = self.client.access_token().await?;
        let url = match self.client.gateway_url(&token).await {
            Ok(url) => url,
            Err(err) => match self.fallback_gateway.as_deref() {
                Some(fallback) => {
                    tracing::warn!(error = %err, gateway = %fallback, "qq GET /gateway 失败，使用配置的 gateway_url");
                    fallback.to_string()
                }
                None => return Err(err),
            },
        };

        let (mut ws, _response) = tokio_tungstenite::connect_async(url.as_str())
            .await
            .with_context(|| format!("qq 连接网关失败: {url}"))?;
        tracing::info!(gateway = %url, "qq websocket 已连接");

        let mut heartbeat = Duration::from_millis(DEFAULT_HEARTBEAT_MS);
        let mut next_heartbeat =
            Instant::now() + heartbeat * HEARTBEAT_RATIO_NUM / HEARTBEAT_RATIO_DEN;
        let mut connected = false;

        loop {
            let wait = (next_heartbeat - Instant::now())
                .max(Duration::from_millis(50))
                .min(Duration::from_secs(1));
            match tokio::time::timeout(wait, ws.next()).await {
                Ok(Some(msg)) => match msg {
                    Ok(Message::Text(text)) => {
                        let payload: Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(err) => {
                                tracing::warn!(error = %err, "qq 收到非 JSON 的 websocket 消息");
                                continue;
                            }
                        };
                        let action = self
                            .on_frame(
                                &payload,
                                &token,
                                dispatcher,
                                state,
                                &mut connected,
                                &mut heartbeat,
                                &mut next_heartbeat,
                            )
                            .await?;
                        match action {
                            FrameAction::None => {}
                            FrameAction::Send(frame) => {
                                ws.send(Message::Text(frame.to_string()))
                                    .await
                                    .map_err(|err| anyhow!("qq 发送 websocket 消息失败: {err}"))?;
                            }
                            FrameAction::Reconnect => return Ok(connected),
                        }
                    }
                    Ok(Message::Close(_)) => {
                        tracing::warn!("qq websocket 服务器关闭");
                        return Ok(connected);
                    }
                    Ok(_) => {}
                    Err(err) => return Err(anyhow!("qq websocket 读取错误: {err}")),
                },
                Ok(None) => return Ok(connected),
                Err(_) => {
                    if Instant::now() >= next_heartbeat {
                        let seq = self
                            .session
                            .lock()
                            .await
                            .as_ref()
                            .map(|s| s.seq)
                            .unwrap_or(0);
                        ws.send(Message::Text(json!({"op": 1, "d": seq}).to_string()))
                            .await
                            .map_err(|err| anyhow!("qq 发送心跳失败: {err}"))?;
                        next_heartbeat =
                            Instant::now() + heartbeat * HEARTBEAT_RATIO_NUM / HEARTBEAT_RATIO_DEN;
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl Platform for QqPlatform {
    fn name(&self) -> &'static str {
        "qq"
    }

    fn sender(&self) -> Arc<dyn MessageSender> {
        self.sender.clone()
    }

    async fn run(&self, dispatcher: Arc<Dispatcher>, state: Arc<AppState>) -> Result<()> {
        if self.allowed_chat_ids.is_empty() && self.allowed_user_ids.is_empty() {
            tracing::warn!(
                "qq allowlist 为空：接受所有用户/群的消息（请配置 allowed_chat_ids / allowed_user_ids 收紧）"
            );
        }
        self.run_loop(dispatcher, state).await
    }
}

// ───────────────────────────── 协议转换 ─────────────────────────────

/// QQ dispatch 事件 → Inbound（纯文本）。未知事件/缺字段返回 None。
fn qq_inbound(event: &str, d: &Value) -> Option<Inbound> {
    let message_id = d.get("id")?.as_str()?.to_string();
    let text = d
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let author = d.get("author")?.as_object()?;

    let (chat_id, chat_type, user_id, user_name) = match event {
        C2C_EVENT => {
            // 私聊：chat_id = user_openid，user_id = user_openid
            let user = author.get("user_openid")?.as_str()?;
            (user.to_string(), ChatType::Private, user.to_string(), None)
        }
        e if GROUP_EVENTS.contains(&e) => {
            // 群：chat_id = group_openid，user_id = author.member_openid
            let group = d.get("group_openid")?.as_str()?;
            let member = author.get("member_openid")?.as_str()?;
            let name = author
                .get("member")
                .and_then(|m| m.as_object())
                .and_then(|m| m.get("nick"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    author
                        .get("nick")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            (group.to_string(), ChatType::Group, member.to_string(), name)
        }
        _ => return None,
    };

    Some(Inbound {
        platform: "qq".to_string(),
        account: "default".to_string(),
        chat_id,
        chat_type,
        user_id,
        user_name,
        message_id: message_id.clone(),
        text,
        reply_to: None,
        update_key: format!("qq:{message_id}"),
    })
}

// ───────────────────────────── 工厂 ─────────────────────────────

/// 按配置构造 QQ 平台；qq.enabled=false，或既无 token（qq.token / token_env）
/// 也无 app_id/client_secret 时返回 None。
///
/// token 解析：qq.token > 环境变量 qq.token_env > 调用 bots.qq.com 换取。
/// 最后一步是 HTTP 请求（异步），工厂只能做同步的"是否可启动"判断，
/// 实际换 token 发生在首次连接/首次发送（见 QqClient::access_token）。
pub fn platform_from_config(cfg: &Config) -> Option<Arc<dyn Platform>> {
    let qq = &cfg.qq;
    if !qq.enabled {
        return None;
    }
    let static_token = QqClient::static_token(qq);
    let has_credentials = !qq.app_id.trim().is_empty() && !qq.client_secret.trim().is_empty();
    if static_token.is_none() && !has_credentials {
        tracing::warn!(
            "qq 已启用但未配置 qq.token（或 {}）也未配置 qq.app_id/client_secret，QQ 平台不可用",
            qq.token_env
        );
        return None;
    }
    let client = Arc::new(QqClient::new(qq, static_token));
    let sender: Arc<dyn MessageSender> = Arc::new(QqSender {
        client: client.clone(),
    });
    Some(Arc::new(QqPlatform::new(client, sender, qq)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qq_config(
        enabled: bool,
        token: Option<&str>,
        app_id: &str,
        secret: &str,
        chats: &[&str],
        users: &[&str],
    ) -> QqConfig {
        QqConfig {
            enabled,
            token_env: "BOLLOON_QQ_TEST_TOKEN_ENV".to_string(),
            token: token.map(str::to_string),
            app_id: app_id.to_string(),
            client_secret: secret.to_string(),
            api_base_url: "https://api.sgroup.qq.com/".to_string(),
            gateway_url: DEFAULT_GATEWAY_URL.to_string(),
            allowed_chat_ids: chats.iter().map(|s| s.to_string()).collect(),
            allowed_user_ids: users.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn cfg_with(qq: QqConfig) -> Config {
        Config {
            qq,
            ..Config::default()
        }
    }

    fn platform_for(qq: QqConfig) -> QqPlatform {
        let client = Arc::new(QqClient::new(&qq, QqClient::static_token(&qq)));
        let sender: Arc<dyn MessageSender> = Arc::new(QqSender {
            client: client.clone(),
        });
        QqPlatform::new(client, sender, &qq)
    }

    fn c2c_event(id: &str, user_openid: &str, content: &str) -> Value {
        json!({
            "op": 0,
            "t": C2C_EVENT,
            "s": 1,
            "d": {
                "id": id,
                "content": content,
                "author": { "user_openid": user_openid },
                "timestamp": "1700000000"
            }
        })
    }

    fn group_event(id: &str, group_openid: &str, member_openid: &str, content: &str) -> Value {
        json!({
            "op": 0,
            "t": "GROUP_MESSAGE_CREATE",
            "s": 2,
            "d": {
                "id": id,
                "content": content,
                "group_openid": group_openid,
                "author": {
                    "member_openid": member_openid,
                    "member": { "nick": "张三" }
                }
            }
        })
    }

    #[test]
    fn inbound_c2c_maps_fields() {
        let frame = c2c_event("M1", "U1", "  你好  ");
        let d = frame.get("d").unwrap();
        let inbound = qq_inbound(C2C_EVENT, d).expect("c2c 应转换");
        assert_eq!(inbound.platform, "qq");
        assert_eq!(inbound.account, "default");
        assert_eq!(inbound.chat_id, "U1");
        assert_eq!(inbound.chat_type, ChatType::Private);
        assert_eq!(inbound.user_id, "U1");
        assert_eq!(inbound.user_name, None);
        assert_eq!(inbound.message_id, "M1");
        assert_eq!(inbound.text, "你好");
        assert_eq!(inbound.update_key, "qq:M1");
        assert_eq!(inbound.reply_to, None);
    }

    #[test]
    fn inbound_group_maps_fields() {
        let frame = group_event("G1", "GROUP1", "U2", "hello group");
        let d = frame.get("d").unwrap();
        let inbound = qq_inbound("GROUP_MESSAGE_CREATE", d).expect("group 应转换");
        assert_eq!(inbound.chat_id, "GROUP1");
        assert_eq!(inbound.chat_type, ChatType::Group);
        assert_eq!(inbound.user_id, "U2");
        assert_eq!(inbound.user_name.as_deref(), Some("张三"));
        assert_eq!(inbound.message_id, "G1");
        assert_eq!(inbound.update_key, "qq:G1");
    }

    #[test]
    fn inbound_group_at_event_also_supported() {
        let frame = group_event("G2", "GROUP1", "U3", "@bot hi");
        let d = frame.get("d").unwrap();
        let inbound = qq_inbound("GROUP_AT_MESSAGE_CREATE", d).expect("@ 事件应转换");
        assert_eq!(inbound.chat_id, "GROUP1");
        assert_eq!(inbound.user_id, "U3");
        assert_eq!(inbound.chat_type, ChatType::Group);
    }

    #[test]
    fn inbound_group_requires_member_openid() {
        let d = json!({"id": "G3", "content": "x", "group_openid": "GROUP1", "author": {}});
        assert!(qq_inbound("GROUP_MESSAGE_CREATE", &d).is_none());
    }

    #[test]
    fn inbound_unknown_event_ignored() {
        let d = json!({"id": "X", "content": "hi", "author": {"user_openid": "U"}});
        assert!(qq_inbound("GUILD_MESSAGE_CREATE", &d).is_none());
        assert!(qq_inbound("INTERACTION_CREATE", &d).is_none());
    }

    #[test]
    fn inbound_missing_content_is_empty_string() {
        let d = json!({"id": "M4", "author": {"user_openid": "U4"}});
        let inbound = qq_inbound(C2C_EVENT, &d).expect("缺 content 仍应转换（text 为空）");
        assert_eq!(inbound.text, "");
        assert_eq!(inbound.chat_id, "U4");
    }

    #[test]
    fn allowlist_empty_allows_everyone() {
        let qq = qq_config(true, Some("t"), "", "", &[], &[]);
        let platform = platform_for(qq);
        let inbound = Inbound {
            platform: "qq".into(),
            account: "default".into(),
            chat_id: "ANY".into(),
            chat_type: ChatType::Private,
            user_id: "ANYUSER".into(),
            user_name: None,
            message_id: "M".into(),
            text: "hi".into(),
            reply_to: None,
            update_key: "qq:M".into(),
        };
        assert!(platform.allowed(&inbound));
    }

    #[test]
    fn allowlist_chat_and_user() {
        let mk = |chat: &str, user: &str| Inbound {
            platform: "qq".into(),
            account: "default".into(),
            chat_id: chat.into(),
            chat_type: ChatType::Group,
            user_id: user.into(),
            user_name: None,
            message_id: "M".into(),
            text: "hi".into(),
            reply_to: None,
            update_key: "qq:M".into(),
        };

        // chat 列表非空、user 列表为空 → 只看 chat
        let qq = qq_config(true, Some("t"), "", "", &["GROUP1"], &[]);
        let platform = platform_for(qq);
        assert!(platform.allowed(&mk("GROUP1", "OTHER")));
        assert!(!platform.allowed(&mk("GROUP2", "U1")));

        // user 列表非空、chat 为空 → 只看 user
        let qq = qq_config(true, Some("t"), "", "", &[], &["U1"]);
        let platform = platform_for(qq);
        assert!(platform.allowed(&mk("GROUP1", "U1")));
        assert!(!platform.allowed(&mk("GROUP2", "U2")));

        // 两边都配了：chat 与 user 必须同时匹配
        let qq = qq_config(true, Some("t"), "", "", &["GROUP1"], &["U1"]);
        let platform = platform_for(qq);
        assert!(platform.allowed(&mk("GROUP1", "U1")));
        assert!(!platform.allowed(&mk("GROUP1", "U2")));
        assert!(!platform.allowed(&mk("GROUP2", "U1")));
    }

    #[test]
    fn text_body_shape() {
        let body = text_body("hello", 42, None);
        assert_eq!(body["msg_type"], 0);
        assert_eq!(body["content"], "hello");
        assert_eq!(body["msg_seq"], 42);
        assert_eq!(body.as_object().unwrap().len(), 3, "无 reply_to 不应多字段");
        assert!(body.get("message_reference").is_none());
    }

    #[test]
    fn text_body_with_reply_to_adds_message_reference() {
        let body = text_body("reply", 7, Some("M9"));
        assert_eq!(body["msg_type"], 0);
        assert_eq!(body["content"], "reply");
        assert_eq!(body["msg_seq"], 7);
        assert_eq!(body["message_reference"]["message_id"], "M9");
    }

    #[test]
    fn messages_path_private_and_group() {
        assert_eq!(
            messages_path("https://api.sgroup.qq.com", "U1", false),
            "https://api.sgroup.qq.com/v2/users/U1/messages"
        );
        assert_eq!(
            messages_path("https://api.sgroup.qq.com/", "G1", true),
            "https://api.sgroup.qq.com/v2/groups/G1/messages"
        );
    }

    #[test]
    fn next_msg_seq_is_positive_and_unique() {
        let seqs: Vec<u64> = (0..256).map(|_| next_msg_seq()).collect();
        assert!(seqs.iter().all(|s| *s > 0));
        let uniq: std::collections::HashSet<u64> = seqs.iter().copied().collect();
        assert_eq!(uniq.len(), seqs.len(), "msg_seq 不应重复");
    }

    #[test]
    fn platform_from_config_disabled_returns_none() {
        let cfg = cfg_with(qq_config(false, Some("t"), "app", "secret", &[], &[]));
        assert!(platform_from_config(&cfg).is_none());
    }

    #[test]
    fn platform_from_config_without_token_or_credentials_returns_none() {
        let qq = qq_config(true, None, "", "", &[], &[]);
        let qq = QqConfig {
            token_env: "BOLLOON_QQ_TEST_DEFINITELY_MISSING".to_string(),
            ..qq
        };
        assert!(platform_from_config(&cfg_with(qq)).is_none());
    }

    #[test]
    fn platform_from_config_with_static_token_is_some() {
        let cfg = cfg_with(qq_config(true, Some("tok-123"), "", "", &[], &[]));
        let platform = platform_from_config(&cfg).expect("有静态 token 应启用");
        assert_eq!(platform.name(), "qq");
    }

    #[test]
    fn platform_from_config_with_credentials_only_is_some() {
        let cfg = cfg_with(qq_config(true, None, "appid", "secret", &[], &[]));
        let platform =
            platform_from_config(&cfg).expect("有 app_id/client_secret 应启用（懒取 token）");
        assert_eq!(platform.name(), "qq");
    }

    #[test]
    fn platform_from_config_prefers_config_token_over_env() {
        let key = "BOLLOON_QQ_TEST_STATIC_PRECEDENCE";
        // SAFETY: 测试独占该变量名，仅在本断言期间设置并清理
        unsafe { std::env::set_var(key, "env-token") };
        let qq = qq_config(true, Some("cfg-token"), "", "", &[], &[]);
        let qq = QqConfig {
            token_env: key.to_string(),
            ..qq
        };
        assert_eq!(QqClient::static_token(&qq).as_deref(), Some("cfg-token"));
        unsafe { std::env::remove_var(key) };
    }

    #[test]
    fn platform_from_config_falls_back_to_env_token() {
        let key = "BOLLOON_QQ_TEST_ENV_FALLBACK";
        // SAFETY: 测试独占该变量名，仅在本断言期间设置并清理
        unsafe { std::env::set_var(key, "env-token") };
        let qq = qq_config(true, None, "", "", &[], &[]);
        let qq = QqConfig {
            token_env: key.to_string(),
            ..qq
        };
        assert_eq!(QqClient::static_token(&qq).as_deref(), Some("env-token"));
        assert!(platform_from_config(&cfg_with(qq)).is_some());
        unsafe { std::env::remove_var(key) };
    }

    #[test]
    fn identify_and_resume_frames() {
        let id = identify_frame("TOK");
        assert_eq!(id["op"], 2);
        assert_eq!(id["d"]["token"], "QQBot TOK");
        assert_eq!(id["d"]["intents"], INTENTS);
        assert_eq!(id["d"]["shard"], json!([0, 1]));
        assert_eq!(id["d"]["properties"]["$os"], "Linux");
        assert_eq!(id["d"]["properties"]["$browser"], "bolloon-gateway");
        assert_eq!(id["d"]["properties"]["$device"], "bolloon-gateway");

        let resume = resume_frame("TOK", "SID123", 42);
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["token"], "QQBot TOK");
        assert_eq!(resume["d"]["session_id"], "SID123");
        assert_eq!(resume["d"]["seq"], 42);
    }

    #[tokio::test]
    async fn sender_rejects_other_platform() {
        let qq = qq_config(true, Some("tok"), "", "", &[], &[]);
        let client = Arc::new(QqClient::new(&qq, Some("tok".into())));
        let sender = QqSender { client };
        let err = sender
            .send("telegram", "1", "hi", None)
            .await
            .expect_err("非 qq platform 应失败");
        assert!(err.to_string().contains("telegram"));
    }
}
