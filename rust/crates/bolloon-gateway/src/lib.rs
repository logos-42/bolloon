//! bolloon bot gateway：把外部 bot 消息接到本地 bolloon agent。
//!
//! 运行方式：
//! - `bolloon-gateway run`：常驻（Telegram 长轮训 + 启用的 QQ/WeChat）
//! - `bolloon-gateway once`：处理 Telegram 一批后退出（测试/手动触发）
//! - `bolloon-gateway status`：打印配置/平台/账本/本地 API 健康
//!
//! 架构：每个平台实现 `Platform`（adapter + sender），下游 dispatcher 只认 protocol::Inbound；
//! 多平台共享同一个 Dispatcher/ledger，出站按 platform 路由。

pub mod chat;
pub mod config;
pub mod diap;
pub mod dispatcher;
pub mod engine;
pub mod protocol;
pub mod qq;
pub mod state;
pub mod telegram;
pub mod text;
pub mod weixin;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use config::Config;
use dispatcher::{Dispatcher, Platform};
use protocol::{ChatType, Inbound, MessageSender, SentMessage};
use state::AppState;
use telegram::{TelegramApi, Update};

struct TelegramSender {
    api: TelegramApi,
}

#[async_trait::async_trait]
impl MessageSender for TelegramSender {
    async fn send(
        &self,
        platform: &str,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<SentMessage> {
        if platform != "telegram" {
            return Err(anyhow!("TelegramSender 无法发送 {platform} 消息"));
        }
        let chat_id: i64 = chat_id
            .parse()
            .map_err(|_| anyhow!("invalid telegram chat_id: {chat_id}"))?;
        let reply_to: Option<i64> = match reply_to {
            Some(r) => Some(
                r.parse::<i64>()
                    .map_err(|_| anyhow!("invalid telegram reply_to: {r}"))?,
            ),
            None => None,
        };
        let sent = self.api.send_message(chat_id, text, reply_to).await?;
        Ok(SentMessage {
            id: sent.message_id.to_string(),
        })
    }

    async fn typing(&self, _platform: &str, chat_id: &str) -> Result<()> {
        let chat_id: i64 = chat_id
            .parse()
            .map_err(|_| anyhow!("invalid telegram chat_id: {chat_id}"))?;
        self.api.send_chat_action(chat_id, "typing").await?;
        Ok(())
    }
}

fn telegram_to_inbound(update: &Update) -> Option<Inbound> {
    let msg = update.message.as_ref()?;
    let text = msg.text.clone().unwrap_or_default();
    if text.trim().is_empty() {
        return None;
    }
    let chat_id = msg.chat.id.to_string();
    let chat_type = if msg.chat.kind == "private" {
        ChatType::Private
    } else {
        ChatType::Group
    };
    let (user_id, user_name) = match msg.from.as_ref() {
        Some(f) => (
            f.id.to_string(),
            f.username.clone().or_else(|| f.first_name.clone()),
        ),
        None => (String::new(), None),
    };
    Some(Inbound {
        platform: "telegram".to_string(),
        account: "default".to_string(),
        chat_id,
        chat_type,
        user_id,
        user_name,
        message_id: msg.message_id.to_string(),
        text,
        reply_to: None,
        update_key: format!("telegram:{}", update.update_id),
    })
}

fn telegram_allowed(cfg: &config::TelegramConfig, inbound: &Inbound) -> bool {
    let chats = &cfg.allowed_chat_ids;
    let users = &cfg.allowed_user_ids;
    if chats.is_empty() && users.is_empty() {
        return true;
    }
    let chat_ok = chats.is_empty() || chats.iter().any(|id| id.to_string() == inbound.chat_id);
    let user_ok = users.is_empty()
        || inbound
            .user_id
            .parse::<i64>()
            .map(|id| users.contains(&id))
            .unwrap_or(false);
    chat_ok && user_ok
}

async fn process_updates(
    sender: &dyn MessageSender,
    dispatcher: &Dispatcher,
    state: &AppState,
    cfg: &config::TelegramConfig,
    updates: Vec<Update>,
) -> Result<usize> {
    let mut handled = 0usize;
    for update in updates {
        let Some(inbound) = telegram_to_inbound(&update) else {
            // 非文本/无消息：确认 cursor，避免重复
            state
                .record_update(
                    "telegram",
                    format!("telegram:{}", update.update_id),
                    Some((update.update_id + 1).to_string()),
                )
                .await?;
            continue;
        };
        if !telegram_allowed(cfg, &inbound) {
            tracing::warn!(chat_id = %inbound.chat_id, "拒绝未授权用户");
            let _ = sender
                .send(
                    "telegram",
                    &inbound.chat_id,
                    "抱歉，你的账号未被这个机器人允许使用。",
                    None,
                )
                .await;
            state
                .record_update(
                    "telegram",
                    format!("telegram:{}", update.update_id),
                    Some((update.update_id + 1).to_string()),
                )
                .await?;
            continue;
        }
        match dispatcher.dispatch(inbound).await {
            Ok(()) => {
                state
                    .record_update(
                        "telegram",
                        format!("telegram:{}", update.update_id),
                        Some((update.update_id + 1).to_string()),
                    )
                    .await?;
                handled += 1;
            }
            Err(e) => {
                // 失败不推进 cursor；已处理过的部分已推进，下次从这里重试
                tracing::error!(error = %e, update_id = update.update_id, "dispatch 失败，暂不推进 cursor");
                break;
            }
        }
    }
    Ok(handled)
}

struct TelegramPlatform {
    api: TelegramApi,
    cfg: config::TelegramConfig,
    sender: Arc<dyn MessageSender>,
}

#[async_trait::async_trait]
impl Platform for TelegramPlatform {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn sender(&self) -> Arc<dyn MessageSender> {
        self.sender.clone()
    }

    async fn run(&self, dispatcher: Arc<Dispatcher>, state: Arc<AppState>) -> Result<()> {
        let poll = self.cfg.poll_timeout_secs.max(1);
        loop {
            let cursor = state
                .snapshot()
                .await
                .cursor("telegram")
                .map(str::to_string)
                .unwrap_or_else(|| "0".to_string());
            let offset: i64 = cursor.parse().unwrap_or(0);

            let updates = tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                res = self.api.get_updates(offset, poll) => match res {
                    Ok(u) => u,
                    Err(e) => {
                        tracing::error!(error = %e, "getUpdates 失败");
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        continue;
                    }
                },
            };

            process_updates(
                self.sender.as_ref(),
                &dispatcher,
                state.as_ref(),
                &self.cfg,
                updates,
            )
            .await?;
        }
        Ok(())
    }
}

/// 按 platform 路由出站（多平台共用 dispatcher）。
#[derive(Clone)]
struct PlatformHub {
    senders: HashMap<&'static str, Arc<dyn MessageSender>>,
}

#[async_trait::async_trait]
impl MessageSender for PlatformHub {
    async fn send(
        &self,
        platform: &str,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<SentMessage> {
        let sender = self
            .senders
            .get(platform)
            .ok_or_else(|| anyhow!("no sender for platform {platform}"))?;
        sender.send(platform, chat_id, text, reply_to).await
    }

    async fn typing(&self, platform: &str, chat_id: &str) -> Result<()> {
        match self.senders.get(platform) {
            Some(sender) => sender.typing(platform, chat_id).await,
            None => Ok(()),
        }
    }
}

async fn build_platforms(config: &Config) -> Result<Vec<Arc<dyn Platform>>> {
    let mut out: Vec<Arc<dyn Platform>> = Vec::new();

    if config.telegram.enabled {
        let token = config.resolve_token()?;
        let api = TelegramApi::new(&config.telegram, token)?;
        let telegram_sender: Arc<dyn MessageSender> = Arc::new(TelegramSender { api: api.clone() });
        out.push(Arc::new(TelegramPlatform {
            api,
            cfg: config.telegram.clone(),
            sender: telegram_sender,
        }));
    }

    if let Some(p) = qq::platform_from_config(config) {
        out.push(p);
    }
    if let Some(p) = weixin::platform_from_config(config) {
        out.push(p);
    }
    #[cfg(feature = "diap-backend")]
    {
        if let Some(p) = diap::platform_from_config(&config.diap).await? {
            out.push(p);
        }
    }
    #[cfg(not(feature = "diap-backend"))]
    if config.diap.enabled {
        tracing::warn!("DIAP 已启用，但当前二进制未编译 diap-backend 特征，已跳过");
    }
    Ok(out)
}

/// 处理一轮循环；`once=true` 时只处理 Telegram 一批后退出（QQ/WeChat 需常驻轮训）。
pub async fn run_loop(config_path: Option<&Path>, once: bool) -> Result<()> {
    let config = config::load(config_path)?;
    let state_path = config::expand_home(&config.gateway.state_file);
    let state = Arc::new(AppState::load(state_path.clone()));
    state.save().await?; // 落盘 v2 迁移结果

    if once {
        #[cfg(feature = "diap-backend")]
        if config.diap.enabled {
            let platform = diap::platform_from_config(&config.diap)
                .await?
                .ok_or_else(|| anyhow!("DIAP 已启用但无法创建平台"))?;
            let sender = platform.sender();
            let hub = Arc::new(PlatformHub {
                senders: HashMap::from([("diap", sender)]),
            });
            let engine = engine::Engine::new(&config.local)?;
            let dispatcher = Arc::new(Dispatcher::new(hub, engine, config.clone(), state.clone()));
            let handle = tokio::spawn({
                let platform = platform;
                async move {
                    let _ = platform.run(dispatcher, state).await;
                }
            });
            let window = std::time::Duration::from_secs(config.diap.once_timeout_secs.max(1));
            let abort = handle.abort_handle();
            let _ = tokio::time::timeout(window, handle).await;
            abort.abort();
            tracing::info!("once: DIAP 窗口处理完毕");
            return Ok(());
        }

        let token = config.resolve_token()?;
        let api = TelegramApi::new(&config.telegram, token)?;
        let sender: Arc<dyn MessageSender> = Arc::new(TelegramSender { api: api.clone() });
        let engine = engine::Engine::new(&config.local)?;
        let dispatcher = Dispatcher::new(sender.clone(), engine, config.clone(), state.clone());
        let cursor = state
            .snapshot()
            .await
            .cursor("telegram")
            .map(str::to_string)
            .unwrap_or_else(|| "0".to_string());
        let offset: i64 = cursor.parse().unwrap_or(0);
        let updates = api.get_updates(offset, 0).await?;
        let handled = process_updates(
            sender.as_ref(),
            &dispatcher,
            &state,
            &config.telegram,
            updates,
        )
        .await?;
        tracing::info!(handled, "once: 本轮 Telegram 处理完毕");
        return Ok(());
    }

    let platforms = build_platforms(&config).await?;
    let hub_senders: HashMap<&'static str, Arc<dyn MessageSender>> =
        platforms.iter().map(|p| (p.name(), p.sender())).collect();
    let hub = Arc::new(PlatformHub {
        senders: hub_senders,
    });
    let engine = engine::Engine::new(&config.local)?;
    let dispatcher = Arc::new(Dispatcher::new(hub, engine, config.clone(), state.clone()));

    tracing::info!(
        local_api = %config.local.api_url,
        state = %state_path.display(),
        platforms = platforms.len(),
        names = ?platforms.iter().map(|p| p.name()).collect::<Vec<_>>(),
        "bolloon gateway 启动"
    );

    let mut handles = Vec::new();
    for p in &platforms {
        let p = p.clone();
        let d = dispatcher.clone();
        let s = state.clone();
        handles.push(tokio::spawn(async move {
            tracing::info!(platform = p.name(), "platform 启动");
            if let Err(e) = p.run(d, s).await {
                tracing::error!(platform = p.name(), error = %e, "platform 退出");
            }
        }));
    }

    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("收到 SIGINT，退出");
    for h in handles {
        h.abort();
    }
    Ok(())
}

/// status：打印配置/平台/账本摘要/本地 API 健康（不打印 token）
pub async fn status(config_path: Option<&Path>) -> Result<()> {
    let config = config::load(config_path)?;
    let state_path = config::expand_home(&config.gateway.state_file);
    println!("bolloon gateway 状态");
    println!(
        "  配置: {}",
        config_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "默认 ~/.bolloon/gateway.toml".to_string())
    );
    println!("  telegram api: {}", config.telegram.api_base_url);
    println!(
        "  qq: enabled={} api={} token_env={}",
        config.qq.enabled, config.qq.api_base_url, config.qq.token_env
    );
    println!(
        "  weixin: enabled={} base={} token_env={}",
        config.weixin.enabled, config.weixin.base_url, config.weixin.token_env
    );
    println!("  telegram enabled: {}", config.telegram.enabled);
    println!(
        "  diap: enabled={} allow_all={} nodes={:?} chats={:?} once={}s",
        config.diap.enabled,
        config.diap.allow_all,
        config.diap.allowed_node_ids,
        config.diap.allowed_chat_ids,
        config.diap.once_timeout_secs
    );
    #[cfg(not(feature = "diap-backend"))]
    if config.diap.enabled {
        println!("  提示: 当前二进制未编译 diap-backend，DIAP 未启用");
    }
    println!("  local api:    {}", config.local.api_url);
    println!(
        "  allowlist tg: chat={:?} user={:?}",
        config.telegram.allowed_chat_ids, config.telegram.allowed_user_ids
    );
    println!("  state file:   {}", state_path.display());

    let state = AppState::load(state_path.clone());
    let snap = state.snapshot().await;
    let stats = snap.stats();
    let seen_total: usize = snap.seen.values().map(|v| v.len()).sum();
    println!(
        "  cursors: {:?} / 已去重: {} / 会话: {}",
        snap.cursors,
        seen_total,
        snap.sessions.len()
    );
    println!(
        "  投递: 已发 {} / 失败 {} / 待发 {} / 发送中 {}",
        stats.delivered, stats.failed, stats.pending, stats.attempting
    );

    let engine = engine::Engine::new(&config.local)?;
    match engine.health().await {
        Ok(v) => println!("  bolloon API: ok ({v})"),
        Err(e) => println!("  bolloon API: 不可用 ({e})"),
    }
    Ok(())
}

/// 写一份示例配置（已存在则不覆盖）
pub fn init_config(config_path: Option<&Path>, force: bool) -> Result<()> {
    let path = config_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(config::default_config_path);
    if path.exists() && !force {
        anyhow::bail!("配置已存在: {}（--force 覆盖）", path.display());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("创建目录: {}", dir.display()))?;
    }
    std::fs::write(&path, config::example_config())
        .with_context(|| format!("写入: {}", path.display()))?;
    println!("已写入示例配置: {}", path.display());
    println!("下一步：把 token 放到环境变量或 0600 文件，然后运行 bolloon-gateway run");
    Ok(())
}
