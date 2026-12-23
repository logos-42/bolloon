//! 纯文本工具：截断 + 按 Telegram 单消息上限分段（优先在换行边界切）。

pub fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

pub fn split_reply(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();

    for line in text.split_inclusive('\n') {
        let line_chars = line.chars().count();
        if line_chars > max_chars {
            // 单行就超长：先推出缓冲，硬切该行（保留换行符给下一段即可）
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            for part in hard_split(line, max_chars) {
                chunks.push(part);
            }
            continue;
        }
        if !current.is_empty() && current.chars().count() + line_chars > max_chars {
            chunks.push(std::mem::take(&mut current));
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn hard_split(line: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut start_byte = 0usize;
    let mut count = 0usize;
    for (byte_idx, _) in line.char_indices() {
        if count == max_chars {
            out.push(line[start_byte..byte_idx].to_string());
            start_byte = byte_idx;
            count = 0;
        }
        count += 1;
    }
    if start_byte < line.len() {
        out.push(line[start_byte..].to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_short_text_single_chunk() {
        assert_eq!(split_reply("你好", 100), vec!["你好".to_string()]);
    }

    #[test]
    fn split_long_text_respects_limit_and_keeps_content() {
        let text = "a\nb\nc".repeat(2000);
        let chunks = split_reply(&text, 100);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.chars().count() <= 100));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn split_hard_long_line() {
        let text = "x".repeat(500);
        let chunks = split_reply(&text, 100);
        assert_eq!(chunks.len(), 5);
        assert!(chunks.iter().all(|c| c.chars().count() <= 100));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn split_mixed_lines() {
        let text = format!("{}\n{}", "y".repeat(150), "z".repeat(50));
        let chunks = split_reply(&text, 100);
        assert!(chunks.iter().all(|c| c.chars().count() <= 100));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn truncate_keeps_short_and_ellipsizes_long() {
        assert_eq!(truncate("短", 10), "短");
        assert_eq!(truncate("abcdefg", 4), "abcd…");
    }
}
