//! 状态持久化：各平台 cursor（offset / sync buffer / seq）、已去重 id、会话映射、出站投递账本。
//!
//! v2（当前）：cursors/seen 按 platform 命名空间，chat_id 统一字符串；v1 文件（offset/seen_update_ids/
//! chat_id 数字）启动时自动迁移并重写为 v2。
//!
//! 账本语义：pending → attempting → delivered|failed；崩溃时 attempting 回 pending 并告警
//! （at-least-once，可能重复；靠 platform_message_id 人工核对）。

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const STATE_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryState {
    Pending,
    Attempting,
    Delivered,
    Failed,
}

impl DeliveryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Attempting => "attempting",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }
}

fn chat_id_from_json<'de, D>(de: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(de)?;
    match value {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "chat_id 应为字符串/数字，实际: {other}"
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    #[serde(default, deserialize_with = "chat_id_from_json")]
    pub chat_id: String,
    #[serde(default)]
    pub platform: String,
    /// 一条用户消息对应的完整回复（分段发送前存全文，便于重发/排查）
    pub text: String,
    pub state: DeliveryState,
    pub attempts: u32,
    #[serde(default)]
    pub platform_message_id: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    pub updated_at: i64,
}

impl Delivery {
    pub fn new(platform: &str, chat_id: &str, text: String) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            chat_id: chat_id.to_string(),
            platform: platform.to_string(),
            text,
            state: DeliveryState::Pending,
            attempts: 0,
            platform_message_id: None,
            last_error: None,
            updated_at: now_secs(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub version: u32,
    /// platform → cursor（Telegram offset 为字符串；WeChat sync buffer；QQ 可留空）
    #[serde(default)]
    pub cursors: HashMap<String, String>,
    /// platform → 已处理 id（去重，最近 2000 条/平台）
    #[serde(default)]
    pub seen: HashMap<String, Vec<String>>,
    /// 会话映射: 键 "<platform>:dm:<user>" / "<platform>:chat:<chat_id>" → session_id
    #[serde(default)]
    pub sessions: HashMap<String, String>,
    #[serde(default)]
    pub deliveries: Vec<Delivery>,
    // ── v1 兼容（读取后迁移，之后不再写入） ──
    #[serde(default)]
    offset: Option<i64>,
    #[serde(default)]
    seen_update_ids: Option<Vec<i64>>,
}

impl State {
    pub fn new() -> Self {
        Self {
            version: STATE_VERSION,
            ..Default::default()
        }
    }

    /// 迁移 v1 数据（幂等）
    pub fn migrate_v1(&mut self) {
        if self.version >= STATE_VERSION {
            return;
        }
        if let Some(off) = self.offset {
            let cursor = off.to_string();
            self.cursors.entry("telegram".to_string()).or_insert(cursor);
        }
        if let Some(ids) = self.seen_update_ids.take() {
            let seen = self.seen.entry("telegram".to_string()).or_default();
            for id in ids {
                let key = format!("telegram:{id}");
                if !seen.contains(&key) {
                    seen.push(key);
                }
            }
        }
        self.version = STATE_VERSION;
    }

    pub fn cursor(&self, platform: &str) -> Option<&str> {
        self.cursors.get(platform).map(|s| s.as_str())
    }

    pub fn is_seen(&self, platform: &str, key: &str) -> bool {
        self.seen
            .get(platform)
            .map(|ids| ids.iter().any(|k| k == key))
            .unwrap_or(false)
    }

    fn mark_seen(&mut self, platform: &str, key: &str) {
        let ids = self.seen.entry(platform.to_string()).or_default();
        if ids.iter().any(|k| k == key) {
            return;
        }
        ids.push(key.to_string());
        ids.sort();
        let excess = ids.len().saturating_sub(2000);
        if excess > 0 {
            ids.drain(0..excess);
        }
    }

    pub fn record_update(&mut self, platform: &str, update_key: String, cursor: Option<String>) {
        self.mark_seen(platform, &update_key);
        if let Some(cursor) = cursor {
            self.cursors.insert(platform.to_string(), cursor);
        }
    }

    pub fn delivery_mut(&mut self, id: &str) -> Option<&mut Delivery> {
        self.deliveries.iter_mut().find(|d| d.id == id)
    }

    pub fn push_delivery(&mut self, d: Delivery) {
        self.deliveries.push(d);
        if self.deliveries.len() > 500 {
            let excess = self.deliveries.len() - 500;
            self.deliveries.drain(0..excess);
        }
    }

    pub fn stats(&self) -> DeliveryStats {
        let mut s = DeliveryStats::default();
        for d in &self.deliveries {
            match d.state {
                DeliveryState::Pending => s.pending += 1,
                DeliveryState::Attempting => s.attempting += 1,
                DeliveryState::Delivered => s.delivered += 1,
                DeliveryState::Failed => s.failed += 1,
            }
        }
        s
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DeliveryStats {
    pub pending: u32,
    pub attempting: u32,
    pub delivered: u32,
    pub failed: u32,
}

pub fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct AppState {
    path: PathBuf,
    inner: tokio::sync::Mutex<State>,
}

impl AppState {
    pub fn load(path: PathBuf) -> Self {
        let mut state = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<State>(&text) {
                Ok(mut s) => {
                    s.migrate_v1();
                    s
                }
                Err(e) => {
                    tracing::warn!("状态文件解析失败，将从空状态开始: {} ({e})", path.display());
                    State::new()
                }
            },
            Err(_) => State::new(),
        };
        for d in state.deliveries.iter_mut() {
            if d.state == DeliveryState::Attempting {
                tracing::warn!(
                    delivery = %d.id,
                    "上次退出时发送状态不明，标记为 pending 待重发"
                );
                d.state = DeliveryState::Pending;
            }
        }
        Self {
            path,
            inner: tokio::sync::Mutex::new(state),
        }
    }

    pub async fn snapshot(&self) -> State {
        self.inner.lock().await.clone()
    }

    pub async fn session_for(&self, key: &str) -> Option<String> {
        self.inner.lock().await.sessions.get(key).cloned()
    }

    pub async fn set_session(&self, key: &str, session_id: String) -> Result<()> {
        {
            let mut s = self.inner.lock().await;
            s.sessions.insert(key.to_string(), session_id);
        }
        self.save().await
    }

    pub async fn record_update(
        &self,
        platform: &str,
        update_key: String,
        cursor: Option<String>,
    ) -> Result<()> {
        {
            let mut s = self.inner.lock().await;
            s.record_update(platform, update_key, cursor);
        }
        self.save().await
    }

    /// 写入一条 pending 投递并落盘
    pub async fn begin_delivery(&self, d: Delivery) -> Result<()> {
        {
            let mut s = self.inner.lock().await;
            s.push_delivery(d);
        }
        self.save().await
    }

    /// 更新投递状态并落盘
    pub async fn update_delivery(&self, id: &str, f: impl FnOnce(&mut Delivery)) -> Result<()> {
        {
            let mut s = self.inner.lock().await;
            match s.delivery_mut(id) {
                Some(d) => f(d),
                None => return Err(anyhow!("投递记录不存在: {id}")),
            }
        }
        self.save().await
    }

    pub async fn save(&self) -> Result<()> {
        let state = self.inner.lock().await.clone();
        let tmp = self.path.with_extension("json.tmp");
        if let Some(dir) = tmp.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("创建状态目录: {}", dir.display()))?;
        }
        let body = serde_json::to_string_pretty(&state).context("序列化状态")?;
        std::fs::write(&tmp, body).with_context(|| format!("写入状态文件: {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("替换状态文件: {}", self.path.display()))?;
        Ok(())
    }
}
