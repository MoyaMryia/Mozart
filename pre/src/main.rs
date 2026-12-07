//! mozart-pre：音频前端进程（SPEC-02 / SPEC-05）。
//! 线程结构：采集（ALSA 或测试文件攒块→环）→ 处理（DSP 全链：80 Hz 高通 + WOLA 谱降噪
//! + gate/AGC/limiter → 主干环；主干同帧打包 16 kHz InputFrame 按配置消费者列表
//! 恒定发送到各 input_socket）→ 播放（扬声器分时：播报优先，空窗 holdoff 恢复
//! 实时；实时按路由/静音状态机→淡变→ALSA 写，rvc 路由取 AI 接收环，direct
//! 路由排空计数）；接收线程独立收 rvc 输出帧入 AI 环、TTS 播报帧入播报环；
//! 控制线程独立服务 SEQPACKET。
//! 发送恒定不停（旧 main.c L11「AI 路径永不停」）：路由只决定播放源，
//! 不停发输入帧。受文件接管影响的消费者（file_mode_affected，默认 rvc）
//! 受 daemon 单一权威门控（SPEC-04）：仅 daemon 断言实时态
//! （mode_asserted && !file_mode）才发 input_socket；启动/重启静默等断言，
//! 不单边 reclaim。文件接管（SPEC-03 状态门控交接）期间停发、输出 socket
//! 释放给 daemon。其余消费者（默认 asr）与主干直出恒跑不受门控。
//! 发送侧惰性建链，pre 启动不依赖消费者生命周期。
//! DSP 级开关运行时经 SetDsp 生效：控制线程写目标原子，处理线程逐帧应用。
//! 停止：SIGTERM/SIGINT 置停止标志，各线程在时限内退出；启动阶段 ALSA 设备打开失败
//! 记录 last_error 并进入待机（按指数退避自动重连当前设备），保留控制面在线；运行中支持经 `PRE_SET_DEVICE` 热替换 ALSA 句柄（失败保留旧设备），物理拔线等致命错误退出由 daemon 退避重启。

mod aec;
mod aec_probe;
mod ai;
mod alsa_stream;
mod capture;
mod control;
mod denoise;
mod file_capture;
mod mixer;
mod playback;
mod route;
mod state;

use alsa::Direction;
use mozart_core::config::{ensure_run_dir, validate_device_name, Config};
use mozart_core::dgram::FrameSocket;
use mozart_core::ring::Ring;
use mozart_core::thread::{bind_socket as bind_control_socket, guard_panic, spawn_thread};
use mozart_core::{OutputFrame, RawFrame};
use state::Shared;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 主干环（处理 → 播放）容量：8 帧，与采集环默认同量级；未配置化（YAGNI，Task 3/4 复核）。
const TRUNK_QUEUE_FRAMES: usize = 8;
/// 处理线程出队等待步长：超时后检查停止标志。
const PROCESS_POLL: Duration = Duration::from_millis(100);
/// 采播线程实时调度优先级（SCHED_FIFO 10；systemd 需配 LimitRTPRIO=50）。
const RT_SCHED_PRIORITY: libc::c_int = 10;

fn try_set_realtime_fifo(priority: libc::c_int) -> io::Result<()> {
    // SAFETY: sched_param 零初始化并写入优先级；pthread_self() 返回当前调用线程句柄。
    unsafe {
        let mut param: libc::sched_param = std::mem::zeroed();
        param.sched_priority = priority;
        let rc = libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param);
        if rc == 0 {
            Ok(())
        } else {
            // POSIX pthread_setschedparam 直接返回 errno，而非写入 thread-local errno。
            Err(io::Error::from_raw_os_error(rc))
        }
    }
}

fn enable_realtime_scheduling_with(
    role: &str,
    shared: &Shared,
    set_fifo: impl FnOnce() -> io::Result<()>,
) {
    if let Err(err) = set_fifo() {
        let msg = format!(
            "{role} realtime scheduling (SCHED_FIFO prio {RT_SCHED_PRIORITY}) unavailable: {err}; continuing with default scheduling"
        );
        eprintln!("mozart-pre: {msg}");
        if shared
            .status(crate::state::QueueReadout::default())
            .last_error
            .is_none()
        {
            shared.set_last_error(&msg);
        }
    }
}

pub(crate) fn enable_realtime_scheduling(role: &str, shared: &Shared) {
    enable_realtime_scheduling_with(role, shared, || try_set_realtime_fifo(RT_SCHED_PRIORITY));
}

/// 停止标志：信号处理器与各线程共用。
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: libc::c_int) {
    // 只做原子存储，异步信号安全。
    STOP.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    // SAFETY: handler 只做原子存储；signal 其余语义不受影响。
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
}

/// 生成 8 位十六进制启动号：优先 /dev/urandom，失败兜底时间+pid。
/// 每次进程启动唯一，GetStatus 上报供 daemon 识别 pre 重启并重新断言模式
/// （SPEC-04 单一权威对账，与 asr 启动号同一纪律）。
fn new_startup_id() -> String {
    let mut bytes = [0u8; 4];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok()
    {
        return bytes.iter().map(|b| format!("{b:02x}")).collect();
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mixed = nanos ^ ((std::process::id() as u64) << 32);
    format!("{:08x}", mixed as u32)
}

struct Args {
    socket: PathBuf,
    config: Option<PathBuf>,
    effective_enhance: Option<Option<mozart_core::config::EnhanceConfig>>,
    effective_dsp: Option<mozart_core::config::PreDspConfig>,
    effective_denoise_backend: Option<mozart_core::denoise::DenoiseBackend>,
    effective_aec: Option<bool>,
    effective_capture_gain_db: Option<f32>,
    effective_capture_device: Option<String>,
    effective_playback_device: Option<String>,
    aec_probe: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    parse_args_from(std::env::args().skip(1))
}

fn parse_args_from(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut socket = None;
    let mut config = None;
    let mut effective_enhance = None;
    let mut effective_dsp = None;
    let mut effective_denoise_backend = None;
    let mut effective_aec = None;
    let mut effective_capture_gain_db = None;
    let mut effective_capture_device = None;
    let mut effective_playback_device = None;
    let mut aec_probe = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                socket = Some(PathBuf::from(args.next().ok_or("--socket needs a path")?));
            }
            "--config" => {
                config = Some(PathBuf::from(args.next().ok_or("--config needs a path")?));
            }
            "--effective-enhance" => {
                let json = args.next().ok_or("--effective-enhance needs JSON")?;
                effective_enhance = Some(
                    serde_json::from_str(&json)
                        .map_err(|err| format!("--effective-enhance: {err}"))?,
                );
            }
            "--effective-aec" => {
                let json = args.next().ok_or("--effective-aec needs JSON")?;
                let aec: mozart_core::ctl::schema::AecSetRequest =
                    serde_json::from_str(&json).map_err(|err| format!("--effective-aec: {err}"))?;
                effective_aec = Some(aec.enabled);
            }
            "--effective-capture-gain-db" => {
                let raw = args
                    .next()
                    .ok_or("--effective-capture-gain-db needs a number")?;
                let db: f32 = raw
                    .parse()
                    .map_err(|err| format!("--effective-capture-gain-db: {err}"))?;
                mozart_core::config::validate_capture_gain_db(db)
                    .map_err(|err| format!("--effective-capture-gain-db: {err}"))?;
                effective_capture_gain_db = Some(db);
            }
            "--effective-dsp" => {
                let json = args.next().ok_or("--effective-dsp needs JSON")?;
                let dsp: mozart_core::ctl::schema::DspSetRequest =
                    serde_json::from_str(&json).map_err(|err| format!("--effective-dsp: {err}"))?;
                effective_dsp = Some(mozart_core::config::PreDspConfig {
                    denoise: dsp.denoise,
                    backend: None,
                    gate: dsp.gate,
                    agc: dsp.agc,
                    limiter: dsp.limiter,
                });
            }
            "--effective-denoise-backend" => {
                let raw = args
                    .next()
                    .ok_or("--effective-denoise-backend needs a backend id")?;
                effective_denoise_backend = Some(
                    mozart_core::denoise::DenoiseBackend::parse(&raw).ok_or_else(|| {
                        format!("--effective-denoise-backend: unknown backend '{raw}'")
                    })?,
                );
            }
            "--effective-capture-device" => {
                let dev = args
                    .next()
                    .ok_or("--effective-capture-device needs a device")?;
                validate_device_name(&dev, "pre.capture_device")
                    .map_err(|err| format!("--effective-capture-device: {err}"))?;
                effective_capture_device = Some(dev);
            }
            "--effective-playback-device" => {
                let dev = args
                    .next()
                    .ok_or("--effective-playback-device needs a device")?;
                validate_device_name(&dev, "pre.playback_device")
                    .map_err(|err| format!("--effective-playback-device: {err}"))?;
                effective_playback_device = Some(dev);
            }
            "--aec-probe" => {
                aec_probe = Some(PathBuf::from(
                    args.next().ok_or("--aec-probe needs a new directory")?,
                ));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Args {
        socket: socket.ok_or("missing required argument: --socket <path>")?,
        config,
        effective_enhance,
        effective_dsp,
        effective_denoise_backend,
        effective_aec,
        effective_capture_gain_db,
        effective_capture_device,
        effective_playback_device,
        aec_probe,
    })
}

#[derive(Clone, Copy, Default)]
struct AecFrameContext {
    playback_active: bool,
    hw_delay_ms: u16,
    is_physical_audio: bool,
    tts_playing_active: bool,
    force_bypass_suppressor: bool,
}

#[allow(clippy::too_many_arguments)]
fn process_captured_frame(
    pipeline: &mut mozart_dsp::TrunkProcessor,
    denoiser: &mut denoise::DenoiseProcessor,
    aec: &mut aec::AecProcessor,
    frame: &mut RawFrame,
    effective_cap_epoch: u64,
    gain_epoch: u64,
    gain_db: f32,
    cap_start_ns: u64,
    aec_ctx: AecFrameContext,
    aec_on: bool,
) -> Option<f32> {
    let mut raw_pcm = frame.pcm;
    let raw_clipped = raw_pcm.iter().any(|&s| s.abs() >= aec::CLIP_THRESHOLD);
    if gain_db.abs() > 1e-4 {
        let gain = mixer::linear_gain(gain_db);
        for sample in &mut raw_pcm {
            *sample *= gain;
        }
        frame.pcm = raw_pcm;
    }
    let aec_meta = aec::CaptureFrameMeta {
        capture_epoch: effective_cap_epoch,
        gain_epoch,
        cap_start_ns,
        raw_clipped,
        playback_active: aec_ctx.playback_active,
        hw_delay_ms: aec_ctx.hw_delay_ms,
        is_physical_audio: aec_ctx.is_physical_audio,
        tts_playing_active: aec_ctx.tts_playing_active,
        force_bypass_suppressor: aec_ctx.force_bypass_suppressor,
    };
    let conf = denoiser.process_trunk_frame(pipeline, frame, |pcm| {
        aec.process_capture(pcm, aec_meta, aec_on, |err| {
            eprintln!("mozart-pre: {err}");
        });
    });
    // 钳位后移至 AEC 与降噪之后，保留线性余量给高通与 AEC，防止正增益削波非线性失真破坏 AEC3 收敛。
    let mut out_pcm = frame.pcm;
    for sample in &mut out_pcm {
        *sample = sample.clamp(
            -mozart_core::INPUT_PCM_ABS_MAX,
            mozart_core::INPUT_PCM_ABS_MAX,
        );
    }
    frame.pcm = out_pcm;
    conf
}

/// 处理线程：采集环 → DSP 全链 → 主干环 + 16 kHz 打包恒定发送。
/// DSP 在采集环之后、direct 分支之前——direct 取的 48 kHz 主干含 DSP，
/// 与旧实现一致。发送不随路由停发（旧 main.c L11）；同一 InputFrame 恒发到
/// 配置消费者列表的各输入支路，各自惰性建链、独立丢弃计数。
/// 受文件接管影响的消费者例外（SPEC-04 单一权威 + SPEC-03 状态门控交接）：
/// 仅 daemon 已断言实时态（mode_asserted && !file_mode）才发；未断言
/// （启动/重启）或文件接管期间停发。其余消费者与主干直出恒跑。
/// DSP 级开关：启动取 [pre.dsp] 基线，运行中 SetDsp 写目标原子，
/// 此处逐帧读、变化时应用（denoise 重新启用在 Dsp 内重置 WOLA 状态）。
fn process_thread(
    capture_ring: Arc<Ring<capture::CapturedFrame>>,
    trunk: Arc<Ring<RawFrame>>,
    shared: Arc<Shared>,
    mut senders: Vec<ai::Sender>,
    ref_rx: aec::RefReceiver,
) -> Result<(), String> {
    // DSP 与同层降噪状态均为定长/预分配结构，构造后热路径零分配。
    let (switches, backend, _) = shared.full_dsp_snapshot();
    let mut applied_switches = switches;
    let mut pipeline = mozart_dsp::TrunkProcessor::new(
        switches.gate,
        switches.agc,
        switches.limiter,
    );
    let mut denoiser = denoise::DenoiseProcessor::new(
        mozart_core::denoise::DenoiseMode::from_parts(switches.denoise, backend),
    );
    let mut aec = aec::AecProcessor::with_policy(
        aec::default_backend(),
        ref_rx,
        shared.aec_telemetry(),
        shared.aec_policy(),
    );
    let mut last_capture_epoch = 0u64;
    let mut last_capture_idx: Option<u32> = None;
    let mut local_capture_bump = 0u64;
    while !STOP.load(Ordering::Relaxed) {
        if let Some(captured) = capture_ring.pop(Some(PROCESS_POLL)) {
            let mut frame = captured.frame;
            let source_active = captured.rvc_ai_active;
            let frame_idx = frame.meta.frame_idx;
            if captured.capture_epoch != last_capture_epoch {
                last_capture_epoch = captured.capture_epoch;
                last_capture_idx = Some(frame_idx);
            } else if let Some(prev_idx) = last_capture_idx {
                if frame_idx != prev_idx.wrapping_add(1) {
                    local_capture_bump = local_capture_bump.wrapping_add(1);
                }
                last_capture_idx = Some(frame_idx);
            } else {
                last_capture_idx = Some(frame_idx);
            }
            let effective_cap_epoch = captured.capture_epoch.wrapping_add(local_capture_bump);
            let (target_switches, target_backend, epoch) = shared.full_dsp_snapshot();
            if target_switches != applied_switches {
                pipeline.set_shaping(
                    target_switches.gate,
                    target_switches.agc,
                    target_switches.limiter,
                );
                applied_switches = target_switches;
            }
            denoiser.sync(
                mozart_core::denoise::DenoiseMode::from_parts(
                    target_switches.denoise,
                    target_backend,
                ),
                effective_cap_epoch,
            );
            let aec_on = shared.aec_enabled();
            // 先读 gain_epoch 再读 capture_gain_db，与 apply_capture_gain_db 的写序对称。
            let gain_epoch = shared.aec_gain_epoch();
            let gain_db = shared.capture_gain_db();
            let (hw_delay_ms, is_physical_audio) = shared.aec_device_delay();
            let aec_ctx = AecFrameContext {
                playback_active: shared.is_playback_active(),
                hw_delay_ms,
                is_physical_audio,
                tts_playing_active: shared.is_tts_playing_active(crate::capture::now_ns()),
                force_bypass_suppressor: shared.playout_policy()
                    == mozart_core::ctl::schema::PlayoutPolicy::RealtimeOnly,
            };
            let conf = process_captured_frame(
                &mut pipeline,
                &mut denoiser,
                &mut aec,
                &mut frame,
                effective_cap_epoch,
                gain_epoch,
                gain_db,
                captured.cap_start_ns,
                aec_ctx,
                aec_on,
            );
            let input_frame = pipeline.pack_frame(&frame, conf);
            trunk.push(frame);
            // 受文件接管影响的消费者仅在 daemon 已断言实时态时发送
            // （SPEC-04 单一权威）：未断言（启动/重启）或文件接管期间停发。
            let item = denoiser.build_work_item(
                input_frame,
                frame.meta.frame_idx,
                source_active,
                captured.file_generation,
                epoch.wrapping_add(captured.capture_epoch),
            );
            if let Some(enhance) = &shared.enhancement {
                enhance.queue.push(item);
            } else {
                denoise::fanout(&item, &shared, &mut senders);
            }
        }
    }
    Ok(())
}

/// 设备线程致命错误传播（审查修正点）：返回 Err 前先置停止标志。
/// main 按固定顺序 join；只靠 main 在 join 结果里补置时，排在死亡线程
/// 之前的健康线程（如 playback 先死时的 capture）不会退出，main 永远
/// 阻塞在它的 join 上。设备线程必须自己传播停止，其余线程才能有序退出。
/// 逻辑见 core::thread；停止标志经参数传入（设备线程绑定全局 STOP）。
fn stop_on_fatal(stop: &AtomicBool, result: Result<(), String>) -> Result<(), String> {
    mozart_core::thread::stop_on_fatal(stop, result)
}

/// 依序回收线程。线程返回 Err（致命设备错误、无进展降级）或 panic 时
/// 置停止标志，让其余线程在时限内退出，主线程得以收尾并失败退出；
/// daemon 按退避重启。逻辑见 core::thread，
/// 绑定本进程全局 STOP；设备线程返回 Err 前已自置标志，此处幂等补置兜底。
fn join_threads(handles: Vec<(&'static str, JoinHandle<Result<(), String>>)>) -> Option<String> {
    mozart_core::thread::join_threads(&STOP, handles)
}

/// run_dir/pre.lock 独占锁（SPEC-02）：与 daemon 的 daemon.lock 同一模式。
/// File 存活期间持锁，进程退出（含崩溃）由内核释放；不删锁文件，避免删除后
/// 新 inode 让第三实例拿到锁的竞态。
fn lock_instance(config: &Config) -> io::Result<File> {
    ensure_run_dir(&config.daemon.run_dir).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("prepare {}: {err}", config.daemon.run_dir.display()),
        )
    })?;
    let path = config.daemon.run_dir.join("pre.lock");
    let file = OpenOptions::new().create(true).write(true).open(&path)?;
    file.try_lock().map_err(|err| match err {
        std::fs::TryLockError::WouldBlock => {
            io::Error::new(io::ErrorKind::AddrInUse, "pre already running")
        }
        std::fs::TryLockError::Error(source) => source,
    })?;
    Ok(file)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("mozart-pre: {message}");
            eprintln!(
                "usage: mozart-pre --socket <path> [--config <path>] [--aec-probe <new-directory>]"
            );
            return ExitCode::from(2);
        }
    };
    // 入口校验一次：[pre] 设备名与队列容量在 Config::load 内完成。
    let config = match Config::load(args.config.as_deref()).and_then(|mut config| {
        if let Some(effective) = args.effective_enhance {
            config.apply_effective_enhance(effective)?;
        }
        if let Some(effective) = args.effective_dsp {
            let preserved_backend = config.pre.dsp.backend;
            config.pre.dsp = effective;
            if config.pre.dsp.backend.is_none() {
                config.pre.dsp.backend = preserved_backend;
            }
        }
        if let Some(backend) = args.effective_denoise_backend {
            config.pre.dsp.backend = Some(backend);
        }
        config.validate_denoise_backend(config.pre.dsp.backend, config.enhance.as_ref())?;
        if let Some(enabled) = args.effective_aec {
            config.pre.aec.enabled = enabled;
        }
        if let Some(db) = args.effective_capture_gain_db {
            config.pre.capture_gain_db = db;
        }
        if let Some(capture) = args.effective_capture_device {
            config.pre.capture_device = capture;
        }
        if let Some(playback) = args.effective_playback_device {
            config.pre.playback_device = playback;
        }
        Ok(config)
    }) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("mozart-pre: {err}");
            return ExitCode::FAILURE;
        }
    };

    // 锁文件防重复实例（SPEC-02）：先于 socket 绑定与 ALSA 打开拿锁，
    // 拿不到说明已有实例在跑，报错退出；锁持有到进程退出。
    let _lock = match lock_instance(&config) {
        Ok(lock) => lock,
        Err(err) => {
            eprintln!("mozart-pre: {err}");
            return ExitCode::FAILURE;
        }
    };

    let probe_enabled = args.aec_probe.is_some();
    if probe_enabled && config.pre.capture_file.is_some() {
        eprintln!("mozart-pre: --aec-probe requires ALSA capture, not capture_file");
        return ExitCode::FAILURE;
    }
    install_signal_handlers();

    // 文件采集源时状态报告文件路径（SPEC-02），否则报告 ALSA 设备名。
    let capture_label = match &config.pre.capture_file {
        Some(path) => path.display().to_string(),
        None => config.pre.capture_device.clone(),
    };
    // 消费者列表（SPEC-02 分发配置化）：显式 [[pre.consumers]] 优先，
    // 未设置回退 rvc+asr 两支路（Config::pre_consumers）。
    let consumers = config.pre_consumers();
    let mut shared = Shared::new(
        capture_label,
        config.pre.playback_device.clone(),
        new_startup_id(),
        consumers.clone(),
        state::DspSwitches::from_config(&config.pre.dsp),
    );
    shared.set_aec_enabled(config.pre.aec.enabled);
    shared.init_aec_config(&config.pre.aec, config.pre.capture_file.is_some());
    shared.set_capture_gain_db(config.pre.capture_gain_db);
    if std::env::var_os(mozart_core::ctl::schema::SUPERVISED_PLAYOUT_ENV).is_some() {
        shared.set_playout_policy(mozart_core::ctl::schema::PlayoutPolicy::Silent);
        shared.speech_cutoff.store(mozart_core::speech::monotonic_ns(), Ordering::SeqCst);
    }
    if config.pre.capture_file.is_some() {
        shared
            .capture_switch
            .lock("cannot switch capture device while capture_file is active");
    }
    if let Some(enhance) = &config.enhance {
        shared.configure_enhancement(enhance, &config.daemon.run_dir);
    }
    shared.init_denoise_backend(config.effective_denoise_backend());
    let shared = Arc::new(shared);
    // 容量已由配置校验保证 ≥ 1；Ring::new 对 0 会 panic。
    let capture_ring = Arc::new(Ring::<capture::CapturedFrame>::new(
        config.pre.capture_queue_frames as usize,
    ));
    let trunk = Arc::new(Ring::<RawFrame>::new(TRUNK_QUEUE_FRAMES));
    let rvc_ring = Arc::new(Ring::<OutputFrame>::new(ai::RVC_QUEUE_FRAMES));
    let tts_ring = Arc::new(Ring::<mozart_core::SpeechFrame>::new(ai::TTS_QUEUE_FRAMES));

    let listener = match bind_control_socket(&args.socket) {
        Ok(listener) => listener,
        Err(message) => {
            eprintln!("mozart-pre: {message}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = listener.listen(4) {
        eprintln!("mozart-pre: listen: {err}");
        return ExitCode::FAILURE;
    }

    // AI 支路输出侧（SPEC-04 单一权威）：pre 启动不绑定 output_socket——
    // rvc 接收线程在 daemon 断言实时态后才惰性绑定（见 ai::recv_loop）。
    // 杜绝启动/重启无条件 reclaim 孤儿化 daemon 的文件数据面绑定。
    // 输入侧：每个消费者一个发送端，连接其 input_socket，对端未就绪时
    // 发送丢弃计数（惰性建链，不阻塞启动）；受文件接管影响的消费者
    // 发送受 rvc_ai_active 门控。
    let senders: Vec<ai::Sender> = consumers
        .iter()
        .enumerate()
        .map(|(index, consumer)| {
            ai::Sender::new(
                config.daemon.run_dir.join(&consumer.socket),
                index,
                &consumer.name,
            )
        })
        .collect();

    // 播报支路输出侧：pre 绑定 tts_output_socket 收 TTS 播报帧（SPEC-05 方向
    // 约定：pre 绑定、TTS 连接）。绑定失败立即退出：部署路径属配置错误。
    let tts_out_socket = match FrameSocket::<mozart_core::SpeechFrame>::bind(
        &config.tts_output_socket(),
        ai::TTS_QUEUE_FRAMES,
    ) {
        Ok(socket) => socket,
        Err(err) => {
            eprintln!(
                "mozart-pre: bind {}: {err}",
                config.tts_output_socket().display()
            );
            return ExitCode::FAILURE;
        }
    };

    // 播放设备先尝试打开（失败则记入 last_error 并进入待机，允许随时经 PRE_SET_DEVICE 热切恢复）；
    // 采集源二选一：测试文件（SPEC-02 文件采集源）或 ALSA 设备（同样允许缺设备待机）。
    let mut open_errors = Vec::new();
    let playback_pcm = try_open_alsa(
        "playback",
        &config.pre.playback_device,
        Direction::Playback,
        probe_enabled,
        &mut open_errors,
    );
    if playback_pcm.is_none() {
        shared.playback_switch.mark_standby();
    }
    shared.set_playback_active(playback_pcm.is_some());
    eprintln!(
        "mozart-pre: ai link out={}",
        config.rvc_output_socket().display()
    );

    // 采集与处理线程；播放线程持有状态机；接收线程独立收 rvc 输出帧；
    // 控制线程独立服务。
    let (capture_probe, playback_probe, probe_writer) = match args.aec_probe {
        Some(dir) => {
            let status = shared.clone();
            match aec_probe::start(&dir, move |message| status.set_last_error(message)) {
                Ok((capture, playback, writer)) => (Some(capture), Some(playback), Some(writer)),
                Err(error) => {
                    eprintln!("mozart-pre: AEC probe {}: {error}", dir.display());
                    return ExitCode::FAILURE;
                }
            }
        }
        None => (None, None, None),
    };
    let capture_handle = if let Some(path) = config.pre.capture_file.clone() {
        if !open_errors.is_empty() {
            shared.set_last_error(&open_errors.join("; "));
        }
        let ring = capture_ring.clone();
        let shared = shared.clone();
        match spawn_thread("mozart-capture", move || {
            stop_on_fatal(
                &STOP,
                guard_panic(move || file_capture::run(&path, ring, shared, &STOP)),
            )
        }) {
            Ok(handle) => handle,
            Err(err) => return spawn_failure("capture", err),
        }
    } else {
        let capture_pcm = try_open_alsa(
            "capture",
            &config.pre.capture_device,
            Direction::Capture,
            probe_enabled,
            &mut open_errors,
        );
        if capture_pcm.is_none() {
            shared.capture_switch.mark_standby();
        }
        shared.refresh_capture_mixer(capture_pcm.as_ref(), &config.pre.capture_device);
        if !open_errors.is_empty() {
            shared.set_last_error(&open_errors.join("; "));
        }
        let ring = capture_ring.clone();
        let shared = shared.clone();
        match spawn_thread("mozart-capture", move || {
            stop_on_fatal(
                &STOP,
                guard_panic(move || capture::run(capture_pcm, ring, shared, &STOP, capture_probe)),
            )
        }) {
            Ok(handle) => handle,
            Err(err) => return spawn_failure("capture", err),
        }
    };
    let control_circles = (
        capture_ring.clone(),
        trunk.clone(),
        rvc_ring.clone(),
        tts_ring.clone(),
    );
    let (enhancement_handle, senders) = if let Some(enhance) = shared.enhancement.clone() {
        let worker_shared = shared.clone();
        let handle = match spawn_thread("mozart-enhance", move || {
            stop_on_fatal(
                &STOP,
                guard_panic(move || denoise::ulunas::run(enhance, worker_shared, senders, &STOP)),
            )
        }) {
            Ok(handle) => handle,
            Err(err) => return spawn_failure("enhance", err),
        };
        (Some(handle), Vec::new())
    } else {
        (None, senders)
    };
    let (ref_tx, ref_rx) = aec::channel(&shared.aec_telemetry());
    let process_handle = {
        let from = capture_ring.clone();
        let to = trunk.clone();
        let shared = shared.clone();
        match spawn_thread("mozart-trunk", move || {
            process_thread(from, to, shared, senders, ref_rx)
        }) {
            Ok(handle) => handle,
            Err(err) => return spawn_failure("process", err),
        }
    };
    let rvc_recv_handle = {
        let shared = shared.clone();
        let ring = rvc_ring.clone();
        let path = config.rvc_output_socket();
        match spawn_thread("mozart-rvc-recv", move || {
            stop_on_fatal(
                &STOP,
                guard_panic(move || ai::recv_loop(path, ring, shared, &STOP)),
            )
        }) {
            Ok(handle) => handle,
            Err(err) => return spawn_failure("rvc-recv", err),
        }
    };
    let tts_recv_handle = {
        let shared = shared.clone();
        let ring = tts_ring.clone();
        match spawn_thread("mozart-tts-recv", move || {
            stop_on_fatal(
                &STOP,
                guard_panic(move || ai::tts_recv_loop(tts_out_socket, ring, shared, &STOP)),
            )
        }) {
            Ok(handle) => handle,
            Err(err) => return spawn_failure("tts-recv", err),
        }
    };
    let playback_handle = {
        let shared = shared.clone();
        match spawn_thread("mozart-playback", move || {
            stop_on_fatal(
                &STOP,
                guard_panic(move || {
                    playback::run(
                        playback_pcm,
                        trunk,
                        rvc_ring,
                        tts_ring,
                        shared,
                        &STOP,
                        playback_probe,
                        ref_tx,
                    )
                }),
            )
        }) {
            Ok(handle) => handle,
            Err(err) => return spawn_failure("playback", err),
        }
    };
    let control_handle = {
        let shared = shared.clone();
        let (capture_ring, trunk, rvc_ring, tts_ring) = control_circles;
        let device_switch_timeout = control::device_switch_timeout(config.daemon.rpc_timeout_ms);
        match spawn_thread("mozart-control", move || {
            control::serve(
                listener,
                shared,
                capture_ring,
                trunk,
                rvc_ring,
                tts_ring,
                device_switch_timeout,
                &STOP,
            );
            Ok(())
        }) {
            Ok(handle) => handle,
            Err(err) => return spawn_failure("control", err),
        }
    };

    let mut handles = vec![
        ("capture", capture_handle),
        ("process", process_handle),
        ("rvc-recv", rvc_recv_handle),
        ("tts-recv", tts_recv_handle),
        ("playback", playback_handle),
        ("control", control_handle),
    ];
    if let Some(handle) = enhancement_handle {
        handles.push(("enhance", handle));
    }
    let mut failure = join_threads(handles);
    if let Some(writer) = probe_writer {
        let probe_failure = aec_probe::finish(writer).err();
        failure = failure.or(probe_failure);
    }
    match failure {
        Some(message) => {
            eprintln!("mozart-pre: {message}");
            ExitCode::FAILURE
        }
        None => ExitCode::SUCCESS,
    }
}

fn try_open_alsa(
    role: &str,
    device: &str,
    direction: Direction,
    timestamp: bool,
    open_errors: &mut Vec<String>,
) -> Option<alsa::pcm::PCM> {
    match alsa_stream::open(device, direction, timestamp) {
        Ok(pcm) => {
            alsa_stream::log_stream_setup(role, device, &pcm);
            Some(pcm)
        }
        Err(message) => {
            let reason = format!("{role} open ({device}): {message}");
            eprintln!("mozart-pre: {reason}");
            open_errors.push(reason);
            None
        }
    }
}

fn spawn_failure(role: &str, err: std::io::Error) -> ExitCode {
    eprintln!("mozart-pre: spawn {role} thread: {err}");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    #[test]
    fn effective_dsp_args_require_four_booleans() {
        let parse = |values: &[&str]| {
            parse_args_from(
                ["--socket", "/tmp/pre-test.sock"]
                    .into_iter()
                    .chain(values.iter().copied())
                    .map(str::to_string),
            )
        };
        assert!(parse(&[]).unwrap().effective_dsp.is_none());
        let json = r#"{"denoise":false,"gate":true,"agc":false,"limiter":true}"#;
        let dsp = parse(&["--effective-dsp", json])
            .unwrap()
            .effective_dsp
            .unwrap();
        assert!(!dsp.denoise && dsp.gate && !dsp.agc && dsp.limiter);
        for invalid in [
            "{}",
            "null",
            r#"{"denoise":"false","gate":true,"agc":false,"limiter":true}"#,
        ] {
            assert!(parse(&["--effective-dsp", invalid]).is_err());
        }
        assert!(parse(&["--effective-dsp"]).is_err());
    }

    #[test]
    fn effective_aec_args_require_boolean_object() {
        let parse = |values: &[&str]| {
            parse_args_from(
                ["--socket", "/tmp/pre-test.sock"]
                    .into_iter()
                    .chain(values.iter().copied())
                    .map(str::to_string),
            )
        };
        assert!(parse(&[]).unwrap().effective_aec.is_none());
        assert_eq!(
            parse(&["--effective-aec", r#"{"enabled":true}"#])
                .unwrap()
                .effective_aec,
            Some(true)
        );
        assert_eq!(
            parse(&["--effective-aec", r#"{"enabled":false}"#])
                .unwrap()
                .effective_aec,
            Some(false)
        );
        for invalid in [
            "{}",
            "null",
            r#"{"enabled":"true"}"#,
            r#"{"enabled":true,"extra":1}"#,
        ] {
            assert!(parse(&["--effective-aec", invalid]).is_err());
        }
        assert!(parse(&["--effective-aec"]).is_err());

        // --effective-aec only toggles enabled and preserves TOML [pre.aec] fields.
        let dir = std::env::temp_dir().join(format!("mozart-pre-eff-aec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("mozart.toml");
        std::fs::write(
            &cfg_path,
            "[pre.aec]\nenabled = true\nacoustic_delay_ms = 90\nclosed_loop_delay = false\nconvergence_guard = false\n",
        )
        .unwrap();
        let mut cfg = Config::load(Some(&cfg_path)).unwrap();
        let parsed = parse(&["--effective-aec", r#"{"enabled":false}"#]).unwrap();
        if let Some(enabled) = parsed.effective_aec {
            cfg.pre.aec.enabled = enabled;
        }
        assert!(!cfg.pre.aec.enabled);
        assert_eq!(cfg.pre.aec.acoustic_delay_ms, Some(90));
        assert!(!cfg.pre.aec.closed_loop_delay);
        assert!(!cfg.pre.aec.convergence_guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_enhance_args_preserve_absent_null_and_config() {
        let parse = |extra: &[&str]| {
            super::parse_args_from(
                ["--socket", "/tmp/pre.sock"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .map(str::to_owned),
            )
        };
        assert!(parse(&[]).unwrap().effective_enhance.is_none());
        assert!(matches!(
            parse(&["--effective-enhance", "null"])
                .unwrap()
                .effective_enhance,
            Some(None)
        ));
        let config = mozart_core::config::EnhanceConfig {
            model: "unused.onnx".into(),
            socket: "enhance.sock".into(),
            audio_socket: "enhance-audio.sock".into(),
            queue_frames: 4,
            request_timeout_ms: 100,
        };
        let json = serde_json::to_string(&config).unwrap();
        let parsed = parse(&["--effective-enhance", &json]).unwrap();
        assert_eq!(
            serde_json::to_value(parsed.effective_enhance.unwrap().unwrap()).unwrap(),
            serde_json::to_value(config).unwrap()
        );
        assert!(parse(&["--effective-enhance"]).is_err());
        assert!(parse(&["--effective-enhance", "{}"]).is_err());
    }

    use super::*;

    /// 本模块两条用例都操纵全局 STOP，用互斥锁串行：并行置位会让
    /// "正常退出不得置停止标志"的断言观察到对方线程的置位，必然竞态失败。
    static STOP_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 锁文件防重复实例（SPEC-02）：持锁期间第二把锁必须失败（AddrInUse），
    /// 释放后可再拿——进程退出由内核释放锁，此处用 drop 模拟。
    #[test]
    fn lock_file_rejects_second_instance() {
        let dir = std::env::temp_dir().join(format!("mozart-pre-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = Config::default();
        config.daemon.run_dir = dir.clone();

        let lock = lock_instance(&config).expect("首实例必须拿到锁");
        let err = lock_instance(&config).expect_err("持锁期间第二实例必须失败");
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(
            err.to_string().contains("pre already running"),
            "错误信息必须指明已有实例：{err}"
        );
        drop(lock);
        lock_instance(&config).expect("锁释放后必须可再拿");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 线程返回 Err（致命设备错误、无进展降级）必须置停止标志，其余线程据此
    /// 退出、主线程得以收尾（审查修正点）；正常退出不得置。
    #[test]
    fn thread_fatal_error_sets_stop_flag() {
        let _guard = STOP_TEST_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 传播点一：设备线程返回 Err 前自置停止标志——playback 先死时 main
        // 还阻塞在 capture join，靠它让 capture 有序退出。
        STOP.store(false, Ordering::Relaxed);
        assert!(stop_on_fatal(&STOP, Err("fatal stream error".to_string())).is_err());
        assert!(
            STOP.load(Ordering::Relaxed),
            "设备线程返回 Err 前必须置停止标志"
        );
        STOP.store(false, Ordering::Relaxed);
        assert!(stop_on_fatal(&STOP, Ok(())).is_ok());
        assert!(!STOP.load(Ordering::Relaxed), "正常退出不得置停止标志");

        // 传播点二：join 循环对 Err 同样补置（幂等兜底）；正常退出不置。
        let ok = std::thread::spawn(|| Ok::<(), String>(()));
        assert_eq!(join_threads(vec![("ok", ok)]), None);
        assert!(!STOP.load(Ordering::Relaxed), "正常退出不得置停止标志");
        let err = std::thread::spawn(|| Err::<(), String>("fatal device error".to_string()));
        assert_eq!(
            join_threads(vec![("err", err)]),
            Some("err: fatal device error".to_string())
        );
        assert!(STOP.load(Ordering::Relaxed), "线程返回 Err 必须置停止标志");
        STOP.store(false, Ordering::Relaxed);
    }

    /// 设备线程 panic 必须转成 Err 并由传播链置停止标志（审查根治点）：
    /// 不加 catch_unwind 时，main 要 join 到 panic 线程才补置停止标志，
    /// 而它可能正阻塞在前面健康线程的 join 上，进程半死。
    #[test]
    fn device_thread_panic_sets_stop_flag_before_join() {
        let _guard = STOP_TEST_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // panic → guard_panic 捕获为 Err → stop_on_fatal 置停止标志。
        // 模拟 main 的包装次序：spawn + stop_on_fatal(guard_panic(body))。
        STOP.store(false, Ordering::Relaxed);
        let handle =
            std::thread::spawn(|| stop_on_fatal(&STOP, guard_panic(|| panic!("device exploded"))));
        // 主线程此刻可以先收尾其他线程的 Err 再 join 本线程：停止标志在线程
        // 退出时已置，不依赖 join 结果。
        let result = handle.join().expect("guard_panic 不让 panic 外逸");
        assert!(result.is_err(), "panic 必须转成 Err");
        assert!(
            STOP.load(Ordering::Relaxed),
            "设备线程 panic 后、main join 到它之前，停止标志必须已置"
        );
        STOP.store(false, Ordering::Relaxed);

        // join 侧收到 Ok(Err(panic 消息))：走既有 Err 传播链（补置幂等）。
        let handle = std::thread::spawn(|| {
            stop_on_fatal(&STOP, guard_panic(|| panic!("with payload {}", 42)))
        });
        let joined = join_threads(vec![("panic", handle)]);
        assert_eq!(joined, Some("panic: with payload 42".to_string()));
        assert!(STOP.load(Ordering::Relaxed), "join 侧 Err 补置停止标志");
        STOP.store(false, Ordering::Relaxed);

        // 非 panic 路径不变：正常与 Err 语义保持原样。
        assert!(guard_panic(|| Ok(())).is_ok());
        assert_eq!(
            guard_panic(|| Err("fatal".to_string())),
            Err("fatal".to_string())
        );
        assert!(!STOP.load(Ordering::Relaxed), "guard_panic 不改变正常路径");

        // 无法 downcast 的 payload（如非字符串）降级为通用消息。
        let handle = std::thread::spawn(|| {
            stop_on_fatal(&STOP, guard_panic(|| std::panic::panic_any(7_i32)))
        });
        assert_eq!(
            join_threads(vec![("opaque", handle)]),
            Some("opaque: panicked".to_string())
        );
        assert!(STOP.load(Ordering::Relaxed));
        STOP.store(false, Ordering::Relaxed);
    }

    /// 文件接管门控（SPEC-03 状态门控交接 + SPEC-04 单一权威）：daemon 已断言
    /// 实时态后，file_mode=true 时处理线程停发 rvc 支路，asr 字幕支路恒发不受
    /// 影响；交还后 rvc 恢复发送。
    #[test]
    fn file_mode_gates_rvc_send_but_not_asr() {
        let _guard = STOP_TEST_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        STOP.store(false, Ordering::Relaxed);

        let dir = std::env::temp_dir().join(format!("mozart-pre-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rvc_path = dir.join("rvc-in.sock");
        let asr_path = dir.join("asr-in.sock");
        let rvc_rx = FrameSocket::<mozart_core::InputFrame>::bind(&rvc_path, 8).unwrap();
        let asr_rx = FrameSocket::<mozart_core::InputFrame>::bind(&asr_path, 8).unwrap();

        let shared = Arc::new(state::test_shared("cap", "play", "startup"));
        // daemon 断言实时态：rvc AI 支路激活。
        shared.set_mode_asserted(true);
        let capture = Arc::new(Ring::<capture::CapturedFrame>::new(8));
        let trunk = Arc::new(Ring::<RawFrame>::new(8));
        let worker = {
            let capture = capture.clone();
            let trunk = trunk.clone();
            let shared = shared.clone();
            let senders = vec![
                ai::Sender::new(rvc_path.clone(), 0, "rvc"),
                ai::Sender::new(asr_path.clone(), 1, "asr"),
            ];
            let (_, ref_rx) = aec::channel(&shared.aec_telemetry());
            std::thread::spawn(move || process_thread(capture, trunk, shared, senders, ref_rx))
        };
        let raw = RawFrame {
            meta: mozart_core::FrameMeta {
                pts_ns: 0,
                frame_idx: 0,
                vad_flag: 1,
                energy_db: 0,
                conf: 0,
                segment_id: 0,
            },
            pcm: [0.0; mozart_core::RAW_SAMPLES],
        };
        let recv_timeout = Duration::from_secs(2);

        // 实时态：两条支路都送达。
        capture::enqueue(&capture, raw, &shared);
        assert!(
            rvc_rx.recv(Some(recv_timeout)).is_ok(),
            "实时态 rvc 支路必须送达"
        );
        assert!(
            asr_rx.recv(Some(recv_timeout)).is_ok(),
            "实时态 asr 支路必须送达"
        );

        // 文件接管：rvc 停发，asr 恒发。asr 送达证明该帧确已被处理。
        shared.set_file_mode(true);
        capture::enqueue(&capture, raw, &shared);
        assert!(
            asr_rx.recv(Some(recv_timeout)).is_ok(),
            "接管期间 asr 支路必须恒发"
        );
        assert!(
            rvc_rx.recv(Some(Duration::from_millis(300))).is_err(),
            "接管期间 rvc 支路必须停发"
        );

        // 交还：rvc 恢复发送。
        shared.set_file_mode(false);
        capture::enqueue(&capture, raw, &shared);
        assert!(
            rvc_rx.recv(Some(recv_timeout)).is_ok(),
            "交还后 rvc 支路必须恢复"
        );
        assert!(asr_rx.recv(Some(recv_timeout)).is_ok());

        STOP.store(true, Ordering::Relaxed);
        worker.join().unwrap().unwrap();
        STOP.store(false, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 配置化门控：file_mode_affected 按消费者声明生效，与名字无关——
    /// true 的支路受断言与文件接管门控，false 的支路恒发。
    #[test]
    fn file_mode_gates_consumers_by_configured_flag() {
        let _guard = STOP_TEST_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        STOP.store(false, Ordering::Relaxed);

        let dir = std::env::temp_dir().join(format!("mozart-pre-flag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gated_path = dir.join("gated-in.sock");
        let always_path = dir.join("always-in.sock");
        let gated_rx = FrameSocket::<mozart_core::InputFrame>::bind(&gated_path, 8).unwrap();
        let always_rx = FrameSocket::<mozart_core::InputFrame>::bind(&always_path, 8).unwrap();

        let consumers = vec![
            mozart_core::config::PreConsumerConfig {
                name: "gated".to_string(),
                socket: "gated-in.sock".to_string(),
                file_mode_affected: true,
            },
            mozart_core::config::PreConsumerConfig {
                name: "always".to_string(),
                socket: "always-in.sock".to_string(),
                file_mode_affected: false,
            },
        ];
        let shared = Arc::new(Shared::new(
            "cap".to_string(),
            "play".to_string(),
            "startup".to_string(),
            consumers,
            state::DspSwitches {
                denoise: false,
                gate: false,
                agc: false,
                limiter: false,
            },
        ));
        let capture = Arc::new(Ring::<capture::CapturedFrame>::new(8));
        let trunk = Arc::new(Ring::<RawFrame>::new(8));
        let worker = {
            let capture = capture.clone();
            let trunk = trunk.clone();
            let shared = shared.clone();
            let senders = vec![
                ai::Sender::new(gated_path.clone(), 0, "gated"),
                ai::Sender::new(always_path.clone(), 1, "always"),
            ];
            let (_, ref_rx) = aec::channel(&shared.aec_telemetry());
            std::thread::spawn(move || process_thread(capture, trunk, shared, senders, ref_rx))
        };
        let raw = RawFrame {
            meta: mozart_core::FrameMeta {
                pts_ns: 0,
                frame_idx: 0,
                vad_flag: 1,
                energy_db: 0,
                conf: 0,
                segment_id: 0,
            },
            pcm: [0.0; mozart_core::RAW_SAMPLES],
        };
        let recv_timeout = Duration::from_secs(2);

        // 未断言：gated 静默（启动门控），always 恒发。
        capture::enqueue(&capture, raw, &shared);
        assert!(
            always_rx.recv(Some(recv_timeout)).is_ok(),
            "未断言时 always 支路必须恒发"
        );
        assert!(
            gated_rx.recv(Some(Duration::from_millis(300))).is_err(),
            "未断言时 gated 支路必须静默"
        );

        // 断言实时态：两支路都送达。
        shared.set_mode_asserted(true);
        capture::enqueue(&capture, raw, &shared);
        assert!(
            gated_rx.recv(Some(recv_timeout)).is_ok(),
            "断言后 gated 支路必须送达"
        );
        assert!(always_rx.recv(Some(recv_timeout)).is_ok());

        // 文件接管：gated 停发，always 恒发；交还后恢复。
        shared.set_file_mode(true);
        capture::enqueue(&capture, raw, &shared);
        assert!(
            always_rx.recv(Some(recv_timeout)).is_ok(),
            "接管期间 always 支路必须恒发"
        );
        assert!(
            gated_rx.recv(Some(Duration::from_millis(300))).is_err(),
            "接管期间 gated 支路必须停发"
        );
        shared.set_file_mode(false);
        capture::enqueue(&capture, raw, &shared);
        assert!(
            gated_rx.recv(Some(recv_timeout)).is_ok(),
            "交还后 gated 支路必须恢复"
        );
        assert!(always_rx.recv(Some(recv_timeout)).is_ok());

        STOP.store(true, Ordering::Relaxed);
        worker.join().unwrap().unwrap();
        STOP.store(false, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn realtime_scheduling_fallback_preserves_existing_open_errors() {
        // 1. 正常状态（last_error 为 None）时，EPERM 降级原因写入 last_error。
        let shared = state::test_shared("cap", "play", "startup");
        enable_realtime_scheduling_with("capture", &shared, || {
            Err(io::Error::from_raw_os_error(libc::EPERM))
        });
        let err = shared
            .status(state::QueueReadout::default())
            .last_error
            .expect("无前置错误时应记录实时调度降级原因");
        assert!(
            err.contains("capture realtime scheduling (SCHED_FIFO prio 10) unavailable"),
            "{err}"
        );

        // 2. 启动设备打开失败已写入 last_error 时，EPERM 不覆盖，且设备恢复后仍可清零。
        let standby = state::test_shared("cap", "play", "startup");
        standby.capture_switch.mark_standby();
        standby.playback_switch.mark_standby();
        standby.set_last_error("playback open (hw:9): No such device; capture open (hw:9): No such device");
        enable_realtime_scheduling_with("capture", &standby, || {
            Err(io::Error::from_raw_os_error(libc::EPERM))
        });
        let preserved = standby
            .status(state::QueueReadout::default())
            .last_error
            .unwrap();
        assert!(preserved.starts_with("playback open (hw:9)"), "{preserved}");
        // 双侧激活后 clear_startup_open_error_if_ready 正常清零。
        assert!(standby.capture_switch.try_reconnect_standby(
            |_| Ok::<_, String>(()),
            |_, _| {},
            |_, _| {},
        ));
        assert!(standby.playback_switch.try_reconnect_standby(
            |_| Ok::<_, String>(()),
            |_, _| {},
            |_, _| {},
        ));
        standby.clear_startup_open_error_if_ready();
        assert_eq!(
            standby.status(state::QueueReadout::default()).last_error,
            None
        );

        // 3. 真实系统调用兜底不崩溃（非特权环境回退或特权环境成功均安全）。
        let live = state::test_shared("cap", "play", "startup");
        enable_realtime_scheduling("capture", &live);
        assert!(try_set_realtime_fifo(0).is_err());
    }

    #[test]
    fn process_captured_frame_preserves_headroom_before_aec_and_clamps_after() {
        struct RecordingAecBackend {
            seen_peak: Arc<std::sync::Mutex<f32>>,
        }
        impl aec::AecBackend for RecordingAecBackend {
            fn backend_name(&self) -> &'static str {
                "recording-fake"
            }
            fn is_available(&self) -> bool {
                true
            }
            fn reset(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn process_reverse(&mut self, _pcm: &[f32; mozart_core::RAW_SAMPLES]) -> Result<(), String> {
                Ok(())
            }
            fn process_capture(
                &mut self,
                pcm: &mut [f32; mozart_core::RAW_SAMPLES],
                _delay_ms: i32,
            ) -> Result<(), String> {
                let peak = pcm.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
                *self.seen_peak.lock().unwrap() = peak;
                Ok(())
            }
            fn stats(&self) -> aec::BackendStats {
                aec::BackendStats::default()
            }
        }

        let make_frame = |amp: f32| {
            let mut pcm = [0.0f32; mozart_core::RAW_SAMPLES];
            for (i, slot) in pcm.iter_mut().enumerate() {
                *slot = amp * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin();
            }
            RawFrame {
                meta: mozart_core::FrameMeta {
                    pts_ns: 0,
                    frame_idx: 0,
                    vad_flag: 0,
                    energy_db: 0,
                    conf: 0,
                    segment_id: 0,
                },
                pcm,
            }
        };

        // 1. +6 dB 增益 + 0.6 幅值正弦：AEC 前保留线性余量（峰值 > 1.0），AEC 后输出钳到 ±1.0。
        let seen_peak = Arc::new(std::sync::Mutex::new(0.0f32));
        let telemetry = Arc::new(aec::AecTelemetry::new("recording-fake"));
        let (_tx, rx) = aec::channel(&telemetry);
        let mut aec_proc = aec::AecProcessor::new(
            Box::new(RecordingAecBackend {
                seen_peak: seen_peak.clone(),
            }),
            rx,
            telemetry.clone(),
        );
        let mut pipeline = mozart_dsp::TrunkProcessor::new(false, false, false);
        let mut denoiser = denoise::DenoiseProcessor::new(mozart_core::denoise::DenoiseMode::Off);
        let mut frame = make_frame(0.6);
        process_captured_frame(
            &mut pipeline,
            &mut denoiser,
            &mut aec_proc,
            &mut frame,
            0,
            0,
            6.0,
            0,
            AecFrameContext::default(),
            true,
        );
        let peak_at_aec = *seen_peak.lock().unwrap();
        assert!(
            peak_at_aec > 1.05,
            "AEC 前不应预钳位，实际峰值 {peak_at_aec}"
        );
        let out_pcm = frame.pcm;
        assert!(
            out_pcm.iter().all(|&s| (-1.0..=1.0).contains(&s)),
            "AEC 与降噪之后必须钳位到 ±1.0"
        );
        assert_eq!(telemetry.status(true).capture_clips, 1);

        // 2. 0.0 dB 增益逐位直通：与不增益直接跑 Highpass80 + AEC 一致。
        let mut frame_zero = make_frame(0.4);
        let mut expected_frame = frame_zero;
        let mut p1 = mozart_dsp::TrunkProcessor::new(false, false, false);
        let mut d1 = denoise::DenoiseProcessor::new(mozart_core::denoise::DenoiseMode::Off);
        let mut p2 = mozart_dsp::TrunkProcessor::new(false, false, false);
        let mut d2 = denoise::DenoiseProcessor::new(mozart_core::denoise::DenoiseMode::Off);
        let t2 = Arc::new(aec::AecTelemetry::new("recording-fake"));
        let (_tx2, rx2) = aec::channel(&t2);
        let mut aec_zero = aec::AecProcessor::new(
            Box::new(RecordingAecBackend {
                seen_peak: Arc::new(std::sync::Mutex::new(0.0)),
            }),
            rx2,
            t2,
        );
        process_captured_frame(
            &mut p1,
            &mut d1,
            &mut aec_zero,
            &mut frame_zero,
            0,
            0,
            0.0,
            0,
            AecFrameContext::default(),
            false,
        );
        d2.process_trunk_frame(&mut p2, &mut expected_frame, |_| {});
        let (actual_pcm, expected_pcm) = (frame_zero.pcm, expected_frame.pcm);
        assert_eq!(actual_pcm, expected_pcm);

        // 3. 原始 ADC 削波（0.995）即使经过 -6 dB 衰减仍计入 capture_clips。
        let t3 = Arc::new(aec::AecTelemetry::new("recording-fake"));
        let (_tx3, rx3) = aec::channel(&t3);
        let mut aec_clip = aec::AecProcessor::new(
            Box::new(RecordingAecBackend {
                seen_peak: Arc::new(std::sync::Mutex::new(0.0)),
            }),
            rx3,
            t3.clone(),
        );
        let mut p3 = mozart_dsp::TrunkProcessor::new(false, false, false);
        let mut d3 = denoise::DenoiseProcessor::new(mozart_core::denoise::DenoiseMode::Off);
        let mut frame_clip = make_frame(0.995);
        process_captured_frame(
            &mut p3,
            &mut d3,
            &mut aec_clip,
            &mut frame_clip,
            0,
            0,
            -6.0,
            0,
            AecFrameContext::default(),
            true,
        );
        assert_eq!(t3.status(true).capture_clips, 1);
    }
}
