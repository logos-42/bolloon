//! 分组折叠：`[+]` / `[-]` 图标，点击切换；计数随事件更新。
//!
//! 状态最少化：每个分组只存 `expanded` + `count` + `items`。
//! 滚出屏幕进入 scrollback 后不再可点（终端不提供重绘能力）。
//!
//! 2026-12-31 轮次分组 (对齐 web 端 stageGroupsHTML 口径): items 里带
//! 「▸ 第 N 轮」头的行是**轮次小节头**。展开时: 所有轮次头都显示,
//! 但只有**最后一轮**的条目展开 —— 旧轮收起成一行摘要, 过程看得懂不刷屏。

use crate::theme::{C_ACCENT, C_DIM, RESET};

/** 轮次头行判定 (裸文本口径): 含「▸ 第 N 轮」。与 CLI on_turn_end 追加的格式对齐 */
fn is_turn_header_plain(plain: &str) -> bool {
    plain.contains("▸ 第 ") && plain.contains(" 轮")
}

/// 轮次头行判定 (ANSI 感知)
fn is_turn_header(line: &str) -> bool {
    is_turn_header_plain(&crate::width::strip_ansi(line))
}

/** 轮次头行 (CLI 每轮 on_turn_end 追加一条): `▸ 第 2 轮 · 3 步 · 1.4s` */
pub fn turn_header(turn: u32, steps: usize, total_ms: u64) -> String {
    format!(
        "  {C_ACCENT}▸ 第 {turn} 轮{RESET} {C_DIM}· {steps} 步 · {:.1}s{RESET}",
        total_ms as f64 / 1000.0
    )
}

/// 一个可折叠分组
#[derive(Debug, Clone)]
pub struct FoldGroup {
    label: String,
    count: usize,
    suffix: String,
    items: Vec<String>,
    expanded: bool,
    unit: &'static str,
}

impl FoldGroup {
    pub fn new(label: &str, count: usize, suffix: &str, items: Vec<String>) -> Self {
        let unit = if label.contains("工具") { "步" } else { "字" };
        Self {
            label: label.into(),
            count,
            suffix: suffix.into(),
            items,
            expanded: false,
            unit,
        }
    }

    pub fn toggle(&mut self) {
        self.expanded = !self.expanded;
    }

    pub fn expanded(&self) -> bool {
        self.expanded
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// 事件驱动更新（不重置展开态）
    pub fn update_count(&mut self, n: usize, items: Vec<String>) {
        self.count = n;
        self.items = items;
    }

    /// 更新 suffix (如累计耗时 `4.2s`); 空串 = 不显示
    pub fn set_suffix(&mut self, s: String) {
        self.suffix = s;
    }

    /// 命中测试：标题行（row 0）整行可点，放大点击区域
    pub fn hit(&self, _x: u16, row: usize) -> bool {
        row == 0
    }

    /// 渲染成行（标题 + 展开后的条目）
    ///
    /// 轮次分组 (2026-12-31): items 含「▸ 第 N 轮」头时按轮次小节渲染 ——
    /// 全部轮次头可见, 只有最后一轮的条目展开 (旧轮收起, 与 web 端同口径)。
    /// 没有任何轮次头时保持旧行为 (全部平铺, 思考过程组不受影响)。
    pub fn render(&self, cols: usize) -> Vec<String> {
        let turns = self
            .items
            .iter()
            .filter(|l| is_turn_header(l))
            .count();
        let icon = if self.expanded { "[+]" } else { "[-]" };
        let mut head = if turns > 1 {
            format!(
                "{} {} ({} {} · {} 轮)",
                icon, self.label, self.count, self.unit, turns
            )
        } else {
            format!("{} {} ({} {})", icon, self.label, self.count, self.unit)
        };
        if !self.suffix.is_empty() {
            head.push_str(&format!(" · {}", self.suffix));
        }
        let mut out = vec![crate::width::truncate_safe(&head, cols.saturating_sub(2))];
        if self.expanded {
            // 最后一个轮次头的位置: 它所在的轮 = 最新轮 (条目展开); 之前的旧轮收起
            let last_hdr = self.items.iter().rposition(|l| is_turn_header(l));
            let mut body: Vec<String> = match last_hdr {
                None => self.items.clone(),
                Some(idx) => self
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(i, l)| *i >= idx || is_turn_header(l))
                    .map(|(_, l)| l.clone())
                    .collect(),
            };
            if body.len() > 100 {
                body.truncate(100);
                body.push("…(已截断)".into());
            }
            out.extend(body.into_iter().map(|s| {
                format!("  {}", crate::width::truncate_safe(&s, cols.saturating_sub(4)))
            }));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_group_renders_one_line_with_counts() {
        let g = FoldGroup::new(
            "工具调用",
            3,
            "1.2s",
            vec!["读文件".into(), "跑命令".into()],
        );
        let lines = g.render(80);
        assert_eq!(lines.len(), 1, "收起时只有一行: {lines:?}");
        assert!(lines[0].contains("[-]"), "收起图标: {}", lines[0]);
        assert!(lines[0].contains("3 步"), "计数: {}", lines[0]);
    }

    #[test]
    fn toggle_expand_shows_items_and_changes_icon() {
        let mut g = FoldGroup::new("工具调用", 2, "1s", vec!["A".into(), "B".into()]);
        assert!(!g.expanded());
        g.toggle();
        let lines = g.render(80);
        assert!(lines[0].contains("[+]"), "展开图标: {}", lines[0]);
        assert_eq!(lines.len(), 3, "标题 + 2 项: {lines:?}");
        assert!(lines[1].contains("A"));
        assert!(lines[2].contains("B"));
    }

    #[test]
    fn hit_test_only_title_row() {
        let g = FoldGroup::new("工具调用", 1, "1s", vec!["A".into()]);
        assert!(g.hit(3, 0), "图标列可点");
        assert!(g.hit(40, 0), "整行可点");
        assert!(!g.hit(3, 1), "子行不响应");
    }

    #[test]
    fn counts_update_without_losing_expanded_state() {
        let mut g = FoldGroup::new("思考过程", 0, "", vec![]);
        g.toggle();
        g.update_count(128, vec!["思考内容".into()]);
        let lines = g.render(80);
        assert!(lines[0].contains("128 字"), "{}", lines[0]);
        assert!(g.expanded(), "更新计数不应重置展开态");
        assert_eq!(lines.len(), 2, "标题 + 1 项");
    }

    #[test]
    fn truncates_items_at_100() {
        let items: Vec<String> = (0..150).map(|i| format!("item {i}")).collect();
        let mut g = FoldGroup::new("思考过程", 150, "", items);
        g.toggle();
        let lines = g.render(80);
        assert_eq!(lines.len(), 102, "标题 + 100 项 + 截断标记");
        assert!(lines.last().unwrap().contains("已截断"));
    }

    #[test]
    fn narrow_screen_does_not_panic() {
        let g = FoldGroup::new("工具调用", 999, "verylongsuffix", vec!["很长的内容".into()]);
        let lines = g.render(4);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].len() <= 6, "窄屏截断: {:?}", lines[0]);
    }

    // ── 轮次分组 (2026-12-31, 对齐 web 端 stageGroupsHTML 口径) ──

    /// 多轮: head 显示轮数; 展开时旧轮条目收起、只露轮次头, 最新轮全展开
    #[test]
    fn turn_groups_collapse_old_rounds() {
        let items = vec![
            turn_header(1, 2, 1200),
            "  🔧 read_file · a.rs · 300ms".into(),
            "  🔧 terminal · cargo build · 900ms".into(),
            turn_header(2, 1, 800),
            "  🔧 grep · pattern · 800ms".into(),
        ];
        let mut g = FoldGroup::new("工具调用", 3, "", items);
        assert!(!g.expanded());
        let folded = g.render(80);
        assert_eq!(folded.len(), 1, "收起时一行: {folded:?}");
        assert!(folded[0].contains("2 轮"), "head 应显示轮数: {}", folded[0]);

        g.toggle();
        let lines = g.render(80);
        let flat = lines.join("\n");
        // 两个轮次头都可见
        assert!(flat.contains("第 1 轮") && flat.contains("第 2 轮"), "{flat}");
        // 最新轮条目可见
        assert!(flat.contains("grep"), "最新轮条目应展开: {flat}");
        // 旧轮条目收起 (read_file/terminal 只在第 1 轮有)
        assert!(
            !flat.contains("read_file") && !flat.contains("cargo build"),
            "旧轮条目应收起: {flat}"
        );
    }

    /// 没有轮次头的组保持旧行为: 展开时全部平铺
    #[test]
    fn no_turn_headers_keeps_flat_layout() {
        let mut g = FoldGroup::new("思考过程", 2, "", vec!["a".into(), "b".into()]);
        g.toggle();
        let lines = g.render(80);
        assert_eq!(lines.len(), 3, "标题 + 2 项: {lines:?}");
        assert!(lines[0].contains("思考过程 (2 字)"), "{}", lines[0]);
    }

    /// 轮次头行格式: 轮号/步数/耗时都在
    #[test]
    fn turn_header_formats_steps_and_duration() {
        let h = turn_header(2, 3, 1400);
        let plain = crate::width::strip_ansi(&h);
        assert!(is_turn_header(&h), "自产自识: {plain}");
        assert!(plain.contains("第 2 轮"), "{plain}");
        assert!(plain.contains("3 步"), "{plain}");
        assert!(plain.contains("1.4s"), "{plain}");
    }
}
