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
/// token 吐出即代表该帧解码到它的末尾，切点取最后 token 时间戳加两帧（0.04 s）。
const TOKEN_TAIL_FRAMES: u64 = 2;
/// 静音门：短段要求深停顿，长段放宽到浅停顿。
const SILENCE_HOLD_S: f32 = 0.52;
const SILENCE_IDLE_S: f32 = 0.16;
/// 静音门的放宽区间（3 s → 8 s）。
const SILENCE_RAMP_FROM_S: f32 = 3.0;
const SILENCE_RAMP_TO_S: f32 = 8.0;
/// 概率门的放宽区间：起点即最短段长，终点 8 s。
const PROB_RAMP_TO_S: f32 = 8.0;
/// 概率门下限相对起始阈值的落差，以及下限地板。
const PROB_DROP: f32 = 0.13;
const PROB_FLOOR: f32 = 0.50;
/// 中文左末字为 `的` 时的软抬门槛（不否决）。
const DE_SILENCE_S: f32 = 0.30;
const DE_PROB: f32 = 0.85;
/// 最小有效 token 数：更短的段落是 `啊` 一类的碎段，并入下一段。
const MIN_TOKENS: usize = 4;
/// 因果前瞻窗口：450 ms 向上取整到帧，候选满 23 帧才定案。
const CONFIRM_WINDOW_FRAMES: u64 = 23;
/// token 静默证明：候选期间最后 token 至少落后 22 帧（0.44 s），才说明没有续接片断。
const PROOF_LAG_FRAMES: u64 = 22;

/// 切分归因（写入 `MOZART_ASR_TURN_TRACE`）。
pub const REASON_PAUSE: &str = "sava_pause";
pub const REASON_CAP: &str = "sava_cap";
pub const REASON_ADVANCE: &str = "sava_advance";

/// 挂在停顿处会把论元切走的英文功能词（小写）。
const HANG_EN: &[&str] = &[
    "a", "an", "the", "of", "to", "in", "on", "for", "with", "and", "or", "but", "that", "which",
    "is", "are", "was", "were", "be", "been", "being", "am", "do", "does", "did", "have", "has",
    "had", "will", "would", "can", "could", "should", "may", "might", "must", "my", "your", "his",
    "her", "its", "our", "their", "this", "these", "those", "there", "here", "what", "who", "whom",
    "whose", "when", "where", "why", "how", "as", "at", "by", "from", "into", "about", "over",
    "under", "than", "then", "so", "if", "not", "no", "nor", "both", "each", "every", "some",
    "any", "all", "more", "most", "very", "much", "many", "such", "own", "same", "other",
    "another", "also", "just", "only", "even", "still", "yet",
];
/// 英文右首缩写与撇号片断（小写）：切点落在它们之前等于切断了上一个词。
const CLITIC_EN: &[&str] = &["n't", "s", "t", "d", "ll", "re", "ve", "m"];
/// 悬在段尾就缺谓语的汉语虚词与助词（不含 `的`/`吧`/`吗`/`嘛`/`啊`/`呢`）。
const HANG_ZH: &str = "在把被和与或及而但因就都也还又才很太更最不没未别让给对从向于为以所之其这那个些种位件次点是有会能要该可应必须并且地得着过们";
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
            return self.confirm(&input, pending);
        }
        self.trigger(&input, committed, elapsed_frames, pos_frame)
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
            if text_gates(&input.tokens[..idx], &input.tokens[idx].text) {
                return self.cut(updated, input.frame);
            }
            self.veto(updated.pos_frame);
            return None;
        }
        let waited = input.frame.saturating_sub(pending.since_frame);
        let last_token_frame =
            input.stream_origin_frame + frame_of(input.tokens[input.tokens.len() - 1].timestamp_s);
        let token_quiet = input.frame.saturating_sub(last_token_frame) >= PROOF_LAG_FRAMES;
        if waited >= CONFIRM_WINDOW_FRAMES && token_quiet {
            if left_gate(&left_word(&input.tokens[..pending.tokens])) {
                return self.cut(pending, input.frame);
            }
            self.veto(pending.pos_frame);
            return None;
        }
        self.pending = Some(pending);
        None
    }

    /// 触发：段长、静音门与概率门同时满足后开候选。
    fn trigger(
        &mut self,
        input: &StepInput<'_>,
        committed: usize,
        elapsed_frames: u64,
        pos_frame: Option<u64>,
    ) -> Option<CutDecision> {
        let pos = pos_frame?;
        if elapsed_frames < MIN_SEGMENT_FRAMES || pos < self.seg_start + CUT_MARGIN_FRAMES {
            return None;
        }
        if input.tokens.len() - committed < MIN_TOKENS {
            return None;
        }
        if self.vetoed.contains(&pos) {
            return None;
        }
        let left = left_word(input.tokens);
        let (silence_gate, prob_gate) = self.gates(elapsed_frames, &left);
        if input.silence_s < silence_gate || self.last_prob? < prob_gate {
            return None;
        }
        if !left_gate(&left) {
            self.veto(pos);
            return None;
        }
        self.pending = Some(Pending {
            pos_frame: pos,
            since_frame: input.frame,
            tokens: input.tokens.len(),
            reason: REASON_PAUSE,
        });
        None
    }

    /// 静音门与概率门：都随段长从起始值线性放宽到下限。
    fn gates(&self, elapsed_frames: u64, left: &str) -> (f32, f32) {
        let elapsed_s = elapsed_frames as f32 * FRAME_S;
        let silence = ramp(
            elapsed_s,
            SILENCE_RAMP_FROM_S,
            SILENCE_RAMP_TO_S,
            SILENCE_HOLD_S,
            SILENCE_IDLE_S,
        );
        let prob = ramp(
            elapsed_s,
            MIN_SEGMENT_FRAMES as f32 * FRAME_S,
            PROB_RAMP_TO_S,
            self.th_hi,
            self.th_lo,
        );
        if left.ends_with('的') {
            // `的` 后面常接名词：抬高门槛即可，不硬否决。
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

/// 已吐 token 的末词词面：词中续接向前合并，中文单字自成词；调用方保证切片非空。
fn left_word(tokens: &[TokenPiece]) -> String {
    let mut start = tokens.len() - 1;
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

/// 右首文本门：撇号片断、汉语虚词与二字词粘连都会把词切成两段。
fn text_gates(left_tokens: &[TokenPiece], right: &str) -> bool {
    let left = left_word(left_tokens);
    if !left_gate(&left) {
        return false;
    }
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
        assert_eq!(run(&mut seg, 100..300, &tokens, 0, 1.0, 1.0), None);
        tokens.push(tok("吗", 0.8));
        let (frame, decision) = cut(run(&mut seg, 300..400, &tokens, 0, 1.0, 1.0));
        assert_eq!(cut_parts(&decision), (frame_of(0.84), 4, REASON_PAUSE));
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
        assert_eq!(cut_parts(&decision), (frame_of(2.24), 5, REASON_PAUSE));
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
        assert_eq!(run(&mut seg, 90..113, &tokens, 0, 1.0, 1.0), None);
        tokens.push(tok("明", 2.2));
        let (_, decision) = cut(run(&mut seg, 113..200, &tokens, 0, 1.0, 1.0));
        assert_eq!(cut_parts(&decision), (frame_of(2.24), 5, REASON_PAUSE));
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
        assert_eq!(cut_parts(&decision), (frame_of(2.24), 5, REASON_PAUSE));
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
}
