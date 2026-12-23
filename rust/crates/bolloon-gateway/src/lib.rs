//! bolloon bot gateway：把外部 bot 消息接到本地 bolloon agent。
//!
//! 运行方式：
//! - `bolloon-gateway run`：长轮询 Telegram，常驻进程（配 systemd 常驻）
//! - `bolloon-gateway once`：处理一批后退出（测试/手动触发）
//! - `bolloon-gateway status`：打印配置/状态/本地 API 健康

pub mod chat;
pub mod config;
pub mod dispatcher;
pub mod engine;
pub mod state;
pub mod telegram;
pub mod text;

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use dispatcher::{Dispatcher, Inbound};
use state::AppState;
use telegram::TelegramApi;

/// 处理一轮循环；`once=true` 时只取一批（超时 0）并退出。
pub async fn run_loop(config_path: Option<&Path>, once: bool) -> Result<()> {
    let config = config::load(config_path)?;
    let token = config.resolve_token()?;
    let telegram = TelegramApi::new(&config.telegram, token)?;
    let engine = engine::Engine::new(&config.local)?;

    let state_path = config::expand_home(&config.gateway.state_file);
    let state = Arc::new(AppState::load(state_path.clone()));
    let dispatcher = Dispatcher::new(telegram.clone(), engine, config.clone(), state.clone());

    if once {
        return run_batch(&telegram, &dispatcher, &state, 0).await;
    }

    tracing::info!(
        telegram_api = %config.telegram.api_base_url,
        local_api = %config.local.api_url,
        state = %state_path.display(),
        poll_secs = config.telegram.poll_timeout_secs,
        allowlist_empty = config.telegram.allowed_chat_ids.is_empty() && config.telegram.allowed_user_ids.is_empty(),
        "bolloon gateway 启动"
    );
    if config.telegram.allowed_chat_ids.is_empty() && config.telegram.allowed_user_ids.is_empty() {
        tracing::warn!(
            "未配置 allowlist：任何能找到机器人的人都能发消息（自用请配置 allowed_user_ids）"
        );
    }

    let poll = config.telegram.poll_timeout_secs.max(1);
    loop {
        let offset = state.snapshot().await.offset;
        let updates = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("收到 SIGINT，退出");
                break;
            }
            res = telegram.get_updates(offset, poll) => match res {
                Ok(u) => u,
                Err(e) => {
                    tracing::error!(error = %e, "getUpdates 失败");
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    continue;
                }
            },
        };

        for update in updates {
            let mut enqueued = true;
            if let Some(msg) = &update.message {
                let has_text = msg.text.as_deref().is_some_and(|t| !t.trim().is_empty());
                if has_text {
                    if let Err(e) = dispatcher
                        .dispatch(Inbound {
                            update_id: update.update_id,
                            message: msg.clone(),
                        })
                        .await
                    {
                        tracing::error!(error = %e, update_id = update.update_id, "入队失败");
                        enqueued = false;
                    }
                } else {
                    tracing::debug!(update_id = update.update_id, "非文本消息忽略");
                }
            }
            // 推进 offset + 去重（即使入队失败也推进，避免毒消息死循环；错误已记录）
            if let Err(e) = state.advance(update.update_id).await {
                tracing::error!(error = %e, update_id = update.update_id, "落盘状态失败");
            }
            if !enqueued {
                tracing::warn!(
                    update_id = update.update_id,
                    "消息未处理（已确认 offset，可能丢失）"
                );
            }
        }
    }
    Ok(())
}

async fn run_batch(
    telegram: &TelegramApi,
    dispatcher: &Dispatcher,
    state: &AppState,
    timeout_secs: u64,
) -> Result<()> {
    let offset = state.snapshot().await.offset;
    let updates = telegram.get_updates(offset, timeout_secs).await?;
    let count = updates.len();
    for update in updates {
        if let Some(msg) = &update.message {
            if msg.text.as_deref().is_some_and(|t| !t.trim().is_empty()) {
                dispatcher
                    .dispatch(Inbound {
                        update_id: update.update_id,
                        message: msg.clone(),
                    })
                    .await?;
            }
        }
        state.advance(update.update_id).await?;
    }
    tracing::info!(count, "本轮处理完毕");
    Ok(())
}

/// status：打印配置/账本摘要/本地 API 健康（不打印 token）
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
    println!("  local api:    {}", config.local.api_url);
    println!(
        "  allowlist:    chat={:?} user={:?}",
        config.telegram.allowed_chat_ids, config.telegram.allowed_user_ids
    );
    println!("  state file:   {}", state_path.display());

    let state = AppState::load(state_path.clone());
    let snap = state.snapshot().await;
    let stats = snap.stats();
    println!(
        "  offset: {} / 已去重 update: {} / 会话: {}",
        snap.offset,
        snap.seen_update_ids.len(),
        snap.sessions.len()
    );
    println!(
        "  投递: 已发 {} / 失败 {} / 待发 {} / 发送中 {}",
        stats.delivered, stats.failed, stats.pending, stats.attempting
    );

    let engine = engine::Engine::new(&config.local)?;
    match engine.health().await {
        Ok(v) => println!("  bolloon API: ok ({})", v),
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
    println!(
        "下一步：把 bot token 放到环境变量 {} 或 0600 文件，然后运行 bolloon-gateway run",
        config::default_token_env_name()
    );
    Ok(())
}
