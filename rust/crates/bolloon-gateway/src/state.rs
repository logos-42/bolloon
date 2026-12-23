//! 状态持久化：long polling offset、已处理 update、会话映射、出站投递账本。
//!
//! 账本语义（对齐 Hermes gateway 的 delivery_ledger）：pending → attempting → delivered|failed。
//! 进程崩溃时 attempting 无法确认是否发出，重启时当 pending 重新发送（at-least-once，
//! 可能重复；用 `telegram_message_id` 可人工核对）。这比"崩了没人发"更对用户友好。

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const STATE_VERSION: u32 = 1;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub chat_id: i64,
    /// 一条用户消息对应的完整回复（分段发送前存全文，便于重发/排查）
    pub text: String,
    pub state: DeliveryState,
    pub attempts: u32,
    pub telegram_message_id: Option<i64>,
    pub last_error: Option<String>,
    pub updated_at: i64,
}

impl Delivery {
    pub fn new(chat_id: i64, text: String) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            chat_id,
            text,
            state: DeliveryState::Pending,
            attempts: 0,
            telegram_message_id: None,
            last_error: None,
            updated_at: now_secs(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub version: u32,
    /// 已确认给 Telegram 的下一个 update_id
    #[serde(default)]
    pub offset: i64,
    /// 近期已处理 update_id，防重投（只留最近 2000 条）
    #[serde(default)]
    pub seen_update_ids: Vec<i64>,
    /// 会话映射: 键 "dm:<user_id>" | "chat:<chat_id>" → session_id
    #[serde(default)]
    pub sessions: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub deliveries: Vec<Delivery>,
}

impl State {
    pub fn new() -> Self {
        Self {
            version: STATE_VERSION,
            ..Default::default()
        }
    }

    pub fn is_seen(&self, update_id: i64) -> bool {
        self.seen_update_ids.binary_search(&update_id).is_ok()
    }

    pub fn mark_seen(&mut self, update_id: i64) {
        if self.is_seen(update_id) {
            return;
        }
        self.seen_update_ids.push(update_id);
        self.seen_update_ids.sort_unstable();
        let excess = self.seen_update_ids.len().saturating_sub(2000);
        if excess > 0 {
            self.seen_update_ids.drain(0..excess);
        }
    }

    pub fn record_offset(&mut self, update_id: i64) {
        self.offset = self.offset.max(update_id + 1);
    }

    pub fn delivery_mut(&mut self, id: &str) -> Option<&mut Delivery> {
        self.deliveries.iter_mut().find(|d| d.id == id)
    }

    pub fn push_delivery(&mut self, d: Delivery) {
        self.deliveries.push(d);
        // 账本只保留最近 500 条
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
    // 无 chrono 依赖：用系统时间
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
        let state = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<State>(&text) {
                Ok(mut s) => {
                    if s.version == 0 {
                        s.version = STATE_VERSION;
                    }
                    // 崩溃残留：attempting 无法确认，回 pending 并告警
                    for d in s.deliveries.iter_mut() {
                        if d.state == DeliveryState::Attempting {
                            tracing::warn!(
                                delivery = %d.id,
                                "上次退出时发送状态不明，标记为 pending 待重发"
                            );
                            d.state = DeliveryState::Pending;
                        }
                    }
                    s
                }
                Err(e) => {
                    tracing::warn!("状态文件解析失败，将从空状态开始: {} ({e})", path.display());
                    State::new()
                }
            },
            Err(_) => State::new(),
        };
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
                None => {
                    return Err(anyhow::anyhow!("投递记录不存在: {id}"));
                }
            }
        }
        self.save().await
    }

    pub async fn advance(&self, update_id: i64) -> Result<()> {
        {
            let mut s = self.inner.lock().await;
            s.record_offset(update_id);
            s.mark_seen(update_id);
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
