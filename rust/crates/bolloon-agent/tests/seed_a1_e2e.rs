//! A 批 e2e 种子: 在 `BOLLOON_AGENT_DIR` 指向目录写 1 条活信念 + 1 条挂信念目标,
//! 供真机验证 idle-initiative → 主动提议进会话流 → 「不用做」否决撤待办 全链。
//! 没设 `BOLLOON_AGENT_DIR` 时静默跳过 (workspace 全量不 env 也必须绿)。
//!
//! 真机流程 (隔离 BOLLOON_HOME, 不碰真实数据):
//!   BOLLOON_AGENT_DIR=/tmp/a1/agent cargo test -p bolloon-agent --test seed_a1_e2e -- --nocapture
//!   BOLLOON_HOME=/tmp/a1/home BOLLOON_AGENT_DIR=/tmp/a1/agent \
//!     BOLLOON_INITIATIVE_IDLE_MS=60000 BOLLOON_INITIATIVE_GAP_MS=300000 \
//!     ./target/debug/bolloon web --port 54777
//!   # ~5.5min 后: GET /api/turns 应含【主动提议】(带信念依据); todo.json 有 pending 项
//!   # POST /api/chat {"message":"不用做"} → todo.json 该项变 cancelled
use bolloon_agent::belief::{BeliefKind, BeliefOrigin, BeliefStore, Horizon};

#[test]
fn seed_belief_backed_commitment() {
    let Ok(dir) = std::env::var("BOLLOON_AGENT_DIR") else {
        eprintln!("SKIP: 未设 BOLLOON_AGENT_DIR (真机 e2e 种子工具, 见文件头注释)");
        return;
    };
    let path = std::path::Path::new(&dir).join("beliefs.db");
    let mut store = BeliefStore::load(&path);
    let (bid, created_b) = store
        .upsert_belief(
            "验证夹具目录必须保持整洁可复现",
            BeliefKind::World,
            BeliefOrigin::OwnerStated,
            Some(0.9),
            Some("A1 e2e 种子"),
            1,
        )
        .expect("seed belief");
    let (cid, created_c) = store
        .upsert_commitment(
            "整理 A1 验证夹具",
            Horizon::Short,
            Some("为了验证主动性全链路"),
            "把验证产物整理成一行摘要落盘",
            None,
            Some(&bid),
            1,
        )
        .expect("seed commitment");
    store.save(&path).expect("save beliefs.db");
    println!(
        "SEEDED belief={bid}(new={created_b}) commitment={cid}(new={created_c}) at {}",
        path.display()
    );
}
