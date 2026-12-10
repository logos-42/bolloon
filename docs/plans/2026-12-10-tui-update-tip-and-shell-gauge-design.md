# TUI 更新提示 + Shell 实时输出仪表设计

日期：2026-12-10
状态：设计确认，待实现
决策人：leo

## 1. 需求

1. TUI 里要有**可更新的提示（tips）**：进入会话前同步检查一次 GitHub release，有新版本就在启动 Dashboard 打一行 tip；不常驻、不自动安装。
2. agent 在 TUI 中执行 shell 命令时，底部状态栏要有一个**可点击仪表**：显示「跑命令 3.2s」这类进行中状态；点击展开浮层，能看到**运行中**的 stdout/stderr 尾部。
3. 顺便修掉 shell 工具执行期间不排空管道、大输出可能把子进程堵到超时的问题。

## 2. 现状证据（探索结论）

| 项 | 现状 | 证据 |
|---|---|---|
| 更新提示 | chat 启动不检查更新；`DashboardData.update_status` 硬编码「⚙ 本地构建」；只有 `bolloon status` 调 `update_tip()` | `cli/src/main.rs:2271-2288`、`3648`、`2071`、`2132-2136` |
| 已有能力 | `github_latest_version()` 只读 release tag，平台无关，默认 GitHub API，支持 `BOLLOON_UPDATE_API_BASE` 注入 | `cli/src/main.rs:4210+` |
| shell 输出 | `run_one()` 子进程退出后才 `read_to_string` 两条管道；中途只有 `try_wait()`；结果一次性返回 | `agent/src/shell_tool.rs:454-526`、`405-435` |
| 流事件 | `LoopObserver` 只有 turn/tool begin/result/end，没有 chunk；`GateEvent` 也不含输出 | `agent/src/kernel_loop.rs:221-231`、`harness/src/harness.rs:197-210` |
| TUI 底部 | `Chrome::render_block()` 渲染 status/composer/model/metrics 行；工具运行期只有 spinner + 秒表 + `⚙ n` 计数 | `tui/src/app.rs:450-498`、`80-119` |
| 点击 | 已有 SGR 鼠标解析、`InputOutcome::Mouse`、`Chrome::fold_click()` 命中测试；chat 循环未开启鼠标上报 | `tui/src/select.rs:376-455`、`app.rs:634-669`、`873-878`、`cli/src/main.rs:2401-2413` |
| 装配点 | CLI 手工装配 `BuiltinExecutor::new(cancel, bypass, script_run)`，与 `CliObserver` 同进程 | `cli/src/main.rs:351`、`2899-2917` |

## 3. 方案选择

- **A（选定）Agent 输出端口**：在 `bolloon-agent` 定义 `ToolOutputTap`，`ShellExecutor::with_output_tap()` 注入；CLI 实现适配器写进 `CliUi`。Harness/Kernel 不动，符合「优先新增端口，不新增核心状态 / 不把逻辑塞进 Kernel」的架构原则。
- B（弃）：给 `LoopObserver` 加 `on_tool_output`，chunk 经 kernel_loop 转发。语义更统一，但要改 observer trait 和循环，跨层更多。
- C（弃）：agent 里放全局 broadcast channel。改动最小，但引入新的全局单例，违反架构原则 4。

## 4. 设计

### 4.1 启动更新提示（第 1 节，已确认）

- `run_chat` 组装启动 Dashboard 之前，调用现有 `github_latest_version()` 的**短超时变体**（3s 上限），同步查一次 release。
- `DashboardData.update_status` 不再写死：纯函数 `startup_update_status(local, Result<latest, err>)` 计算三种分支：
  - 有新版本 → `⬆ vX 可更新 · /update install`
  - 已是最新 / 无网络 / 解析失败 → 保持原文本 `⚙ 本地构建`，静默降级。
- tip 只在启动面板出现一次；不常驻底部、不自动安装、不弹确认。
- 测试：纯函数覆盖三分支，不联网。

### 4.2 Shell 真流式 + 底部可点击仪表（第 2 节，已确认）

**数据通路（Agent 端口 → CLI 适配器 → TUI）**

- `bolloon-agent` 新增 `tool_output.rs`：`ToolOutputTap` trait（`Send + Sync`）暴露 `push(call_id: &str, stream: Stdout|Stderr, chunk: &[u8])`；trait 默认无操作或由调用方决定是否注入。
- `ShellExecutor` 增 `tap: Option<Arc<dyn ToolOutputTap>>`，通过 `with_output_tap(self, tap) -> Self` builder 注入，保留 `new()` 原签名。
- `run_one()` 把 stdout/stderr 改为两个并发 reader：边读边推 tap、边累积到最终输出缓冲；原 `try_wait`/取消/超时逻辑不变；reader 结束后 join。最终 `ToolResult.output` 语义与内容保持兼容（仍含截断策略）。**tap 失败只丢弃，不影响工具执行**。
- CLI 实现 tap 适配器：chunks 写入 `CliUi` 中的有界 tail（`VecDeque<String>`，约 200 行 / 64KB 上限，按行聚合 stdout/stderr 前缀）。`on_tool_begin` 绑定当前 call_id 并初始化状态；`on_tool_result` 标记完成（保留最后一次结果供点击回看，下个工具开始时替换）。

**TUI 呈现**

- `StatusBar` 增 `shell_gauge: Option<String>` 与命中矩形（渲染时记录坐标）；`render_block()` 在 status/model 行加入：`▶ 跑命令 3.2s · 点击看输出`，命令结束后短暂显示 `✓ 命令完成 · 点击看输出`。
- 点击仪表：展开底部状态栏**上方** ≤8 行浮层，显示 tail 最近行（标注 `[out]` / `[err]`），由现有 100ms tick 重绘；ESC 或再次点击关闭；终端高度不足时自动缩到可用行数。
- chat 循环进入时开启 SGR 鼠标上报（`\x1b[?1000h\x1b[?1006h`），退出时关闭；`Chrome::fold_click()` 扩展命中仪表矩形，未命中仍走原折叠面板逻辑。
- Harness / Kernel 完全不改；PTY daemon 不改。

### 4.3 边界与验收（第 3 节，已确认）

**改动文件**

- `rust/crates/bolloon-agent/src/tool_output.rs`（新增）
- `rust/crates/bolloon-agent/src/shell_tool.rs`
- `rust/crates/bolloon-agent/src/builtin_tools.rs`（仅 builder 透传）
- `rust/crates/bolloon-cli/src/main.rs`
- `rust/crates/bolloon-tui/src/app.rs`

**测试**

- agent：假 tap + 1MB 输出，断言「进程未结束时已收到 chunk」且「不超时完成」，同时验证无 tap 时行为不变。
- CLI：纯函数测更新 tip 三分支（有新版本 / 已最新 / 错误）。
- TUI：仪表与浮层渲染文本、命中坐标、开/关状态切换单测。

**验收**

- `cargo fmt` / `cargo check` / 聚焦单测覆盖 agent、tui、cli 三个 crate；一次真 TUI 冒烟（让 agent 跑一条输出较大的 shell 命令，点击仪表看到运行中 tail）。
- 明确不做：不改 PTY daemon、不加配置开关、不碰 Web/App、不做更新自动安装。

## 5. 风险与回退

- 并发 reader 改变 shell 输出的到达时序：合并时按流分缓冲、最终拼接顺序与旧实现一致；单测钉住结果字符串。
- 鼠标上报与既有折叠面板点击共存：仪表命中优先，未命中原样转发；退出时关闭上报，避免终端残留模式。
- 回退策略：各改动点相互独立——先撤 TUI 呈现层，再撤 tap 注入，shell 执行器可单独回退到「退出后读管道」。
