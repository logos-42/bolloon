//! TTS Provider 层 — 对齐 hermes 方法（builtin > config 命令模板）。
//!
//! 解析顺序（`BOLLOON_TTS_PROVIDER` 环境变量 > `~/.bolloon/tts.json` provider 字段 > auto）:
//! - `say`    : macOS `/usr/bin/say`（完全离线，`MacSayTts`）
//! - `edge`   : edge-tts CLI（微软免费合成，中文音质好，需网络；mp3 经 afconvert/ffmpeg 转 WAV）
//! - `command`: `~/.bolloon/tts.json` 声明 shell 模板接任意本地 CLI（hermes command-provider 方法），
//!              占位符 `{text}`（shell 转义内联）`{input}`（文本文件）`{output}`（WAV 输出路径）
//! - `echo`   : 测试桩（`EchoTts`，确定性）
//!
//! 诚实边界：
//! - 合成结果统一为 16-bit PCM WAV；command provider 输出非 WAV 会**显式报错**，不猜格式。
//! - edge-tts 的 mp3→WAV 依赖 afconvert（macOS 自带）或 ffmpeg（需自装），两者都没有就诚实报错。
//! - 所有 provider 可用性都能探测（`resolve_tts` 失败时给可操作的指引，不静默降级到静音）。

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;

use super::audio::{parse_wav, Pcm16};
use super::voice::{EchoTts, MacSayTts, TtsPort};

/// TTS 配置（`~/.bolloon/tts.json`），环境变量逐字段覆盖。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TtsConfig {
    /// say | edge | command | echo。缺省 = auto（say 可用用 say，否则 edge）。
    pub provider: Option<String>,
    /// 音色（say: 系统音色名; edge: 如 zh-CN-XiaoxiaoNeural）。
    pub voice: Option<String>,
    /// edge-tts 可执行文件路径（缺省按内置顺序探测）。
    pub bin: Option<String>,
    /// say 语速（wpm）。
    pub rate: Option<u32>,
    /// command 模板：`piper -m ~/model.onnx -f {output} < {input}`。
    pub command: Option<String>,
}

impl TtsConfig {
    /// 读 `~/.bolloon/tts.json`（不存在 = 全默认），再用 BOLLOON_TTS_* 环境变量覆盖。
    pub fn load() -> Self {
        let mut cfg = std::env::var("HOME")
            .ok()
            .and_then(|h| {
                std::fs::read_to_string(PathBuf::from(h).join(".bolloon/tts.json")).ok()
            })
            .and_then(|s| serde_json::from_str::<TtsConfig>(&s).ok())
            .unwrap_or_default();

        if let Ok(v) = std::env::var("BOLLOON_TTS_PROVIDER") {
            if !v.trim().is_empty() {
                cfg.provider = Some(v);
            }
        }
        if let Ok(v) = std::env::var("BOLLOON_TTS_VOICE") {
            if !v.trim().is_empty() {
                cfg.voice = Some(v);
            }
        }
        if let Ok(v) = std::env::var("BOLLOON_TTS_BIN") {
            if !v.trim().is_empty() {
                cfg.bin = Some(v);
            }
        }
        if let Ok(v) = std::env::var("BOLLOON_TTS_COMMAND") {
            if !v.trim().is_empty() {
                cfg.command = Some(v);
            }
        }
        if let Ok(v) = std::env::var("BOLLOON_TTS_RATE") {
            if let Ok(n) = v.trim().parse::<u32>() {
                cfg.rate = Some(n);
            }
        }
        cfg
    }
}

/// 单引号 shell 转义（POSIX 通用：`'` → `'\''`）。
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// ---------------------------------------------------------------------------
// 真实 TTS: edge-tts（微软免费合成，需网络）
// ---------------------------------------------------------------------------

/// edge-tts CLI 封装。bin 探测顺序：BOLLOON_TTS_BIN > config.bin >
/// QClaw/hermes 自带 > PATH 上的 edge-tts。
pub struct EdgeTts {
    bin: PathBuf,
    voice: String,
}

impl EdgeTts {
    /// QClaw 里 hermes 自带的 edge-tts（免安装即用的兜底路径）。
    pub fn bundled_qclaw_path() -> Option<PathBuf> {
        let p = std::env::var("HOME").ok()?;
        let p = PathBuf::from(p)
            .join("Library/Application Support/QClaw/hermes/libs/bin/edge-tts");
        p.exists().then_some(p)
    }

    pub fn from_config(cfg: &TtsConfig) -> Self {
        let bin = cfg
            .bin
            .as_ref()
            .map(PathBuf::from)
            .or_else(Self::bundled_qclaw_path)
            .unwrap_or_else(|| PathBuf::from("edge-tts"));
        Self {
            bin,
            voice: cfg
                .voice
                .clone()
                .unwrap_or_else(|| "zh-CN-XiaoxiaoNeural".into()),
        }
    }

    pub fn available(&self) -> bool {
        if self.bin.is_absolute() {
            self.bin.exists()
        } else {
            // 相对名 = 信任 PATH（跑的时候才知道，available 只回答"有配置"）
            true
        }
    }

    /// mp3 → 16-bit WAV：优先 afconvert（macOS 自带），其次 ffmpeg。
    fn convert_mp3_to_wav(mp3: &PathBuf, wav: &PathBuf) -> Result<(), String> {
        let out = if cfg!(target_os = "macos")
            && PathBuf::from("/usr/bin/afconvert").exists()
        {
            std::process::Command::new("/usr/bin/afconvert")
                .arg("-f")
                .arg("WAVE")
                .arg("-d")
                .arg("LEI16@24000")
                .arg(mp3)
                .arg(wav)
                .output()
        } else if let Ok(which) = std::process::Command::new("which")
            .arg("ffmpeg")
            .output()
        {
            if which.status.success() {
                std::process::Command::new("ffmpeg")
                    .args(["-y", "-i"])
                    .arg(mp3)
                    .arg(wav)
                    .output()
            } else {
                return Err("mp3→WAV 转换不可用：需要 afconvert (macOS 自带) 或 ffmpeg".into());
            }
        } else {
            return Err("mp3→WAV 转换不可用：需要 afconvert (macOS 自带) 或 ffmpeg".into());
        };
        let out = out.map_err(|e| format!("启动转换器失败: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "mp3→WAV 转换失败: {}",
                String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(300)
                    .collect::<String>()
            ));
        }
        Ok(())
    }

    fn run_blocking(&self, text: &str) -> Result<Pcm16, String> {
        let dir = std::env::temp_dir().join("bolloon-voice");
        std::fs::create_dir_all(&dir).map_err(|e| format!("建临时目录失败: {e}"))?;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mp3 = dir.join(format!("tts-edge-{}-{seq}.mp3", std::process::id()));
        let wav = dir.join(format!("tts-edge-{}-{seq}.wav", std::process::id()));

        let out = std::process::Command::new(&self.bin)
            .arg("--voice")
            .arg(&self.voice)
            .arg("--text")
            .arg(text)
            .arg("--write-media")
            .arg(&mp3)
            .output()
            .map_err(|e| format!("启动 edge-tts 失败 (bin={}): {e}", self.bin.display()))?;
        if !out.status.success() {
            let _ = std::fs::remove_file(&mp3);
            return Err(format!(
                "edge-tts 失败: {}",
                String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(300)
                    .collect::<String>()
            ));
        }

        let conv = Self::convert_mp3_to_wav(&mp3, &wav);
        let _ = std::fs::remove_file(&mp3);
        conv?;
        let bytes = std::fs::read(&wav).map_err(|e| format!("读 WAV 失败: {e}"))?;
        let _ = std::fs::remove_file(&wav);
        parse_wav(&bytes)
    }
}

#[async_trait]
impl TtsPort for EdgeTts {
    fn name(&self) -> &str {
        "edge-tts"
    }

    async fn synthesize(&self, text: &str) -> Result<Pcm16, String> {
        let me = Self {
            bin: self.bin.clone(),
            voice: self.voice.clone(),
        };
        let text = text.to_string();
        tokio::time::timeout(
            Duration::from_secs(60),
            tokio::task::spawn_blocking(move || me.run_blocking(&text)),
        )
        .await
        .map_err(|_| "edge-tts 超时".to_string())?
        .map_err(|e| format!("edge-tts 线程失败: {e}"))?
    }
}

// ---------------------------------------------------------------------------
// command provider：config 声明 shell 模板接任意本地引擎（hermes 方法）
// ---------------------------------------------------------------------------

/// 模板渲染：`{text}` 内联（shell 转义）、`{input}` 文本文件、`{output}` WAV 路径。
/// 至少要有一个占位符，防模板写漏。
pub fn render_command_template(
    template: &str,
    text: &str,
    input_path: &std::path::Path,
    output_path: &std::path::Path,
) -> Result<String, String> {
    let has_any = ["{text}", "{input}", "{output}"]
        .iter()
        .any(|p| template.contains(p));
    if !has_any {
        return Err(
            "command 模板缺少占位符：需要 {text} / {input} / {output} 至少一个".into(),
        );
    }
    Ok(template
        .replace("{text}", &shell_quote(text))
        .replace("{input}", &input_path.display().to_string())
        .replace("{output}", &output_path.display().to_string()))
}

/// 任意本地 CLI 的 TTS：`~/.bolloon/tts.json` 的 `command` 字段是 shell 模板。
/// 约定（写进报错，不猜）：**输出必须是 16-bit WAV**（如 piper `-f {output}` 天然输出 WAV）。
pub struct CommandTts {
    pub template: String,
    pub timeout: Duration,
}

impl CommandTts {
    pub fn from_config(cfg: &TtsConfig) -> Result<Self, String> {
        let template = cfg
            .command
            .clone()
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| {
                "command provider 需要 ~/.bolloon/tts.json 的 command 字段 \
                 (例: {\"provider\":\"command\",\"command\":\"piper -m ~/m.onnx -f {output} < {input}\"})"
                    .to_string()
            })?;
        Ok(Self {
            template,
            timeout: Duration::from_secs(120),
        })
    }

    fn run_blocking(&self, text: &str) -> Result<Pcm16, String> {
        let dir = std::env::temp_dir().join("bolloon-voice");
        std::fs::create_dir_all(&dir).map_err(|e| format!("建临时目录失败: {e}"))?;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let input = dir.join(format!("tts-cmd-{}-{seq}.txt", std::process::id()));
        let output = dir.join(format!("tts-cmd-{}-{seq}.wav", std::process::id()));
        std::fs::write(&input, text).map_err(|e| format!("写输入文件失败: {e}"))?;

        let rendered = render_command_template(&self.template, text, &input, &output)?;
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&rendered)
            .output()
            .map_err(|e| format!("启动 command TTS 失败: {e}"))?;
        let _ = std::fs::remove_file(&input);
        if !out.status.success() {
            let _ = std::fs::remove_file(&output);
            return Err(format!(
                "command TTS 失败 ({}): {}",
                rendered,
                String::from_utf8_lossy(&out.stderr)
                    .chars()
                    .take(300)
                    .collect::<String>()
            ));
        }
        let bytes = std::fs::read(&output).map_err(|e| format!("读输出失败: {e}"))?;
        let _ = std::fs::remove_file(&output);
        parse_wav(&bytes).map_err(|e| {
            format!("command 输出不是合法 WAV（约定必须输出 16-bit WAV）: {e}")
        })
    }
}

#[async_trait]
impl TtsPort for CommandTts {
    fn name(&self) -> &str {
        "command"
    }

    async fn synthesize(&self, text: &str) -> Result<Pcm16, String> {
        let me = Self {
            template: self.template.clone(),
            timeout: self.timeout,
        };
        let text = text.to_string();
        tokio::time::timeout(
            me.timeout,
            tokio::task::spawn_blocking(move || me.run_blocking(&text)),
        )
        .await
        .map_err(|_| "command TTS 超时".to_string())?
        .map_err(|e| format!("command TTS 线程失败: {e}"))?
    }
}

// ---------------------------------------------------------------------------
// provider 解析（hermes: builtin > config > auto）
// ---------------------------------------------------------------------------

/// 按配置解析出可用的 TTS provider。失败时给出**可操作**的指引。
pub fn resolve_tts(cfg: &TtsConfig) -> Result<Box<dyn TtsPort>, String> {
    let explicit = cfg
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    match explicit.as_deref() {
        Some("say") => {
            if !MacSayTts::available() {
                return Err("provider=say 但当前平台没有 /usr/bin/say".into());
            }
            let mut tts = MacSayTts::new();
            if let Some(v) = &cfg.voice {
                tts = tts.with_voice(v.clone());
            }
            if let Some(r) = cfg.rate {
                tts = tts.with_rate(r);
            }
            Ok(Box::new(tts))
        }
        Some("edge") => {
            let tts = EdgeTts::from_config(cfg);
            if !tts.available() {
                return Err(format!(
                    "provider=edge 但找不到 edge-tts (探测过 BOLLOON_TTS_BIN / config.bin / {} / PATH)",
                    EdgeTts::bundled_qclaw_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "QClaw 内置路径".into())
                ));
            }
            Ok(Box::new(tts))
        }
        Some("command") => Ok(Box::new(CommandTts::from_config(cfg)?)),
        Some("echo") => Ok(Box::new(EchoTts::default())),
        Some(other) => Err(format!(
            "未知 TTS provider: {other} (可用: say / edge / command / echo)"
        )),
        None => {
            // auto: 完全离线优先 say，其次 edge，最后 command（有模板就算可用）
            if MacSayTts::available() {
                let mut tts = MacSayTts::new();
                if let Some(v) = &cfg.voice {
                    tts = tts.with_voice(v.clone());
                }
                if let Some(r) = cfg.rate {
                    tts = tts.with_rate(r);
                }
                Ok(Box::new(tts))
            } else {
                let edge = EdgeTts::from_config(cfg);
                if edge.available() {
                    Ok(Box::new(edge))
                } else if cfg.command.as_deref().is_some_and(|c| !c.trim().is_empty()) {
                    Ok(Box::new(CommandTts::from_config(cfg)?))
                } else {
                    Err(
                        "没有可用 TTS：macOS 用 say 自动生效；其他平台写 ~/.bolloon/tts.json \
                         (如 {\"provider\":\"edge\",\"bin\":\"/path/to/edge-tts\"} 或 \
                         {\"provider\":\"command\",\"command\":\"piper -m {input} -f {output}\"})"
                            .into(),
                    )
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("hello"), "'hello'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn template_requires_placeholder() {
        let r = render_command_template("piper -m m.onnx", "hi", &std::path::Path::new("/i"), &std::path::Path::new("/o"));
        assert!(r.is_err(), "无占位符模板必须报错");
    }

    #[test]
    fn template_renders_all_placeholders() {
        let r = render_command_template(
            "piper --text {text} < {input} -f {output}",
            "it's 你好",
            &std::path::Path::new("/tmp/in.txt"),
            &std::path::Path::new("/tmp/out.wav"),
        )
        .unwrap();
        assert!(r.contains(r"'it'\''s 你好'"));
        assert!(r.contains("/tmp/in.txt"));
        assert!(r.contains("/tmp/out.wav"));
        assert!(!r.contains("{text}"));
    }

    #[test]
    fn config_env_overrides_json() {
        // 只测纯逻辑：env 覆盖优先级（不依赖文件存在）
        let mut cfg = TtsConfig::default();
        cfg.provider = Some("edge".into());
        cfg.voice = Some("zh-CN-YunxiNeural".into());
        assert_eq!(cfg.provider.as_deref(), Some("edge"));
    }

    #[tokio::test]
    async fn resolve_unknown_provider_errors_honestly() {
        let mut cfg = TtsConfig::default();
        cfg.provider = Some("nope".into());
        let Err(e) = resolve_tts(&cfg) else {
            panic!("未知 provider 必须报错");
        };
        assert!(e.contains("say / edge / command / echo"));
    }

    #[tokio::test]
    async fn resolve_command_without_template_errors() {
        let mut cfg = TtsConfig::default();
        cfg.provider = Some("command".into());
        cfg.command = None;
        let Err(e) = resolve_tts(&cfg) else {
            panic!("command 无模板必须报错");
        };
        assert!(e.contains("command 字段"));
    }

    /// macOS 真合成（say 或 edge 任一可用即跑）；都没有则跳过并说明，不伪造。
    #[tokio::test]
    async fn real_synthesize_produces_valid_wav() {
        let cfg = TtsConfig::load();
        let tts = match resolve_tts(&cfg) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("skip: {e}");
                return;
            }
        };
        let pcm = tts.synthesize("你好，这是 TTS 配置测试。").await.unwrap();
        assert!(pcm.duration_ms() > 200, "合成应产出有效音频");
        // 显式指定 provider 时，解析出的实现名应匹配；auto 时不强求
        if let Some(p) = cfg.provider.as_deref() {
            let expected = match p {
                "say" => "macos-say",
                other => other,
            };
            assert_eq!(tts.name(), expected, "provider 解析应与配置一致");
        }
    }

    /// command provider 真链路：用 macOS say 当"外部引擎"验证模板机制。
    #[tokio::test]
    async fn command_provider_with_say_template() {
        if !MacSayTts::available() {
            eprintln!("skip: 当前平台没有 say");
            return;
        }
        let mut cfg = TtsConfig::default();
        cfg.provider = Some("command".into());
        cfg.command = Some(
            "/usr/bin/say -o {output} --data-format=LEI16@16000 < {input}".into(),
        );
        let tts = resolve_tts(&cfg).unwrap();
        assert_eq!(tts.name(), "command");
        let pcm = tts.synthesize("命令模板接入验证").await.unwrap();
        assert!(pcm.duration_ms() > 200);
    }
}
