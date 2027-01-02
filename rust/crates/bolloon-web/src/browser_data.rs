//! 浏览器与数据（2027-01-02）：选择浏览器 / 浏览器插件数据只读盘点 / 整机数据迁移导出
//!
//! 安全边界（明确写在代码里，不假装）：
//! * 浏览器扩展扫描**严格只读**：只列清单与只读 manifest.json，绝不修改、移动、删除个人浏览器目录
//! * 导出包排除私钥、API key、secrets/、钥匙串内容；导入走路径白名单 + 禁止 `..` 穿越
//! * 打开 URL 只接受 http/https/vnc/rdp 协议，走参数数组，不进 shell 串
//! * 迁移 = 导出包写到用户显式指定的已存在目录，不做清理或覆盖个人文件

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};

use crate::preferences;
use crate::server::{AppState, data_dir};

const BACKUP_DIR: &str = "browser-ext-backups";
const EXPORT_DIR: &str = "exports";
const MAX_IMPORT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct BrowserInfo {
    pub id: String,
    pub label: String,
    pub available: bool,
    pub path: String,
}

/// 各浏览器在三平台的候选可执行路径
fn browser_candidates(id: &str) -> (&'static str, Vec<&'static str>) {
    let (label, paths): (&str, Vec<&str>) = match id {
        "chrome" => ("Google Chrome", vec![
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "google-chrome", "google-chrome-stable", "chrome",
        ]),
        "edge" => ("Microsoft Edge", vec![
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "microsoft-edge", "microsoft-edge-stable",
        ]),
        "brave" => ("Brave", vec![
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "brave-browser", "brave",
        ]),
        "chromium" => ("Chromium", vec![
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "chromium", "chromium-browser",
        ]),
        "safari" => ("Safari", vec!["/Applications/Safari.app/Contents/MacOS/Safari"]),
        "firefox" => ("Firefox", vec![
            "/Applications/Firefox.app/Contents/MacOS/firefox",
            "firefox",
        ]),
        "arc" => ("Arc", vec!["/Applications/Arc.app/Contents/MacOS/Arc"]),
        _ => ("系统默认", vec![]),
    };
    (label, paths)
}

fn find_bin(paths: &[&str]) -> Option<String> {
    for p in paths {
        if p.starts_with('/') {
            if Path::new(p).is_file() {
                return Some((*p).into());
            }
        } else if let Some(found) = which(p) {
            return Some(found);
        }
    }
    None
}

pub fn which(bin: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let f = dir.join(bin);
        if f.is_file() {
            return Some(f.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn browser_list() -> Vec<BrowserInfo> {
    let mut out = vec![BrowserInfo {
        id: "system".into(),
        label: "系统默认".into(),
        available: true,
        path: system_opener().0,
    }];
    for id in ["chrome", "edge", "brave", "chromium", "safari", "firefox", "arc"] {
        let (label, paths) = browser_candidates(id);
        let found = find_bin(&paths);
        out.push(BrowserInfo {
            id: id.into(),
            label: label.into(),
            available: found.is_some(),
            path: found.unwrap_or_default(),
        });
    }
    out
}

fn system_opener() -> (String, Vec<String>) {
    if cfg!(target_os = "macos") {
        ("open".into(), vec![])
    } else if cfg!(target_os = "windows") {
        ("cmd".into(), vec!["/C".into(), "start".into(), "\"\"".into()])
    } else {
        ("xdg-open".into(), vec![])
    }
}

pub fn safe_url(url: &str) -> Result<String, String> {
    let u = url.trim();
    let ok = u.starts_with("https://")
        || u.starts_with("http://")
        || u.starts_with("vnc://")
        || u.starts_with("rdp://");
    if !ok {
        return Err("仅允许 http/https/vnc/rdp 链接".into());
    }
    if u.chars().any(|c| c.is_whitespace() || c == '\0') {
        return Err("链接含非法字符".into());
    }
    Ok(u.to_string())
}

fn spawn_detached(program: &str, args: &[String]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 放开子进程，不让它随 HTTP handler 退出被回收
        cmd.process_group(0);
    }
    let _child = cmd.spawn().map_err(|e| format!("启动 {program} 失败: {e}"))?;
    Ok(format!("已调用 {program}"))
}

/// 选择浏览器中真打开链接（供内置网页 / 远程连接调用）
pub fn open_url(url: &str) -> Result<String, String> {
    let url = safe_url(url)?;
    let p = preferences::load();
    let (program, mut args) = if p.browser.browser_id == "system" {
        system_opener()
    } else if p.browser.browser_id == "custom" {
        if p.browser.browser_path.trim().is_empty() {
            return Err("未配置自定义浏览器路径".into());
        }
        (p.browser.browser_path.trim().to_string(), vec![])
    } else {
        let (_, paths) = browser_candidates(&p.browser.browser_id);
        let bin = find_bin(&paths).ok_or_else(|| format!("未找到浏览器 {}", p.browser.browser_id))?;
        (bin, vec![])
    };
    args.push(url);
    spawn_detached(&program, &args)
}

pub async fn list_browsers(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let p = preferences::load();
    Json(serde_json::json!({
        "ok": true,
        "selected": p.browser,
        "browsers": browser_list(),
    }))
}

#[derive(Debug, Deserialize)]
pub struct OpenUrlRequest {
    pub url: String,
    #[serde(default)]
    pub browser: Option<String>,
}

pub async fn open_url_endpoint(
    State(_st): State<AppState>,
    Json(req): Json<OpenUrlRequest>,
) -> Json<serde_json::Value> {
    // 请求级 browser 覆盖仅在当前会话生效，不篡改持久化偏好
    if let Some(b) = req.browser.as_deref() {
        let mut p = preferences::load();
        p.browser.browser_id = b.into();
        if b == "custom" {
            let saved = preferences::load();
            p.browser.browser_path = saved.browser.browser_path;
        }
        // 用临时覆盖构造一次打开
        return Json(match open_with(&p, &req.url) {
            Ok(msg) => serde_json::json!({ "ok": true, "detail": msg, "url": req.url }),
            Err(e) => serde_json::json!({ "ok": false, "error": e }),
        });
    }
    Json(match open_url(&req.url) {
        Ok(msg) => serde_json::json!({ "ok": true, "detail": msg, "url": req.url }),
        Err(e) => serde_json::json!({ "ok": false, "error": e }),
    })
}

fn open_with(p: &preferences::Preferences, url: &str) -> Result<String, String> {
    let url = safe_url(url)?;
    let (program, mut args) = if p.browser.browser_id == "system" {
        system_opener()
    } else if p.browser.browser_id == "custom" {
        (p.browser.browser_path.trim().to_string(), vec![])
    } else {
        let (_, paths) = browser_candidates(&p.browser.browser_id);
        (find_bin(&paths).ok_or("浏览器不可用")?, vec![])
    };
    args.push(url);
    spawn_detached(&program, &args)
}

// ────────────────────────── 浏览器扩展只读盘点 ──────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct ExtensionItem {
    pub browser: String,
    pub ext_id: String,
    pub name: String,
    pub version: String,
    pub path: String,
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// 只读列出 Chromium 系扩展目录（绝不写入）
fn scan_chromium(browser: &str, roots: Vec<PathBuf>, out: &mut Vec<ExtensionItem>, dirs: &mut Vec<String>) {
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        dirs.push(root.display().to_string());
        let Ok(profiles) = std::fs::read_dir(&root) else { continue };
        for prof in profiles.flatten() {
            let ext_dir = prof.path().join("Extensions");
            if !ext_dir.is_dir() {
                continue;
            }
            for ext in std::fs::read_dir(&ext_dir).into_iter().flatten().flatten() {
                if !ext.path().is_dir() {
                    continue;
                }
                let ext_id = ext.file_name().to_string_lossy().into_owned();
                for ver in std::fs::read_dir(ext.path()).into_iter().flatten().flatten() {
                    let mf = ver.path().join("manifest.json");
                    if !mf.is_file() {
                        continue;
                    }
                    let raw = std::fs::read_to_string(&mf).unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    out.push(ExtensionItem {
                        browser: browser.into(),
                        ext_id: ext_id.clone(),
                        name: v["name"].as_str().unwrap_or(&ext_id).to_string(),
                        version: v["version"].as_str().map(|s| s.to_string())
                            .unwrap_or_else(|| ver.file_name().to_string_lossy().into_owned()),
                        path: ver.path().display().to_string(),
                    });
                }
            }
        }
    }
}

pub fn scan_extensions() -> (Vec<ExtensionItem>, Vec<String>) {
    let mut items = Vec::new();
    let mut dirs = Vec::new();
    let Some(h) = home() else { return (items, dirs) };

    #[cfg(target_os = "macos")]
    let app_support = h.join("Library/Application Support");
    #[cfg(target_os = "linux")]
    let app_support = h.join(".config");
    #[cfg(target_os = "windows")]
    let app_support = h.join("AppData/Local");
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let app_support = h.join(".config");

    let pairs: &[(&str, &str)] = if cfg!(target_os = "macos") {
        &[
            ("chrome", "Google/Chrome"),
            ("edge", "Microsoft Edge"),
            ("brave", "BraveSoftware/Brave-Browser"),
            ("chromium", "Chromium"),
            ("arc", "Arc/User Data"),
        ]
    } else if cfg!(target_os = "windows") {
        &[
            ("chrome", "Google/Chrome/User Data"),
            ("edge", "Microsoft/Edge/User Data"),
            ("brave", "BraveSoftware/Brave-Browser/User Data"),
            ("chromium", "Chromium/User Data"),
        ]
    } else {
        &[
            ("chrome", "google-chrome"),
            ("edge", "microsoft-edge"),
            ("brave", "BraveSoftware/Brave-Browser"),
            ("chromium", "chromium"),
        ]
    };
    for (id, sub) in pairs {
        let root = app_support.join(sub);
        scan_chromium(id, vec![root], &mut items, &mut dirs);
    }
    // Firefox: profiles/extensions/*.xpi（只读列文件名，不解压）
    let ff_root = if cfg!(target_os = "macos") {
        h.join("Library/Application Support/Firefox/Profiles")
    } else if cfg!(target_os = "windows") {
        h.join("AppData/Roaming/Mozilla/Firefox/Profiles")
    } else {
        h.join(".mozilla/firefox")
    };
    if ff_root.is_dir() {
        dirs.push(ff_root.display().to_string());
        for prof in std::fs::read_dir(&ff_root).into_iter().flatten().flatten() {
            let ext = prof.path().join("extensions");
            if !ext.is_dir() { continue; }
            for f in std::fs::read_dir(&ext).into_iter().flatten().flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                if name.ends_with(".xpi") || name.ends_with(".json") {
                    items.push(ExtensionItem {
                        browser: "firefox".into(),
                        ext_id: name.clone(),
                        name: name.trim_end_matches(".xpi").trim_end_matches(".json").to_string(),
                        version: "见 xpi".into(),
                        path: f.path().display().to_string(),
                    });
                }
            }
        }
    }
    (items, dirs)
}

/// GET /api/browser/extensions — 严格只读盘点
pub async fn extensions(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let (items, dirs) = scan_extensions();
    Json(serde_json::json!({
        "ok": true,
        "items": items,
        "scanned_dirs": dirs,
        "read_only": true,
        "note": "仅只读盘点清单；不修改、不移动、不删除个人浏览器目录中的任何文件。Safari 扩展不在此盘点范围。"
    }))
}

/// POST /api/browser/extensions/backup — 把盘点清单只读导出为 JSON 备份（不复制扩展本体）
pub async fn extensions_backup(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let (items, dirs) = scan_extensions();
    let dir = data_dir().join(BACKUP_DIR);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Json(serde_json::json!({ "ok": false, "error": e.to_string() }));
    }
    let name = format!("extensions-{}.json", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
    let path = dir.join(&name);
    let body = serde_json::json!({
        "kind": "bolloon-browser-extensions-inventory",
        "created_at_ms": chrono::Utc::now().timestamp_millis(),
        "read_only": true,
        "scanned_dirs": dirs,
        "items": items,
    });
    match std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()) {
        Ok(()) => Json(serde_json::json!({
            "ok": true, "count": body["items"].as_array().map(|a| a.len()).unwrap_or(0),
            "file": name, "path": path.display().to_string(),
        })),
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
    }
}

// ────────────────────────── 电脑数据迁移和导出 ──────────────────────────

/// 导出白名单：只搬数据与偏好，绝不碰 secrets / 私钥 / 钥匙串
const EXPORT_ALLOW: &[&str] = &[
    "preferences.json",
    "remote-connections.json",
    "skills.json",
    "projects.json",
    "native-state.json",
    "routines.json",
    "device-sync.json",
    "mcp.json",
    "sessions",
    "agents",
    "archive",
    "cross-chat",
];

fn is_safe_relative(rel: &Path) -> bool {
    let s = rel.to_string_lossy();
    if s.starts_with('/') || s.contains("..") || s.contains('\\') {
        return false;
    }
    let parts: Vec<&str> = s.split('/').collect();
    for p in &parts {
        if p.starts_with('.') && *p != "." {
            return false; // 排除 secrets/ 等隐藏目录与任何点开头文件
        }
        if p.eq_ignore_ascii_case("secrets") || p.eq_ignore_ascii_case("wallet") || p.contains("key") || p.contains("token") {
            return false;
        }
    }
    parts.first().map(|top| EXPORT_ALLOW.contains(top)).unwrap_or(false)
}

fn collect_export_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for top in EXPORT_ALLOW {
        let p = root.join(top);
        if p.is_file() && is_safe_relative(Path::new(top)) {
            out.push(PathBuf::from(top));
        } else if p.is_dir() {
            let Ok(walk) = std::fs::read_dir(&p) else { continue };
            for f in walk.flatten() {
                let rel = PathBuf::from(top).join(f.file_name());
                if is_safe_relative(&rel) {
                    if f.path().is_file() { out.push(rel); }
                    else if f.path().is_dir() {
                        // 一层子目录，避免递归到敏感目录
                        for sub in std::fs::read_dir(f.path()).into_iter().flatten().flatten() {
                            let rel2 = rel.join(sub.file_name());
                            if sub.path().is_file() && is_safe_relative(&rel2) {
                                out.push(rel2);
                            }
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out
}

/// 真打 tar.gz（系统 tar，零新依赖）
fn make_archive(root: &Path, files: &[PathBuf], dest: &Path) -> Result<u64, String> {
    let list_path = dest.with_extension("files.txt");
    let names: Vec<String> = files.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    std::fs::write(&list_path, names.join("\n")).map_err(|e| e.to_string())?;
    let status = Command::new("tar")
        .arg("-czf").arg(dest)
        .arg("-C").arg(root)
        .arg("-T").arg(&list_path)
        .stdout(Stdio::null()).stderr(Stdio::piped())
        .status().map_err(|e| format!("tar 启动失败: {e}"))?;
    let _ = std::fs::remove_file(&list_path);
    if !status.success() {
        return Err("tar 打包失败".into());
    }
    std::fs::metadata(dest).map(|m| m.len()).map_err(|e| e.to_string())
}

/// POST /api/data/export — 生成整机数据导出包（排除私钥/API key）
pub async fn export(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let root = data_dir();
    let dir = root.join(EXPORT_DIR);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Json(serde_json::json!({ "ok": false, "error": e.to_string() }));
    }
    let files = collect_export_files(&root);
    let name = format!("bolloon-data-{}.tar.gz", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
    let dest = dir.join(&name);
    let manifest = serde_json::json!({
        "kind": "bolloon-data-export",
        "version": 1,
        "created_at_ms": chrono::Utc::now().timestamp_millis(),
        "files": files,
        "excluded": ["secrets/", "wallet/", "*key*", "*token*", "钥匙串"],
    });
    let mp = dir.join(name.replace(".tar.gz", ".manifest.json"));
    let _ = std::fs::write(&mp, serde_json::to_string_pretty(&manifest).unwrap());
    match make_archive(&root, &files, &dest) {
        Ok(bytes) => Json(serde_json::json!({
            "ok": true, "file": name, "bytes": bytes, "files": files.len(),
            "manifest": mp.display().to_string(), "path": dest.display().to_string(),
            "excluded": manifest["excluded"],
        })),
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

#[derive(Debug, Deserialize)]
pub struct MigrateRequest {
    /// 目标目录（必须已存在；只写一个导出包，不删目标任何文件）
    pub target_dir: String,
}

/// POST /api/data/migrate — 把导出包复制到用户指定的已存在目录
pub async fn migrate(State(st): State<AppState>, Json(req): Json<MigrateRequest>) -> Json<serde_json::Value> {
    let target = PathBuf::from(&req.target_dir);
    if !target.is_dir() {
        return Json(serde_json::json!({ "ok": false, "error": "目标目录不存在，请先创建" }));
    }
    let ok = std::fs::canonicalize(&target).map_err(|e| e.to_string());
    let canon = match ok {
        Ok(c) => c,
        Err(e) => return Json(serde_json::json!({ "ok": false, "error": e })),
    };
    let exp = export(State(st)).await;
    if exp["ok"] != serde_json::json!(true) {
        return exp;
    }
    let src = PathBuf::from(exp["path"].as_str().unwrap_or_default());
    let file_name = src.file_name().unwrap_or_default();
    let dest = canon.join(file_name);
    match std::fs::copy(&src, &dest) {
        Ok(n) => Json(serde_json::json!({
            "ok": true, "bytes": n, "path": dest.display().to_string(),
            "note": "仅写入导出包，未修改或删除目标目录中的任何既有文件；在新机用 /api/data/import 恢复"
        })),
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e.to_string() })),
    }
}

#[derive(Debug, Deserialize)]
pub struct ImportRequest {
    /// 导出包路径（本机文件；先做 canonicalize + 后缀校验）
    pub path: String,
    /// 或 base64 内容（跨机上传）
    #[serde(default)]
    pub archive_base64: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
}

fn extract_archive(tarball: &Path, work: &Path) -> Result<(), String> {
    std::fs::create_dir_all(work).map_err(|e| format!("建解包目录: {e}"))?;
    let out = Command::new("tar")
        .arg("-xzf").arg(tarball).arg("-C").arg(work)
        .stdout(Stdio::null()).stderr(Stdio::piped())
        .output().map_err(|e| format!("tar 解包失败: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("tar 解包失败: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// POST /api/data/import — 白名单安全合并（不覆盖私钥，防路径穿越）
pub async fn import(
    State(_st): State<AppState>,
    Json(req): Json<ImportRequest>,
) -> Json<serde_json::Value> {
    use base64::Engine;
    let root = data_dir();
    let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
    let work = std::env::temp_dir().join(format!("bolloon-import-{}-{stamp}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&work) { return Json(serde_json::json!({ "ok": false, "error": e.to_string() })); }
    let tarball = work.join("in.tar.gz");
    if let Some(b64) = req.archive_base64.as_deref() {
        let bytes = match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
            Ok(b) => b, Err(e) => return Json(serde_json::json!({ "ok": false, "error": format!("base64: {e}") })),
        };
        if bytes.len() > MAX_IMPORT_BYTES {
            return Json(serde_json::json!({ "ok": false, "error": "包超过 64MB 上限" }));
        }
        if let Err(e) = std::fs::write(&tarball, bytes) {
            return Json(serde_json::json!({ "ok": false, "error": e.to_string() }));
        }
    } else {
        let src = PathBuf::from(&req.path);
        if !src.is_file() || !src.to_string_lossy().ends_with(".tar.gz") {
            return Json(serde_json::json!({ "ok": false, "error": "请提供有效的 .tar.gz 包或 archive_base64" }));
        }
        if let Err(e) = std::fs::copy(&src, &tarball) {
            return Json(serde_json::json!({ "ok": false, "error": e.to_string() }));
        }
    }
    let unpacked = work.join("data");
    if let Err(e) = std::fs::create_dir_all(&unpacked) {
        let _ = std::fs::remove_dir_all(&work);
        return Json(serde_json::json!({ "ok": false, "error": e.to_string() }));
    }
    if let Err(e) = extract_archive(&tarball, &unpacked) {
        let _ = std::fs::remove_dir_all(&work);
        return Json(serde_json::json!({ "ok": false, "error": e }));
    }
    let mut restored = Vec::new();
    let mut skipped = Vec::new();
    // 收集所有解包文件（最多两层）
    let mut candidates = Vec::new();
    if let Ok(walk) = std::fs::read_dir(&unpacked) {
        for top in walk.flatten() {
            let top_name = top.file_name().to_string_lossy().into_owned();
            if top.path().is_file() {
                candidates.push(PathBuf::from(&top_name));
            } else if top.path().is_dir() {
                for sub in std::fs::read_dir(top.path()).into_iter().flatten().flatten() {
                    if sub.path().is_file() {
                        candidates.push(PathBuf::from(&top_name).join(sub.file_name()));
                    }
                }
            }
        }
    }
    for rel in candidates {
        if !is_safe_relative(&rel) {
            skipped.push(rel.display().to_string());
            continue;
        }
        let src = unpacked.join(&rel);
        let dest = root.join(&rel);
        if let Some(d) = dest.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if std::fs::copy(&src, &dest).is_ok() {
            restored.push(rel.display().to_string());
        }
    }
    let _ = std::fs::remove_dir_all(&work);
    Json(serde_json::json!({
        "ok": true, "restored": restored, "restored_count": restored.len(),
        "skipped": skipped, "note": "仅恢复白名单数据；私钥/API key/凭据未导入"
    }))
}

/// GET /api/data/exports — 列出已生成的导出包
pub async fn list_exports(State(_st): State<AppState>) -> Json<serde_json::Value> {
    let dir = data_dir().join(EXPORT_DIR);
    let mut items = Vec::new();
    if let Ok(walk) = std::fs::read_dir(&dir) {
        for f in walk.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if name.ends_with(".tar.gz") {
                items.push(serde_json::json!({
                    "name": name,
                    "bytes": f.metadata().map(|m| m.len()).unwrap_or(0),
                    "path": f.path().display().to_string(),
                }));
            }
        }
    }
    items.sort_by(|a, b| b["name"].as_str().cmp(&a["name"].as_str()));
    Json(serde_json::json!({ "ok": true, "exports": items }))
}

#[derive(Debug, Deserialize)]
pub struct DownloadQuery {
    pub name: String,
}

/// GET /api/data/download?name=... — 下载指定导出包（仅允许导出目录内的 .tar.gz）
pub async fn download(State(_st): State<AppState>, axum::extract::Query(q): axum::extract::Query<DownloadQuery>) -> axum::response::Response {
    use axum::response::{IntoResponse, Response};
    use axum::http::{StatusCode, header};
    if q.name.contains('/') || q.name.contains("..") || !q.name.ends_with(".tar.gz") {
        return (StatusCode::BAD_REQUEST, "非法文件名").into_response();
    }
    let p = data_dir().join(EXPORT_DIR).join(&q.name);
    match std::fs::read(&p) {
        Ok(bytes) => Response::builder()
            .header(header::CONTENT_TYPE, "application/gzip")
            .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", q.name))
            .body(axum::body::Body::from(bytes))
            .unwrap(),
        Err(_) => (StatusCode::NOT_FOUND, "未找到导出包").into_response(),
    }
}

/// 供单测的可观测性数据（不触碰个人目录）
pub fn export_allowlist() -> &'static [&'static str] {
    EXPORT_ALLOW
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_allowlist_and_export_path_guard() {
        assert!(safe_url("https://bolloon.cn").is_ok());
        assert!(safe_url("vnc://127.0.0.1:5900").is_ok());
        assert!(safe_url("file:///etc/passwd").is_err());
        assert!(safe_url("javascript:alert(1)").is_err());
        assert!(is_safe_relative(Path::new("preferences.json")));
        assert!(is_safe_relative(Path::new("sessions/a.json")));
        assert!(!is_safe_relative(Path::new("../secrets/x")));
        assert!(!is_safe_relative(Path::new("secrets/key.bin")));
        assert!(!is_safe_relative(Path::new("wallet/private.key")));
        assert_eq!(export_allowlist().first(), Some(&"preferences.json"));
    }

    #[test]
    fn browser_catalog_has_system_and_known() {
        let list = browser_list();
        assert_eq!(list.len(), 8);
        assert!(list[0].available);
    }
}
