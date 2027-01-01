//! voiceprint.rs — 声纹理解：纯 Rust 说话人嵌入 + 注册 / 余弦比对 / owner 门禁。
//!
//! 链路：PCM → 重采样 16k 单声道 → 分帧（25ms/10ms）→ 预加重 + 汉明窗
//!      → 512 点 FFT → 26 个 Mel 三角滤波器 → log → DCT-II 取 13 个 MFCC
//!      → 全帧 mean+std ⇒ 26 维说话人嵌入 → 余弦相似度比对。
//!
//! 用途：①「是谁在说话」（多人识别）；② owner 门禁 —— 语音操控电脑的
//! 写操作（键鼠）只放行注册过的主人声纹。
//!
//! 诚实边界（不冒充生产级生物识别）：
//! - 轻量 MFCC 统计特征，**无神经网络**：适合区分 2~5 个训练过的说话人，
//!   不抗录音回放、不抗变声、不保证跨设备/跨麦克风稳定；
//! - 相似度阈值可配（默认 0.80），宁拒勿放 —— 低于阈值一律视为「陌生人」；
//! - 注册样本建议 ≥3 句不同语速的话，样本越多阈值内准确率越高。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::audio::{resample, Pcm16};

// ---------------------------------------------------------------------------
// 常量（16kHz 假设；其它采样率先重采样到 16k）
// ---------------------------------------------------------------------------

const TARGET_RATE: u32 = 16000;
const FFT_SIZE: usize = 512;
/// 帧长 25ms @16k = 400 样本
const FRAME_LEN: usize = 400;
/// 帧移 10ms @16k = 160 样本
const HOP: usize = 160;
const MEL_BANDS: usize = 26;
const MFCC_DIM: usize = 13;
/// 嵌入维度 = (MFCC 去 c0 的 12) × (mean + std) × (静态 + delta 动态)
pub const EMBED_DIM: usize = (MFCC_DIM - 1) * 4;
/// 至少 10 帧（100ms+）才有意义的声纹
const MIN_FRAMES: usize = 10;
const EPS: f64 = 1e-10;

// ---------------------------------------------------------------------------
// DSP 基元：FFT / Hamming / Mel / DCT（纯 Rust，不引新依赖）
// ---------------------------------------------------------------------------

/// 迭代式 radix-2 FFT（就地，n 必须是 2 的幂）
pub fn fft_radix2(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert_eq!(n, im.len());
    debug_assert!(n.is_power_of_two());
    // 位反转重排
    let mut j = 0usize;
    for i in 0..n {
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
        let mut m = n >> 1;
        while m >= 1 && j & m != 0 {
            j ^= m;
            m >>= 1;
        }
        j |= m;
    }
    // 蝶形
    let mut len = 2usize;
    while len <= n {
        let ang = -2.0 * std::f64::consts::PI / len as f64;
        let (wr, wi) = (ang.cos(), ang.sin());
        let mut i = 0usize;
        while i < n {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let a = i + k;
                let b = i + k + len / 2;
                let (tr, ti) = (
                    re[b] * cr - im[b] * ci,
                    re[b] * ci + im[b] * cr,
                );
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let (ncr, nci) = (cr * wr - ci * wi, cr * wi + ci * wr);
                cr = ncr;
                ci = nci;
            }
            i += len;
        }
        len <<= 1;
    }
}

fn hz_to_mel(hz: f64) -> f64 {
    2595.0 * (1.0 + hz / 700.0).log10()
}
fn mel_to_hz(m: f64) -> f64 {
    700.0 * (10.0f64.powf(m / 2595.0) - 1.0)
}

/// Mel 三角滤波器组：返回 [MEL_BANDS][频点数] 的权重矩阵（预计算一次）
fn mel_filterbank(n_bins: usize) -> Vec<Vec<f64>> {
    let fmin = 50.0;
    let fmax = TARGET_RATE as f64 / 2.0 - 200.0;
    let (mlo, mhi) = (hz_to_mel(fmin), hz_to_mel(fmax));
    // MEL_BANDS 个滤波器需要 MEL_BANDS+2 个均匀 mel 点
    let pts: Vec<f64> = (0..MEL_BANDS + 2)
        .map(|i| mlo + (mhi - mlo) * i as f64 / (MEL_BANDS + 1) as f64)
        .collect();
    let hz: Vec<f64> = pts.iter().map(|m| mel_to_hz(*m)).collect();
    let bin_hz = TARGET_RATE as f64 / FFT_SIZE as f64;
    let mut bank = Vec::with_capacity(MEL_BANDS);
    for b in 0..MEL_BANDS {
        let (lo, mid, hi) = (hz[b], hz[b + 1], hz[b + 2]);
        let mut row = vec![0.0f64; n_bins];
        for (k, row_k) in row.iter_mut().enumerate().take(n_bins) {
            let f = k as f64 * bin_hz;
            if f > lo && f <= mid {
                *row_k = (f - lo) / (mid - lo + EPS);
            } else if f > mid && f < hi {
                *row_k = (hi - f) / (hi - mid + EPS);
            }
        }
        bank.push(row);
    }
    bank
}

/// DCT-II（取前 dim 个系数，orthonormal 简化版即可 —— 同一约定注册与比对一致就行）
fn dct2(input: &[f64], dim: usize) -> Vec<f64> {
    let n = input.len();
    (0..dim)
        .map(|k| {
            input
                .iter()
                .enumerate()
                .map(|(i, x)| {
                    x * (std::f64::consts::PI * k as f64 * (i as f64 + 0.5) / n as f64).cos()
                })
                .sum::<f64>()
        })
        .collect()
}

/// 一帧 16k 语音 → 13 个 MFCC
fn mfcc_frame(frame: &[f64], bank: &[Vec<f64>]) -> Vec<f64> {
    // 预加重 + 汉明窗（窗内就地做，加窗后补零到 FFT_SIZE）
    let mut buf = vec![0.0f64; FFT_SIZE];
    let mut prev = frame[0];
    for (i, &s) in frame.iter().enumerate() {
        let emphasized = s - 0.97 * prev;
        prev = s;
        let w = 0.54 - 0.46 * (2.0 * std::f64::consts::PI * i as f64 / (FRAME_LEN - 1) as f64).cos();
        buf[i] = emphasized * w;
    }
    let mut re = buf;
    let mut im = vec![0.0f64; FFT_SIZE];
    fft_radix2(&mut re, &mut im);
    let n_bins = FFT_SIZE / 2 + 1;
    // 功率谱
    let mut power = vec![0.0f64; n_bins];
    for k in 0..n_bins {
        power[k] = re[k] * re[k] + im[k] * im[k];
    }
    // Mel + log
    let mut mel_e = Vec::with_capacity(MEL_BANDS);
    for row in bank {
        let e: f64 = row.iter().zip(power.iter()).map(|(w, p)| w * p).sum();
        mel_e.push((e + EPS).ln());
    }
    dct2(&mel_e, MFCC_DIM)
}

// ---------------------------------------------------------------------------
// 嵌入
// ---------------------------------------------------------------------------

/// PCM（任意采样率/声道）→ 26 维说话人嵌入。
/// 静音 / 太短 / 全零 ⇒ Err（绝不返回假嵌入）。
pub fn embed(pcm: &Pcm16) -> Result<[f64; EMBED_DIM], String> {
    let mono = pcm.to_mono();
    let x16 = if mono.sample_rate == TARGET_RATE {
        mono
    } else {
        resample(&mono, TARGET_RATE)
    };
    let x: Vec<f64> = x16.samples.iter().map(|&s| s as f64 / i16::MAX as f64).collect();
    if x.iter().all(|&v| v.abs() < 1e-4) {
        return Err("音频近乎静音，无法提取声纹".into());
    }
    if x.len() < FRAME_LEN + HOP * (MIN_FRAMES - 1) {
        return Err(format!(
            "音频太短（{} ms），至少需要 {} ms 才能提取声纹",
            x16.duration_ms(),
            MIN_FRAMES * 10
        ));
    }
    let bank = mel_filterbank(FFT_SIZE / 2 + 1);
    let mut frames: Vec<Vec<f64>> = Vec::new();
    let mut start = 0usize;
    while start + FRAME_LEN <= x.len() {
        frames.push(mfcc_frame(&x[start..start + FRAME_LEN], &bank));
        start += HOP;
    }
    if frames.len() < MIN_FRAMES {
        return Err(format!("有效帧不足（{} 帧）", frames.len()));
    }
    // 特征整形：去掉 c0（能量项 —— 只反映音量，会把余弦推饱和），
    // 加 delta-MFCC（相邻帧差分 —— 说话人特有的时序动态）
    let mut mf: Vec<Vec<f64>> = Vec::with_capacity(frames.len());
    for f in &frames {
        mf.push(f[1..MFCC_DIM].to_vec());
    }
    let mut deltas: Vec<Vec<f64>> = Vec::with_capacity(mf.len().saturating_sub(1));
    for w in mf.windows(2) {
        deltas.push(w[1].iter().zip(w[0].iter()).map(|(a, b)| a - b).collect());
    }
    let (m_mean, m_std) = mean_std(&mf);
    let (d_mean, d_std) = mean_std(&deltas);
    let mut out = [0.0f64; EMBED_DIM];
    out[..12].copy_from_slice(&m_mean);
    out[12..24].copy_from_slice(&m_std);
    out[24..36].copy_from_slice(&d_mean);
    out[36..48].copy_from_slice(&d_std);
    Ok(out)
}

/// 对一组帧向量逐维算 mean + std（返回 (mean[12], std[12])）
fn mean_std(rows: &[Vec<f64>]) -> ([f64; 12], [f64; 12]) {
    let mut mean = [0.0f64; 12];
    if rows.is_empty() {
        return (mean, [0.0; 12]);
    }
    for r in rows {
        for (m, &v) in mean.iter_mut().zip(r.iter()) {
            *m += v;
        }
    }
    for m in mean.iter_mut() {
        *m /= rows.len() as f64;
    }
    let mut var = [0.0f64; 12];
    for r in rows {
        for (i, &v) in r.iter().enumerate() {
            var[i] += (v - mean[i]) * (v - mean[i]);
        }
    }
    let std = std::array::from_fn(|i| (var[i] / rows.len() as f64).sqrt().max(1e-6));
    (mean, std)
}

/// 余弦相似度（零向量返回 0）
pub fn cosine(a: &[f64], b: &[f64]) -> f64 {
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for i in 0..a.len().min(b.len()) {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na <= EPS || nb <= EPS {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

// ---------------------------------------------------------------------------
// 存储 / 注册 / 识别 / owner 门禁
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrolledSpeaker {
    pub name: String,
    pub embed: Vec<f64>,
    /// 注册时用了几段音频
    pub samples: usize,
    pub updated_at: String,
}

fn voiceprint_dir() -> PathBuf {
    if let Ok(d) = std::env::var("BOLLOON_VOICEPRINT_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".bolloon/voiceprints")
}

fn owner_names() -> Vec<String> {
    std::env::var("BOLLOON_VOICEPRINT_OWNERS")
        .unwrap_or_else(|_| "owner".into())
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn default_threshold() -> f64 {
    std::env::var("BOLLOON_VOICEPRINT_THRESHOLD")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|t| *t > 0.0 && *t <= 1.0)
        .unwrap_or(0.80)
}

#[derive(Debug, Clone)]
pub struct VoiceprintStore {
    dir: PathBuf,
    /// 相似度阈值（低于 ⇒ 陌生人）。宁拒勿放。
    pub threshold: f64,
}

impl VoiceprintStore {
    pub fn new() -> Self {
        Self {
            dir: voiceprint_dir(),
            threshold: default_threshold(),
        }
    }
    pub fn with_threshold(mut self, t: f64) -> Self {
        self.threshold = t.clamp(0.0, 1.0);
        self
    }

    fn path_for(&self, name: &str) -> PathBuf {
        self.dir.join(format!(
            "{}.json",
            name.chars()
                .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .collect::<String>()
        ))
    }

    /// 注册/更新一个说话人（多段音频取嵌入均值）。至少一段有效音频。
    pub fn enroll(&self, name: &str, samples: &[&Pcm16]) -> Result<EnrolledSpeaker, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("说话人名不能为空".into());
        }
        if samples.is_empty() {
            return Err("注册需要至少一段音频".into());
        }
        let mut acc = vec![0.0f64; EMBED_DIM];
        let mut used = 0usize;
        for s in samples {
            match embed(s) {
                Ok(e) => {
                    for (a, &v) in acc.iter_mut().zip(e.iter()) {
                        *a += v;
                    }
                    used += 1;
                }
                Err(_) => continue, // 静音段跳过，不整批失败
            }
        }
        if used == 0 {
            return Err("所有注册音频都无效（静音/太短）".into());
        }
        for a in acc.iter_mut() {
            *a /= used as f64;
        }
        let rec = EnrolledSpeaker {
            name: name.to_string(),
            embed: acc,
            samples: used,
            updated_at: chrono::Utc::now().to_rfc3339(),
        };
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("建声纹目录失败: {e}"))?;
        let json = serde_json::to_string_pretty(&rec).map_err(|e| e.to_string())?;
        std::fs::write(self.path_for(name), json).map_err(|e| format!("写声纹失败: {e}"))?;
        Ok(rec)
    }

    pub fn list(&self) -> Vec<EnrolledSpeaker> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                    if let Ok(s) = std::fs::read_to_string(&p) {
                        if let Ok(r) = serde_json::from_str::<EnrolledSpeaker>(&s) {
                            out.push(r);
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn remove(&self, name: &str) -> Result<bool, String> {
        let p = self.path_for(name);
        if p.exists() {
            std::fs::remove_file(&p).map_err(|e| format!("删除失败: {e}"))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 识别：返回全部注册者的相似度（降序）。没有注册者 ⇒ Err。
    pub fn similarity_all(&self, pcm: &Pcm16) -> Result<Vec<(String, f64)>, String> {
        let e = embed(pcm)?;
        let enrolled = self.list();
        if enrolled.is_empty() {
            return Err("还没有注册任何声纹".into());
        }
        let mut all: Vec<(String, f64)> = enrolled
            .iter()
            .map(|r| (r.name.clone(), cosine(&e, &r.embed)))
            .collect();
        all.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        Ok(all)
    }

    /// 识别出是谁（best match ≥ 阈值才算，否则 None = 陌生人）
    pub fn identify(&self, pcm: &Pcm16) -> Result<Option<(String, f64)>, String> {
        let all = self.similarity_all(pcm)?;
        Ok(all
            .first()
            .filter(|(_, c)| *c >= self.threshold)
            .cloned())
    }

    /// owner 门禁：best match 必须在 owner 名单内且过阈值。
    /// 通过返回 owner 名，否则 Err（给「为什么拒绝」的人话）。
    pub fn gate_owner(&self, pcm: &Pcm16) -> Result<String, String> {
        let owners = owner_names();
        let all = self.similarity_all(pcm)?;
        let (best_name, best_cos) = all
            .first()
            .cloned()
            .ok_or_else(|| "还没有注册任何声纹".to_string())?;
        if best_cos < self.threshold {
            return Err(format!(
                "声纹不匹配（最高相似度 {best_cos:.2} < 阈值 {:.2}），视为陌生人，拒绝执行写操作",
                self.threshold
            ));
        }
        if owners.contains(&best_name) {
            Ok(best_name)
        } else {
            Err(format!(
                "识别为「{best_name}」，但不在主人名单（{}）内，拒绝执行写操作",
                owners.join("/")
            ))
        }
    }
}

impl Default for VoiceprintStore {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// 测试：合成两个音色明显不同的"说话人"，验证注册/识别/门禁闭环
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 合成一个"说话人"：基频 f0 + 谐音列，带缓慢颤音，像浊音元音
    fn synth_speaker(f0: f32, secs: f32, jitter: f32) -> Pcm16 {
        let rate = 16000u32;
        let n = (rate as f32 * secs) as usize;
        let mut samples = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / rate as f32;
            let vib = 1.0 + jitter * (2.0 * std::f32::consts::PI * 3.0 * t).sin();
            let mut v = 0.0f32;
            for (k, amp) in [1.0f32, 0.6, 0.35, 0.2].iter().enumerate() {
                v += amp * (2.0 * std::f32::consts::PI * f0 * (k + 1) as f32 * vib * t).sin();
            }
            // 包络避免边界突变
            let env = (t.min(0.05) / 0.05).min(((secs - t).min(0.05) / 0.05) as f32);
            samples.push((v * 0.4 * env * i16::MAX as f32) as i16);
        }
        Pcm16::mono(rate, samples)
    }

    #[test]
    fn fft_energy_peaks_at_sine_bin() {
        // 16 点 FFT，1.5 周期正弦 → 能量应集中在 bin 1 与其镜像
        let n = 16usize;
        let mut re: Vec<f64> = (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * 1.5 * i as f64 / n as f64).sin())
            .collect();
        let mut im = vec![0.0f64; n];
        fft_radix2(&mut re, &mut im);
        let mag: Vec<f64> = (0..n).map(|k| (re[k] * re[k] + im[k] * im[k]).sqrt()).collect();
        let best = (0..n).max_by(|a, b| mag[*a].partial_cmp(&mag[*b]).unwrap()).unwrap();
        assert!(best == 1 || best == n - 1, "峰值应在基频 bin，实得 {best}");
    }

    #[test]
    fn embed_rejects_silence_and_too_short() {
        let silence = Pcm16::mono(16000, vec![0i16; 16000]);
        assert!(embed(&silence).is_err());
        let short = synth_speaker(150.0, 0.05, 0.02);
        assert!(embed(&short).is_err(), "50ms 应太短");
    }

    #[test]
    fn identify_separates_two_synthetic_speakers() {
        let dir = std::env::temp_dir().join(format!("bolloon-vp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // edition 2024: set_var 是 unsafe
        unsafe { std::env::set_var("BOLLOON_VOICEPRINT_DIR", &dir) };
        let store = VoiceprintStore::new();

        // 低音说话人 A 与高音说话人 B，各注册两段（不同时长）
        let a1 = synth_speaker(120.0, 1.6, 0.03);
        let a2 = synth_speaker(120.0, 1.1, 0.01);
        let b1 = synth_speaker(260.0, 1.6, 0.03);
        let b2 = synth_speaker(260.0, 1.1, 0.01);
        let ea = store.enroll("alice", &[&a1, &a2]).unwrap();
        let eb = store.enroll("bob", &[&b1, &b2]).unwrap();
        assert_eq!(ea.samples, 2);
        assert_eq!(eb.embed.len(), EMBED_DIM);

        // 新的一段 A 音频：对 alice 的相似度应显著高于对 bob
        let probe = synth_speaker(120.0, 1.3, 0.02);
        let all = store.similarity_all(&probe).unwrap();
        assert_eq!(all.len(), 2);
        let (best_name, best_cos) = all[0].clone();
        assert_eq!(best_name, "alice", "应识别为 alice，实得 {all:?}");
        let bob_cos = all.iter().find(|(n, _)| n == "bob").unwrap().1;
        assert!(
            best_cos - bob_cos > 0.10,
            "同类应显著高于跨类: alice={best_cos:.3} bob={bob_cos:.3}"
        );

        // identify 通过阈值
        let id = store.identify(&probe).unwrap();
        assert_eq!(id.as_ref().map(|(n, _)| n.as_str()), Some("alice"));

        // owner 门禁: owner 名单默认 ["owner"] ⇒ alice 不在名单内 → 拒
        let err = store.gate_owner(&probe).unwrap_err();
        assert!(err.contains("主人名单"), "{err}");
        // 注册 owner（第三个音色）后，owner 自己的探针放行
        let o1 = synth_speaker(180.0, 1.4, 0.02);
        let o2 = synth_speaker(180.0, 1.2, 0.03);
        store.enroll("owner", &[&o1, &o2]).unwrap();
        let owner_probe = synth_speaker(180.0, 1.3, 0.02);
        let owner = store.gate_owner(&owner_probe).unwrap();
        assert_eq!(owner, "owner");
        // 陌生人（无信号重叠的第三个音色）应被拒或至少不冒充 owner
        let stranger = synth_speaker(420.0, 1.3, 0.05);
        if let Ok(name) = store.gate_owner(&stranger) {
            // 只有当 stranger 声纹意外撞进阈值内才可能到这 —— 这里禁止冒充 owner
            assert_ne!(name, "owner", "陌生人不得通过 owner 门禁");
        }

        // 清理 + remove 语义
        assert!(store.remove("alice").unwrap());
        assert!(!store.remove("alice").unwrap());
        unsafe { std::env::remove_var("BOLLOON_VOICEPRINT_DIR") };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
