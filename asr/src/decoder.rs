//! 解码线程（SPEC-05）：从环取帧喂流式识别器，发 partial/final 事件，
//! endpoint 切句并把整句音频所有权移交复核队列。句音频缓冲 1500 帧（30 s）上限，
//! 触发即返回致命错误、进程退出由 daemon 重启。SIGTERM 喂 0.3 s 静音切出最后 final。
//! 解码与复核线程只交付事件，不碰事件 socket（输出线程独占）。
//!
//! `MOZART_ASR_TURN_MODEL=sava` 时改用连续流软切：解码流不按句复位，按 token 时间戳
//! 与段选择器（`segmenter`）切出整句音频；仅当无未提交 token 且段已满 20 s 或静音足够
//! 长时才复位流，因此缓冲不会触及 30 s 上限。

use crate::event::{deliver, Event, REVIEW_SKIPPED};
use crate::ffi::{self, Recognizer, Stream, TokenPiece};
use crate::receiver::Inbox;
use crate::review::ReviewJob;
use crate::sava::{self, Sava, TurnModel};
use crate::segmenter::{self, CutDecision, EarlySegmenter, StepInput, FRAME_S};
use crate::state::Shared;
use mozart_core::config::AsrConfig;
use mozart_core::ring::Ring;
use mozart_core::{InputFrame, INPUT_SAMPLES};
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 句音频缓冲上限（帧）：1500 帧 = 30 s，超过即进程退出（SPEC-05 兜底）。
pub const MAX_UTTERANCE_FRAMES: usize = 1500;
/// 软切起始帧（22 s）：超过后进入低谷 seek，等能量低谷切出（SPEC-05 步骤 4 软切）。
const SOFT_CUT_START_FRAMES: usize = 1100;
/// 低谷阈值系数：帧 RMS 低于「语音参考 RMS」的该比例视为换气/停顿低谷。
const VALLEY_RATIO: f32 = 0.25;
/// 提前软切起始帧（8 s）：离线判定 46/46 个 10 s 硬切段在 8–10 s 内存在严格换气谷
/// （见 reports/language-si-probe-20261129）。仅在 `ValleyTuning.early` 打开时生效。
const VALLEY_EARLY_START_FRAMES: usize = 400;
/// 谷必须连续保持的帧数（15 帧 = 0.3 s）。中文句末停顿一般在 0.3 s 以上，
/// 句内换气更短；板端用云端 ASR 逐切点复核：保持 4 帧时切点仅 3/10 落在句子
/// 边界，保持 15 帧时升到 8/10。
const VALLEY_EARLY_HOLD_FRAMES: usize = 15;
/// 谷后回升的观察窗口（8 帧 = 160 ms）。
const VALLEY_EARLY_REBOUND_FRAMES: usize = 8;
/// 局部凹陷参考窗口（50 帧 = 1 s）。
const VALLEY_EARLY_REF_FRAMES: usize = 50;
/// 确认回升的倍数：谷后帧 RMS 超过谷值该倍数才算换了气。
const VALLEY_EARLY_REBOUND_RATIO: f32 = 1.5;
/// 凹陷比较阈值：谷值还需低于「前 1 s 帧 RMS 的 75 分位」的该比例。
/// 与绝对阈值分离——离线实测（900 s 中文访谈）中 60/60 个硬切段都卡在
/// 「低于前 1 s 中位数」这一条，改用 p75 参考并把比值放宽后谷切占比 31%→72%。
const VALLEY_EARLY_DIP_RATIO: f32 = 0.2;
/// 语音参考 RMS 的衰减系数（帧级慢速跟踪，避免底噪漂移误判）。
const SPEECH_RMS_DECAY: f32 = 0.999;
/// 双阈值触发（SPEC-05 步骤 4 重设计）：
/// - p ≥ HIGH 立即切（语义强完结，无需等停）；
/// - MID ≤ p < HIGH 需连续静音达到阈值或文本以句末标点收尾确认；
/// - p < MID 继续累积（除非到最大句长）。
const SMART_TURN_P_HIGH: f32 = 0.8;
const SMART_TURN_P_MID: f32 = 0.5;
/// 投递间隔：每 10 帧（200 ms）尝试提交一次评估。
const SMART_TURN_EVAL_INTERVAL: usize = 10;
/// 句尾连续静音帧数（MID 区间的确认条件）。
const SMART_TURN_SILENCE_FRAMES: usize = 15;
/// 最小句长（帧）：短于此不判定。
const SMART_TURN_MIN_FRAMES: usize = 100;
/// 最大句长（帧）：10 s 硬上限，超限无论概率都切。zipformer 在超长 utterance
/// 上解码退化（实测 118 s 段输出乱码），故上限须短于退化拐点。
const SMART_TURN_FORCE_FRAMES: usize = 500;
/// Smart Turn 输入窗（尾部 8 s）样本数。
const SMART_TURN_WINDOW_SAMPLES: usize = 128_000;
/// SAVA 停顿门系数：帧 RMS 低于语音参考的 30% 视为停顿（降低稳态噪声下句中误切）。
const SAVA_VALLEY_RATIO: f32 = 0.30;
/// SAVA 纯静音尾音过滤门限：活跃帧不足 3 帧（60 ms）且帧峰值 RMS 低于此值时丢弃尾词幻觉。
const SAVA_SILENT_TAIL_MIN_ACTIVE_FRAMES: usize = 3;
const SAVA_SILENT_TAIL_MAX_PEAK_RMS: f32 = 0.015;
/// SAVA 语音参考活跃帧衰减（半衰期约 3.5 s）。
const SAVA_SPEECH_DECAY_ACTIVE: f32 = 0.996;
/// SAVA 语音参考非活跃帧衰减（加快回落，避免长时间静音维持过高中值）。
const SAVA_SPEECH_DECAY_IDLE: f32 = 0.990;
/// SAVA 语音参考上行平滑系数（120 ms 级攻击时间）。
const SAVA_SPEECH_ATTACK_ALPHA: f32 = 0.20;
/// SAVA 单帧最大跃变倍率（防止单帧瞬态脉冲拉飞 speech_rms）。
const SAVA_SPEECH_MAX_JUMP: f32 = 1.5;
/// SAVA 起步上行种子下限：避免首帧瞬态脉冲从 0 直接跳到满幅，同时让 0.25 正常语音快速收敛。
const SAVA_SPEECH_MIN_SEED: f32 = 0.15;
/// SAVA 底噪余量系数：噪声底 × 1.35 作为静音门下限。
const SAVA_NOISE_MARGIN: f32 = 1.35;
/// SAVA 底噪初始与漂移上限。
const SAVA_NOISE_INIT_CAP: f32 = 0.05;
/// SAVA 底噪下行收敛步长（当前帧低于底噪时平滑跟降）。
const SAVA_NOISE_ALPHA_DOWN: f32 = 0.15;
/// SAVA 底噪上行跟踪步长（非活跃帧噪声略升时缓步跟踪）。
const SAVA_NOISE_ALPHA_UP: f32 = 0.02;
/// SAVA 底噪单步上浮倍率上限。
const SAVA_NOISE_STEP_RATIO: f32 = 1.5;
/// SAVA 底噪最小上浮步基。
const SAVA_NOISE_MIN_STEP: f32 = 1e-3;
/// SAVA 底噪占语音参考 RMS 的封顶比例（防止噪底压过轻声语音）。
const SAVA_NOISE_SPEECH_CAP: f32 = 0.65;
/// SAVA 静音门限绝对下限。
const SAVA_THRESHOLD_MIN: f32 = 1e-4;
/// SAVA 连续流：连续静音达到 100 帧（2.0 s）且无未提交 token 时复位。
const SAVA_RESET_SILENCE_FRAMES: usize = 100;
/// SAVA 连续流空闲静音复位门限（150 帧 = 3.0 s）：无未提交 token 且连续静音达此值时
/// 主动复位流并清空前导静音缓冲，避免十几秒空白混进下一句送复核或提前拉满段长斜坡。
const SAVA_IDLE_RESET_SILENCE_FRAMES: usize = 150;
/// SAVA 连续流最短存活帧数（50 帧 = 1 s），避免切句后在静音期每帧复位。
const SAVA_RESET_MIN_FRAMES: u64 = 50;
/// SAVA 空闲静音期主动复位的最小流存活帧数（150 帧 = 3.0 s），每 3 s 清一次前导静音。
const SAVA_IDLE_RESET_MIN_FRAMES: u64 = 150;
/// SAVA 空闲静音复位时保留的预卷帧数（20 帧 = 0.40 s），避免边界处的轻声/清辅音起音被截断。
const SAVA_IDLE_PREROLL_FRAMES: usize = 20;
/// 句末标点（中文句号/问号/叹号/分号与英文对应）。
const SENTENCE_END_PUNCT: &[char] = &['。', '？', '！', '；', '?', '!', ';', '.'];

#[derive(Debug)]
pub(crate) enum TurnBackend {
    SmartTurn(TurnTuning),
    Sava { threshold: f32, explicit: bool },
}

/// 启动时确定的 Smart Turn 切分阈值。
#[derive(Debug)]
pub(crate) struct TurnTuning {
    pub p_high: f32,
    pub p_mid: f32,
    pub mid_silence_frames: usize,
}

/// 换气谷软切参数。默认关闭，行为与旧实现一致（22 s 起、单帧低谷即切）。
#[derive(Clone, Copy)]
pub struct ValleyTuning {
    pub early: bool,
    pub start_frames: usize,
    pub ratio: f32,
    pub hold_frames: usize,
    pub rebound_frames: usize,
    pub ref_frames: usize,
    pub dip_ratio: f32,
}

impl Default for ValleyTuning {
    fn default() -> Self {
        Self {
            early: false,
            start_frames: SOFT_CUT_START_FRAMES,
            ratio: VALLEY_RATIO,
            hold_frames: 1,
            rebound_frames: 0,
            ref_frames: 0,
            dip_ratio: VALLEY_EARLY_DIP_RATIO,
        }
    }
}

impl ValleyTuning {
    /// 开关打开时用离线判定得到的严格判据参数。
    pub fn early() -> Self {
        Self {
            early: true,
            start_frames: VALLEY_EARLY_START_FRAMES,
            ratio: VALLEY_RATIO,
            hold_frames: VALLEY_EARLY_HOLD_FRAMES,
            rebound_frames: VALLEY_EARLY_REBOUND_FRAMES,
            ref_frames: VALLEY_EARLY_REF_FRAMES,
            dip_ratio: VALLEY_EARLY_DIP_RATIO,
        }
    }
}

impl Default for TurnTuning {
    fn default() -> Self {
        Self {
            p_high: SMART_TURN_P_HIGH,
            p_mid: SMART_TURN_P_MID,
            mid_silence_frames: SMART_TURN_SILENCE_FRAMES,
        }
    }
}

/// Smart Turn 请求信箱：latest-value 语义。解码侧每 200 ms 覆盖写入最新尾部，
/// 评估线程永远计算信箱中最新的一份，不再排队积压旧请求（实测判定滞后根因）。
/// 配套 stop 位：解码侧放弃 Smart Turn 后置位，评估线程退出。
pub(crate) type TurnMailbox = Arc<(Mutex<Option<(u64, Vec<f32>)>>, AtomicBool)>;

/// 评估线程主体：独占推理器，循环取信箱最新尾部计算完结概率。
/// 信箱空且未停则小睡轮询；结果通道断开（解码线程退出）即结束。
pub fn spawn_turn_eval(
    mut turn: crate::smart_turn::SmartTurn,
    mailbox: TurnMailbox,
    results: Sender<(u64, f32)>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || loop {
        if mailbox.1.load(Relaxed) {
            break;
        }
        let job = mailbox.0.lock().expect("Smart Turn 信箱锁").take();
        let Some((gen, tail)) = job else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        if let Ok(p) = turn.complete_probability(&tail) {
            if results.send((gen, p)).is_err() {
                break;
            }
        }
    })
}

/// 建信箱 + 结果通道，供 run() 装配评估线程。
pub fn turn_channels() -> (TurnMailbox, (Sender<(u64, f32)>, Receiver<(u64, f32)>)) {
    let mailbox: TurnMailbox = Arc::new((Mutex::new(None), AtomicBool::new(false)));
    // 无界结果通道：解码侧逐帧排空且只留最新，最多积压 1–2 份。
    let (results, rx) = mpsc::channel();
    (mailbox, (results, rx))
}
/// SIGTERM/空闲收尾喂入的静音样本数：0.3 s × 16 kHz。
const TAIL_SILENCE_SAMPLES: usize = mozart_core::INPUT_SAMPLE_RATE as usize * 3 / 10;
/// partial 最小发送间隔（沿用旧 0.1 s 节流）。
const PARTIAL_MIN_INTERVAL: Duration = Duration::from_millis(100);
/// 出队轮询步长：超时后检查停止标志。
const POP_POLL: Duration = Duration::from_millis(100);
/// 一帧时长（ns），用于句尾 pts。
pub(crate) const FRAME_NS: u64 = mozart_core::FRAME_MS as u64 * 1_000_000;

/// 装配解码器并加载在线模型/SAVA（绑定输入 socket 前调用，避免加载期间输入环溢出丢包）。
pub(crate) fn prepare(
    config: &AsrConfig,
    turn: TurnBackend,
    valley: ValleyTuning,
    review: Option<SyncSender<ReviewJob>>,
    events: SyncSender<Event>,
    shared: Arc<Shared>,
) -> Result<Decoder, String> {
    let recognizer = ffi::load_online(&config.model_dir, config.threads)?;
    match turn {
        TurnBackend::SmartTurn(tuning) => {
            let mut decoder = Decoder::with_valley(recognizer, review, events, shared, tuning, valley);
            enable_smart_turn(&mut decoder, &config.model_dir);
            Ok(decoder)
        }
        TurnBackend::Sava {
            threshold,
            explicit,
        } => {
            let mut decoder =
                Decoder::new(recognizer, review, events, shared, TurnTuning::default());
            enable_sava_backend(&mut decoder, &config.model_dir, threshold, explicit)?;
            Ok(decoder)
        }
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

fn enable_sava_backend(
    decoder: &mut Decoder,
    model_dir: &Path,
    threshold: f32,
    explicit: bool,
) -> Result<(), String> {
    let ort_env = crate::smart_turn::ORT_DYLIB_ENV;
    let reason = match crate::smart_turn::default_dylib() {
        None => format!("SAVA 需要设置 {ort_env}"),
        Some(dylib) => {
            let path = sava::model_path(model_dir);
            // 解码线程与默认路径需兜住 ORT 初始化 panic，避免缺少或版本不符时打死进程。
            let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Sava::load(&path, &dylib)
            }));
            match loaded {
                Ok(Ok(model)) => {
                    eprintln!(
                        "mozart-asr: SAVA 已启用 threshold={threshold} model={}",
                        path.display()
                    );
                    decoder.enable_sava(Box::new(model), threshold);
                    return Ok(());
                }
                Ok(Err(err)) => err,
                Err(payload) => format!(
                    "SAVA 初始化 panic（ORT 版本不匹配？）：{}",
                    panic_text(&payload)
                ),
            }
        }
    };
    if explicit {
        return Err(reason);
    }
    let fallback = format!("SAVA 未启用（{reason}），回退 sherpa endpoint");
    decoder.shared.set_last_error(&fallback);
    eprintln!("mozart-asr: {fallback}");
    Ok(())
}

fn enable_smart_turn(decoder: &mut Decoder, model_dir: &Path) {
    // Smart Turn 为可选增强：资产或 ORT 缺失时降级为 sherpa endpoint。
    // ort 在动态库版本不匹配时是 panic（非 Err），必须 catch_unwind 兜住，
    // 否则会打死整个 asr 进程（曾在版端实测到：误绑 sherpa 自带 ORT 1.19.2）。
    let turn_dir = crate::smart_turn::default_model_dir(model_dir);
    match crate::smart_turn::default_dylib() {
        Some(dylib) => {
            let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::smart_turn::SmartTurn::load(&turn_dir, Some(&dylib))
            }));
            match loaded {
                Ok(Ok(turn)) => {
                    let (mailbox, (results, turn_rx)) = turn_channels();
                    spawn_turn_eval(turn, mailbox.clone(), results);
                    decoder.enable_turn(mailbox, turn_rx);
                }
                Ok(Err(err)) => {
                    eprintln!("mozart-asr: Smart Turn 未启用（{err}），回退 sherpa endpoint")
                }
                Err(_) => eprintln!(
                    "mozart-asr: Smart Turn 初始化 panic（ORT 版本不匹配？），回退 sherpa endpoint"
                ),
            }
        }
        None => {
            eprintln!("mozart-asr: 未设置 ORT_DYLIB_PATH，Smart Turn 关闭（回退 sherpa endpoint）")
        }
    }
}

/// 运行已装配的解码器（测试注入假识别器）。
pub fn run_with(
    mut decoder: Decoder,
    ring: Arc<Ring<Inbox>>,
    stop: &'static AtomicBool,
) -> Result<(), String> {
    while !stop.load(Relaxed) {
        match ring.pop(Some(POP_POLL)) {
            Some(Inbox::Frame(frame)) => decoder.feed(frame)?,
            Some(Inbox::EndOfInput) => decoder.finish_utterance(),
            None => {}
        }
    }
    // SIGTERM 收尾：喂静音切出最后 final。
    decoder.finish_utterance();
    Ok(())
}

/// 仅在启用取证时累计；不参与切句决策。
#[derive(Default)]
struct TurnTraceStats {
    turn_p_last: Option<f32>,
    turn_p_min: Option<f32>,
    turn_p_max: Option<f32>,
    last_frame_rms: Option<f32>,
    trailing_silence: usize,
}

impl TurnTraceStats {
    fn observe_probability(&mut self, p: f32) {
        self.turn_p_last = Some(p);
        self.turn_p_min = Some(self.turn_p_min.map_or(p, |min| min.min(p)));
        self.turn_p_max = Some(self.turn_p_max.map_or(p, |max| max.max(p)));
    }
}

/// 帧 RMS（用于停顿/低谷判定）。
fn frame_rms(pcm: &[f32]) -> f32 {
    let sum = pcm.iter().map(|x| x * x).sum::<f32>();
    (sum / pcm.len().max(1) as f32).sqrt()
}

/// 切出的一段音频与它的时间戳。
struct Segment {
    pcm: Vec<f32>,
    start_pts: Option<u64>,
    end_pts: u64,
}

/// SAVA 连续流状态（仅 `MOZART_ASR_TURN_MODEL=sava` 使用）。
struct SavaTurn {
    model: Box<dyn TurnModel>,
    segmenter: EarlySegmenter,
    /// 语音参考 RMS（仅 SAVA 停顿门使用，与换气谷路径互不干扰）。
    speech_rms: f32,
    /// 自适应环境底噪 RMS（仅在非语音活跃期学习）。
    noise_rms: f32,
    /// 连续静音帧数（跨切句累计，切句不复位）。
    trailing_silence: usize,
}

struct TurnTrace {
    file: File,
    stats: TurnTraceStats,
}

impl TurnTrace {
    fn from_env() -> Option<Self> {
        let path = std::env::var_os("MOZART_ASR_TURN_TRACE")?;
        match File::options().create(true).append(true).open(&path) {
            Ok(file) => Some(Self {
                file,
                stats: TurnTraceStats::default(),
            }),
            Err(err) => {
                eprintln!("mozart-asr: 无法打开切句取证文件 {path:?}：{err}");
                None
            }
        }
    }

    fn record(
        &mut self,
        reason: &str,
        frames: usize,
        speech_rms: f32,
        delta: &str,
    ) -> std::io::Result<()> {
        let stats = &self.stats;
        let frame_s = f64::from(mozart_core::FRAME_MS) / 1000.0;
        let row = serde_json::json!({
            "reason": reason,
            "frames": frames,
            "dur_s": frames as f64 * frame_s,
            "trailing_silence": stats.trailing_silence,
            "p_last": stats.turn_p_last,
            "p_min": stats.turn_p_min,
            "p_max": stats.turn_p_max,
            "silence_s": stats.trailing_silence as f64 * frame_s,
            "cut_rms": stats.last_frame_rms,
            "speech_rms": speech_rms,
            "rms_ratio": stats.last_frame_rms.and_then(|rms| (speech_rms != 0.0).then(|| rms / speech_rms)),
            "text_chars": delta.chars().count(),
            // 取证需要原文：只在 MOZART_ASR_TURN_TRACE 指向文件时写出。
            "text": delta,
        });
        let mut line = row.to_string();
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.stats = TurnTraceStats::default();
        Ok(())
    }
}

/// 切句前的尾词冲刷静音长度（样本数）。入口在 `main.rs` 校验后写入；
/// 默认 0，保持原有切句行为。
static TAIL_FLUSH_SAMPLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 设置切句前的尾词冲刷长度（样本数，16 kHz）。0 关闭。
pub fn set_tail_flush(samples: usize) {
    TAIL_FLUSH_SAMPLES.store(samples, std::sync::atomic::Ordering::Relaxed);
}

/// 解码状态机。feed/finish_utterance 公开供单元测试直接驱动。
pub struct Decoder {
    recognizer: Box<dyn Recognizer>,
    stream: Option<Box<dyn Stream>>,
    review: Option<SyncSender<ReviewJob>>,
    events: SyncSender<Event>,
    shared: Arc<Shared>,
    /// 整句 PCM 缓冲（16 kHz f32），endpoint 时所有权移交复核。
    pcm: Vec<f32>,
    start_pts: Option<u64>,
    end_pts: u64,
    /// 语音参考 RMS（帧级慢速跟踪，用于低谷判定）。
    speech_rms: f32,
    /// SAVA 连续软切状态；为 `Some` 时走连续流路径，不启用 Smart Turn 与换气谷软切。
    sava: Option<SavaTurn>,
    /// SAVA 连续流：已喂入当前流的帧数（复位归零）。
    stream_frames: u64,
    /// SAVA 连续流：已喂帧总数，即下一帧的绝对帧号（复位不回退）。
    fed_frames: u64,
    /// SAVA 连续流：当前流起点对应的绝对帧号。
    stream_origin_frame: u64,
    /// SAVA 连续流：`pcm` 首帧的绝对帧号。
    pcm_origin_frame: u64,
    /// SAVA 连续流：`pcm` 每帧的 pts，与 `pcm` 同步增删。
    frame_pts: VecDeque<u64>,
    /// SAVA 连续流：`pcm` 每帧是否为活跃语音帧（`vad_active || rms >= threshold`），与 `pcm` 同步增删。
    frame_active: VecDeque<bool>,
    /// SAVA 连续流：`pcm` 每帧的 RMS，与 `pcm` 同步增删。
    frame_rms_q: VecDeque<f32>,
    /// SAVA 连续流：已提交 final 的 token 游标（相对当前流）。
    cut_tokens: usize,
    /// SAVA 连续流：当前流的最近一次在线识别结果缓存（原始文本未变时复用 token 列表）。
    cached_stream_result: Option<ffi::StreamResult>,
    turn_mailbox: Option<TurnMailbox>,
    turn_rx: Option<Receiver<(u64, f32)>>,
    /// 句代际：每次切句递增；通道结果按代际过滤，上一句残留概率不参与决策。
    utterance_gen: u64,
    tuning: TurnTuning,
    /// 换气谷软切参数（默认关闭）。
    valley: ValleyTuning,
    /// 待确认的谷候选：（首个安静帧，最后安静帧，谷内最小 RMS，局部凹陷是否成立）。
    valley_candidate: Option<(usize, usize, f32, bool)>,
    /// 近期帧 RMS 环，供局部凹陷比较。
    recent_rms: VecDeque<f32>,
    turn_available: bool,
    turn_trace: Option<TurnTrace>,
    /// 句尾连续静音帧数（MID 区间确认条件）。
    trailing_silence: usize,
    /// 距上次尝试投递 Smart Turn 评估的帧数。
    frames_since_eval: usize,
    /// 已切出 final 的累计字符位置（get_result 是全连接累计文本）。
    cut_chars: usize,
    last_partial: String,
    last_partial_emit: Instant,
    finals: u64,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(mailbox) = self.turn_mailbox.take() {
            mailbox.1.store(true, Relaxed);
        }
    }
}

impl Decoder {
    pub fn new(
        recognizer: Box<dyn Recognizer>,
        review: Option<SyncSender<ReviewJob>>,
        events: SyncSender<Event>,
        shared: Arc<Shared>,
        tuning: TurnTuning,
    ) -> Self {
        Self::with_valley(
            recognizer,
            review,
            events,
            shared,
            tuning,
            ValleyTuning::default(),
        )
    }

    pub fn with_valley(
        recognizer: Box<dyn Recognizer>,
        review: Option<SyncSender<ReviewJob>>,
        events: SyncSender<Event>,
        shared: Arc<Shared>,
        tuning: TurnTuning,
        valley: ValleyTuning,
    ) -> Self {
        Self {
            recognizer,
            stream: None,
            review,
            events,
            shared,
            pcm: Vec::with_capacity(MAX_UTTERANCE_FRAMES * INPUT_SAMPLES),
            start_pts: None,
            end_pts: 0,
            cut_chars: 0,
            last_partial: String::new(),
            last_partial_emit: Instant::now(),
            finals: 0,
            speech_rms: 0.0,
            sava: None,
            stream_frames: 0,
            fed_frames: 0,
            stream_origin_frame: 0,
            pcm_origin_frame: 0,
            frame_pts: VecDeque::new(),
            frame_active: VecDeque::new(),
            frame_rms_q: VecDeque::new(),
            cut_tokens: 0,
            cached_stream_result: None,
            turn_mailbox: None,
            turn_rx: None,
            utterance_gen: 0,
            tuning,
            valley,
            valley_candidate: None,
            recent_rms: VecDeque::with_capacity(VALLEY_EARLY_REF_FRAMES + 1),
            turn_available: false,
            turn_trace: TurnTrace::from_env(),
            trailing_silence: 0,
            frames_since_eval: 0,
        }
    }

    pub(crate) fn enable_turn(&mut self, mailbox: TurnMailbox, rx: Receiver<(u64, f32)>) {
        self.turn_mailbox = Some(mailbox);
        self.turn_rx = Some(rx);
        self.turn_available = true;
    }

    /// 启用 SAVA 连续软切；`th_hi` 是段选择器的起始概率门。
    pub(crate) fn enable_sava(&mut self, model: Box<dyn TurnModel>, th_hi: f32) {
        self.sava = Some(SavaTurn {
            model,
            segmenter: EarlySegmenter::new(th_hi),
            speech_rms: 0.0,
            noise_rms: 0.0,
            trailing_silence: 0,
        });
    }

    #[cfg(test)]
    pub(crate) fn turn_pending_tail_len(&self) -> Option<usize> {
        self.turn_mailbox
            .as_ref()?
            .0
            .lock()
            .expect("Smart Turn 信箱锁")
            .as_ref()
            .map(|(_, tail)| tail.len())
    }

    /// 仅返回本次排空结果队列中属于当前句代际的最新概率；
    /// 切句后残留的上一句结果（旧代际）直接丢弃，防止误切下一句。
    /// 评估线程退出后改用 sherpa endpoint。
    fn poll_turn(&mut self) -> Option<f32> {
        let rx = self.turn_rx.as_ref()?;
        let gen = self.utterance_gen;
        let mut latest = None;
        loop {
            match rx.try_recv() {
                Ok((result_gen, p)) => {
                    if result_gen == gen {
                        if let Some(trace) = &mut self.turn_trace {
                            trace.stats.observe_probability(p);
                        }
                        latest = Some(p);
                    }
                }
                Err(TryRecvError::Empty) => return latest,
                Err(TryRecvError::Disconnected) => {
                    self.turn_available = false;
                    if let Some(mailbox) = self.turn_mailbox.take() {
                        mailbox.1.store(true, Relaxed);
                    }
                    self.turn_rx = None;
                    eprintln!("mozart-asr: Smart Turn 评估线程已退出，回退 sherpa endpoint");
                    return None;
                }
            }
        }
    }

    /// 喂入一帧。首包开流（模型约束：须从连接首包喂数据）。超 1500 帧返回致命错误。
    pub fn feed(&mut self, frame: InputFrame) -> Result<(), String> {
        // packed 字段按值读取，避免非对齐引用。
        let pts = frame.meta.pts_ns;
        let vad_active = frame.meta.vad_flag != 0;
        let pcm = frame.pcm;
        if self.stream.is_none() {
            self.stream = Some(self.recognizer.create_stream());
            self.cut_chars = 0;
            self.cached_stream_result = None;
            self.last_partial.clear();
            self.shared.set_decoding(true);
        }
        // 每句首帧记录起点：endpoint 切句后流复用，缓冲已清空。
        if self.pcm.is_empty() {
            self.start_pts = Some(pts);
        }
        self.pcm.extend_from_slice(&pcm);
        self.end_pts = pts + FRAME_NS;
        {
            let stream = self.stream.as_mut().expect("stream 已在首包创建");
            stream.accept_waveform(&pcm);
            stream.decode();
        }
        // SAVA 路径靠段选择器每 20 s 切出，缓冲不会触及上限；非 SAVA 路径仍靠此包围。
        let frames = self.pcm.len() / INPUT_SAMPLES;
        if frames >= MAX_UTTERANCE_FRAMES {
            return Err(format!(
                "句音频缓冲超过 {MAX_UTTERANCE_FRAMES} 帧（30 s）上限，进程退出"
            ));
        }
        if self.sava.is_some() {
            return self.feed_sava(&pcm, pts, vad_active);
        }
        // 软切：句长超过起始帧后，等帧 RMS 跌入低谷（换气/停顿）即切出，
        // 避免上限硬切落在语流中间（SPEC-05 步骤 4）。硬上限仍兜底。
        let frame_rms = frame_rms(&pcm);
        if frame_rms > self.speech_rms {
            self.speech_rms = frame_rms;
        } else {
            self.speech_rms *= SPEECH_RMS_DECAY;
        }
        let quiet = frame_rms < (self.speech_rms * VALLEY_RATIO).max(1e-4);
        if let Some(trace) = &mut self.turn_trace {
            trace.stats.last_frame_rms = Some(frame_rms);
            // 取证按句计数，包含可能触发软切的当前帧。
            trace.stats.trailing_silence = if quiet {
                trace.stats.trailing_silence + 1
            } else {
                0
            };
        }
        if self.valley.early {
            if let Some(reason) = self.early_valley_cut(frames, frame_rms) {
                self.cut_final(reason);
                self.stream.as_mut().expect("stream 存在").reset();
                self.cut_chars = 0;
                self.last_partial.clear();
                self.speech_rms = 0.0;
                self.valley_candidate = None;
                self.recent_rms.clear();
                return Ok(());
            }
        } else if frames >= self.valley.start_frames
            && self.speech_rms > 0.0
            && frame_rms < self.speech_rms * self.valley.ratio
        {
            self.cut_final("soft_valley");
            self.stream.as_mut().expect("stream 存在").reset();
            self.cut_chars = 0;
            self.last_partial.clear();
            self.speech_rms = 0.0;
            return Ok(());
        }
        self.show_partial();
        // Smart Turn 三特征联合触发（SPEC-05 步骤 4 重设计）：
        //   ① 语义概率双阈值（p≥HIGH 立即切 / MID≤p<HIGH 需停顿或句末标点确认）；
        //   ② 文本形态（partial 以句末标点或语气词收尾）作为快速确认；
        //   ③ 能量低谷（静音/换气）。
        // 按帧数投递评估，每帧取新结果，最大句长硬切兜底。
        self.trailing_silence = if quiet { self.trailing_silence + 1 } else { 0 };
        self.frames_since_eval += 1;
        let latest = self.poll_turn();
        let mut cut_reason = None;
        if self.turn_available {
            if frames >= SMART_TURN_FORCE_FRAMES {
                cut_reason = Some("st_force");
            } else if frames >= SMART_TURN_MIN_FRAMES {
                if self.frames_since_eval >= SMART_TURN_EVAL_INTERVAL {
                    self.frames_since_eval = 0;
                    let tail_start = self.pcm.len().saturating_sub(SMART_TURN_WINDOW_SAMPLES);
                    let tail = self.pcm[tail_start..].to_vec();
                    // latest-value：覆盖信箱中的旧请求；线程退出由结果通道断开报告。
                    if let Some(mailbox) = self.turn_mailbox.as_ref() {
                        *mailbox.0.lock().expect("Smart Turn 信箱锁") =
                            Some((self.utterance_gen, tail));
                    }
                }
                if let Some(p) = latest {
                    if p >= self.tuning.p_high {
                        cut_reason = Some("st_p_high");
                    } else if p >= self.tuning.p_mid {
                        if self.trailing_silence >= self.tuning.mid_silence_frames {
                            cut_reason = Some("st_p_mid_silence");
                        } else if self.last_partial.trim_end().ends_with(SENTENCE_END_PUNCT) {
                            cut_reason = Some("st_p_mid_punct");
                        }
                    }
                }
            }
        }
        if let Some(cut_reason) = cut_reason {
            self.cut_turn(cut_reason);
            return Ok(());
        }
        // Smart Turn 未启用时保留 sherpa endpoint 三规则（回退路径）；启用时
        // 由 Smart Turn 决策切句，避免 endpoint 在犹豫停顿时提前切碎。
        // 谷切开启时兜底上限必须独立生效：谷判据变严后单句可能长时间等不到谷，
        // 而段音频缓冲 30 s 上限是致命退出（本地实测曾因此打死 ASR 进程）。
        let valley_force = self.valley.early && frames >= SMART_TURN_FORCE_FRAMES;
        let sherpa_endpoint =
            !self.turn_available && self.stream.as_ref().expect("stream 存在").is_endpoint();
        if valley_force || sherpa_endpoint {
            let reason = if valley_force { "st_force" } else { "sherpa_endpoint" };
            self.cut_final(reason);
            self.stream.as_mut().expect("stream 存在").reset();
            self.cut_chars = 0;
            self.last_partial.clear();
        }
        Ok(())
    }

    fn cut_turn(&mut self, reason: &str) {
        self.cut_final(reason);
        self.stream.as_mut().expect("stream 存在").reset();
        self.cut_chars = 0;
        self.last_partial.clear();
        self.speech_rms = 0.0;
        self.trailing_silence = 0;
        self.frames_since_eval = 0;
    }

    /// SAVA 连续流：推进 40 ms 概率与段能量，喂段选择器并按决策切句。
    fn feed_sava(
        &mut self,
        pcm: &[f32; INPUT_SAMPLES],
        pts: u64,
        vad_active: bool,
    ) -> Result<(), String> {
        let frame = self.fed_frames;
        self.fed_frames += 1;
        self.stream_frames += 1;
        self.frame_pts.push_back(pts);
        let (probability, rms, active, silence_frames, speech_rms) = {
            let sava = self.sava.as_mut().expect("调用方已判定 sava 模式");
            let probability = sava.model.push(pcm)?;
            let rms = frame_rms(pcm);
            if !vad_active {
                if sava.noise_rms == 0.0 {
                    sava.noise_rms = rms.min(SAVA_NOISE_INIT_CAP);
                } else if rms < sava.noise_rms {
                    sava.noise_rms += SAVA_NOISE_ALPHA_DOWN * (rms - sava.noise_rms);
                } else {
                    let capped = rms
                        .min((sava.noise_rms * SAVA_NOISE_STEP_RATIO).max(SAVA_NOISE_MIN_STEP))
                        .min(SAVA_NOISE_INIT_CAP);
                    sava.noise_rms += SAVA_NOISE_ALPHA_UP * (capped - sava.noise_rms);
                }
            } else if sava.noise_rms > 0.0 && rms < sava.noise_rms {
                sava.noise_rms += SAVA_NOISE_ALPHA_DOWN * (rms - sava.noise_rms);
            }

            if vad_active && rms > sava.speech_rms {
                let base = sava.speech_rms.max(SAVA_SPEECH_MIN_SEED);
                let capped = rms.min(base * SAVA_SPEECH_MAX_JUMP);
                sava.speech_rms += SAVA_SPEECH_ATTACK_ALPHA * (capped - sava.speech_rms);
            } else {
                let decay = if vad_active {
                    SAVA_SPEECH_DECAY_ACTIVE
                } else {
                    SAVA_SPEECH_DECAY_IDLE
                };
                sava.speech_rms *= decay;
            }

            let raw_noise_floor = sava.noise_rms * SAVA_NOISE_MARGIN;
            let noise_floor = if vad_active && sava.speech_rms > 0.0 {
                raw_noise_floor.min(sava.speech_rms * SAVA_NOISE_SPEECH_CAP)
            } else {
                raw_noise_floor
            };
            let threshold = (sava.speech_rms * SAVA_VALLEY_RATIO)
                .max(noise_floor)
                .max(SAVA_THRESHOLD_MIN);
            let quiet = rms < threshold;
            let active = vad_active || !quiet;
            sava.trailing_silence = if quiet { sava.trailing_silence + 1 } else { 0 };
            (probability, rms, active, sava.trailing_silence, sava.speech_rms)
        };
        self.frame_active.push_back(active);
        self.frame_rms_q.push_back(rms);
        if let Some(trace) = &mut self.turn_trace {
            trace.stats.last_frame_rms = Some(rms);
            trace.stats.trailing_silence = silence_frames;
            if let Some(p) = probability {
                trace.stats.observe_probability(p);
            }
        }
        let cached = match self.cached_stream_result.take() {
            Some(prev) => match self
                .stream
                .as_ref()
                .expect("stream 存在")
                .get_result_tokens_if_changed(&prev.text)
            {
                Some(fresh) => fresh,
                None => prev,
            },
            None => self
                .stream
                .as_ref()
                .expect("stream 存在")
                .get_result_tokens(),
        };
        self.cached_stream_result = Some(cached);
        let tokens_len = self
            .cached_stream_result
            .as_ref()
            .expect("cached")
            .tokens
            .len();
        self.cut_tokens = self.cut_tokens.min(tokens_len);
        let decision = self
            .sava
            .as_mut()
            .expect("调用方已判定 sava 模式")
            .segmenter
            .step(StepInput {
                frame,
                tokens: &self.cached_stream_result.as_ref().expect("cached").tokens,
                committed_tokens: self.cut_tokens,
                stream_origin_frame: self.stream_origin_frame,
                silence_s: silence_frames as f32 * FRAME_S,
                sava_p: probability,
            });
        match decision {
            Some(CutDecision::Cut {
                end_frame,
                cut_token_idx,
                reason,
            }) => {
                let delta = sava_text(
                    &self.cached_stream_result.as_ref().expect("cached").tokens
                        [self.cut_tokens..cut_token_idx],
                );
                self.emit_sava_cut(&delta, end_frame, cut_token_idx, reason, speech_rms);
                if self.maybe_reset_sava_stream(tokens_len) {
                    return Ok(());
                }
            }
            // 前移必复位：token 列表已清空，不再显示 partial。
            Some(CutDecision::AdvanceEmpty { end_frame }) => {
                self.advance_empty(end_frame, speech_rms);
                return Ok(());
            }
            None => {
                if self.maybe_reset_idle_sava_stream(tokens_len) {
                    return Ok(());
                }
            }
        }
        self.cut_tokens = self.cut_tokens.min(tokens_len);
        let delta = sava_text(
            &self.cached_stream_result.as_ref().expect("cached").tokens[self.cut_tokens..],
        );
        self.show_partial_delta(delta);
        Ok(())
    }

    /// SAVA 软切：按 token 游标与时间戳切出本句文本与 PCM，保留前瞻尾帧继续解码。
    fn emit_sava_cut(
        &mut self,
        delta: &str,
        end_frame: u64,
        cut_token_idx: usize,
        reason: &str,
        speech_rms: f32,
    ) {
        self.cut_tokens = cut_token_idx;
        let (segment, frames, active_frames, peak_rms) = self.drain_pcm(end_frame);
        if frames > 0
            && active_frames < SAVA_SILENT_TAIL_MIN_ACTIVE_FRAMES
            && peak_rms < SAVA_SILENT_TAIL_MAX_PEAK_RMS
        {
            eprintln!(
                "mozart-asr: drop silent tail reason={reason} frames={frames} active={active_frames} peak_rms={peak_rms:.5} text={delta:?}"
            );
            self.record_trace("sava_silent_tail", frames, speech_rms, delta);
            return;
        }
        eprintln!("mozart-asr: cut reason={reason} frames={frames}");
        self.emit_final(reason, delta, speech_rms, segment);
    }

    /// 无未提交 token 的段到达上限：只写取证并前移段起点，不发空 final。
    fn advance_empty(&mut self, end_frame: u64, speech_rms: f32) {
        // 空段没有文本，PCM 直接丢弃，只为取证保留帧数。
        let (_, frames, _, _) = self.drain_pcm(end_frame);
        eprintln!(
            "mozart-asr: cut reason={} frames={frames}",
            segmenter::REASON_ADVANCE
        );
        self.record_trace(segmenter::REASON_ADVANCE, frames, speech_rms, "");
        self.reset_sava_stream();
    }

    /// 从缓冲前端切出到 `end_frame`（不含）为止的帧。
    fn drain_pcm(&mut self, end_frame: u64) -> (Segment, usize, usize, f32) {
        let frames = end_frame.saturating_sub(self.pcm_origin_frame) as usize;
        let pcm = self.pcm.drain(..frames * INPUT_SAMPLES).collect();
        let pts: Vec<u64> = self.frame_pts.drain(..frames).collect();
        let active_frames = self
            .frame_active
            .drain(..frames)
            .filter(|&active| active)
            .count();
        let peak_rms = self
            .frame_rms_q
            .drain(..frames)
            .fold(0.0f32, f32::max);
        self.pcm_origin_frame += frames as u64;
        // 保留的前瞻尾帧成为下一段的句首。
        self.start_pts = self.frame_pts.front().copied();
        let segment = Segment {
            pcm,
            start_pts: pts.first().copied(),
            end_pts: pts.last().map_or(self.end_pts, |last| last + FRAME_NS),
        };
        (segment, frames, active_frames, peak_rms)
    }

    /// 延迟复位连续流：只在无未提交 token 且段已满 20 s 或静音够长时复位，
    /// 避免每句都丢识别器上下文。
    fn maybe_reset_sava_stream(&mut self, token_len: usize) -> bool {
        let idle = self
            .sava
            .as_ref()
            .is_some_and(|sava| sava.trailing_silence >= SAVA_RESET_SILENCE_FRAMES);
        if self.cut_tokens != token_len
            || self.stream_frames < SAVA_RESET_MIN_FRAMES
            || !(self.stream_frames >= segmenter::CAP_FRAMES || idle)
        {
            return false;
        }
        self.reset_sava_stream();
        true
    }

    /// 空闲静音主动复位：无未提交 token 且连续静音与流时长均达 3 s 时清空前导静音并重对齐段起点，
    /// 同时保留尾部 0.40 s 预卷并回放进流，避免边界处的轻声/清辅音起音被截断，并衰减过高的语音参考 RMS。
    fn maybe_reset_idle_sava_stream(&mut self, token_len: usize) -> bool {
        let idle = self
            .sava
            .as_ref()
            .is_some_and(|sava| sava.trailing_silence >= SAVA_IDLE_RESET_SILENCE_FRAMES);
        if self.cut_tokens != token_len || self.stream_frames < SAVA_IDLE_RESET_MIN_FRAMES || !idle {
            return false;
        }
        let avail_frames = (self.pcm.len() / INPUT_SAMPLES).min(self.frame_pts.len());
        let keep = avail_frames.min(SAVA_IDLE_PREROLL_FRAMES);
        let tail_pcm = self.pcm[self.pcm.len() - keep * INPUT_SAMPLES..].to_vec();
        let tail_pts: VecDeque<u64> = self
            .frame_pts
            .iter()
            .skip(self.frame_pts.len() - keep)
            .copied()
            .collect();
        let tail_active: VecDeque<bool> = self
            .frame_active
            .iter()
            .skip(self.frame_active.len().saturating_sub(keep))
            .copied()
            .collect();
        let tail_rms: VecDeque<f32> = self
            .frame_rms_q
            .iter()
            .skip(self.frame_rms_q.len().saturating_sub(keep))
            .copied()
            .collect();
        let origin = self.fed_frames - keep as u64;
        {
            let stream = self.stream.as_mut().expect("stream 存在");
            stream.reset();
            for chunk in tail_pcm.chunks_exact(INPUT_SAMPLES) {
                stream.accept_waveform(chunk);
            }
            if !tail_pcm.is_empty() {
                stream.decode();
            }
        }
        self.pcm = tail_pcm;
        self.frame_pts = tail_pts;
        self.frame_active = tail_active;
        self.frame_rms_q = tail_rms;
        self.pcm_origin_frame = origin;
        self.stream_origin_frame = origin;
        self.stream_frames = keep as u64;
        self.cut_tokens = 0;
        self.cached_stream_result = None;
        self.start_pts = self.frame_pts.front().copied();
        self.last_partial.clear();
        if let Some(sava) = self.sava.as_mut() {
            sava.segmenter.reset(origin);
            // 久默后柔和回落参考 RMS，避免偶发大声后轻声开口长期落入静音门。
            sava.speech_rms *= 0.5;
        }
        if let Some(trace) = &mut self.turn_trace {
            trace.stats = TurnTraceStats::default();
        }
        true
    }

    /// 复位连续流并重新对齐时间基准；SAVA 模型状态保持连续。
    fn reset_sava_stream(&mut self) {
        self.stream.as_mut().expect("stream 存在").reset();
        self.reset_sava_state();
    }

    /// 连续流状态归零：丢弃保留的尾帧与 token 游标，段起点对齐到下一帧。
    fn reset_sava_state(&mut self) {
        self.pcm.clear();
        self.frame_pts.clear();
        self.frame_active.clear();
        self.frame_rms_q.clear();
        self.pcm_origin_frame = self.fed_frames;
        self.stream_frames = 0;
        self.stream_origin_frame = self.fed_frames;
        self.cut_tokens = 0;
        self.cached_stream_result = None;
        self.start_pts = None;
        self.last_partial.clear();
        self.sava
            .as_mut()
            .expect("SAVA 状态在 sava 模式下存在")
            .segmenter
            .reset(self.fed_frames);
    }

    /// 空闲/收尾切句：喂 0.3 s 静音 + input_finished，切出最后 final，丢弃流。
    /// 下次首包重建流（识别器前端状态由识别器保留）。
    pub fn finish_utterance(&mut self) {
        if self.stream.is_none() {
            return;
        }
        // 收尾静音同样承担冲刷尾词的职责：启用冲刷时用配置长度，否则沿用 0.3 s。
        let tail = TAIL_FLUSH_SAMPLES
            .load(std::sync::atomic::Ordering::Relaxed)
            .max(TAIL_SILENCE_SAMPLES);
        let silence = vec![0f32; tail];
        {
            let stream = self.stream.as_mut().expect("stream 存在");
            stream.accept_waveform(&silence);
            stream.input_finished();
            stream.decode();
        }
        // 收尾静音不是输入帧，没有切点帧 RMS。
        if let Some(trace) = &mut self.turn_trace {
            trace.stats.last_frame_rms = None;
        }
        if self.sava.is_some() {
            self.finish_sava();
        } else {
            self.cut_final("input_finished");
            self.stream = None;
        }
        self.shared.set_decoding(false);
    }

    /// SAVA 收尾：取剩余 token 与全部剩余 PCM 发最后一个 final，然后丢掉流与段状态。
    fn finish_sava(&mut self) {
        let result = self
            .stream
            .as_ref()
            .expect("stream 存在")
            .get_result_tokens();
        self.cut_tokens = self.cut_tokens.min(result.tokens.len());
        let delta = sava_text(&result.tokens[self.cut_tokens..]);
        let segment = Segment {
            pcm: std::mem::take(&mut self.pcm),
            start_pts: self.start_pts,
            end_pts: self.end_pts,
        };
        let speech_rms = self
            .sava
            .as_ref()
            .expect("调用方已判定 sava 模式")
            .speech_rms;
        let frames = segment.pcm.len() / INPUT_SAMPLES;
        let active_frames = self.frame_active.iter().filter(|&&active| active).count();
        let peak_rms = self.frame_rms_q.iter().copied().fold(0.0f32, f32::max);
        if frames > 0
            && active_frames < SAVA_SILENT_TAIL_MIN_ACTIVE_FRAMES
            && peak_rms < SAVA_SILENT_TAIL_MAX_PEAK_RMS
            && has_text_content(&delta)
        {
            eprintln!(
                "mozart-asr: drop silent tail reason=input_finished frames={frames} active={active_frames} peak_rms={peak_rms:.5} text={delta:?}"
            );
            self.record_trace("sava_silent_tail", frames, speech_rms, &delta);
        } else {
            self.emit_final("input_finished", &delta, speech_rms, segment);
        }
        let sava = self.sava.as_mut().expect("调用方已判定 sava 模式");
        sava.model.reset();
        sava.speech_rms = 0.0;
        sava.noise_rms = 0.0;
        sava.trailing_silence = 0;
        self.reset_sava_state();
        self.stream = None;
    }

    /// 节流发送 partial：增量变化且距上次 ≥ 100 ms 且有文本内容。
    fn show_partial_delta(&mut self, delta: String) {
        let now = Instant::now();
        if delta == self.last_partial
            || now.duration_since(self.last_partial_emit) < PARTIAL_MIN_INTERVAL
        {
            return;
        }
        self.last_partial = delta.clone();
        self.last_partial_emit = now;
        if !has_text_content(&delta) {
            return;
        }
        let seq = self.finals + 1;
        let event = Event::partial(
            &self.shared.startup_id,
            seq,
            delta,
            self.start_pts,
            Some(self.end_pts),
        );
        deliver(&self.events, event, &self.shared);
    }

    /// 非 SAVA 路径的 partial：全连接累计文本去掉已切前缀。
    fn show_partial(&mut self) {
        let Some(delta) = self
            .stream
            .as_ref()
            .map(|stream| stream.get_result().chars().skip(self.cut_chars).collect())
        else {
            return;
        };
        self.show_partial_delta(delta);
    }

    /// 提前换气谷：8 s 起找「局部凹陷 + 连续保持 + 谷后回升」的谷。
    /// 回升窗口从**最后一个安静帧**起算——换气停顿本身可能长达 0.5 s 以上，
    /// 若按首个安静帧计时会把长停顿误判成「没有回升」而丢弃候选。
    /// 返回 Some 表示当前帧已确认回升，可以切；返回 None 表示继续累积。
    fn early_valley_cut(&mut self, frames: usize, frame_rms: f32) -> Option<&'static str> {
        if self.speech_rms <= 0.0 {
            return None;
        }
        let quiet = frame_rms < self.valley.ratio * self.speech_rms;
        if frames >= self.valley.start_frames && quiet {
            match self.valley_candidate {
                Some((first, _, min_rms, dip_ok)) => {
                    self.valley_candidate = Some((first, frames, min_rms.min(frame_rms), dip_ok));
                }
                None => {
                    // 局部凹陷：谷值还要明显低于前 ref_frames 帧的中位数。
                    let dip_ok = if self.valley.ref_frames == 0 {
                        true
                    } else {
                        // 参考取 75 分位而非中位数：连续语音里中位数本身偏低，
                        // 用中位数会把真实换气判成「不够深」。
                        let mut window: Vec<f32> = self.recent_rms.iter().copied().collect();
                        window.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                        let reference = if window.is_empty() {
                            0.0
                        } else {
                            window[(window.len() * 3) / 4]
                        };
                        reference > 0.0 && frame_rms < self.valley.dip_ratio * reference
                    };
                    self.valley_candidate = Some((frames, frames, frame_rms, dip_ok));
                }
            }
        }
        if self.valley.ref_frames > 0 {
            self.recent_rms.push_back(frame_rms);
            while self.recent_rms.len() > self.valley.ref_frames {
                self.recent_rms.pop_front();
            }
        }
        let Some((first_quiet, last_quiet, min_rms, dip_ok)) = self.valley_candidate else {
            return None;
        };
        if quiet {
            return None;
        }
        let held = last_quiet.saturating_sub(first_quiet) + 1;
        let elapsed = frames.saturating_sub(last_quiet);
        if held >= self.valley.hold_frames
            && elapsed <= self.valley.rebound_frames
            && dip_ok
            && frame_rms > VALLEY_EARLY_REBOUND_RATIO * min_rms
        {
            return Some("soft_valley");
        }
        // 回升窗口过期或谷太短：丢弃候选继续找。
        if elapsed > self.valley.rebound_frames || held < self.valley.hold_frames {
            self.valley_candidate = None;
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn cut_for_test(&mut self, reason: &str) {
        self.cut_final(reason);
    }

    fn cut_final(&mut self, reason: &str) {
        // 切点落在词中时，识别器往往还差若干帧才吐出尾词（本地实测英文
        // 190.76 s 切点只吐出 `I PULLED THE MO`）。默认 0 不改变原行为；
        // 由 `MOZART_ASR_TAIL_FLUSH_MS` 打开时，先补数字静音继续解码再取文本。
        // 收尾路径已经喂过 `input_finished`，再喂波形会让识别器抛 C++ 异常
        // （本地实测直接 abort），所以只在流仍可接收波形时冲刷。
        let flush = TAIL_FLUSH_SAMPLES.load(std::sync::atomic::Ordering::Relaxed);
        if flush > 0 && reason != "input_finished" {
            if let Some(stream) = self.stream.as_mut() {
                let silence = vec![0f32; flush];
                stream.accept_waveform(&silence);
                stream.decode();
            }
        }
        let Some(text) = self.stream.as_ref().map(|stream| stream.get_result()) else {
            return;
        };
        self.utterance_gen += 1;
        // 切句即清空谷候选：帧号在下一句从头开始，陈旧候选会让帧号相减下溢（曾致 ASR 崩溃重启）。
        self.valley_candidate = None;
        self.recent_rms.clear();
        // 切句即清空在途请求：评估上一句尾部是浪费的推理周期，结果也会被代际过滤。
        if let Some(mailbox) = &self.turn_mailbox {
            mailbox.0.lock().expect("Smart Turn 信箱锁").take();
        }
        let frames = self.pcm.len() / INPUT_SAMPLES;
        eprintln!(
            "mozart-asr: cut reason={reason} frames={frames} silence={}",
            self.trailing_silence
        );
        let total = text.chars().count();
        // 贪心解码对已切前缀的罕见回退，防负切片（沿用旧实现）。
        if total < self.cut_chars {
            self.cut_chars = total;
        }
        let delta: String = text.chars().skip(self.cut_chars).collect();
        let delta = delta.trim().to_string();
        self.cut_chars = total;
        self.last_partial.clear();
        let segment = Segment {
            pcm: std::mem::take(&mut self.pcm),
            start_pts: self.start_pts,
            end_pts: self.end_pts,
        };
        self.start_pts = None;
        let speech_rms = self.speech_rms;
        self.emit_final(reason, &delta, speech_rms, segment);
    }

    /// 写一行切句取证（`MOZART_ASR_TURN_TRACE`）；写失败即停止取证。
    fn record_trace(&mut self, reason: &str, frames: usize, speech_rms: f32, delta: &str) {
        if let Some(trace) = &mut self.turn_trace {
            if let Err(err) = trace.record(reason, frames, speech_rms, delta) {
                eprintln!("mozart-asr: 切句取证写入失败，停止取证：{err}");
                self.turn_trace = None;
            }
        }
    }

    /// 写取证、发 final 并把整句 PCM 移交复核；无文本内容时只丢弃 PCM。
    fn emit_final(&mut self, reason: &str, delta: &str, speech_rms: f32, segment: Segment) {
        let frames = segment.pcm.len() / INPUT_SAMPLES;
        self.record_trace(reason, frames, speech_rms, delta);
        if !has_text_content(delta) {
            if !delta.is_empty() {
                eprintln!("mozart-asr: 跳过纯标点 final：{delta:?}");
            }
            return;
        }
        self.finals += 1;
        self.shared.add_final(1);
        let review_tx = self.review.as_ref().filter(|_| !segment.pcm.is_empty());
        let event = Event::final_utterance(
            &self.shared.startup_id,
            self.finals,
            delta.to_string(),
            segment.start_pts,
            Some(segment.end_pts),
            review_tx.is_some(),
        );
        deliver(&self.events, event.clone(), &self.shared);

        let Some(tx) = review_tx else {
            return;
        };
        let job = ReviewJob {
            final_event: event,
            pcm: segment.pcm,
        };
        match tx.try_send(job) {
            Ok(()) => {}
            Err(TrySendError::Full(job)) => {
                self.shared.add_review_skipped(1);
                let skipped = job.final_event.into_refined(
                    REVIEW_SKIPPED,
                    None,
                    Some("复核队列已满，保留在线文本".to_string()),
                    0,
                );
                deliver(&self.events, skipped, &self.shared);
            }
            Err(TrySendError::Disconnected(job)) => {
                self.shared.add_review_skipped(1);
                let skipped = job.final_event.into_refined(
                    REVIEW_SKIPPED,
                    None,
                    Some("复核线程已退出".to_string()),
                    0,
                );
                deliver(&self.events, skipped, &self.shared);
            }
        }
    }
}

/// 拼接 token 文本：句首标记 `▁` 换成空格，去掉首尾空白。
fn sava_text(tokens: &[TokenPiece]) -> String {
    let raw: String = tokens.iter().map(|token| token.text.as_str()).collect();
    raw.replace('\u{2581}', " ").trim().to_string()
}

/// 文本内容判定（沿用旧 stt_service.has_text_content）：含非空白且非 Unicode
/// 标点（P 类）的字符即视为有内容，供解码切句与复核校验共用。
pub(crate) fn has_text_content(text: &str) -> bool {
    use unicode_categories::UnicodeCategories;
    text.chars()
        .any(|c| !c.is_whitespace() && !c.is_punctuation())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_text_content_skips_punctuation_only() {
        assert!(!has_text_content(""));
        assert!(!has_text_content("。，！？……"));
        assert!(!has_text_content(".,!? "));
        assert!(!has_text_content("——《》")); // 破折号与书名号属 P 类
        assert!(has_text_content("你好"));
        assert!(has_text_content("hello"));
        assert!(has_text_content("123"));
        assert!(has_text_content("你好。"));
        // 符号（S 类）非标点，视为有内容（与旧 unicodedata 判定一致）。
        assert!(has_text_content("＋"));
        assert!(has_text_content("100°"));
    }
}
