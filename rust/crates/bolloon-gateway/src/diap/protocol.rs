//! DIAP 聊天协议（与 Hermes hermes-diap 插件的直连传输兼容）。
//!
//! 线索：
//! - 应用层是 ChatMessage JSON（见 hermes-diap/protocol.py）；直连传输把它放进
//!   IrohMessage.content，from/to 走 IrohMessage 的 from_did/to_did。
//! - chat_id 省略时表示私聊对端（reply 发回 sender）；显式 chat_id 必须是 64 字符 hex node id。

use anyhow::Result;

use crate::config::DiapConfig;
use crate::protocol::ChatType;

pub const HERMES_MESSAGE_TYPE: &str = "hermes.message";
const PAYLOAD_VERSION: u32 = 1;
const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

const NODE_ID_LEN: usize = 64;

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub text: String,
    pub message_id: String,
    pub thread_id: Option<String>,
    pub reply_to: Option<String>,
    pub chat_id: Option<String>,
    pub chat_type: String,
    pub chat_name: Option<String>,
    pub user_name: Option<String>,
    pub from_did: Option<String>,
}

impl ChatMessage {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            message_id: new_message_id(),
            thread_id: None,
            reply_to: None,
            chat_id: None,
            chat_type: "dm".to_string(),
            chat_name: None,
            user_name: None,
            from_did: None,
        }
    }

    pub fn encode(&self) -> String {
        let mut doc = serde_json::Map::new();
        doc.insert(
            "v".into(),
            serde_json::Value::Number(PAYLOAD_VERSION.into()),
        );
        doc.insert("kind".into(), serde_json::Value::String("message".into()));
        doc.insert("text".into(), serde_json::Value::String(self.text.clone()));
        doc.insert(
            "message_id".into(),
            serde_json::Value::String(self.message_id.clone()),
        );
        doc.insert(
            "chat_type".into(),
            serde_json::Value::String(self.chat_type.clone()),
        );
        for (key, value) in [
            ("thread_id", self.thread_id.as_deref()),
            ("reply_to", self.reply_to.as_deref()),
            ("chat_id", self.chat_id.as_deref()),
            ("chat_name", self.chat_name.as_deref()),
            ("user_name", self.user_name.as_deref()),
            ("from_did", self.from_did.as_deref()),
        ] {
            if let Some(value) = value {
                doc.insert(key.into(), serde_json::Value::String(value.to_string()));
            }
        }
        serde_json::Value::Object(doc).to_string()
    }

    /// 解码 ChatMessage。空内容/JSON 无 text 字段返回 None（应忽略），
    /// 纯文本或 JSON 字符串按文本处理。字段类型/chat_type/chat_id 非法返回 Err。
    pub fn decode(content: &str, fallback_id: Option<&str>) -> Result<Option<Self>, String> {
        if content.len() > MAX_PAYLOAD_BYTES {
            return Err("chat payload 过大".into());
        }
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let message_id = fallback_id
            .map(str::to_string)
            .unwrap_or_else(new_message_id);
        let doc: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                return Ok(Some(Self {
                    text: trimmed.to_string(),
                    message_id,
                    ..Self::new("")
                }));
            }
        };
        let text = match &doc {
            serde_json::Value::String(text) => {
                if text.trim().is_empty() {
                    return Ok(None);
                }
                text.to_string()
            }
            serde_json::Value::Object(map) => {
                let Some(text) = map.get("text").and_then(|v| v.as_str()) else {
                    // 不是聊天消息（例如 ack/心跳），忽略
                    return Ok(None);
                };
                if text.is_empty() {
                    return Ok(None);
                }
                if let Some(kind) = map.get("kind").and_then(|v| v.as_str()) {
                    if kind != "" && kind != "message" {
                        return Ok(None);
                    }
                }
                text.to_string()
            }
            _ => return Err("chat payload 必须是 JSON 字符串/对象".into()),
        };

        let optional = |key: &str| -> Result<Option<String>, String> {
            match doc.get(key) {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(serde_json::Value::String(s)) if s.is_empty() => Ok(None),
                Some(other) => {
                    let text = other
                        .as_str()
                        .ok_or_else(|| format!("chat payload {key} 必须是字符串"))?;
                    Ok(Some(text.to_string()))
                }
            }
        };

        let chat_type = optional("chat_type")?.unwrap_or_else(|| "dm".to_string());
        if !matches!(chat_type.as_str(), "dm" | "group" | "channel" | "forum") {
            return Err(format!("unsupported chat_type {chat_type:?}"));
        }
        let chat_id = match optional("chat_id")? {
            Some(chat_id) => Some(normalize_node_id(&chat_id)?),
            None => None,
        };

        Ok(Some(Self {
            text,
            message_id: optional("message_id")?.unwrap_or(message_id),
            thread_id: optional("thread_id")?,
            reply_to: optional("reply_to")?,
            chat_id,
            chat_type,
            chat_name: optional("chat_name")?,
            user_name: optional("user_name")?,
            from_did: optional("from_did")?,
        }))
    }
}

pub fn new_message_id() -> String {
    format!("diap-{}", uuid::Uuid::new_v4())
}

pub fn normalize_node_id(value: &str) -> Result<String, String> {
    let text = value.trim();
    let text = text.strip_prefix("diap:").unwrap_or(text).to_lowercase();
    if text.len() != NODE_ID_LEN || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "expected a {NODE_ID_LEN}-char hex node id, got {value:?}"
        ));
    }
    Ok(text)
}

pub fn parse_chat_type(value: &str) -> Result<ChatType, String> {
    match value {
        "dm" | "private" => Ok(ChatType::Private),
        "group" | "channel" | "forum" => Ok(ChatType::Group),
        other => Err(format!("unsupported chat_type {other:?}")),
    }
}

#[derive(Debug, Clone)]
pub struct ParsedInbound {
    pub user_id: String,
    pub chat_id: String,
    pub chat_type: ChatType,
    pub user_name: Option<String>,
    pub message_id: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub update_key: String,
}

/// 把直连 IrohMessage 的字段解析成 Inbound；非聊天/自发/发给别的节点返回 Ok(None)。
pub fn parse_incoming(
    from_did: &str,
    to_did: Option<&str>,
    content: &str,
    message_type: &str,
    own_id: &str,
) -> Result<Option<ParsedInbound>, String> {
    if message_type != HERMES_MESSAGE_TYPE {
        return Ok(None);
    }
    let from = normalize_node_id(from_did)?;
    if from == own_id {
        return Ok(None);
    }
    if let Some(to) = to_did {
        let to = to.trim();
        if !to.is_empty() && to != own_id {
            // 直连发给别的节点（不该出现在我这边），忽略
            return Ok(None);
        }
    }
    let message =
        ChatMessage::decode(content, None)?.ok_or_else(|| "empty chat message".to_string())?;
    let chat_id = match &message.chat_id {
        Some(chat_id) => chat_id.clone(),
        None => from.clone(),
    };
    let chat_type = parse_chat_type(&message.chat_type)?;
    let update_key = format!("diap:{}", message.message_id);
    Ok(Some(ParsedInbound {
        user_id: from,
        chat_id,
        chat_type,
        user_name: message.user_name.clone(),
        message_id: message.message_id.clone(),
        text: message.text.clone(),
        reply_to: message.reply_to.clone(),
        update_key,
    }))
}

/// 直连白名单：allow_all 或「sender 在 allowed_node_ids 且 chat_id 在 allowed_chat_ids」。
/// 两个列表都为空且未 allow_all 时拒绝（fail closed，配置层也会报错）。
pub fn is_allowed(cfg: &DiapConfig, sender: &str, chat_id: &str) -> bool {
    if cfg.allow_all {
        return true;
    }
    if cfg.allowed_node_ids.is_empty() && cfg.allowed_chat_ids.is_empty() {
        return false;
    }
    let sender_ok = cfg
        .allowed_node_ids
        .iter()
        .filter_map(|id| normalize_node_id(id).ok())
        .any(|id| id == sender);
    let chat_ok = cfg
        .allowed_chat_ids
        .iter()
        .filter_map(|id| normalize_node_id(id).ok())
        .any(|id| id == chat_id);
    sender_ok && chat_ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DiapConfig;
    use crate::protocol::ChatType;

    fn id(letter: char) -> String {
        letter.to_string().repeat(64)
    }

    fn message(
        text: &str,
        message_id: &str,
        chat_id: Option<String>,
        chat_type: &str,
    ) -> ChatMessage {
        ChatMessage {
            text: text.to_string(),
            message_id: message_id.to_string(),
            thread_id: None,
            reply_to: None,
            chat_id,
            chat_type: chat_type.to_string(),
            chat_name: None,
            user_name: None,
            from_did: None,
        }
    }

    #[test]
    fn chat_message_round_trip() {
        let a = id('a');
        let original = message("你好，DIAP", "m-1", Some(a.clone()), "group");
        let json = original.encode();
        let decoded = ChatMessage::decode(&json, None)
            .expect("decode")
            .expect("some");
        assert_eq!(decoded.text, "你好，DIAP");
        assert_eq!(decoded.message_id, "m-1");
        assert_eq!(decoded.chat_id.as_deref(), Some(a.as_str()));
        assert_eq!(decoded.chat_type, "group");
    }

    #[test]
    fn plain_text_and_json_string() {
        let plain = ChatMessage::decode("hello", None)
            .expect("plain")
            .expect("some");
        assert_eq!(plain.text, "hello");
        assert_eq!(plain.chat_type, "dm");
        let json_str = ChatMessage::decode(r#""hello""#, None)
            .expect("json string")
            .expect("some");
        assert_eq!(json_str.text, "hello");
    }

    #[test]
    fn json_without_text_is_ignored() {
        assert!(
            ChatMessage::decode(r#"{"kind":"ack"}"#, None)
                .expect("parse")
                .is_none()
        );
        assert!(ChatMessage::decode("   ", None).expect("blank").is_none());
    }

    #[test]
    fn invalid_chat_type_is_error() {
        assert!(ChatMessage::decode(r#"{"text":"x","chat_type":"poker"}"#, None).is_err());
    }

    #[test]
    fn parse_incoming_maps_and_filters() {
        let a = id('a');
        let b = id('b');
        let c = id('c');
        let content = message("hi", "m1", Some(b.clone()), "dm").encode();

        let parsed = parse_incoming(&a, Some(&b), &content, HERMES_MESSAGE_TYPE, &b)
            .expect("parse")
            .expect("message");
        assert_eq!(parsed.user_id, a);
        assert_eq!(parsed.chat_id, b);
        assert_eq!(parsed.chat_type, ChatType::Private);
        assert_eq!(parsed.text, "hi");
        assert_eq!(parsed.message_id, "m1");
        assert_eq!(parsed.update_key, "diap:m1");

        // self message
        assert!(
            parse_incoming(&b, Some(&b), &content, HERMES_MESSAGE_TYPE, &b)
                .expect("self")
                .is_none()
        );
        // wrong recipient
        assert!(
            parse_incoming(&a, Some(&c), &content, HERMES_MESSAGE_TYPE, &b)
                .expect("wrong to")
                .is_none()
        );
        // non-hermes type
        assert!(
            parse_incoming(&a, Some(&b), &content, "other", &b)
                .expect("type")
                .is_none()
        );
    }

    #[test]
    fn allowlist_matrix() {
        let a = id('a');
        let b = id('b');
        let c = id('c');
        let strict = DiapConfig {
            allow_all: false,
            allowed_node_ids: vec![a.clone()],
            allowed_chat_ids: vec![b.clone()],
            ..Default::default()
        };
        assert!(is_allowed(&strict, &a, &b));
        assert!(!is_allowed(&strict, &c, &b));
        assert!(!is_allowed(&strict, &a, &c));

        let all = DiapConfig {
            allow_all: true,
            ..Default::default()
        };
        assert!(is_allowed(&all, &c, &c));

        let empty = DiapConfig {
            allow_all: false,
            ..Default::default()
        };
        assert!(!is_allowed(&empty, &a, &b));
    }
}
