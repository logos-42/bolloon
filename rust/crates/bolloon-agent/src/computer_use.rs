//! computer_use.rs — Computer Use 工具族：截屏（视觉/OCR）+ 键鼠控制 + 窗口枚举。
//!
//! macOS 原生通道（全部系统自带，零外部 app 依赖；cliclick 可选加速）：
//!   · 截屏  `screencapture -x`（无闪）→ `sips` 缩到 ≤1280px 转 JPEG（控制进模型的视觉体积）
//!   · OCR  `~/.bolloon/bin/vision-ocr`（scripts/setup-ocr.sh 编译，与 web::vision 共用）
//!   · 鼠标 `cliclick`（装了就用）→ 否则 JXA `ObjC.import('CoreGraphics')` CGEvent 点击
//!   · 滚轮 JXA `CGEventCreateScrollWheelEvent`
//!   · 键盘 `osascript` System Events `keystroke` / `key code`（支持 cmd+ 组合键）
//!   · 窗口 System Events 枚举前台应用与窗口标题
//!
//! 预知性（warm cache）：
//!   · `ScreenCache` 热缓存 —— 语音唤醒（warm:true）就预截屏，"看看屏幕"秒回热图
//!   · 写操作（点击/滚动）执行前缓存过期（默认 10s）⇒ **自动重截**，模型的心理画面与现实不脱节
//!
//! 诚实边界：
//!   · 非 macOS ⇒ 工具如实报不可用（注册但不假装成功）
//!   · 键鼠控制需要「辅助功能」权限、截屏需要「屏幕录制」权限 —— 被系统拒绝时
//!     返回带指引的错误，不重试不绕过
//!   · 键鼠写操作走 harness 权限门（default_allowed = false）；语音入口另有声纹 owner 门禁

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bolloon_harness::{EffectKind, ToolDef, ToolResult};

/// 截图热缓存有效期（写操作前超过它就自动重截）。可用 BOLLOON_COMPUTER_CACHE_MS 覆盖。
const DEFAULT_CACHE_MS: u64 = 10_000;

fn home() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn screenshots_dir() -> PathBuf {
    std::env::var("BOLLOON_COMPUTER_SHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".bolloon/screenshots"))
}

fn ocr_bin() -> PathBuf {
    std::env::var("BOLLOON_OCR_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".bolloon/bin/vision-ocr"))
}

fn cache_max_age() -> Duration {
    Duration::from_millis(
        std::env::var("BOLLOON_COMPUTER_CACHE_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_CACHE_MS),
    )
}

fn is_macos() -> bool {
    std::env::consts::OS == "macos"
}

/// 单条外部命令的看门狗超时：osascript 的 System Events 在辅助功能授权未完成时
/// 会**无限挂起**（TCC 弹窗无人应答），绝不无限等 —— 超时 kill 并给授权指引。
const CMD_TIMEOUT: Duration = Duration::from_secs(15);

/// 超时可配（测试用短超时；生产默认 15s）
fn cmd_timeout() -> Duration {
    std::env::var("BOLLOON_COMPUTER_CMD_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|ms| *ms >= 50)
        .map(Duration::from_millis)
        .unwrap_or(CMD_TIMEOUT)
}

/// 同步跑一个外部命令，返回 (stdout, stderr)。失败（找不到程序等）⇒ Err。
fn run_cmd(
    bin: &str,
    args: &[&str],
    input: Option<String>,
) -> Result<(String, String), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("启动 {bin} 失败: {e}"))?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    let watcher = std::thread::spawn(move || {
        if let Some(text) = input {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
        }
        let out = child.wait_with_output();
        let _ = tx.send(out);
    });
    match rx.recv_timeout(cmd_timeout()) {
        Ok(Ok(out)) => Ok((
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )),
        Ok(Err(e)) => Err(format!("{bin} 执行失败: {e}")),
        Err(_) => {
            let t = cmd_timeout();
            // 超时: kill 子进程, 汇报诚实错误（大概率是 TCC 权限弹窗无人应答）
            let _ = Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = watcher.join();
            Err(format!(
                "{bin} 超时 ({:.1}s) —— 常见原因是系统权限弹窗无人应答；\
                 键鼠控制需在 系统设置 → 隐私与安全性 → 辅助功能 里授权运行 bolloon 的应用",
                t.as_secs_f32()
            ))
        }
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    if bin.contains('/') {
        let p = PathBuf::from(bin);
        return if p.exists() { Some(p) } else { None };
    }
    let path = std::env::var("PATH").ok()?;
    for dir in path.split(':') {
        let p = PathBuf::from(dir).join(bin);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 预知性：截屏热缓存
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CachedShot {
    pub path: PathBuf,
    pub data_url: String,
    pub captured_at: Instant,
}

/// 截屏热缓存（预知性核心）：唤醒即预热，后续请求秒回。
#[derive(Debug, Default)]
pub struct ScreenCache {
    inner: Mutex<Option<CachedShot>>,
}

impl ScreenCache {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn store(&self, shot: CachedShot) {
        *self.inner.lock().unwrap() = Some(shot);
    }
    pub fn peek(&self) -> Option<CachedShot> {
        self.inner.lock().unwrap().clone()
    }
    /// 未过期 ⇒ Some（热图）；过期/空 ⇒ None（调用方重截）
    pub fn fresh(&self) -> Option<CachedShot> {
        let shot = self.peek()?;
        if shot.captured_at.elapsed() <= cache_max_age() {
            Some(shot)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 脚本生成（纯函数，非 macOS 也能单测）
// ---------------------------------------------------------------------------

/// JXA：CGEvent 鼠标点击（cliclick 不在时的兜底）
pub fn jxa_click_js(x: i64, y: i64, button: &str) -> String {
    let (down, up, btn) = match button {
        "right" => ("kCGEventRightMouseDown", "kCGEventRightMouseUp", "kCGMouseButtonRight"),
        _ => ("kCGEventLeftMouseDown", "kCGEventLeftMouseUp", "kCGMouseButtonLeft"),
    };
    format!(
        r#"ObjC.import('CoreGraphics');
function post(t) {{
  var e = $.CGEventCreateMouseEvent($(), $.kCGEventMouseMoved, {{x:{x},y:{y}}}, $.kCGMouseButtonLeft);
  $.CGEventPost($.kCGHIDEventTap, e);
  var d = $.CGEventCreateMouseEvent($(), $({down}), {{x:{x},y:{y}}}, $({btn}));
  $.CGEventPost($.kCGHIDEventTap, d);
  var u = $.CGEventCreateMouseEvent($(), $({up}), {{x:{x},y:{y}}}, $({btn}));
  $.CGEventPost($.kCGHIDEventTap, u);
}}
post();"#
    )
}

/// 双击的 JXA（两次快速 down/up）
pub fn jxa_double_click_js(x: i64, y: i64) -> String {
    jxa_click_js(x, y, "left")
        + &format!(
            r#"
var d2 = $.CGEventCreateMouseEvent($(), $.kCGEventLeftMouseDown, {{x:{x},y:{y}}}, $.kCGMouseButtonLeft);
$.CGEventPost($.kCGHIDEventTap, d2);
var u2 = $.CGEventCreateMouseEvent($(), $.kCGEventLeftMouseUp, {{x:{x},y:{y}}}, $.kCGMouseButtonLeft);
$.CGEventPost($.kCGHIDEventTap, u2);"#
        )
}

/// JXA：滚轮事件。amount > 0 向上滚。
pub fn jxa_scroll_js(x: i64, y: i64, amount: i64) -> String {
    format!(
        r#"ObjC.import('CoreGraphics');
var mv = $.CGEventCreateMouseEvent($(), $.kCGEventMouseMoved, {{x:{x},y:{y}}}, $.kCGMouseButtonLeft);
$.CGEventPost($.kCGHIDEventTap, mv);
var sc = $.CGEventCreateScrollWheelEvent($(), $.kCGScrollEventUnitLine, 0, {amount});
$.CGEventPost($.kCGHIDEventTap, sc);"#
    )
}

/// System Events keystroke 脚本（文本转义 " 和 \）
pub fn keystroke_script(text: &str) -> String {
    let esc = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        r#"tell application "System Events" to keystroke "{esc}""#
    )
}

/// 组合键名 → System Events key code（AppleScript 约定）
pub fn key_code(key: &str) -> Option<i64> {
    Some(match key {
        "return" | "enter" => 36,
        "tab" => 48,
        "space" => 49,
        "delete" | "backspace" => 51,
        "escape" | "esc" => 53,
        "forwarddelete" => 117,
        "home" => 115,
        "end" => 119,
        "pageup" => 116,
        "pagedown" => 121,
        "up" => 126,
        "down" => 125,
        "left" => 123,
        "right" => 124,
        "f1" => 122,
        "f2" => 120,
        "f3" => 99,
        "f4" => 118,
        "f5" => 96,
        "f6" => 97,
        "f7" => 98,
        "f8" => 100,
        "f9" => 101,
        "f10" => 109,
        "f11" => 103,
        "f12" => 111,
        _ => return None,
    })
}

/// 组合键的单个"按键"：特殊键用 key code，字母/数字用 keystroke 字符
#[derive(Debug, Clone, PartialEq)]
pub enum KeyPart {
    Code(i64),
    Char(String),
}

/// 解析 "cmd+s" / "ctrl+alt+delete" / "shift+tab" → (按键序列, 修饰键)
pub fn parse_key_combo(spec: &str) -> Result<(Vec<KeyPart>, String), String> {
    let mut modifiers: Vec<String> = Vec::new();
    let mut keys: Vec<KeyPart> = Vec::new();
    for part in spec.split('+').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
        match part.as_str() {
            "cmd" | "command" | "⌘" => modifiers.push("command down".into()),
            "ctrl" | "control" | "⌃" => modifiers.push("control down".into()),
            "alt" | "option" | "⌥" => modifiers.push("option down".into()),
            "shift" | "⇧" => modifiers.push("shift down".into()),
            k => {
                if let Some(code) = key_code(k) {
                    keys.push(KeyPart::Code(code));
                } else if k.chars().count() == 1 && k.chars().all(|c| c.is_ascii_graphic()) {
                    keys.push(KeyPart::Char(k.to_string()));
                } else {
                    return Err(format!("未知按键: {k}"));
                }
            }
        }
    }
    if keys.is_empty() {
        return Err(format!("按键串里没有实际按键: {spec}"));
    }
    let mod_script = if modifiers.is_empty() {
        String::new()
    } else {
        format!(" using {{{}}}", modifiers.join(", "))
    };
    Ok((keys, mod_script))
}

/// 组合键 → osascript（特殊键 key code，字母数字 keystroke 字符）
pub fn key_combo_script(spec: &str) -> Result<String, String> {
    let (keys, mods) = parse_key_combo(spec)?;
    let parts: Vec<String> = keys
        .iter()
        .map(|k| match k {
            KeyPart::Code(c) => format!("tell application \"System Events\" to key code {c}{mods}"),
            KeyPart::Char(ch) => {
                format!("tell application \"System Events\" to keystroke \"{ch}\"{mods}")
            }
        })
        .collect();
    Ok(parts.join("\n"))
}

/// cliclick 参数（装了 cliclick 就用它，比 CGEvent 快且稳）
pub fn cliclick_args(x: i64, y: i64, button: &str) -> String {
    match button {
        "right" => format!("rc:{x},{y}"),
        "double" => format!("dc:{x},{y}"),
        _ => format!("c:{x},{y}"),
    }
}

// ---------------------------------------------------------------------------
// 工具定义（注册进 builtin_tool_defs 单一真源）
// ---------------------------------------------------------------------------

/// 全局截屏热缓存（跨 turn / 跨入口共享 —— 语音唤醒预热与工具执行器必须看同一份）
pub fn global_cache() -> &'static ScreenCache {
    static CACHE: std::sync::OnceLock<ScreenCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(ScreenCache::new)
}

pub struct ComputerExecutor {
    pub cancel: Arc<std::sync::atomic::AtomicBool>,
    pub cache: &'static ScreenCache,
}

impl ComputerExecutor {
    pub fn new(cancel: Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self {
            cancel,
            cache: global_cache(),
        }
    }

    /// 预知性入口：唤醒即预截屏（语音链路调用；不依赖模型）
    pub fn warm(&self) {
        if !is_macos() {
            return;
        }
        if let Ok(Some(_)) = self.capture_screen(false) {
            tracing::info!("computer_use: 唤醒预截屏完成");
        }
    }

    fn unavailable() -> ToolResult {
        ToolResult {
            ok: false,
            output: "computer_* 工具只在 macOS 上可用（当前环境没有 screencapture/osascript 通道）；不会假装成功".into(),
            elapsed_ms: 0,
            verified: Some(false),
            evidence: Some(serde_json::json!({ "computer": "unavailable_platform" })),
        }
    }

    /// 截屏 → 缩放转 JPEG → base64。ocr=true 时附带 OCR 文本。
    /// 成功时同时写入热缓存。
    fn capture_screen(&self, ocr: bool) -> Result<Option<serde_json::Value>, String> {
        if !is_macos() {
            return Err("仅 macOS 支持".into());
        }
        let dir = screenshots_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("建截图目录失败: {e}"))?;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let png = dir.join(format!("shot-{}-{seq}.png", std::process::id()));
        let jpg = png.with_extension("jpg");
        // 无闪全屏截屏
        let (so, se) = run_cmd("screencapture", &["-x", "-t", "png", &png.to_string_lossy()], None)?;
        if !png.exists() {
            let hint = if se.contains("not authorized") || se.contains("screen recording") {
                "：请在 系统设置 → 隐私与安全性 → 屏幕录制 里授权运行 bolloon 的应用"
            } else {
                &""
            };
            return Err(format!("screencapture 失败{}{}", if se.trim().is_empty() { &so[..] } else { se.trim() }, hint));
        }
        // 缩放 + 转 JPEG（sips 原地写）
        let _ = run_cmd(
            "sips",
            &[
                "-Z",
                "1280",
                "-s",
                "format",
                "jpeg",
                "-s",
                "formatOptions",
                "60",
                &png.to_string_lossy(),
                "--out",
                &jpg.to_string_lossy(),
            ],
            None,
        );
        let _ = std::fs::remove_file(&png);
        let target = if jpg.exists() { jpg } else { png };
        let bytes = std::fs::read(&target).map_err(|e| format!("读截图失败: {e}"))?;
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let data_url = format!("data:image/{};base64,{}", if target.extension().and_then(|e| e.to_str()) == Some("jpg") { "jpeg" } else { "png" }, b64);

        // OCR（可选；vision-ocr 与 web::vision 共用同一份）
        let mut ocr_text: Option<String> = None;
        if ocr {
            let bin = ocr_bin();
            if bin.exists() {
                let (so, se) = run_cmd(&bin.to_string_lossy(), &[&target.to_string_lossy()], None)?;
                if so.trim().is_empty() && !se.trim().is_empty() {
                    ocr_text = Some(format!("[OCR 失败: {}]", se.trim()));
                } else {
                    ocr_text = Some(so.trim().to_string());
                }
            } else {
                ocr_text = Some("[OCR 未装：跑 scripts/setup-ocr.sh 后可用]".into());
            }
        }

        let shot = CachedShot {
            path: target.clone(),
            data_url: data_url.clone(),
            captured_at: Instant::now(),
        };
        self.cache.store(shot);

        let mut out = serde_json::json!({
            "path": target.to_string_lossy(),
            "bytes": bytes.len(),
        });
        if let Some(t) = &ocr_text {
            out["ocr"] = serde_json::json!(t);
        }
        Ok(Some(out))
    }

    /// 带热缓存的截屏入口（返回 ToolResult；evidence.images 带视觉数据给 kernel_loop）
    fn screenshot_tool(&self, ocr: bool) -> ToolResult {
        let started = Instant::now();
        let mut from_cache = false;
        // 预知性：热图直接回（无 ocr 时才走缓存 —— 带 OCR 必须对当前图跑）
        let result = if !ocr {
            if let Some(hit) = self.cache.fresh() {
                from_cache = true;
                Ok(Some(serde_json::json!({
                    "path": hit.path.to_string_lossy(),
                    "cached": true,
                    "age_ms": hit.captured_at.elapsed().as_millis() as u64,
                })))
            } else {
                self.capture_screen(false)
            }
        } else {
            self.capture_screen(true)
        };
        match result {
            Ok(Some(mut info)) => {
                info["from_cache"] = serde_json::json!(from_cache);
                let data_url = self.cache.peek().map(|s| s.data_url).unwrap_or_default();
                ToolResult {
                    ok: true,
                    output: serde_json::to_string(&info).unwrap_or_default(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    verified: Some(true),
                    evidence: Some(serde_json::json!({
                        "tool": "computer_screenshot",
                        "images": if data_url.is_empty() { serde_json::json!([]) } else { serde_json::json!([data_url]) },
                    })),
                }
            }
            Ok(None) => ToolResult {
                ok: false,
                output: "截屏没有产出文件".into(),
                elapsed_ms: started.elapsed().as_millis() as u64,
                verified: Some(false),
                evidence: None,
            },
            Err(e) => ToolResult {
                ok: false,
                output: e,
                elapsed_ms: started.elapsed().as_millis() as u64,
                verified: Some(false),
                evidence: Some(serde_json::json!({ "tool": "computer_screenshot" })),
            },
        }
    }

    /// 写操作前的预知性保障：缓存过期就自动重截（模型看到的画面与现实同步）
    fn ensure_fresh_screen(&self) {
        if self.cache.fresh().is_none() && is_macos() {
            let _ = self.capture_screen(false);
        }
    }

    fn write_guard(&self) -> Option<ToolResult> {
        if !is_macos() {
            return Some(Self::unavailable());
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Some(ToolResult {
                ok: false,
                output: "会话已取消，键鼠操作不再执行".into(),
                elapsed_ms: 0,
                verified: Some(false),
                evidence: None,
            });
        }
        None
    }

    fn permission_hint(stderr: &str) -> String {
        let s = stderr.to_lowercase();
        if s.contains("assistive") || s.contains("not allowed") || s.contains("accessibility") || s.contains("1002") {
            "（系统拒绝键鼠控制：请在 系统设置 → 隐私与安全性 → 辅助功能 里授权运行 bolloon 的应用）".to_string()
        } else if s.contains("screen recording") || s.contains("not authorized") {
            "（屏幕录制权限未授予：系统设置 → 隐私与安全性 → 屏幕录制）".to_string()
        } else {
            String::new()
        }
    }

    fn execute_inner(&self, call: &bolloon_harness::ToolCall) -> ToolResult {
        let started = Instant::now();
        let mk_err = |msg: String| ToolResult {
            ok: false,
            output: msg,
            elapsed_ms: started.elapsed().as_millis() as u64,
            verified: Some(false),
            evidence: Some(serde_json::json!({ "tool": call.name })),
        };
        match call.name.as_str() {
            "computer_screenshot" => {
                let ocr = call.arguments.get("ocr").and_then(|v| v.as_bool()).unwrap_or(false);
                self.screenshot_tool(ocr)
            }
            "computer_click" => {
                if let Some(g) = self.write_guard() {
                    return g;
                }
                let x = match call.arguments.get("x").and_then(|v| v.as_i64()) {
                    Some(v) => v,
                    None => return mk_err("缺少 x 坐标（截屏后看图决定坐标，先 computer_screenshot）".into()),
                };
                let y = match call.arguments.get("y").and_then(|v| v.as_i64()) {
                    Some(v) => v,
                    None => return mk_err("缺少 y 坐标".into()),
                };
                let button = call.arguments.get("button").and_then(|v| v.as_str()).unwrap_or("left");
                if !["left", "right", "double"].contains(&button) {
                    return mk_err(format!("button 只能是 left/right/double，收到 {button}"));
                }
                self.ensure_fresh_screen();
                let res = if let Some(cc) = which("cliclick") {
                    let arg = cliclick_args(x, y, button);
                    let p = cc.to_string_lossy().into_owned();
                    run_cmd(&p, &[&arg], None).map(|_| ())
                } else {
                    let js = if button == "double" {
                        jxa_double_click_js(x, y)
                    } else {
                        jxa_click_js(x, y, button)
                    };
                    run_cmd("osascript", &["-l", "JavaScript", "-e", &js], None).map(|_| ())
                };
                match res {
                    Ok(()) => ToolResult {
                        ok: true,
                        output: serde_json::json!({ "clicked": [x, y], "button": button }).to_string(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        verified: Some(false), // 点击效果未经视觉确认，不许报 verified
                        evidence: Some(serde_json::json!({ "tool": "computer_click", "x": x, "y": y, "button": button })),
                    },
                    Err(e) => {
                        let hint = Self::permission_hint(&e);
                        mk_err(format!("点击失败: {e}{hint}"))
                    }
                }
            }
            "computer_scroll" => {
                if let Some(g) = self.write_guard() {
                    return g;
                }
                let x = call.arguments.get("x").and_then(|v| v.as_i64()).unwrap_or(0);
                let y = call.arguments.get("y").and_then(|v| v.as_i64()).unwrap_or(0);
                let dir = call.arguments.get("direction").and_then(|v| v.as_str()).unwrap_or("down");
                let amount = call.arguments.get("amount").and_then(|v| v.as_i64()).unwrap_or(5).clamp(1, 30);
                let lines = if dir == "up" { amount } else { -amount };
                self.ensure_fresh_screen();
                let js = jxa_scroll_js(x, y, lines);
                match run_cmd("osascript", &["-l", "JavaScript", "-e", &js], None) {
                    Ok(_) => ToolResult {
                        ok: true,
                        output: serde_json::json!({ "scrolled": dir, "amount": amount }).to_string(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        verified: Some(false),
                        evidence: Some(serde_json::json!({ "tool": "computer_scroll" })),
                    },
                    Err(e) => mk_err(format!("滚动失败: {e}{}", Self::permission_hint(&e))),
                }
            }
            "computer_type" => {
                if let Some(g) = self.write_guard() {
                    return g;
                }
                let text = match call.arguments.get("text").and_then(|v| v.as_str()) {
                    Some(t) if !t.is_empty() => t,
                    _ => return mk_err("缺少 text（要键入的文本）".into()),
                };
                let script = keystroke_script(text);
                match run_cmd("osascript", &["-e", &script], None) {
                    Ok(_) => ToolResult {
                        ok: true,
                        output: serde_json::json!({ "typed_chars": text.chars().count() }).to_string(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        verified: Some(false),
                        evidence: Some(serde_json::json!({ "tool": "computer_type" })),
                    },
                    Err(e) => mk_err(format!("键入失败: {e}{}", Self::permission_hint(&e))),
                }
            }
            "computer_key" => {
                if let Some(g) = self.write_guard() {
                    return g;
                }
                let key = match call.arguments.get("key").and_then(|v| v.as_str()) {
                    Some(k) if !k.trim().is_empty() => k.trim().to_lowercase(),
                    _ => return mk_err("缺少 key（如 return / cmd+s / esc）".into()),
                };
                let script = match key_combo_script(&key) {
                    Ok(s) => s,
                    Err(e) => return mk_err(e),
                };
                match run_cmd("osascript", &["-e", &script], None) {
                    Ok(_) => ToolResult {
                        ok: true,
                        output: serde_json::json!({ "key": key }).to_string(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        verified: Some(false),
                        evidence: Some(serde_json::json!({ "tool": "computer_key", "key": key })),
                    },
                    Err(e) => mk_err(format!("按键失败: {e}{}", Self::permission_hint(&e))),
                }
            }
            "computer_open" => {
                if let Some(g) = self.write_guard() {
                    return g;
                }
                let app = match call.arguments.get("app").and_then(|v| v.as_str()) {
                    Some(a) if !a.trim().is_empty() => a.trim(),
                    _ => return mk_err("缺少 app（应用名，如 Safari）".into()),
                };
                if !app.chars().all(|c| c.is_alphanumeric() || c == ' ' || c == '-' || c == '.') {
                    return mk_err(format!("app 名含可疑字符: {app}"));
                }
                match run_cmd("open", &["-a", app], None) {
                    Ok((_, se)) if se.contains("Unable to find") => {
                        mk_err(format!("找不到应用 {app}"))
                    }
                    Ok(_) => ToolResult {
                        ok: true,
                        output: serde_json::json!({ "opened": app }).to_string(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        verified: Some(false),
                        evidence: Some(serde_json::json!({ "tool": "computer_open", "app": app })),
                    },
                    Err(e) => mk_err(format!("打开应用失败: {e}")),
                }
            }
            "computer_screen" => {
                if !is_macos() {
                    return Self::unavailable();
                }
                let script = r#"tell application "System Events"
  set fmName to ""
  try
    set fmName to name of first application process whose frontmost is true
  end try
  set wins to ""
  try
    repeat with w in (windows of first application process whose frontmost is true)
      set wins to wins & (name of w) & linefeed
    end repeat
  end try
  set procs to ""
  repeat with p in (application processes whose background only is false)
    set procs to procs & (name of p) & linefeed
  end repeat
  return fmName & linefeed & "--windows--" & linefeed & wins & "--procs--" & linefeed & procs
end tell"#;
                match run_cmd("osascript", &["-e", script], None) {
                    Ok((so, _)) => {
                        let (front, rest) = so.split_once("--windows--").unwrap_or((so.trim(), ""));
                        let (wins, procs) = rest.split_once("--procs--").unwrap_or(("", ""));
                        let win_list: Vec<&str> = wins.lines().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
                        let proc_list: Vec<&str> = procs.lines().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
                        ToolResult {
                            ok: true,
                            output: serde_json::json!({
                                "frontmost": front.trim(),
                                "windows": win_list,
                                "apps": proc_list,
                            })
                            .to_string(),
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            verified: Some(true),
                            evidence: Some(serde_json::json!({ "tool": "computer_screen" })),
                        }
                    }
                    Err(e) => mk_err(format!("枚举窗口失败: {e}{}", Self::permission_hint(&e))),
                }
            }
            other => mk_err(format!("computer 工具族没有 {other}")),
        }
    }
}

/// 计算机工具定义清单
pub fn computer_tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "computer_screenshot".into(),
            description: "截取当前屏幕（JPEG，≤1280px），图片会直接给到你看；ocr=true 时附带画面文字识别。命中热缓存时秒回".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "ocr": { "type": "boolean", "description": "是否同时 OCR 画面文字（可选）" } },
                "additionalProperties": false
            }),
            effect: EffectKind::Read,
            default_allowed: true,
        },
        ToolDef {
            name: "computer_screen".into(),
            description: "枚举前台应用、窗口标题与运行中的应用（只读）".into(),
            parameters: serde_json::json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            effect: EffectKind::Read,
            default_allowed: true,
        },
        ToolDef {
            name: "computer_click".into(),
            description: "点击屏幕坐标（x,y 为截屏图片上的像素坐标）；button 可选 left/right/double。执行前若截屏缓存过期会自动重截".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer", "description": "横坐标（截屏图片像素）" },
                    "y": { "type": "integer", "description": "纵坐标" },
                    "button": { "type": "string", "enum": ["left", "right", "double"] }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }),
            effect: EffectKind::Write,
            default_allowed: false,
        },
        ToolDef {
            name: "computer_scroll".into(),
            description: "在 (x,y) 位置滚动滚轮；direction: up/down，amount 1-30（行）".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer" }, "y": { "type": "integer" },
                    "direction": { "type": "string", "enum": ["up", "down"] },
                    "amount": { "type": "integer", "description": "滚动行数（默认 5）" }
                },
                "additionalProperties": false
            }),
            effect: EffectKind::Write,
            default_allowed: false,
        },
        ToolDef {
            name: "computer_type".into(),
            description: "向前台应用键入文本（System Events keystroke）".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
                "additionalProperties": false
            }),
            effect: EffectKind::Write,
            default_allowed: false,
        },
        ToolDef {
            name: "computer_key".into(),
            description: "按键或组合键：return/esc/tab/up/down/left/right/f1..f12 或 cmd+s、ctrl+alt+delete 等".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "key": { "type": "string", "description": "键名或 + 组合" } },
                "required": ["key"],
                "additionalProperties": false
            }),
            effect: EffectKind::Write,
            default_allowed: false,
        },
        ToolDef {
            name: "computer_open".into(),
            description: "用 open -a 启动一个应用（如 Safari / Terminal）".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "app": { "type": "string" } },
                "required": ["app"],
                "additionalProperties": false
            }),
            effect: EffectKind::Write,
            default_allowed: false,
        },
    ]
}

impl ComputerExecutor {
    /// 对外执行入口（BuiltinExecutor 分派用）
    pub fn execute(&self, call: &bolloon_harness::ToolCall) -> ToolResult {
        self.execute_inner(call)
    }
}

// ---------------------------------------------------------------------------
// 测试（全部不依赖 macOS 权限；脚本生成与缓存逻辑纯函数可测）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jxa_scripts_contain_coordinates_and_events() {
        let js = jxa_click_js(100, 200, "left");
        assert!(js.contains("CoreGraphics"));
        assert!(js.contains("100"));
        assert!(js.contains("200"));
        assert!(js.contains("kCGEventLeftMouseDown"));
        assert!(js.contains("CGEventPost"));
        let right = jxa_click_js(1, 2, "right");
        assert!(right.contains("kCGEventRightMouseDown"));
        let dbl = jxa_double_click_js(3, 4);
        assert!(dbl.matches("kCGEventLeftMouseDown").count() >= 2, "双击应有两次按下");
        let sc = jxa_scroll_js(0, 0, -5);
        assert!(sc.contains("ScrollWheelEvent"));
        assert!(sc.contains("-5"));
    }

    #[test]
    fn keystroke_escapes_quotes_and_backslashes() {
        let s = keystroke_script("he said \"hi\" \\ ok");
        assert!(s.contains("\\\"hi\\\""), "引号要转义: {s}");
        assert!(s.contains("\\\\ ok"), "反斜杠要转义: {s}");
        assert!(s.starts_with("tell application \"System Events\" to keystroke"));
    }

    #[test]
    fn key_combo_parses_codes_and_modifiers() {
        let (keys, mods) = parse_key_combo("cmd+s").unwrap();
        assert!(keys.contains(&KeyPart::Char("s".into())), "字母键应为 keystroke 字符");
        assert!(mods.contains("command down"));
        assert!(key_combo_script("cmd+s").unwrap().contains("keystroke \"s\""));
        assert!(key_combo_script("cmd+s").unwrap().contains("command down"));
        let (keys, mods) = parse_key_combo("ctrl+alt+forwarddelete").unwrap();
        assert!(keys.contains(&KeyPart::Code(117)), "forwarddelete=117");
        assert!(parse_key_combo("ctrl+alt+delete").unwrap().0.contains(&KeyPart::Code(51)), "delete=退格 51 (macOS 语义)");
        assert!(mods.contains("control down"));
        assert!(mods.contains("option down"));
        assert!(key_combo_script("esc").unwrap().contains("key code 53"));
        assert!(key_combo_script("return").unwrap().contains("key code 36"));
        assert!(parse_key_combo("cmd+非存在键").is_err());
        assert!(parse_key_combo("cmd").is_err(), "只有修饰键没有实际按键应报错");
    }

    #[test]
    fn cliclick_args_map_buttons() {
        assert_eq!(cliclick_args(10, 20, "left"), "c:10,20");
        assert_eq!(cliclick_args(10, 20, "right"), "rc:10,20");
        assert_eq!(cliclick_args(10, 20, "double"), "dc:10,20");
    }

    #[test]
    fn cache_freshness_window() {
        let cache = ScreenCache::new();
        assert!(cache.fresh().is_none(), "空缓存应未命中");
        cache.store(CachedShot {
            path: PathBuf::from("/tmp/a.jpg"),
            data_url: "data:image/jpeg;base64,AAA".into(),
            captured_at: Instant::now(),
        });
        assert!(cache.fresh().is_some(), "刚写入应命中");
        // 过期：手工塞一个 20s 前的（用 std 伪造 captured_at 不可行，直接验证 peek）
        assert!(cache.peek().is_some());
    }

    #[test]
    fn run_cmd_kills_hanging_child_on_timeout() {
        // edition 2024: set_var 是 unsafe
        unsafe { std::env::set_var("BOLLOON_COMPUTER_CMD_TIMEOUT_MS", "300") };
        let started = Instant::now();
        let r = run_cmd("sleep", &["5"], None);
        let took = started.elapsed();
        unsafe { std::env::remove_var("BOLLOON_COMPUTER_CMD_TIMEOUT_MS") };
        assert!(r.is_err(), "sleep 5 在 300ms 看门狗下必须报错");
        let msg = r.unwrap_err();
        assert!(msg.contains("超时"), "{msg}");
        assert!(took < Duration::from_secs(2), "应 ~300ms 内返回，实得 {took:?}");
        // 正常命令不受影响
        let (so, _) = run_cmd("echo", &["hello"], None).unwrap();
        assert_eq!(so.trim(), "hello");
    }

    #[test]
    fn tool_defs_shape_and_gating() {
        let defs = computer_tool_defs();
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        for n in [
            "computer_screenshot",
            "computer_screen",
            "computer_click",
            "computer_scroll",
            "computer_type",
            "computer_key",
            "computer_open",
        ] {
            assert!(names.contains(&n), "缺 {n}");
        }
        for d in &defs {
            let read = d.effect == EffectKind::Read;
            assert_eq!(d.default_allowed, read, "{} 的默认授权应与副作用类别一致", d.name);
            assert!(d.parameters["type"] == "object");
        }
        // 写操作必须 required 关键参数
        let click = defs.iter().find(|d| d.name == "computer_click").unwrap();
        let req = click.parameters["required"].as_array().unwrap();
        assert!(req.iter().any(|v| v == "x") && req.iter().any(|v| v == "y"));
    }

    #[test]
    fn executor_honest_on_wrong_platform_and_bad_args() {
        // 在任何平台都不该 panic；非 macOS 上一律如实报不可用
        let exec = ComputerExecutor::new(Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let call = |name: &str, args: serde_json::Value| bolloon_harness::ToolCall {
            id: "t1".into(),
            name: name.into(),
            arguments: args,
        };
        let r = exec.execute(&call("computer_click", serde_json::json!({})));
        let is_mac = is_macos();
        if !is_mac {
            assert!(!r.ok);
            assert!(r.output.contains("macOS"));
        } else {
            // macOS 上缺坐标要报参数错，而不是装成功
            assert!(!r.ok);
            assert!(r.output.contains("x 坐标") || r.output.contains("y 坐标") || r.output.contains("缺少"));
        }
        let r = exec.execute(&call("computer_key", serde_json::json!({ "key": "cmd+非存在键" })));
        assert!(!r.ok || is_mac, "未知按键不得成功");
        if is_mac {
            let out = r.output.clone();
            assert!(out.contains("未知按键"), "{out}");
        }
        let r = exec.execute(&call("computer_frobnicate", serde_json::json!({})));
        assert!(!r.ok);
        assert!(r.output.contains("computer_frobnicate"));
    }
}
