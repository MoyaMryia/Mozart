//! 合成工作线程：从任务队列取句 → 文本预处理 → 引擎流式合成（生成回调每段
//! 交付 PCM）→ 逐段重采样 48 kHz → 经单句预合成槽 + 有界段通道交由常驻播放线程
//! 按 20 ms 节拍发契约帧（边合成边播，且在播放当前句时提前合成下一句以消除句间空白；
//! v1 不走变声，直接喂 pre 播放）。模型加载失败为致命错误（进程退出由 daemon 重启）；
//! 单句合成失败计数并记录原因，不影响后续任务。SIGTERM 放弃在途合成、预合成槽与队列剩余。

use crate::ffi::Synthesizer;
use crate::jobs::Job;
use crate::output::FrameWriter;
use crate::resample::{Upsample2, TTS_NATIVE_SAMPLE_RATE};
use crate::state::{Abort, Shared};
use mozart_core::OUTPUT_SAMPLE_RATE;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// 队列轮询步长：让停止标志在百毫秒级生效（daemon 宽限 2 s）。
const QUEUE_POLL: Duration = Duration::from_millis(100);
/// 受管循环命令/任务轮询步长：在无任务空闲时及时响应按需加载与卸载。
const CMD_POLL: Duration = Duration::from_millis(20);

/// 合成段通道容量（段数）：输出线程按实时节拍消费，通道满时 sink 阻塞反压，
/// 把引擎解码节流到播放速率；取值 32 使预合成中的下一句短句可先跑完解码
/// 再等播放槽切换，同时仍把峰值缓冲限制在有界范围内。
const SEG_BUFFER: usize = 32;

/// 每句时长上限边界（按真实词数/字数动态估算，短句收紧至 2 s，长句封顶 45 s）。
const DURATION_CAP_MAX_MS: usize = 45_000;
const DURATION_CAP_MIN_MS: usize = 2_000;
const DURATION_BASE_MS: usize = 1_100;
const DURATION_PER_CJK_MS: usize = 420;
const DURATION_PER_WORD_MS: usize = 600;
const DURATION_EXTRA_WORD_CHUNK_MS: usize = 300;
const DURATION_PER_DIGIT_MS: usize = 350;
const DURATION_COMMA_PAUSE_MS: usize = 250;
const DURATION_SENTENCE_PAUSE_MS: usize = 350;

/// 播后静音早停参数（48 kHz 下按 20 ms = 960 样本滑窗判定）：
/// 已播有效语音达到文本最小预期时长后，若紧随足够长的静音停顿，
/// 说明自回归 TTS 已念完正文、进入尾音或即将续说幻觉，提前平滑结束。
const SILENCE_WIN_SAMPLES: usize = (OUTPUT_SAMPLE_RATE as usize) / 50; // 20 ms
const SPEECH_ACTIVE_RMS: f32 = 0.015;
const TRAILING_SILENCE_RMS: f32 = 0.008;
const SHORT_UTTERANCE_MAX_UNITS: usize = 5;
const EARLY_STOP_SILENCE_SHORT_MS: usize = 360;
const EARLY_STOP_SILENCE_LONG_MS: usize = 750;
const MIN_SPEECH_PER_CJK_MS: usize = 160;
const MIN_SPEECH_PER_WORD_MS: usize = 220;
const MIN_SPEECH_PER_DIGIT_MS: usize = 160;
const FADE_OUT_SAMPLES: usize = (OUTPUT_SAMPLE_RATE as usize) / 50; // 20 ms
/// 引擎幅度安全上限（沿用旧 clone_worker.py:201-203）：peak > 4 拒绝。
const PEAK_LIMIT: f32 = 4.0;
/// 归一化目标峰值（沿用旧 clone_worker.py:204）：gain = min(1, 0.98 / peak)。
const TARGET_PEAK: f32 = 0.98;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpeechBudget {
    cap_samples: usize,
    min_active_speech_samples: usize,
    early_stop_silence_samples: usize,
}

fn is_cjk_syllable(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

fn is_clause_pause_punct(ch: char) -> bool {
    matches!(ch, ',' | ';' | ':' | '，' | '、' | '；' | '：')
}

fn is_sentence_pause_punct(ch: char) -> bool {
    matches!(ch, '.' | '?' | '!' | '。' | '？' | '！')
}

/// 按真实发音单元（中文字、英文实词、数字与句内停顿）估算单句时长预算与播后静音早停参数。
fn estimate_speech_budget(text: &str) -> SpeechBudget {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut cjk_count = 0usize;
    let mut word_count = 0usize;
    let mut extra_word_chunks = 0usize;
    let mut digit_count = 0usize;
    let mut comma_pauses = 0usize;
    let mut internal_sentence_pauses = 0usize;

    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if is_cjk_syllable(ch) {
            cjk_count += 1;
            i += 1;
        } else if ch.is_ascii_digit() {
            digit_count += 1;
            i += 1;
        } else if ch.is_alphabetic() {
            let mut letters = 0usize;
            while i < chars.len() {
                let c = chars[i];
                if c.is_alphabetic() && !is_cjk_syllable(c) {
                    letters += 1;
                    i += 1;
                } else if matches!(c, '\'' | '’')
                    && chars
                        .get(i + 1)
                        .is_some_and(|&n| n.is_alphabetic() && !is_cjk_syllable(n))
                {
                    // 英文缩写词（You're / don't）计作 1 个词。
                    i += 1;
                } else {
                    break;
                }
            }
            if letters > 0 {
                word_count += 1;
                if letters > 8 {
                    extra_word_chunks += (letters - 8).div_ceil(6);
                }
            }
        } else if is_clause_pause_punct(ch) {
            let is_thousand_sep = ch == ','
                && i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(char::is_ascii_digit);
            if !is_thousand_sep {
                comma_pauses += 1;
            }
            i += 1;
        } else if is_sentence_pause_punct(ch) {
            let is_decimal = ch == '.'
                && i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(char::is_ascii_digit);
            let has_more_spoken = chars[i + 1..].iter().any(|&c| c.is_alphanumeric());
            if !is_decimal && has_more_spoken {
                internal_sentence_pauses += 1;
            }
            i += 1;
        } else {
            i += 1;
        }
    }

    let cap_ms = DURATION_BASE_MS
        .saturating_add(cjk_count.saturating_mul(DURATION_PER_CJK_MS))
        .saturating_add(word_count.saturating_mul(DURATION_PER_WORD_MS))
        .saturating_add(extra_word_chunks.saturating_mul(DURATION_EXTRA_WORD_CHUNK_MS))
        .saturating_add(digit_count.saturating_mul(DURATION_PER_DIGIT_MS))
        .saturating_add(comma_pauses.saturating_mul(DURATION_COMMA_PAUSE_MS))
        .saturating_add(internal_sentence_pauses.saturating_mul(DURATION_SENTENCE_PAUSE_MS))
        .clamp(DURATION_CAP_MIN_MS, DURATION_CAP_MAX_MS);

    let min_active_ms = cjk_count
        .saturating_mul(MIN_SPEECH_PER_CJK_MS)
        .saturating_add(word_count.saturating_mul(MIN_SPEECH_PER_WORD_MS))
        .saturating_add(digit_count.saturating_mul(MIN_SPEECH_PER_DIGIT_MS))
        .clamp(200, cap_ms.saturating_sub(400).max(200));

    let spoken_units = word_count + cjk_count.div_ceil(2) + digit_count.div_ceil(3);
    let is_short_single_clause =
        spoken_units <= SHORT_UTTERANCE_MAX_UNITS && comma_pauses == 0 && internal_sentence_pauses == 0;
    let early_stop_ms = if is_short_single_clause {
        EARLY_STOP_SILENCE_SHORT_MS
    } else {
        EARLY_STOP_SILENCE_LONG_MS
    };

    let ms_to_samples = |ms: usize| ms * OUTPUT_SAMPLE_RATE as usize / 1000;
    SpeechBudget {
        cap_samples: ms_to_samples(cap_ms),
        min_active_speech_samples: ms_to_samples(min_active_ms),
        early_stop_silence_samples: ms_to_samples(early_stop_ms),
    }
}

#[cfg(test)]
fn duration_cap_samples(text: &str) -> usize {
    estimate_speech_budget(text).cap_samples
}

fn apply_fade_out(pcm: &mut [f32]) {
    let n = pcm.len().min(FADE_OUT_SAMPLES);
    if n == 0 {
        return;
    }
    let start = pcm.len() - n;
    let denom = n as f32;
    for (idx, sample) in pcm[start..].iter_mut().enumerate() {
        let gain = 1.0 - (idx as f32 + 1.0) / denom;
        *sample *= gain.max(0.0);
    }
}

/// 流式播后静音早停检测器：按 20 ms 子帧累加有效语音时长与连续尾静音时长，
/// 防止自回归 TTS 念完短句正文后歇一口气继续生成幻觉语音。
struct PostSpeechSilenceTracker {
    min_active_samples: usize,
    early_stop_silence_samples: usize,
    active_samples: usize,
    trailing_silence_samples: usize,
    win_sq_sum: f64,
    win_count: usize,
}

impl PostSpeechSilenceTracker {
    fn new(budget: SpeechBudget) -> Self {
        Self {
            min_active_samples: budget.min_active_speech_samples,
            early_stop_silence_samples: budget.early_stop_silence_samples,
            active_samples: 0,
            trailing_silence_samples: 0,
            win_sq_sum: 0.0,
            win_count: 0,
        }
    }

    /// 扫描已归一化 PCM；若触发播后静音早停，返回应截断保留的样本长度（含平滑淡出前界）。
    fn feed_and_check_stop(&mut self, pcm: &[f32]) -> Option<usize> {
        for (idx, &s) in pcm.iter().enumerate() {
            let v = s as f64;
            self.win_sq_sum += v * v;
            self.win_count += 1;
            if self.win_count == SILENCE_WIN_SAMPLES {
                let rms = (self.win_sq_sum / SILENCE_WIN_SAMPLES as f64).sqrt() as f32;
                self.win_sq_sum = 0.0;
                self.win_count = 0;
                if rms >= SPEECH_ACTIVE_RMS {
                    self.active_samples += SILENCE_WIN_SAMPLES;
                    self.trailing_silence_samples = 0;
                } else if rms < TRAILING_SILENCE_RMS && self.active_samples >= self.min_active_samples {
                    self.trailing_silence_samples += SILENCE_WIN_SAMPLES;
                    if self.trailing_silence_samples >= self.early_stop_silence_samples {
                        return Some(idx + 1);
                    }
                } else if self.active_samples > 0 && rms >= TRAILING_SILENCE_RMS {
                    self.trailing_silence_samples = 0;
                }
            }
        }
        None
    }
}

/// 合成结果安全校验与归一化（沿用旧 clone_worker.py:195-211）：
/// 空样本、非有限样本（NaN/Inf）、时长超限、peak > 4 一律拒绝（计 failed）；
/// 否则按句内单调不增增益（`running_gain = min(*running_gain, min(1, 0.98 / peak))`）
/// 原地缩放，避免前段压低增益后后续段跳回 1.0。
fn sanitize_segment(
    pcm: &mut [f32],
    sample_rate: u32,
    remaining: &mut usize,
    running_gain: &mut f32,
) -> Result<(), String> {
    if pcm.is_empty() {
        return Err("引擎返回空音频".to_string());
    }
    if !pcm.iter().all(|v| v.is_finite()) {
        return Err("引擎返回非有限音频（NaN/Inf）".to_string());
    }
    if pcm.len() > *remaining {
        let rate = sample_rate as f64;
        let segment = pcm.len() as f64 / rate;
        let budget = *remaining as f64 / rate;
        return Err(format!("合成段时长 {segment:.3}s 超上限 {budget:.3}s（本句剩余），拒绝"));
    }
    let peak = pcm.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    if peak > PEAK_LIMIT {
        return Err(format!("引擎幅度峰值 {peak:.2} 超安全范围 {PEAK_LIMIT}，拒绝"));
    }
    let seg_gain = if peak > 0.0 {
        (TARGET_PEAK / peak).min(1.0)
    } else {
        1.0
    };
    *running_gain = (*running_gain).min(seg_gain);
    for v in pcm.iter_mut() {
        *v *= *running_gain;
    }
    *remaining -= pcm.len();
    Ok(())
}

/// 单段安全校验与归一化便利入口（供单元测试复用）。
#[cfg(test)]
fn sanitize(pcm: &mut [f32], sample_rate: u32, cap_s: f64) -> Result<(), String> {
    let mut running_gain = 1.0;
    let mut remaining = (cap_s * sample_rate as f64) as usize;
    sanitize_segment(pcm, sample_rate, &mut remaining, &mut running_gain)
}

/// 句尾闭引号/括号：标点归一化与句界判断时允许终标点出现在它们之前（沿用旧实现）。
const CLOSERS: [char; 5] = ['"', '\'', '”', '’', ')'];
/// 句首开引号/括号：子句拆句后跳过它们，再对紧随的首字母做大写归一化。
const OPENERS: [char; 5] = ['"', '\'', '“', '‘', '('];
/// 句内子句标点与句末终标点（单源定义，供归一化与长句拆句共用）。
const CLAUSE_PUNCT: [char; 3] = [',', ';', ':'];
const SENTENCE_END: [char; 3] = ['.', '?', '!'];
/// PocketTTS 按 `.!?` 整句跑完 LM 才吐首块音频；单句超过触发长度时在安全子句标点
/// （`, ` / `; ` / `: `）处改写为句号，提前首声并经流式回调与播放线程重叠合成后续小句。
const CLAUSE_SPLIT_TRIGGER_CHARS: usize = 60;
const CLAUSE_SPLIT_MIN_LEFT_CHARS: usize = 28;
const CLAUSE_SPLIT_MIN_TAIL_CHARS: usize = 20;

fn is_sentence_terminator(chars: &[char], idx: usize) -> bool {
    match chars[idx] {
        '?' | '!' => true,
        '.' => match chars.get(idx + 1) {
            None => true,
            Some(&next) => next.is_whitespace() || CLOSERS.contains(&next),
        },
        _ => false,
    }
}

/// 统计去首尾空白且连续空白折叠为 1 的规范长度，避免多余空格绕过长度门。
fn normalized_len(slice: &[char]) -> usize {
    let mut len = 0usize;
    let mut seen_non_ws = false;
    let mut pending_ws = false;
    for &ch in slice {
        if ch.is_whitespace() {
            if seen_non_ws {
                pending_ws = true;
            }
        } else {
            if pending_ws {
                len += 1;
                pending_ws = false;
            }
            len += 1;
            seen_non_ws = true;
        }
    }
    len
}

fn split_sentence_clauses(span: &[char], term_offset: usize, out: &mut String) {
    if normalized_len(span) <= CLAUSE_SPLIT_TRIGGER_CHARS {
        out.extend(span.iter().copied());
        return;
    }
    let mut clause_start = 0usize;
    let mut capitalize_next = false;
    for i in 0..term_offset {
        let ch = span[i];
        let can_split = CLAUSE_PUNCT.contains(&ch)
            && span.get(i + 1).is_some_and(|c| c.is_whitespace())
            && !span[clause_start..i]
                .iter()
                .rev()
                .find(|c| !c.is_whitespace())
                .is_some_and(|c| CLAUSE_PUNCT.contains(c) || SENTENCE_END.contains(c))
            && span[i + 1..term_offset]
                .iter()
                .copied()
                .find(|c| !c.is_whitespace())
                .is_some_and(|next| {
                    !next.is_ascii_digit()
                        && !CLAUSE_PUNCT.contains(&next)
                        && !SENTENCE_END.contains(&next)
                        && !matches!(next, ')' | '”' | '’')
                })
            && normalized_len(&span[clause_start..i]) >= CLAUSE_SPLIT_MIN_LEFT_CHARS
            && normalized_len(&span[i + 1..term_offset]) >= CLAUSE_SPLIT_MIN_TAIL_CHARS;
        if can_split {
            out.push('.');
            clause_start = i + 1;
            capitalize_next = true;
            continue;
        }
        if capitalize_next {
            if ch.is_whitespace() || OPENERS.contains(&ch) {
                out.push(ch);
            } else {
                out.extend(ch.to_uppercase());
                capitalize_next = false;
            }
            continue;
        }
        out.push(ch);
    }
    out.extend(span[term_offset..].iter().copied());
}

fn split_long_clauses(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut start = 0usize;
    while let Some(rel) = (start..chars.len()).position(|i| is_sentence_terminator(&chars, i)) {
        let mut end = start + rel + 1;
        while end < chars.len()
            && (SENTENCE_END.contains(&chars[end]) || CLOSERS.contains(&chars[end]))
        {
            end += 1;
        }
        split_sentence_clauses(&chars[start..end], rel, &mut out);
        start = end;
    }
    debug_assert_eq!(start, chars.len());
    out
}

/// 文本预处理（沿用旧 pocket_input_text，并叠加长句安全子句拆分）：
/// 1) 去首尾空白，".." 与 "…" 折叠为单个 "."；
/// 2) 尾部 `CLAUSE_PUNCT`（可带闭引号/括号）归一为 "."；
/// 3) 无 `SENTENCE_END`（可带闭引号/括号）时补 "."；
/// 4) 规范长度超过 `CLAUSE_SPLIT_TRIGGER_CHARS` 的单句在满足左右长度门的安全子句标点处改写为 `. `。
pub fn precondition(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 1);
    let mut in_dots = false;
    for ch in text.trim().chars() {
        let ch = if ch == '…' { '.' } else { ch };
        if ch == '.' {
            if !in_dots {
                out.push('.');
            }
            in_dots = true;
        } else {
            in_dots = false;
            out.push(ch);
        }
    }
    let core_end = out.trim_end_matches(CLOSERS).len();
    let core = &out[..core_end];
    let stripped = core.trim_end_matches(CLAUSE_PUNCT);
    if stripped.len() < core.len() {
        out = format!("{stripped}.{}", &out[core_end..]);
    }
    let core_end = out.trim_end_matches(CLOSERS).len();
    if !out[..core_end].ends_with(SENTENCE_END) {
        out.push('.');
    }
    split_long_clauses(&out)
}

/// 音色参考音频：启动时从配置 WAV 加载，单声道 f32。
#[derive(Debug, Clone)]
pub struct ReferenceAudio {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
}

/// 加载参考 WAV。路径由配置给出；读取或格式失败返回 Err（启动路径据此退出）。
pub fn load_reference_wav(path: &Path) -> Result<ReferenceAudio, String> {
    let bytes = std::fs::read(path).map_err(|err| format!("读取 {}：{err}", path.display()))?;
    parse_wav(&bytes).map_err(|err| format!("{}：{err}", path.display()))
}

/// 解析 RIFF/WAVE：仅支持 16-bit PCM 与 32-bit float；多声道取第一声道。
fn parse_wav(bytes: &[u8]) -> Result<ReferenceAudio, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("不是 RIFF/WAVE 文件".to_string());
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let start = pos + 8;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| "chunk 越界".to_string())?;
        match id {
            b"fmt " => {
                if size < 16 {
                    return Err("fmt chunk 过短".to_string());
                }
                let le16 = |off: usize| u16::from_le_bytes(bytes[start + off..start + off + 2].try_into().unwrap());
                let le32 = |off: usize| u32::from_le_bytes(bytes[start + off..start + off + 4].try_into().unwrap());
                fmt = Some((le16(0), le16(2), le32(4), le16(14)));
            }
            b"data" => data = Some(&bytes[start..end]),
            _ => {}
        }
        pos = end + (size & 1);
    }
    let (format, channels, rate, bits) = fmt.ok_or_else(|| "缺少 fmt chunk".to_string())?;
    let data = data.ok_or_else(|| "缺少 data chunk".to_string())?;
    if channels == 0 || rate == 0 {
        return Err("声道数或采样率为零".to_string());
    }
    let samples: Vec<f32> = match (format, bits) {
        (1, 16) => data
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes(b.try_into().unwrap()) as f32 / 32768.0)
            .collect(),
        (3, 32) => data
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect(),
        _ => {
            return Err(format!(
                "不支持的 WAV 格式 format={format} bits={bits}（仅 16-bit PCM 与 32-bit float）"
            ))
        }
    };
    let mono: Vec<f32> = if channels == 1 {
        samples
    } else {
        samples.into_iter().step_by(channels as usize).collect()
    };
    if mono.is_empty() {
        return Err("参考音频为空".to_string());
    }
    Ok(ReferenceAudio {
        samples: mono,
        sample_rate: rate,
    })
}

enum SynthOutcome {
    Finished(usize),
    Failed(String),
}

struct PlaybackItem<'a> {
    utterance_id: String,
    abort: Abort<'a>,
    seg_rx: Receiver<Vec<f32>>,
    done_rx: Receiver<SynthOutcome>,
}

struct SlotState<'a> {
    item: Option<PlaybackItem<'a>>,
    closed: bool,
}

/// 容量为 1 的单句预合成槽：允许合成线程在播放线程按 20 ms 节拍消费当前句时，
/// 提前启动下一句的 LM + 解码；槽满时阻塞合成线程，避免超前堆积多个长句。
struct PrefetchSlot<'a> {
    state: Mutex<SlotState<'a>>,
    not_full: Condvar,
    not_empty: Condvar,
}

impl<'a> PrefetchSlot<'a> {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState { item: None, closed: false }),
            not_full: Condvar::new(),
            not_empty: Condvar::new(),
        }
    }

    /// 等待预合成槽空出或停止信号置位；返回 false 表示应结束循环。
    fn wait_empty(&self, stop: &AtomicBool) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while guard.item.is_some() {
            if stop.load(Relaxed) {
                return false;
            }
            let (next, _) = self.not_full.wait_timeout(guard, QUEUE_POLL)
                .unwrap_or_else(|p| p.into_inner());
            guard = next;
        }
        !stop.load(Relaxed)
    }

    /// 放入待播报句；调用方（唯一生产者）已在调用前通过 wait_empty 确认槽位为空。
    fn push(&self, item: PlaybackItem<'a>) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        debug_assert!(guard.item.is_none() && !guard.closed);
        guard.item = Some(item);
        self.not_empty.notify_one();
    }

    /// 取出下一句，直至槽内已无未消费句且生产者已关闭。
    fn pop(&self) -> Option<PlaybackItem<'a>> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(item) = guard.item.take() {
                self.not_full.notify_one();
                return Some(item);
            }
            if guard.closed {
                return None;
            }
            guard = self.not_empty.wait(guard).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.closed = true;
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }
}

struct CloseOnDrop<'s, 'a>(&'s PrefetchSlot<'a>);

impl Drop for CloseOnDrop<'_, '_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn synthesize_utterance(
    job: &Job,
    engine: &dyn Synthesizer,
    ref_samples: &[f32],
    ref_rate: u32,
    abort: &Abort<'_>,
    seg_tx: mpsc::SyncSender<Vec<f32>>,
) -> SynthOutcome {
    let text = engine.prepare_text(&job.text);
    let speech_budget = estimate_speech_budget(&job.text);
    let rate = engine.sample_rate();
    let upsample = match rate {
        OUTPUT_SAMPLE_RATE => false,
        TTS_NATIVE_SAMPLE_RATE => true,
        _ => return SynthOutcome::Failed(format!("不支持的 TTS 采样率 {rate} Hz")),
    };

    // 用累计样本核算时长，包括句末插值样本。句内增益单调不增。
    let mut remaining_samples = speech_budget.cap_samples;
    let mut running_gain = 1.0f32;
    let mut total_samples = 0usize;
    let mut stream_err: Option<String> = None;
    let mut truncated_at_cap = false;
    let mut stopped_by_silence = false;
    let mut silence_tracker = PostSpeechSilenceTracker::new(speech_budget);
    let mut resampler = Upsample2::default();
    let result = {
        let mut submit = |mut pcm: Vec<f32>| -> Result<(), String> {
            let mut hit_cap_after_send = false;
            if total_samples > 0
                && !pcm.is_empty()
                && pcm.iter().all(|v| v.is_finite())
                && pcm.len() > remaining_samples
            {
                let peak = pcm.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                if peak <= PEAK_LIMIT {
                    if remaining_samples == 0 {
                        truncated_at_cap = true;
                        return Err(String::new());
                    }
                    pcm.truncate(remaining_samples);
                    hit_cap_after_send = true;
                }
            }
            sanitize_segment(&mut pcm, OUTPUT_SAMPLE_RATE, &mut remaining_samples, &mut running_gain)?;
            if let Some(keep_len) = silence_tracker.feed_and_check_stop(&pcm) {
                pcm.truncate(keep_len);
                apply_fade_out(&mut pcm);
                total_samples += pcm.len();
                seg_tx.send(pcm).map_err(|_| "播报输出已停止".to_string())?;
                stopped_by_silence = true;
                return Err(String::new());
            }
            if hit_cap_after_send {
                apply_fade_out(&mut pcm);
                total_samples += pcm.len();
                seg_tx.send(pcm).map_err(|_| "播报输出已停止".to_string())?;
                truncated_at_cap = true;
                return Err(String::new());
            }
            total_samples += pcm.len();
            seg_tx.send(pcm).map_err(|_| "播报输出已停止".to_string())
        };
        let result = {
            let mut sink = |segment: &[f32]| -> bool {
                // The FFI callback only delivers non-empty segments.
                let pcm = if upsample { resampler.push(segment) } else { segment.to_vec() };
                match submit(pcm) {
                    Ok(()) => true,
                    Err(reason) => {
                        stream_err = Some(reason);
                        false
                    }
                }
            };
            engine.synthesize(&text, ref_samples, ref_rate, abort, &mut sink)
        };
        if result.is_ok() && stream_err.is_none() && !abort.aborted() {
            if let Some(tail) = resampler.finish() {
                stream_err = submit(vec![tail]).err();
            }
        }
        result
    };
    // 显式关闭通道（drop 按值接管的 seg_tx），让播放端按正常收尾发完末帧。
    drop(seg_tx);

    if let Err(reason) = result {
        SynthOutcome::Failed(reason)
    } else if stopped_by_silence {
        eprintln!(
            "mozart-tts: utterance {} stopped early after post-speech silence ({:.3}s played, cap={:.3}s)",
            job.utterance_id,
            total_samples as f64 / OUTPUT_SAMPLE_RATE as f64,
            speech_budget.cap_samples as f64 / OUTPUT_SAMPLE_RATE as f64
        );
        SynthOutcome::Finished(total_samples)
    } else if truncated_at_cap {
        eprintln!(
            "mozart-tts: utterance {} reached duration cap ({:.3}s played, cap={:.3}s), stopping stream gracefully",
            job.utterance_id,
            total_samples as f64 / OUTPUT_SAMPLE_RATE as f64,
            speech_budget.cap_samples as f64 / OUTPUT_SAMPLE_RATE as f64
        );
        SynthOutcome::Finished(total_samples)
    } else if let Some(reason) = stream_err {
        SynthOutcome::Failed(reason)
    } else {
        SynthOutcome::Finished(total_samples)
    }
}

fn playback_loop(slot: &PrefetchSlot<'_>, writer: &mut FrameWriter, shared: &Shared) {
    while let Some(item) = slot.pop() {
        if !item.abort.aborted() {
            crate::output::write_stream(item.seg_rx, writer, &item.abort);
        } else {
            // 已中止则立刻弃置段接收端，解除合成端可能阻塞的 seg_tx.send。
            drop(item.seg_rx);
        }
        let outcome = item.done_rx.recv();
        // 先撤出在途计数（SeqCst），再发布终态计数，保证外部看到完成增量即可见状态回落 idle。
        shared.leave_flight();
        if item.abort.aborted() {
            // TTS_JOB_STOP 或 SIGTERM 在途到达：取消本句，不计失败。
            shared.add_stopped(1);
            continue;
        }
        match outcome {
            Ok(SynthOutcome::Failed(reason)) => {
                eprintln!("mozart-tts: failed {}: {reason}", item.utterance_id);
                shared.set_last_error(&format!("{}: {reason}", item.utterance_id));
                shared.add_failed(1);
            }
            Ok(SynthOutcome::Finished(0)) => {
                let reason = "引擎返回空音频";
                eprintln!("mozart-tts: failed {}: {reason}", item.utterance_id);
                shared.set_last_error(&format!("{}: {reason}", item.utterance_id));
                shared.add_failed(1);
            }
            Ok(SynthOutcome::Finished(_)) => shared.add_synthesized(1),
            Err(_) => {
                let reason = "合成通道意外关闭";
                eprintln!("mozart-tts: failed {}: {reason}", item.utterance_id);
                shared.set_last_error(&format!("{}: {reason}", item.utterance_id));
                shared.add_failed(1);
            }
        }
    }
}

fn submit_job<'a>(
    job: Job,
    engine: &dyn Synthesizer,
    ref_samples: &[f32],
    ref_rate: u32,
    slot: &PrefetchSlot<'a>,
    shared: &'a Shared,
    stop: &'a AtomicBool,
) -> bool {
    if stop.load(Relaxed) {
        shared.queue_pop();
        return false;
    }
    // 先 enter_flight 再 queue_pop，避免两者之间出现 queue_depth==0 && state=="idle" 假窗口。
    shared.enter_flight();
    shared.queue_pop();
    let abort = shared.abort_job(stop, job.issued_ns);
    if abort.aborted() {
        shared.leave_flight();
        shared.add_stopped(1);
        return true;
    }

    shared.set_synthesizing(true);
    let (seg_tx, seg_rx) = mpsc::sync_channel::<Vec<f32>>(SEG_BUFFER);
    let (done_tx, done_rx) = mpsc::sync_channel::<SynthOutcome>(1);
    slot.push(PlaybackItem {
        utterance_id: job.utterance_id.clone(),
        abort: shared.abort_job(stop, job.issued_ns),
        seg_rx,
        done_rx,
    });
    let outcome = synthesize_utterance(&job, engine, ref_samples, ref_rate, &abort, seg_tx);
    // 须在 done_tx.send 前清除 synthesizing，避免 playback_loop 先 leave_flight 并加
    // 完成计数后，status() 在 idle 检查窗口读到残留的 synthesizing == true。
    shared.set_synthesizing(false);
    if done_tx.send(outcome).is_err() {
        shared.set_last_error(&format!("{}: 播放线程已提前退出", job.utterance_id));
        return false;
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SynthError {
    Busy(String),
    Failed(String),
}

pub enum SynthCmd {
    Load(mpsc::Sender<Result<(), SynthError>>),
    Unload(mpsc::Sender<Result<(), SynthError>>),
}

fn handle_cmd<F>(
    cmd: SynthCmd,
    engine: &mut Option<Box<dyn Synthesizer>>,
    cached_ref_codes: &mut Option<Vec<i32>>,
    load_engine: &mut F,
    shared: &Shared,
) where
    F: FnMut(&mut Option<Vec<i32>>) -> Result<Box<dyn Synthesizer>, String>,
{
    match cmd {
        SynthCmd::Load(reply) => {
            if engine.is_some() {
                shared.set_model_loaded(true);
                let _ = reply.send(Ok(()));
                return;
            }
            debug_assert!(!shared.is_busy());
            shared.set_model_loading(true);
            let result = load_engine(cached_ref_codes);
            shared.set_model_loading(false);
            match result {
                Ok(loaded) => {
                    *engine = Some(loaded);
                    shared.set_model_loaded(true);
                    let _ = reply.send(Ok(()));
                }
                Err(err) => {
                    shared.set_last_error(&err);
                    let _ = reply.send(Err(SynthError::Failed(err)));
                }
            }
        }
        SynthCmd::Unload(reply) => {
            if engine.is_none() {
                shared.set_model_loaded(false);
                let _ = reply.send(Ok(()));
                return;
            }
            // 先置 model_loaded=false（SeqCst），再复核 is_busy()，与 jobs::dispatch_submit 对偶消除入队竞态。
            shared.set_model_loaded(false);
            if shared.is_busy() {
                shared.set_model_loaded(true);
                let _ = reply.send(Err(SynthError::Busy("tts synthesis is active".to_string())));
                return;
            }
            *engine = None;
            let _ = reply.send(Ok(()));
        }
    }
}

/// 受管服务循环：支持延迟/按需加载与卸载引擎，并跨重载复用参考音频编码缓存。
#[allow(clippy::too_many_arguments)]
pub fn run_managed<F>(
    jobs: Receiver<Job>,
    cmds: Receiver<SynthCmd>,
    initial_engine: Option<Box<dyn Synthesizer>>,
    initial_cache: Option<Vec<i32>>,
    mut load_engine: F,
    reference: Option<&ReferenceAudio>,
    writer: &mut FrameWriter,
    shared: &Shared,
    stop: &AtomicBool,
) where
    F: FnMut(&mut Option<Vec<i32>>) -> Result<Box<dyn Synthesizer>, String>,
{
    let (ref_samples, ref_rate) = match reference {
        Some(reference) => (reference.samples.as_slice(), reference.sample_rate),
        None => (&[][..], 0),
    };
    let mut engine = initial_engine;
    let mut cached_ref_codes: Option<Vec<i32>> = initial_cache;
    shared.set_model_loaded(engine.is_some());

    let slot = PrefetchSlot::new();
    std::thread::scope(|scope| {
        let playback = scope.spawn(|| playback_loop(&slot, writer, shared));
        let _close = CloseOnDrop(&slot);

        while !stop.load(Relaxed) {
            while let Ok(cmd) = cmds.try_recv() {
                handle_cmd(
                    cmd,
                    &mut engine,
                    &mut cached_ref_codes,
                    &mut load_engine,
                    shared,
                );
            }
            if engine.is_none() {
                match cmds.recv_timeout(CMD_POLL) {
                    Ok(cmd) => handle_cmd(
                        cmd,
                        &mut engine,
                        &mut cached_ref_codes,
                        &mut load_engine,
                        shared,
                    ),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                continue;
            }
            if !slot.wait_empty(stop) {
                break;
            }
            while let Ok(cmd) = cmds.try_recv() {
                handle_cmd(
                    cmd,
                    &mut engine,
                    &mut cached_ref_codes,
                    &mut load_engine,
                    shared,
                );
            }
            let Some(ref active_engine) = engine else {
                continue;
            };
            match jobs.recv_timeout(CMD_POLL) {
                Ok(job) => {
                    if !submit_job(
                        job,
                        active_engine.as_ref(),
                        ref_samples,
                        ref_rate,
                        &slot,
                        shared,
                        stop,
                    ) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        drop(_close);
        playback.join().expect("播放线程 panic");
    });
    shared.set_synthesizing(false);
}

/// 服务循环（引擎可注入，供测试）。合成线程与常驻播放线程通过单句预合成槽解耦：
/// 播放线程按 20 ms 节拍输出当前句时，合成线程可提前合成下一句以消除句间空白。
/// 进程停止标志置位后放弃在途结果与队列剩余；TTS_JOB_STOP 推进任务代际，在途
/// 合成与预合成槽中的旧句经 Abort 中止并计 stopped。
#[allow(dead_code)]
pub fn run_with(
    jobs: Receiver<Job>,
    engine: &dyn Synthesizer,
    reference: Option<&ReferenceAudio>,
    writer: &mut FrameWriter,
    shared: &Shared,
    stop: &AtomicBool,
) {
    let (ref_samples, ref_rate) = match reference {
        Some(reference) => (reference.samples.as_slice(), reference.sample_rate),
        None => (&[][..], 0),
    };
    let slot = PrefetchSlot::new();
    std::thread::scope(|scope| {
        let playback = scope.spawn(|| playback_loop(&slot, writer, shared));
        let _close = CloseOnDrop(&slot);

        while !stop.load(Relaxed) {
            if !slot.wait_empty(stop) {
                break;
            }
            let job = match jobs.recv_timeout(QUEUE_POLL) {
                Ok(job) => job,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if !submit_job(job, engine, ref_samples, ref_rate, &slot, shared, stop) {
                break;
            }
        }

        drop(_close);
        playback.join().expect("播放线程 panic");
    });
    shared.set_synthesizing(false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use crate::state::Abort;
    use mozart_core::dgram::FrameSocket;
    use std::sync::mpsc;
    use std::sync::Arc;

    #[test]
    fn precondition_normalizes_punctuation() {
        let cases = [
            ("Hello world", "Hello world."),
            ("  Hello  ", "Hello."),
            ("Hello..", "Hello."),
            ("Hello...", "Hello."),
            ("Hello…", "Hello."),
            ("Hello……", "Hello."),
            ("Hello…world", "Hello.world."),
            ("Hello,", "Hello."),
            ("Hello;;", "Hello."),
            ("Hello:", "Hello."),
            ("Hello.", "Hello."),
            ("Hello?", "Hello?"),
            ("Hello!", "Hello!"),
            ("Hello... world", "Hello. world."),
            ("He said \"hi\",", "He said \"hi\"."),
            ("He said \"hi\"", "He said \"hi\"."),
        ];
        for (input, expected) in cases {
            assert_eq!(precondition(input), expected, "输入 {input:?}");
        }
    }

    #[test]
    fn precondition_splits_long_clauses_without_breaking_numbers_or_short_tails() {
        let long = "If you count mobile phones as well, then these two threads form the vertical axis, while looking across historical milestones reveals a horizontal thread running through the entire industry.";
        assert_eq!(
            precondition(long),
            "If you count mobile phones as well. Then these two threads form the vertical axis. While looking across historical milestones reveals a horizontal thread running through the entire industry."
        );
        // Short tail after comma is preserved.
        let short_tail = "It is probably a usage duration of six or seven hours or more, right?";
        assert_eq!(precondition(short_tail), short_tail);
        // Commas inside numbers and decimals do not trigger splits or reset clause length.
        let numeric = "Version 3.14 shipped 1,000,000 devices at 12:30, and cut synthesis startup latency significantly.";
        assert_eq!(
            precondition(numeric),
            "Version 3.14 shipped 1,000,000 devices at 12:30. And cut synthesis startup latency significantly."
        );
        // Sentences at or below the trigger length stay intact, even after another sentence.
        let medium = "If you count mobile phones as well, it becomes much easier.";
        assert_eq!(precondition(medium), medium);
        let multi = format!("Yes. {medium}");
        assert_eq!(precondition(&multi), multi);
        // Mid-sentence dots in domains/identifiers do not count as terminators.
        let domain = "We hosted the repository on github.com and tested Node.js, which made deployment far easier for everyone.";
        assert_eq!(
            precondition(domain),
            "We hosted the repository on github.com and tested Node.js. Which made deployment far easier for everyone."
        );
        // Opening quote after split stays intact and capitalizes the first letter inside.
        let quoted = "He reviewed the long-term silicon roadmap, \"this changes everything for mobile devices.\"";
        assert_eq!(
            precondition(quoted),
            "He reviewed the long-term silicon roadmap. \"This changes everything for mobile devices.\""
        );
        // Consecutive spaces do not inflate length to bypass thresholds.
        let padded = "A very long introductory phrase here,                              ok.";
        assert_eq!(precondition(padded), padded);
        // Adjacent punctuation, leading decimals, and date-year numbers do not produce broken splits.
        let adj = "On the bright morning of December 6, 2026, we shipped the first board to early testers.";
        assert_eq!(
            precondition(adj),
            "On the bright morning of December 6, 2026. We shipped the first board to early testers."
        );
        let double_comma = "This is a long opening clause with bad punctuation,, and it should stay intact without dot-comma.";
        assert_eq!(precondition(double_comma), double_comma);
        let leading_decimal = "The measured improvement across the benchmark runs, .5 seconds per turn, stayed consistent overall.";
        assert_eq!(
            precondition(leading_decimal),
            "The measured improvement across the benchmark runs, .5 seconds per turn. Stayed consistent overall."
        );
    }

    #[test]
    fn duration_cap_scales_by_spoken_units_and_clamps_bounds() {
        // 空串与 1 词超短句压到 2.0 s（96_000 样本 @ 48 kHz），不给 8 s 幻觉空间。
        assert_eq!(duration_cap_samples(""), 96_000);
        assert_eq!(duration_cap_samples("Why?"), 96_000);
        assert_eq!(duration_cap_samples("It."), 96_000);
        // 2 词英文缩写：1.1 + 2 * 0.6 = 2.3 s（110_400 样本）。
        assert_eq!(duration_cap_samples("You're right."), 110_400);
        assert_eq!(duration_cap_samples("Hey there."), 110_400);
        // 3 词英文：1.1 + 3 * 0.6 = 2.9 s（139_200 样本）。
        assert_eq!(duration_cap_samples("What the hell?"), 139_200);
        // 中文数字混合 "12月6日。"：1.1 + 3*0.35 + 2*0.42 = 2.99 s（143_520 样本）。
        assert_eq!(duration_cap_samples("12月6日。"), 143_520);
        // 5 字中文 + 1 逗号 "明白了，谢谢。"：1.1 + 5*0.42 + 0.25 = 3.45 s（165_600 样本）。
        assert_eq!(duration_cap_samples("明白了，谢谢。"), 165_600);
        // 150 个中文字符封顶 45.0 s（2_160_000 样本）。
        assert_eq!(duration_cap_samples(&"测".repeat(150)), 2_160_000);
        // 英文按实词计数而非字母数：12 词英文上限应远低于旧字符算法（~30 s）。
        let en12 = "Good morning everyone, today we verify our broadcast translation pipeline on Jetson.";
        let en12_cap_s = duration_cap_samples(en12) as f64 / OUTPUT_SAMPLE_RATE as f64;
        assert!((8.0..=10.0).contains(&en12_cap_s), "unexpected en12 cap {en12_cap_s:.2}s");
    }

    #[test]
    fn post_speech_silence_early_stops_short_hallucination_without_cutting_multiclause() {
        use std::sync::atomic::AtomicUsize;

        struct HallucinatingShortEngine {
            chunks_delivered: Arc<AtomicUsize>,
        }
        impl Synthesizer for HallucinatingShortEngine {
            fn sample_rate(&self) -> u32 {
                OUTPUT_SAMPLE_RATE
            }
            fn synthesize(
                &self,
                _text: &str,
                _reference: &[f32],
                _ref_rate: u32,
                _abort: &Abort<'_>,
                sink: &mut dyn FnMut(&[f32]) -> bool,
            ) -> Result<(), String> {
                // 模拟 MOSS 念完 "Why?"（0.40 s 有效语音）→ 0.48 s 静音 → 准备续说 1.20 s 幻觉。
                let chunk_80ms = (OUTPUT_SAMPLE_RATE as usize) * 80 / 1000;
                let speech = vec![0.20f32; chunk_80ms];
                let silence = vec![0.001f32; chunk_80ms];
                let hallucination = vec![0.25f32; chunk_80ms];
                let sequence = [
                    // 5 * 80ms = 400ms speech
                    &speech, &speech, &speech, &speech, &speech,
                    // 6 * 80ms = 480ms silence (should stop at 360ms, i.e. 5th silence chunk)
                    &silence, &silence, &silence, &silence, &silence, &silence,
                    // Hallucinated extra sentence must never be delivered
                    &hallucination, &hallucination, &hallucination, &hallucination,
                ];
                for seg in sequence {
                    self.chunks_delivered
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if !sink(seg) {
                        break;
                    }
                }
                Ok(())
            }
        }

        let (path, mut writer, shared, _rx) = writer_fixture("early-stop-short");
        let stop = AtomicBool::new(false);
        let delivered = Arc::new(AtomicUsize::new(0));
        let engine = HallucinatingShortEngine {
            chunks_delivered: delivered.clone(),
        };
        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(Job {
            issued_ns: mozart_core::speech::monotonic_ns(),
            text: "Why?".to_string(),
            utterance_id: "es:1".to_string(),
        })
        .unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);

        let status = shared.status();
        assert_eq!(status.synthesized, 1);
        assert_eq!(status.failed, 0);
        // 必须在第 5 块静音（400ms speech + 360ms silence = 760ms）截停，远早于幻觉块（第 12 块）。
        assert!(delivered.load(std::sync::atomic::Ordering::SeqCst) <= 10);
        assert!(status.frames_out <= 42, "frames_out={} too long", status.frames_out);
        cleanup(&path);

        // 多子句长句中间的 400ms 正常停顿不得被误早停。
        let multi_budget = estimate_speech_budget("Hello everyone, welcome to the live translation test today.");
        let mut tracker = PostSpeechSilenceTracker::new(multi_budget);
        let speech_1s = vec![0.20f32; OUTPUT_SAMPLE_RATE as usize];
        let pause_400ms = vec![0.001f32; (OUTPUT_SAMPLE_RATE as usize) * 400 / 1000];
        assert_eq!(tracker.feed_and_check_stop(&speech_1s), None);
        assert_eq!(tracker.feed_and_check_stop(&speech_1s), None);
        assert_eq!(tracker.feed_and_check_stop(&pause_400ms), None);
        assert_eq!(tracker.feed_and_check_stop(&speech_1s), None);
    }

    #[test]
    fn sample_budget_accepts_the_exact_tail_and_rejects_one_beyond_it() {
        let mut remaining = 4;
        let mut gain = 1.0;
        let mut resampler = Upsample2::default();
        for mut segment in [resampler.push(&[0.4]), resampler.push(&[0.6])] {
            sanitize_segment(&mut segment, OUTPUT_SAMPLE_RATE, &mut remaining, &mut gain).unwrap();
        }
        assert_eq!(remaining, 1);
        let mut tail = [resampler.finish().unwrap()];
        sanitize_segment(&mut tail, OUTPUT_SAMPLE_RATE, &mut remaining, &mut gain).unwrap();
        assert_eq!(tail, [0.6]);
        assert_eq!(remaining, 0);
        assert!(sanitize_segment(&mut [0.1], OUTPUT_SAMPLE_RATE, &mut remaining, &mut gain).is_err());
    }

    #[test]
    fn sanitize_rejects_empty_and_non_finite() {
        assert!(sanitize(&mut [], 48000, 45.0).is_err());
        assert!(sanitize(&mut [f32::NAN], 48000, 45.0).is_err());
        assert!(sanitize(&mut [f32::INFINITY], 48000, 45.0).is_err());
        assert!(sanitize(&mut [0.1, f32::NEG_INFINITY], 48000, 45.0).is_err());
    }

    #[test]
    fn sanitize_rejects_over_duration_cap() {
        // 5 s @ 1 kHz，上限 4 s。
        let mut pcm = vec![0.1f32; 5000];
        let err = sanitize(&mut pcm, 1000, 4.0).unwrap_err();
        assert!(err.contains("超上限"), "{err}");
    }

    #[test]
    fn sanitize_rejects_peak_over_limit() {
        let mut pcm = [0.5f32, 4.5];
        let err = sanitize(&mut pcm, 48000, 45.0).unwrap_err();
        assert!(err.contains("超安全范围"), "{err}");
    }

    #[test]
    fn sanitize_normalizes_peak_to_target() {
        let mut pcm = [2.0f32, -2.0, 1.0];
        sanitize(&mut pcm, 48000, 45.0).unwrap();
        // gain = 0.98 / 2 = 0.49。
        assert!((pcm[0] - 0.98).abs() < 1e-6);
        assert!((pcm[1] + 0.98).abs() < 1e-6);
        assert!((pcm[2] - 0.49).abs() < 1e-6);
    }

    #[test]
    fn sanitize_keeps_quiet_audio_unchanged() {
        let mut pcm = [0.5f32, -0.25];
        sanitize(&mut pcm, 48000, 45.0).unwrap();
        assert_eq!(pcm, [0.5, -0.25], "peak < 0.98 不放大");
        let mut silent = [0.0f32; 4];
        sanitize(&mut silent, 48000, 45.0).unwrap();
        assert_eq!(silent, [0.0; 4], "peak 为 0 增益 1");
    }

    /// 构造最小 WAV 字节（fmt + data）。
    fn wav_bytes(format: u16, bits: u16, channels: u16, rate: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&format.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * channels as u32 * bits as u32 / 8).to_le_bytes());
        out.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn wav_pcm16_roundtrip() {
        let samples = [0i16, 16384, -16384, 32767];
        let data: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
        let wav = wav_bytes(1, 16, 1, 24000, &data);
        let reference = parse_wav(&wav).unwrap();
        assert_eq!(reference.sample_rate, 24000);
        assert_eq!(reference.samples.len(), 4);
        assert_eq!(reference.samples[0], 0.0);
        assert!((reference.samples[1] - 0.5).abs() < 1e-4);
        assert!((reference.samples[2] + 0.5).abs() < 1e-4);
    }

    #[test]
    fn wav_float32_and_stereo_first_channel() {
        let left = [0.25f32, -0.75];
        let mut data = Vec::new();
        for v in left {
            data.extend_from_slice(&v.to_le_bytes());
            data.extend_from_slice(&0.5f32.to_le_bytes());
        }
        let wav = wav_bytes(3, 32, 2, 16000, &data);
        let reference = parse_wav(&wav).unwrap();
        assert_eq!(reference.samples, left);
        assert_eq!(reference.sample_rate, 16000);
    }

    #[test]
    fn wav_rejects_bad_input() {
        assert!(parse_wav(b"not a wav").is_err());
        assert!(parse_wav(&wav_bytes(1, 16, 1, 24000, &[])).is_err()); // 空 data
        assert!(parse_wav(&wav_bytes(1, 8, 1, 24000, &[0])).is_err()); // 8-bit 不支持
        assert!(parse_wav(&wav_bytes(1, 16, 0, 24000, &[0, 0])).is_err()); // 零声道
        let mut truncated = wav_bytes(1, 16, 1, 24000, &[0; 8]);
        truncated.truncate(truncated.len() - 4);
        assert!(parse_wav(&truncated).is_err()); // chunk 越界
    }

    // ---- 工作循环（假引擎注入） ----

    struct FakeEngine<'a> {
        rate: u32,
        outcome: Result<Vec<f32>, String>,
        hook: Option<Box<dyn Fn() + Send + 'a>>,
    }

    impl Synthesizer for FakeEngine<'_> {
        fn sample_rate(&self) -> u32 {
            self.rate
        }
        fn synthesize(&self, _text: &str, _reference: &[f32], _ref_rate: u32, abort: &Abort<'_>, sink: &mut dyn FnMut(&[f32]) -> bool) -> Result<(), String> {
            if let Some(hook) = &self.hook {
                hook();
            }
            let pcm = self.outcome.clone()?;
            if abort.aborted() {
                return Ok(());
            }
            sink(&pcm);
            Ok(())
        }
    }

    /// 临时输出 socket + 接收方 + writer + shared。接收方先绑定（模拟 pre），
    /// writer 惰性建链后逐帧送达；_rx 保持存活到用例结束。
    fn writer_fixture(tag: &str) -> (PathBuf, FrameWriter, Arc<Shared>, FrameSocket<mozart_core::SpeechFrame>) {
        let dir = std::env::temp_dir().join(format!("mozart-tts-synth-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.sock");
        let rx = FrameSocket::<mozart_core::SpeechFrame>::bind(&path, 8).unwrap();
        let shared = Arc::new(Shared::new());
        let writer = FrameWriter::new(path.clone(), shared.clone());
        (path, writer, shared, rx)
    }

    fn cleanup(path: &Path) {
        std::fs::remove_file(path).unwrap();
        let _ = std::fs::remove_dir(path.parent().unwrap());
    }

    fn job(id: &str) -> Job {
        Job { issued_ns: mozart_core::speech::monotonic_ns(), text: "Hello world".to_string(), utterance_id: id.to_string() }
    }

    #[test]
    fn worker_synthesizes_resamples_and_outputs() {
        let (path, mut writer, shared, _rx) = writer_fixture("ok");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        let engine = FakeEngine { rate: TTS_NATIVE_SAMPLE_RATE, outcome: Ok(vec![0.25; 2400]), hook: None };
        tx.send(job("a:1")).unwrap();
        tx.send(job("a:2")).unwrap();
        shared.queue_push();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.synthesized, 2);
        assert_eq!(status.failed, 0);
        assert_eq!(status.queue_depth, 0);
        assert_eq!(status.frames_out, 10);
        assert_eq!(status.state, "idle");
        cleanup(&path);
    }

    #[test]
    fn worker_failure_counts_and_records_reason() {
        let (path, mut writer, shared, _rx) = writer_fixture("fail");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        let engine = FakeEngine { rate: TTS_NATIVE_SAMPLE_RATE, outcome: Err("boom".to_string()), hook: None };
        tx.send(job("a:9")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.synthesized, 0);
        assert_eq!(status.failed, 1);
        assert_eq!(status.frames_out, 0);
        assert_eq!(status.last_error.as_deref(), Some("a:9: boom"));
        cleanup(&path);
    }

    #[test]
    fn worker_rejects_unsupported_rate() {
        let (path, mut writer, shared, _rx) = writer_fixture("rate");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        let engine = FakeEngine { rate: 44100, outcome: Ok(vec![0.25; 4410]), hook: None };
        tx.send(job("a:1")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.failed, 1);
        assert!(status.last_error.unwrap().contains("44100"));
        cleanup(&path);
    }

    #[test]
    fn worker_passes_through_48k() {
        let (path, mut writer, shared, _rx) = writer_fixture("48k");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        let engine = FakeEngine { rate: OUTPUT_SAMPLE_RATE, outcome: Ok(vec![0.25; 960]), hook: None };
        tx.send(job("a:1")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.synthesized, 1);
        assert_eq!(status.frames_out, 1);
        cleanup(&path);
    }

    #[test]
    fn worker_rejects_non_finite_audio() {
        let (path, mut writer, shared, _rx) = writer_fixture("nan");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        let engine = FakeEngine { rate: TTS_NATIVE_SAMPLE_RATE, outcome: Ok(vec![f32::NAN; 2400]), hook: None };
        tx.send(job("a:1")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.failed, 1);
        assert_eq!(status.synthesized, 0);
        assert_eq!(status.frames_out, 0);
        assert!(status.last_error.unwrap().contains("非有限"));
        cleanup(&path);
    }

    #[test]
    fn worker_rejects_over_duration_cap() {
        // 文本 1 字符 → 上限 8 s；引擎单块返回 9 s @ 24 kHz（total_samples == 0 时超限拒绝）。
        let (path, mut writer, shared, _rx) = writer_fixture("long");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        let engine = FakeEngine { rate: TTS_NATIVE_SAMPLE_RATE, outcome: Ok(vec![0.1; 216_000]), hook: None };
        tx.send(Job { issued_ns: mozart_core::speech::monotonic_ns(), text: "x".to_string(), utterance_id: "a:1".to_string() }).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.failed, 1);
        assert_eq!(status.synthesized, 0);
        assert_eq!(status.frames_out, 0);
        assert!(status.last_error.unwrap().contains("超上限"));
        cleanup(&path);
    }

    #[test]
    fn streaming_over_cap_truncates_gracefully_without_failing() {
        use std::sync::atomic::AtomicUsize;

        struct OverCapStreamEngine {
            delivered_segments: Arc<AtomicUsize>,
        }
        impl Synthesizer for OverCapStreamEngine {
            fn sample_rate(&self) -> u32 {
                OUTPUT_SAMPLE_RATE
            }
            fn synthesize(
                &self,
                _text: &str,
                _reference: &[f32],
                _ref_rate: u32,
                _abort: &Abort<'_>,
                sink: &mut dyn FnMut(&[f32]) -> bool,
            ) -> Result<(), String> {
                // 5 段 × 1.0 s = 5.0 s；短句 "It." 预算 2.0 s，第 3 段触发上限并优雅停止。
                for _ in 0..5 {
                    if !sink(&vec![0.1; OUTPUT_SAMPLE_RATE as usize]) {
                        break;
                    }
                    self.delivered_segments
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(())
            }
        }

        let (path, mut writer, shared, _rx) = writer_fixture("stream-cap");
        let stop = AtomicBool::new(false);
        let delivered = Arc::new(AtomicUsize::new(0));
        let engine = OverCapStreamEngine {
            delivered_segments: delivered.clone(),
        };
        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(Job {
            issued_ns: mozart_core::speech::monotonic_ns(),
            text: "It.".to_string(),
            utterance_id: "cap:1".to_string(),
        })
        .unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);

        let status = shared.status();
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(status.synthesized, 1);
        assert_eq!(status.failed, 0);
        assert_eq!(status.frames_out, 100);
        assert_eq!(status.last_error, None);
        cleanup(&path);
    }

    #[test]
    fn stop_during_synthesis_discards_result() {
        let (path, mut writer, shared, _rx) = writer_fixture("stop");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        let engine = FakeEngine {
            rate: TTS_NATIVE_SAMPLE_RATE,
            outcome: Ok(vec![0.25; 2400]),
            hook: Some(Box::new(|| stop.store(true, Relaxed))),
        };
        tx.send(job("a:1")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.synthesized, 0);
        assert_eq!(status.frames_out, 0);
        assert_eq!(status.state, "idle");
        cleanup(&path);
    }

    #[test]
    fn stop_before_run_abandons_queue() {
        let (path, mut writer, shared, _rx) = writer_fixture("prestop");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(true);
        let engine = FakeEngine { rate: TTS_NATIVE_SAMPLE_RATE, outcome: Ok(vec![0.25; 2400]), hook: None };
        tx.send(job("a:1")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.synthesized, 0);
        assert_eq!(status.frames_out, 0);
        cleanup(&path);
    }

    #[test]
    fn job_stop_cancels_inflight_and_drains_queue() {
        // TTS_JOB_STOP 推进代际：在途句取消、在队两句下一轮清空，全部计 stopped。
        let (path, mut writer, shared, _rx) = writer_fixture("jobstop");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        let hook_shared = shared.clone();
        let engine = FakeEngine {
            rate: TTS_NATIVE_SAMPLE_RATE,
            outcome: Ok(vec![0.25; 2400]),
            hook: Some(Box::new(move || hook_shared.stop_jobs())),
        };
        for id in ["a:1", "a:2", "a:3"] {
            tx.send(job(id)).unwrap();
            shared.queue_push();
        }
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.synthesized, 0);
        assert_eq!(status.failed, 0);
        assert_eq!(status.frames_out, 0);
        assert_eq!(status.stopped, 3, "在途 1 + 在队 2 全部取消");
        assert_eq!(status.queue_depth, 0);
        cleanup(&path);
    }

    #[test]
    fn job_stop_then_new_job_synthesizes_normally() {
        // 停止只取消当时在途/在队任务；代际稳定后新任务正常合成。
        let (path, mut writer, shared, _rx) = writer_fixture("jobstop-resume");
        let (tx, rx) = mpsc::sync_channel(4);
        let stop = AtomicBool::new(false);
        shared.stop_jobs(); // 先停止（无在途任务）。
        let engine = FakeEngine { rate: TTS_NATIVE_SAMPLE_RATE, outcome: Ok(vec![0.25; 2400]), hook: None };
        tx.send(job("a:9")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(rx, &engine, None, &mut writer, &shared, &stop);
        let status = shared.status();
        assert_eq!(status.synthesized, 1, "停止后的新任务必须正常合成");
        assert_eq!(status.stopped, 0);
        cleanup(&path);
    }

    /// 流式直播：引擎分三段交付（段间睡眠模拟解码耗时），首帧须在整句合成完成前
    /// 送达接收方（边合成边发），帧序号跨段连续。整句批量实现会在此超时失败。
    #[test]
    fn streaming_outputs_first_segment_before_synthesis_completes() {
        use std::sync::atomic::AtomicU64;
        use std::time::Instant;

        let (path, mut writer, shared, rx) = writer_fixture("stream");
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        let first_frame_ms = Arc::new(AtomicU64::new(u64::MAX));
        let synth_done_ms = Arc::new(AtomicU64::new(u64::MAX));

        let receiver = {
            let first = first_frame_ms.clone();
            std::thread::spawn(move || {
                for idx in 0..3u32 {
                    let frame = rx.recv(Some(Duration::from_secs(5))).unwrap();
                    if idx == 0 {
                        first.store(start.elapsed().as_millis() as u64, Relaxed);
                    }
                    let mozart_core::FrameMeta { frame_idx, .. } = frame.frame.meta;
                    assert_eq!(frame_idx, idx, "帧序号须跨段连续");
                }
            })
        };

        struct SegEngine {
            start: Instant,
            done: Arc<AtomicU64>,
        }
        impl Synthesizer for SegEngine {
            fn sample_rate(&self) -> u32 {
                OUTPUT_SAMPLE_RATE
            }
            fn synthesize(&self, _t: &str, _r: &[f32], _rr: u32, abort: &Abort<'_>, sink: &mut dyn FnMut(&[f32]) -> bool) -> Result<(), String> {
                for i in 0..3 {
                    if abort.aborted() {
                        return Ok(());
                    }
                    if !sink(&vec![0.25; mozart_core::OUTPUT_SAMPLES]) {
                        return Ok(());
                    }
                    if i < 2 {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                }
                self.done.store(self.start.elapsed().as_millis() as u64, Relaxed);
                Ok(())
            }
        }
        let engine = SegEngine { start, done: synth_done_ms.clone() };

        let (tx, jobs_rx) = mpsc::sync_channel(1);
        tx.send(job("a:1")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(jobs_rx, &engine, None, &mut writer, &shared, &stop);
        receiver.join().unwrap();

        let first = first_frame_ms.load(Relaxed);
        let done = synth_done_ms.load(Relaxed);
        assert!(first < done, "首帧 {first} ms 须早于整句合成完成 {done} ms（边合成边发）");
        let status = shared.status();
        assert_eq!(status.synthesized, 1);
        assert_eq!(status.frames_out, 3);
        cleanup(&path);
    }

    /// 流式跨段增益：首段峰值超 0.98 将句内增益压到 0.5 后，次段峰值 0.5
    /// 须沿用 0.5 增益（输出 0.25），不得跳回 1.0。
    #[test]
    fn streaming_keeps_running_gain_monotonic_across_segments() {
        struct TwoSegEngine;
        impl Synthesizer for TwoSegEngine {
            fn sample_rate(&self) -> u32 {
                OUTPUT_SAMPLE_RATE
            }
            fn synthesize(
                &self,
                _text: &str,
                _reference: &[f32],
                _ref_rate: u32,
                _abort: &Abort<'_>,
                sink: &mut dyn FnMut(&[f32]) -> bool,
            ) -> Result<(), String> {
                assert!(sink(&vec![1.96f32; mozart_core::OUTPUT_SAMPLES]));
                assert!(sink(&vec![0.5f32; mozart_core::OUTPUT_SAMPLES]));
                Ok(())
            }
        }

        let (path, mut writer, shared, rx) = writer_fixture("gain");
        let stop = AtomicBool::new(false);
        let (tx, jobs_rx) = mpsc::sync_channel(1);
        tx.send(job("a:1")).unwrap();
        shared.queue_push();
        drop(tx);
        run_with(jobs_rx, &TwoSegEngine, None, &mut writer, &shared, &stop);

        let f0 = rx.recv(Some(Duration::from_secs(2))).unwrap();
        let f1 = rx.recv(Some(Duration::from_secs(2))).unwrap();
        let p0 = f0.frame.pcm;
        let p1 = f1.frame.pcm;
        assert!((p0[0] - TARGET_PEAK).abs() < 1e-6);
        assert!((p1[0] - 0.25).abs() < 1e-6, "次段须沿用 0.5 增益：{}", p1[0]);
        cleanup(&path);
    }

    /// 预合成解耦：播放第 1 句（~280 ms）的同时提前跑完第 2 句 LM 耗时（180 ms），
    /// 第 1 句末帧与第 2 句首帧之间的空白须明显小于 LM 耗时，不再串行卡顿。
    #[test]
    fn prefetch_overlaps_next_sentence_lm_with_current_playback() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        const LM_DELAY: Duration = Duration::from_millis(180);
        const FRAMES_PER_UTT: usize = 15; // 14 * 20ms = 280ms 播放时长
        struct SlowLmEngine {
            calls: Arc<AtomicUsize>,
            second_synth_start: Arc<Mutex<Option<Instant>>>,
        }
        impl Synthesizer for SlowLmEngine {
            fn sample_rate(&self) -> u32 {
                OUTPUT_SAMPLE_RATE
            }
            fn synthesize(
                &self,
                _t: &str,
                _r: &[f32],
                _rr: u32,
                abort: &Abort<'_>,
                sink: &mut dyn FnMut(&[f32]) -> bool,
            ) -> Result<(), String> {
                let idx = self.calls.fetch_add(1, Relaxed);
                if idx == 1 {
                    *self.second_synth_start.lock().unwrap() = Some(Instant::now());
                }
                std::thread::sleep(LM_DELAY);
                if abort.aborted() {
                    return Ok(());
                }
                let _ = sink(&vec![0.25; FRAMES_PER_UTT * mozart_core::OUTPUT_SAMPLES]);
                Ok(())
            }
        }

        let (path, mut writer, shared, rx) = writer_fixture("prefetch-overlap");
        let stop = AtomicBool::new(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let second_synth_start = Arc::new(Mutex::new(None));
        let engine = SlowLmEngine {
            calls: calls.clone(),
            second_synth_start: second_synth_start.clone(),
        };

        let j1 = job("a:1");
        let mut j2 = job("a:2");
        j2.issued_ns = j1.issued_ns + 1;

        let (tx, jobs_rx) = mpsc::sync_channel(4);
        tx.send(j1).unwrap();
        tx.send(j2).unwrap();
        shared.queue_push();
        shared.queue_push();
        drop(tx);

        let receiver = std::thread::spawn(move || {
            let mut s1_last = None;
            let mut s2_first = None;
            for idx in 0..(FRAMES_PER_UTT * 2) {
                let frame = rx.recv(Some(Duration::from_secs(5))).unwrap();
                let stamp = frame.issued_ns;
                if idx == FRAMES_PER_UTT - 1 {
                    s1_last = Some((Instant::now(), stamp));
                } else if idx == FRAMES_PER_UTT {
                    s2_first = Some((Instant::now(), stamp));
                }
            }
            (s1_last.unwrap(), s2_first.unwrap())
        });

        run_with(jobs_rx, &engine, None, &mut writer, &shared, &stop);
        let ((s1_last_at, _s1_stamp), (s2_first_at, _s2_stamp)) = receiver.join().unwrap();

        let s2_start = second_synth_start.lock().unwrap().expect("应已开始合成第 2 句");
        assert!(
            s2_start < s1_last_at,
            "第 2 句须在第 1 句播完前提前开始合成"
        );
        let gap = s2_first_at.saturating_duration_since(s1_last_at);
        assert!(
            gap < Duration::from_millis(100),
            "句间切换空白 {} ms 须远小于 LM 耗时 {} ms",
            gap.as_millis(),
            LM_DELAY.as_millis()
        );
        let status = shared.status();
        assert_eq!(status.synthesized, 2);
        assert_eq!(status.frames_out, (FRAMES_PER_UTT * 2) as u64);
        assert_eq!(status.state, "idle");
        cleanup(&path);
    }

    /// 预合成槽容量严格为 1：第 1 句播放期间最多预合成第 2 句，第 3 句须等第 1 句交出
    /// 播放槽（第 2 句弹出预合成槽）后才能开始合成，避免超前堆积多个长句。
    #[test]
    fn prefetch_slot_bounds_ahead_to_single_utterance() {
        use std::sync::atomic::AtomicUsize;

        const FRAMES_S1: usize = 45; // 44 * 20ms = 880ms
        struct CountingEngine {
            calls: Arc<AtomicUsize>,
        }
        impl Synthesizer for CountingEngine {
            fn sample_rate(&self) -> u32 {
                OUTPUT_SAMPLE_RATE
            }
            fn synthesize(
                &self,
                _t: &str,
                _r: &[f32],
                _rr: u32,
                _abort: &Abort<'_>,
                sink: &mut dyn FnMut(&[f32]) -> bool,
            ) -> Result<(), String> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let frames = if n == 1 { FRAMES_S1 } else { 3 };
                let _ = sink(&vec![0.25; frames * mozart_core::OUTPUT_SAMPLES]);
                Ok(())
            }
        }

        let (path, mut writer, shared, rx) = writer_fixture("prefetch-bound");
        let stop = AtomicBool::new(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let engine = CountingEngine { calls: calls.clone() };

        let j1 = job("a:1");
        let mut j2 = job("a:2");
        let mut j3 = job("a:3");
        j2.issued_ns = j1.issued_ns + 1;
        j3.issued_ns = j1.issued_ns + 2;

        let (tx, jobs_rx) = mpsc::sync_channel(4);
        tx.send(j1).unwrap();
        tx.send(j2).unwrap();
        tx.send(j3).unwrap();
        shared.queue_push();
        shared.queue_push();
        shared.queue_push();
        drop(tx);

        let receiver = std::thread::spawn(move || {
            for _ in 0..(FRAMES_S1 + 6) {
                let _ = rx.recv(Some(Duration::from_secs(5))).unwrap();
            }
        });

        let probe_calls = calls.clone();
        let probe_shared = shared.clone();
        let probe = std::thread::spawn(move || {
            // 等待第 2 句也进入预合成槽且第 1 句仍在播放窗口内。
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while probe_calls.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                assert!(std::time::Instant::now() < deadline, "超时未见第 2 句预合成");
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(100));
            let s1_frames_so_far = probe_shared.status().frames_out;
            assert!(
                s1_frames_so_far < FRAMES_S1 as u64,
                "探针超时未停在第 1 句播放窗口内：{s1_frames_so_far}/{FRAMES_S1}"
            );
            assert_eq!(
                probe_calls.load(std::sync::atomic::Ordering::SeqCst),
                2,
                "第 1 句仅播出 {s1_frames_so_far}/{FRAMES_S1} 帧时不得开始合成第 3 句"
            );
        });

        run_with(jobs_rx, &engine, None, &mut writer, &shared, &stop);
        probe.join().unwrap();
        receiver.join().unwrap();

        let status = shared.status();
        assert_eq!(status.synthesized, 3);
        assert_eq!(status.queue_depth, 0);
        assert_eq!(status.state, "idle");
        cleanup(&path);
    }

    /// 运行期触发 TTS_JOB_STOP：正播放的第 1 句立即中止，已在预合成槽的第 2 句与
    /// 在队列的第 3 句均不得播出且全部计入 stopped，最终回落 idle。
    #[test]
    fn job_stop_cancels_playing_prefetched_and_queued_utterances() {
        use std::sync::atomic::AtomicUsize;

        struct ThreeJobEngine {
            calls: Arc<AtomicUsize>,
        }
        impl Synthesizer for ThreeJobEngine {
            fn sample_rate(&self) -> u32 {
                OUTPUT_SAMPLE_RATE
            }
            fn synthesize(
                &self,
                _t: &str,
                _r: &[f32],
                _rr: u32,
                _abort: &Abort<'_>,
                sink: &mut dyn FnMut(&[f32]) -> bool,
            ) -> Result<(), String> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let frames = if n == 1 { 30 } else { 5 }; // 第 1 句 ~580ms，足够第 2 句进入预合成槽
                let _ = sink(&vec![0.25; frames * mozart_core::OUTPUT_SAMPLES]);
                Ok(())
            }
        }

        let (path, mut writer, shared, rx) = writer_fixture("jobstop-prefetch");
        let stop = AtomicBool::new(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let engine = ThreeJobEngine { calls: calls.clone() };

        let j1 = job("a:1");
        let mut j2 = job("a:2");
        let mut j3 = job("a:3");
        j2.issued_ns = j1.issued_ns + 1;
        j3.issued_ns = j1.issued_ns + 2;
        let s1_ns = j1.issued_ns;
        let s2_ns = j2.issued_ns;
        let s3_ns = j3.issued_ns;

        let (tx, jobs_rx) = mpsc::sync_channel(4);
        tx.send(j1).unwrap();
        tx.send(j2).unwrap();
        tx.send(j3).unwrap();
        shared.queue_push();
        shared.queue_push();
        shared.queue_push();
        drop(tx);

        let stopper_shared = shared.clone();
        let stopper_calls = calls.clone();
        let stopper = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while stopper_calls.load(std::sync::atomic::Ordering::SeqCst) < 2
                || stopper_shared.status().frames_out < 1
            {
                assert!(std::time::Instant::now() < deadline, "超时未进入第1句播放+第2句预合成态");
                std::thread::sleep(Duration::from_millis(5));
            }
            stopper_shared.stop_jobs();
        });

        run_with(jobs_rx, &engine, None, &mut writer, &shared, &stop);
        stopper.join().unwrap();

        let mut seen_s1 = 0usize;
        let mut seen_other = 0usize;
        while let Ok(frame) = rx.recv(Some(Duration::from_millis(50))) {
            let stamp = frame.issued_ns;
            if stamp == s1_ns {
                seen_s1 += 1;
            } else {
                assert!(stamp != s2_ns && stamp != s3_ns, "被取消的预合成句/排队句不得发帧");
                seen_other += 1;
            }
        }
        assert!(seen_s1 >= 1 && seen_s1 < 30, "第 1 句应在中途停止：seen_s1={seen_s1}");
        assert_eq!(seen_other, 0);

        let status = shared.status();
        assert_eq!(status.synthesized, 0);
        assert_eq!(status.failed, 0);
        assert_eq!(status.stopped, 3, "播放中 1 + 预合成槽 1 + 队列 1 全部计 stopped");
        assert_eq!(status.queue_depth, 0);
        assert_eq!(status.state, "idle");
        cleanup(&path);
    }

    #[test]
    fn managed_loop_supports_deferred_load_unload_cache_and_busy_rejection() {
        use std::sync::atomic::AtomicUsize;

        struct BlockingSynth {
            entered: mpsc::Sender<()>,
            release: Arc<(Mutex<bool>, Condvar)>,
            dropped: Arc<AtomicUsize>,
        }
        impl Drop for BlockingSynth {
            fn drop(&mut self) {
                self.dropped.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        impl Synthesizer for BlockingSynth {
            fn sample_rate(&self) -> u32 {
                OUTPUT_SAMPLE_RATE
            }
            fn synthesize(
                &self,
                _t: &str,
                _r: &[f32],
                _rr: u32,
                _abort: &Abort<'_>,
                sink: &mut dyn FnMut(&[f32]) -> bool,
            ) -> Result<(), String> {
                let _ = self.entered.send(());
                let (lock, cv) = &*self.release;
                let mut ready = lock.lock().unwrap();
                while !*ready {
                    ready = cv.wait(ready).unwrap();
                }
                let _ = sink(&vec![0.1; mozart_core::OUTPUT_SAMPLES]);
                Ok(())
            }
        }

        let (path, mut writer, shared, _rx) = writer_fixture("managed");
        let stop = Arc::new(AtomicBool::new(false));
        let (jobs_tx, jobs_rx) = mpsc::sync_channel(4);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (entered_tx, entered_rx) = mpsc::channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let loads = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let cache_hits = Arc::new(AtomicUsize::new(0));

        let worker_shared = shared.clone();
        let worker_stop = stop.clone();
        let worker_loads = loads.clone();
        let worker_drops = drops.clone();
        let worker_cache_hits = cache_hits.clone();
        let worker_release = release.clone();
        let handle = std::thread::spawn(move || {
            run_managed(
                jobs_rx,
                cmd_rx,
                None,
                None,
                move |cache| {
                    worker_loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if cache.is_some() {
                        worker_cache_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    } else {
                        *cache = Some(vec![1, 2, 3]);
                    }
                    Ok(Box::new(BlockingSynth {
                        entered: entered_tx.clone(),
                        release: worker_release.clone(),
                        dropped: worker_drops.clone(),
                    }))
                },
                None,
                &mut writer,
                &worker_shared,
                &worker_stop,
            );
        });

        assert!(!shared.model_loaded());
        let (tx, rx) = mpsc::channel();
        cmd_tx.send(SynthCmd::Load(tx)).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), Ok(()));
        assert!(shared.model_loaded());
        assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(cache_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 触发合成进入阻塞，验证 synthesizing 期间 control::dispatch_with_cmd 对 TTS_UNLOAD_MODEL 返回 Busy。
        shared.queue_push();
        jobs_tx.send(job("m:1")).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(shared.is_busy());
        let unload_busy: serde_json::Value = serde_json::from_slice(&crate::control::dispatch_with_cmd(
            &mozart_core::ctl::Message {
                header: mozart_core::ctl::Header::new(mozart_core::ctl::TTS_UNLOAD_MODEL, 1, 0),
                body: Vec::new(),
            },
            &shared,
            &cmd_tx,
        ))
        .unwrap();
        assert_eq!(unload_busy["status"], "error");
        assert_eq!(unload_busy["code"], mozart_core::ctl::CODE_BUSY);

        // 解除阻塞并等待播放完成，再卸载。
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while shared.is_busy() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }

        let (tx, rx) = mpsc::channel();
        cmd_tx.send(SynthCmd::Unload(tx)).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), Ok(()));
        assert!(!shared.model_loaded());
        assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 重载时复用缓存的 reference_codes。
        let (tx, rx) = mpsc::channel();
        cmd_tx.send(SynthCmd::Load(tx)).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), Ok(()));
        assert!(shared.model_loaded());
        assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(cache_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        stop.store(true, Relaxed);
        drop(jobs_tx);
        drop(cmd_tx);
        handle.join().unwrap();
        cleanup(&path);
    }
}
