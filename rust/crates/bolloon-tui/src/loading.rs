//! loading.rs — 原地刷新的启动仪表盘
//!
//! **复用 TS 原文** `src/cli/loading-tui.ts` 的 `LoadingTUI` 与 `LOADING_FRAMES`。
//!
//! 2026-09-08 (Hermes TUI 学习): 帧序列**单一来源** —— TS 侧原来 `FRAMES` / `KAOMOJI` 两份拷贝会漂移,
//!   所以这里也只留一份, 思考动画与启动仪表盘共用。
//!
//! 三条与 TS 同一口径的纪律:
//!   ① 每次 draw **实时算宽度** (原首次缓存 → 启动中 resize 会让整框错位);
//!   ② 仪表盘区域行数 = 上边框 + 艺术字 + steps + spinner + 下边框, 靠它回退光标做**原地刷新**;
//!   ③ `stop()` 一定把光标**显示回来** (HIDE/SHOW 成对)。

use crate::boxart::{Align, SQ, box_bottom, box_row, box_top};
use crate::brand::{pick_banner, robot_head};
use crate::panel::status_symbol;
use crate::theme::{C_WARN, RESET};
use crate::width::{disp_width, term_width};

use std::io::Write;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/** 帧序列 (**单一来源**, 与 TS `LOADING_FRAMES` 逐字一致) */
pub const LOADING_FRAMES: [&str; 6] = [
    "(｀・ω・´)",
    "(´･_･`)",
    "(｡•́︿•̀｡)",
    "ᕙ(▀̿̿Ĺ̯̿̿▀̿ ̿)ᕗ",
    "(◕‿◕)",
    "ヽ(´▽｀)/",
];

/// 拟人化情绪颜文字（独立于 spinner，只作状态调剂）。
/// 与 `LOADING_FRAMES` 不冲突：那组是通用帧，这组按语义分类。
pub mod emotion {
    /// 困惑 / 思考中
    pub const THINKING: &[&str] = &[
        "(｀･ω･´)？", "(・∀・)ﾉ", "(￣ー￣;)", "(?'ω'?)", "（´･ω･`）?",
    ];
    /// 专注 / 读文件、检索
    pub const FOCUSED: &[&str] = &[
        "(◉‿◉)", "(・_・)ノ", "٩(ˊᗜˋ*)و", "(⌐■_■)", "(๑•̀ㅂ•́)و",
    ];
    /// 努力 / 编译、跑命令
    pub const EFFORT: &[&str] = &[
        "ᕙ(⇀‸↼‶)ᕗ", "(ง`ω´)ง", "٩(๑>◡<๑)۶", "(＞﹏＜)〰", "(｀┳´)ﾉ",
    ];
    /// 困惑 / 工具失败
    pub const CONFUSED: &[&str] = &[
        "(ﾟДﾟ;)", "(；一_一)", "(⊙_⊙)？", "(´･ω･`)…", "(눈_눈)",
    ];
    /// 友善 / 默认
    pub const FRIENDLY: &[&str] = &[
        "(◕‿◕)", "(´▽`ʃ♡ƪ)", "ヽ(´▽｀)/", "(＾▽＾)", "(*´∀`)~♥",
    ];
}

const HIDE: &str = "\x1b[?25l";
const SHOW: &str = "\x1b[?25h";

/// 流光扫过的窗口半径 (位置两侧各几格提亮)
const SHIMMER_RADIUS: usize = 3;

/**
 * 流光 (**纯函数**, ANSI 版): 高亮窗口扫过 `label`, 距 `pos` ≤ 半径的字符用
 * `bright` 色, 其余用 `dim` 色。环形容器: 扫过尾部直接绕回头部, 不回头重来。
 *
 * 只对**可见字符**分层, 不碰终端布局 —— 单行重画 (10 FPS 量级), 不闪屏。
 */
pub fn shimmer_ansi(label: &str, pos: usize, dim: &str, bright: &str) -> String {
    let chars: Vec<char> = label.chars().collect();
    let n = chars.len();
    if n == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (i, ch) in chars.iter().enumerate() {
        let dist = i.abs_diff(pos % n);
        let d = dist.min(n - dist); // 环形距离: 尾部绕回头部
        if d <= SHIMMER_RADIUS {
            out.push_str(&format!("{bright}{ch}{RESET}"));
        } else {
            out.push_str(&format!("{dim}{ch}{RESET}"));
        }
    }
    out
}

/// 流光 (对外入口): 关颜色时**原样返回** (自动降级, 无 ANSI 重绘负担)
pub fn shimmer(label: &str, pos: usize) -> String {
    if !crate::theme::color_enabled() {
        return label.to_string();
    }
    shimmer_ansi(label, pos, crate::theme::C_DIM, crate::theme::C_WHITE)
}

/// 原地重绘后把光标停回面板**左上角 (列 0)**。
///
/// 关键: 必须带 `\r`。只上移 `\x1b[{up}A` 会让光标停在本帧底框所在列,
/// 下一帧顶框 (标题栏) 就从该列向右打印、超出宽度后换行 —— 产生重复/错位边框。
/// 这是启动面板"标题栏重复 + 底框残留"的根因。
fn redraw_suffix(up: usize) -> String {
    format!("\x1b[{up}A\r")
}

/// 收尾: 光标移到面板**正下方一行**并交还正常输出 (显示光标 + 换行),
/// 避免 `stop()` 之后 tracing 日志 / Shell 提示符覆盖面板顶部。
fn park_below_suffix(up: usize) -> String {
    format!("\x1b[{up}B\r\n")
}

#[derive(Debug, Clone)]
pub struct LoadingStep {
    pub label: String,
    /// pending | active | ok | warn | error
    pub status: String,
}

#[derive(Debug, Clone)]
struct Inner {
    steps: Vec<LoadingStep>,
    current: String,
    frame: usize,
    finished: bool,
    ok: bool,
}

/**
 * 框内艺术字: **装得下就上, 装不下就降档** (大 61 → 小 37 → 文字)。
 *
 * 与 `renderDashboard` 的 `useArt` 判据同一口径 —— TS 的 `LoadingTUI.draw` 那一版**没加这道闸**
 *   (80 列终端下 77 列艺术字塞进 74 列内宽 ⇒ 行被折成两截), 这里按 2026-09-30 定下的规矩补上。
 *   这是本模块对 TS 的**唯一一处**刻意偏离, 在文件头与台账里都写明了。
 */
/** 艺术字**最大**可能宽度 (机器人头 + 2 + 大号艺术字) —— 定宽度用, 不递归降档 */
fn max_art_width() -> usize {
    let icon = robot_head();
    let icon_w = icon.iter().map(|l| disp_width(l)).max().unwrap_or(1).max(1);
    let banner_w = crate::brand::bolloon_banner()
        .iter()
        .map(|l| disp_width(l))
        .max()
        .unwrap_or(0);
    icon_w + 2 + banner_w
}

fn art_for(steps: &[LoadingStep], current: &str) -> Vec<String> {
    let w = compute_width(steps, current);
    let inner = w.saturating_sub(4);
    let icon = robot_head();
    let icon_w = icon.iter().map(|l| disp_width(l)).max().unwrap_or(1).max(1);
    let budget = inner.saturating_sub(icon_w + 2);
    let banner = pick_banner(budget);
    let art: Vec<String> = (0..icon.len().max(banner.len()))
        .map(|i| {
            let il = icon.get(i).cloned().unwrap_or_default();
            let bl = banner.get(i).cloned().unwrap_or_default();
            let pad = icon_w.saturating_sub(disp_width(&il));
            format!("{il}{}{bl}", " ".repeat(pad + 2))
        })
        .collect();
    // 兜底: 即便降档后仍装不下 (极窄终端) ⇒ 宁可不画, 也不让它被折行
    let art_w = art.iter().map(|l| disp_width(l)).max().unwrap_or(0);
    if art_w <= inner { art } else { Vec::new() }
}

/** 仪表盘当前一帧 (**纯函数**, 可单测) — 与 TS `LoadingTUI.draw` 拼的内容逐行对齐 */
pub fn render_dashboard_frame(
    steps: &[LoadingStep],
    current: &str,
    frame_idx: usize,
    show_spinner: bool,
) -> String {
    let art = art_for(steps, current);
    let w = compute_width(steps, current);
    let mut out: Vec<String> = Vec::new();
    out.push(box_top("Bolloon Agent · 启动仪表盘", w, SQ));
    for l in &art {
        out.push(box_row(l, w, Align::Center, SQ));
    }
    for s in steps {
        out.push(box_row(
            &format!("{} {}", status_symbol(&s.status), s.label),
            w,
            Align::Left,
            SQ,
        ));
    }
    if show_spinner {
        let sp = format!(
            "{C_WARN}{}{RESET}",
            LOADING_FRAMES[frame_idx % LOADING_FRAMES.len()]
        );
        out.push(box_row(&format!("{sp} {current}"), w, Align::Left, SQ));
    } else {
        out.push(box_row(
            &format!("{} Bolloon ready", status_symbol("ok")),
            w,
            Align::Left,
            SQ,
        ));
    }
    out.push(box_bottom(w, SQ));
    out.join("\n")
}

/** 仪表盘区域总行数: 上边框 + 艺术字 + steps + spinner + 下边框 (**原地刷新靠它回退光标**) */
pub fn region_lines(steps: &[LoadingStep], current: &str) -> usize {
    1 + art_for(steps, current).len() + steps.len() + 1 + 1
}

/** TS `computeWidth`: 每次实时算 (启动中 resize 也不会错位) */
pub fn compute_width(steps: &[LoadingStep], current: &str) -> usize {
    let cols = term_width();
    let max_cols = if cols > 30 { cols - 2 } else { 60 };
    let art_w = max_art_width();
    let mut needed = 40usize.max(art_w);
    for s in steps {
        needed = needed.max(s.label.chars().count() + 8);
    }
    needed = needed.max(current.chars().count() + 6);
    max_cols.min(needed + 4)
}

/**
 * 原地刷新的启动仪表盘。
 *
 * 用法与 TS 一致: `set_steps` → `start` → (`start_step` / `complete_step` / `set_message`) → `stop`。
 * 后台线程每 100ms 推进一帧 (与 TS `setInterval(…, 100)` 同频)。
 */
pub struct LoadingTui {
    inner: Arc<Mutex<Inner>>,
    tx: Option<Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl LoadingTui {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                steps: Vec::new(),
                current: "Bolloon loading...".to_string(),
                frame: 0,
                finished: false,
                ok: true,
            })),
            tx: None,
            handle: None,
        }
    }

    /** 只渲染不打印 (测试 / 非终端用) */
    pub fn frame(&self, show_spinner: bool) -> String {
        let g = self.inner.lock().unwrap();
        render_dashboard_frame(&g.steps, &g.current, g.frame, show_spinner)
    }

    pub fn set_steps(&self, steps: &[&str]) {
        {
            let mut g = self.inner.lock().unwrap();
            g.steps = steps
                .iter()
                .map(|l| LoadingStep {
                    label: (*l).to_string(),
                    status: "pending".to_string(),
                })
                .collect();
        }
        if self.tx.is_some() {
            self.draw(true);
        }
    }

    pub fn start_step(&self, index: usize, label: Option<&str>) {
        self.mutate_step(index, Some("active"), label);
    }

    pub fn complete_step(&self, index: usize, status: Option<&str>, label: Option<&str>) {
        self.mutate_step(index, status.or(Some("ok")), label);
    }

    fn mutate_step(&self, index: usize, status: Option<&str>, label: Option<&str>) {
        {
            let mut g = self.inner.lock().unwrap();
            if index >= g.steps.len() {
                return;
            }
            if let Some(s) = status {
                g.steps[index].status = s.to_string();
            }
            if let Some(l) = label {
                g.steps[index].label = l.to_string();
            }
        }
        if self.tx.is_some() {
            self.draw(true);
        }
    }

    pub fn set_message(&self, msg: &str) {
        {
            let mut g = self.inner.lock().unwrap();
            g.current = msg.to_string();
        }
        if self.tx.is_some() {
            self.draw(true);
        }
    }

    pub fn start(&mut self, msg: &str) {
        if self.tx.is_some() {
            return;
        }
        {
            let mut g = self.inner.lock().unwrap();
            g.current = msg.to_string();
        }
        print!("{HIDE}");
        let _ = std::io::stdout().flush();
        self.draw(true);

        let (tx, rx): (Sender<()>, Receiver<()>) = channel();
        self.tx = Some(tx);
        let inner = Arc::clone(&self.inner);
        let handle = std::thread::spawn(move || tick_loop(inner, rx));
        self.handle = Some(handle);
    }

    /** 收尾: 画最后一帧 (不带 spinner) 并把光标显示回来、移到面板下方 */
    pub fn stop(&mut self, ok: bool) {
        let up = {
            let mut g = self.inner.lock().unwrap();
            g.finished = true;
            g.ok = ok;
            region_lines(&g.steps, &g.current)
        };
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.draw(false);
        // 落点: 面板正下方一行 (列 0, 显示光标, 换行) —— 后续 tracing 日志/提示符不再覆盖面板
        print!("{}{SHOW}", park_below_suffix(up));
        let _ = std::io::stdout().flush();
    }

    fn draw(&self, show_spinner: bool) {
        let (frame, up) = {
            let g = self.inner.lock().unwrap();
            (
                render_dashboard_frame(&g.steps, &g.current, g.frame, show_spinner),
                region_lines(&g.steps, &g.current),
            )
        };
        print!("{frame}{}", redraw_suffix(up));
        let _ = std::io::stdout().flush();
    }

    pub fn is_finished(&self) -> bool {
        self.inner.lock().unwrap().finished
    }

    pub fn was_ok(&self) -> bool {
        self.inner.lock().unwrap().ok
    }
}

impl Default for LoadingTui {
    fn default() -> Self {
        Self::new()
    }
}

fn tick_loop(inner: Arc<Mutex<Inner>>, rx: Receiver<()>) {
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                let (frame, up, finished) = {
                    let mut g = inner.lock().unwrap();
                    if g.finished {
                        return;
                    }
                    g.frame += 1;
                    (
                        render_dashboard_frame(&g.steps, &g.current, g.frame, true),
                        region_lines(&g.steps, &g.current),
                        g.finished,
                    )
                };
                if finished {
                    return;
                }
                print!("{frame}{}", redraw_suffix(up));
                let _ = std::io::stdout().flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 帧序列逐字对齐 TS `LOADING_FRAMES`
    #[test]
    fn frames_match_ts_verbatim() {
        assert_eq!(
            LOADING_FRAMES,
            [
                "(｀・ω・´)",
                "(´･_･`)",
                "(｡•́︿•̀｡)",
                "ᕙ(▀̿̿Ĺ̯̿̿▀̿ ̿)ᕗ",
                "(◕‿◕)",
                "ヽ(´▽｀)/",
            ]
        );
    }

    fn steps() -> Vec<LoadingStep> {
        vec![
            LoadingStep {
                label: "身份".into(),
                status: "ok".into(),
            },
            LoadingStep {
                label: "记忆".into(),
                status: "active".into(),
            },
            LoadingStep {
                label: "内核".into(),
                status: "pending".into(),
            },
        ]
    }

    /// 帧行数 = 上边框 + 艺术字 + steps + spinner + 下边框 (**原地刷新靠它回退光标**)
    #[test]
    fn frame_line_count_is_stable() {
        let _g = crate::width::test_lock().lock().unwrap();
        crate::width::set_term_size(80, 24);
        let s = steps();
        let frame = render_dashboard_frame(&s, "加载中…", 0, true);
        assert_eq!(frame.lines().count(), region_lines(&s, "加载中…"));
        // 1 顶框 + N 艺术字 + 3 steps + 1 spinner + 1 底框
        assert_eq!(
            frame.lines().count(),
            1 + art_for(&s, "加载中…").len() + 3 + 1 + 1
        );
        crate::width::clear_term_size();
    }

    /// 窄屏: 装不下大号艺术字就降档 (**绝不折行** —— 折行会把光标数学打乱, 整块重画)
    #[test]
    fn narrow_terminal_downgrades_art_not_wrap() {
        let _g = crate::width::test_lock().lock().unwrap();
        crate::width::set_term_size(40, 24);
        let s = steps();
        let frame = render_dashboard_frame(&s, "加载中…", 0, true);
        let widths: Vec<usize> = frame.lines().map(disp_width).collect();
        let first = widths[0];
        assert!(
            widths.iter().all(|w| *w == first),
            "窄屏下行宽不一致: {widths:?}"
        );
        assert!(first <= 38, "帧宽不得超过 term_width()-2: {first}");
        crate::width::clear_term_size();
    }

    /// 帧里每一行宽度一致 (仪表盘不歪)
    #[test]
    fn frame_rows_are_uniform_width() {
        let _g = crate::width::test_lock().lock().unwrap();
        let s = steps();
        let frame = render_dashboard_frame(&s, "加载中…", 0, true);
        let widths: Vec<usize> = frame.lines().map(disp_width).collect();
        let first = widths[0];
        assert!(widths.iter().all(|w| *w == first), "{widths:?}");
    }

    /// 收尾帧带 `Bolloon ready`, 不再有 spinner
    #[test]
    fn final_frame_says_ready() {
        let s = steps();
        let frame = render_dashboard_frame(&s, "加载中…", 3, false);
        assert!(frame.contains("Bolloon ready"));
        assert!(!frame.contains(LOADING_FRAMES[3]));
    }

    /// 走完一轮生命周期: 帧内容真的跟着 steps 变
    #[test]
    fn lifecycle_updates_steps() {
        let t = LoadingTui::new();
        t.set_steps(&["身份", "记忆"]);
        t.start_step(0, None);
        let f = t.frame(true);
        assert!(
            f.contains("身份") && f.contains("⠹"),
            "active 状态要带 ⠹: {f:?}"
        );
        t.complete_step(0, None, None);
        let f = t.frame(true);
        assert!(
            f.contains("身份") && f.contains("✓"),
            "ok 状态要带 ✓: {f:?}"
        );
        t.set_message("收尾");
        assert!(t.frame(true).contains("收尾"));
    }

    /// 原地重绘后缀必须把光标归零到列 0: 否则下一帧顶框向右错位、换行产生重复边框
    #[test]
    fn redraw_suffix_parks_at_column_zero() {
        let s = redraw_suffix(7);
        assert!(s.starts_with("\x1b[7A"), "应先上移 7 行: {s:?}");
        assert!(s.ends_with('\r'), "必须以 \\r 归零列, 否则顶框错位: {s:?}");
        assert!(!s.contains('\n'), "原地重绘不得插入换行 (会滚动出残留行)");
    }

    /// 收尾后缀应把光标移到面板正下方并换行, 交还正常输出
    #[test]
    fn park_below_suffix_moves_below_frame() {
        let s = park_below_suffix(7);
        assert!(s.starts_with("\x1b[7B"), "应先下移 7 行到面板下方: {s:?}");
        assert!(s.ends_with('\n'), "应以换行交还 Shell/日志: {s:?}");
    }

    /// 一帧只有一条顶框与一条底框 (无重复残留)
    #[test]
    fn frame_has_single_top_and_bottom_border() {
        let _g = crate::width::test_lock().lock().unwrap();
        crate::width::set_term_size(100, 30);
        let s = steps();
        let frame = render_dashboard_frame(&s, "加载中…", 0, true);
        let lines: Vec<&str> = frame.lines().collect();
        assert_eq!(
            lines.iter().filter(|l| l.starts_with('┌')).count(),
            1,
            "顶框 (标题栏) 只能有一条: {frame}"
        );
        assert_eq!(
            lines.iter().filter(|l| l.starts_with('└')).count(),
            1,
            "底框只能有一条: {frame}"
        );
        // 所有行显示列宽一致 (面板不歪, 不会因宽字符错位溢出)
        let widths: Vec<usize> = lines.iter().map(|l| disp_width(l)).collect();
        let first = widths[0];
        assert!(
            widths.iter().all(|w| *w == first),
            "行宽不一致 (错位/溢出): {widths:?}"
        );
        crate::width::clear_term_size();
    }

    /// 多次 redraw 序列拼接后, 顶框/底框仍各只出现一次 (模拟连续刷新不累积边框)
    #[test]
    fn repeated_redraw_does_not_accumulate_borders() {
        let _g = crate::width::test_lock().lock().unwrap();
        crate::width::set_term_size(100, 30);
        let s = steps();
        // 模拟 start + 8 次步骤刷新 + 收尾, 把 draw 发出的字节流拼起来
        let up = region_lines(&s, "加载中…");
        let mut stream = String::new();
        for i in 0..8 {
            stream.push_str(&render_dashboard_frame(&s, &format!("步{i}"), i, true));
            stream.push_str(&redraw_suffix(up));
        }
        stream.push_str(&render_dashboard_frame(&s, "完成", 0, false));
        stream.push_str(&park_below_suffix(up));
        // 每一帧内部各 1 条顶/底框; 跨帧不累积 (控制序列只是移光标, 不重复打印边框行)
        assert_eq!(
            stream.matches('┌').count(),
            9,
            "9 帧应各 1 条顶框, 无残留: {stream}"
        );
        assert_eq!(
            stream.matches('└').count(),
            9,
            "9 帧应各 1 条底框, 无残留: {stream}"
        );
        crate::width::clear_term_size();
    }
}
