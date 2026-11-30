//! QUIC 直连传输 —— kernel `Transport` 端口的实现 (端对端好友对话的传输底座)
//!
//! 设计要点:
//! - 用 **quinn** (iroh 底层用的同一个 QUIC 库) 做**真正点对点直连**: 不走 HTTP 中继,
//!   两端各自起 QUIC 端点, 按对端 socket 地址直接建连。
//! - **静态自签证书** (`CERT_DER`/`KEY_DER`) 仅用于满足 QUIC 的 TLS 1.3 握手; 真实信任靠
//!   `SignedEnvelope` 的 Ed25519 验签。一个端点同时是服务端 (收 + TLS 服务端) 与客户端
//!   (发 + 信任静态证书, 经 `set_default_client_config`), 不需要第二个端点, 也不需要任何
//!   自定义证书校验器。注意: 这张证书**不是身份密钥** (身份是 DID 的 ed25519), 所有安装共享
//!   同一张, 仅作 QUIC 通道加密; 日后要按节点隔离可改为经注册表下发每节点证书。
//! - `TransportMessage.to` 在这里就是**对端 DID**; 对端地址 (`SocketAddr`) 靠 `add_peer` 手动下发
//!   (线上可接既有 `directory_peers` 注册表), 离线/测试照常直连。
//! - 整套传输对"人机不可分辨"零影响: 信封里本来就没有 human/AI 字段, AI 回复也走用户 KeyPair 签名。
//!
//! 同一 `Transport` 端口, 日后要换成 iroh 只是再写一份适配器 (iroh-net 0.28 在本工具链因
//! netwatch/socket2 冲突编不过, 故先落 quinn)。

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bolloon_kernel::transport::{PeerInfo, Transport, TransportError, TransportMessage};
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{ClientConfig, Endpoint, ServerConfig, VarInt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
#[allow(unused_imports)]
use serde_json::json;
use tokio::sync::{Mutex, Notify};

/// 单条 DM 信封上限 (防滥用); quinn 的 read_to_end 需要显式 size_limit
const MAX_MSG: usize = 16 * 1024 * 1024;

use crate::envelope::SignedEnvelope;
use crate::identity::KeyPair;

/// 静态自签证书 + 私钥 (见文件头说明): 仅供 QUIC 通道加密, 不作身份
const CERT_DER: &[u8] = &[
    48, 130, 1, 91, 48, 130, 1, 1, 160, 3, 2, 1, 2, 2, 20, 95, 20, 38, 169, 93, 57, 213, 20, 245,
    79, 180, 22, 79, 43, 226, 178, 133, 32, 238, 12, 48, 10, 6, 8, 42, 134, 72, 206, 61, 4, 3, 2,
    48, 18, 49, 16, 48, 14, 6, 3, 85, 4, 3, 12, 7, 98, 111, 108, 108, 111, 111, 110, 48, 30, 23,
    13, 50, 54, 49, 48, 50, 56, 48, 52, 48, 57, 51, 54, 90, 23, 13, 51, 54, 49, 48, 50, 53, 48, 52,
    48, 57, 51, 54, 90, 48, 18, 49, 16, 48, 14, 6, 3, 85, 4, 3, 12, 7, 98, 111, 108, 108, 111, 111,
    110, 48, 89, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134, 72, 206, 61, 3, 1, 7, 3,
    66, 0, 4, 185, 22, 121, 47, 102, 175, 24, 70, 128, 126, 182, 209, 56, 17, 241, 223, 141, 78,
    79, 129, 173, 102, 125, 229, 124, 245, 158, 173, 173, 245, 117, 59, 243, 179, 242, 76, 92, 19,
    200, 134, 239, 40, 93, 170, 223, 112, 146, 199, 134, 253, 113, 61, 187, 138, 185, 50, 97, 189,
    204, 47, 181, 236, 181, 189, 163, 53, 48, 51, 48, 18, 6, 3, 85, 29, 17, 4, 11, 48, 9, 130, 7,
    98, 111, 108, 108, 111, 111, 110, 48, 29, 6, 3, 85, 29, 14, 4, 22, 4, 20, 17, 129, 110, 22,
    137, 181, 84, 228, 48, 244, 153, 107, 31, 75, 94, 100, 11, 42, 181, 15, 48, 10, 6, 8, 42, 134,
    72, 206, 61, 4, 3, 2, 3, 72, 0, 48, 69, 2, 33, 0, 239, 189, 126, 67, 199, 29, 194, 44, 117, 60,
    97, 155, 104, 91, 117, 197, 230, 24, 93, 11, 80, 73, 59, 102, 191, 23, 250, 165, 183, 74, 107,
    70, 2, 32, 32, 44, 157, 230, 220, 19, 135, 107, 118, 117, 170, 255, 89, 34, 110, 193, 243, 85,
    34, 48, 213, 234, 22, 118, 174, 30, 99, 20, 151, 54, 152, 192,
];
const KEY_DER: &[u8] = &[
    48, 129, 135, 2, 1, 0, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134, 72, 206, 61, 3,
    1, 7, 4, 109, 48, 107, 2, 1, 1, 4, 32, 195, 178, 189, 55, 75, 46, 206, 89, 10, 55, 106, 31,
    148, 206, 76, 67, 167, 94, 118, 193, 80, 155, 210, 85, 91, 202, 123, 175, 162, 254, 168, 71,
    161, 68, 3, 66, 0, 4, 185, 22, 121, 47, 102, 175, 24, 70, 128, 126, 182, 209, 56, 17, 241, 223,
    141, 78, 79, 129, 173, 102, 125, 229, 124, 245, 158, 173, 173, 245, 117, 59, 243, 179, 242, 76,
    92, 19, 200, 134, 239, 40, 93, 170, 223, 112, 146, 199, 134, 253, 113, 61, 187, 138, 185, 50,
    97, 189, 204, 47, 181, 236, 181, 189,
];

/// RPC 处理器: (已验签的发送者 DID, params) → result(JSON)。
/// 由 web 层注册, p2p 层只做传输; sender 来自信封签名, 调用方不可伪造。
pub type RpcHandler = Arc<
    dyn Fn(String, serde_json::Value) -> futures::future::BoxFuture<'static, serde_json::Value>
        + Send + Sync,
>;

/// QUIC 直连传输节点 (单端点: 既收又发)
pub struct QuicTransport {
    endpoint: Endpoint,
    /// did → 对端 socket 地址 (手动登记; 线上经 directory_peers 注册表下发)
    peers: Mutex<HashMap<String, SocketAddr>>,
    inbox: Arc<Mutex<Vec<SignedEnvelope>>>,
    seen: Arc<Mutex<HashSet<String>>>,
    notify: Arc<Notify>,
    /// 本节点身份 (给发出去的信封签名 —— **用户的 KeyPair**, 不是 agent 的)
    kp: KeyPair,
    /// 点对点 RPC: method → handler (智能体列举/聊天等请求/响应, 不再借 HTTP URL)
    rpc_handlers: Arc<Mutex<HashMap<String, RpcHandler>>>,
    /// did → SocketAddr 的落盘路径 (None = 纯内存, 兼容旧调用/测试)
    peers_path: Option<PathBuf>,
}

/// RPC 请求信封的 topic (与单向信封区分)
pub const RPC_TOPIC: &str = "rpc.req";

/// 从磁盘恢复 did→SocketAddr。损坏/不存在一律当空表, 不让启动失败。
fn load_peers(path: &std::path::Path) -> HashMap<String, SocketAddr> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<HashMap<String, String>>(&t).ok())
        .map(|m| {
            m.into_iter()
                .filter_map(|(did, addr)| addr.parse().ok().map(|a| (did, a)))
                .collect()
        })
        .unwrap_or_default()
}

/// 落盘 did→SocketAddr (0600; 临时文件 + rename 原子替换, 避免半写)
fn save_peers(path: &std::path::Path, peers: &HashMap<String, SocketAddr>) {
    let m: HashMap<&str, String> = peers
        .iter()
        .map(|(d, a)| (d.as_str(), a.to_string()))
        .collect();
    let Ok(t) = serde_json::to_string_pretty(&m) else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, t).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::fs::rename(&tmp, path);
}

impl QuicTransport {
    /// 起一个 QUIC 端点 (随机端口), 同时能收能发。纯内存 peer 表 (测试/CLI 兼容)。
    pub async fn new(kp: &KeyPair) -> anyhow::Result<Self> {
        Self::new_with_store(kp, None).await
    }

    /// 起一个 QUIC 端点并启用 did→SocketAddr 落盘 (web 用)。
    ///
    /// 2026-11-30: 用户明确要求「QUIC SocketAddr 表持久, 我要直连」。
    /// 旧实现只靠每 30s 从 directory_peers 重拉 HTTP —— 对端离线/HTTP 不可达就断。
    /// 这里把已登记地址直接落盘, 启动时先加载, 之后仍可周期刷新覆盖。
    pub async fn new_with_store(
        kp: &KeyPair,
        peers_path: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        // 2026-11-13: DIAP/DHT 把 aws-lc-rs 带进依赖树后，rustls 在只跑 p2p 的进程里
        // 同时看到 ring + aws-lc-rs，无法自动决定 CryptoProvider ⇒ 首次建端点直接 panic。
        // 显式装 ring（与 quinn 的 rustls-ring、web 的 serve_on 是同一个后端）。
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (server_config, client_config) = make_configs()?;
        let mut endpoint =
            Endpoint::server(server_config, "0.0.0.0:0".parse::<SocketAddr>().unwrap())
                .map_err(|e| anyhow::anyhow!("QUIC bind: {e}"))?;
        // 同一个端点, 外出连接用"信任静态证书"的客户端配置
        endpoint.set_default_client_config(client_config);
        let peers = match &peers_path {
            Some(p) => load_peers(p),
            None => HashMap::new(),
        };
        let t = Self {
            endpoint,
            peers: Mutex::new(peers),
            inbox: Arc::new(Mutex::new(Vec::new())),
            seen: Arc::new(Mutex::new(HashSet::new())),
            notify: Arc::new(Notify::new()),
            kp: kp.clone(),
            rpc_handlers: Arc::new(Mutex::new(HashMap::new())),
            peers_path,
        };
        t.spawn_accept_loop();
        Ok(t)
    }

    /// 本节点对外 socket 地址 (收件端点), 用于与对端交换。
    /// 若绑定在 0.0.0.0/:: 上, 返回回环地址让本地/同机交换可达; 真实跨机部署经
    /// directory_peers 注册表下发对端实际可达地址 (注册表记录的是对端源 IP)。
    pub async fn node_addr(&self) -> anyhow::Result<SocketAddr> {
        let mut a = self.endpoint.local_addr()?;
        if a.ip().is_unspecified() {
            a.set_ip(if a.is_ipv6() {
                std::net::IpAddr::V6(Ipv6Addr::LOCALHOST)
            } else {
                std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)
            });
        }
        Ok(a)
    }

    /// 手动登记对端 (离线/测试: 直接喂 SocketAddr; 线上: 经 directory_peers 注册表下发)
    pub async fn add_peer(&self, did: &str, addr: SocketAddr) {
        let mut peers = self.peers.lock().await;
        peers.insert(did.to_string(), addr);
        if let Some(p) = &self.peers_path {
            save_peers(p, &peers);
        }
    }

    /// 注册一个点对点 RPC 方法 (web 层调: agents.list / agents.chat 等)
    pub async fn register_rpc<F>(&self, method: impl Into<String>, handler: F)
    where
        F: Fn(String, serde_json::Value) -> futures::future::BoxFuture<'static, serde_json::Value>
            + Send + Sync + 'static,
    {
        self.rpc_handlers
            .lock()
            .await
            .insert(method.into(), Arc::new(handler));
    }

    /// 点对点 RPC: did → SocketAddr → QUIC 请求/响应。
    /// 请求信封用本机 KeyPair 签名 (对端验签), 响应在同一 stream 回写。
    pub async fn rpc(
        &self,
        to_did: &str,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> anyhow::Result<serde_json::Value> {
        let addr = {
            let peers = self.peers.lock().await;
            peers.get(to_did).copied()
        }
        .ok_or_else(|| anyhow::anyhow!("QUIC 没有登记 DID {to_did} 的地址"))?;
        let id = format!("{}-{}", now_ms(), uuid::Uuid::new_v4());
        let env = SignedEnvelope::seal(
            &self.kp,
            RPC_TOPIC,
            serde_json::json!({ "id": id, "method": method, "params": params }),
            now_ms(),
        );
        let data = serde_json::to_vec(&env)?;
        let conn = self.endpoint.connect(addr, "bolloon")?.await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(&data).await?;
        send.finish()?;
        let buf = tokio::time::timeout(timeout, recv.read_to_end(MAX_MSG))
            .await
            .map_err(|_| anyhow::anyhow!("RPC {method} 超时"))??;
        let resp: serde_json::Value = serde_json::from_slice(&buf)?;
        if resp["id"].as_str() != Some(id.as_str()) {
            anyhow::bail!("RPC 响应 id 不匹配 (串包)");
        }
        Ok(resp)
    }

    /// 等待并取出一条已收信封 (编排/测试用)
    pub async fn recv(&self) -> SignedEnvelope {
        loop {
            {
                let mut inbox = self.inbox.lock().await;
                if let Some(e) = inbox.pop() {
                    return e;
                }
            }
            self.notify.notified().await;
        }
    }

    fn spawn_accept_loop(&self) {
        let ep = self.endpoint.clone();
        let inbox = self.inbox.clone();
        let seen = self.seen.clone();
        let notify = self.notify.clone();
        let rpc_handlers = self.rpc_handlers.clone();
        tokio::spawn(async move {
            while let Some(connecting) = ep.accept().await {
                let conn = match connecting.await {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(err = %e, "QUIC 入站连接建立失败");
                        continue;
                    }
                };
                let inbox = inbox.clone();
                let seen = seen.clone();
                let notify = notify.clone();
                let rpc_handlers = rpc_handlers.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_conn(conn, inbox, seen, notify, rpc_handlers).await {
                        tracing::warn!(err = %e, "QUIC 连接处理失败");
                    }
                });
            }
        });
    }
}

async fn handle_conn(
    conn: quinn::Connection,
    inbox: Arc<Mutex<Vec<SignedEnvelope>>>,
    seen: Arc<Mutex<HashSet<String>>>,
    notify: Arc<Notify>,
    rpc_handlers: Arc<Mutex<HashMap<String, RpcHandler>>>,
) -> anyhow::Result<()> {
    loop {
        let (mut send, mut recv) = match conn.accept_bi().await {
            Ok(x) => x,
            Err(_) => break, // 对端关门 / 流结束
        };
        let buf = match recv.read_to_end(MAX_MSG).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(err = %e, "QUIC 读取失败");
                continue;
            }
        };
        if buf.is_empty() {
            continue;
        }
        let env: SignedEnvelope = match serde_json::from_slice(&buf) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(err = %e, "QUIC 信封解码失败, 跳过");
                continue;
            }
        };
        if env.verify().is_err() {
            tracing::warn!("QUIC 信封验签失败, 丢弃 (拒伪造)");
            continue;
        }
        // RPC: 请求信封已验签; 调注册的 handler, 同一 stream 回写 response。
        // 不走 inbox/seen (RPC 是一次性请求, 不做消息去重)。
        if env.topic == RPC_TOPIC {
            let req = env.payload.clone();
            let method = req["method"].as_str().unwrap_or_default().to_string();
            let id = req["id"].as_str().unwrap_or_default().to_string();
            let handler = rpc_handlers.lock().await.get(&method).cloned();
            // sender 取自已验签信封 — 请求体里的 did 一律不信, 防冒充
            let sender = env.sender.clone();
            let resp = match handler {
                Some(h) => h(sender, req["params"].clone()).await,
                None => serde_json::json!({ "ok": false, "error": format!("未注册 RPC: {method}") }),
            };
            let mut body = resp;
            body["id"] = serde_json::json!(id);
            let out = serde_json::to_vec(&body).unwrap_or_else(|_| br#"{"ok":false}"#.to_vec());
            let _ = send.write_all(&out).await;
            let _ = send.finish();
            continue; // 不 conn.close, 让对端 read_to_end 拿到响应
        }
        let hash = env.content_hash();
        let fresh = seen.lock().await.insert(hash);
        if fresh {
            inbox.lock().await.push(env);
            notify.notify_waiters();
        }
        // 读完即关连接: 通知发送方 (它 await closed()) 消息已送达, 避免发完即关的竞态
        conn.close(VarInt::from(0u32), b"ok");
    }
    Ok(())
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

/// 构建 server / client 配置: 共用静态自签证书
fn make_configs() -> anyhow::Result<(ServerConfig, ClientConfig)> {
    let cert_der = CertificateDer::from(CERT_DER.to_vec());
    let key_der =
        PrivateKeyDer::try_from(KEY_DER.to_vec()).map_err(|e| anyhow::anyhow!("私钥解析: {e}"))?;

    let server_config = ServerConfig::with_single_cert(vec![cert_der.clone()], key_der)
        .map_err(|e| anyhow::anyhow!("QUIC server config: {e}"))?;

    // 客户端: 把静态证书放进根信任 (等同放行所有用这张证书的对端; 真实身份仍靠信封验签)
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(cert_der)
        .map_err(|e| anyhow::anyhow!("根证书: {e}"))?;
    let rustls_client = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let quic_client = QuicClientConfig::try_from(rustls_client)
        .map_err(|e| anyhow::anyhow!("QuicClientConfig: {e}"))?;
    let client_config = ClientConfig::new(Arc::new(quic_client));

    Ok((server_config, client_config))
}

#[async_trait]
impl Transport for QuicTransport {
    async fn send(&self, msg: TransportMessage) -> Result<(), TransportError> {
        let to = msg
            .to
            .clone()
            .ok_or_else(|| TransportError::PeerNotFound("(空)".into()))?;
        let addr = {
            let peers = self.peers.lock().await;
            peers.get(&to).copied()
        }
        .ok_or_else(|| TransportError::PeerNotFound(to.clone()))?;

        let env = SignedEnvelope::seal(
            &self.kp,
            msg.topic.as_deref().unwrap_or("direct"),
            msg.payload,
            now_ms(),
        );
        let data =
            serde_json::to_vec(&env).map_err(|e| TransportError::Io(format!("编码: {e}")))?;

        let connecting = self
            .endpoint
            .connect(addr, "bolloon")
            .map_err(|e| TransportError::Io(format!("连接 {to}: {e}")))?;
        let conn = connecting
            .await
            .map_err(|e| TransportError::Io(format!("握手 {to}: {e}")))?;
        let (mut send, _recv) = conn
            .open_bi()
            .await
            .map_err(|e| TransportError::Io(format!("开流: {e}")))?;
        send.write_all(&data)
            .await
            .map_err(|e| TransportError::Io(format!("写: {e}")))?;
        send.finish()
            .map_err(|e| TransportError::Io(format!("finish: {e}")))?;
        // 等接收方读完并关闭连接 (它读完会 conn.close), 保证消息确实送达;
        // 否则发完即丢连接会 race 掉未传输完的流。兜底 30s 超时, 不无限阻塞。
        let _ = tokio::time::timeout(std::time::Duration::from_secs(30), conn.closed()).await;
        Ok(())
    }

    async fn broadcast(&self, msg: TransportMessage) -> Result<(), TransportError> {
        let targets: Vec<String> = self.peers.lock().await.keys().cloned().collect();
        if targets.is_empty() {
            return Err(TransportError::PeerNotFound("没有已登记对端".into()));
        }
        let mut last = Ok(());
        for t in targets {
            let mut m = msg.clone();
            m.to = Some(t);
            last = self.send(m).await;
        }
        last
    }

    async fn peers(&self) -> Result<Vec<PeerInfo>, TransportError> {
        let peers = self.peers.lock().await;
        Ok(peers
            .iter()
            .map(|(did, addr)| PeerInfo {
                peer_id: did.clone(),
                name: None,
                did: Some(did.clone()),
                addrs: vec![addr.to_string()],
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::KeyPair;

    #[tokio::test]
    async fn quic_direct_dm_loopback() {
        let kp_a = KeyPair::from_seed(&[1u8; 32]);
        let kp_b = KeyPair::from_seed(&[2u8; 32]);
        let a = QuicTransport::new(&kp_a).await.expect("a 端点起不来");
        let b = QuicTransport::new(&kp_b).await.expect("b 端点起不来");

        // B 把自己的收件地址告诉 A (线上这步走 directory_peers 注册表)
        let b_addr = b.node_addr().await.expect("取 B 地址失败");
        a.add_peer(kp_b.did.as_str(), b_addr).await;

        let msg = TransportMessage {
            to: Some(kp_b.did.as_str().to_string()),
            topic: Some("dm".into()),
            payload: json!({ "text": "你好, 我是 A (走 QUIC 直连)" }),
            from: Some(kp_a.did.as_str().to_string()),
        };
        Transport::send(&a, msg).await.expect("send 失败");

        // B 必须在本地收到并验签通过 —— 这就是"端对端直连"的最小证明
        let env = tokio::time::timeout(std::time::Duration::from_secs(10), b.recv())
            .await
            .expect("10s 内没收到");
        assert!(env.verify().is_ok(), "对端验签必须过");
        assert_eq!(env.sender, kp_a.did.as_str());
        assert_eq!(env.payload["text"], "你好, 我是 A (走 QUIC 直连)");
    }

    /// QUIC peer 表落盘 + 重启恢复 (用户要求「直连要持久」)
    #[tokio::test]
    async fn quic_peers_persist_across_restart() {
        let kp = KeyPair::from_seed(&[21u8; 32]);
        let dir = std::env::temp_dir().join(format!("bolloon-quic-peers-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("peers.json");
        let _ = std::fs::remove_file(&path);

        let a = QuicTransport::new_with_store(&kp, Some(path.clone()))
            .await
            .unwrap();
        let addr: SocketAddr = "192.168.1.42:6789".parse().unwrap();
        a.add_peer("did:pi:persist-test", addr).await;
        assert!(path.exists(), "add_peer 必须落盘");

        // 模拟重启: 新端点从同一路径恢复
        let b = QuicTransport::new_with_store(&kp, Some(path.clone()))
            .await
            .unwrap();
        let restored = b.peers.lock().await.get("did:pi:persist-test").copied();
        assert_eq!(restored, Some(addr), "重启后 did→addr 必须恢复");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// QUIC RPC: 请求/响应同 stream 配对, sender 取自验签信封不可伪造
    #[tokio::test]
    async fn quic_rpc_roundtrip_with_verified_sender() {
        let kp_a = KeyPair::from_seed(&[11u8; 32]);
        let kp_b = KeyPair::from_seed(&[12u8; 32]);
        let a = QuicTransport::new(&kp_a).await.unwrap();
        let b = QuicTransport::new(&kp_b).await.unwrap();
        let b_addr = b.node_addr().await.unwrap();
        a.add_peer(kp_b.did.as_str(), b_addr).await;

        // B 注册 handler: 只信任框架传入的 sender (已验签), 忽略 params 里的伪造 did
        b.register_rpc("whoami", |sender, params| {
            Box::pin(async move {
                let fake = params["did"].as_str().unwrap_or("");
                json!({
                    "ok": true,
                    "sender": sender,
                    "fake_did_ignored": fake,
                })
            })
        })
        .await;

        let resp = a
            .rpc(
                kp_b.did.as_str(),
                "whoami",
                json!({ "did": "did:pi:FAKE" }),
                Duration::from_secs(5),
            )
            .await
            .expect("RPC 应成功");
        assert_eq!(resp["ok"], json!(true));
        assert_eq!(resp["sender"], json!(kp_a.did.as_str()), "sender 必须是验签后的 A");
        assert_eq!(resp["fake_did_ignored"], json!("did:pi:FAKE"), "params 里的假 did 被忽略");

        // 未注册的方法返回 ok:false 而不是挂死
        let bad = a
            .rpc(kp_b.did.as_str(), "no.such", json!({}), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(bad["ok"], json!(false));
        assert!(bad["error"].as_str().unwrap().contains("未注册"));
    }
}
