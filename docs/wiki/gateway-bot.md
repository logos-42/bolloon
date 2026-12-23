---
title: Bot gateway（Telegram → 本地 agent）
source: 会话 2026-12-23（Rust 工作区新增 crate `bolloon-gateway`）
created: 2026-12-23
last_confirmed: 2026-12-23
schema_version: 2
audience: self
stage: current
status: current
confidence: high
entity_type: chapter
tags: [gateway, telegram, bot, rust, hermes-borrow, delivery-ledger]
---

# Bot gateway（Telegram → 本地 agent）

## 一句话

把 Telegram bot 消息变成一次 bolloon agent turn，回复走同一个本地 `/api/chat`；
**网关只做协议翻译 + 路由 + 出站投递**，不复制 agent/工具/权限/预算逻辑。

## 动机

- `slash.rs` 里明确写着「bolloon 没有 Telegram/Discord/Slack 网关，会话不能交接出去」。
- Hermes 的 gateway 拆法可借（adapter / inbound / outbound / session / delivery ledger），
  但 Hermes 是 Python 单体，Telegram 适配器单就 6k 行（媒体、topic、富文本、洪水控制）。
- 本轮只做 **Telegram 长轮训 + 纯文本 + 命令**，独立 Rust crate 与独立进程，避免影响 App/CLI。

## 架构

```
Telegram Bot API
   │  getUpdates (long polling, offset 确认)
   ▼
bolloon-gateway（独立进程，cargo bin）
   ├─ adapter      telegram.rs：协议 → Inbound；错误不含 URL/token
   ├─ dispatcher   每个 chat 一个 worker（单 chat 串行），授权/命令/会话
   ├─ engine       POST /api/chat {message, session_id} → {reply}
   │              POST /api/chat/stop {session_id}
   └─ outbound     按 max_reply_chars 分条 → sendMessage；ledger 落盘
          ▲
          └── state.json（offset / seen / sessions / deliveries）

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
| `dispatcher.rs` | per-chat worker、命令分发、/new 会话映射、typing 心跳、分条发送、ledger 更新 |
| `engine.rs` | 本地 `/api/chat` 与 `/api/chat/stop` |
| `state.rs` | state.json 原子写、offset/seen/会话/投递账本、崩溃恢复 |
| `text.rs` | 分条（优先换行边界）与截断 |
| `chat.rs` | 斜杠命令与文案 |

## 状态与崩溃语义

- `state.json`：tmp 文件 + rename 原子写；`offset` = 已确认给 Telegram 的下一个 update_id；
  `seen_update_ids` 防重投（最近 2000）；`sessions` 键 `dm:<user>` / `chat:<chat_id>` → session_id。
- 投递账本 `pending → attempting → delivered | failed`；`attempting` 崩溃恢复时回 `pending` 并告警
  （**at-least-once**：可能重复发送，靠 `telegram_message_id` 人工核对；比丢消息更对用户友好）。
- 非文本消息（图片/文件/语音）当前静默忽略（不回“不支持”），避免刷屏。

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
- token 只从 env/0600 文件读；Telegram URL 含 token，代码与日志不打 URL；错误不含 token。
- 只实现长轮训（需公网 HTTPS + webhook 才能换；adapter 留了扩展空间，尚未抽 trait）。
- 不流式：等完整回复再分条发送；不支持 Markdown/HTML 格式（纯文本）。

## 与 Hermes gateway 的对应

| Hermes | 本轮 |
|---|---|
| `delivery_ledger`（outbox 三态 + 崩溃语义） | `state.rs` 同构，attempting 回 pending 重发 |
| `SessionSource`（platform/chat/type/user/thread） | `chat_key` 简化版（dm:/chat:），群不区分用户 |
| platform adapter 插件机制 | `telegram.rs` 单适配器，未抽 trait（下一步） |
| `channel_directory`/同类错误节流 | 未做（单 bot、单进程） |
| 6k 行 Telegram 适配（媒体/topic/富文本/洪水） | 刻意不做，避免重走 |

## 验证

- `cargo test -p bolloon-gateway`：8 单测（分段/命令/token/配置）+ 1 e2e。
  e2e 用真实 release 级二进制 + mock Telegram Bot API + mock `/api/chat`：发消息 → echo → 1200 字符分条（1000/206）→ `/status` → state.json 出现 `delivered`。
- `cargo clippy -p bolloon-gateway --all-targets`：0 warning（仓库既有的 workspace manifest 警告除外）。
- `cargo build --release -p bolloon-gateway`：成功（rustc 1.100.1）。
- **未验证**：真实 Telegram token/真实 Bot API（无凭据）。

## 已知限制与下一步

1. Discord/Slack 适器（同样走 `/api/chat`，可复用 dispatcher/ledger）。
2. webhook 模式（公网 HTTPS + 请求签名/令牌校验）。
3. 媒体/语音/文件、下行 Markdown/HTML 转义。
4. 流式返回（先发占位或 edit）；群内 @bot 识别与按用户授权。
5. 抽 `PlatformAdapter` trait；`bolloon gateway status` 子命令；与 Tauri/App 常驻/托盘集成。
6. 账本可视化（/status 已给计数，加失败原因列表）。