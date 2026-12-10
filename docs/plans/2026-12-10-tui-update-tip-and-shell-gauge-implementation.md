# TUI 更新提示 + Shell 实时输出仪表实施计划

日期：2026-12-10
对应设计：`2026-12-10-tui-update-tip-and-shell-gauge-design.md`
说明：`writing-plans` skill 未安装在当前环境，按仓库既有 `-implementation.md` 惯例手工起草。

## Step 1 — Agent 输出端口（可独立回退）

文件：`rust/crates/bolloon-agent/src/tool_output.rs`（新增）、`shell_tool.rs`、`builtin_tools.rs`、`lib.rs`

1. 定义 `OutputStream { Stdout, Stderr }` 与 `ToolOutputTap: Send + Sync { fn push(&self, call_id: &str, stream: OutputStream, chunk: &[u8]) }`。
2. `ShellExecutor` 增 `tap: Option<Arc<dyn ToolOutputTap>>`；新增 `with_output_tap(self, tap) -> Self`，`new()`/`with_mode()` 签名保持不变。
3. `run_one()`：stdout/stderr 改为 `tokio::spawn` 两个 reader，循环 `read()` 小缓冲（8KB），推 tap 后写入对应 `Arc<Mutex<Vec<u8>>>`；保留 try_wait/取消/超时；退出后 join reader，再按旧顺序拼结果。无 tap 时只省掉 `push` 调用。
4. 单测：假 tap 记录 chunk 数 + 1MB 输出（旧实现会堵管道），断言进程未结束时已收到 chunk、最终字符串完整且超时不触发。

验证：`cargo test -p bolloon-agent --lib shell_tool`

## Step 2 — CLI 适配器与启动时更新提示

文件：`rust/crates/bolloon-cli/src/main.rs`

1. `CliUi`（或其共享状态）增 `shell_live: Option<ShellLive>`：`call_id`、命令标签、`started`、`tail: VecDeque<String>`、`done`。tail 上限 200 行 / 64KB。
2. 定义 `struct CliOutputTap { ui: Arc<Mutex<CliUi>> }` 实现 `ToolOutputTap`：`push` 只做短临界区追加；错误忽略。装配 `BuiltinExecutor` 时 `.with_output_tap(...)` 注入。
3. `CliObserver::on_tool_begin`：shell 类工具初始化 `ShellLive`；`on_tool_result`：标记 done，保留 tail 供点击回看。
4. 新增 `fn github_latest_version_short()`（3s 超时）与纯函数 `startup_update_status(local, Result<String,String>) -> String`；`build_dashboard` 处用它替换硬编码 `update_status`。
5. 单测：三分支（有新版本 / 已最新 / Err）断言文案；tap ring buffer 上限测试。

验证：`cargo test -p bolloon-cli --bin bolloon update_tests`（及新增测试名）

## Step 3 — TUI 仪表与浮层

文件：`rust/crates/bolloon-tui/src/app.rs`（必要时 `tui/src/lib.rs` 导出）

1. `StatusBar` 增 `shell_gauge: Option<String>` 与渲染时记录的命中矩形 `(x, y, w)`。
2. `render_block()`：有 live shell 时渲染 `▶ 跑命令 3.2s · 点击看输出`；done 时渲染 `✓ 命令完成 · 点击看输出`。浮层展开时在状态行上方渲染最近 ≤8 行 tail，标注 `[out]`/`[err]`。
3. `Chrome` 增 `shell_panel_open: bool`；`fold_click()` 优先命中仪表矩形切开关，未命中走原折叠逻辑；ESC 关闭。
4. chat 循环进入时开启 SGR 鼠标上报、退出时关闭（复用 `select.rs:683` 范式），`InputOutcome::Mouse` 分发保持现有结构。
5. 单测：仪表/浮层文本、命中坐标、开/关切换、终端高度不足时截断。

验证：`cargo test -p bolloon-tui --lib`

## Step 4 — 集成验收

1. `cargo fmt -p bolloon-agent -p bolloon-cli -p bolloon-tui`（只这三个 crate，避免无关重排）。
2. `cargo check -p bolloon-agent -p bolloon-cli -p bolloon-tui`。
3. 聚焦单测全绿；`scripts/verify-update-restart.py` 复跑一次确认更新链路无回归。
4. TUI 冒烟：让 agent 跑一条输出较大的 shell 命令（如循环打印带 sleep），运行中点击仪表看到 tail 增长，命令结束后回看完整输出；`/update` 仍能手动更新；启动面板出现更新 tip（可用 `BOLLOON_UPDATE_API_BASE` 指向假 release 验证）。
5. 回写 `docs/wiki/log.md`，提交时按 `feat(tui): ...` 风格。

## 明确不做

- 不改 PTY daemon、不改 Harness/Kernel、不加配置开关、不碰 Web/App、不做自动更新安装。
