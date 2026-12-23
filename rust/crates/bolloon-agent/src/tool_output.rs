//! 工具输出观察端口 — 把运行中工具的 stdout/stderr chunk 推给调用方。
//!
//! 边界：这是 Agent 自己的端口（Port），调用方实现 Adapter；Harness/Kernel 不参与。
//! 观察失败绝不能影响工具执行，Adapter 必须自身容错。

use std::sync::Arc;

/// chunk 来源
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// 工具输出 Tap（可选注入）
pub trait ToolOutputTap: Send + Sync {
    /// `call_id` = ToolCall.id；`chunk` 是一次 read 的原始字节（可能不是完整行）
    fn push(&self, call_id: &str, stream: OutputStream, chunk: &[u8]);
}

/// 共享引用类型，避免每条命令重复手写 Arc<dyn ...>
pub type ToolOutputTapRef = Arc<dyn ToolOutputTap>;

/// 默认空实现：没有 Adapter 时显式使用，行为等同不注入
pub struct NoopToolOutputTap;

impl ToolOutputTap for NoopToolOutputTap {
    fn push(&self, _call_id: &str, _stream: OutputStream, _chunk: &[u8]) {}
}
