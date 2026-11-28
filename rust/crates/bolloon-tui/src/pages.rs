//! 常驻顶部栏 + 页面模型（聊天 / 终端 tab）。
//!
//! 顶部栏占屏幕第 1 行，绝对行号重绘；命中测试只认字符列，
//! 不依赖任何 widget 框架。

/// 当前页面
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// 聊天页（现有 Chrome + 折叠区）
    Chat,
    /// 终端页，索引指向 `tabs`
    Terminal(usize),
}

/// 顶部栏 tab 信息（CLI 侧持有列表，这里只做标题生成）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyTabInfo {
    pub id: u32,
    pub shell: String,
    /// 会话在 daemon 中仍存活（重开 TUI 可 attach）
    pub alive: bool,
}

impl PtyTabInfo {
    pub fn new(id: u32, shell: &str) -> Self {
        Self {
            id,
            shell: shell.into(),
            alive: false,
        }
    }

    /// tab 标题：`终端1* · 本地终端 · 非 agent 工具`
    pub fn title(&self) -> String {
        let star = if self.alive { "*" } else { "" };
        format!("终端{}{star} · 本地终端 · 非 agent 工具", self.id)
    }

    /// 短标题（顶部栏用，避免占满宽度）
    pub fn short_title(&self) -> String {
        let star = if self.alive { "*" } else { "" };
        format!("终端{}{star}", self.id)
    }
}

/// 渲染后的一行顶部栏 + 命中区间
#[derive(Debug, Clone)]
pub struct TopBar {
    line: String,
    /// 每个 tab 的 (起始列, 结束列) —— 0 起
    tab_ranges: Vec<(usize, usize)>,
    /// [+] 的命中区间
    new_range: (usize, usize),
    /// 是否有可 attach 的会话
    has_alive: bool,
}

impl TopBar {
    /// `titles` 是 tab 短标题（聊天固定第一项）。
    /// 命中区间用**显示列宽**（中文占 2 列），与 SGR 鼠标 x 坐标同口径。
    pub fn render(titles: &[String], cols: usize) -> Self {
        let mut parts = Vec::new();
        // SGR 鼠标 x 从 1 起；内部统一用 0 起列号
        let mut pos = 1usize;
        let chat = "[聊天]".to_string();
        parts.push(chat.clone());
        pos += crate::width::disp_width(&chat) + 1;
        let mut tab_ranges = Vec::new();
        for t in titles {
            let label = format!("[{t}]");
            let start = pos;
            let w = crate::width::disp_width(&label);
            let end = start + w - 1;
            tab_ranges.push((start, end));
            parts.push(label);
            pos = end + 2;
        }
        let new_label = "[+]".to_string();
        let new_start = pos;
        let new_end = new_start + crate::width::disp_width(&new_label) - 1;
        parts.push(new_label);
        let has_alive = titles.iter().any(|t| t.contains('*'));

        let joined = parts.join(" ");
        let hint = "Ctrl+Tab 切换 · Ctrl+W 断开 · 点击可切";
        let room = cols.saturating_sub(joined.chars().count() + 1);
        let line = if room >= hint.chars().count() {
            format!("{joined} {hint}")
        } else if room > 4 {
            format!("{joined} {}", crate::width::truncate_safe(hint, room))
        } else {
            crate::width::truncate_safe(&joined, cols)
        };

        Self {
            line,
            tab_ranges,
            new_range: (new_start, new_end),
            has_alive,
        }
    }

    pub fn line(&self) -> &str {
        &self.line
    }

    pub fn has_alive(&self) -> bool {
        self.has_alive
    }

    /// 命中 tab：0 = 聊天，1..=n = 终端 tab
    pub fn hit_tab(&self, x: u16) -> Option<usize> {
        let x = x as usize;
        // [聊天] 从列 1 起, 显示宽 6 ⇒ 1..=6
        if x >= 1 && x <= 6 {
            return Some(0);
        }
        for (i, (start, end)) in self.tab_ranges.iter().enumerate() {
            if x >= *start && x <= *end {
                return Some(i + 1);
            }
        }
        None
    }

    /// 命中 [+] 新建按钮
    pub fn hit_new(&self, x: u16) -> bool {
        let x = x as usize;
        x >= self.new_range.0 && x <= self.new_range.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_bar_hit_test() {
        let bar = TopBar::render(
            &["终端1*".into(), "终端2".into()],
            80,
        );
        assert_eq!(bar.hit_tab(1), Some(0), "聊天 tab 从列 1 起");
        assert_eq!(bar.hit_tab(5), Some(0));
        assert!(bar.line().contains("[终端1*]"));
        assert!(bar.has_alive());
        // 显示列: [聊天]=1..6, [终端1*]=8..15, [终端2]=17..23, [+]=25..27
        assert!(bar.hit_new(25), "[+] 命中: line={:?}", bar.line());
        assert!(!bar.hit_new(70), "远处不误触");
    }

    #[test]
    fn terminal_title_marks_non_agent() {
        let mut t = PtyTabInfo::new(1, "zsh");
        let title = t.title();
        assert!(title.contains("本地终端"), "{title}");
        assert!(title.contains("非 agent 工具"), "{title}");
        assert!(!title.contains('*'), "未存活无星号");
        t.alive = true;
        assert!(t.title().contains('*'), "存活带星号");
    }

    #[test]
    fn short_title_compact() {
        let t = PtyTabInfo::new(3, "zsh");
        assert_eq!(t.short_title(), "终端3");
    }

    #[test]
    fn narrow_screen_truncates_without_panic() {
        let bar = TopBar::render(&["终端1".into(), "终端2".into()], 12);
        assert!(bar.line().chars().count() <= 12, "{:?}", bar.line());
    }
}
