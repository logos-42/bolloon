//! LLM 调用失败分类 + 自动 fallback 链 + 费用不足提醒。
//!
//! 职责（架构分层: 这是**业务判断**, 不进 kernel/harness）:
//! - `classify_llm_error`: 把 `LlmError` 的 Display 文本分成可重试/不可重试类
//! - `is_retryable`: fallback 链的准入判断（参数错/配置错重试无意义, 换家也不行）
//! - `notify_llm_error`: 失败落 route-errors.jsonl + kernel 事件面;
//!   **费用不足**类额外记「API 费用不足」事件 (前端模型池/终端都读同一份事件面)
//! - `decorate_user_error`: 返回给聊天的错误文案加人话前缀 (💸 费用不足 → 明说)

/// 错误类别（按可操作性划分）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmErrClass {
    /// 费用不足 / 欠费 / quota 用尽
    Quota,
    /// 认证失败 (401/403)
    Auth,
    /// 限流 (429)
    RateLimit,
    /// 超时
    Timeout,
    /// 上游服务端错误 (5xx)
    Server,
    /// 网络层 (连不上/DNS/断连)
    Network,
    /// 参数/模型名/配置错 — 换家重试无意义
    Other,
}

/// 从 `LlmError` 的 Display 文本里抠出 HTTP 状态码（格式: `HTTP {status}: {body}`）。
fn http_status(err: &str) -> Option<u16> {
    let rest = err.strip_prefix("HTTP ")?;
    let code = rest.split(':').next()?.trim().parse::<u16>().ok()?;
    Some(code)
}

/// 错误分类。识别顺序: 关键词 → 状态码 → 文本前缀。
pub fn classify_llm_error(err: &str) -> LlmErrClass {
    let low = err.to_lowercase();
    // 费用不足: 各家文案不同, 抓常见关键词（先于 429 判断, 有的家用 429 报 quota）
    for kw in [
        "insufficient",
        "quota",
        "exceeded your current balance",
        "billing",
        "arrears",
        "欠费",
        "余额不足",
        "费用不足",
        "余额已用尽",
    ] {
        if low.contains(kw) {
            return LlmErrClass::Quota;
        }
    }
    match http_status(err) {
        Some(401 | 403) => return LlmErrClass::Auth,
        Some(402) => return LlmErrClass::Quota,
        Some(429) => return LlmErrClass::RateLimit,
        Some(s) if (500..600).contains(&s) => return LlmErrClass::Server,
        Some(400 | 404 | 422) => return LlmErrClass::Other,
        _ => {}
    }
    if low.contains("超时") || low.contains("timed out") || low.contains("timeout") {
        return LlmErrClass::Timeout;
    }
    if low.starts_with("网络错误")
        || low.contains("connect")
        || low.contains("dns")
        || low.contains("network")
        || low.contains("connection")
    {
        return LlmErrClass::Network;
    }
    if low.starts_with("配置错误") || low.starts_with("响应解析失败") {
        return LlmErrClass::Other;
    }
    LlmErrClass::Other
}

/// 是否值得换 provider 重试（Other = 参数/模型名/配置错, 换家也一样失败）
pub fn is_retryable(err: &str) -> bool {
    !matches!(classify_llm_error(err), LlmErrClass::Other)
}

/// 类别的人话标签（错误文案/事件里用）
pub fn class_label(c: LlmErrClass) -> &'static str {
    match c {
        LlmErrClass::Quota => "费用不足",
        LlmErrClass::Auth => "认证失败",
        LlmErrClass::RateLimit => "限流",
        LlmErrClass::Timeout => "超时",
        LlmErrClass::Server => "上游服务错误",
        LlmErrClass::Network => "网络错误",
        LlmErrClass::Other => "请求错误",
    }
}

/// 返回给聊天的错误文案: 费用不足加 💸 前缀 + 可操作提示, 其余加类别标签。
pub fn decorate_user_error(err: &str) -> String {
    match classify_llm_error(err) {
        LlmErrClass::Quota => format!(
            "💸 API 费用不足（{err}）— 去 provider 后台充值, 或在「模型池」换一家已配好 key 的供应商"
        ),
        LlmErrClass::Auth => format!("🔑 认证失败（{err}）— 检查这家 provider 的 API Key"),
        other => format!("{}：{err}", class_label(other)),
    }
}

/// 调用失败落事件面：route-errors.jsonl + kernel 事件。
/// 费用不足类 title 固定「API 费用不足」, 终端/模型池读同一份事件面就能看到。
pub fn notify_llm_error(task: &str, session: &str, agent: &str, provider: &str, model: &str, err: &str) {
    let cls = classify_llm_error(err);
    crate::feature_pack::record_error(
        provider,
        err,
        serde_json::json!({
            "task": task, "session": session, "agent": agent,
            "model": model, "class": class_label(cls),
        }),
    );
    let title = match cls {
        LlmErrClass::Quota => "API 费用不足",
        _ => "模型调用失败",
    };
    crate::kernel_bus::record_event(
        "agent",
        "error",
        &format!("{title} {provider}/{model} ({}): {}", class_label(cls), {
            let e: String = err.chars().take(160).collect();
            e
        }),
        serde_json::json!({
            "task": task, "session": session, "agent": agent,
            "provider": provider, "model": model, "class": class_label(cls),
        }),
    );
    // A6: Quota / Auth 类严重错误同步进系统通知（mention 级，受偏好分级与开关约束）
    if matches!(cls, LlmErrClass::Quota | LlmErrClass::Auth) {
        let e: String = err.chars().take(160).collect();
        let req = crate::system_notify::EmitRequest {
            level: "mention".into(),
            title: title.to_string(),
            body: format!("{provider}/{model}: {e}"),
            mode: "all".into(),
            force: false,
        };
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn_blocking(move || {
                let _ = crate::system_notify::emit_sync(&req);
            });
        } else {
            let _ = crate::system_notify::emit_sync(&req);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_quota_by_keywords() {
        assert_eq!(
            classify_llm_error("HTTP 403: This request has been rejected due to insufficient credits"),
            LlmErrClass::Quota
        );
        assert_eq!(classify_llm_error("HTTP 429: You exceeded your current quota"), LlmErrClass::Quota);
        assert_eq!(classify_llm_error("HTTP 400: 余额不足，请充值"), LlmErrClass::Quota);
    }

    #[test]
    fn classify_by_status() {
        assert_eq!(classify_llm_error("HTTP 401: Unauthorized"), LlmErrClass::Auth);
        assert_eq!(classify_llm_error("HTTP 402: Payment Required"), LlmErrClass::Quota);
        assert_eq!(classify_llm_error("HTTP 429: slow down"), LlmErrClass::RateLimit);
        assert_eq!(classify_llm_error("HTTP 503: upstream"), LlmErrClass::Server);
        assert_eq!(classify_llm_error("HTTP 400: model not found"), LlmErrClass::Other);
        assert_eq!(classify_llm_error("HTTP 404: no such model"), LlmErrClass::Other);
    }

    #[test]
    fn classify_by_prefix() {
        assert_eq!(classify_llm_error("请求超时"), LlmErrClass::Timeout);
        assert_eq!(classify_llm_error("网络错误: connection refused"), LlmErrClass::Network);
        assert_eq!(classify_llm_error("配置错误: 没有 key"), LlmErrClass::Other);
        assert_eq!(classify_llm_error("响应解析失败: bad json"), LlmErrClass::Other);
    }

    #[test]
    fn retryable_matrix() {
        assert!(is_retryable("HTTP 402: Payment Required"));
        assert!(is_retryable("HTTP 401: Unauthorized"));
        assert!(is_retryable("HTTP 429: rate limited"));
        assert!(is_retryable("请求超时"));
        assert!(is_retryable("HTTP 500: oops"));
        assert!(is_retryable("网络错误: refused"));
        assert!(!is_retryable("HTTP 400: bad model name"));
        assert!(!is_retryable("配置错误: no key"));
    }

    #[test]
    fn decorate_quota_is_actionable() {
        let s = decorate_user_error("HTTP 402: insufficient balance");
        assert!(s.contains("💸"), "费用不足要有 💸 前缀: {s}");
        assert!(s.contains("充值") && s.contains("模型池"), "要给可操作指引: {s}");
        let s2 = decorate_user_error("HTTP 400: bad model");
        assert!(!s2.contains("💸"));
    }
}
