//! 持久化 PTY daemon：会话在 TUI 退出后继续存活，重开可 attach。
//!
//! 多端同时 attach（tmux 语义）：
//! - 所有客户端的按键直接写 PTY（无仲裁，先到先服务）
//! - 输出广播给所有客户端
//! - 最近 5000 行 ring buffer 供新客户端回放
//!
//! 平台：Unix socket + portable-pty（macOS/Linux）；Windows 不支持（如实标注）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 会话元数据（落盘 JSON, 0600）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: u32,
    pub shell: String,
    pub pid: u32,
    pub created_ms: i64,
}

/// 输出环形缓冲（上限 5000 行，超出丢弃最旧）
#[derive(Debug, Clone)]
pub struct RingBuf {
    lines: VecDeque<String>,
    cap: usize,
    dropped: usize,
}

impl RingBuf {
    pub fn new(cap: usize) -> Self {
        Self {
            lines: VecDeque::with_capacity(cap.min(10_000)),
            cap: cap.max(1),
            dropped: 0,
        }
    }

    pub fn push(&mut self, line: String) {
        if self.lines.len() >= self.cap {
            self.lines.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.lines.push_back(line);
    }

    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.lines.iter().cloned().collect();
        if self.dropped > 0 {
            out.insert(0, format!("…(已丢弃 {} 行)", self.dropped));
        }
        out
    }

    #[allow(dead_code)] // 测试断言用
    pub fn dropped(&self) -> usize {
        self.dropped
    }
}

/// 多客户端 hub（纯逻辑，不碰 socket）：新增客户端先回放 ring，之后广播
#[derive(Debug)]
pub struct Hub {
    ring: RingBuf,
    clients: Vec<tokio::sync::mpsc::UnboundedSender<String>>,
}

impl Hub {
    pub fn new(cap: usize) -> Self {
        Self {
            ring: RingBuf::new(cap),
            clients: Vec::new(),
        }
    }

    /// 测试用：预置历史
    #[allow(dead_code)]
    pub fn seed(&mut self, lines: Vec<String>) {
        for l in lines {
            self.ring.push(l);
        }
    }

    /// 新客户端 attach：返回已注入历史回放的 receiver
    pub fn attach(&mut self) -> tokio::sync::mpsc::UnboundedReceiver<String> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for line in self.ring.lines() {
            let _ = tx.send(line);
        }
        self.clients.push(tx);
        rx
    }

    /// 广播一行：先入 ring，再 fan-out 给所有客户端
    pub fn broadcast(&mut self, line: String) {
        self.ring.push(line.clone());
        self.clients.retain(|tx| tx.send(line.clone()).is_ok());
    }

    #[allow(dead_code)] // 测试断言用
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }
}

/// 会话目录 `<home>/pty/`
pub fn pty_dir(home_root: &Path) -> PathBuf {
    home_root.join("pty")
}

/// Unix socket 路径有 SUN_LEN (~104B) 限制；home 路径长时改放 /tmp/bolloon-pty。
pub fn socket_path(dir: &Path, id: u32) -> PathBuf {
    let preferred = dir.join(format!("{id}.sock"));
    if preferred.as_os_str().len() <= 100 {
        return preferred;
    }
    // 用 home 路径哈希做文件名，避免不同用户的会话串号
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    dir.hash(&mut h);
    let hash = h.finish();
    PathBuf::from(format!("/tmp/bolloon-pty/{hash:x}-{id}.sock"))
}

fn meta_path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{id}.json"))
}

/// 列存活会话（读 meta JSON, 坏文件跳过并如实记录）
pub fn list_sessions(home_root: &Path) -> Vec<SessionMeta> {
    let dir = pty_dir(home_root);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return vec![];
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        match std::fs::read_to_string(&p) {
            Ok(s) => match serde_json::from_str::<SessionMeta>(&s) {
                Ok(m) => out.push(m),
                Err(_) => eprintln!("会话元数据损坏: {}", p.display()),
            },
            Err(e) => eprintln!("读会话元数据失败 {}: {e}", p.display()),
        }
    }
    out.sort_by_key(|m| m.id);
    out
}

/// 杀会话：向 pid 发 SIGTERM，清理 socket 与 meta
pub fn kill_session(home_root: &Path, id: u32) -> Result<(), String> {
    let dir = pty_dir(home_root);
    let meta = meta_path(&dir, id);
    let text = std::fs::read_to_string(&meta).map_err(|e| format!("会话 {id} 不存在: {e}"))?;
    let m: SessionMeta = serde_json::from_str(&text).map_err(|e| format!("元数据损坏: {e}"))?;

    #[cfg(unix)]
    {
        // 用 kill(2) 而不是 shell, 避免注入
        let rc = unsafe { libc::kill(m.pid as libc::pid_t, libc::SIGTERM) };
        if rc != 0 {
            return Err(format!(
                "杀会话 {id} 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = m.pid;

    let _ = std::fs::remove_file(socket_path(&dir, id));
    let _ = std::fs::remove_file(meta);
    Ok(())
}

/// 启动 daemon（前台运行；TUI 以 detached 子进程方式 spawn）。
#[cfg(unix)]
pub async fn serve(
    home: &bolloon_agent::home::BolloonHome,
    id: u32,
    shell: Option<&str>,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    let dir = pty_dir(home.root());
    std::fs::create_dir_all(&dir).map_err(|e| format!("建 pty 目录失败: {e}"))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("设 pty 目录权限失败: {e}"))?;

    let sock = socket_path(&dir, id);
    let meta = meta_path(&dir, id);
    if let Some(parent) = sock.parent() {
        let _ = std::fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if sock.exists() {
        return Err(format!("会话 {id} 的 socket 已存在（可能在运行）"));
    }
    let _ = std::fs::remove_file(&sock);

    let shell = shell
        .map(str::to_string)
        .or_else(|| std::env::var("SHELL").ok())
        .unwrap_or_else(|| "/bin/sh".into());

    // 起 shell 子进程（PTY 主端留在 daemon）
    let master = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("开 PTY 失败: {e}"))?;
    let child = master
        .slave
        .spawn_command(portable_pty::CommandBuilder::new(&shell))
        .map_err(|e| format!("启动 shell 失败: {e}"))?;

    std::fs::write(
        &meta,
        serde_json::to_string_pretty(&SessionMeta {
            id,
            shell: shell.clone(),
            pid: child.process_id().unwrap_or(0),
            created_ms: chrono::Utc::now().timestamp_millis(),
        })
        .map_err(|e| format!("序列化元数据失败: {e}"))?,
    )
    .map_err(|e| format!("写元数据失败: {e}"))?;
    std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("设元数据权限失败: {e}"))?;

    let listener = UnixListener::bind(&sock).map_err(|e| format!("监听 socket 失败: {e}"))?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("设 socket 权限失败: {e}"))?;

    let mut hub = Hub::new(5000);
    let reader = master
        .master
        .try_clone_reader()
        .map_err(|e| format!("克隆 PTY reader 失败: {e}"))?;
    let writer = master
        .master
        .take_writer()
        .map_err(|e| format!("取 PTY writer 失败: {e}"))?;
    let writer = std::sync::Arc::new(std::sync::Mutex::new(writer));

    // PTY 输出 → ring + 广播（阻塞读放 spawn_blocking）
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::task::spawn_blocking(move || {
        let mut reader = reader;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if out_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // daemon 常驻：退出由外部 `bolloon pty-kill` 发 SIGTERM 完成
    // （进程退出后 socket/meta 残留由下次 attach 检测并提示）。
    let _child_guard = child;
    loop {
        tokio::select! {
            Some(bytes) = out_rx.recv() => {
                let text = String::from_utf8_lossy(&bytes).to_string();
                for line in text.split_inclusive('\n') {
                    hub.broadcast(line.trim_end_matches('\n').to_string());
                }
            }
            accept = listener.accept() => {
                let (mut stream, _) = accept.map_err(|e| format!("accept 失败: {e}"))?;
                let mut rx = hub.attach();
                let w = writer.clone();
                let mut client_buf = [0u8; 4096];
                tokio::spawn(async move {
                    // 先回放历史, 再实时转发
                    loop {
                        tokio::select! {
                            Some(line) = rx.recv() => {
                                let mut line = line;
                                line.push('\n');
                                if stream.write_all(line.as_bytes()).await.is_err() { break; }
                            }
                            n = stream.read(&mut client_buf) => {
                                match n {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        // 客户端输入写 PTY（tmux 语义：无仲裁，先到先服务）
                                        let mut w = w.lock().unwrap_or_else(|e| e.into_inner());
                                        use std::io::Write;
                                        if w.write_all(&client_buf[..n]).is_err() { break; }
                                        let _ = w.flush();
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                });
            }
        }
    }
}

#[cfg(not(unix))]
pub async fn serve(
    _home: &bolloon_agent::home::BolloonHome,
    _id: u32,
    _shell: Option<&str>,
) -> Result<(), String> {
    Err("持久化终端仅支持 macOS/Linux (Windows named pipe 未实现)".into())
}

/// 在 TUI 内阻塞 attach：raw mode 下键盘 → socket，socket → 屏幕，Ctrl+W 断开。
/// 会话本身留在 daemon 里继续运行。
#[cfg(unix)]
pub fn attach_blocking(sock: &std::path::Path) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(sock).map_err(|e| format!("连接终端失败: {e}"))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_millis(100)))
        .ok();

    let _raw = bolloon_tui::input::hold_raw_mode();
    println!("\x1b[2J\x1b[H\x1b[36m已 attach 本地终端 · Ctrl+W 断开（会话保留）\x1b[0m\r\n");

    let mut kb_buf = [0u8; 1];
    loop {
        // 键盘 → socket（Ctrl+W = 0x17 断开）
        match std::io::stdin().read(&mut kb_buf) {
            Ok(0) => break,
            Ok(_) if kb_buf[0] == 0x17 => break,
            Ok(_) => {
                if stream.write_all(&kb_buf).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
            Err(_) => {}
        }
        // socket → 屏幕（非阻塞）
        let mut out = [0u8; 4096];
        match stream.read(&mut out) {
            Ok(0) => break,
            Ok(n) => {
                print!("{}", String::from_utf8_lossy(&out[..n]));
                let _ = std::io::stdout().flush();
            }
            Err(_) => {}
        }
    }
    println!("\r\n\x1b[36m已断开（终端会话仍在后台）\x1b[0m");
    Ok(())
}

#[cfg(not(unix))]
pub fn attach_blocking(_sock: &std::path::Path) -> Result<(), String> {
    Err("终端 attach 仅支持 macOS/Linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_meta_roundtrip() {
        let m = SessionMeta {
            id: 1,
            shell: "zsh".into(),
            pid: 1234,
            created_ms: 0,
        };
        let j = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<SessionMeta>(&j).unwrap().id, 1);
    }

    #[test]
    fn ring_buffer_caps_at_5000() {
        let mut r = RingBuf::new(5000);
        for i in 0..6000 {
            r.push(format!("line {i}"));
        }
        assert_eq!(r.lines().len(), 5001, "5000 行 + 1 条丢弃标记");
        assert_eq!(r.dropped(), 1000);
        assert!(r.lines()[0].contains("已丢弃 1000 行"));
        assert!(r.lines().last().unwrap().contains("5999"));
    }

    #[tokio::test]
    async fn attach_replays_ring_then_streams() {
        let mut hub = Hub::new(100);
        hub.seed(vec!["历史1".into(), "历史2".into()]);
        let mut c2 = hub.attach();
        hub.broadcast("新输出".into());

        let mut got = Vec::new();
        while let Ok(line) = c2.try_recv() {
            got.push(line);
        }
        assert_eq!(got, vec!["历史1", "历史2", "新输出"]);
        assert_eq!(hub.client_count(), 1);
    }

    #[tokio::test]
    async fn broadcast_reaches_all_clients() {
        let mut hub = Hub::new(10);
        let mut c1 = hub.attach();
        let mut c2 = hub.attach();
        hub.broadcast("hello".into());
        assert_eq!(c1.try_recv().unwrap(), "hello");
        assert_eq!(c2.try_recv().unwrap(), "hello");
    }

    #[test]
    fn list_sessions_empty_and_corrupt() {
        let dir = std::env::temp_dir().join(format!(
            "bolloon_pty_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(pty_dir(&dir)).unwrap();
        assert!(list_sessions(&dir).is_empty());

        std::fs::write(pty_dir(&dir).join("99.json"), "bad json").unwrap();
        assert!(list_sessions(&dir).is_empty(), "坏元数据不当成会话");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
