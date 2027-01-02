//! 眼镜端语音入口 — POST /api/asr
//!
//! 眼镜（YodaOS-Sprite / AOSP）没有可用系统 ASR：`android.speech` 的
//! RecognitionService 在本机不存在，Rokid 的 AIUIService 又是 signature 权限。
//! 所以眼镜只负责录音，转写交给 bolloon 节点：眼镜把 16k/mono/16bit WAV
//! 原始字节 POST 到这里，节点调本机 whisper.cpp 转成文本返回。
//!
//! 约定（都可用环境变量覆盖，默认指向 ~/.bolloon/asr）：
//! - BOLLOON_ASR_BIN   whisper-cli 可执行文件（默认 ~/.bolloon/asr/bin/whisper-cli）
//! - BOLLOON_ASR_MODEL ggml 模型路径（默认 ~/.bolloon/asr/models/ggml-base.bin）
//! - BOLLOON_ASR_LANG  语言（默认 zh）
//!
//! 没装 whisper 时返回明确的结构化错误，而不是假装识别成功。

use std::path::PathBuf;
use std::time::Duration;

/// 用当前激活的 OpenAI 兼容 provider 调 `/audio/transcriptions`。
/// 返回 None = 没配置 Key/BaseURL，交给本地 whisper 的错误提示。
pub(crate) async fn remote_asr(audio: &[u8]) -> Option<Json<serde_json::Value>> {
    let cfg = bolloon_llm::config_store::load();
    let p = cfg.providers.get(&cfg.active_provider)?;
    let key = std::env::var("OPENAI_API_KEY").unwrap_or_else(|_| p.api_key.clone());
    if key.trim().is_empty() || p.base_url.trim().is_empty() {
        return None;
    }
    let base = p.base_url.trim_end_matches('/');
    let url = if base.ends_with("/v1") {
        format!("{base}/audio/transcriptions")
    } else {
        format!("{base}/v1/audio/transcriptions")
    };
    let boundary = format!("----bolloon{}", chrono::Utc::now().timestamp_millis());
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let client = match crate::net_proxy::reqwest_client_from_file(Duration::from_secs(60)) {
        Ok(c) => c,
        Err(e) => {
            return Some(Json(serde_json::json!({
                "ok": false, "text": "", "error": format!("出站代理策略无效: {e}")
            })))
        }
    };
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {key}"))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .timeout(Duration::from_secs(60))
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            return Some(Json(serde_json::json!({
                "ok": false, "text": "", "error": format!("远程 ASR 请求失败: {e}")
            })))
        }
    };
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    let transcript = v["text"].as_str().unwrap_or("").trim().to_string();
    if status.is_success() && !transcript.is_empty() {
        return Some(Json(serde_json::json!({ "ok": true, "text": transcript, "via": "remote" })));
    }
    Some(Json(serde_json::json!({
        "ok": false, "text": "",
        "error": format!("远程 ASR 失败 ({status}): {}", text.chars().take(300).collect::<String>())
    })))
}

use axum::Json;
use axum::body::Bytes;

fn home() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn asr_bin() -> PathBuf {
    std::env::var("BOLLOON_ASR_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".bolloon/asr/bin/whisper-cli"))
}

fn asr_model() -> PathBuf {
    std::env::var("BOLLOON_ASR_MODEL")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".bolloon/asr/models/ggml-base.bin"))
}

fn asr_lang() -> String {
    std::env::var("BOLLOON_ASR_LANG").unwrap_or_else(|_| "zh".to_string())
}

/// POST /api/asr  (Content-Type: audio/wav, body = 完整 WAV)
/// → { ok, text, ms } 或 { ok:false, error, hint }
pub async fn asr(body: Bytes) -> Json<serde_json::Value> {
    let started = std::time::Instant::now();
    if body.is_empty() {
        return Json(serde_json::json!({
            "ok": false, "text": "", "error": "empty body",
            "hint": "眼镜端应 POST 完整 WAV (16kHz/mono/16bit)"
        }));
    }
    match transcribe_wav_bytes(&body).await {
        Ok(text) => Json(serde_json::json!({
            "ok": true,
            "text": text,
            "ms": started.elapsed().as_millis() as u64,
        })),
        Err(e) => Json(serde_json::json!({ "ok": false, "text": "", "error": e })),
    }
}

/// 供语音智能体链路复用：WAV bytes → 文本。
/// 顺序与 /api/asr 完全一致：装了本地 whisper 用本地；没装回退远程；
/// 都没有 ⇒ Err（带可操作的人话提示）。绝不返回假成功。
pub(crate) async fn transcribe_wav_bytes(body: &[u8]) -> Result<String, String> {
    let bin = asr_bin();
    let model = asr_model();
    // 手机/无 whisper 的机器：回退到用户已配置的 OpenAI 兼容 Whisper API
    if !bin.exists() || !model.exists() {
        if let Some(remote) = remote_asr(body).await {
            let v = remote.0;
            if v["ok"].as_bool().unwrap_or(false) {
                return Ok(v["text"].as_str().unwrap_or("").trim().to_string());
            }
            return Err(v["error"].as_str().unwrap_or("远程 ASR 失败").to_string());
        }
    }
    if !bin.exists() {
        return Err(format!(
            "whisper-cli 不存在: {}（设 BOLLOON_ASR_BIN，或跑 scripts/setup-asr.sh；也可在「模型」里配置 OpenAI Key 走远程转写）",
            bin.display()
        ));
    }
    if !model.exists() {
        return Err(format!(
            "ASR 模型不存在: {}（设 BOLLOON_ASR_MODEL，或跑 scripts/setup-asr.sh）",
            model.display()
        ));
    }

    // 落临时文件（whisper-cli 只吃文件路径）
    let dir = std::env::temp_dir().join("bolloon-asr");
    let _ = std::fs::create_dir_all(&dir);
    let wav_path = dir.join(format!(
        "asr-{}-{}.wav",
        std::process::id(),
        chrono::Utc::now().timestamp_millis()
    ));
    if let Err(e) = std::fs::write(&wav_path, body) {
        return Err(format!("写临时文件失败: {e}"));
    }

    let output = tokio::time::timeout(
        Duration::from_secs(90),
        {
            let mut cmd = tokio::process::Command::new(&bin);
            // dyld 兜底: whisper-cli 的动态库就装在同目录, 但安装器的 rpath 可能指向
            // 已被清理的临时目录 (2027-01-01 实测) ⇒ 显式补 DYLD_LIBRARY_PATH
            if let Some(dir) = bin.parent() {
                if dir.join("libwhisper.1.dylib").exists() || dir.join("libwhisper.dylib").exists() {
                    cmd.env("DYLD_LIBRARY_PATH", dir);
                }
            }
            cmd.arg("-m")
                .arg(&model)
                .arg("-f")
                .arg(&wav_path)
                .arg("-l")
                .arg(asr_lang())
                .arg("-nt") // 不要时间戳
                .arg("-np") // 不要进度/系统信息
                .output()
        },
    )
    .await;

    let _ = std::fs::remove_file(&wav_path);

    match output {
        Err(_) => Err("whisper 超时 (90s)".into()),
        Ok(Err(e)) => Err(format!("启动 whisper 失败: {e}")),
        Ok(Ok(out)) => {
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(format!(
                    "whisper 退出码 {:?}: {}",
                    out.status.code(),
                    stderr.chars().take(400).collect::<String>()
                ));
            }
            Ok(String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('['))
                .collect::<Vec<_>>()
                .join(" "))
        }
    }
}
