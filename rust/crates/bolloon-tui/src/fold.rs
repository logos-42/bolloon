//! 分组折叠：`[+]` / `[-]` 图标，点击切换；计数随事件更新。
//!
//! 状态最少化：每个分组只存 `expanded` + `count` + `items`。
//! 滚出屏幕进入 scrollback 后不再可点（终端不提供重绘能力）。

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

    /// 命中测试：标题行（row 0）整行可点，放大点击区域
    pub fn hit(&self, _x: u16, row: usize) -> bool {
        row == 0
    }

    /// 渲染成行（标题 + 展开后的条目）
    pub fn render(&self, cols: usize) -> Vec<String> {
        let icon = if self.expanded { "[+]" } else { "[-]" };
        let mut head = format!("{} {} ({} {})", icon, self.label, self.count, self.unit);
        if !self.suffix.is_empty() {
            head.push_str(&format!(" · {}", self.suffix));
        }
        let mut out = vec![crate::width::truncate_safe(&head, cols.saturating_sub(2))];
        if self.expanded {
            let mut body = self.items.clone();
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
}
