//! 持久化 PTY 真链路验收（需真实 shell + Unix socket）。
//!
//! 本机可跑：`cargo test -p bolloon-cli --test pty_attach -- --ignored --nocapture`
//! CI 默认跳过（需要 $SHELL 与 Unix socket）。

#![cfg(unix)]

use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn temp_home(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "bolloon_pty_e2e_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn read_line(stream: &mut UnixStream, timeout: Duration) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let started = Instant::now();
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .ok();
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    loop {
        match reader.read_line(&mut line) {
            Ok(0) => return None,
            Ok(_) => return Some(line.trim_end().to_string()),
            Err(_) if started.elapsed() < timeout => continue,
            Err(_) => return None,
        }
    }
}

#[tokio::test]
#[ignore = "需要真实 shell 与 Unix socket; CI 跳过"]
async fn two_clients_attach_and_survive_restart() {
    let bin = env!("CARGO_BIN_EXE_bolloon");
    let home = temp_home("attach");
    let home_str = home.to_string_lossy().to_string();

    // 1) 起 daemon（id=77, shell=/bin/sh）
    let mut daemon = Command::new(bin)
        .args(["pty", "daemon", "--id", "77", "--shell", "/bin/sh"])
        .env("BOLLOON_HOME", &home_str)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon");

    // BolloonHome::resolve() 读 BOLLOON_HOME, root = <base>/rust
    let sock = home.join("rust/pty/77.sock");
    let meta = home.join("rust/pty/77.json");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() || !meta.exists() {
        if Instant::now() >= deadline {
            let out = daemon.wait_with_output().ok();
            panic!(
                "daemon 没起来: stdout={:?} stderr={:?}",
                out.as_ref().map(|o| String::from_utf8_lossy(&o.stdout).to_string()),
                out.as_ref().map(|o| String::from_utf8_lossy(&o.stderr).to_string())
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // 2) 两个客户端 attach
    let mut c1 = UnixStream::connect(&sock).expect("client 1 connect");
    let mut c2 = UnixStream::connect(&sock).expect("client 2 connect");
    std::thread::sleep(Duration::from_millis(300));

    // 3) c1 输入 echo → 两个客户端都应看到
    use std::io::Write;
    c1.write_all(b"echo PTY_E2E_MARKER\n").unwrap();
    c1.flush().unwrap();

    let ok1 = read_line(&mut c1, Duration::from_secs(5))
        .map(|l| l.contains("PTY_E2E_MARKER"))
        .unwrap_or(false);
    let ok2 = read_line(&mut c2, Duration::from_secs(5))
        .map(|l| l.contains("PTY_E2E_MARKER"))
        .unwrap_or(false);
    assert!(ok1, "c1 没看到自己的输出");
    assert!(ok2, "c2 没看到广播的输出（多端 attach 失效）");

    // 4) 断开 c1，c2 仍在；重连 c3 应回放历史
    drop(c1);
    std::thread::sleep(Duration::from_millis(200));
    let mut c3 = UnixStream::connect(&sock).expect("client 3 reconnect");
    let replay = read_line(&mut c3, Duration::from_secs(5)).unwrap_or_default();
    assert!(
        replay.contains("PTY_E2E_MARKER") || replay.contains("已丢弃"),
        "重连应回放历史: {replay:?}"
    );

    // 5) pty-kill 真杀进程
    let out = Command::new(bin)
        .args(["pty", "kill", "--id", "77"])
        .env("BOLLOON_HOME", &home_str)
        .output()
        .expect("run pty-kill");
    assert!(out.status.success(), "pty-kill 失败: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!sock.exists(), "socket 应被清理");
    assert!(!meta.exists(), "meta 应被清理");

    let _ = daemon.kill();
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
#[ignore = "需要真实 shell"]
async fn pty_list_shows_live_session() {
    let bin = env!("CARGO_BIN_EXE_bolloon");
    let home = temp_home("list");
    let home_str = home.to_string_lossy().to_string();

    let mut daemon = Command::new(bin)
        .args(["pty", "daemon", "--id", "88", "--shell", "/bin/sh"])
        .env("BOLLOON_HOME", &home_str)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let meta = home.join("rust/pty/88.json");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !meta.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(100));
    }

    let out = Command::new(bin)
        .args(["pty", "list"])
        .env("BOLLOON_HOME", &home_str)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("终端88"), "pty-list 应列出会话: {text}");

    let _ = daemon.kill();
    let _ = std::fs::remove_dir_all(&home);
}
