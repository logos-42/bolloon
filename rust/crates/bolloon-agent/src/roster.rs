//! 同机智能体名册 — 让内部智能体感知彼此 (2026-12-31)
//!
//! 修复「内部智能体无法感知彼此」:
//! - 真源: `~/.bolloon/rust/native-state.json` 的 `agents[]` + `active_agent_id`
//!   (web / CLI / TUI 同一份真源, 不新增第二种状态)。
//! - 活动面: `~/.bolloon/rust/agents-activity.jsonl` — 每个智能体每完成一回合
//!   (会话回复 / 群轮次) 追加一条 `{ts_ms, agent_id, agent_name, kind, summary}`。
//!   追加写 (O_APPEND 单行小写入, 多进程并发安全), 读取端容忍坏行。
//!
//! 三层消费, 全部只读不改语义:
//! 1. **prompt 注入**: web/CLI system prompt 尾部 append [`render_roster`]
//!    — 模型天然知道「我不是一个人在干活」。
//! 2. **工具**: `agents_roster` — 模型主动查询名册与最近活动 (只读, 默认放行)。
//! 3. **UI**: `GET /api/agents/awareness` ([`agents_awareness_json`]) —
//!    web 侧栏在场点 + 同伴动态; TUI dashboard 同伴块。
//!
//! 边界 (如实): 名册只覆盖**同机**智能体 (native-state 是单机状态);
//! 跨机感知走已有的 friends / discovery / DIAP 链路, 不在本模块重复造。

use serde::Serialize;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// 活动日志文件名 (落在 BolloonHome::resolve().root() = ~/.bolloon/rust/)
pub const ACTIVITY_FILE: &str = "agents-activity.jsonl";
/// 活动日志读取上限 (防止 prompt/工具输出被日志撑爆)
pub const ACTIVITY_TAIL_LIMIT: usize = 20;
/// 在场判定: 最近这么久有活动 = 「在线/刚动过」
pub const PRESENCE_FRESH_MS: u64 = 5 * 60 * 1000;

/// 名册里的一个智能体 (来自 native-state.json, 字段子集)
#[derive(Debug, Clone, Serialize)]
pub struct RosterAgent {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub did: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub persona: String,
    /// 是否当前智能体 (active_agent_id)
    #[serde(default)]
    pub is_current: bool,
}

/// 一条活动记录
#[derive(Debug, Clone, Serialize)]
pub struct ActivityEntry {
    pub ts_ms: u64,
    pub agent_id: String,
    #[serde(default)]
    pub agent_name: String,
    /// kind: session_reply | group_turn | group_terminate | tool | reach_out
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub summary: String,
    /// 来源会话 id (2026-12-31): 有它前端「同伴动态」才能点击跳转到那条聊天线。
    /// 群轮次/跨机等无会话来源的为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

fn state_path(home: &Path) -> PathBuf {
    home.join("native-state.json")
}

fn activity_path(home: &Path) -> PathBuf {
    home.join(ACTIVITY_FILE)
}

/// 读 native-state.json 的 agents[] + active_agent_id (文件缺失/坏 JSON → 空名册, 不 panic)
pub fn load_agents(home: &Path) -> Vec<RosterAgent> {
    let raw = match std::fs::read_to_string(state_path(home)) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let v: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let current = v
        .get("active_agent_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let arr = match v.get("agents").and_then(|x| x.as_array()) {
        Some(a) => a.clone(),
        None => return Vec::new(),
    };
    arr.iter()
        .filter_map(|a| {
            let id = a.get("id").and_then(|x| x.as_str())?.to_string();
            Some(RosterAgent {
                name: a
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or(&id)
                    .to_string(),
                did: a
                    .get("did")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                avatar: a
                    .get("avatar")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                persona: a
                    .get("persona")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                is_current: id == current,
                id,
            })
        })
        .collect()
}

/// 追加一条活动记录 (best-effort; 失败不 panic 不影响主流程)
/// `session_id`: 来源会话 (session_reply 类有, 群轮次等 None) — 前端点击跳转用
pub fn record_activity(
    home: &Path,
    agent_id: &str,
    agent_name: &str,
    kind: &str,
    summary: &str,
    session_id: Option<&str>,
) -> bool {
    if agent_id.trim().is_empty() {
        return false;
    }
    let path = activity_path(home);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let entry = ActivityEntry {
        ts_ms: now_ms(),
        agent_id: agent_id.to_string(),
        agent_name: agent_name.to_string(),
        kind: kind.to_string(),
        // 单行 JSONL: 摘要压掉换行, 限长 (防止把日志行写炸)
        summary: summary
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .take(160)
            .collect(),
        session_id: session_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
    };
    let line = match serde_json::to_string(&entry) {
        Ok(l) => l,
        Err(_) => return false,
    };
    let mut f = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(_) => return false,
    };
    writeln!(f, "{line}").is_ok()
}

/// 读最近 limit 条活动 (容忍坏行/坏 JSON; 只取尾部, 不整文件暴涨)
pub fn activity_recent(home: &Path, limit: usize) -> Vec<ActivityEntry> {
    let f = match std::fs::File::open(activity_path(home)) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let lines: Vec<String> = BufReader::new(f)
        .lines()
        .map_while(|l| l.ok())
        .collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..]
        .iter()
        .filter_map(|l| parse_entry(l))
        .collect()
}

/// 每个智能体最近一条活动 (id → entry)
pub fn last_activity_by_agent(home: &Path) -> HashMap<String, ActivityEntry> {
    let mut map = HashMap::new();
    for e in activity_recent(home, 500) {
        map.insert(e.agent_id.clone(), e);
    }
    map
}

fn parse_entry(line: &str) -> Option<ActivityEntry> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    Some(ActivityEntry {
        ts_ms: v.get("ts_ms").and_then(|x| x.as_u64()).unwrap_or(0),
        agent_id: v
            .get("agent_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        agent_name: v
            .get("agent_name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        kind: v
            .get("kind")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        summary: v
            .get("summary")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        session_id: v
            .get("session_id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
    })
}

/// 人类可读的「多久之前」
pub fn human_ago(ts_ms: u64, now_ms: u64) -> String {
    let d = now_ms.saturating_sub(ts_ms);
    if d < 60_000 {
        "刚刚".to_string()
    } else if d < 3_600_000 {
        format!("{} 分钟前", d / 60_000)
    } else if d < 86_400_000 {
        format!("{} 小时前", d / 3_600_000)
    } else {
        format!("{} 天前", d / 86_400_000)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// prompt 注入块: 同机智能体名册。
/// 只有自己 (<=1 个 agent) 时返回空串 — 不给 prompt 注入噪音。
pub fn render_roster(home: &Path, current_agent_id: &str) -> String {
    let agents = load_agents(home);
    if agents.len() <= 1 {
        return String::new();
    }
    let last = last_activity_by_agent(home);
    let now = now_ms();
    let mut out = String::from("### 同机智能体名册（内部同伴 · 你可以感知到他们）\n");
    for a in &agents {
        let who = if a.is_current || a.id == current_agent_id {
            format!("- **{}**（{}，就是你）", a.name, a.id)
        } else {
            format!("- **{}**（{}）", a.name, a.id)
        };
        match last.get(&a.id) {
            Some(e) if now.saturating_sub(e.ts_ms) <= PRESENCE_FRESH_MS => {
                out.push_str(&format!(
                    "{who} · 🟢 最近活动 {}：{}\n",
                    human_ago(e.ts_ms, now),
                    e.summary
                ));
            }
            Some(e) => {
                out.push_str(&format!(
                    "{who} · ⚪ 上次活动 {}：{}\n",
                    human_ago(e.ts_ms, now),
                    e.summary
                ));
            }
            None => {
                out.push_str(&format!("{who} · 尚无活动记录\n"));
            }
        }
    }
    out.push_str(
        "提示: 需要更多信息用 `agents_roster` 工具查询; 多智能体协作可用内部商议（群组）。\n",
    );
    out
}

/// UI / 工具共用的 awareness JSON
pub fn agents_awareness_json(home: &Path, current_agent_id: &str) -> serde_json::Value {
    let agents = load_agents(home);
    let last = last_activity_by_agent(home);
    let now = now_ms();
    let list: Vec<serde_json::Value> = agents
        .iter()
        .map(|a| {
            let e = last.get(&a.id);
            serde_json::json!({
                "id": a.id,
                "name": a.name,
                "did": a.did,
                "avatar": a.avatar,
                "persona": a.persona,
                "is_current": a.is_current || a.id == current_agent_id,
                "online": e
                    .map(|e| now.saturating_sub(e.ts_ms) <= PRESENCE_FRESH_MS)
                    .unwrap_or(false),
                "last": e.map(|e| {
                    let mut o = serde_json::json!({
                        "ts_ms": e.ts_ms,
                        "kind": e.kind,
                        "summary": e.summary,
                        "ago": human_ago(e.ts_ms, now),
                    });
                    // session_id 有值才输出 — 侧栏「最近活动」副标题可点跳转的依据
                    if let Some(sid) = &e.session_id {
                        o["session_id"] = serde_json::Value::String(sid.clone());
                    }
                    o
                }),
            })
        })
        .collect();
    let activity: Vec<serde_json::Value> = activity_recent(home, ACTIVITY_TAIL_LIMIT)
        .iter()
        .map(|e| {
            let mut o = serde_json::json!({
                "ts_ms": e.ts_ms,
                "agent_id": e.agent_id,
                "agent_name": e.agent_name,
                "kind": e.kind,
                "summary": e.summary,
                "ago": human_ago(e.ts_ms, now),
            });
            // session_id 只在有值时输出 (旧记录/群轮次没有) — 前端据此决定可不可点
            if let Some(sid) = &e.session_id {
                o["session_id"] = serde_json::Value::String(sid.clone());
            }
            o
        })
        .collect();
    serde_json::json!({
        "current": current_agent_id,
        "agents": list,
        "activity": activity,
    })
}

// ---------------------------------------------------------------------------
// 工具: agents_roster (只读, 默认放行)
// ---------------------------------------------------------------------------

use bolloon_harness::{EffectKind, ToolCall, ToolDef, ToolResult};

/// `agents_roster` 工具定义 (单一真源注册进 `builtin_tool_defs`)
pub fn roster_tool_defs() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "agents_roster".into(),
        description: "查看同机智能体名册与最近活动（只读）。了解有哪些内部同伴、各自是谁、最近在做什么；协作或分工前先查一次。".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "description": "最近活动条数（可选，缺省 20，上限 50）"
                }
            },
            "additionalProperties": false
        }),
        effect: EffectKind::Read,
        default_allowed: true,
    }]
}

/// 同步执行器 (只读本地文件, 无 IO 风险)
pub fn execute_sync(call: &ToolCall) -> ToolResult {
    let started = std::time::Instant::now();
    let home = crate::home::BolloonHome::resolve().root().to_path_buf();
    let limit = call
        .arguments
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).min(50))
        .unwrap_or(ACTIVITY_TAIL_LIMIT);
    let json = agents_awareness_json(&home, "");
    // 活动条数按工具参数截取 (awareness_json 固定 20 条, 这里再截一次)
    let mut v = json;
    if let Some(arr) = v.get("activity").and_then(|x| x.as_array()).cloned() {
        let cut: Vec<serde_json::Value> = arr.into_iter().rev().take(limit).rev().collect();
        v["activity"] = serde_json::Value::Array(cut);
    }
    let output = serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".into());
    ToolResult {
        ok: true,
        output,
        elapsed_ms: started.elapsed().as_millis() as u64,
        verified: Some(true),
        evidence: Some(serde_json::json!({ "tool": "agents_roster", "read_only": true })),
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bolloon-roster-test-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_state(dir: &Path, agents: serde_json::Value, active: &str) {
        let v = serde_json::json!({ "agents": agents, "active_agent_id": active });
        std::fs::write(
            dir.join("native-state.json"),
            serde_json::to_string(&v).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn roster_renders_only_when_multiple_agents() {
        let dir = tmp_home("multi");
        write_state(
            &dir,
            serde_json::json!([
                {"id":"agent-002","name":"小宝","did":"did:pi:A"},
                {"id":"agent-005","name":"下冰雹","did":"did:pi:B"}
            ]),
            "agent-002",
        );
        let block = render_roster(&dir, "agent-002");
        assert!(block.contains("同机智能体名册"), "应有标题");
        assert!(block.contains("小宝"), "应含当前智能体");
        assert!(block.contains("下冰雹"), "应含同伴");
        assert!(block.contains("就是你"), "当前应标记");
        // 单智能体 → 空串 (不给 prompt 注入噪音)
        let dir1 = tmp_home("single");
        write_state(
            &dir1,
            serde_json::json!([{"id":"solo","name":"独行","did":"did:pi:S"}]),
            "solo",
        );
        assert_eq!(render_roster(&dir1, "solo"), "");
        // 无状态文件 → 空串
        let dir0 = tmp_home("none");
        assert_eq!(render_roster(&dir0, "x"), "");
    }

    #[test]
    fn activity_roundtrip_and_tail() {
        let dir = tmp_home("activity");
        for i in 0..30 {
            record_activity(
                &dir,
                "agent-002",
                "小宝",
                "session_reply",
                &format!("第 {i} 轮回复"),
                Some("sess-loop"),
            );
        }
        record_activity(
            &dir,
            "agent-005",
            "下冰雹",
            "group_turn",
            "群里发了一句话",
            None,
        );
        let tail = activity_recent(&dir, 3);
        assert_eq!(tail.len(), 3);
        assert_eq!(tail[2].agent_id, "agent-005", "尾部应是最新一条");
        // 每个智能体最近一条
        let by = last_activity_by_agent(&dir);
        assert_eq!(by.get("agent-005").unwrap().summary, "群里发了一句话");
        assert!(by.get("agent-002").unwrap().summary.contains("第"));
        // session_id 往返: 会话类有, 群类无
        assert_eq!(
            by.get("agent-002").unwrap().session_id.as_deref(),
            Some("sess-loop")
        );
        assert_eq!(by.get("agent-005").unwrap().session_id, None);
    }

    #[test]
    fn bad_state_and_bad_lines_fail_soft() {
        let dir = tmp_home("bad");
        std::fs::write(dir.join("native-state.json"), "not json {{{").unwrap();
        assert!(load_agents(&dir).is_empty());
        assert_eq!(render_roster(&dir, "x"), "");
        std::fs::write(
            dir.join(ACTIVITY_FILE),
            "garbage line\n{\"ts_ms\":1,\"agent_id\":\"a\",\"summary\":\"ok\"}\n",
        )
        .unwrap();
        let entries = activity_recent(&dir, 10);
        assert_eq!(entries.len(), 1, "坏行应被跳过");
    }

    #[test]
    fn awareness_json_shape() {
        let dir = tmp_home("aware");
        write_state(
            &dir,
            serde_json::json!([
                {"id":"a1","name":"甲","did":"did:pi:1"},
                {"id":"a2","name":"乙","did":"did:pi:2"}
            ]),
            "a1",
        );
        record_activity(&dir, "a2", "乙", "session_reply", "干了活", Some("sess-x"));
        let v = agents_awareness_json(&dir, "a1");
        assert_eq!(v["current"], "a1");
        let agents = v["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0]["is_current"], true);
        assert_eq!(agents[1]["online"], true, "刚有活动的同伴应在线");
        assert!(v["activity"].as_array().unwrap().len() >= 1);
        // session_id 透传到 activity 面 (前端点击跳转的依据)
        assert_eq!(v["activity"][0]["session_id"], "sess-x");
        // agents[].last 同样透传 (侧栏最近活动副标题可点跳转的依据)
        assert_eq!(agents[1]["last"]["session_id"], "sess-x");
    }

    #[test]
    fn roster_tool_executes_readonly() {
        // 工具读 BolloonHome 环境真源 (BOLLOON_HOME 指向 base, 真源 = base/rust)
        let base = std::env::temp_dir().join(format!(
            "bolloon-roster-tool-base-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = base.join("rust");
        std::fs::create_dir_all(&dir).unwrap();
        write_state(
            &dir,
            serde_json::json!([
                {"id":"a1","name":"甲","did":"did:pi:1"},
                {"id":"a2","name":"乙","did":"did:pi:2"}
            ]),
            "a1",
        );
        // SAFETY: 测试进程内改 env, 与 home.rs 的 env_shared 测试同口径
        unsafe {
            std::env::set_var("BOLLOON_HOME", &base);
        }
        let def = roster_tool_defs();
        assert_eq!(def.len(), 1);
        assert_eq!(def[0].name, "agents_roster");
        assert!(def[0].default_allowed, "只读工具默认放行");
        let call = ToolCall {
            id: "t1".into(),
            name: "agents_roster".into(),
            arguments: serde_json::json!({"limit": 5}),
        };
        let r = execute_sync(&call);
        assert!(r.ok);
        assert!(r.output.contains("甲"));
        assert!(r.output.contains("乙"));
    }
}
