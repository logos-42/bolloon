# 桌面端第二栏与输入框拖拽设计

日期：2026-12-01

## 背景

桌面 App 当前已有第一栏图标 rail 和第二栏上下文侧栏，但第二栏宽度固定，只能整体折叠；底部输入框高度固定。用户希望：

1. 第二栏支持手动拖拽拉伸宽度。
2. 第二栏内有收起按钮，点击后按钮随第二栏一起完全隐藏。
3. 顶部 logo 图标仍是第二栏隐藏/显示的唯一恢复入口。
4. 底部输入框可通过拖拽上边缘调整高度，松开后保持。

第一栏 rail 保持现状，不单独增加收起图标。

## 架构

- 唯一改动文件：`rust/crates/bolloon-web/assets/index.html`。
- 不引入新依赖，不修改 `mobile.html`。
- 使用已有 `body.desktop3col` 三栏 grid 和现有 room 面板拖拽模式。
- 新增 CSS 变量：
  - `--side2w`：第二栏宽度，默认 `284px`。
  - `--composerh`：底部输入框高度，默认 `46px`。
- 桌面 grid 列定义从固定 `56px 284px minmax(0,1fr)` 改为 `56px var(--side2w) minmax(0,1fr)`；第二栏隐藏时该列变为 `0`。
- 新增两个手柄：
  - `.side2-grip`：位于第二栏右缘，用于横向拖拽。
  - `.composer-grip`：位于输入框上缘，用于纵向拖拽。

## 交互

### 第二栏宽度

- Pointer Events：`pointerdown` / `pointermove` / `pointerup`。
- 拖拽范围：220–520px，且不超过 `window.innerWidth - 500`。
- 拖拽时只更新 `--side2w`，不改变第一栏和 room 面板。
- 宽度写入 `localStorage: bolloon.desktop.side2Width`。

### 第二栏收起 / 恢复

- 第二栏头部显示已有 `#collapseBtn`（桌面模式下当前隐藏）。
- 点击后设置 `bolloon.desktop.side2Hidden=1`，第二栏列宽变 `0`，`aside` 与内部收起按钮一同隐藏。
- 顶部 logo 图标（现有桌面折叠入口）切换隐藏状态：
  - 隐藏时恢复第二栏，并读取上次宽度。
  - 显示时隐藏第二栏。
- 不再使用网页端的整栏 `collapseSidebar()` 逻辑干扰桌面模式。

### 输入框高度

- `pointerdown` 在 `.composer-grip` 上开始拖拽。
- 拖拽范围：46–320px，且不超过 `window.innerHeight - 220`。
- 拖拽时更新 `--composerh`，只影响 composer 容器高度；内部 textarea 继续自适应/保持现有行为。
- 高度写入 `localStorage: bolloon.desktop.composerHeight`。

## 持久化与容错

- localStorage keys：
  - `bolloon.desktop.side2Width`
  - `bolloon.desktop.side2Hidden`
  - `bolloon.desktop.composerHeight`
- 启动时读取；非数字、越界或缺失值回退默认。
- 窗口太窄时按 clamp 规则取上限，但不强制改变用户保存的隐藏状态。
- 所有事件监听只在 `body.desktop3col` 初始化时绑定一次。

## 验证

1. Playwright 1440×900：
   - 拖拽 `.side2-grip`，第二栏实际宽度变化并保持在 220–520px。
   - 点击第二栏内收起按钮，`aside` 不可见且按钮不可见。
   - 点击顶部 logo，第二栏恢复且宽度为收起前数值。
   - 拖拽 `.composer-grip`，composer 高度变化并保持在 46–320px。
   - 刷新页面后宽度、高度、隐藏状态正确恢复。
   - 0 pageerror。
2. Rust：
   - `cargo check --workspace --all-targets --all-features` 0 error / 0 warning。
   - Tauri 桌面构建通过。
3. 手机端：
   - `mobile.html` 不变；不引入手机端回归。

## 非目标

- 不给第一栏 rail 增加新的独立收起图标。
- 不引入第三方 split-pane 或布局库。
- 不做窗口级浮动输入框。
- 不改变 room 面板现有的拖拽逻辑。
