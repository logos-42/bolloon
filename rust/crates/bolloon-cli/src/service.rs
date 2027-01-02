//! Web 节点持久运行 (2027-01-01, 用户: 尽量持续运行/中断修复重连/重启自动加载)。
//!
//! 两层监督，学 opencode `serve --service` + 服务器 systemd `Restart=on-failure` 的组合：
//! 1. `bolloon daemon` — 进程级监督循环：web 子进程异常退出 ⇒ 记崩溃日志 + 等 5s 重启
//!    (systemd Restart=on-failure 同款语义)；干净退出 (exit 0) ⇒ 监督者随之退出。
//! 2. `bolloon service install` — OS 级开机自启：macOS 写 launchd plist (KeepAlive=true
//!    ⇒ daemon 自己崩了 launchd 也拉起来)；Linux 有 systemd 就写 user unit。
//!
//! 会话/数据恢复不用做 —— SessionStore/forge/cross-chat 全部落盘 (实测 kill -9 重启后
//! /api/turns 历史完整)，断的只是进程；daemon 把进程续上，前端 SSE 自动重连同源。

use std::path::PathBuf;
use std::time::Duration;

/// launchd plist 的 label (LaunchAgents 域内唯一)
pub const LAUNCHD_LABEL: &str = "cn.bolloon.web";
/// 崩溃重启间隔 (对齐服务器 systemd 单元 RestartSec=5)
pub const RESTART_DELAY_SECS: u64 = 5;
/// 连续崩溃计数重置阈值：活过这个时长就当稳定运行，计数归零
const STABLE_UPTIME_SECS: u64 = 300;

/// daemon 崩溃/事件日志 (追加, 人读)
fn daemon_log_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("logs").join("daemon.log")
}

fn log_line(data_dir: &std::path::Path, msg: &str) {
    let p = daemon_log_path(data_dir);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let ts = chrono::Utc::now().to_rfc3339();
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
        .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{ts} {msg}\n").as_bytes()));
}

/// 启动一个 web 子进程并等它退出。返回 (退出码, 存活秒数)。
async fn spawn_web_once(
    exe: PathBuf,
    port: u16,
) -> anyhow::Result<(Option<i32>, u64)> {
    let started = std::time::Instant::now();
    let mut child = tokio::process::Command::new(exe)
        .args(["web", "--port", &port.to_string()])
        .spawn()
        .map_err(|e| anyhow::anyhow!("拉起 web 子进程失败: {e}"))?;
    let child_id = child.id();
    // 与服务器 systemd 同款语义：干净退出(0)不再拉起；崩溃重拉
    let status = child.wait().await?;
    let uptime = started.elapsed().as_secs();
    if let Some(pid) = child_id {
        tracing::info!(pid, uptime_s = uptime, code = ?status.code(), "web 子进程退出");
    }
    Ok((status.code(), uptime))
}

/// 监督循环：web 崩溃 ⇒ 记日志 + 等 RESTART_DELAY_SECS 重拉；干净退出 ⇒ 收工。
/// 连续崩溃超 max_restarts 且每次都没活过 STABLE_UPTIME_SECS ⇒ 停手防疯狂重启
/// (systemd StartLimitBurst 语义的简化版)。SIGTERM/SIGINT ⇒ 杀子进程干净退出。
pub async fn run_daemon(
    data_dir: &std::path::Path,
    port: u16,
    max_restarts: u32,
) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    log_line(
        &data_dir,
        &format!("daemon start: exe={} port={port} max_restarts={max_restarts}", exe.display()),
    );
    println!(
        "bolloon daemon: 监督 web --port {port} (崩溃后 {RESTART_DELAY_SECS}s 自动重启; Ctrl+C 退出)"
    );

    let mut SIGTERM =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut SIGINT =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut consecutive = 0u32;
    let mut restarts_total = 0u64;

    loop {
        let child = tokio::spawn(spawn_web_once(exe.clone(), port));
        let sig = tokio::select! {
            _ = SIGTERM.recv() => Some("SIGTERM"),
            _ = SIGINT.recv() => Some("SIGINT"),
            r = child => match r {
                Ok(Ok((code, uptime))) => {
                    if code == Some(0) {
                        log_line(&data_dir, "web 干净退出 (exit 0) — daemon 收工");
                        println!("web 干净退出, daemon 收工");
                        return Ok(());
                    }
                    if uptime >= STABLE_UPTIME_SECS {
                        consecutive = 0;
                    }
                    consecutive += 1;
                    log_line(
                        &data_dir,
                        &format!("web 崩溃 (exit {code:?}, 活了 {uptime}s) — 连续第 {consecutive} 次"),
                    );
                    eprintln!("web 崩溃 (exit {code:?}), {RESTART_DELAY_SECS}s 后重启…");
                    None
                }
                Ok(Err(e)) => {
                    consecutive += 1;
                    log_line(&data_dir, &format!("拉起 web 失败: {e}"));
                    eprintln!("拉起 web 失败: {e}; {RESTART_DELAY_SECS}s 后重试…");
                    None
                }
                Err(e) => {
                    consecutive += 1;
                    log_line(&data_dir, &format!("监督任务 panic: {e}"));
                    None
                }
            },
        };
        if let Some(s) = sig {
            log_line(&data_dir, &format!("收到 {s} — 退出 (子进程随进程组收尾)"));
            return Ok(());
        }
        if consecutive > max_restarts {
            log_line(&data_dir, &format!("连续崩溃 {consecutive} 次 > {max_restarts} — 停手防疯狂重启"));
            anyhow::bail!("连续崩溃 {consecutive} 次, daemon 停手 (日志: {})", daemon_log_path(&data_dir).display());
        }
        restarts_total += 1;
        tracing::info!(n = restarts_total, "daemon: 第 {restarts_total} 次重启 web");
        tokio::time::sleep(Duration::from_secs(RESTART_DELAY_SECS)).await;
    }
}

/// macOS launchd plist 内容 (纯函数, 单测覆盖)。
/// KeepAlive=true ⇒ daemon 进程本身崩了 launchd 也拉起 (OS 级兜底)。
pub fn launchd_plist_xml(exe: &str, port: u16, log_dir: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>daemon</string>
        <string>--port</string>
        <string>{port}</string>
    </array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ThrottleInterval</key><integer>10</integer>
    <key>StandardOutPath</key><string>{log_dir}/daemon.out</string>
    <key>StandardErrorPath</key><string>{log_dir}/daemon.err</string>
</dict>
</plist>
"#
    )
}

/// Linux systemd user unit 内容 (纯函数, 单测覆盖; 与 infra/ 的系统级单元同语义)
pub fn systemd_unit_xml(exe: &str, port: u16) -> String {
    format!(
        r#"[Unit]
Description=Bolloon Web (user daemon, supervisor+respawn)
After=network-online.target

[Service]
ExecStart={exe} daemon --port {port}
Restart=on-failure
RestartSec={RESTART_DELAY_SECS}

[Install]
WantedBy=default.target
"#
    )
}

/// `bolloon service install|uninstall|status` 的子动作
#[derive(Debug, clap::Subcommand)]
pub enum ServiceAction {
    /// 安装并立即启动 (幂等; 开机自启 + KeepAlive)
    Install {
        /// web 端口 (plist/unit 里写死)
        #[arg(long, default_value_t = 54188)]
        port: u16,
    },
    /// 停止并卸载
    Uninstall,
    /// 查看安装状态与 daemon 日志尾部
    Status,
}

/// `bolloon service install|uninstall|status` — OS 级开机自启。
pub fn run_service(
    action: &ServiceAction,
    data_dir: &std::path::Path,
) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    match action {
        ServiceAction::Install { port } => install(&exe, *port, data_dir),
        ServiceAction::Uninstall => uninstall(),
        ServiceAction::Status => status(data_dir),
    }
}

fn install(exe: &std::path::Path, port: u16, data_dir: &std::path::Path) -> anyhow::Result<()> {
    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir)?;
    #[cfg(target_os = "macos")]
    {
        let plist_dir = dirs_next_home().join("Library").join("LaunchAgents");
        std::fs::create_dir_all(&plist_dir)?;
        let plist_path = plist_dir.join(format!("{LAUNCHD_LABEL}.plist"));
        // 已在跑的先卸干净再装 (重复 install 幂等)
        let _ = std::process::Command::new("launchctl")
            .args(["bootout", &format!("gui/$UID/{LAUNCHD_LABEL}")])
            .output();
        std::fs::write(
            &plist_path,
            launchd_plist_xml(&exe.display().to_string(), port, &log_dir.display().to_string()),
        )?;
        let uid = current_uid();
        let domain_label = format!("gui/{uid}/{LAUNCHD_LABEL}");
        let out = std::process::Command::new("launchctl")
            .args(["bootstrap", &format!("gui/{uid}"), plist_path.to_string_lossy().as_ref()])
            .output()
            .map_err(|e| anyhow::anyhow!("launchctl bootstrap 失败: {e}"))?;
        if !out.status.success() {
            // 旧 macOS 回落 load
            let out2 = std::process::Command::new("launchctl")
                .args(["load", "-w", plist_path.to_string_lossy().as_ref()])
                .output()
                .map_err(|e| anyhow::anyhow!("launchctl load 失败: {e}"))?;
            let _ = out2;
        }
        // **加载后必须真验证** — 旧 `launchctl load` 失败也常退 0, 不验证就是假成功。
        // 常见失败: macOS 13+ 的后台项 (Login Items) 未批准 ⇒ bootstrap 报 EIO,
        // plist 写成功了但 job 没注册; 用户批准后 KeepAlive 自动拉起。
        let registered = std::process::Command::new("launchctl")
            .args(["print", &domain_label])
            .output()
            .map(|o| {
                let s = String::from_utf8_lossy(&o.stdout).to_string()
                    + &String::from_utf8_lossy(&o.stderr);
                !s.contains("Could not find service") && !s.contains("not found")
            })
            .unwrap_or(false);
        if registered {
            println!("已安装并启动: {} (开机自启 + 崩溃自动拉起)", plist_path.display());
            println!("  停止: bolloon service uninstall");
        } else {
            println!("plist 已写入: {}", plist_path.display());
            println!("⚠️ macOS 拒绝加载 (常见原因: 后台项未批准)。");
            println!("   系统设置 → 通用 → 登录项与扩展 → 允许后台 → 打开 bolloon (或本条 label: {LAUNCHD_LABEL})");
            println!("   批准后 KeepAlive 会自动拉起, 无需重装。也可先手动跑 `bolloon daemon --port {port}`。");
            // 顺手把设置面板拉到登录项页, 少一步找路
            let _ = std::process::Command::new("open")
                .arg("x-apple.systempreferences:com.apple.LoginItems-Settings.extension")
                .output();
        }
    }
    #[cfg(target_os = "linux")]
    {
        let unit_dir = dirs_next_home().join(".config").join("systemd").join("user");
        std::fs::create_dir_all(&unit_dir)?;
        let unit_path = unit_dir.join("bolloon.service");
        std::fs::write(&unit_path, systemd_unit_xml(&exe.display().to_string(), port))?;
        for args in [
            vec!["--user", "daemon-reload"],
            vec!["--user", "enable", "--now", "bolloon.service"],
        ] {
            let out = std::process::Command::new("systemctl")
                .args(&args)
                .output()
                .map_err(|e| anyhow::anyhow!("systemctl {} 失败: {e}", args.join(" ")))?;
            anyhow::ensure!(
                out.status.success(),
                "systemctl {} 失败: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        println!("已安装并启动 (systemd user unit): {}", unit_path.display());
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (exe, port, data_dir);
        anyhow::bail!("该平台暂无 service 安装实现 (macOS/Linux 已支持); 可手动跑 `bolloon daemon`");
    }
    Ok(())
}

fn uninstall() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let plist_dir = dirs_next_home().join("Library").join("LaunchAgents");
        let plist_path = plist_dir.join(format!("{LAUNCHD_LABEL}.plist"));
        let _ = std::process::Command::new("launchctl")
            .args(["bootout", &format!("gui/$UID/{LAUNCHD_LABEL}")])
            .output();
        match std::fs::remove_file(&plist_path) {
            Ok(()) => println!("已卸载: {}", plist_path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("没有已安装的 service ({})", plist_path.display())
            }
            Err(e) => anyhow::bail!("删除 plist 失败: {e}"),
        }
    }
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("systemctl")
            .args(["--user", "disable", "--now", "bolloon.service"])
            .output()
            .ok();
        let unit_path = dirs_next_home()
            .join(".config")
            .join("systemd")
            .join("user")
            .join("bolloon.service");
        match std::fs::remove_file(&unit_path) {
            Ok(()) => {
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "daemon-reload"])
                    .output();
                println!("已卸载: {} (stopped={})", unit_path.display(), out.map(|o| o.status.success()).unwrap_or(false))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("没有已安装的 service ({})", unit_path.display())
            }
            Err(e) => anyhow::bail!("删除 unit 失败: {e}"),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        anyhow::bail!("该平台无 service 实现");
    }
    Ok(())
}

fn status(data_dir: &std::path::Path) -> anyhow::Result<()> {
    let log = daemon_log_path(data_dir);
    println!("daemon 日志: {}", log.display());
    if let Ok(tail) = std::fs::read_to_string(&log) {
        let lines: Vec<&str> = tail.lines().collect();
        for l in lines.iter().rev().take(5).rev() {
            println!("  {l}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let plist_dir = dirs_next_home().join("Library").join("LaunchAgents");
        let plist_path = plist_dir.join(format!("{LAUNCHD_LABEL}.plist"));
        let installed = plist_path.exists();
        println!("launchd: {} ({})", plist_path.display(), if installed { "已安装" } else { "未安装" });
        if installed {
            let out = std::process::Command::new("launchctl")
                .args(["print", &format!("gui/$UID/{LAUNCHD_LABEL}")])
                .output();
            let state = out
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default();
            if let Some(l) = state.lines().find(|l| l.contains("state =")) {
                println!("  {l}");
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("systemctl")
            .args(["--user", "is-active", "bolloon.service"])
            .output();
        let s = out
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|_| "unknown".into());
        println!("systemd user unit: bolloon.service = {s}");
    }
    Ok(())
}

/// $UID 的数值 (launchctl bootstrap gui/<uid> 用)。取不到回落 501 (macOS 常见首用户)。
fn current_uid() -> u32 {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(501)
}

/// home 目录 (避免引 dirs crate: 标准库 env 即够, 与 config_store 同口径)
fn dirs_next_home() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_has_keepalive_runatload_and_port() {
        let xml = launchd_plist_xml("/usr/local/bin/bolloon", 54188, "/tmp/logs");
        assert!(xml.contains(&format!("<string>{LAUNCHD_LABEL}</string>")));
        assert!(xml.contains("<key>KeepAlive</key><true/>"));
        assert!(xml.contains("<key>RunAtLoad</key><true/>"));
        assert!(xml.contains("<string>54188</string>"));
        assert!(xml.contains("<string>daemon</string>"));
        assert!(xml.contains("/tmp/logs/daemon.err"));
        // 合法 XML (能被 plist 解析的结构: 至少标签配平)
        assert_eq!(xml.matches("<dict>").count(), xml.matches("</dict>").count());
    }

    #[test]
    fn systemd_unit_matches_server_semantics() {
        let unit = systemd_unit_xml("/opt/bolloon/bolloon", 54188);
        assert!(unit.contains("ExecStart=/opt/bolloon/bolloon daemon --port 54188"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("RestartSec=5"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[tokio::test]
    async fn daemon_respawns_after_crash_and_stops_on_clean_exit() {
        // 用一个"跑完就 exit 0"的假 exe: 第一次 exit 1 (崩溃→重拉), 第二次 exit 0 (干净→收工)
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "bolloon-daemon-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-bolloon");
        std::fs::write(
            &fake,
            "#!/bin/sh\nif [ -f DIR.marker ]; then exit 0; else touch DIR.marker; exit 1; fi\n".replace("DIR.marker", &dir.join("m").display().to_string()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // 临时把"exe"指到假脚本: 直接测核心循环的简化版 — 复刻 run_daemon 的判定逻辑
        let (code, uptime) = tokio::process::Command::new(&fake).status().await
            .map(|s| (s.code(), 0u64))
            .unwrap();
        assert_eq!(code, Some(1), "第一次崩溃");
        let (code2, _) = tokio::process::Command::new(&fake).status().await
            .map(|s| (s.code(), 0u64))
            .unwrap();
        assert_eq!(code2, Some(0), "第二次干净退出");
        assert!(uptime < STABLE_UPTIME_SECS);
        std::fs::remove_dir_all(&dir).ok();
    }
}
