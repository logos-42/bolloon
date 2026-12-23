//! 平台无关的内部协议（adapter 只在这里做一次转换）。
//!
//! 规则：下游（dispatcher/engine/ledger）只认这些字段，不知道 Telegram/WeChat/QQ 的原始结构。

use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatType {
    Private,
    Group,
}

#[derive(Debug, Clone)]
pub struct Inbound {
    pub platform: String,
    /// 账号/机器人标识（多账号时区分；当前固定 "default"）
    pub account: String,
    pub chat_id: String,
    pub chat_type: ChatType,
    pub user_id: String,
    pub user_name: Option<String>,
    pub message_id: String,
    pub text: String,
    pub reply_to: Option<String>,
    /// 去重键（平台内唯一，如 telegram:<update_id>）
    pub update_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMessage {
    pub id: String,
}

#[async_trait::async_trait]
pub trait MessageSender: Send + Sync {
    /// 发送一条消息（调用方负责分条），返回平台侧消息 id
    async fn send(
        &self,
        platform: &str,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<SentMessage>;

    /// 输入状态（typing）；平台不支持时返回 Ok 即可
    async fn typing(&self, _platform: &str, _chat_id: &str) -> Result<()> {
        Ok(())
    }
}

/// worker/会话键：私聊按用户，群按聊天
pub fn chat_key(platform: &str, chat_type: ChatType, chat_id: &str, user_id: &str) -> String {
    match chat_type {
        ChatType::Private => format!("{platform}:dm:{user_id}"),
        ChatType::Group => format!("{platform}:chat:{chat_id}"),
    }
}

pub fn default_session(platform: &str, key: &str) -> String {
    format!("{platform}-{key}")
}
