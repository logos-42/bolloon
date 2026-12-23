//! 网关核心：把 Telegram 更新翻译成 agent turn，并负责出站投递。
//!
//! 架构要点（对齐 Hermes gateway 的拆分）：
//! - adapter 只做「平台协议 → 内部事件」与「内部回复 → 平台发送」
//! - 每个 chat 一个 worker，单 chat 内串行（避免同会话并发打架）
//! - 出站走 delivery ledger（pending/attempting/delivered/failed，落盘）
//! - agent 执行走本地 /api/chat（复用权限/预算/模型路由，不复制业务逻辑）

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use tokio::sync::{Mutex, MutexGuard, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval};

use crate::chat::{Command, HELP, WELCOME, id_text, parse_command};
use crate::config::Config;
use crate::engine::Engine;
use crate::state::{AppState, Delivery, DeliveryState};
use crate::telegram::{Chat, Message, TelegramApi, User};
use crate::text::{split_reply, truncate};

#[derive(Debug, Clone)]
pub struct Inbound {
    pub update_id: i64,
    pub message: Message,
}

#[derive(Clone)]
pub struct Dispatcher {
    inner: Arc<Inner>,
}

struct Inner {
    telegram: TelegramApi,
    engine: Engine,
    config: Config,
    state: Arc<AppState>,
    started: Instant,
    txs: Mutex<HashMap<String, mpsc::UnboundedSender<Inbound>>>,
}

impl Dispatcher {
    pub fn new(
        telegram: TelegramApi,
        engine: Engine,
        config: Config,
        state: Arc<AppState>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                telegram,
                engine,
                config,
                state,
                started: Instant::now(),
                txs: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub async fn dispatch(&self, inbound: Inbound) -> Result<()> {
        let key = chat_key(&inbound.message.chat, inbound.message.from.as_ref());
        // 队列卡住就重建 worker（上限 1 次重建，避免死循环）
        for _ in 0..2 {
            let mut txs = self.inner.txs.lock().await;
            let tx = match txs.get(&key).cloned() {
                Some(tx) => tx,
                None => self.spawn_worker_locked(&mut txs, &key),
            };
            if tx.send(inbound.clone()).is_ok() {
                return Ok(());
            }
            txs.remove(&key);
        }
        Err(anyhow!("worker 队列不可用 (chat={key})"))
    }

    fn spawn_worker_locked(
        &self,
        txs: &mut MutexGuard<'_, HashMap<String, mpsc::UnboundedSender<Inbound>>>,
        key: &str,
    ) -> mpsc::UnboundedSender<Inbound> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let worker = self.clone();
        let key_owned = key.to_string();
        txs.insert(key.to_string(), tx.clone());
        tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                if let Err(e) = worker.handle(item).await {
                    tracing::error!(error = %e, chat = %key_owned, "处理消息失败");
                }
            }
        });
        tx
    }

    async fn handle(&self, inbound: Inbound) -> Result<()> {
        let msg = &inbound.message;
        let chat = &msg.chat;
        let user = msg.from.as_ref();

        if !self.authorized(chat, user) {
            tracing::warn!(chat_id = chat.id, "拒绝未授权用户");
            self.send_text(
                chat.id,
                msg.message_id,
                "抱歉，你的账号未被这个机器人允许使用。",
            )
            .await?;
            return Ok(());
        }

        let text = msg.text.clone().unwrap_or_default();
        if text.trim().is_empty() {
            // 暂不支持图片/文件/贴纸：静默忽略（避免刷屏）
            tracing::debug!(
                chat_id = chat.id,
                message_id = msg.message_id,
                "非文本消息忽略"
            );
            return Ok(());
        }

        let key = chat_key(chat, user);
        let session = self
            .inner
            .state
            .session_for(&key)
            .await
            .unwrap_or_else(|| format!("tg-{key}"));

        let cmd = parse_command(&text);
        let mut is_agent_turn = true;

        match cmd {
            Some(Command::Start) => {
                is_agent_turn = false;
                self.send_text(chat.id, msg.message_id, WELCOME).await?;
            }
            Some(Command::Help) => {
                is_agent_turn = false;
                self.send_text(chat.id, msg.message_id, HELP).await?;
            }
            Some(Command::Id) => {
                is_agent_turn = false;
                let text = id_text(chat.id, user.map(|u| u.id));
                self.send_text(chat.id, msg.message_id, &text).await?;
            }
            Some(Command::New) => {
                is_agent_turn = false;
                let session_id = format!("tg-{}", uuid::Uuid::new_v4());
                self.inner
                    .state
                    .set_session(&key, session_id.clone())
                    .await?;
                self.send_text(
                    chat.id,
                    msg.message_id,
                    &format!("已新建会话（{session_id}），旧上下文不再沿用。"),
                )
                .await?;
            }
            Some(Command::Stop) => {
                is_agent_turn = false;
                let was = self.inner.engine.stop(&session).await?;
                let text = if was {
                    "已停止当前回答。"
                } else {
                    "当前没有正在运行的回答。"
                };
                self.send_text(chat.id, msg.message_id, text).await?;
            }
            Some(Command::Status) => {
                is_agent_turn = false;
                let text = self.status_text().await?;
                self.send_text(chat.id, msg.message_id, &text).await?;
            }
            Some(Command::Other(_)) => {
                // 未识别命令：交给 agent 处理
            }
            None => {}
        }

        if is_agent_turn {
            self.agent_turn(&session, &text, chat.id, msg.message_id)
                .await?;
        }
        Ok(())
    }

    fn authorized(&self, chat: &Chat, user: Option<&User>) -> bool {
        let chats = &self.inner.config.telegram.allowed_chat_ids;
        let users = &self.inner.config.telegram.allowed_user_ids;
        if chats.is_empty() && users.is_empty() {
            return true;
        }
        let chat_ok = chats.is_empty() || chats.contains(&chat.id);
        let user_ok = users.is_empty() || user.map(|u| users.contains(&u.id)).unwrap_or(false);
        chat_ok && user_ok
    }

    async fn agent_turn(
        &self,
        session: &str,
        text: &str,
        chat_id: i64,
        reply_to: i64,
    ) -> Result<()> {
        let typing = TypingGuard::start(
            self.inner.telegram.clone(),
            chat_id,
            self.inner.config.gateway.typing_interval_secs.max(1),
        )
        .await;

        let result = self.inner.engine.reply(session, text, None).await;
        typing.stop().await;

        match result {
            Ok(reply) if !reply.trim().is_empty() => {
                self.send_reply(chat_id, reply_to, &reply).await
            }
            Ok(_) => {
                self.send_text(chat_id, reply_to, "（模型没有返回内容）")
                    .await
            }
            Err(e) => {
                let msg = format!("处理失败：{}", truncate(&e.to_string(), 400));
                self.send_text(chat_id, reply_to, &msg).await
            }
        }
    }

    /// 发送回复：按上限分条，每条走一遍 ledger（账本以整条回复为一条）。
    async fn send_reply(&self, chat_id: i64, reply_to: i64, text: &str) -> Result<()> {
        let chunks = split_reply(text, self.inner.config.gateway.max_reply_chars);
        if chunks.is_empty() {
            return Ok(());
        }

        let delivery = Delivery::new(chat_id, text.to_string());
        let delivery_id = delivery.id.clone();

        if let Err(e) = self.inner.state.begin_delivery(delivery.clone()).await {
            tracing::error!(error = %e, "写入投递账本失败，继续发送");
        }

        if let Err(e) = self
            .inner
            .state
            .update_delivery(&delivery_id, |d| {
                d.state = DeliveryState::Attempting;
                d.attempts += 1;
            })
            .await
        {
            tracing::error!(error = %e, "更新投递状态失败");
        }

        let mut last_id: Option<i64> = None;
        let mut failure: Option<String> = None;
        for (idx, chunk) in chunks.iter().enumerate() {
            match self
                .inner
                .telegram
                .send_message(chat_id, chunk, if idx == 0 { Some(reply_to) } else { None })
                .await
            {
                Ok(sent) => last_id = Some(sent.message_id),
                Err(e) => {
                    failure = Some(e.to_string());
                    break;
                }
            }
        }

        match failure {
            None => {
                if let Err(e) = self
                    .inner
                    .state
                    .update_delivery(&delivery_id, |d| {
                        d.state = DeliveryState::Delivered;
                        d.telegram_message_id = last_id;
                        d.last_error = None;
                    })
                    .await
                {
                    tracing::error!(error = %e, "标记投递已发送失败");
                }
            }
            Some(err) => {
                tracing::error!(chat_id, error = %err, "发送回复失败");
                let _ = self
                    .inner
                    .state
                    .update_delivery(&delivery_id, |d| {
                        d.state = DeliveryState::Failed;
                        d.last_error = Some(truncate(&err, 500));
                    })
                    .await;
            }
        }
        Ok(())
    }

    async fn send_text(&self, chat_id: i64, reply_to: i64, text: &str) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let sent = self
            .inner
            .telegram
            .send_message(chat_id, text, Some(reply_to))
            .await
            .map_err(|e| anyhow!("Telegram 发送失败: {e}"))?;
        let _ = sent;
        Ok(())
    }

    async fn status_text(&self) -> Result<String> {
        let state = self.inner.state.snapshot().await;
        let stats = state.stats();
        let health = match self.inner.engine.health().await {
            Ok(v) => format!("ok ({})", truncate(&v.to_string(), 120)),
            Err(e) => format!("不可用: {}", truncate(&e.to_string(), 120)),
        };
        let elapsed = self.inner.started.elapsed();
        let (h, m) = (elapsed.as_secs() / 3600, (elapsed.as_secs() % 3600) / 60);
        Ok(format!(
            "bolloon gateway 状态\n\
             - 运行: {h}h{m}m\n\
             - bolloon API: {health}\n\
             - 投递: 已发 {} / 失败 {} / 待发 {} / 发送中 {}\n\
             - offset: {}\n\
             - 已处理 update: {}",
            stats.delivered,
            stats.failed,
            stats.pending,
            stats.attempting,
            state.offset,
            state.seen_update_ids.len()
        ))
    }
}

fn chat_key(chat: &Chat, user: Option<&User>) -> String {
    match user {
        Some(u) if chat.kind == "private" => format!("dm:{}", u.id),
        _ => format!("chat:{}", chat.id),
    }
}

/// 持续发送 typing （Telegram 的 typing 约 5 秒过期）
struct TypingGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TypingGuard {
    async fn start(telegram: TelegramApi, chat_id: i64, interval_secs: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let handle = tokio::spawn({
            let stop = stop.clone();
            async move {
                let mut ticker = interval(Duration::from_secs(interval_secs.max(1)));
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                let _ = telegram.send_chat_action(chat_id, "typing").await;
                loop {
                    ticker.tick().await;
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if telegram.send_chat_action(chat_id, "typing").await.is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    async fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}
