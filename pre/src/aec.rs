//! 在线声学回声消除（AEC）参考环与后端封装（SPEC-02 步骤 2–3）。
//!
//! - 播放线程经定长无锁 SPSC 环（`rtrb`）向处理线程投递最终送往 ALSA 的
//!   单声道参考帧（`fade_in` 与 `mute` 之后），零分配、不阻塞；
//! - 处理线程在 80 Hz 高通之后、降噪（WOLA／UL-UNAS）与整形级之前执行
//!   `ProcessReverseStream` → `ProcessStream` 因果消除；
//! - 启用/禁用或采集、播放发生断流切换（`epoch` 跳变）时自动重置滤波器。

use mozart_core::ctl::schema::PreAecStatus;
use mozart_core::RAW_SAMPLES;
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const REF_RING_CAPACITY: usize = 16;
const REF_MAX_BACKLOG: usize = 2;
const REF_TARGET_BACKLOG: usize = 1;
/// 稳态一次积压达到 6 帧（>= 120 ms 突发积压）才回退目标水位并重置 AEC；3..=5 帧温和抽丢 1 帧吸收抖动。
const REF_BURST_RESET_BACKLOG: usize = 6;
/// 连续参考欠载达到 500 ms（25 帧 × 20 ms）才触发恢复重置；短暂抖动沿用上次延时不清空已收敛滤波器。
const REF_UNDERRUN_RESET_FRAMES: u32 = 25;
const DEFAULT_DELAY_MS: u16 = 45;
const TELEMETRY_SYNC_INTERVAL: u32 = 25;
pub const CLIP_THRESHOLD: f32 = 0.99;
const UNSET_I32: i32 = i32::MIN;

pub const DEFAULT_PHYSICAL_ACOUSTIC_DELAY_MS: u16 =
    mozart_core::config::DEFAULT_PHYSICAL_ACOUSTIC_DELAY_MS;
const CLOSED_LOOP_LOCK_FRAMES: u32 = 25;
const CLOSED_LOOP_STEP_MAX_MS: i32 = 4;
const CLOSED_LOOP_RESET_ERR_MS: i32 = 40;

const FAR_RMS_RING_FRAMES: usize = 32;
const FAR_16K_STRIDE: usize = 3;
const FAR_16K_SAMPLES: usize = RAW_SAMPLES / FAR_16K_STRIDE; // 320 @ 16 kHz (20 ms)
const FAR_16K_RING_LEN: usize = FAR_RMS_RING_FRAMES * FAR_16K_SAMPLES; // 10240 (~40 KB)
const FAR_4K_STRIDE: usize = 4;
const FAR_4K_SAMPLES: usize = FAR_16K_SAMPLES / FAR_4K_STRIDE; // 80 @ 4 kHz (20 ms)
const FAR_4K_RING_LEN: usize = FAR_RMS_RING_FRAMES * FAR_4K_SAMPLES; // 2560 (10 KB)
const COHERENCE_FAR_MIN_RMS: f32 = 0.015;
const FAR_ACTIVE_FLOOR: f32 = 5e-4;
const SUPPRESSOR_GAIN_MIN: f32 = 0.035;
const SUPPRESSOR_GAIN_FLOOR: f32 = 0.001;
const INITIAL_COUPLING_EST: f32 = 0.05;
const DT_HANGOVER_FRAMES: u8 = 16;
const CLIP_HANGOVER_FRAMES: u8 = 10;

pub fn is_virtual_audio_device(dev: &str) -> bool {
    let lower = dev.trim().to_ascii_lowercase();
    lower.contains("loopback") || lower == "null"
}

pub fn resolve_initial_hw_delay_ms(
    cfg: &mozart_core::config::PreAecConfig,
    capture_dev: &str,
    playback_dev: &str,
    is_file: bool,
) -> (u16, bool) {
    let is_physical = !is_file
        && !is_virtual_audio_device(capture_dev)
        && !is_virtual_audio_device(playback_dev);
    let hw_delay_ms = if let Some(ms) = cfg.acoustic_delay_ms {
        ms.min(mozart_core::config::ACOUSTIC_DELAY_MS_MAX)
    } else if is_physical {
        DEFAULT_PHYSICAL_ACOUSTIC_DELAY_MS
    } else {
        0
    };
    (hw_delay_ms, is_physical)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AecPolicy {
    pub initial_hw_delay_ms: u16,
    pub closed_loop_delay: bool,
    pub convergence_guard: bool,
}

impl Default for AecPolicy {
    fn default() -> Self {
        Self {
            initial_hw_delay_ms: 0,
            closed_loop_delay: true,
            convergence_guard: true,
        }
    }
}

fn frame_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let power: f32 = samples.iter().map(|&s| s * s).sum();
    (power / samples.len() as f32).sqrt()
}

fn apply_gain_ramp(pcm: &mut [f32; RAW_SAMPLES], start_gain: f32, end_gain: f32) {
    let inv_len = 1.0 / RAW_SAMPLES as f32;
    let delta = end_gain - start_gain;
    for (i, sample) in pcm.iter_mut().enumerate() {
        let g = start_gain + delta * ((i + 1) as f32 * inv_len);
        *sample *= g;
    }
}

fn load_opt_f64(atom: &AtomicU64) -> Option<f64> {
    let v = f64::from_bits(atom.load(Ordering::Relaxed));
    v.is_finite().then_some(v)
}

fn store_opt_f64(atom: &AtomicU64, val: Option<f64>) {
    let bits = val.filter(|v| v.is_finite()).unwrap_or(f64::NAN).to_bits();
    atom.store(bits, Ordering::Relaxed);
}

fn load_opt_i32(atom: &AtomicI32) -> Option<i32> {
    let v = atom.load(Ordering::Relaxed);
    (v != UNSET_I32).then_some(v)
}

/// 播放侧送入参考环的单帧。
#[derive(Clone, Copy)]
pub struct RefFrame {
    pub pcm: [f32; RAW_SAMPLES],
    pub epoch: u64,
    pub delay_ms: u16,
    /// 该帧首样本预计抵达扬声器 DAC 的单调时钟时刻（ns）；未知或测试时为 0。
    pub render_at_ns: u64,
    /// 该帧是否携带 Broadcast 非静音 TTS 播报音频（供 R2 播报期残余抑制器跟踪远端包络）。
    pub is_broadcast_tts: bool,
}

/// 由播放线程独占的参考帧发送端：热路径零分配、非阻塞。
pub struct RefSender {
    producer: Producer<RefFrame>,
    epoch: u64,
    ref_dropped: Arc<AtomicU64>,
}

impl RefSender {
    /// 播放侧设备切换或 ALSA xrun 恢复时推进代次，触发 AEC 重置。
    pub fn discontinuity(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// 非阻塞投递一帧最终混音后的单声道参考帧；环满丢弃并计数。
    #[cfg(test)]
    pub fn push(&mut self, mono: &[f32; RAW_SAMPLES], delay_ms: u16) {
        self.push_timed_broadcast(mono, delay_ms, 0, false);
    }

    /// 非阻塞投递带 DAC 预计播出时间戳（ns）的单声道参考帧；环满丢弃并计数。
    #[cfg(test)]
    pub fn push_timed(&mut self, mono: &[f32; RAW_SAMPLES], delay_ms: u16, render_at_ns: u64) {
        self.push_timed_broadcast(mono, delay_ms, render_at_ns, false);
    }

    /// 非阻塞投递带 DAC 预计播出时间戳（ns）及 Broadcast TTS 标记的单声道参考帧；环满丢弃并计数。
    pub fn push_timed_broadcast(
        &mut self,
        mono: &[f32; RAW_SAMPLES],
        delay_ms: u16,
        render_at_ns: u64,
        is_broadcast_tts: bool,
    ) {
        if self
            .producer
            .push(RefFrame {
                pcm: *mono,
                epoch: self.epoch,
                delay_ms,
                render_at_ns,
                is_broadcast_tts,
            })
            .is_err()
        {
            self.ref_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// 由处理线程独占的参考帧接收端。
pub struct RefReceiver {
    consumer: Consumer<RefFrame>,
    ref_dropped: Arc<AtomicU64>,
}

/// AEC 可观测遥测：热路径只更新原子，仅在错误状态变化时短暂加锁记录原因。
pub struct AecTelemetry {
    backend_name: &'static str,
    active: AtomicBool,
    delay_ms: AtomicI32,
    erle_bits: AtomicU64,
    erl_bits: AtomicU64,
    divergent_bits: AtomicU64,
    residual_echo_bits: AtomicU64,
    delay_median_ms: AtomicI32,
    delay_std_ms: AtomicI32,
    stream_delay_ms: AtomicI32,
    ref_dropped: Arc<AtomicU64>,
    ref_underruns: AtomicU64,
    resets: AtomicU64,
    capture_clips: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl AecTelemetry {
    pub fn new(backend_name: &'static str) -> Self {
        Self {
            backend_name,
            active: AtomicBool::new(false),
            delay_ms: AtomicI32::new(UNSET_I32),
            erle_bits: AtomicU64::new(f64::NAN.to_bits()),
            erl_bits: AtomicU64::new(f64::NAN.to_bits()),
            divergent_bits: AtomicU64::new(f64::NAN.to_bits()),
            residual_echo_bits: AtomicU64::new(f64::NAN.to_bits()),
            delay_median_ms: AtomicI32::new(UNSET_I32),
            delay_std_ms: AtomicI32::new(UNSET_I32),
            stream_delay_ms: AtomicI32::new(UNSET_I32),
            ref_dropped: Arc::new(AtomicU64::new(0)),
            ref_underruns: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            capture_clips: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    pub fn status(&self, enabled: bool) -> PreAecStatus {
        let last_error = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        PreAecStatus {
            enabled,
            backend: self.backend_name.to_string(),
            active: enabled && self.active.load(Ordering::Relaxed),
            delay_ms: load_opt_i32(&self.delay_ms),
            erle_db: load_opt_f64(&self.erle_bits),
            erl_db: load_opt_f64(&self.erl_bits),
            divergent_fraction: load_opt_f64(&self.divergent_bits),
            residual_echo_likelihood: load_opt_f64(&self.residual_echo_bits),
            delay_median_ms: load_opt_i32(&self.delay_median_ms),
            delay_std_ms: load_opt_i32(&self.delay_std_ms),
            stream_delay_ms: load_opt_i32(&self.stream_delay_ms),
            ref_dropped: self.ref_dropped.load(Ordering::Relaxed),
            ref_underruns: self.ref_underruns.load(Ordering::Relaxed),
            resets: self.resets.load(Ordering::Relaxed),
            capture_clips: self.capture_clips.load(Ordering::Relaxed),
            last_error,
        }
    }

    fn set_inactive(&self) {
        self.active.store(false, Ordering::Relaxed);
        self.delay_ms.store(UNSET_I32, Ordering::Relaxed);
        store_opt_f64(&self.erle_bits, None);
        store_opt_f64(&self.erl_bits, None);
        store_opt_f64(&self.divergent_bits, None);
        store_opt_f64(&self.residual_echo_bits, None);
        self.delay_median_ms.store(UNSET_I32, Ordering::Relaxed);
        self.delay_std_ms.store(UNSET_I32, Ordering::Relaxed);
        self.stream_delay_ms.store(UNSET_I32, Ordering::Relaxed);
    }

    fn set_stats(&self, stats: BackendStats) {
        self.delay_ms
            .store(stats.delay_ms.unwrap_or(UNSET_I32), Ordering::Relaxed);
        store_opt_f64(&self.erle_bits, stats.erle_db);
        store_opt_f64(&self.erl_bits, stats.erl_db);
        store_opt_f64(&self.divergent_bits, stats.divergent_fraction);
        store_opt_f64(&self.residual_echo_bits, stats.residual_echo_likelihood);
        self.delay_median_ms
            .store(stats.delay_median_ms.unwrap_or(UNSET_I32), Ordering::Relaxed);
        self.delay_std_ms
            .store(stats.delay_std_ms.unwrap_or(UNSET_I32), Ordering::Relaxed);
    }

    fn set_last_error(&self, error: Option<&str>) {
        let mut guard = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = error.map(ToOwned::to_owned);
    }
}

/// 创建播放 → 处理线程的 SPSC 参考通道，并与给定遥测共享丢弃计数。
pub fn channel(telemetry: &Arc<AecTelemetry>) -> (RefSender, RefReceiver) {
    let (producer, consumer) = RingBuffer::new(REF_RING_CAPACITY);
    let ref_dropped = telemetry.ref_dropped.clone();
    (
        RefSender {
            producer,
            epoch: 0,
            ref_dropped: ref_dropped.clone(),
        },
        RefReceiver {
            consumer,
            ref_dropped,
        },
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BackendStats {
    pub delay_ms: Option<i32>,
    pub erle_db: Option<f64>,
    pub erl_db: Option<f64>,
    pub divergent_fraction: Option<f64>,
    pub residual_echo_likelihood: Option<f64>,
    pub delay_median_ms: Option<i32>,
    pub delay_std_ms: Option<i32>,
}

pub trait AecBackend {
    fn backend_name(&self) -> &'static str;
    fn is_available(&self) -> bool;
    fn reset(&mut self) -> Result<(), String>;
    fn process_reverse(&mut self, pcm: &[f32; RAW_SAMPLES]) -> Result<(), String>;
    fn process_capture(&mut self, pcm: &mut [f32; RAW_SAMPLES], delay_ms: i32) -> Result<(), String>;
    fn stats(&self) -> BackendStats;
}

#[cfg(has_aec3)]
mod ffi {
    use super::{AecBackend, BackendStats};
    use mozart_core::{RAW_SAMPLES, RAW_SAMPLE_RATE};
    use std::ptr::NonNull;

    #[repr(C)]
    struct MozartAec3 {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Default)]
    struct MozartAec3Stats {
        has_delay: libc::c_int,
        delay_ms: libc::c_int,
        has_erle: libc::c_int,
        erle_db: f64,
        has_erl: libc::c_int,
        erl_db: f64,
        has_divergent: libc::c_int,
        divergent_fraction: f64,
        has_residual_echo: libc::c_int,
        residual_echo_likelihood: f64,
        has_delay_median: libc::c_int,
        delay_median_ms: libc::c_int,
        has_delay_std: libc::c_int,
        delay_std_ms: libc::c_int,
    }

    const _: () = {
        assert!(std::mem::size_of::<MozartAec3Stats>() == 88);
        assert!(std::mem::offset_of!(MozartAec3Stats, has_delay) == 0);
        assert!(std::mem::offset_of!(MozartAec3Stats, erle_db) == 16);
        assert!(std::mem::offset_of!(MozartAec3Stats, erl_db) == 32);
        assert!(std::mem::offset_of!(MozartAec3Stats, divergent_fraction) == 48);
        assert!(std::mem::offset_of!(MozartAec3Stats, residual_echo_likelihood) == 64);
        assert!(std::mem::offset_of!(MozartAec3Stats, delay_median_ms) == 76);
        assert!(std::mem::offset_of!(MozartAec3Stats, delay_std_ms) == 84);
    };

    extern "C" {
        fn mozart_aec3_create(sample_rate_hz: libc::c_int) -> *mut MozartAec3;
        fn mozart_aec3_destroy(handle: *mut MozartAec3);
        fn mozart_aec3_reset(handle: *mut MozartAec3) -> libc::c_int;
        fn mozart_aec3_process_reverse(
            handle: *mut MozartAec3,
            pcm: *const f32,
            samples: usize,
        ) -> libc::c_int;
        fn mozart_aec3_process_capture(
            handle: *mut MozartAec3,
            pcm: *mut f32,
            samples: usize,
            stream_delay_ms: libc::c_int,
        ) -> libc::c_int;
        fn mozart_aec3_get_stats(
            handle: *const MozartAec3,
            out: *mut MozartAec3Stats,
        ) -> libc::c_int;
    }

    pub struct WebRtcAec3Backend {
        handle: Option<NonNull<MozartAec3>>,
    }

    // SAFETY: 句柄只由创建后的处理线程独占访问。
    unsafe impl Send for WebRtcAec3Backend {}

    impl WebRtcAec3Backend {
        pub fn new() -> Self {
            // SAFETY: 传入受支持的 48 kHz；返回空指针时由 is_available 报告未就绪。
            let ptr = unsafe { mozart_aec3_create(RAW_SAMPLE_RATE as libc::c_int) };
            Self {
                handle: NonNull::new(ptr),
            }
        }
    }

    impl Drop for WebRtcAec3Backend {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                // SAFETY: handle 由 mozart_aec3_create 分配且仅销毁一次。
                unsafe { mozart_aec3_destroy(handle.as_ptr()) };
            }
        }
    }

    impl AecBackend for WebRtcAec3Backend {
        fn backend_name(&self) -> &'static str {
            "webrtc-aec3"
        }

        fn is_available(&self) -> bool {
            self.handle.is_some()
        }

        fn reset(&mut self) -> Result<(), String> {
            let Some(handle) = self.handle else {
                return Err("mozart_aec3 handle unavailable".to_string());
            };
            // SAFETY: handle 有效。
            let rc = unsafe { mozart_aec3_reset(handle.as_ptr()) };
            if rc == 0 {
                Ok(())
            } else {
                Err("mozart_aec3_reset failed".to_string())
            }
        }

        fn process_reverse(&mut self, pcm: &[f32; RAW_SAMPLES]) -> Result<(), String> {
            let Some(handle) = self.handle else {
                return Err("mozart_aec3 handle unavailable".to_string());
            };
            // SAFETY: pcm 长度固定为 960（48 kHz 下 2 个 10 ms 子帧）。
            let rc = unsafe {
                mozart_aec3_process_reverse(handle.as_ptr(), pcm.as_ptr(), RAW_SAMPLES)
            };
            if rc == 0 {
                Ok(())
            } else {
                Err("mozart_aec3_process_reverse failed".to_string())
            }
        }

        fn process_capture(
            &mut self,
            pcm: &mut [f32; RAW_SAMPLES],
            delay_ms: i32,
        ) -> Result<(), String> {
            let Some(handle) = self.handle else {
                return Err("mozart_aec3 handle unavailable".to_string());
            };
            // SAFETY: pcm 为 960 样本独占可变缓冲。
            let rc = unsafe {
                mozart_aec3_process_capture(
                    handle.as_ptr(),
                    pcm.as_mut_ptr(),
                    RAW_SAMPLES,
                    delay_ms as libc::c_int,
                )
            };
            if rc == 0 {
                Ok(())
            } else {
                Err("mozart_aec3_process_capture failed".to_string())
            }
        }

        fn stats(&self) -> BackendStats {
            let Some(handle) = self.handle else {
                return BackendStats::default();
            };
            let mut raw = MozartAec3Stats::default();
            // SAFETY: handle 与 out 均有效。
            if unsafe { mozart_aec3_get_stats(handle.as_ptr(), &mut raw) } != 0 {
                return BackendStats::default();
            }
            BackendStats {
                delay_ms: (raw.has_delay != 0).then_some(raw.delay_ms as i32),
                erle_db: (raw.has_erle != 0).then_some(raw.erle_db),
                erl_db: (raw.has_erl != 0).then_some(raw.erl_db),
                divergent_fraction: (raw.has_divergent != 0).then_some(raw.divergent_fraction),
                residual_echo_likelihood: (raw.has_residual_echo != 0)
                    .then_some(raw.residual_echo_likelihood),
                delay_median_ms: (raw.has_delay_median != 0)
                    .then_some(raw.delay_median_ms as i32),
                delay_std_ms: (raw.has_delay_std != 0).then_some(raw.delay_std_ms as i32),
            }
        }
    }
}

#[cfg(not(has_aec3))]
struct UnavailableBackend;

#[cfg(not(has_aec3))]
impl AecBackend for UnavailableBackend {
    fn backend_name(&self) -> &'static str {
        "unavailable"
    }

    fn is_available(&self) -> bool {
        false
    }

    fn reset(&mut self) -> Result<(), String> {
        Err("AEC3 library not linked (build without MOZART_AEC3_LIB_DIR)".to_string())
    }

    fn process_reverse(&mut self, _pcm: &[f32; RAW_SAMPLES]) -> Result<(), String> {
        Err("AEC3 library not linked".to_string())
    }

    fn process_capture(
        &mut self,
        _pcm: &mut [f32; RAW_SAMPLES],
        _delay_ms: i32,
    ) -> Result<(), String> {
        Err("AEC3 library not linked".to_string())
    }

    fn stats(&self) -> BackendStats {
        BackendStats::default()
    }
}

/// 创建当前编译配置对应的 AEC 后端（无库环境返回不可用桩）。
pub fn default_backend() -> Box<dyn AecBackend + Send> {
    #[cfg(has_aec3)]
    {
        Box::new(ffi::WebRtcAec3Backend::new())
    }
    #[cfg(not(has_aec3))]
    {
        Box::new(UnavailableBackend)
    }
}

pub fn default_backend_name() -> &'static str {
    #[cfg(has_aec3)]
    {
        "webrtc-aec3"
    }
    #[cfg(not(has_aec3))]
    {
        "unavailable"
    }
}

/// 随每个采集帧传入 `AecProcessor::process_capture` 的同步与断流上下文。
#[derive(Debug, Clone, Copy)]
pub struct CaptureFrameMeta {
    pub capture_epoch: u64,
    pub gain_epoch: u64,
    /// 本帧首样本估计被采集硬件录入的单调时钟时刻（ns）；未知或测试时为 0。
    pub cap_start_ns: u64,
    /// 软件前级增益与 80 Hz 高通前检测到的原始 ADC 削波标记。
    pub raw_clipped: bool,
    /// 当前播放端是否处于激活（非待机）状态。
    pub playback_active: bool,
    /// 当前硬件+声学固有延时补偿（ms，随启动与 `PRE_SET_DEVICE` 解析）。
    pub hw_delay_ms: u16,
    /// 当前是否处于物理 ALSA 声卡（非 Loopback / capture_file），用于门控闭环延时微调。
    pub is_physical_audio: bool,
    /// 当前是否处于 Broadcast 非静音 TTS 播报窗口（含 300 ms 声学尾音）。
    pub tts_playing_active: bool,
    /// 实时变声或纯实时模式（`PlayoutPolicy::RealtimeOnly`）强制逐位旁路播报期残余抑制器。
    pub force_bypass_suppressor: bool,
}

#[cfg(test)]
impl CaptureFrameMeta {
    pub fn with_epoch(capture_epoch: u64) -> Self {
        Self {
            capture_epoch,
            gain_epoch: 0,
            cap_start_ns: 0,
            raw_clipped: false,
            playback_active: true,
            hw_delay_ms: 0,
            is_physical_audio: false,
            tts_playing_active: false,
            force_bypass_suppressor: false,
        }
    }
}

fn downsample_16k_boxcar(pcm48: &[f32; RAW_SAMPLES], out16: &mut [f32; FAR_16K_SAMPLES]) {
    const INV: f32 = 1.0 / FAR_16K_STRIDE as f32;
    for (dst, chunk) in out16.iter_mut().zip(pcm48.chunks_exact(FAR_16K_STRIDE)) {
        *dst = (chunk[0] + chunk[1] + chunk[2]) * INV;
    }
}

fn downsample_4k_from_16k(pcm16: &[f32; FAR_16K_SAMPLES], out4: &mut [f32; FAR_4K_SAMPLES]) {
    const INV: f32 = 1.0 / FAR_4K_STRIDE as f32;
    for (dst, chunk) in out4.iter_mut().zip(pcm16.chunks_exact(FAR_4K_STRIDE)) {
        *dst = (chunk[0] + chunk[1] + chunk[2] + chunk[3]) * INV;
    }
}

fn zero_mean<const N: usize>(src: &[f32; N], out: &mut [f32; N]) -> (f64, f64, bool) {
    let mut sum = 0.0f64;
    for &v in src.iter() {
        sum += f64::from(v);
    }
    let mean = sum / N as f64;
    let mut sum_y = 0.0f64;
    let mut sum_y2 = 0.0f64;
    for (dst, &v) in out.iter_mut().zip(src.iter()) {
        let c32 = (f64::from(v) - mean) as f32;
        *dst = c32;
        let c64 = f64::from(c32);
        sum_y += c64;
        sum_y2 += c64 * c64;
    }
    let has_ac = sum_y2 > (N as f64) * 1e-12;
    (sum_y, sum_y2, has_ac)
}

fn max_abs_rho<const N: usize, const R: usize>(
    target: &[f32; N],
    ring: &[f32; R],
    min_lag: usize,
    max_lag: usize,
    step: usize,
) -> (f32, f32, usize, bool) {
    let mut y_zm = [0.0f32; N];
    let (sum_y, sum_y2, has_ac) = zero_mean(target, &mut y_zm);
    let max_valid_lag = R.saturating_sub(N);
    let min_lag = min_lag.min(max_valid_lag);
    let max_lag = max_lag.min(max_valid_lag).max(min_lag);
    if !has_ac {
        return (0.0, 0.0, min_lag, false);
    }

    let n_f64 = N as f64;
    let mean_y = sum_y / n_f64;
    let min_var_x = n_f64 * f64::from(COHERENCE_FAR_MIN_RMS) * f64::from(COHERENCE_FAR_MIN_RMS);
    let step = step.max(1);

    let eval_slice = |s: usize, sx: f64, sx2: f64| -> Option<(f32, f32)> {
        let var_x = (sx2 - sx * sx / n_f64).max(0.0);
        if var_x < min_var_x {
            return None;
        }
        let mut dot = 0.0f64;
        for (y, x) in y_zm.iter().zip(&ring[s..s + N]) {
            dot += f64::from(*y) * f64::from(*x);
        }
        let cov = dot - sx * mean_y;
        let rho = (cov.abs() / (sum_y2 * var_x).sqrt()).min(1.0) as f32;
        let far_rms_lag = (var_x / n_f64).sqrt() as f32;
        Some((rho, far_rms_lag))
    };

    let mut start = R - N - min_lag;
    let mut sum_x = 0.0f64;
    let mut sum_x2 = 0.0f64;
    for &v in &ring[start..start + N] {
        let x = f64::from(v);
        sum_x += x;
        sum_x2 += x * x;
    }

    let mut best_rho = 0.0f32;
    let mut best_far_rms = 0.0f32;
    let mut best_lag = min_lag;

    for lag in min_lag..=max_lag {
        if step == 1 || (lag - min_lag) % step == 0 || lag == max_lag {
            if let Some((rho, far_rms_lag)) = eval_slice(start, sum_x, sum_x2) {
                if rho > best_rho {
                    best_rho = rho;
                    best_far_rms = far_rms_lag;
                    best_lag = lag;
                }
            }
        }
        if lag < max_lag {
            start -= 1;
            let entering = f64::from(ring[start]);
            let leaving = f64::from(ring[start + N]);
            sum_x += entering - leaving;
            sum_x2 += entering * entering - leaving * leaving;
        }
    }

    if step > 1 && best_rho > 0.0 {
        let coarse_best = best_lag;
        for cand in [
            coarse_best.saturating_sub(1),
            (coarse_best + 1).min(max_lag),
        ] {
            if cand >= min_lag && cand != coarse_best {
                let s = R - N - cand;
                let mut sx = 0.0f64;
                let mut sx2 = 0.0f64;
                for &v in &ring[s..s + N] {
                    let x = f64::from(v);
                    sx += x;
                    sx2 += x * x;
                }
                if let Some((rho, far_rms_lag)) = eval_slice(s, sx, sx2) {
                    if rho > best_rho {
                        best_rho = rho;
                        best_far_rms = far_rms_lag;
                        best_lag = cand;
                    }
                }
            }
        }
    }

    (best_rho, best_far_rms, best_lag, true)
}

/// 播报期残余回声软抑制与双讲检测器（热路径零分配）：
/// 仅在 `enabled && guard_enabled && !force_bypass && tts_playing_active` 时生效；
/// 其余场景（非播报静默、`RealtimeOnly`/`rvc`、`AEC=OFF`）严格 1.0x 逐位直通。
struct ResidualEchoSuppressor {
    far_rms_ring: [f32; FAR_RMS_RING_FRAMES],
    far_write_idx: usize,
    far_16k_ring: Box<[f32; FAR_16K_RING_LEN]>,
    far_4k_ring: Box<[f32; FAR_4K_RING_LEN]>,
    far_ring_nonzero_frames: u8,
    far_env: f32,
    prev_far_env: f32,
    pre_env: f32,
    coupling_est: Option<f32>,
    prev_pre_rms: f32,
    tts_active_frames: u32,
    aec_has_converged: bool,
    burst_guard: u8,
    dt_hangover: u8,
    post_dt_release: u8,
    clip_hangover: u8,
    gain: f32,
}

impl ResidualEchoSuppressor {
    fn new() -> Self {
        let far_16k_ring: Box<[f32; FAR_16K_RING_LEN]> = vec![0.0f32; FAR_16K_RING_LEN]
            .into_boxed_slice()
            .try_into()
            .expect("far_16k_ring len");
        let far_4k_ring: Box<[f32; FAR_4K_RING_LEN]> = vec![0.0f32; FAR_4K_RING_LEN]
            .into_boxed_slice()
            .try_into()
            .expect("far_4k_ring len");
        Self {
            far_rms_ring: [0.0; FAR_RMS_RING_FRAMES],
            far_write_idx: 0,
            far_16k_ring,
            far_4k_ring,
            far_ring_nonzero_frames: 0,
            far_env: 0.0,
            prev_far_env: 0.0,
            pre_env: 0.0,
            coupling_est: None,
            prev_pre_rms: 0.0,
            tts_active_frames: 0,
            aec_has_converged: false,
            burst_guard: 0,
            dt_hangover: 0,
            post_dt_release: 0,
            clip_hangover: 0,
            gain: 1.0,
        }
    }

    fn reset_all(&mut self) {
        self.far_rms_ring.fill(0.0);
        self.far_write_idx = 0;
        if self.far_ring_nonzero_frames > 0 {
            self.far_16k_ring.fill(0.0);
            self.far_4k_ring.fill(0.0);
            self.far_ring_nonzero_frames = 0;
        }
        self.far_env = 0.0;
        self.prev_far_env = 0.0;
        self.pre_env = 0.0;
        self.coupling_est = None;
        self.prev_pre_rms = 0.0;
        self.tts_active_frames = 0;
        self.aec_has_converged = false;
        self.burst_guard = 0;
        self.dt_hangover = 0;
        self.post_dt_release = 0;
        self.clip_hangover = 0;
        self.gain = 1.0;
    }

    fn reset_coupling(&mut self) {
        self.pre_env = 0.0;
        self.coupling_est = None;
        self.aec_has_converged = false;
        self.burst_guard = 0;
        self.dt_hangover = 0;
        self.post_dt_release = 0;
        self.clip_hangover = 0;
    }

    fn push_far(&mut self, far_rms: f32, far_16k: &[f32; FAR_16K_SAMPLES]) {
        self.far_rms_ring[self.far_write_idx] = far_rms;
        self.far_write_idx = (self.far_write_idx + 1) % FAR_RMS_RING_FRAMES;

        if far_rms > 0.0 {
            self.far_16k_ring
                .copy_within(FAR_16K_SAMPLES..FAR_16K_RING_LEN, 0);
            self.far_16k_ring[FAR_16K_RING_LEN - FAR_16K_SAMPLES..].copy_from_slice(far_16k);

            self.far_4k_ring
                .copy_within(FAR_4K_SAMPLES..FAR_4K_RING_LEN, 0);
            let out4: &mut [f32; FAR_4K_SAMPLES] = (&mut self.far_4k_ring
                [FAR_4K_RING_LEN - FAR_4K_SAMPLES..])
                .try_into()
                .expect("far_4k_ring tail len");
            downsample_4k_from_16k(far_16k, out4);
            self.far_ring_nonzero_frames = FAR_RMS_RING_FRAMES as u8;
        } else if self.far_ring_nonzero_frames > 0 {
            self.far_16k_ring
                .copy_within(FAR_16K_SAMPLES..FAR_16K_RING_LEN, 0);
            self.far_16k_ring[FAR_16K_RING_LEN - FAR_16K_SAMPLES..].fill(0.0);

            self.far_4k_ring
                .copy_within(FAR_4K_SAMPLES..FAR_4K_RING_LEN, 0);
            self.far_4k_ring[FAR_4K_RING_LEN - FAR_4K_SAMPLES..].fill(0.0);
            self.far_ring_nonzero_frames -= 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process(
        &mut self,
        pcm: &mut [f32; RAW_SAMPLES],
        enabled: bool,
        guard_enabled: bool,
        force_bypass: bool,
        tts_playing_active: bool,
        far_rms_now: f32,
        eff_delay_ms: i32,
        pre_rms: f32,
        post_rms: f32,
        pre_16k: &[f32; FAR_16K_SAMPLES],
        far_16k: &[f32; FAR_16K_SAMPLES],
        raw_clipped: bool,
        frame_stats: BackendStats,
        frames_since_reset: u32,
    ) {
        if !enabled || !guard_enabled || force_bypass {
            self.reset_all();
            return;
        }

        self.push_far(far_rms_now, far_16k);
        let delay_frames = ((eff_delay_ms.clamp(0, 500) as usize) + 10) / 20;
        let lo = delay_frames.saturating_sub(1);
        let hi = (delay_frames + 3).min(FAR_RMS_RING_FRAMES - 1);
        let mut aligned_far_rms = 0.0f32;
        for lag in lo..=hi {
            let idx = (self.far_write_idx + FAR_RMS_RING_FRAMES - 1 - lag) % FAR_RMS_RING_FRAMES;
            aligned_far_rms = aligned_far_rms.max(self.far_rms_ring[idx]);
        }
        self.prev_far_env = self.far_env;
        self.far_env = (self.far_env * 0.80).max(aligned_far_rms);
        self.pre_env = (self.pre_env * 0.80).max(pre_rms);

        if !tts_playing_active {
            self.far_env = 0.0;
            self.prev_far_env = 0.0;
            self.pre_env = 0.0;
            self.tts_active_frames = 0;
            self.burst_guard = 0;
            self.dt_hangover = 0;
            self.post_dt_release = 0;
            self.clip_hangover = 0;
            self.prev_pre_rms = pre_rms;
            if self.gain >= 1.0 - 1e-6 {
                self.gain = 1.0;
                return;
            }
            let prev_gain = self.gain;
            apply_gain_ramp(pcm, prev_gain, 1.0);
            self.gain = 1.0;
            return;
        }

        let (target_gain, barge_in) = if self.far_env < FAR_ACTIVE_FLOOR {
            self.tts_active_frames = 0;
            self.burst_guard = 0;
            self.dt_hangover = self.dt_hangover.saturating_sub(1);
            self.clip_hangover = self.clip_hangover.saturating_sub(1);
            (1.0, false)
        } else {
            if self.far_env >= 0.015 {
                self.tts_active_frames = self.tts_active_frames.saturating_add(1);
            }
            let rel = frame_stats
                .residual_echo_likelihood
                .unwrap_or(0.0)
                .clamp(0.0, 1.0) as f32;
            let erle_db = frame_stats.erle_db.unwrap_or(0.0) as f32;
            let erl_db = frame_stats.erl_db.unwrap_or(-30.0) as f32;
            let inst_erle = pre_rms / post_rms.max(1e-6);
            let erl_coupling_opt =
                (erl_db > -20.0).then(|| 10.0f32.powf(-erl_db / 20.0).clamp(0.015, 1.5));

            let mut post_16k = [0.0f32; FAR_16K_SAMPLES];
            downsample_16k_boxcar(pcm, &mut post_16k);
            let d0_16k = (eff_delay_ms.clamp(0, 500) as usize) * 16;
            let lo_16k = d0_16k.saturating_sub(8 * 16);
            let hi_16k = (d0_16k + 24 * 16).min(FAR_16K_RING_LEN - FAR_16K_SAMPLES);
            let (mut rho_pre, _far_rms_pre, _lag_pre, pre_has_ac) =
                max_abs_rho(pre_16k, &self.far_16k_ring, lo_16k, hi_16k, 2);
            let (mut rho_post, _far_rms_post, _lag_post, post_has_ac) =
                max_abs_rho(&post_16k, &self.far_16k_ring, lo_16k, hi_16k, 2);

            let delay_uncertain = erl_db <= -20.0
                || erle_db < 2.5
                || inst_erle < 2.0
                || frame_stats
                    .delay_ms
                    .is_some_and(|d| (d - eff_delay_ms).abs() > 12);
            if pre_has_ac
                && !raw_clipped
                && post_rms > 0.0025
                && delay_uncertain
                && rho_pre < 0.72
            {
                let mut pre_4k = [0.0f32; FAR_4K_SAMPLES];
                downsample_4k_from_16k(pre_16k, &mut pre_4k);
                let d0_4k = (eff_delay_ms.clamp(0, 500) as usize) * 4;
                let lo_4k = d0_4k.saturating_sub(80 * 4).max(25 * 4);
                let hi_4k = (d0_4k + 80 * 4)
                    .min(FAR_4K_RING_LEN - FAR_4K_SAMPLES)
                    .max(lo_4k);
                let (wide_rho_pre, _wide_far_rms, wide_lag_4k, _) =
                    max_abs_rho(&pre_4k, &self.far_4k_ring, lo_4k, hi_4k, 1);
                if wide_rho_pre >= 0.88 {
                    rho_pre = rho_pre.max(wide_rho_pre);
                    let center_16k = wide_lag_4k * FAR_4K_STRIDE;
                    let w_lo = center_16k.saturating_sub(8);
                    let w_hi = (center_16k + 8).min(FAR_16K_RING_LEN - FAR_16K_SAMPLES);
                    let (w_rho_post, _, _, _) =
                        max_abs_rho(&post_16k, &self.far_16k_ring, w_lo, w_hi, 1);
                    if w_rho_post > rho_post {
                        rho_post = w_rho_post;
                    }
                }
            }

            let ac_waveform = pre_has_ac || post_has_ac;
            let pre_uncorr = pre_rms * (1.0 - rho_pre * rho_pre).max(0.0).sqrt();
            let post_uncorr = post_rms * (1.0 - rho_post * rho_post).max(0.0).sqrt();
            let pure_coherent_pre =
                ac_waveform && rho_pre >= 0.90 && pre_uncorr < 0.005 && post_rms <= pre_rms * 1.05;

            let coupling_prior = self.coupling_est.unwrap_or(INITIAL_COUPLING_EST);
            let echo_clip_confirmed = if ac_waveform {
                rho_pre >= 0.65 || rel >= 0.25 || erle_db >= 2.5
            } else {
                rel >= 0.20 || inst_erle >= 1.8 || erle_db >= 2.5
            };
            let far_echo_clip_plausible = self.far_env >= 0.05
                && ((coupling_prior >= 0.15
                    && self.far_env * coupling_prior >= 0.03
                    && (!ac_waveform || rho_pre >= 0.55 || rel >= 0.25))
                    || (self.coupling_est.is_none() && raw_clipped && echo_clip_confirmed));
            let clear_near_dominant = ((!raw_clipped && rel < 0.15)
                || (ac_waveform && rho_pre < 0.55 && !echo_clip_confirmed))
                && post_rms > (coupling_prior * self.far_env * 2.5).max(0.12);
            if (raw_clipped || pre_rms >= 0.45) && far_echo_clip_plausible && !clear_near_dominant
            {
                self.clip_hangover = CLIP_HANGOVER_FRAMES;
            } else {
                self.clip_hangover = self.clip_hangover.saturating_sub(1);
            }
            let clipped_recent = self.clip_hangover > 0;

            let erle_or_erl_locked = erle_db >= 2.5 || erl_db > -20.0;
            let far_burst_onset = aligned_far_rms > (self.prev_far_env * 1.4).max(0.02);
            if !erle_or_erl_locked
                || (erl_db <= -20.0
                    && ((far_burst_onset && inst_erle < 2.2)
                        || (inst_erle < 1.5 && self.far_env >= 0.02)))
            {
                // 严格不变式：AEC3 未锁定 ERL/ERLE 或遇到未消除共振突发时不得保持收敛锁存。
                self.aec_has_converged = false;
            }
            let coherent_burst_echo = !ac_waveform || rho_pre >= 0.55 || rho_post >= 0.55;
            if erl_db <= -20.0
                && erle_db < 2.5
                && far_burst_onset
                && inst_erle < 2.5
                && self.dt_hangover == 0
                && coherent_burst_echo
            {
                self.burst_guard = 6;
            } else {
                self.burst_guard = self.burst_guard.saturating_sub(1);
            }
            if !clipped_recent
                && self.far_env >= 0.015
                && self.burst_guard == 0
                && erle_or_erl_locked
                && ((erl_db > -20.0 && inst_erle >= 2.5) || erle_db >= 2.5)
            {
                self.aec_has_converged = true;
            }

            let inst_coupling = if self.far_env >= 0.015 && self.pre_env >= 0.0015 {
                Some((self.pre_env / self.far_env).clamp(0.015, 1.5))
            } else {
                None
            };
            let instant_ic = if self.far_env >= 0.015 && pre_rms >= 0.0015 {
                Some((pre_rms / self.far_env).clamp(0.015, 1.5))
            } else {
                None
            };
            if self.coupling_est.is_none() {
                let allow_init = (!raw_clipped
                    && pre_rms < 0.10
                    && (!ac_waveform
                        || rho_pre >= 0.55
                        || instant_ic.is_some_and(|ic| ic <= 0.15)))
                    || echo_clip_confirmed;
                if allow_init {
                    if let Some(ic) = instant_ic {
                        self.coupling_est = Some(ic.clamp(0.015, 0.50));
                    }
                }
            }
            if let (Some(erl_coupling), Some(ic)) = (erl_coupling_opt, inst_coupling) {
                if erl_db < 18.0
                    && ic >= erl_coupling * 0.60
                    && self.dt_hangover == 0
                    && (!ac_waveform || rho_pre >= 0.55 || rel >= 0.25)
                {
                    let base = self.coupling_est.unwrap_or(INITIAL_COUPLING_EST);
                    self.coupling_est = Some(base.max(erl_coupling * 0.85));
                }
            }
            let coupling = self.coupling_est.unwrap_or(INITIAL_COUPLING_EST);

            let rel_guard = 1.0 + 0.8 * ((rel - 0.18).max(0.0) / 0.30);
            let erle_amp = 10.0f32.powf(erle_db.clamp(2.5, 14.0) / 20.0);
            let conv_factor = if !ac_waveform || rho_pre >= 0.82 {
                (0.85 / erle_amp).max(0.22)
            } else {
                0.22
            };
            let unconverged_low_erl = !erle_or_erl_locked && inst_erle < 2.2;
            let expected_echo_ceiling = if clipped_recent {
                (coupling * self.far_env * 1.2)
                    .max(pre_rms * 0.60)
                    .max(0.015)
            } else if (self.tts_active_frames <= 6 || self.burst_guard > 0)
                && !self.aec_has_converged
            {
                if !ac_waveform
                    || pure_coherent_pre
                    || rho_post >= 0.80
                    || rho_pre >= 0.50
                    || inst_erle >= 2.2
                {
                    (coupling.max(0.15) * 1.18 * self.far_env).max(0.008)
                } else {
                    (coupling.max(0.04) * 1.18 * self.far_env).max(0.0030)
                }
            } else if inst_erle < 1.5 && rel >= 0.22 {
                let burst_c = if erl_db <= -20.0 {
                    let ic = inst_coupling.unwrap_or(coupling).min(0.55);
                    coupling.max(ic)
                } else {
                    coupling
                };
                (burst_c * 1.15 * self.far_env).max(0.0020)
            } else if unconverged_low_erl {
                (coupling * 1.18 * self.far_env).max(0.0030)
            } else if (self.aec_has_converged && erle_or_erl_locked)
                || (self.tts_active_frames >= 45 && erle_db >= 2.5)
            {
                (coupling * conv_factor * self.far_env * rel_guard).max(0.0020)
            } else if ((self.tts_active_frames >= 25 || inst_erle >= 2.2) && erle_or_erl_locked)
                || (self.tts_active_frames >= 25 && coupling <= 0.04 && !pure_coherent_pre)
            {
                (coupling * 0.55 * self.far_env * rel_guard).max(0.0020)
            } else {
                (coupling * 1.18 * self.far_env).max(0.0030)
            };

            let effective_post = if pure_coherent_pre {
                pre_uncorr.min(post_uncorr)
            } else if ac_waveform && rho_post >= 0.80 {
                post_uncorr
            } else {
                post_rms
            };
            let dt_energy =
                ((effective_post / expected_echo_ceiling - 1.0) / 0.5).clamp(0.0, 1.0);
            let dt_aec_floor = if self.burst_guard > 0 && !self.aec_has_converged {
                expected_echo_ceiling
            } else if unconverged_low_erl {
                (coupling * 1.18 * self.far_env).max(0.0042)
            } else {
                (coupling * (conv_factor * 2.2).clamp(0.50, 0.95) * self.far_env).max(0.0020)
            };
            let dt_aec = if !clipped_recent
                && !pure_coherent_pre
                && frames_since_reset >= 25
                && (self.tts_active_frames > 6 || self.aec_has_converged)
                && rel < 0.22
                && effective_post > dt_aec_floor
            {
                ((0.22 - rel) / 0.12).clamp(0.0, 1.0)
                    * ((effective_post - 0.0020) / 0.0035).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dt_uncorr = if ac_waveform
                && !clipped_recent
                && !pure_coherent_pre
                && self.far_env >= 0.015
                && rho_post < 0.78
                && rho_pre < 0.85
            {
                if rho_pre < 0.50
                    && post_rms > 0.003
                    && pre_uncorr > (coupling * self.far_env * 2.5).max(0.05)
                {
                    1.0
                } else if !erle_or_erl_locked && inst_erle < 2.2 {
                    let uncorr_floor = (coupling * 0.35 * self.far_env).max(0.0050);
                    ((post_uncorr / uncorr_floor - 1.0) / 0.5).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            } else {
                0.0
            };

            let raw_dt = dt_energy.max(dt_aec).max(dt_uncorr);
            let dt_blocked = self.dt_hangover > 0 || raw_dt >= 0.30;
            let update_ic = if ac_waveform { instant_ic } else { inst_coupling };
            if let (Some(c), Some(ic)) = (self.coupling_est, update_ic) {
                let erl_upper_blocked = (!ac_waveform || rho_pre < 0.82)
                    && erl_coupling_opt.is_some_and(|ec| ic > ec * 2.0);
                let updated = if ic < c && self.far_env >= 0.03 && aligned_far_rms >= 0.02 {
                    (c * 0.92 + ic * 0.08).clamp(0.015, 1.5)
                } else if !dt_blocked
                    && !erl_upper_blocked
                    && ((clipped_recent && (!ac_waveform || rho_pre >= 0.65 || rel >= 0.25))
                        || (ac_waveform && rho_pre >= 0.85 && (rel >= 0.12 || inst_erle >= 2.5))
                        || (inst_erle >= 2.5 && rel >= 0.15 && (!ac_waveform || rho_pre >= 0.65))
                        || (erl_db <= -20.0
                            && (far_burst_onset || (rel >= 0.22 && inst_erle < 1.5))
                            && (!ac_waveform
                                || rho_pre >= 0.65
                                || (rho_pre >= 0.50 && rel >= 0.22))
                            && ic <= 0.55)
                        || (self.tts_active_frames <= 10
                            && rel >= 0.15
                            && (!ac_waveform || rho_pre >= 0.55)
                            && pre_rms <= self.prev_pre_rms.max(0.005) * 2.0
                            && ic <= 0.55))
                {
                    (c * 0.70 + ic * 0.30).clamp(0.015, 1.5)
                } else {
                    c
                };
                self.coupling_est = Some(updated);
            }

            let dt_score = if clipped_recent {
                self.dt_hangover = 0;
                self.post_dt_release = 0;
                raw_dt * 0.25
            } else if raw_dt >= 0.45 {
                self.dt_hangover = DT_HANGOVER_FRAMES;
                self.post_dt_release = 4;
                raw_dt
            } else if self.dt_hangover > 0 {
                self.dt_hangover -= 1;
                raw_dt.max(0.85)
            } else {
                raw_dt
            };

            let echo_conf = ((self.far_env - 5e-4) / 2.5e-3)
                .clamp(0.0, 1.0)
                .max(rel);
            let g_min = if clipped_recent {
                let worst_post = post_rms.max(self.pre_env * 0.35).max(0.014);
                (0.00045 / worst_post).clamp(SUPPRESSOR_GAIN_FLOOR, SUPPRESSOR_GAIN_MIN)
            } else if post_rms > 0.014 {
                (0.00045 / post_rms.max(0.014)).clamp(0.005, SUPPRESSOR_GAIN_MIN)
            } else {
                SUPPRESSOR_GAIN_MIN
            };
            let dt_blend = if dt_score < 0.20 { 0.0 } else { dt_score };
            let g = 1.0 - (1.0 - g_min) * echo_conf * (1.0 - dt_blend);
            (g, dt_score >= 0.45)
        };
        self.prev_pre_rms = pre_rms;

        let prev_gain = self.gain;
        let new_gain = if target_gain >= prev_gain {
            if barge_in {
                prev_gain + 0.85 * (target_gain - prev_gain)
            } else {
                prev_gain + 0.50 * (target_gain - prev_gain)
            }
        } else if self.dt_hangover > 0 {
            prev_gain + 0.20 * (target_gain - prev_gain)
        } else if self.post_dt_release > 0 {
            self.post_dt_release -= 1;
            prev_gain + 0.25 * (target_gain - prev_gain)
        } else if !barge_in && target_gain < 0.15 {
            prev_gain + 0.98 * (target_gain - prev_gain)
        } else {
            prev_gain + 0.85 * (target_gain - prev_gain)
        };
        self.gain = new_gain.clamp(SUPPRESSOR_GAIN_FLOOR, 1.0);
        if prev_gain >= 1.0 - 1e-6 && self.gain >= 1.0 - 1e-6 {
            self.gain = 1.0;
            return;
        }
        apply_gain_ramp(pcm, prev_gain, self.gain);
    }
}

/// 处理线程持有的 AEC 状态机：管理参考环消费、因果重置、闭环延时对齐、播报期残余抑制与遥测同步。
pub struct AecProcessor {
    backend: Box<dyn AecBackend + Send>,
    ref_rx: RefReceiver,
    telemetry: Arc<AecTelemetry>,
    policy: AecPolicy,
    was_enabled: bool,
    was_playback_active: bool,
    last_capture_epoch: u64,
    last_gain_epoch: u64,
    last_playback_epoch: Option<u64>,
    last_hw_delay_ms: u16,
    last_stream_delay_ms: i32,
    closed_loop_offset_ms: i32,
    closed_loop_stable_frames: u32,
    closed_loop_last_est_ms: Option<i32>,
    pending_delay_jump_reset: bool,
    consecutive_underruns: u32,
    need_reset_on_ref_resume: bool,
    frames_since_reset: u32,
    frames_since_stats: u32,
    reported_error: bool,
    suppressor: ResidualEchoSuppressor,
}

impl AecProcessor {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(
        backend: Box<dyn AecBackend + Send>,
        ref_rx: RefReceiver,
        telemetry: Arc<AecTelemetry>,
    ) -> Self {
        Self::with_policy(backend, ref_rx, telemetry, AecPolicy::default())
    }

    pub fn with_policy(
        backend: Box<dyn AecBackend + Send>,
        ref_rx: RefReceiver,
        telemetry: Arc<AecTelemetry>,
        policy: AecPolicy,
    ) -> Self {
        let initial_delay = i32::from(DEFAULT_DELAY_MS + policy.initial_hw_delay_ms).clamp(0, 500);
        Self {
            backend,
            ref_rx,
            telemetry,
            policy,
            was_enabled: false,
            was_playback_active: false,
            last_capture_epoch: 0,
            last_gain_epoch: 0,
            last_playback_epoch: None,
            last_hw_delay_ms: policy.initial_hw_delay_ms,
            last_stream_delay_ms: initial_delay,
            closed_loop_offset_ms: 0,
            closed_loop_stable_frames: 0,
            closed_loop_last_est_ms: None,
            pending_delay_jump_reset: false,
            consecutive_underruns: 0,
            need_reset_on_ref_resume: false,
            frames_since_reset: 0,
            frames_since_stats: 0,
            reported_error: false,
            suppressor: ResidualEchoSuppressor::new(),
        }
    }

    fn trim_ref_backlog(&mut self, reset_to_target: bool) -> (bool, u64, bool) {
        let backlog = self.ref_rx.consumer.slots();
        let (to_drop, burst_reset) = if reset_to_target {
            (backlog.saturating_sub(REF_TARGET_BACKLOG), false)
        } else if backlog >= REF_BURST_RESET_BACKLOG {
            // 稳态积压达到 >= 6 帧说明发生显著断跳：回退到目标水位并交调用方触发 AEC 重置。
            (backlog - REF_TARGET_BACKLOG, true)
        } else if backlog > REF_MAX_BACKLOG {
            // 3..=5 帧属轻微重填/时钟漂移抖动：温和抽丢最旧 1 帧，不重置已收敛滤波器。
            (1, false)
        } else {
            (0, false)
        };
        if to_drop == 0 {
            return (false, 0, false);
        }
        let mut playback_epoch_changed = false;
        let mut dropped_now = 0u64;
        for _ in 0..to_drop {
            let Ok(discarded) = self.ref_rx.consumer.pop() else {
                break;
            };
            dropped_now += 1;
            if self
                .last_playback_epoch
                .is_some_and(|prev| prev != discarded.epoch)
            {
                playback_epoch_changed = true;
            }
            self.last_playback_epoch = Some(discarded.epoch);
        }
        if dropped_now > 0 {
            self.ref_rx
                .ref_dropped
                .fetch_add(dropped_now, Ordering::Relaxed);
        }
        (playback_epoch_changed, dropped_now, burst_reset)
    }

    pub fn process_capture(
        &mut self,
        pcm: &mut [f32; RAW_SAMPLES],
        meta: CaptureFrameMeta,
        enabled: bool,
        mut on_error: impl FnMut(&str),
    ) {
        let frame_clipped = meta.raw_clipped || pcm.iter().any(|&s| s.abs() >= CLIP_THRESHOLD);
        if frame_clipped {
            self.telemetry.capture_clips.fetch_add(1, Ordering::Relaxed);
        }

        if !enabled {
            while self.ref_rx.consumer.pop().is_ok() {}
            self.was_playback_active = meta.playback_active;
            self.consecutive_underruns = 0;
            self.need_reset_on_ref_resume = false;
            self.closed_loop_offset_ms = 0;
            self.closed_loop_stable_frames = 0;
            self.closed_loop_last_est_ms = None;
            self.pending_delay_jump_reset = false;
            self.frames_since_reset = 0;
            self.suppressor.reset_all();
            if self.was_enabled || self.reported_error {
                self.was_enabled = false;
                self.reported_error = false;
                self.frames_since_stats = 0;
                self.telemetry.set_inactive();
                self.telemetry.set_last_error(None);
            }
            return;
        }

        if !self.backend.is_available() {
            while self.ref_rx.consumer.pop().is_ok() {}
            self.was_enabled = true;
            self.was_playback_active = meta.playback_active;
            self.consecutive_underruns = 0;
            self.need_reset_on_ref_resume = false;
            self.suppressor.reset_all();
            self.telemetry.set_inactive();
            if !self.reported_error {
                let message = format!(
                    "AEC enabled but backend {} is unavailable",
                    self.backend.backend_name()
                );
                self.telemetry.set_last_error(Some(&message));
                on_error(&message);
                self.reported_error = true;
            }
            return;
        }

        let turning_on = !self.was_enabled;
        let capture_epoch_changed = meta.capture_epoch != self.last_capture_epoch;
        let gain_epoch_changed = meta.gain_epoch != self.last_gain_epoch;
        let playback_resumed = meta.playback_active && !self.was_playback_active;
        let hw_delay_changed = meta.hw_delay_ms != self.last_hw_delay_ms;
        if hw_delay_changed || turning_on || capture_epoch_changed || !meta.is_physical_audio {
            self.closed_loop_offset_ms = 0;
            self.closed_loop_stable_frames = 0;
            self.closed_loop_last_est_ms = None;
            if hw_delay_changed {
                self.last_hw_delay_ms = meta.hw_delay_ms;
                self.last_stream_delay_ms =
                    i32::from(DEFAULT_DELAY_MS + meta.hw_delay_ms).clamp(0, 500);
            }
        }

        let (ref_frame, playback_epoch_changed, backlog_reset, underrun_resume_reset) =
            if !meta.playback_active {
                // 播放端缺设备待机期间不推参考帧，清空残留后喂静音且不累加 ref_underruns。
                while let Ok(discarded) = self.ref_rx.consumer.pop() {
                    self.last_playback_epoch = Some(discarded.epoch);
                }
                self.consecutive_underruns = 0;
                self.need_reset_on_ref_resume = false;
                (None, false, false, false)
            } else {
                let (trim_epoch_changed, _dropped_now, burst_reset) =
                    self.trim_ref_backlog(turning_on || playback_resumed);
                let backlog_reset = !(turning_on || playback_resumed) && burst_reset;
                let ref_frame = self.ref_rx.consumer.pop().ok();
                let mut playback_epoch_changed = trim_epoch_changed;
                let mut underrun_resume_reset = false;
                if let Some(rf) = ref_frame {
                    if self
                        .last_playback_epoch
                        .is_some_and(|prev| prev != rf.epoch)
                    {
                        playback_epoch_changed = true;
                    }
                    if self.need_reset_on_ref_resume {
                        underrun_resume_reset = true;
                        self.need_reset_on_ref_resume = false;
                    }
                    self.consecutive_underruns = 0;
                    self.last_playback_epoch = Some(rf.epoch);
                } else {
                    self.telemetry.ref_underruns.fetch_add(1, Ordering::Relaxed);
                    self.consecutive_underruns = self.consecutive_underruns.saturating_add(1);
                    if self.consecutive_underruns >= REF_UNDERRUN_RESET_FRAMES {
                        self.need_reset_on_ref_resume = true;
                    }
                }
                (
                    ref_frame,
                    playback_epoch_changed,
                    backlog_reset,
                    underrun_resume_reset,
                )
            };

        if playback_epoch_changed {
            self.closed_loop_offset_ms = 0;
            self.closed_loop_stable_frames = 0;
            self.closed_loop_last_est_ms = None;
        }

        self.was_enabled = true;
        self.was_playback_active = meta.playback_active;
        self.last_capture_epoch = meta.capture_epoch;
        self.last_gain_epoch = meta.gain_epoch;

        let should_reset = turning_on
            || capture_epoch_changed
            || gain_epoch_changed
            || playback_epoch_changed
            || playback_resumed
            || backlog_reset
            || underrun_resume_reset
            || self.pending_delay_jump_reset;
        self.pending_delay_jump_reset = false;
        if should_reset {
            if let Err(err) = self.backend.reset() {
                self.record_failure(&err, &mut on_error);
                return;
            }
            self.telemetry.resets.fetch_add(1, Ordering::Relaxed);
            self.frames_since_reset = 0;
            self.closed_loop_stable_frames = 0;
            self.closed_loop_last_est_ms = None;
            if turning_on {
                self.suppressor.reset_all();
            } else if capture_epoch_changed || gain_epoch_changed {
                self.suppressor.reset_coupling();
            }
        }

        let silence = [0.0f32; RAW_SAMPLES];
        let (ref_pcm, sw_delay_ms, delay_ms, rf_is_broadcast_tts) = if !meta.playback_active {
            (&silence, -1i64, 0, false)
        } else if let Some(rf) = &ref_frame {
            let sw_delay_ms = if rf.render_at_ns > 0 && meta.cap_start_ns > 0 {
                ((i128::from(rf.render_at_ns) - i128::from(meta.cap_start_ns)) / 1_000_000) as i64
            } else {
                i64::from(rf.delay_ms)
            };
            let effective_hw_delay_ms =
                (i64::from(meta.hw_delay_ms) + i64::from(self.closed_loop_offset_ms)).clamp(0, 400);
            let delay_ms = (sw_delay_ms + effective_hw_delay_ms).clamp(0, 500) as i32;
            self.last_stream_delay_ms = delay_ms;
            (&rf.pcm, sw_delay_ms, delay_ms, rf.is_broadcast_tts)
        } else {
            (&silence, -1i64, self.last_stream_delay_ms, false)
        };

        let pre_rms = frame_rms(pcm);
        let run_suppressor = enabled
            && self.policy.convergence_guard
            && !meta.force_bypass_suppressor;
        let mut pre_16k = [0.0f32; FAR_16K_SAMPLES];
        if run_suppressor && meta.tts_playing_active {
            downsample_16k_boxcar(pcm, &mut pre_16k);
        }
        let mut far_16k = [0.0f32; FAR_16K_SAMPLES];
        if run_suppressor && rf_is_broadcast_tts {
            downsample_16k_boxcar(ref_pcm, &mut far_16k);
        }
        if let Err(err) = self.backend.process_reverse(ref_pcm) {
            self.record_failure(&err, &mut on_error);
            return;
        }
        if let Err(err) = self.backend.process_capture(pcm, delay_ms) {
            self.record_failure(&err, &mut on_error);
            return;
        }

        let frame_stats = self.backend.stats();
        if self.policy.closed_loop_delay
            && meta.is_physical_audio
            && sw_delay_ms >= 0
            && ref_frame.is_some()
        {
            let valid_est = match (frame_stats.delay_ms, frame_stats.erl_db) {
                (Some(est), Some(erl))
                    if i64::from(est) > sw_delay_ms + 10
                        && erl > -20.0
                        && frame_stats.divergent_fraction.is_none_or(|div| div < 0.1) =>
                {
                    Some(est)
                }
                _ => None,
            };
            if let (Some(est), Some(erle)) = (valid_est, frame_stats.erle_db) {
                let desired_hw = (i64::from(est) - sw_delay_ms).clamp(0, 400) as i32;
                let current_hw =
                    (i32::from(meta.hw_delay_ms) + self.closed_loop_offset_ms).clamp(0, 400);
                let error = desired_hw - current_hw;
                let is_jump = error.abs() > CLOSED_LOOP_RESET_ERR_MS;
                let frame_ok = if is_jump {
                    // 物理延时大跳变会使回声落在活动滤波器窗口外导致 erle<=1.5；
                    // 当估计值在真实硬件（delay_std_ms 可能为 None）连续稳定锁定时，允许不依赖 erle>1.5 触发跳变重置。
                    frame_stats.delay_std_ms.is_none_or(|std_ms| std_ms <= 4)
                } else {
                    frame_stats.delay_std_ms.is_none_or(|std_ms| std_ms <= 6) && erle > 1.5
                };
                if frame_ok {
                    let est_stable = self
                        .closed_loop_last_est_ms
                        .is_none_or(|prev| (est - prev).abs() <= 4);
                    self.closed_loop_last_est_ms = Some(est);
                    if est_stable {
                        self.closed_loop_stable_frames =
                            self.closed_loop_stable_frames.saturating_add(1);
                    } else {
                        self.closed_loop_stable_frames = 1;
                    }
                    if self.closed_loop_stable_frames >= CLOSED_LOOP_LOCK_FRAMES {
                        if is_jump {
                            self.closed_loop_offset_ms = desired_hw - i32::from(meta.hw_delay_ms);
                            self.pending_delay_jump_reset = true;
                            self.closed_loop_stable_frames = 0;
                            self.closed_loop_last_est_ms = None;
                        } else if error.abs() > CLOSED_LOOP_STEP_MAX_MS {
                            let step =
                                error.clamp(-CLOSED_LOOP_STEP_MAX_MS, CLOSED_LOOP_STEP_MAX_MS);
                            let next_hw = (current_hw + step).clamp(0, 400);
                            self.closed_loop_offset_ms = next_hw - i32::from(meta.hw_delay_ms);
                            self.closed_loop_stable_frames = CLOSED_LOOP_LOCK_FRAMES - 5;
                        }
                    }
                } else {
                    self.closed_loop_stable_frames = 0;
                    self.closed_loop_last_est_ms = None;
                }
            } else {
                self.closed_loop_stable_frames = 0;
                self.closed_loop_last_est_ms = None;
            }
        } else {
            self.closed_loop_stable_frames = 0;
            self.closed_loop_last_est_ms = None;
        }

        let far_rms_now = if rf_is_broadcast_tts {
            frame_rms(ref_pcm)
        } else {
            0.0
        };
        let locked_est_delay = match (frame_stats.delay_ms, frame_stats.erl_db) {
            (Some(est), Some(erl))
                if erl > -20.0 && frame_stats.delay_std_ms.is_none_or(|s| s <= 10) =>
            {
                est
            }
            _ => 0,
        };
        let eff_delay_ms = delay_ms.max(locked_est_delay).clamp(0, 500);
        let post_rms = frame_rms(pcm);
        self.suppressor.process(
            pcm,
            enabled,
            self.policy.convergence_guard,
            meta.force_bypass_suppressor,
            meta.tts_playing_active,
            far_rms_now,
            eff_delay_ms,
            pre_rms,
            post_rms,
            &pre_16k,
            &far_16k,
            frame_clipped,
            frame_stats,
            self.frames_since_reset,
        );
        self.frames_since_reset = self.frames_since_reset.saturating_add(1);

        self.telemetry
            .stream_delay_ms
            .store(delay_ms, Ordering::Relaxed);
        if self.reported_error {
            self.reported_error = false;
            self.telemetry.set_last_error(None);
        }
        self.telemetry.active.store(true, Ordering::Relaxed);
        self.frames_since_stats += 1;
        if turning_on || self.frames_since_stats >= TELEMETRY_SYNC_INTERVAL {
            self.frames_since_stats = 0;
            self.telemetry.set_stats(frame_stats);
        }
    }

    fn record_failure(&mut self, err: &str, on_error: &mut impl FnMut(&str)) {
        self.telemetry.set_inactive();
        if !self.reported_error {
            self.telemetry.set_last_error(Some(err));
            on_error(err);
            self.reported_error = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FakeBackend {
        available: bool,
        resets: Arc<AtomicUsize>,
        reverse_calls: Arc<AtomicUsize>,
        capture_calls: Arc<AtomicUsize>,
        last_delay: Arc<AtomicI32>,
    }

    impl FakeBackend {
        fn new(available: bool) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicI32>) {
            let resets = Arc::new(AtomicUsize::new(0));
            let rev = Arc::new(AtomicUsize::new(0));
            let cap = Arc::new(AtomicUsize::new(0));
            let delay = Arc::new(AtomicI32::new(-1));
            (
                Self {
                    available,
                    resets: resets.clone(),
                    reverse_calls: rev.clone(),
                    capture_calls: cap.clone(),
                    last_delay: delay.clone(),
                },
                resets,
                rev,
                cap,
                delay,
            )
        }
    }

    impl AecBackend for FakeBackend {
        fn backend_name(&self) -> &'static str {
            if self.available { "fake-aec3" } else { "unavailable" }
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn reset(&mut self) -> Result<(), String> {
            self.resets.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn process_reverse(&mut self, _pcm: &[f32; RAW_SAMPLES]) -> Result<(), String> {
            self.reverse_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn process_capture(
            &mut self,
            pcm: &mut [f32; RAW_SAMPLES],
            delay_ms: i32,
        ) -> Result<(), String> {
            self.capture_calls.fetch_add(1, Ordering::Relaxed);
            self.last_delay.store(delay_ms, Ordering::Relaxed);
            for s in pcm.iter_mut() {
                *s *= 0.5;
            }
            Ok(())
        }
        fn stats(&self) -> BackendStats {
            BackendStats {
                delay_ms: Some(48),
                erle_db: Some(22.5),
                erl_db: Some(12.0),
                divergent_fraction: Some(0.02),
                residual_echo_likelihood: Some(0.05),
                delay_median_ms: Some(47),
                delay_std_ms: Some(2),
            }
        }
    }

    #[test]
    fn ref_ring_drops_oldest_overrun_and_trims_excess_backlog() {
        let telemetry = Arc::new(AecTelemetry::new("fake-aec3"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, _, rev_calls, _, _) = FakeBackend::new(true);
        let mut proc = AecProcessor::new(Box::new(backend), rx, telemetry.clone());

        // 写满 16 帧后再多推 2 帧：发送侧应计 2 次 ref_dropped。
        let ref_pcm = [0.1f32; RAW_SAMPLES];
        for _ in 0..(REF_RING_CAPACITY + 2) {
            tx.push(&ref_pcm, 45);
        }
        assert_eq!(telemetry.status(true).ref_dropped, 2);

        // 积压 16 帧（> 2）：首帧启用裁剪到剩 1 帧再弹出 1 帧，共丢弃 15 帧。
        let mut cap = [0.2f32; RAW_SAMPLES];
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), true, |_| {});
        let st = telemetry.status(true);
        assert_eq!(
            st.ref_dropped,
            2 + (REF_RING_CAPACITY as u64 - REF_TARGET_BACKLOG as u64)
        );
        assert_eq!(rev_calls.load(Ordering::Relaxed), 1);
        assert_eq!(st.resets, 1);
        assert!(st.active);
        assert_eq!(st.delay_ms, Some(48));
        assert_eq!(st.erle_db, Some(22.5));
        assert_eq!(st.erl_db, Some(12.0));
        assert_eq!(st.divergent_fraction, Some(0.02));
        assert_eq!(st.residual_echo_likelihood, Some(0.05));
        assert_eq!(st.delay_median_ms, Some(47));
        assert_eq!(st.delay_std_ms, Some(2));
        assert_eq!(st.stream_delay_ms, Some(45));
    }

    #[test]
    fn disabled_mode_passes_pcm_unchanged_and_drains_ring() {
        let telemetry = Arc::new(AecTelemetry::new("fake-aec3"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, _, rev_calls, cap_calls, _) = FakeBackend::new(true);
        let mut proc = AecProcessor::new(Box::new(backend), rx, telemetry.clone());

        tx.push(&[0.3; RAW_SAMPLES], 45);
        let orig = [0.42f32; RAW_SAMPLES];
        let mut cap = orig;
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), false, |_| {});
        assert_eq!(cap, orig, "禁用时采集帧必须逐位保留");
        assert_eq!(rev_calls.load(Ordering::Relaxed), 0);
        assert_eq!(cap_calls.load(Ordering::Relaxed), 0);
        assert!(!telemetry.status(false).active);

        // 切回启用且环已被排空：应触发一次 ref_underruns 并喂静音参考。
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), true, |_| {});
        assert_eq!(telemetry.status(true).ref_underruns, 1);
        assert_eq!(rev_calls.load(Ordering::Relaxed), 1);

        // 再次禁用应清空扩展遥测字段。
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), false, |_| {});
        let off = telemetry.status(false);
        assert!(!off.active);
        assert_eq!(off.delay_ms, None);
        assert_eq!(off.erle_db, None);
        assert_eq!(off.erl_db, None);
        assert_eq!(off.divergent_fraction, None);
        assert_eq!(off.residual_echo_likelihood, None);
        assert_eq!(off.delay_median_ms, None);
        assert_eq!(off.delay_std_ms, None);
        assert_eq!(off.stream_delay_ms, None);
    }

    #[test]
    fn resets_on_capture_and_playback_epoch_changes_and_counts_clips() {
        let telemetry = Arc::new(AecTelemetry::new("fake-aec3"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, resets, _, _, delay) = FakeBackend::new(true);
        let mut proc = AecProcessor::new(Box::new(backend), rx, telemetry.clone());

        tx.push(&[0.1; RAW_SAMPLES], 42);
        let mut cap = [0.2f32; RAW_SAMPLES];
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), true, |_| {});
        assert_eq!(resets.load(Ordering::Relaxed), 1);
        assert_eq!(delay.load(Ordering::Relaxed), 42);

        // 同一 epoch：不重置。
        tx.push(&[0.1; RAW_SAMPLES], 44);
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), true, |_| {});
        assert_eq!(resets.load(Ordering::Relaxed), 1);
        assert_eq!(delay.load(Ordering::Relaxed), 44);

        // capture_epoch 跳变：触发重置。
        tx.push(&[0.1; RAW_SAMPLES], 44);
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(1), true, |_| {});
        assert_eq!(resets.load(Ordering::Relaxed), 2);

        // playback_epoch 跳变 + 削波：触发重置且记录削波。
        tx.discontinuity();
        tx.push(&[0.1; RAW_SAMPLES], 46);
        cap[10] = -0.995;
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(1), true, |_| {});
        assert_eq!(resets.load(Ordering::Relaxed), 3);
        let st = telemetry.status(true);
        assert_eq!(st.resets, 3);
        assert_eq!(st.capture_clips, 1);
    }

    #[test]
    fn standby_playback_skips_underruns_and_resets_on_resume() {
        let telemetry = Arc::new(AecTelemetry::new("fake-aec3"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, resets, _, _, delay) = FakeBackend::new(true);
        let mut proc = AecProcessor::new(Box::new(backend), rx, telemetry.clone());

        let standby = CaptureFrameMeta {
            playback_active: false,
            ..CaptureFrameMeta::with_epoch(0)
        };
        let mut cap = [0.1f32; RAW_SAMPLES];
        for _ in 0..5 {
            proc.process_capture(&mut cap, standby, true, |_| {});
        }
        let st = telemetry.status(true);
        assert_eq!(st.ref_underruns, 0, "播放待机不应虚计 ref_underruns");
        assert_eq!(resets.load(Ordering::Relaxed), 1);
        assert_eq!(delay.load(Ordering::Relaxed), 0);
        assert_eq!(st.stream_delay_ms, Some(0));

        // 播放端接入恢复：触发一次干净重置。
        tx.push(&[0.1; RAW_SAMPLES], 38);
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), true, |_| {});
        assert_eq!(resets.load(Ordering::Relaxed), 2);
        assert_eq!(delay.load(Ordering::Relaxed), 38);
        assert_eq!(telemetry.status(true).ref_underruns, 0);
    }

    #[test]
    fn timestamps_gain_epoch_and_raw_clip_drive_aec() {
        let telemetry = Arc::new(AecTelemetry::new("fake-aec3"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, resets, _, _, delay) = FakeBackend::new(true);
        let mut proc = AecProcessor::new(Box::new(backend), rx, telemetry.clone());

        tx.push_timed(&[0.1; RAW_SAMPLES], 20, 1_080_000_000);
        let mut cap = [0.05f32; RAW_SAMPLES];
        proc.process_capture(
            &mut cap,
            CaptureFrameMeta {
                capture_epoch: 0,
                gain_epoch: 0,
                cap_start_ns: 1_015_000_000,
                raw_clipped: false,
                playback_active: true,
                ..CaptureFrameMeta::with_epoch(0)
            },
            true,
            |_| {},
        );
        assert_eq!(delay.load(Ordering::Relaxed), 65);
        assert_eq!(telemetry.status(true).stream_delay_ms, Some(65));
        assert_eq!(resets.load(Ordering::Relaxed), 1);

        // 大幅增益突变（gain_epoch 跳变）触发重置；前级原始削波即使经衰减也必须计数。
        tx.push_timed(&[0.1; RAW_SAMPLES], 20, 1_100_000_000);
        cap = [0.05f32; RAW_SAMPLES];
        proc.process_capture(
            &mut cap,
            CaptureFrameMeta {
                capture_epoch: 0,
                gain_epoch: 1,
                cap_start_ns: 1_035_000_000,
                raw_clipped: true,
                playback_active: true,
                ..CaptureFrameMeta::with_epoch(0)
            },
            true,
            |_| {},
        );
        assert_eq!(resets.load(Ordering::Relaxed), 2);
        assert_eq!(telemetry.status(true).capture_clips, 1);
    }

    #[test]
    fn steady_state_backlog_and_prolonged_underrun_reset_policy() {
        let telemetry = Arc::new(AecTelemetry::new("fake-aec3"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, resets, _, _, delay) = FakeBackend::new(true);
        let mut proc = AecProcessor::new(Box::new(backend), rx, telemetry.clone());
        let mut cap = [0.1f32; RAW_SAMPLES];
        let meta = CaptureFrameMeta {
            capture_epoch: 0,
            gain_epoch: 0,
            cap_start_ns: 1_000_000_000,
            raw_clipped: false,
            playback_active: true,
            ..CaptureFrameMeta::with_epoch(0)
        };

        tx.push_timed(&[0.1; RAW_SAMPLES], 20, 1_065_000_000);
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(resets.load(Ordering::Relaxed), 1);
        assert_eq!(delay.load(Ordering::Relaxed), 65);

        // 稳态积压 3 帧（未达 >= 6 突发复位阈值）：温和抽丢 1 帧，不重置滤波器。
        for _ in 0..3 {
            tx.push_timed(&[0.1; RAW_SAMPLES], 20, 1_065_000_000);
        }
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(telemetry.status(true).ref_dropped, 1);
        assert_eq!(resets.load(Ordering::Relaxed), 1);
        // 排空剩下的 1 帧（只留 0 帧积压，不触发欠载）。
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(telemetry.status(true).ref_underruns, 0);

        // 稳态积压 5 帧（仍 < 6）：同样温和抽丢 1 帧，不重置滤波器。
        for _ in 0..5 {
            tx.push_timed(&[0.1; RAW_SAMPLES], 20, 1_065_000_000);
        }
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(telemetry.status(true).ref_dropped, 2);
        assert_eq!(resets.load(Ordering::Relaxed), 1);
        // 清空剩余 3 帧（backlog=3->drop 1 pop 1 left 1; backlog=1->pop 1 left 0）。
        proc.process_capture(&mut cap, meta, true, |_| {});
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(telemetry.status(true).ref_underruns, 0);
        let dropped_before_burst = telemetry.status(true).ref_dropped;

        // 稳态积压 6 帧（>= REF_BURST_RESET_BACKLOG=6）：回退到目标水位 1 帧（丢 5 帧）并重置。
        for _ in 0..6 {
            tx.push_timed(&[0.1; RAW_SAMPLES], 20, 1_065_000_000);
        }
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(telemetry.status(true).ref_dropped, dropped_before_burst + 5);
        assert_eq!(resets.load(Ordering::Relaxed), 2);

        // 短暂欠载（< 25 帧）沿用上次配对延时 65 ms，且恢复后不重置；连续欠载 25 帧后再来帧：重置。
        for _ in 0..(REF_UNDERRUN_RESET_FRAMES - 1) {
            proc.process_capture(&mut cap, meta, true, |_| {});
            assert_eq!(delay.load(Ordering::Relaxed), 65);
        }
        tx.push_timed(&[0.1; RAW_SAMPLES], 20, 1_065_000_000);
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(resets.load(Ordering::Relaxed), 2);

        for _ in 0..REF_UNDERRUN_RESET_FRAMES {
            proc.process_capture(&mut cap, meta, true, |_| {});
        }
        tx.push_timed(&[0.1; RAW_SAMPLES], 20, 1_065_000_000);
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(resets.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn unavailable_backend_reports_explicit_error_without_modifying_pcm() {
        let telemetry = Arc::new(AecTelemetry::new("unavailable"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, _, _, _, _) = FakeBackend::new(false);
        let mut proc = AecProcessor::new(Box::new(backend), rx, telemetry.clone());

        tx.push(&[0.5; RAW_SAMPLES], 45);
        let orig = [0.25f32; RAW_SAMPLES];
        let mut cap = orig;
        let mut errors = Vec::new();
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), true, |err| {
            errors.push(err.to_string())
        });
        proc.process_capture(&mut cap, CaptureFrameMeta::with_epoch(0), true, |err| {
            errors.push(err.to_string())
        });
        assert_eq!(cap, orig);
        assert_eq!(errors.len(), 1, "同一失败状态只记录一次诊断原因");
        let st = telemetry.status(true);
        assert!(!st.active);
        assert!(st.last_error.is_some());
    }

    #[cfg(has_aec3)]
    fn synth_far_signal(total_samples: usize, sample_rate: u32) -> Vec<f32> {
        let mut far = vec![0.0f32; total_samples];
        let mut rng = 0x2468ACE1u32;
        let mut lp = 0.0f32;
        for (i, slot) in far.iter_mut().enumerate().skip(sample_rate as usize) {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let white = (rng >> 9) as f32 / 8388608.0 - 1.0;
            lp = 0.85 * lp + 0.15 * white;
            let env = 0.35
                * (0.6
                    + 0.4
                        * (2.0 * std::f32::consts::PI * 2.5 * i as f32 / sample_rate as f32).sin());
            *slot = env * lp;
        }
        far
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_cancels_65ms_echo_with_100ppm_drift() {
        use mozart_core::RAW_SAMPLE_RATE;

        let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
        let (mut tx, rx) = channel(&telemetry);
        let mut proc = AecProcessor::new(default_backend(), rx, telemetry.clone());
        assert!(default_backend().is_available());

        // 12 s @ 48 kHz = 600 帧；65 ms 延迟（3120 样本）+ 100 ppm 时钟漂移。
        let total_frames = 600usize;
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_far_signal(total_samples, RAW_SAMPLE_RATE);

        let base_delay = 3120usize; // 65 ms
        let mut echo_in = vec![0.0f32; total_samples];
        for i in (base_delay + 16)..total_samples {
            let drift = (i as f64) * 100e-6;
            let pos = i as f64 - base_delay as f64 - drift;
            if pos >= 1.0 {
                let idx0 = pos as usize;
                let frac = (pos - idx0 as f64) as f32;
                let s0 = far[idx0] + (far[idx0 + 1] - far[idx0]) * frac;
                let s1 = far[idx0 - 1] + (far[idx0] - far[idx0 - 1]) * frac;
                echo_in[i] = 0.30 * s0 + 0.12 * s1;
            }
        }

        let mut out_all = Vec::with_capacity(total_samples);
        let mut errs = Vec::new();
        for f in 0..total_frames {
            let off = f * RAW_SAMPLES;
            let ref_chunk: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
            let mut cap_chunk: [f32; RAW_SAMPLES] =
                echo_in[off..off + RAW_SAMPLES].try_into().unwrap();
            tx.push(&ref_chunk, 0);
            proc.process_capture(
                &mut cap_chunk,
                CaptureFrameMeta::with_epoch(0),
                true,
                |e| errs.push(e.to_string()),
            );
            out_all.extend_from_slice(&cap_chunk);
        }
        assert!(errs.is_empty(), "真实 AEC3 不应报错：{errs:?}");

        let start = 4 * RAW_SAMPLE_RATE as usize;
        let p_in: f64 = echo_in[start..].iter().map(|&v| (v as f64) * (v as f64)).sum();
        let p_out: f64 = out_all[start..].iter().map(|&v| (v as f64) * (v as f64)).sum();
        let erle_db = 10.0 * ((p_in + 1e-24) / (p_out + 1e-24)).log10();
        assert!(
            erle_db > 15.0,
            "65 ms 延迟 + 100 ppm 漂移下 ERLE 必须 > 15 dB，实际 {erle_db:.2} dB"
        );
        let st = telemetry.status(true);
        assert!(st.active);
        assert!(st.delay_ms.is_some());
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_recovers_after_midstream_delay_jump() {
        use mozart_core::RAW_SAMPLE_RATE;

        let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
        let (mut tx, rx) = channel(&telemetry);
        let mut proc = AecProcessor::new(default_backend(), rx, telemetry.clone());

        // 12 s @ 48 kHz = 600 帧：前 6 s 物理延迟 45 ms，第 6 s 起阶跃跳变为 95 ms（+50 ms）。
        let total_frames = 600usize;
        let jump_frame = 300usize;
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_far_signal(total_samples, RAW_SAMPLE_RATE);

        let delay_1 = (45 * RAW_SAMPLE_RATE as usize) / 1000;
        let delay_2 = (95 * RAW_SAMPLE_RATE as usize) / 1000;
        let jump_sample = jump_frame * RAW_SAMPLES;
        let mut echo_in = vec![0.0f32; total_samples];
        for i in 16..total_samples {
            let d = if i < jump_sample { delay_1 } else { delay_2 };
            if i > d {
                echo_in[i] = 0.30 * far[i - d] + 0.12 * far[i - d - 1];
            }
        }

        let mut out_all = Vec::with_capacity(total_samples);
        let mut errs = Vec::new();
        for f in 0..total_frames {
            let off = f * RAW_SAMPLES;
            let ref_chunk: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
            let mut cap_chunk: [f32; RAW_SAMPLES] =
                echo_in[off..off + RAW_SAMPLES].try_into().unwrap();
            let hint_ms: u64 = if f < jump_frame { 45 } else { 95 };
            let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
            let render_at_ns = cap_start_ns + hint_ms * 1_000_000;
            tx.push_timed(&ref_chunk, hint_ms as u16, render_at_ns);
            proc.process_capture(
                &mut cap_chunk,
                CaptureFrameMeta {
                    capture_epoch: 0,
                    gain_epoch: 0,
                    cap_start_ns,
                    raw_clipped: false,
                    playback_active: true,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |e| errs.push(e.to_string()),
            );
            out_all.extend_from_slice(&cap_chunk);
        }
        assert!(errs.is_empty(), "真实 AEC3 跳变不应报错：{errs:?}");

        let erle = |range: std::ops::Range<usize>| -> f64 {
            let p_in: f64 = echo_in[range.clone()]
                .iter()
                .map(|&v| (v as f64) * (v as f64))
                .sum();
            let p_out: f64 = out_all[range]
                .iter()
                .map(|&v| (v as f64) * (v as f64))
                .sum();
            10.0 * ((p_in + 1e-24) / (p_out + 1e-24)).log10()
        };
        let pre_erle = erle((200 * RAW_SAMPLES)..(300 * RAW_SAMPLES));
        let post_erle = erle((450 * RAW_SAMPLES)..total_samples);
        assert!(
            pre_erle > 12.0 && post_erle > 12.0,
            "45ms→95ms 跳变前后 ERLE 均应 > 12 dB，实际跳变前 {pre_erle:.2} dB、恢复后 {post_erle:.2} dB"
        );
        let st = telemetry.status(true);
        assert_eq!(st.stream_delay_ms, Some(95));
        assert!(st.delay_ms.is_some());
    }

    struct ConfigurableBackend {
        resets: Arc<AtomicUsize>,
        last_delay: Arc<AtomicI32>,
        stats_state: Arc<Mutex<BackendStats>>,
        echo_scale: Arc<std::sync::atomic::AtomicU32>,
    }

    impl ConfigurableBackend {
        fn new(stats: BackendStats, echo_scale: f32) -> (Self, Arc<AtomicUsize>, Arc<AtomicI32>, Arc<Mutex<BackendStats>>) {
            let resets = Arc::new(AtomicUsize::new(0));
            let last_delay = Arc::new(AtomicI32::new(-1));
            let stats_state = Arc::new(Mutex::new(stats));
            (
                Self {
                    resets: resets.clone(),
                    last_delay: last_delay.clone(),
                    stats_state: stats_state.clone(),
                    echo_scale: Arc::new(std::sync::atomic::AtomicU32::new(echo_scale.to_bits())),
                },
                resets,
                last_delay,
                stats_state,
            )
        }
    }

    impl AecBackend for ConfigurableBackend {
        fn backend_name(&self) -> &'static str {
            "configurable-fake"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn reset(&mut self) -> Result<(), String> {
            self.resets.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn process_reverse(&mut self, _pcm: &[f32; RAW_SAMPLES]) -> Result<(), String> {
            Ok(())
        }
        fn process_capture(&mut self, pcm: &mut [f32; RAW_SAMPLES], delay_ms: i32) -> Result<(), String> {
            self.last_delay.store(delay_ms, Ordering::Relaxed);
            let scale = f32::from_bits(self.echo_scale.load(Ordering::Relaxed));
            if (scale - 1.0).abs() > 1e-6 {
                for s in pcm.iter_mut() {
                    *s *= scale;
                }
            }
            Ok(())
        }
        fn stats(&self) -> BackendStats {
            *self.stats_state.lock().unwrap()
        }
    }

    #[test]
    fn resolve_hw_delay_distinguishes_physical_loopback_file_and_override() {
        let cfg = mozart_core::config::PreAecConfig::default();
        assert_eq!(
            resolve_initial_hw_delay_ms(&cfg, "plughw:CARD=MIC,DEV=0", "plughw:CARD=Device,DEV=0", false),
            (72, true)
        );
        assert_eq!(
            resolve_initial_hw_delay_ms(&cfg, "hw:Loopback,0,0", "plughw:CARD=Device,DEV=0", false),
            (0, false)
        );
        assert_eq!(
            resolve_initial_hw_delay_ms(&cfg, "plughw:CARD=MIC,DEV=0", "plughw:CARD=Loopback,DEV=1", false),
            (0, false)
        );
        assert_eq!(
            resolve_initial_hw_delay_ms(&cfg, "plughw:CARD=MIC,DEV=0", "plughw:CARD=Device,DEV=0", true),
            (0, false)
        );
        assert_eq!(
            resolve_initial_hw_delay_ms(&cfg, "null", "null", false),
            (0, false)
        );

        let ovr_cfg = mozart_core::config::PreAecConfig {
            acoustic_delay_ms: Some(95),
            ..Default::default()
        };
        assert_eq!(
            resolve_initial_hw_delay_ms(&ovr_cfg, "plughw:CARD=MIC,DEV=0", "plughw:CARD=Device,DEV=0", false),
            (95, true)
        );
        assert_eq!(
            resolve_initial_hw_delay_ms(&ovr_cfg, "hw:Loopback,0,0", "hw:Loopback,1,0", false),
            (95, false)
        );
    }

    #[test]
    fn hw_delay_added_before_clamp_from_frame_zero_and_underrun_fallback() {
        let telemetry = Arc::new(AecTelemetry::new("configurable-fake"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, _, last_delay, _) = ConfigurableBackend::new(BackendStats::default(), 1.0);
        let mut proc = AecProcessor::with_policy(
            Box::new(backend),
            rx,
            telemetry.clone(),
            AecPolicy {
                initial_hw_delay_ms: 72,
                closed_loop_delay: false,
                convergence_guard: false,
            },
        );
        let mut cap = [0.0f32; RAW_SAMPLES];

        // Frame-0 underrun uses DEFAULT_DELAY_MS (45) + initial_hw_delay_ms (72) = 117 ms.
        proc.process_capture(
            &mut cap,
            CaptureFrameMeta {
                hw_delay_ms: 72,
                is_physical_audio: true,
                ..CaptureFrameMeta::with_epoch(0)
            },
            true,
            |_| {},
        );
        assert_eq!(last_delay.load(Ordering::Relaxed), 117);

        // Negative software jitter (-10 ms) + 72 ms hw_delay_ms = 62 ms (must add hw before clamping!).
        tx.push_timed(&[0.1; RAW_SAMPLES], 0, 1_000_000_000);
        proc.process_capture(
            &mut cap,
            CaptureFrameMeta {
                cap_start_ns: 1_010_000_000,
                hw_delay_ms: 72,
                is_physical_audio: true,
                ..CaptureFrameMeta::with_epoch(0)
            },
            true,
            |_| {},
        );
        assert_eq!(last_delay.load(Ordering::Relaxed), 62);
    }

    #[test]
    fn closed_loop_delay_guards_unlocked_values_and_steps_smoothly() {
        let telemetry = Arc::new(AecTelemetry::new("configurable-fake"));
        let (mut tx, rx) = channel(&telemetry);
        // 1. Unconverged sentinel (delay_ms=16, erl=-30) MUST be ignored.
        let (backend, resets, last_delay, stats_state) = ConfigurableBackend::new(
            BackendStats {
                delay_ms: Some(16),
                delay_std_ms: Some(0),
                erl_db: Some(-30.0),
                erle_db: Some(0.18),
                divergent_fraction: Some(0.0),
                ..Default::default()
            },
            1.0,
        );
        let mut proc = AecProcessor::with_policy(
            Box::new(backend),
            rx,
            telemetry.clone(),
            AecPolicy {
                initial_hw_delay_ms: 72,
                closed_loop_delay: true,
                convergence_guard: false,
            },
        );
        let mut cap = [0.0f32; RAW_SAMPLES];
        let meta = CaptureFrameMeta {
            cap_start_ns: 1_000_000_000,
            hw_delay_ms: 72,
            is_physical_audio: true,
            ..CaptureFrameMeta::with_epoch(0)
        };
        for _ in 0..35 {
            tx.push_timed(&[0.1; RAW_SAMPLES], 42, 1_042_000_000);
            proc.process_capture(&mut cap, meta, true, |_| {});
        }
        assert_eq!(last_delay.load(Ordering::Relaxed), 114);
        assert_eq!(resets.load(Ordering::Relaxed), 1);

        // 2. Locked estimate at 134 ms (desired_hw = 92 ms, +20 ms error <= 40 ms):
        //    after 25 locked frames, smoothly steps +4 ms without resetting AEC3.
        *stats_state.lock().unwrap() = BackendStats {
            delay_ms: Some(134),
            delay_std_ms: Some(2),
            erl_db: Some(12.0),
            erle_db: Some(8.0),
            divergent_fraction: Some(0.01),
            ..Default::default()
        };
        for _ in 0..25 {
            tx.push_timed(&[0.1; RAW_SAMPLES], 42, 1_042_000_000);
            proc.process_capture(&mut cap, meta, true, |_| {});
        }
        tx.push_timed(&[0.1; RAW_SAMPLES], 42, 1_042_000_000);
        proc.process_capture(&mut cap, meta, true, |_| {});
        assert_eq!(last_delay.load(Ordering::Relaxed), 118);
        assert_eq!(resets.load(Ordering::Relaxed), 1, "<= 40 ms 步进不得重置 AEC3");

        // 3. Large mismatch (> 40 ms, est = 192 -> desired_hw = 150, error = +74 ms): triggers clean reset.
        *stats_state.lock().unwrap() = BackendStats {
            delay_ms: Some(192),
            delay_std_ms: Some(2),
            erl_db: Some(12.0),
            erle_db: Some(8.0),
            divergent_fraction: Some(0.01),
            ..Default::default()
        };
        for _ in 0..26 {
            tx.push_timed(&[0.1; RAW_SAMPLES], 42, 1_042_000_000);
            proc.process_capture(&mut cap, meta, true, |_| {});
        }
        assert_eq!(resets.load(Ordering::Relaxed), 2);
        assert_eq!(last_delay.load(Ordering::Relaxed), 192);
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_114ms_aligned_converges_fast_unlike_42ms_unaligned() {
        use mozart_core::RAW_SAMPLE_RATE;

        let run_case = |hw_delay_ms: u16| -> (f64, PreAecStatus) {
            let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
            let (mut tx, rx) = channel(&telemetry);
            let mut proc = AecProcessor::with_policy(
                default_backend(),
                rx,
                telemetry.clone(),
                AecPolicy {
                    initial_hw_delay_ms: hw_delay_ms,
                    closed_loop_delay: false,
                    convergence_guard: false,
                },
            );
            // 2.5 s @ 48 kHz = 125 frames; total physical delay 114 ms (42 ms sw + 72 ms hw),
            // with realistic low-gain acoustic coupling + ambient floor.
            let total_frames = 125usize;
            let total_samples = total_frames * RAW_SAMPLES;
            let far = synth_far_signal(total_samples, RAW_SAMPLE_RATE);
            let true_delay_samples = (114 * RAW_SAMPLE_RATE as usize) / 1000;
            let mut echo_in = vec![0.0f32; total_samples];
            let mut n_rng = 0x13572468u32;
            for (i, slot) in echo_in.iter_mut().enumerate() {
                n_rng ^= n_rng << 13;
                n_rng ^= n_rng >> 17;
                n_rng ^= n_rng << 5;
                let noise = 0.0004 * ((n_rng >> 9) as f32 / 8388608.0 - 1.0);
                let echo = if i >= true_delay_samples + 4 {
                    0.020 * far[i - true_delay_samples]
                        + 0.008 * far[i - true_delay_samples - 2]
                } else {
                    0.0
                };
                *slot = echo + noise;
            }
            let mut out_all = Vec::with_capacity(total_samples);
            for f in 0..total_frames {
                let off = f * RAW_SAMPLES;
                let ref_chunk: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
                let mut cap_chunk: [f32; RAW_SAMPLES] =
                    echo_in[off..off + RAW_SAMPLES].try_into().unwrap();
                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                let render_at_ns = cap_start_ns + 42_000_000;
                tx.push_timed(&ref_chunk, 42, render_at_ns);
                proc.process_capture(
                    &mut cap_chunk,
                    CaptureFrameMeta {
                        cap_start_ns,
                        hw_delay_ms,
                        is_physical_audio: hw_delay_ms > 0,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                out_all.extend_from_slice(&cap_chunk);
            }
            // Measure startup ERLE over 1.2..2.2 s (far signal begins at 1.0 s).
            let lo = (1.2 * RAW_SAMPLE_RATE as f64) as usize;
            let hi = (2.2 * RAW_SAMPLE_RATE as f64) as usize;
            let p_in: f64 = echo_in[lo..hi].iter().map(|&v| (v as f64) * (v as f64)).sum();
            let p_out: f64 = out_all[lo..hi].iter().map(|&v| (v as f64) * (v as f64)).sum();
            (
                10.0 * ((p_in + 1e-24) / (p_out + 1e-24)).log10(),
                telemetry.status(true),
            )
        };

        let (_, st_unaligned) = run_case(0);
        let (erle_aligned, st_aligned) = run_case(72);
        assert_eq!(st_unaligned.stream_delay_ms, Some(42));
        assert_eq!(st_aligned.stream_delay_ms, Some(114));
        assert!(
            erle_aligned > 20.0,
            "114 ms 对齐必须快速收敛：aligned={erle_aligned:.2} dB"
        );
    }

    fn synth_breathy_frame(rms_target: f32) -> [f32; RAW_SAMPLES] {
        let mut pcm = [0.0f32; RAW_SAMPLES];
        let mut rng = 0x9E3779B9u32;
        let mut prev = 0.0f32;
        for slot in &mut pcm {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let white = (rng >> 9) as f32 / 8388608.0 - 1.0;
            // High-pass emphasis mimicking breathy fricative /h/, /s/, /sh/.
            let hp = white - 0.75 * prev;
            prev = white;
            *slot = hp;
        }
        let r = frame_rms(&pcm);
        if r > 0.0 {
            let scale = rms_target / r;
            for s in &mut pcm {
                *s *= scale;
            }
        }
        pcm
    }

    #[test]
    fn suppressor_is_exact_bitwise_bypass_outside_broadcast_tts_in_rvc_and_aec_off() {
        let telemetry = Arc::new(AecTelemetry::new("configurable-fake"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, _, _, _) = ConfigurableBackend::new(
            BackendStats {
                delay_ms: Some(112),
                erle_db: Some(0.2),
                residual_echo_likelihood: Some(0.9),
                ..Default::default()
            },
            1.0, // identity backend so we verify suppressor bitwise identity
        );
        let mut proc = AecProcessor::with_policy(
            Box::new(backend),
            rx,
            telemetry,
            AecPolicy {
                initial_hw_delay_ms: 72,
                closed_loop_delay: false,
                convergence_guard: true,
            },
        );
        let breathy = synth_breathy_frame(0.0018);

        // 1. Broadcast mode silence (tts_playing_active = false): exact bitwise identity.
        let mut cap = breathy;
        tx.push_timed_broadcast(&[0.2; RAW_SAMPLES], 42, 1_042_000_000, false);
        proc.process_capture(
            &mut cap,
            CaptureFrameMeta {
                cap_start_ns: 1_000_000_000,
                hw_delay_ms: 72,
                is_physical_audio: true,
                tts_playing_active: false,
                force_bypass_suppressor: false,
                ..CaptureFrameMeta::with_epoch(0)
            },
            true,
            |_| {},
        );
        assert!(cap.iter().zip(breathy).all(|(a, b)| a.to_bits() == b.to_bits()));

        // 2. RVC / RealtimeOnly (force_bypass_suppressor = true): exact bitwise identity even if tts_playing_active were true.
        cap = breathy;
        tx.push_timed_broadcast(&[0.2; RAW_SAMPLES], 42, 1_062_000_000, true);
        proc.process_capture(
            &mut cap,
            CaptureFrameMeta {
                cap_start_ns: 1_020_000_000,
                hw_delay_ms: 72,
                is_physical_audio: true,
                tts_playing_active: true,
                force_bypass_suppressor: true,
                ..CaptureFrameMeta::with_epoch(0)
            },
            true,
            |_| {},
        );
        assert!(cap.iter().zip(breathy).all(|(a, b)| a.to_bits() == b.to_bits()));

        // 3. AEC=OFF (enabled = false) during Broadcast TTS: exact bitwise identity.
        cap = breathy;
        proc.process_capture(
            &mut cap,
            CaptureFrameMeta {
                cap_start_ns: 1_040_000_000,
                hw_delay_ms: 72,
                is_physical_audio: true,
                tts_playing_active: true,
                force_bypass_suppressor: false,
                ..CaptureFrameMeta::with_epoch(0)
            },
            false,
            |_| {},
        );
        assert!(cap.iter().zip(breathy).all(|(a, b)| a.to_bits() == b.to_bits()));
    }

    #[test]
    fn breathy_consonant_passes_intact_and_triggers_vad_outside_broadcast_tts() {
        let telemetry = Arc::new(AecTelemetry::new("configurable-fake"));
        let (mut tx, rx) = channel(&telemetry);
        let (backend, _, _, _) = ConfigurableBackend::new(BackendStats::default(), 1.0);
        let mut proc = AecProcessor::with_policy(
            Box::new(backend),
            rx,
            telemetry,
            AecPolicy {
                initial_hw_delay_ms: 72,
                closed_loop_delay: false,
                convergence_guard: true,
            },
        );

        let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
        let make_input = |pcm_48k: &[f32; RAW_SAMPLES], idx: u32| -> mozart_core::InputFrame {
            let mut dec = [0.0f32; mozart_core::INPUT_SAMPLES];
            for (j, slot) in dec.iter_mut().enumerate() {
                *slot = pcm_48k[j * 3];
            }
            mozart_core::InputFrame {
                meta: mozart_core::FrameMeta {
                    pts_ns: u64::from(idx) * 20_000_000,
                    frame_idx: idx,
                    vad_flag: 0,
                    energy_db: 0,
                    conf: 0,
                    segment_id: 0,
                },
                pcm: dec,
            }
        };

        // Quiet baseline (0.0002 RMS) for 5 frames.
        for idx in 0..5 {
            let mut quiet = [0.0002f32; RAW_SAMPLES];
            tx.push_timed_broadcast(&[0.0; RAW_SAMPLES], 42, 1_042_000_000, false);
            proc.process_capture(
                &mut quiet,
                CaptureFrameMeta {
                    cap_start_ns: 1_000_000_000,
                    hw_delay_ms: 72,
                    tts_playing_active: false,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |_| {},
            );
            let mut inp = make_input(&quiet, idx);
            analyzer.analyze(&mut inp);
        }

        // Breathy consonant at 0.0025 RMS (mimicking 9% mic gain /h/, /s/) for 4 frames.
        let mut last_vad = 0;
        for idx in 5..9 {
            let breathy = synth_breathy_frame(0.0025);
            let mut cap = breathy;
            tx.push_timed_broadcast(&[0.0; RAW_SAMPLES], 42, 1_042_000_000, false);
            proc.process_capture(
                &mut cap,
                CaptureFrameMeta {
                    cap_start_ns: 1_000_000_000,
                    hw_delay_ms: 72,
                    tts_playing_active: false,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |_| {},
            );
            assert!(cap.iter().zip(breathy).all(|(a, b)| a.to_bits() == b.to_bits()));
            let mut inp = make_input(&cap, idx);
            analyzer.analyze(&mut inp);
            last_vad = inp.meta.vad_flag;
        }
        assert_eq!(last_vad, 1, "低增益气音/轻辅音在非播报期必须逐位直通并正常触发 VAD");
    }

    #[test]
    fn suppressor_attenuates_single_talk_echo_below_audible_floor_and_releases_on_barge_in() {
        for (echo_rms, erle_db, rel, label) in [
            (0.00171f32, 0.18, 0.02, "9%-startup"),
            (0.00517f32, 0.18, 0.02, "60%-startup"),
            (0.01100f32, 0.18, 0.02, "100%-startup"),
            (0.00517f32, 8.0, 0.30, "60%-converged"),
            (0.01100f32, 8.0, 0.30, "100%-converged"),
        ] {
            let telemetry = Arc::new(AecTelemetry::new("configurable-fake"));
            let (mut tx, rx) = channel(&telemetry);
            let (backend, _, _, stats_state) = ConfigurableBackend::new(
                BackendStats {
                    delay_ms: Some(112),
                    erle_db: Some(erle_db),
                    residual_echo_likelihood: Some(rel),
                    ..Default::default()
                },
                1.0,
            );
            let mut proc = AecProcessor::with_policy(
                Box::new(backend),
                rx,
                telemetry,
                AecPolicy {
                    initial_hw_delay_ms: 72,
                    closed_loop_delay: false,
                    convergence_guard: true,
                },
            );
            if erle_db >= 5.0 {
                proc.frames_since_reset = 80;
            }

            // Prime 6 frames (120 ms) of Broadcast TTS reference so far_rms_ring aligns at 114 ms lag.
            let mut out_rms = 0.0f32;
            for f in 0..8 {
                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                let render_at_ns = cap_start_ns + 42_000_000;
                tx.push_timed_broadcast(&[0.15; RAW_SAMPLES], 42, render_at_ns, true);
                let mut cap = if f >= 6 {
                    [echo_rms; RAW_SAMPLES]
                } else {
                    [0.0002; RAW_SAMPLES]
                };
                proc.process_capture(
                    &mut cap,
                    CaptureFrameMeta {
                        cap_start_ns,
                        hw_delay_ms: 72,
                        is_physical_audio: true,
                        tts_playing_active: true,
                        force_bypass_suppressor: false,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                if f == 7 {
                    out_rms = frame_rms(&cap);
                }
            }
            assert!(
                out_rms < 1e-3,
                "{label}: 单讲残余回声必须在 2 帧内降至 < 1e-3 (AUDIBLE_FLOOR_RMS)，实际 {out_rms}"
            );

            // Inject near-end barge-in (0.045 RMS, rel=0.08): suppressor must release > 0.85 within <= 3 frames.
            stats_state.lock().unwrap().residual_echo_likelihood = Some(0.08);
            let mut barge_gain = 0.0f32;
            for f in 8..11 {
                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                let render_at_ns = cap_start_ns + 42_000_000;
                tx.push_timed_broadcast(&[0.15; RAW_SAMPLES], 42, render_at_ns, true);
                let mut cap = [0.045; RAW_SAMPLES];
                proc.process_capture(
                    &mut cap,
                    CaptureFrameMeta {
                        cap_start_ns,
                        hw_delay_ms: 72,
                        is_physical_audio: true,
                        tts_playing_active: true,
                        force_bypass_suppressor: false,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                barge_gain = frame_rms(&cap) / 0.045;
            }
            assert!(
                barge_gain > 0.85,
                "{label}: 双讲打断必须在 <= 3 帧内恢复 > 0.85 增益，实际 {barge_gain:.3}"
            );
        }
    }

    #[cfg(has_aec3)]
    fn synth_modulated_speech(
        total_samples: usize,
        rms_target: f32,
        f0_hz: f32,
        syll_hz: f32,
        start_s: f32,
        end_s: f32,
    ) -> Vec<f32> {
        use mozart_core::RAW_SAMPLE_RATE;

        let mut buf = vec![0.0f32; total_samples];
        let mut rng = 0x2468ACE1u32 ^ f0_hz.to_bits();
        let s0 = (start_s * RAW_SAMPLE_RATE as f32) as usize;
        let s1 = (end_s * RAW_SAMPLE_RATE as f32) as usize;
        for (idx, slot) in buf
            .iter_mut()
            .enumerate()
            .take(s1.min(total_samples))
            .skip(s0)
        {
            let t = idx as f32 / RAW_SAMPLE_RATE as f32;
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let noise = (rng >> 9) as f32 / 8388608.0 - 1.0;
            let ph = 2.0
                * std::f32::consts::PI
                * (f0_hz + 25.0 * (2.0 * std::f32::consts::PI * 1.1 * t).sin())
                * t;
            let voice = 0.55 * ph.sin()
                + 0.35 * (2.0 * ph + 0.4).sin()
                + 0.25 * (3.0 * ph + 0.9).sin()
                + 0.15 * (5.0 * ph + 1.3).sin()
                + 0.15 * noise;
            let env = (0.5 + 0.5 * (2.0 * std::f32::consts::PI * syll_hz * t).sin()).powf(1.5);
            *slot = voice * env;
        }
        let end_clamped = s1.min(total_samples);
        if end_clamped > s0 {
            let r = frame_rms(&buf[s0..end_clamped]);
            if r > 0.0 {
                let scale = rms_target / r;
                for v in &mut buf[s0..end_clamped] {
                    *v *= scale;
                }
            }
        }
        buf
    }

    #[cfg(has_aec3)]
    fn analyze_48k_vad(
        analyzer: &mut mozart_dsp::InputFrameAnalyzer,
        pcm_48k: &[f32; RAW_SAMPLES],
        frame_idx: u32,
    ) -> u8 {
        let mut dec = [0.0f32; mozart_core::INPUT_SAMPLES];
        for (j, slot) in dec.iter_mut().enumerate() {
            *slot = pcm_48k[j * 3];
        }
        let mut inp = mozart_core::InputFrame {
            meta: mozart_core::FrameMeta {
                pts_ns: u64::from(frame_idx) * 20_000_000,
                frame_idx,
                vad_flag: 0,
                energy_db: 0,
                conf: 0,
                segment_id: 0,
            },
            pcm: dec,
        };
        analyzer.analyze(&mut inp);
        inp.meta.vad_flag
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_single_talk_linear_high_coupling_and_clipping_below_audible_floor() {
        use mozart_core::RAW_SAMPLE_RATE;

        let total_frames = 350usize; // 7 s
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.2, 7.0);
        let delay_samples = (114 * RAW_SAMPLE_RATE as usize) / 1000;

        for (label, coupling, clip_at) in [
            ("9%-linear", 0.015f32, false),
            ("60%-linear", 0.10, false),
            ("100%-0.22", 0.22, false),
            ("100%-0.40", 0.40, false),
            ("100%-clip", 0.40, true),
        ] {
            let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
            let (mut tx, rx) = channel(&telemetry);
            let mut proc = AecProcessor::with_policy(
                default_backend(),
                rx,
                telemetry.clone(),
                AecPolicy {
                    initial_hw_delay_ms: 72,
                    closed_loop_delay: true,
                    convergence_guard: true,
                },
            );
            let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
            let mut n_rng = 0x13572468u32;

            let mut startup_vad = 0u32;
            let mut steady_vad = 0u32;
            let mut steady_sq_sum = 0.0f64;
            let mut steady_max_rms = 0.0f32;
            let mut steady_cnt = 0usize;

            for f in 0..total_frames {
                let off = f * RAW_SAMPLES;
                let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
                let mut cap = [0.0f32; RAW_SAMPLES];
                let mut raw_clipped = false;
                for (j, slot) in cap.iter_mut().enumerate() {
                    let i = off + j;
                    n_rng ^= n_rng << 13;
                    n_rng ^= n_rng >> 17;
                    n_rng ^= n_rng << 5;
                    let noise = 0.0002 * ((n_rng >> 9) as f32 / 8388608.0 - 1.0);
                    let mut e = if i >= delay_samples + 4500 {
                        coupling
                            * (0.55 * far[i - delay_samples]
                                + 0.25 * far[i - delay_samples - 200]
                                + 0.18 * far[i - delay_samples - 900]
                                + 0.12 * far[i - delay_samples - 2400]
                                + 0.08 * far[i - delay_samples - 4200])
                    } else if i >= delay_samples {
                        coupling * 0.55 * far[i - delay_samples]
                    } else {
                        0.0
                    };
                    if clip_at {
                        e = (e * 12.0).clamp(-0.99, 0.99);
                    }
                    let s = e + noise;
                    if s.abs() >= CLIP_THRESHOLD {
                        raw_clipped = true;
                    }
                    *slot = s.clamp(-0.99, 0.99);
                }

                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                let render_at_ns = cap_start_ns + 42_000_000;
                tx.push_timed_broadcast(&rf, 42, render_at_ns, frame_rms(&rf) > 1e-4);
                proc.process_capture(
                    &mut cap,
                    CaptureFrameMeta {
                        cap_start_ns,
                        raw_clipped,
                        hw_delay_ms: 72,
                        is_physical_audio: true,
                        tts_playing_active: f >= 10,
                        force_bypass_suppressor: false,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                let out_rms = frame_rms(&cap);
                if (15..100).contains(&f) {
                    startup_vad += u32::from(vad);
                } else if f >= 150 {
                    steady_vad += u32::from(vad);
                    steady_max_rms = steady_max_rms.max(out_rms);
                    steady_sq_sum += f64::from(out_rms) * f64::from(out_rms);
                    steady_cnt += 1;
                }
            }

            let steady_rms = (steady_sq_sum / steady_cnt as f64).sqrt() as f32;
            assert!(
                steady_rms < 1e-3 && steady_max_rms < 1e-3,
                "{label}: 稳态单讲残余回声必须 < 1e-3 (AUDIBLE_FLOOR_RMS), steady_rms={steady_rms:.6}, max={steady_max_rms:.6}"
            );
            assert_eq!(
                steady_vad, 0,
                "{label}: 稳态单讲不应误触发 VAD (vad={steady_vad})"
            );
            assert_eq!(
                startup_vad, 0,
                "{label}: 启动期单讲不应因 dt_energy 误触发而漏录 (startup_vad={startup_vad})"
            );
        }

        // 额外回归：3-tap 100%-0.40 连续单讲（低 ERLE 6.19 dB 场景）与 frame-0 12x 削波单讲。
        let f0_far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.0, 7.0);
        for (label, coupling, clip_at, start_f) in [
            ("100%-0.40-3tap-cont", 0.40f32, false, 10usize),
            ("100%-clip-frame0", 0.40f32, true, 0usize),
        ] {
            let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
            let (mut tx, rx) = channel(&telemetry);
            let mut proc = AecProcessor::with_policy(
                default_backend(),
                rx,
                telemetry,
                AecPolicy {
                    initial_hw_delay_ms: 72,
                    closed_loop_delay: true,
                    convergence_guard: true,
                },
            );
            let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
            let mut n_rng = 0x99887766u32;
            let mut startup_vad = 0u32;
            let mut steady_vad = 0u32;
            let mut steady_sq_sum = 0.0f64;
            let mut steady_max_rms = 0.0f32;
            let mut steady_cnt = 0usize;

            for f in 0..total_frames {
                let off = f * RAW_SAMPLES;
                let rf: [f32; RAW_SAMPLES] = f0_far[off..off + RAW_SAMPLES].try_into().unwrap();
                let mut cap = [0.0f32; RAW_SAMPLES];
                let mut raw_clipped = false;
                for (j, slot) in cap.iter_mut().enumerate() {
                    let i = off + j;
                    n_rng ^= n_rng << 13;
                    n_rng ^= n_rng >> 17;
                    n_rng ^= n_rng << 5;
                    let noise = 0.0002 * ((n_rng >> 9) as f32 / 8388608.0 - 1.0);
                    let mut e = if i >= delay_samples + 400 {
                        coupling
                            * (0.70 * f0_far[i - delay_samples]
                                + 0.25 * f0_far[i - delay_samples - 90]
                                + 0.15 * f0_far[i - delay_samples - 240])
                    } else if i >= delay_samples {
                        coupling * 0.70 * f0_far[i - delay_samples]
                    } else {
                        0.0
                    };
                    if clip_at {
                        e = (e * 12.0).clamp(-0.99, 0.99);
                    }
                    let s = e + noise;
                    if s.abs() >= CLIP_THRESHOLD {
                        raw_clipped = true;
                    }
                    *slot = s.clamp(-0.99, 0.99);
                }
                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, frame_rms(&rf) > 1e-4);
                proc.process_capture(
                    &mut cap,
                    CaptureFrameMeta {
                        cap_start_ns,
                        raw_clipped,
                        hw_delay_ms: 72,
                        is_physical_audio: true,
                        tts_playing_active: f >= start_f,
                        force_bypass_suppressor: false,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                let out_rms = frame_rms(&cap);
                if (start_f.max(5)..100).contains(&f) {
                    startup_vad += u32::from(vad);
                } else if f >= 150 {
                    steady_vad += u32::from(vad);
                    steady_max_rms = steady_max_rms.max(out_rms);
                    steady_sq_sum += f64::from(out_rms) * f64::from(out_rms);
                    steady_cnt += 1;
                }
            }
            let steady_rms = (steady_sq_sum / steady_cnt as f64).sqrt() as f32;
            assert!(
                steady_rms < 1e-3 && steady_max_rms < 1e-3 && steady_vad == 0 && startup_vad == 0,
                "{label}: 3-tap/frame0 单讲残余不得漏出: startup_vad={startup_vad}, steady_vad={steady_vad}, steady_rms={steady_rms:.6}, max={steady_max_rms:.6}"
            );
        }

        // 额外回归：4.0 s 静默后 TTS 突然起播（模拟 jetson-aec-acoustic.sh t=4s 起播），9%/60%/100%/clip 均不得在起播瞬态误触发。
        let delayed_far = synth_modulated_speech(total_samples, 0.20, 135.0, 2.8, 4.0, 7.0);
        for (label, coupling, clip_at) in [
            ("9%-delayed-onset", 0.015f32, false),
            ("60%-delayed-onset", 0.10f32, false),
            ("100%-0.22-del4s", 0.22f32, false),
            ("100%-0.40-del4s", 0.40f32, false),
            ("100%-clip-del4s", 0.40f32, true),
        ] {
            let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
            let (mut tx, rx) = channel(&telemetry);
            let mut proc = AecProcessor::with_policy(
                default_backend(),
                rx,
                telemetry,
                AecPolicy {
                    initial_hw_delay_ms: 72,
                    closed_loop_delay: true,
                    convergence_guard: true,
                },
            );
            let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
            let mut onset_vad = 0u32;
            let mut onset_sq = 0.0f64;
            let mut onset_max_rms = 0.0f32;
            for f in 0..total_frames {
                let off = f * RAW_SAMPLES;
                let rf: [f32; RAW_SAMPLES] = delayed_far[off..off + RAW_SAMPLES].try_into().unwrap();
                let mut cap = [0.0f32; RAW_SAMPLES];
                let mut raw_clipped = false;
                for (j, slot) in cap.iter_mut().enumerate() {
                    let i = off + j;
                    let mut e = if i >= delay_samples + 400 {
                        coupling
                            * (0.70 * delayed_far[i - delay_samples]
                                + 0.25 * delayed_far[i - delay_samples - 90]
                                + 0.15 * delayed_far[i - delay_samples - 240])
                    } else {
                        0.0
                    };
                    if clip_at {
                        e = (e * 12.0).clamp(-0.99, 0.99);
                    }
                    let s = e + 0.0005 * ((j as f32 * 0.37).sin());
                    if s.abs() >= CLIP_THRESHOLD {
                        raw_clipped = true;
                    }
                    *slot = s.clamp(-0.99, 0.99);
                }
                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, frame_rms(&rf) > 1e-4);
                proc.process_capture(
                    &mut cap,
                    CaptureFrameMeta {
                        cap_start_ns,
                        raw_clipped,
                        hw_delay_ms: 72,
                        is_physical_audio: true,
                        tts_playing_active: f >= 200,
                        force_bypass_suppressor: false,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                if f >= 200 {
                    onset_vad += u32::from(vad);
                    let r = frame_rms(&cap);
                    onset_max_rms = onset_max_rms.max(r);
                    onset_sq += f64::from(r) * f64::from(r);
                }
            }
            let onset_rms = (onset_sq / 150.0).sqrt();
            assert!(
                onset_vad == 0 && onset_rms < 1e-3 && onset_max_rms < 1e-3,
                "{label}: 静默后 4s 起播瞬态不得漏录 (onset_vad={onset_vad}, onset_rms={onset_rms:.6}, max={onset_max_rms:.6})"
            );
        }
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_double_talk_barge_in_startup_and_steady_no_lockout_or_pumping() {
        use mozart_core::RAW_SAMPLE_RATE;

        let total_frames = 350usize; // 7 s
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.1, 7.0);
        let delay_samples = (114 * RAW_SAMPLE_RATE as usize) / 1000;

        for (label, coupling, dt_start, dt_end, f0, f1, near_levels) in [
            (
                "9%-startup",
                0.015f32,
                0.5f32,
                1.5f32,
                25usize,
                75usize,
                &[0.005f32, 0.010, 0.018, 0.030, 0.045][..],
            ),
            (
                "9%-steady",
                0.015,
                4.0,
                5.5,
                200,
                275,
                &[0.005, 0.010, 0.018, 0.030, 0.045][..],
            ),
            (
                "60%-startup",
                0.10,
                0.5,
                1.5,
                25,
                75,
                &[0.010, 0.018, 0.030, 0.045][..],
            ),
            (
                "60%-steady",
                0.10,
                4.0,
                5.5,
                200,
                275,
                &[0.010, 0.018, 0.030, 0.045][..],
            ),
            (
                "100%-0.22-steady",
                0.22,
                4.0,
                5.5,
                200,
                275,
                &[0.030, 0.045][..],
            ),
        ] {
            for &near_rms in near_levels {
                let near = synth_modulated_speech(total_samples, near_rms, 215.0, 3.3, dt_start, dt_end);
                let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
                let (mut tx, rx) = channel(&telemetry);
                let mut proc = AecProcessor::with_policy(
                    default_backend(),
                    rx,
                    telemetry.clone(),
                    AecPolicy {
                        initial_hw_delay_ms: 72,
                        closed_loop_delay: true,
                        convergence_guard: true,
                    },
                );
                let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
                let mut n_rng = 0x55551234u32;

                let mut dt_vad = 0u32;
                let mut opened = false;
                let mut gains = Vec::new();
                for f in 0..total_frames {
                    let off = f * RAW_SAMPLES;
                    let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
                    let mut cap = [0.0f32; RAW_SAMPLES];
                    for (j, slot) in cap.iter_mut().enumerate() {
                        let i = off + j;
                        n_rng ^= n_rng << 13;
                        n_rng ^= n_rng >> 17;
                        n_rng ^= n_rng << 5;
                        let noise = 0.0002 * ((n_rng >> 9) as f32 / 8388608.0 - 1.0);
                        let e = if i >= delay_samples + 400 {
                            coupling
                                * (0.70 * far[i - delay_samples]
                                    + 0.25 * far[i - delay_samples - 90]
                                    + 0.15 * far[i - delay_samples - 240]
                                    + 0.08 * far[i - delay_samples - 380])
                        } else if i >= delay_samples {
                            coupling * 0.70 * far[i - delay_samples]
                        } else {
                            0.0
                        };
                        *slot = (e + near[i] + noise).clamp(-0.99, 0.99);
                    }
                    let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                    let render_at_ns = cap_start_ns + 42_000_000;
                    tx.push_timed_broadcast(&rf, 42, render_at_ns, frame_rms(&rf) > 1e-4);
                    proc.process_capture(
                        &mut cap,
                        CaptureFrameMeta {
                            cap_start_ns,
                            hw_delay_ms: 72,
                            is_physical_audio: true,
                            tts_playing_active: f >= 5,
                            force_bypass_suppressor: false,
                            ..CaptureFrameMeta::with_epoch(0)
                        },
                        true,
                        |_| {},
                    );
                    let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                    if (f0..f1).contains(&f) {
                        dt_vad += u32::from(vad);
                        let g = proc.suppressor.gain;
                        if g >= 0.50 {
                            opened = true;
                        }
                        let near_active = frame_rms(&near[off..off + RAW_SAMPLES]) >= near_rms * 0.45;
                        if opened && near_active && frame_rms(&cap) >= 0.0008 {
                            gains.push(g);
                        }
                    }
                }
                let min_g = gains.iter().copied().fold(1.0f32, f32::min);
                let max_g = gains.iter().copied().fold(0.0f32, f32::max);
                assert!(
                    dt_vad >= 15 && opened && max_g > 0.80,
                    "{label} near_rms={near_rms}: 双讲被锁死 (dt_vad={dt_vad}, gain=[{min_g:.3}..{max_g:.3}])"
                );
                assert!(
                    min_g > 0.40,
                    "{label} near_rms={near_rms}: 双讲存在严重抽吸泵效应 (gain=[{min_g:.3}..{max_g:.3}])"
                );
            }
        }
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_closed_loop_delay_jump_114_to_176ms_recovers_without_erle_catch22() {
        use mozart_core::RAW_SAMPLE_RATE;

        let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
        let (mut tx, rx) = channel(&telemetry);
        let mut proc = AecProcessor::with_policy(
            default_backend(),
            rx,
            telemetry.clone(),
            AecPolicy {
                initial_hw_delay_ms: 72,
                closed_loop_delay: true,
                convergence_guard: true,
            },
        );

        let total_frames = 500usize; // 10 s
        let jump_frame = 250usize;
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.2, 10.0);
        let d1 = (114 * RAW_SAMPLE_RATE as usize) / 1000;
        let d2 = (176 * RAW_SAMPLE_RATE as usize) / 1000;
        let jump_sample = jump_frame * RAW_SAMPLES;

        let mut post_jump_sq = 0.0f64;
        let mut post_jump_cnt = 0usize;
        for f in 0..total_frames {
            let off = f * RAW_SAMPLES;
            let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
            let mut cap = [0.0f32; RAW_SAMPLES];
            for (j, slot) in cap.iter_mut().enumerate() {
                let i = off + j;
                let d = if i < jump_sample { d1 } else { d2 };
                *slot = if i >= d + 8 {
                    0.10 * (0.80 * far[i - d] + 0.20 * far[i - d - 4])
                } else {
                    0.0
                };
            }
            let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
            // Software delay stays 42 ms; physical acoustic delay jumped +62 ms (114 -> 176 ms).
            let render_at_ns = cap_start_ns + 42_000_000;
            tx.push_timed_broadcast(&rf, 42, render_at_ns, true);
            proc.process_capture(
                &mut cap,
                CaptureFrameMeta {
                    cap_start_ns,
                    hw_delay_ms: 72,
                    is_physical_audio: true,
                    tts_playing_active: f >= 10,
                    force_bypass_suppressor: false,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |_| {},
            );
            if f >= 420 {
                let r = frame_rms(&cap);
                post_jump_sq += f64::from(r) * f64::from(r);
                post_jump_cnt += 1;
            }
        }

        let st = telemetry.status(true);
        let stream_delay = st.stream_delay_ms.unwrap_or(0);
        let post_jump_rms = (post_jump_sq / post_jump_cnt as f64).sqrt();
        assert!(
            (166..=184).contains(&stream_delay),
            "114->176ms 延时跳变必须在 erle<=1.5 时仍可闭环跳变恢复，实际 stream_delay_ms={stream_delay:?}, resets={}",
            st.resets
        );
        assert!(
            st.resets >= 2 && post_jump_rms < 1e-3,
            "跳变恢复后必须完成重置并压制回声 < 1e-3: resets={}, post_jump_rms={post_jump_rms:.6}",
            st.resets
        );
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_post_tail_breathy_consonant_exact_bitwise_bypass() {
        let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
        let (mut tx, rx) = channel(&telemetry);
        let mut proc = AecProcessor::with_policy(
            default_backend(),
            rx,
            telemetry,
            AecPolicy {
                initial_hw_delay_ms: 72,
                closed_loop_delay: true,
                convergence_guard: true,
            },
        );
        let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();

        // Prime 60 frames of active Broadcast TTS, then drop tts_playing_active (post-300ms tail).
        let far = synth_modulated_speech(60 * RAW_SAMPLES, 0.18, 135.0, 2.8, 0.0, 1.2);
        for f in 0..60 {
            let off = f * RAW_SAMPLES;
            let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
            let mut cap = [0.0002f32; RAW_SAMPLES];
            let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
            tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, true);
            proc.process_capture(
                &mut cap,
                CaptureFrameMeta {
                    cap_start_ns,
                    hw_delay_ms: 72,
                    is_physical_audio: true,
                    tts_playing_active: true,
                    force_bypass_suppressor: false,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |_| {},
            );
            let _ = analyze_48k_vad(&mut analyzer, &cap, f as u32);
        }

        // Release ramp finishes in 1 frame; subsequent frames keep suppressor gain == 1.0.
        // Once AEC3's internal post-far-stop residual tail settles (~500 ms), breathy 0.0020 RMS passes cleanly.
        let mut vad_hits = 0u32;
        let mut min_ratio = 1.0f32;
        for f in 60..140 {
            let breathy = synth_breathy_frame(0.0020);
            let mut cap = breathy;
            let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
            tx.push_timed_broadcast(&[0.0; RAW_SAMPLES], 42, cap_start_ns + 42_000_000, false);
            proc.process_capture(
                &mut cap,
                CaptureFrameMeta {
                    cap_start_ns,
                    hw_delay_ms: 72,
                    is_physical_audio: true,
                    tts_playing_active: false,
                    force_bypass_suppressor: false,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |_| {},
            );
            let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
            if f >= 62 {
                assert!(
                    (proc.suppressor.gain - 1.0).abs() < 1e-6,
                    "尾音释放后抑制器增益必须精确回到 1.0"
                );
                vad_hits += u32::from(vad);
                if f >= 95 {
                    min_ratio = min_ratio.min(frame_rms(&cap) / frame_rms(&breathy));
                }
            }
        }
        #[cfg(target_arch = "aarch64")]
        let (min_vad_hits, min_tail_ratio) = (50u32, 0.55f32);
        #[cfg(not(target_arch = "aarch64"))]
        let (min_vad_hits, min_tail_ratio) = (60u32, 0.85f32);
        assert!(
            vad_hits >= min_vad_hits && min_ratio > min_tail_ratio,
            "300 ms 尾音释放后 0.0020 RMS 气音必须保留: vad_hits={vad_hits}/78, min_ratio={min_ratio:.3}"
        );

        // Verify exact bitwise identity in RealtimeOnly and AEC=OFF after real AEC3 run.
        let breathy = synth_breathy_frame(0.0020);
        let mut cap_rvc = breathy;
        tx.push_timed_broadcast(&[0.2; RAW_SAMPLES], 42, 4_042_000_000, true);
        let before_rvc_aec = {
            // Confirm suppressor itself performs 1.0x bitwise bypass under force_bypass_suppressor.
            let mut tmp = breathy;
            proc.suppressor.process(
                &mut tmp,
                true,
                true,
                true,
                true,
                0.2,
                114,
                0.0020,
                0.0020,
                &[0.0; FAR_16K_SAMPLES],
                &[0.0; FAR_16K_SAMPLES],
                false,
                BackendStats::default(),
                100,
            );
            tmp
        };
        assert!(before_rvc_aec
            .iter()
            .zip(breathy)
            .all(|(a, b)| a.to_bits() == b.to_bits()));

        proc.process_capture(
            &mut cap_rvc,
            CaptureFrameMeta {
                cap_start_ns: 4_000_000_000,
                hw_delay_ms: 72,
                is_physical_audio: true,
                tts_playing_active: true,
                force_bypass_suppressor: true,
                ..CaptureFrameMeta::with_epoch(0)
            },
            true,
            |_| {},
        );
        let mut cap_off = breathy;
        proc.process_capture(
            &mut cap_off,
            CaptureFrameMeta::with_epoch(0),
            false,
            |_| {},
        );
        assert!(cap_off
            .iter()
            .zip(breathy)
            .all(|(a, b)| a.to_bits() == b.to_bits()));
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_loud_nearend_shouting_and_clipping_double_talk_not_crushed() {
        use mozart_core::RAW_SAMPLE_RATE;

        let total_frames = 350usize; // 7 s
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.1, 7.0);
        let delay_samples = (114 * RAW_SAMPLE_RATE as usize) / 1000;

        for (label, coupling, dt_start, dt_end, f0, f1) in [
            ("9%-startup-shout", 0.015f32, 0.5f32, 1.5f32, 25usize, 75usize),
            ("9%-steady-shout", 0.015, 4.0, 5.5, 200, 275),
            ("60%-startup-shout", 0.10, 0.5, 1.5, 25, 75),
            ("60%-steady-shout", 0.10, 4.0, 5.5, 200, 275),
        ] {
            for &near_rms in &[0.30f32, 0.40, 0.48, 0.55] {
                let near = synth_modulated_speech(total_samples, near_rms, 215.0, 3.3, dt_start, dt_end);
                let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
                let (mut tx, rx) = channel(&telemetry);
                let mut proc = AecProcessor::with_policy(
                    default_backend(),
                    rx,
                    telemetry,
                    AecPolicy {
                        initial_hw_delay_ms: 72,
                        closed_loop_delay: true,
                        convergence_guard: true,
                    },
                );
                let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
                let mut n_rng = 0x77771234u32;

                let mut dt_vad = 0u32;
                let mut opened = false;
                let mut gains = Vec::new();
                for f in 0..total_frames {
                    let off = f * RAW_SAMPLES;
                    let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
                    let mut cap = [0.0f32; RAW_SAMPLES];
                    let mut raw_clipped = false;
                    for (j, slot) in cap.iter_mut().enumerate() {
                        let i = off + j;
                        n_rng ^= n_rng << 13;
                        n_rng ^= n_rng >> 17;
                        n_rng ^= n_rng << 5;
                        let noise = 0.0002 * ((n_rng >> 9) as f32 / 8388608.0 - 1.0);
                        let e = if i >= delay_samples + 400 {
                            coupling
                                * (0.70 * far[i - delay_samples]
                                    + 0.25 * far[i - delay_samples - 90]
                                    + 0.15 * far[i - delay_samples - 240]
                                    + 0.08 * far[i - delay_samples - 380])
                        } else if i >= delay_samples {
                            coupling * 0.70 * far[i - delay_samples]
                        } else {
                            0.0
                        };
                        let sum = e + near[i] + noise;
                        if sum.abs() >= CLIP_THRESHOLD {
                            raw_clipped = true;
                        }
                        *slot = sum.clamp(-0.99, 0.99);
                    }
                    let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                    tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, frame_rms(&rf) > 1e-4);
                    proc.process_capture(
                        &mut cap,
                        CaptureFrameMeta {
                            cap_start_ns,
                            raw_clipped,
                            hw_delay_ms: 72,
                            is_physical_audio: true,
                            tts_playing_active: f >= 5,
                            force_bypass_suppressor: false,
                            ..CaptureFrameMeta::with_epoch(0)
                        },
                        true,
                        |_| {},
                    );
                    let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                    if (f0..f1).contains(&f) {
                        dt_vad += u32::from(vad);
                        let g = proc.suppressor.gain;
                        if g >= 0.50 {
                            opened = true;
                        }
                        let near_active = frame_rms(&near[off..off + RAW_SAMPLES]) >= near_rms * 0.45;
                        if opened && near_active && frame_rms(&cap) >= 0.0008 {
                            gains.push(g);
                        }
                    }
                }
                let min_g = gains.iter().copied().fold(1.0f32, f32::min);
                let max_g = gains.iter().copied().fold(0.0f32, f32::max);
                assert!(
                    dt_vad >= 20 && opened && min_g >= 0.80 && max_g >= 0.95,
                    "{label} near_rms={near_rms}: 高声喊叫/削波双讲不得被 clip_hangover 压碎 (dt_vad={dt_vad}, gain=[{min_g:.3}..{max_g:.3}])"
                );
            }
        }
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_unconverged_post_silence_resonant_echo_burst_suppressed() {
        use mozart_core::RAW_SAMPLE_RATE;

        // 模拟 3.7s 静默 -> 3.70..4.15s 轻音节(0.03) -> 4.15..4.50s 停顿 -> 4.50..5.50s 共振突发(114ms/118ms, 800/1100/1400 Hz)
        let total_frames = 300usize; // 6 s
        let total_samples = total_frames * RAW_SAMPLES;
        let s_soft0 = (3.70 * RAW_SAMPLE_RATE as f32) as usize;
        let s_soft1 = (4.15 * RAW_SAMPLE_RATE as f32) as usize;
        let s_burst0 = (4.50 * RAW_SAMPLE_RATE as f32) as usize;
        let s_burst1 = (5.50 * RAW_SAMPLE_RATE as f32) as usize;

        for (delay_ms, freq_hz, burst_coupling) in [
            (114usize, 1100.0f32, 0.16f32),
            (118, 1100.0, 0.16),
            (118, 800.0, 0.10),
            (118, 1400.0, 0.25),
        ] {
            let mut far = vec![0.0f32; total_samples];
            for (i, slot) in far.iter_mut().enumerate() {
                let t = i as f32 / RAW_SAMPLE_RATE as f32;
                if (s_soft0..s_soft1).contains(&i) {
                    *slot = 0.22 * (2.0 * std::f32::consts::PI * 240.0 * t).sin();
                } else if (s_burst0..s_burst1).contains(&i) {
                    *slot = 0.28 * (2.0 * std::f32::consts::PI * freq_hz * t).sin();
                }
            }

            let delay_samples = (delay_ms * RAW_SAMPLE_RATE as usize) / 1000;
            let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
            let (mut tx, rx) = channel(&telemetry);
            let mut proc = AecProcessor::with_policy(
                default_backend(),
                rx,
                telemetry,
                AecPolicy {
                    initial_hw_delay_ms: 72,
                    closed_loop_delay: true,
                    convergence_guard: true,
                },
            );
            let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
            let mut max_out_rms = 0.0f32;
            let mut total_vad = 0u32;

            // 模拟 tts_playing_active（含 300 ms 尾音）
            let mut last_tts_frame = None;
            for f in 0..total_frames {
                let off = f * RAW_SAMPLES;
                let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
                let rf_rms = frame_rms(&rf);
                let is_tts = rf_rms > 1e-4;
                if is_tts {
                    last_tts_frame = Some(f);
                }
                let tts_playing_active = last_tts_frame.is_some_and(|lf| f - lf <= 15);

                let mut cap = [0.0f32; RAW_SAMPLES];
                for (j, slot) in cap.iter_mut().enumerate() {
                    let i = off + j;
                    let e = if i >= delay_samples + 200 {
                        let c = if i >= s_burst0 { burst_coupling } else { 0.03 };
                        c * (0.75 * far[i - delay_samples] + 0.25 * far[i - delay_samples - 48])
                    } else {
                        0.0
                    };
                    *slot = (e + 0.0001 * ((j as f32 * 0.41).sin())).clamp(-0.99, 0.99);
                }
                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, is_tts);
                proc.process_capture(
                    &mut cap,
                    CaptureFrameMeta {
                        cap_start_ns,
                        hw_delay_ms: 72,
                        is_physical_audio: true,
                        tts_playing_active,
                        force_bypass_suppressor: false,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                total_vad += u32::from(vad);
                max_out_rms = max_out_rms.max(frame_rms(&cap));
            }
            assert!(
                total_vad == 0 && max_out_rms < 1e-3,
                "res-{freq_hz}Hz-{delay_ms}ms-{burst_coupling}: 静默后未收敛共振单讲突发回声不得漏出: total_vad={total_vad}, max_out_rms={max_out_rms:.6}"
            );
        }
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_startup_barge_in_does_not_inflate_coupling_or_block_quiet_followup() {
        use mozart_core::RAW_SAMPLE_RATE;

        // 9% 耦合（0.015），far_rms = 0.18（0.05..3.0s），启动期强打断（0.2..0.7s, near=0.045）
        // 紧接轻声后续（0.8..2.0s, near=0.008）：coupling_est 不得膨胀，轻声后续必须立即突破。
        let total_frames = 150usize; // 3 s
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.05, 3.0);
        let near_loud = synth_modulated_speech(total_samples, 0.045, 215.0, 3.3, 0.2, 0.7);
        let near_quiet = synth_modulated_speech(total_samples, 0.008, 220.0, 3.1, 0.8, 2.0);
        let delay_samples = (114 * RAW_SAMPLE_RATE as usize) / 1000;

        let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
        let (mut tx, rx) = channel(&telemetry);
        let mut proc = AecProcessor::with_policy(
            default_backend(),
            rx,
            telemetry,
            AecPolicy {
                initial_hw_delay_ms: 72,
                closed_loop_delay: true,
                convergence_guard: true,
            },
        );
        let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
        let mut max_coupling_est = 0.0f32;
        let mut followup_vad = 0u32;
        let mut first_followup_vad_frame: Option<usize> = None;
        let mut followup_gains = Vec::new();

        for f in 0..total_frames {
            let off = f * RAW_SAMPLES;
            let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
            let mut cap = [0.0f32; RAW_SAMPLES];
            for (j, slot) in cap.iter_mut().enumerate() {
                let i = off + j;
                let e = if i >= delay_samples + 400 {
                    0.015
                        * (0.70 * far[i - delay_samples]
                            + 0.25 * far[i - delay_samples - 90]
                            + 0.15 * far[i - delay_samples - 240])
                } else if i >= delay_samples {
                    0.015 * 0.70 * far[i - delay_samples]
                } else {
                    0.0
                };
                *slot = (e + near_loud[i] + near_quiet[i]).clamp(-0.99, 0.99);
            }
            let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
            tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, frame_rms(&rf) > 1e-4);
            proc.process_capture(
                &mut cap,
                CaptureFrameMeta {
                    cap_start_ns,
                    hw_delay_ms: 72,
                    is_physical_audio: true,
                    tts_playing_active: f >= 3,
                    force_bypass_suppressor: false,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |_| {},
            );
            if let Some(c) = proc.suppressor.coupling_est {
                max_coupling_est = max_coupling_est.max(c);
            }
            let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
            if (40..100).contains(&f) {
                if vad == 1 && first_followup_vad_frame.is_none() {
                    first_followup_vad_frame = Some(f);
                }
                followup_vad += u32::from(vad);
                if frame_rms(&near_quiet[off..off + RAW_SAMPLES]) >= 0.004 {
                    followup_gains.push(proc.suppressor.gain);
                }
            }
        }
        let min_followup_g = followup_gains.iter().copied().fold(1.0f32, f32::min);
        assert!(
            max_coupling_est < 0.15,
            "9% 启动期强打断不得把 coupling_est 吸高到膨胀态: max_coupling_est={max_coupling_est:.3}"
        );
        assert!(
            first_followup_vad_frame.is_some_and(|f| f <= 46)
                && followup_vad >= 40
                && min_followup_g >= 0.80,
            "0.8..2.0s 0.008 轻声后续不得被延迟压制: first_vad={first_followup_vad_frame:?}, vad={followup_vad}/60, min_g={min_followup_g:.3}"
        );
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_frame0_shouting_clipping_and_quiet_followup_not_locked_out() {
        use mozart_core::RAW_SAMPLE_RATE;

        let total_frames = 150usize; // 3 s
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.0, 3.0);
        let delay_samples = (114 * RAW_SAMPLE_RATE as usize) / 1000;

        for (label, coupling, max_c_limit) in [
            ("9%-frame0-shout", 0.015f32, 0.15f32),
            ("60%-frame0-shout", 0.10f32, 0.22f32),
        ] {
            for &near_rms in &[0.25f32, 0.40, 0.48, 0.55] {
                let near = synth_modulated_speech(total_samples, near_rms, 215.0, 3.3, 0.0, 1.5);
                let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
                let (mut tx, rx) = channel(&telemetry);
                let mut proc = AecProcessor::with_policy(
                    default_backend(),
                    rx,
                    telemetry,
                    AecPolicy {
                        initial_hw_delay_ms: 72,
                        closed_loop_delay: true,
                        convergence_guard: true,
                    },
                );
                let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
                let mut dt_vad = 0u32;
                let mut max_coupling_est = 0.0f32;
                let mut active_min_g = 1.0f32;

                for f in 0..total_frames {
                    let off = f * RAW_SAMPLES;
                    let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
                    let mut cap = [0.0f32; RAW_SAMPLES];
                    let mut raw_clipped = false;
                    for (j, slot) in cap.iter_mut().enumerate() {
                        let i = off + j;
                        let e = if i >= delay_samples + 400 {
                            coupling
                                * (0.70 * far[i - delay_samples]
                                    + 0.25 * far[i - delay_samples - 90]
                                    + 0.15 * far[i - delay_samples - 240])
                        } else if i >= delay_samples {
                            coupling * 0.70 * far[i - delay_samples]
                        } else {
                            0.0
                        };
                        let sum = e + near[i];
                        if sum.abs() >= CLIP_THRESHOLD {
                            raw_clipped = true;
                        }
                        *slot = sum.clamp(-0.99, 0.99);
                    }
                    let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                    tx.push_timed_broadcast(
                        &rf,
                        42,
                        cap_start_ns + 42_000_000,
                        frame_rms(&rf) > 1e-4,
                    );
                    proc.process_capture(
                        &mut cap,
                        CaptureFrameMeta {
                            cap_start_ns,
                            raw_clipped,
                            hw_delay_ms: 72,
                            is_physical_audio: true,
                            tts_playing_active: true,
                            force_bypass_suppressor: false,
                            ..CaptureFrameMeta::with_epoch(0)
                        },
                        true,
                        |_| {},
                    );
                    let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                    if f < 75 {
                        dt_vad += u32::from(vad);
                        assert_eq!(
                            proc.suppressor.clip_hangover, 0,
                            "{label} near={near_rms} f={f}: 帧0喊叫不得锁存 clip_hangover"
                        );
                        if frame_rms(&near[off..off + RAW_SAMPLES]) >= near_rms * 0.45 {
                            active_min_g = active_min_g.min(proc.suppressor.gain);
                        }
                    }
                    if let Some(c) = proc.suppressor.coupling_est {
                        max_coupling_est = max_coupling_est.max(c);
                    }
                }
                assert!(
                    dt_vad >= 60 && active_min_g >= 0.75 && max_coupling_est < max_c_limit,
                    "{label} near={near_rms}: 帧0高声喊叫不得锁死 (dt_vad={dt_vad}/75, min_g={active_min_g:.3}, max_c={max_coupling_est:.3})"
                );
            }
        }

        // 9% 0.0..0.4s near=0.48 喊叫 -> 紧接 0.4..1.6s near=0.012 轻声后续：必须立即通过。
        let near_shout = synth_modulated_speech(total_samples, 0.48, 215.0, 3.3, 0.0, 0.4);
        let near_quiet = synth_modulated_speech(total_samples, 0.012, 220.0, 3.1, 0.4, 1.6);
        let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
        let (mut tx, rx) = channel(&telemetry);
        let mut proc = AecProcessor::with_policy(
            default_backend(),
            rx,
            telemetry,
            AecPolicy {
                initial_hw_delay_ms: 72,
                closed_loop_delay: true,
                convergence_guard: true,
            },
        );
        let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
        let mut quiet_vad = 0u32;
        let mut quiet_min_g = 1.0f32;
        let mut quiet_max_g = 0.0f32;
        let mut quiet_open_frames = 0u32;
        for f in 0..total_frames {
            let off = f * RAW_SAMPLES;
            let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
            let mut cap = [0.0f32; RAW_SAMPLES];
            let mut raw_clipped = false;
            for (j, slot) in cap.iter_mut().enumerate() {
                let i = off + j;
                let e = if i >= delay_samples + 400 {
                    0.015
                        * (0.70 * far[i - delay_samples]
                            + 0.25 * far[i - delay_samples - 90]
                            + 0.15 * far[i - delay_samples - 240])
                } else if i >= delay_samples {
                    0.015 * 0.70 * far[i - delay_samples]
                } else {
                    0.0
                };
                let sum = e + near_shout[i] + near_quiet[i];
                if sum.abs() >= CLIP_THRESHOLD {
                    raw_clipped = true;
                }
                *slot = sum.clamp(-0.99, 0.99);
            }
            let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
            tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, frame_rms(&rf) > 1e-4);
            proc.process_capture(
                &mut cap,
                CaptureFrameMeta {
                    cap_start_ns,
                    raw_clipped,
                    hw_delay_ms: 72,
                    is_physical_audio: true,
                    tts_playing_active: true,
                    force_bypass_suppressor: false,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |_| {},
            );
            let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
            if (20..80).contains(&f) {
                quiet_vad += u32::from(vad);
                if frame_rms(&near_quiet[off..off + RAW_SAMPLES]) >= 0.005 {
                    quiet_min_g = quiet_min_g.min(proc.suppressor.gain);
                    quiet_max_g = quiet_max_g.max(proc.suppressor.gain);
                    if proc.suppressor.gain >= 0.65 {
                        quiet_open_frames += 1;
                    }
                }
            }
        }
        #[cfg(target_arch = "aarch64")]
        let followup_ok = quiet_vad >= 45 && quiet_open_frames >= 20 && quiet_max_g >= 0.95;
        #[cfg(not(target_arch = "aarch64"))]
        let followup_ok = quiet_vad >= 45 && quiet_min_g >= 0.65 && quiet_max_g >= 0.95;
        assert!(
            followup_ok,
            "帧0喊叫后紧接 0.012 轻声不得被拉高耦合锁死: quiet_vad={quiet_vad}/60, open={quiet_open_frames}, min_g={quiet_min_g:.3}, max_g={quiet_max_g:.3}"
        );
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_unconverged_burst_onset_barge_in_not_crushed() {
        use mozart_core::RAW_SAMPLE_RATE;

        let total_frames = 300usize; // 6 s
        let total_samples = total_frames * RAW_SAMPLES;
        let mut far = vec![0.0f32; total_samples];
        let s_soft0 = (3.70 * RAW_SAMPLE_RATE as f32) as usize;
        let s_soft1 = (4.15 * RAW_SAMPLE_RATE as f32) as usize;
        let s_burst0 = (4.50 * RAW_SAMPLE_RATE as f32) as usize;
        let s_burst1 = (5.50 * RAW_SAMPLE_RATE as f32) as usize;
        for (i, slot) in far.iter_mut().enumerate() {
            let t = i as f32 / RAW_SAMPLE_RATE as f32;
            if (s_soft0..s_soft1).contains(&i) {
                *slot = 0.22 * (2.0 * std::f32::consts::PI * 240.0 * t).sin();
            } else if (s_burst0..s_burst1).contains(&i) {
                *slot = 0.28 * (2.0 * std::f32::consts::PI * 1100.0 * t).sin();
            }
        }
        let delay_samples = (114 * RAW_SAMPLE_RATE as usize) / 1000;

        for (label, coupling, near_levels, min_g_req) in [
            ("9%-burst-onset", 0.015f32, &[0.008f32, 0.015][..], 0.75f32),
            ("60%-burst-onset", 0.10f32, &[0.015f32, 0.025][..], 0.70f32),
        ] {
            for &near_rms in near_levels {
                let near = synth_modulated_speech(total_samples, near_rms, 215.0, 3.3, 4.50, 5.50);
                let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
                let (mut tx, rx) = channel(&telemetry);
                let mut proc = AecProcessor::with_policy(
                    default_backend(),
                    rx,
                    telemetry,
                    AecPolicy {
                        initial_hw_delay_ms: 72,
                        closed_loop_delay: true,
                        convergence_guard: true,
                    },
                );
                let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
                let mut dt_vad = 0u32;
                let mut opened = false;
                let mut gains = Vec::new();
                let mut last_tts_frame = None;

                for f in 0..total_frames {
                    let off = f * RAW_SAMPLES;
                    let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
                    let is_tts = frame_rms(&rf) > 1e-4;
                    if is_tts {
                        last_tts_frame = Some(f);
                    }
                    let tts_playing_active = last_tts_frame.is_some_and(|lf| f - lf <= 15);
                    let mut cap = [0.0f32; RAW_SAMPLES];
                    for (j, slot) in cap.iter_mut().enumerate() {
                        let i = off + j;
                        let e = if i >= delay_samples + 200 {
                            let c = if i >= s_burst0 { coupling } else { 0.03 * coupling / 0.16 };
                            c * (0.75 * far[i - delay_samples] + 0.25 * far[i - delay_samples - 48])
                        } else {
                            0.0
                        };
                        *slot = (e + near[i] + 0.0001 * ((j as f32 * 0.41).sin())).clamp(-0.99, 0.99);
                    }
                    let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                    tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, is_tts);
                    proc.process_capture(
                        &mut cap,
                        CaptureFrameMeta {
                            cap_start_ns,
                            hw_delay_ms: 72,
                            is_physical_audio: true,
                            tts_playing_active,
                            force_bypass_suppressor: false,
                            ..CaptureFrameMeta::with_epoch(0)
                        },
                        true,
                        |_| {},
                    );
                    let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                    if (225..275).contains(&f) {
                        dt_vad += u32::from(vad);
                        let g = proc.suppressor.gain;
                        if g >= 0.50 {
                            opened = true;
                        }
                        if opened
                            && f >= 227
                            && frame_rms(&near[off..off + RAW_SAMPLES]) >= near_rms * 0.45
                            && frame_rms(&cap) >= 0.0008
                        {
                            gains.push(g);
                        }
                    }
                }
                let active_min_g = gains.iter().copied().fold(1.0f32, f32::min);
                assert!(
                    dt_vad >= 40 && opened && !gains.is_empty() && active_min_g >= min_g_req,
                    "{label} near={near_rms}: 未收敛突发起点双讲不得被 burst_guard 压碎 (dt_vad={dt_vad}/50, n_gains={}, min_g={active_min_g:.3})",
                    gains.len()
                );
            }
        }
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_breathy_double_talk_and_utterance_pause_onset_preserved() {
        use mozart_core::RAW_SAMPLE_RATE;

        let total_frames = 250usize; // 5 s
        let total_samples = total_frames * RAW_SAMPLES;
        let delay_samples = (114 * RAW_SAMPLE_RATE as usize) / 1000;

        // 1. 9% 持续非重复气音摩擦音 (0.006, 0.008) 4-tap RIR 双讲。
        let far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.1, 5.0);
        for &breathy_rms in &[0.006f32, 0.008] {
            let mut near_breathy = vec![0.0f32; total_samples];
            let mut rng = 0x9E3779B9u32 ^ breathy_rms.to_bits();
            let mut prev = 0.0f32;
            let s0 = (2.5 * RAW_SAMPLE_RATE as f32) as usize;
            let s1 = (4.0 * RAW_SAMPLE_RATE as f32) as usize;
            for slot in &mut near_breathy[s0..s1] {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                let white = (rng >> 9) as f32 / 8388608.0 - 1.0;
                *slot = white - 0.75 * prev;
                prev = white;
            }
            let r = frame_rms(&near_breathy[s0..s1]);
            let scale = breathy_rms / r.max(1e-6);
            for slot in &mut near_breathy[s0..s1] {
                *slot *= scale;
            }

            let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
            let (mut tx, rx) = channel(&telemetry);
            let mut proc = AecProcessor::with_policy(
                default_backend(),
                rx,
                telemetry,
                AecPolicy {
                    initial_hw_delay_ms: 72,
                    closed_loop_delay: true,
                    convergence_guard: true,
                },
            );
            let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
            let mut vad_hits = 0u32;
            let mut max_g = 0.0f32;
            for f in 0..total_frames {
                let off = f * RAW_SAMPLES;
                let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
                let mut cap = [0.0f32; RAW_SAMPLES];
                for (j, slot) in cap.iter_mut().enumerate() {
                    let i = off + j;
                    let e = if i >= delay_samples + 400 {
                        0.015
                            * (0.70 * far[i - delay_samples]
                                + 0.25 * far[i - delay_samples - 90]
                                + 0.15 * far[i - delay_samples - 240]
                                + 0.08 * far[i - delay_samples - 380])
                    } else if i >= delay_samples {
                        0.015 * 0.70 * far[i - delay_samples]
                    } else {
                        0.0
                    };
                    *slot = (e + near_breathy[i]).clamp(-0.99, 0.99);
                }
                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, frame_rms(&rf) > 1e-4);
                proc.process_capture(
                    &mut cap,
                    CaptureFrameMeta {
                        cap_start_ns,
                        hw_delay_ms: 72,
                        is_physical_audio: true,
                        tts_playing_active: f >= 5,
                        force_bypass_suppressor: false,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                if (125..200).contains(&f) {
                    vad_hits += u32::from(vad);
                    max_g = max_g.max(proc.suppressor.gain);
                }
            }
            #[cfg(target_arch = "aarch64")]
            let min_breathy_vad = 38u32;
            #[cfg(not(target_arch = "aarch64"))]
            let min_breathy_vad = 55u32;
            assert!(
                vad_hits >= min_breathy_vad && max_g >= 0.85,
                "9% breathy={breathy_rms}: 播报期轻气音双讲不得被过度吞音 (vad={vad_hits}/75, max_g={max_g:.3})"
            );
        }

        // 2. Utterance 1 (0.1..1.5s) -> 1.2s pause -> Utterance 2 (2.7..4.2s) 起音打断。
        let mut far_u12 = vec![0.0f32; total_samples];
        let u1 = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.1, 1.5);
        let u2 = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 2.7, 4.2);
        for i in 0..total_samples {
            far_u12[i] = u1[i] + u2[i];
        }
        for (label, coupling, near_rms) in [
            ("9%-u1u2-0.008", 0.015f32, 0.008f32),
            ("9%-u1u2-0.015", 0.015f32, 0.015f32),
            ("60%-u1u2-0.015", 0.10f32, 0.015f32),
        ] {
            let near = synth_modulated_speech(total_samples, near_rms, 215.0, 3.3, 2.7, 4.2);
            let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
            let (mut tx, rx) = channel(&telemetry);
            let mut proc = AecProcessor::with_policy(
                default_backend(),
                rx,
                telemetry,
                AecPolicy {
                    initial_hw_delay_ms: 72,
                    closed_loop_delay: true,
                    convergence_guard: true,
                },
            );
            let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();
            let mut dt_vad = 0u32;
            let mut active_min_g = 1.0f32;
            let mut last_tts_frame = None;
            for f in 0..total_frames {
                let off = f * RAW_SAMPLES;
                let rf: [f32; RAW_SAMPLES] = far_u12[off..off + RAW_SAMPLES].try_into().unwrap();
                let is_tts = frame_rms(&rf) > 1e-4;
                if is_tts {
                    last_tts_frame = Some(f);
                }
                let tts_playing_active = last_tts_frame.is_some_and(|lf| f - lf <= 15);
                let mut cap = [0.0f32; RAW_SAMPLES];
                for (j, slot) in cap.iter_mut().enumerate() {
                    let i = off + j;
                    let e = if i >= delay_samples + 400 {
                        coupling
                            * (0.70 * far_u12[i - delay_samples]
                                + 0.25 * far_u12[i - delay_samples - 90]
                                + 0.15 * far_u12[i - delay_samples - 240])
                    } else if i >= delay_samples {
                        coupling * 0.70 * far_u12[i - delay_samples]
                    } else {
                        0.0
                    };
                    *slot = (e + near[i]).clamp(-0.99, 0.99);
                }
                let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
                tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, is_tts);
                proc.process_capture(
                    &mut cap,
                    CaptureFrameMeta {
                        cap_start_ns,
                        hw_delay_ms: 72,
                        is_physical_audio: true,
                        tts_playing_active,
                        force_bypass_suppressor: false,
                        ..CaptureFrameMeta::with_epoch(0)
                    },
                    true,
                    |_| {},
                );
                let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
                if (135..210).contains(&f) {
                    dt_vad += u32::from(vad);
                    if f >= 137 && frame_rms(&near[off..off + RAW_SAMPLES]) >= near_rms * 0.45 {
                        active_min_g = active_min_g.min(proc.suppressor.gain);
                    }
                }
            }
            assert!(
                dt_vad >= 65 && active_min_g >= 0.75,
                "{label}: 句间停顿后第2句起音双讲打断必须保持高增益 (dt_vad={dt_vad}/75, min_g={active_min_g:.3})"
            );
        }
    }

    #[cfg(has_aec3)]
    #[test]
    fn real_aec3_closed_loop_delay_jump_176_to_114ms_recovers_and_suppresses() {
        use mozart_core::RAW_SAMPLE_RATE;

        let telemetry = Arc::new(AecTelemetry::new(default_backend_name()));
        let (mut tx, rx) = channel(&telemetry);
        let mut proc = AecProcessor::with_policy(
            default_backend(),
            rx,
            telemetry.clone(),
            AecPolicy {
                initial_hw_delay_ms: 134,
                closed_loop_delay: true,
                convergence_guard: true,
            },
        );
        let mut analyzer = mozart_dsp::InputFrameAnalyzer::default();

        let total_frames = 500usize; // 10 s
        let jump_frame = 250usize;
        let total_samples = total_frames * RAW_SAMPLES;
        let far = synth_modulated_speech(total_samples, 0.18, 135.0, 2.8, 0.2, 10.0);
        let d1 = (176 * RAW_SAMPLE_RATE as usize) / 1000;
        let d2 = (114 * RAW_SAMPLE_RATE as usize) / 1000;
        let jump_sample = jump_frame * RAW_SAMPLES;

        let mut post_jump_sq = 0.0f64;
        let mut post_jump_cnt = 0usize;
        let mut steady_jump_vad = 0u32;
        for f in 0..total_frames {
            let off = f * RAW_SAMPLES;
            let rf: [f32; RAW_SAMPLES] = far[off..off + RAW_SAMPLES].try_into().unwrap();
            let mut cap = [0.0f32; RAW_SAMPLES];
            for (j, slot) in cap.iter_mut().enumerate() {
                let i = off + j;
                let d = if i < jump_sample { d1 } else { d2 };
                *slot = if i >= d + 8 {
                    0.10 * (0.80 * far[i - d] + 0.20 * far[i - d - 4])
                } else {
                    0.0
                };
            }
            let cap_start_ns = 1_000_000_000 + (f as u64) * 20_000_000;
            tx.push_timed_broadcast(&rf, 42, cap_start_ns + 42_000_000, true);
            proc.process_capture(
                &mut cap,
                CaptureFrameMeta {
                    cap_start_ns,
                    hw_delay_ms: 134,
                    is_physical_audio: true,
                    tts_playing_active: f >= 10,
                    force_bypass_suppressor: false,
                    ..CaptureFrameMeta::with_epoch(0)
                },
                true,
                |_| {},
            );
            let vad = analyze_48k_vad(&mut analyzer, &cap, f as u32);
            if f >= 420 {
                steady_jump_vad += u32::from(vad);
                let r = frame_rms(&cap);
                post_jump_sq += f64::from(r) * f64::from(r);
                post_jump_cnt += 1;
            }
        }

        let st = telemetry.status(true);
        let stream_delay = st.stream_delay_ms.unwrap_or(0);
        let post_jump_rms = (post_jump_sq / post_jump_cnt as f64).sqrt();
        assert!(
            (104..=122).contains(&stream_delay),
            "176->114ms 反向延时跳变必须收敛到 [104..122]，实际 stream_delay_ms={stream_delay:?}, resets={}",
            st.resets
        );
        assert!(
            st.resets >= 2 && post_jump_rms < 1e-3 && steady_jump_vad == 0,
            "反向跳变恢复后必须压制回声 < 1e-3 且无误触发: resets={}, post_jump_rms={post_jump_rms:.6}, vad={steady_jump_vad}",
            st.resets
        );
    }

    #[test]
    fn suppressor_hot_path_zero_alloc_and_latency_budget() {
        assert!(
            std::mem::size_of::<AecProcessor>() < 4096,
            "AecProcessor 栈体积必须保持紧凑 (< 4 KB)，实际 {} bytes",
            std::mem::size_of::<AecProcessor>()
        );
        assert!(
            std::mem::size_of::<ResidualEchoSuppressor>() < 1024,
            "ResidualEchoSuppressor 栈体积必须保持紧凑 (< 1 KB)，实际 {} bytes",
            std::mem::size_of::<ResidualEchoSuppressor>()
        );

        let mut sup = ResidualEchoSuppressor::new();
        let mut far_16k = [0.0f32; FAR_16K_SAMPLES];
        let mut pre_16k = [0.0f32; FAR_16K_SAMPLES];
        for (i, slot) in far_16k.iter_mut().enumerate() {
            let t = i as f32 / 16_000.0;
            *slot = 0.20 * (2.0 * std::f32::consts::PI * 300.0 * t).sin();
            pre_16k[i] = 0.15 * (2.0 * std::f32::consts::PI * 520.0 * t).sin();
        }
        let mut pcm = [0.0f32; RAW_SAMPLES];
        for (i, slot) in pcm.iter_mut().enumerate() {
            let t = i as f32 / 48_000.0;
            *slot = 0.015 * (2.0 * std::f32::consts::PI * 520.0 * t).sin();
        }

        // 预热 16 帧远端参考。
        for _ in 0..16 {
            let mut tmp = pcm;
            sup.process(
                &mut tmp,
                true,
                true,
                false,
                true,
                0.15,
                114,
                0.10,
                0.015,
                &pre_16k,
                &far_16k,
                false,
                BackendStats {
                    delay_ms: Some(150),
                    erle_db: Some(0.2),
                    erl_db: Some(-30.0),
                    residual_echo_likelihood: Some(0.1),
                    ..Default::default()
                },
                50,
            );
        }

        // 测量最坏情况（触发 4 kHz 宽窗口回退）200 帧耗时。
        let t0 = std::time::Instant::now();
        let n_frames = 200;
        for _ in 0..n_frames {
            let mut tmp = pcm;
            sup.process(
                &mut tmp,
                true,
                true,
                false,
                true,
                0.15,
                114,
                0.10,
                0.015,
                &pre_16k,
                &far_16k,
                false,
                BackendStats {
                    delay_ms: Some(150),
                    erle_db: Some(0.2),
                    erl_db: Some(-30.0),
                    residual_echo_likelihood: Some(0.1),
                    ..Default::default()
                },
                50,
            );
        }
        let per_frame_ms = t0.elapsed().as_secs_f64() * 1000.0 / n_frames as f64;
        let budget_ms = if cfg!(debug_assertions) { 15.0 } else { 0.5 };
        assert!(
            per_frame_ms < budget_ms,
            "热路径每帧延迟超预算: {per_frame_ms:.4} ms/frame (budget={budget_ms} ms)"
        );
    }
}
