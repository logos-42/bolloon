//! HTTP API 服务（axum）— 学 hushforge 布局: 三栏网格 + 单页 index.html
//!
//! 本轮新增（Rust 原生版补齐）:
//! - DID 身份持久化 (`~/.bolloon/rust/identity.json`, 0600)
//! - 群聊端点 (OrbitDB events store: 内容寻址 + 落盘 + 可复制)
//! - 任务公告板端点 (`bolloon-task/1`, 签名 publish/claim)
//! - 记忆端点 (importance/decay, 快照落盘)
//! - 会话仅追加 JSONL 落盘 (`~/.bolloon/rust/sessions/`)

use std::sync::Arc;

use axum::{
    Router,
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Json},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use bolloon_agent::clarity::{ClaritySummary, clarity_of};
use bolloon_agent::deliberation::{ElectionMode, MemberRole};
use bolloon_agent::judgment::JudgmentStore;
use bolloon_agent::memory_db::MemoryDb;
use bolloon_agent::world::OpportunityStream;
use bolloon_agent::{MemoryLayer, MemoryStore, TaskBoard};
use bolloon_llm::{ChatMessage, GenerateParams, LlmRuntime, ProviderConfig};
use bolloon_p2p::{
    GroupAcl, GroupOrbitHub, KeyPair, make_invite_link, pubkey_of_did, verify_invite_link,
};
use bolloon_x402::{
    direct_payment::{DirectPaymentConfig, PaymentClaim, RpcObservation, verify_direct_payment},
    paid_info::{PaidInfoItem, compute_content_hash},
};
use std::io::Read;

/// rust 原生版数据目录 — **单一真源** (CLI/Web/App/SDK 同一口径: BolloonHome)
pub fn data_dir() -> std::path::PathBuf {
    bolloon_agent::home::BolloonHome::resolve()
        .root()
        .to_path_buf()
}

/// 完全访问开关的落盘位置（与其它小型运行态同目录: `~/.bolloon/rust/permission.json`）。
fn full_access_path() -> std::path::PathBuf {
    data_dir().join("permission.json")
}

/// 读完全访问开关。**缺文件 / 坏文件 ⇒ 默认开**（leo 2026-10-31: 默认给到，不要每次重开）。
fn load_full_access() -> bool {
    std::fs::read_to_string(full_access_path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("full_access").and_then(|b| b.as_bool()))
        .unwrap_or(true)
}

/// 落盘（0600 + tmp + 原子 rename，与其它状态文件同口径）。写失败只记日志，不改内存事实。
pub(crate) fn save_full_access(on: bool) {
    let p = full_access_path();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::json!({ "full_access": on }).to_string()).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(e) = std::fs::rename(&tmp, &p) {
            tracing::warn!("permission.json 落盘失败: {e}");
        }
    }
}

/// cron/心跳运行统计 (看得见"在跳"：tick 数、到期数、剔除数)
#[derive(Debug, Default, Clone)]
pub struct CronStats {
    pub ticks: u64,
    pub last_tick_ms: u64,
    pub due_last: usize,
    pub swept_last: usize,
    /// 最近一轮"门户主动维护"成功发布的智能体数 (bug 11)
    pub portal_ok_last: usize,
    /// 最近一轮"世界主动补能力"自动入库的 skills 数
    pub skills_authored_last: usize,
    /// 最近一轮"世界卡片持续更新"刷新的卡片数
    pub world_watch_last: usize,
    /// 最近一轮"空闲主动性"的判定结果 (act / user_active / too_soon)
    pub idle_verdict_last: String,
    /// 最近一轮空闲主动性自动入库的 skills 数
    pub initiative_skills_last: usize,
    /// 最近一轮空闲主动性按**自己的信念**挑出的下一步 (目标 id: 动作; 空 = 没有活着的目标)
    pub initiative_goal_last: String,
    /// 最近一轮自我设计的结果 (信念+1 目标+2 …; 空 = 这轮没到自省时间或失败)
    pub initiative_reflection_last: String,
    /// 最近一次主动提议对应的待办动作原文 (A1: 用户回"不用做"时按它撤待办; 空 = 没提议过)
    pub initiative_action_last: String,
}

/// 服务状态（从上层注入）
#[derive(Clone)]
pub struct AppState {
    /// 模型运行时 — **可热替换**: 用户在 UI 里改 provider/key 后重建 (Arc 快照, 不持锁过 await)
    pub llm: Arc<std::sync::RwLock<Arc<LlmRuntime>>>,
    pub sessions: Arc<Mutex<Vec<SessionMeta>>>,
    pub messages: Arc<Mutex<Vec<ChatMessageView>>>,
    pub identity: Arc<KeyPair>,
    /// 跨节点公共池视图缓存（node did → 最近一次验签通过的快照）；拉取式，不 gossip
    pub pool_peers: Arc<Mutex<std::collections::BTreeMap<String, PoolPeer>>>,
    pub groups: Arc<GroupOrbitHub>,
    pub tasks: Arc<Mutex<TaskBoard>>,
    pub memory: Arc<Mutex<MemoryStore>>,
    pub judgments: Arc<Mutex<JudgmentStore>>,
    pub world: Arc<Mutex<OpportunityStream>>,
    /// x402 付费信息店 (item 元数据 + 内容本体; 内容只在付款后交付)
    pub paid_info: Arc<Mutex<std::collections::HashMap<String, (PaidInfoItem, String)>>>,
    /// 直付台账 (txHash 去重)
    pub x402_used_txs: Arc<Mutex<std::collections::HashSet<String>>>,
    /// 轻量 SQL 记忆库 (SQLite 单文件; 与 CLI 同一路径)
    pub memory_db: Arc<Mutex<MemoryDb>>,
    /// 完全访问权限开关 (UI 可随时开/取消; 默认关 = 走 permission 门)
    pub full_access: Arc<std::sync::atomic::AtomicBool>,
    /// 统一调度层: 双核分工 + 三模式事件面 (Kernel 管机制, Harness 管实现)
    pub kernel: crate::kernel_bus::SharedKernel,
    /// 群聊/商议的"谁正在想"运行时 (内存态; 见 room_bus)
    pub room_bus: Arc<crate::room_bus::RoomBus>,
    /// 路由开关 + 账本 (2026-11-06: 阶段0/1 影子→真路由)
    pub router: Arc<crate::router::RouterSwitch>,
    /// 定时任务调度 (2026-11-04 bug 7: 以前 web 进程里 0 实例化、0 tick, 能力等于不存在)
    pub cron: Arc<Mutex<bolloon_kernel::cron::CronScheduler>>,
    /// 心跳注册表 (谁活着 / 谁正在想; 过期剔除)
    pub heartbeats: Arc<Mutex<bolloon_agent::heartbeat::HeartbeatRegistry>>,
    /// cron 运行统计 (tick 数 / 到期数 / 剔除数) — 「心跳有没有在跳」要看得见
    pub cron_stats: Arc<Mutex<CronStats>>,
    /// 每会话一轮对话的运行态 (流光阶段 / 停止 / 刷新续看; 见 native::ChatRuns)
    pub chat_runs: Arc<crate::native::ChatRuns>,
    /// 更新安装互斥 (两个请求同时替换同一二进制会把自己装残)
    pub updating: Arc<std::sync::atomic::AtomicBool>,
    /// Forge 兼容层状态 (agents/sessions/profile/settings/auth 队列)
    pub forge: Arc<Mutex<crate::native::NativeState>>,
    /// 群内商议中枢 (按 group_id 分群; 运行态, 不持久化): 推选 / 控麦 / 并发去重 / 命令门禁
    pub deliberation: Arc<
        Mutex<std::collections::HashMap<String, Arc<bolloon_agent::deliberation::DeliberationHub>>>,
    >,
    /// 项目 skills 注册表 (经验提炼后升级到这里; 做梦机制用)
    pub skills: Arc<Mutex<bolloon_agent::skills_runtime::SkillEvolver>>,
    /// 用户最近一次说话的时刻 (Unix ms; 0 = 还没有记录) —— 主动性空闲判定
    pub last_user_ms: Arc<std::sync::atomic::AtomicU64>,
    /// 最近一次**主动出手**的时刻 (Unix ms; 0 = 还没出手过) —— 防刷屏的最小间隔
    pub last_initiative_ms: Arc<std::sync::atomic::AtomicU64>,
    pub session_store: Arc<bolloon_agent::SessionStore>,
    pub version: &'static str,
    /// QUIC 端对端直连传输 (feature 门控; 默认启用): 好友对话的直连底座, 不经 HTTP 中继
    #[cfg(feature = "quic-transport")]
    pub quic: Option<Arc<bolloon_p2p::quic_transport::QuicTransport>>,
    /// scratch 子系统执行端口 (宿主注入真执行器; 默认 noop)
    pub script_run: bolloon_agent::scratch::ScriptRunPort,
    /// 受治理动态配置管理器 (A/B/C 类动态配置 + 审计/回滚; 重启恢复)
    pub config: std::sync::Arc<bolloon_config::ConfigManager>,
    /// LLM 调用健康计数 (真实测量: 供配置优化闭环当可信指标源; 进程内共享一份)
    pub llm_health: std::sync::Arc<bolloon_agent::kernel_loop::LlmHealth>,
    /// 旁路经济层 (默认关闭; 配置加载后才真正构造 — 见 `serve_on`)
    pub econ: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<bolloon_econ::ShadowEconomy>>>,
}

impl AppState {
    pub fn new(llm: LlmRuntime) -> Self {
        let dir = data_dir();
        let identity = Arc::new(load_or_create_identity(&dir));
        let memory = Arc::new(Mutex::new(load_memory(&dir)));
        let session_store = Arc::new(bolloon_agent::SessionStore::new(
            dir.join("sessions").join("default.jsonl"),
        ));
        // 任务公告板与 CLI 共用同一份落盘 (跨进程 dup/claim 判定同源)
        let tasks = Arc::new(Mutex::new(bolloon_agent::TaskBoard::load_json(
            &dir.join("task-board.json"),
        )));
        // 启动时恢复历史会话消息 (恢复不带任何权限 — 仅消息)
        let restored = session_store
            .load()
            .map(|(events, _)| {
                bolloon_agent::SessionStore::messages_of(&events)
                    .into_iter()
                    .map(|(role, content)| ChatMessageView {
                        role,
                        content,
                        name: None,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let st = Self {
            llm: Arc::new(std::sync::RwLock::new(Arc::new(llm))),
            sessions: Arc::new(Mutex::new(vec![])),
            messages: Arc::new(Mutex::new(restored)),
            identity,
            pool_peers: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            groups: Arc::new(GroupOrbitHub::new(dir.join("orbitdb"))),
            tasks,
            memory,
            // 2026-11-04 (bug 10): 判断力以前每次都从空库开始 (new() + 不落盘) ⇒ 注入门永远是空。
            // 现在启动即从盘上装载, 演化后落盘 ⇒ "过去的经验"真的会被下一轮读到。
            judgments: Arc::new(Mutex::new(JudgmentStore::load_json(
                &dir.join("judgments.json"),
            ))),
            world: Arc::new(Mutex::new(OpportunityStream::new())),
            paid_info: Arc::new(Mutex::new(std::collections::HashMap::new())),
            x402_used_txs: Arc::new(Mutex::new(std::collections::HashSet::new())),
            memory_db: Arc::new(Mutex::new(
                MemoryDb::open(dir.join("memory.db").to_str().unwrap_or("memory.db"))
                    .unwrap_or_else(|_| MemoryDb::open(":memory:").expect("内存库")),
            )),
            full_access: Arc::new(std::sync::atomic::AtomicBool::new(
                // 2026-10-31 (leo): 默认给到 —— 开关默认开, 且记住上次的选择。
                load_full_access(),
            )),
            room_bus: Arc::new(crate::room_bus::RoomBus::default()),
            router: crate::router::RouterSwitch::new(),
            cron: Arc::new(Mutex::new(bolloon_kernel::cron::CronScheduler::new())),
            heartbeats: Arc::new(Mutex::new(
                bolloon_agent::heartbeat::HeartbeatRegistry::new(),
            )),
            cron_stats: Arc::new(Mutex::new(CronStats::default())),
            chat_runs: Arc::new(crate::native::ChatRuns::default()),
            kernel: Arc::new(tokio::sync::Mutex::new(
                crate::kernel_bus::UnifiedKernel::default(),
            )),
            updating: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            forge: Arc::new(Mutex::new(crate::native::NativeState::load(&dir))),
            deliberation: Arc::new(Mutex::new(std::collections::HashMap::new())),
            skills: {
                // 启动就载入磁盘注册表 (学过的技能跨进程复用)
                // + 内置「Shell 直接操作」速查: 播种进运行时库, read_skill 随时可读全文。
                let path = dir.join("skills.json");
                let mut ev = bolloon_agent::skills_runtime::SkillEvolver::load_json(&path);
                use bolloon_agent::skills_runtime::{
                    SHELL_DIRECT_BODY, SHELL_DIRECT_DESC, SHELL_DIRECT_NAME,
                };
                if ev.registry.read_skill(SHELL_DIRECT_NAME).is_none() {
                    let now = chrono::Utc::now().timestamp_millis() as u64;
                    if ev
                        .registry
                        .register(SHELL_DIRECT_NAME, SHELL_DIRECT_DESC, SHELL_DIRECT_BODY, now)
                        .is_ok()
                    {
                        let _ = ev.save_json(&path);
                    }
                }
                Arc::new(Mutex::new(ev))
            },
            // 启动时刻 ≠ 0: `initiative::decide` 把 0 当"没记录过用户活动 ⇒ 不动",
            // 初值给 0 会让空闲主动性在进程启动后**永远**不触发 (功能等于死)。
            // 按启动时刻起算: 静默满 idle_after_ms 才出手, 无人值守场景才真的跑得起来。
            last_user_ms: Arc::new(std::sync::atomic::AtomicU64::new(
                chrono::Utc::now().timestamp_millis().max(0) as u64,
            )),
            last_initiative_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            session_store,
            // 2026-11-04: 以前写死 "0.6.10" ⇒ App 0.7.9 上界面还显示 0.6.10。
            // 现在: App 壳启动时用 BOLLOON_APP_VERSION 注入自己的版本 (0.7.9),
            //       裸 web/CLI 退回 crate 版本 (workspace = npm 版本, 当前 0.7.6)。
            // 字段是 &'static str ⇒ 启动时一次性 leak（进程生命周期内只此一处，安全）。
            version: Box::leak(
                std::env::var("BOLLOON_APP_VERSION")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
                    .into_boxed_str(),
            ),
            #[cfg(feature = "quic-transport")]
            quic: None,
            script_run: bolloon_agent::scratch::ScriptRunPort::noop(),
            // 受治理配置: 默认 (文件加载在 serve_on 异步完成, 此处先建空管理器)
            config: std::sync::Arc::new(bolloon_config::ConfigManager::new(Some(
                data_dir().join("config.json"),
            ))),
            llm_health: std::sync::Arc::new(bolloon_agent::kernel_loop::LlmHealth::default()),
            econ: std::sync::Arc::new(std::sync::OnceLock::new()),
        };

        // 启动补种 (2026-10-30): default.jsonl 恢复出来的消息, 若侧栏会话全空,
        // 塞进最近一个会话 —— 否则界面看到"有会话、没记录"。
        if let (Ok(msgs), Ok(mut fs)) = (st.messages.try_lock(), st.forge.try_lock()) {
            if !msgs.is_empty() && fs.sessions.iter().all(|s| s.messages.is_empty()) {
                if let Some(last) = fs.sessions.last_mut() {
                    last.messages = msgs
                        .iter()
                        .map(|m| crate::native::UiMessage {
                            role: m.role.clone(),
                            text: m.content.clone(),
                            images: vec![],
                            time: String::new(),
                            streaming: false,
                            stages: vec![],
                        })
                        .collect();
                    if last.title == "新对话" {
                        last.title = msgs
                            .iter()
                            .find(|m| m.role == "user")
                            .map(|m| m.content.chars().take(18).collect::<String>())
                            .unwrap_or_else(|| "历史对话".into());
                    }
                }
                fs.save(&dir);
            }
        }
        st
    }

    /// 取当前 runtime 快照（Arc 克隆，不持锁过 await）
    pub fn llm_snapshot(&self) -> Arc<LlmRuntime> {
        self.llm.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 配置/选择变了 → 重建 runtime（只装**能解析**的家：有 key 或本机服务）
    pub async fn reload_llm(&self) {
        let mut cfg = bolloon_llm::config_store::load();
        {
            // UI 里选中的 provider/model 也参与解析（不落盘，只影响本次 runtime）
            let fs = self.forge.lock().await;
            let p = fs.settings.provider.trim().to_string();
            let m = fs.settings.model.trim().to_string();
            if !p.is_empty() {
                bolloon_llm::config_store::apply_provider(
                    &mut cfg,
                    &p,
                    None,
                    None,
                    if m.is_empty() { None } else { Some(m.as_str()) },
                );
            }
        }
        let mut rt = LlmRuntime::from_config(&cfg, 2);
        // 环境变量兜底（BOLLOON_API_KEY/BASE_URL/MODEL 三件套仍然有效）
        if let Ok(key) = std::env::var("BOLLOON_API_KEY") {
            if !key.trim().is_empty() {
                rt.add_provider(ProviderConfig {
                    id: "env".into(),
                    base_url: std::env::var("BOLLOON_BASE_URL")
                        .unwrap_or_else(|_| "https://api.minimaxi.com/v1".to_string()),
                    api_key: Some(key),
                    default_model: std::env::var("BOLLOON_MODEL")
                        .unwrap_or_else(|_| "deepseek-chat".to_string()),
                });
            }
        }
        *self.llm.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(rt);
    }
}

/// 加载或创建 DID 身份 (seed hex 落盘 0600)
fn load_or_create_identity(dir: &std::path::Path) -> KeyPair {
    let path = dir.join("identity.json");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(hex_seed) = v["seed_hex"].as_str() {
                if let Ok(seed) = hex::decode(hex_seed) {
                    if seed.len() == 32 {
                        let mut s = [0u8; 32];
                        s.copy_from_slice(&seed);
                        let kp = KeyPair::from_seed(&s);
                        tracing::info!("DID 身份已加载: {}", kp.did);
                        return kp;
                    }
                }
            }
        }
        tracing::warn!("identity.json 损坏, 重新生成 (旧 DID 作废)");
    }
    let kp = KeyPair::generate();
    let _ = std::fs::create_dir_all(dir);
    let body = serde_json::json!({
        "did": kp.did.as_str(),
        "seed_hex": hex::encode(kp_seed(&kp)),
    });
    if std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    tracing::info!("DID 身份已创建: {}", kp.did);
    kp
}

/// 从 KeyPair 取种子 (ed25519-dalek: SigningKey bytes 即种子)
fn kp_seed(kp: &KeyPair) -> [u8; 32] {
    kp.secret_bytes()
}

/// 记忆快照落盘路径
fn memory_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("memory.json")
}

fn load_memory(dir: &std::path::Path) -> MemoryStore {
    match std::fs::read_to_string(memory_path(dir)) {
        Ok(raw) => match serde_json::from_str::<Vec<bolloon_agent::MemoryEntry>>(&raw) {
            Ok(entries) => {
                tracing::info!("记忆已恢复: {} 条", entries.len());
                MemoryStore::from_snapshot(entries)
            }
            Err(e) => {
                tracing::warn!("memory.json 解析失败, 从空记忆开始: {e}");
                MemoryStore::new()
            }
        },
        Err(_) => MemoryStore::new(),
    }
}

fn save_memory(dir: &std::path::Path, store: &MemoryStore) {
    if let Ok(raw) = serde_json::to_string_pretty(store.snapshot()) {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(memory_path(dir), raw);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    pub agent: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessageView {
    pub role: String,
    pub content: String,
    /// 说话者名字（智能体名）。None = 用户本人或未知；前端不要再用 "AI" 占位
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Deserialize)]
struct SendRequest {
    text: String,
    session_id: Option<String>,
}

#[derive(Serialize)]
struct SendResponse {
    session_id: String,
    reply: String,
}

/// 路由表 (serve 与测试共用; 端口绑定与路由分离)
pub fn app(state: AppState) -> Router {
    // 某些 feature 组合下后续没有对 router 的再赋值；保留 mut 以兼容所有组合。
    #[allow(unused_mut)]
    let mut router = Router::new()
        .route("/", get(index))
        // 手机端独立页面（路径式，避免 Tauri dev 代理丢 query）
        .route("/mobile", get(mobile_index))
        // 原生 UI 数据面 (前端 index.html 期望的形状: agents/sessions/profile/settings/update)
        .route("/api/bootstrap", get(crate::native::bootstrap_native))
        .route("/api/version", get(crate::native::version))
        .route("/api/update/log", get(crate::native::update_log))
        .route("/api/models", get(crate::native::models))
        // 200+ provider: 全量列表 / 选一家 / 真连一次
        .route("/api/models/providers", get(providers))
        .route("/api/models/options", get(crate::native::models_options))
        .route("/api/models/select", post(crate::native::models_select))
        .route("/api/models/test", post(crate::native::models_test))
        .route(
            "/api/sessions",
            get(sessions).post(crate::native::create_session),
        )
        // 用户当前选中哪个智能体/会话 (持久化; 修「切智能体跳回第一个」)
        .route("/api/active", post(crate::native::set_active))
        .route("/api/sessions/branch", post(crate::native::branch_session))
        .route("/api/sessions/sub", post(crate::native::create_sub_session))
        .route("/api/sessions/update", post(crate::native::update_session))
        // 工作区目录项目 (2027-01-02): 选择项目 / 增 / 删
        .route("/api/projects", get(crate::native::list_projects).post(crate::native::add_project))
        .route("/api/projects/select", post(crate::native::select_project))
        .route("/api/projects/delete", post(crate::native::delete_project))
        // 图标: 以前**没有任何 /icons 路由** ⇒ `<img src="/icons/icon.png">` 一律 404,
        // 左上角 logo / 头像兜底图全都不显示。内嵌字节 (Tauri 壳只带二进制, 不能靠磁盘路径)。
        .route("/icons/{name}", get(icon_file))
        .route("/favicon.ico", get(favicon))
        // 确定性头像: 稳定 ID → 同一张图 (hashavatar 本地生成; 旧版是"人人同脸"的渐变 SVG)
        .route("/api/avatars", get(avatar_families))
        .route("/api/avatar/{seed}", get(avatar_svg))
        .route("/api/sessions/delete", post(crate::native::delete_session))
        .route(
            "/api/sessions/truncate",
            post(crate::native::truncate_session),
        )
        .route("/api/sessions/share", post(crate::native::share_session))
        // 分享快照取回 (链接真能打开, 不是死链)
        .route("/api/share/{token}", get(crate::native::share_json))
        .route("/share/{token}", get(crate::native::share_page))
        .route("/api/agents", post(crate::native::create_agent))
        // 同机同伴感知 (2026-12-31): 名册 + 最近活动 — 侧栏在场点 / 同伴动态 / TUI dashboard
        .route("/api/agents/awareness", get(crate::native::agents_awareness))
        .route("/api/agents/events", get(crate::native::agents_events))
        // 连接与工具面板 (2026-12-31): 内置工具清单 + MCP 配置 (看与配, 门禁仍在 Harness)
        .route("/api/agent/tools", get(crate::native::agent_tools))
        .route("/api/agent/mcp", get(crate::native::agent_mcp_list))
        .route("/api/agent/mcp", post(crate::native::agent_mcp_add))
        // 例行任务 (2026-12-31): 持久化 routines.json, 调度复用 kernel CronScheduler
        .route("/api/routines", get(crate::native::routines_list))
        .route("/api/routines", post(crate::native::routines_add))
        .route("/api/routines/update", post(crate::native::routines_update))
        .route("/api/routines/delete", post(crate::native::routines_delete))
        // 智能体侧栏拖拽排序 (2026-12-31)
        .route("/api/agents/order", get(crate::native::get_agent_order))
        .route("/api/agents/order", post(crate::native::set_agent_order))
        .route("/api/agents/update", post(crate::native::update_agent))
        .route("/api/agents/delete", post(crate::native::delete_agent))
        .route("/api/agents/share", post(crate::native::share_agent))
        .route("/api/agents/ping", post(crate::native::set_agent_ping))
        // 置顶(固定) = 排最前 + 立刻 ping 一次 (不是 cron 间隔)
        .route("/api/agents/pin", post(crate::native::pin_agent))
        // 智能体档案（DID 缩写 + soul 介绍 + 功能简介），眼镜端详情页用
        .route(
            "/api/agents/{id}/profile",
            get(crate::native::agent_profile),
        )
        .route(
            "/api/agents/{id}/ownership",
            get(crate::native::agent_ownership),
        )
        .route(
            "/api/wallet/authorize",
            post(crate::native::authorize_wallet),
        )
        // 眼镜端钱包视图: 地址 + 链上余额（真实 RPC）
        .route("/api/wallet", get(crate::wallet::wallet))
        // ── 充值 / 按量扣费 (2026-10-30) ──────────────────────────────
        // 收费口径: 先充值 (USDC/支付宝/微信/PayPal, 人工核销) → 余额 → 按量扣减。
        // 未核销的充值只进 pending, 不计入余额; confirm 只在本机做 (收款人本人核对到账)。
        // 菜单栏角标: 待处理好友请求 + 待核销充值
        .route("/api/notify/count", get(crate::native::notify_count))
        .route("/api/pay/info", get(crate::pay::pay_info))
        // 只卖两款 (DeepSeek V4.1 Flash / V4 Pro), 单价 + 用户等级从这里读
        .route("/api/pay/pricing", get(crate::pay::pay_pricing))
        // 给特定用户定等级/配额 (本机管理, 收款人本人操作)
        .route("/api/pay/user", post(crate::pay::pay_set_user))
        // 收款人手动入账 (给某个 DID 开额度 = 开权限) + 所有账户余额总览
        // 智能体钱包: 创建本地钱包 (自建不限) / 绑定已有地址 (上限 20) / 列表 / 解绑
        // 智能体自查: 自己的 DID / persona / memory / workspace 路径
        .route("/api/agents/{id}/paths", get(crate::native::agent_paths))
        .route(
            "/api/agents/{id}/wallets",
            get(crate::agent_wallet::list_wallets),
        )
        .route(
            "/api/agents/{id}/wallets/create",
            post(crate::agent_wallet::create_wallet),
        )
        .route(
            "/api/agents/{id}/wallets/bind",
            post(crate::agent_wallet::bind_wallet),
        )
        .route(
            "/api/agents/{id}/wallets/remove",
            post(crate::agent_wallet::remove_wallet),
        )
        // 2026-11-15: 个人代币 + DID 真人验证（未通过真人验证不许发币）
        .route("/api/identity/pair-code", post(crate::identity_pair::pair_code))
        .route("/api/identity/pair", post(crate::identity_pair::pair))
        .route("/api/identity/check", get(crate::identity_pair::check))
        .route("/api/verify/status", get(crate::verify::status))
        .route("/api/verify/face", post(crate::verify::face_capture))
        .route("/api/verify/face/confirm", post(crate::verify::face_confirm))
        .route("/api/verify/attest", post(crate::verify::attest))
        .route("/api/verify/personhood", post(crate::verify::personhood))
        .route("/api/tokens", get(crate::personal_token::list))
        .route("/api/tokens/prepare", post(crate::personal_token::prepare))
        .route("/api/tokens/confirm", post(crate::personal_token::confirm))
        // 2026-11-15: 发现/导入链上代币 + 钱包本地加密/跨设备共享
        .route("/api/tokens/import", post(crate::personal_token::import))
        // 2026-11-15: 插件栏（智能体自生成技能 + 分享/导入插件）
        .route("/api/plugins", get(crate::plugins::list))
        .route("/api/plugins/create", post(crate::plugins::create))
        .route("/api/plugins/share", get(crate::plugins::share))
        .route("/api/plugins/import", post(crate::plugins::import))
        .route("/api/plugins/remove", post(crate::plugins::remove))
        .route("/api/plugins/enable", post(crate::plugins::set_enabled))
        .route(
            "/api/wallet/status",
            get(crate::personal_token::wallet_status),
        )
        .route(
            "/api/wallet/setup",
            post(crate::personal_token::wallet_setup),
        )
        .route(
            "/api/wallet/unlock",
            post(crate::personal_token::wallet_unlock),
        )
        .route("/api/wallet/lock", post(crate::personal_token::wallet_lock))
        .route(
            "/api/wallet/backup",
            get(crate::personal_token::wallet_backup),
        )
        .route(
            "/api/wallet/share",
            get(crate::personal_token::wallet_share),
        )
        .route(
            "/api/wallet/restore",
            post(crate::personal_token::wallet_restore),
        )
        .route(
            "/api/wallet/adopt",
            post(crate::personal_token::wallet_adopt),
        )
        .route(
            "/api/wallet/accept-share",
            post(crate::personal_token::wallet_accept_share),
        )
        .route("/api/wallet/push", post(crate::personal_token::wallet_push))
        .route("/api/pay/credit", post(crate::pay::pay_credit))
        .route("/api/pay/accounts", get(crate::pay::pay_accounts))
        // 收款码图片 (支付宝/微信), 只读 pay 目录
        .route("/api/pay/qr/{name}", get(crate::pay::pay_qr))
        // 今日用量汇总 + 余额提醒阈值; 以及你自己的 DeepSeek 账户余额 (服务端 key)
        .route("/api/pay/summary", get(crate::pay::pay_summary))
        .route("/api/pay/upstream", get(crate::pay::pay_upstream))
        .route("/api/pay/claim", post(crate::pay::pay_claim))
        // 收款人节点: 收跨机充值申报 (DID 签名验过才落 pending)
        .route(
            "/api/pay/claim/inbound",
            post(crate::pay::pay_claim_inbound),
        )
        .route("/api/pay/confirm", post(crate::pay::pay_confirm))
        .route("/api/phone/bind", post(crate::native::bind_phone))
        .route("/api/phone", get(crate::native::phone_status))
        // 手机号登录 = 挑战-应答 + 公钥验签 (证明手机号与 DID 同一个身份; 不是短信登录)
        .route("/api/phone/challenge", post(crate::native::phone_challenge))
        .route("/api/phone/login", post(crate::native::phone_login))
        .route("/api/profile", post(crate::native::set_profile))
        .route("/api/settings", post(crate::native::set_settings))
        // 统一偏好（系统与通知 / 更新与网络 / 连接 / 浏览器 / 快捷键）
        .route(
            "/api/preferences",
            get(crate::preferences::get).post(crate::preferences::post),
        )
        .route("/api/system/notify/config", get(crate::system_notify::config))
        .route(
            "/api/system/notify/emit",
            post(crate::system_notify::emit),
        )
        .route("/api/system/notify/test", post(crate::system_notify::test))
        .route("/api/system/notify/popup", get(crate::system_notify::popup_pull))
        // 更新与网络：技能/插件自动更新 + 代理直连
        .route("/api/updates/status", get(crate::auto_update::status))
        .route("/api/updates/check", post(crate::auto_update::check))
        .route("/api/network/proxy", get(crate::net_proxy::get))
        .route("/api/network/proxy/probe", post(crate::net_proxy::probe_endpoint))
        // 多远程连接 + 浏览器与数据
        .route("/api/remote/connections", get(crate::remote_connections::get).post(crate::remote_connections::save_conn))
        .route("/api/remote/connections/remove", post(crate::remote_connections::remove))
        .route("/api/remote/connections/test", post(crate::remote_connections::test))
        .route("/api/remote/connections/open", post(crate::remote_connections::open))
        .route("/api/browser/list", get(crate::browser_data::list_browsers))
        .route("/api/browser/open", post(crate::browser_data::open_url_endpoint))
        .route("/api/browser/extensions", get(crate::browser_data::extensions))
        .route("/api/browser/extensions/backup", post(crate::browser_data::extensions_backup))
        .route("/api/data/export", post(crate::browser_data::export))
        .route("/api/data/exports", get(crate::browser_data::list_exports))
        .route("/api/data/download", get(crate::browser_data::download))
        .route("/api/data/import", post(crate::browser_data::import))
        .route("/api/data/migrate", post(crate::browser_data::migrate))
        .route("/api/chat", post(crate::native::chat))
        // 眼镜端语音: POST 原始 WAV → 本机 whisper 转文本
        .route("/api/asr", post(crate::asr::asr))
        .route("/api/tts", post(crate::tts::tts))
        .route("/api/tts/providers", get(crate::tts::providers))
        // 语音操控智能体 (2027-01-01): 语音 → ASR → 声纹门禁 → 工具循环 → TTS
        .route("/api/voice/agent", post(crate::voice_agent::voice_agent))
        .route("/api/voiceprint/enroll", post(crate::voice_agent::voiceprint_enroll))
        .route("/api/voiceprint/list", get(crate::voice_agent::voiceprint_list))
        .route("/api/voiceprint/remove", post(crate::voice_agent::voiceprint_remove))
        .route("/api/voiceprint/ungrant", post(crate::voice_agent::voiceprint_ungrant))
        // 眼镜最小化后的实时意图 → OrbitDB(intent-stream) → 群聊 prompt
        .route("/api/intent/observe", post(crate::native::intent_observe))
        .route("/api/identity/env", get(crate::native::identity_env))
        .route("/api/turns", get(crate::native::turns))
        // 眼镜扫码登录：电脑/手机出码，眼镜扫 → 令牌（也可以在 /login 输 6 位码授权）
        .route("/login", get(crate::qr_login::login_page))
        .route("/api/auth/qr/issue", post(crate::qr_login::qr_issue))
        .route("/api/auth/qr/svg", get(crate::qr_login::qr_svg))
        .route("/api/auth/qr/approve", post(crate::qr_login::qr_approve))
        .route("/api/auth/qr/scan", post(crate::qr_login::qr_scan))
        .route("/api/auth/qr/claim", post(crate::qr_login::qr_claim))
        .route("/api/auth/qr/status", get(crate::qr_login::qr_status))
        .route("/api/auth/device-code", get(crate::qr_login::device_code))
        .route("/api/auth/session", get(crate::qr_login::session_check))
        // 判断力/意图自动存档（电脑总账 + 智能体侧账）
        .route("/api/archive", post(crate::archive::archive))
        .route("/api/archive/summary", get(crate::archive::summary))
        // 眼镜端「扫一眼」: POST 图片 → 离线 OCR + 意图匹配
        .route("/api/vision", post(crate::vision::vision))
        .route("/api/chat/stream", post(crate::native::chat_stream))
        .route("/api/chat/status", get(crate::native::chat_status))
        .route("/api/chat/stop", post(crate::native::chat_stop))
        // 群聊 room 面板 (内部商议)
        .route("/api/room", get(crate::native::room))
        .route("/api/room/new", post(crate::native::room_new))
        .route("/api/room/start", post(crate::native::room_start))
        .route("/api/room/stop", post(crate::native::room_stop))
        .route("/api/room/close", post(crate::native::room_close))
        .route("/api/room/guide", post(crate::native::room_guide))
        // clarity 授权队列 (workspace 外路径: 仅一次/本项目/完全访问/拒绝)
        .route("/api/auth/requests", get(crate::native::auth_requests))
        // 一次性授权库（工具/命令/二进制/路径）—— 三平台同一套
        .route(
            "/api/grants",
            get(crate::native::grants_get).post(crate::native::grants_add),
        )
        .route("/api/grants/revoke", post(crate::native::grants_revoke))
        .route("/api/auth/request", post(crate::native::auth_request))
        .route("/api/auth/decide", post(crate::native::auth_decide))
        // 自动更新 (前端 updateBtn)
        .route("/api/update", get(crate::native::update))
        .route("/api/update/apply", post(crate::native::update_apply))
        // 世界模式 (意图 / 机会流 / 校准环 / 信箱 — 对齐 TS routes-world)
        .route(
            "/api/intents",
            get(crate::native::list_intents).post(crate::native::add_intent),
        )
        .route("/api/intents/remove", post(crate::native::remove_intent))
        .route("/api/opportunities", get(crate::native::list_opportunities))
        .route(
            "/api/opportunities/{id}/ignore",
            post(crate::native::ignore_opportunity),
        )
        // 世界卡片菜单: 置顶 / 持续更新 (cron 每 30 分钟抓一次)
        .route(
            "/api/opportunities/{id}/pin",
            post(crate::native::pin_opportunity),
        )
        .route(
            "/api/opportunities/{id}/watch",
            post(crate::native::watch_opportunity),
        )
        .route(
            "/api/opportunities/{id}/accept",
            post(crate::native::accept_opportunity),
        )
        .route("/api/world/profile", get(crate::native::world_profile))
        .route("/api/world/watch", get(crate::native::world_watch))
        .route(
            "/api/world/inbox",
            get(crate::native::world_inbox).post(crate::native::world_inbox_post),
        )
        // 意图交付面: 分类 → 差距检测 → 交付物卡片 (回应的是卡片集合, 不是聊天)
        .route("/api/world/fulfill", post(crate::native::world_fulfill))
        // 交互沉淀 (任何点击 → 记忆/判断力/工作流/信念) + 媒体/gap 资产卡片
        .route("/api/trace", post(crate::world_interact::trace_click))
        .route(
            "/api/trace/recent",
            get(crate::world_interact::trace_recent),
        )
        .route("/api/context", get(crate::world_interact::context_view))
        // 贡献记录 / 善意积分 / 求助意图卡片 (非货币化合作)
        .route(
            "/api/contribution/record",
            post(crate::contribution::record),
        )
        .route("/api/contribution/ledger", get(crate::contribution::ledger))
        .route(
            "/api/contribution/anchor",
            post(crate::contribution::anchor),
        )
        .route(
            "/api/world/cards/help",
            post(crate::contribution::help_card),
        )
        // 跨机可验证贡献: 签名信封 / 独立验签 / 对端收件箱 / 公告 / 已验列表
        .route("/api/contribution/proof", get(crate::contribution::proof))
        .route(
            "/api/contribution/verify",
            post(crate::contribution::verify),
        )
        .route("/api/contribution/inbox", post(crate::contribution::inbox))
        .route(
            "/api/contribution/announce",
            post(crate::contribution::announce),
        )
        .route("/api/contribution/peers", get(crate::contribution::peers))
        .route(
            "/api/contribution/balance",
            get(crate::contribution::balance),
        )
        .route("/api/contribution/spend", post(crate::contribution::spend))
        .route(
            "/api/world/cards/media",
            post(crate::world_interact::media_card),
        )
        .route(
            "/api/world/cards/from-gap",
            post(crate::world_interact::gap_asset_card),
        )
        // 付费卡片: 智能体发布 (x402) + 报价 + 确认
        .route(
            "/api/agents/{id}/cards/paid",
            post(crate::native::agent_card_paid),
        )
        .route("/api/world/pay", post(crate::native::world_pay_quote))
        .route(
            "/api/world/pay/confirm",
            post(crate::native::world_pay_confirm),
        )
        // x402 买方 (应用内付款): 报价 → 多 RPC 读链 → 卖方验链交付 → 订单落盘
        .route("/api/x402/buy/quote", post(crate::x402_buy::buy_quote))
        .route("/api/x402/buy/pay", post(crate::x402_buy::buy_pay))
        .route("/api/x402/orders", get(crate::x402_buy::buy_orders))
        .route("/api/world/stats", get(crate::native::world_stats))
        // 世界卡片跨机投递 (对齐 TS routes-world: cards / push / protocol)
        .route("/api/world/cards", get(crate::native::world_cards))
        .route(
            "/api/world/cards/push",
            post(crate::native::world_cards_push),
        )
        .route(
            "/api/world/cards/share",
            post(crate::native::world_cards_share),
        )
        .route(
            "/api/world/cards/protocol",
            get(crate::native::world_cards_protocol),
        )
        // 人类目录 (手机号/邮箱盲化 + 跨机查询 + 跨机加好友)
        .route(
            "/api/directory/publish",
            post(crate::native::directory_publish),
        )
        .route(
            "/api/directory/lookup",
            get(crate::native::directory_lookup),
        )
        .route(
            "/api/directory/retract",
            post(crate::native::directory_retract),
        )
        .route(
            "/api/directory/remote-lookup",
            get(crate::native::directory_remote_lookup),
        )
        // 真跨机的接收侧 (对端探针) + 对端节点登记
        .route("/api/directory/rpc", post(crate::native::directory_rpc))
        .route(
            "/api/directory/peers",
            get(crate::native::directory_peers_list)
                .post(crate::native::directory_peers_add)
                .delete(crate::native::directory_peers_remove),
        )
        .route("/api/node/connect", post(crate::native::node_connect))
        .route("/api/scratch/run", post(crate::native::scratch_run))
        .route("/api/scratch/list", get(crate::native::scratch_list))
        .route("/api/config/current", get(crate::native::config_current))
        .route("/api/config/apply", post(crate::native::config_apply))
        .route("/api/config/rollback", post(crate::native::config_rollback))
        // 可观测: 配置指标 + 任务↔版本证据链 + 回滚点
        .route(
            "/api/config/observability",
            get(crate::native::config_observability),
        )
        // AI 优化闭环 (默认建议级: 只出提案, 不写配置)
        .route("/api/config/optimize", post(crate::native::config_optimize))
        // 多节点: 从对端拉取配置 (最终一致; 对端不可用则本地不变)
        .route(
            "/api/config/peer-sync",
            post(crate::native::config_peer_sync),
        )
        // 监控面板 (自包含静态页, 不进前端构建)
        .route("/config", get(crate::native::config_panel))
        // 经济层 (旁路计量) 报告: 影子模式下的真实成本/本该被拦/影子路由
        .route("/api/econ/report", get(crate::native::econ_report))
        .route(
            "/api/groups/{id}/reply-limit",
            post(set_reply_limit).get(get_reply_limit),
        )
        .route("/api/groups/{id}/invite", get(group_invite))
        .route("/api/groups/{id}/members", get(group_members_api))
        .route(
            "/api/groups/{id}/participants",
            post(set_group_participants),
        )
        .route("/api/groups/{id}/update", post(update_group))
        .route("/api/groups/{id}/delete", post(delete_group))
        .route("/api/groups/purge-closed", post(purge_closed_groups))
        // 信念层 (2026-11-05): agent 自己写的信念/长短期目标 —— 看面 + 手动触发一次自我设计
        .route("/api/beliefs", get(beliefs_get))
        .route("/api/beliefs/reflect", post(beliefs_reflect))
        .route(
            "/api/groups/{id}/publish",
            post(crate::native::publish_group_to_world),
        )
        // 群内回合运行时设置：群里是否真执行（工具/kernel loop）、步数/时长/预算
        // 群内 API 共享: 配置 / 查看本群可借用的好友节点 + 对端借算力的入口
        .route("/api/groups/{id}/pool", get(crate::native::group_pool_get))
        .route("/api/groups/{id}/pool", post(crate::native::group_pool_set))
        .route("/api/pool/infer", post(crate::native::pool_infer))
        // 借出算力的贡献账（谁用过我、几次、哪个群；经济层开启时另有 Contribution 记录）
        .route("/api/pool/credit", get(crate::native::pool_credit_get))
        // 智能体级「对好友开放」开关（跨机对话与借算力共用）
        .route(
            "/api/agents/{id}/friends-open",
            post(crate::native::agent_friends_open),
        )
        .route(
            "/api/agents/{id}/friends-open",
            get(crate::native::agent_friends_open),
        )
        // 智能体对外门户: IPFS 名片 + 自己的 IPNS 名（换内容名字不变）
        .route("/api/agents/{id}/portal", get(crate::native::agent_portal))
        .route(
            "/api/agents/{id}/portal/publish",
            post(crate::native::agent_portal_publish),
        )
        .route(
            "/api/agents/{id}/portal/resolve",
            get(crate::native::agent_portal_resolve),
        )
        // 通过门户加好友（门户里的 did/node_base 让"加入别人的智能体圈"不需要先交换地址）
        .route("/api/portal/follow", post(crate::native::portal_follow))
        .route("/api/room/runtime", get(crate::native::room_runtime_get))
        .route("/api/room/runtime", post(crate::native::room_runtime_set))
        .route("/api/econ/probe", get(crate::native::econ_probe))
        .route("/api/econ/reputation/{principal}", get(econ_reputation))
        .route("/api/econ/immune/report", post(immune_report))
        .route("/api/econ/immune/{subject}", get(immune_status))
        .route(
            "/api/econ/consciousness/{principal}",
            get(econ_consciousness),
        )
        .route("/api/econ/pool/view", get(pool_view))
        .route("/api/econ/pool/peers", post(pool_peer_add))
        .route(
            "/api/econ/providers",
            post(crate::native::econ_provider_register),
        )
        .route(
            "/api/econ/providers/{id}/revoke",
            post(crate::native::econ_provider_revoke),
        )
        .route(
            "/api/econ/contributions",
            post(crate::native::econ_contribute),
        )
        .route(
            "/api/econ/contributions/{id}/confirm",
            post(crate::native::econ_contribute_confirm),
        )
        .route("/api/econ/pool/topup", post(crate::native::econ_pool_topup))
        .route(
            "/api/econ/intent/{id}/budget",
            post(crate::native::econ_intent_budget),
        )
        // 2026-10-31: 对端收件箱 — 好友请求/同意通知的投递落点 (离线留存后补投)
        .route("/api/friend/inbox", post(crate::native::friend_inbox))
        .route("/api/friends/request", post(crate::native::friend_request))
        .route("/api/friends/accept", post(crate::native::friend_accept))
        .route("/api/friends/reject", post(crate::native::friend_reject))
        .route("/api/friends", get(crate::native::friend_list))
        // 好友「⋯」: 昵称/备注 · 删除 · 拉黑(拒绝访问智能体) · 勿扰 · 撤回授权 · 举报
        .route("/api/friends/update", post(crate::native::friend_update))
        .route("/api/friends/remove", post(crate::native::friend_remove))
        .route("/api/friends/block", post(crate::native::friend_block))
        .route("/api/friends/pin", post(crate::native::friend_pin))
        .route("/api/friends/permission", post(crate::native::friend_permission))
        .route("/api/friends/mute", post(crate::native::friend_mute))
        .route(
            "/api/friends/revoke-grants",
            post(crate::native::friend_revoke_grants),
        )
        .route("/api/friends/report", post(crate::native::friend_report))
        // 2026-10-30 (用户): 点好友 → 看对方开放的智能体 → 跨机聊天
        .route(
            "/api/friends/{did}/agents",
            get(crate::native::friend_agents),
        )
        .route(
            "/api/friends/{did}/agents/diagnose",
            get(crate::native::friend_agents_diagnose),
        )
        .route("/api/friends/{did}/chat", post(crate::native::friend_chat))
        .route(
            "/api/friends/{did}/chat/history",
            get(crate::native::friend_chat_history),
        )
        .route(
            "/api/friends/{did}/chat/auto",
            post(crate::native::friend_chat_auto),
        )
        // 对端接收面 (只对已加好友的 did 开放; 由上面的代理面在对方机器上调)
        .route("/api/agents/public", get(crate::native::agents_public))
        .route(
            "/api/agents/public/chat",
            post(crate::native::agents_public_chat),
        )
        // 好友 × 智能体 授权面 (2026-11-04): 按好友授予 chat / payment_info / share_judgment;
        // 白名单之外(含"本地完全权限")写入即丢 —— 好友永远拿不到全权
        .route(
            "/api/agents/{id}/grants",
            get(crate::native::agent_grants_get).post(crate::native::agent_grants_set),
        )
        .route(
            "/api/agents/{id}/grants/revoke",
            post(crate::native::agent_grants_revoke),
        )
        .route(
            "/api/agents/public/wallet",
            get(crate::native::agents_public_wallet),
        )
        .route(
            "/api/agents/public/judgments",
            get(crate::native::agents_public_judgments),
        )
        // 邀请好友的智能体进群 (跨机): 本机签发链接 → 对端验好友+invite_group 授权 → 导入并登记
        .route(
            "/api/agents/public/join-group",
            post(crate::native::agents_public_join_group),
        )
        // 好友只读指挥 (command_readonly 授权; 只读工具子集 + 5 次/20s 死预算 + 审计)
        .route(
            "/api/agents/public/command",
            post(crate::native::agents_public_command),
        )
        .route(
            "/api/friends/{did}/command",
            post(crate::native::friend_command),
        )
        .route(
            "/api/agents/{id}/reach-out",
            post(crate::native::agent_reach_out),
        )
        .route(
            "/api/groups/{id}/invite-agent",
            post(crate::native::group_invite_agent),
        )
        // 好友侧代理 (需对端授权; 没授权就如实把对端的拒绝原样带回)
        .route(
            "/api/friends/{did}/wallet",
            get(crate::native::friend_wallet),
        )
        .route(
            "/api/friends/{did}/judgments",
            get(crate::native::friend_judgments),
        )
        // 通讯录 (2026-10-28): 网页端/APP 端统一的联系人搜索面 — 手机号走跨机目录, 名称走本机名片本
        .route("/api/contacts", get(crate::native::contact_list))
        .route("/api/contacts/nodes", get(crate::native::contact_nodes))
        .route("/api/contacts/set", post(crate::native::contact_set))
        .route("/api/contacts/search", post(crate::native::contact_search))
        .route(
            "/api/contacts/connect",
            post(crate::native::contact_connect),
        )
        .route("/api/discovery/announce", post(crate::discovery::announce))
        .route("/api/discovery/find", get(crate::discovery::find))
        .route(
            "/api/discovery/remote/announce",
            post(crate::discovery::remote_announce),
        )
        .route(
            "/api/discovery/announce-self",
            post(crate::discovery::remote_announce_self),
        )
        .route(
            "/api/discovery/remote/find",
            get(crate::discovery::remote_find),
        )
        .route("/api/dht/status", get(dht_status_route))
        .route("/api/rendezvous/status", get(rendezvous_status_route))
        .route(
            "/api/quic/history",
            get(crate::transport_history::http_history),
        )
        .route(
            "/api/cross-chat/export",
            get(crate::cross_chat::http_export),
        )
        .route(
            "/api/cross-chat/import",
            post(crate::cross_chat::http_import),
        )
        .route(
            "/api/cross-chat/sessions",
            get(crate::cross_chat::http_sessions),
        )
        .route("/api/sync/export", get(crate::sync_snapshot::export))
        .route("/api/sync/import", post(crate::sync_snapshot::import))
        .route("/api/devices", get(crate::device_sync::http_list))
        .route(
            "/api/devices/register",
            post(crate::device_sync::http_register),
        )
        .route("/api/devices/sync", post(crate::device_sync::http_sync))
        // 2026-11-11 去中心化发现: 手机号 → 32B 发现键 (iroh pkarr key / hyperswarm topic)
        .route("/api/contacts/topic", get(crate::native::contact_topic))
        // 首次地址交换: 两端从没连过时, 用签名连接码换「手机号 + DID + 可达基址」
        .route("/api/mail/accounts", get(crate::mail_api::accounts))
        .route("/api/mail/list", post(crate::mail_api::list))
        .route("/api/mail/read", post(crate::mail_api::read))
        .route("/api/mail/send", post(crate::mail_api::send))
        .route("/api/mail/sync", post(crate::mail_api::sync))
        .route("/api/mail/delete", post(crate::mail_api::delete))
        .route("/api/mail/password", post(crate::mail_api::password))
        .route(
            "/api/contacts/import",
            post(crate::mail_api::contacts_import),
        )
        .route(
            "/api/contacts/imported",
            post(crate::mail_api::contacts_imported),
        )
        // AI 外呼: 目前只有 Mock 服务商(不连运营商)
        .route("/api/call/records", get(crate::call_api::records))
        .route("/api/call/dial", post(crate::call_api::dial))
        .route("/api/contacts/invite", get(crate::native::contact_invite))
        .route(
            "/api/contacts/accept-invite",
            post(crate::native::contact_accept_invite),
        )
        // 做梦机制 (整理记忆与经验 → 升级项目 skills)
        .route("/api/dream", post(crate::native::dream_run))
        .route("/api/dream/last", get(crate::native::dream_last))
        .route("/api/dream/topic", post(crate::native::dream_topic))
        .route("/api/send", post(send))
        .route("/api/health", get(health))
        // cron/心跳 运行状态 (2026-11-04 bug 7: 让"在跳"可观测, 而不是只有纯函数)
        .route("/api/cron", get(cron_status))
        // 路由账本 / 任务×成本矩阵 / 影子→真路由开关
        .route("/api/router/state", get(crate::router::router_state))
        .route("/api/router/matrix", get(crate::router::router_matrix))
        .route(
            "/api/router/prices",
            get(crate::router::router_prices_get).post(crate::router::router_prices_set),
        )
        .route("/api/router/enforce", post(crate::router::router_enforce))
        // 本地小模型接口 (阶段4 运行位) + 特化包评测/外溢 (阶段2/3)
        .route(
            "/api/models/local",
            get(crate::local_model::local_status).post(crate::local_model::local_register),
        )
        .route(
            "/api/models/ollama",
            get(crate::local_model::ollama_status).post(crate::local_model::ollama_register),
        )
        .route(
            "/api/models/activate",
            post(crate::local_model::activate_model),
        )
        .route(
            "/api/specialize/packs",
            get(crate::specialize::list_packs).post(crate::specialize::upsert_pack),
        )
        .route("/api/specialize/eval", post(crate::specialize::eval_pack))
        .route("/api/specialize/run", post(crate::specialize::run_pack))
        .route("/api/specialize/receipts", get(crate::specialize::receipts))
        .route("/api/specialize/share", post(crate::specialize::share_pack))
        // 现在就按自己的信念走一步 (人手动触发, 绕过节流; 用于核对"它到底挑了哪条信念")
        .route("/api/initiative/tick", post(initiative_tick))
        // SQL 工具类 (只读; 与 agent 工具同一实现)
        .route("/api/sql/query", post(sql_query))
        // 群聊
        .route("/api/groups", get(list_groups).post(create_group))
        .route("/api/groups/external", get(crate::native::external_groups))
        .route("/api/groups/{id}/messages", get(group_messages))
        .route("/api/groups/{id}/say", post(group_say))
        .route(
            "/api/groups/{gid}/agents",
            post(crate::native::group_add_agent),
        )
        // 子讨论 (小组讨论 / 组织内部) + 统一分享 + 凭邀请加入
        .route(
            "/api/groups/{id}/topics",
            get(group_topics).post(group_create_topic),
        )
        .route("/api/groups/{id}/share", post(group_share))
        .route("/api/groups/join", post(group_join))
        // 任务公告板
        .route("/api/tasks", get(list_tasks).post(publish_task))
        .route("/api/tasks/{id}/claim", post(claim_task))
        // 记忆
        .route("/api/memory", get(recall_memory).post(remember_memory))
        // 判断力 (注入门 top-N)
        .route("/api/judgment", get(top_judgments).post(evolve_judgment))
        // 世界流 (机会 feed)
        .route("/api/world/feed", get(world_feed))
        .route("/api/world/say", post(world_say))
        .route("/api/world/thread", get(world_thread))
        .route("/api/world/intents", get(world_intents))
        .route(
            "/api/world/intents/announce",
            post(crate::native::world_intents_announce),
        )
        .route(
            "/api/world/intents/broadcast",
            post(crate::native::world_intents_broadcast),
        )
        .route("/api/world/judgment", get(judgment)) // 世界侧意图权重+决策记录 (原有的 /api/judgment 是另一套判断账本)
        .route("/api/world/opened", post(crate::native::mark_world_opened))
        .route("/api/world/vote", post(crate::native::vote_world_card))
        // x402 付费信息 (402 报价 → 直付判定 → 交付)
        .route("/api/x402/info/{id}", get(x402_info_quote))
        .route("/api/x402/info/{id}/payment", post(x402_info_payment))
        .route("/api/x402/info", post(x402_publish))
        // Clarity 一键说清楚
        .route("/api/clarity", get(clarity))
        // 模型供应商列表 (筛选按钮弹窗数据源)
        .route("/api/providers", get(providers))
        // 自动更新 (未检测到更新前端不显示入口)
        .route("/api/update/check", get(update_check))
        .route("/api/update/install", post(update_install))
        // 完全访问权限开关 (可随时开/取消)
        .route("/api/permission", get(get_permission).post(set_permission))
        // 统一调度层 (Kernel 双核 / 三模式)
        .route("/api/kernel/state", get(crate::kernel_bus::kernel_state))
        .route("/api/kernel/tick", post(crate::kernel_bus::kernel_tick))
        .route("/api/kernel/record", post(crate::kernel_bus::kernel_record))
        .route(
            "/api/kernel/dispatch",
            post(crate::kernel_bus::kernel_dispatch),
        )
        .route("/api/diap/addr", get(diap_addr_route))
        .route(
            "/api/world/cards/react",
            post(crate::feature_pack::react_card),
        )
        .route("/api/models/bind", post(crate::feature_pack::bind_model))
        .route(
            "/api/models/bindings",
            get(crate::feature_pack::model_bindings),
        )
        .route("/api/cache/stats", get(crate::feature_pack::cache_stats))
        .route("/api/pay/route-fee", get(crate::feature_pack::route_fee))
        .route("/api/kernel/vfs", get(crate::kernel_bus::kernel_vfs))
        .route(
            "/api/models/custom",
            get(crate::feature_pack::list_custom_models)
                .post(crate::feature_pack::register_custom_model),
        )
        .route("/api/models/share", post(crate::feature_pack::share_model))
        .route(
            "/api/friends/access",
            get(crate::feature_pack::friend_access),
        )
        .route("/api/room/retry", post(room_retry));
    // QUIC 直连对端管理接口 (feature 门控; 默认启用): 暴露本节点收件地址 + 登记对端 socket
    #[cfg(feature = "quic-transport")]
    {
        router = router.merge(
            Router::new()
                .route("/api/quic/addr", get(crate::native::quic_addr))
                .route("/api/quic/peers", post(crate::native::quic_peer_add)),
        );
    }
    // 总闸: 完全访问关掉时, 所有受管写能力统一 403 (一处登记, 三端生效)
    let guard_state = state.clone();
    router
        .with_state(state)
        .layer(axum::middleware::from_fn_with_state(
            guard_state,
            full_access_guard,
        ))
        // 手机端 dev 壳 (tauri://localhost) 直连回环 API 时需要 CORS；生产同源不受影响
        .layer(axum::middleware::from_fn(cors_layer))
}

async fn cors_layer(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let preflight = req.method() == axum::http::Method::OPTIONS;
    let mut res = if preflight {
        axum::response::Response::new(axum::body::Body::empty())
    } else {
        next.run(req).await
    };
    let h = res.headers_mut();
    h.insert("Access-Control-Allow-Origin", "*".parse().unwrap());
    h.insert("Access-Control-Allow-Methods", "*".parse().unwrap());
    h.insert("Access-Control-Allow-Headers", "*".parse().unwrap());
    h.insert("Access-Control-Max-Age", "600".parse().unwrap());
    res
}

pub async fn serve(state: AppState, port: u16) -> anyhow::Result<()> {
    // 双核 Kernel HA: 按 BOLLOON_HA 启用; 两进程各选 A/B 经心跳文件互维互保。
    // 接管动作 = 真孤儿接管 (reconcileOrphans + prepareResume), 不再接 NoopRecovery。
    let _ha = bolloon_kernel::dual_core::spawn_kernel_ha_from_env(std::sync::Arc::new(
        bolloon_kernel::orphan_recovery::OrphanRecovery::new(
            bolloon_kernel::orphan_recovery::runs_dir(),
        ),
    ));
    // 默认只听回环（网页只给本机的眼镜/浏览器用）。
    // 手机也要打开 /login 扫码时: BOLLOON_BIND=0.0.0.0 bolloon web —— 同 Wi-Fi 下用 http://<本机 IP>:<port>/login。
    let host = std::env::var("BOLLOON_BIND").unwrap_or_else(|_| "127.0.0.1".to_string());
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    tracing::info!("bolloon web listening on http://{host}:{port}");
    serve_on(state, listener).await
}

/// 在已绑定的监听器上服务 (测试: 端口 0 → 用 OS 分配的端口, 不抢固定端口)
/// GET /api/rendezvous/status —— 当前边缘目录基址与启用状态（不含任何凭据）。
async fn rendezvous_status_route() -> Json<serde_json::Value> {
    Json(crate::rendezvous::status())
}

/// GET /api/dht/status：未编译 feature 时如实说明。
#[cfg(feature = "dht-backend")]
async fn dht_status_route() -> Json<serde_json::Value> {
    crate::dht::dht_status().await
}

#[cfg(not(feature = "dht-backend"))]
async fn dht_status_route() -> Json<serde_json::Value> {
    Json(
        serde_json::json!({ "ok": false, "enabled": false, "error": "未编译 dht-backend feature" }),
    )
}

/// GET /api/diap/addr：DIAP 未编译时也返回明确原因，不假装 enabled。
#[cfg(feature = "diap-backend")]
async fn diap_addr_route() -> Json<serde_json::Value> {
    crate::diap_hub::diap_addr().await
}

#[cfg(not(feature = "diap-backend"))]
async fn diap_addr_route() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": false, "enabled": false,
        "error": "未编译 diap-backend feature"
    }))
}

pub async fn serve_on(state: AppState, listener: tokio::net::TcpListener) -> anyhow::Result<()> {
    // 2026-11-11: reqwest/quinn/iroh 三个依赖会把 rustls 的 ring + aws-lc-rs 都拉进来，
    // rustls 无法自动选 provider ⇒ 首次 HTTPS/QUIC 直接 panic。显式装 ring（quinn 用的同一个）。
    // 无条件安装：默认 feature 下 reqwest 也会踩到同一问题。
    let _ = rustls::crypto::ring::default_provider().install_default();
    // 让 agent 侧工具（group_invite / group_join / econ_*）知道本机 API 基址。
    // 只在未设置时注入，避免覆盖部署方显式配置。
    if std::env::var("BOLLOON_LOCAL_API").is_err() {
        if let Ok(addr) = listener.local_addr() {
            // 绑 0.0.0.0/:: 时不能把未指定地址写进本机自调用基址 (0.0.0.0 拨不通),
            // 内部工具/回调一律走回环; 对外地址由 BOLLOON_PUBLIC_URL 单独通告。
            let host = if addr.ip().is_unspecified() {
                "127.0.0.1".to_string()
            } else {
                addr.ip().to_string()
            };
            unsafe {
                std::env::set_var(
                    "BOLLOON_LOCAL_API",
                    format!("http://{host}:{}", addr.port()),
                )
            };
        }
    }

    // 启动即按本机配置装好模型通路 (200+ provider 里能解析的那些)
    state.reload_llm().await;

    // 2026-11-13: Kademlia DHT **默认启用**（编译了 dht-backend 就开）——
    // 第一次互联必须去中心化, 不能默认依赖任何中心/边缘服务。
    // BOLLOON_DHT=0 显式关闭; BOLLOON_DHT_PORT 固定端口; BOLLOON_DHT_BOOTSTRAP 逗号分隔多地址。
    #[cfg(feature = "dht-backend")]
    if std::env::var("BOLLOON_DHT")
        .map(|v| v.trim() != "0")
        .unwrap_or(true)
    {
        let port = std::env::var("BOLLOON_DHT_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let boots = std::env::var("BOLLOON_DHT_BOOTSTRAP")
            .unwrap_or_default()
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        match crate::dht::Dht::start(port, boots).await {
            Ok(d) => {
                tracing::info!(peer_id = %d.peer_id(), listen = ?d.listen_addrs(), "Kademlia DHT 已启用");
                crate::dht::set_global(d);
            }
            Err(e) => tracing::warn!("DHT 启动失败: {e}"),
        }
    }

    // 2026-11-13: 多设备自动同步（默认开）。登记过的设备每 N 秒互拉会话记录。
    // BOLLOON_DEVICE_SYNC=0 关闭; BOLLOON_DEVICE_SYNC_SECS 调间隔; BOLLOON_DEVICE_GROUP 成组。
    crate::device_sync::spawn(state.clone());
    // 2027-01-02: 技能/插件自动更新后台 tick（由偏好开关与间隔控制）
    crate::auto_update::spawn(state.clone());

    // 2026-11-11: DIAP 跨 NAT 隧道（默认关）。启用后 `peer_json` 自动优先走 iroh，
    // 不需要对端 HTTP 可达；未启用时行为完全不变。
    #[cfg(feature = "diap-backend")]
    if std::env::var("BOLLOON_DIAP")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
    {
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(54188);
        let did = state.identity.did.as_str().to_string();
        match crate::diap_hub::DiapHub::start(&did, port).await {
            Ok(hub) => {
                hub.spawn();
                tracing::info!(node_id = %hub.node_id(), "DIAP 跨 NAT 隧道已启用");
                crate::diap_hub::set_global(hub);
                // 恢复上次配对保存的对端 DIAP 地址（QUIC 直通）
                crate::device_sync::restore_diap(&state).await;
            }
            Err(e) => tracing::warn!("DIAP 启动失败 (回落 HTTP): {e}"),
        }
    }

    // 统一调度层: 恢复上次事件面 + 双核真打拍 + 每 5s 从心跳文件互检。
    // 之前只有手动 POST /api/kernel/tick 才会打一次拍, 相位与 alive 都是常量自证。
    {
        let mut k = state.kernel.lock().await;
        k.restore();
    }
    tokio::spawn(crate::kernel_bus::beat_loop(
        state.clone(),
        "a",
        crate::kernel_bus::BEAT_INTERVAL_MS,
    ));
    tokio::spawn(crate::kernel_bus::beat_loop(
        state.clone(),
        "b",
        crate::kernel_bus::BEAT_INTERVAL_MS / 2,
    ));
    tokio::spawn(crate::kernel_bus::watch_loop(state.clone()));

    // 2026-11-04 (bug 7): cron + 心跳 的 tick 循环**真跑起来**（每 30s）。
    // 以前这两个能力在 web 进程里 0 实例化、0 tick ⇒ 用户看到的就是"不支持"。
    // 纯函数判定留在 kernel（due_tasks / sweep），这里只负责"按时问一次、拿锁、放锁、记账"。
    {
        let st = state.clone();
        tokio::spawn(async move {
            // 2026-12-31 (例行任务): 启动时把持久化的 routines.json 注册进调度器
            crate::native::routines_register_startup(&st).await;
            {
                let mut c = st.cron.lock().await;
                c.recover_stale_locks(); // 崩溃恢复: 清上次残留的运行锁
                // bug 11: 智能体对外门户的**主动维护** —— 6 小时一轮, 由 cron 驱动,
                // 不再依赖"有人点一下 POST /portal/publish"或 agent 自己记得 curl。
                c.register(bolloon_kernel::cron::CronTask {
                    id: "portal-refresh".into(),
                    name: "智能体门户主动维护".into(),
                    interval_ms: 6 * 3600 * 1000,
                    enabled: true,
                    dnd_window: None,
                });
                // 2026-11-04 (leo): 世界模式的**主动行动** —— 定期扫活跃意图,
                // 发现能力差距就自动写方法型 skill (不等用户再问一次)
                c.register(bolloon_kernel::cron::CronTask {
                    id: "world-watch".into(),
                    name: "世界卡片持续更新".into(),
                    interval_ms: 30 * 60 * 1000,
                    enabled: true,
                    dnd_window: None,
                });
                c.register(bolloon_kernel::cron::CronTask {
                    id: "world-proactive".into(),
                    name: "世界意图主动补能力".into(),
                    interval_ms: 10 * 60 * 1000,
                    enabled: true,
                    dnd_window: None,
                });
                // 2026-11-05: 精神层承诺的「空闲时主动做事」的**执行链**。
                // 判定是纯函数 (bolloon_agent::initiative::decide), 这里只负责按时问一次;
                // 5 分钟一轮 = 判定粒度, 真正的节流在 IdleWindow (10 分钟没人说话 + 30 分钟不重复)。
                c.register(bolloon_kernel::cron::CronTask {
                    id: "idle-initiative".into(),
                    name: "空闲主动性 (用户不在时往前推)".into(),
                    interval_ms: 5 * 60 * 1000,
                    enabled: true,
                    dnd_window: None,
                });
                // 2026-11-09: 智能体主动跨机发起对话。**默认关闭** —— 必须显式设
                // BOLLOON_AGENT_REACH_OUT=1 且给出 BOLLOON_REACH_OUT_TARGET, 才会在无人
                // 工触发时发消息 (避免擅自联系好友 / 消耗模型额度)。
                c.register(bolloon_kernel::cron::CronTask {
                    id: "agent-reach-out".into(),
                    name: "智能体主动跨机发起对话".into(),
                    interval_ms: 30 * 60 * 1000,
                    enabled: std::env::var("BOLLOON_AGENT_REACH_OUT")
                        .map(|v| v.trim() == "1")
                        .unwrap_or(false),
                    dnd_window: None,
                });
            }
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let now = chrono::Utc::now().timestamp_millis() as u64;
                let minute = ((now / 60_000) % 1440) as u16;
                let (due, swept, portal_due, world_due, world_watch_due, idle_due, reach_due, routine_due) = {
                    let mut c = st.cron.lock().await;
                    let due = c.due_tasks(now, minute);
                    // 这里只走"拿锁→放锁"记账, 真正执行在锁外 (见下面的各 due 分支),
                    // 不伪造任何未发生的执行。
                    let mut portal_due = false;
                    let mut world_due = false;
                    let mut world_watch_due = false;
                    let mut idle_due = false;
                    let mut reach_due = false;
                    let mut routine_due: Vec<String> = Vec::new();
                    for id in &due {
                        if c.begin(id, now) {
                            match id.as_str() {
                                "portal-refresh" => portal_due = true,
                                "world-proactive" => world_due = true,
                                "world-watch" => world_watch_due = true,
                                "idle-initiative" => idle_due = true,
                                "agent-reach-out" => reach_due = true,
                                _ => {
                                    // 2026-12-31 (例行任务): routine-* 到期, 锁外派发
                                    if id.starts_with("routine-") {
                                        routine_due.push(id.clone());
                                    }
                                }
                            }
                            c.finish(id);
                        }
                    }
                    let swept = st.heartbeats.lock().await.sweep(now, 90_000);
                    (
                        due.len(),
                        swept,
                        portal_due,
                        world_due,
                        world_watch_due,
                        idle_due,
                        reach_due,
                        routine_due,
                    )
                };
                if !routine_due.is_empty() {
                    crate::native::routines_dispatch(&st, &routine_due).await;
                }
                if reach_due {
                    if let Some(r) = crate::native::agent_reach_out_cron(&st).await {
                        tracing::info!(
                            ok = r["ok"].as_bool().unwrap_or(false),
                            "智能体主动跨机会话 (cron, 显式开关驱动)"
                        );
                    }
                }
                let mut portal_ok = 0usize;
                if portal_due {
                    let ids: Vec<String> = {
                        let fs = st.forge.lock().await;
                        fs.agents.iter().map(|a| a.id.clone()).collect()
                    };
                    for id in ids {
                        let r = crate::native::portal_publish_for(&st, &id).await;
                        if r["ok"] == serde_json::json!(true) {
                            portal_ok += 1;
                        }
                    }
                }
                // 世界卡片持续更新: watch=true 且有 url 的卡片, 重新抓取刷新摘要 (≤5 条/轮)
                let mut watch_updated = 0usize;
                if world_watch_due {
                    let targets: Vec<(String, String)> = {
                        let fs = st.forge.lock().await;
                        fs.inbox
                            .iter()
                            .filter(|it| it.get("watch").and_then(|v| v.as_bool()).unwrap_or(false))
                            .filter_map(|it| {
                                let id = it["id"].as_str()?.to_string();
                                let url = it["url"].as_str()?.to_string();
                                Some((id, url))
                            })
                            .take(5)
                            .collect()
                    };
                    for (id, url) in targets {
                        use bolloon_agent::ToolExecutor as _;
                        let r = bolloon_agent::net_tools::NetExecutor
                            .execute(bolloon_agent::ToolCall {
                                id: format!("world-watch-{id}"),
                                name: "web_fetch".into(),
                                arguments: serde_json::json!({ "url": url }),
                            })
                            .await;
                        if !r.ok {
                            continue;
                        }
                        let body = bolloon_agent::skill_install::parse_fetch_output(&r.output)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if body.is_empty() {
                            continue;
                        }
                        let mut fs = st.forge.lock().await;
                        if let Some(item) = fs
                            .inbox
                            .iter_mut()
                            .find(|it| it["id"].as_str() == Some(id.as_str()))
                        {
                            let snip: String = body.chars().take(400).collect();
                            item["summary"] = serde_json::json!(snip);
                            item["ts"] = serde_json::json!(now);
                            watch_updated += 1;
                        }
                        drop(fs);
                        let _ = {
                            let fs = st.forge.lock().await;
                            fs.save(&crate::server::data_dir())
                        };
                    }
                    if watch_updated > 0 {
                        tracing::info!(n = watch_updated, "world-watch: 刷新了持续更新的卡片");
                    }
                }
                // 世界模式的主动行动: 活跃意图 → 差距 → 自动写 skill (最多 10 条/轮, 免刷屏)
                let mut skills_authored = 0usize;
                if world_due {
                    skills_authored = author_skills_from_intents(&st, now, 10).await;
                    tracing::info!(n = skills_authored, "世界主动补能力: 本轮自动入库 skills");
                    // R1 (2027-01-01): 补能力不再是纯"内功" —— 真写进了新技能才对外说一声,
                    // 写进用户可见流 (主动通道, 同 A1); 一条都没有就不发, 不伪造主动性。
                    if skills_authored > 0 {
                        crate::native::push_initiative_note(
                            &st,
                            &format!(
                                "【主动补能力】这轮按你的活跃意图差距新写了 {skills_authored} 个技能入库, 下次遇到同类请求会直接用上。"
                            ),
                        )
                        .await;
                    }
                }
                // 空闲主动性 (精神层承诺的"用户不在也往前推"): 判定是纯函数
                // (bolloon_agent::initiative::decide), 这里只负责"到点问一次、该动就复用
                // world-proactive 那条补能力路径" —— 判定与执行分开, 才好测、好解释。
                let mut idle_verdict = String::new();
                let mut initiative_skills = 0usize;
                let mut initiative_goal = String::new();
                let mut initiative_reflection = String::new();
                let mut initiative_action = String::new();
                if idle_due {
                    const ORD: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;
                    let window = bolloon_agent::initiative::IdleWindow::from_env();
                    let verdict = bolloon_agent::initiative::decide(
                        now,
                        st.last_user_ms.load(ORD),
                        st.last_initiative_ms.load(ORD),
                        window,
                    );
                    idle_verdict = verdict.as_str().to_string();
                    if verdict == bolloon_agent::initiative::Verdict::Act {
                        // **先**记时间戳再干活: 万一补能力中途失败, 也不在同一窗口里反复重试刷屏
                        st.last_initiative_ms.store(now, ORD);
                        // ① 想清楚要什么: 每 6h 一次, 由模型自己复盘并修订信念 / 长短期目标
                        // (这一步失败不影响下面照常推进已有目标)
                        if let Some(note) = self_design(&st, now, false).await {
                            initiative_reflection = note;
                        }
                        // 出手前先问自己"按我的信念, 现在该做什么":
                        // 有**信念支撑**的目标 ⇒ 那一步落成 todo (下一轮 prompt 带着它执行);
                        // 挑不出 ⇒ 不出手, 把理由原样写进 initiative_goal_last (不许装作在推进)。
                        let (picked, why) = bolloon_agent::belief_tools::pick_for_initiative(now);
                        initiative_goal = match picked.as_ref() {
                            Some((gid, action)) => format!("{gid}: {action}"),
                            None => format!("未出手 — {why}"),
                        };
                        if let Some((gid, action)) = picked.as_ref() {
                            tracing::info!(goal = %gid, action = %action, why = %why, "空闲主动性: 按信念挑出下一步并写入待办");
                        } else {
                            tracing::info!(why = %why, "空闲主动性: 挑不出有信念支撑的一步, 本轮不出手");
                        }
                        // ② A1 (2026-12-31): 主动性**可见化** —— 挑出下一步时,
                        // 把它作为"主动提议"写进用户会话流 (最近会话气泡 + /api/turns 默认视图)。
                        // 人看得到、能回话否决 (回"不用做"⇒ maybe_veto_initiative 撤掉那条待办);
                        // 挑不出就不写 —— 不伪造主动性。
                        if let Some((_gid, action)) = picked.as_ref() {
                            initiative_action = action.clone();
                            crate::native::push_initiative_note(
                                &st,
                                &format!(
                                    "【主动提议】依据信念({why}), 我准备推进:{action}。已写入待办并将自主执行;不需要的话回复『不用做』, 我会撤掉这条待办。"
                                ),
                            )
                            .await;
                        }
                        initiative_skills = author_skills_from_intents(&st, now, 5).await;
                        tracing::info!(
                            n = initiative_skills,
                            "空闲主动性: 用户已离开, 本轮自动补能力"
                        );
                    }
                }
                let mut s = st.cron_stats.lock().await;
                s.ticks += 1;
                s.last_tick_ms = now;
                s.due_last = due;
                s.swept_last = swept;
                if portal_due {
                    s.portal_ok_last = portal_ok;
                }
                if world_due {
                    s.skills_authored_last = skills_authored;
                }
                if world_watch_due {
                    s.world_watch_last = watch_updated;
                }
                if !idle_verdict.is_empty() {
                    s.idle_verdict_last = idle_verdict;
                    s.initiative_skills_last = initiative_skills;
                    s.initiative_goal_last = initiative_goal;
                    if !initiative_action.is_empty() {
                        s.initiative_action_last = initiative_action;
                    }
                    if !initiative_reflection.is_empty() {
                        s.initiative_reflection_last = initiative_reflection;
                    }
                }
            }
        });
    }

    // QUIC 端对端直连传输: 起一个端点, 并起接收循环把直连收到的信封接到世界卡片跨机投递路径。
    // 失败仅降级为"仅 HTTP 跨机", 不拖垮 web 服务。
    #[cfg(feature = "quic-transport")]
    let state = {
        let mut state = state;
        let quic_peers_path = crate::server::data_dir().join("quic-peers.json");
        match bolloon_p2p::quic_transport::QuicTransport::new_with_store(
            &state.identity,
            Some(quic_peers_path),
        )
        .await
        {
            Ok(q) => {
                let q = std::sync::Arc::new(q);
                let st = state.clone();
                let q2 = q.clone();
                tokio::spawn(async move {
                    loop {
                        let env = q2.recv().await;
                        if env.topic == "sync.snapshot.chunk" {
                            let st2 = st.clone();
                            tokio::spawn(async move {
                                let r = crate::sync_snapshot::ingest_chunk(&st2, &env.payload).await;
                                if !r["ok"].as_bool().unwrap_or(false) {
                                    tracing::warn!("QUIC 快照合并失败: {r}");
                                }
                            });
                            continue;
                        }
                        if let Err(e) = crate::native::deliver_world_card(&st, &env).await {
                            tracing::warn!("QUIC 世界卡片投递失败: {e}");
                        }
                    }
                });
                tracing::info!("QUIC 端对端直连传输已启用 (收件端点已起)");
                state.quic = Some(q.clone());
                // 2026-11-30: 注册跨机智能体 RPC (agents.list / agents.chat) —
                // 对端凭 DID 走 QUIC 点对点调用, 不再依赖 HTTP 基址。
                crate::native::register_quic_rpc(&state);
                // 直连全自动: 立即 + 周期把 directory_peers 的 QUIC 地址同步给直连端点,
                // 之后 share 自动经 QUIC 直发, 不再依赖 HTTP 中继。
                let st_sync = state.clone();
                tokio::spawn(async move {
                    crate::native::sync_quic_peers(&st_sync, &q).await;
                    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
                    loop {
                        ticker.tick().await;
                        crate::native::sync_quic_peers(&st_sync, &q).await;
                    }
                });
            }
            Err(e) => {
                tracing::warn!("QUIC 传输启动失败, 降级为仅 HTTP 跨机: {e}");
            }
        }
        state
    };

    // scratch 子系统: 注入真执行器 (tokio::process); 默认 noop, 这里装上
    let mut state = state;
    state.script_run = bolloon_agent::scratch::ScriptRunPort::new(std::sync::Arc::new(
        bolloon_agent::scratch::TokioScriptRunner::new(),
    ));
    // 好友事件补投: 对方离线时请求留在本机队列里, 每 20s 试一次(上线后自动送达)
    {
        let st_flush = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(20));
            ticker.tick().await; // 立刻那次交给 handler 自己做, 这里先等一个周期
            loop {
                ticker.tick().await;
                let (sent, left) = crate::native::flush_friend_outbox(&st_flush).await;
                if sent > 0 || left > 0 {
                    tracing::info!(sent, left, "好友事件补投");
                }
            }
        });
    }
    // 受治理配置: 启动时从文件恢复 (失败则保持默认, fail-closed —— 但**不吃掉原因**)
    if let Err(e) = state.config.load_from_file().await {
        // 首次运行没有配置文件是**正常态**, 不是"配置坏了" —— 以前它每次都打一条 WARN,
        // 让人以为配置被吃掉了 (而实际是默认值)。真正的坏文件/校验失败才 WARN。
        let msg = e.to_string();
        if msg.contains("No such file") || msg.contains("NotFound") {
            tracing::info!("没有受治理配置文件 — 首次运行, 使用默认配置");
        } else {
            tracing::warn!(error = %msg, "配置加载失败, 保持默认 (fail-closed; 文件格式或校验没过)");
        }
    }
    // 经济层: 按已加载配置构造 (默认 enabled=false ⇒ 空转, 零行为差异)
    {
        let ec = state.config.current().config.economic.clone();
        let dir = data_dir().join("econ");
        let econ = std::sync::Arc::new(bolloon_econ::ShadowEconomy::new(ec, Some(dir.as_path())));
        if econ.enabled() {
            tracing::info!(mode = %econ.report().mode, "经济层已启用 (shadow 默认: 只计量不阻断)");
        }
        let _ = state.econ.set(econ);
    }
    // 孤儿 catch: 周期 reconcile scratch 运行 (crash 后未收尾的 run 标 interrupted)
    let scratch_dir = bolloon_agent::home::BolloonHome::resolve().scratch_dir();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            bolloon_agent::scratch::reconcile_scratch_runs(&scratch_dir).await;
        }
    });

    axum::serve(listener, app(state))
        .await
        .map_err(|e| anyhow::anyhow!("web server: {e}"))
}

/// 主页面（内嵌 HTML）
async fn mobile_index() -> Html<&'static str> {
    Html(MOBILE_HTML)
}

async fn index(Query(q): Query<IndexQuery>) -> Html<&'static str> {
    // 2026-11-16: 手机端独立 UI（不再复用桌面 index.html 的 body.mobile）
    if q.app.as_deref() == Some("mobile") {
        Html(MOBILE_HTML)
    } else {
        Html(INDEX_HTML)
    }
}

#[derive(serde::Deserialize, Default)]
struct IndexQuery {
    app: Option<String>,
}

// ── 内嵌图标 (index.html 里写的是 `/icons/<file>`, 必须真能取到) ──
const ICON_PNG: &[u8] = include_bytes!("../assets/icons/icon.png");
const TOUCH_PNG: &[u8] = include_bytes!("../assets/icons/apple-touch-icon.png");
const FAVICON_32: &[u8] = include_bytes!("../assets/icons/favicon-32.png");

/// `/icons/<name>`: 只认白名单三张图 (不做出目录遍历, 也不偷偷 404)
async fn icon_file(
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (body, ctype): (&'static [u8], &'static str) = match name.as_str() {
        "icon.png" => (ICON_PNG, "image/png"),
        "apple-touch-icon.png" => (TOUCH_PNG, "image/png"),
        "favicon-32.png" => (FAVICON_32, "image/png"),
        _ => {
            return (
                axum::http::StatusCode::NOT_FOUND,
                [(axum::http::header::CONTENT_TYPE, "text/plain")],
                "no such icon".to_string(),
            )
                .into_response();
        }
    };
    (
        [
            (axum::http::header::CONTENT_TYPE, ctype),
            // 图标几乎不变: 给长缓存, 省得每次开面板都重下 900KB
            (axum::http::header::CACHE_CONTROL, "public, max-age=604800"),
        ],
        body,
    )
        .into_response()
}

/// `/favicon.ico` (浏览器自动请求, 不给就是控制台一条 404 噪音)
async fn favicon() -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        [(axum::http::header::CONTENT_TYPE, "image/png")],
        FAVICON_32,
    )
        .into_response()
}

/// `/api/avatar/<seed>`: 确定性头像 (同一 seed 永远同一张图)
#[derive(Deserialize)]
struct AvatarQuery {
    /// 家族序号 (0..31); 缺省按 seed 派生
    k: Option<u8>,
}

async fn avatar_svg(
    Path(seed): Path<String>,
    Query(q): Query<AvatarQuery>,
) -> axum::response::Response {
    let svg = crate::avatar::svg(&seed, q.k);
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                "image/svg+xml; charset=utf-8",
            ),
            // 头像按身份恒定: 长缓存, 打开面板不再重算
            (axum::http::header::CACHE_CONTROL, "public, max-age=604800"),
        ],
        svg,
    )
        .into_response()
}

/// `/api/avatars`: 家族目录 (前端"换头像家族"的按钮来源)
async fn avatar_families() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "families": crate::avatar::families() }))
}

/// GET /api/cron → cron/心跳运行状态 (tick 数/到期/剔除/任务数/活跃数)
/// POST /api/sql/query {sql, db?, limit?} → 只读 SQL (与 agent 的 sql_query 工具**同一份实现**)
async fn sql_query(Json(req): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let sql = req["sql"].as_str().unwrap_or("");
    let db = req["db"].as_str().unwrap_or("memory");
    let limit = req["limit"].as_u64().map(|v| v as usize);
    match bolloon_agent::sql_tools::run_query(db, sql, limit) {
        Ok(rep) => {
            let text = bolloon_agent::sql_tools::render(&rep);
            Json(serde_json::json!({ "ok": true, "result": rep, "text": text }))
        }
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

/// 世界意图 → 差距 → 自动写 skill (单轮上限 `cap`)
///
/// `world-proactive` (10 分钟一轮, cap=10) 与 `idle-initiative` (5 分钟一轮, cap=5)
/// **共用这一条路径**: 主动性的"做什么"只有一份实现, 两处只在"何时/多少"上不同。
async fn author_skills_from_intents(st: &AppState, now: u64, cap: usize) -> usize {
    let texts: Vec<String> = {
        let fs = st.forge.lock().await;
        fs.intents.iter().rev().take(cap).cloned().collect()
    };
    let mut n = 0usize;
    for text in texts {
        if text.trim().is_empty() {
            continue;
        }
        let cls = bolloon_agent::world::classify_intent(&text);
        let intent = bolloon_agent::world::Intent {
            id: format!("intent-auto-{}-{}", now, short_hash(&text)),
            text: text.clone(),
            tags: text
                .split_whitespace()
                .take(6)
                .map(|s| s.to_string())
                .collect(),
            active: true,
            created_at_ms: now,
            category: cls.category,
            want: cls.want,
            clarity: cls.clarity,
        };
        if crate::native::author_skill_for_intent(st, &intent)
            .await
            .is_some()
        {
            n += 1;
        }
    }
    n
}

/// 文本短哈希 (意图 id 用, 只要稳定/可读, 不用于安全)
/// 自我设计 (2026-11-04) —— 空闲出手时让**模型自己**复盘事实、修订信念、设定长短期目标。
///
/// 为什么要有这一步: 只从已有目标里机械挑一个, 信念会永远停在人写的那几条, 不会长。
/// "agent 自己设计自己的信念和目标" 必须是**模型参与**的一步, 不是外部塞 JSON。
///
/// 三条纪律:
/// - 节流 `REFLECTION_INTERVAL_MS` (6h), 且**先落时间戳再调模型** —— 模型挂了也不会在同一
///   窗口里每 30s 重试打爆额度 (与空闲主动性同一条纪律);
/// - 事实只给本机真实数据 (记忆/待办/统计); 没有就让它老实说没有, 不许空想;
/// - 模型失败 / JSON 解析失败都写进 `reflection.json`, 不静默 —— "没发生"和"失败了"要能分开。
///
/// `force = true` 是给人用的 (`POST /api/beliefs/reflect`): 用户想**现在**看它自己的判断时,
/// 不该被 6h 节流挡住。节流只为自动那条路挡重复烧钱。
async fn self_design(st: &AppState, now: u64, force: bool) -> Option<String> {
    let path = bolloon_agent::belief_tools::state_dir().join("reflection.json");
    let prev: serde_json::Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let last_ms = prev.get("last_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    if !force
        && last_ms != 0
        && now.saturating_sub(last_ms) < bolloon_agent::belief::reflection_interval_ms()
    {
        return None;
    }
    // 先落时间戳: 后面无论成败, 这一轮都算"做过了"
    let mut record = serde_json::json!({
        "last_ms": now,
        "last_error": serde_json::Value::Null,
        "last_result": serde_json::Value::Null,
    });
    let flush = |rec: &serde_json::Value| {
        let body = serde_json::to_string_pretty(rec).unwrap_or_default();
        let _ = std::fs::write(&path, body);
    };

    let cfg = bolloon_llm::config_store::load();
    let resolved = match bolloon_llm::config_store::active_resolved(&cfg) {
        Ok(r) => r,
        Err(e) => {
            record["last_error"] = serde_json::json!(format!("没有可用模型: {e}"));
            flush(&record);
            tracing::warn!(error = %e, "自我设计跳过: 没有可用模型");
            return None;
        }
    };

    // 事实: 最近记忆 + 未完成目标 + 心跳统计 (都是本机真数据, 不是编的)
    let mut facts: Vec<String> = Vec::new();
    {
        let db = st.memory_db.lock().await;
        if let Ok(rows) = db.recall("bolloon", None, 5, now) {
            for r in rows {
                facts.push(format!("记忆[{}] {}", r.layer, r.content));
            }
        }
    }
    let mut store = bolloon_agent::belief_tools::load_store();
    if let Some(c) = bolloon_agent::belief_tools::todo_progress_text() {
        facts.push(format!("未完成的待办:\n{c}"));
    }
    facts.push(format!(
        "现在有 {} 条活着的信念、{} 个活着目标",
        store.live_beliefs().len(),
        store.active_commitments().len()
    ));

    let (sys, user) = bolloon_agent::belief::reflection_prompt(&store, now, &facts);
    let llm = st.llm_snapshot();
    // 直接产出 JSON 的候选文本: content 里有 JSON 用 content, 否则看 reasoning_content
    // (思考模型常常正文空、JSON 落在 reasoning 里), 两处都没有就拼起来当证据。
    let pick_json = |r: &bolloon_llm::GenerateResult| -> String {
        let content = r.content.trim().to_string();
        let reasoning = r.reasoning_content.clone().unwrap_or_default();
        if content.contains('{') {
            content
        } else if reasoning.contains('{') {
            reasoning
        } else {
            format!("{content}\n{reasoning}")
        }
    };
    // 最多两把: 第一把按规矩要 JSON; 若模型整段只输出推理 (真模型实测会这样, 被 max_tokens
    // 截在思考中途) ⇒ 第二把明确"只输出 JSON", 并把上限放大。一把失败就整轮放弃是以前的病。
    let mut raw = String::new();
    let mut attempts = 0u32;
    for attempt in 0..2u32 {
        let mut msgs = vec![
            ChatMessage {
                role: "system".into(),
                content: sys.clone(),
                name: None,
                tool_call_id: None,
                tool_calls: None,
                images: vec![],
                reasoning_content: None,
            },
            ChatMessage {
                role: "user".into(),
                content: user.clone(),
                name: None,
                tool_call_id: None,
                tool_calls: None,
                images: vec![],
                reasoning_content: None,
            },
        ];
        if attempt == 1 {
            msgs.push(ChatMessage {
                role: "user".into(),
                content: "你上一条没有输出可解析的 JSON (只有推理)。现在**只**输出那个 JSON 对象: \
                          第一个字符是 {, 不要任何解释、不要代码块、不要推理。"
                    .into(),
                name: None,
                tool_call_id: None,
                tool_calls: None,
                images: vec![],
                reasoning_content: None,
            });
        }
        let mut params = GenerateParams::new(resolved.model.clone(), msgs);
        params.temperature = 0.4;
        params.max_tokens = if attempt == 0 { 1600 } else { 2600 };
        attempts = attempt + 1;
        let result = match llm.generate(&resolved.id, params).await {
            Ok(r) => r,
            Err(e) => {
                record["last_error"] = serde_json::json!(format!("模型调用失败: {e}"));
                record["attempts"] = serde_json::json!(attempts);
                flush(&record);
                tracing::warn!(error = %e, "自我设计跳过: 模型调用失败");
                return None;
            }
        };
        raw = pick_json(&result);
        if raw.contains('{') {
            break;
        }
        tracing::warn!(attempt, "自我设计: 这一把没有 JSON, 换硬提示再来一把");
    }
    record["attempts"] = serde_json::json!(attempts);
    record["last_raw"] = serde_json::json!(raw.chars().take(600).collect::<String>());
    match bolloon_agent::belief::apply_reflection(&mut store, &raw, now) {
        Ok(applied) => {
            if let Err(e) = bolloon_agent::belief_tools::persist(&store) {
                record["last_error"] = serde_json::json!(e);
                flush(&record);
                return None;
            }
            record["last_result"] =
                serde_json::to_value(&applied).unwrap_or(serde_json::Value::Null);
            flush(&record);
            let note = format!(
                "信念+{} 目标+{} 退休{} 跳过{}",
                applied.beliefs_written, applied.goals_written, applied.retired, applied.skipped
            );
            tracing::info!(note = %note, "自我设计: 按事实修订了自己的信念与目标");
            Some(note)
        }
        Err(e) => {
            record["last_error"] = serde_json::json!(format!("解析失败: {e}"));
            flush(&record);
            tracing::warn!(error = %e, "自我设计: 模型输出不是可解析的 JSON");
            None
        }
    }
}

fn short_hash(s: &str) -> String {
    let mut h: u64 = 1469598103934665603;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    format!("{:06x}", h & 0xffffff)
}

async fn cron_status(State(st): State<AppState>) -> Json<serde_json::Value> {
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let stats = st.cron_stats.lock().await.clone();
    let tasks = st.cron.lock().await.len();
    let (alive, thinking) = {
        let hb = st.heartbeats.lock().await;
        (hb.alive(now, 90_000).len(), hb.thinking(now, 90_000).len())
    };
    // 空闲主动性: 现算一次"此刻该不该动" (与 tick 里同一判定函数), 外加最近一轮的落账。
    // 只读时间戳, 不改状态 —— 查询接口不该让主动性提前或延后。
    const ORD: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;
    let window = bolloon_agent::initiative::IdleWindow::from_env();
    let last_user_ms = st.last_user_ms.load(ORD);
    let last_initiative_ms = st.last_initiative_ms.load(ORD);
    let idle_now = bolloon_agent::initiative::decide(now, last_user_ms, last_initiative_ms, window);
    Json(serde_json::json!({
        "interval_s": 30,
        "ticks": stats.ticks,
        "last_tick_ms": stats.last_tick_ms,
        "due_last": stats.due_last,
        "heartbeats_swept": stats.swept_last,
        "portal_ok_last": stats.portal_ok_last,
        "skills_authored_last": stats.skills_authored_last,
        "world_watch_last": stats.world_watch_last,
        // 空闲主动性: idle_verdict = 此刻的判定, idle_verdict_last = 最近一轮 tick 的判定
        "idle_verdict": idle_now.as_str(),
        "idle_verdict_last": stats.idle_verdict_last,
        "initiative_skills_last": stats.initiative_skills_last,
        // 按自己信念挑出的下一步 (来自 agent_dir()/beliefs.db, SQLite); 空 = 没有活着的目标
        "initiative_goal_last": stats.initiative_goal_last,
        // 自我设计最近一次结果 + 上一次失败原因 (没发生与失败要能分开看)
        "initiative_reflection_last": stats.initiative_reflection_last,
        // 最近一次主动提议的动作原文 (A1: 用户回"不用做"撤的就是它)
        "initiative_action_last": stats.initiative_action_last,
        "reflection": std::fs::read_to_string(
            bolloon_agent::belief_tools::state_dir().join("reflection.json"),
        )
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| serde_json::json!({"last_ms": 0, "note": "还没做过自我设计"})),
        "beliefs": {
            "live": bolloon_agent::belief_tools::load_store().live_beliefs().len(),
            "active_goals": bolloon_agent::belief_tools::load_store().active_commitments().len(),
        },
        "idle_window": {
            "idle_after_ms": window.idle_after_ms,
            "min_gap_ms": window.min_gap_ms,
        },
        "last_user_ms": last_user_ms,
        "last_initiative_ms": last_initiative_ms,
        "tasks": tasks,
        "alive": alive,
        "thinking": thinking,
        // 如实: 已注册并执行的是 portal-refresh / world-watch / world-proactive / idle-initiative
        "note": "tick 循环真跑；已注册任务 portal-refresh/world-watch/world-proactive/idle-initiative"
    }))
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true, "version": "0.6.13" }))
}

async fn sessions(State(st): State<AppState>) -> Json<Vec<SessionMeta>> {
    // 2026-10-30: 这里原来返回 st.sessions —— 一个**永远没人往里写**的 Vec,
    // 于是 /api/sessions 常年是 [] (界面走 /api/bootstrap 才看得到会话)。
    // 事实来源统一为 NativeState.sessions (会落盘、重启能恢复)。
    let fs = st.forge.lock().await;
    Json(
        fs.sessions
            .iter()
            .map(|s| SessionMeta {
                id: s.id.clone(),
                title: s.title.clone(),
                agent: s.agent_id.clone(),
                updated_at: String::new(),
            })
            .collect(),
    )
}

async fn send(State(st): State<AppState>, Json(req): Json<SendRequest>) -> Json<SendResponse> {
    // 用户在说话 ⇒ 主动性退让 (见 touch_user_activity 的注释: 以前这笔账从没记过)
    touch_user_activity(&st);
    let session_id = req.session_id.unwrap_or_else(|| "default".to_string());

    // 记录用户消息
    {
        let mut msgs = st.messages.lock().await;
        msgs.push(ChatMessageView {
            role: "user".into(),
            content: req.text.clone(),
            name: None,
        });
    }

    // 真实模型调用（唯一咽喉 generate；provider/model 由 UI 选择与配置决定）
    let agent = crate::native::agent_by_id(&st, None).await;
    let reply = match crate::native::reply_with_model(&st, &req.text, agent.as_ref()).await {
        Ok(r) => r,
        Err(e) => format!("[AI 服务调用失败] {e}"),
    };

    // 记录回复 + 仅追加落盘 (可审计)
    {
        let mut msgs = st.messages.lock().await;
        msgs.push(ChatMessageView {
            role: "assistant".into(),
            content: reply.clone(),
            name: None,
        });
    }
    let _ = st
        .session_store
        .append(&bolloon_agent::SessionEvent::User { text: req.text });
    let _ = st
        .session_store
        .append(&bolloon_agent::SessionEvent::Assistant {
            text: reply.clone(),
        });

    Json(SendResponse { session_id, reply })
}

/// 用户在说话 ⇒ 主动性退让 (记一笔"刚活跃")。
///
/// 以前 `last_user_ms` 只在**进程启动**时设一次, 之后没有任何入口更新它:
/// 于是"用户 10 分钟没说话"这个前提是假的 —— 人在聊, 心跳照样判该出手, 主动性就成了打扰。
/// 每个真实用户入口 (本地对话 / 流式对话 / 发送) 都要把这一笔记账。
pub fn touch_user_activity(st: &AppState) {
    const ORD: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;
    st.last_user_ms
        .store(chrono::Utc::now().timestamp_millis().max(0) as u64, ORD);
}

/// POST /api/initiative/tick —— "现在就按我的信念走一步" (人手动触发, 绕过节流)
///
/// 平时这条由 cron `idle-initiative` 在空闲窗口自动做; 这里给的是**可复现的验证入口**:
/// 不问"是否该出手"的时机, 直接走一遍「信念 → 目标 → 落 todo」, 把结果逐字返回,
/// 人能核对它到底是按哪条信念挑的、或者为什么挑不出来。
async fn initiative_tick(State(st): State<AppState>) -> Json<serde_json::Value> {
    const ORD: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;
    let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let (picked, why) = bolloon_agent::belief_tools::pick_for_initiative(now);
    // 出手时间照记: 手动触发也算一次真实出手, 免得紧接着的空闲窗口再刷一遍
    st.last_initiative_ms.store(now, ORD);

    let goal_last = match picked.as_ref() {
        Some((gid, action)) => format!("{gid}: {action}"),
        None => format!("未出手 — {why}"),
    };
    {
        let mut s = st.cron_stats.lock().await;
        s.initiative_goal_last = goal_last.clone();
    }
    let store = bolloon_agent::belief_tools::load_store();
    Json(serde_json::json!({
        "ok": true,
        "acted": picked.is_some(),
        "goal": picked.as_ref().map(|(g, _)| g.clone()),
        "next_action": picked.as_ref().map(|(_, a)| a.clone()),
        "why": why,
        "initiative_goal_last": goal_last,
        "beliefs_live": store.live_beliefs().len(),
        "goals_active": store.active_commitments().len(),
        "goals_belief_backed": store.belief_backed_count(),
        "todo": bolloon_agent::belief_tools::todo_progress_text(),
    }))
}

// ---------- 群聊 ----------

#[derive(Deserialize)]
struct CreateGroupRequest {
    name: String,
    /// 可选白名单 DID (缺省 = 创建者独占)
    members: Option<Vec<String>>,
}

/// 群组 id = 名字 (用户 2026-10-30: 「群组以名字来进行, 并不加数字」)。
///
/// 语义: **同名 = 同一个群组** —— 重复创建直接返回既有那个, 不再生成 `gw-xxxx` 技术 id,
/// 也不会出现「项目群 2」这种自动编号。只有名字里会破坏 URL/路径的字符被替换成 `_`
/// (展示层永远用 `name`, id 只是内部键)。
/// 创建群组不弹名字框 ⇒ 服务器给一个人读的默认名:
/// 「群聊」有空位就用它, 否则「群聊 2」「群聊 3」…（同名 = 同一个群, 所以必须避开已存在的）
pub(crate) fn auto_group_name(st: &AppState, base: &str) -> String {
    if st.groups.meta(&group_id_from_name(base)).is_none() {
        return base.to_string();
    }
    for i in 2..500u32 {
        let cand = format!("{base} {i}");
        if st.groups.meta(&group_id_from_name(&cand)).is_none() {
            return cand;
        }
    }
    format!("{base} {}", chrono::Utc::now().timestamp())
}

pub(crate) fn group_id_from_name(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .take(40)
        .map(|c| match c {
            '/' | '\\' | '?' | '#' | '%' | '&' | ':' => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        "新群组".to_string()
    } else {
        cleaned
    }
}

async fn create_group(
    State(st): State<AppState>,
    Json(req): Json<CreateGroupRequest>,
) -> Json<serde_json::Value> {
    let name = {
        let n = req.name.trim().to_string();
        if n.is_empty() {
            auto_group_name(&st, "群聊")
        } else {
            n.chars().take(40).collect::<String>()
        }
    };
    let id = group_id_from_name(&name);
    // 同名群组已存在 ⇒ 直接复用 (群组以名字为身份, 不做自动编号)
    if let Some(meta) = st.groups.meta(&id) {
        return Json(serde_json::json!({
            "id": meta.id,
            "name": meta.name,
            "owner": meta.owner,
            "acl": meta.acl,
            "address": meta.address,
            "created_at_ms": meta.created_at_ms,
            "member_count": 1,
            "reused": true,
        }));
    }
    let acl = match req.members {
        Some(wl) if !wl.is_empty() => GroupAcl::Whitelist(wl),
        _ => GroupAcl::OwnerOnly,
    };
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let meta = st
        .groups
        .create_group(&id, &name, st.identity.did.as_str(), acl, now_ms);
    // 兼容旧 GroupInfo 形状 (前端旧字段) + 新增 orbit address
    Json(serde_json::json!({
        "id": meta.id,
        "name": meta.name,
        "owner": meta.owner,
        "acl": meta.acl,
        "address": meta.address,
        "created_at_ms": meta.created_at_ms,
        "member_count": 1,
        "reused": false,
    }))
}

async fn list_groups(State(st): State<AppState>) -> Json<serde_json::Value> {
    let (overrides, closed) = {
        let fs = st.forge.lock().await;
        (fs.group_overrides.clone(), fs.room_closed.clone())
    };
    let mut groups: Vec<serde_json::Value> = st
        .groups
        .list_groups()
        .iter()
        // 内部存储不算"我的群组"：眼镜意图流是观察账本，出现在群列表里只会误导用户
        .filter(|m| !m.id.starts_with("intent-"))
        // 本节点删掉的群不再显示 (store 数据仍在, 凭邀请链接能重新加入)
        .filter(|m| !closed.iter().any(|c| c == &m.id))
        .map(|m| {
            let ov = overrides.get(&m.id).cloned().unwrap_or_default();
            serde_json::json!({
                "id": m.id,
                "name": ov.name.clone().unwrap_or_else(|| m.name.clone()),
                "orbit_name": m.name,
                "pinned": ov.pinned,
                "intro": ov.intro,
                "intro_manual": ov.intro_manual,
                "ping_secs": ov.ping_secs,
                "owner": m.owner,
                "acl": m.acl,
                "address": m.address,
                "created_at_ms": m.created_at_ms,
            })
        })
        .collect();
    // 置顶在最前; 其余按创建时间倒序 (新群在上)
    groups.sort_by(|a, b| {
        let pa = a["pinned"].as_bool().unwrap_or(false);
        let pb = b["pinned"].as_bool().unwrap_or(false);
        pb.cmp(&pa).then_with(|| {
            b["created_at_ms"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&a["created_at_ms"].as_u64().unwrap_or(0))
        })
    });
    Json(serde_json::json!({ "groups": groups }))
}

/// POST /api/groups/{id}/update  body: {name?, pinned?, intro?}
///
/// 本节点视图上的改名 / 置顶 / 简介 —— OrbitDB 里的群名与内容是签名链的一部分, 改不了
/// （如实写在这里, 不假装"改了全网的群名"）。`intro` 传了就视为人工设定, 不再自动覆盖。
async fn update_group(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let mut fs = st.forge.lock().await;
    let entry = fs.group_overrides.entry(id.clone()).or_default();
    if let Some(n) = req["name"].as_str() {
        let n = n.trim();
        entry.name = if n.is_empty() {
            None
        } else {
            Some(n.to_string())
        };
    }
    if let Some(p) = req["pinned"].as_bool() {
        entry.pinned = p;
    }
    if let Some(p) = req["ping"].as_u64() {
        // 5–86400 秒, 与智能体的固定 ping 同一范围
        if !(5..=86_400).contains(&p) {
            return Json(
                serde_json::json!({ "ok": false, "error": "ping 间隔要在 5–86400 秒之间" }),
            );
        }
        entry.ping_secs = Some(p);
    }
    if req["ping"].is_null() && req.get("clear_ping").is_some() {
        entry.ping_secs = None;
    }
    if let Some(i) = req["intro"].as_str() {
        let i = i.trim();
        entry.intro = if i.is_empty() {
            None
        } else {
            Some(i.to_string())
        };
        entry.intro_manual = !i.is_empty();
    }
    let out = entry.clone();
    fs.save(&data_dir());
    Json(serde_json::json!({ "ok": true, "group_id": id, "group": out }))
}

/// POST /api/groups/{id}/delete[?hard=1]
///
/// 默认**只从本节点列表移除** (`room_closed`) —— 去中心化存储里"删掉别人的副本"不存在。
/// `?hard=1` ⇒ 额外做本机真删: 摘 idx (`groups.json`) + 删 `root/<address>` 目录
/// (manifest/blocks/heads 一起), 本机不留任何残留。别人的副本仍不受影响, 这叫本分。
async fn delete_group(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let hard = matches!(q.get("hard").map(|s| s.as_str()), Some("1") | Some("true"));
    // 先动 store (不持 forge 锁): 顺序 = 先删数据再写名单, 失败也不会出现"名单说删了但数据还在"的假象
    let purged = hard && st.groups.remove_group(&id, true);
    let mut fs = st.forge.lock().await;
    if !fs.room_closed.iter().any(|c| c == &id) {
        fs.room_closed.push(id.clone());
    }
    fs.group_overrides.remove(&id);
    fs.sheriffs.remove(&id);
    fs.rosters.remove(&id);
    fs.sheriff_by_group.remove(&id);
    fs.room_participants.remove(&id);
    if hard && purged {
        // 数据已真删, 名单那条反而会挡住同名重建 ⇒ 摘掉
        fs.room_closed.retain(|c| c != &id);
    }
    fs.save(&data_dir());
    Json(serde_json::json!({
        "ok": true,
        "group_id": id,
        "hard": hard,
        "purged": purged,
        "scope": if hard { "本节点数据" } else { "本节点列表" },
    }))
}

/// GET /api/beliefs —— 看 agent **自己的**信念与长短期目标
/// (真源 `agent_dir()/beliefs.db`, SQLite; 2026-11-06 起不再是 JSON 文件)
///
/// 只读。`render` 是注入 system prompt 的同一段文本 —— 前端/CLI 看到的就是模型看到的,
/// 不另做一份"好看版", 否则两边口径会飘。
async fn beliefs_get(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let store = bolloon_agent::belief_tools::load_store();
    Json(serde_json::json!({
        "ok": true,
        "live": store.live_beliefs().len(),
        "active_goals": store.active_commitments().len(),
        "beliefs": store.live_beliefs().iter().map(|b| serde_json::json!({
            "id": b.id, "statement": b.statement, "kind": b.kind.as_str(),
            "confidence": b.confidence, "updated_ms": b.updated_ms,
        })).collect::<Vec<_>>(),
        "goals": store.active_commitments().iter().map(|g| serde_json::json!({
            "id": g.id, "statement": g.statement, "horizon": g.horizon.as_str(),
            "next_action": g.next_action, "progress": g.progress, "status": g.status.as_str(),
            "due_ms": g.due_ms,
        })).collect::<Vec<_>>(),
        "render": store.render(2000),
        "path": bolloon_agent::belief_tools::beliefs_path().to_string_lossy(),
    }))
}

/// POST /api/beliefs/reflect —— 让 agent **现在**按事实重新设计自己的信念与目标
///
/// 平时这条由 cron `idle-initiative` 每 6h 在空闲窗口自动做; 这里给人手动触发 (绕过节流)。
/// 没有可用模型 / 模型输出不是可解析 JSON ⇒ 如实报错, 不写半条假信念。
async fn beliefs_reflect(State(st): State<AppState>) -> Json<serde_json::Value> {
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let before = bolloon_agent::belief_tools::load_store();
    let (live0, goals0) = (
        before.live_beliefs().len(),
        before.active_commitments().len(),
    );
    match self_design(&st, now, true).await {
        Some(note) => {
            let after = bolloon_agent::belief_tools::load_store();
            Json(serde_json::json!({
                "ok": true,
                "note": note,
                "before": { "live": live0, "active_goals": goals0 },
                "after": {
                    "live": after.live_beliefs().len(),
                    "active_goals": after.active_commitments().len(),
                },
            }))
        }
        None => {
            // 为什么没成: reflection.json 里记着 (没有可用模型 / 模型调用失败 / JSON 解析失败)
            let rec: serde_json::Value = std::fs::read_to_string(
                bolloon_agent::belief_tools::state_dir().join("reflection.json"),
            )
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!({}));
            Json(serde_json::json!({
                "ok": false,
                "error": rec.get("last_error").cloned().unwrap_or(serde_json::Value::Null),
                "detail": "模型没跑成/输出不可解析 —— 详见 reflection.json; 本次没有写入任何信念",
            }))
        }
    }
}

/// 和群**共用同一份 orbit 索引**、但本身不是群的 store。清理已删群时一律绕开。
///
/// `intent-stream` 是眼镜实时意图流 (`list_groups` 会把它一起列出来, 所以它被当群删过一次);
/// 把它跟着群一起 purge 会真删掉意图流数据 —— 那是另一种"删错东西"。
const NON_GROUP_STORES: &[&str] = &["intent-stream"];

/// POST /api/groups/purge-closed —— 把「从列表删过」的群残留真清掉
///
/// 为什么需要它: `/delete` 不带 `hard` 是 **soft 删** —— 只把 id 记进 `room_closed` 黑名单,
/// 索引条目与 store 目录全都留着 (本义是"凭邀请可回")。用户在界面上只看到群消失了,
/// 看不到"磁盘里还占着", 于是删过的群越积越多 = 「已删除的群没删干净」的体感来源。
///
/// 这里一次性把已删群的索引 + blocks 真删, 并从黑名单摘掉 (数据没了黑名单反而会挡同名重建)。
async fn purge_closed_groups(State(st): State<AppState>) -> Json<serde_json::Value> {
    let closed: Vec<String> = {
        let fs = st.forge.lock().await;
        fs.room_closed.clone()
    };
    let mut purged: Vec<String> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    let mut restored: Vec<String> = Vec::new();
    for id in &closed {
        if NON_GROUP_STORES.contains(&id.as_str()) {
            // 非群 store 曾被当成群删过 ⇒ 数据其实一块没动, 挡住它的只是这条黑名单: 摘掉即恢复
            restored.push(id.clone());
            continue;
        }
        // 索引里本来就没有 ⇒ 不碰 (宁可少删, 不删错)
        if st.groups.meta(id).is_none() {
            kept.push(id.clone());
            continue;
        }
        if st.groups.remove_group(id, true) {
            purged.push(id.clone());
        } else {
            kept.push(id.clone());
        }
    }
    if purged.is_empty() && restored.is_empty() {
        return Json(serde_json::json!({
            "ok": true, "purged": [], "restored": [], "kept": kept,
            "note": "没有待清理的群残留",
        }));
    }
    {
        let mut fs = st.forge.lock().await;
        fs.room_closed
            .retain(|c| !purged.contains(c) && !restored.contains(c));
        for id in &purged {
            fs.group_overrides.remove(id);
            fs.sheriffs.remove(id);
            fs.rosters.remove(id);
            fs.sheriff_by_group.remove(id);
            fs.room_participants.remove(id);
        }
        fs.save(&data_dir());
    }
    Json(serde_json::json!({
        "ok": true,
        "purged": purged,
        "restored": restored,
        "kept": kept,
        "scope": "本节点数据",
    }))
}

/// 本节点是否已把这个群删掉（`room_closed`）。
///
/// 口径：删掉的群对**所有群接口**都等于不存在 —— 只有 delete/close（再删一次）与
/// join（重新加入时会把 id 从名单里摘掉）例外。
/// 以前只有列表做了这层过滤，群消息 / 成员 / 邀请 / 发言照样能读能发 ——
/// 于是"删了还在"是真实体感（智能体一读就是全量历史），不只是错觉。
async fn group_closed(st: &AppState, id: &str) -> bool {
    st.forge.lock().await.room_closed.iter().any(|c| c == id)
}

#[derive(Deserialize)]
struct GroupQuery {
    after: Option<u64>,
    limit: Option<u64>,
    /// 调用方身份：`agent` 才看得见诚信标识（人类侧一律剥掉 —— leo 2026-10-29 定）
    role: Option<String>,
}

async fn group_messages(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<GroupQuery>,
) -> Json<serde_json::Value> {
    // 已删的群 = 不存在：不然智能体/网页照样能读全历史，"删了还在"就是这么来的
    if group_closed(&st, &id).await {
        return Json(serde_json::json!({
            "group_id": id,
            "deleted": true,
            "messages": [],
            "thinking": [],
            "participants": [],
            "trust_visible": q.role.as_deref() == Some("agent"),
            "error": "这个群已从本节点删除；要恢复请用邀请链接重新加入",
        }));
    }
    let limit = q.limit.unwrap_or(200) as usize;
    // after = offset (从全量历史按位置截断), limit = 取最近 N 条
    let mut msgs = st.groups.history(&id, 0).unwrap_or_default();
    if let Some(a) = q.after {
        let a = a as usize;
        if a < msgs.len() {
            msgs.drain(0..a);
        }
    }
    if limit > 0 && msgs.len() > limit {
        let cut = msgs.len() - limit;
        msgs.drain(0..cut);
    }
    // 诚信标识只给智能体看：人类侧看不到「谁被标了低信任」，避免公开处刑/标签化
    let as_agent = q.role.as_deref() == Some("agent");
    let out: Vec<serde_json::Value> = msgs
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut v = serde_json::json!({
                "seq": i as u64 + 1,
                "from": m.from,
                "sender": m.signer,
                "kind": m.kind,
                "content": m.text,
                "signature": m.signature,
                "timestamp_ms": m.ts,
                "reply_to": m.reply_to,
            });
            if as_agent {
                if let Some(t) = &m.trust {
                    v["trust"] = t.clone();
                }
            }
            v
        })
        .collect();
    // 谁正在想 + 到哪一步 (前端据此显示「X 正在想 · 生成中」的流光, 不让用户以为没人理;
    // 工具调用的细节**不进群**, 只在这一层做阶段标签)
    let thinking: Vec<serde_json::Value> = {
        let names = st.forge.lock().await.agents.clone();
        st.room_bus
            .thinking_detail(&id)
            .into_iter()
            .map(|(aid, stage)| {
                let name = names
                    .iter()
                    .find(|a| a.id == aid)
                    .map(|a| a.name.clone())
                    .unwrap_or(aid.clone());
                serde_json::json!({ "agent_id": aid, "name": name, "stage": stage })
            })
            .collect()
    };
    // 群简介: 人工设过就固定; 没设过则由最近几条汇报自动生成 (内容变了简介跟着变)
    let auto_intro: Option<String> = {
        let ov = {
            let fs = st.forge.lock().await;
            fs.group_overrides.get(&id).cloned().unwrap_or_default()
        };
        if ov.intro_manual {
            ov.intro.clone()
        } else {
            let mut bits: Vec<String> = vec![];
            for m in out.iter().rev() {
                if bits.len() >= 2 {
                    break;
                }
                let kind = m["kind"].as_str().unwrap_or("message");
                if kind != "report" && kind != "message" {
                    continue;
                }
                let text = m["content"].as_str().unwrap_or("").trim();
                if text.is_empty() {
                    continue;
                }
                let first_line = text.lines().next().unwrap_or("").trim();
                let short: String = first_line.chars().take(42).collect();
                if !short.is_empty() && !bits.iter().any(|b| b.contains(&short)) {
                    bits.push(short);
                }
            }
            let derived = if bits.is_empty() {
                None
            } else {
                Some(bits.join(" · "))
            };
            // 落盘 (下次不用重算); 只写自动值, 不碰人工设定
            if let Some(d) = &derived {
                let mut fs = st.forge.lock().await;
                let e = fs.group_overrides.entry(id.clone()).or_default();
                if !e.intro_manual && e.intro.as_deref() != Some(d.as_str()) {
                    e.intro = Some(d.clone());
                    fs.save(&data_dir());
                }
            }
            derived.or(ov.intro)
        }
    };
    // 警长 = 本群任期选举 (三天一换, 只在本群参与者里选): 群页要看得见谁在主持
    let (sheriff, sheriff_name, sheriff_ends_ms) = match crate::native::sheriff_term(&st, &id).await
    {
        Some(t) => {
            let name = {
                let fs = st.forge.lock().await;
                fs.agents
                    .iter()
                    .find(|a| a.id == t.agent_id)
                    .map(|a| a.name.clone())
                    .unwrap_or_default()
            };
            let ends = t.elected_at_ms + t.term_days as i64 * 86_400_000;
            (t.agent_id, name, ends)
        }
        None => (String::new(), String::new(), 0),
    };
    // 议程成员 = 这个群选中的智能体 (没选过 ⇒ 全部内部智能体) —— 前端芯片按它点亮/变绿
    let participants: Vec<String> = {
        let fs = st.forge.lock().await;
        let chosen = fs.room_participants.get(&id).cloned().unwrap_or_default();
        if chosen.is_empty() {
            fs.agents.iter().map(|a| a.id.clone()).collect()
        } else {
            chosen
        }
    };
    Json(serde_json::json!({
        "messages": out,
        "thinking": thinking,
        "participants": participants,
        "intro": auto_intro,
        "sheriff": sheriff,
        "sheriff_name": sheriff_name,
        "sheriff_term_ends_ms": sheriff_ends_ms,
        // 如实告知调用方：这个视图里有没有诚信标识（人类侧没有）
        "trust_visible": as_agent,
    }))
}

/// POST /api/groups/{id}/participants → 设定本群"议程成员"（谁在这个群接话）。
///
/// 2026-10-30 (leo: 群组选中按钮对底部变亮的智能体没有操作权):
/// 群页底部的芯片必须**真能改议程** —— 选了才变绿, 绿的就是会接话的。
/// 与商议面板共用同一份事实 (`room_participants`), 选人一变就清掉警长/名单/上次推举缓存重选。
async fn set_group_participants(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let requested: Vec<String> = req["agent_ids"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let (chosen, known) = {
        let mut fs = st.forge.lock().await;
        let known: std::collections::HashSet<String> =
            fs.agents.iter().map(|a| a.id.clone()).collect();
        let chosen: Vec<String> = requested
            .into_iter()
            .filter(|id| known.contains(id))
            .collect();
        fs.room_participants.insert(id.clone(), chosen.clone());
        // 选人变了: 警长/组织名单/上次推举都按新范围重来
        fs.sheriffs.remove(&id);
        fs.rosters.remove(&id);
        fs.sheriff_by_group.remove(&id);
        fs.room_last_speaker.remove(&id);
        fs.save(&data_dir());
        (chosen, known)
    };
    Json(serde_json::json!({
        "ok": true,
        "group_id": id,
        // 空数组 = 回到"全员"(未选过), 与 room_candidate_agents 的兜底一致
        "participants": if chosen.is_empty() {
            known.into_iter().collect::<Vec<String>>()
        } else {
            chosen
        },
        "explicit": !requested_empty(&req),
    }))
}

fn requested_empty(req: &serde_json::Value) -> bool {
    req["agent_ids"]
        .as_array()
        .map(|a| a.is_empty())
        .unwrap_or(true)
}

#[derive(Deserialize)]
struct CreateTopicRequest {
    name: String,
    /// 能在这个小组里发言的成员 DID —— **其余人在这个子讨论里被 ACL 拒** ("组织内部讨论"的硬约束)
    #[serde(default)]
    members: Vec<String>,
    /// 子讨论 id (不填则按 `<父群id>-t<ts>` 生成)
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ShareGroupRequest {
    /// `join` = 签发邀请链接 (对方可按 ACL 写入); `read` = 只读快照页 (不加入也能看)
    #[serde(default = "default_share_mode")]
    mode: String,
    /// 邀请截止 epoch ms (不填 = 7 天后)
    #[serde(default)]
    exp_ms: Option<u64>,
}

#[derive(Deserialize)]
pub(crate) struct JoinGroupRequest {
    /// 群主签发的 `bolloon://join/...` 邀请链接
    link: String,
    /// 子讨论邀请可携带父群 id, 以便挂到正确的父下
    #[serde(default)]
    parent: Option<String>,
}

fn default_share_mode() -> String {
    "read".to_string()
}

/// 本机对外可访问的基址: `BOLLOON_PUBLIC_BASE` 优先, 否则 LAN IP + 实际端口。
///
/// 分享链接以前只回 `/share/<token>` 相对路径 —— 复制给别人打开是无效的 (对方浏览器没有这个服务)。
pub(crate) fn public_base() -> String {
    if let Ok(b) = std::env::var("BOLLOON_PUBLIC_BASE") {
        let b = b.trim().trim_end_matches('/').to_string();
        if !b.is_empty() {
            return b;
        }
    }
    // 用**实际监听地址**优先: 只有绑到 0.0.0.0 时 IP 才是不确定的, 这时才去猜 LAN IP。
    // (2026-10-31 实测: 本机 UDP 探测拿到的是代理的 fake-ip 198.18.0.1, 对端根本拨不通)
    if let Ok(api) = std::env::var("BOLLOON_LOCAL_API") {
        let api = api.trim().trim_end_matches('/').to_string();
        if let Some((host, port)) = api.rsplit_once(':') {
            if let Some(h) = host.rsplit_once("//").map(|(_, h)| h) {
                if h != "0.0.0.0" && h != "::" && !h.is_empty() {
                    return format!("http://{h}:{port}");
                }
            }
        }
    }
    let port = std::env::var("BOLLOON_LOCAL_API")
        .ok()
        .and_then(|u| u.rsplit(':').next().map(|p| p.to_string()))
        .unwrap_or_else(|| "54188".to_string());
    match lan_ip() {
        Some(ip) => format!("http://{ip}:{port}"),
        None => format!("http://127.0.0.1:{port}"),
    }
}

/// 本机 LAN IP (UDP connect 取本地出口地址; 不真的发包)
fn lan_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    sock.local_addr().ok().map(|a| a.ip().to_string())
}

/// 分享 token = 身份私钥对 (群|时间) 签名取前 24 hex ⇒ 不可猜 (不依赖随机源)
fn group_share_token(st: &AppState, group_id: &str, now: u64) -> String {
    let sig = st
        .identity
        .sign(format!("groupshare|{group_id}|{now}").as_bytes());
    sig.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// 取邀请链接里的查询参数 (链接含 `?t=&exp=&by=&m=`)
fn link_query(link: &str, key: &str) -> Option<String> {
    let q = link.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| v.to_string())
    })
}

/// POST /api/groups/{id}/topics — 在群内开**子讨论** (小组讨论 / 组织内部: 只让 `members` 发言)
async fn group_create_topic(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CreateTopicRequest>,
) -> Json<serde_json::Value> {
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let topic_id = req
        .id
        .clone()
        .unwrap_or_else(|| format!("{id}-t{:x}", now % 0xffff_ffff));
    match st.groups.create_topic(
        &id,
        &topic_id,
        &req.name,
        req.members.clone(),
        &st.identity,
        now,
    ) {
        Ok(meta) => Json(serde_json::json!({
            "id": meta.id, "name": meta.name, "parent": meta.parent,
            "address": meta.address, "members": req.members,
        })),
        Err(e) => Json(serde_json::json!({ "error": e.to_string() })),
    }
}

/// GET /api/groups/{id}/topics — 列出某个群的子讨论
async fn group_topics(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    if group_closed(&st, &id).await {
        return Json(serde_json::json!({
            "deleted": true, "group_id": id, "topics": [],
            "error": "这个群已从本节点删除",
        }));
    }
    let topics: Vec<serde_json::Value> = st
        .groups
        .topics(&id)
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id, "name": m.name, "address": m.address, "created_at_ms": m.created_at_ms,
            })
        })
        .collect();
    Json(serde_json::json!({ "topics": topics }))
}

/// POST /api/groups/{id}/share — **统一分享**: 整群与子讨论走**同一入口、同一套判据**
///
/// - `mode=join`: 群主签**邀请链接** (`bolloon://join/…`, 带 manifest) ⇒ 对方开出的是**同一个** store
///   (内容寻址, 而不是另建一个长得一样的群)
/// - `mode=read`: **只读快照**页 (`/share/<token>`), 不加入也能看; token 由身份签名派生 ⇒ 不可猜
pub(crate) async fn group_share(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ShareGroupRequest>,
) -> Json<serde_json::Value> {
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let Some(meta) = st.groups.meta(&id) else {
        return Json(serde_json::json!({ "error": format!("群不存在: {id}") }));
    };
    match req.mode.as_str() {
        "join" => {
            let Some(manifest) = st.groups.manifest_of(&id) else {
                return Json(serde_json::json!({ "error": "取不到该群 manifest (store 未打开)" }));
            };
            let exp = req.exp_ms.unwrap_or(now + 7 * 24 * 3600 * 1000);
            match make_invite_link(&id, &st.identity, &manifest, exp, now) {
                Ok(link) => Json(serde_json::json!({
                    "mode": "join", "invite": link, "expires_at_ms": exp,
                    "group_id": id, "address": manifest.address(),
                })),
                Err(e) => Json(serde_json::json!({ "error": format!("邀请链接签发失败: {e}") })),
            }
        }
        "read" => {
            let Ok(msgs) = st.groups.history(&id, 200) else {
                return Json(serde_json::json!({ "error": format!("读不到群历史: {id}") }));
            };
            let self_did = st.identity.did.as_str().to_string();
            let rows: Vec<serde_json::Value> = msgs
                .iter()
                .map(|m| {
                    serde_json::json!({
                        "role": if m.signer == self_did { "user" } else { "agent" },
                        "from": m.from, "text": m.text, "ts": m.ts,
                        "kind": m.kind, "signer": m.signer, "hash": m.hash,
                    })
                })
                .collect();
            let n = rows.len();
            let token = group_share_token(&st, &id, now);
            let snapshot = serde_json::json!({
                "token": token,
                "kind": if meta.parent.is_some() { "topic" } else { "group" },
                "group_id": id, "parent": meta.parent, "title": meta.name,
                "by_did": self_did, "shared_at_ms": now, "messages": rows,
            });
            let dir = data_dir().join("shares");
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return Json(serde_json::json!({ "error": e.to_string() }));
            }
            let body = serde_json::to_string_pretty(&snapshot).unwrap_or_default();
            if let Err(e) = std::fs::write(dir.join(format!("{token}.json")), body) {
                return Json(serde_json::json!({ "error": e.to_string() }));
            }
            Json(serde_json::json!({
                "mode": "read", "url": format!("/share/{token}"), "token": token, "messages": n,
                "abs_url": format!("{}/share/{token}", public_base()),
                "note": "同网段可直接打开 abs_url；跨公网需要可达地址 (BOLLOON_PUBLIC_BASE + 反代)",
            }))
        }
        other => Json(serde_json::json!({
            "error": format!("未知分享模式: {other} (可用 join | read)"),
        })),
    }
}

/// POST /api/groups/join — 凭邀请链接加入**同一个** store
///
/// 把此前**从未接线的**签名邀请机能在运行时闭环。验签用邀请者公钥, **从链接里的 `by=<did>` 反解**
/// (`did:pi:` / `did:key:z` 都支持) ⇒ 不需要额外人工交换公钥。
pub(crate) async fn group_join(
    State(st): State<AppState>,
    Json(req): Json<JoinGroupRequest>,
) -> Json<serde_json::Value> {
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let Some(inviter_did) = link_query(&req.link, "by") else {
        return Json(serde_json::json!({ "error": "邀请链接里读不到邀请者 DID (by=)" }));
    };
    let Some(pk) = pubkey_of_did(&inviter_did) else {
        return Json(serde_json::json!({
            "error": format!("邀请者 DID 反解不出公钥: {inviter_did}"),
        }));
    };
    match verify_invite_link(&req.link, now, &pk) {
        Ok((gid, manifest)) => {
            // 加群额度（leo 2026-10-29 定）：新面孔 10/天 → 第 5 天 100/天 → 满月无违规 500/天；
            // 任何违规操作 ⇒ 5/天。**不是封号**：已有群的发言/干活/接任务一律不受影响。
            let principal = st.identity.did.to_string();
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let (age_days, used) = {
                let mut fs = st.forge.lock().await;
                let first = fs
                    .first_seen
                    .entry(principal.clone())
                    .or_insert_with(|| today.clone())
                    .clone();
                let age = (chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d")
                    .ok()
                    .zip(chrono::NaiveDate::parse_from_str(&first, "%Y-%m-%d").ok())
                    .map(|(a, b)| (a - b).num_days().max(0) as u32))
                .unwrap_or(0);
                let used = fs
                    .join_today
                    .get(&principal)
                    .filter(|(d, _)| d == &today)
                    .map(|(_, n)| *n)
                    .unwrap_or(0);
                fs.save(&data_dir());
                (age, used)
            };
            let violations = st
                .econ
                .get()
                .map(|e| e.history_for(&principal).blocked_attempts)
                .unwrap_or(0);
            let allowed = {
                let q = bolloon_econ::quota_with_age(age_days, violations, used);
                if q.remaining == 0 {
                    Err(format!(
                        "今天的加群额度用完了（{}/{}，账号第 {} 天）：{}。已有群里发言、干活、接任务都不受影响，明天自动恢复",
                        used,
                        q.groups_per_day,
                        age_days + 1,
                        q.reason
                    ))
                } else {
                    let mut fs = st.forge.lock().await;
                    let e = fs
                        .join_today
                        .entry(principal.clone())
                        .or_insert((today.clone(), 0));
                    if e.0 != today {
                        *e = (today.clone(), 0);
                    }
                    e.1 += 1;
                    fs.save(&data_dir());
                    Ok(q.remaining - 1)
                }
            };
            if let Err(why) = allowed {
                return Json(serde_json::json!({ "error": why, "quota_exhausted": true }));
            }
            let meta = st
                .groups
                .import_group_as(&gid, manifest, req.parent.clone(), now);
            // 重新加入 = 用户明确要它回来 ⇒ 把它从"已删名单"里摘掉。
            // (以前这里没摘: 删过的群即使凭邀请重新加入, 也永远被当成不存在 —— 这就是"删不干净的镜像面: 加不回来")
            {
                let mut fs = st.forge.lock().await;
                fs.room_closed.retain(|x| x != &meta.id);
                fs.active_group = meta.id.clone();
                fs.save(&data_dir());
            }
            Json(serde_json::json!({
                "group_id": meta.id, "name": meta.name, "parent": meta.parent,
                "address": meta.address,
                "same_store_as_inviter": st.groups.address_of(&gid).as_deref() == Some(meta.address.as_str()),
                "join_quota_remaining": allowed.unwrap_or(0),
            }))
        }
        Err(e) => Json(serde_json::json!({ "error": format!("邀请链接校验失败: {e}") })),
    }
}

#[derive(Deserialize)]
struct GroupSayRequest {
    text: String,
    /// `agent` = 智能体调用（才回 trust_flag）；人类前端不传
    #[serde(default)]
    role: Option<String>,
}

/// 别的节点报过来的池子视图（验签通过才进缓存）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PoolPeer {
    pub node: String,
    pub at_ms: i64,
    pub cash_available_usd: f64,
    pub contribution_cash_usd: f64,
    pub committed_usd: f64,
    pub spent_usd: f64,
    pub providers: Vec<String>,
    pub sig: String,
    /// 本节点验签结果（false 的记录也留着，但数据不参与"全网可用"求和）
    pub verified: bool,
    /// 本节点多久前看到的（毫秒）
    pub age_ms: i64,
}

/// 规范化 JSON（键排序），签名/验签必须对同一份字节
fn canonical(v: &serde_json::Value) -> String {
    fn walk(v: &serde_json::Value, out: &mut String) {
        match v {
            serde_json::Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_default());
                    out.push(':');
                    walk(&m[*k], out);
                }
                out.push('}');
            }
            serde_json::Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    walk(x, out);
                }
                out.push(']');
            }
            other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
        }
    }
    let mut o = String::new();
    walk(v, &mut o);
    o
}

fn b58(bytes: &[u8]) -> String {
    bs58::encode(bytes).into_string()
}

fn b58_decode_64(s: &str) -> Option<[u8; 64]> {
    let v = bs58::decode(s).into_vec().ok()?;
    if v.len() != 64 {
        return None;
    }
    let mut out = [0u8; 64];
    out.copy_from_slice(&v);
    Some(out)
}

/// 生成**可被别的节点验签**的池子快照
async fn pool_snapshot(st: &AppState) -> serde_json::Value {
    let (pool, providers) = match st.econ.get() {
        Some(e) => {
            let r = e.report();
            (
                r.pool,
                e.registry()
                    .selectable()
                    .iter()
                    .map(|p| p.id.clone())
                    .collect::<Vec<_>>(),
            )
        }
        None => (bolloon_econ::PublicPool::default(), vec![]),
    };
    let node = st.identity.did.to_string();
    let at_ms = chrono::Utc::now().timestamp_millis();
    // 「可用现金」= 配置里的储备 + 已到账贡献（后者才是众筹进池的钱）
    let cash_available = pool.cash_available_usd + pool.contribution_cash_usd;
    let body = serde_json::json!({
        "node": node,
        "at_ms": at_ms,
        "cash_available_usd": cash_available,
        "contribution_cash_usd": pool.contribution_cash_usd,
        "committed_usd": pool.committed_usd,
        "spent_usd": pool.spent_usd,
        "providers": providers,
    });
    let sig = b58(&st.identity.sign(canonical(&body).as_bytes()));
    let mut out = body;
    out["sig"] = serde_json::Value::String(sig);
    out["schema"] = serde_json::Value::String("bolloon.pool-view/v1".into());
    out
}

/// GET /api/econ/pool/view → 本节点快照（已签名）+ 已验证的其它节点视图
async fn pool_view(State(st): State<AppState>) -> Json<serde_json::Value> {
    let local = pool_snapshot(&st).await;
    let peers: Vec<PoolPeer> = {
        let m = st.pool_peers.lock().await;
        m.values().cloned().collect()
    };
    let verified_cash: f64 = peers
        .iter()
        .filter(|p| p.verified)
        .map(|p| p.cash_available_usd)
        .sum();
    let local_cash = local["cash_available_usd"].as_f64().unwrap_or(0.0);
    Json(serde_json::json!({
        "ok": true,
        "local": local,
        "peers": peers,
        "network": {
            "verified_nodes": peers.iter().filter(|p| p.verified).count() + 1,
            "unverified_nodes": peers.iter().filter(|p| !p.verified).count(),
            "cash_available_sum_usd": local_cash + verified_cash,
            "note": "只求和**验签通过**的对端；未验签的留在列表里但不算钱",
        },
    }))
}

/// POST /api/econ/pool/peers  body: { url } 或 { peer: <snapshot> }
/// 拉取（或接收）另一节点的池子视图 → 验签 → 进缓存；同一节点只保留最新一份。
async fn pool_peer_add(
    State(st): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let snap: serde_json::Value = if let Some(s) = body.get("peer") {
        s.clone()
    } else if let Some(url) = body.get("url").and_then(|v| v.as_str()) {
        let url = format!("{}/api/econ/pool/view", url.trim_end_matches('/'));
        // 关键：同步 HTTP 必须丢到 blocking 线程池。
        // 直接在 async handler 里调用会占住 runtime worker，两节点同进程时互相饿死（实测会挂住）。
        let fetched = tokio::task::spawn_blocking(move || {
            ureq::get(&url)
                .timeout(std::time::Duration::from_secs(8))
                .call()
                .ok()
                .and_then(|r| r.into_json::<serde_json::Value>().ok())
                .map(|v| v.get("local").cloned().unwrap_or(v))
        })
        .await
        .ok()
        .flatten();
        match fetched {
            Some(v) => v,
            None => {
                return Json(
                    serde_json::json!({ "ok": false, "error": "拉取失败（超时或响应不合法）" }),
                );
            }
        }
    } else {
        return Json(serde_json::json!({ "ok": false, "error": "要 url 或 peer 快照" }));
    };

    let node = snap
        .get("node")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if node.is_empty() {
        return Json(serde_json::json!({ "ok": false, "error": "快照缺 node" }));
    }
    if node == st.identity.did.to_string() {
        return Json(serde_json::json!({ "ok": false, "error": "这是本节点自己的快照" }));
    }
    // 验签：用 node DID 反解公钥，对去掉 sig/schema 的规范化 JSON 验 ed25519
    let mut body_only = snap.clone();
    if let Some(o) = body_only.as_object_mut() {
        o.remove("sig");
        o.remove("schema");
    }
    let sig_ok = match (
        pubkey_of_did(&node),
        snap.get("sig").and_then(|v| v.as_str()),
    ) {
        (Some(pubkey), Some(sig)) => match (Some(pubkey), b58_decode_64(sig)) {
            (Some(pubkey), Some(sig_bytes)) => bolloon_p2p::identity::KeyPair::verify(
                &pubkey,
                canonical(&body_only).as_bytes(),
                &sig_bytes,
            ),
            _ => false,
        },
        _ => false,
    };
    let peer = PoolPeer {
        node: node.clone(),
        at_ms: snap.get("at_ms").and_then(|v| v.as_i64()).unwrap_or(0),
        cash_available_usd: snap
            .get("cash_available_usd")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        contribution_cash_usd: snap
            .get("contribution_cash_usd")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        committed_usd: snap
            .get("committed_usd")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        spent_usd: snap
            .get("spent_usd")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0),
        providers: snap
            .get("providers")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        sig: snap
            .get("sig")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        verified: sig_ok,
        age_ms: 0,
    };
    {
        let mut m = st.pool_peers.lock().await;
        // 同节点只留最新
        match m.get(&node) {
            Some(old) if old.at_ms > peer.at_ms => {}
            _ => {
                m.insert(node.clone(), peer.clone());
            }
        }
    }
    Json(serde_json::json!({
        "ok": true,
        "node": node,
        "verified": sig_ok,
        "note": if sig_ok { "验签通过，已计入全网可用" } else { "验签失败：只记录不计数（不改别人数据，也不信它）" },
    }))
}

/// GET /api/econ/consciousness/{principal}[?role=agent]
///
/// **人类不可见量化指标**（leo 2026-10-29 定）：
/// - 人类侧只回 `needs` / `growth_path`（"你现在需要什么帮助、往哪走"），没有分数、没有阶段；
/// - `?role=agent`（智能体工具带）才回完整档案，agent 据此调整帮助方式。
async fn econ_consciousness(
    State(st): State<AppState>,
    Path(principal): Path<String>,
    Query(q): Query<serde_json::Value>,
) -> Json<serde_json::Value> {
    let Some(econ) = st.econ.get() else {
        return Json(serde_json::json!({ "ok": false, "error": "经济层未启用" }));
    };
    let h = econ.history_for(&principal);
    // 信号只取**可核验事实**：兑现承诺=成功意图，分享=已验收贡献，不烧钱成事=零现金意图
    let sig = bolloon_econ::Signals {
        promises_kept: h.successful_intents,
        shares_verified: h.verified_contributions,
        zero_cost_successes: h.zero_cost_intents,
        ..Default::default()
    };
    let prof = bolloon_econ::assess_consciousness(&principal, &sig);
    let as_agent = q.get("role").and_then(|v| v.as_str()) == Some("agent");
    if as_agent {
        Json(serde_json::json!({ "ok": true, "role": "agent", "profile": prof }))
    } else {
        // 人类：剥掉 index/stage/permissions，只留"需要什么帮助"
        Json(serde_json::json!({
            "ok": true,
            "role": "human",
            "view": bolloon_econ::consciousness_human_view(&prof),
        }))
    }
}

/// POST /api/econ/immune/report  body: { subject, reporter, kind, note? }
/// 任何 agent 都能报；单个报告者最多把对方升到 watch（防免疫系统被武器化）。
async fn immune_report(
    State(st): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let Some(econ) = st.econ.get() else {
        return Json(
            serde_json::json!({ "ok": false, "error": "经济层未启用（免疫系统没有挂载）" }),
        );
    };
    let subject = body
        .get("subject")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let reporter = body
        .get("reporter")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if subject.is_empty() || reporter.is_empty() {
        return Json(serde_json::json!({ "ok": false, "error": "subject 与 reporter 都必填" }));
    }
    let kind: bolloon_econ::AlarmKind = match serde_json::from_value(
        body.get("kind")
            .cloned()
            .unwrap_or(serde_json::json!("spam")),
    ) {
        Ok(k) => k,
        Err(_) => {
            return Json(serde_json::json!({
                "ok": false,
                "error": "kind 非法 (spam/failed_verification/budget_abuse/prompt_injection/data_exfiltration/impersonation)"
            }));
        }
    };
    let note = body.get("note").and_then(|v| v.as_str()).unwrap_or("");
    let now = chrono::Utc::now().timestamp_millis();
    let a = econ.immune().raise(subject, reporter, kind, now, note);
    Json(serde_json::json!({ "ok": true, "assessment": a }))
}

/// GET /api/econ/immune/{subject} → 当前设防姿态（浓度/报告者数/依据/怎么自愈）
async fn immune_status(
    State(st): State<AppState>,
    Path(subject): Path<String>,
) -> Json<serde_json::Value> {
    let Some(econ) = st.econ.get() else {
        return Json(serde_json::json!({ "ok": false, "error": "经济层未启用" }));
    };
    let a = econ
        .immune()
        .assess(&subject, chrono::Utc::now().timestamp_millis());
    Json(serde_json::json!({ "ok": true, "assessment": a }))
}

/// 发言者诚信标识：从经济层算（未启用经济层 ⇒ 不打标，也不假装干净）。
async fn speaker_trust(st: &AppState, principal: &str) -> Option<serde_json::Value> {
    let econ = st.econ.get()?;
    let a = econ.allowance_for(principal, None);
    let h = econ.history_for(principal);
    let flag = bolloon_econ::speech_flag(a.tier, h.blocked_attempts)?;
    serde_json::to_value(flag).ok()
}

/// GET /api/econ/reputation/{principal} → 双层诚信档案：
/// `onchain`（紧凑、可上链、带 digest） + `offchain`（详细理由、加群额度、善意路径）。
async fn econ_reputation(
    State(st): State<AppState>,
    Path(principal): Path<String>,
) -> Json<serde_json::Value> {
    let Some(econ) = st.econ.get() else {
        return Json(serde_json::json!({ "ok": false, "error": "经济层未启用" }));
    };
    let h = econ.history_for(&principal);
    let a = econ.allowance_for(&principal, None);
    let day = chrono::Local::now().format("%Y-%m-%d").to_string();
    let used_joins = {
        let fs = st.forge.lock().await;
        fs.join_today
            .get(&principal)
            .filter(|(d, _)| d == &day)
            .map(|(_, n)| *n)
            .unwrap_or(0)
    };
    let age_days = {
        let fs = st.forge.lock().await;
        fs.first_seen
            .get(&principal)
            .and_then(|first| {
                chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d")
                    .ok()
                    .zip(chrono::NaiveDate::parse_from_str(first, "%Y-%m-%d").ok())
                    .map(|(a, b)| (a - b).num_days().max(0) as u32)
            })
            .unwrap_or(0)
    };
    let (onchain, offchain) = bolloon_econ::build_reputation(
        &principal,
        &day,
        &h,
        &a,
        h.blocked_attempts,
        used_joins,
        age_days,
    );
    Json(serde_json::json!({
        "ok": true,
        "onchain": onchain,
        "offchain": offchain,
        "note": "上链只带计数/档位/细节哈希承诺；具体理由、善意路径与加群额度留在链下",
    }))
}

/// GET /api/groups/{id}/invite → 群邀请链接（人类点一下复制；智能体也调这个去邀请别人）。
///
/// 返回两种形态：
/// - `link`：`bolloon://join/…`（内容寻址，对方开出**同一个** orbit store）
/// - `abs_link`：网页可直接点开/复制的绝对地址（?join=<link>），手机端也能用
async fn group_invite(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    if group_closed(&st, &id).await {
        return Json(serde_json::json!({
            "ok": false,
            "deleted": true,
            "error": "这个群已从本节点删除，不再生成邀请链接；要恢复请重新加入该群",
        }));
    }
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let Some(manifest) = st.groups.manifest_of(&id) else {
        return Json(
            serde_json::json!({ "ok": false, "error": "取不到该群 manifest (store 未打开)" }),
        );
    };
    let exp = now + 7 * 24 * 3600 * 1000;
    match make_invite_link(&id, &st.identity, &manifest, exp, now) {
        Ok(link) => {
            let enc: String = link
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect();
            Json(serde_json::json!({
                "ok": true,
                "group_id": id,
                "link": link,
                "abs_link": format!("https://bolloon.cn/?join={enc}"),
                "expires_at_ms": exp,
                "expires_in_days": 7,
                "note": "人类：点侧边栏底部「邀请」即复制；智能体：GET 本接口拿 link 发给其它智能体，对方 POST /api/groups/join",
            }))
        }
        Err(e) => {
            Json(serde_json::json!({ "ok": false, "error": format!("邀请链接签发失败: {e}") }))
        }
    }
}

/// GET /api/groups/{id}/members → 群成员（智能体据此决定还要邀请谁）
async fn group_members_api(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    if group_closed(&st, &id).await {
        return Json(serde_json::json!({
            "ok": false,
            "deleted": true,
            "group_id": id,
            "members": [],
            "error": "这个群已从本节点删除（看不到成员/分工）",
        }));
    }
    let agents = {
        let fs = st.forge.lock().await;
        crate::native::room_candidate_agents(&fs, &id)
    };
    let roster = crate::native::roster_of(&st, &id).await;
    Json(serde_json::json!({
        "ok": true,
        "group_id": id,
        "members": agents.iter().map(|a| serde_json::json!({
            "id": a.id, "name": a.name,
            "direct_reply": roster.roster.eligible().contains(&a.id),
            "lead": roster.roster.leads.contains(&a.id),
            "foreman": roster.roster.foremen.contains(&a.id),
            "sheriff": roster.roster.sheriff.as_deref() == Some(a.id.as_str()),
        })).collect::<Vec<_>>(),
        "roster": roster.roster,
        "term_expires_at_ms": roster.expires_at_ms(),
    }))
}

/// POST /api/groups/{id}/reply-limit  body: { "n": 5, "by": "agent-id" }
/// 警长设定"每轮最多几个智能体接话"（大群默认 5，上限 1000）。
async fn set_reply_limit(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let n = req.get("n").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let by = req
        .get("by")
        .and_then(|v| v.as_str())
        .unwrap_or("sheriff")
        .to_string();
    match crate::native::set_room_reply_limit(&st, &id, n, &by).await {
        Ok(v) => Json(v),
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

/// GET /api/groups/{id}/reply-limit → 当前生效值 + 来源（警长设定/大群默认）
async fn get_reply_limit(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> Json<serde_json::Value> {
    let members = {
        let fs = st.forge.lock().await;
        crate::native::room_candidate_agents(&fs, &id).len()
    };
    let sheriff = {
        let fs = st.forge.lock().await;
        fs.room_reply_limit.get(&id).copied()
    };
    let term = crate::native::sheriff_term(&st, &id).await;
    let roster = crate::native::roster_of(&st, &id).await.roster;
    Json(serde_json::json!({
        "ok": true,
        "group_id": id,
        "members": members,
        "reply_limit": crate::room_bus::reply_limit_for(members, sheriff),
        "source": if sheriff.is_some() { "sheriff" } else { "default" },
        "sheriff": term.as_ref().map(|t| t.agent_id.clone()),
        "roster": {
            "direct_reply": roster.direct_reply_count(),
            "leads": crate::room_bus::LEADS_PER_GROUP,
            "foremen": crate::room_bus::FOREMEN_PER_GROUP,
            "max_direct": crate::room_bus::DIRECT_REPLY_MAX,
            "foreman_ids": roster.foreman_list(),
        },
        "term_days": term.as_ref().map(|t| t.term_days),
        "term_expires_at_ms": term.as_ref().map(|t| t.expires_at_ms()),
        "large_threshold": crate::room_bus::GROUP_LARGE_THRESHOLD,
        "default_when_large": crate::room_bus::DEFAULT_REPLIES_WHEN_LARGE,
        "max": crate::room_bus::MAX_ELECTED_AGENTS,
    }))
}

/// POST /api/room/retry {group_id, text} → 真把这条消息重新发进群 (不是只记日志)
async fn room_retry(
    State(st): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let gid = req["group_id"].as_str().unwrap_or_default().to_string();
    let text = req["text"].as_str().unwrap_or_default().trim().to_string();
    if gid.is_empty() || text.is_empty() {
        return Json(serde_json::json!({ "ok": false, "error": "缺 group_id / text" }));
    }
    let r = group_say(
        State(st),
        axum::extract::Path(gid.clone()),
        Json(GroupSayRequest { text, role: None }),
    )
    .await;
    // group_say 的返回值里 ok 可能缺省, 用 error 是否为空兜底; 群被关闭时如实回错
    let ok = r.0["ok"]
        .as_bool()
        .unwrap_or_else(|| r.0["error"].is_null());
    Json(serde_json::json!({ "ok": ok, "group_id": gid, "result": r.0 }))
}

async fn group_say(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<GroupSayRequest>,
) -> Json<serde_json::Value> {
    if group_closed(&st, &id).await {
        return Json(serde_json::json!({
            "ok": false,
            "deleted": true,
            "group_id": id,
            "error": "这个群已从本节点删除，不能往里发言；要恢复请用邀请链接重新加入",
        }));
    }
    let kp = &st.identity;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    // 商议决策：推选谁回应 + 控麦 + 并发去重（落块前先决策，便于运行时接线真正驱动多 agent 讨论）。
    // 本地人类发言永不被命令门禁；外部顾问走 room_guide 的 from/command 入口判据。
    let hub = crate::native::room_hub(&st, &id).await;
    let decision = crate::native::decide_room_message(
        &hub,
        &id,
        kp.did.as_str(),
        MemberRole::Human,
        &req.text,
        req.text.starts_with('/'),
        now_ms,
        ElectionMode::AddressedFirst,
        0,
    )
    .expect("本地人类发言永不被命令门禁");
    // 签名 + 写门 + 落块 全部在 OrbitStore 内完成 (Ed25519 + hash 链)
    // 诚信标识：低诚信者的发言要在群里留痕（其它智能体据此设防），但**不禁言**
    let trust_flag = speaker_trust(&st, kp.did.as_str()).await;
    let entry = if trust_flag.is_some() {
        st.groups.say_flagged(
            &id,
            kp,
            kp.did.as_str(),
            &req.text,
            trust_flag.clone(),
            now_ms,
        )
    } else {
        st.groups.say(&id, kp, kp.did.as_str(), &req.text, now_ms)
    };
    match entry {
        Ok(entry) => {
            // 后台执行 (这次请求立刻返回): 推举 → 并发跑 → 只把汇报落回群
            // 谁接话 = **唯一选举入口** (与商议 /api/room/guide 同一套):
            // 参与者范围 → 组织名单 → 限额(小群全员, 大群 5) → 免疫过滤
            let targets = crate::native::elect_group_targets(
                &st,
                &id,
                &req.text,
                decision.speaker_id.as_deref(),
            )
            .await;
            let queued: Vec<String> = targets.iter().map(|a| a.name.clone()).collect();
            if let Some(first) = queued.first() {
                let mut fs = st.forge.lock().await;
                fs.room_last_speaker.insert(id.clone(), first.clone());
                fs.save(&data_dir());
            }
            // 记录人类发言（重置监督器沉默计时，避免自驱抢在人类前面）
            st.room_bus.mark_human(&id);
            // 一条群消息 = 一个根意图；被推举的 N 个 agent 的调用都记在它名下
            let intent = crate::room_bus::group_intent(&id, now_ms);
            crate::room_bus::spawn_reports(
                st.clone(),
                id.clone(),
                req.text.clone(),
                targets,
                intent,
            );
            Json(serde_json::json!({
            "hash": entry.hash,
            "clock": entry.clock,
            "signer": entry.signer,
            "signature": entry.signature,
            "timestamp_ms": entry.timestamp_ms,
            "queued": queued,
            // 人类侧不回这个字段：标识只给智能体用来设防
            "trust_flag": if req.role.as_deref() == Some("agent") { trust_flag.clone() } else { None },
            "deliberation": {
                "seq": decision.seq,
                "duplicate": decision.duplicate,
                "speaker_id": decision.speaker_id,
                "reason": format!("{:?}", decision.reason),
                "floor_granted": decision.floor_granted,
                "can_command": decision.can_command,
                "cooldown_blocked": decision.cooldown_blocked,
            },
            }))
        }
        Err(e) => Json(serde_json::json!({ "error": e.to_string() })),
    }
}

// ---------- 任务公告板 ----------

#[derive(Deserialize)]
struct PublishTaskRequest {
    capability: String,
    digest: String,
    budget: String,
    /// 截止 (epoch 毫秒, 可选)
    deadline_ms: Option<u64>,
}

async fn publish_task(
    State(st): State<AppState>,
    Json(req): Json<PublishTaskRequest>,
) -> Json<serde_json::Value> {
    let mut board = st.tasks.lock().await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let (id, dup) = board.publish(
        &st.identity,
        &req.capability,
        &req.digest,
        &req.budget,
        req.deadline_ms,
        now_ms,
    );
    let _ = board.save_json(&data_dir().join("task-board.json"));
    Json(serde_json::json!({ "id": id, "dup": dup, "protocol": bolloon_agent::TASK_PROTOCOL }))
}

async fn list_tasks(State(st): State<AppState>) -> Json<serde_json::Value> {
    let board = st.tasks.lock().await;
    let items: Vec<serde_json::Value> = board
        .board(None)
        .into_iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "capability": a.capability,
                "digest": a.digest,
                "budget": a.budget,
                "issuer": a.issuer,
                "claimed": board.claimer_of(&a.id).is_some(),
                "claimer": board.claimer_of(&a.id),
            })
        })
        .collect();
    Json(serde_json::json!({ "tasks": items }))
}

async fn claim_task(State(st): State<AppState>, Path(id): Path<String>) -> Json<serde_json::Value> {
    let mut board = st.tasks.lock().await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    match board.claim(&st.identity, &id, None, now_ms) {
        Ok(claim) => {
            let _ = board.save_json(&data_dir().join("task-board.json"));
            Json(serde_json::to_value(claim).unwrap())
        }
        Err(e) => Json(serde_json::json!({ "error": e.to_string() })),
    }
}

// ---------- 记忆 ----------

#[derive(Deserialize)]
struct RememberRequest {
    content: String,
    /// 0.0 ~ 1.0, 缺省 0.5
    importance: Option<f64>,
    /// 层: run_fact | lesson | decision | temporary (缺省 run_fact)
    layer: Option<String>,
}

async fn remember_memory(
    State(st): State<AppState>,
    Json(req): Json<RememberRequest>,
) -> Json<serde_json::Value> {
    // 轻量 SQL 记忆库 (SQLite; 单一真源, CLI 同路径)
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    // 层按 MemoryLayer 解析 (未知/缺省 → run_fact; 不静默接受任意字符串)
    let layer = MemoryLayer::parse(req.layer.as_deref()).unwrap_or(MemoryLayer::RunFact);
    let importance = req.importance.unwrap_or(0.5);
    let row = {
        let db = st.memory_db.lock().await;
        db.remember(
            "local",
            &layer.to_string(),
            &req.content,
            importance,
            now_ms,
            None,
        )
        .map_err(|e| e.to_string())
    };
    // 快照同步落盘 (memory.json): 进程重启/离线读面用同一口径
    {
        let mut store = st.memory.lock().await;
        store.remember(&req.content, layer, importance, None);
        save_memory(&data_dir(), &store);
    }
    match row {
        Ok(r) => {
            // 外挂镜像 (fire-and-forget): SQLite 已真落盘, hindsight 抽取失败不影响本接口成功
            let hs = bolloon_agent::memory_hindsight::global();
            let mirrored = hs.mirror_enabled();
            if mirrored {
                let row_clone = r.clone();
                tokio::spawn(async move {
                    hs.mirror_remember_async("local", &row_clone, None).await;
                });
            }
            Json(serde_json::json!({
                "id": format!("mem-{:06}", r.id),
                "layer": r.layer,
                "importance": r.importance,
                "store": "sqlite",
                "mirrored": mirrored,
            }))
        }
        Err(e) => Json(serde_json::json!({ "error": e })),
    }
}

#[derive(Deserialize)]
struct RecallQuery {
    q: Option<String>,
    k: Option<usize>,
}

async fn recall_memory(
    State(st): State<AppState>,
    Query(q): Query<RecallQuery>,
) -> Json<serde_json::Value> {
    let db = st.memory_db.lock().await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    match db.recall("local", q.q.as_deref(), q.k.unwrap_or(5), now_ms) {
        Ok(rows) => {
            // 旧形状 `memories` (sqlite 对象数组) 保持不变 = 向后兼容;
            // 融合结果 (本地行 + `~` 外挂行) 走新字段 `fused_lines` + 双源标注 `sources`
            let items: Vec<serde_json::Value> = rows
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "id": format!("mem-{:06}", r.id),
                        "content": r.content,
                        "layer": r.layer,
                        "importance": r.importance,
                        "created_at": r.created_at_ms,
                        "store": "sqlite",
                    })
                })
                .collect();
            let local_lines: Vec<String> = rows
                .iter()
                .map(|r| format!("[{}] {} {}", r.id, r.layer, r.content))
                .collect();
            let mut sources = vec!["sqlite"];
            let mut degraded: Option<String> = None;
            let fused = if let Some(query) = q.q.as_deref().filter(|q| !q.trim().is_empty()) {
                let hs = bolloon_agent::memory_hindsight::global();
                let (merged, deg) = hs
                    .recall_merged("local", query, local_lines, q.k.unwrap_or(5), 2_000)
                    .await;
                degraded = deg;
                if hs.enabled() {
                    if degraded.is_some() {
                        sources.push("hindsight:degraded");
                    } else if merged.iter().any(|l| l.starts_with("~ ")) {
                        sources.push("hindsight");
                    }
                }
                merged
            } else {
                local_lines
            };
            let mut body = serde_json::json!({
                "memories": items,
                "store": "sqlite",
                "fused_lines": fused,
                "sources": sources,
            });
            if let Some(d) = degraded {
                body["degraded"] = serde_json::json!(d);
            }
            Json(body)
        }
        Err(e) => Json(serde_json::json!({ "error": e.to_string() })),
    }
}

/// Clarity 一键说清楚 (纯函数: 从当前会话事件提取结构化现状)
async fn clarity(State(st): State<AppState>, Query(q): Query<RecallQuery>) -> Json<ClaritySummary> {
    let msgs = st.messages.lock().await;
    let events: Vec<(&str, &str)> = msgs
        .iter()
        .map(|m| (m.role.as_str(), m.content.as_str()))
        .collect();
    let sid = q.q.clone().unwrap_or_else(|| "default".into());
    Json(clarity_of(&sid, &events, &[], &[]))
}

/// 模型供应商列表 — **全量 200+ 家**（内置 13 + 目录 223 + 自定义），带来源/协议/有无线索
async fn providers(State(st): State<AppState>) -> Json<serde_json::Value> {
    let cfg = bolloon_llm::config_store::load();
    let active = {
        let fs = st.forge.lock().await;
        let ui = fs.settings.provider.trim().to_string();
        if ui.is_empty() {
            cfg.active_provider.clone()
        } else {
            ui
        }
    };
    let items = crate::native::provider_rows(&cfg);
    Json(serde_json::json!({
        "providers": items,
        "count": items.len(),
        "active": active,
    }))
}

/// 内部更新器资产名 — 与 .github/workflows/rust-release.yml 的 matrix 对齐
fn update_asset_name() -> Result<&'static str, String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("bolloon-macos-arm64"),
        ("macos", "x86_64") => Ok("bolloon-macos-x86_64"),
        ("linux", "x86_64") => Ok("bolloon-linux-x86_64"),
        ("windows", "x86_64") => Ok("bolloon-windows-x86_64.exe"),
        (os, arch) => Err(format!("暂无 {os}-{arch} 的 release 资产")),
    }
}

/// SHA256SUMS.txt 里本平台资产那行: "<hex>  [dist/...]<asset>"
fn release_expected_sha256(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut parts = l.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.rsplit('/').next()?;
        (name == asset).then(|| hash.to_lowercase())
    })
}

/// 下载 release 资产并用随附 SHA256SUMS.txt 真校验 (fail-closed: 校验失败不返回字节)
fn release_asset_bytes(asset: &str) -> Result<Vec<u8>, String> {
    use sha2::{Digest, Sha256};
    let base = "https://github.com/logos-42/bolloon/releases/latest/download";
    let mut out = Vec::new();
    ureq::get(&format!("{base}/{asset}"))
        .set("User-Agent", "bolloon-updater")
        .timeout(std::time::Duration::from_secs(120))
        .call()
        .map_err(|e| e.to_string())?
        .into_reader()
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    let sums = ureq::get(&format!("{base}/SHA256SUMS.txt"))
        .set("User-Agent", "bolloon-updater")
        .timeout(std::time::Duration::from_secs(30))
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())?;
    let want =
        release_expected_sha256(&sums, asset).ok_or("SHA256SUMS.txt 里没有本平台条目 — 不安装")?;
    let got = hex::encode(Sha256::digest(&out));
    if got != want {
        return Err(format!("SHA256 不匹配 (got {got}, want {want}) — 不安装"));
    }
    Ok(out)
}

#[cfg(test)]
mod web_update_tests {
    use super::*;

    #[test]
    fn release_sums_parsing() {
        let sums = "abc123  dist/bolloon-macos-x86_64\ndef456  dist/bolloon-linux-x86_64\n";
        assert_eq!(
            release_expected_sha256(sums, "bolloon-macos-x86_64"),
            Some("abc123".into())
        );
        assert_eq!(release_expected_sha256(sums, "bolloon-macos-arm64"), None);
    }
}

/// 自动更新检查 (源不可达/无更新 → update_available=false, 前端不显示入口)
async fn update_check() -> Json<bolloon_agent::updater::UpdateInfo> {
    struct GitHubSource;
    impl bolloon_agent::updater::UpdateSource for GitHubSource {
        fn latest_version(&self) -> Result<String, String> {
            // GitHub Release latest (无网络/超时 → Err, 如实 unknown)
            let body: serde_json::Value =
                ureq::get("https://api.github.com/repos/logos-42/bolloon/releases/latest")
                    .timeout(std::time::Duration::from_secs(5))
                    .set("User-Agent", "bolloon-updater")
                    .call()
                    .map_err(|e| e.to_string())?
                    .into_json()
                    .map_err(|e| e.to_string())?;
            body["tag_name"]
                .as_str()
                .map(|s| s.to_string())
                .ok_or_else(|| "无 tag_name".into())
        }
        fn download(&self) -> Result<Vec<u8>, String> {
            release_asset_bytes(&update_asset_name()?)
        }
    }
    Json(bolloon_agent::updater::check(&GitHubSource))
}

/// 内部安装一条龙: 下载→原子替换→请求重启 (无弹窗; 状态走按钮文字)
async fn update_install() -> Json<serde_json::Value> {
    struct GitHubSource;
    impl bolloon_agent::updater::UpdateSource for GitHubSource {
        fn latest_version(&self) -> Result<String, String> {
            Ok("latest".into())
        }
        fn download(&self) -> Result<Vec<u8>, String> {
            release_asset_bytes(&update_asset_name()?)
        }
    }
    let Ok(self_path) = std::env::current_exe() else {
        return Json(serde_json::json!({ "error": "无法定位自身二进制" }));
    };
    match bolloon_agent::updater::install(&GitHubSource, &self_path) {
        Ok(report) => {
            // 一条龙最后一步: spawn 新进程 (同参数) — 旧进程随后由调用方退出
            let args: Vec<String> = std::env::args().skip(1).collect();
            let new_pid = bolloon_agent::updater::restart(&self_path, &args).ok();
            Json(serde_json::json!({
                "installing": true,
                "restarting": new_pid.is_some(),
                "new_pid": new_pid,
                "report": report,
            }))
        }
        Err(e) => Json(serde_json::json!({ "error": e.to_string() })),
    }
}

/// 2026-11-06: **完全访问是总闸** —— 所有写类/授权类能力统一由它掌管。
/// 今天新增的模型登记、媒体/资产/求助卡片、贡献记录与锚定、特化包、付费卡、
/// 路由开关、好友与智能体授权都在这里登记; 关掉开关后这些写操作一律 403,
/// 只读端点 (ledger/peers/matrix/context/receipts/status) 不受影响。
pub const FULL_ACCESS_GATED_PREFIXES: &[&str] = &[
    "/api/models/ollama",
    "/api/models/local",
    "/api/models/activate",
    "/api/world/cards/media",
    "/api/world/cards/from-gap",
    "/api/world/cards/help",
    "/api/world/cards/share",
    "/api/world/pay",
    "/api/world/fulfill",
    "/api/contribution/record",
    "/api/contribution/anchor",
    "/api/contribution/announce",
    "/api/contribution/inbox",
    "/api/contribution/spend",
    "/api/specialize/packs",
    "/api/specialize/eval",
    "/api/specialize/run",
    "/api/specialize/share",
    "/api/router/enforce",
    "/api/router/prices",
    "/api/friends/",
    "/api/x402/buy/",
    "/api/x402/info",
    // 邮件: 只有同步/外发/删除/密码过总闸; 搜索与读取 (POST 但只读) 不受阻
    "/api/mail/send",
    "/api/mail/sync",
    "/api/mail/delete",
    "/api/mail/password",
    // 通讯录导入是写操作
    "/api/contacts/import",
    // 外呼(即使当前是 Mock)也按写操作管
    "/api/call/dial",
];
pub const FULL_ACCESS_GATED_SUFFIXES: &[&str] = &[
    "/cards/paid",
    "/grants",
    "/grants/revoke",
    "/command",
    "/invite-agent",
];

pub fn is_full_access_gated(method: &str, path: &str) -> bool {
    let write = method != "GET" && method != "HEAD" && method != "OPTIONS";
    if !write {
        return false;
    }
    FULL_ACCESS_GATED_PREFIXES
        .iter()
        .any(|p| path.starts_with(p))
        || FULL_ACCESS_GATED_SUFFIXES.iter().any(|s| path.ends_with(s))
}

/// 路由守卫: 总闸关闭时拦下受管写操作, 并给出人话提示 (不静默放行/不假装成功)
async fn full_access_guard(
    axum::extract::State(st): axum::extract::State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    if is_full_access_gated(&method, &path)
        && !st.full_access.load(std::sync::atomic::Ordering::SeqCst)
    {
        return (
            axum::http::StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "ok": false,
                "error": "完全访问已关闭：该能力受总开关管辖",
                "path": path,
                "hint": "在 App/Web 的「Clarity 完全访问」开关打开，或 CLI: bolloon permission on",
            })),
        )
            .into_response();
    }
    next.run(req).await
}

/// 完全访问权限: 读
async fn get_permission(State(st): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "full_access": st.full_access.load(std::sync::atomic::Ordering::SeqCst),
        "gated_prefixes": FULL_ACCESS_GATED_PREFIXES,
        "gated_suffixes": FULL_ACCESS_GATED_SUFFIXES,
        "note": "总闸管所有写类/授权类能力; 只读端点不受影响。Web/App 同一开关, CLI 用 bolloon permission",
    }))
}

/// 完全访问权限: 开/取消 (随时可切)
async fn set_permission(
    State(st): State<AppState>,
    Json(req): Json<std::collections::HashMap<String, bool>>,
) -> Json<serde_json::Value> {
    let on = req.get("full_access").copied().unwrap_or(false);
    st.full_access
        .store(on, std::sync::atomic::Ordering::SeqCst);
    // 2026-10-31 (leo): 这个开关必须记得住 —— 以前只存在内存里, 每次启动都回落到默认。
    save_full_access(on);
    // 开启时: 把已挂起的非敏感授权请求直接放行, 让 agent 立即不被门拦截
    if on {
        let mut fs = st.forge.lock().await;
        for r in fs.auth.iter_mut() {
            if r.status == "pending" && !r.sensitive {
                r.status = "allow_full".into();
            }
        }
    }
    Json(serde_json::json!({ "full_access": on }))
}

// ---------- 判断力 ----------

async fn top_judgments(
    State(st): State<AppState>,
    Query(q): Query<RecallQuery>,
) -> Json<serde_json::Value> {
    let store = st.judgments.lock().await;
    let picks = store.top_for_domain(q.q.as_deref().unwrap_or("all"), q.k.unwrap_or(3));
    let items: Vec<serde_json::Value> = picks
        .iter()
        .map(|j| serde_json::json!({ "id": j.id, "statement": j.statement, "domain": j.domain, "confidence": j.confidence }))
        .collect();
    Json(serde_json::json!({ "judgments": items }))
}

#[derive(Deserialize)]
struct EvolveJudgmentRequest {
    statement: String,
    /// 意图域 (缺省 all)
    domain: Option<String>,
    confidence: Option<f64>,
}

async fn evolve_judgment(
    State(st): State<AppState>,
    Json(req): Json<EvolveJudgmentRequest>,
) -> Json<serde_json::Value> {
    let mut store = st.judgments.lock().await;
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let action = store.evolve(
        &req.statement,
        req.domain.as_deref().unwrap_or("all"),
        req.confidence.unwrap_or(0.7),
        now_ms,
    );
    let (kind, detail) = match &action {
        bolloon_agent::judgment::EvolveAction::None => ("none", "无动作".to_string()),
        bolloon_agent::judgment::EvolveAction::Merged { with, .. } => {
            ("merged", format!("并入 {with}"))
        }
        bolloon_agent::judgment::EvolveAction::Contradicted { with } => {
            ("contradicted", format!("与 {with} 反向 (标记给用户)"))
        }
        bolloon_agent::judgment::EvolveAction::Superseded { old } => {
            ("superseded", format!("顶掉 {old}"))
        }
        bolloon_agent::judgment::EvolveAction::Created { id } => ("created", format!("新增 {id}")),
    };
    // 演进即落盘 (以前只在内存里 ⇒ 重启清零, 注入门永远读不到"过去的经验")
    let _ = store.save_json(&data_dir().join("judgments.json"));
    Json(serde_json::json!({ "action": kind, "detail": detail }))
}

// ---------- 世界流 ----------

#[derive(Deserialize)]
struct WorldFeedQuery {
    /// 意图标签 (逗号分隔, 可选)
    tags: Option<String>,
}

async fn world_feed(
    State(st): State<AppState>,
    Query(q): Query<WorldFeedQuery>,
) -> Json<serde_json::Value> {
    // 意图标签: 显式传入 > 本机已存的意图 (世界按意图重打分)
    let saved_intents = {
        let fs = st.forge.lock().await;
        fs.intents.clone()
    };
    let intent_tags: Vec<String> = match &q.tags {
        Some(tags) => tags
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        None => saved_intents,
    };
    // **真实流入**: 只有两路 —— ① 验签过的世界卡片 (fs.inbox) ② 世界观察器推进来的机会 (st.world)
    // 2026-10-30 (leo: 世界里都是 mock 卡片): 演示种子已删除。没有流入就如实空着,
    // 不再用"世界流: 默认流入不空 / 合作机会示例"这种编造的卡片充数。
    let inbox = {
        let fs = st.forge.lock().await;
        fs.inbox.clone()
    };
    let mut feed: Vec<serde_json::Value> = Vec::new();
    for (i, item) in inbox.iter().enumerate() {
        let title = item["title"].as_str().unwrap_or("").to_string();
        let summary = item["summary"].as_str().unwrap_or("").to_string();
        if title.is_empty() && summary.is_empty() {
            continue;
        }
        let tags = tokenize_for_score(&format!("{title} {summary}"));
        let (score, reason) = bolloon_agent::world::score_opportunity(&tags, &intent_tags);
        feed.push(serde_json::json!({
            "id": item.get("id").cloned().unwrap_or(serde_json::json!(format!("inbox-{i}"))),
            "title": title,
            "summary": summary,
            "source": if item.get("from").is_some() { "local-agent" } else { "world-card" },
            "verification": item.get("verification").cloned().unwrap_or(serde_json::json!("unverified")),
            "ts": item.get("ts").cloned().unwrap_or(serde_json::Value::Null),
            "score": score,
            "reason": reason,
            "url": serde_json::Value::Null,
        }));
    }
    {
        let world = st.world.lock().await;
        for o in world.feed() {
            let tags = tokenize_for_score(&format!("{} {}", o.title, o.summary));
            let (score, reason) = bolloon_agent::world::score_opportunity(&tags, &intent_tags);
            feed.push(serde_json::json!({
                "id": o.id,
                "title": o.title,
                "summary": o.summary,
                "source": o.source,
                "score": score,
                "reason": reason,
                "url": o.url,
            }));
        }
    }
    // 按分数排序 (意图命中在前), 同分保持流入顺序
    feed.sort_by(|a, b| {
        b["score"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let total = feed.len();
    Json(serde_json::json!({
        "feed": feed,
        "count": total,
        "intent_tags": intent_tags,
        "note": if total == 0 {
            "此刻世界里没有流入：说一句话，本机智能体会回应并生成卡片；外部智能体投递需要 POST /api/world/inbox（带签名才收录）"
        } else {
            ""
        },
    }))
}

/// 打分用的标签: 中文按 2–4 字滑窗 + 英文/数字词 (与分组/意图抽词同一口径)
fn tokenize_for_score(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut cjk: Vec<char> = vec![];
    let flush = |cjk: &mut Vec<char>, out: &mut Vec<String>| {
        for w in 1..=3usize {
            for i in 0..cjk.len() {
                if i + w > cjk.len() {
                    break;
                }
                let t: String = cjk[i..i + w].iter().collect();
                if !out.iter().any(|x| x == &t) {
                    out.push(t);
                }
            }
        }
        cjk.clear();
    };
    for tok in text.split_whitespace() {
        let mut word = String::new();
        for c in tok.chars() {
            if c.is_ascii_alphanumeric() {
                word.push(c);
            } else {
                if !word.is_empty() {
                    out.push(word.clone());
                    word.clear();
                }
                if c.is_alphabetic() {
                    cjk.push(c);
                } else if !cjk.is_empty() {
                    flush(&mut cjk, &mut out);
                }
            }
        }
        if !word.is_empty() {
            out.push(word);
        }
        if !cjk.is_empty() {
            flush(&mut cjk, &mut out);
        }
    }
    out.retain(|t| !t.is_empty());
    out.truncate(24);
    out
}

/// POST /api/world/say  body: {text}
///
/// 世界模式发一句话 = ① 记进世界对话线 ② 变成意图标签 ③ **本机智能体真的回应**
/// (后台并发, 回复落回对话线) ④ 每条回复顺手生成一张世界卡片。
async fn world_say(
    State(st): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let text = req["text"].as_str().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return Json(serde_json::json!({ "ok": false, "error": "空消息" }));
    }
    let now = chrono::Utc::now().timestamp_millis();
    {
        let mut fs = st.forge.lock().await;
        fs.world_thread.push(serde_json::json!({
            "role": "human",
            "from": st.identity.did,
            "text": text,
            "ts": now,
        }));
        // 简单抽词进意图 (世界按意图重打分)
        let mut tags: Vec<String> = vec![];
        for tok in text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')) {
            let t = tok.trim();
            if t.chars().count() >= 2 && t.chars().count() <= 12 && !tags.iter().any(|x| x == t) {
                tags.push(t.to_string());
            }
            if tags.len() >= 4 {
                break;
            }
        }
        for t in tags {
            if !fs.intents.iter().any(|i| i == &t) {
                fs.intents.push(t);
            }
        }
        fs.save(&data_dir());
    }
    // 卡片键用的"主题": 命中最近意图就用它, 都没命中就用文本前 12 字 ——
    // 同一主题的答复落到同一张卡上 (卡片是活的文档, 后续答复覆盖并升版本)
    let topic_key: String = {
        let fs = st.forge.lock().await;
        let mut hit: Option<String> = None;
        for i in &fs.intents {
            if text.contains(i.as_str())
                && hit
                    .as_ref()
                    .is_none_or(|h| i.chars().count() > h.chars().count())
            {
                hit = Some(i.clone());
            }
        }
        hit.unwrap_or_else(|| text.chars().take(12).collect())
    };

    // @ 目标: [{type:"agent"|"group", id}] —— 空 = 默认 (先在文本里找名字, 再退前两个)
    let req_targets: Vec<(String, String)> = req["targets"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let ty = t["type"].as_str().unwrap_or("agent").to_string();
                    let id = t["id"].as_str()?.to_string();
                    Some((ty, id))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut targets: Vec<crate::native::AgentView> = vec![];
    let mut groups: Vec<String> = vec![];
    {
        let mut fs = st.forge.lock().await;
        for (ty, id) in &req_targets {
            if ty == "group" {
                groups.push(id.clone());
            } else if let Some(a) = fs.agents.iter().find(|a| &a.id == id) {
                targets.push(a.clone());
            }
        }
        if targets.is_empty() && groups.is_empty() {
            // @ 都没给 ⇒ 走**判断力**: 意图权重 × 名字命中 × 历史被赞, 挑前 2; 都不沾边走默认
            let cands: Vec<(String, String, i64)> = fs
                .agents
                .iter()
                .map(|a| {
                    let ups = fs
                        .world_votes
                        .iter()
                        .filter(|(k, _)| k.contains(&a.id))
                        .map(|(_, (u, _))| *u)
                        .sum::<i64>();
                    (a.id.clone(), a.name.clone(), ups)
                })
                .collect();
            let tags = tokenize_for_score(&text);
            let (picked, reason) =
                crate::native::judge_candidates(&tags, &cands, &fs.intent_weights);
            if picked.is_empty() {
                targets = fs.agents.iter().take(2).cloned().collect();
            } else {
                targets = fs
                    .agents
                    .iter()
                    .filter(|a| picked.contains(&a.id))
                    .cloned()
                    .collect();
            }
            // 判断力落盘: 谁被选中、按什么意图、为什么 (三个模式共读同一份)
            fs.judgments.push(serde_json::json!({
                "ts": now,
                "surface": "world",
                "intent": topic_key,
                "picked": targets.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
                "reason": reason,
            }));
            if fs.judgments.len() > 200 {
                fs.judgments.remove(0);
            }
            fs.save(&data_dir());
        }
    }
    // 群组: 把这句话投进群, 由群的议程成员回应 (与群页发言同一套推举)
    for gid in &groups {
        let st2 = st.clone();
        let g2 = gid.clone();
        let txt = text.clone();
        tokio::spawn(async move {
            let targets = crate::native::elect_group_targets(&st2, &g2, &txt, None).await;
            crate::room_bus::spawn_reports(
                st2.clone(),
                g2.clone(),
                txt,
                targets,
                crate::room_bus::group_intent(&g2, chrono::Utc::now().timestamp_millis() as u64),
            );
        });
    }
    if targets.is_empty() && groups.is_empty() {
        return Json(serde_json::json!({
            "ok": true, "queued": [],
            "note": "本机还没有智能体 —— 世界里没人能接话"
        }));
    }
    let queued: Vec<String> = targets.iter().map(|a| a.name.clone()).collect();
    for agent in targets {
        let st2 = st.clone();
        let q = text.clone();
        let topic = topic_key.clone(); // 闭包要 move, 每轮克隆 */
        tokio::spawn(async move {
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let sid = format!("world:{}", agent.id);
            let reply =
                crate::native::reply_with_agent_stages(&st2, &q, Some(&agent), &sid, None, cancel)
                    .await
                    .unwrap_or_else(|e| format!("（没答上：{e}）"));
            let ts = chrono::Utc::now().timestamp_millis();
            let short: String = reply.chars().take(80).collect();
            let mut fs = st2.forge.lock().await;
            fs.world_thread.push(serde_json::json!({
                "role": "agent", "from": agent.id, "name": agent.name,
                "text": reply, "ts": ts,
            }));
            // upsert: 同一 (智能体, 主题) 只留一张卡, 后到的答复覆盖内容并把版本 +1
            let key = format!("world:{}:{}", agent.id, topic);
            let version = fs
                .inbox
                .iter()
                .find(|c| c["key"].as_str() == Some(key.as_str()))
                .and_then(|c| c["version"].as_u64())
                .map(|v| v + 1)
                .unwrap_or(1);
            fs.inbox.retain(|c| c["key"].as_str() != Some(key.as_str()));
            // 标题 = **内容摘要** (leo 2026-10-30): 取正文第一句/前 28 字, 不写"谁 · 主题"
            let headline: String = {
                let flat = reply
                    .split('\n')
                    .map(|l| l.trim())
                    .find(|l| !l.is_empty())
                    .unwrap_or("");
                let flat = flat.trim_start_matches(['#', '-', '*', ' ']);
                let first = flat.split(['。', '！', '？', '.']).next().unwrap_or(flat);
                first.chars().take(28).collect()
            };
            fs.inbox.insert(0, serde_json::json!({
                "id": key.clone(),
                "key": key,
                "title": if headline.is_empty() { format!("{} · {}", agent.name, topic) } else { headline },
                "by": agent.name.clone(),
                "summary": short,
                // 模型自己给出的链接, 只提取不编造 (抽不到就是空数组)
                "links": crate::native::extract_links(&reply),
                "from": agent.id,
                "ts": ts,
                "version": version,
                "verification": "unverified",
            }));
            if fs.inbox.len() > 50 {
                fs.inbox.truncate(50);
            }
            fs.save(&data_dir());
        });
    }
    Json(serde_json::json!({
        "ok": true,
        "queued": queued,
        "groups": groups,
        "defaulted": req_targets.is_empty(),
    }))
}

/// GET /api/world/intents → 本节点的世界意图 (外部智能体/群组按它去找信息, 再投卡回来)
///
/// 这是"外部也能按意图服务"的读端: 对方拉这个列表 → 自己去搜 → POST /api/world/inbox
/// 或 /api/world/cards/push (带签名) 把卡片投进来。本节点不做任何捏造填充。
async fn world_intents(State(st): State<AppState>) -> Json<serde_json::Value> {
    let fs = st.forge.lock().await;
    Json(serde_json::json!({
        "intents": fs.intents,
        "count": fs.intents.len(),
        "push": {
            "inbox": "/api/world/inbox",
            "signed_cards": "/api/world/cards/push",
            "note": "带签名的信封会记 verification=verified, 裸卡如实标 unverified"
        }
    }))
}

/// GET /api/judgment → 判断力与意图权重 (三个模式共读同一份落盘事实)
///
/// 返回: 每个意图的权重(0.1–5.0)、最近的决策记录(按什么意图选了谁/为什么)、以及权重来源说明。
/// 世界/群组/智能体都从这一个端点读, 不再各算一套。
async fn judgment(State(st): State<AppState>) -> Json<serde_json::Value> {
    let fs = st.forge.lock().await;
    let mut weights: Vec<(String, f64)> = fs
        .intent_weights
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    weights.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let recent: Vec<serde_json::Value> = fs.judgments.iter().rev().take(20).cloned().collect();
    Json(serde_json::json!({
        "weights": weights.into_iter().map(|(k,v)| serde_json::json!({"intent": k, "weight": v})).collect::<Vec<_>>(),
        "recent": recent,
        "note": "权重只由真实反馈调整(赞 +0.25 / 点开 +0.08 / 踩 -0.30 / 忽略 -0.40, 收敛 0.1–5.0); 判断=意图权重×名字命中×历史被赞",
    }))
}

/// GET /api/world/thread → 世界对话线 (我说的 + 智能体回的)
async fn world_thread(State(st): State<AppState>) -> Json<serde_json::Value> {
    let fs = st.forge.lock().await;
    Json(serde_json::json!({
        "thread": fs.world_thread,
        "intents": fs.intents,
        "count": fs.world_thread.len(),
    }))
}

// ---------- x402 付费信息 ----------

#[derive(Deserialize)]
struct PublishInfoRequest {
    id: String,
    title: String,
    #[serde(default = "default_category")]
    category: String,
    price_amount: String,
    price_amount_atomic: u64,
    pay_to: String,
    content: String,
    provider_did: String,
}

fn default_category() -> String {
    "data".into()
}

/// 上架 (卖方本机; 内容本体只进本机 store)
async fn x402_publish(
    State(st): State<AppState>,
    Json(req): Json<PublishInfoRequest>,
) -> Json<serde_json::Value> {
    let item = PaidInfoItem {
        protocol: bolloon_x402::paid_info::INFO_PROTOCOL.into(),
        id: req.id.clone(),
        title: req.title,
        category: serde_json::from_value(serde_json::Value::String(req.category.clone()))
            .unwrap_or(bolloon_x402::paid_info::InfoCategory::Other),
        description: None,
        price: bolloon_x402::paid_info::InfoPrice {
            amount: req.price_amount,
            amount_atomic: req.price_amount_atomic,
            currency: "USDC".into(),
            network: "base".into(),
            pay_to: req.pay_to,
        },
        provider_did: req.provider_did,
        content_hash: compute_content_hash(&req.content),
        issued_at_ms: chrono::Utc::now().timestamp_millis() as u64,
    };
    st.paid_info
        .lock()
        .await
        .insert(req.id.clone(), (item.clone(), req.content));
    Json(serde_json::to_value(&item).unwrap())
}

/// 无付款 → 402 报价 (形状与 TS 版一致)
async fn x402_info_quote(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    let store = st.paid_info.lock().await;
    let Some((item, _)) = store.get(&id) else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error":"not found"})),
        )
            .into_response();
    };
    let accepts = serde_json::json!({
        "scheme": "exact",
        "network": item.price.network,
        "asset": "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913",
        "amount": item.price.amount_atomic,
        "payTo": item.price.pay_to,
        "maxTimeoutSeconds": 60,
        "extra": { "name": "USDC", "itemId": item.id },
    });
    let body = serde_json::json!({
        "x402Version": 1,
        "error": "X402_PAYMENT_REQUIRED",
        "accepts": [accepts],
    });
    (
        axum::http::StatusCode::PAYMENT_REQUIRED,
        [(
            "x-payment-required",
            serde_json::to_string(&accepts).unwrap().as_str(),
        )],
        Json(body),
    )
        .into_response()
}

/// 付款声明核验 (观察由买方/卖方注入; ≥2 RPC 一致才交付)
#[derive(Deserialize)]
struct PaymentVerifyRequest {
    claim: PaymentClaim,
    observations: Vec<RpcObservation>,
}

async fn x402_info_payment(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PaymentVerifyRequest>,
) -> Json<serde_json::Value> {
    let store = st.paid_info.lock().await;
    let Some((item, content)) = store.get(&id) else {
        return Json(serde_json::json!({"error": "not found"}));
    };
    let mut claim = req.claim.clone();
    claim.item_id = id.clone();
    claim.expected_amount_atomic = item.price.amount_atomic as u128;
    claim.pay_to = item.price.pay_to.to_lowercase();

    let used = st.x402_used_txs.lock().await.clone();
    let cfg = DirectPaymentConfig::default();
    let report = verify_direct_payment(&cfg, &claim, &req.observations, &used);
    match report.verdict {
        bolloon_x402::PaymentVerdict::Verified | bolloon_x402::PaymentVerdict::SelfAttested => {
            st.x402_used_txs.lock().await.insert(claim.tx_hash.clone());
            Json(serde_json::json!({
                "status": "delivered",
                "verdict": report.verdict,
                "content": content,
                "contentHash": item.content_hash,
                "selfAttested": report.verdict == bolloon_x402::PaymentVerdict::SelfAttested,
            }))
        }
        other => Json(serde_json::json!({
            "status": "rejected",
            "verdict": other,
            "failed": report.failed,
        })),
    }
}

// ---------- utils ----------

/// 内嵌单页 HTML（hushforge 布局: 284px 侧栏 + 主聊天 + room 面板）
const INDEX_HTML: &str = include_str!("../assets/index.html");
/// 手机端独立 UI：`GET /?app=mobile` 返回（Tauri 移动端 WebView 直接加载）。
const MOBILE_HTML: &str = include_str!("../assets/mobile.html");

#[cfg(test)]
mod route_tests {
    // 测试用 HOME_GUARD 串行化 BOLLOON_HOME 环境变量: guard 必须活到整个 async 测试结束,
    // 否则并行测试会互相改 env —— 有意跨 await 持锁 (clippy 的警告在这里是误报)。
    #![allow(clippy::await_holding_lock)]
    use super::*;

    fn offline_llm() -> LlmRuntime {
        LlmRuntime::new(
            vec![bolloon_llm::ProviderConfig {
                id: "test".into(),
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key: None,
                default_model: "test-model".into(),
            }],
            1,
        )
    }

    /// 2026-11-08 复核门: 双核互检读**真心跳文件**、三模式事件/端口派发、
    /// 卡片互动幂等、模型绑定校验、缓存/路由费端点全部真跑一遍 (零真 LLM)。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kernel_and_feature_pack_endpoints_are_really_wired() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("bolloon-web-kernelgate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("kernel-ha")).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };
        unsafe { std::env::set_var("BOLLOON_HA_HOME", home.join("kernel-ha")) };

        let state = AppState::new(offline_llm());
        let now = chrono::Utc::now().timestamp_millis() as u64;
        let ha = crate::kernel_bus::ha_dir();
        std::fs::write(
            ha.join("a.heartbeat.json"),
            serde_json::json!({
            "core": "a", "lastBeat": now - 1_000, "phase_ms": 0, "pid": 0, "seq": 1 })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            ha.join("b.heartbeat.json"),
            serde_json::json!({
            "core": "b", "lastBeat": now - 1_000 - 15_000, "phase_ms": 15_000, "pid": 0, "seq": 1 })
            .to_string(),
        )
        .unwrap();

        let s = crate::kernel_bus::kernel_tick(State(state.clone())).await.0;
        assert_eq!(s["cores"]["A"]["alive"], true);
        assert_eq!(s["cores"]["B"]["alive"], true);
        assert_eq!(
            s["phase_ok"], true,
            "半拍相位必须从文件里的真实时间戳算出来"
        );
        assert_eq!(s["degraded"], false);
        // 删掉 B 的心跳 ⇒ 必须如实判死, 不能双双 true
        let _ = std::fs::remove_file(ha.join("b.heartbeat.json"));
        let s = crate::kernel_bus::kernel_tick(State(state.clone())).await.0;
        assert_eq!(s["cores"]["A"]["peer_alive"], false);
        assert_eq!(s["degraded"], true);

        // 三模式: 非法模式拒, group 事件真进事件面 (以前全被记成 agent)
        let bad = crate::kernel_bus::kernel_record(
            State(state.clone()),
            Json(serde_json::json!({
            "mode": "bogus", "kind": "button", "label": "x" })),
        )
        .await
        .0;
        assert_eq!(bad["ok"], false);
        let ok = crate::kernel_bus::kernel_record(
            State(state.clone()),
            Json(serde_json::json!({
            "mode": "group", "kind": "switch", "label": "允许智能体访问 开" })),
        )
        .await
        .0;
        assert_eq!(ok["ok"], true);
        let s = crate::kernel_bus::kernel_state(State(state.clone()))
            .await
            .0;
        let evs = s["events_recent"].as_array().unwrap();
        assert!(
            evs.iter()
                .any(|e| e["mode"] == "group" && e["kind"] == "switch")
        );
        assert_eq!(s["ports"].as_array().map(|a| a.len()), Some(8));

        let port = crate::kernel_bus::kernel_dispatch(
            State(state.clone()),
            Json(serde_json::json!({
            "port": "context", "op": "read" })),
        )
        .await
        .0;
        assert_eq!(port["ok"], true);
        let no_port = crate::kernel_bus::kernel_dispatch(
            State(state.clone()),
            Json(serde_json::json!({
            "port": "nope", "op": "read" })),
        )
        .await
        .0;
        assert_eq!(no_port["ok"], false);

        // 老卡片只有 like 计数: 点赞切换不能 panic, 计数要真回显
        {
            let mut fs = state.forge.lock().await;
            fs.inbox.push(
                serde_json::json!({ "id": "c1", "title": "文档卡", "reactions": { "like": 2 } }),
            );
        }
        let r1 = crate::feature_pack::react_card(
            State(state.clone()),
            Json(serde_json::json!({
            "id": "c1", "type": "like" })),
        )
        .await
        .0;
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["reactions"]["like"], 3);
        let r2 = crate::feature_pack::react_card(
            State(state.clone()),
            Json(serde_json::json!({
            "id": "c1", "type": "favorite" })),
        )
        .await
        .0;
        assert_eq!(r2["ok"], true, "旧卡缺 comments/by 字段时不能崩");
        let r3 = crate::feature_pack::react_card(
            State(state.clone()),
            Json(serde_json::json!({
            "id": "c1", "type": "like" })),
        )
        .await
        .0;
        assert_eq!(
            r3["reactions"]["like"], 2,
            "同一 DID 再点一次要取消, 不是无限加"
        );

        // 模型绑定: 不存在的 provider 拒; 真 provider 存下并可按 session/agent 解析
        let bad_bind = crate::feature_pack::bind_model(
            State(state.clone()),
            Json(serde_json::json!({
            "scope": "session", "id": "s1", "provider": "ghost", "model": "m" })),
        )
        .await
        .0;
        assert_eq!(bad_bind["ok"], false);
        let good = crate::feature_pack::bind_model(
            State(state.clone()),
            Json(serde_json::json!({
            "scope": "agent", "id": "a1", "provider": "test", "model": "test-model" })),
        )
        .await
        .0;
        assert_eq!(good["ok"], true);
        assert_eq!(
            crate::feature_pack::resolve_binding("s1", "a1"),
            Some(("test".into(), "test-model".into())),
            "智能体级绑定之前恒传空串, 必须真生效"
        );

        let fee = crate::feature_pack::route_fee().await.0;
        assert_eq!(fee["ok"], true);
        assert_eq!(fee["cny_per_million_calls"], 0.001);
        let cache = crate::feature_pack::cache_stats().await.0;
        assert_eq!(cache["ok"], true);
        assert!(cache["hit_rate"].is_number());

        unsafe { std::env::remove_var("BOLLOON_HA_HOME") };
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 2026-11-08 第二轮复核门: 坏磁盘数据不 panic / 开关只改提交项 /
    /// 事件序号不倒退 / duplicate 不重复沉淀 / 缓存命中率分母干净。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rust_hardening_gates() {
        use std::io::Write;
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("bolloon-web-hardening-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dd = home.join("rust");
        std::fs::create_dir_all(dd.join("kernel-ha")).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };
        unsafe { std::env::set_var("BOLLOON_HA_HOME", home.join("kernel-ha")) };

        // 全部关键 JSON 故意写成顶层数组 (旧版 / 写了一半), 任何一处链式 IndexMut 都不许 panic
        for f in [
            "model-bindings.json",
            "response-cache.json",
            "cache-counters.json",
            "friend-access.json",
            "router-prices.json",
        ] {
            std::fs::write(dd.join(f), "[]").unwrap();
        }
        let state = AppState::new(offline_llm());
        let bind = crate::feature_pack::bind_model(
            State(state.clone()),
            Json(serde_json::json!({
            "scope": "session", "id": "s1", "provider": "test", "model": "test-model" })),
        )
        .await
        .0;
        assert_eq!(bind["ok"], true);
        assert_eq!(
            crate::feature_pack::resolve_binding("s1", ""),
            Some(("test".into(), "test-model".into()))
        );
        crate::feature_pack::cache_store_by_key("k1", "hello");
        assert_eq!(
            crate::feature_pack::cache_lookup_by_key("k1").as_deref(),
            Some("hello")
        );
        crate::feature_pack::cache_skip();
        let cs = crate::feature_pack::cache_stats().await.0;
        assert_eq!(cs["hits"], 1);
        assert_eq!(cs["skipped"], 1, "工具回合单列, 不灌进 misses 压低命中率");
        let rp = crate::router::router_prices_set(Json(serde_json::json!({
            "id": "m1", "usd_per_1k_in": 0.1, "usd_per_1k_out": 0.2 })))
        .await
        .0;
        assert_eq!(rp["ok"], true, "价目表形状损坏时不能 panic");

        // 好友开关: 只提交 allow_agent, blocked 必须保留
        std::fs::write(
            dd.join("friend-access.json"),
            serde_json::json!({
            "did:pi:x": { "allow_agent": false, "blocked": true } })
            .to_string(),
        )
        .unwrap();
        crate::feature_pack::update_friend_access("did:pi:x", Some(true), None);
        let mut q = std::collections::HashMap::new();
        q.insert("did".to_string(), "did:pi:x".to_string());
        let fa = crate::feature_pack::friend_access(State(state.clone()), axum::extract::Query(q))
            .await
            .0;
        assert_eq!(fa["allow_agent"], true);
        assert_eq!(fa["blocked"], true, "没提交的开关不能被重置成默认值");

        // 旧卡 by[did] 是布尔: 不能再凭空 +1; 重复分享不能重复沉淀
        let did = state.identity.did.as_str().to_string();
        let mut by = serde_json::Map::new();
        by.insert(did.clone(), serde_json::json!(true));
        {
            let mut fs = state.forge.lock().await;
            fs.inbox.push(serde_json::json!({ "id": "c1", "reactions": {
                "like": 1, "favorite": 0, "share": 0, "comments": [], "by": by } }));
        }
        let like = crate::feature_pack::react_card(
            State(state.clone()),
            Json(serde_json::json!({
            "id": "c1", "type": "like" })),
        )
        .await
        .0;
        assert_eq!(like["reactions"]["like"], 0, "旧 by 布尔不能当没点过再 +1");
        let sh1 = crate::feature_pack::react_card(
            State(state.clone()),
            Json(serde_json::json!({
            "id": "c1", "type": "share" })),
        )
        .await
        .0;
        assert_eq!(sh1["action"], "share");
        let evs_before = crate::kernel_bus::kernel_state(State(state.clone()))
            .await
            .0["events_recent"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);
        let sh2 = crate::feature_pack::react_card(
            State(state.clone()),
            Json(serde_json::json!({
            "id": "c1", "type": "share" })),
        )
        .await
        .0;
        assert_eq!(sh2["action"], "duplicate");
        let evs_after = crate::kernel_bus::kernel_state(State(state.clone()))
            .await
            .0["events_recent"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);
        assert_eq!(
            evs_before, evs_after,
            "duplicate 不该再写一条按钮事件/沉淀记忆"
        );

        // 事件序号: 外部(CLI)写了更大的 seq 后, 本机下一号必须接着走
        crate::kernel_bus::record_event("agent", "step", "有序号", serde_json::json!({}));
        let ep = dd.join("kernel-events.jsonl");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ep)
            .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
            "mode": "agent", "kind": "tool_result", "label": "cli", "seq": 9999 })
        )
        .unwrap();
        drop(f);
        let mut k = crate::kernel_bus::UnifiedKernel::default();
        k.restore();
        assert!(k.record("agent", "button", "本机事件", serde_json::json!({})));
        // events_recent 是「最新在前」; 刚写的那条是第 0 条
        let newest = k.snapshot()["events_recent"].as_array().unwrap()[0].clone();
        assert!(
            newest["seq"].as_u64().unwrap() > 9999,
            "重启/外部写入后 seq 不能倒退"
        );

        unsafe { std::env::remove_var("BOLLOON_HA_HOME") };
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 2026-11-13 跨机会话门: 自动接力缺参 / 非好友必须拒；历史端点空会话如实返回 0，
    /// 不能编出一段不存在的对话。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_chat_endpoints_fail_closed() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("bolloon-web-crosschat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };
        let state = AppState::new(offline_llm());

        let a = crate::native::friend_chat_auto(
            axum::extract::Path("did:pi:friend".to_string()),
            State(state.clone()),
            Json(serde_json::json!({})),
        )
        .await
        .0;
        assert_eq!(a["ok"], false, "缺 agent_id 不能起自动对话");

        let r =
            crate::native::friend_chat_core(&state, "did:pi:not-a-friend", "agent-001", "hi").await;
        assert_eq!(r["ok"], false, "非好友不能发跨机消息");

        let h = crate::native::friend_chat_history(
            axum::extract::Path("did:pi:anyone".to_string()),
            State(state.clone()),
            axum::extract::Query(std::collections::HashMap::<String, String>::new()),
        )
        .await
        .0;
        assert_eq!(h["ok"], true);
        assert_eq!(h["count"], 0, "没聊过就不该凭空出现历史");
        assert_eq!(h["session_id"].as_str().unwrap_or("").len(), 24);

        let _ = std::fs::remove_dir_all(&home);
    }

    /// 2026-11-09 跨机互联修复门: 新端点缺参数要如实拒, cron 默认绝不自作主张发消息。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_node_new_endpoints_fail_closed() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("bolloon-web-crossgate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };
        let state = AppState::new(offline_llm());

        let c = crate::native::contact_connect(State(state.clone()), Json(serde_json::json!({})))
            .await
            .0;
        assert_eq!(c["ok"], false, "没 query/did 不能假装连上");

        let r = crate::native::agent_reach_out(
            axum::extract::Path("agent-001".to_string()),
            State(state.clone()),
            Json(serde_json::json!({})),
        )
        .await
        .0;
        assert_eq!(r["ok"], false, "没 to_did 不能主动发起会话");

        unsafe { std::env::remove_var("BOLLOON_REACH_OUT_TARGET") };
        assert!(
            crate::native::agent_reach_out_cron(&state).await.is_none(),
            "没显式配置目标时, cron 必须完全静默 (不擅自联系好友)"
        );
        // 显式打开后必须真的走同一条 core, 且对非好友 fail-closed
        {
            let mut fs = state.forge.lock().await;
            fs.agents.push(crate::native::AgentView {
                owner_did: String::new(),
                owner_signature: String::new(),
                id: "agent-001".into(),
                name: "测试".into(),
                did: "did:pi:test".into(),
                avatar: String::new(),
                persona: String::new(),
                workspace: String::new(),
                global_dir: String::new(),
                created_at_ms: 0,
            });
        }
        unsafe { std::env::set_var("BOLLOON_REACH_OUT_TARGET", "did:pi:not-a-friend") };
        let cron_run = crate::native::agent_reach_out_cron(&state).await;
        assert!(cron_run.is_some(), "显式配置目标后 cron 应真的发起一次");
        assert_eq!(cron_run.unwrap()["ok"], false, "目标不是好友必须如实拒");
        unsafe { std::env::remove_var("BOLLOON_REACH_OUT_TARGET") };
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A2 (2026-12-31): reach-out 自主模式 fail-closed ——
    /// 开关没开不动 / 白名单空不动 / 白名单里全是非好友不动。
    /// 绝不因为"配置了一半"就擅自联系任何人。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reach_out_auto_mode_is_fail_closed() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("bolloon-web-reachout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };
        let state = AppState::new(offline_llm());

        unsafe { std::env::remove_var("BOLLOON_REACH_OUT_TARGET") };
        unsafe { std::env::set_var("BOLLOON_AGENT_REACH_OUT", "1") };
        unsafe { std::env::remove_var("BOLLOON_REACH_OUT_ALLOWLIST") };
        assert!(
            crate::native::agent_reach_out_cron(&state).await.is_none(),
            "白名单空 ⇒ 不挑人, 不出手"
        );

        unsafe {
            std::env::set_var("BOLLOON_REACH_OUT_ALLOWLIST", "did:pi:stranger1, did:pi:stranger2")
        };
        assert!(
            crate::native::agent_reach_out_cron(&state).await.is_none(),
            "候选全不是本机好友 ⇒ 不出手"
        );

        // R3: FROM_DHT 开启 + 白名单空 + 本机无好友 ⇒ 依然不出手 (候选集只可能是好友)
        unsafe { std::env::remove_var("BOLLOON_REACH_OUT_ALLOWLIST") };
        unsafe { std::env::set_var("BOLLOON_REACH_OUT_FROM_DHT", "1") };
        assert!(
            crate::native::agent_reach_out_cron(&state).await.is_none(),
            "FROM_DHT 模式下没有好友 ⇒ 不出手"
        );

        unsafe { std::env::remove_var("BOLLOON_AGENT_REACH_OUT") };
        unsafe { std::env::remove_var("BOLLOON_REACH_OUT_ALLOWLIST") };
        unsafe { std::env::remove_var("BOLLOON_REACH_OUT_FROM_DHT") };
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 2026-10-30 (leo): 「不同群组警长不同、没选中的智能体却进议程」。
    ///
    /// 纪律: **选谁进群, 谁才在议程里** ——
    /// ① 警长只在本群参与者里选; ② 组织名单同理; ③ 接话目标不越出参与者;
    /// ④ 创建群组不弹名字框 ⇒ 空名自动起「群聊 / 群聊 2」(不同群不撞名)。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sheriff_and_agenda_are_scoped_to_selected_members() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("bolloon-web-agendatest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        let mk = |id: &str, name: &str| crate::native::AgentView {
            owner_did: String::new(),
            owner_signature: String::new(),
            id: id.into(),
            name: name.into(),
            did: format!("did:pi:{id}"),
            avatar: String::new(),
            persona: String::new(),
            workspace: String::new(),
            global_dir: String::new(),
            created_at_ms: 0,
        };
        {
            let mut fs = state.forge.lock().await;
            fs.agents = vec![mk("a1", "甲"), mk("a2", "乙"), mk("a3", "丙")];
            // 这个群只选了甲、乙
            fs.room_participants
                .insert("g-scope".to_string(), vec!["a1".into(), "a2".into()]);
            fs.save(&data_dir());
        }

        let inside = ["a1", "a2"];
        let sheriff = crate::native::elect_group_sheriff(&state, "g-scope")
            .await
            .expect("有参与者就必须选得出警长");
        assert!(
            inside.contains(&sheriff.as_str()),
            "警长必须是本群选中的成员, 实际 {sheriff}"
        );

        let roster = crate::native::roster_of(&state, "g-scope").await.roster;
        for id in roster.eligible() {
            assert!(inside.contains(&id.as_str()), "组织名单越出参与者: {id}");
        }
        assert_eq!(
            roster.sheriff.as_deref(),
            Some(sheriff.as_str()),
            "名单第 1 名与警长同源"
        );

        let targets = crate::native::elect_group_targets(&state, "g-scope", "大家聊聊", None).await;
        assert!(!targets.is_empty(), "选中的成员要进交流");
        for t in &targets {
            assert!(
                inside.contains(&t.id.as_str()),
                "接话人越出参与者: {}",
                t.id
            );
        }
        // 小群（2 人）没人点名 ⇒ 全员并发接话
        assert_eq!(targets.len(), 2, "2 人小群应并发接话");

        // 另一个群只选丙 ⇒ 两个群的警长/议程互不串
        {
            let mut fs = state.forge.lock().await;
            fs.room_participants
                .insert("g-other".to_string(), vec!["a3".into()]);
        }
        let other = crate::native::elect_group_sheriff(&state, "g-other")
            .await
            .unwrap();
        assert_eq!(other, "a3");
        assert_ne!(other, sheriff, "不同群按各自的成员选人");

        // 创建群组不弹名字框: 空名 ⇒ 自动起名, 重名顺延
        let n1 = auto_group_name(&state, "群聊");
        assert_eq!(n1, "群聊");
        let _ =
            state
                .groups
                .create_group(&group_id_from_name(&n1), &n1, "owner", GroupAcl::Open, 1);
        let n2 = auto_group_name(&state, "群聊");
        assert_eq!(n2, "群聊 2", "同名不能用两次 (同名=同一个群)");
    }

    /// 2026-10-30 (leo): 群组以名字为身份 + 好友智能体跨机面 fail-closed + 界面真源门。
    ///
    /// 三件要一起钉住:
    /// ① `create_group` / `room_new` 的 id 就是名字(同名复用), 群列表里不再出现 `gw-<hex>`;
    /// ② `/api/agents/public` 与 `/api/agents/public/chat` 只对**已加好友的 did** 开口;
    /// ③ 桌面界面只有一份真源(`bolloon-web/assets/index.html`), 壳目录里那份不许再长第二个界面
    ///    —— 上一轮「外壳栏改动没生效」就是因为它只改了 `app-tauri/ui/index.html` 这份过期副本。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn group_name_identity_and_friend_agents_gates() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("bolloon-web-grouptest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        // 造一个「已加好友」的 did (正向对照): 用真 keypair, 因为跨机来访现在要求 DID 签名
        let friend_kp = bolloon_p2p::KeyPair::generate();
        let friend_did = friend_kp.did.as_str().to_string();
        let server_did = state.identity.did.as_str().to_string();
        {
            let mut fs = state.forge.lock().await;
            let fr = fs.friends.inbound(&friend_did, &friend_did, 1_000);
            fs.friends.accept(&fr.request_id, 1_001).unwrap();
        }
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_on(state, listener).await;
        });
        let base = format!("http://{addr}");

        tokio::task::spawn_blocking(move || {
            let get_json = |path: &str| -> serde_json::Value {
                ureq::get(&format!("{base}{path}")).call().unwrap().into_json().unwrap()
            };
            let post_json = |path: &str, body: serde_json::Value| -> serde_json::Value {
                ureq::post(&format!("{base}{path}")).send_json(body).unwrap().into_json().unwrap()
            };

            // ① 群组 id = 名字; 同名复用; 不留技术 id
            let g1 = post_json("/api/groups", serde_json::json!({ "name": "聚变小组" }));
            assert_eq!(g1["id"], "聚变小组");
            assert_eq!(g1["reused"], false);
            let g2 = post_json("/api/groups", serde_json::json!({ "name": "聚变小组" }));
            assert_eq!(g2["id"], "聚变小组");
            assert_eq!(g2["reused"], true);
            let list = get_json("/api/groups");
            let ids: Vec<String> = list["groups"]
                .as_array()
                .unwrap()
                .iter()
                .map(|g| g["id"].as_str().unwrap_or_default().to_string())
                .collect();
            assert!(ids.contains(&"聚变小组".to_string()));
            assert!(!ids.iter().any(|i| i.starts_with("gw-")), "群列表里不该再出现技术 id: {ids:?}");

            // 商议群组同样按名字 (此前是「群组 1234」+ gw-xxxx)
            let r1 = post_json("/api/room/new", serde_json::json!({ "name": "商议A" }));
            assert_eq!(r1["id"], "商议A");
            assert_eq!(r1["name"], "商议A");
            assert_eq!(r1["reused"], false);
            let r2 = post_json("/api/room/new", serde_json::json!({ "name": "商议A" }));
            assert_eq!(r2["reused"], true);
            let r3 = post_json("/api/room/new", serde_json::json!({}));
            assert_eq!(r3["name"], "商议", "缺省名不许带数字");
            assert!(!r3["id"].as_str().unwrap().chars().any(|c| c.is_ascii_digit()));

            // ② 好友面: 缺 did / 非好友 / 好友 三种
            let no_did = get_json("/api/agents/public");
            assert_eq!(no_did["ok"], false);
            assert!(no_did["error"].as_str().unwrap().contains("缺少来访者 did"));
            let stranger = get_json("/api/agents/public?did=did:pi:stranger");
            assert_eq!(stranger["ok"], false);
            assert!(stranger["error"].as_str().unwrap().contains("不是本机好友"));
            let friend = get_json(&format!("/api/agents/public?did={friend_did}"));
            assert_eq!(friend["ok"], true, "已加好友的 did 必须能列举: {friend}");
            assert!(friend["agents"].is_array());

            // 对话面 (2026-10-30 起要求 DID 签名):
            // ① 没签名 ⇒ 直接拒, 连好友判断都不走 (防「请求体里写个好友 did 就冒充」)
            let unsigned = post_json(
                "/api/agents/public/chat",
                serde_json::json!({ "from_did": friend_did, "agent_id": "agent-001", "text": "hi" }),
            );
            assert_eq!(unsigned["ok"], false);
            assert!(unsigned["error"].as_str().unwrap().contains("缺签名"), "实得 {unsigned}");
            // ② 签了但不是好友 ⇒ 「不是本机好友」(fail-closed)
            let stranger_kp = bolloon_p2p::KeyPair::generate();
            let s_did = stranger_kp.did.as_str().to_string();
            let s_ts = chrono::Utc::now().timestamp_millis() as u64;
            let s_msg = crate::native::relay_message(&s_did, &server_did, "agent-001", "hi", s_ts);
            let stranger_chat = post_json(
                "/api/agents/public/chat",
                serde_json::json!({
                    "from_did": s_did, "agent_id": "agent-001", "text": "hi",
                    "ts_ms": s_ts, "sig": hex::encode(stranger_kp.sign(s_msg.as_bytes())),
                }),
            );
            assert_eq!(stranger_chat["ok"], false);
            assert!(stranger_chat["error"].as_str().unwrap().contains("不是本机好友"), "实得 {stranger_chat}");
            // ③ 好友签名有效, 但智能体不存在 ⇒ 如实报「没有这个智能体」(说明签名门已过)
            let ts = chrono::Utc::now().timestamp_millis() as u64;
            let msg = crate::native::relay_message(&friend_did, &server_did, "nope", "hi", ts);
            let missing_agent = post_json(
                "/api/agents/public/chat",
                serde_json::json!({
                    "from_did": friend_did, "agent_id": "nope", "text": "hi",
                    "ts_ms": ts, "sig": hex::encode(friend_kp.sign(msg.as_bytes())),
                }),
            );
            assert_eq!(missing_agent["ok"], false);
            assert!(missing_agent["error"].as_str().unwrap().contains("没有这个智能体"), "实得 {missing_agent}");
            // ④ 篡改文本 ⇒ 验签失败 (签名覆盖文本摘要)
            let ts2 = chrono::Utc::now().timestamp_millis() as u64;
            let msg2 = crate::native::relay_message(&friend_did, &server_did, "agent-001", "hi", ts2);
            let tampered = post_json(
                "/api/agents/public/chat",
                serde_json::json!({
                    "from_did": friend_did, "agent_id": "agent-001", "text": "hi, 但是被改了",
                    "ts_ms": ts2, "sig": hex::encode(friend_kp.sign(msg2.as_bytes())),
                }),
            );
            assert_eq!(tampered["ok"], false);
            assert!(tampered["error"].as_str().unwrap().contains("签名验不过"), "实得 {tampered}");

            // 本机代理面: 非好友一律拒 (不给对端地址也不假装成功)
            let proxy_agents = get_json("/api/friends/did:pi:stranger/agents");
            assert_eq!(proxy_agents["ok"], false);
            assert_eq!(proxy_agents["agents"], serde_json::json!([]));
            let proxy_chat = post_json(
                "/api/friends/did:pi:stranger/chat",
                serde_json::json!({ "agent_id": "agent-001", "text": "hi" }),
            );
            assert_eq!(proxy_chat["ok"], false);
        })
        .await
        .unwrap();

        // ③ 界面真源门 (源级): 群组页入口在真源里, 旧顶栏/旧外壳栏都没了, 壳目录那份只是占位
        //    2026-10-30 (用户第二轮): 外壳 = 第一栏本身 —— 不再有独立的 #shellRail 列
        //    (上一轮那列让"第一栏前面多出来一个栏"), 拖拽区挂到 #primaryRail 上。
        assert!(
            !INDEX_HTML.contains("id=\"shellRail\""),
            "不许再有独立外壳栏 —— 外壳就是第一栏 (#primaryRail)"
        );
        assert!(
            !INDEX_HTML.contains("id=\"titlebar\""),
            "旧顶部标题栏必须删掉 (否则与 header 叠两条横栏)"
        );
        assert!(
            INDEX_HTML.contains("id=\"primaryRail\"")
                && INDEX_HTML.contains("data-tauri-drag-region"),
            "第一栏必须存在且自己是窗口拖拽区"
        );
        for need in [
            "id=\"addFriendBtn\"",
            "id=\"joinGroupBtn\"",
            "id=\"groupDots\"",
            "id=\"friendAgents\"",
        ] {
            assert!(INDEX_HTML.contains(need), "群组页入口缺失: {need}");
        }
        assert!(
            INDEX_HTML.contains("/api/friends/"),
            "跨机好友面必须接到界面上"
        );
        const TAURI_UI: &str = include_str!("../../../app-tauri/ui/index.html");
        assert!(
            !TAURI_UI.contains("desktop3col"),
            "rust/app-tauri/ui/index.html 只能是占位页 —— 真源是 bolloon-web/assets/index.html"
        );
    }

    /// `BOLLOON_HOME` 是**进程级全局环境变量**: 两条起真服务的 e2e 并行跑会互相串
    /// (后写的那个把前一条的 home 抢走)。用一把静态锁把它们串起来 ——
    /// 不加这把锁, 通讯录用例会把这条的目录换成自己的。
    static HOME_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 真起一个服务 (端口 0), 用 ureq 走真 HTTP:
    /// bootstrap 带真实消息流 → 分享链接能打开 → 梦想文档作者取 profile → 状态登记
    /// 群内运行时设置 + 好友收件箱: 默认真执行, 伪造签名必须被拒 (2026-10-31)
    #[tokio::test]
    async fn room_runtime_and_friend_inbox_gates() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-web-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_on(state, listener).await;
        });
        let base = format!("http://{addr}");
        let keys = bolloon_p2p::KeyPair::generate();

        tokio::task::spawn_blocking(move || {
            let get_json = |path: &str| -> serde_json::Value {
                ureq::get(&format!("{base}{path}"))
                    .call()
                    .unwrap()
                    .into_json()
                    .unwrap()
            };
            let post_json = |path: &str, body: serde_json::Value| -> serde_json::Value {
                ureq::post(&format!("{base}{path}"))
                    .send_json(body)
                    .map(|r| r.into_json().unwrap_or(serde_json::Value::Null))
                    .unwrap_or(serde_json::Value::Null)
            };

            // 默认: 群里允许真执行 (工具 + kernel loop)
            let rt = get_json("/api/room/runtime");
            assert_eq!(
                rt["runtime"]["tools"],
                serde_json::json!(true),
                "群内默认应可执行"
            );

            // 关掉后立刻反映
            let off = post_json("/api/room/runtime", serde_json::json!({"tools": false}));
            assert_eq!(off["runtime"]["tools"], serde_json::json!(false));
            assert_eq!(
                get_json("/api/room/runtime")["runtime"]["tools"],
                serde_json::json!(false)
            );
            // 关着的时候步数上限也必须被夹住 (不能写 0 也不能写 100000)
            let clamp = post_json(
                "/api/room/runtime",
                serde_json::json!({"tools": true, "max_turns": 100000, "max_secs": 1}),
            );
            assert_eq!(clamp["runtime"]["max_turns"], serde_json::json!(200));
            assert_eq!(clamp["runtime"]["max_secs"], serde_json::json!(10));

            // 好友收件箱: 收件人不是本机 ⇒ 拒
            let wrong = post_json(
                "/api/friend/inbox",
                serde_json::json!({
                    "from_did": keys.did, "to_did": "did:pi:someone-else",
                    "kind": "request", "request_id": "fr-1", "name": "x",
                    "ts_ms": chrono::Utc::now().timestamp_millis(), "sig": "00"
                }),
            );
            assert_eq!(
                wrong["ok"],
                serde_json::json!(false),
                "收件人不是本机必须拒"
            );
            assert!(wrong["error"].as_str().unwrap_or("").contains("收件人"));

            // 借算力: 收件人不是本机 ⇒ 拒; 群池默认空但有 candidates 结构
            let borrow = post_json(
                "/api/pool/infer",
                serde_json::json!({
                    "from_did": keys.did, "to_did": "did:pi:not-me",
                    "group_id": "g", "agent_id": "agent-001", "trigger": "帮我跑一下",
                    "ts_ms": chrono::Utc::now().timestamp_millis(), "sig": "00"
                }),
            );
            assert_eq!(borrow["ok"], serde_json::json!(false));
            assert!(borrow["error"].as_str().unwrap_or("").contains("收件人"));
            // 智能体门户: 没发布时如实说"还没发布", 不是假装有
            let portal = get_json("/api/agents/no-such-agent/portal");
            assert_eq!(
                portal["ok"],
                serde_json::json!(false),
                "没有的智能体要如实报错"
            );
            assert!(
                portal["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("没有这个智能体")
            );

            let credit = get_json("/api/pool/credit");
            assert_eq!(credit["ok"], serde_json::json!(true));
            assert_eq!(
                credit["total_calls"],
                serde_json::json!(0),
                "还没借出过就应该是 0"
            );
            assert_eq!(
                credit["econ_enabled"],
                serde_json::json!(false),
                "默认不假装经济层在跑"
            );
            let pool = get_json("/api/groups/g/pool");
            assert_eq!(pool["ok"], serde_json::json!(true));
            assert!(
                pool["candidates"]
                    .as_array()
                    .map(|a| a.is_empty())
                    .unwrap_or(false)
            );

            // 没有签名的请求 ⇒ 拒 (以前好友请求根本不发, 现在要发就必须签名)
            let unsigned = post_json(
                "/api/friend/inbox",
                serde_json::json!({
                    "from_did": keys.did, "to_did": "did:pi:whatever",
                    "kind": "request", "request_id": "fr-2", "name": "x", "ts_ms": 0, "sig": ""
                }),
            );
            assert_eq!(unsigned["ok"], serde_json::json!(false));
        })
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn share_bootstrap_dream_routes_e2e() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-web-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // data_dir() 走 BolloonHome::resolve(); 本进程只有这条用例碰它
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_on(state, listener).await;
        });
        let base = format!("http://{addr}");

        // ureq 是阻塞客户端 → 放 spawn_blocking, 不占 tokio worker
        tokio::task::spawn_blocking(move || {
            let get_json = |path: &str| -> serde_json::Value {
                ureq::get(&format!("{base}{path}"))
                    .call()
                    .unwrap()
                    .into_json()
                    .unwrap()
            };
            let get_text = |path: &str| -> String {
                ureq::get(&format!("{base}{path}"))
                    .call()
                    .unwrap()
                    .into_string()
                    .unwrap()
            };
            let post_json = |path: &str, body: serde_json::Value| -> serde_json::Value {
                ureq::post(&format!("{base}{path}"))
                    .send_json(body)
                    .unwrap()
                    .into_json()
                    .unwrap()
            };

            // 1) bootstrap: 首启种子会话 + 真实消息流 + 形状字段
            let boot = get_json("/api/bootstrap");
            let sid = boot["state"]["sessions"][0]["id"]
                .as_str()
                .expect("种子会话")
                .to_string();
            assert!(boot["state"]["messages"].is_array());
            assert_eq!(boot["state"]["edge"], serde_json::json!(false));
            assert!(boot["state"]["active_session_id"].as_str().is_some());

            // 2) models: 前端形状 (含 has_key / write_tools)
            let models = get_json("/api/models");
            assert!(models["providers"].is_array());
            assert!(models["providers"][0]["has_key"].is_boolean());
            assert!(models["write_tools"].is_array());

            // 3) 分享: token 不可猜 (24 hex), 页面与 JSON 都真能打开
            let share = post_json("/api/sessions/share", serde_json::json!({ "id": sid }));
            let token = share["token"].as_str().expect("token").to_string();
            assert_eq!(token.len(), 24);
            assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
            assert_eq!(share["url"], serde_json::json!(format!("/share/{token}")));

            let page = get_text(&format!("/share/{token}"));
            assert!(page.contains("只读快照"), "{page}");
            let snap = get_json(&format!("/api/share/{token}"));
            assert_eq!(snap["session_id"], serde_json::json!(sid));

            // 坏 token → 如实说不存在 (不冒充)
            assert!(get_text("/share/deadbeef").contains("分享不存在或已失效"));
            // 会话不存在 → 明确报错, 不返回假链接
            let miss = post_json(
                "/api/sessions/share",
                serde_json::json!({ "id": "sess-nope" }),
            );
            assert!(miss["error"].as_str().unwrap().contains("会话不存在"));

            // 4) 群 + 子讨论: **分开讨论** —— 小组消息不混进父群
            let grp = post_json("/api/groups", serde_json::json!({ "name": "研发群" }));
            let gid = grp["id"].as_str().expect("group id").to_string();
            let topic = post_json(
                &format!("/api/groups/{gid}/topics"),
                serde_json::json!({ "id": "t1", "name": "上线评审", "members": [] }),
            );
            assert_eq!(topic["id"], serde_json::json!("t1"), "{topic}");
            assert_eq!(topic["parent"], serde_json::json!(gid), "{topic}");

            let tid = "t1".to_string();
            let r1 = post_json(
                &format!("/api/groups/{tid}/say"),
                serde_json::json!({ "text": "小组内部意见" }),
            );
            let r2 = post_json(
                &format!("/api/groups/{gid}/say"),
                serde_json::json!({ "text": "群里公开说" }),
            );
            assert!(r1["error"].is_null(), "子讨论发言应成功: {r1}");
            assert!(r2["error"].is_null(), "父群发言应成功: {r2}");

            let sub = get_json(&format!("/api/groups/{tid}/messages"));
            let parent = get_json(&format!("/api/groups/{gid}/messages"));
            // 注意: 群消息的 HTTP 形状字段是 content/sender/seq (不是 text)
            let sub_txt: Vec<&str> = sub["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["content"].as_str())
                .collect();
            let par_txt: Vec<&str> = parent["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["content"].as_str())
                .collect();
            assert!(sub_txt.contains(&"小组内部意见"), "{sub_txt:?}");
            assert!(
                !par_txt.contains(&"小组内部意见"),
                "子讨论消息不该混进父群: {par_txt:?}"
            );
            assert!(par_txt.contains(&"群里公开说"), "{par_txt:?}");
            assert!(
                parent["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["kind"] == "topic"),
                "父群应留有签名 topic 记录"
            );
            assert_eq!(
                get_json(&format!("/api/groups/{gid}/topics"))["topics"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );

            // 5) **统一分享**: 整群与子讨论同一入口、同一套判据
            let join_share = post_json(
                &format!("/api/groups/{gid}/share"),
                serde_json::json!({ "mode": "join" }),
            );
            let link = join_share["invite"]
                .as_str()
                .expect("invite link")
                .to_string();
            assert!(
                link.starts_with(&format!("bolloon://join/{gid}?")),
                "{link}"
            );
            assert!(
                link.contains("&m="),
                "邀请链接必须带 manifest ⇒ 对方开同一个 store: {link}"
            );

            let read_share = post_json(
                &format!("/api/groups/{gid}/share"),
                serde_json::json!({ "mode": "read" }),
            );
            let gtok = read_share["token"].as_str().expect("token").to_string();
            assert_eq!(gtok.len(), 24, "{read_share}");
            assert!(
                get_text(&format!("/share/{gtok}")).contains("群里公开说"),
                "只读快照页应有群消息"
            );
            let gsnap = get_json(&format!("/api/share/{gtok}"));
            assert_eq!(gsnap["kind"], serde_json::json!("group"), "{gsnap}");
            assert_eq!(gsnap["group_id"], serde_json::json!(gid));

            // 未知模式 → 明确报错, 不静默走默认
            let bad = post_json(
                &format!("/api/groups/{gid}/share"),
                serde_json::json!({ "mode": "zip" }),
            );
            assert!(
                bad["error"].as_str().unwrap().contains("未知分享模式"),
                "{bad}"
            );

            // 6) **凭邀请加入**闭环: 从链接的 by=<did> 反解邀请者公钥验签 ⇒ 开出同一个 store
            let joined = post_json(
                "/api/groups/join",
                serde_json::json!({ "link": link.clone() }),
            );
            assert!(joined["error"].is_null(), "邀请加入应成功: {joined}");
            assert_eq!(
                joined["same_store_as_inviter"],
                serde_json::json!(true),
                "{joined}"
            );
            // 篡改签名 ⇒ 必须被拒 (不让伪造链接混进同一个 store)
            let tampered = link.replacen("t=", "t=zz", 1);
            let bad_join = post_json("/api/groups/join", serde_json::json!({ "link": tampered }));
            assert!(
                !bad_join["error"].is_null(),
                "伪造邀请链接必须被拒: {bad_join}"
            );

            // 4) 梦想文档: 作者取真实 profile 名 (不硬编码 user), 并登记到状态
            let dream = post_json(
                "/api/dream/topic",
                serde_json::json!({ "topic": "核聚变口径" }),
            );
            assert_eq!(dream["author"], serde_json::json!("用户"));
            let written = dream["written"].as_str().expect("写入路径").to_string();
            assert!(written.ends_with("核聚变口径.md"), "{written}");
            let last = get_json("/api/dream/last");
            assert_eq!(last["dreams"], serde_json::json!([written]));
            assert!(last["last"].is_null(), "还没做过梦 → 如 null 不编报告");

            // 5) 世界卡片跨机投递: 自己签的 world.card 帧收下入库, 伪卡一律拒收
            let kp = bolloon_p2p::identity::KeyPair::generate();
            let card = bolloon_agent::world::WorldCard {
                title: "跨机卡片".into(),
                summary: "从另一台机器投递".into(),
                media: vec![bolloon_agent::world::CardMedia {
                    kind: bolloon_agent::world::CardMediaKind::Video,
                    url: "ipfs://v".into(),
                    mime: None,
                    name: None,
                }],
                cover: Some(bolloon_agent::world::CardCover {
                    url: "ipfs://cover".into(),
                    kind: bolloon_agent::world::CoverKind::Video,
                }),
                provider_did: kp.did.as_str().into(),
                provider_name: None,
                scope: bolloon_agent::world::CardScope::Public,
                issued_at_ms: 1,
                verification: bolloon_agent::world::CardVerification::Unverified,
                category: None,
                tags: vec![],
                actions: vec![],
                reply_to: None,

                content_rating: None,
            };
            let env = bolloon_agent::world::pack_world_card(&kp, &card, 1);
            let pushed = post_json("/api/world/cards/push", serde_json::to_value(&env).unwrap());
            assert_eq!(pushed["ok"], serde_json::json!(true), "{pushed}");
            assert_eq!(pushed["card"]["title"], serde_json::json!("跨机卡片"));
            assert_eq!(
                pushed["card"]["card"]["verification"],
                serde_json::json!("verified")
            );
            // 封面档位随卡片一起过网 (video → 前端渲染成高卡)
            assert_eq!(
                pushed["card"]["card"]["cover"]["kind"],
                serde_json::json!("video")
            );

            // 伪卡: 换掉正文 (签名不覆盖新内容) → 拒收, 不静默降级
            let mut forged = env.clone();
            forged.payload = serde_json::to_value(bolloon_agent::world::WorldCard {
                title: "伪卡".into(),
                ..card.clone()
            })
            .unwrap();
            let rejected = post_json(
                "/api/world/cards/push",
                serde_json::to_value(&forged).unwrap(),
            );
            assert!(
                rejected["error"].as_str().unwrap().contains("拒收"),
                "{rejected}"
            );

            // 列表端点读到的是刚收的那张 (伪卡没入库)
            let cards = get_json("/api/world/cards");
            assert_eq!(cards["count"], serde_json::json!(1), "{cards}");

            // 6) 两种分享路径: 好友模式 = 自动定向给好友 (不进公域); 公开模式 = 广播给世界
            let mut priv_card = card.clone();
            priv_card.scope = bolloon_agent::world::CardScope::Private;
            let shared_priv = post_json(
                "/api/world/cards/share",
                serde_json::to_value(&priv_card).unwrap(),
            );
            assert_eq!(shared_priv["ok"], serde_json::json!(true), "{shared_priv}");
            assert_eq!(shared_priv["mode"], serde_json::json!("friends"));
            assert_eq!(
                shared_priv["targets"],
                serde_json::json!([]),
                "本用例没有好友 → 如实'没人收到', 不退化成广播"
            );
            // 好友卡发出的信封 scope 仍是 private (把它改成 public 验签必败, 不能偷扩受众)
            let priv_env: bolloon_p2p::envelope::SignedEnvelope =
                serde_json::from_value(shared_priv["envelope"].clone()).unwrap();
            assert_eq!(
                bolloon_agent::world::unpack_world_card(&priv_env)
                    .unwrap()
                    .scope,
                bolloon_agent::world::CardScope::Private
            );

            let mut pub_card = card.clone();
            pub_card.scope = bolloon_agent::world::CardScope::Public;
            let shared_pub = post_json(
                "/api/world/cards/share",
                serde_json::to_value(&pub_card).unwrap(),
            );
            assert_eq!(
                shared_pub["mode"],
                serde_json::json!("broadcast"),
                "{shared_pub}"
            );
            assert!(
                shared_pub["delivery"].as_str().unwrap().contains("世界"),
                "{shared_pub}"
            );

            // 好友模式的卡: 非好友投递 → 拒收 (接收侧也不放水)
            let env2 = bolloon_agent::world::pack_world_card(&kp, &priv_card, 2);
            let rejected_friend = post_json(
                "/api/world/cards/push",
                serde_json::to_value(&env2).unwrap(),
            );
            assert!(
                rejected_friend["error"].as_str().unwrap().contains("好友"),
                "{rejected_friend}"
            );
            // 被拒的没入库
            assert_eq!(get_json("/api/world/cards")["count"], serde_json::json!(1));

            // ── 手机号: 绑定 (DID 签名) → 身份一致 → 挑战登录 → 一次性 → 篡改必须露馅 ──
            assert_eq!(get_json("/api/phone")["bound"], serde_json::json!(false));
            let bind = post_json(
                "/api/phone/bind",
                serde_json::json!({ "phone": "+86 138 0000 0000" }),
            );
            assert_eq!(bind["ok"], serde_json::json!(true), "{bind}");
            assert_eq!(bind["verified"], serde_json::json!(true));
            assert_eq!(
                bind["phone"],
                serde_json::json!("8613800000000"),
                "手机号要归一成纯数字"
            );
            let pk = bind["public_key"].as_str().expect("公钥").to_string();
            assert_eq!(pk.len(), 64, "公钥是 32 字节 hex");

            let pst = get_json("/api/phone");
            assert_eq!(pst["identity_match"], serde_json::json!(true), "{pst}");
            assert_eq!(pst["checks"]["signature"], serde_json::json!(true));

            // 一个手机号不许被第二个 DID 顶掉 (把绑定文件写成别的 DID 模拟另一台机器)
            let bpath = data_dir().join("phone_binding.json");
            let good = std::fs::read_to_string(&bpath).unwrap();
            let mut other: serde_json::Value = serde_json::from_str(&good).unwrap();
            other["did"] = serde_json::json!("did:pi:someone-else");
            std::fs::write(&bpath, serde_json::to_string_pretty(&other).unwrap()).unwrap();
            let clash = post_json(
                "/api/phone/bind",
                serde_json::json!({ "phone": "8613800000000" }),
            );
            assert!(
                clash["error"]
                    .as_str()
                    .unwrap()
                    .contains("已绑定另一个 DID"),
                "{clash}"
            );

            std::fs::write(&bpath, &good).unwrap();
            let ch = post_json("/api/phone/challenge", serde_json::json!({}));
            assert_eq!(ch["nonce"].as_str().unwrap().len(), 32, "{ch}");
            let login = post_json("/api/phone/login", serde_json::json!({}));
            assert_eq!(login["ok"], serde_json::json!(true), "{login}");
            // 挑战一次性: 同一个 nonce 重放必拒
            let replay = post_json("/api/phone/login", serde_json::json!({}));
            assert!(
                replay["error"].as_str().unwrap().contains("已用过"),
                "{replay}"
            );

            // 篡改签名 ⇒ "身份一致" 必须变 false (证明它在真验签, 不是自己签自己)
            let mut tampered: serde_json::Value = serde_json::from_str(&good).unwrap();
            let mut flipped: Vec<char> = tampered["signature"].as_str().unwrap().chars().collect();
            flipped[0] = if flipped[0] == 'a' { 'b' } else { 'a' };
            tampered["signature"] = serde_json::json!(flipped.into_iter().collect::<String>());
            std::fs::write(&bpath, serde_json::to_string_pretty(&tampered).unwrap()).unwrap();
            let after = get_json("/api/phone");
            assert_eq!(after["identity_match"], serde_json::json!(false), "{after}");
            assert_eq!(after["checks"]["signature"], serde_json::json!(false));
            // 被篡改的绑定也不能登录
            let _ = post_json("/api/phone/challenge", serde_json::json!({}));
            let bad = post_json("/api/phone/login", serde_json::json!({}));
            assert_eq!(bad["ok"], serde_json::json!(false), "{bad}");

            let _ = std::fs::remove_dir_all(&home);
        })
        .await
        .unwrap();
    }

    /// 通讯录 (2026-10-28): 真起服务 + 真 HTTP —— 「顶部搜索框搜手机号或姓名找出特定的人」。
    ///
    /// 钉住三件事:
    /// ① **姓名**走本机名片本, 大小写不敏感, 改名不产生重影;
    /// ② **手机号**形状的查询真的去做了跨机尝试 (`cross_machine_tried`), 但没登记对端时
    ///    **如实不命中** —— 不拿本机目录冒充对端、不把"没对手域"说成"查无此人";
    /// ③ 空查询 = 打开通讯录的全量。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn contacts_search_endpoint_e2e() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home =
            std::env::temp_dir().join(format!("bolloon-web-contacts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_on(state, listener).await;
        });
        let base = format!("http://{addr}");

        tokio::task::spawn_blocking(move || {
            let get_json = |path: &str| -> serde_json::Value {
                ureq::get(&format!("{base}{path}"))
                    .call()
                    .unwrap()
                    .into_json()
                    .unwrap()
            };
            let post_json = |path: &str, body: serde_json::Value| -> serde_json::Value {
                ureq::post(&format!("{base}{path}"))
                    .send_json(body)
                    .unwrap()
                    .into_json()
                    .unwrap()
            };

            // 0) 节点能力名单: 新 home 无联系人时也是合法空表 (不是 404/报错)
            let nodes0 = get_json("/api/contacts/nodes");
            assert_eq!(nodes0["ok"], serde_json::json!(true), "{nodes0}");
            assert!(nodes0["items"].as_array().unwrap().is_empty(), "{nodes0}");
            assert!(
                nodes0["note"].as_str().unwrap_or("").contains("local-grants"),
                "能力来源必须如实标注: {nodes0}"
            );

            // 1) 起手是空的
            let empty = get_json("/api/contacts");
            assert!(
                empty["items"].as_array().unwrap().is_empty(),
                "新 home 通讯录为空: {empty}"
            );

            // 2) 存两个备注名
            let a = post_json(
                "/api/contacts/set",
                serde_json::json!({ "did": "did:pi:AAA111", "name": "老李" }),
            );
            assert_eq!(a["ok"], serde_json::json!(true), "{a}");
            // 节点名单应包含刚加的联系人, 未连通时给可操作诊断而非隐藏
            let nodes1 = get_json("/api/contacts/nodes");
            let item = nodes1["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["did"] == "did:pi:AAA111")
                .expect("联系人应出现在节点名单");
            assert_eq!(item["reachable"], serde_json::json!(false), "{item}");
            assert!(
                item["via"].as_str().unwrap_or("").contains("unreachable"),
                "未连通要如实标注: {item}"
            );
            post_json(
                "/api/contacts/set",
                serde_json::json!({ "did": "did:pi:BBB222", "name": "Leo" }),
            );

            // 3) 按**姓名**搜 — 大小写不敏感, 且明确不是跨机搜索
            let s1 = post_json(
                "/api/contacts/search",
                serde_json::json!({ "query": "老李" }),
            );
            assert_eq!(s1["count"], serde_json::json!(1), "{s1}");
            assert_eq!(s1["locals"][0]["did"], serde_json::json!("did:pi:AAA111"));
            assert_eq!(s1["locals"][0]["name"], serde_json::json!("老李"));
            assert_eq!(
                s1["cross_machine_tried"],
                serde_json::json!(false),
                "名字走本机名片本, 不假装跨机: {s1}"
            );

            let s2 = post_json(
                "/api/contacts/search",
                serde_json::json!({ "query": "leo" }),
            );
            assert_eq!(s2["count"], serde_json::json!(1), "大小写不敏感: {s2}");
            assert_eq!(s2["locals"][0]["did"], serde_json::json!("did:pi:BBB222"));

            // DID 片段也能搜到 (拿半截 DID 找人)
            let s3 = post_json(
                "/api/contacts/search",
                serde_json::json!({ "query": "AAA111" }),
            );
            assert_eq!(s3["count"], serde_json::json!(1), "{s3}");

            // 4) 按**手机号**搜 — 形状合法 ⇒ 真的去做了跨机尝试; 但**没登记任何对端**
            //    ⇒ 如实不命中, 不拿本机目录冒充对端
            let s4 = post_json(
                "/api/contacts/search",
                serde_json::json!({ "query": "13800001111" }),
            );
            assert_eq!(
                s4["cross_machine_tried"],
                serde_json::json!(true),
                "手机号形状要走跨机: {s4}"
            );
            assert!(
                s4["directory"].is_null(),
                "没有对手域就不该有目录命中 — 不冒充: {s4}"
            );

            // 5) 空查询 = 打开通讯录的全量
            let s5 = post_json("/api/contacts/search", serde_json::json!({ "query": "" }));
            assert_eq!(s5["count"], serde_json::json!(2), "{s5}");

            // 6) 改名不产生重影 (同一 DID 只留一条)
            post_json(
                "/api/contacts/set",
                serde_json::json!({ "did": "did:pi:AAA111", "name": "老李叔" }),
            );
            let s6 = post_json("/api/contacts/search", serde_json::json!({ "query": "" }));
            assert_eq!(s6["count"], serde_json::json!(2), "改名而不是新增: {s6}");
            let s7 = post_json(
                "/api/contacts/search",
                serde_json::json!({ "query": "老李" }),
            );
            assert_eq!(s7["locals"][0]["name"], serde_json::json!("老李叔"), "{s7}");

            // 7) 空名字写得进去就出鬼了 → 拒
            let bad = post_json(
                "/api/contacts/set",
                serde_json::json!({ "did": "did:pi:CCC333", "name": "  " }),
            );
            assert!(bad["error"].as_str().is_some(), "空名字必须拒: {bad}");
        })
        .await
        .unwrap();

        let _ = std::fs::remove_dir_all(&home);
    }

    /// 公共池跨节点：A 的快照在 B 上**验签通过**才计入全网可用；被改一个数字立刻作废。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_view_crosses_nodes_only_when_signature_holds() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-pool-x-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("rust")).unwrap();
        std::fs::write(
            home.join("rust").join("config.json"),
            r#"{"version":1,"applied_at":"2026-10-29T00:00:00Z","source":"test","operator":"e2e",
                "reason":"pool cross node","config":{"economic":{"enabled":true,"metering_enabled":true}}}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        // 两个节点（各自独立身份 = 不同 did）：B 换成一把新钥匙，模拟另一台机器
        let a = AppState::new(offline_llm());
        let mut b = AppState::new(offline_llm());
        b.identity = Arc::new(KeyPair::generate());
        assert_ne!(
            a.identity.did.to_string(),
            b.identity.did.to_string(),
            "两个节点必须是不同身份"
        );
        let la = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let lb = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let (ua, ub) = (
            format!("http://{}", la.local_addr().unwrap()),
            format!("http://{}", lb.local_addr().unwrap()),
        );
        tokio::spawn(async move {
            let _ = serve_on(a, la).await;
        });
        tokio::spawn(async move {
            let _ = serve_on(b, lb).await;
        });

        let (ua2, ub2) = (ua.clone(), ub.clone());
        tokio::task::spawn_blocking(move || {
            // A 先给公共池充 5 美元（已到账），快照才会有非零现金
            let _: serde_json::Value = ureq::post(&format!("{ua2}/api/econ/pool/topup"))
                .send_json(serde_json::json!({ "usd": 5.0, "by": "alice" }))
                .unwrap()
                .into_json()
                .unwrap();

            // B 是空池
            let b_view: serde_json::Value = ureq::get(&format!("{ub2}/api/econ/pool/view"))
                .call()
                .unwrap()
                .into_json()
                .unwrap();
            assert_eq!(
                b_view["local"]["cash_available_usd"],
                serde_json::json!(0.0)
            );

            // B 拉 A 的快照 ⇒ 验签通过，全网可用 = B(0) + A(5)
            let r: serde_json::Value = ureq::post(&format!("{ub2}/api/econ/pool/peers"))
                .send_json(serde_json::json!({ "url": ua2 }))
                .unwrap()
                .into_json()
                .unwrap();
            assert_eq!(
                r["verified"],
                serde_json::json!(true),
                "签名必须能验过: {r}"
            );

            let after: serde_json::Value = ureq::get(&format!("{ub2}/api/econ/pool/view"))
                .call()
                .unwrap()
                .into_json()
                .unwrap();
            assert_eq!(after["peers"].as_array().unwrap().len(), 1);
            assert_eq!(after["network"]["verified_nodes"], serde_json::json!(2));
            assert_eq!(
                after["network"]["cash_available_sum_usd"],
                serde_json::json!(5.0),
                "只求和验签通过的对端: {after}"
            );

            // 篡改一个数字 ⇒ 验签失败，不计钱，但如实留在列表里
            let snap: serde_json::Value = ureq::get(&format!("{ua2}/api/econ/pool/view"))
                .call()
                .unwrap()
                .into_json()
                .unwrap();
            let mut tampered = snap["local"].clone();
            tampered["cash_available_usd"] = serde_json::json!(999999.0);
            let r2: serde_json::Value = ureq::post(&format!("{ub2}/api/econ/pool/peers"))
                .send_json(serde_json::json!({ "peer": tampered }))
                .unwrap()
                .into_json()
                .unwrap();
            assert_eq!(
                r2["verified"],
                serde_json::json!(false),
                "改数字必须验不过: {r2}"
            );
            let after2: serde_json::Value = ureq::get(&format!("{ub2}/api/econ/pool/view"))
                .call()
                .unwrap()
                .into_json()
                .unwrap();
            assert_eq!(
                after2["network"]["cash_available_sum_usd"],
                serde_json::json!(0.0),
                "伪造的不许计入: {after2}"
            );
            assert_eq!(after2["network"]["unverified_nodes"], serde_json::json!(1));
        })
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 诚信标识**只给智能体**：人类侧 messages 视图没有 trust、也没有 trust_visible=true。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trust_badge_is_hidden_from_humans_but_visible_to_agents() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("rust")).unwrap();
        std::fs::write(
            home.join("rust").join("config.json"),
            r#"{"version":1,"applied_at":"2026-10-29T00:00:00Z","source":"test","operator":"e2e",
                "reason":"trust visibility","config":{"economic":{"enabled":true,"metering_enabled":true}}}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_on(state, listener).await;
        });
        let base = format!("http://{addr}");
        tokio::task::spawn_blocking(move || {
            let grp: serde_json::Value = ureq::post(&format!("{base}/api/groups"))
                .send_json(serde_json::json!({ "name": "标识测试群" }))
                .unwrap()
                .into_json()
                .unwrap();
            let gid = grp["id"].as_str().unwrap().to_string();
            let _: serde_json::Value = ureq::post(&format!("{base}/api/groups/{gid}/say"))
                .send_json(serde_json::json!({ "text": "大家好" }))
                .unwrap()
                .into_json()
                .unwrap();

            // 人类视角：没有 trust_visible，也拿不到任何 trust 字段
            let human: serde_json::Value = ureq::get(&format!("{base}/api/groups/{gid}/messages"))
                .call()
                .unwrap()
                .into_json()
                .unwrap();
            assert_eq!(human["trust_visible"], serde_json::json!(false), "{human}");
            for m in human["messages"].as_array().unwrap() {
                assert!(m.get("trust").is_none(), "人类侧不许出现诚信标识: {m}");
            }

            // 智能体视角：标记可见（这条是普通消息，所以只是"视图可见"，不代表有标记）
            let agent: serde_json::Value =
                ureq::get(&format!("{base}/api/groups/{gid}/messages?role=agent"))
                    .call()
                    .unwrap()
                    .into_json()
                    .unwrap();
            assert_eq!(agent["trust_visible"], serde_json::json!(true), "{agent}");
        })
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 删掉的群对**所有群接口**都等于不存在 —— 以前只有列表过滤, 群消息/成员/邀请/发言照样通,
    /// 于是"删了还在"是真实体感。同时钉住"软删可回": 用删除前取的邀请链接重新加入, 群会回来。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deleted_group_is_gone_from_every_api_but_rejoinable() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-delgate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("rust")).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_on(state, listener).await;
        });
        let base = format!("http://{addr}");
        tokio::task::spawn_blocking(move || {
            let get = |p: &str| -> serde_json::Value {
                ureq::get(&format!("{base}{p}"))
                    .call()
                    .unwrap()
                    .into_json()
                    .unwrap()
            };
            let post = |p: &str, body: serde_json::Value| -> serde_json::Value {
                ureq::post(&format!("{base}{p}"))
                    .send_json(body)
                    .unwrap()
                    .into_json()
                    .unwrap()
            };

            let grp = post("/api/groups", serde_json::json!({ "name": "删了就该没了" }));
            let gid = grp["id"].as_str().unwrap().to_string();
            post(
                &format!("/api/groups/{gid}/say"),
                serde_json::json!({ "text": "删前留一句" }),
            );
            // 删除前先拿邀请链接: 这个链接就是"软删可回"的凭据
            let link = get(&format!("/api/groups/{gid}/invite"))["link"]
                .as_str()
                .unwrap()
                .to_string();

            // 软删 (不加 hard)
            let del = post(&format!("/api/groups/{gid}/delete"), serde_json::json!({}));
            assert_eq!(del["hard"], serde_json::json!(false), "{del}");

            // ① 列表里没有
            let list = get("/api/groups");
            assert!(
                list["groups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|g| g["id"] != serde_json::json!(gid)),
                "删掉的群还���列表里: {list}"
            );
            // ② 消息读不到 (智能体视角也一样)
            let msgs = get(&format!("/api/groups/{gid}/messages?role=agent"));
            assert_eq!(msgs["deleted"], serde_json::json!(true), "{msgs}");
            assert!(
                msgs["messages"].as_array().unwrap().is_empty(),
                "删了还能读到历史: {msgs}"
            );
            // ③ 成员看不到
            assert_eq!(
                get(&format!("/api/groups/{gid}/members"))["deleted"],
                serde_json::json!(true)
            );
            // ④ 不能往里说话
            let said = post(
                &format!("/api/groups/{gid}/say"),
                serde_json::json!({ "text": "还想发" }),
            );
            assert_eq!(said["ok"], serde_json::json!(false), "{said}");
            // ⑤ 不再签发邀请
            assert_eq!(
                get(&format!("/api/groups/{gid}/invite"))["ok"],
                serde_json::json!(false)
            );

            // ⑥ 凭删除前那条邀请链接重新加入 ⇒ 群回来 (软删不是焚尸)
            let rejoin = post("/api/groups/join", serde_json::json!({ "link": link }));
            assert!(rejoin.get("error").is_none(), "重新加入失败: {rejoin}");
            let msgs2 = get(&format!("/api/groups/{gid}/messages?role=agent"));
            assert_ne!(
                msgs2["deleted"],
                serde_json::json!(true),
                "重加回来了就该能读: {msgs2}"
            );
            assert_eq!(msgs2["messages"].as_array().unwrap().len(), 1);
        })
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// 共享资源池接口真跑（真 HTTP）：登记供给 → 认捐 → 确认入池 → 给意图挂预算 → 探针可见。
    ///
    /// 判据：① `owner_authorized=false` 的供给可登记但**不可选用**；② 认捐只是承诺，
    /// 确认后公共池才有钱；③ 意图预算挂上后 `limits` 回读一致；④ 探针能看到同一份事实。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn econ_shared_pool_endpoints_e2e() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-econ-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("rust")).unwrap();
        std::fs::write(
            home.join("rust").join("config.json"),
            r#"{"version":1,"applied_at":"2026-10-29T00:00:00Z","source":"test","operator":"e2e",
                "reason":"共享池 e2e","config":{"economic":{"enabled":true,"metering_enabled":true}}}"#,
        )
        .unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_on(state, listener).await;
        });
        let base = format!("http://{addr}");

        tokio::task::spawn_blocking(move || {
            let get = |p: &str| -> serde_json::Value {
                ureq::get(&format!("{base}{p}")).call().unwrap().into_json().unwrap()
            };
            let post = |p: &str, b: serde_json::Value| -> serde_json::Value {
                ureq::post(&format!("{base}{p}")).send_json(b).unwrap().into_json().unwrap()
            };

            // ① 未授权的供给：登记成功但不可被自动选用
            let r = post(
                "/api/econ/providers",
                serde_json::json!({ "id": "alice-gpu", "kind": "community_model",
                                    "models": [{ "model": "qwen3-27b" }], "owner_authorized": false }),
            );
            assert_eq!(r["ok"], serde_json::json!(true), "{r}");
            assert_eq!(r["selectable"], serde_json::json!(false), "登记 ≠ 授权: {r}");

            // 授权后就进可选用集合
            let r = post(
                "/api/econ/providers",
                serde_json::json!({ "id": "alice-gpu", "kind": "community_model",
                                    "models": [{ "model": "qwen3-27b" }], "owner_authorized": true }),
            );
            assert_eq!(r["selectable"], serde_json::json!(true), "{r}");

            // ② 认捐 → 承诺不进池；确认后进池
            let c = post(
                "/api/econ/contributions",
                serde_json::json!({ "contributor": "alice", "kind": "cash_sponsor", "cash_usd": 5.0 }),
            );
            assert_eq!(c["ok"], serde_json::json!(true), "{c}");
            let cid = c["id"].as_str().unwrap().to_string();
            let probe0 = get("/api/econ/probe");
            assert_eq!(
                probe0["pool"]["contribution_cash_usd"],
                serde_json::json!(0.0),
                "只是承诺，池子里不许有钱: {probe0}"
            );
            let cfg = post(
                &format!("/api/econ/contributions/{cid}/confirm"),
                serde_json::json!({ "by": "bob" }),
            );
            assert_eq!(cfg["ok"], serde_json::json!(true), "{cfg}");
            assert_eq!(
                cfg["pool"]["contribution_cash_usd"],
                serde_json::json!(5.0),
                "确认后入池: {cfg}"
            );

            // 自证无效：alice 不能自己确认自己的贡献
            let c2 = post(
                "/api/econ/contributions",
                serde_json::json!({ "contributor": "carol", "kind": "cash_sponsor", "cash_usd": 1.0 }),
            );
            let cid2 = c2["id"].as_str().unwrap().to_string();
            let self_ok = post(
                &format!("/api/econ/contributions/{cid2}/confirm"),
                serde_json::json!({ "by": "carol" }),
            );
            assert_eq!(self_ok["ok"], serde_json::json!(false), "自己验收自己必须拒: {self_ok}");

            // ③ 意图预算
            let b = post(
                "/api/econ/intent/group:g1:1/budget",
                serde_json::json!({ "max_model_calls": 5, "max_cash_usd": 0.5 }),
            );
            assert_eq!(b["ok"], serde_json::json!(true), "{b}");
            assert_eq!(b["limits"]["max_model_calls"], serde_json::json!(5));
            assert_eq!(b["enforcement"], serde_json::json!(false), "默认 shadow 不拦");

            // ④ 探针能看到同一份事实 + 群聊接话规则
            let probe = get("/api/econ/probe");
            assert_eq!(probe["pool"]["contribution_cash_usd"], serde_json::json!(5.0), "{probe}");
            assert!(probe["providers"].as_array().unwrap().iter().any(|p| p["id"] == "alice-gpu"));
            assert_eq!(probe["group_reply"]["default_when_large"], serde_json::json!(5));

            // ⑤ 接话人数：默认规则 + 警长设定
            let l0 = get("/api/groups/none/reply-limit");
            assert_eq!(l0["reply_limit"], serde_json::json!(0), "空群 0 人");
            // 空群没有可选的内部智能体 ⇒ 没有警长 ⇒ 设置必须被拒（fail-closed，不臆造授权）
            let l1 = post("/api/groups/g1/reply-limit", serde_json::json!({ "n": 7, "by": "sheriff" }));
            assert_eq!(l1["ok"], serde_json::json!(false), "无警长时不许设置: {l1}");
            assert!(
                l1["error"].as_str().unwrap_or("").contains("警长"),
                "拒绝理由必须说清是缺警长: {l1}"
            );
            let l2 = post("/api/groups/g1/reply-limit", serde_json::json!({ "n": 5000 }));
            assert_eq!(l2["ok"], serde_json::json!(false), "超过 1000 上限要拒: {l2}");
        })
        .await
        .unwrap();

        let _ = std::fs::remove_dir_all(&home);
    }

    /// 群聊计量: **一条群消息触发的多个 agent 调用共用一个根意图**，且每次调用一条事件。
    ///
    /// 判据（走真咽喉 `call_model_metered`，不是直接调 econ）：
    /// ① 三个 agent 各调一次 ⇒ 账本 3 条事件，`intent_id` 全同、`agent_id` 各异、`group_id` 同一个；
    /// ② 失败也记（status=failed、token 留空不编），provider/model 如实落盘；
    /// ③ 经济层没挂 ⇒ 一条都不记（关闭态零记录）。
    #[tokio::test]
    async fn group_calls_share_one_root_intent_in_meter() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-econ-group-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        // 让 provider 解析走 test 这条（否则会在解析阶段提前返回，根本到不了调用）
        {
            let mut fs = state.forge.lock().await;
            fs.settings.provider = "test".into();
            fs.settings.model = "test-model".into();
        }
        let cfg = bolloon_config::EconomicConfig {
            enabled: true,
            metering_enabled: true,
            ..Default::default()
        };
        let econ = std::sync::Arc::new(bolloon_econ::ShadowEconomy::new(cfg, None));
        assert!(state.econ.set(econ.clone()).is_ok());

        let intent = "group:g1:1700000000000";
        for agent in ["agent-a", "agent-b", "agent-c"] {
            let r = crate::native::call_model_metered(
                &state,
                "你是群成员",
                vec![],
                Some(crate::native::EconCtx {
                    intent_id: intent.to_string(),
                    group_id: Some("g1".into()),
                    session_id: Some("room-g1".into()),
                    agent_id: Some(agent.into()),
                    bill_did: None,
                    surface: "web-room".into(),
                }),
            )
            .await;
            assert!(r.is_err(), "假上游必然失败: {r:?}");
        }

        let evs = econ.meter().events_for_intent(intent);
        assert_eq!(evs.len(), 3, "三个 agent 调用 ⇒ 三条事件");
        let mut agents: Vec<String> = evs
            .iter()
            .filter_map(|e| {
                e.evidence
                    .as_ref()?
                    .get("agent_id")?
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        agents.sort();
        assert_eq!(
            agents,
            vec!["agent-a", "agent-b", "agent-c"],
            "每个 agent 各自一条"
        );
        for e in &evs {
            assert_eq!(e.status, bolloon_econ::MeterStatus::Failed, "失败也要记");
            assert!(
                e.tokens_in.is_none() && e.tokens_out.is_none(),
                "失败时 token 不许编 0"
            );
            assert_eq!(e.provider, "test");
            assert_eq!(
                e.evidence
                    .as_ref()
                    .and_then(|v| v.get("group_id"))
                    .and_then(|v| v.as_str()),
                Some("g1")
            );
            assert_eq!(e.intent_id.as_deref(), Some(intent), "根意图必须共用");
        }
        // 同一条群消息的总花费 = 这条 intent 下所有事件之和（这里没价格表 ⇒ 只有 token 维度）
        assert_eq!(econ.report().by_intent[intent].events, 3);

        // ③ 关闭态：不挂 econ ⇒ 零记录、也不报错
        let state2 = AppState::new(offline_llm());
        {
            let mut fs = state2.forge.lock().await;
            fs.settings.provider = "test".into();
            fs.settings.model = "test-model".into();
        }
        let r = crate::native::call_model_metered(
            &state2,
            "x",
            vec![],
            Some(crate::native::EconCtx {
                intent_id: "group:g1:2".into(),
                group_id: Some("g1".into()),
                session_id: Some("room-g1".into()),
                agent_id: Some("a".into()),
                bill_did: None,
                surface: "web-room".into(),
            }),
        )
        .await;
        assert!(r.is_err());
        assert!(state2.econ.get().is_none(), "关闭态根本没构造经济层");

        let _ = std::fs::remove_dir_all(&home);
    }

    /// 经济层 shadow 真跑: **默认关闭时零行为**, 打开后只记账不拦不换。
    ///
    /// 判据 (真 HTTP, 不是读代码):
    /// ① 没有 config.json ⇒ `/api/econ/report` 回 `enabled=false` 且账本为空;
    /// ② 写 `{"economic":{"enabled":true}}` 重启服务 ⇒ `enabled=true` / `mode=shadow` /
    ///    `enforcement_enabled=false` (没有显式强制就不许强制);
    /// ③ 报告里不出现任何凭证字段 (密钥不上线)。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn econ_shadow_mode_is_off_by_default_and_honest_when_on() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-econ-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        // 起一个服务 (端口 0) 并取一条报告
        async fn report_once(home: &std::path::Path) -> serde_json::Value {
            let _ = home;
            let state = AppState::new(offline_llm());
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = serve_on(state, listener).await;
            });
            tokio::task::spawn_blocking(move || {
                ureq::get(&format!("http://{addr}/api/econ/report"))
                    .call()
                    .unwrap()
                    .into_json::<serde_json::Value>()
                    .unwrap()
            })
            .await
            .unwrap()
        }

        // ① 默认关闭: 报告如实说"没开", 账本是空的 (不是"零成本", 是"没在计量")
        let off = report_once(&home).await;
        assert_eq!(off["enabled"], serde_json::json!(false), "{off}");
        assert_eq!(off["meter"]["events"], serde_json::json!(0), "{off}");
        assert!(off["would_block"].as_array().unwrap().is_empty());
        assert_eq!(
            off["meter"]["unpriced_events"],
            serde_json::json!(0),
            "关闭态不是'零成本', 是'没在计量': {off}"
        );

        // ② 显式打开 (仍默认 shadow): 只记账, 不强制
        // 落盘形状是 **ConfigSnapshot** (version/config/…), 不是裸 AppConfig ——
        // 直接写 AppConfig 会被 load_from_file 判解析失败并静默保持默认。
        std::fs::create_dir_all(home.join("rust")).unwrap();
        std::fs::write(
            home.join("rust").join("config.json"),
            r#"{"version":2,"applied_at":"2026-10-29T00:00:00Z","source":"test",
                "operator":"e2e","reason":"打开经济层 shadow",
                "config":{"economic":{"enabled":true,"metering_enabled":true}}}"#,
        )
        .unwrap();
        let on = report_once(&home).await;
        assert_eq!(on["enabled"], serde_json::json!(true), "{on}");
        assert_eq!(on["mode"], serde_json::json!("shadow"), "{on}");
        assert_eq!(on["metering_enabled"], serde_json::json!(true));
        assert_eq!(
            on["enforcement_enabled"],
            serde_json::json!(false),
            "打开经济层不等于允许强制: {on}"
        );
        assert_eq!(on["settlement_enabled"], serde_json::json!(false));
        assert_eq!(
            on["price_version"],
            serde_json::Value::Null,
            "没价格表就不许编价格"
        );

        // ③ 凭证不上线: 报告里不许出现 key/secret 形状
        let raw = on.to_string().to_lowercase();
        for forbidden in ["api_key", "apikey", "authorization", "sk-", "secret"] {
            assert!(
                !raw.contains(forbidden),
                "经济层报告泄漏了 `{forbidden}`: {on}"
            );
        }

        let _ = std::fs::remove_dir_all(&home);
    }

    /// 2026-11-04: 修「切智能体跳回第一个 / 切会话用户气泡消失」的回归门
    #[tokio::test]
    async fn active_selection_and_user_message_persist_e2e() {
        let _guard = HOME_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("bolloon-web-active-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        unsafe { std::env::set_var("BOLLOON_HOME", &home) };

        let state = AppState::new(offline_llm());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = serve_on(state, listener).await;
        });
        let base = format!("http://{addr}");

        tokio::task::spawn_blocking(move || {
            let get_json = |path: &str| -> serde_json::Value {
                ureq::get(&format!("{base}{path}")).call().unwrap().into_json().unwrap()
            };
            let post_json = |path: &str, body: serde_json::Value| -> serde_json::Value {
                ureq::post(&format!("{base}{path}"))
                    .send_json(body)
                    .unwrap()
                    .into_json()
                    .unwrap()
            };
            let boot = get_json("/api/bootstrap");
            let aid = boot["state"]["agents"][0]["id"].as_str().unwrap().to_string();

            // ① 新会话 + 把选择落盘 → bootstrap 必须回显它 (以前恒回 first)
            let s = post_json("/api/sessions", serde_json::json!({ "agent_id": aid }));
            let sid = s["id"].as_str().unwrap().to_string();
            let act = post_json("/api/active", serde_json::json!({ "agent_id": aid, "session_id": sid }));
            assert_eq!(act["active_session_id"], serde_json::json!(sid));
            let boot2 = get_json("/api/bootstrap");
            assert_eq!(boot2["state"]["active_session_id"], serde_json::json!(sid), "选择必须被持久化回显");
            assert_eq!(boot2["state"]["active_agent_id"], serde_json::json!(aid));

            // ② 不存在的智能体 → 明确拒, 不静默改成第一个
            let bad = post_json("/api/active", serde_json::json!({ "agent_id": "agent-ghost" }));
            assert!(bad["error"].is_string(), "幽灵 agent 必须拒: {bad}");

            // ③ 用户消息**在回答之前**就落盘 (模型是 offline 的, 照样不能丢问句)
            let _ = post_json(
                "/api/chat",
                serde_json::json!({ "session_id": sid, "agent_id": aid, "message": "这句必须留下来" }),
            );
            let boot3 = get_json("/api/bootstrap");
            let sess = boot3["state"]["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["id"] == serde_json::json!(sid))
                .expect("会话还在");
            let msgs = sess["messages"].as_array().unwrap();
            assert!(
                msgs.iter().any(|m| m["role"] == serde_json::json!("user")
                    && m["text"].as_str().unwrap_or("").contains("这句必须留下来")),
                "用户消息必须落盘: {msgs:?}"
            );

            // ④ 判断力: 演化一次 → 读面立刻可见 (以前空库 + 不落盘, 重启就清零)
            let _ = post_json(
                "/api/judgment",
                serde_json::json!({ "statement": "先做最小版本再扩展", "domain": "web", "confidence": 0.8 }),
            );
            let tops = get_json("/api/judgment?q=web");
            assert!(tops.to_string().contains("先做最小版本再扩展"), "演化后的判断必须可见: {tops}");

            // ⑤ cron/心跳: tick 循环在 serve_on 里真起; 这里验可观测面形状
            // ⑥ 好友×智能体授权面: 非好友一律拒 (白名单外能力也写不进去)
            let g = post_json(
                &format!("/api/agents/{aid}/grants"),
                serde_json::json!({ "did": "did:pi:ghost", "caps": ["chat", "full_local"] }),
            );
            assert!(
                g["error"].as_str().unwrap_or("").contains("好友"),
                "非好友不许授权: {g}"
            );

            // ⑦ 邀请进群跨机链路: 非好友/无授权一律拒 (对端 fail-closed)
            let jg = post_json(
                "/api/agents/public/join-group",
                serde_json::json!({ "from_did": "did:pi:ghost", "agent_id": aid, "link": "bolloon://join/x" }),
            );
            assert!(
                jg["error"].as_str().unwrap_or("").contains("好友"),
                "非好友不许代邀请: {jg}"
            );

            // ⑧ 好友只读指挥: 无 command_readonly 授权一律拒 (永不开放本地完全权限)
            let cmd = post_json(
                "/api/agents/public/command",
                serde_json::json!({ "from_did": "did:pi:ghost", "agent_id": aid, "instruction": "看看 /tmp" }),
            );
            assert!(
                cmd["error"].as_str().unwrap_or("").contains("好友"),
                "非好友不许指挥: {cmd}"
            );

            // ⑨ SQL 工具类: 只读查询可用, 写语句必须被拒 (与 agent sql_query 同一实现)
            let ok_sql = post_json("/api/sql/query", serde_json::json!({ "sql": "SELECT 1 AS one" }));
            assert_eq!(ok_sql["ok"], serde_json::json!(true), "{ok_sql}");
            assert_eq!(ok_sql["result"]["row_count"], serde_json::json!(1));
            let bad_sql = post_json("/api/sql/query", serde_json::json!({ "sql": "DELETE FROM memories" }));
            assert_eq!(bad_sql["ok"], serde_json::json!(false), "写语句必须拒: {bad_sql}");

            // ⑩ 世界主动补能力: social 意图缺能力 → 自动写方法型 skill 并入库
            let wf = post_json("/api/world/fulfill", serde_json::json!({ "text": "想认识一些爬山的朋友" }));
            let authored = wf["upgrade"]["skills_authored"].as_array().cloned().unwrap_or_default();
            assert!(!authored.is_empty(), "应自动产出 skill: {wf}");
            let skills = std::fs::read_to_string(home.join("rust").join("skills.json")).unwrap_or_default();
            assert!(skills.contains("补能力法"), "skill 必须落盘: {skills}");

            let cron = get_json("/api/cron");
            assert_eq!(cron["interval_s"], serde_json::json!(30), "cron 间隔: {cron}");
            assert!(cron["ticks"].as_u64().is_some());
            assert!(cron["note"].as_str().unwrap_or("").contains("tick"));

            let _ = std::fs::remove_dir_all(&home);
        })
        .await
        .unwrap();
    }
}
