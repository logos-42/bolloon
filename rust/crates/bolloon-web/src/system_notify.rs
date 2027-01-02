//! 系统与通知（2027-01-02）：系统提示音 / 桌面通知 / 桌面弹窗
//!
//! 单一真源 = `preferences::load().system`。三通道按平台降级，绝不假装成功：
//! * 提示音：macOS `afplay /System/Library/Sounds/*.aiff`；Linux `paplay`/`aplay`；
//!   Windows 交给 Tauri 原生桥或前端 WebAudio
//! * 桌面通知：macOS `osascript display notification` / Linux `notify-send`（带看门狗，
//!   防 TCC 挂起）；Windows 与 Tauri 壳用 `tauri-plugin-notification` 原生 IPC
//! * 桌面弹窗：由前端浮层承载（受 `desktop_popup` 开关），Tauri 原生弹窗由壳 IPC 提供
//!
//! 所有外部命令都走参数数组，**不拼 shell 串**；8s 超时 kill 子进程并如实报错。

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};

use crate::preferences::{self, Preferences, SystemPrefs};
use crate::server::AppState;

const CMD_TIMEOUT: Duration = Duration::from_secs(8);
const POPUP_QUEUE_FILE: &str = "popup-queue.jsonl";

fn popup_queue_path() -> PathBuf {
    crate::server::data_dir().join(POPUP_QUEUE_FILE)
}

/// 后端事件触发的桌面弹窗进队列，前端打开桌面弹窗时轮询消费。
fn enqueue_popup(req: &EmitRequest) {
    let line = serde_json::json!({
        "title": req.title,
        "body": req.body,
        "level": req.level,
        "at_ms": chrono::Utc::now().timestamp_millis(),
    })
    .to_string();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(popup_queue_path())
    {
        let _ = writeln!(f, "{line}");
    }
}

/// GET /api/system/notify/popup — 取出并清空待展示的后端弹窗事件
pub async fn popup_pull(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let path = popup_queue_path();
    let items: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    if !items.is_empty() {
        // 消费后再清空；并发写可能丢一条新事件，可接受（往前端浮层最终一致）
        let _ = std::fs::write(&path, "");
    }
    Json(serde_json::json!({ "ok": true, "items": items }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyLevel {
    Info,
    Important,
    Mention,
}

impl NotifyLevel {
    fn rank(self) -> u8 {
        match self {
            Self::Info => 0,
            Self::Important => 1,
            Self::Mention => 2,
        }
    }
}

/// 偏好里的通知级别是否放行该事件
pub fn level_allows(prefs: &SystemPrefs, level: NotifyLevel) -> bool {
    let min = match prefs.notify_level.as_str() {
        "all" => NotifyLevel::Info,
        "mention" => NotifyLevel::Mention,
        _ => NotifyLevel::Important,
    };
    level.rank() >= min.rank()
}

/// 提示音命令（纯函数，单测可直接验形状而不真发声）
pub fn sound_command(name: &str) -> Option<(String, Vec<String>)> {
    let file = match name {
        "glass" => "Glass.aiff",
        "ping" => "Ping.aiff",
        "pop" => "Pop.aiff",
        "bell" => "Bass.aiff",
        _ => "Glass.aiff",
    };
    if cfg!(target_os = "macos") {
        Some((
            "afplay".into(),
            vec![format!("/System/Library/Sounds/{file}")],
        ))
    } else if cfg!(target_os = "linux") {
        if which("paplay") {
            Some(("paplay".into(), vec![generated_wav_path(name)]))
        } else if which("aplay") {
            Some(("aplay".into(), vec![generated_wav_path(name)]))
        } else {
            None
        }
    } else {
        // Windows 走前端 WebAudio / Tauri 原生桥
        None
    }
}

/// Linux 无系统音效文件时，生成一段 0.18s 的短提示 WAV（440/660/880Hz 按 sound_name 区分）
fn generated_wav_path(name: &str) -> String {
    let freq = match name {
        "ping" => 660.0_f32,
        "pop" => 880.0_f32,
        "bell" => 523.25_f32,
        _ => 440.0_f32,
    };
    let path = std::env::temp_dir().join(format!("bolloon-sound-{name}-{freq:.0}.wav"));
    if !path.exists() {
        let sr = 16_000_u32;
        let n = (sr as f32 * 0.18) as usize;
        let mut pcm = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f32 / sr as f32;
            let env = (1.0 - t / 0.18).powi(2);
            let v = (freq * t * std::f32::consts::TAU).sin() * env * 0.35;
            pcm.extend_from_slice(&((v * i16::MAX as f32) as i16).to_le_bytes());
        }
        let data_len = pcm.len() as u32;
        let mut wav = Vec::with_capacity(44 + pcm.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes()); // fmt chunk
        wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1_u16.to_le_bytes()); // mono
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&(sr * 2).to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.extend_from_slice(&pcm);
        if let Ok(mut f) = std::fs::File::create(&path) {
            let _ = f.write_all(&wav);
        }
    }
    path.to_string_lossy().into_owned()
}

pub fn which(bin: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|d| d.join(bin).is_file())
}

/// 执行外部命令（参数数组，不进 shell），超时 kill 子进程。
fn run_cmd(program: &str, args: &[String]) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program} 启动失败: {e}"))?;
    let start = Instant::now();
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            let out = child.wait_with_output().map_err(|e| e.to_string())?;
            if out.status.success() {
                return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
            }
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("{program} 退出 {}: {err}", out.status));
        }
        if start.elapsed() > CMD_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{program} 超时 {}s（可能缺少系统授权），已终止", CMD_TIMEOUT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn escape_osascript(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 桌面通知命令（纯函数，单测可验转义与参数数组）
pub fn notification_command(title: &str, body: &str) -> Option<(String, Vec<String>)> {
    if cfg!(target_os = "macos") && which("osascript") {
        let script = format!(
            "display notification \"{}\" with title \"Bolloon\" subtitle \"{}\"",
            escape_osascript(body),
            escape_osascript(title)
        );
        Some(("osascript".into(), vec!["-e".into(), script]))
    } else if cfg!(target_os = "linux") && which("notify-send") {
        Some((
            "notify-send".into(),
            vec!["Bolloon".into(), title.to_string(), body.to_string()],
        ))
    } else {
        None
    }
}

/// 真播提示音。返回执行说明，失败如实报告，不假装成功。
pub fn play_sound(name: &str) -> Result<String, String> {
    match sound_command(name) {
        Some((prog, args)) => run_cmd(&prog, &args).map(|_| format!("已播放 {name} ({prog})")),
        None => Err("当前平台无本地播放器，已交前端 WebAudio / Tauri 原生桥兜底".into()),
    }
}

/// 真发桌面通知。无本地命令时返回 `native_only` 让 Tauri / Web Notification 兜底。
pub fn emit_desktop_notification(title: &str, body: &str) -> Result<String, String> {
    match notification_command(title, body) {
        Some((prog, args)) => run_cmd(&prog, &args).map(|_| format!("已发送 ({prog})")),
        None => Err("native_only: 当前平台无本地通知命令，交 Tauri/Web 通道".into()),
    }
}

#[derive(Debug, Deserialize)]
pub struct EmitRequest {
    #[serde(default = "default_level")]
    pub level: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// sound | notify | popup | all
    #[serde(default = "default_mode")]
    pub mode: String,
    /// 设置页「测试」按钮强制放行，不受 notify_level 过滤
    #[serde(default)]
    pub force: bool,
}

fn default_level() -> String { "important".into() }
fn default_mode() -> String { "all".into() }

fn parse_level(s: &str) -> NotifyLevel {
    match s {
        "info" => NotifyLevel::Info,
        "mention" => NotifyLevel::Mention,
        _ => NotifyLevel::Important,
    }
}

/// POST /api/system/notify/emit — 统一发射入口（站内/系统/弹窗）
pub async fn emit(
    State(_st): State<AppState>,
    Json(req): Json<EmitRequest>,
) -> Json<serde_json::Value> {
    Json(emit_sync(&req))
}

/// 同步发射核心：HTTP 端点与后端事件（如 Quota/Auth 错误）共用，避免重复逻辑。
pub fn emit_sync(req: &EmitRequest) -> serde_json::Value {
    let p = preferences::load();
    let level = parse_level(&req.level);
    let allowed = req.force || level_allows(&p.system, level);
    let mut sound = "skipped".to_string();
    let mut notification = "skipped".to_string();
    let popup = allowed && p.system.desktop_popup;
    if popup {
        enqueue_popup(req);
    }

    if allowed && (req.mode == "all" || req.mode == "sound") && p.system.sound_enabled {
        sound = match play_sound(&p.system.sound_name) {
            Ok(s) => s,
            Err(e) => format!("fallback: {e}"),
        };
    }
    if allowed && (req.mode == "all" || req.mode == "notify") && p.system.desktop_notify {
        notification = match emit_desktop_notification(&req.title, &req.body) {
            Ok(s) => s,
            Err(e) => format!("fallback: {e}"),
        };
    }
    serde_json::json!({
        "ok": true,
        "allowed": allowed,
        "sound": sound,
        "notification": notification,
        "popup": popup,
        "title": req.title,
        "body": req.body,
        "level": req.level,
    })
}

/// GET /api/system/notify/config — 平台能力探测 + 当前偏好
pub async fn config(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let p: Preferences = preferences::load();
    let sound_prog = sound_command(&p.system.sound_name).map(|(prog, _)| prog);
    Json(serde_json::json!({
        "ok": true,
        "system": p.system,
        "capability": {
            "platform": std::env::consts::OS,
            "sound_command": sound_prog,
            "notification_command": notification_command("t", "b").map(|(prog, _)| prog),
            "web_audio": true,
            "web_notification": true,
        }
    }))
}

/// POST /api/system/notify/test — 设置页「测试」按钮
pub async fn test(
    State(st): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let mode = req["mode"].as_str().unwrap_or("all").to_string();
    emit(
        State(st),
        Json(EmitRequest {
            level: "info".into(),
            title: "Bolloon 通知测试".into(),
            body: "系统与通知链路已连通".into(),
            mode,
            force: true,
        }),
    )
    .await
}

/// 路径存在性检查（供能力探测与单测）
pub fn sound_file_exists(path: &str) -> bool {
    PathBuf::from(path).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_filter_respects_prefs() {
        let mut s = SystemPrefs::default();
        s.notify_level = "important".into();
        assert!(!level_allows(&s, NotifyLevel::Info));
        assert!(level_allows(&s, NotifyLevel::Important));
        assert!(level_allows(&s, NotifyLevel::Mention));
        s.notify_level = "all".into();
        assert!(level_allows(&s, NotifyLevel::Info));
        s.notify_level = "mention".into();
        assert!(!level_allows(&s, NotifyLevel::Important));
    }

    #[test]
    fn commands_are_structured_not_shell_strings() {
        if cfg!(target_os = "macos") {
            let (prog, args) = sound_command("glass").unwrap();
            assert_eq!(prog, "afplay");
            assert!(args[0].ends_with("Glass.aiff"));
            let (prog, args) = notification_command("标题\"x", "正文\\y").unwrap();
            assert_eq!(prog, "osascript");
            assert!(args[1].contains("\\\"x"));
            assert!(args[1].contains("\\\\y"));
            assert!(!args[1].contains("; rm"));
        }
    }

    #[test]
    fn invalid_program_fails_honestly() {
        let err = run_cmd("bolloon-nonexistent-player-xyz", &[]).unwrap_err();
        assert!(err.contains("启动失败"), "{err}");
    }
}
