---
title: Bolloon 当前状态
source: session
created: 2026-07-04
last_confirmed: 2026-11-13
schema_version: 2
audience: self
stage: current
status: current
confidence: high
entity_type: chapter
tags: [status, rust-workspace, app-0.7.8, release-gate, world-cards, contribution-proof]
---

# Bolloon 当前状态

**只保留当前事实。** 2026-07 ~ 2026-10 的逐条流水（TS 时代代码结构表、已关闭的风险、旧版本发布记录、K0–K10 台账）已从本文件移除；需要追溯请查 [`log.md`](./log.md) 与 git 历史。本文件不再重复记录「已完成」的历史任务。

## 版本与发布

| 项 | 当前 |
|---|---|
| 线上 App | **0.7.8**（GitHub Pages + jsDelivr 验签通过；手动包 `~/Downloads/Bolloon_0.7.8_x64.dmg`） |
| 代码分支 | `Rust`，**已有多批功能未进安装包**，下一版按 semver 只能是 **0.7.9**（`0.7.8_1` / 四段版本号 Tauri 与 Cargo 都不接受） |
| 签名密钥 | 已换钥（id `90ED1F410A295CD7`），三件套 0600 存 `rust/app-tauri/src-tauri/.tauri/` + 备份；**≤0.7.5 客户端无法自动升级，需手动重装一次** |
| 发布门 | `scripts/tauri-release.sh`（密钥三件套 → 公钥一致 → 版本一致 → 构建签名 → 本地真验签）+ `scripts/verify-updater-signature.mjs`（Node blake2b512 + ed25519 真验 minisign）；**打包后必须真启动冒烟**（曾拦下启动崩溃的坏包） |
| 外部待办 | `bolloon.cn` 是另一台独立主机，仍可能返回旧清单与 404 产物路径，需人工同步 `update/` 或从 endpoints 移除 |

## 架构现状

- 内核全在 `rust/crates/`（`bolloon-agent` / `bolloon-llm` / `bolloon-web` / `bolloon-p2p` / `bolloon-x402` / `bolloon-econ` / `bolloon-cli` 等）；Node 只剩脚本与站点。
- **Web / App / CLI 三端同源**：桌面壳加载内嵌服务的同一份 `assets/index.html`（`?app=desktop`）；CLI 通过 HTTP 调同一套 `/api/*`，壳不写业务。
- 数据目录 `~/.bolloon/`（`rust/` 下是 native-state、技能、判断力、信念库等；`agent/` 下是信念 SQLite / todo）。
- **API key 不明文**：链式凭据后端 = 系统钥匙串优先、失败落 `~/.bolloon/secrets/` 的 AES-256-GCM 加密文件；前端只拿 `has_key` 布尔，重启直接可用。

## 当前能力快照（详见 `log.md` 当日行）

| 面 | 现状 |
|---|---|
| 好友 / 群组 | 好友「⋯」全套设置、选择式授权（普通/信任/极度信任三档）、群首轮全员并发（上限 20）、中断一次广播全停、流光面板定高、回合沉淀（技能/意图/判断力/记忆） |
| 世界模式 | 卡片「⋯」9 项、IPFS/IPNS/Web 链接、固定/持续更新、付费 x402 卡片与买方链路、音乐（唱片/歌词跟随）与视频（封面/全屏半屏）卡片、gap 资产卡片、AI 工具 `world_card_publish` |
| 交互与推荐 | 每次点击 → 记忆/判断力/工作流/信念四件套；点击上下文按「未对话全量 / 对话中洞察过滤」注入；接受/拒绝写状态并反馈推荐引擎 |
| 贡献与善意 | 贡献积分显示在左下角余额：服务交付 +5（不可自报）、共享 skill +0.5 / 卡片 +0.3；累计只增不减，仅购买增值服务消耗；求助零分也分发；**跨机可验证**用 DID 自带公钥验签。**2026-11-08 起侧栏贡献分徽标与「用贡献分换增值服务」入口已删**（见 `log.md` 当日 `fix(web)` 行）；单位口径见 [unit-design-cp-ep.md](./unit-design-cp-ep.md)（不做币/点，只做不可转让 receipt） |
| 路由与成本 | 真实调用账本 + 任务×成本矩阵 + 影子→真路由（带回退）+ 本地小模型 / Ollama Cloud 登记 + 特化包评测与外溢 |
| 安全边界 | 好友永远拿不到「本地完全权限」；极度信任档开放 shell 但保留审计/预算/取消；只读指挥走显式工具白名单 |
| 终端 TUI | AI 循环期间 100ms 全周期重绘（秒表连续）、忙时输入草稿实时上屏 + Enter 排队、提交后输入框立即清空；`/agent` 切换当前智能体，`/did /wallet /ipfs /ipns` 全按它读取且可 copy；`/model` 接全量 200+ 家目录；`/help` 默认只列可用命令 |
| 跨机互联 | 手工登记对端 URL 后：双向好友 + DID 验签消息 + 远程 shell 执行（授权分级 / 逐工具审计）；手机号绑定自动发布盲索引，`/api/contacts/connect` 按手机号一步连上；`/api/agents/{id}/reach-out` 让智能体主动跨机开口（cron 默认关闭）。**整链走 DIAP（Rust 原生，crates.io `diap-rs-sdk 0.3.7`）**：`BOLLOON_DIAP=1` 后 `peer_json`/目录查询/互加回调自动优先走 iroh 隧道；两条去中心化发现路径：**gossip**（DID 签名记录每节点都存都转发）+ **Kademlia DHT**（libp2p 0.57，`PUT/GET_RECORD` 按手机号派生 key 分散存取），**陌生人只输手机号即可互联**（分别实测 `via:"去中心化发现"` / `via:"Kademlia DHT"`）。**多轮交流**：session_id 由双方 DID 确定性派生，消息双向落盘，对端用最近 12 轮上下文回答；`/chat/history` 回看、`/chat/auto` 智能体自动接力（轮数预算）。**发现与连接**：手机号 / **邮箱** / **DID** 三种都能直连（`/api/contacts/connect {query,kind}` 或 `{did}`）；Kademlia DHT 默认启用（`BOLLOON_DHT=0` 才关），顺序固定在 gossip → Kademlia DHT → **边缘目录兜底**（`bolloon.cn` / Workers，`BOLLOON_RENDEZVOUS=off` 可完全禁用）。**QUIC 交流留痕且可读**：`/api/quic/history` 每条带 `kind`（chat/command/connect/api）与指令摘要；跨机指令同时进会话历史。**多设备共享通道**：`/api/cross-chat/{export,import,sessions}` 幂等合并会话历史（重复导入不翻倍）；**自动同步**：`/api/devices/register` 登记后后台每 30s 互拉增量（`BOLLOON_DEVICE_SYNC_SECS` 可调、`=0` 关闭），设备列表自动扩散。DHT/gossip 仍需至少一个 bootstrap peer；公共 pkarr/Mainline relay 本机不可达；无 SMS，隧道只走 JSON API |
| Kernel / UI | 双核分工（A 机制 / B 执行）+ **真心跳文件互检/补拍** + 三模式统一事件面 + 8 端口 VFS/dispatch + 网页/终端同源（`bolloon kernel …`）；执行步骤显示工具名与 shell 结果、文档全屏阅读、卡片互动、好友面板、模型池绑定、路由使用费 |

## 2026-11-13 新增能力（支付隧道 / 世界分享 QUIC / 青少年模式）

- **支付走 QUIC / 去中心化通道**：跨机充值申报 `pay_claim` 原裸 `ureq::post` 改为 `crate::native::peer_json`（DIAP 隧道优先、回落 HTTP）；x402 购买与世界付费本就走 `peer_json`（`x402_buy.rs` / `world_interact.rs`）。加密钱包为真实 EVM 钱包，结算走 `bolloon-econ` 内部信用；付费链路整体与聊天/指令同一条去中心化路径。
- **世界分享自动走 QUIC + 回退**：`world_cards_share` QUIC 直发优先，未走通的好友经 `peer_json` 投递（DIAP 优先、回落 HTTP）；接收端按信封签名去重。`media` 卡片 `distribute=true` 与 `world_fulfill`（gap→fulfill）产出的卡片本就是 **AI 自动生成并自动定向投递给好友**，不进公域。
- **青少年模式（默认成人）**：`world.rs` 新增 `ContentRating{General(默认)/Mature}` 枚举 + 服务端关键词兜底打标 `auto_rate`；`WorldCard.content_rating` 字段（不进签名载荷，旧帧兼容）。`native.rs`：`UiSettings.youth_mode` 开关、`set_settings` 可设；入站 `deliver_world_card` 在 youth_mode 开启时拒收成人级卡；展示 `world_cards` 过滤成人卡；`media_card` 本机生成处自动分级。正常使用者是成人，`youth_mode=false` 默认。

## 2026-11-14 新增能力（智能体直接发邮件）

- **智能体获得发邮件能力**：`mail_send`/`mail_sync`/`mail_accounts`/`mail_search`/`mail_read` 五个工具早已注册，但会话装配从不注入 `MailService`（`builtin_harness` 固定传 `None`）⇒ 智能体调 `mail_*` 一律报「未接线」。**现已接线**：默认 harness 启动即 `build_service(&BolloonHome::resolve()).ok()` 注入本机邮件服务，CLI `run_chat` 同步注入（`with_mail`）。`mail_send`/`mail_sync` 是写/联网操作，受 Harness 权限门控（默认不授权，需显式授予或完全访问才真发）；只读工具默认授权。`mail_send` 出于防串号设计仍走 `BolloonHome::resolve()` 对齐当前进程 home，生产进程 home 配好账号即生效。
- **补 SMTP 密码写入入口**：密码不进 `accounts.json`，存系统凭据后端（键 `mail:<email>`，macOS 钥匙串 / Windows DPAPI / Linux Secret Service）。新增 CLI `/mail password <邮箱> [密码]`（省略密码从 stdin 读一行，不进 shell history）与 Web `POST /api/mail/password`（纳入 `FULL_ACCESS_GATED_PREFIXES` 总闸）。账号元数据仍走 `mail/accounts.json`。护栏不变：单收件人、禁含密码/OTP/私钥/卡号类正文、`check_send_guard` 硬拒。
- **验证**：`builtin_tools` 新增接线测试（注入后 `mail_accounts` 已接线并返回配置账号）通过；`mail` 模块 41、`builtin_tools` 15 全过；CLI/Web 编译通过。

## 2026-12-23 新增能力（bot gateway）

- 独立 Rust crate `rust/crates/bolloon-gateway`（bin `bolloon-gateway`）：Telegram Bot API 长轮训 →
  每个 chat 一个串行 worker → 本地 `/api/chat` → 按上限分条回复；`/start /help /new /stop /status /id`。
- `state.json` 持久化 offset/seen/会话映射/投递账本（pending→attempting→delivered|failed；崩溃时
  attempting 回 pending 重发，at-least-once，可能重复）。token 只取环境变量/0600 文件，支持 allowlist
  （空=允许所有，启动告警）。
- 验证：`cargo test -p bolloon-gateway` 9/9（单测 + mock Bot API/mock `/api/chat` 的 e2e：分条、
  /status、账本 delivered）、`cargo clippy --all-targets` 0 warning、release build 成功（rustc 1.100.1）。
  真实 Telegram Bot API 凭据未验证。
- 2026-12-23 扩容：QQ（WebSocket 网关 + REST 发送，token/appid+client_secret 自动获取、Resume/重连）
  与微信（iLink 长轮训、context_token、sync_buf 仅整批成功后推进、去重/授权/拒绝）接入同一
  `Platform` 接口 + dispatcher/ledger；`platform_from_config` 工厂按配置启用。**验证**：`cargo test
  -p bolloon-gateway` 46 单测（QQ 20 / 微信 18 / 基础 8）+ 1 e2e，clippy 0 warning，release 构建成功；
  QQ/微信分别用本地 mock WS/iLink 冒烟（Identify/Resume、群/私聊路径、context_token/cursor/去重/拒绝）。
  真实三平台凭据与线上协议未验证；QQ wss 需 rustls 特性（已配）。
- 边界：仅纯文本、长轮训/WebSocket、不支持媒体/流式；agent 权限/预算仍走本机 Harness；allowlist 为空时
  任何人可找到机器人后发消息；xchat 因 E2E 加密/XDK 与账号配对未实现（文档记为下一步）。

## 当前已知边界（2026-11-08 复核）

1. **链上**：ETH 只登记用户提供的 `tx_hash`，本机不代签；IPFS 锚定需本机 Kubo 或真实 CID；orbitdb / 跨机共识层未接。
2. **跨机分发**：`world_cards_share` 反序列化成标准 `WorldCard`，媒体卡片 `presentation` 扩展字段对端看不到舞台。**2026-11-13 已补 QUIC 之外的投递回退**：QUIC 直发优先（仅已登记 socket 的好友），未走通 QUIC 的好友经 `peer_json`（`diap-backend` 开时走 iroh 隧道优先、否则回落 HTTP）推到对端 `/api/world/cards/push`；接收端 `deliver_world_card` 按信封 `signature` 去重，QUIC+HTTP 双通道不重复入库。
3. **Kernel**：双核心跳是**本机文件互检**（`~/.bolloon/kernel-ha/{a,b}.unified.heartbeat.json`；可读回 `dual_core` 的 `{a,b}.heartbeat.json`，但不覆盖其 fence/seq），启动后前 15s 为相位预热（`phase_ok=false`）；事件序号网页/CLI 统一取 `max(seq)+1`，重启与外部写入都不倒退；跨进程 HA 仍需 `BOLLOON_HA`，外部进程的核只如实报 stale、不由本进程代打；事件面/VFS 是本机机制面，跨机共识未接。
4. **模型**：API 用户自配；每会话/每智能体绑定在**主聊天与群聊旁路**都用真实 `session_id`（不再拿 `group_id` 冒充），`enforce` 路由不覆盖显式绑定；幂等缓存 key = 规范化后的 provider+model+session+完整请求（tools 排序），TTL 10 分钟 / 200 条上限 / 命中率可查，**工具回合单列 `skipped` 不计入命中率分母**；provider 端 KV prefix（`cache_prompt`/`cached_tokens`）仍未接；模型分享卡片能否导入取决于对端；旧 `charge_model` token 扣费函数保留但**零调用**。
5. **额度**：付费 = 路由调度次数（100 万次 0.001 元），只有**成功响应**才记一次（缓存命中 / 调用失败 / 账本记账都不计，没用成不收费）；不按 token、不动贡献积分、不再有余额闸与充值提示；历史账本仅作参考。
6. **求助响应**：候选响应者仅本机智能体，跨机响应要对端配合。
7. **Ollama Cloud**：`deepseek-v4.1-flash` 不在免费额度（HTTP 402），可用 `gpt-oss:20b` 等；key 曾在对话里出现，建议轮换。
8. **更新链**：`bolloon.cn` 主机未同步；jsDelivr 有缓存延迟。

## 下一步优先级

| 优先级 | 任务 |
|---|---|
| P0 | 打 **0.7.9**：把 0.7.8 之后全部批次（付费卡 / Ollama / key 持久化 / 三档授权 / 媒体卡片 / 贡献验证 / 交互沉淀 / Kernel 双核与 UI）打进包，走发布门 + 真启动冒烟 + 线上验签 |
| P0 | 人工同步 `bolloon.cn` 的 `update/`，或把它从 updater endpoints 去掉 |
| P1 | 跨机 `presentation` 字段保留（信封层带扩展字段）；真 Kubo / orbitdb 锚定与跨机贡献账本同步 |
| P1 | 歌词逐字时间轴、自建 IPFS 网关配置 |
| P2 | x402 真实小额链上交易走完 `world/pay/confirm`，让 `receipts.paid` 第一次为 1 |
| P2 | 清理旧 `charge_model` token 扣费遗留（需先迁移历史账本）；接 provider 端 KV prefix 命中指标（`cached_tokens`） |
| P2 | 跨进程 HA 真两节点验收（`BOLLOON_HA=1` 各选 A/B + 孤儿接管），并消除启动 15s 相位预热窗口 |

> 2026-11-08：11 项需求已实现并完成一次**代码复核 + 漏洞收口**（另一批次存在假接线：心跳恒真、group 模式误判、卡片计数永为 0、群分享函数未定义、缓存截断、路由费重复计等，见 [`log.md`](./log.md) 当日 `fix(kernel/ui)` 行）；挂起测试已清零。
> 维护纪律：本文件只写「现在是什么 / 还差什么 / 下一步」；每批实现细节写 [`log.md`](./log.md) 一行，不再往这里堆流水。
