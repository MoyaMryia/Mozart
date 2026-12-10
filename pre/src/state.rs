//! 引擎共享状态：命令目标与计数全部走原子，控制线程写、音频线程只读；
//! `last_error` 用互斥锁保护，只在降级事件写入，不跨任何 I/O 持有。

use mozart_core::config::{PreConsumerConfig, PreDspConfig};
use mozart_core::ctl;
use mozart_core::ctl::schema::{PlayoutPolicy, PreMicMixerStatus, PreStatus, Route};
use mozart_core::denoise::{backend_infos, enhance_required_error, DenoiseBackend};
#[cfg(test)]
use mozart_core::denoise::DenoiseMode;
use std::collections::BTreeMap;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

const SWITCH_POLL: Duration = Duration::from_millis(20);
/// 待机设备自动重连退避：覆盖 USB 音频闪断/重枚举窗口，长期缺外设时回落到低频探测。
const STANDBY_RETRY_INITIAL: Duration = Duration::from_millis(500);
const STANDBY_RETRY_MAX: Duration = Duration::from_secs(5);
const DSP_SWITCH_MASK: u64 = 0xF;
const DENOISE_BACKEND_SHIFT: u32 = 4;
const DENOISE_BACKEND_MASK: u64 = 0xFF << DENOISE_BACKEND_SHIFT;
const DENOISE_EPOCH_SHIFT: u32 = 12;

fn decode_backend(value: u64) -> DenoiseBackend {
    DenoiseBackend::from_u8(((value & DENOISE_BACKEND_MASK) >> DENOISE_BACKEND_SHIFT) as u8)
        .unwrap_or_default()
}

struct SwitchRequest {
    target: String,
    reply: mpsc::Sender<Result<String, String>>,
}

struct DeviceSwitchInner {
    current: String,
    /// 当前是否已实际持有打开的 ALSA 句柄；启动打开失败待机时为 false，
    /// 允许后续对同设备名发起 PRE_SET_DEVICE 重试打开。
    active: bool,
    locked_reason: Option<String>,
    request: Option<SwitchRequest>,
}

/// 音频设备热切换槽（采集/播放各持一槽）：
/// 音频线程稳态热路径只读 `pending` 原子，不加锁；只有收到切换命令时才短暂拿锁取目标，
/// 并在锁外执行 ALSA open，避免阻塞 GetStatus 与其他命令。
pub struct DeviceSwitchSlot {
    pending: AtomicBool,
    request_lock: Mutex<()>,
    inner: Mutex<DeviceSwitchInner>,
}

impl DeviceSwitchSlot {
    pub fn new(initial: String) -> Self {
        Self {
            pending: AtomicBool::new(false),
            request_lock: Mutex::new(()),
            inner: Mutex::new(DeviceSwitchInner {
                current: initial,
                active: true,
                locked_reason: None,
                request: None,
            }),
        }
    }

    pub fn mark_standby(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active = false;
    }

    pub fn is_active(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
    }

    pub fn lock(&self, reason: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .locked_reason = Some(reason.to_string());
    }

    pub fn current(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .current
            .clone()
    }

    pub fn pending_flag(&self) -> &AtomicBool {
        &self.pending
    }

    pub fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    /// 控制线程发起热切换并等待音频线程在循环边界完成；返回旧设备名或拒绝原因。
    pub fn request_switch(
        &self,
        target: &str,
        timeout: Duration,
        stop: &AtomicBool,
    ) -> Result<String, (String, String)> {
        let _guard = self
            .request_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if stop.load(Ordering::Relaxed) {
            return Err((
                ctl::CODE_BUSY.to_string(),
                "pre is shutting down".to_string(),
            ));
        }
        let rx = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(reason) = &inner.locked_reason {
                return Err((ctl::CODE_INVALID_ARGUMENT.to_string(), reason.clone()));
            }
            if inner.active && inner.current == target {
                return Ok(inner.current.clone());
            }
            let (tx, rx) = mpsc::channel();
            inner.request = Some(SwitchRequest {
                target: target.to_string(),
                reply: tx,
            });
            self.pending.store(true, Ordering::Release);
            rx
        };
        let deadline = Instant::now() + timeout;
        loop {
            if stop.load(Ordering::Relaxed) {
                self.clear_pending();
                return Err((
                    ctl::CODE_BUSY.to_string(),
                    "pre is shutting down".to_string(),
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.clear_pending();
                return Err((
                    ctl::CODE_NOT_READY.to_string(),
                    "audio device switch timed out".to_string(),
                ));
            }
            match rx.recv_timeout(remaining.min(SWITCH_POLL)) {
                Ok(Ok(previous)) => return Ok(previous),
                Ok(Err(message)) => {
                    return Err((ctl::CODE_INVALID_ARGUMENT.to_string(), message));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.clear_pending();
                    return Err((
                        ctl::CODE_NOT_READY.to_string(),
                        "audio thread stopped during device switch".to_string(),
                    ));
                }
            }
        }
    }

    fn clear_pending(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.request = None;
        self.pending.store(false, Ordering::Release);
    }

    /// 音频线程在循环边界调用：取走待切目标，锁外打开新设备；成功才替换当前设备与句柄。
    pub fn apply_pending<S>(
        &self,
        opener: impl FnOnce(&str) -> Result<S, String>,
        on_success: impl FnOnce(&str, S),
    ) {
        let req = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let req = inner.request.take();
            self.pending.store(false, Ordering::Release);
            req
        };
        let Some(req) = req else {
            return;
        };
        match opener(&req.target) {
            Ok(stream) => {
                let prev = {
                    let mut inner = self
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    inner.active = true;
                    std::mem::replace(&mut inner.current, req.target.clone())
                };
                on_success(&req.target, stream);
                let _ = req.reply.send(Ok(prev));
            }
            Err(err) => {
                let _ = req.reply.send(Err(err));
            }
        }
    }

    /// 待机态自动重试打开当前设备；锁外执行 ALSA open，若期间收到显式 `PRE_SET_DEVICE`
    /// 则放弃本次自动句柄并让位，避免与控制面热切竞态。
    pub fn try_reconnect_standby<S>(
        &self,
        opener: impl FnOnce(&str) -> Result<S, String>,
        on_success: impl FnOnce(&str, S),
        on_error: impl FnOnce(&str, &str),
    ) -> bool {
        let target = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.request.is_some() {
                return false;
            }
            inner.current.clone()
        };
        let stream = match opener(&target) {
            Ok(stream) => stream,
            Err(err) => {
                on_error(&target, &err);
                return false;
            }
        };
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.request.is_some() {
                drop(inner);
                drop(stream);
                return false;
            }
            inner.active = true;
        }
        on_success(&target, stream);
        true
    }
}

/// 音频线程本地持有的待机重试节拍器：按指数退避触发，时间经参数注入以便单测。
pub struct StandbyRetry {
    delay: Duration,
    next_attempt: Option<Instant>,
}

impl Default for StandbyRetry {
    fn default() -> Self {
        Self::new()
    }
}

impl StandbyRetry {
    pub fn new() -> Self {
        Self {
            delay: STANDBY_RETRY_INITIAL,
            next_attempt: None,
        }
    }

    /// 首次进入待机按初值排队，到期返回 `true`；不在此处推进退避，避免打开阻塞或让位时误算。
    pub fn is_due(&mut self, now: Instant) -> bool {
        match self.next_attempt {
            None => {
                self.next_attempt = Some(now + self.delay);
                false
            }
            Some(deadline) => now >= deadline,
        }
    }

    /// 本次打开失败后调用：从结束时刻起按加倍间隔（封顶上限）安排下次重试。
    pub fn record_failure(&mut self, now: Instant) {
        self.delay = (self.delay * 2).min(STANDBY_RETRY_MAX);
        self.next_attempt = Some(now + self.delay);
    }
}

/// 版本号，Hello 与 GetStatus 一致上报。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn route_code(route: Route) -> u8 {
    match route {
        Route::Direct => 0,
        Route::Rvc => 1,
    }
}

fn route_from_code(code: u8) -> Route {
    match code {
        0 => Route::Direct,
        1 => Route::Rvc,
        // 写入只经 route_code，编码封闭。
        _ => unreachable!("route encoding is closed over 0..=1"),
    }
}

/// 扬声器分时状态（SPEC-05 播报投递）：实时与播报共用扬声器，播报优先，
/// 播报空窗 holdoff 后恢复实时。播放线程写、控制线程只读。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speaker {
    Realtime,
    Broadcast,
}

fn speaker_code(speaker: Speaker) -> u8 {
    match speaker {
        Speaker::Realtime => 0,
        Speaker::Broadcast => 1,
    }
}

fn speaker_from_code(code: u8) -> Speaker {
    match code {
        0 => Speaker::Realtime,
        1 => Speaker::Broadcast,
        // 写入只经 speaker_code，编码封闭。
        _ => unreachable!("speaker encoding is closed over 0..=1"),
    }
}

fn speaker_name(speaker: Speaker) -> &'static str {
    match speaker {
        Speaker::Realtime => "realtime",
        Speaker::Broadcast => "broadcast",
    }
}

/// 状态快照需要的队列读数；控制线程组装 status 时传入。
#[derive(Default)]
pub struct QueueReadout {
    /// 采集 → DSP 环深度（帧）。
    pub depth: u64,
    /// 采集环与主干环满丢最旧的合计（帧）。
    pub dropped: u64,
    /// AI 接收环满丢最旧（帧）。
    pub rvc_dropped: u64,
    /// 播报接收环满丢最旧（帧）。
    pub tts_dropped: u64,
}

/// 消费者运行时槽位（SPEC-02 分发配置化）：声明启动时固定，发送丢弃
/// 计数由处理线程发布绝对值。一个消费者一个 socket，计数互相独立。
pub struct Consumer {
    /// 消费者名：GetStatus consumer_drops 的键。
    pub name: String,
    /// 是否受文件接管影响：true 按 rvc_ai_active 门控发送（rvc 语义），
    /// false 恒发（asr 语义）。
    pub file_mode_affected: bool,
    send_dropped: AtomicU64,
}

impl Consumer {
    fn from_config(config: PreConsumerConfig) -> Self {
        Self {
            name: config.name,
            file_mode_affected: config.file_mode_affected,
            send_dropped: AtomicU64::new(0),
        }
    }

    /// 发布输入帧发送丢弃的累计绝对值（处理线程调用）。
    pub fn set_send_dropped(&self, total: u64) {
        self.send_dropped.store(total, Ordering::Relaxed);
    }
}

/// DSP 级开关目标（[pre.dsp] 基线 / SetDsp 运行时命令）。打包为一个字节
/// 原子发布：四个开关作为一致快照生效，处理线程逐帧读、变化时应用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DspSwitches {
    pub denoise: bool,
    pub gate: bool,
    pub agc: bool,
    pub limiter: bool,
}

impl DspSwitches {
    pub fn from_config(dsp: &PreDspConfig) -> Self {
        Self {
            denoise: dsp.denoise,
            gate: dsp.gate,
            agc: dsp.agc,
            limiter: dsp.limiter,
        }
    }

    fn code(self) -> u8 {
        u8::from(self.denoise)
            | (u8::from(self.gate) << 1)
            | (u8::from(self.agc) << 2)
            | (u8::from(self.limiter) << 3)
    }

    fn from_code(code: u8) -> Self {
        Self {
            denoise: code & 1 != 0,
            gate: code & 2 != 0,
            agc: code & 4 != 0,
            limiter: code & 8 != 0,
        }
    }
}

#[derive(Clone, Copy)]
pub enum OutputBinding {
    Released,
    Binding,
    Bound,
}

pub struct Shared {
    pub speech_cutoff: AtomicU64,
    pub playback_request: AtomicU64,
    pub playback_ack: AtomicU64,
    playout_policy: AtomicU8,
    route_target: AtomicU8,
    mute_target: AtomicBool,
    /// 文件接管状态（SPEC-03 状态门控交接）：控制线程写，处理线程与
    /// rvc 接收线程只读。true 时 rvc AI 发送暂停、output_socket 释放给 daemon。
    file_gate: AtomicU64,
    in_flight: AtomicUsize,
    /// daemon 权威断言标志（SPEC-04 单一权威）：启动为 false，rvc AI 支路
    /// （发 input_socket + 绑 output_socket）静默，等 daemon 首个 PRE_SET_FILE_MODE
    /// 断言才激活。控制线程写，处理线程与 rvc 接收线程只读。pre 不单边 reclaim。

    /// 输出 socket 交接握手：rvc 接收线程解绑后置 true、重绑后清 false；
    /// 控制线程在 PRE_SET_FILE_MODE{active:true} 应答前等它置位。
    output_binding: AtomicU8,
    frames_captured: AtomicU64,
    frames_played: AtomicU64,
    /// 消费者列表（启动时按配置固定）：每个消费者一个输入发送丢弃计数槽，
    /// 处理线程发布绝对值，控制线程组装 status 时读取。
    consumers: Vec<Consumer>,
    /// DSP 级开关与降噪后端目标（位 0..3 为四级开关，位 4..11 为降噪后端，位 12..63 为 epoch）。
    dsp_target: AtomicU64,
    /// 采集设备切换或溢出代次：触发处理线程重置降噪与 AEC 会话。
    capture_epoch: AtomicU64,
    /// 大幅采集增益跳变代次：仅触发 AEC 重新适应，不重置降噪底噪。
    aec_gain_epoch: AtomicU64,
    /// 播放设备当前是否处于活跃打开状态（非缺设备待机）。
    playback_active: AtomicBool,
    pub enhancement: Option<std::sync::Arc<crate::denoise::ulunas::UlunasWorker>>,
    /// 在线 AEC 开关与遥测（控制线程读写开关，处理线程维护遥测）。
    aec_enabled: AtomicBool,
    aec: std::sync::Arc<crate::aec::AecTelemetry>,
    /// 播报主动播放期（含 300 ms 声学尾音）到期单调时钟时刻（ns）；0 表示非播报期。
    /// 与 `speaker_state`（UI/分时状态）独立，仅用于门控 Broadcast 播报期残余回声抑制。
    tts_echo_until_ns: AtomicU64,
    /// `[pre.aec]` 策略及经设备类型解析的硬件延时（启动与 `PRE_SET_DEVICE` 时更新，热路径只读原子）。
    aec_acoustic_delay_override: AtomicI32,
    aec_closed_loop_delay: AtomicBool,
    aec_convergence_guard: AtomicBool,
    aec_capture_is_file: AtomicBool,
    /// 位 0..15 为 `hw_delay_ms`，位 16 为 `is_physical_audio`，单原子打包避免热切换撕裂。
    aec_device_delay_packed: AtomicU32,
    /// 软件采集前级数字增益（dB，f32::to_bits；控制线程写，处理线程只读）。
    capture_gain_bits: AtomicU32,
    /// 上次触发 AEC 重置（或初始基线）时的软件增益（dB，仅控制路径读写）。
    aec_gain_anchor_bits: AtomicU32,
    /// 当前采集卡 ALSA Mixer 控制入口与快照（单锁附带代次防并发撕裂；绝不进实时音频循环）。
    capture_mixer: Mutex<CaptureMixerState>,
    /// AI 输出帧坏包丢弃，接收线程发布绝对值。
    ai_recv_dropped: AtomicU64,
    /// TTS 播报帧坏包丢弃，接收线程发布绝对值。
    tts_recv_dropped: AtomicU64,
    /// 输出帧尺寸不符计数（新旧进程混跑），接收线程发布绝对值；
    /// 控制线程首次见到非零时记录原因，实时线程只写原子。
    ai_recv_size_mismatch: AtomicU64,
    tts_recv_size_mismatch: AtomicU64,
    /// direct 路由期间丢弃的 rvc 输出帧（旧 skipped_replies），播放线程累加。
    ai_skipped: AtomicU64,
    /// 扬声器分时状态，播放线程在帧边界写、控制线程只读。
    speaker_state: AtomicU8,
    /// 播报帧播放累计，播放线程累加。
    tts_frames_played: AtomicU64,
    rvc_playout_gap_frames: AtomicU64,
    playback_underruns: AtomicU64,
    last_error: Mutex<Option<String>>,
    pub capture_switch: DeviceSwitchSlot,
    pub playback_switch: DeviceSwitchSlot,
    /// 进程启动号：每次启动随机生成，GetStatus 上报供 daemon 识别重启。
    startup_id: String,
}

pub struct SendPermit<'a>(&'a Shared);

impl Drop for SendPermit<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct CaptureMixerState {
    generation: u64,
    ctl: Option<(String, String)>,
    status: PreMicMixerStatus,
    aec_anchor: Option<(Option<u8>, Option<bool>)>,
}

impl Shared {
    pub fn new(
        capture_device: String,
        playback_device: String,
        startup_id: String,
        consumers: Vec<PreConsumerConfig>,
        dsp: DspSwitches,
    ) -> Self {
        Self {
            speech_cutoff: AtomicU64::new(0),
            playback_request: AtomicU64::new(0),
            playback_ack: AtomicU64::new(0),
            playout_policy: AtomicU8::new(PlayoutPolicy::Legacy as u8),
            route_target: AtomicU8::new(route_code(Route::Direct)),
            mute_target: AtomicBool::new(false),
            file_gate: AtomicU64::new(0),
            in_flight: AtomicUsize::new(0),
            output_binding: AtomicU8::new(OutputBinding::Released as u8),
            frames_captured: AtomicU64::new(0),
            frames_played: AtomicU64::new(0),
            consumers: consumers.into_iter().map(Consumer::from_config).collect(),
            dsp_target: AtomicU64::new(
                u64::from(dsp.code())
                    | (u64::from(DenoiseBackend::default().to_u8()) << DENOISE_BACKEND_SHIFT),
            ),
            capture_epoch: AtomicU64::new(0),
            aec_gain_epoch: AtomicU64::new(0),
            playback_active: AtomicBool::new(true),
            enhancement: None,
            aec_enabled: AtomicBool::new(false),
            aec: std::sync::Arc::new(crate::aec::AecTelemetry::new(
                crate::aec::default_backend_name(),
            )),
            tts_echo_until_ns: AtomicU64::new(0),
            aec_acoustic_delay_override: AtomicI32::new(-1),
            aec_closed_loop_delay: AtomicBool::new(true),
            aec_convergence_guard: AtomicBool::new(true),
            aec_capture_is_file: AtomicBool::new(false),
            aec_device_delay_packed: AtomicU32::new(0),
            capture_gain_bits: AtomicU32::new(0.0f32.to_bits()),
            aec_gain_anchor_bits: AtomicU32::new(0.0f32.to_bits()),
            capture_mixer: Mutex::new(CaptureMixerState::default()),
            ai_recv_dropped: AtomicU64::new(0),
            tts_recv_dropped: AtomicU64::new(0),
            ai_recv_size_mismatch: AtomicU64::new(0),
            tts_recv_size_mismatch: AtomicU64::new(0),
            ai_skipped: AtomicU64::new(0),
            speaker_state: AtomicU8::new(speaker_code(Speaker::Realtime)),
            tts_frames_played: AtomicU64::new(0),
            rvc_playout_gap_frames: AtomicU64::new(0),
            playback_underruns: AtomicU64::new(0),
            last_error: Mutex::new(None),
            capture_switch: DeviceSwitchSlot::new(capture_device),
            playback_switch: DeviceSwitchSlot::new(playback_device),
            startup_id,
        }
    }

    /// 命令目标路由；播放线程在帧边界读入状态机。
    pub fn route_target(&self) -> Route {
        route_from_code(self.route_target.load(Ordering::Relaxed))
    }

    pub fn set_route_target(&self, route: Route) {
        self.route_target
            .store(route_code(route), Ordering::Relaxed);
    }

    pub fn mute_target(&self) -> bool {
        self.mute_target.load(Ordering::Relaxed)
    }

    pub fn set_mute_target(&self, mute: bool) {
        self.mute_target.store(mute, Ordering::Relaxed);
    }

    /// 文件接管状态；处理线程据此门控 rvc AI 发送，接收线程据此交接绑定。
    pub fn file_mode(&self) -> bool {
        self.file_gate.load(Ordering::SeqCst) & 1 != 0
    }

    pub fn set_file_mode(&self, active: bool) {
        self.update_file_gate(1, active);
    }

    /// daemon 是否已权威断言模式；启动为 false，首个 PRE_SET_FILE_MODE 置 true。
    pub fn mode_asserted(&self) -> bool {
        self.file_gate.load(Ordering::SeqCst) & 2 != 0
    }

    pub fn set_mode_asserted(&self, asserted: bool) {
        self.update_file_gate(2, asserted);
    }

    /// rvc AI 支路是否活跃（SPEC-04 单一权威不变量）：仅当 daemon 已断言
    /// 且非文件接管时为 true。处理线程据此门控发送、接收线程据此门控绑定。
    /// 读取一致门控，热路径不分配不阻塞。asr 支路与主干直出不受此门控。
    pub fn rvc_ai_active(&self) -> bool {
        self.file_gate.load(Ordering::SeqCst) & 3 == 2
    }

    fn update_file_gate(&self, bit: u64, enabled: bool) {
        self.file_gate
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                if (old & bit != 0) == enabled {
                    None
                } else {
                    Some(((old + 4) & !bit) | if enabled { bit } else { 0 })
                }
            })
            .ok();
    }

    #[cfg(test)]
    pub fn file_generation(&self) -> u64 {
        self.file_gate.load(Ordering::SeqCst) >> 2
    }

    /// 采集侧一次读取许可与代次，避免交接期间将旧许可标为新代次。
    pub fn file_snapshot(&self) -> (bool, u64) {
        let gate = self.file_gate.load(Ordering::SeqCst);
        (gate & 3 == 2, gate >> 2)
    }

    /// 先登记再复核；关闭门控后控制线程等待已获许可的发送退出。
    pub fn begin_ai_send(&self, source_generation: u64) -> Option<SendPermit<'_>> {
        let expected = (source_generation << 2) | 2;
        if self.file_gate.load(Ordering::SeqCst) != expected {
            return None;
        }
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let permit = SendPermit(self);
        if self.file_gate.load(Ordering::SeqCst) != expected {
            return None;
        }
        Some(permit)
    }

    pub fn sends_idle(&self) -> bool {
        self.in_flight.load(Ordering::SeqCst) == 0
    }

    pub fn set_playout_policy(&self, policy: PlayoutPolicy) {
        self.playout_policy.store(policy as u8, Ordering::SeqCst);
    }

    pub fn playout_policy(&self) -> PlayoutPolicy {
        match self.playout_policy.load(Ordering::SeqCst) {
            p if p == PlayoutPolicy::RealtimeOnly as u8 => PlayoutPolicy::RealtimeOnly,
            p if p == PlayoutPolicy::BroadcastOnly as u8 => PlayoutPolicy::BroadcastOnly,
            p if p == PlayoutPolicy::Silent as u8 => PlayoutPolicy::Silent,
            _ => PlayoutPolicy::Legacy,
        }
    }

    pub fn output_released(&self) -> bool {
        self.output_binding.load(Ordering::SeqCst) == OutputBinding::Released as u8
    }

    pub fn output_bound(&self) -> bool {
        self.output_binding.load(Ordering::SeqCst) == OutputBinding::Bound as u8
    }

    pub fn set_output_binding(&self, binding: OutputBinding) {
        self.output_binding.store(binding as u8, Ordering::SeqCst);
    }

    pub fn add_captured(&self, frames: u64) {
        self.frames_captured.fetch_add(frames, Ordering::Relaxed);
    }

    pub fn add_played(&self, frames: u64) {
        self.frames_played.fetch_add(frames, Ordering::Relaxed);
    }

    /// 消费者列表（启动时固定）：处理线程按索引读文件接管语义、发布
    /// 发送丢弃计数；控制线程读名字与计数组装 status。
    pub fn consumers(&self) -> &[Consumer] {
        &self.consumers
    }

    /// DSP 级开关目标；处理线程逐帧读，与已应用值比较，变化时应用。
    #[cfg(test)]
    pub fn dsp_target(&self) -> DspSwitches {
        self.dsp_snapshot().0
    }

    /// SetDsp 命令目标：控制线程写，处理线程在一帧内应用，保留当前选中的降噪后端。
    pub fn set_dsp_target(&self, dsp: DspSwitches) {
        self.dsp_target
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                let denoise_changed = (old & 1) != u64::from(dsp.denoise);
                let epoch = (old >> DENOISE_EPOCH_SHIFT) + u64::from(denoise_changed);
                let backend_bits = old & DENOISE_BACKEND_MASK;
                Some(
                    (epoch << DENOISE_EPOCH_SHIFT)
                        | backend_bits
                        | u64::from(dsp.code()),
                )
            })
            .unwrap();
    }

    /// 运行时设置降噪开关与/或后端（`PRE_SET_DENOISE` 控制面外部入口校验）。
    pub fn set_denoise_target(
        &self,
        enabled: Option<bool>,
        backend: Option<DenoiseBackend>,
    ) -> Result<(bool, DenoiseBackend), String> {
        if let Some(target_backend) = backend {
            if target_backend.requires_enhance() && self.enhancement.is_none() {
                return Err(enhance_required_error(target_backend));
            }
        }
        let mut result = (false, DenoiseBackend::default());
        self.dsp_target
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                let old_switches = DspSwitches::from_code((old & DSP_SWITCH_MASK) as u8);
                let old_backend = decode_backend(old);
                let mut new_switches = old_switches;
                if let Some(on) = enabled {
                    new_switches.denoise = on;
                }
                let new_backend = backend.unwrap_or(old_backend);
                result = (new_switches.denoise, new_backend);
                let changed =
                    new_switches.denoise != old_switches.denoise || new_backend != old_backend;
                let epoch = (old >> DENOISE_EPOCH_SHIFT) + u64::from(changed);
                Some(
                    (epoch << DENOISE_EPOCH_SHIFT)
                        | (u64::from(new_backend.to_u8()) << DENOISE_BACKEND_SHIFT)
                        | u64::from(new_switches.code()),
                )
            })
            .unwrap();
        Ok(result)
    }

    /// 启动期设置已校验的初始降噪后端，不递増 epoch、不重复校验。
    pub fn init_denoise_backend(&self, backend: DenoiseBackend) {
        self.dsp_target
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                Some(
                    (old & !DENOISE_BACKEND_MASK)
                        | (u64::from(backend.to_u8()) << DENOISE_BACKEND_SHIFT),
                )
            })
            .unwrap();
    }

    pub fn full_dsp_snapshot(&self) -> (DspSwitches, DenoiseBackend, u64) {
        let value = self.dsp_target.load(Ordering::Acquire);
        let switches = DspSwitches::from_code((value & DSP_SWITCH_MASK) as u8);
        (switches, decode_backend(value), value >> DENOISE_EPOCH_SHIFT)
    }

    /// 开关与 epoch 同一原子快照，避免快速关开漏掉会话重置。
    pub fn dsp_snapshot(&self) -> (DspSwitches, u64) {
        let (switches, _, epoch) = self.full_dsp_snapshot();
        (switches, epoch)
    }

    #[cfg(test)]
    pub fn denoise_snapshot(&self) -> (DenoiseMode, u64) {
        let (switches, backend, epoch) = self.full_dsp_snapshot();
        (DenoiseMode::from_parts(switches.denoise, backend), epoch)
    }

    pub fn aec_enabled(&self) -> bool {
        self.aec_enabled.load(Ordering::Acquire)
    }

    pub fn set_aec_enabled(&self, enabled: bool) {
        self.aec_enabled.store(enabled, Ordering::Release);
    }

    pub fn init_aec_config(
        &self,
        cfg: &mozart_core::config::PreAecConfig,
        is_file: bool,
    ) {
        self.aec_acoustic_delay_override.store(
            cfg.acoustic_delay_ms.map(i32::from).unwrap_or(-1),
            Ordering::Release,
        );
        self.aec_closed_loop_delay
            .store(cfg.closed_loop_delay, Ordering::Release);
        self.aec_convergence_guard
            .store(cfg.convergence_guard, Ordering::Release);
        self.aec_capture_is_file.store(is_file, Ordering::Release);
        self.refresh_aec_device_delay();
    }

    pub fn refresh_aec_device_delay(&self) {
        let ovr = self.aec_acoustic_delay_override.load(Ordering::Acquire);
        let cfg = mozart_core::config::PreAecConfig {
            enabled: self.aec_enabled(),
            acoustic_delay_ms: (ovr >= 0).then_some(ovr as u16),
            closed_loop_delay: self.aec_closed_loop_delay.load(Ordering::Acquire),
            convergence_guard: self.aec_convergence_guard.load(Ordering::Acquire),
        };
        let capture_dev = self.capture_switch.current();
        let playback_dev = self.playback_switch.current();
        let is_file = self.aec_capture_is_file.load(Ordering::Acquire);
        let (hw_delay_ms, is_physical) = crate::aec::resolve_initial_hw_delay_ms(
            &cfg,
            &capture_dev,
            &playback_dev,
            is_file,
        );
        let packed = u32::from(hw_delay_ms) | (u32::from(is_physical) << 16);
        self.aec_device_delay_packed
            .store(packed, Ordering::Release);
    }

    pub fn aec_device_delay(&self) -> (u16, bool) {
        let packed = self.aec_device_delay_packed.load(Ordering::Acquire);
        ((packed & 0xFFFF) as u16, ((packed >> 16) & 1) != 0)
    }

    #[cfg(test)]
    pub fn aec_hw_delay_ms(&self) -> u16 {
        self.aec_device_delay().0
    }

    #[cfg(test)]
    pub fn aec_is_physical_audio(&self) -> bool {
        self.aec_device_delay().1
    }

    pub fn aec_policy(&self) -> crate::aec::AecPolicy {
        let (initial_hw_delay_ms, _) = self.aec_device_delay();
        crate::aec::AecPolicy {
            initial_hw_delay_ms,
            closed_loop_delay: self.aec_closed_loop_delay.load(Ordering::Acquire),
            convergence_guard: self.aec_convergence_guard.load(Ordering::Acquire),
        }
    }

    pub fn record_tts_echo_until(&self, until_ns: u64) {
        self.tts_echo_until_ns.fetch_max(until_ns, Ordering::Release);
    }

    pub fn clear_tts_echo_window(&self) {
        self.tts_echo_until_ns.store(0, Ordering::Release);
    }

    pub fn is_tts_playing_active(&self, now_ns: u64) -> bool {
        if matches!(
            self.playout_policy(),
            PlayoutPolicy::RealtimeOnly | PlayoutPolicy::Silent
        ) || !self.is_playback_active()
        {
            return false;
        }
        let until = self.tts_echo_until_ns.load(Ordering::Acquire);
        until != 0 && now_ns <= until
    }

    pub fn capture_gain_db(&self) -> f32 {
        f32::from_bits(self.capture_gain_bits.load(Ordering::Acquire))
    }

    pub fn set_capture_gain_db(&self, db: f32) {
        let bits = db.to_bits();
        self.capture_gain_bits.store(bits, Ordering::Release);
        self.aec_gain_anchor_bits.store(bits, Ordering::Release);
    }

    pub fn apply_capture_gain_db(&self, db: f32) {
        let bits = db.to_bits();
        let anchor = f32::from_bits(self.aec_gain_anchor_bits.load(Ordering::Acquire));
        self.capture_gain_bits.store(bits, Ordering::Release);
        if (db - anchor).abs() >= 6.0 {
            self.aec_gain_anchor_bits.store(bits, Ordering::Release);
            self.bump_aec_gain_epoch();
        }
    }

    pub fn refresh_capture_mixer(&self, pcm: Option<&alsa::pcm::PCM>, device: &str) {
        let ctl = crate::mixer::card_ctl_from_device(pcm, device);
        let snap = crate::mixer::probe_detailed(
            ctl.as_ref().map(|(c, _)| c.as_str()),
            ctl.as_ref().map(|(_, l)| l.as_str()),
        );
        self.apply_capture_mixer_refresh(ctl, snap, device);
    }

    pub(crate) fn apply_capture_mixer_refresh(
        &self,
        ctl: Option<(String, String)>,
        snap: crate::mixer::ProbeSnapshot,
        device: &str,
    ) -> MixerRefreshOutcome {
        let (prev_initialized, prev_status, unexpected_change, should_bump) = {
            let mut guard = self
                .capture_mixer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prev_initialized = guard.generation != 0;
            let prev_ctl = guard.ctl.clone();
            let prev_status = guard.status.clone();
            let prev_anchor = guard.aec_anchor;

            guard.generation = guard.generation.wrapping_add(1).max(1);
            guard.ctl = ctl.clone();
            guard.status = snap.status.clone();

            let prev_ctl_id = prev_ctl.as_ref().map(|(c, _)| c.as_str());
            let new_ctl_id = ctl.as_ref().map(|(c, _)| c.as_str());
            let same_card = prev_initialized
                && prev_status.supported
                && snap.status.supported
                && prev_ctl_id.is_some()
                && prev_ctl_id == new_ctl_id;

            let (unexpected_change, should_bump) = if same_card {
                let changed = prev_status.volume_percent != snap.status.volume_percent
                    || prev_status.agc_enabled != snap.status.agc_enabled;
                let anchor = prev_anchor
                    .unwrap_or((prev_status.volume_percent, prev_status.agc_enabled));
                let bump = mixer_anchor_changed(anchor, &snap.status);
                if bump || prev_anchor.is_none() {
                    guard.aec_anchor =
                        Some((snap.status.volume_percent, snap.status.agc_enabled));
                }
                (changed, bump)
            } else {
                guard.aec_anchor = Some((snap.status.volume_percent, snap.status.agc_enabled));
                (false, false)
            };

            (prev_initialized, prev_status, unexpected_change, should_bump)
        };

        let ctl_str = ctl.as_ref().map(|(c, _)| c.as_str());
        let summary = crate::mixer::format_mixer_summary(ctl_str, &snap);
        if snap.status.supported {
            if !prev_initialized {
                eprintln!("mozart-pre: capture mixer startup ({summary})");
                if snap.status.volume_percent == Some(100) {
                    eprintln!(
                        "mozart-pre: note hardware capture volume is at 100% ceiling on {} ({device}); check WirePlumber/ALSA baseline if unintended",
                        ctl_str.unwrap_or(device),
                    );
                }
            } else {
                eprintln!("mozart-pre: capture mixer reopen ({summary})");
                if unexpected_change {
                    eprintln!(
                        "mozart-pre: WARNING capture mixer changed unexpectedly on {}: volume {:?} -> {:?}, agc {:?} -> {:?}{}",
                        ctl_str.unwrap_or(device),
                        prev_status.volume_percent,
                        snap.status.volume_percent,
                        prev_status.agc_enabled,
                        snap.status.agc_enabled,
                        if should_bump { " (resetting AEC)" } else { "" },
                    );
                }
            }
        } else if let Some(err) = &snap.status.error {
            eprintln!("mozart-pre: capture mixer unavailable ({device}): {err}");
        }

        if should_bump {
            self.bump_aec_gain_epoch();
        }
        MixerRefreshOutcome {
            unexpected_change,
            bumped_aec_epoch: should_bump,
        }
    }

    pub fn begin_capture_mixer_apply(&self) -> Option<(u64, String, String)> {
        let guard = self
            .capture_mixer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .ctl
            .as_ref()
            .map(|(ctl, label)| (guard.generation, ctl.clone(), label.clone()))
    }

    pub fn finish_capture_mixer_apply(
        &self,
        generation: u64,
        status: PreMicMixerStatus,
    ) -> PreMicMixerStatus {
        let (out, log_info, should_bump) = {
            let mut guard = self
                .capture_mixer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut should_bump = false;
            let mut log_info = None;
            if guard.generation == generation {
                let prev = guard.status.clone();
                let ctl_name = guard.ctl.as_ref().map(|(c, _)| c.clone());
                guard.status = status;
                let anchor = guard
                    .aec_anchor
                    .unwrap_or((guard.status.volume_percent, guard.status.agc_enabled));
                if mixer_anchor_changed(anchor, &guard.status) {
                    guard.aec_anchor =
                        Some((guard.status.volume_percent, guard.status.agc_enabled));
                    should_bump = true;
                }
                log_info = Some((ctl_name, prev, guard.status.clone()));
            }
            (guard.status.clone(), log_info, should_bump)
        };
        if let Some((ctl_name, prev, next)) = log_info {
            let ctl_str = ctl_name.as_deref().unwrap_or("unknown");
            let fmt_vol = |s: &PreMicMixerStatus| match (s.volume_percent, s.gain_db) {
                (Some(p), Some(db)) => format!("{p}% ({db:+.2} dB)"),
                (Some(p), None) => format!("{p}%"),
                _ => "n/a".to_string(),
            };
            eprintln!(
                "mozart-pre: capture mixer updated via control on {ctl_str}: {} -> {}, agc {:?} -> {:?}{}",
                fmt_vol(&prev),
                fmt_vol(&next),
                prev.agc_enabled,
                next.agc_enabled,
                if should_bump { " (resetting AEC)" } else { "" },
            );
        }
        if should_bump {
            self.bump_aec_gain_epoch();
        }
        out
    }

    /// 控制线程低频轮询当前物理采集卡硬件混音器是否被外部进程（如 WirePlumber/amixer）篡改。
    /// 锁外执行 ALSA probe，提交时校验 `generation` 防止覆盖并发更新。
    pub fn check_capture_mixer_drift(&self) -> bool {
        let target = {
            let guard = self
                .capture_mixer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .ctl
                .as_ref()
                .map(|(ctl, label)| (guard.generation, ctl.clone(), label.clone()))
        };
        let Some((generation, ctl, label)) = target else {
            return false;
        };
        let snap = crate::mixer::probe_detailed(Some(&ctl), Some(&label));
        self.apply_capture_mixer_drift(generation, &ctl, snap)
    }

    pub(crate) fn apply_capture_mixer_drift(
        &self,
        generation: u64,
        ctl: &str,
        snap: crate::mixer::ProbeSnapshot,
    ) -> bool {
        if !snap.status.supported {
            return false;
        }
        let drift = {
            let mut guard = self
                .capture_mixer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.generation != generation {
                return false;
            }
            let changed = guard.status.volume_percent != snap.status.volume_percent
                || guard.status.agc_enabled != snap.status.agc_enabled;
            if !changed {
                return false;
            }
            let prev = guard.status.clone();
            guard.status = snap.status.clone();
            let anchor = guard
                .aec_anchor
                .unwrap_or((guard.status.volume_percent, guard.status.agc_enabled));
            let should_bump = mixer_anchor_changed(anchor, &guard.status);
            if should_bump {
                guard.aec_anchor =
                    Some((guard.status.volume_percent, guard.status.agc_enabled));
            }
            Some((prev, should_bump))
        };
        let Some((prev, should_bump)) = drift else {
            return false;
        };
        let summary = crate::mixer::format_mixer_summary(Some(ctl), &snap);
        eprintln!(
            "mozart-pre: WARNING external capture mixer drift on {ctl}: volume {:?} -> {:?}, agc {:?} -> {:?} ({summary}){}",
            prev.volume_percent,
            snap.status.volume_percent,
            prev.agc_enabled,
            snap.status.agc_enabled,
            if should_bump { " (resetting AEC)" } else { "" },
        );
        if should_bump {
            self.bump_aec_gain_epoch();
        }
        true
    }

    pub fn mic_mixer_status(&self) -> PreMicMixerStatus {
        self.capture_mixer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .status
            .clone()
    }

    pub fn aec_telemetry(&self) -> std::sync::Arc<crate::aec::AecTelemetry> {
        self.aec.clone()
    }

    pub fn denoise_epoch(&self) -> u64 {
        self.dsp_snapshot().1.wrapping_add(self.capture_epoch())
    }

    pub fn capture_epoch(&self) -> u64 {
        self.capture_epoch.load(Ordering::Acquire)
    }

    pub fn bump_capture_epoch(&self) -> u64 {
        self.capture_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn aec_gain_epoch(&self) -> u64 {
        self.aec_gain_epoch.load(Ordering::Acquire)
    }

    pub fn bump_aec_gain_epoch(&self) -> u64 {
        self.aec_gain_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn is_playback_active(&self) -> bool {
        self.playback_active.load(Ordering::Acquire)
    }

    pub fn set_playback_active(&self, active: bool) {
        self.playback_active.store(active, Ordering::Release);
    }

    pub fn configure_enhancement(
        &mut self,
        config: &mozart_core::config::EnhanceConfig,
        run_dir: &std::path::Path,
    ) {
        self.enhancement = Some(std::sync::Arc::new(
            crate::denoise::ulunas::UlunasWorker::new(config, run_dir),
        ));
        self.init_denoise_backend(DenoiseBackend::Ulunas);
    }

    /// 发布 AI 输出帧坏包丢弃的累计绝对值（接收线程调用）。
    pub fn set_ai_recv_dropped(&self, total: u64) {
        self.ai_recv_dropped.store(total, Ordering::Relaxed);
    }

    /// 发布 TTS 播报帧坏包丢弃的累计绝对值（接收线程调用）。
    pub fn set_tts_recv_dropped(&self, total: u64) {
        self.tts_recv_dropped.store(total, Ordering::Relaxed);
    }

    /// 发布输出帧尺寸不符的累计绝对值（接收线程调用，只写原子）。
    pub fn set_ai_recv_size_mismatch(&self, total: u64) {
        self.ai_recv_size_mismatch.store(total, Ordering::Relaxed);
    }

    pub fn set_tts_recv_size_mismatch(&self, total: u64) {
        self.tts_recv_size_mismatch.store(total, Ordering::Relaxed);
    }

    /// 尺寸不符计数（控制线程读，首次非零时记录混跑原因）。
    pub fn ai_recv_size_mismatch(&self) -> u64 {
        self.ai_recv_size_mismatch.load(Ordering::Relaxed)
    }

    pub fn tts_recv_size_mismatch(&self) -> u64 {
        self.tts_recv_size_mismatch.load(Ordering::Relaxed)
    }

    /// direct 路由期间丢弃的 rvc 输出帧计数（播放线程调用）。
    pub fn add_ai_skipped(&self, frames: u64) {
        self.ai_skipped.fetch_add(frames, Ordering::Relaxed);
    }

    /// 扬声器分时状态；播放线程在帧边界写，控制线程只读。
    pub fn speaker_state(&self) -> Speaker {
        speaker_from_code(self.speaker_state.load(Ordering::Relaxed))
    }

    pub fn set_speaker_state(&self, speaker: Speaker) {
        self.speaker_state
            .store(speaker_code(speaker), Ordering::Relaxed);
    }

    /// 播报帧播放计数（播放线程调用）。
    pub fn add_rvc_playout_gap(&self) {
        self.rvc_playout_gap_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_playback_underruns(&self, underruns: u64) {
        self.playback_underruns.store(underruns, Ordering::Relaxed);
    }

    pub fn add_tts_frames_played(&self, frames: u64) {
        self.tts_frames_played.fetch_add(frames, Ordering::Relaxed);
    }

    /// 记录最近降级原因（AGENTS：降级可经状态接口查询）。
    /// 只在降级路径调用：错误分支允许分配，稳态热路径不触碰。
    pub fn set_last_error(&self, message: &str) {
        *self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(message.to_string());
    }

    /// 记录待机自动重连失败原因：相同报错保留既有 `last_error`（不冲掉双侧启动告警也不刷屏），
    /// 仅在错误原因变化或原告警已被其他事件覆盖时刷新 `last_error` 并输出一条日志。
    pub fn record_standby_open_error(&self, role: &str, target: &str, err: &str) {
        let formatted = format!("{role} open ({target}): {err}");
        let mut slot = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.as_deref().is_some_and(|cur| cur.contains(&formatted)) {
            return;
        }
        eprintln!("mozart-pre: {formatted}");
        *slot = Some(formatted);
    }

    /// 采集与播放双侧均已活跃时，清理启动阶段留下的 `playback/capture open (...)` 待机告警。
    pub fn clear_startup_open_error_if_ready(&self) {
        if !(self.capture_switch.is_active() && self.playback_switch.is_active()) {
            return;
        }
        let mut slot = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot
            .as_deref()
            .is_some_and(|msg| msg.starts_with("playback open (") || msg.starts_with("capture open ("))
        {
            *slot = None;
        }
    }

    /// 组装 GetStatus 快照：只读原子与队列读数，不阻塞音频线程。
    pub fn status(&self, queue: QueueReadout) -> PreStatus {
        // consumer_drops 口径（SPEC-02 / SPEC-05）：键随配置消费者列表动态
        // 生成，每个消费者报告输入发送丢弃（含未建链期）。名为 "rvc" 的
        // 消费者额外聚合输出链路：
        // - "rvc"：AI 链路异常丢弃 = 输入发送丢弃 + 输出坏包丢弃 + 接收环满；
        // - "rvc.skipped"：direct 路由期间丢弃的输出帧（旧 skipped_replies，
        //   设计内丢弃，恒发链路在 direct 下必然增长）；
        // - "tts"：播报链路固定键 = 播报帧坏包丢弃 + 播报接收环满。
        let mut consumer_drops = BTreeMap::new();
        for consumer in &self.consumers {
            let mut dropped = consumer.send_dropped.load(Ordering::Relaxed);
            if consumer.name == "rvc" {
                dropped += self.ai_recv_dropped.load(Ordering::Relaxed) + queue.rvc_dropped;
                consumer_drops.insert(
                    "rvc.skipped".to_string(),
                    self.ai_skipped.load(Ordering::Relaxed),
                );
            }
            consumer_drops.insert(consumer.name.clone(), dropped);
        }
        consumer_drops.insert(
            "tts".to_string(),
            self.tts_recv_dropped.load(Ordering::Relaxed) + queue.tts_dropped,
        );
        let (dsp, backend, _) = self.full_dsp_snapshot();
        PreStatus {
            playout_policy: self.playout_policy(),
            state: "running".to_string(),
            denoise_backend: backend.as_str().to_string(),
            denoise_backends: backend_infos(self.enhancement.is_some()),
            enhancement: self
                .enhancement
                .as_ref()
                .map(|enhance| enhance.status(dsp.denoise && backend.requires_enhance())),
            aec: Some(self.aec.status(self.aec_enabled())),
            dsp: Some(PreDspConfig {
                denoise: dsp.denoise,
                backend: None,
                gate: dsp.gate,
                agc: dsp.agc,
                limiter: dsp.limiter,
            }),
            capture_gain_db: self.capture_gain_db(),
            mic_mixer: Some(self.mic_mixer_status()),
            // 路由与静音上报命令目标；淡变在 20 ms 内完成，属执行细节。
            route: self.route_target(),
            mute: self.mute_target(),
            capture_device: self.capture_switch.current(),
            playback_device: self.playback_switch.current(),
            capture_active: self.capture_switch.is_active(),
            playback_active: self.playback_switch.is_active(),
            frames_captured: self.frames_captured.load(Ordering::Relaxed),
            frames_played: self.frames_played.load(Ordering::Relaxed),
            frames_dropped: queue.dropped,
            queue_depth: queue.depth,
            consumer_drops,
            speaker_state: speaker_name(self.speaker_state()).to_string(),
            tts_frames_played: self.tts_frames_played.load(Ordering::Relaxed),
            rvc_playout_gap_frames: self.rvc_playout_gap_frames.load(Ordering::Relaxed),
            playback_underruns: self.playback_underruns.load(Ordering::Relaxed),
            file_mode: self.file_mode(),
            mode_asserted: self.mode_asserted(),
            startup_id: self.startup_id.clone(),
            last_error: self
                .last_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            version: VERSION.to_string(),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MixerRefreshOutcome {
    pub unexpected_change: bool,
    pub bumped_aec_epoch: bool,
}

fn mixer_anchor_changed(anchor: (Option<u8>, Option<bool>), next: &PreMicMixerStatus) -> bool {
    let vol_jumped = match (anchor.0, next.volume_percent) {
        (Some(a), Some(b)) => a.abs_diff(b) >= 15,
        _ => false,
    };
    let agc_toggled = anchor.1 != next.agc_enabled;
    vol_jumped || agc_toggled
}

/// 测试便利构造：默认消费者列表（rvc+asr）与默认 DSP 开关。
/// 默认列表的唯一定义源是 Config::pre_consumers，此处不重复定义。
#[cfg(test)]
pub(crate) fn test_shared(capture: &str, playback: &str, startup: &str) -> Shared {
    use mozart_core::config::Config;
    Shared::new(
        capture.to_string(),
        playback.to_string(),
        startup.to_string(),
        Config::default().pre_consumers(),
        DspSwitches::from_config(&PreDspConfig::default()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_code_roundtrip_is_closed() {
        for route in [Route::Direct, Route::Rvc] {
            assert_eq!(route_from_code(route_code(route)), route);
        }
    }

    #[test]
    fn speaker_code_roundtrip_is_closed() {
        for speaker in [Speaker::Realtime, Speaker::Broadcast] {
            assert_eq!(speaker_from_code(speaker_code(speaker)), speaker);
        }
    }

    #[test]
    fn status_reports_speaker_state_and_tts_frames() {
        let shared = test_shared("cap", "play", "startup");
        // 默认实时、零播报帧。
        let status = shared.status(QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 0,
            tts_dropped: 0,
        });
        assert_eq!(status.speaker_state, "realtime");
        assert_eq!(status.tts_frames_played, 0);

        shared.set_speaker_state(Speaker::Broadcast);
        shared.add_tts_frames_played(5);
        let status = shared.status(QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 0,
            tts_dropped: 0,
        });
        assert_eq!(status.speaker_state, "broadcast");
        assert_eq!(status.tts_frames_played, 5);
        assert_eq!(shared.speaker_state(), Speaker::Broadcast);
    }

    #[test]
    fn status_reports_targets_and_counters() {
        let shared = test_shared("cap", "play", "startup");
        shared.set_route_target(Route::Rvc);
        shared.set_mute_target(true);
        shared.add_captured(3);
        shared.add_played(2);
        shared.set_last_error("boom");
        let status = shared.status(QueueReadout {
            depth: 5,
            dropped: 7,
            rvc_dropped: 11,
            tts_dropped: 0,
        });
        assert_eq!(status.route, Route::Rvc);
        assert!(status.mute);
        assert_eq!(status.state, "running");
        assert_eq!(status.capture_device, "cap");
        assert_eq!(status.playback_device, "play");
        assert_eq!(status.frames_captured, 3);
        assert_eq!(status.frames_played, 2);
        assert_eq!(status.frames_dropped, 7);
        assert_eq!(status.queue_depth, 5);
        assert_eq!(status.last_error.as_deref(), Some("boom"));
        assert_eq!(status.version, VERSION);
    }

    /// 启动门控不变量（SPEC-04 单一权威）：未断言时 rvc AI 支路静默；
    /// daemon 断言实时态后激活；文件接管断言后释放；startup_id 随快照上报。
    #[test]
    fn rvc_ai_active_gated_by_assertion_and_file_mode() {
        let shared = test_shared("cap", "play", "boot-1");
        let readout = QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 0,
            tts_dropped: 0,
        };
        // 启动：未断言，AI 支路静默（即便 file_mode=false）。
        assert!(!shared.mode_asserted());
        assert!(!shared.rvc_ai_active(), "未断言不得激活 rvc AI 支路");
        let status = shared.status(readout);
        assert!(!status.mode_asserted);
        assert_eq!(status.startup_id, "boot-1");

        // daemon 断言实时态（active:false）：激活。
        shared.set_mode_asserted(true);
        shared.set_file_mode(false);
        assert!(shared.rvc_ai_active(), "断言实时态后必须激活");

        // 文件接管断言（active:true）：释放，但 mode_asserted 仍为 true。
        shared.set_file_mode(true);
        assert!(!shared.rvc_ai_active(), "文件接管期间必须释放");
        assert!(shared.mode_asserted());

        // 交还：恢复激活。
        shared.set_file_mode(false);
        assert!(shared.rvc_ai_active());
    }

    #[test]
    fn consumer_drops_aggregate_rvc_path_and_skipped_replies() {
        // 口径（SPEC-02 / SPEC-05）："rvc" = 发送丢弃 + 坏包丢弃 + 接收环满（异常）；
        // "rvc.skipped" = direct 路由丢弃的输出帧（设计内，旧 skipped_replies）；
        // "asr" = 识别支路输入发送丢弃；"tts" = 播报坏包丢弃 + 播报接收环满。
        let shared = test_shared("cap", "play", "startup");
        shared.consumers()[0].set_send_dropped(2);
        shared.set_ai_recv_dropped(3);
        shared.add_ai_skipped(4);
        shared.consumers()[1].set_send_dropped(6);
        shared.set_tts_recv_dropped(7);
        let status = shared.status(QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 5,
            tts_dropped: 8,
        });
        assert_eq!(status.consumer_drops["rvc"], 10, "2+3+5 三源合计");
        assert_eq!(status.consumer_drops["rvc.skipped"], 4);
        assert_eq!(status.consumer_drops["asr"], 6);
        assert_eq!(status.consumer_drops["tts"], 15, "7+8 坏包与环满合计");

        // 默认零值：默认列表的四个键恒存在，daemon 可稳定解析。
        let status = test_shared("c", "p", "startup").status(QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 0,
            tts_dropped: 0,
        });
        assert_eq!(
            status.consumer_drops,
            BTreeMap::from([
                ("rvc".to_string(), 0),
                ("rvc.skipped".to_string(), 0),
                ("asr".to_string(), 0),
                ("tts".to_string(), 0),
            ])
        );
    }

    #[test]
    fn consumer_drops_follow_configured_list() {
        // 键随配置列表动态生成：自定义消费者出现在快照，未配置的不出现；
        // "rvc" 口径（聚合输出链路 + rvc.skipped）只跟随名为 rvc 的消费者。
        let consumers = vec![
            PreConsumerConfig {
                name: "rvc".to_string(),
                socket: "rvc-in.sock".to_string(),
                file_mode_affected: true,
            },
            PreConsumerConfig {
                name: "extra".to_string(),
                socket: "extra-in.sock".to_string(),
                file_mode_affected: false,
            },
        ];
        let shared = Shared::new(
            "cap".to_string(),
            "play".to_string(),
            "startup".to_string(),
            consumers,
            DspSwitches::from_config(&PreDspConfig::default()),
        );
        shared.consumers()[1].set_send_dropped(9);
        shared.set_ai_recv_dropped(1);
        let status = shared.status(QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 2,
            tts_dropped: 0,
        });
        assert_eq!(
            status.consumer_drops,
            BTreeMap::from([
                ("rvc".to_string(), 3),
                ("rvc.skipped".to_string(), 0),
                ("extra".to_string(), 9),
                ("tts".to_string(), 0),
            ]),
            "自定义列表：无 asr 键，extra 独立计数"
        );

        // 空列表：只剩播报链路固定键。
        let empty = Shared::new(
            "cap".to_string(),
            "play".to_string(),
            "startup".to_string(),
            Vec::new(),
            DspSwitches::from_config(&PreDspConfig::default()),
        );
        let status = empty.status(QueueReadout {
            depth: 0,
            dropped: 0,
            rvc_dropped: 0,
            tts_dropped: 0,
        });
        assert_eq!(
            status.consumer_drops,
            BTreeMap::from([("tts".to_string(), 0)])
        );
    }

    #[test]
    fn dsp_switches_code_roundtrip_and_target() {
        // 打包编码封闭：16 种组合往返一致。
        for code in 0u8..16 {
            let switches = DspSwitches::from_code(code);
            assert_eq!(switches.code(), code);
        }
        // SetDsp 目标：控制线程写、处理线程读。
        let shared = test_shared("cap", "play", "startup");
        assert_eq!(
            shared.dsp_target(),
            DspSwitches::from_config(&PreDspConfig::default()),
            "启动目标来自 [pre.dsp] 基线"
        );
        let target = DspSwitches {
            denoise: false,
            gate: true,
            agc: true,
            limiter: false,
        };
        shared.set_dsp_target(target);
        assert_eq!(shared.dsp_target(), target);
    }

    #[test]
    fn device_switch_slot_succeeds_rejects_failure_and_respects_lock() {
        let stop = AtomicBool::new(false);
        let slot = std::sync::Arc::new(DeviceSwitchSlot::new("dev-a".to_string()));

        // 同设备切换幂等返回，不触发 pending。
        assert_eq!(
            slot.request_switch("dev-a", Duration::from_millis(100), &stop)
                .unwrap(),
            "dev-a"
        );
        assert!(!slot.has_pending());

        // 打开失败：保留旧设备，返回 InvalidArgument。
        let worker_slot = slot.clone();
        let handle = std::thread::spawn(move || {
            while !worker_slot.has_pending() {
                std::thread::sleep(Duration::from_millis(1));
            }
            worker_slot.apply_pending::<()>(
                |target| Err(format!("open {target} failed")),
                |_, _| unreachable!(),
            );
        });
        let err = slot
            .request_switch("dev-bad", Duration::from_secs(1), &stop)
            .unwrap_err();
        assert_eq!(err.0, ctl::CODE_INVALID_ARGUMENT);
        assert!(err.1.contains("open dev-bad failed"));
        assert_eq!(slot.current(), "dev-a");
        handle.join().unwrap();

        // 打开成功：更新 current 并返回旧设备。
        let worker_slot = slot.clone();
        let handle = std::thread::spawn(move || {
            while !worker_slot.has_pending() {
                std::thread::sleep(Duration::from_millis(1));
            }
            worker_slot.apply_pending(
                |target| Ok(format!("handle:{target}")),
                |target, stream| {
                    assert_eq!(target, "dev-b");
                    assert_eq!(stream, "handle:dev-b");
                },
            );
        });
        let prev = slot
            .request_switch("dev-b", Duration::from_secs(1), &stop)
            .unwrap();
        assert_eq!(prev, "dev-a");
        assert_eq!(slot.current(), "dev-b");
        handle.join().unwrap();

        // 锁定时（capture_file 模式）直接拒绝，even if same target。
        slot.lock("capture_file active");
        let locked = slot
            .request_switch("dev-b", Duration::from_millis(50), &stop)
            .unwrap_err();
        assert_eq!(locked.0, ctl::CODE_INVALID_ARGUMENT);
        assert!(locked.1.contains("capture_file"));

        // 待机态下对同设备名发起切换不得幂等跳过，必须触发 apply_pending 试开恢复。
        let standby_slot = std::sync::Arc::new(DeviceSwitchSlot::new("dev-a".to_string()));
        standby_slot.mark_standby();
        assert!(!standby_slot.is_active());
        let worker_slot = standby_slot.clone();
        let handle = std::thread::spawn(move || {
            while !worker_slot.has_pending() {
                std::thread::sleep(Duration::from_millis(1));
            }
            worker_slot.apply_pending(
                |target| Ok(format!("reopened:{target}")),
                |target, stream| {
                    assert_eq!(target, "dev-a");
                    assert_eq!(stream, "reopened:dev-a");
                },
            );
        });
        let recovered = standby_slot
            .request_switch("dev-a", Duration::from_secs(1), &stop)
            .unwrap();
        assert_eq!(recovered, "dev-a");
        assert!(standby_slot.is_active());
        handle.join().unwrap();
    }

    #[test]
    fn mixer_aec_anchor_bumps_epoch_on_cumulative_volume_or_agc_change() {
        let shared = test_shared("cap", "play", "id");
        let make = |vol: u8, agc: bool| mozart_core::ctl::schema::PreMicMixerStatus {
            supported: true,
            card_name: Some("USB Mic".to_string()),
            volume_percent: Some(vol),
            agc_supported: true,
            agc_enabled: Some(agc),
            ..Default::default()
        };
        {
            let mut guard = shared.capture_mixer.lock().unwrap();
            guard.generation = 1;
            guard.ctl = Some(("hw:0".to_string(), "Mic".to_string()));
            guard.status = make(80, false);
            guard.aec_anchor = Some((Some(80), Some(false)));
        }
        assert_eq!(shared.aec_gain_epoch(), 0);

        // 单步仅降 10%（未满 15%）：不重置。
        shared.finish_capture_mixer_apply(1, make(70, false));
        assert_eq!(shared.aec_gain_epoch(), 0);

        // 再降 6%（累计较基线 80% 已差 16% >= 15%）：触发重置并刷新基线到 64%。
        shared.finish_capture_mixer_apply(1, make(64, false));
        assert_eq!(shared.aec_gain_epoch(), 1);

        // 围绕新基线 64% 小步变动不重置；切 AGC 立即触发重置。
        shared.finish_capture_mixer_apply(1, make(60, false));
        assert_eq!(shared.aec_gain_epoch(), 1);
        shared.finish_capture_mixer_apply(1, make(60, true));
        assert_eq!(shared.aec_gain_epoch(), 2);
    }

    #[test]
    fn mixer_refresh_detects_same_card_unexpected_jump_small_delta_and_card_switch() {
        let shared = test_shared("plughw:CARD=MIC,DEV=0", "play", "id");
        let make_snap = |card: &str, vol: u8, raw: i64| crate::mixer::ProbeSnapshot {
            status: PreMicMixerStatus {
                supported: true,
                card_name: Some(card.to_string()),
                volume_percent: Some(vol),
                gain_db: Some(raw as f32 / 256.0),
                min_db: Some(0.0),
                max_db: Some(15.6),
                agc_supported: false,
                agc_enabled: None,
                error: None,
            },
            raw_range: Some((raw, 0, 3996)),
            control_name: Some("Mic".to_string()),
        };

        // 1. 初始启动 9%：无异常变化，不重置 AEC。
        let init = shared.apply_capture_mixer_refresh(
            Some(("hw:1".to_string(), "USB Audio".to_string())),
            make_snap("USB Audio", 9, 360),
            "plughw:CARD=MIC,DEV=0",
        );
        assert_eq!(
            init,
            MixerRefreshOutcome {
                unexpected_change: false,
                bumped_aec_epoch: false,
            }
        );
        assert_eq!(shared.aec_gain_epoch(), 0);
        assert_eq!(shared.mic_mixer_status().volume_percent, Some(9));

        // 2. 同卡重开微调 9% -> 10%：标记意外变化但不重置 AEC，且保留 9% 基线。
        let small = shared.apply_capture_mixer_refresh(
            Some(("hw:1".to_string(), "USB Audio".to_string())),
            make_snap("USB Audio", 10, 400),
            "plughw:CARD=MIC,DEV=0",
        );
        assert_eq!(
            small,
            MixerRefreshOutcome {
                unexpected_change: true,
                bumped_aec_epoch: false,
            }
        );
        assert_eq!(shared.aec_gain_epoch(), 0);
        assert_eq!(shared.mic_mixer_status().volume_percent, Some(10));

        // 3. 同卡重开大幅跳变 10% -> 100%（相对基线 9% 差 91% >= 15%）：警告且触发 AEC 重置。
        let jump = shared.apply_capture_mixer_refresh(
            Some(("hw:1".to_string(), "USB Audio".to_string())),
            make_snap("USB Audio", 100, 3996),
            "plughw:CARD=MIC,DEV=0",
        );
        assert_eq!(
            jump,
            MixerRefreshOutcome {
                unexpected_change: true,
                bumped_aec_epoch: true,
            }
        );
        assert_eq!(shared.aec_gain_epoch(), 1);
        assert_eq!(shared.mic_mixer_status().volume_percent, Some(100));

        // 4. 换卡 hw:1 (100%) -> hw:0 (80%)：不误报同卡意外跳变，也不触发同卡增益 epoch。
        let switched = shared.apply_capture_mixer_refresh(
            Some(("hw:0".to_string(), "Device".to_string())),
            make_snap("Device", 80, 3197),
            "plughw:CARD=Device,DEV=0",
        );
        assert_eq!(
            switched,
            MixerRefreshOutcome {
                unexpected_change: false,
                bumped_aec_epoch: false,
            }
        );
        assert_eq!(shared.aec_gain_epoch(), 1);
        assert_eq!(shared.mic_mixer_status().volume_percent, Some(80));
    }

    #[test]
    fn mixer_drift_poll_checks_generation_and_updates_status_and_epoch() {
        let shared = test_shared("plughw:CARD=MIC,DEV=0", "play", "id");
        let make_snap = |vol: u8, raw: i64| crate::mixer::ProbeSnapshot {
            status: PreMicMixerStatus {
                supported: true,
                card_name: Some("USB Audio".to_string()),
                volume_percent: Some(vol),
                gain_db: Some(raw as f32 / 256.0),
                min_db: Some(0.0),
                max_db: Some(15.6),
                agc_supported: false,
                agc_enabled: None,
                error: None,
            },
            raw_range: Some((raw, 0, 3996)),
            control_name: Some("Mic".to_string()),
        };

        // 无物理声卡控制入口时 no-op。
        assert!(!shared.check_capture_mixer_drift());

        shared.apply_capture_mixer_refresh(
            Some(("hw:1".to_string(), "USB Audio".to_string())),
            make_snap(9, 360),
            "plughw:CARD=MIC,DEV=0",
        );
        let gen = shared.begin_capture_mixer_apply().unwrap().0;

        // 过期 generation 被安全忽略。
        assert!(!shared.apply_capture_mixer_drift(gen.wrapping_sub(1), "hw:1", make_snap(100, 3996)));
        assert_eq!(shared.mic_mixer_status().volume_percent, Some(9));
        assert_eq!(shared.aec_gain_epoch(), 0);

        // 同值无漂移返回 false。
        assert!(!shared.apply_capture_mixer_drift(gen, "hw:1", make_snap(9, 360)));

        // 外部小幅漂移 9% -> 10%：刷新 status，不重置 AEC。
        assert!(shared.apply_capture_mixer_drift(gen, "hw:1", make_snap(10, 400)));
        assert_eq!(shared.mic_mixer_status().volume_percent, Some(10));
        assert_eq!(shared.aec_gain_epoch(), 0);

        // 外部大幅漂移 10% -> 60%（相对基线 9% 差 51%）：刷新 status 且触发 AEC 重置。
        assert!(shared.apply_capture_mixer_drift(gen, "hw:1", make_snap(60, 2398)));
        assert_eq!(shared.mic_mixer_status().volume_percent, Some(60));
        assert_eq!(shared.aec_gain_epoch(), 1);
    }

    #[test]
    fn standby_retry_backs_off_exponentially_from_failure_time() {
        let mut retry = StandbyRetry::new();
        let t0 = Instant::now();
        assert!(!retry.is_due(t0));
        assert!(!retry.is_due(t0 + Duration::from_millis(499)));
        assert!(retry.is_due(t0 + Duration::from_millis(500)));

        // 模拟打开耗时 200 ms 后在 t0 + 700 ms 失败：下次间隔 1000 ms（t0 + 1700 ms）
        retry.record_failure(t0 + Duration::from_millis(700));
        assert!(!retry.is_due(t0 + Duration::from_millis(1699)));
        assert!(retry.is_due(t0 + Duration::from_millis(1700)));

        // 第 2 次失败：下次间隔 2000 ms（t0 + 3700 ms）
        retry.record_failure(t0 + Duration::from_millis(1700));
        assert!(!retry.is_due(t0 + Duration::from_millis(3699)));
        assert!(retry.is_due(t0 + Duration::from_millis(3700)));

        // 第 3 次失败：下次间隔 4000 ms（t0 + 7700 ms）
        retry.record_failure(t0 + Duration::from_millis(3700));
        assert!(!retry.is_due(t0 + Duration::from_millis(7699)));
        assert!(retry.is_due(t0 + Duration::from_millis(7700)));

        // 达到上限 5000 ms 后保持封顶（t0 + 12700 ms、t0 + 17700 ms）
        retry.record_failure(t0 + Duration::from_millis(7700));
        assert!(!retry.is_due(t0 + Duration::from_millis(12699)));
        assert!(retry.is_due(t0 + Duration::from_millis(12700)));
        retry.record_failure(t0 + Duration::from_millis(12700));
        assert!(!retry.is_due(t0 + Duration::from_millis(17699)));
        assert!(retry.is_due(t0 + Duration::from_millis(17700)));
    }

    #[test]
    fn standby_reconnect_recovers_reports_error_and_yields_to_explicit_switch() {
        let slot = std::sync::Arc::new(DeviceSwitchSlot::new("dev-a".to_string()));
        slot.mark_standby();

        // 打开失败保持待机并通过 on_error 上报错误原因。
        let mut observed_err = None;
        assert!(!slot.try_reconnect_standby(
            |_| Err::<String, _>("No such device".to_string()),
            |_, _| panic!("should not succeed"),
            |target, err| observed_err = Some((target.to_string(), err.to_string())),
        ));
        assert!(!slot.is_active());
        assert_eq!(
            observed_err,
            Some(("dev-a".to_string(), "No such device".to_string()))
        );

        // 自动重连打开期间收到显式热切：自动重连放弃句柄让位给热切。
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let reconnect_slot = slot.clone();
        let reconnect_thread = std::thread::spawn(move || {
            reconnect_slot.try_reconnect_standby(
                |target| {
                    assert_eq!(target, "dev-a");
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok("auto-handle".to_string())
                },
                |_, _| panic!("must yield when explicit switch is pending"),
                |_, _| panic!("should not report error on yield"),
            )
        });
        entered_rx.recv().unwrap();

        let switch_slot = slot.clone();
        let switch_thread = std::thread::spawn(move || {
            let stop_local = AtomicBool::new(false);
            switch_slot.request_switch("dev-b", Duration::from_secs(2), &stop_local)
        });
        while !slot.has_pending() {
            std::thread::sleep(Duration::from_millis(1));
        }
        release_tx.send(()).unwrap();
        assert!(!reconnect_thread.join().unwrap());
        assert!(!slot.is_active());

        slot.apply_pending(
            |target| Ok(format!("switched:{target}")),
            |target, handle| {
                assert_eq!(target, "dev-b");
                assert_eq!(handle, "switched:dev-b");
            },
        );
        assert_eq!(switch_thread.join().unwrap().unwrap(), "dev-a");
        assert!(slot.is_active());
        assert_eq!(slot.current(), "dev-b");

        // 正常待机态自动重连成功，激活槽位并回调。
        let fresh = DeviceSwitchSlot::new("dev-c".to_string());
        fresh.mark_standby();
        let mut installed = None;
        assert!(fresh.try_reconnect_standby(
            |target| Ok(format!("auto:{target}")),
            |target, handle| installed = Some((target.to_string(), handle)),
            |_, _| panic!("should not report error on success"),
        ));
        assert!(fresh.is_active());
        assert_eq!(installed, Some(("dev-c".to_string(), "auto:dev-c".to_string())));

        // 待机重试错误记录：相同错误保留双侧联合报错，原因变化或被覆盖时刷新。
        let shared = test_shared("cap-a", "play-a", "id");
        shared.set_last_error("playback open (play-a): ENODEV; capture open (cap-a): ENODEV");
        shared.record_standby_open_error("capture", "cap-a", "ENODEV");
        assert_eq!(
            shared.status(QueueReadout::default()).last_error.as_deref(),
            Some("playback open (play-a): ENODEV; capture open (cap-a): ENODEV")
        );
        shared.record_standby_open_error("capture", "cap-a", "EBUSY");
        assert_eq!(
            shared.status(QueueReadout::default()).last_error.as_deref(),
            Some("capture open (cap-a): EBUSY")
        );
        shared.set_last_error("playback underrun recovered (total 1)");
        shared.record_standby_open_error("capture", "cap-a", "EBUSY");
        assert_eq!(
            shared.status(QueueReadout::default()).last_error.as_deref(),
            Some("capture open (cap-a): EBUSY")
        );
    }

    #[test]
    fn aec_device_delay_is_packed_atomically_across_device_switches() {
        let shared = test_shared("plughw:CARD=MIC,DEV=0", "plughw:CARD=Device,DEV=0", "id");
        shared.init_aec_config(&mozart_core::config::PreAecConfig::default(), false);
        assert_eq!(shared.aec_device_delay(), (72, true));
        assert_eq!(shared.aec_hw_delay_ms(), 72);
        assert!(shared.aec_is_physical_audio());

        shared
            .capture_switch
            .inner
            .lock()
            .unwrap()
            .current = "hw:Loopback,0,0".to_string();
        shared.refresh_aec_device_delay();
        assert_eq!(shared.aec_device_delay(), (0, false));
        assert_eq!(shared.aec_hw_delay_ms(), 0);
        assert!(!shared.aec_is_physical_audio());
    }
}
