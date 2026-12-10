//! 声学-文本联合提前切句（SPEC-05 步骤 5.2.6）。
//!
//! 触发条件是「连续静音 + SAVA 列 0 概率」双门同时满足，两道门都随段长线性放宽：
//! 段越长，越容易在浅停顿处切开，避免被 20 s 上限硬切。触发后不立即切，先做至多
//! 约 0.45 s 的因果前瞻：若切点后的下一个 token 是当前词的续接片断，说明切点落在词中，
//! 把切点顺延到词末再重新确认。最后用中英文本门否决会把词或论元切散的边界。
//!
//! 语种不显式区分：中英混说走同一套判定。文本门只在对应 token 已经吐出时生效，
//! 判定只使用当前帧及之前吐出的 token（严格因果）。

use crate::ffi::TokenPiece;
use std::collections::HashSet;
use std::sync::OnceLock;

/// 帧时长（秒），与解码线程的 20 ms 帧一致。
pub const FRAME_S: f32 = mozart_core::FRAME_MS as f32 / 1000.0;
/// 最短段长（90 帧 = 1.8 s）：短于此不产生候选。
const MIN_SEGMENT_FRAMES: u64 = 90;
/// 段长上限（1000 帧 = 20 s）：到上限必须切出。
pub const CAP_FRAMES: u64 = 1000;
/// 切点至少晚于段起点 3 帧（0.06 s），避免切出零长段。
const CUT_MARGIN_FRAMES: u64 = 3;
/// token 吐出即代表该帧解码到它的末尾，切点取最后 token 时间戳加六帧（0.12 s），贴近声学词尾。
pub(crate) const TOKEN_TAIL_FRAMES: u64 = 6;
/// 静音门：短段要求深停顿，长段放宽到浅停顿。
const SILENCE_HOLD_S: f32 = 0.52;
const SILENCE_IDLE_S: f32 = 0.25;
/// 静音门的放宽区间（3 s → 10 s）。
const SILENCE_RAMP_FROM_S: f32 = 3.0;
const SILENCE_RAMP_TO_S: f32 = 10.0;
/// 概率门的放宽区间：起点即最短段长，8 s 降到 `th_lo`，8–13 s 继续降到下限地板。
const PROB_RAMP_TO_S: f32 = 8.0;
const PROB_LONG_TO_S: f32 = 13.0;
/// 概率门下限相对起始阈值的落差，以及下限地板。
const PROB_DROP: f32 = 0.13;
const PROB_FLOOR: f32 = 0.50;
/// 中文左末字为 `的` 或英文句尾弱悬挂词时的软抬门槛（不否决）。
const DE_SILENCE_S: f32 = 0.30;
const DE_PROB: f32 = 0.85;
/// 最小有效 token 数：更短的段落是 `啊` 一类的碎段，并入下一段。
const MIN_TOKENS: usize = 4;
/// 短答（段长 < 1.8 s 或未提交 token < 4）的高置信软切门限：静音与 SAVA 概率同时够高且 token 静止时允许开候选。
const SHORT_TURN_SILENCE_S: f32 = 0.80;
const SHORT_TURN_TOKEN_LAG_FRAMES: u64 = 40;
/// 因果前瞻窗口：450 ms 向上取整到帧，候选满 23 帧才定案。
const CONFIRM_WINDOW_FRAMES: u64 = 23;
/// token 静默证明：候选期间最后 token 至少落后 22 帧（0.44 s），才说明没有续接片断。
const PROOF_LAG_FRAMES: u64 = 22;
/// 常规长静音兜底门限（秒）：持续静音超过此值且 token 静止时，越过短段、虚词否决
/// 与 SAVA 概率门强行收句，避免短答拖到 20 s 硬上限。
const SILENCE_FALLBACK_S: f32 = 1.20;
/// 常规长静音兜底的 token 静默滞后（45 帧 = 0.90 s）：覆盖流式识别吐词滞后（约 0.3–0.45 s），
/// 使 1.40 s 轮间停顿的短答可干净切开，同时防止正常语流中突发响声误切。
const SILENCE_FALLBACK_TOKEN_LAG_FRAMES: u64 = 45;
/// 左末为悬挂词（如 `"because"`、`"因为"`）时的长静音兜底保护门限（1.50 s / 75 帧）：
/// 防止 0.85–1.15 s 句中停顿越过悬挂词门被强切。
const HANG_SILENCE_FALLBACK_S: f32 = 1.50;
const HANG_SILENCE_FALLBACK_TOKEN_LAG_FRAMES: u64 = 75;
/// 长段（400 帧 = 8 s）长静音兜底：段已较长时在明显停顿处收句，减少撞 20 s 硬上限。
const LONG_SEGMENT_FRAMES: u64 = 400;
const LONG_SILENCE_FALLBACK_S: f32 = 0.60;
const LONG_SILENCE_FALLBACK_TOKEN_LAG_FRAMES: u64 = 30;

/// 切分归因（写入 `MOZART_ASR_TURN_TRACE`）。
pub const REASON_PAUSE: &str = "sava_pause";
pub const REASON_SILENCE: &str = "sava_silence";
pub const REASON_CAP: &str = "sava_cap";
pub const REASON_ADVANCE: &str = "sava_advance";

/// 挂在停顿处会把论元切走的英文功能词（小写）。
const HANG_EN: &[&str] = &[
    "a", "an", "the", "of", "to", "in", "on", "for", "with", "and", "or", "but", "which", "is",
    "are", "was", "were", "be", "been", "being", "am", "do", "does", "did", "have", "has", "had",
    "will", "would", "can", "could", "should", "may", "might", "must", "my", "your", "his", "her",
    "its", "our", "their", "these", "those", "what", "who", "whom", "whose", "when", "where",
    "why", "how", "as", "at", "by", "from", "into", "about", "over", "under", "than", "if", "not",
    "no", "nor", "each", "every", "any", "very", "much", "many", "such", "own", "same", "other",
    "another", "also", "just", "only", "even", "because", "while", "since", "although", "though",
    "unless", "until", "before", "after", "whether", "whereas",
];
/// 常见可作句尾但也可续接的英文代词/副词（小写）：抬高门槛，不硬否决。
const SOFT_HANG_EN: &[&str] = &["that", "this", "there", "here", "so", "then"];
/// 英文右首缩写与撇号片断（小写）：切点落在它们之前等于切断了上一个词。
const CLITIC_EN: &[&str] = &["n't", "s", "t", "d", "ll", "re", "ve", "m"];
/// 悬在段尾就缺谓语的汉语虚词与助词（不含 `的`/`吧`/`吗`/`嘛`/`啊`/`呢`）。
const HANG_ZH: &str = "在把被和与或及而但因就都也还又才很太更最不没未别让给对从向于为以所之其这那个些种位件次点是有会能要该可应必须并且地得着过们";
/// 末字落在 `HANG_ZH` 但多字词尾本身已可收句的汉语常见结束语（不含连词/开句词）。
const COMPLETE_ZH_ENDINGS: &[&str] = &[
    "没有", "可以", "不可以", "不是", "我们", "你们", "他们", "她们", "它们", "人们", "应该",
    "可能", "不会", "不能", "不要", "一点", "一些", "所有",
];
/// 汉语右首虚词：它们归下一段会失去依附。
const DEP_ZH: &str = "的了着过们呢吗吧啊儿么地得之乎者";

/// 切句候选：等前瞻窗口结束或下一个 token 到达后定案。
struct Pending {
    /// 候选切点（绝对帧号）。
    pos_frame: u64,
    /// 候选生成帧号。
    since_frame: u64,
    /// 候选时的已吐 token 数，切点只收走此前的 token。
    tokens: usize,
    reason: &'static str,
}

/// 段选择器的判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutDecision {
    /// 在 `end_frame` 之前（不含）切出；`cut_token_idx` 之前的 token 归本句。
    Cut {
        end_frame: u64,
        cut_token_idx: usize,
        reason: &'static str,
    },
    /// 无未提交 token 的段到达上限：前移段起点，不发空 final。
    AdvanceEmpty { end_frame: u64 },
}

/// 一帧的观测输入。
pub struct StepInput<'a> {
    /// 绝对帧号（20 ms 一帧，从解码线程启动起算，流复位后不回退）。
    pub frame: u64,
    /// 当前流已吐出的全部 token。
    pub tokens: &'a [TokenPiece],
    /// 已提交到 final 的 token 数，不超过 `tokens` 长度。
    pub committed_tokens: usize,
    /// 当前流起点对应的绝对帧号：token 时间戳加上它才与帧号同钟。
    pub stream_origin_frame: u64,
    /// 当前连续静音时长（秒）。
    pub silence_s: f32,
    /// 本帧 SAVA 列 0 概率；`None` 表示本帧未推进 40 ms 模型帧，沿用上次值。
    pub sava_p: Option<f32>,
}

/// 声学-文本联合段选择器。
pub struct EarlySegmenter {
    /// 当前段起点（绝对帧）。
    seg_start: u64,
    pending: Option<Pending>,
    /// 本轮已否决的切点帧号；切句与复位后清空。
    vetoed: HashSet<u64>,
    last_prob: Option<f32>,
    th_hi: f32,
    th_lo: f32,
}

impl EarlySegmenter {
    /// `th_hi` 为 SAVA 起始概率门（`MOZART_ASR_SAVA_THRESHOLD`），下限按固定落差下探。
    pub fn new(th_hi: f32) -> Self {
        Self {
            seg_start: 0,
            pending: None,
            vetoed: HashSet::new(),
            last_prob: None,
            th_hi,
            th_lo: (th_hi - PROB_DROP).clamp(PROB_FLOOR.min(th_hi), th_hi),
        }
    }

    /// 段起点对齐到 `frame`，候选与黑名单清空（流复位或收尾后调用）。
    pub fn reset(&mut self, frame: u64) {
        self.seg_start = frame;
        self.pending = None;
        self.vetoed.clear();
        self.last_prob = None;
    }

    /// 推进一帧，返回本帧要执行的切句动作。
    pub fn step(&mut self, input: StepInput<'_>) -> Option<CutDecision> {
        if let Some(p) = input.sava_p {
            self.last_prob = Some(p);
        }
        let committed = input.committed_tokens.min(input.tokens.len());
        let elapsed_frames = input.frame.saturating_sub(self.seg_start);
        let pos_frame = input
            .tokens
            .last()
            .map(|t| input.stream_origin_frame + frame_of(t.timestamp_s) + TOKEN_TAIL_FRAMES);
        if elapsed_frames >= CAP_FRAMES {
            return Some(self.cap(&input, committed, pos_frame));
        }
        if let Some(pending) = self.pending.take() {
            if let Some(decision) = self.confirm(&input, pending) {
                return Some(decision);
            }
            if self
                .pending
                .as_ref()
                .is_none_or(|p| input.frame.saturating_sub(p.since_frame) > CONFIRM_WINDOW_FRAMES)
            {
                return self.silence_fallback(&input, committed, elapsed_frames, pos_frame);
            }
            return None;
        }
        self.trigger(&input, committed, elapsed_frames, pos_frame);
        if self.pending.is_some() {
            return None;
        }
        self.silence_fallback(&input, committed, elapsed_frames, pos_frame)
    }

    /// 长静音兜底：持续静音与 token 静止同时满足时，越过短段、虚词否决与 SAVA 概率门收句。
    /// 长段（≥ 8 s）使用更短的静音门限，减少拖到 20 s 硬上限。
    fn silence_fallback(
        &mut self,
        input: &StepInput<'_>,
        committed: usize,
        elapsed_frames: u64,
        pos_frame: Option<u64>,
    ) -> Option<CutDecision> {
        if input.tokens.len() <= committed || elapsed_frames < CUT_MARGIN_FRAMES {
            return None;
        }
        let pos = pos_frame?;
        let (silence_need, lag_need) = if elapsed_frames >= LONG_SEGMENT_FRAMES {
            (LONG_SILENCE_FALLBACK_S, LONG_SILENCE_FALLBACK_TOKEN_LAG_FRAMES)
        } else if !left_gate_tokens(&input.tokens[committed..]) {
            (HANG_SILENCE_FALLBACK_S, HANG_SILENCE_FALLBACK_TOKEN_LAG_FRAMES)
        } else {
            (SILENCE_FALLBACK_S, SILENCE_FALLBACK_TOKEN_LAG_FRAMES)
        };
        if input.silence_s < silence_need {
            return None;
        }
        let last_token_frame = input
            .stream_origin_frame
            .saturating_add(frame_of(input.tokens[input.tokens.len() - 1].timestamp_s));
        if input.frame.saturating_sub(last_token_frame) < lag_need {
            return None;
        }
        let end_frame = pos.clamp(self.seg_start + CUT_MARGIN_FRAMES, input.frame);
        self.seg_start = end_frame;
        self.pending = None;
        self.vetoed.clear();
        Some(CutDecision::Cut {
            end_frame,
            cut_token_idx: input.tokens.len(),
            reason: REASON_SILENCE,
        })
    }

    /// 段长到上限：有未提交 token 就切出，否则前移段起点（纯静音/音乐区）。
    fn cap(
        &mut self,
        input: &StepInput<'_>,
        committed: usize,
        pos_frame: Option<u64>,
    ) -> CutDecision {
        let Some(pos) = pos_frame.filter(|_| input.tokens.len() > committed) else {
            self.pending = None;
            self.vetoed.clear();
            self.seg_start = input.frame;
            return CutDecision::AdvanceEmpty {
                end_frame: input.frame,
            };
        };
        // 上限是兜底：优先不丢文本，切点不早于段起点之后 0.06 s，也不落在未来帧。
        let end_frame = pos.clamp(self.seg_start + CUT_MARGIN_FRAMES, input.frame);
        self.seg_start = end_frame;
        self.pending = None;
        self.vetoed.clear();
        CutDecision::Cut {
            end_frame,
            cut_token_idx: input.tokens.len(),
            reason: REASON_CAP,
        }
    }

    /// 候选定案：新 token 到达按右首文本门定案，否则等满前瞻窗口按左末文本门定案。
    fn confirm(&mut self, input: &StepInput<'_>, pending: Pending) -> Option<CutDecision> {
        if pending.tokens == 0 || pending.tokens > input.tokens.len() {
            return None;
        }
        if input.tokens.len() > pending.tokens {
            let mut idx = pending.tokens;
            while idx < input.tokens.len()
                && is_continuation(&input.tokens[idx - 1].text, &input.tokens[idx].text)
            {
                idx += 1;
            }
            let updated = if idx > pending.tokens {
                Pending {
                    pos_frame: input.stream_origin_frame
                        + frame_of(input.tokens[idx - 1].timestamp_s)
                        + TOKEN_TAIL_FRAMES,
                    since_frame: input.frame,
                    tokens: idx,
                    reason: pending.reason,
                }
            } else {
                pending
            };
            if idx == input.tokens.len() {
                // 词中续接直到当前末 token：切点顺延到当前词末，重新等待确认。
                self.pending = Some(updated);
                return None;
            }
            let committed = input.committed_tokens.min(input.tokens.len());
            if updated.tokens.saturating_sub(committed) < MIN_TOKENS {
                // 新句已开口但待切片段不足 4 个 token：属尾词碎片，并入下一句而非孤立切出。
                self.veto(updated.pos_frame);
                return None;
            }
            if text_gates(&input.tokens[..idx], &input.tokens[idx].text) {
                return self.cut(updated, input.frame);
            }
            self.veto(updated.pos_frame);
            return None;
        }
        let waited = input.frame.saturating_sub(pending.since_frame);
        let last_token_frame = input
            .stream_origin_frame
            .saturating_add(frame_of(input.tokens[input.tokens.len() - 1].timestamp_s));
        let token_quiet = input.frame.saturating_sub(last_token_frame) >= PROOF_LAG_FRAMES;
        if waited >= CONFIRM_WINDOW_FRAMES && token_quiet {
            if left_gate_tokens(&input.tokens[..pending.tokens]) {
                return self.cut(pending, input.frame);
            }
            self.veto(pending.pos_frame);
            return None;
        }
        self.pending = Some(pending);
        None
    }

    /// 触发：段长、静音门与概率门同时满足后开候选；短段仅在长停顿+高概率+token 静止时开候选。
    fn trigger(
        &mut self,
        input: &StepInput<'_>,
        committed: usize,
        elapsed_frames: u64,
        pos_frame: Option<u64>,
    ) {
        let Some(pos) = pos_frame else {
            return;
        };
        if pos < self.seg_start + CUT_MARGIN_FRAMES {
            return;
        }
        if self.vetoed.contains(&pos) {
            return;
        }
        let left = left_word(input.tokens);
        let (silence_gate, prob_gate) = self.gates(elapsed_frames, &left);
        let Some(last_prob) = self.last_prob else {
            return;
        };
        let uncommitted = input.tokens.len() - committed;
        if elapsed_frames < MIN_SEGMENT_FRAMES || uncommitted < MIN_TOKENS {
            let last_token_frame = input
                .stream_origin_frame
                .saturating_add(frame_of(input.tokens[input.tokens.len() - 1].timestamp_s));
            let token_lag = input.frame.saturating_sub(last_token_frame);
            if uncommitted < 1
                || input.silence_s < silence_gate.max(SHORT_TURN_SILENCE_S)
                || token_lag < SHORT_TURN_TOKEN_LAG_FRAMES
                || last_prob < prob_gate.max(self.th_hi)
            {
                return;
            }
        } else if input.silence_s < silence_gate || last_prob < prob_gate {
            return;
        }
        if !left_gate_tokens(input.tokens) {
            self.veto(pos);
            return;
        }
        self.pending = Some(Pending {
            pos_frame: pos,
            since_frame: input.frame,
            tokens: input.tokens.len(),
            reason: REASON_PAUSE,
        });
    }

    /// 静音门与概率门：都随段长从起始值线性放宽到下限；8–13 s 概率门继续放宽至地板。
    fn gates(&self, elapsed_frames: u64, left: &str) -> (f32, f32) {
        let elapsed_s = elapsed_frames as f32 * FRAME_S;
        let silence = ramp(
            elapsed_s,
            SILENCE_RAMP_FROM_S,
            SILENCE_RAMP_TO_S,
            SILENCE_HOLD_S,
            SILENCE_IDLE_S,
        );
        let prob = if elapsed_s <= PROB_RAMP_TO_S {
            ramp(
                elapsed_s,
                MIN_SEGMENT_FRAMES as f32 * FRAME_S,
                PROB_RAMP_TO_S,
                self.th_hi,
                self.th_lo,
            )
        } else {
            ramp(
                elapsed_s,
                PROB_RAMP_TO_S,
                PROB_LONG_TO_S,
                self.th_lo,
                PROB_FLOOR.min(self.th_lo),
            )
        };
        let lower = left.to_ascii_lowercase();
        if left.ends_with('的') || SOFT_HANG_EN.contains(&lower.as_str()) {
            // `的` 与句末弱悬挂词后常接续接成分：抬高门槛即可，不硬否决。
            return (silence.max(DE_SILENCE_S), prob.max(DE_PROB));
        }
        (silence, prob)
    }

    /// 定案：切点须晚于段起点，否则记为否决边界。
    fn cut(&mut self, pending: Pending, now: u64) -> Option<CutDecision> {
        let end_frame = pending.pos_frame.min(now);
        if end_frame < self.seg_start + CUT_MARGIN_FRAMES {
            self.veto(end_frame);
            return None;
        }
        self.seg_start = end_frame;
        self.pending = None;
        self.vetoed.clear();
        Some(CutDecision::Cut {
            end_frame,
            cut_token_idx: pending.tokens,
            reason: pending.reason,
        })
    }

    /// 记录被否决的切点：同一停顿处不再重复开候选，切句或复位后清空。
    fn veto(&mut self, pos_frame: u64) {
        self.vetoed.insert(pos_frame);
    }
}

/// 线性斜坡：`d <= from` 取 `at_from`，`d >= to` 取 `at_to`，中间线性插值。
fn ramp(d: f32, from: f32, to: f32, at_from: f32, at_to: f32) -> f32 {
    if d <= from {
        return at_from;
    }
    if d >= to {
        return at_to;
    }
    at_from + (at_to - at_from) * (d - from) / (to - from)
}

/// 秒转帧数（四舍五入）。
fn frame_of(seconds: f32) -> u64 {
    (seconds / FRAME_S).round().max(0.0) as u64
}

/// token 是否带句首标记（空格或 `▁`）。
fn has_word_marker(text: &str) -> bool {
    text.starts_with(' ') || text.starts_with('\u{2581}')
}

/// 去掉句首标记，返回词面文本。
fn strip_word_marker(text: &str) -> &str {
    text.trim_start_matches([' ', '\u{2581}'])
}

/// 词中续接：当前 token 无句首标记，前一个 token 含 ASCII 字母，当前 token 含 ASCII
/// 字母或撇号。中文单字不含 ASCII 字母，不会被并入同一个词。
fn is_continuation(prev: &str, current: &str) -> bool {
    !has_word_marker(current)
        && prev.chars().any(|c| c.is_ascii_alphabetic())
        && current
            .chars()
            .any(|c| c.is_ascii_alphabetic() || c == '\'')
}

/// 跳过尾部纯空白 token（仅含句首标记或空文本），避免尾随空格绕过左右文本门。
fn trim_trailing_empty(tokens: &[TokenPiece]) -> &[TokenPiece] {
    let end = tokens
        .iter()
        .rposition(|t| !strip_word_marker(&t.text).is_empty())
        .map_or(0, |i| i + 1);
    &tokens[..end]
}

/// 已吐 token 的末词词面：跳过尾部纯空白 token，词中续接向前合并，中文单字自成词。
fn left_word(tokens: &[TokenPiece]) -> String {
    let tokens = trim_trailing_empty(tokens);
    let Some(mut start) = tokens.len().checked_sub(1) else {
        return String::new();
    };
    while start > 0 && is_continuation(&tokens[start - 1].text, &tokens[start].text) {
        start -= 1;
    }
    tokens[start..]
        .iter()
        .map(|t| strip_word_marker(&t.text))
        .collect()
}

/// 左末文本门：悬挂功能词/虚词会把谓语或宾语留给下一段。
fn left_gate(left: &str) -> bool {
    if let Some(last) = left.chars().last() {
        if HANG_ZH.contains(last) {
            return false;
        }
    }
    !HANG_EN.contains(&left.to_lowercase().as_str())
}

/// 基于 token 序列的左末文本门：若末字落在 `HANG_ZH`，检查尾部连续汉字片段是否属于完整结束语。
fn left_gate_tokens(left_tokens: &[TokenPiece]) -> bool {
    let left_tokens = trim_trailing_empty(left_tokens);
    let left = left_word(left_tokens);
    if left_gate(&left) {
        return true;
    }
    if !left.chars().last().is_some_and(|c| HANG_ZH.contains(c)) {
        return false;
    }
    let mut rev = Vec::new();
    'tokens: for tok in left_tokens.iter().rev() {
        for c in strip_word_marker(&tok.text).chars().rev() {
            if ('\u{3400}'..='\u{9fff}').contains(&c) {
                rev.push(c);
            } else {
                break 'tokens;
            }
        }
    }
    let cjk_tail: String = rev.into_iter().rev().collect();
    COMPLETE_ZH_ENDINGS.iter().any(|end| cjk_tail.ends_with(end))
}

/// 右首文本门：撇号片断、汉语虚词与二字词粘连都会把词切成两段。
fn text_gates(left_tokens: &[TokenPiece], right: &str) -> bool {
    if !left_gate_tokens(left_tokens) {
        return false;
    }
    let left = left_word(left_tokens);
    let right = strip_word_marker(right);
    let lower = right.to_lowercase();
    if lower.starts_with('\'') || CLITIC_EN.contains(&lower.as_str()) {
        return false;
    }
    let (Some(right_head), Some(left_tail)) = (right.chars().next(), left.chars().last()) else {
        return true;
    };
    if DEP_ZH.contains(right_head) {
        return false;
    }
    !two_char_words().contains(&(left_tail, right_head))
}

/// 二字词表：只保留长度为 2 的汉字词，用于「一个词被切成两段」的否决门。
fn two_char_words() -> &'static HashSet<(char, char)> {
    static WORDS: OnceLock<HashSet<(char, char)>> = OnceLock::new();
    WORDS.get_or_init(|| {
        include_str!("../../bridge/data/word_freq.txt")
            .lines()
            .filter_map(|line| {
                let mut chars = line.split(' ').next()?.chars();
                let (first, second) = (chars.next()?, chars.next()?);
                chars.next().is_none().then_some((first, second))
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Range;

    fn tok(text: &str, timestamp_s: f32) -> TokenPiece {
        TokenPiece {
            text: text.to_string(),
            timestamp_s,
        }
    }

    /// 推进一帧。
    fn step_at(
        seg: &mut EarlySegmenter,
        frame: u64,
        tokens: &[TokenPiece],
        committed: usize,
        silence_s: f32,
        prob: f32,
    ) -> Option<CutDecision> {
        seg.step(StepInput {
            frame,
            tokens,
            committed_tokens: committed,
            stream_origin_frame: 0,
            silence_s,
            sava_p: Some(prob),
        })
    }

    /// 逐帧推进 `frames`，返回首个决策与决策帧。
    fn run(
        seg: &mut EarlySegmenter,
        frames: Range<u64>,
        tokens: &[TokenPiece],
        committed: usize,
        silence_s: f32,
        prob: f32,
    ) -> Option<(u64, CutDecision)> {
        frames
            .filter_map(|frame| {
                step_at(seg, frame, tokens, committed, silence_s, prob)
                    .map(|decision| (frame, decision))
            })
            .next()
    }

    fn cut(decided: Option<(u64, CutDecision)>) -> (u64, CutDecision) {
        decided.expect("应有切句决策")
    }

    fn cut_parts(decision: &CutDecision) -> (u64, usize, &'static str) {
        let CutDecision::Cut {
            end_frame,
            cut_token_idx,
            reason,
        } = decision
        else {
            panic!("应有切句决策，实际 {decision:?}");
        };
        (*end_frame, *cut_token_idx, *reason)
    }

    #[test]
    fn fewer_than_four_tokens_are_merged_into_the_next_segment() {
        let mut seg = EarlySegmenter::new(0.85);
        let mut tokens = vec![tok("啊", 0.2), tok("这", 0.4), tok("个", 0.6)];
        assert_eq!(run(&mut seg, 100..300, &tokens, 0, 0.85, 1.0), None);
        tokens.push(tok("吗", 0.8));
        let (frame, decision) = cut(run(&mut seg, 300..400, &tokens, 0, 0.85, 1.0));
        assert_eq!(cut_parts(&decision), (frame_of(0.8) + TOKEN_TAIL_FRAMES, 4, REASON_PAUSE));
        assert!(cut_parts(&decision).0 <= frame, "切点不得落在未来帧");
    }

    #[test]
    fn english_word_fragment_defers_the_cut_to_the_word_end() {
        // 词内片断在静音期间才吐出：候选打开后顺延到整个词结束再切。
        let script = [
            (62_u64, " I", 1.2_f32),
            (72, " PULLED", 1.4),
            (82, " THE", 1.6),
            (105, " MOTHER", 2.0),
            (140, "BOARD", 2.06),
        ];
        let mut seg = EarlySegmenter::new(0.85);
        let mut tokens = Vec::new();
        for frame in 1..200_u64 {
            while tokens.len() < script.len() && script[tokens.len()].0 <= frame {
                tokens.push(tok(script[tokens.len()].1, script[tokens.len()].2));
            }
            let silence_s = (frame as f32 - 105.0).max(0.0) * FRAME_S;
            let Some(decision) = step_at(&mut seg, frame, &tokens, 0, silence_s, 1.0) else {
                continue;
            };
            let (end_frame, cut_token_idx, reason) = cut_parts(&decision);
            assert_eq!(cut_token_idx, 5, "顺延后切点收走整个词");
            assert_eq!(reason, REASON_PAUSE);
            assert_eq!(end_frame, frame_of(2.06) + TOKEN_TAIL_FRAMES);
            assert!(
                end_frame > frame_of(2.0) + TOKEN_TAIL_FRAMES,
                "切点不得停在 MOTHER 之后"
            );
            return;
        }
        panic!("词中续接顺延后应定案");
    }

    #[test]
    fn english_hanging_function_word_vetoes_the_pause() {
        let mut seg = EarlySegmenter::new(0.85);
        let mut tokens = vec![
            tok(" I", 0.2),
            tok(" SAW", 0.6),
            tok(" THE", 1.0),
            tok(" the", 1.4),
        ];
        // 左末是悬挂功能词：整个停顿处不切。
        assert_eq!(run(&mut seg, 90..113, &tokens, 0, 1.0, 1.0), None);
        // 否决只针对这一个边界：下一个词到达后，同一停顿处可以切。
        tokens.push(tok(" DOG", 2.2));
        let (_, decision) = cut(run(&mut seg, 113..200, &tokens, 0, 1.0, 1.0));
        assert_eq!(cut_parts(&decision), (frame_of(2.2) + TOKEN_TAIL_FRAMES, 5, REASON_PAUSE));
    }

    #[test]
    fn chinese_hanging_function_word_vetoes_the_pause() {
        let mut seg = EarlySegmenter::new(0.85);
        let mut tokens = vec![
            tok("我", 0.2),
            tok("们", 0.4),
            tok("就", 0.6),
            tok("在", 0.8),
        ];
        assert_eq!(run(&mut seg, 90..113, &tokens, 0, 0.60, 1.0), None);
        tokens.push(tok("明", 2.2));
        let (_, decision) = cut(run(&mut seg, 113..200, &tokens, 0, 0.60, 1.0));
        assert_eq!(cut_parts(&decision), (frame_of(2.2) + TOKEN_TAIL_FRAMES, 5, REASON_PAUSE));
    }

    #[test]
    fn chinese_word_straddling_the_cut_is_vetoed() {
        let mut seg = EarlySegmenter::new(0.85);
        let mut tokens = vec![
            tok("他", 0.2),
            tok("被", 0.4),
            tok("一", 0.6),
            tok("惊", 0.8),
        ];
        // 右首续接字在前瞻窗口内到达：「惊/醒」粘连，切点否决。
        assert_eq!(run(&mut seg, 90..112, &tokens, 0, 1.0, 1.0), None);
        tokens.push(tok("醒", 2.2));
        let (_, decision) = cut(run(&mut seg, 112..300, &tokens, 0, 1.0, 1.0));
        assert_eq!(cut_parts(&decision), (frame_of(2.2) + TOKEN_TAIL_FRAMES, 5, REASON_PAUSE));
    }

    #[test]
    fn trailing_de_raises_both_gates_without_vetoing() {
        let frame = frame_of(10.0);
        // 长段阈值已放宽：静音 0.25 s、概率 0.80 足够切普通左末字。
        let plain = vec![
            tok("原", 0.2),
            tok("因", 0.4),
            tok("如", 0.6),
            tok("此", 0.8),
        ];
        let mut seg = EarlySegmenter::new(0.85);
        assert_eq!(
            run(&mut seg, frame..frame + 23, &plain, 0, 0.25, 0.80),
            None
        );
        let (_, decision) = cut(run(&mut seg, frame + 23..frame + 30, &plain, 0, 0.25, 0.80));
        assert_eq!(cut_parts(&decision).1, 4);

        // 同一观测在左末字为「的」时被抬高：静音门 0.30 s、概率门 0.85。
        let de = vec![
            tok("这", 0.2),
            tok("是", 0.4),
            tok("天", 0.6),
            tok("的", 0.8),
        ];
        let mut seg = EarlySegmenter::new(0.85);
        assert_eq!(run(&mut seg, frame..frame + 40, &de, 0, 0.25, 0.90), None);
        assert_eq!(
            run(&mut seg, frame + 40..frame + 60, &de, 0, 0.35, 0.80),
            None
        );
        assert_eq!(
            run(&mut seg, frame + 60..frame + 83, &de, 0, 0.35, 0.86),
            None
        );
        let (_, decision) = cut(run(&mut seg, frame + 83..frame + 120, &de, 0, 0.35, 0.86));
        assert_eq!(cut_parts(&decision).1, 4);
    }

    #[test]
    fn silence_without_tokens_advances_instead_of_cutting() {
        let mut seg = EarlySegmenter::new(0.85);
        let decided = cut(run(&mut seg, 0..CAP_FRAMES + 10, &[], 0, 5.0, 0.0));
        assert_eq!(
            decided,
            (
                CAP_FRAMES,
                CutDecision::AdvanceEmpty {
                    end_frame: CAP_FRAMES
                }
            )
        );
        // 前移后段起点重置，不会每帧上报。
        assert_eq!(
            run(&mut seg, CAP_FRAMES + 1..CAP_FRAMES + 5, &[], 0, 5.0, 0.0),
            None
        );
    }

    #[test]
    fn decisions_are_causal_and_strictly_increasing() {
        // (吐出帧, 文本, 时间戳)：两次停顿各产生一次切句。
        let script = [
            (40_u64, " 我", 0.6_f32),
            (60, " 们", 1.0),
            (80, " 说", 1.4),
            (100, " 好", 1.8),
            (200, " 再", 3.4),
            (240, " 见", 3.8),
            (260, " 你", 4.2),
            (280, " 们", 4.6),
            (300, " 吧", 5.4),
        ];
        let mut seg = EarlySegmenter::new(0.85);
        let mut tokens = Vec::new();
        let mut decisions: Vec<(u64, CutDecision)> = Vec::new();
        let mut committed = 0;
        for frame in 1..600_u64 {
            while tokens.len() < script.len() && script[tokens.len()].0 <= frame {
                tokens.push(tok(script[tokens.len()].1, script[tokens.len()].2));
            }
            let silence_s = match frame {
                100..=199 => 1.20,
                200..=299 => 0.80,
                300.. => 0.60,
                _ => 0.30,
            };
            let Some(decision) = step_at(&mut seg, frame, &tokens, committed, silence_s, 1.0)
            else {
                continue;
            };
            let (end_frame, cut_token_idx, _) = cut_parts(&decision);
            assert!(end_frame <= frame, "切点不得落在未来帧");
            assert!(cut_token_idx <= tokens.len(), "切点不得收走未吐出的 token");
            committed = cut_token_idx;
            decisions.push((frame, decision));
        }
        assert!(decisions.len() >= 2, "该序列应产生至少两次切句");
        for pair in decisions.windows(2) {
            let (decided, previous) = &pair[0];
            let (next_decided, next) = &pair[1];
            let (end_frame, cut_token_idx, _) = cut_parts(previous);
            let (next_end, next_idx, _) = cut_parts(next);
            assert!(decided <= next_decided, "决策帧号必须递增");
            assert!(end_frame < next_end, "切点帧号必须严格递增");
            assert!(cut_token_idx < next_idx, "切点 token 游标必须严格递增");
        }
    }

    #[test]
    fn threshold_below_floor_does_not_panic() {
        let tokens = [tok("今", 0.2), tok("天", 0.4), tok("很", 0.6), tok("好", 0.8)];
        for threshold in [0.01_f32, 0.20, 0.49] {
            let mut seg = EarlySegmenter::new(threshold);
            let (_, decision) = cut(run(&mut seg, 90..150, &tokens, 0, 1.0, threshold));
            assert_eq!(cut_parts(&decision).1, 4);
        }
    }

    #[test]
    fn confirm_stops_at_word_end_when_multiple_tokens_arrive_together() {
        let mut seg = EarlySegmenter::new(0.85);
        let initial = [
            tok(" I", 0.2),
            tok(" SAW", 0.4),
            tok(" MOTHER", 0.8),
            tok("B", 1.0),
        ];
        assert_eq!(step_at(&mut seg, 100, &initial, 0, 1.0, 1.0), None);
        // 同一帧连续吐出词内续接 `OARD` 与下一个词 ` IS`、` HUGE`：切点必须停在 `OARD` 末。
        let burst = [
            tok(" I", 0.2),
            tok(" SAW", 0.4),
            tok(" MOTHER", 0.8),
            tok("B", 1.0),
            tok("OARD", 1.2),
            tok(" IS", 1.4),
            tok(" HUGE", 1.6),
        ];
        let decision = step_at(&mut seg, 105, &burst, 0, 1.0, 1.0).expect("词末已完整应立即定案");
        assert_eq!(
            cut_parts(&decision),
            (frame_of(1.2) + TOKEN_TAIL_FRAMES, 5, REASON_PAUSE)
        );
    }

    #[test]
    fn shrinking_token_list_does_not_panic() {
        let mut seg = EarlySegmenter::new(0.85);
        let full = [tok("这", 0.2), tok("是", 0.4), tok("测", 0.6), tok("试", 0.8)];
        assert_eq!(step_at(&mut seg, 100, &full, 0, 1.0, 1.0), None);
        // 候选期间或已提交之后流侧 token 回退：不越界、不下溢，到上限按空段前移。
        let shrunk = [tok("这", 0.2), tok("是", 0.4)];
        assert_eq!(step_at(&mut seg, 101, &shrunk, 4, 1.0, 1.0), None);
        let (_, decision) = cut(run(&mut seg, 102..CAP_FRAMES + 5, &shrunk, 4, 1.0, 1.0));
        assert_eq!(
            decision,
            CutDecision::AdvanceEmpty {
                end_frame: CAP_FRAMES
            }
        );
    }

    #[test]
    fn long_silence_fallback_cuts_short_utterance_after_token_lag() {
        let mut seg = EarlySegmenter::new(0.85);
        let tokens = [tok("好", 0.2), tok("的", 0.4)];
        // 短静音（1.00 s < 1.20 s）与短 token 滞后（< 45 帧，即帧 < 65）均不触发兜底，保持短段合并语义。
        assert_eq!(run(&mut seg, 25..65, &tokens, 0, 1.00, 0.1), None);
        assert_eq!(run(&mut seg, 25..65, &tokens, 0, 1.20, 0.1), None);
        // 持续静音 ≥ 1.20 s 且最后 token（0.4 s = 20 帧）滞后 ≥ 45 帧（帧 65）时兜底收句。
        let (frame, decision) = cut(run(&mut seg, 65..80, &tokens, 0, 1.20, 0.1));
        assert_eq!(frame, 65);
        assert_eq!(cut_parts(&decision), (frame_of(0.4) + TOKEN_TAIL_FRAMES, 2, REASON_SILENCE));
    }

    #[test]
    fn long_silence_fallback_overrides_hanging_word_veto_and_low_sava_prob() {
        let mut seg = EarlySegmenter::new(0.85);
        let tokens = [
            tok("我", 0.2),
            tok("们", 0.4),
            tok("还", 0.6),
            tok("没", 0.8),
        ];
        // 短/中停顿（0.80 s 与 1.15 s < 1.50 s）在悬挂虚词「没」处被否决，且 SAVA 低概率也不触发常规软切。
        assert_eq!(run(&mut seg, 90..115, &tokens, 0, 0.80, 0.95), None);
        assert_eq!(run(&mut seg, 115..125, &tokens, 0, 1.15, 0.15), None);
        // 悬挂词长静音（≥ 1.50 s）叠加 token 静默滞后（≥ 75 帧）越过否决与低概率收句。
        let (frame, decision) = cut(run(&mut seg, 125..140, &tokens, 0, 1.50, 0.15));
        assert_eq!(frame, 125);
        assert_eq!(cut_parts(&decision), (frame_of(0.8) + TOKEN_TAIL_FRAMES, 4, REASON_SILENCE));
    }

    #[test]
    fn long_segment_cuts_on_shorter_silence_fallback_before_cap() {
        let mut seg = EarlySegmenter::new(0.85);
        let tokens = [
            tok("这", 0.2),
            tok("是", 3.5),
            tok("长", 6.0),
            tok("句", 7.2),
            tok("的", 7.4),
        ];
        // 未满 8 s（400 帧）时 0.62 s 静音不触发兜底；低 SAVA 也不触发常规软切。
        assert_eq!(run(&mut seg, 390..400, &tokens, 0, 0.62, 0.20), None);
        // 满 8 s（400 帧）后，最后 token 在 7.4 s（370 帧，滞后 30 ≥ 30 帧），0.62 s 静音即兜底收句。
        let (frame, decision) = cut(run(&mut seg, 400..410, &tokens, 0, 0.62, 0.20));
        assert_eq!(frame, 400);
        assert_eq!(cut_parts(&decision), (frame_of(7.4) + TOKEN_TAIL_FRAMES, 5, REASON_SILENCE));
    }

    #[test]
    fn long_silence_fallback_does_not_false_cut_active_speech_or_empty_tail() {
        let mut seg = EarlySegmenter::new(0.85);
        let tokens = [tok("正", 1.8), tok("在", 2.0)];
        // 即使能量误判长静音（例如前级突发响声抬高参考 RMS），只要 token 仍在推进（滞后 < 45 帧）就不切。
        assert_eq!(run(&mut seg, 105..145, &tokens, 0, 2.0, 0.10), None);
        // 无未提交 token 时长静音绝不切空段。
        assert_eq!(run(&mut seg, 200..260, &tokens, 2, 3.0, 0.10), None);
    }

    #[test]
    fn long_silence_fallback_clamps_early_token_and_defers_to_pending_trigger() {
        // 1) trigger 打开 pending 时优先走常规软切前瞻，不被同帧 silence_fallback 截胡。
        let mut seg = EarlySegmenter::new(0.85);
        let normal = [
            tok("今", 0.2),
            tok("天", 0.4),
            tok("很", 0.6),
            tok("好", 0.8),
        ];
        assert_eq!(step_at(&mut seg, 120, &normal, 0, 1.30, 0.95), None);
        let (frame, decision) = cut(run(&mut seg, 121..160, &normal, 0, 1.30, 0.95));
        assert_eq!(frame, 143);
        assert_eq!(cut_parts(&decision), (frame_of(0.8) + TOKEN_TAIL_FRAMES, 4, REASON_PAUSE));

        // 2) 迟到 token 时间戳早于 seg_start + CUT_MARGIN_FRAMES 时上夹钳，不倒退、不 panic。
        let mut seg = EarlySegmenter::new(0.85);
        seg.reset(100);
        let stale = [tok("好", 0.2)]; // pos_frame = 16 < 103
        let (frame, decision) = cut(run(&mut seg, 103..120, &stale, 0, 1.30, 0.10));
        assert_eq!(frame, 103);
        assert_eq!(cut_parts(&decision), (103, 1, REASON_SILENCE));
    }

    #[test]
    fn chinese_complete_endings_pass_while_conjunctions_veto() {
        let complete_cases = [
            vec![
                tok("这", 0.2),
                tok("个", 0.4),
                tok("方", 0.6),
                tok("案", 0.8),
                tok("可", 1.0),
                tok("以", 1.2),
            ],
            vec![tok("其", 0.2), tok("实", 0.4), tok("没", 0.6), tok("有", 0.8)],
            vec![tok("这", 0.2), tok("靠", 0.4), tok("我", 0.6), tok("们", 0.8)],
            vec![
                tok("用", 0.2),
                tok(" GPU", 0.4),
                tok("可", 0.6),
                tok("以", 0.8),
            ],
        ];
        for tokens in complete_cases {
            let mut seg = EarlySegmenter::new(0.85);
            let (_, decision) = cut(run(&mut seg, 90..130, &tokens, 0, 0.55, 1.0));
            let (_, cut_idx, reason) = cut_parts(&decision);
            assert_eq!(cut_idx, tokens.len());
            assert_eq!(reason, REASON_PAUSE);
        }

        let veto_cases = [
            vec![tok("这", 0.2), tok("是", 0.4), tok("因", 0.6), tok("为", 0.8)],
            vec![tok("这", 0.2), tok("样", 0.4), tok("所", 0.6), tok("以", 0.8)],
            vec![tok("我", 0.2), tok("们", 0.4), tok("就", 0.6), tok("在", 0.8)],
            vec![tok("我", 0.2), tok("很", 0.4), tok("觉", 0.6), tok("得", 0.8)],
            vec![tok("这", 0.2), tok("个", 0.4), tok("就", 0.6), tok("是", 0.8)],
            vec![
                tok("这", 0.2),
                tok("个", 0.4),
                tok(" GPU", 0.6),
                tok("在", 0.8),
            ],
        ];
        for tokens in veto_cases {
            let mut seg = EarlySegmenter::new(0.85);
            assert_eq!(run(&mut seg, 90..120, &tokens, 0, 0.55, 1.0), None);
        }
    }

    #[test]
    fn vetoed_confirm_falls_through_to_silence_fallback() {
        // 1) confirm 的右首文本门（二字词粘连）否决时，同帧立即兜底成句，不拖延到下一帧。
        let mut seg = EarlySegmenter::new(0.85);
        let initial = [
            tok("他", 0.2),
            tok("被", 0.4),
            tok("一", 0.6),
            tok("惊", 0.8),
        ];
        assert_eq!(step_at(&mut seg, 90, &initial, 0, 0.60, 1.0), None);
        let extended = [
            tok("他", 0.2),
            tok("被", 0.4),
            tok("一", 0.6),
            tok("惊", 0.8),
            tok("醒", 0.82),
            tok("在", 0.84),
        ];
        let decision = step_at(&mut seg, 120, &extended, 0, 1.55, 1.0)
            .expect("confirm 否决后应同帧落入 silence_fallback");
        assert_eq!(cut_parts(&decision), (frame_of(0.84) + TOKEN_TAIL_FRAMES, 6, REASON_SILENCE));

        // 2) confirm 的左末文本门（词内续接成悬挂词 THE）否决时，同帧立即落入 silence_fallback。
        let mut seg = EarlySegmenter::new(0.85);
        let prefix = [
            tok(" I", 0.2),
            tok(" SAW", 0.4),
            tok(" A", 0.6),
            tok(" TH", 0.8),
        ];
        assert_eq!(step_at(&mut seg, 90, &prefix, 0, 0.60, 1.0), None);
        let with_e = [
            tok(" I", 0.2),
            tok(" SAW", 0.4),
            tok(" A", 0.6),
            tok(" TH", 0.8),
            tok("E", 0.84),
        ];
        assert_eq!(step_at(&mut seg, 95, &with_e, 0, 0.70, 1.0), None);
        assert_eq!(run(&mut seg, 96..118, &with_e, 0, 1.30, 1.0), None);
        let decision = step_at(&mut seg, 118, &with_e, 0, 1.50, 1.0)
            .expect("confirm 左门否决后应同帧落入 silence_fallback");
        assert_eq!(cut_parts(&decision), (frame_of(0.84) + TOKEN_TAIL_FRAMES, 5, REASON_SILENCE));
    }

    #[test]
    fn short_turn_cuts_with_high_sava_and_silence_only() {
        // 1) 「好的」：低概率或短静音不触发也不否决，满足 0.80 s + 40 帧滞后 + 0.85 概率后以 pause 切出。
        let mut seg = EarlySegmenter::new(0.85);
        let good = [tok("好", 0.2), tok("的", 0.4)];
        assert_eq!(run(&mut seg, 60..80, &good, 0, 0.80, 0.70), None);
        assert_eq!(run(&mut seg, 80..90, &good, 0, 0.70, 0.85), None);
        let (frame, decision) = cut(run(&mut seg, 90..120, &good, 0, 0.80, 0.85));
        assert_eq!(frame, 113);
        assert_eq!(cut_parts(&decision), (frame_of(0.4) + TOKEN_TAIL_FRAMES, 2, REASON_PAUSE));

        // 2) 单 token 短答「Yes」：lag < 40 不开候选，满 40 帧滞后后开候选并在前瞻后切出。
        let mut seg = EarlySegmenter::new(0.85);
        let yes = [tok(" Yes", 0.2)];
        assert_eq!(run(&mut seg, 40..50, &yes, 0, 0.80, 0.85), None);
        let (frame, decision) = cut(run(&mut seg, 50..80, &yes, 0, 0.80, 0.85));
        assert_eq!(frame, 73);
        assert_eq!(cut_parts(&decision), (frame_of(0.2) + TOKEN_TAIL_FRAMES, 1, REASON_PAUSE));

        // 3) 悬挂短片段「啊这个」：高概率长静音仍被左门否决，不切。
        let mut seg = EarlySegmenter::new(0.85);
        let hanging = [tok("啊", 0.2), tok("这", 0.4), tok("个", 0.6)];
        assert_eq!(run(&mut seg, 70..120, &hanging, 0, 0.80, 0.90), None);
    }

    #[test]
    fn english_sentence_final_pronouns_and_adverbs_cut_after_soft_gate() {
        let frame = frame_of(10.0);
        let cases = [
            vec![
                tok(" I", 0.2),
                tok(" LOOK", 0.4),
                tok(" AT", 0.6),
                tok(" THAT", 0.8),
            ],
            vec![
                tok(" PLEASE", 0.2),
                tok(" STOP", 0.4),
                tok(" RIGHT", 0.6),
                tok(" HERE", 0.8),
            ],
        ];
        for tokens in cases {
            let mut seg = EarlySegmenter::new(0.85);
            // 仅提高门槛而不否决：静音 < 0.30 s 或概率 < 0.85 不开候选，达标后正常切出。
            assert_eq!(run(&mut seg, frame..frame + 30, &tokens, 0, 0.25, 0.90), None);
            assert_eq!(
                run(&mut seg, frame + 30..frame + 60, &tokens, 0, 0.32, 0.80),
                None
            );
            let (decided_frame, decision) =
                cut(run(&mut seg, frame + 60..frame + 90, &tokens, 0, 0.32, 0.86));
            assert_eq!(decided_frame, frame + 60 + CONFIRM_WINDOW_FRAMES);
            assert_eq!(cut_parts(&decision), (frame_of(0.8) + TOKEN_TAIL_FRAMES, 4, REASON_PAUSE));
        }
    }

    #[test]
    fn long_segment_ramps_prob_down_to_floor_before_cap() {
        let mut seg = EarlySegmenter::new(0.85);
        let tokens = [tok("今", 0.2), tok("天", 0.4), tok("很", 0.6), tok("好", 0.8)];
        // 8 s 时概率门仍为 th_lo (0.72)，0.58 不触发。
        assert_eq!(run(&mut seg, 400..430, &tokens, 0, 0.25, 0.58), None);
        // 11.5 s（575 帧）时概率门已斜坡降到 ~0.566，0.58 触发软切而非等 20 s 硬切。
        let (frame, decision) = cut(run(&mut seg, 575..610, &tokens, 0, 0.25, 0.58));
        assert_eq!(frame, 575 + CONFIRM_WINDOW_FRAMES);
        assert_eq!(cut_parts(&decision), (frame_of(0.8) + TOKEN_TAIL_FRAMES, 4, REASON_PAUSE));
    }

    #[test]
    fn trailing_whitespace_token_does_not_bypass_text_gates() {
        for space in [" ", "\u{2581}"] {
            let mut seg = EarlySegmenter::new(0.85);
            let veto_zh = [
                tok("今天", 0.4),
                tok("因", 0.6),
                tok("为", 0.8),
                tok(space, 1.0),
            ];
            assert_eq!(run(&mut seg, 90..120, &veto_zh, 0, 0.55, 1.0), None);

            let mut seg = EarlySegmenter::new(0.85);
            let veto_en = [
                tok(" I", 0.2),
                tok(" SAW", 0.6),
                tok(" THE", 1.0),
                tok(space, 1.4),
            ];
            assert_eq!(run(&mut seg, 90..120, &veto_en, 0, 0.55, 1.0), None);

            let mut seg = EarlySegmenter::new(0.85);
            let pass_zh = [
                tok("这", 0.2),
                tok("个", 0.4),
                tok("可", 0.6),
                tok("以", 0.8),
                tok(space, 1.0),
            ];
            let (_, decision) = cut(run(&mut seg, 90..130, &pass_zh, 0, 0.55, 1.0));
            assert_eq!(cut_parts(&decision), (frame_of(1.0) + TOKEN_TAIL_FRAMES, 5, REASON_PAUSE));

            let straddle_left = [
                tok("他", 0.2),
                tok("被", 0.4),
                tok("一", 0.6),
                tok("惊", 0.8),
                tok(space, 1.0),
            ];
            assert!(!text_gates(&straddle_left, "醒"));
        }
    }

    #[test]
    fn english_subordinating_conjunction_because_vetoes_midpause() {
        let mut seg = EarlySegmenter::new(0.85);
        let mut tokens = vec![
            tok(" I", 0.2),
            tok(" THINK", 0.6),
            tok(" WE", 1.0),
            tok(" HELD", 1.4),
            tok(" BECAUSE", 1.8),
        ];
        // 0.85–1.15 s 停顿不得越过 HANG_EN ("because") 强切。
        assert_eq!(run(&mut seg, 130..160, &tokens, 0, 0.90, 0.95), None);
        assert_eq!(run(&mut seg, 160..190, &tokens, 0, 1.15, 0.95), None);
        // 续接词到达后再于句末停顿处切出整句。
        tokens.extend([
            tok(" THE", 2.6),
            tok(" SPEAKER", 3.0),
            tok(" PAUSED", 3.4),
        ]);
        let (_, decision) = cut(run(&mut seg, 220..260, &tokens, 0, 0.60, 0.95));
        assert_eq!(
            cut_parts(&decision),
            (frame_of(3.4) + TOKEN_TAIL_FRAMES, 8, REASON_PAUSE)
        );
    }

    #[test]
    fn short_turn_with_1400ms_gap_splits_despite_zipformer_emit_lag() {
        let mut seg = EarlySegmenter::new(0.85);
        // "GOT IT" 实际声学结束在 1.00 s，但 Zipformer 滞后到 1.40 s（第 70 帧）标时间戳；
        // 1.40 s 轮间停顿在下一句 2.40 s（第 120 帧）开口前到达 1.25 s 静音与 48 帧滞后，应干净切开。
        let tokens = [tok(" GOT", 1.2), tok(" IT", 1.4)];
        assert_eq!(run(&mut seg, 70..115, &tokens, 0, 1.15, 0.15), None);
        let (frame, decision) = cut(run(&mut seg, 115..125, &tokens, 0, 1.30, 0.15));
        assert_eq!(frame, 115);
        assert_eq!(
            cut_parts(&decision),
            (frame_of(1.4) + TOKEN_TAIL_FRAMES, 2, REASON_SILENCE)
        );
    }

    #[test]
    fn confirm_vetoes_orphan_token_when_next_sentence_starts_while_standalone_cuts() {
        // 1) 单 token 尾词碎片在确认窗内遇到新句首词时被否决，不切 1-token 孤立句。
        let mut seg = EarlySegmenter::new(0.85);
        let orphan = [tok(" YET", 0.2)];
        assert_eq!(step_at(&mut seg, 55, &orphan, 0, 0.85, 0.95), None);
        let next_started = [tok(" YET", 0.2), tok(" WE", 1.2)];
        assert_eq!(step_at(&mut seg, 60, &next_started, 0, 0.10, 0.20), None);
        assert_eq!(run(&mut seg, 61..85, &next_started, 0, 0.10, 0.20), None);

        // 2) 独立短答结尾无新词到达，走 token_quiet 超时路径正常切出。
        let mut seg = EarlySegmenter::new(0.85);
        assert_eq!(step_at(&mut seg, 55, &orphan, 0, 0.85, 0.95), None);
        let (frame, decision) = cut(run(&mut seg, 56..90, &orphan, 0, 0.85, 0.95));
        assert_eq!(frame, 55 + CONFIRM_WINDOW_FRAMES);
        assert_eq!(
            cut_parts(&decision),
            (frame_of(0.2) + TOKEN_TAIL_FRAMES, 1, REASON_PAUSE)
        );
    }
}
