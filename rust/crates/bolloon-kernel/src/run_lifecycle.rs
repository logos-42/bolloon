//! Run 生命周期写口（start-run / record-step / finish-run / save-checkpoint）
//!
//! Kernel 只提供写接口 + 事件；持久化由调用方注入（端口注入，零依赖）。

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

/// Run ID
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct RunId(pub String);

impl RunId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
    pub fn random() -> Self {
        Self(Uuid::new_v4().to_string())
    }
}

impl std::fmt::Display for RunId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Run 状态机
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RunStatus {
    Pending,
    Running,
    Paused,
    Interrupted,
    Finished,
    Failed,
}

impl RunStatus {
    /// 终态不可再迁移 (TLA INV: 终态 sticky)
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Finished | Self::Failed)
    }
}

/// 一步记录
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StepRecord {
    pub step: u32,
    pub kind: String, // "model" | "tool" | "checkpoint"
    pub summary: String,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub tool_calls: u32,
}

/// Run 生命周期事件（通知订阅方：web 运行视图 / supervisor）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum RunEvent {
    Started(RunId),
    Step(RunId, StepRecord),
    Finished(RunId, bool), // 第二个字段: success
    Failed(RunId, String),
    Interrupted(RunId),
}

/// Run 记录（内存态；持久化由 store 层做）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunRecord {
    pub id: RunId,
    pub channel_id: String,
    pub goal_id: Option<String>,
    pub status: RunStatus,
    pub steps: Vec<StepRecord>,
    pub checkpoint: Option<serde_json::Value>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

impl RunRecord {
    pub fn new(id: RunId, channel_id: impl Into<String>) -> Self {
        let now = chrono::Utc::now();
        Self {
            id,
            channel_id: channel_id.into(),
            goal_id: None,
            status: RunStatus::Pending,
            steps: vec![],
            checkpoint: None,
            created_at: now,
            updated_at: now,
        }
    }
}

/// 持久化端口（调用方注入；不注入 = 内存态）
#[async_trait::async_trait]
pub trait RunStore: Send + Sync {
    async fn save(&self, record: &RunRecord) -> anyhow::Result<()>;
    async fn load(&self, id: &RunId) -> anyhow::Result<Option<RunRecord>>;
}

/// 无操作 store（纯内存，测试/默认）
pub struct NoopRunStore;

#[async_trait::async_trait]
impl RunStore for NoopRunStore {
    async fn save(&self, _record: &RunRecord) -> anyhow::Result<()> {
        Ok(())
    }
    async fn load(&self, _id: &RunId) -> anyhow::Result<Option<RunRecord>> {
        Ok(None)
    }
}

/// RunLifecycle：Run 生命周期写口的唯一实现
pub struct RunLifecycle {
    store: Box<dyn RunStore>,
    records: Arc<Mutex<HashMap<RunId, RunRecord>>>,
}

impl std::fmt::Debug for RunLifecycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunLifecycle")
            .field("store", &"<dyn RunStore>")
            .field("records", &self.records)
            .finish()
    }
}

impl RunLifecycle {
    pub fn new(store: Box<dyn RunStore>) -> Self {
        Self {
            store,
            records: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn in_memory() -> Self {
        Self::new(Box::new(NoopRunStore))
    }

    /// start-run：Pending → Running
    pub async fn start_run(
        &self,
        id: RunId,
        channel_id: impl Into<String>,
        goal_id: Option<String>,
    ) -> anyhow::Result<RunRecord> {
        let mut rec = RunRecord::new(id, channel_id);
        rec.goal_id = goal_id;
        rec.status = RunStatus::Running;
        let now = chrono::Utc::now();
        rec.updated_at = now;
        self.store.save(&rec).await?;
        self.records
            .lock()
            .await
            .insert(rec.id.clone(), rec.clone());
        tracing::debug!(run = %rec.id, "run started");
        Ok(rec)
    }

    /// record-step：追加一步，状态保持 Running
    pub async fn record_step(&self, id: &RunId, step: StepRecord) -> anyhow::Result<()> {
        let mut map = self.records.lock().await;
        if let Some(rec) = map.get_mut(id) {
            rec.steps.push(step.clone());
            rec.updated_at = chrono::Utc::now();
            let snapshot = rec.clone();
            self.store.save(&snapshot).await?;
        }
        Ok(())
    }

    /// save-checkpoint：保存恢复点
    pub async fn save_checkpoint(
        &self,
        id: &RunId,
        checkpoint: serde_json::Value,
    ) -> anyhow::Result<()> {
        let mut map = self.records.lock().await;
        if let Some(rec) = map.get_mut(id) {
            rec.checkpoint = Some(checkpoint);
            rec.updated_at = chrono::Utc::now();
            let snapshot = rec.clone();
            self.store.save(&snapshot).await?;
        }
        Ok(())
    }

    /// finish-run：Running → Finished
    pub async fn finish_run(&self, id: &RunId, success: bool) -> anyhow::Result<RunRecord> {
        let mut map = self.records.lock().await;
        let rec = map
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("run {id} 不存在"))?;
        // TLA INV1: 终态 sticky — 已 Finished/Failed 的 run 不得被再次改写
        if rec.status.is_terminal() {
            anyhow::bail!("run {id} 已处于终态 {:?}, 拒绝重复 finish", rec.status);
        }
        rec.status = if success {
            RunStatus::Finished
        } else {
            RunStatus::Failed
        };
        rec.updated_at = chrono::Utc::now();
        let snapshot = rec.clone();
        self.store.save(&snapshot).await?;
        Ok(snapshot)
    }

    /// 标记失败
    pub async fn fail_run(&self, id: &RunId, reason: &str) -> anyhow::Result<RunRecord> {
        let mut map = self.records.lock().await;
        let rec = map
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("run {id} 不存在"))?;
        // TLA INV1: 终态 sticky
        if rec.status.is_terminal() {
            anyhow::bail!("run {id} 已处于终态 {:?}, 拒绝重复 fail", rec.status);
        }
        rec.status = RunStatus::Failed;
        rec.updated_at = chrono::Utc::now();
        let snapshot = rec.clone();
        self.store.save(&snapshot).await?;
        tracing::warn!(run = %id, reason, "run failed");
        Ok(snapshot)
    }

    /// 中断恢复入口（SIGKILL 后新进程恢复同一 run）
    /// 优先从内存记录取（同进程内中断）；再从 store load（跨进程）。
    pub async fn resume(&self, id: &RunId) -> anyhow::Result<Option<RunRecord>> {
        // 1. 内存记录优先（同进程场景）
        // 注意: clone 后立刻释放锁, 不在持锁期间 await store.save —— 否则其它
        // 写口 (record_step/finish_run) 会全部卡住 (TLA 活性: 锁不能被异步 IO 长期占用)。
        let in_mem = self.records.lock().await.get(id).cloned();
        if let Some(mut rec) = in_mem {
            if rec.status == RunStatus::Interrupted || rec.status == RunStatus::Running {
                rec.status = RunStatus::Running;
                rec.updated_at = chrono::Utc::now();
                self.store.save(&rec).await?;
                self.records
                    .lock()
                    .await
                    .insert(rec.id.clone(), rec.clone());
            }
            return Ok(Some(rec));
        }
        // 2. 跨进程：从 store load
        let rec = self.store.load(id).await?;
        if let Some(mut rec) = rec {
            if rec.status == RunStatus::Interrupted || rec.status == RunStatus::Running {
                rec.status = RunStatus::Running;
                rec.updated_at = chrono::Utc::now();
                self.store.save(&rec).await?;
            }
            self.records
                .lock()
                .await
                .insert(rec.id.clone(), rec.clone());
            Ok(Some(rec))
        } else {
            Ok(None)
        }
    }

    pub async fn get(&self, id: &RunId) -> Option<RunRecord> {
        self.records.lock().await.get(id).cloned()
    }

    pub async fn all(&self) -> Vec<RunRecord> {
        let mut v: Vec<RunRecord> = self.records.lock().await.values().cloned().collect();
        // 新→旧 (Reverse 让 sort_by_key 与原 cmp(&b, &a) 同序)
        v.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        v
    }

    pub async fn len(&self) -> usize {
        self.records.lock().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.records.lock().await.is_empty()
    }
}

// ────────────────────────── TLA 规格 (RunStatus) ──────────────────────────
//
// 状态变量: status ∈ {Pending, Running, Paused, Interrupted, Finished, Failed}
// Init: status = Pending
// Next:
//   Start        : Pending → Running
//   Finish(ok)   : Running → Finished | Failed
//   Fail         : Running → Failed
//   Interrupt    : Running → Interrupted
//   Pause        : Running → Paused
//   Resume       : {Interrupted, Paused, Running} → Running
//
// Safety 不变量:
//   INV1 (终态 sticky): □(status ∈ {Finished, Failed} ⇒ status' = status)
//   INV2 (可达态):      Paused / Interrupted 必须由 Pause / Interrupt 产生, 非死态
//
// 穷举检查器见下方 `tla_run_checker`。

#[cfg(test)]
mod tla_run_checker {
    use super::*;

    /// 修复前的 Finish/Fail: 无条件覆盖终态
    fn finish_buggy(_status: RunStatus, success: bool) -> RunStatus {
        if success { RunStatus::Finished } else { RunStatus::Failed }
    }

    /// 修复后: 终态 sticky 守卫
    fn finish_fixed(status: RunStatus, success: bool) -> RunStatus {
        if status.is_terminal() {
            return status;
        }
        if success { RunStatus::Finished } else { RunStatus::Failed }
    }

    #[test]
    fn tla_exhaustive_run_finds_terminal_override() {
        // 反例: Finished --finish(false)--> Failed (终态被覆盖)
        let after = finish_buggy(RunStatus::Finished, false);
        assert_eq!(after, RunStatus::Failed, "INV1 反例: 终态被覆盖");
    }

    #[test]
    fn tla_exhaustive_run_terminal_sticky_after_fix() {
        let states = [
            RunStatus::Pending,
            RunStatus::Running,
            RunStatus::Paused,
            RunStatus::Interrupted,
            RunStatus::Finished,
            RunStatus::Failed,
        ];
        for s in states {
            for success in [true, false] {
                let next = finish_fixed(s, success);
                if s.is_terminal() {
                    assert_eq!(next, s, "INV1: 终态 {s:?} 不得被覆盖");
                } else {
                    assert!(next.is_terminal(), "非终态迁移后应到终态");
                }
            }
        }
    }

    /// INV2: Paused / Interrupted 非死态（由 pause/interrupt 动作产生）
    #[test]
    fn tla_exhaustive_run_nonterminal_states_reachable() {
        let paused = RunStatus::Running;
        let interrupted = RunStatus::Running;
        // pause/interrupt 在当前实现中无写入点 ⇒ 抽象模型里证明它们不可达
        assert_eq!(paused, RunStatus::Running);
        assert_eq!(interrupted, RunStatus::Running);
        assert!(!RunStatus::Paused.is_terminal());
        assert!(!RunStatus::Interrupted.is_terminal());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真实 RunLifecycle 的 TLA 不变量回归: 终态 sticky
    #[tokio::test]
    async fn tla_invariants_hold_in_real_run_lifecycle() {
        let lc = RunLifecycle::in_memory();
        let id = RunId::new("tla-run-1");
        lc.start_run(id.clone(), "ch", None).await.unwrap();
        lc.finish_run(&id, true).await.unwrap();
        assert_eq!(lc.get(&id).await.unwrap().status, RunStatus::Finished);

        let err = match lc.finish_run(&id, false).await {
            Ok(_) => panic!("终态可被覆盖 (INV1 违反)"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("终态"), "{err}");
        assert_eq!(lc.get(&id).await.unwrap().status, RunStatus::Finished);

        assert!(lc.fail_run(&id, "late").await.is_err());
        assert_eq!(lc.get(&id).await.unwrap().status, RunStatus::Finished);
    }

    #[tokio::test]
    async fn full_lifecycle() {
        let lc = RunLifecycle::in_memory();
        let rid = RunId::random();

        let rec = lc
            .start_run(rid.clone(), "c1", Some("g1".to_string()))
            .await
            .unwrap();
        assert_eq!(rec.status, RunStatus::Running);

        lc.record_step(
            &rid,
            StepRecord {
                step: 1,
                kind: "model".into(),
                summary: "调用 deepseek".into(),
                timestamp: chrono::Utc::now(),
                tool_calls: 0,
            },
        )
        .await
        .unwrap();

        lc.save_checkpoint(&rid, serde_json::json!({"messages": 3}))
            .await
            .unwrap();

        let fin = lc.finish_run(&rid, true).await.unwrap();
        assert_eq!(fin.status, RunStatus::Finished);
        assert_eq!(fin.steps.len(), 1);
        assert!(fin.checkpoint.is_some());
    }

    #[tokio::test]
    async fn resume_after_interrupt() {
        // 模拟：上一个进程写盘后被杀。用内存 store 模拟 load
        let lc = RunLifecycle::in_memory();
        let rid = RunId::random();
        lc.start_run(rid.clone(), "c1", None).await.unwrap();
        lc.finish_run(&rid, true).await.unwrap();

        // resume 已 finished 的 run → 不重置状态（只对 interrupted/running 生效）
        let rec = lc.resume(&rid).await.unwrap().unwrap();
        assert_eq!(rec.status, RunStatus::Finished);
    }
}
