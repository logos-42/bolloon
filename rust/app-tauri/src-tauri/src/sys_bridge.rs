//! Tauri 原生桥（2027-01-02）：系统提示音 / 桌面通知 / 原生弹窗 / 打开浏览器 / 全局快捷键
//!
//! 架构纪律：壳只做**原生机制**，不写业务判断、不另存偏好。
//! 偏好真源在内嵌服务 `~/.bolloon/rust/preferences.json`；前端读偏好后调用这些薄命令。

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{Value, json};
use tauri::{AppHandle, Emitter};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_global_shortcut::GlobalShortcutExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

const SOUNDS: &[&str] = &["default", "glass", "ping", "pop", "bell"];

fn safe_url(url: &str) -> Result<String, String> {
    let u = url.trim();
    let ok = u.starts_with("https://")
        || u.starts_with("http://")
        || u.starts_with("vnc://")
        || u.starts_with("rdp://");
    if !ok || u.chars().any(|c| c.is_whitespace() || c == '\0') {
        return Err("仅允许 http/https/vnc/rdp 链接".into());
    }
    Ok(u.to_string())
}

/// 原生桌面通知（tauri-plugin-notification，三平台统一）
#[tauri::command]
pub async fn sys_notify(app: AppHandle, title: String, body: String) -> Result<Value, String> {
    if title.trim().is_empty() {
        return Err("通知标题不能为空".into());
    }
    app.notification()
        .builder()
        .summary("Bolloon")
        .title(title)
        .body(body)
        .show()
        .map_err(|e| format!("系统通知失败: {e}"))?;
    Ok(json!({ "ok": true, "channel": "tauri-notification" }))
}

/// 系统提示音（本地播放，白名单音效 + 参数数组，不进 shell）
#[tauri::command]
pub async fn sys_sound(name: String) -> Result<Value, String> {
    let n = if SOUNDS.contains(&name.as_str()) { name.as_str() } else { "default" };
    let file = match n {
        "ping" => "Ping.aiff",
        "pop" => "Pop.aiff",
        "bell" => "Bass.aiff",
        _ => "Glass.aiff",
    };
    #[cfg(target_os = "macos")]
    {
        let path = format!("/System/Library/Sounds/{file}");
        std::process::Command::new("afplay")
            .arg(&path)
            .status()
            .map_err(|e| format!("afplay 失败: {e}"))?;
        return Ok(json!({ "ok": true, "file": path, "channel": "afplay" }));
    }
    #[cfg(target_os = "linux")]
    {
        let player = ["paplay", "aplay"].into_iter().find(|p| {
            std::env::var_os("PATH")
                .map(|paths| std::env::split_paths(&paths).any(|d| d.join(p).is_file()))
                .unwrap_or(false)
        });
        return match player {
            Some(p) => Ok(json!({ "ok": true, "channel": p, "fallback": "web_audio" })),
            None => Ok(json!({ "ok": false, "channel": "web_audio", "reason": "无本地播放器" })),
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Ok(json!({ "ok": false, "channel": "web_audio", "reason": "Windows 走前端 WebAudio" }))
    }
}

/// 原生桌面弹窗（tauri-plugin-dialog，非阻塞，不打断智能体循环）
/// - `buttons` 省略 / `"ok"`：提示型（alert 并轨），fire-and-forget
/// - `"ok_cancel"`：确认型（confirm 并轨），等待用户选择返回 `confirmed`
#[tauri::command]
pub async fn sys_dialog(
    app: AppHandle,
    title: String,
    message: String,
    kind: Option<String>,
    buttons: Option<String>,
) -> Result<Value, String> {
    let k = match kind.as_deref().unwrap_or("info") {
        "warning" => tauri_plugin_dialog::MessageDialogKind::Warning,
        "error" => tauri_plugin_dialog::MessageDialogKind::Error,
        _ => tauri_plugin_dialog::MessageDialogKind::Info,
    };
    let confirm_mode = dialog_buttons(buttons.as_deref()).is_some();
    let mut builder = app.dialog().message(message).title(title).kind(k);
    if confirm_mode {
        builder = builder.buttons(dialog_buttons(buttons.as_deref()).unwrap());
    }
    if confirm_mode {
        // 确认型：等用户点选，把 bool 回传前端（不阻塞事件循环）
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        builder.show(move |confirmed| {
            let _ = tx.send(confirmed);
        });
        let confirmed = rx
            .await
            .map_err(|_| "弹窗通道已关闭".to_string())?;
        Ok(json!({ "ok": true, "channel": "tauri-dialog", "confirmed": confirmed }))
    } else {
        builder.show(|_| {});
        Ok(json!({ "ok": true, "channel": "tauri-dialog", "confirmed": serde_json::Value::Null }))
    }
}

/// 前端按钮语义 → 插件按钮枚举；None = 提示型（单按钮）
fn dialog_buttons(spec: Option<&str>) -> Option<tauri_plugin_dialog::MessageDialogButtons> {
    match spec {
        Some("ok_cancel") => Some(tauri_plugin_dialog::MessageDialogButtons::OkCancel),
        Some("yes_no") => Some(tauri_plugin_dialog::MessageDialogButtons::YesNo),
        None | Some("ok") | Some(_) => None,
    }
}

/// 用系统默认或指定浏览器打开链接（tauri-plugin-opener）
#[tauri::command]
pub async fn sys_open_browser(app: AppHandle, url: String, with: Option<String>) -> Result<Value, String> {
    let url = safe_url(&url)?;
    app.opener()
        .open_url(url.clone(), with.filter(|s| !s.trim().is_empty()))
        .map_err(|e| format!("打开失败: {e}"))?;
    Ok(json!({ "ok": true, "url": url, "channel": "tauri-opener" }))
}

static REGISTERED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn to_tauri_combo(combo: &str) -> String {
    let mut s = combo.trim().to_string();
    if cfg!(target_os = "macos") {
        if s.starts_with("Meta+") {
            s = format!("Cmd+{}", &s["Meta+".len()..]);
        }
    } else if s.starts_with("Meta+") {
        s = format!("Super+{}", &s["Meta+".len()..]);
    }
    s
}

/// 注册全局快捷键（偏好是单一真源；触发时 emit `shortcut` 事件给前端分发器）
#[tauri::command]
pub async fn sys_register_shortcuts(
    app: AppHandle,
    shortcuts: HashMap<String, String>,
) -> Result<Value, String> {
    let _ = app.global_shortcut().unregister_all();
    if let Ok(mut r) = REGISTERED.lock() {
        r.clear();
    }
    let mut registered = Vec::new();
    let mut errors = Vec::new();
    for (action, combo) in shortcuts {
        let native = to_tauri_combo(&combo);
        let parsed: tauri_plugin_global_shortcut::Shortcut = match native.parse() {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("{action} ({native}): 快捷键格式无效 ({e})"));
                continue;
            }
        };
        let a = action.clone();
        let app_ev = app.clone();
        match app.global_shortcut().on_shortcut(parsed, move |_, _, _| {
            let _ = app_ev.emit("shortcut", json!({ "action": a }));
        }) {
            Ok(()) => {
                registered.push(action);
                if let Ok(mut r) = REGISTERED.lock() {
                    r.push(native);
                }
            }
            Err(e) => errors.push(format!("{action} ({native}): {e}")),
        }
    }
    Ok(json!({
        "ok": errors.is_empty(),
        "registered": registered,
        "errors": errors,
    }))
}

/// 启动时从内嵌服务同一份 preferences.json 注册全局快捷键。
/// 壳只读偏好，不写业务判断；文件不存在/损坏就保持系统默认，不报错弹窗。
pub fn register_pref_shortcuts(app: &AppHandle) {
    let home = std::env::var_os("BOLLOON_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from));
    let Some(home) = home else { return };
    let path = home.join("rust").join("preferences.json");
    let Ok(raw) = std::fs::read_to_string(path) else { return };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else { return };
    let Some(map) = v.get("shortcuts").and_then(|x| x.as_object()) else { return };
    let m: HashMap<String, String> = map
        .iter()
        .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
        .collect();
    if m.is_empty() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        match sys_register_shortcuts(app, m).await {
            Ok(r) if r["ok"] == true => {}
            Ok(r) => tracing::warn!("[shortcuts] 部分快捷键注册失败: {r}"),
            Err(e) => tracing::warn!("[shortcuts] 注册失败: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_guard_and_combo_mapping() {
        assert!(safe_url("https://bolloon.cn").is_ok());
        assert!(safe_url("vnc://127.0.0.1:5900").is_ok());
        assert!(safe_url("file:///etc/passwd").is_err());
        assert!(safe_url("javascript:alert(1)").is_err());
        assert_eq!(to_tauri_combo("Meta+,"), if cfg!(target_os = "macos") { "Cmd+," } else { "Super+," });
        assert_eq!(to_tauri_combo("Ctrl+Shift+M"), "Ctrl+Shift+M");
        // 确认型按钮解析：ok_cancel / yes_no 进确认通道，其余保持提示型
        assert!(dialog_buttons(Some("ok_cancel")).is_some());
        assert!(dialog_buttons(Some("yes_no")).is_some());
        assert!(dialog_buttons(Some("ok")).is_none());
        assert!(dialog_buttons(None).is_none());
        assert!(dialog_buttons(Some("乱写")).is_none());
    }
}
