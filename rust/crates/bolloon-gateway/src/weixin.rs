//! 微信（iLink 长轮训）平台适配器：纯文本通路。
//!
//! 协议对齐 Hermes 插件 `weixin/adapter.py`（iLink Bot API）：
//! - 收消息：`POST {base}/ilink/bot/getupdates`，body `{"get_updates_buf": buf, "base_info": {...}}`
//!
//!  （长轮询，超时由服务端 `longpolling_timeout_ms` 控制）。返回的新 `get_updates_buf` 只有在
//!   整批处理完毕后才推进（dispatch 失败不推进，保证至少一次）。
//! - 发消息：`POST {base}/ilink/bot/sendmessage`，`msg` 含 `from_user_id`/`to_user_id`/`client_id`/
//!   `message_type=2`/`message_state=2`/`item_list[type=1, text_item.text]`，并带对方最新
//!   `context_token`（不知道就省略）。
//! - 只处理文本（`item_list` 里 type==1 的条目）；图片/语音/文件不支持，忽略。
//!
//! 授权：`allowed_chat_ids`/`allowed_user_ids` 非空时按「chat 且 user」双白名单；两者都为空则允许全部
//! （启动告警），并对被拒绝的消息用 sender 回复一条拒绝文本。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};

use crate::config::{Config, WeixinConfig};
use crate::dispatcher::{Dispatcher, Platform};
use crate::protocol::{ChatType, Inbound, MessageSender, SentMessage};
use crate::state::AppState;

/// iLink 基础地址（与 Python `ILINK_BASE_URL` 一致）。
const ILINK_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
const EP_GET_UPDATES: &str = "ilink/bot/getupdates";
const EP_SEND_MESSAGE: &str = "ilink/bot/sendmessage";

const ILINK_APP_ID: &str = "bot";
const CHANNEL_VERSION: &str = "2.2.0";
/// Python `ILINK_APP_CLIENT_VERSION = (2 << 16) | (2 << 8) | 0`。
const ILINK_APP_CLIENT_VERSION: i64 = (2 << 16) | (2 << 8);

const MSG_TYPE_BOT: i64 = 2;
const MSG_STATE_FINISH: i64 = 2;
const ITEM_TEXT: i64 = 1;

const DEFAULT_POLL_TIMEOUT_MS: u64 = 30_000;
const MIN_POLL_MS: u64 = 1_000;
const MAX_POLL_MS: u64 = 300_000;
/// 长轮询请求的额外容忍（服务端可能在 `longpolling_timeout_ms` 之后才返回）。
const LONG_POLL_SLACK_MS: u64 = 15_000;

/// 连续失败退避：2, 5, 10, 30, 60s（达到上限后保持 60s）。
const BACKOFF_SECS: [u64; 5] = [2, 5, 10, 30, 60];

/// 拒绝未授权来源时的回复（与 telegram.rs 保持一致的文案）。
const REFUSAL_TEXT: &str = "抱歉，你的账号未被这个机器人允许使用。";

/// chat_id → 最新 context_token（发送回复必须引用对方最新 token；进程内共享）。
type ContextTokens = Arc<Mutex<HashMap<String, String>>>;

// ───────────────────────────── 纯函数（便于单测） ─────────────────────────────

/// 从 `item_list` 取第一条 type==1 文本条的 `text_item.text`（与 Python `_extract_text` 一致）。
fn extract_text(item_list: &[Value]) -> String {
    for item in item_list {
        let Some(item) = item.as_object() else {
            continue;
        };
        if item.get("type").and_then(Value::as_i64) != Some(ITEM_TEXT) {
            continue;
        }
        let text = item
            .get("text_item")
            .and_then(Value::as_object)
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return text.to_string();
    }
    String::new()
}

/// 解析 `msg` 里第一个非空 id 字段（`room_id`/`chat_room_id`、`to_user_id`、`from_user_id`、`message_id`）。
/// 与 Python 一致：字符串或数字都按字符串取（iLink 有时返回数字 id）。
fn first_id(msg: &Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        let Some(value) = msg.get(*key) else { continue };
        let text = match value {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    i.to_string()
                } else if let Some(u) = n.as_u64() {
                    u.to_string()
                } else {
                    n.as_f64().map(|f| f.to_string()).unwrap_or_default()
                }
            }
            _ => String::new(),
        };
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

/// 判断聊天类型与 chat_id（已解析的 msg 对象）。
///
/// - 有 `room_id`（或 `chat_room_id`）→ 群聊，chat_id = room_id；
/// - 否则 `msg_type == 1` 且 `to_user_id != account_id` → 群聊（chat_id = from_user_id，见下说明）；
/// - 其余 → 私聊，chat_id = from_user_id。
///
/// 注意：account_id 为空时不算「bot 自己」，此时一律按私聊处理（避免把发给 bot 的私聊误判成群）。
fn classify_map(msg: &Map<String, Value>, account_id: &str) -> (ChatType, String) {
    let room_id = first_id(msg, &["room_id", "chat_room_id"]);
    let sender = first_id(msg, &["from_user_id"]);
    let to_user = first_id(msg, &["to_user_id"]);
    let msg_type = msg.get("msg_type").and_then(Value::as_i64).unwrap_or(0);

    let group = !room_id.is_empty()
        || (msg_type == 1
            && !account_id.is_empty()
            && !to_user.is_empty()
            && to_user != account_id);

    if group {
        // 有 room_id 时 chat_id = room_id；否则退回 from_user_id（任务约定）。
        (
            ChatType::Group,
            if room_id.is_empty() { sender } else { room_id },
        )
    } else {
        (ChatType::Private, sender)
    }
}

/// 双白名单：都为空则允许（调用方负责告警），否则 chat 且 user 必须命中。
fn is_allowed(cfg: &WeixinConfig, chat_id: &str, user_id: &str) -> bool {
    if cfg.allowed_chat_ids.is_empty() && cfg.allowed_user_ids.is_empty() {
        return true;
    }
    let chat_ok = cfg.allowed_chat_ids.is_empty()
        || cfg
            .allowed_chat_ids
            .iter()
            .any(|id| id.trim() == chat_id.trim());
    let user_ok = cfg.allowed_user_ids.is_empty()
        || cfg
            .allowed_user_ids
            .iter()
            .any(|id| id.trim() == user_id.trim());
    chat_ok && user_ok
}

/// 是否「自己发的消息」（account_id 为空时无法判断，返回 false）。
fn is_self_message(msg: &Value, account_id: &str) -> bool {
    if account_id.is_empty() {
        return false;
    }
    msg.as_object()
        .map(|obj| first_id(obj, &["from_user_id"]) == account_id)
        .unwrap_or(false)
}

/// 把 iLink 消息转换成 `Inbound`；无法处理（缺 sender/无文本）返回 None。
fn build_inbound(msg: &Value, account_id: &str) -> Option<Inbound> {
    let obj = msg.as_object()?;
    let sender_id = first_id(obj, &["from_user_id"]);
    let message_id = first_id(obj, &["message_id"]);
    if sender_id.is_empty() || message_id.is_empty() {
        return None;
    }
    let item_list = obj
        .get("item_list")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let text = extract_text(item_list);
    if text.trim().is_empty() {
        // 纯媒体/空文本：本适配器只处理文本
        return None;
    }
    let (chat_type, chat_id) = classify_map(obj, account_id);
    Some(Inbound {
        platform: "weixin".to_string(),
        account: "default".to_string(),
        chat_id,
        chat_type,
        user_id: sender_id.clone(),
        user_name: Some(sender_id),
        message_id: message_id.clone(),
        text,
        reply_to: None,
        update_key: format!("weixin:{message_id}"),
    })
}

/// 构造 sendmessage 的请求体（Python `_send_message` + `_api_post` 的 `base_info`）。
fn build_send_payload(chat_id: &str, text: &str, context_token: Option<&str>) -> Value {
    let mut msg = Map::new();
    msg.insert("from_user_id".to_string(), Value::String(String::new()));
    msg.insert("to_user_id".to_string(), Value::String(chat_id.to_string()));
    msg.insert(
        "client_id".to_string(),
        Value::String(uuid::Uuid::new_v4().to_string()),
    );
    msg.insert("message_type".to_string(), Value::from(MSG_TYPE_BOT));
    msg.insert("message_state".to_string(), Value::from(MSG_STATE_FINISH));
    msg.insert(
        "item_list".to_string(),
        json!([{ "type": ITEM_TEXT, "text_item": { "text": text } }]),
    );
    if let Some(token) = context_token.filter(|t| !t.is_empty()) {
        msg.insert(
            "context_token".to_string(),
            Value::String(token.to_string()),
        );
    }
    json!({ "msg": Value::Object(msg), "base_info": { "channel_version": CHANNEL_VERSION } })
}

/// Python `_headers`：X-WECHAT-UIN = base64(随机 4 字节大整数的十进制字符串)。
fn uin_header() -> String {
    let bytes: [u8; 4] = uuid::Uuid::new_v4().as_bytes()[..4]
        .try_into()
        .expect("uuid 固定 16 字节");
    let decimal = u32::from_be_bytes(bytes).to_string();
    BASE64.encode(decimal.as_bytes())
}

fn put_header(headers: &mut HeaderMap, name: &str, value: &str) {
    let name = HeaderName::from_bytes(name.as_bytes()).expect("合法 header 名");
    let value = HeaderValue::from_str(value).expect("合法 header 值");
    headers.insert(name, value);
}

/// Python `_headers` 的请求头（Content-Length 由调用方给出 body 的字节长度）。
fn weixin_headers(token: &str, content_len: usize) -> HeaderMap {
    let mut headers = HeaderMap::new();
    put_header(&mut headers, "content-type", "application/json");
    put_header(&mut headers, "authorization-type", "ilink_bot_token");
    put_header(&mut headers, "x-wechat-uin", &uin_header());
    put_header(&mut headers, "ilink-app-id", ILINK_APP_ID);
    put_header(
        &mut headers,
        "ilink-app-clientversion",
        &ILINK_APP_CLIENT_VERSION.to_string(),
    );
    put_header(&mut headers, "content-length", &content_len.to_string());
    if !token.is_empty() {
        put_header(&mut headers, "authorization", &format!("Bearer {token}"));
    }
    headers
}

/// 通用 POST：带 iLink 头 + `base_info` 的 JSON body。
async fn post_json(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    endpoint: &str,
    payload: &Value,
    timeout_ms: u64,
) -> Result<Value> {
    let body = serde_json::to_string(payload).context("序列化 iLink 请求体")?;
    let url = format!("{base_url}/{endpoint}");
    let response = http
        .post(&url)
        .headers(weixin_headers(token, body.len()))
        .body(body.clone())
        .timeout(Duration::from_millis(timeout_ms))
        .send()
        .await
        .map_err(|err| anyhow!("iLink {endpoint} 请求失败: {err}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(
            "iLink {endpoint} HTTP {status}: {}",
            truncate(&text, 300)
        ));
    }
    serde_json::from_str(&text)
        .with_context(|| format!("iLink {endpoint} 响应不是 JSON: {}", truncate(&text, 200)))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn backoff_secs(failures: u32) -> u64 {
    let idx = failures.saturating_sub(1) as usize;
    BACKOFF_SECS[idx.min(BACKOFF_SECS.len() - 1)]
}

// ───────────────────────────── 出站 sender ─────────────────────────────

/// 微信文本发送器：持有 HTTP client/token/context token 表。
#[derive(Clone)]
pub struct WeixinSender {
    http: reqwest::Client,
    base_url: String,
    token: String,
    context_tokens: ContextTokens,
}

impl WeixinSender {
    pub fn new(
        http: reqwest::Client,
        base_url: String,
        token: String,
        context_tokens: ContextTokens,
    ) -> Self {
        Self {
            http,
            base_url,
            token,
            context_tokens,
        }
    }

    /// 记下 chat 的最新 context_token（收到对方消息时由 poll 循环调用）。
    pub fn remember_context_token(&self, chat_id: &str, token: &str) {
        if token.is_empty() {
            return;
        }
        if let Ok(mut map) = self.context_tokens.lock() {
            map.insert(chat_id.to_string(), token.to_string());
        }
    }

    pub async fn get_updates(&self, buf: &str, timeout_ms: u64) -> Result<Value> {
        let payload = json!({
            "get_updates_buf": buf,
            "base_info": { "channel_version": CHANNEL_VERSION },
        });
        post_json(
            &self.http,
            &self.base_url,
            &self.token,
            EP_GET_UPDATES,
            &payload,
            timeout_ms,
        )
        .await
    }
}

#[async_trait::async_trait]
impl MessageSender for WeixinSender {
    async fn send(
        &self,
        platform: &str,
        chat_id: &str,
        text: &str,
        _reply_to: Option<&str>,
    ) -> Result<SentMessage> {
        if platform != "weixin" {
            return Err(anyhow!("WeixinSender 无法发送 {platform} 消息"));
        }
        if chat_id.trim().is_empty() {
            return Err(anyhow!("weixin chat_id 为空"));
        }
        // 微信要求引用对方最新 context_token；不知道就省略（iLink 接受无 token 发送）。
        let context_token = self
            .context_tokens
            .lock()
            .expect("context token mutex poisoned")
            .get(chat_id)
            .cloned();
        let payload = build_send_payload(chat_id, text, context_token.as_deref());
        let response = post_json(
            &self.http,
            &self.base_url,
            &self.token,
            EP_SEND_MESSAGE,
            &payload,
            15_000,
        )
        .await?;

        let ret = response.get("ret").and_then(Value::as_i64).unwrap_or(0);
        let errcode = response.get("errcode").and_then(Value::as_i64).unwrap_or(0);
        if ret != 0 || errcode != 0 {
            let errmsg = response
                .get("errmsg")
                .or_else(|| response.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(anyhow!(
                "iLink sendmessage 失败 ret={ret} errcode={errcode}: {errmsg}"
            ));
        }
        // 服务端通常返回 msg_id；没有就用 chat_id 作为稳定 id（账本只需非空）。
        let id = response
            .get("msg_id")
            .or_else(|| response.get("message_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                response
                    .pointer("/msg/message_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| chat_id.to_string());
        Ok(SentMessage { id })
    }
}

// ───────────────────────────── 平台 ─────────────────────────────

pub struct WeixinPlatform {
    cfg: WeixinConfig,
    sender: Arc<WeixinSender>,
}

impl WeixinPlatform {
    pub fn new(cfg: WeixinConfig, token: String) -> Self {
        let base_url = if cfg.base_url.trim().is_empty() {
            ILINK_BASE_URL.to_string()
        } else {
            cfg.base_url.trim_end_matches('/').to_string()
        };
        let http = reqwest::Client::builder()
            .user_agent("bolloon-gateway/weixin")
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        if cfg.allowed_chat_ids.is_empty() && cfg.allowed_user_ids.is_empty() {
            tracing::warn!(
                "weixin: 未配置 allowed_chat_ids/allowed_user_ids，接受所有来源（仅限已登录账号）"
            );
        }
        tracing::info!(
            "weixin: 启动 account={} base={} allowed_chats={} allowed_users={}",
            cfg.account_id,
            base_url,
            cfg.allowed_chat_ids.len(),
            cfg.allowed_user_ids.len()
        );
        let context_tokens: ContextTokens = Arc::new(Mutex::new(HashMap::new()));
        let sender = Arc::new(WeixinSender::new(http, base_url, token, context_tokens));
        Self { cfg, sender }
    }
}

#[async_trait::async_trait]
impl Platform for WeixinPlatform {
    fn name(&self) -> &'static str {
        "weixin"
    }

    fn sender(&self) -> Arc<dyn MessageSender> {
        self.sender.clone()
    }

    async fn run(&self, dispatcher: Arc<Dispatcher>, state: Arc<AppState>) -> Result<()> {
        let mut buf = state
            .snapshot()
            .await
            .cursor("weixin")
            .map(str::to_string)
            .unwrap_or_default();
        let configured = if self.cfg.poll_timeout_ms == 0 {
            DEFAULT_POLL_TIMEOUT_MS
        } else {
            self.cfg.poll_timeout_ms
        };
        let mut poll_ms = configured.clamp(MIN_POLL_MS, MAX_POLL_MS);
        let mut failures: u32 = 0;

        loop {
            let response = match self
                .sender
                .get_updates(&buf, poll_ms + LONG_POLL_SLACK_MS)
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    failures += 1;
                    let wait = backoff_secs(failures);
                    tracing::warn!(
                        error = %err,
                        wait_secs = wait,
                        failures,
                        "weixin: getupdates 请求失败，退避后重试"
                    );
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
            };

            let ret = response.get("ret").and_then(Value::as_i64).unwrap_or(0);
            let errcode = response.get("errcode").and_then(Value::as_i64).unwrap_or(0);
            if ret != 0 || errcode != 0 {
                failures += 1;
                let wait = backoff_secs(failures);
                let errmsg = response
                    .get("errmsg")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                tracing::warn!(
                    ret,
                    errcode,
                    errmsg = %errmsg,
                    wait_secs = wait,
                    failures,
                    "weixin: getupdates 返回非零，退避后重试"
                );
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            failures = 0;

            if let Some(ms) = response
                .get("longpolling_timeout_ms")
                .and_then(Value::as_u64)
            {
                if ms > 0 {
                    poll_ms = ms.clamp(MIN_POLL_MS, MAX_POLL_MS);
                }
            }

            let msgs: Vec<Value> = response
                .get("msgs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let new_buf = response
                .get("get_updates_buf")
                .and_then(Value::as_str)
                .filter(|buf| !buf.is_empty())
                .map(str::to_string);

            // 本批已处理/已存在的 update（seen 按 "weixin:{message_id}" 存储）
            let mut seen: HashSet<String> = state
                .snapshot()
                .await
                .seen
                .get("weixin")
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect();
            let mut cursor_blocked = false;
            let mut handled = 0usize;

            for msg in &msgs {
                let Some(obj) = msg.as_object() else { continue };
                let message_id = first_id(obj, &["message_id"]);
                if message_id.is_empty() {
                    continue;
                }
                let update_key = format!("weixin:{message_id}");
                if seen.contains(&update_key) {
                    continue; // 重复/已处理
                }

                // 自己发的消息（iLink 一般不回显）：跳过但标记已处理，推进 cursor
                if is_self_message(msg, &self.cfg.account_id) {
                    if state
                        .record_update("weixin", update_key.clone(), None)
                        .await
                        .is_ok()
                    {
                        seen.insert(update_key);
                    }
                    continue;
                }

                let Some(inbound) = build_inbound(msg, &self.cfg.account_id) else {
                    // 缺 from_user_id/无文本（纯媒体）：记为已处理但不阻断 cursor
                    if state
                        .record_update("weixin", update_key.clone(), None)
                        .await
                        .is_ok()
                    {
                        seen.insert(update_key);
                    }
                    continue;
                };

                // 先存 context_token（按 chat），这样拒绝回复/后续回复都能引用它
                if let Some(token) = obj
                    .get("context_token")
                    .and_then(Value::as_str)
                    .filter(|token| !token.is_empty())
                {
                    self.sender.remember_context_token(&inbound.chat_id, token);
                }

                if !is_allowed(&self.cfg, &inbound.chat_id, &inbound.user_id) {
                    tracing::warn!(
                        chat_id = %inbound.chat_id,
                        user_id = %inbound.user_id,
                        "weixin: 拒绝未授权消息"
                    );
                    if let Err(err) = self
                        .sender
                        .send("weixin", &inbound.chat_id, REFUSAL_TEXT, None)
                        .await
                    {
                        tracing::warn!(error = %err, "weixin: 拒绝回复发送失败");
                    }
                    if state
                        .record_update("weixin", update_key.clone(), None)
                        .await
                        .is_ok()
                    {
                        seen.insert(update_key);
                    }
                    continue;
                }

                let chat_id = inbound.chat_id.clone();
                match dispatcher.dispatch(inbound).await {
                    Ok(()) => {
                        handled += 1;
                        // 只标记已处理，不动 cursor；cursor 在批次结束时统一推进
                        if state
                            .record_update("weixin", update_key.clone(), None)
                            .await
                            .is_ok()
                        {
                            seen.insert(update_key);
                        } else {
                            tracing::warn!(message_id, "weixin: 记录已处理失败");
                        }
                    }
                    Err(err) => {
                        // 失败不记录、不推进 cursor；下一轮从同一 buf 重新投递
                        cursor_blocked = true;
                        tracing::error!(
                            error = %err,
                            message_id,
                            chat_id = %chat_id,
                            "weixin: dispatch 失败，保持 cursor"
                        );
                    }
                }
            }

            if !cursor_blocked {
                if let Some(new_buf) = new_buf {
                    if new_buf != buf {
                        match state
                            .record_update("weixin", "cursor".to_string(), Some(new_buf.clone()))
                            .await
                        {
                            Ok(()) => buf = new_buf,
                            Err(err) => tracing::error!(
                                error = %err,
                                "weixin: 持久化 cursor 失败，本轮保持旧 cursor"
                            ),
                        }
                    }
                }
            } else {
                tracing::warn!(
                    messages = msgs.len(),
                    handled,
                    "weixin: 批次内有 dispatch 失败，不推进 cursor，下一轮重试"
                );
            }

            tracing::debug!(
                batch = msgs.len(),
                handled,
                cursor_advanced = !cursor_blocked,
                "weixin: 批次处理完毕"
            );
        }
    }
}

// ───────────────────────────── 工厂 ─────────────────────────────

/// 解析 Weixin token：配置里的 `token` 优先，否则读 `token_env` 环境变量。
fn resolve_weixin_token(cfg: &WeixinConfig) -> Option<String> {
    if let Some(token) = cfg.token.as_ref().map(|t| t.trim()) {
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    let env_name = cfg.token_env.trim();
    if env_name.is_empty() {
        return None;
    }
    std::env::var(env_name)
        .ok()
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
}

/// weixin 启用且能解析到 token 时返回平台，否则 None（不启用 = 不建任务）。
pub fn platform_from_config(cfg: &Config) -> Option<Arc<dyn Platform>> {
    if !cfg.weixin.enabled {
        return None;
    }
    let token = resolve_weixin_token(&cfg.weixin)?;
    Some(Arc::new(WeixinPlatform::new(cfg.weixin.clone(), token)))
}

// ───────────────────────────── 单测 ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(entries: impl IntoIterator<Item = (String, Value)>) -> Value {
        let mut map = serde_json::Map::new();
        for (key, value) in entries {
            map.insert(key, value);
        }
        Value::Object(map)
    }

    fn text_item(text: &str) -> Value {
        json!({ "type": ITEM_TEXT, "text_item": { "text": text } })
    }

    fn first_id_in(msg: &Value, keys: &[&str]) -> String {
        msg.as_object()
            .map(|obj| first_id(obj, keys))
            .unwrap_or_default()
    }

    fn classify(m: &Value, account_id: &str) -> (ChatType, String) {
        classify_map(m.as_object().expect("msg 应为对象"), account_id)
    }

    #[test]
    fn extract_text_takes_first_text_item() {
        assert_eq!(extract_text(&[]), "");
        assert_eq!(extract_text(&[json!({ "type": 2, "image_item": {} })]), "");
        assert_eq!(
            extract_text(&[
                json!({ "type": 2, "image_item": { "media": {} } }),
                text_item("hello"),
            ]),
            "hello"
        );
        assert_eq!(
            extract_text(&[text_item("a"), text_item("b")]),
            "a",
            "只取第一条文本（与 Python 一致）"
        );
        assert_eq!(extract_text(&[json!({ "type": 1, "text_item": {} })]), "");
    }

    #[test]
    fn classify_room_is_group_with_room_chat_id() {
        let m = msg([
            ("room_id".into(), json!("room-1")),
            ("from_user_id".into(), json!("user-9")),
            ("to_user_id".into(), json!("bot-1")),
            ("msg_type".into(), json!(1)),
        ]);
        assert_eq!(
            classify(&m, "bot-1"),
            (ChatType::Group, "room-1".to_string())
        );

        let m = msg([
            ("chat_room_id".into(), json!("room-2")),
            ("from_user_id".into(), json!("user-9")),
        ]);
        assert_eq!(
            classify(&m, "bot-1"),
            (ChatType::Group, "room-2".to_string())
        );
    }

    #[test]
    fn classify_dm_is_private_with_sender_chat_id() {
        let m = msg([
            ("from_user_id".into(), json!("user-9")),
            ("to_user_id".into(), json!("bot-1")),
            ("msg_type".into(), json!(1)),
        ]);
        assert_eq!(
            classify(&m, "bot-1"),
            (ChatType::Private, "user-9".to_string())
        );
    }

    #[test]
    fn classify_msg_type_1_other_recipient_is_group() {
        let m = msg([
            ("from_user_id".into(), json!("user-9")),
            ("to_user_id".into(), json!("someone-else")),
            ("msg_type".into(), json!(1)),
        ]);
        // 无 room_id 时 chat_id 退回 from_user_id（任务约定）
        assert_eq!(
            classify(&m, "bot-1"),
            (ChatType::Group, "user-9".to_string())
        );
    }

    #[test]
    fn classify_msg_type_2_is_private_even_if_recipient_differs() {
        let m = msg([
            ("from_user_id".into(), json!("user-9")),
            ("to_user_id".into(), json!("someone-else")),
            ("msg_type".into(), json!(2)),
        ]);
        assert_eq!(
            classify(&m, "bot-1"),
            (ChatType::Private, "user-9".to_string())
        );
    }

    #[test]
    fn classify_without_account_id_is_private() {
        let m = msg([
            ("from_user_id".into(), json!("user-9")),
            ("to_user_id".into(), json!("someone-else")),
            ("msg_type".into(), json!(1)),
        ]);
        assert_eq!(classify(&m, ""), (ChatType::Private, "user-9".to_string()));
    }

    #[test]
    fn build_inbound_maps_fields_and_update_key() {
        let m = msg([
            ("from_user_id".into(), json!("user-9")),
            ("to_user_id".into(), json!("bot-1")),
            ("msg_type".into(), json!(1)),
            ("message_id".into(), json!("msg-77")),
            ("context_token".into(), json!("ctx-1")),
            ("item_list".into(), json!([text_item("  hi  ")])),
        ]);
        let inbound = build_inbound(&m, "bot-1").expect("应能构造 Inbound");
        assert_eq!(inbound.platform, "weixin");
        assert_eq!(inbound.account, "default");
        assert_eq!(inbound.chat_id, "user-9");
        assert_eq!(inbound.chat_type, ChatType::Private);
        assert_eq!(inbound.user_id, "user-9");
        assert_eq!(inbound.user_name.as_deref(), Some("user-9"));
        assert_eq!(inbound.message_id, "msg-77");
        assert_eq!(inbound.text, "  hi  ");
        assert_eq!(inbound.reply_to, None);
        assert_eq!(inbound.update_key, "weixin:msg-77");
    }

    #[test]
    fn build_inbound_skips_media_only_and_missing_ids() {
        let media = msg([
            ("from_user_id".into(), json!("user-9")),
            ("message_id".into(), json!("msg-1")),
            ("item_list".into(), json!([{ "type": 2, "image_item": {} }])),
        ]);
        assert!(build_inbound(&media, "bot-1").is_none());

        let no_sender = msg([
            ("to_user_id".into(), json!("bot-1")),
            ("message_id".into(), json!("msg-2")),
            ("item_list".into(), json!([text_item("x")])),
        ]);
        assert!(build_inbound(&no_sender, "bot-1").is_none());

        let no_text = msg([
            ("from_user_id".into(), json!("user-9")),
            ("message_id".into(), json!("msg-3")),
            ("item_list".into(), json!([])),
        ]);
        assert!(build_inbound(&no_text, "bot-1").is_none());
    }

    #[test]
    fn self_message_is_detected() {
        let m = msg([
            ("from_user_id".into(), json!("bot-1")),
            ("message_id".into(), json!("m-self")),
            ("item_list".into(), json!([text_item("hi")])),
        ]);
        assert!(is_self_message(&m, "bot-1"));
        assert!(!is_self_message(&m, "bot-2"));
        assert!(!is_self_message(&m, ""), "account_id 为空时无法判断");
    }

    #[test]
    fn allowlist_empty_allows_and_denies_work() {
        let open = WeixinConfig::default();
        assert!(is_allowed(&open, "chat-1", "user-1"));

        let users_only = WeixinConfig {
            allowed_user_ids: vec!["user-1".to_string()],
            ..Default::default()
        };
        assert!(is_allowed(&users_only, "chat-1", "user-1"));
        assert!(!is_allowed(&users_only, "chat-1", "user-2"));
        // user 白名单不限制 chat
        assert!(is_allowed(&users_only, "unknown-chat", "user-1"));

        let chats_only = WeixinConfig {
            allowed_chat_ids: vec!["chat-1".to_string()],
            ..Default::default()
        };
        assert!(is_allowed(&chats_only, "chat-1", "anyone"));
        assert!(!is_allowed(&chats_only, "chat-2", "user-1"));

        let both = WeixinConfig {
            allowed_chat_ids: vec!["chat-1".to_string()],
            allowed_user_ids: vec!["user-1".to_string()],
            ..Default::default()
        };
        assert!(is_allowed(&both, "chat-1", "user-1"));
        assert!(!is_allowed(&both, "chat-1", "user-2"));
        assert!(!is_allowed(&both, "chat-2", "user-1"));
    }

    #[test]
    fn send_payload_has_python_fields_and_omits_unknown_token() {
        let payload = build_send_payload("chat-1", "hello", None);
        let msg = payload.get("msg").expect("msg 字段").as_object().unwrap();
        assert_eq!(
            msg.get("to_user_id").and_then(Value::as_str),
            Some("chat-1")
        );
        assert_eq!(msg.get("from_user_id").and_then(Value::as_str), Some(""));
        assert_eq!(msg.get("message_type").and_then(Value::as_i64), Some(2));
        assert_eq!(msg.get("message_state").and_then(Value::as_i64), Some(2));
        assert!(
            !msg.get("client_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
        );
        assert!(msg.get("context_token").is_none(), "不知道 token 时省略");
        let items = msg.get("item_list").and_then(Value::as_array).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].get("type").and_then(Value::as_i64), Some(1));
        assert_eq!(
            items[0].pointer("/text_item/text").and_then(Value::as_str),
            Some("hello")
        );
        assert_eq!(
            payload
                .pointer("/base_info/channel_version")
                .and_then(Value::as_str),
            Some("2.2.0")
        );
    }

    #[test]
    fn send_payload_includes_context_token_when_known() {
        let payload = build_send_payload("chat-1", "hi", Some("ctx-1"));
        assert_eq!(
            payload
                .pointer("/msg/context_token")
                .and_then(Value::as_str),
            Some("ctx-1")
        );
        // 空 token 仍省略
        let payload = build_send_payload("chat-1", "hi", Some(""));
        assert!(payload.pointer("/msg/context_token").is_none());
    }

    #[test]
    fn headers_match_python_shape() {
        let headers = weixin_headers("tok-123", 42);
        assert_eq!(
            headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            headers
                .get("authorization-type")
                .and_then(|v| v.to_str().ok()),
            Some("ilink_bot_token")
        );
        assert_eq!(
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer tok-123")
        );
        assert_eq!(
            headers.get("ilink-app-id").and_then(|v| v.to_str().ok()),
            Some("bot")
        );
        assert_eq!(
            headers
                .get("ilink-app-clientversion")
                .and_then(|v| v.to_str().ok()),
            Some("131584")
        );
        assert_eq!(
            headers.get("content-length").and_then(|v| v.to_str().ok()),
            Some("42")
        );
        let uin = headers
            .get("x-wechat-uin")
            .and_then(|v| v.to_str().ok())
            .unwrap();
        let decoded = BASE64.decode(uin).expect("x-wechat-uin 应可 base64 解码");
        let text = std::str::from_utf8(&decoded).unwrap();
        assert!(
            text.parse::<u32>().is_ok(),
            "X-WECHAT-UIN 应为随机 u32 十进制字符串的 base64，实际: {text:?}"
        );
    }

    #[test]
    fn headers_omit_authorization_without_token() {
        let headers = weixin_headers("", 10);
        assert!(headers.get("authorization").is_none());
        assert_eq!(
            headers
                .get("authorization-type")
                .and_then(|v| v.to_str().ok()),
            Some("ilink_bot_token")
        );
    }

    #[test]
    fn first_id_accepts_numeric_ids() {
        let m = msg([
            ("from_user_id".into(), json!(12345)),
            ("message_id".into(), json!(67890)),
            ("room_id".into(), json!(987654321)),
        ]);
        assert_eq!(first_id_in(&m, &["from_user_id"]), "12345");
        assert_eq!(first_id_in(&m, &["message_id"]), "67890");
        assert_eq!(first_id_in(&m, &["room_id"]), "987654321");
        assert_eq!(first_id_in(&m, &["missing"]), "");
        // 空字符串会继续找下一个键
        let m = msg([
            ("room_id".into(), json!("  ")),
            ("chat_room_id".into(), json!("room-x")),
        ]);
        assert_eq!(first_id_in(&m, &["room_id", "chat_room_id"]), "room-x");
    }

    #[test]
    fn backoff_sequence_is_2_5_10_30_60() {
        assert_eq!(
            (1..=5).map(backoff_secs).collect::<Vec<_>>(),
            vec![2, 5, 10, 30, 60]
        );
        assert_eq!(backoff_secs(6), 60, "达到上限后保持 60s");
    }

    #[test]
    fn platform_from_config_respects_enabled_and_token() {
        // 未启用 -> None
        let cfg = Config::default();
        assert!(platform_from_config(&cfg).is_none());

        // 启用但无 token（配置与环境都没有）-> None
        let mut cfg = Config::default();
        cfg.weixin.enabled = true;
        cfg.weixin.token = None;
        cfg.weixin.token_env = "BOLLOON_WX_TEST_ABSENT_TOKEN".to_string();
        assert!(platform_from_config(&cfg).is_none());

        // 配置里有 token -> Some("weixin")（不真发网络请求）
        cfg.weixin.token = Some("tok-1".to_string());
        let platform = platform_from_config(&cfg).expect("应启用");
        // 只验证工厂与名字（不真发网络请求；typing 用 trait 默认实现）
        assert_eq!(platform.name(), "weixin");
    }

    #[test]
    fn platform_from_config_reads_token_env() {
        let key = "BOLLOON_WX_TEST_TOKEN_ENV";
        // SAFETY: 测试独占该变量名，且本用例只在本断言内设置/清理
        unsafe { std::env::set_var(key, "env-token") };
        let cfg = Config {
            weixin: WeixinConfig {
                enabled: true,
                token: None,
                token_env: key.to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        let platform = platform_from_config(&cfg).expect("应从环境变量解析 token");
        assert_eq!(platform.name(), "weixin");
        unsafe { std::env::remove_var(key) };
    }
}
