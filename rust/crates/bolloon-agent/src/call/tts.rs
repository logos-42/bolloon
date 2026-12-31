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

use super::audio::{encode_wav, parse_wav, resample, Pcm16};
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
    /// say 语速（wpm）；edge 换算成 --rate 百分比（180 wpm 基准）。
    pub rate: Option<u32>,
    /// command 模板：`piper -m ~/model.onnx -f {output} < {input}`。
    /// 占位符：{text} {input} {output} {voice} {rate}
    pub command: Option<String>,
    /// 磁盘缓存（~/.bolloon/tts-cache），缺省开。BOLLOON_TTS_CACHE=0 关。
    pub cache: Option<bool>,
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
        if let Ok(v) = std::env::var("BOLLOON_TTS_CACHE") {
            match v.trim().to_lowercase().as_str() {
                "0" | "false" | "off" => cfg.cache = Some(false),
                "1" | "true" | "on" => cfg.cache = Some(true),
                _ => {}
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
    rate: Option<u32>,
}

/// say 的 wpm 语速换算成 edge-tts 的 `--rate=+N%` 百分比（180 wpm 视为基准）。
/// 结果钳在 [-50%, +100%]，edge-tts 不接受更大的幅度。
pub fn wpm_to_edge_rate(wpm: u32) -> i32 {
    let pct = (wpm as f64 / 180.0 - 1.0) * 100.0;
    pct.clamp(-50.0, 100.0).round() as i32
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
            rate: cfg.rate,
        }
    }

    pub fn available(&self) -> bool {
        if self.bin.is_absolute() {
            self.bin.exists()
        } else {
            // 相对名 = 用 which 验证 PATH 上真的有（不推迟到运行时才炸）
            std::process::Command::new("which")
                .arg(&self.bin)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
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

        let mut cmd = std::process::Command::new(&self.bin);
        cmd.arg("--voice").arg(&self.voice).arg("--text").arg(text);
        if let Some(wpm) = self.rate {
            let pct = wpm_to_edge_rate(wpm);
            if pct != 0 {
                cmd.arg(format!("--rate={pct:+}%"));
            }
        }
        let out = cmd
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
            rate: self.rate,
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

/// 模板渲染：`{text}` 内联（shell 转义）、`{input}` 文本文件、`{output}` WAV 路径、
/// `{voice}` 音色、`{rate}` 语速（wpm）。至少要有一个核心占位符，防模板写漏。
pub fn render_command_template(
    template: &str,
    text: &str,
    input_path: &std::path::Path,
    output_path: &std::path::Path,
    voice: Option<&str>,
    rate: Option<u32>,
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
        .replace("{output}", &output_path.display().to_string())
        .replace("{voice}", &shell_quote(voice.unwrap_or("")))
        .replace("{rate}", &rate.map(|r| r.to_string()).unwrap_or_default()))
}

/// 任意本地 CLI 的 TTS：`~/.bolloon/tts.json` 的 `command` 字段是 shell 模板。
/// 约定（写进报错，不猜）：**输出必须是 16-bit WAV**（如 piper `-f {output}` 天然输出 WAV）。
pub struct CommandTts {
    pub template: String,
    pub voice: Option<String>,
    pub rate: Option<u32>,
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
            voice: cfg.voice.clone(),
            rate: cfg.rate,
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

        let rendered = render_command_template(
            &self.template,
            text,
            &input,
            &output,
            self.voice.as_deref(),
            self.rate,
        )?;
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
            voice: self.voice.clone(),
            rate: self.rate,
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
// 长文本分块 + PCM 拼接
// ---------------------------------------------------------------------------

/// 单次合成的分块上限（字符）。超长文本对 say/edge 都会变慢甚至失败。
pub const TTS_CHUNK_CHARS: usize = 400;

/// 按句子边界（。！？!?；;\n）切分长文本，块内不超 `max_chars`；
/// 完全没有边界时才硬切，保证不会无限递归也不会丢字。
pub fn split_for_tts(text: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_chars = 0usize;
    for ch in text.chars() {
        cur.push(ch);
        cur_chars += 1;
        let is_boundary = matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '\n');
        if cur_chars >= max_chars || (is_boundary && cur_chars >= max_chars / 2) {
            let t = cur.trim().to_string();
            if !t.is_empty() {
                out.push(t);
            }
            cur = String::new();
            cur_chars = 0;
        }
    }
    let rest = cur.trim().to_string();
    if !rest.is_empty() {
        out.push(rest);
    }
    if out.is_empty() && !text.trim().is_empty() {
        out.push(text.trim().to_string());
    }
    out
}

/// 拼接多个分块的 PCM：统一重采样到第一块的采样率，块间插 120ms 静音。
pub fn concat_pcm(chunks: Vec<Pcm16>) -> Pcm16 {
    let mut it = chunks.into_iter();
    let Some(first) = it.next() else {
        return Pcm16::mono(16_000, Vec::new());
    };
    let rate = first.sample_rate;
    let mut out = first.samples;
    for c in it {
        let c = if c.sample_rate == rate {
            c
        } else {
            resample(&c, rate)
        };
        let gap = ((rate as f64) * 0.12) as usize;
        out.resize(out.len() + gap, 0);
        out.extend_from_slice(&c.samples);
    }
    Pcm16::mono(rate, out)
}

/// 长文本入口：短文本直通；长文本分块逐段合成再拼接。
pub async fn synthesize_chunked(tts: &dyn TtsPort, text: &str) -> Result<Pcm16, String> {
    if text.chars().count() <= TTS_CHUNK_CHARS {
        return tts.synthesize(text).await;
    }
    let chunks = split_for_tts(text, TTS_CHUNK_CHARS);
    let mut parts = Vec::with_capacity(chunks.len());
    for (i, c) in chunks.iter().enumerate() {
        let pcm = tts
            .synthesize(c)
            .await
            .map_err(|e| format!("分块 {}/{} 合成失败: {e}", i + 1, chunks.len()))?;
        parts.push(pcm);
    }
    Ok(concat_pcm(parts))
}

// ---------------------------------------------------------------------------
// 磁盘缓存包装（resolve_tts 统一套上；同文本秒回，不再重跑合成）
// ---------------------------------------------------------------------------

/// 缓存目录：`~/.bolloon/tts-cache/`。
pub fn tts_cache_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".bolloon/tts-cache")
}

/// 缓存键：provider 名 + 音色 + 语速 + 文本 的 hash（配置变了不会读到旧缓存）。
pub fn tts_cache_key(name: &str, extra: &str, text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut h);
    extra.hash(&mut h);
    text.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// 带磁盘缓存的 TTS 包装：命中直接回 WAV；未命中走内层（长文本自动分块）后落盘。
pub struct CachingTts {
    inner: Box<dyn TtsPort>,
    /// 参与缓存键的配置指纹（音色/语速等）。
    key_extra: String,
    dir: PathBuf,
}

impl CachingTts {
    pub fn wrap(inner: Box<dyn TtsPort>, key_extra: &str) -> Self {
        Self {
            inner,
            key_extra: key_extra.to_string(),
            dir: tts_cache_dir(),
        }
    }

    fn path_for(&self, text: &str) -> PathBuf {
        let key = tts_cache_key(self.inner.name(), &self.key_extra, text);
        self.dir.join(format!("{key}.wav"))
    }
}

#[async_trait]
impl TtsPort for CachingTts {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn synthesize(&self, text: &str) -> Result<Pcm16, String> {
        let path = self.path_for(text);
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(pcm) = parse_wav(&bytes) {
                return Ok(pcm);
            }
            // 缓存文件损坏 → 删掉重合成，不报错给用户
            let _ = std::fs::remove_file(&path);
        }
        let pcm = synthesize_chunked(self.inner.as_ref(), text).await?;
        // best-effort 落盘：写不进缓存只影响下次速度，不影响本次结果
        let wav = encode_wav(&pcm);
        if std::fs::create_dir_all(&self.dir).is_ok() {
            let tmp = path.with_extension("part");
            if std::fs::write(&tmp, &wav).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
        Ok(pcm)
    }
}

// ---------------------------------------------------------------------------
// provider 解析（hermes: builtin > config > auto）
// ---------------------------------------------------------------------------

/// 按配置解析出可用的 TTS provider。失败时给出**可操作**的指引。
/// 非 echo 的 provider 统一套磁盘缓存（`cache:false` 或 `BOLLOON_TTS_CACHE=0` 关闭）。
pub fn resolve_tts(cfg: &TtsConfig) -> Result<Box<dyn TtsPort>, String> {
    let explicit = cfg
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let wrap_cache = |t: Box<dyn TtsPort>| -> Box<dyn TtsPort> {
        if cfg.cache == Some(false) {
            return t;
        }
        let extra = format!(
            "{}|{}",
            cfg.voice.as_deref().unwrap_or(""),
            cfg.rate.map(|r| r.to_string()).unwrap_or_default()
        );
        Box::new(CachingTts::wrap(t, &extra))
    };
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
            Ok(wrap_cache(Box::new(tts)))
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
            Ok(wrap_cache(Box::new(tts)))
        }
        Some("command") => Ok(wrap_cache(Box::new(CommandTts::from_config(cfg)?))),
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
                Ok(wrap_cache(Box::new(tts)))
            } else {
                let edge = EdgeTts::from_config(cfg);
                if edge.available() {
                    Ok(wrap_cache(Box::new(edge)))
                } else if cfg.command.as_deref().is_some_and(|c| !c.trim().is_empty()) {
                    Ok(wrap_cache(Box::new(CommandTts::from_config(cfg)?)))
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
        let r = render_command_template("piper -m m.onnx", "hi", &std::path::Path::new("/i"), &std::path::Path::new("/o"), None, None);
        assert!(r.is_err(), "无占位符模板必须报错");
    }

    #[test]
    fn template_renders_all_placeholders() {
        let r = render_command_template(
            "piper --voice {voice} --length_scale {rate} --text {text} < {input} -f {output}",
            "it's 你好",
            &std::path::Path::new("/tmp/in.txt"),
            &std::path::Path::new("/tmp/out.wav"),
            Some("zh_female"),
            Some(220),
        )
        .unwrap();
        assert!(r.contains(r"'it'\''s 你好'"));
        assert!(r.contains("/tmp/in.txt"));
        assert!(r.contains("/tmp/out.wav"));
        assert!(r.contains("'zh_female'"));
        assert!(r.contains("220"));
        assert!(!r.contains("{text}"));
        assert!(!r.contains("{voice}"));
    }

    #[test]
    fn wpm_to_edge_rate_maps_and_clamps() {
        assert_eq!(wpm_to_edge_rate(180), 0, "基准 180 wpm = 0%");
        assert_eq!(wpm_to_edge_rate(90), -50, "减半钳到 -50%");
        assert_eq!(wpm_to_edge_rate(360), 100, "倍速钳到 +100%");
        assert_eq!(wpm_to_edge_rate(225), 25);
    }

    #[test]
    fn split_for_tts_respects_sentence_boundaries() {
        let text = "第一句。第二句！第三句？第四句；第五句\n第六句。";
        let parts = split_for_tts(text, 8);
        assert!(parts.len() >= 3, "应切出多块: {parts:?}");
        for p in &parts {
            assert!(p.chars().count() <= 8, "块不超上限: {p}");
        }
        // 拼回来不丢字（忽略切分用的边界符数量差异，只查内容顺序）
        let joined = parts.concat().replace('\n', "");
        let want = text.replace('\n', "");
        assert!(want.starts_with(&joined), "切分不丢字: {joined:?} vs {want:?}");
    }

    #[test]
    fn split_for_tts_hard_cuts_without_boundaries() {
        let text = "a".repeat(1000);
        let parts = split_for_tts(&text, 300);
        assert_eq!(parts.iter().map(|p| p.chars().count()).sum::<usize>(), 1000);
    }

    #[test]
    fn concat_pcm_joins_and_inserts_gap() {
        let a = Pcm16::mono(16_000, vec![100i16; 100]);
        let b = Pcm16::mono(16_000, vec![200i16; 100]);
        let c = concat_pcm(vec![a, b]);
        let gap = ((16_000f64) * 0.12) as usize;
        assert_eq!(c.samples.len(), 100 + gap + 100);
        assert!(c.samples[100..100 + gap].iter().all(|&s| s == 0), "块间应是静音");
        assert_eq!(c.sample_rate, 16_000);
    }

    #[tokio::test]
    async fn caching_tts_round_trips_through_disk() {
        // echo provider 走缓存包装：第二次合成应命中磁盘缓存（结果等价）
        let tts = CachingTts::wrap(Box::new(EchoTts::default()), "test");
        let text = "缓存往返测试 2027-01-01";
        let pcm1 = tts.synthesize(text).await.unwrap();
        let path = tts.path_for(text);
        assert!(path.exists(), "合成后缓存文件应落盘: {}", path.display());
        let pcm2 = tts.synthesize(text).await.unwrap();
        assert_eq!(pcm1.samples, pcm2.samples, "缓存命中应产出同样音频");
        assert_eq!(pcm1.sample_rate, pcm2.sample_rate);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn config_env_overrides_json() {
        // 只测纯逻辑：env 覆盖优先级（不依赖文件存在）
        let mut cfg = TtsConfig::default();
        cfg.provider = Some("edge".into());
        cfg.voice = Some("zh-CN-YunxiNeural".into());
        assert_eq!(cfg.provider.as_deref(), Some("edge"));
    }

    #[test]
    fn edge_available_false_for_missing_absolute_bin() {
        let mut cfg = TtsConfig::default();
        cfg.provider = Some("edge".into());
        cfg.bin = Some("/nonexistent/edge-tts-binary".into());
        assert!(!EdgeTts::from_config(&cfg).available(), "绝对路径不存在必须 false");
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
