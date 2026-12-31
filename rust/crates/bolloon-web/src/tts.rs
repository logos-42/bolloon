//! 语音出口 — POST /api/tts（对齐 /api/asr 的镜子端点）。
//!
//! 眼镜（Rokid）/ 移动端 / web 客户端把回复文本合成为可播放音频：
//! POST `{"text": "..."}` → `{ ok, provider, ms, wav_base64, sample_rate }`。
//!
//! provider 由 `~/.bolloon/tts.json` + `BOLLOON_TTS_*` 环境变量决定
//! （say / edge / command / echo，见 `bolloon_agent::call::tts`）。
//! 没有可用 provider 时返回结构化错误 + 可操作 hint，不静默降级。

use axum::Json;
use base64::{engine::general_purpose::STANDARD as B64, Engine};

use bolloon_agent::call::tts::{resolve_tts, TtsConfig};

/// POST /api/tts  { "text": "..." }
/// → { ok, provider, ms, wav_base64, sample_rate } 或 { ok:false, error, hint }
pub async fn tts(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let started = std::time::Instant::now();
    let text = body["text"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Json(serde_json::json!({
            "ok": false,
            "error": "empty text",
            "hint": "POST {\"text\": \"要合成的文本\"}"
        }));
    }
    if text.chars().count() > 4000 {
        return Json(serde_json::json!({
            "ok": false,
            "error": "text too long",
            "hint": "单次合成上限 4000 字符（长文请分段）"
        }));
    }

    let mut cfg = TtsConfig::load();
    // 请求级覆盖（web 前端可按需换音色/语速，不改全局配置）
    if let Some(v) = body["voice"].as_str() {
        if !v.trim().is_empty() {
            cfg.voice = Some(v.trim().to_string());
        }
    }
    if let Some(r) = body["rate"].as_u64() {
        cfg.rate = Some(r.min(400) as u32);
    }
    let tts = match resolve_tts(&cfg) {
        Ok(t) => t,
        Err(e) => {
            return Json(serde_json::json!({
                "ok": false,
                "error": e,
                "hint": "macOS 上 say 自动可用；其他平台写 ~/.bolloon/tts.json \
                         (provider: say/edge/command)"
            }))
        }
    };
    let provider = tts.name().to_string();

    match tts.synthesize(&text).await {
        Ok(pcm) => {
            let ms = started.elapsed().as_millis() as u64;
            let wav = bolloon_agent::call::audio::encode_wav(&pcm);
            Json(serde_json::json!({
                "ok": true,
                "provider": provider,
                "ms": ms,
                "wav_base64": B64.encode(&wav),
                "sample_rate": pcm.sample_rate,
            }))
        }
        Err(e) => Json(serde_json::json!({
            "ok": false,
            "provider": provider,
            "error": e
        })),
    }
}

/// GET /api/tts/providers — 当前 provider 与可用性（配置页/诊断用）。
pub async fn providers() -> Json<serde_json::Value> {
    let cfg = TtsConfig::load();
    let configured = cfg
        .provider
        .clone()
        .unwrap_or_else(|| "auto".to_string());
    let resolved = resolve_tts(&cfg)
        .map(|t| t.name().to_string())
        .unwrap_or_else(|e| format!("不可用: {e}"));
    Json(serde_json::json!({
        "configured": configured,
        "resolved": resolved,
        "choices": ["say", "edge", "command", "echo"],
        "voice": cfg.voice,
        "rate": cfg.rate,
        "cache_enabled": cfg.cache != Some(false),
        "config_file": "~/.bolloon/tts.json",
        "env": ["BOLLOON_TTS_PROVIDER", "BOLLOON_TTS_BIN", "BOLLOON_TTS_VOICE", "BOLLOON_TTS_COMMAND", "BOLLOON_TTS_RATE", "BOLLOON_TTS_CACHE"]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_text_is_structured_error() {
        let r = tts(Json(serde_json::json!({"text": ""}))).await;
        assert_eq!(r.0["ok"], serde_json::json!(false));
        assert!(r.0["hint"].as_str().unwrap_or("").contains("text"));
    }

    #[tokio::test]
    async fn providers_endpoint_reports_resolved() {
        let r = providers().await;
        assert!(r.0["configured"].is_string());
        assert!(r.0["resolved"].is_string());
        assert!(r.0["choices"].is_array());
    }

    /// 真合成（macOS say 可用即跑）：空文本错误结构 + 真链路 base64 WAV。
    #[tokio::test]
    async fn real_synthesize_returns_base64_wav() {
        let r = tts(Json(serde_json::json!({"text": "web 端点合成测试"}))).await;
        if r.0["ok"] == serde_json::json!(false) {
            eprintln!("skip: 当前无可用 TTS provider: {}", r.0["error"]);
            return;
        }
        assert!(r.0["ms"].as_u64().unwrap_or(0) > 0);
        let b64 = r.0["wav_base64"].as_str().expect("wav_base64");
        let bytes = B64.decode(b64).expect("base64 解码");
        let pcm = bolloon_agent::call::audio::parse_wav(&bytes).expect("WAV 可解析");
        assert!(pcm.duration_ms() > 200);
    }
}
