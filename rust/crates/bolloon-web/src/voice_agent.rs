//! voice_agent.rs — 实时语音操控智能体（OpenAI 模式）。
//!
//! 链路：WAV → ASR（本地 whisper / 远程转写）→ **声纹 owner 门禁** →
//!       智能体工具循环（含 computer_* 工具，截图直接进模型视觉）→ 回复 → TTS → WAV。
//!
//! 预知性：
//!   · `warm: true` ⇒ 按下说话键就预截屏（热缓存），后续 "看看屏幕" 秒回
//!   · 键鼠写操作前缓存过期自动重截（computer_use 内建）
//!
//! 声纹门禁（fail-closed）：
//!   · 没注册过声纹 ⇒ 正常对话，但 computer 键鼠写工具**没有授权**（harness 拒绝）
//!   · 注册过但不是主人 ⇒ 本轮只给只读工具面（READONLY + computer 截屏/窗口）
//!   · 主人（声纹过阈值且在 owner 名单）⇒ 完整工具面 + 把 computer 键鼠工具
//!     正式授进 grants（等同用户手动授权，持久生效，可用 /api/voiceprint/ungrant 撤销）
//!
//! 诚实边界：没有流式 ASR/流式 TTS（半实时：说完一段才转写）；打断复用前端停止逻辑。

use axum::Json;
use axum::extract::State;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::Deserialize;

use bolloon_agent::call::audio::parse_wav;
use bolloon_agent::call::tts::{resolve_tts, TtsConfig};
use bolloon_agent::call::voiceprint::VoiceprintStore;

use crate::asr::transcribe_wav_bytes;
use crate::native::{reply_with_agent_cfg, TurnOptions};
use crate::server::AppState;

use std::sync::Arc;

/// computer 键鼠写工具（owner 声纹验证通过后正式授权）
pub const COMPUTER_WRITE_TOOLS: &[&str] = &[
    "computer_click",
    "computer_scroll",
    "computer_type",
    "computer_key",
    "computer_open",
];

/// 声纹门禁结果
#[derive(Debug, Clone, PartialEq)]
enum VoiceGate {
    /// 没注册任何声纹 —— 不冒充识别结果
    None,
    /// 主人通过
    Owner(String),
    /// 注册过但不是主人
    Stranger(String),
}

fn gate_voice(pcm: &bolloon_agent::call::audio::Pcm16) -> VoiceGate {
    let store = VoiceprintStore::new();
    if store.list().is_empty() {
        return VoiceGate::None;
    }
    match store.gate_owner(pcm) {
        Ok(name) => VoiceGate::Owner(name),
        Err(e) => {
            // 区分「相似度不够」与「不在名单」：都是陌生人
            VoiceGate::Stranger(e)
        }
    }
}

#[derive(Deserialize)]
pub struct VoiceAgentRequest {
    /// 录制的 WAV（16-bit PCM；带 data: 前缀也行）。warm=true 时可省略。
    #[serde(default)]
    pub audio_base64: String,
    /// 会话 id（缺省 "voice"）
    pub session_id: Option<String>,
    /// true = 只做唤醒预热（预截屏），不跑对话
    pub warm: Option<bool>,
    /// 指定智能体 id（缺省当前激活智能体）
    pub agent_id: Option<String>,
}

fn decode_b64(s: &str) -> Result<Vec<u8>, String> {
    let raw = s.rsplit(',').next().unwrap_or(s).trim();
    B64.decode(raw).map_err(|e| format!("base64 解码失败: {e}"))
}

/// POST /api/voice/agent — 语音对话主入口
pub async fn voice_agent(
    State(st): State<AppState>,
    Json(req): Json<VoiceAgentRequest>,
) -> Json<serde_json::Value> {
    let started = std::time::Instant::now();
    // 唤醒预热：预截屏进热缓存，立刻返回（不占对话链路）
    if req.warm.unwrap_or(false) {
        let exec = bolloon_agent::computer_use::ComputerExecutor::new(Arc::new(
            std::sync::atomic::AtomicBool::new(false),
        ));
        exec.warm();
        return Json(serde_json::json!({
            "ok": true,
            "warmed": true,
            "cached": bolloon_agent::computer_use::global_cache().peek().is_some(),
        }));
    }

    let audio = match decode_b64(&req.audio_base64) {
        Ok(b) => b,
        Err(e) => return Json(serde_json::json!({ "ok": false, "error": e })),
    };
    let pcm = match parse_wav(&audio) {
        Ok(p) => p,
        Err(e) => {
            return Json(serde_json::json!({
                "ok": false,
                "error": format!("音频解析失败: {e}（需要 16-bit PCM WAV）")
            }))
        }
    };
    if pcm.duration_ms() < 400 {
        return Json(serde_json::json!({
            "ok": false,
            "error": format!("音频太短（{} ms），请按住说完再松开", pcm.duration_ms())
        }));
    }

    // 1) 声纹门禁（在 ASR 前 —— 门禁不依赖说了什么）
    let gate = gate_voice(&pcm);

    // 2) ASR
    let text = match transcribe_wav_bytes(&audio).await {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        Ok(_) => {
            return Json(serde_json::json!({
                "ok": false,
                "error": "没听清（转写为空），请靠近一点或说慢一点"
            }))
        }
        Err(e) => return Json(serde_json::json!({ "ok": false, "error": e })),
    };

    // 3) 智能体工具循环（owner 才授予键鼠）
    let sid = req
        .session_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "voice".into());
    let agent = crate::native::agent_by_id(&st, req.agent_id.as_deref()).await;
    // 用户在说话 ⇒ 主动性退让
    crate::server::touch_user_activity(&st);
    // 语音输入落盘（复用私聊记忆；刷新/切会话不丢）
    crate::native::remember_user(&st, &text, Some(&sid)).await;

    let mut opts = TurnOptions {
        session_id: sid.clone(),
        ..Default::default()
    };
    let gate_note: String;
    match &gate {
        VoiceGate::Owner(name) => {
            // 主人：正式授予键鼠工具（持久 grants；等同用户在权限页手动授权）
            let mut granted = vec![];
            for t in COMPUTER_WRITE_TOOLS {
                if bolloon_agent::grants::grant("tool", t).is_ok() {
                    granted.push(*t);
                }
            }
            gate_note = format!("声纹确认主人（{name}），已授予键鼠控制");
            tracing::info!("voice_agent: owner 声纹通过，授权 {granted:?}");
        }
        VoiceGate::Stranger(reason) => {
            // 陌生人：只读工具面（含截屏/窗口 —— 能看不能动）
            let mut read_only: Vec<String> =
                bolloon_agent::builtin_tools::READONLY_TOOL_NAMES
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
            read_only.push("computer_screenshot".into());
            read_only.push("computer_screen".into());
            opts.tool_allowlist = Some(read_only);
            gate_note = format!("声纹门禁拒绝键鼠控制：{reason}");
            tracing::warn!("voice_agent: 陌生人语音，只读面。{reason}");
        }
        VoiceGate::None => {
            gate_note =
                "尚未注册声纹：可以对话，但键鼠控制默认未授权（用 /api/voiceprint/enroll 注册主人声纹后开放）"
                    .into();
        }
    }

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reply = match reply_with_agent_cfg(&st, &text, agent.as_ref(), opts, None, cancel).await {
        Ok(r) => r,
        Err(e) => e,
    };
    if !reply.is_empty() {
        let run_stages = st.chat_runs.stages_of(&sid);
        crate::native::remember_turn(
            &st,
            &text,
            &reply,
            agent.as_ref().map(|a| a.name.as_str()),
            Some(&sid),
            true,
            &run_stages,
        )
        .await;
    }

    // 4) TTS（回复合成为 WAV；失败不吞 —— 前端退化为只显示文本）
    let mut audio_out: Option<serde_json::Value> = None;
    if !reply.is_empty() {
        let cfg = TtsConfig::load();
        if let Ok(tts) = resolve_tts(&cfg) {
            let spoken: String = reply.chars().take(1000).collect();
            if let Ok(pcm_out) = tts.synthesize(&spoken).await {
                let wav = bolloon_agent::call::audio::encode_wav(&pcm_out);
                audio_out = Some(serde_json::json!({
                    "wav_base64": B64.encode(&wav),
                    "sample_rate": pcm_out.sample_rate,
                    "provider": tts.name(),
                }));
            }
        }
    }

    let (owner_state, gate_msg) = match &gate {
        VoiceGate::Owner(n) => ("owner", format!("声纹确认主人（{n}）")),
        VoiceGate::Stranger(_) => ("stranger", gate_note.clone()),
        VoiceGate::None => ("none", gate_note.clone()),
    };

    Json(serde_json::json!({
        "ok": true,
        "transcript": text,
        "reply": reply,
        "owner": owner_state,
        "gate": gate_msg,
        "gate_note": gate_note,
        "audio": audio_out,
        "ms": started.elapsed().as_millis() as u64,
    }))
}

// ---------------------------------------------------------------------------
// 声纹注册 / 管理（owner 门禁的前置）
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct EnrollRequest {
    pub name: String,
    /// 同一人多段音频（≥3 句不同语速效果最好）
    pub samples_base64: Vec<String>,
}

/// POST /api/voiceprint/enroll — 注册/更新说话人声纹
pub async fn voiceprint_enroll(Json(req): Json<EnrollRequest>) -> Json<serde_json::Value> {
    let store = VoiceprintStore::new();
    let mut skipped = 0usize;
    let mut pcms = Vec::new();
    for s in &req.samples_base64 {
        match decode_b64(s).and_then(|b| parse_wav(&b).map_err(|e| e.to_string())) {
            Ok(p) => pcms.push(p),
            Err(_) => skipped += 1,
        }
    }
    let refs: Vec<&bolloon_agent::call::audio::Pcm16> = pcms.iter().collect();
    match store.enroll(req.name.trim(), &refs) {
        Ok(rec) => {
            Json(serde_json::json!({
                "ok": true,
                "name": rec.name,
                "samples_used": rec.samples,
                "samples_skipped": skipped,
                "total_enrolled": store.list().len(),
            }))
        }
        Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
    }
}

/// GET /api/voiceprint/list — 已注册声纹（不含嵌入向量）
pub async fn voiceprint_list() -> Json<serde_json::Value> {
    let store = VoiceprintStore::new();
    let list: Vec<serde_json::Value> = store
        .list()
        .iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name,
                "samples": r.samples,
                "updated_at": r.updated_at,
            })
        })
        .collect();
    Json(serde_json::json!({
        "ok": true,
        "speakers": list,
        "owner_names": std::env::var("BOLLOON_VOICEPRINT_OWNERS")
            .unwrap_or_else(|_| "owner".into()),
    }))
}

/// POST /api/voiceprint/remove { name }
pub async fn voiceprint_remove(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let store = VoiceprintStore::new();
    match body["name"].as_str() {
        Some(name) => match store.remove(name.trim()) {
            Ok(true) => Json(serde_json::json!({ "ok": true, "removed": name })),
            Ok(false) => Json(serde_json::json!({ "ok": false, "error": "没有这个名字的声纹" })),
            Err(e) => Json(serde_json::json!({ "ok": false, "error": e })),
        },
        None => Json(serde_json::json!({ "ok": false, "error": "缺少 name" })),
    }
}

/// POST /api/voiceprint/ungrant — 撤销声纹授予的键鼠工具（收回权限）
pub async fn voiceprint_ungrant() -> Json<serde_json::Value> {
    let mut revoked = vec![];
    for t in COMPUTER_WRITE_TOOLS {
        match bolloon_agent::grants::revoke("tool", t) {
            Ok((true, _)) => revoked.push(*t),
            _ => {}
        }
    }
    Json(serde_json::json!({ "ok": true, "revoked": revoked }))
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_tools_cover_the_mouse_keyboard_family() {
        for t in COMPUTER_WRITE_TOOLS {
            assert!(t.starts_with("computer_"), "{t}");
        }
        // 截屏/窗口是只读，不在写名单里
        assert!(!COMPUTER_WRITE_TOOLS.contains(&"computer_screenshot"));
        assert!(!COMPUTER_WRITE_TOOLS.contains(&"computer_screen"));
    }

    #[test]
    fn decode_b64_accepts_data_prefix_and_raw() {
        use base64::Engine;
        let raw = b"hello".to_vec();
        let enc = B64.encode(&raw);
        assert_eq!(decode_b64(&enc).unwrap(), raw);
        assert_eq!(decode_b64(&format!("data:audio/wav;base64,{enc}")).unwrap(), raw);
        assert!(decode_b64("!!!").is_err());
    }
}
