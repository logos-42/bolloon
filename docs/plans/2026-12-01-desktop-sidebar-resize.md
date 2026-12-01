# Desktop Second Sidebar and Composer Resize Implementation Plan

> **For Claude:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task.

**Goal:** 让桌面 App 的第二栏可拖拽调宽、可完全收起并由顶部 logo 恢复，同时让底部输入框可通过上边缘拖拽调高。

**Architecture:** 只改 `rust/crates/bolloon-web/assets/index.html`（Rust `include_str!` 内嵌真源）。复用现有 `body.desktop3col` grid、room 面板拖拽模式和已有 `#collapseBtn` / `railLogo` 折叠入口；用 CSS 变量 `--side2w` / `--composerh` 驱动布局，Pointer Events 更新变量，localStorage 持久化。

**Tech Stack:** HTML / CSS / 原生 JS / Pointer Events / localStorage / Playwright 验证 / Rust `include_str!`。

---

## 约定

- 所有路径相对仓库根 `/Users/apple/Downloads/bolloon`。
- 主文件简称 `IDX` = `rust/crates/bolloon-web/assets/index.html`。
- 禁止修改 `rust/app-tauri/ui/index.html`（占位页，有测试约束）。
- 禁止修改 `mobile.html`。
- 每次提交都推到 `Rust`，再快进合并到 `master`。

---

### Task 1: 增加 CSS 变量和第二栏手柄样式

**Files:**
- Modify: `IDX` 顶部 `:root` / `#app` 规则附近（约第 50–58 行）
- Modify: `IDX` 桌面三栏 CSS（约第 603–617 行）
- Modify: `IDX` composer CSS（约第 384 行）

**Step 1: 写 CSS 变量**

在 `#app` 规则前新增：

```css
:root{--side2w:284px;--composerh:46px}
```

**Step 2: 桌面 grid 使用变量**

把以下四条规则中的固定 `284px` 改为 `var(--side2w)`：

```css
body.desktop3col #app{grid-template-columns:56px var(--side2w) minmax(0,1fr);grid-template-rows:34px minmax(0,1fr)}
body.desktop3col #app.collapsed{grid-template-columns:56px 0 minmax(0,1fr)}
body.desktop3col #app.room-open{grid-template-columns:56px var(--side2w) minmax(0,1fr) var(--roomw,360px)}
body.desktop3col #app.collapsed.room-open{grid-template-columns:56px 0 minmax(0,1fr) var(--roomw,360px)}
```

**Step 3: 第二栏手柄**

在 `body.desktop3col aside{grid-column:2;grid-row:2}` 之后新增：

```css
body.desktop3col aside{position:relative;min-width:0;overflow:hidden}
.side2-grip{position:absolute;right:-3px;top:0;bottom:0;width:6px;cursor:col-resize;z-index:8}
.side2-grip:hover{background:linear-gradient(90deg,transparent,rgba(142,197,255,.35))}
```

**Step 4: 显示第二栏头部收起按钮**

把：

```css
body.desktop3col .brand{display:none}
```

替换为：

```css
body.desktop3col aside > .brand{display:flex;height:54px;align-items:center;gap:8px;padding:0 12px;border-bottom:1px solid var(--line)}
body.desktop3col aside > .brand > span:not(.brand-icon){display:none}
body.desktop3col #collapseBtn{display:grid;place-items:center;width:30px;height:30px;margin-left:auto}
```

保留现有 `body.desktop3col #app.collapsed #collapseBtn{display:none}` 与 `.brand > span:not(.brand-icon){display:none}` 相关规则。

**Step 5: composer 高度与手柄**

把：

```css
.composer{border-top:1px solid var(--line);padding:12px 16px 6px;display:flex;gap:8px;align-items:flex-end}
.composer textarea{flex:1;resize:none;height:46px;max-height:140px;background:var(--panel2);color:var(--text);border:1px solid var(--line);border-radius:12px;padding:12px}
```

替换为：

```css
.composer{position:relative;box-sizing:border-box;border-top:1px solid var(--line);padding:12px 16px 6px;display:flex;gap:8px;align-items:flex-end}
body.desktop3col .composer{height:var(--composerh)}
body.desktop3col .composer textarea{height:100%;max-height:none}
.composer textarea{flex:1;resize:none;background:var(--panel2);color:var(--text);border:1px solid var(--line);border-radius:12px;padding:12px}
.composer-grip{position:absolute;left:0;right:0;top:-3px;height:6px;cursor:row-resize;z-index:9}
.composer-grip:hover{background:linear-gradient(180deg,rgba(142,197,255,.35),transparent)}
```

**Step 6: 验证 CSS 无语法错误**

Run:

```bash
python3 - <<'PY'
from pathlib import Path
s=Path('rust/crates/bolloon-web/assets/index.html').read_text()
for token in ['--side2w','side2-grip','--composerh','composer-grip']:
    assert token in s, token
print('css tokens ok')
PY
```

Expected: `css tokens ok`

**Step 7: Commit**

```bash
git add rust/crates/bolloon-web/assets/index.html
git commit -m "feat(desktop): 第二栏与 composer 增加可拖拽布局样式"
```

---

### Task 2: DOM 增加两个拖拽手柄

**Files:**
- Modify: `IDX` 第二栏 `<aside>`（约第 917 行）
- Modify: `IDX` composer（约第 1133 行）

**Step 1: 第二栏手柄**

在第二栏 `<aside>` 开始标签后、`<div class="brand">` 前插入：

```html
<div class="side2-grip" id="side2Grip" title="拖拽调整侧栏宽度" aria-label="拖拽调整侧栏宽度"></div>
```

结果开头应为：

```html
<aside>
  <div class="side2-grip" id="side2Grip" title="拖拽调整侧栏宽度" aria-label="拖拽调整侧栏宽度"></div>
  <div class="brand">
```

**Step 2: composer 手柄**

在 `<div class="composer">` 开始标签后、`<button id="toolsBtn">` 前插入：

```html
<div class="composer-grip" id="composerGrip" title="拖拽调整输入框高度" aria-label="拖拽调整输入框高度"></div>
```

**Step 3: 验证 DOM**

Run:

```bash
grep -c 'id="side2Grip"' rust/crates/bolloon-web/assets/index.html
grep -c 'id="composerGrip"' rust/crates/bolloon-web/assets/index.html
```

Expected: 两行都是 `1`。

**Step 4: Commit**

```bash
git add rust/crates/bolloon-web/assets/index.html
git commit -m "feat(desktop): 增加侧栏与输入框拖拽手柄"
```

---

### Task 3: 持久化工具与启动恢复

**Files:**
- Modify: `IDX` 桌面初始化 `initDesktopThreeCol()`（约第 4035–4076 行）

**Step 1: 增加 localStorage 工具函数**

在 `initDesktopThreeCol()` 函数体外、桌面初始化代码块之前插入：

```js
function deskStoredNum(key, def, min, max){
  try{
    const n=parseInt(localStorage.getItem(key)||'',10);
    if(!Number.isFinite(n))return def;
    return Math.min(Math.max(n,min),max);
  }catch(_){return def;}
}
function deskStore(key,value){
  try{localStorage.setItem(key,String(value));}catch(_){}
}
```

**Step 2: 在桌面初始化中恢复变量**

在 `initDesktopThreeCol()` 开头（`document.body.classList.add('desktop3col')` 之后）插入：

```js
  const sideW=deskStoredNum('bolloon.desktop.side2Width',284,220,520);
  const composerH=deskStoredNum('bolloon.desktop.composerHeight',46,46,320);
  document.documentElement.style.setProperty('--side2w',sideW+'px');
  document.documentElement.style.setProperty('--composerh',composerH+'px');
  if(localStorage.getItem('bolloon.desktop.side2Hidden')==='1')collapseSidebar();
```

注意：`collapseSidebar()` 在 Task 4 会改为持久化版本。

**Step 3: 验证 JS 语法**

Run:

```bash
python3 - <<'PY'
import re,subprocess,sys
s=open('rust/crates/bolloon-web/assets/index.html').read()
js=re.findall(r'<script(?![^>]*\bsrc=)[^>]*>(.*?)</script>',s,re.S)[0]
open('/tmp/desk.js','w').write(js)
r=subprocess.run(['node','--check','/tmp/desk.js'],capture_output=True,text=True)
print('JS_OK' if r.returncode==0 else r.stderr[:400]);sys.exit(r.returncode)
PY
```

Expected: `JS_OK`

**Step 4: Commit**

```bash
git add rust/crates/bolloon-web/assets/index.html
git commit -m "feat(desktop): 持久化侧栏宽度与输入框高度"
```

---

### Task 4: 第二栏收起按钮与顶部 logo 恢复

**Files:**
- Modify: `IDX` `collapseSidebar()` / `expandSidebar()` / `syncCollapseHint()`（约第 3035–3055 行）
- Modify: `IDX` `toggleAside()`（约第 4065 行）

**Step 1: 改造 collapse/expand**

把现有两个函数替换为：

```js
function collapseSidebar(){
  $('app').classList.add('collapsed');
  document.body.classList.add('side-collapsed');
  deskStore('bolloon.desktop.side2Hidden','1');
  syncCollapseHint();
}
function expandSidebar(){
  if(!$('app').classList.contains('collapsed'))return;
  $('app').classList.remove('collapsed');
  document.body.classList.remove('side-collapsed');
  deskStore('bolloon.desktop.side2Hidden','0');
  syncCollapseHint();
}
```

`syncCollapseHint()` 保持原逻辑（改 title）。

**Step 2: 桌面 logo 使用同一对函数**

把：

```js
  const toggleAside = () => {
    const app=$('app');
    if(app.classList.contains('collapsed'))app.classList.remove('collapsed');
    else app.classList.add('collapsed');
    syncCollapseHint();
  };
```

替换为：

```js
  const toggleAside = () => {
    if($('app').classList.contains('collapsed'))expandSidebar();
    else collapseSidebar();
  };
```

**Step 3: 验证绑定仍存在**

Run:

```bash
grep -n "collapseBtn'\)\.onclick=collapseSidebar\|brandLogo'\)\.onclick=expandSidebar\|railLogo'\)\.onclick = toggleAside" rust/crates/bolloon-web/assets/index.html
```

Expected: 三个绑定都出现。

**Step 4: Commit**

```bash
git add rust/crates/bolloon-web/assets/index.html
git commit -m "feat(desktop): 第二栏收起状态持久化并由 logo 恢复"
```

---

### Task 5: 第二栏宽度拖拽

**Files:**
- Modify: `IDX` 紧接 room 面板拖拽 IIFE 之后（约第 1724 行）

**Step 1: 增加 side2 拖拽 IIFE**

插入：

```js
// 第二栏拖拽调宽（记忆到 localStorage）
(function(){
  const grip=$('side2Grip');if(!grip)return;
  let sx=0,sw=0,on=false;
  grip.addEventListener('pointerdown',e=>{
    on=true;sx=e.clientX;
    sw=parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--side2w'))||284;
    try{grip.setPointerCapture(e.pointerId);}catch(_){}
    e.preventDefault();
  });
  grip.addEventListener('pointermove',e=>{
    if(!on)return;
    const upper=Math.max(220,Math.min(520,window.innerWidth-500));
    const w=Math.min(Math.max(sw+(e.clientX-sx),220),upper);
    document.documentElement.style.setProperty('--side2w',w+'px');
  });
  const end=()=>{
    if(!on)return;on=false;
    const w=parseInt(getComputedStyle(document.documentElement).getPropertyValue('--side2w'))||284;
    deskStore('bolloon.desktop.side2Width',w);
  };
  grip.addEventListener('pointerup',end);
  grip.addEventListener('pointercancel',end);
})();
```

**Step 2: 验证**

Run Task 3 Step 3 的 `node --check` 命令。

Expected: `JS_OK`

**Step 3: Commit**

```bash
git add rust/crates/bolloon-web/assets/index.html
git commit -m "feat(desktop): 第二栏支持拖拽调宽"
```

---

### Task 6: 输入框高度拖拽

**Files:**
- Modify: `IDX` Task 5 新增 IIFE 之后

**Step 1: 增加 composer 拖拽 IIFE**

插入：

```js
// 底部输入框拖拽上边缘调高（记忆到 localStorage）
(function(){
  const grip=$('composerGrip');if(!grip)return;
  let sy=0,sh=0,on=false;
  grip.addEventListener('pointerdown',e=>{
    on=true;sy=e.clientY;
    sh=parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--composerh'))||46;
    try{grip.setPointerCapture(e.pointerId);}catch(_){}
    e.preventDefault();
  });
  grip.addEventListener('pointermove',e=>{
    if(!on)return;
    const upper=Math.max(46,Math.min(320,window.innerHeight-220));
    const h=Math.min(Math.max(sh+(sy-e.clientY),46),upper);
    document.documentElement.style.setProperty('--composerh',h+'px');
  });
  const end=()=>{
    if(!on)return;on=false;
    const h=parseInt(getComputedStyle(document.documentElement).getPropertyValue('--composerh'))||46;
    deskStore('bolloon.desktop.composerHeight',h);
  };
  grip.addEventListener('pointerup',end);
  grip.addEventListener('pointercancel',end);
})();
```

**Step 2: 验证**

Run Task 3 Step 3 的 `node --check` 命令。

Expected: `JS_OK`

**Step 3: Commit**

```bash
git add rust/crates/bolloon-web/assets/index.html
git commit -m "feat(desktop): 底部输入框支持拖拽调高"
```

---

### Task 7: Playwright 验收

**Files:**
- Test: 临时脚本 `/tmp/verify-desktop-resize.mjs`（不提交）
- Modify: 无

**Step 1: 启动 Rust CLI Web 服务**

Run:

```bash
cd /Users/apple/Downloads/bolloon
nohup ./bin/bolloon-native-darwin-x64 web --port 20544 >/tmp/desktop-resize-server.log 2>&1 &
echo $! >/tmp/desktop-resize.pid
sleep 8
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:20544/?app=desktop
```

Expected: `200`

**Step 2: 写验收脚本**

创建 `/tmp/verify-desktop-resize.mjs`：

```js
import { chromium } from 'playwright';
const b=await chromium.launch({channel:'chrome',headless:true});
const p=await b.newPage({viewport:{width:1440,height:900}});
const errs=[];p.on('pageerror',e=>errs.push(e.message));
await p.goto('http://127.0.0.1:20544/?app=desktop',{waitUntil:'networkidle'});
await p.waitForTimeout(600);
const aside=p.locator('body.desktop3col aside').first();
const before=await aside.evaluate(el=>el.getBoundingClientRect().width);
await p.mouse.move(300,400);await p.mouse.down();await p.mouse.move(420,400,{steps:8});await p.mouse.up();
const after=await aside.evaluate(el=>el.getBoundingClientRect().width);
await p.locator('#collapseBtn').click();await p.waitForTimeout(250);
const hidden=await p.evaluate(()=>({aside:getComputedStyle(document.querySelector('body.desktop3col aside')).display,btn:getComputedStyle(document.querySelector('#collapseBtn')).display,collapsed:document.querySelector('#app').classList.contains('collapsed')}));
await p.locator('#railLogo').click();await p.waitForTimeout(250);
const restored=await aside.evaluate(el=>el.getBoundingClientRect().width);
const chBefore=await p.locator('.composer').evaluate(el=>el.getBoundingClientRect().height);
await p.mouse.move(700,820);await p.mouse.down();await p.mouse.move(700,720,{steps:8});await p.mouse.up();
const chAfter=await p.locator('.composer').evaluate(el=>el.getBoundingClientRect().height);
await p.reload({waitUntil:'networkidle'});await p.waitForTimeout(500);
const persisted=await p.evaluate(()=>({w:getComputedStyle(document.documentElement).getPropertyValue('--side2w').trim(),h:getComputedStyle(document.documentElement).getPropertyValue('--composerh').trim()}));
console.log(JSON.stringify({before,after,hidden,restored,chBefore,chAfter,persisted,errs}));
await b.close();
```

**Step 3: 运行验收**

Run:

```bash
cd /Users/apple/Downloads/bolloon
node /tmp/verify-desktop-resize.mjs
```

Expected:
- `after > before`
- `hidden.aside === 'none'`，`hidden.btn === 'none'`，`hidden.collapsed === true`
- `restored` 约等于 `after`
- `chAfter > chBefore`
- `persisted.w` 与 `after` 对应，`persisted.h` 与 `chAfter` 对应
- `errs` 为空

**Step 4: 关闭服务**

```bash
kill $(cat /tmp/desktop-resize.pid)
```

---

### Task 8: 全量构建校验与提交

**Files:**
- Modify: `docs/wiki/log.md`

**Step 1: JS 语法**

Run Task 3 Step 3 的 `node --check` 命令。

Expected: `JS_OK`

**Step 2: Rust 编译**

Run:

```bash
cd /Users/apple/Downloads/bolloon
cargo check --manifest-path rust/Cargo.toml --workspace --all-targets --all-features --message-format short
cargo check --manifest-path rust/app-tauri/src-tauri/Cargo.toml --all-targets --message-format short
```

Expected: 0 error / 0 warning。

**Step 3: 写日志并提交**

Append to `docs/wiki/log.md`:

```markdown
| 2026-12-01 | feat(desktop) | 第二栏拖拽调宽/完全收起 + logo 恢复 + composer 上边缘拖拽调高，localStorage 持久化，Playwright 验收通过。 | index.html |
```

Run:

```bash
git add rust/crates/bolloon-web/assets/index.html docs/wiki/log.md
git commit -m "feat(desktop): 第二栏拖拽收起与输入框拖拽调高"
git push origin Rust
git checkout master && git merge --ff-only Rust && git push origin master && git checkout Rust
```

Expected: `Rust` 与 `master` 同 commit。

---

## 执行交接

实现完成后，按 conversation 中选择的执行方式继续；本计划由 `superpowers:executing-plans` 逐任务执行。
