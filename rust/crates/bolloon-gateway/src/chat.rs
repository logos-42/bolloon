//! 斜杠命令（Telegram 命令 /cmd@BotName 也支持）。

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command<'a> {
    Start,
    Help,
    New,
    Stop,
    Status,
    Id,
    /// 未识别的 /cmd：原样交给 agent（可能用户在试其他命令）
    Other(&'a str),
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateArgs {
    pub text: String,
}

pub fn parse_command(text: &str) -> Option<Command<'_>> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('/') {
        return None;
    }
    let word = trimmed.split_whitespace().next().unwrap_or("");
    let bare = &word[1..];
    let name = match bare.split_once('@') {
        Some((n, _)) => n,
        None => bare,
    };
    match name.to_lowercase().as_str() {
        "start" => Some(Command::Start),
        "help" => Some(Command::Help),
        "new" => Some(Command::New),
        "stop" => Some(Command::Stop),
        "status" => Some(Command::Status),
        "id" => Some(Command::Id),
        _ => Some(Command::Other(trimmed)),
    }
}

pub const WELCOME: &str = "你好！我是 bolloon 机器人。\n\n发普通消息即可对话（会走你本机的 agent）。\n/new 新建会话 · /stop 停止当前回答 · /status 状态 · /id 我的 ID\n\n支持长消息自动分条发送。";

pub const HELP: &str = "可用命令：\n/start 开始 · /help 帮助 · /new 新建会话（清空当前上下文）\n/stop 停止正在回答的消息 · /status 网关/agent 状态 · /id 查看 chat/user id\n\n其他消息都会发给 bolloon 本机 agent。付费/工具类操作仍受你本机的权限与额度限制。";

pub fn id_text(chat_id: &str, user_id: Option<&str>) -> String {
    match user_id {
        Some(u) => format!("chat_id: {chat_id}\nuser_id: {u}"),
        None => format!("chat_id: {chat_id}\nuser_id: (匿名/群消息无 sender)"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_and_bot_mentions() {
        assert_eq!(parse_command("/start"), Some(Command::Start));
        assert_eq!(parse_command("/new@MyBot"), Some(Command::New));
        assert_eq!(parse_command("  /stop  "), Some(Command::Stop));
        assert_eq!(parse_command("hello there"), None);
        assert!(matches!(
            parse_command("/whatever"),
            Some(Command::Other(_))
        ));
    }
}
