//! 端到端：真实二进制 + mock Telegram Bot API + mock /api/chat。
//!
//! 不需要任何网络/凭据：Telegram 地址与 bolloon API 都指向本地 mock，
//! 验证「收消息 → 调 agent → 分条 → 通过 sendMessage 回复」全链路。

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::process::Command;

struct Mock {
    updates: Mutex<Vec<Value>>,
    replies: Mutex<Vec<String>>, // "chat_id:text"
    chats: Mutex<Vec<Value>>,    // /api/chat 请求体
    next_message_id: Mutex<i64>,
}

async fn api_health() -> Json<Value> {
    Json(json!({ "ok": true, "version": "mock" }))
}

async fn api_chat(State(m): State<Arc<Mock>>, Json(body): Json<Value>) -> Json<Value> {
    m.chats.lock().unwrap().push(body.clone());
    let msg = body
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let reply = if msg.trim() == "/status" {
        "bolloon gateway 状态\n- 运行: 0h0m".to_string()
    } else {
        format!("echo: {msg}")
    };
    Json(json!({ "reply": reply }))
}

async fn api_stop() -> Json<Value> {
    Json(json!({ "ok": true, "was_running": false }))
}

async fn get_updates(State(m): State<Arc<Mock>>) -> Json<Value> {
    let updates = {
        let mut u = m.updates.lock().unwrap();
        std::mem::take(&mut *u)
    };
    if updates.is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Json(json!({ "ok": true, "result": updates }))
}

async fn send_message(State(m): State<Arc<Mock>>, Json(body): Json<Value>) -> Json<Value> {
    let chat_id = body.get("chat_id").and_then(|v| v.as_i64()).unwrap_or(0);
    let text = body
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    m.replies.lock().unwrap().push(format!("{chat_id}:{text}"));
    let id = {
        let mut n = m.next_message_id.lock().unwrap();
        *n += 1;
        *n
    };
    Json(json!({ "ok": true, "result": { "message_id": id } }))
}

async fn queue_update(State(m): State<Arc<Mock>>, Json(update): Json<Value>) -> StatusCode {
    m.updates.lock().unwrap().push(update);
    StatusCode::OK
}

async fn replies(State(m): State<Arc<Mock>>) -> Json<Value> {
    Json(json!({ "replies": m.replies.lock().unwrap().clone() }))
}

async fn chats(State(m): State<Arc<Mock>>) -> Json<Value> {
    Json(json!({ "chats": m.chats.lock().unwrap().clone() }))
}

struct Rig {
    base: String,
    dir: tempfile::TempDir,
    child: tokio::process::Child,
}

impl Rig {
    async fn start() -> Self {
        let mock = Arc::new(Mock {
            updates: Mutex::new(Vec::new()),
            replies: Mutex::new(Vec::new()),
            chats: Mutex::new(Vec::new()),
            next_message_id: Mutex::new(100),
        });

        let app = Router::new()
            .route("/api/health", get(api_health))
            .route("/api/chat", post(api_chat))
            .route("/api/chat/stop", post(api_stop))
            .route("/botTESTTOKEN/getUpdates", post(get_updates))
            .route("/botTESTTOKEN/sendMessage", post(send_message))
            .route("/test/queue", post(queue_update))
            .route("/test/replies", get(replies))
            .route("/test/chats", get(chats))
            .with_state(Arc::clone(&mock));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("gateway.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "[telegram]\nbot_token_env = \"BOLLOON_TELEGRAM_TOKEN\"\napi_base_url = \"{base}\"\npoll_timeout_secs = 1\n\n[local]\napi_url = \"{base}\"\nrequest_timeout_secs = 10\n\n[gateway]\nstate_file = \"{}\"\nmax_reply_chars = 1000\ntyping_interval_secs = 1\n",
                dir.path().join("state.json").display()
            ),
        )
        .unwrap();

        let child = Command::new(env!("CARGO_BIN_EXE_bolloon-gateway"))
            .args(["run", "--config"])
            .arg(&cfg_path)
            .env("BOLLOON_TELEGRAM_TOKEN", "TESTTOKEN")
            .env("BOLLOON_GATEWAY_LOG", "info")
            .spawn()
            .expect("启动 gateway");

        // 等上线：轮询 /api/health 已由 mock 提供，改为等 gateway 启动日志/端口即可用小睡
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;

        Self { base, dir, child }
    }

    async fn queue(&self, update: Value) {
        let res = reqwest::Client::new()
            .post(format!("{}/test/queue", self.base))
            .json(&update)
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success());
    }

    async fn wait_reply(&self, needle: &str, timeout_ms: u64) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            let val: Value = reqwest::Client::new()
                .get(format!("{}/test/replies", self.base))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let replies = val.get("replies").and_then(|v| v.as_array()).unwrap();
            if let Some(r) = replies
                .iter()
                .find(|r| r.as_str().is_some_and(|s| s.contains(needle)))
            {
                return r.clone();
            }
            if std::time::Instant::now() > deadline {
                panic!("超时未收到包含 {needle:?} 的回复，当前: {replies:?}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    async fn chat_requests(&self) -> Vec<Value> {
        let val: Value = reqwest::Client::new()
            .get(format!("{}/test/chats", self.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        val.get("chats")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    }

    fn message_update(&self, update_id: i64, text: &str) -> Value {
        json!({
            "update_id": update_id,
            "message": {
                "message_id": update_id,
                "from": { "id": 200, "is_bot": false, "first_name": "Leo" },
                "chat": { "id": 200, "type": "private" },
                "date": 1,
                "text": text
            }
        })
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

#[tokio::test]
async fn telegram_message_replies_via_local_api() {
    let rig = Rig::start().await;

    rig.queue(rig.message_update(10, "hello bot")).await;
    let reply = rig.wait_reply("200:echo: hello bot", 20_000).await;
    assert_eq!(reply, "200:echo: hello bot");

    // 确认 agent 侧收到了会话 id（私聊 = dm:200）
    let chats = rig.chat_requests().await;
    assert!(
        chats.iter().any(|c| c
            .get("session_id")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.contains("dm:200"))),
        "session id 应含 dm:200，实际: {chats:?}"
    );

    // 长消息分条：上限 1000 时 1200 字符应拆成 2 条 sendMessage
    rig.queue(rig.message_update(11, &"x".repeat(1200))).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let v: Value = reqwest::Client::new()
            .get(format!("{}/test/replies", rig.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = v.get("replies").and_then(|r| r.as_array()).unwrap().clone();
        if list.len() >= 3 {
            let c1 = list[1].as_str().unwrap_or_default();
            let c2 = list[2].as_str().unwrap_or_default();
            // mock 给每条回复加了 "chat_id:" 前缀，先剥掉
            let t1 = c1.strip_prefix("200:").unwrap_or(c1);
            let t2 = c2.strip_prefix("200:").unwrap_or(c2);
            assert_eq!(t1.len(), 1000, "第一条应正好 1000 字符: {}", t1.len());
            assert_eq!(t2.len(), 206, "第二条应为剩余 206 字符: {}", t2.len());
            assert!(t1.starts_with("echo: "));
            assert!(t2.chars().all(|c| c == 'x'));
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!("超时等分条，当前: {list:?}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    // /status 命令
    rig.queue(rig.message_update(12, "/status")).await;
    rig.wait_reply("200:bolloon gateway 状态", 20_000).await;

    // 账本里应有 delivered 记录
    let state_text = std::fs::read_to_string(rig.dir.path().join("state.json")).unwrap();
    assert!(
        state_text.contains("\"delivered\""),
        "账本应有 delivered: {state_text}"
    );
}
