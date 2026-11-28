//! `/update` 进度框格（纯函数，不碰终端）。
//!
//! 六点动画 `⠋⠙⠹⠸⠼⠴` 与完成态倒计时都在这里，100ms ticker 驱动重绘。

use crate::boxart::{Align, RD, box_bottom, box_row, box_top};
use crate::width::{disp_width, truncate_safe};

/// 六点加载动画（与用户要求逐字一致；不改 `loading::LOADING_FRAMES`）
pub const SIX_DOTS: [&str; 6] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴"];

/// 取某一帧（elapsed_ms / 100 → 帧号）
pub fn frame(elapsed_ms: u128) -> &'static str {
    SIX_DOTS[((elapsed_ms / 100) % 6) as usize]
}

/// 更新框状态
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    Working { msg: String },
    Done { version: String },
    Failed { error: String },
}

/// 倒计时（100ms tick）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Countdown {
    ms_left: u128,
}

impl Countdown {
    pub fn new(seconds: u64) -> Self {
        Self { ms_left: seconds as u128 * 1000 }
    }

    pub fn tick_100ms(&mut self) {
        self.ms_left = self.ms_left.saturating_sub(100);
    }

    /// 剩余秒数（向上取整）
    pub fn remaining(&self) -> u64 {
        ((self.ms_left + 999) / 1000) as u64
    }

    pub fn finished(&self) -> bool {
        self.ms_left == 0
    }
}

/// 把框格重绘到屏幕顶部（绝对行号 + 整行擦，不碰 scrollback）。
/// 调用方须先 `Chrome::reset_screen()` 清屏。
pub fn redraw_at_top(lines: &[String]) {
    use std::io::Write;
    let mut out = String::from("\x1b[?25l"); // 隐藏光标
    for (i, line) in lines.iter().enumerate() {
        out.push_str(&format!("\x1b[{}H\x1b[2K{}", i + 1, line));
    }
    print!("{out}");
    let _ = std::io::stdout().flush();
}

/// 渲染框格（固定 7 行，保证几何稳定）
pub fn render(state: &UpdateState, elapsed_ms: u128, cols: usize) -> Vec<String> {
    let w = cols.clamp(30, 100);
    let inner = w.saturating_sub(4);
    let done_msg;
    let (spin, msg) = match state {
        UpdateState::Working { msg } => (frame(elapsed_ms), msg.as_str()),
        UpdateState::Done { version } => {
            done_msg = format!("安装完成 · {version}");
            ("✅", done_msg.as_str())
        }
        UpdateState::Failed { error } => ("✗", error.as_str()),
    };
    let mut out = Vec::with_capacity(7);
    out.push(String::new()); // 上方留白，避免盖住历史
    out.push(box_top("更新", w, RD));
    out.push(box_row(&format!("{spin} {msg}"), w, Align::Center, RD));
    out.push(box_row("", w, Align::Center, RD));
    out.push(box_row(
        &truncate_safe(
            match state {
                UpdateState::Working { .. } => "正在安装… 请稍候",
                UpdateState::Done { .. } => "[ 重启 ]  5 秒后自动重启 · 任意键立即重启",
                UpdateState::Failed { .. } => "按任意键退出",
            },
            inner,
        ),
        w,
        Align::Center,
        RD,
    ));
    out.push(box_bottom(w, RD));
    out.push(String::new());
    // 防御：窄屏下 box_row 可能超宽，按显示宽度截断每一行
    for line in &mut out {
        if disp_width(line) > cols {
            *line = truncate_safe(line, cols);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_dots_cycles_every_6() {
        assert_eq!(SIX_DOTS.len(), 6);
        assert_eq!(SIX_DOTS[0], "⠋");
        assert_eq!(SIX_DOTS[5], "⠴");
        assert_eq!(frame(0), "⠋");
        assert_eq!(frame(100), "⠙");
        assert_eq!(frame(500), "⠴");
        assert_eq!(frame(600), "⠋");
    }

    #[test]
    fn render_box_is_constant_height() {
        let lines = render(&UpdateState::Working { msg: "检查更新中".into() }, 0, 60);
        assert_eq!(lines.len(), 7);
        assert!(lines[1].contains("更新"), "{:?}", lines);
        assert!(lines[2].contains("⠋"), "{:?}", lines);
        let lines2 = render(&UpdateState::Done { version: "0.7.13".into() }, 300, 60);
        assert_eq!(lines2.len(), 7);
        assert!(lines2[2].contains("✅"));
        assert!(lines2[4].contains("重启"));
    }

    #[test]
    fn countdown_reaches_zero() {
        let mut c = Countdown::new(5);
        assert_eq!(c.remaining(), 5);
        for _ in 0..50 {
            c.tick_100ms();
        }
        assert_eq!(c.remaining(), 0);
        assert!(c.finished());
    }

    #[test]
    fn failed_state_shows_error() {
        let lines = render(
            &UpdateState::Failed { error: "npm 不可用".into() },
            0,
            60,
        );
        assert!(lines[2].contains("npm 不可用"));
        assert!(lines[4].contains("退出"));
    }
}
