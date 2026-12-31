//! 网关核心：把平台事件翻译成 agent turn，并负责出站投递。
//!
//! 架构要点（对齐 Hermes gateway 的拆分）：
//! - adapter 只做「平台协议 → Inbound」与「回复 → 平台发送」（MessageSender）
//! - 每个 chat 一个 worker，单 chat 内串行（避免同会话并发打架）
//! - 出站走 delivery ledger（pending/attempting/delivered/failed，落盘）
//! - agent 执行走本地 /api/chat（复用权限/预算/模型路由，不复制业务逻辑）
//!
//! 授权/allowlist 由各平台 runner 负责（配置不同），dispatcher 不感知平台白名单。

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
use crate::protocol::{Inbound, MessageSender, chat_key, default_session};
use crate::state::{AppState, Delivery, DeliveryState};
use crate::text::{split_reply, truncate};

#[derive(Clone)]
pub struct Dispatcher {
    inner: Arc<Inner>,
}

struct Inner {
    sender: Arc<dyn MessageSender>,
    engine: Engine,
    config: Config,
    state: Arc<AppState>,
    started: Instant,
    txs: Mutex<HashMap<String, mpsc::UnboundedSender<Inbound>>>,
}

impl Dispatcher {
    pub fn new(
        sender: Arc<dyn MessageSender>,
        engine: Engine,
        config: Config,
        state: Arc<AppState>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                sender,
                engine,
                config,
                state,
                started: Instant::now(),
                txs: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub async fn dispatch(&self, inbound: Inbound) -> Result<()> {
        let key = chat_key(
            &inbound.platform,
            inbound.chat_type,
            &inbound.chat_id,
            &inbound.user_id,
        );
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
        let text = inbound.text.clone();
        if text.trim().is_empty() {
            tracing::debug!(
                platform = %inbound.platform,
                chat_id = %inbound.chat_id,
                "非/空文本消息忽略"
            );
            return Ok(());
        }

        let key = chat_key(
            &inbound.platform,
            inbound.chat_type,
            &inbound.chat_id,
            &inbound.user_id,
        );
        let session = self
            .inner
            .state
            .session_for(&key)
            .await
            .unwrap_or_else(|| default_session(&inbound.platform, &key));

        let cmd = parse_command(&text);
        let mut is_agent_turn = true;

        match cmd {
            Some(Command::Start) => {
                is_agent_turn = false;
                self.send_text(&inbound, WELCOME).await?;
            }
            Some(Command::Help) => {
                is_agent_turn = false;
                self.send_text(&inbound, HELP).await?;
            }
            Some(Command::Id) => {
                is_agent_turn = false;
                let text = id_text(&inbound.chat_id, Some(inbound.user_id.as_str()));
                self.send_text(&inbound, &text).await?;
            }
            Some(Command::New) => {
                is_agent_turn = false;
                let session_id = format!("{}-{}", inbound.platform, uuid::Uuid::new_v4());
                self.inner
                    .state
                    .set_session(&key, session_id.clone())
                    .await?;
                self.send_text(
                    &inbound,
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
                self.send_text(&inbound, text).await?;
            }
            Some(Command::Status) => {
                is_agent_turn = false;
                let text = self.status_text().await?;
                self.send_text(&inbound, &text).await?;
            }
            Some(Command::Other(_)) => {
                // 未识别命令：交给 agent 处理
            }
            None => {}
        }

        if is_agent_turn {
            self.agent_turn(&inbound, &session).await?;
        }
        Ok(())
    }

    async fn agent_turn(&self, inbound: &Inbound, session: &str) -> Result<()> {
        let typing = TypingGuard::start(
            self.inner.sender.clone(),
            &inbound.platform,
            &inbound.chat_id,
            self.inner.config.gateway.typing_interval_secs.max(1),
        )
        .await;

        let result = self.inner.engine.reply(session, &inbound.text, None).await;
        typing.stop().await;

        match result {
            Ok(reply) if !reply.trim().is_empty() => self.send_reply(inbound, &reply).await,
            Ok(_) => self.send_text(inbound, "（模型没有返回内容）").await,
            Err(e) => {
                let msg = format!("处理失败：{}", truncate(&e.to_string(), 400));
                self.send_text(inbound, &msg).await
            }
        }
    }

    /// 发送回复：按上限分条，账本以整条回复为一条。
    async fn send_reply(&self, inbound: &Inbound, text: &str) -> Result<()> {
        let chunks = split_reply(text, self.inner.config.gateway.max_reply_chars);
        if chunks.is_empty() {
            return Ok(());
        }

        let delivery = Delivery::new(&inbound.platform, &inbound.chat_id, text.to_string());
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

        let mut last_id: Option<String> = None;
        let mut failure: Option<String> = None;
        for (idx, chunk) in chunks.iter().enumerate() {
            match self
                .inner
                .sender
                .send(
                    &inbound.platform,
                    &inbound.chat_id,
                    chunk,
                    if idx == 0 {
                        inbound.reply_to.as_deref()
                    } else {
                        None
                    },
                )
                .await
            {
                Ok(sent) => last_id = Some(sent.id),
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
                        d.platform_message_id = last_id;
                        d.last_error = None;
                    })
                    .await
                {
                    tracing::error!(error = %e, "标记投递已发送失败");
                }
            }
            Some(err) => {
                tracing::error!(
                    platform = %inbound.platform,
                    chat_id = %inbound.chat_id,
                    error = %err,
                    "发送回复失败"
                );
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

    async fn send_text(&self, inbound: &Inbound, text: &str) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        self.inner
            .sender
            .send(
                &inbound.platform,
                &inbound.chat_id,
                text,
                inbound.reply_to.as_deref(),
            )
            .await
            .map_err(|e| anyhow!("发送失败: {e}"))?;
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
        let cursors: Vec<String> = state
            .cursors
            .iter()
            .map(|(p, c)| format!("{p}={c}"))
            .collect();
        let cursor_text = if cursors.is_empty() {
            "-".to_string()
        } else {
            cursors.join(", ")
        };
        let seen_total: usize = state.seen.values().map(|v| v.len()).sum();
        Ok(format!(
            "bolloon gateway 状态\n\
             - 运行: {h}h{m}m\n\
             - bolloon API: {health}\n\
             - 投递: 已发 {} / 失败 {} / 待发 {} / 发送中 {}\n\
             - cursor: {}\n\
             - 已处理: {seen_total} / 会话: {}",
            stats.delivered,
            stats.failed,
            stats.pending,
            stats.attempting,
            cursor_text,
            state.sessions.len()
        ))
    }
}

/// 持续发送 typing（各平台适配器实现；不支持的返回 Ok）
struct TypingGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TypingGuard {
    async fn start(
        sender: Arc<dyn MessageSender>,
        platform: &str,
        chat_id: &str,
        interval_secs: u64,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let handle = tokio::spawn({
            let sender = sender.clone();
            let platform = platform.to_string();
            let chat_id = chat_id.to_string();
            let stop = stop.clone();
            async move {
                let mut ticker = interval(Duration::from_secs(interval_secs.max(1)));
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                let _ = sender.typing(&platform, &chat_id).await;
                loop {
                    ticker.tick().await;
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if sender.typing(&platform, &chat_id).await.is_err() {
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

/// 一个可运行平台（Telegram/QQ/WeChat…）：自带出站 sender，负责 inbound 循环。
/// 下游只看到 protocol::Inbound；多平台共享同一个 Dispatcher/ledger。
#[async_trait::async_trait]
pub trait Platform: Send + Sync {
    fn name(&self) -> &'static str;
    fn sender(&self) -> Arc<dyn MessageSender>;
    async fn run(&self, dispatcher: Arc<Dispatcher>, state: Arc<AppState>) -> Result<()>;
}
