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
    pub fn seed(&mut self, lines: Vec<String>) {
        for l in lines {
            self.ring.push(l);
        }
    }

    /// 新客户端 attach：返回已注入历史回放的 receiver
    pub fn attach(&mut self) -> tokio::sync::mpsc::UnboundedReceiver<String> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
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

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }
}

/// 会话目录 `<home>/pty/`
pub fn pty_dir(home_root: &Path) -> PathBuf {
    home_root.join("pty")
}

fn socket_path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{id}.sock"))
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
            return Err(format!("杀会话 {id} 失败: {}", std::io::Error::last_os_error()));
        }
    }
    #[cfg(not(unix))]
    let _ = m.pid;

    let _ = std::fs::remove_file(socket_path(&dir, id));
    let _ = std::fs::remove_file(meta);
    Ok(())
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
