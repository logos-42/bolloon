//! DIAP 原生平台（直连 iroh + Hermes ChatMessage 协议）。
//!
//! 负责：
//! - 启动 iroh 端点，接收对端发来的 ChatMessage JSON
//! - allowlist（allowed_node_ids / allowed_chat_ids，fail closed）+ 去重
//! - 转成 protocol::Inbound 交给 dispatcher，回复走同一个 sender（chat_type 记忆）

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use diap_rs_sdk::iroh_communicator::{IrohCommunicator, IrohConfig, IrohMessage, IrohMessageType};

use crate::config::DiapConfig;
use crate::dispatcher::{Dispatcher, Platform};
use crate::protocol::{ChatType, Inbound, MessageSender, SentMessage};
use crate::state::AppState;

use super::protocol::{self, ParsedInbound};

pub struct DiapSender {
    comm: Arc<IrohCommunicator>,
    chat_types: Mutex<HashMap<String, ChatType>>,
}

impl DiapSender {
    pub fn new(comm: Arc<IrohCommunicator>) -> Self {
        Self {
            comm,
            chat_types: Mutex::new(HashMap::new()),
        }
    }

    /// 记录 chat 的类型，回复时带上正确的 chat_type（群 vs 私聊）。
    pub fn note_chat(&self, chat_id: &str, chat_type: ChatType) {
        if let Ok(mut map) = self.chat_types.lock() {
            map.insert(chat_id.to_string(), chat_type);
        }
    }

    fn build(
        &self,
        to_node: &str,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(IrohMessage, String)> {
        let chat_type = *self
            .chat_types
            .lock()
            .unwrap()
            .get(chat_id)
            .unwrap_or(&ChatType::Private);
        let message = protocol::ChatMessage {
            text: text.to_string(),
            message_id: protocol::new_message_id(),
            thread_id: None,
            reply_to: reply_to.map(str::to_string),
            chat_id: Some(chat_id.to_string()),
            chat_type: match chat_type {
                ChatType::Private => "dm",
                ChatType::Group => "group",
            }
            .to_string(),
            chat_name: None,
            user_name: None,
            from_did: None,
        };
        let content = message.encode();
        let id = message.message_id.clone();
        let own = self.comm.node_id();
        let im = self.comm.create_custom_message(
            &own,
            Some(to_node),
            &content,
            protocol::HERMES_MESSAGE_TYPE,
        );
        Ok((im, id))
    }

    /// 测试/运维：按完整地址发（recipient = chat_id；DM 常为对端）。
    pub async fn send_to_addr(
        &self,
        addr: serde_json::Value,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<SentMessage> {
        let (im, id) = self.build(chat_id, chat_id, text, reply_to)?;
        self.comm
            .send_to_addr_json(addr, im)
            .await
            .map_err(|e| anyhow!("DIAP 地址发送失败: {e}"))?;
        Ok(SentMessage { id })
    }

    /// 按完整地址发：recipient 是 iroh 收件人，chat_id 是 ChatMessage.chat_id（DM 常为对端）。
    pub async fn send_to_addr_chat(
        &self,
        addr: serde_json::Value,
        recipient: &str,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<SentMessage> {
        let (im, id) = self.build(recipient, chat_id, text, reply_to)?;
        self.comm
            .send_to_addr_json(addr, im)
            .await
            .map_err(|e| anyhow!("DIAP 地址发送失败: {e}"))?;
        Ok(SentMessage { id })
    }
}

#[async_trait::async_trait]
impl MessageSender for DiapSender {
    async fn send(
        &self,
        platform: &str,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<SentMessage> {
        if platform != "diap" {
            return Err(anyhow!("DiapSender 无法发送 {platform} 消息"));
        }
        let (im, id) = self.build(chat_id, chat_id, text, reply_to)?;
        self.comm
            .send_message(chat_id, im)
            .await
            .map_err(|e| anyhow!("DIAP 发送失败: {e}"))?;
        Ok(SentMessage { id })
    }
}

pub struct DiapPlatform {
    comm: Arc<IrohCommunicator>,
    cfg: DiapConfig,
    sender: Arc<DiapSender>,
}

impl DiapPlatform {
    fn parse(&self, msg: &IrohMessage) -> Result<Option<ParsedInbound>, String> {
        let message_type = match &msg.message_type {
            IrohMessageType::Custom(t) => t.as_str(),
            _ => "",
        };
        protocol::parse_incoming(
            &msg.from_did,
            msg.to_did.as_deref(),
            &msg.content,
            message_type,
            &self.comm.node_id(),
        )
    }
}

pub async fn platform_from_config(cfg: &DiapConfig) -> Result<Option<Arc<dyn Platform>>> {
    if !cfg.enabled {
        return Ok(None);
    }
    let comm = Arc::new(
        IrohCommunicator::new(IrohConfig::default())
            .await
            .map_err(|e| anyhow!("DIAP iroh 端点启动失败: {e}"))?,
    );
    let sender = Arc::new(DiapSender::new(Arc::clone(&comm)));
    tracing::info!(
        node_id = %comm.node_id(),
        address = %comm.address_json(),
        "DIAP platform 就绪"
    );
    Ok(Some(Arc::new(DiapPlatform {
        comm,
        cfg: cfg.clone(),
        sender,
    })))
}

#[async_trait::async_trait]
impl Platform for DiapPlatform {
    fn name(&self) -> &'static str {
        "diap"
    }

    fn sender(&self) -> Arc<dyn MessageSender> {
        self.sender.clone()
    }

    async fn run(&self, dispatcher: Arc<Dispatcher>, _state: Arc<AppState>) -> Result<()> {
        let comm = Arc::clone(&self.comm);
        tokio::spawn(async move {
            if let Err(e) = comm.start_message_listener().await {
                tracing::error!(error = %e, "DIAP listener 退出");
            }
        });

        let seen: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
        loop {
            match self.comm.receive_message().await {
                Some(msg) => {
                    let parsed = match self.parse(&msg) {
                        Ok(Some(p)) => p,
                        Ok(None) => continue,
                        Err(e) => {
                            tracing::warn!(error = %e, "DIAP 消息解析失败，跳过");
                            continue;
                        }
                    };
                    if !protocol::is_allowed(&self.cfg, &parsed.user_id, &parsed.chat_id) {
                        tracing::warn!(
                            sender = %parsed.user_id,
                            chat = %parsed.chat_id,
                            "拒绝未授权 DIAP 节点"
                        );
                        continue;
                    }
                    {
                        let mut seen = seen.lock().unwrap();
                        if seen.contains(&parsed.update_key) {
                            continue;
                        }
                        if seen.len() > 2000 {
                            seen.clear();
                        }
                        seen.insert(parsed.update_key.clone());
                    }
                    self.sender.note_chat(&parsed.chat_id, parsed.chat_type);
                    let inbound = Inbound {
                        platform: "diap".to_string(),
                        account: "default".to_string(),
                        chat_id: parsed.chat_id.clone(),
                        chat_type: parsed.chat_type,
                        user_id: parsed.user_id.clone(),
                        user_name: parsed.user_name.clone(),
                        message_id: parsed.message_id.clone(),
                        text: parsed.text.clone(),
                        reply_to: parsed.reply_to.clone(),
                        update_key: parsed.update_key.clone(),
                    };
                    if let Err(e) = dispatcher.dispatch(inbound).await {
                        tracing::error!(error = %e, "DIAP dispatch 失败");
                    }
                }
                None => {
                    tracing::warn!("DIAP 消息通道关闭，1s 后重试");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

#[cfg(all(test, feature = "diap-backend"))]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use serde_json::json;
    use tokio::net::TcpListener;

    use crate::config::{Config, LocalConfig};
    use crate::dispatcher::Dispatcher;
    use crate::engine::Engine;
    use crate::state::AppState;

    fn filtered_addr(mut addr: serde_json::Value) -> serde_json::Value {
        if let Some(arr) = addr["addrs"].as_array() {
            let keep: Vec<serde_json::Value> = arr
                .iter()
                .filter(|v| {
                    v["Ip"]
                        .as_str()
                        .map(|s| !s.starts_with("198.18."))
                        .unwrap_or(true)
                })
                .cloned()
                .collect();
            if !keep.is_empty() {
                addr["addrs"] = json!(keep);
            }
        }
        addr
    }

    fn message_type(msg: &IrohMessage) -> &str {
        match &msg.message_type {
            IrohMessageType::Custom(t) => t.as_str(),
            _ => "",
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn diap_sender_to_receiver_roundtrip() {
        let a = Arc::new(
            IrohCommunicator::new(IrohConfig::default())
                .await
                .expect("A 端点启动失败"),
        );
        let b = Arc::new(
            IrohCommunicator::new(IrohConfig::default())
                .await
                .expect("B 端点启动失败"),
        );
        assert_ne!(a.node_id(), b.node_id(), "两个节点必须不同 id");
        let _a_listener = tokio::spawn({
            let a = Arc::clone(&a);
            async move {
                let _ = a.start_message_listener().await;
            }
        });
        let _b_listener = tokio::spawn({
            let b = Arc::clone(&b);
            async move {
                let _ = b.start_message_listener().await;
            }
        });
        tokio::time::sleep(Duration::from_secs(3)).await;

        let sender = DiapSender::new(Arc::clone(&a));
        sender
            .send_to_addr(
                filtered_addr(b.address_json()),
                &b.node_id(),
                "hello diap",
                None,
            )
            .await
            .expect("按完整地址发送应成功");

        let got = tokio::time::timeout(Duration::from_secs(25), b.receive_message())
            .await
            .expect("25s 内应收到消息（超时 = discovery/relay 不可达）")
            .expect("channel 不应关闭");
        let parsed = protocol::parse_incoming(
            &got.from_did,
            got.to_did.as_deref(),
            &got.content,
            message_type(&got),
            &b.node_id(),
        )
        .expect("解析应成功")
        .expect("应收到聊天消息");
        assert_eq!(parsed.text, "hello diap");
        assert_eq!(parsed.user_id, a.node_id());
        assert_eq!(parsed.chat_id, b.node_id());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn diap_platform_dispatches_and_replies() {
        let app = Router::new().route(
            "/api/chat",
            post(|Json(body): Json<serde_json::Value>| async move {
                let msg = body
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                Json(json!({ "reply": format!("echo: {msg}") }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let local = LocalConfig {
            api_url: format!("http://{addr}"),
            request_timeout_secs: 10,
            ..Default::default()
        };
        let config = Config {
            local: local.clone(),
            ..Default::default()
        };
        let engine = Engine::new(&local).expect("engine");
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState::load(dir.path().join("state.json")));

        let a = Arc::new(
            IrohCommunicator::new(IrohConfig::default())
                .await
                .expect("A 端点启动失败"),
        );
        let b = Arc::new(
            IrohCommunicator::new(IrohConfig::default())
                .await
                .expect("B 端点启动失败"),
        );
        let sender = Arc::new(DiapSender::new(Arc::clone(&a)));
        let cfg = DiapConfig {
            enabled: true,
            allow_all: true,
            ..Default::default()
        };
        let platform = Arc::new(DiapPlatform {
            comm: Arc::clone(&a),
            cfg,
            sender: Arc::clone(&sender),
        });
        let sender_dyn: Arc<dyn MessageSender> = sender.clone();
        let dispatcher = Arc::new(Dispatcher::new(sender_dyn, engine, config, state.clone()));
        let run = tokio::spawn({
            let platform = platform;
            async move {
                let _ = platform.run(dispatcher, state).await;
            }
        });

        let _a_listener = tokio::spawn({
            let a = Arc::clone(&a);
            async move {
                let _ = a.start_message_listener().await;
            }
        });
        let _b_listener = tokio::spawn({
            let b = Arc::clone(&b);
            async move {
                let _ = b.start_message_listener().await;
            }
        });
        tokio::time::sleep(Duration::from_secs(3)).await;

        let b_sender = DiapSender::new(Arc::clone(&b));
        b_sender
            .send_to_addr_chat(
                filtered_addr(a.address_json()),
                &a.node_id(),
                &b.node_id(),
                "diap e2e",
                None,
            )
            .await
            .expect("发送应成功");

        let got = tokio::time::timeout(Duration::from_secs(40), b.receive_message())
            .await
            .expect("40s 内应收到回复（超时 = dispatch/agent 失败）")
            .expect("channel 不应关闭");
        let parsed = protocol::parse_incoming(
            &got.from_did,
            got.to_did.as_deref(),
            &got.content,
            message_type(&got),
            &b.node_id(),
        )
        .expect("解析应成功")
        .expect("应收到回复");
        assert_eq!(parsed.text, "echo: diap e2e");
        assert_eq!(parsed.user_id, a.node_id());

        run.abort();
    }
}
