---
title: Bot gateway（Telegram/QQ/微信/DIAP → 本地 agent）
source: 会话 2026-12-23（Rust 工作区新增 crate `bolloon-gateway`）+ 2026-12-30（DIAP 原生直连）
created: 2026-12-23
last_confirmed: 2026-12-30
schema_version: 2
audience: self
stage: current
status: current
confidence: high
entity_type: chapter
tags: [gateway, telegram, qq, weixin, diap, bot, rust, hermes-borrow, delivery-ledger]
---

# Bot gateway（Telegram / QQ / 微信 → 本地 agent）

## 一句话

把 Telegram bot 消息变成一次 bolloon agent turn，回复走同一个本地 `/api/chat`；
**网关只做协议翻译 + 路由 + 出站投递**，不复制 agent/工具/权限/预算逻辑。

## 动机

- `slash.rs` 里明确写着「bolloon 没有 Telegram/Discord/Slack 网关，会话不能交接出去」。
- Hermes 的 gateway 拆法可借（adapter / inbound / outbound / session / delivery ledger），
  但 Hermes 是 Python 单体，Telegram 适配器单就 6k 行（媒体、topic、富文本、洪水控制）。
- 本轮 **Telegram 长轮训 + QQ WebSocket + 微信 iLink 长轮训**，纯文本 + 命令；独立 Rust crate 与独立进程，避免影响 App/CLI。
- 三个平台复用同一 `Platform` 接口、dispatcher/ledger/engine；QQ/微信适配器从 Hermes 插件源码反推协议（真实凭据未验证）。
- 2026-12-30 增加 **DIAP 原生直连**（`diap-backend` 特征，`diap-rs-sdk 0.3.7`）：`src/diap/` 的 `DiapPlatform`/`DiapSender` 直连 iroh，把 IrohMessage 当 Hermes ChatMessage JSON 收发；复用同一 dispatcher/ledger/engine。配置 `[diap]`（enabled/allow_all/allowed_node_ids/allowed_chat_ids/once_timeout_secs），纯 DIAP 设 `telegram.enabled=false`；构建需 `--features diap-backend`。与 Hermes 默认 **gossip** 传输不同：直连需对端用直连模式（Hermes 插件直连/Rust 直连客户端）；gossip 适配后续。allowlist 空=拒绝（fail closed，区别于 Telegram 空=允许），文本仅，`once` 窗口后中止任务。

## 架构

```
Telegram Bot API      QQ WS (op 0/10/11/7/9)     微信 iLink getupdates
   │  getUpdates          │  WS 消息事件            │  长轮询 get_updates_buf
   ▼                      ▼                         ▼
bolloon-gateway（独立进程，cargo bin）
   ├─ adapter      telegram.rs / qq.rs / weixin.rs：协议 → Inbound；错误不含 URL/token
   ├─ dispatcher   每个 chat 一个 worker（单 chat 串行），授权/命令/会话
   ├─ engine       POST /api/chat {message, session_id} → {reply}
   │              POST /api/chat/stop {session_id}
   └─ outbound     按 max_reply_chars 分条 → 对应平台 send API；ledger 落盘
          ▲
          └── state.json（per-platform offset/seen/cursor/sessions/deliveries）

bolloon web（127.0.0.1:54188）—— 唯一执行面：agent、工具、Harness 权限、预算、模型路由
```

分层原则（沿用 AGENTS.md 的架构纪律）：网关是 **Adapter + 传输**，不是 Kernel/Harness 的第二实现；
新增能力先走「端口/适配器」，不改 `bolloon-web` 业务逻辑。

## 文件

| 路径 | 职责 |
|---|---|
| `rust/crates/bolloon-gateway/src/main.rs` | 命令行（run/once/status/init-config/version） |
| `config.rs` | TOML 配置、token 解析（env > 0600 文件 > 明文告警）、校验 |
| `telegram.rs` | Bot API 客户端（getUpdates/sendMessage/sendChatAction/getMe）、429/5xx 重试、错误不带 URL |
| `qq.rs` | QQ WebSocket 网关（gateway URL、Identify/Resume、op 0/10/11/7/9、REST 发送、token 缓存） |
| `weixin.rs` | 微信 iLink 长轮训（headers、context_token、sync_buf cursor、sendmessage、分条/去重） |
| `dispatcher.rs` | per-chat worker、命令分发、/new 会话映射、typing 心跳、分条发送、ledger 更新；`Platform` trait + `PlatformHub`（Telegram/QQ/微信/DIAP） |
| `protocol.rs` | `Inbound`/`ChatType`/`MessageSender`/`SentMessage` 协议（四平台唯一下游接口） |
| `engine.rs` | 本地 `/api/chat` 与 `/api/chat/stop` |
| `state.rs` | state.json 原子写、offset/seen/会话/投递账本、崩溃恢复 |
| `text.rs` | 分条（优先换行边界）与截断 |
| `chat.rs` | 斜杠命令与文案 |
| `diap/mod.rs` | DIAP 门（feature/diap-backend 门控） |
| `diap/protocol.rs` | ChatMessage 编解码/allowlist/parse/去重 key（Hermes 兼容） |
| `diap/platform.rs` | DiapPlatform/DiapSender：iroh 直连、listener、allowlist+去重、dispatch/reply；roundtrip + 平台 E2E 测试 |

## 状态与崩溃语义

- `state.json`：tmp 文件 + rename 原子写；`offset` = 已确认给 Telegram 的下一个 update_id；
  `seen_update_ids` 防重投（最近 2000）；`sessions` 键 `dm:<user>` / `chat:<chat_id>` → session_id。
- 投递账本 `pending → attempting → delivered | failed`；`attempting` 崩溃恢复时回 `pending` 并告警
  （**at-least-once**：可能重复发送，靠 `telegram_message_id` 人工核对；比丢消息更对用户友好）。
- 非文本消息（图片/文件/语音）当前静默忽略（不回“不支持”），避免刷屏（QQ/微信同）。
- 每平台独立 cursor/seen：Telegram 用 offset，QQ 用 message_id 去重 + 恢复 session，微信用 `get_updates_buf`。
- 微信 `sync_buf` 只在整批处理成功后推进；dispatch 失败则整批重放，已处理 id 在 `seen` 里不会重复回 agent。

## 命令

`/start` `/help` `/new`（新会话）`/stop`（取消当前回答）`/status`（运行时长/本地 API/投递统计/offset）
`/id`（chat_id/user_id，方便配白名单）。支持 `/cmd@BotName`；未识别的 `/cmd` 原样交给 agent。

## 配置

默认 `~/.bolloon/gateway.toml`（不存在也能跑，token 必须靠环境变量或 token 文件）。

```toml
[telegram]
bot_token_env = "BOLLOON_TELEGRAM_TOKEN"   # 或 bot_token_file = "~/.bolloon/telegram.token"（0600）
api_base_url = "https://api.telegram.org"
poll_timeout_secs = 30
# allowed_chat_ids = [123456789]
# allowed_user_ids = [123456789]

# QQ（WebSocket 网关 + REST 发送）
# [qq]
# enabled = true
# token_env = "QQ_BOT_TOKEN"          # 或 token 直接写（不推荐）
# app_id = "1234567890"
# client_secret = "xxx"
# allowed_chat_ids = ["GROUP_OPENID"]
# allowed_user_ids = ["USER_OPENID"]

# 微信（iLink 长轮训）
# [weixin]
# enabled = true
# token_env = "WEIXIN_TOKEN"
# account_id = ""                      # 机器人自身 id（判断群/私聊，可空）
# allowed_chat_ids = ["room_or_user_id"]
# allowed_user_ids = ["from_user_id"]

# DIAP 原生直连（--features diap-backend 构建；纯 DIAP 时 telegram.enabled=false）
# [diap]
# enabled = true
# allow_all = true                      # 或 allowed_node_ids / allowed_chat_ids（空=拒绝）
# allowed_node_ids = ["<node_id>"]
# allowed_chat_ids = ["<chat_id>"]
# once_timeout_secs = 30

[local]
api_url = "http://127.0.0.1:54188"
request_timeout_secs = 120

[gateway]
state_file = "~/.bolloon/gateway/state.json"
max_reply_chars = 3800
typing_interval_secs = 4
```

`bolloon-gateway init-config` 生成上面的模板（不含 token）。

## 运行

前提：bolloon web 服务已启动（默认 `127.0.0.1:54188`，`bolloon web` 或 App 运行时），且模型/账本配置可用。

```bash
# 示例（用户 systemd）
# ~/.config/systemd/user/bolloon-gateway.service
# [Service]
# ExecStart=%h/.cargo/bin/bolloon-gateway run --config %h/.bolloon/gateway.toml
# EnvironmentFile=%h/.bolloon/gateway.env   # 0600，放 BOLLOON_TELEGRAM_TOKEN
# Restart=on-failure

bolloon-gateway run        # 常驻
bolloon-gateway once       # 取一批后退出（测试/手动）
bolloon-gateway status     # 配置/账本/本地 API 健康（不打印 token）
```

## 安全与边界

- **allowlist 为空 = 任何能找到机器人的人都能发消息**；自用请设置 `allowed_user_ids`（/id 可取 id）。
- 网关不持有私钥，不发起付款/任务；agent 工具权限、预算、审计照本机 Harness/Policy 执行。
- token 只从 env/0600 文件读；平台 URL 含 token/密钥，代码与日志不打 URL；错误不含 token。
- QQ access token 缓存 2h，失效后重拉；微信 token 同理（环境变量）。
- 三平台都是长轮训/WebSocket（无 webhook）；`Platform` trait 已抽，加平台只加 adapter + 工厂。
- 不流式：等完整回复再分条发送；不支持 Markdown/HTML 格式（纯文本）。

## 与 Hermes gateway 的对应

| Hermes | 本轮 |
|---|---|
| `delivery_ledger`（outbox 三态 + 崩溃语义） | `state.rs` 同构，attempting 回 pending 重发 |
| `SessionSource`（platform/chat/type/user/thread） | `chat_key` 简化版（dm:/chat:），群不区分用户 |
| platform adapter 插件机制 | `Platform` trait + `platform_from_config` 工厂（Telegram/QQ/微信/DIAP） |
| `channel_directory`/同类错误节流 | 未做（单 bot、单进程） |
| 6k 行 Telegram 适配（媒体/topic/富文本/洪水） | 刻意不做，避免重走 |
| Hermes DIAP 插件（默认 gossip / 可直连） | 本轮 Rust 直连 iroh + ChatMessage；gossip 适配未做 |

## 验证

- `cargo test -p bolloon-gateway --features diap-backend`：**54/0**（6 协议单测 + 双节点 iroh roundtrip + 平台 run→mock `/api/chat`→回复 E2E + 既有 46）+ 1 e2e；`cargo test -p bolloon-gateway`（默认特征）**52/0**（46 + 6 协议）；`cargo check --workspace` 0 error；fmt 干净。
- `cargo test -p bolloon-gateway`：既有 46 单测（Telegram/分条/命令/配置 8 + QQ 20 + 微信 18）+ 1 e2e；e2e 用真实 release 级二进制 + mock Telegram Bot API + mock `/api/chat`：发消息 → echo → 1200 字符分条（1000/206）→ `/status` → state.json 出现 `delivered`。
- QQ/微信另有 mock 冒烟（本地 WS/iLink + mock 发送）：QQ 验证 Identify/Resume/群与私聊路径/拒绝；微信验证 headers/context_token/cursor/去重/拒绝；DIAP 双节点 roundtrip + 平台 dispatch/reply E2E（mock `/api/chat`）。
- `cargo clippy -p bolloon-gateway --all-targets`：0 warning（仓库既有的 workspace manifest 警告除外）。
- `cargo build --release -p bolloon-gateway`：成功（rustc 1.100.1）。
- **未验证**：真实 Telegram/QQ/微信 token、真实 Bot API/iLink/gateway（无凭据）；QQ wss 依赖 rustls 特性（已配）；DIAP 需真实第三方直连客户端（Hermes 默认 gossip 传输不同）；全量 workspace 测试以本次运行为准。

## 已知限制与下一步

1. xchat：X Chat 的 E2E 加密（X Chat XDK + `XCHAT_ACCESS_TOKEN`/Activity 轮询）需要 X 账号配对与加密层，当前不实现；下一步可另做一个 adapter（先把协议/加密依赖跑通）。
2. Discord/Slack 适器（同样走 `/api/chat`，可复用 dispatcher/ledger）。
3. webhook 模式（公网 HTTPS + 请求签名/令牌校验）。
4. 媒体/语音/文件、下行 Markdown/HTML 转义；QQ 频道/富文本、微信语音/图片。
5. 流式返回（先发占位或 edit）；群内 @bot 识别与按用户/群授权（QQ/微信已按 chat+user 授权）。
6. `bolloon gateway status` 子命令；与 Tauri/App 常驻/托盘集成。
7. 账本可视化（/status 已给计数，加失败原因列表）。
8. DIAP 直连 vs Hermes 默认 gossip：本实现直连 iroh + ChatMessage，Hermes 默认 gossip 对端需直连模式（或后续 gateway gossip 适配）；真实第三方 DIAP 聊天客户端未跑；仅文本；`once` 窗口后中止任务（常驻用 run）。