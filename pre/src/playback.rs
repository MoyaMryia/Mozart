//! 播放线程：扬声器分时（播报优先）+ 路由状态机选源（direct 取主干、rvc 取
//! AI 接收环），路由与静音淡变，f32 单声道复制为立体声 S16 写入 ALSA。
//! 扬声器分时（SPEC-05 播报投递）：TTS 播报环有帧则播播报、静音实时；播报
//! 空窗 holdoff 200 ms 等后续播报帧，窗口耗尽恢复实时。
//! 静音 = 淡到零并保持；设备在静音与欠源期间持续写零，不停流（SPEC-02）。
//! direct 路由下 AI 环逐帧排空并计数（旧 main.c:112-116 `skipped_replies`：
//! 直出时后端回包不播、计数）；播报期间同样排空 AI 环计 skipped。

use crate::alsa_stream::{self, Op, StreamError};
use crate::route::{FadeIn, Mute, Router, FADE_SAMPLES};
use crate::state::{Shared, Speaker, StandbyRetry};
use alsa::Direction;
use mozart_core::ctl::schema::{PlayoutPolicy, PlayoutSetRequest, Route};
use mozart_core::ring::Ring;
use mozart_core::{OutputFrame, RawFrame, OUTPUT_SAMPLES, RAW_SAMPLES, RAW_SAMPLE_RATE};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 直通由采集定拍，实时变声也留出一帧（20 ms）等待预算吸收采播相位差与跨进程抖动。
const REALTIME_FRAME_WAIT: Duration = Duration::from_millis(mozart_core::FRAME_MS as u64);

/// 连续播报只短暂等待跨进程帧，防止长等待抽干播放硬件缓冲。
const PLAYBACK_JITTER_WAIT: Duration = Duration::from_millis(4);

/// 播报空窗保持时长：TTS 环空后等待后续播报帧的窗口，期间静音实时；
/// 窗口耗尽恢复实时（SPEC-05 播报投递「播完恢复」）。
const BROADCAST_HOLDOFF: Duration = Duration::from_millis(200);
/// 判定当前播报帧或最终扬声器输出是否处于可感回声幅度的下限（-80 dBFS）。
const TTS_ECHO_ACTIVE_RMS: f32 = 1e-4;
/// 播报最后非静音帧离开 ALSA DAC 后的房间/USB 声学尾音窗口（300 ms）。
const TTS_ACOUSTIC_TAIL_NS: u64 = 300_000_000;

fn frame_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let power: f32 = samples.iter().map(|&s| s * s).sum();
    (power / samples.len() as f32).sqrt()
}

fn is_tts_frame_audible(tts_allowed: bool, tts_frame: Option<&OutputFrame>) -> bool {
    tts_allowed
        && tts_frame.is_some_and(|frame| {
            let valid = (frame.valid_samples as usize).min(OUTPUT_SAMPLES);
            if valid == 0 {
                return false;
            }
            let pcm = frame.pcm;
            frame_rms(&pcm[..valid]) > TTS_ECHO_ACTIVE_RMS
        })
}

fn update_tts_echo_state(
    shared: &Shared,
    policy: PlayoutPolicy,
    tts_frame_non_silent: bool,
    mono: &[f32; RAW_SAMPLES],
    render_at_ns: u64,
) -> bool {
    if !matches!(policy, PlayoutPolicy::Legacy | PlayoutPolicy::BroadcastOnly) {
        shared.clear_tts_echo_window();
        return false;
    }
    let tts_echo_now = tts_frame_non_silent && frame_rms(mono) > TTS_ECHO_ACTIVE_RMS;
    if tts_echo_now {
        shared.record_tts_echo_until(render_at_ns.saturating_add(TTS_ACOUSTIC_TAIL_NS));
    }
    tts_echo_now
}

/// 扬声器分时调度（纯逻辑，不触碰设备与环）：播报优先，播报空窗 holdoff
/// 后恢复实时。时间经参数注入，便于逐分支单测。
struct SpeakerScheduler {
    state: Speaker,
    /// 播报空窗起点 + holdoff 的到期时刻；有播报帧时清空。
    holdoff_until: Option<Instant>,
}

impl SpeakerScheduler {
    fn new() -> Self {
        Self {
            state: Speaker::Realtime,
            holdoff_until: None,
        }
    }

    /// 每轮播放前取 TTS 环的等待预算：仅播报连续发帧期给微抖动等待，
    /// 实时态与 holdoff 空窗期零等待，由 ALSA 阻塞写独自定拍。
    fn poll_wait(&self) -> Duration {
        if self.state == Speaker::Broadcast && self.holdoff_until.is_none() {
            PLAYBACK_JITTER_WAIT
        } else {
            Duration::ZERO
        }
    }

    /// 每帧推进：有播报帧 → Broadcast 并重置 holdoff；播报空窗超过 holdoff
    /// → Realtime。holdoff 从首个空窗帧起算，返回当前状态。
    fn advance(&mut self, tts_available: bool, now: Instant) -> Speaker {
        if tts_available {
            self.state = Speaker::Broadcast;
            self.holdoff_until = None;
        } else if self.state == Speaker::Broadcast {
            let until = *self.holdoff_until.get_or_insert(now + BROADCAST_HOLDOFF);
            if now >= until {
                self.state = Speaker::Realtime;
                self.holdoff_until = None;
            }
        }
        self.state
    }
}

/// 单声道 f32 → 立体声 S16（L=R）：钳位 ±1，×32767（旧 float_to_s16_stereo）。
pub fn mono_to_s16_stereo(mono: &[f32], out: &mut [i16]) {
    for (pair, value) in out.chunks_exact_mut(2).zip(mono) {
        let clamped = value.clamp(-1.0, 1.0);
        let sample = (clamped * 32767.0) as i16;
        pair[0] = sample;
        pair[1] = sample;
    }
}

/// direct 路由或播报期间排空 AI 接收环并计数（帧号即弃）。
/// 后端回包在这两种情形下属设计内丢弃：环不积压，回切 rvc 时无陈货。
fn drain_rvc_skipped(rvc: &Ring<OutputFrame>, shared: &Shared) {
    let mut skipped = 0u64;
    while rvc.pop(Some(Duration::ZERO)).is_some() {
        skipped += 1;
    }
    if skipped > 0 {
        shared.add_ai_skipped(skipped);
    }
}

/// 播放边界重采样多相窗函数 sinc 核参数：
/// - 每相位 32 抽头（半宽 16 样本，群延迟 0.40 ms@40k / 0.50 ms@32k）；
/// - Kaiser 窗 β = 7.0、截止 0.92 × 输入奈奎斯特，上采样抗镜像阻带 > 65 dB；
/// - 全部表在播放循环前预计算，热路径零堆分配、无锁。
const RESAMPLE_HALF_TAPS: usize = 16;
const RESAMPLE_TAPS: usize = RESAMPLE_HALF_TAPS * 2;
const RESAMPLE_HIST: usize = RESAMPLE_TAPS - 1;
const RESAMPLE_KAISER_BETA: f64 = 7.0;
const RESAMPLE_CUTOFF_RATIO: f64 = 0.92;

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..40 {
        let half = x / (2.0 * k as f64);
        term *= half * half;
        sum += term;
        if term < 1e-14 * sum {
            break;
        }
    }
    sum
}

/// 构造单个分数相位的 Kaiser-sinc 归一抽头（DC 增益严格为 1）。
fn build_sinc_phase(frac: f64) -> [f32; RESAMPLE_TAPS] {
    let center = (RESAMPLE_HALF_TAPS - 1) as f64 + frac;
    let half = RESAMPLE_HALF_TAPS as f64;
    let i0_beta = bessel_i0(RESAMPLE_KAISER_BETA);
    let mut raw = [0.0f64; RESAMPLE_TAPS];
    let mut sum = 0.0;
    for (m, slot) in raw.iter_mut().enumerate() {
        let d = m as f64 - center;
        let x = d * RESAMPLE_CUTOFF_RATIO;
        let sinc = if x.abs() < 1e-12 {
            1.0
        } else {
            let px = std::f64::consts::PI * x;
            px.sin() / px
        };
        let r = d / half;
        let win = bessel_i0(RESAMPLE_KAISER_BETA * (1.0 - r * r).max(0.0).sqrt()) / i0_beta;
        let coeff = sinc * win;
        *slot = coeff;
        sum += coeff;
    }
    let mut taps = [0.0f32; RESAMPLE_TAPS];
    for (dst, src) in taps.iter_mut().zip(raw) {
        *dst = (src / sum) as f32;
    }
    taps
}

fn build_polyphase_table<const PHASES: usize>() -> [[f32; RESAMPLE_TAPS]; PHASES] {
    let mut table = [[0.0f32; RESAMPLE_TAPS]; PHASES];
    for (phase, row) in table.iter_mut().enumerate() {
        *row = build_sinc_phase(phase as f64 / PHASES as f64);
    }
    table
}

/// 播放边界无分配状态化重采样器：当 RVC 模型原生采样率（40 kHz / 32 kHz）与 ALSA
/// 播放采样率（48 kHz）不同时，使用预计算多相 Kaiser-sinc 低通抗镜像重采样；
/// 采样率一致时零拷贝直通。
struct BoundaryResampler {
    /// 40 kHz → 48 kHz（L=6, M=5）六相位抽头表。
    taps_40k: [[f32; RESAMPLE_TAPS]; 6],
    /// 32 kHz → 48 kHz（L=3, M=2）三相位抽头表。
    taps_32k: [[f32; RESAMPLE_TAPS]; 3],
    /// 上一帧尾部 `RESAMPLE_HIST` 个输入样本，保证跨 20 ms 帧边界相位连续。
    history: [f32; RESAMPLE_HIST],
    last_rate: u32,
    playout_tail: f32,
    gap: bool,
}

impl BoundaryResampler {
    fn new() -> Self {
        Self {
            taps_40k: build_polyphase_table::<6>(),
            taps_32k: build_polyphase_table::<3>(),
            history: [0.0; RESAMPLE_HIST],
            last_rate: 0,
            playout_tail: 0.0,
            gap: false,
        }
    }

    fn reset(&mut self) {
        self.history.fill(0.0);
        self.last_rate = 0;
        self.playout_tail = 0.0;
        self.gap = false;
    }

    fn resample_polyphase<const L: usize>(
        history: &mut [f32; RESAMPLE_HIST],
        pcm: &[f32],
        valid: usize,
        m_step: usize,
        table: &[[f32; RESAMPLE_TAPS]; L],
    ) -> ([f32; RAW_SAMPLES], usize) {
        let mut buf = [0.0f32; RESAMPLE_HIST + OUTPUT_SAMPLES];
        buf[..RESAMPLE_HIST].copy_from_slice(history);
        buf[RESAMPLE_HIST..RESAMPLE_HIST + valid].copy_from_slice(&pcm[..valid]);

        let count = (valid * L / m_step).min(RAW_SAMPLES);
        let mut out = [0.0f32; RAW_SAMPLES];
        for (j, slot) in out.iter_mut().take(count).enumerate() {
            let num = j * m_step;
            let base = num / L;
            let taps = &table[num % L];
            let slice = &buf[base..base + RESAMPLE_TAPS];
            let mut acc = 0.0f32;
            for (s, w) in slice.iter().zip(taps.iter()) {
                acc += *s * *w;
            }
            *slot = acc;
        }
        history.copy_from_slice(&buf[valid..valid + RESAMPLE_HIST]);
        (out, count)
    }

    fn resample_to_48k(&mut self, frame: &OutputFrame) -> ([f32; RAW_SAMPLES], usize) {
        let rate = frame.sample_rate;
        let valid = (frame.valid_samples as usize).min(OUTPUT_SAMPLES);
        if valid == 0 || rate == 0 {
            self.last_rate = 0;
            return ([0.0; RAW_SAMPLES], 0);
        }
        let mut pcm = frame.pcm;
        if rate == RAW_SAMPLE_RATE {
            self.history.fill(pcm[valid - 1]);
            self.last_rate = rate;
            pcm[valid..].fill(0.0);
            return (pcm, valid);
        }
        if self.last_rate != rate {
            self.history.fill(pcm[0]);
            self.last_rate = rate;
        }
        match rate {
            40_000 => Self::resample_polyphase(&mut self.history, &pcm, valid, 5, &self.taps_40k),
            32_000 => Self::resample_polyphase(&mut self.history, &pcm, valid, 2, &self.taps_32k),
            _ => {
                // 非标准采样率兜底：保留 1 样本延迟线性插值。
                let last_sample = self.history[RESAMPLE_HIST - 1];
                let mut out = [0f32; RAW_SAMPLES];
                let count = (valid * RAW_SAMPLE_RATE as usize / rate as usize).min(RAW_SAMPLES);
                let step = rate as f64 / RAW_SAMPLE_RATE as f64;
                for (j, slot) in out.iter_mut().take(count).enumerate() {
                    let pos = (j as f64) * step - 1.0;
                    if pos < 0.0 {
                        let frac = (pos + 1.0) as f32;
                        *slot = last_sample + (pcm[0] - last_sample) * frac;
                    } else {
                        let idx0 = (pos as usize).min(valid - 1);
                        let idx1 = (idx0 + 1).min(valid - 1);
                        let frac = (pos - idx0 as f64) as f32;
                        *slot = pcm[idx0] + (pcm[idx1] - pcm[idx0]) * frac;
                    }
                }
                self.history[RESAMPLE_HIST - 1] = pcm[valid - 1];
                (out, count)
            }
        }
    }

    fn render_rvc(&mut self, frame: Option<&OutputFrame>) -> ([f32; RAW_SAMPLES], bool) {
        let (mut pcm, count) = frame
            .map(|frame| self.resample_to_48k(frame))
            .unwrap_or(([0.0; RAW_SAMPLES], 0));
        if count == 0 {
            pcm[..FADE_SAMPLES].fill(self.playout_tail);
            fade_out(&mut pcm[..FADE_SAMPLES]);
        } else {
            if self.gap {
                let len = count.min(FADE_SAMPLES);
                for (i, sample) in pcm[..len].iter_mut().enumerate() {
                    *sample *= (i + 1) as f32 / len as f32;
                }
            }
            if count < RAW_SAMPLES {
                fade_out(&mut pcm[count.saturating_sub(FADE_SAMPLES)..count]);
            }
        }
        self.gap = count < RAW_SAMPLES;
        if self.gap {
            self.last_rate = 0;
        }
        self.playout_tail = pcm[RAW_SAMPLES - 1];
        (pcm, self.gap)
    }
}

fn fade_out(samples: &mut [f32]) {
    let len = samples.len() as f32;
    for (i, sample) in samples.iter_mut().enumerate() {
        *sample *= 1.0 - (i + 1) as f32 / len;
    }
}

/// 实时与播报切换淡变（10 ms = FADE_SAMPLES）：
/// - Realtime → Broadcast：前 10 ms 从切换当帧的实时采样线性交叉淡化到播报帧；
/// - Broadcast → Realtime：前 10 ms 从静音（holdoff 尾部）线性淡入到实时帧。
fn apply_speaker_fade(
    prev: Speaker,
    state: Speaker,
    mono: &mut [f32; RAW_SAMPLES],
    realtime_tail: &[f32; RAW_SAMPLES],
) {
    match (prev, state) {
        (Speaker::Realtime, Speaker::Broadcast) => {
            for i in 0..FADE_SAMPLES {
                let gain = (i + 1) as f32 / FADE_SAMPLES as f32;
                mono[i] = realtime_tail[i] * (1.0 - gain) + mono[i] * gain;
            }
        }
        (Speaker::Broadcast, Speaker::Realtime) => {
            for (i, sample) in mono.iter_mut().take(FADE_SAMPLES).enumerate() {
                let gain = (i + 1) as f32 / FADE_SAMPLES as f32;
                *sample *= gain;
            }
        }
        _ => {}
    }
}

/// 播报帧推进：切换首帧从当前实时路由取样做交叉淡化，随后播报期间只排空
/// 实时环、重置 RVC 重采样器，并在静音占位缓冲上推进路由状态机（不改播报音量）。
fn step_broadcast(
    prev: Speaker,
    tts_frame: Option<OutputFrame>,
    allow_realtime_tail: bool,
    trunk: &Ring<RawFrame>,
    rvc: &Ring<OutputFrame>,
    shared: &Shared,
    router: &mut Router,
    rvc_resampler: &mut BoundaryResampler,
) -> [f32; RAW_SAMPLES] {
    let mut realtime_tail = [0f32; RAW_SAMPLES];
    if allow_realtime_tail && prev == Speaker::Realtime {
        realtime_tail = match router.route() {
            Route::Direct => {
                drain_rvc_skipped(rvc, shared);
                rvc_resampler.reset();
                trunk
                    .pop(Some(Duration::ZERO))
                    .map_or([0f32; RAW_SAMPLES], |frame| frame.pcm)
            }
            Route::Rvc => {
                let _ = trunk.pop(Some(Duration::ZERO));
                let tail = rvc
                    .pop(Some(Duration::ZERO))
                    .map_or([0f32; RAW_SAMPLES], |frame| {
                        rvc_resampler.render_rvc(Some(&frame)).0
                    });
                drain_rvc_skipped(rvc, shared);
                rvc_resampler.reset();
                tail
            }
        };
        router.apply(&mut realtime_tail);
    } else {
        drain_rvc_skipped(rvc, shared);
        let _ = trunk.pop(Some(Duration::ZERO));
        rvc_resampler.reset();
        let mut dummy = [0f32; RAW_SAMPLES];
        router.apply(&mut dummy);
    }
    let mut mono = match tts_frame {
        Some(frame) => {
            shared.add_tts_frames_played(1);
            frame.pcm
        }
        // holdoff 空窗：补零续流，等待后续播报帧。
        None => [0f32; RAW_SAMPLES],
    };
    apply_speaker_fade(prev, Speaker::Broadcast, &mut mono, &realtime_tail);
    mono
}

/// 实时帧推进：按路由选源并应用路由淡变；刚从播报恢复时跳过等待预算，
fn select_speech(tagged: mozart_core::SpeechFrame, cutoff: u64) -> Option<OutputFrame> {
    (tagged.issued_ns >= cutoff).then_some(tagged.frame)
}

/// 播报刚结束时跳过实时取帧等待。
fn step_realtime(
    prev: Speaker,
    trunk: &Ring<RawFrame>,
    rvc: &Ring<OutputFrame>,
    shared: &Shared,
    router: &mut Router,
    rvc_resampler: &mut BoundaryResampler,
) -> [f32; RAW_SAMPLES] {
    let resumed = prev == Speaker::Broadcast;
    let mut mono = match router.route() {
        Route::Direct => {
            // packed 字段按值整块搬出，不取引用。
            let wait = if resumed { Duration::ZERO } else { REALTIME_FRAME_WAIT };
            let pcm = match trunk.pop(Some(wait)) {
                Some(frame) => frame.pcm,
                // 主干欠载：补零续流。属两时钟漂移吸收，不计为丢弃。
                None => [0f32; RAW_SAMPLES],
            };
            // direct 期间后端输出帧不播、排空并计数（旧 skipped_replies）。
            drain_rvc_skipped(rvc, shared);
            rvc_resampler.reset();
            pcm
        }
        Route::Rvc => {
            // rvc 路由不消费主干；逐帧排空防积压。
            let _ = trunk.pop(Some(Duration::ZERO));
            let wait = if resumed { Duration::ZERO } else { REALTIME_FRAME_WAIT };
            let frame = rvc.pop(Some(wait));
            let (pcm, gap) = rvc_resampler.render_rvc(frame.as_ref());
            if gap {
                shared.add_rvc_playout_gap();
            }
            pcm
        }
    };
    router.apply(&mut mono);
    apply_speaker_fade(prev, Speaker::Realtime, &mut mono, &[0f32; RAW_SAMPLES]);
    mono
}

/// Apply a route before acknowledging a real-time gate. From silence no old
/// source needs fading out, and a restored mute takes effect before any PCM.
fn configure_at_boundary(
    router: &mut Router,
    mute: &mut Mute,
    fade_in: &mut FadeIn,
    previous: PlayoutPolicy,
    request: PlayoutSetRequest,
) -> bool {
    let opening_from_silence = previous == PlayoutPolicy::Silent
        && request.policy != PlayoutPolicy::Silent;
    let resuming_realtime = previous == PlayoutPolicy::BroadcastOnly
        && request.policy == PlayoutPolicy::RealtimeOnly;
    if opening_from_silence || resuming_realtime {
        *router = Router::new(request.route);
        *mute = Mute::settled(request.mute);
        fade_in.trigger();
    } else {
        router.request(request.route);
        mute.request(request.mute);
    }
    request.policy != PlayoutPolicy::RealtimeOnly || router.route() == request.route
}

/// 打开时估算一次 ALSA 播放缓冲中当前写入帧首样本的滞后时长（ms），作为静态兜底。
fn buffer_delay_ms(pcm: &alsa::pcm::PCM) -> u16 {
    pcm.get_params()
        .ok()
        .map(|(buffer, _)| {
            let ahead = (buffer as usize).saturating_sub(RAW_SAMPLES);
            ((ahead * 1000) / RAW_SAMPLE_RATE as usize).min(500) as u16
        })
        .unwrap_or(25)
}

/// 运行时查询 ALSA 播放队列延迟（当前刚写入的 960 样本块首样本距 DAC 播出的剩余时长）。
fn runtime_render_delay_ms(pcm: &alsa::pcm::PCM, fallback_ms: u16) -> u16 {
    pcm.status()
        .ok()
        .and_then(|st| {
            let queued = st.get_delay();
            if queued < 0 {
                return None;
            }
            let ahead = (queued as u64).saturating_sub(RAW_SAMPLES as u64);
            Some(((ahead * 1000) / RAW_SAMPLE_RATE as u64).min(500) as u16)
        })
        .unwrap_or(fallback_ms)
}

fn is_unpaced_null_playback_device(device: &str) -> bool {
    device.trim().eq_ignore_ascii_case("null")
}

#[allow(clippy::too_many_arguments)]
fn install_playback_pcm(
    pcm: &mut Option<alsa::pcm::PCM>,
    probe: &mut Option<crate::aec_probe::Stream>,
    playback_delay_ms: &mut u16,
    is_null_playback: &mut bool,
    target: &str,
    ref_tx: &mut crate::aec::RefSender,
    fade_in: &mut FadeIn,
    shared: &Shared,
    new_pcm: alsa::pcm::PCM,
) {
    if let Some(probe) = probe.as_mut() {
        probe.discontinuity();
    }
    *is_null_playback = is_unpaced_null_playback_device(target);
    *playback_delay_ms = if *is_null_playback {
        0
    } else {
        buffer_delay_ms(&new_pcm)
    };
    *pcm = Some(new_pcm);
    shared.set_playback_active(true);
    shared.refresh_aec_device_delay();
    ref_tx.discontinuity();
    fade_in.trigger();
    shared.clear_startup_open_error_if_ready();
}

/// 播放线程主体。启动阶段若指定播放设备未就绪（`pcm == None`），按 20 ms 节拍继续排空
/// 音频环、响应路线/静音确认与 `PRE_SET_DEVICE` 热切，并按指数退避自动重连当前设备；
/// 运行中遇致命流错误仍返回 `Err`。
#[allow(clippy::too_many_arguments)]
pub fn run(
    mut pcm: Option<alsa::pcm::PCM>,
    trunk: Arc<Ring<RawFrame>>,
    rvc: Arc<Ring<OutputFrame>>,
    tts: Arc<Ring<mozart_core::SpeechFrame>>,
    shared: Arc<Shared>,
    stop: &'static AtomicBool,
    mut probe: Option<crate::aec_probe::Stream>,
    mut ref_tx: crate::aec::RefSender,
) -> Result<(), String> {
    crate::enable_realtime_scheduling("playback", &shared);
    let mut stereo = [0i16; RAW_SAMPLES * 2];
    let mut router = Router::new(Route::Direct);
    let mut mute = Mute::new();
    let mut fade_in = FadeIn::new();
    let mut speaker = SpeakerScheduler::new();
    let mut previous_speaker = Speaker::Realtime;
    let mut previous_policy = PlayoutPolicy::Silent;
    let mut rvc_resampler = BoundaryResampler::new();
    let mut is_null_playback = is_unpaced_null_playback_device(&shared.playback_switch.current());
    let mut playback_delay_ms = if is_null_playback {
        0
    } else {
        pcm.as_ref().map(buffer_delay_ms).unwrap_or(0)
    };
    let mut underruns = 0u64;
    let mut reported = 0u64;
    let mut retry = StandbyRetry::new();
    shared.set_playback_active(pcm.is_some());
    loop {
        let frame_start = Instant::now();
        // This boundary follows the previous ALSA write. Acknowledgement here
        // precedes selection using the installed cutoff.
        if shared.playback_switch.has_pending() {
            let timestamp = probe.is_some();
            shared.playback_switch.apply_pending(
                |target| {
                    alsa_stream::open_and_verify_io(
                        "playback",
                        target,
                        Direction::Playback,
                        timestamp,
                    )
                },
                |target, new_pcm| {
                    install_playback_pcm(
                        &mut pcm,
                        &mut probe,
                        &mut playback_delay_ms,
                        &mut is_null_playback,
                        target,
                        &mut ref_tx,
                        &mut fade_in,
                        &shared,
                        new_pcm,
                    );
                },
            );
        }
        // Read the request before its fields so a new command cannot get a
        // playback ACK based on an older route snapshot.
        let request_id = shared.playback_request.load(Ordering::SeqCst);
        let policy = shared.playout_policy();
        let request = PlayoutSetRequest { policy, route: shared.route_target(), mute: shared.mute_target() };
        if configure_at_boundary(&mut router, &mut mute, &mut fade_in, previous_policy, request) {
            shared.playback_ack.store(request_id, Ordering::SeqCst);
        }
        previous_policy = policy;
        if !matches!(policy, PlayoutPolicy::Legacy | PlayoutPolicy::BroadcastOnly) {
            shared.clear_tts_echo_window();
        }

        // 播报优先：仅播报连续发帧期给微抖动等待，holdoff 空窗期与实时态零等待。
        let tts_allowed = matches!(policy, PlayoutPolicy::Legacy | PlayoutPolicy::BroadcastOnly);
        let wait = if tts_allowed { speaker.poll_wait() } else { Duration::ZERO };
        let tts_frame = tts
            .pop(Some(wait))
            .filter(|_| tts_allowed)
            .and_then(|tagged| select_speech(tagged, shared.speech_cutoff.load(Ordering::SeqCst)));
        let prev = previous_speaker;
        let scheduled = speaker.advance(tts_frame.is_some(), Instant::now());
        let state = match policy {
            PlayoutPolicy::Legacy => scheduled,
            PlayoutPolicy::RealtimeOnly => Speaker::Realtime,
            PlayoutPolicy::BroadcastOnly | PlayoutPolicy::Silent => Speaker::Broadcast,
        };
        if state != prev {
            shared.set_speaker_state(state);
            previous_speaker = state;
        }

        let Some(active_pcm) = pcm.as_ref() else {
            shared.set_playback_active(false);
            shared.clear_tts_echo_window();
            // 无有效播放设备时仅按 20 ms 节拍排空环而不累加 tts_frames_played / rvc_playout_gap 等实播计数。
            let _ = trunk.pop(Some(Duration::ZERO));
            drain_rvc_skipped(&rvc, &shared);
            rvc_resampler.reset();
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if !shared.playback_switch.has_pending() && retry.is_due(Instant::now()) {
                let timestamp = probe.is_some();
                if shared.playback_switch.try_reconnect_standby(
                    |target| {
                        alsa_stream::open_and_verify_io(
                            "playback",
                            target,
                            Direction::Playback,
                            timestamp,
                        )
                    },
                    |target, new_pcm| {
                        install_playback_pcm(
                            &mut pcm,
                            &mut probe,
                            &mut playback_delay_ms,
                            &mut is_null_playback,
                            target,
                            &mut ref_tx,
                            &mut fade_in,
                            &shared,
                            new_pcm,
                        );
                    },
                    |target, err| {
                        retry.record_failure(Instant::now());
                        shared.record_standby_open_error("playback", target, err);
                    },
                ) || shared.playback_switch.has_pending()
                {
                    continue;
                }
            }
            if let Some(remaining) = REALTIME_FRAME_WAIT.checked_sub(frame_start.elapsed()) {
                std::thread::sleep(remaining);
            }
            continue;
        };

        let tts_frame_non_silent = is_tts_frame_audible(tts_allowed, tts_frame.as_ref());
        let mut mono = match state {
            Speaker::Broadcast => step_broadcast(
                prev,
                tts_frame,
                policy == PlayoutPolicy::Legacy,
                &trunk,
                &rvc,
                &shared,
                &mut router,
                &mut rvc_resampler,
            ),
            Speaker::Realtime => {
                step_realtime(prev, &trunk, &rvc, &shared, &mut router, &mut rvc_resampler)
            }
        };

        // 静音淡变与切设备起播淡入作用于当前最终扬声器输出。
        fade_in.apply(&mut mono);
        mute.apply(&mut mono);
        mono_to_s16_stereo(&mono, &mut stereo);

        let io = active_pcm.io_i16().map_err(|err| {
            let message = format!("playback io_i16: {err}");
            shared.set_last_error(&message);
            message
        })?;
        let transfer_res = alsa_stream::transfer(
            active_pcm,
            &io,
            Op::Write,
            &mut stereo,
            RAW_SAMPLES,
            stop,
            shared.playback_switch.pending_flag(),
            &mut underruns,
            probe.as_mut(),
        );
        if underruns > reported {
            reported = underruns;
            ref_tx.discontinuity();
            shared.set_playback_underruns(underruns);
            let message = format!("playback underrun recovered (total {underruns})");
            shared.set_last_error(&message);
            eprintln!("mozart-pre: {message}");
        }
        match transfer_res {
            Ok(()) => {
                shared.add_played(1);
                let aec_on = shared.aec_enabled();
                if aec_on || tts_frame_non_silent {
                    let delay_ms = if is_null_playback {
                        0
                    } else {
                        runtime_render_delay_ms(active_pcm, playback_delay_ms)
                    };
                    let render_at_ns =
                        crate::capture::now_ns() + u64::from(delay_ms) * 1_000_000;
                    let tts_echo_now = update_tts_echo_state(
                        &shared,
                        policy,
                        tts_frame_non_silent,
                        &mono,
                        render_at_ns,
                    );
                    if aec_on {
                        ref_tx.push_timed_broadcast(&mono, delay_ms, render_at_ns, tts_echo_now);
                    }
                }
                if is_null_playback {
                    if let Some(remaining) = REALTIME_FRAME_WAIT.checked_sub(frame_start.elapsed()) {
                        std::thread::sleep(remaining);
                    }
                }
            }
            Err(StreamError::Cancelled) => return Ok(()),
            Err(StreamError::Reopen) => continue,
            Err(StreamError::NoProgress) => {
                let message = "playback: no progress for 1 s".to_string();
                shared.set_last_error(&message);
                return Err(message);
            }
            Err(StreamError::Fatal(message)) => {
                shared.set_last_error(&message);
                return Err(format!("playback: {message}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unpaced_null_playback_device_detected_case_insensitively() {
        assert!(super::is_unpaced_null_playback_device("null"));
        assert!(super::is_unpaced_null_playback_device(" NULL "));
        assert!(!super::is_unpaced_null_playback_device("plughw:CARD=Device,DEV=0"));
        assert!(!super::is_unpaced_null_playback_device("dmix:CARD=Device,DEV=0"));
    }
    #[test]
    fn speech_fence_rejects_delayed_old_frame_and_accepts_new() {
        let frame = || {
            mozart_core::OutputFrame::new_48k(
                mozart_core::FrameMeta {
                    pts_ns: 0,
                    frame_idx: 0,
                    vad_flag: 0,
                    energy_db: 0,
                    conf: 0,
                    segment_id: 0,
                },
                [0.0; mozart_core::OUTPUT_SAMPLES],
            )
        };
        assert!(super::select_speech(
            mozart_core::SpeechFrame {
                issued_ns: 9,
                frame: frame()
            },
            10
        )
        .is_none());
        assert!(super::select_speech(
            mozart_core::SpeechFrame {
                issued_ns: 10,
                frame: frame()
            },
            10
        )
        .is_some());
    }
    use super::*;
    use mozart_core::FrameMeta;

    #[test]
    fn stereo_conversion_copies_mono_to_both_channels() {
        let mono = [0.5f32, -0.25];
        let mut stereo = [0i16; 4];
        mono_to_s16_stereo(&mono, &mut stereo);
        assert_eq!(stereo, [16383, 16383, -8191, -8191]);
    }

    #[test]
    fn stereo_conversion_clamps_full_scale() {
        let mono = [1.0f32, -1.0, 2.0, -2.0];
        let mut stereo = [0i16; 8];
        mono_to_s16_stereo(&mono, &mut stereo);
        assert_eq!(&stereo[..4], &[32767, 32767, -32767, -32767]);
        // 超界样本钳位到满幅，不回绕。
        assert_eq!(&stereo[4..], &[32767, 32767, -32767, -32767]);
    }

    #[test]
    fn roundtrip_capture_playback_matches_legacy_scaling() {
        // 采集 /32768、播放 ×32767：回环幅值有 1/32768 的固定偏差，与旧实现一致。
        let stereo = [16384i16, -16384];
        let mut mono = [0f32; 1];
        crate::capture::fl_to_mono(&stereo, &mut mono);
        let mut back = [0i16; 2];
        mono_to_s16_stereo(&mono, &mut back);
        assert_eq!(back, [16383, 16383]);
    }

    #[test]
    fn frame_wait_matches_frame_period() {
        // 等待预算等于一个契约帧周期（frame.h：960 样本 @ 48 kHz）。
        let frame_ms = RAW_SAMPLES as u64 * 1000 / mozart_core::RAW_SAMPLE_RATE as u64;
        assert_eq!(REALTIME_FRAME_WAIT, Duration::from_millis(frame_ms));
    }

    #[test]
    fn direct_route_drains_rvc_ring_into_skipped_counter() {
        // direct 路由下 AI 环逐帧排空、按帧计数、环归零（旧 skipped_replies）。
        let shared = crate::state::test_shared("cap", "play", "test");
        let rvc = Ring::<OutputFrame>::new(4);
        for idx in 0..3u32 {
            rvc.push(OutputFrame::new_48k(
                FrameMeta {
                    pts_ns: 0,
                    frame_idx: idx,
                    vad_flag: 0,
                    energy_db: 0,
                    conf: 0,
                    segment_id: 0,
                },
                [0.0; mozart_core::OUTPUT_SAMPLES],
            ));
        }
        drain_rvc_skipped(&rvc, &shared);
        assert_eq!(rvc.depth(), 0, "排空后 AI 环不得有陈货");
        let status = shared.status(crate::state::QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 0,
            tts_dropped: 0,
        });
        assert_eq!(status.consumer_drops["rvc.skipped"], 3);

        // 空环再排：计数不增长（无帧不计数）。
        drain_rvc_skipped(&rvc, &shared);
        let status = shared.status(crate::state::QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 0,
            tts_dropped: 0,
        });
        assert_eq!(status.consumer_drops["rvc.skipped"], 3);
    }

    // ---- 扬声器分时调度（纯逻辑，注入时间） ----

    #[test]
    fn speaker_starts_realtime_and_stays_without_tts() {
        let mut scheduler = SpeakerScheduler::new();
        let t0 = Instant::now();
        // 从未播报：空窗不触发 holdoff，恒 Realtime。
        for ms in [0, 100, 300, 1000] {
            assert_eq!(
                scheduler.advance(false, t0 + Duration::from_millis(ms)),
                Speaker::Realtime
            );
        }
    }

    #[test]
    fn tts_frame_enters_broadcast_then_holdoff_expires_to_realtime() {
        let mut scheduler = SpeakerScheduler::new();
        let t0 = Instant::now();
        assert_eq!(scheduler.advance(true, t0), Speaker::Broadcast);
        // 首个空窗帧起算 holdoff（至 t0+200）：窗口内保持 Broadcast。
        assert_eq!(scheduler.advance(false, t0), Speaker::Broadcast);
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(199)),
            Speaker::Broadcast
        );
        // 窗口耗尽恢复 Realtime。
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(200)),
            Speaker::Realtime
        );
        // 恢复后无播报帧保持 Realtime。
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(400)),
            Speaker::Realtime
        );
    }

    #[test]
    fn tts_frame_during_holdoff_resets_window() {
        let mut scheduler = SpeakerScheduler::new();
        let t0 = Instant::now();
        assert_eq!(scheduler.advance(true, t0), Speaker::Broadcast);
        // 空窗 holdoff 从 t0 起算（至 t0+200）。
        assert_eq!(scheduler.advance(false, t0), Speaker::Broadcast);
        // holdoff 内（t0+150）新播报帧重置窗口。
        assert_eq!(
            scheduler.advance(true, t0 + Duration::from_millis(150)),
            Speaker::Broadcast
        );
        // 重置后首个空窗帧（t0+300）重新起算 holdoff（至 t0+500）。
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(300)),
            Speaker::Broadcast
        );
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(499)),
            Speaker::Broadcast
        );
        // 原窗口（t0+200）早已过期，但重置后须到新窗口（t0+500）才恢复。
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(500)),
            Speaker::Realtime
        );
    }

    #[test]
    fn broadcast_holdoff_matches_200ms() {
        assert_eq!(BROADCAST_HOLDOFF, Duration::from_millis(200));
    }

    #[test]
    fn speaker_scheduler_waits_only_during_active_broadcast() {
        let mut scheduler = SpeakerScheduler::new();
        let t0 = Instant::now();
        assert_eq!(scheduler.poll_wait(), Duration::ZERO);

        assert_eq!(scheduler.advance(true, t0), Speaker::Broadcast);
        assert_eq!(scheduler.poll_wait(), PLAYBACK_JITTER_WAIT);

        // 进入 holdoff 空窗后立刻退回零等待，避免空等叠加 ALSA 阻塞写导致 underrun。
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(20)),
            Speaker::Broadcast
        );
        assert_eq!(scheduler.poll_wait(), Duration::ZERO);

        // 恢复发帧后重新开启微抖动等待；holdoff 到期切回 Realtime 后仍为零等待。
        assert_eq!(
            scheduler.advance(true, t0 + Duration::from_millis(40)),
            Speaker::Broadcast
        );
        assert_eq!(scheduler.poll_wait(), PLAYBACK_JITTER_WAIT);
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(60)),
            Speaker::Broadcast
        );
        assert_eq!(
            scheduler.advance(false, t0 + Duration::from_millis(260)),
            Speaker::Realtime
        );
        assert_eq!(scheduler.poll_wait(), Duration::ZERO);
    }

    #[test]
    fn boundary_resampler_handles_40k_and_48k_passthrough() {
        let mut resampler = BoundaryResampler::new();
        let meta = FrameMeta {
            pts_ns: 0,
            frame_idx: 0,
            vad_flag: 1,
            energy_db: 0,
            conf: 0,
            segment_id: 0,
        };
        let mut pcm48 = [0.0f32; OUTPUT_SAMPLES];
        pcm48[0] = 0.25;
        pcm48[959] = -0.5;
        let out48 = resampler.resample_to_48k(&OutputFrame::new_48k(meta, pcm48)).0;
        assert_eq!(out48[0], 0.25);
        assert_eq!(out48[959], -0.5);

        let mut pcm40 = [0.0f32; OUTPUT_SAMPLES];
        for i in 0..800 {
            pcm40[i] = i as f32 / 800.0;
        }
        let out40 = resampler.resample_to_48k(&OutputFrame::new(meta, 40000, 800, pcm40)).0;
        assert_eq!(out40.len(), RAW_SAMPLES);
        assert!(out40.iter().all(|v| v.is_finite()));
        assert!((out40[0] - 0.0).abs() < 1e-5);
        // 群延迟 RESAMPLE_HALF_TAPS 样本（0.4 ms）：末样本对应输入约 799.17 - 16 = 783.17。
        let expected_tail = (959.0 * 5.0 / 6.0 - RESAMPLE_HALF_TAPS as f64) as f32 / 800.0;
        assert!((out40[959] - expected_tail).abs() < 1e-3);
    }

    /// 32k→48k 边界重采样：只取 valid_samples 有效段插值到 960 样本，
    /// 段外陈货不得泄漏；换采样率时重置插值历史，不跨率插值。
    #[test]
    fn boundary_resampler_handles_32k_and_rate_switch() {
        let mut resampler = BoundaryResampler::new();
        let meta = FrameMeta {
            pts_ns: 0,
            frame_idx: 0,
            vad_flag: 1,
            energy_db: 0,
            conf: 0,
            segment_id: 0,
        };
        let mut pcm32 = [0.0f32; OUTPUT_SAMPLES];
        for (i, slot) in pcm32.iter_mut().enumerate().take(640) {
            *slot = i as f32 / 640.0;
        }
        // 有效段之外模拟补零/陈货：不得参与插值。
        for slot in pcm32[640..].iter_mut() {
            *slot = 99.0;
        }
        let out = resampler.resample_to_48k(&OutputFrame::new(meta, 32000, 640, pcm32)).0;
        assert_eq!(out.len(), RAW_SAMPLES);
        assert!(out.iter().all(|v| v.is_finite()));
        assert!(
            out.iter().all(|v| (-1e-3..=1.0 + 1e-3).contains(v)),
            "valid_samples 之外的样本不得泄漏到播放"
        );
        // 稳定斜坡段（避开首端拐角瞬态）须单调递增且满足线性相位群延迟。
        assert!(
            out[40..].windows(2).all(|pair| pair[1] >= pair[0]),
            "稳定斜坡段必须单调不回折"
        );
        assert!(out[0].abs() < 1e-5);
        let expected_mid = (480.0 * 2.0 / 3.0 - RESAMPLE_HALF_TAPS as f64) as f32 / 640.0;
        assert!((out[480] - expected_mid).abs() < 1e-3);
        let expected_tail = (959.0 * 2.0 / 3.0 - RESAMPLE_HALF_TAPS as f64) as f32 / 640.0;
        assert!((out[959] - expected_tail).abs() < 1e-3);

        // 切到 40k：插值历史重置为新率首样本。
        let mut pcm40 = [0.0f32; OUTPUT_SAMPLES];
        for (i, slot) in pcm40.iter_mut().enumerate().take(800) {
            *slot = 0.5 + i as f32 / 1600.0;
        }
        let out40 = resampler.resample_to_48k(&OutputFrame::new(meta, 40000, 800, pcm40)).0;
        assert!(
            (out40[0] - 0.5).abs() < 1e-4,
            "换率首帧必须从新率首样本起插值：got={}",
            out40[0]
        );

        // valid_samples = 0：输出静音并重置历史。
        let silent = resampler.resample_to_48k(&OutputFrame::new(meta, 32000, 0, pcm32)).0;
        assert!(silent.iter().all(|v| *v == 0.0));
    }

    /// 抗镜像与跨帧相位连续性：40 kHz / 32 kHz 高频正弦跨多帧升频至 48 kHz 时，
    /// 通带幅度平直、跨 20 ms 帧边界无跳变，且镜像频率抑制 > 65 dB（线性插值仅 ~15–20 dB）。
    #[test]
    fn boundary_resampler_suppresses_imaging_and_preserves_phase_across_frames() {
        let meta = FrameMeta {
            pts_ns: 0,
            frame_idx: 0,
            vad_flag: 1,
            energy_db: 0,
            conf: 0,
            segment_id: 0,
        };
        let dft_mag = |samples: &[f32], freq_hz: f64, sr: f64| -> f64 {
            let n = samples.len();
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for (k, &s) in samples.iter().enumerate() {
                // Hann 窗压低频谱泄漏，精确测单频与镜像能量比。
                let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * k as f64 / n as f64).cos();
                let ang = 2.0 * std::f64::consts::PI * freq_hz * k as f64 / sr;
                re += s as f64 * w * ang.cos();
                im -= s as f64 * w * ang.sin();
            }
            (re * re + im * im).sqrt() / n as f64
        };

        // 40 kHz 14 kHz 正弦 → 镜像在 40 - 14 = 26 kHz（48 kHz 下折叠到 22 kHz）；
        // 32 kHz 10 kHz 正弦 → 镜像在 32 - 10 = 22 kHz。
        for (rate, valid, tone_hz, image_hz) in [
            (40_000u32, 800usize, 14_000.0f64, 22_000.0f64),
            (32_000u32, 640usize, 10_000.0f64, 22_000.0f64),
        ] {
            let mut resampler = BoundaryResampler::new();
            let mut out = Vec::with_capacity(RAW_SAMPLES * 6);
            for frame_idx in 0..6 {
                let mut pcm = [0.0f32; OUTPUT_SAMPLES];
                for (i, slot) in pcm.iter_mut().enumerate().take(valid) {
                    let t = (frame_idx * valid + i) as f64 / rate as f64;
                    *slot = (2.0 * std::f64::consts::PI * tone_hz * t).sin() as f32;
                }
                let (rendered, count) =
                    resampler.resample_to_48k(&OutputFrame::new(meta, rate, valid as u32, pcm));
                assert_eq!(count, RAW_SAMPLES);
                out.extend_from_slice(&rendered);
            }
            // 跳过首帧瞬态，检验后 5 帧（跨 4 个 20 ms 帧边界）的相位误差与镜像抑制。
            let steady = &out[RAW_SAMPLES..];
            let delay_s = RESAMPLE_HALF_TAPS as f64 / rate as f64;
            let mut max_err = 0.0f64;
            for (k, &got) in steady.iter().enumerate() {
                let t = (RAW_SAMPLES + k) as f64 / RAW_SAMPLE_RATE as f64 - delay_s;
                let want = (2.0 * std::f64::consts::PI * tone_hz * t).sin();
                max_err = max_err.max((got as f64 - want).abs());
            }
            assert!(
                max_err < 2e-3,
                "rate={rate} 跨帧重建误差过大：max_err={max_err:.6}"
            );
            let fund = dft_mag(steady, tone_hz, RAW_SAMPLE_RATE as f64);
            let img = dft_mag(steady, image_hz, RAW_SAMPLE_RATE as f64);
            let rejection_db = 20.0 * (fund / img.max(1e-12)).log10();
            assert!(
                rejection_db > 65.0,
                "rate={rate} 镜像抑制不足：{rejection_db:.1} dB（需 > 65 dB）"
            );
        }
    }

    #[test]
    fn speaker_fade_crossfades_into_broadcast_and_fades_back() {
        // Realtime → Broadcast：前 480 样本从实时尾部线性过渡到播报帧，后 480 保持纯播报。
        let tail = [1.0f32; RAW_SAMPLES];
        let mut mono = [-1.0f32; RAW_SAMPLES];
        apply_speaker_fade(Speaker::Realtime, Speaker::Broadcast, &mut mono, &tail);
        let expected_first = 1.0 * (1.0 - 1.0 / FADE_SAMPLES as f32) + (-1.0) / FADE_SAMPLES as f32;
        assert!((mono[0] - expected_first).abs() < 1e-5);
        assert!((mono[FADE_SAMPLES / 2 - 1]).abs() < 1e-5);
        assert_eq!(mono[FADE_SAMPLES - 1], -1.0);
        assert_eq!(mono[RAW_SAMPLES - 1], -1.0);

        // Broadcast → Realtime：前 480 样本从 0 线性淡入到 1，后 480 保持满幅。
        let mut back = [0.8f32; RAW_SAMPLES];
        apply_speaker_fade(Speaker::Broadcast, Speaker::Realtime, &mut back, &tail);
        assert!((back[0] - 0.8 / FADE_SAMPLES as f32).abs() < 1e-6);
        assert_eq!(back[FADE_SAMPLES - 1], 0.8);
        assert_eq!(back[RAW_SAMPLES - 1], 0.8);
    }

    #[test]
    fn entering_realtime_from_silent_or_broadcast_does_not_open_the_old_route() {
        for previous in [PlayoutPolicy::Silent, PlayoutPolicy::BroadcastOnly] {
            let mut router = Router::new(Route::Direct);
            let mut mute = Mute::new();
            let mut fade = FadeIn::new();
            assert!(configure_at_boundary(&mut router, &mut mute, &mut fade, previous,
                PlayoutSetRequest { policy: PlayoutPolicy::RealtimeOnly, route: Route::Rvc, mute: true }));
            assert_eq!(router.route(), Route::Rvc);
            let mut pcm = [0.8; RAW_SAMPLES];
            mute.apply(&mut pcm);
            assert!(pcm.iter().all(|&sample| sample == 0.0));
        }
    }

    #[test]
    fn realtime_gate_waits_for_an_audible_old_route_to_fade() {
        let mut router = Router::new(Route::Direct);
        let mut mute = Mute::new();
        let mut fade = FadeIn::new();
        let request = PlayoutSetRequest { policy: PlayoutPolicy::RealtimeOnly, route: Route::Rvc, mute: false };
        assert!(!configure_at_boundary(&mut router, &mut mute, &mut fade, PlayoutPolicy::RealtimeOnly, request));
        let mut pcm = [0.8; RAW_SAMPLES];
        router.apply(&mut pcm);
        assert_eq!(pcm[RAW_SAMPLES - 1], 0.0);
        assert!(configure_at_boundary(&mut router, &mut mute, &mut fade, PlayoutPolicy::RealtimeOnly, request));
        assert_eq!(router.route(), Route::Rvc);
    }

    #[test]
    fn rvc_playout_fades_over_missing_and_resumed_frames() {
        let mut rvc = BoundaryResampler::new();
        let meta = FrameMeta { pts_ns: 0, frame_idx: 0, vad_flag: 1, energy_db: 0, conf: 0, segment_id: 0 };
        let full = OutputFrame::new_48k(meta, [0.75; OUTPUT_SAMPLES]);
        assert!(!rvc.render_rvc(Some(&full)).1);
        let zero_valid = OutputFrame::new(meta, RAW_SAMPLE_RATE, 0, [0.8; OUTPUT_SAMPLES]);
        let (gap, short) = rvc.render_rvc(Some(&zero_valid));
        assert!(short);
        assert!(gap[0] > 0.74);
        assert_eq!(gap[FADE_SAMPLES - 1], 0.0);
        assert!(gap.windows(2).all(|w| (w[1] - w[0]).abs() < 0.002));
        let (still_missing, short) = rvc.render_rvc(None);
        assert!(short && still_missing.iter().all(|&sample| sample == 0.0));
        let (resumed, short) = rvc.render_rvc(Some(&full));
        assert!(!short);
        assert!(resumed[0] < 0.002);
        assert_eq!(resumed[FADE_SAMPLES - 1], 0.75);
        assert!(resumed.windows(2).all(|w| (w[1] - w[0]).abs() < 0.002));

        let short = OutputFrame::new(meta, 40000, 600, [0.75; OUTPUT_SAMPLES]);
        let (partial, gap) = rvc.render_rvc(Some(&short));
        assert!(gap);
        assert!((partial[0] - 0.75).abs() < 1e-5);
        assert!(partial[718] > 0.0);
        assert!(partial[719..].iter().all(|&sample| sample == 0.0));

        let short_48k = OutputFrame::new(meta, RAW_SAMPLE_RATE, 100, [0.75; OUTPUT_SAMPLES]);
        let (raw, count) = rvc.resample_to_48k(&short_48k);
        assert_eq!(count, 100);
        assert_eq!(raw[99], 0.75);
        assert!(raw[100..].iter().all(|&sample| sample == 0.0));
    }

    #[test]
    fn exclusive_playout_has_no_microphone_tail_or_gap_audio() {
        let shared = crate::state::test_shared("cap", "play", "startup");
        let trunk = Ring::<RawFrame>::new(4);
        let rvc = Ring::<OutputFrame>::new(4);
        let mut router = Router::new(Route::Direct);
        let mut resampler = BoundaryResampler::new();
        let meta = FrameMeta { pts_ns: 0, frame_idx: 0, vad_flag: 1, energy_db: 0, conf: 0, segment_id: 0 };
        trunk.push(RawFrame { meta, pcm: [0.8; RAW_SAMPLES] });
        let gap = step_broadcast(Speaker::Realtime, None, false, &trunk, &rvc, &shared, &mut router, &mut resampler);
        assert!(gap.iter().all(|&sample| sample == 0.0));
        trunk.push(RawFrame { meta, pcm: [0.8; RAW_SAMPLES] });
        let voiced = step_broadcast(Speaker::Broadcast, Some(OutputFrame::new_48k(meta, [0.25; OUTPUT_SAMPLES])), false,
            &trunk, &rvc, &shared, &mut router, &mut resampler);
        assert!(voiced.iter().all(|&sample| sample == 0.25));
        assert!(trunk.pop(Some(Duration::ZERO)).is_none());
    }

    #[test]
    fn broadcast_isolates_router_fade_and_resets_resampler() {
        let shared = crate::state::test_shared("cap", "play", "startup");
        let trunk = Ring::<RawFrame>::new(4);
        let rvc = Ring::<OutputFrame>::new(4);
        let mut router = Router::new(Route::Direct);
        let mut resampler = BoundaryResampler::new();
        let meta = FrameMeta {
            pts_ns: 0,
            frame_idx: 0,
            vad_flag: 1,
            energy_db: 0,
            conf: 0,
            segment_id: 0,
        };
        // 预先让 resampler 处于 40 kHz 历史（last_rate != 0）。
        let _ =
            resampler.resample_to_48k(&OutputFrame::new(meta, 40000, 800, [0.9; OUTPUT_SAMPLES]));
        assert_eq!(resampler.last_rate, 40000);

        // 在播报期切路由（Direct → Rvc）：router 状态机在后台完成切换，
        // 播报帧不受路由淡变削弱，且 resampler 历史被重置。
        router.request(Route::Rvc);
        let out1 = step_broadcast(
            Speaker::Broadcast,
            Some(OutputFrame::new_48k(meta, [0.5; OUTPUT_SAMPLES])),
            true,
            &trunk,
            &rvc,
            &shared,
            &mut router,
            &mut resampler,
        );
        assert!(out1.iter().all(|&v| v == 0.5), "播报帧不得被路由淡变衰减");
        assert_eq!(resampler.last_rate, 0, "播报期须重置 RVC 重采样器历史");

        let out2 = step_broadcast(
            Speaker::Broadcast,
            Some(OutputFrame::new_48k(meta, [0.5; OUTPUT_SAMPLES])),
            true,
            &trunk,
            &rvc,
            &shared,
            &mut router,
            &mut resampler,
        );
        assert!(out2.iter().all(|&v| v == 0.5));
        assert_eq!(router.route(), Route::Rvc, "路由状态机须在后台完成切换");
    }

    #[test]
    fn rvc_route_waits_past_4ms_jitter_without_playout_gap() {
        let shared = crate::state::test_shared("cap", "play", "startup");
        let trunk = Ring::<RawFrame>::new(4);
        let rvc = Arc::new(Ring::<OutputFrame>::new(4));
        let mut router = Router::new(Route::Rvc);
        let mut resampler = BoundaryResampler::new();
        let meta = FrameMeta {
            pts_ns: 0,
            frame_idx: 1,
            vad_flag: 1,
            energy_db: 0,
            conf: 0,
            segment_id: 0,
        };
        let rvc_tx = Arc::clone(&rvc);
        let producer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            rvc_tx.push(OutputFrame::new_48k(meta, [0.35; OUTPUT_SAMPLES]));
        });

        let out = step_realtime(
            Speaker::Realtime,
            &trunk,
            &rvc,
            &shared,
            &mut router,
            &mut resampler,
        );
        producer.join().unwrap();

        let status = shared.status(crate::state::QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 0,
            tts_dropped: 0,
        });
        assert_eq!(
            status.rvc_playout_gap_frames, 0,
            "10 ms 抖动不得超过实时变声等待预算"
        );
        assert!(out.iter().all(|&sample| (sample - 0.35).abs() < 1e-6));
    }

    #[test]
    fn active_tts_window_separates_broadcast_silence_tail_and_realtime_only() {
        let shared = crate::state::test_shared("cap", "play", "startup");
        let meta = FrameMeta {
            pts_ns: 0,
            frame_idx: 0,
            vad_flag: 1,
            energy_db: 0,
            conf: 0,
            segment_id: 0,
        };
        let now_ns = 10_000_000_000u64;

        // 1. BroadcastOnly silence: speaker_state can be Broadcast, but tts_playing_active MUST be false.
        shared.set_playout_policy(PlayoutPolicy::BroadcastOnly);
        shared.set_speaker_state(Speaker::Broadcast);
        assert_eq!(
            shared.status(crate::state::QueueReadout::default()).speaker_state,
            "broadcast"
        );
        assert!(!is_tts_frame_audible(true, None));
        assert!(!shared.is_tts_playing_active(now_ns));

        // 2. Zero-valid or zero-PCM TTS frame does not activate echo window.
        let mut zero_valid = OutputFrame::new_48k(meta, [0.25; OUTPUT_SAMPLES]);
        zero_valid.valid_samples = 0;
        assert!(!is_tts_frame_audible(true, Some(&zero_valid)));
        let zero_pcm = OutputFrame::new_48k(meta, [0.0; OUTPUT_SAMPLES]);
        assert!(!is_tts_frame_audible(true, Some(&zero_pcm)));

        // 3. Muted post-fade mono does not activate echo window.
        let active_tts = OutputFrame::new_48k(meta, [0.20; OUTPUT_SAMPLES]);
        assert!(is_tts_frame_audible(true, Some(&active_tts)));
        assert!(!update_tts_echo_state(
            &shared,
            PlayoutPolicy::BroadcastOnly,
            true,
            &[0.0; RAW_SAMPLES],
            now_ns,
        ));
        assert!(!shared.is_tts_playing_active(now_ns));

        // 4. Non-silent Broadcast TTS activates window through render_at_ns + 300 ms, then expires at +301 ms.
        assert!(update_tts_echo_state(
            &shared,
            PlayoutPolicy::BroadcastOnly,
            true,
            &[0.20; RAW_SAMPLES],
            now_ns,
        ));
        assert!(shared.is_tts_playing_active(now_ns));
        assert!(shared.is_tts_playing_active(now_ns + TTS_ACOUSTIC_TAIL_NS));
        assert!(!shared.is_tts_playing_active(now_ns + TTS_ACOUSTIC_TAIL_NS + 1_000_000));

        // 5. Switching to RealtimeOnly (rvc) clears and suppresses active TTS window immediately.
        shared.set_playout_policy(PlayoutPolicy::RealtimeOnly);
        assert!(!update_tts_echo_state(
            &shared,
            PlayoutPolicy::RealtimeOnly,
            true,
            &[0.20; RAW_SAMPLES],
            now_ns,
        ));
        assert!(!shared.is_tts_playing_active(now_ns));

        // Even switching back to BroadcastOnly does not revive a cleared window until fresh TTS arrives.
        shared.set_playout_policy(PlayoutPolicy::BroadcastOnly);
        assert!(!shared.is_tts_playing_active(now_ns));
    }
}
