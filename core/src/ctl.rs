//! 控制面信封与 SEQPACKET 传输，对应 core/include/mozart/ctl.h。
//! 修改 C 头后必须同步本文件；布局由编译期断言保证。

pub mod schema;

use std::fmt;
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// connect 非阻塞重试的间隔。
const RETRY_STEP: Duration = Duration::from_millis(10);

pub const MAGIC: u32 = 0x4C54_434D;
pub const VERSION: u16 = 1;
pub const HEADER_BYTES: usize = 16;
pub const MAX_BODY_BYTES: usize = 65_536;

pub const DAEMON_HELLO: u16 = 0x0101;
pub const DAEMON_GET_STATUS: u16 = 0x0102;
pub const DAEMON_ROUTE_SET: u16 = 0x0103;
pub const DAEMON_MUTE_SET: u16 = 0x0104;
pub const DAEMON_SHUTDOWN: u16 = 0x0105;
/// 体：{"enabled": bool}；daemon 转发到桥 BRIDGE_TRANSLATE_SET。
pub const DAEMON_TRANSLATE_SET: u16 = 0x0106;
/// 体：{"enabled": bool}；daemon 转发到桥 BRIDGE_SPEECH_SET。
pub const DAEMON_SPEECH_SET: u16 = 0x0107;
/// 体：{}（空）；daemon 转发到桥 BRIDGE_SPEECH_STOP。
pub const DAEMON_SPEECH_STOP: u16 = 0x0108;
/// 体：{}（空）；清播报队列并中止当前合成，保持播报开关不变。
pub const DAEMON_SPEECH_CLEAR: u16 = 0x0109;
/// 文件链路（SPEC-04）：体 schema::FileSubmitRequest {"path","model_id"?}；
/// data {"job_id","state","queue_position"}。
pub const DAEMON_FILE_SUBMIT: u16 = 0x0110;
/// 体：{}（空）；data {"paused":bool}。暂停后不再启动新任务，在跑任务不受影响。
pub const DAEMON_FILE_PAUSE: u16 = 0x0111;
/// 体：{}（空）；data {"paused":bool}。恢复启动排队任务。
pub const DAEMON_FILE_RESUME: u16 = 0x0112;
/// 体：schema::FileCancelRequest {"job_id"}；data {"job_id","state"}。
pub const DAEMON_FILE_CANCEL: u16 = 0x0113;
/// 体：schema::FileFetchRequest {"job_id","output"?}；data {"job_id","output_path","name"}。
/// v1 同机：daemon 不复制，回受管结果绝对路径与缺省名（源文件名主干 + .wav），
/// CLI 复制到 output（缺省当前目录下缺省名）；结果不可取（未完成/已驱逐）拒绝 NotReady。
pub const DAEMON_FILE_FETCH: u16 = 0x0114;
/// 体：schema::FileStatusRequest {"job_id"}；data 为 schema::FileJob。
pub const DAEMON_FILE_STATUS: u16 = 0x0115;
/// 体：{}（空）；data {"jobs":[schema::FileJob],"paused":bool}。
pub const DAEMON_FILE_LIST: u16 = 0x0116;
/// 体：{}（空）；data {"models":[schema::ModelEntry]}。
pub const DAEMON_MODEL_LIST: u16 = 0x0117;
/// 体：schema::RestartRequest {"service"}。
pub const DAEMON_RESTART: u16 = 0x0118;
/// 体：{}（空）；data {"devices":[schema::DeviceEntry]}。
pub const DAEMON_DEVICE_LIST: u16 = 0x0119;
/// 体：schema::ConfigSetRequest {"key","value"}；
/// data {"key","value","restart_required","affected"}（SPEC-04 重启提示契约）。
pub const DAEMON_CONFIG_SET: u16 = 0x011A;
/// 体：schema::ConfigGetRequest {"key"?}；data {"value","pending_restart_keys"}
/// （缺省 key 回整份基线；pending_restart_keys 为尚未重启生效的键名，无则空数组）。
pub const DAEMON_CONFIG_GET: u16 = 0x011B;
/// 体：{}（空）；data {"saved":u64}。状态文件覆盖批量写回 TOML 基线后清空（SPEC-04）。
pub const DAEMON_CONFIG_SAVE: u16 = 0x011C;
/// 体：{}（空）；data {"model_id","preset","values"}。当前模型五参数写入 default.toml（SPEC-11）。
pub const DAEMON_PRESET_SAVE: u16 = 0x011D;
/// 体：{}（空）；data {"model_id","preset","values"}。载入 default.toml 到 live 生效配置。
pub const DAEMON_PRESET_USE: u16 = 0x011E;
/// 体：{}（空）；data {"model_id","preset","preset_values","live_values","dirty"}。
pub const DAEMON_PRESET_LIST: u16 = 0x011F;
/// 体：schema::ModelUseRequest {"model_id"}；data {"model_id","previous_model_id"}。
pub const DAEMON_MODEL_USE: u16 = 0x0120;
/// 体：schema::DeviceUseRequest {"kind","device"}；
/// data {"kind","device","previous_device"}；临时热切换音频设备（不写回 TOML）。
pub const DAEMON_DEVICE_USE: u16 = 0x0121;
/// 体：{"mode":"direct"|"rvc"|"broadcast"}，返回输出模式转换快照。
pub const DAEMON_OUTPUT_MODE_SET: u16 = 0x0122;
/// 体：{}（空），恢复启动业务子服务组，data {"state":"running"|"already-running"}。
pub const DAEMON_SERVICES_START: u16 = 0x0123;
/// 体：{}（空），停止业务子服务组（daemon 与 web 在线），data {"state":"stopped"|"not-running"}。
pub const DAEMON_SERVICES_STOP: u16 = 0x0124;
/// 体：schema::MicMixerSetRequest {"volume_percent"?:u8,"agc_enabled"?:bool}，
/// 调节当前活跃采集卡的 ALSA 硬件混音器（不写回 TOML）。
pub const DAEMON_MIC_MIXER_SET: u16 = 0x0125;
/// 体：schema::ModelMetaGetRequest {"model_id"}；data {"model_id","meta"}（SPEC-13）。
pub const DAEMON_MODEL_META_GET: u16 = 0x0126;
/// 体：schema::ModelMetaSetRequest；data {"model_id","meta"}（SPEC-13）。
pub const DAEMON_MODEL_META_SET: u16 = 0x0127;
/// 体：schema::ModelImportSubmitRequest；data {"job_id","model_id","state"}（SPEC-13）。
pub const DAEMON_MODEL_IMPORT_SUBMIT: u16 = 0x0128;
/// 体：{}（空）；data 为 schema::ModelImportStatus（SPEC-13）。
pub const DAEMON_MODEL_IMPORT_STATUS: u16 = 0x0129;
/// 体：schema::ModelImportCancelRequest {"job_id"?}；data {"job_id","state"}（SPEC-13）。
pub const DAEMON_MODEL_IMPORT_CANCEL: u16 = 0x012A;
/// 体：schema::ModelRemoveRequest {"model_id"}；data {"model_id","deleted_files"}（SPEC-13）。
pub const DAEMON_MODEL_REMOVE: u16 = 0x012B;
/// 体：{}（空）；data {"count":u32}（SPEC-13）。
pub const DAEMON_MODEL_RELOAD: u16 = 0x012C;
/// 体：schema::ModelAvatarFetchRequest {"model_id"}；
/// data {"model_id","avatar_path","mime","sha256"}（仅同机适配器打开，不向 HTTP JSON 透出绝对路径）。
pub const DAEMON_MODEL_AVATAR_FETCH: u16 = 0x012D;
/// 体：schema::RvcCalibrateRequest {}（空）；data schema::RvcCalibrateData（5 s 闭环试音校准，SPEC-04）。
pub const DAEMON_RVC_CALIBRATE: u16 = 0x012E;
/// 体：{}（空）；按需唤醒 mozart-finder 子进程，data schema::DaemonFinderWakeData（SPEC-14）。
pub const DAEMON_FINDER_WAKE: u16 = 0x012F;
/// 体：schema::ModelImportBatchSubmitRequest；单次停服顺序批编译队列，data schema::ModelImportBatchSubmitData（SPEC-14）。
pub const DAEMON_MODEL_IMPORT_BATCH_SUBMIT: u16 = 0x0130;
/// 体：schema::ModelImportHistoryRequest {"limit"?:u32}；查询持久化模型导入历史，data schema::ModelImportHistoryData（SPEC-13 / SPEC-14）。
pub const DAEMON_MODEL_IMPORT_HISTORY: u16 = 0x0131;
/// 体：schema::DaemonFinderConfigSetRequest；持 toml_lock 保注释原子写回 `[finder]` 非敏感配置，data schema::DaemonFinderConfigSetData（SPEC-14）。
pub const DAEMON_FINDER_CONFIG_SET: u16 = 0x0132;

/// Budget for operations involving up to six serial RPCs.
pub fn config_set_timeout_ms(rpc_timeout_ms: u64) -> u64 {
    rpc_timeout_ms.saturating_mul(6).max(15_000)
}

/// 模型导入 `--check-only` 预检子进程超时上限（单一定义源；严于客户端提交 RPC 最小预算）。
pub const MODEL_IMPORT_PREFLIGHT_TIMEOUT_MS: u64 = 60_000;
/// `DAEMON_MODEL_IMPORT_SUBMIT` 客户端 RPC 最小超时预算（覆盖受管副本复制、冷启预检与门控）。
pub const MODEL_IMPORT_SUBMIT_TIMEOUT_MIN_MS: u64 = 90_000;
/// `DAEMON_RVC_CALIBRATE` 客户端 RPC 最小超时预算（覆盖 5–6 s 采音 + 推理 + 流恢复/静音恢复窗口）。
pub const RVC_CALIBRATE_TIMEOUT_MIN_MS: u64 = 20_000;
/// `TTS_LOAD_MODEL` / `RVC_LOAD_MODEL` 最小超时预算（覆盖 Jetson 冷加载与 TRT 引擎反序列化）。
pub const MODEL_LOAD_TIMEOUT_MIN_MS: u64 = 30_000;

pub fn request_timeout_ms(rpc_timeout_ms: u64, command: u16) -> u64 {
    match command {
        DAEMON_MODEL_IMPORT_SUBMIT | DAEMON_MODEL_IMPORT_BATCH_SUBMIT => {
            config_set_timeout_ms(rpc_timeout_ms).max(MODEL_IMPORT_SUBMIT_TIMEOUT_MIN_MS)
        }
        DAEMON_FINDER_WAKE => config_set_timeout_ms(rpc_timeout_ms),
        DAEMON_RVC_CALIBRATE => rpc_timeout_ms
            .saturating_mul(10)
            .max(RVC_CALIBRATE_TIMEOUT_MIN_MS)
            .min(IDLE_TIMEOUT_MS - 1_000),
        TTS_LOAD_MODEL | RVC_LOAD_MODEL => rpc_timeout_ms.max(MODEL_LOAD_TIMEOUT_MIN_MS),
        DAEMON_CONFIG_SET
        | DAEMON_FINDER_CONFIG_SET
        | DAEMON_FILE_SUBMIT
        | DAEMON_PRESET_SAVE
        | DAEMON_PRESET_USE
        | DAEMON_PRESET_LIST
        | DAEMON_SPEECH_SET
        | DAEMON_SPEECH_STOP
        | DAEMON_SPEECH_CLEAR
        | DAEMON_OUTPUT_MODE_SET
        | DAEMON_SERVICES_START
        | DAEMON_SERVICES_STOP
        | DAEMON_MODEL_USE
        | DAEMON_MODEL_IMPORT_CANCEL
        | DAEMON_MODEL_REMOVE
        | DAEMON_MODEL_RELOAD => config_set_timeout_ms(rpc_timeout_ms),
        _ => rpc_timeout_ms,
    }
}

pub const PRE_HELLO: u16 = 0x0201;
pub const PRE_SET_ROUTE: u16 = 0x0202;
pub const PRE_SET_MUTE: u16 = 0x0203;
pub const PRE_GET_STATUS: u16 = 0x0204;
/// 体：{"cutoff_ns":u64} 安装播报截止并等待播放边界；空对象只清旧式队列。
pub const PRE_SPEECH_STOP: u16 = 0x0205;
/// 体：schema::FileModeSetRequest {"active": bool}；文件任务接管实时数据面
/// （SPEC-03 复用 + 状态门控交接）。active=true：pre 暂停 rvc AI 发送并释放
/// output_socket，应答前确认释放完成；active=false：恢复发送并重绑。asr 不受影响。
pub const PRE_SET_FILE_MODE: u16 = 0x0206;
/// 体：schema::DspSetRequest {"denoise","gate","agc","limiter"}（均 bool，四键必需）；
/// 运行中切换 DSP 级（SPEC-02）。denoise 重新启用时重置 WOLA 流式状态，
/// gate/agc/limiter 直接切换；应答 data 回显四个开关。
pub const PRE_SET_DSP: u16 = 0x0207;
/// 体：schema::DeviceUseRequest {"kind","device"}；
/// 运行中热替换采集/播放 ALSA 句柄，data 回 {"kind","device","previous_device"}。
pub const PRE_SET_DEVICE: u16 = 0x0208;
pub const PRE_SET_PLAYOUT: u16 = 0x0209;
/// 体：schema::AecSetRequest {"enabled": bool}；运行中启停声学回声消除（SPEC-02）。
pub const PRE_SET_AEC: u16 = 0x020A;
/// 体：schema::CaptureGainSetRequest {"capture_gain_db": f32}；运行中调节软件前级增益（SPEC-02）。
pub const PRE_SET_CAPTURE_GAIN: u16 = 0x020B;
/// 体：schema::MicMixerSetRequest {"volume_percent"?:u8,"agc_enabled"?:bool}；调节当前采集卡硬件混音器（SPEC-02）。
pub const PRE_SET_MIC_MIXER: u16 = 0x020C;
/// 体：schema::DenoiseSetRequest {"enabled"?:bool,"backend"?:DenoiseBackend}；运行中启停或热切换降噪后端（SPEC-02）。
pub const PRE_SET_DENOISE: u16 = 0x020D;

pub const RVC_HELLO: u16 = 0x0301;
pub const RVC_LOAD_MODEL: u16 = 0x0302;
pub const RVC_START_STREAM: u16 = 0x0303;
pub const RVC_STOP_STREAM: u16 = 0x0304;
pub const RVC_RESET_STREAM: u16 = 0x0305;
pub const RVC_GET_STATUS: u16 = 0x0306;
/// 体：{}（空）；data {"models":[schema::ModelEntry]}。
pub const RVC_LIST_MODELS: u16 = 0x0307;
/// 体：{"pitch_shift","index_rate","rms_mix_rate","protect","f0_method","skip_silence"?}；
/// 实时流活动时在块边界无中断更新参数（SPEC-03）。
pub const RVC_SET_PARAMS: u16 = 0x0308;
/// 体：schema::RvcReloadRegistryRequest {"models":[{"id","path"}]}；
/// 控制锁内原子替换注册表并清理未在用的已移除缓存（SPEC-13）。
pub const RVC_RELOAD_REGISTRY: u16 = 0x0309;
/// 体：schema::RvcCalibrateRequest {}（空）；直采 rvc-in.sock 250 帧干声并闭环评分，
/// 返回 schema::RvcCalibrateData（SPEC-03）。
pub const RVC_CALIBRATE: u16 = 0x030A;
/// 体：{}（空）；停流门控后释放模型与共享特征引擎，状态回 idle。
pub const RVC_UNLOAD_MODEL: u16 = 0x030B;

pub const ASR_HELLO: u16 = 0x0401;
pub const ASR_GET_STATUS: u16 = 0x0402;

pub const BRIDGE_HELLO: u16 = 0x0501;
pub const BRIDGE_GET_STATUS: u16 = 0x0502;
/// 体：{"enabled": bool}。
pub const BRIDGE_TRANSLATE_SET: u16 = 0x0503;
/// 体：{"enabled": bool}。
pub const BRIDGE_SPEECH_SET: u16 = 0x0504;
/// 体：{}（空）。
pub const BRIDGE_SPEECH_STOP: u16 = 0x0505;
/// 体：{}（空）或 {"fenced":true}；清待播报队列并推进截止，保持播报开关不变。
pub const BRIDGE_SPEECH_CLEAR: u16 = 0x0506;

pub const TTS_HELLO: u16 = 0x0601;
pub const TTS_GET_STATUS: u16 = 0x0602;
/// 体：{}（空）；加载 MOSS-TTS-Nano / 合成引擎。
pub const TTS_LOAD_MODEL: u16 = 0x0603;
/// 体：{}（空）；卸载 TTS 模型以释放 GPU/统一内存。
pub const TTS_UNLOAD_MODEL: u16 = 0x0604;
/// 任务面（tts-jobs.sock，桥连接）：体 {"text","utterance_id","voice_params"?}。
/// 标准信封：响应 type 回显请求号，体 {"status","code","reason","data"}。
pub const TTS_JOB_SUBMIT: u16 = 0x0610;
/// 任务面受理应答：submitted→ok/Ok、队满→error/Busy、无效→error，utterance_id 放 data；
/// type 回显请求号（0x0610/0x0612）。
pub const TTS_JOB_REPLY: u16 = 0x0611;
/// 任务面停止：体 {}（空）；TTS 清空任务队列并中止在途合成，应答 data {"stopped":true}。
pub const TTS_JOB_STOP: u16 = 0x0612;
pub const ENHANCE_HELLO: u16 = 0x0701;
pub const ENHANCE_GET_STATUS: u16 = 0x0702;

/// 控制连接空闲断开，各进程控制面同一纪律（SPEC-04）。
pub const IDLE_TIMEOUT_MS: u64 = 30_000;
pub const IDLE_TIMEOUT: Duration = Duration::from_millis(IDLE_TIMEOUT_MS);
/// recv 轮询步长：让停止标志在秒级内生效，再按累计空闲判断断开。
pub const RECV_POLL: Duration = Duration::from_secs(1);
/// accept 轮询间隔：无连接时周期检查停止标志，保证 SIGTERM 可退出。
pub const ACCEPT_POLL: Duration = Duration::from_millis(100);

pub const CODE_OK: &str = "Ok";
pub const CODE_INVALID_ARGUMENT: &str = "InvalidArgument";
pub const CODE_NOT_LOADED: &str = "NotLoaded";
pub const CODE_NOT_READY: &str = "NotReady";
pub const CODE_BUSY: &str = "Busy";
pub const CODE_UNSUPPORTED: &str = "Unsupported";
pub const CODE_INFERENCE_FAILED: &str = "InferenceFailed";
pub const CODE_UNKNOWN_COMMAND: &str = "UnknownCommand";
pub const CODE_INTERNAL: &str = "Internal";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    ShortFrame,
    BadMagic,
    BadVersion,
    BodyTooLarge,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            ProtocolError::ShortFrame => "control frame shorter than header",
            ProtocolError::BadMagic => "control frame magic mismatch",
            ProtocolError::BadVersion => "control protocol version mismatch",
            ProtocolError::BodyTooLarge => "control frame body exceeds limit",
        };
        f.write_str(text)
    }
}

impl std::error::Error for ProtocolError {}

#[repr(C, packed)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub magic: u32,
    pub version: u16,
    pub type_: u16,
    pub request_id: u32,
    pub body_len: u32,
}

const _: () = assert!(mem::size_of::<Header>() == HEADER_BYTES);
const _: () = assert!(mem::offset_of!(Header, magic) == 0);
const _: () = assert!(mem::offset_of!(Header, version) == 4);
const _: () = assert!(mem::offset_of!(Header, type_) == 6);
const _: () = assert!(mem::offset_of!(Header, request_id) == 8);
const _: () = assert!(mem::offset_of!(Header, body_len) == 12);

impl Header {
    pub fn new(type_: u16, request_id: u32, body_len: u32) -> Self {
        Self {
            magic: MAGIC,
            version: VERSION,
            type_,
            request_id,
            body_len,
        }
    }

    pub fn to_bytes(self) -> [u8; HEADER_BYTES] {
        let mut out = [0u8; HEADER_BYTES];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.type_.to_le_bytes());
        out[8..12].copy_from_slice(&self.request_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.body_len.to_le_bytes());
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, ProtocolError> {
        let bytes: &[u8; HEADER_BYTES] = buf
            .get(..HEADER_BYTES)
            .and_then(|slice| slice.try_into().ok())
            .ok_or(ProtocolError::ShortFrame)?;
        let header = Self {
            magic: u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            version: u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
            type_: u16::from_le_bytes(bytes[6..8].try_into().unwrap()),
            request_id: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            body_len: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        };
        if header.magic != MAGIC {
            return Err(ProtocolError::BadMagic);
        }
        if header.body_len as usize > MAX_BODY_BYTES {
            return Err(ProtocolError::BodyTooLarge);
        }
        Ok(header)
    }

    pub fn ensure_version(self) -> Result<Self, ProtocolError> {
        if self.version != VERSION {
            return Err(ProtocolError::BadVersion);
        }
        Ok(self)
    }
}

#[derive(Debug)]
pub struct Message {
    pub header: Header,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub struct Seqpacket {
    fd: OwnedFd,
}

impl AsRawFd for Seqpacket {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.fd.as_raw_fd()
    }
}

impl Seqpacket {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let fd = new_seqpacket()?;
        let (addr, len) = sockaddr(path)?;
        // SAFETY: fd 有效；addr 指向已零初始化的 sockaddr_un。
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast(),
                len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    pub fn connect(path: &Path) -> io::Result<Self> {
        Self::connect_timeout(path, None)
    }

    /// 监听积压满时 connect 会无限阻塞；带超时版本以非阻塞重试实现。
    pub fn connect_timeout(path: &Path, timeout: Option<Duration>) -> io::Result<Self> {
        let fd = new_seqpacket()?;
        set_nonblocking(&fd, true)?;
        let (addr, len) = sockaddr(path)?;
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            // SAFETY: fd 有效；addr 指向已零初始化的 sockaddr_un。
            let rc = unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&addr as *const libc::sockaddr_un).cast(),
                    len,
                )
            };
            if rc == 0 {
                set_nonblocking(&fd, false)?;
                return Ok(Self { fd });
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) | Some(libc::EINPROGRESS) | Some(libc::EAGAIN) => {}
                Some(libc::EISCONN) => {
                    set_nonblocking(&fd, false)?;
                    return Ok(Self { fd });
                }
                _ => return Err(err),
            }
            match deadline {
                None => std::thread::sleep(RETRY_STEP),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "control socket connect timeout",
                        ));
                    }
                    std::thread::sleep(RETRY_STEP.min(deadline - now));
                }
            }
        }
    }

    pub fn listen(&self, backlog: libc::c_int) -> io::Result<()> {
        // SAFETY: fd 是已 bind 的 SEQPACKET 套接字。
        let rc = unsafe { libc::listen(self.fd.as_raw_fd(), backlog) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn accept(&self) -> io::Result<Self> {
        loop {
            // SAFETY: fd 处于监听状态；地址参数为空表示不关心对端地址。
            let raw = unsafe {
                libc::accept4(
                    self.fd.as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if raw < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            // SAFETY: raw 是 accept4 新建且未复制的文件描述符。
            return Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(raw) },
            });
        }
    }

    pub fn send(&self, type_: u16, request_id: u32, body: &[u8]) -> io::Result<()> {
        self.send_timeout(type_, request_id, body, None)
    }

    /// 对端缓冲满时 send 会无限阻塞；带超时版本以 MSG_DONTWAIT + poll 实现。
    pub fn send_timeout(
        &self,
        type_: u16,
        request_id: u32,
        body: &[u8],
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        if body.len() > MAX_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control body exceeds MOZART_CTL_MAX_BODY_BYTES",
            ));
        }
        let mut packet = Vec::with_capacity(HEADER_BYTES + body.len());
        packet.extend_from_slice(&Header::new(type_, request_id, body.len() as u32).to_bytes());
        packet.extend_from_slice(body);
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            // SAFETY: packet 缓冲区有效；MSG_NOSIGNAL 防止对端关闭时触发 SIGPIPE，
            // MSG_DONTWAIT 让缓冲满时立即返回而不是阻塞。
            let sent = unsafe {
                libc::send(
                    self.fd.as_raw_fd(),
                    packet.as_ptr().cast(),
                    packet.len(),
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
                )
            };
            if sent >= 0 {
                if sent as usize == packet.len() {
                    return Ok(());
                }
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short SEQPACKET send",
                ));
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => {
                    let wait = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                    self.wait_writable(wait)?;
                }
                _ => return Err(err),
            }
        }
    }

    pub fn recv(&self, timeout: Option<Duration>) -> io::Result<Message> {
        self.wait_readable(timeout)?;
        let mut buf = vec![0u8; HEADER_BYTES + MAX_BODY_BYTES + 1];
        loop {
            // SAFETY: buf 有效且长度与传入一致。
            let n =
                unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            let n = n as usize;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "control peer closed",
                ));
            }
            if n > HEADER_BYTES + MAX_BODY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "control frame exceeds maximum size",
                ));
            }
            let header = Header::from_bytes(&buf[..n])
                .and_then(Header::ensure_version)
                .map_err(protocol_io)?;
            let body_len = header.body_len as usize;
            if body_len != n - HEADER_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "control body length mismatch",
                ));
            }
            return Ok(Message {
                header,
                body: buf[HEADER_BYTES..n].to_vec(),
            });
        }
    }

    /// 裸 SEQPACKET 收包（事件面：一条消息一个 JSON，无控制信封）。
    /// 超时返回 TimedOut，对端关闭返回 UnexpectedEof，超上限消息按坏帧处理。
    pub fn recv_raw(&self, timeout: Option<Duration>) -> io::Result<Vec<u8>> {
        self.wait_readable(timeout)?;
        let mut buf = vec![0u8; MAX_BODY_BYTES + 1];
        loop {
            // SAFETY: buf 有效且长度与传入一致。
            let n =
                unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            let n = n as usize;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "event peer closed",
                ));
            }
            if n > MAX_BODY_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "event message exceeds maximum size",
                ));
            }
            buf.truncate(n);
            return Ok(buf);
        }
    }

    pub fn wait_readable(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.wait_ready(libc::POLLIN, timeout)
    }

    fn wait_writable(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.wait_ready(libc::POLLOUT, timeout)
    }

    fn wait_ready(&self, events: libc::c_short, timeout: Option<Duration>) -> io::Result<()> {
        let mut pollfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events,
            revents: 0,
        };
        let timeout_ms = match timeout {
            None => -1,
            Some(d) => d.as_millis().min(libc::c_int::MAX as u128) as libc::c_int,
        };
        loop {
            // SAFETY: pollfd 指向单个已初始化的 pollfd。
            let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "control socket recv timeout",
                ));
            }
            return Ok(());
        }
    }
}

fn new_seqpacket() -> io::Result<OwnedFd> {
    // SAFETY: socket() 不访问其他内存。CLOEXEC 防止套接字泄漏给子进程。
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: raw 是刚创建且未复制的文件描述符。
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn set_nonblocking(fd: &OwnedFd, nonblocking: bool) -> io::Result<()> {
    // SAFETY: fcntl 只读写该 fd 的标志位。
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let target = if nonblocking {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    // SAFETY: target 由上一次 F_GETFL 结果派生。
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, target) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn sockaddr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: sockaddr_un 可由全零位模式表示。
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control socket path too long",
        ));
    }
    for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let len = mem::size_of::<libc::sa_family_t>() + bytes.len() + 1;
    Ok((addr, len as libc::socklen_t))
}

fn protocol_io(err: ProtocolError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err)
}

#[cfg(test)]
mod tests {
    #[test]
    fn request_budgets_cover_long_commands() {
        use super::*;
        assert!(MODEL_IMPORT_PREFLIGHT_TIMEOUT_MS < MODEL_IMPORT_SUBMIT_TIMEOUT_MIN_MS);
        assert_eq!(
            request_timeout_ms(1000, DAEMON_MODEL_IMPORT_SUBMIT),
            MODEL_IMPORT_SUBMIT_TIMEOUT_MIN_MS
        );
        assert_eq!(
            request_timeout_ms(20_000, DAEMON_MODEL_IMPORT_SUBMIT),
            120_000
        );
        assert_eq!(
            request_timeout_ms(u64::MAX, DAEMON_MODEL_IMPORT_SUBMIT),
            u64::MAX
        );
        for command in [
            DAEMON_CONFIG_SET,
            DAEMON_FINDER_CONFIG_SET,
            DAEMON_FILE_SUBMIT,
            DAEMON_PRESET_SAVE,
            DAEMON_PRESET_USE,
            DAEMON_PRESET_LIST,
            DAEMON_MODEL_USE,
            DAEMON_MODEL_IMPORT_CANCEL,
            DAEMON_MODEL_REMOVE,
            DAEMON_MODEL_RELOAD,
        ] {
            assert_eq!(request_timeout_ms(0, command), 15_000);
            assert_eq!(request_timeout_ms(1000, command), 15_000);
            assert_eq!(request_timeout_ms(3000, command), 18_000);
            assert_eq!(request_timeout_ms(u64::MAX, command), u64::MAX);
        }
        assert_eq!(request_timeout_ms(0, DAEMON_RVC_CALIBRATE), 20_000);
        assert_eq!(request_timeout_ms(1000, DAEMON_RVC_CALIBRATE), 20_000);
        assert_eq!(request_timeout_ms(2000, DAEMON_RVC_CALIBRATE), 20_000);
        assert_eq!(request_timeout_ms(2500, DAEMON_RVC_CALIBRATE), 25_000);
        assert_eq!(request_timeout_ms(3000, DAEMON_RVC_CALIBRATE), 29_000);
        assert_eq!(request_timeout_ms(5000, DAEMON_RVC_CALIBRATE), 29_000);
        assert_eq!(request_timeout_ms(u64::MAX, DAEMON_RVC_CALIBRATE), 29_000);
        for rpc in [0, 1000, 2500, 3000, 5000, u64::MAX] {
            let budget = request_timeout_ms(rpc, DAEMON_RVC_CALIBRATE);
            assert!(budget >= 20_000, "budget {budget} < 20_000 for rpc={rpc}");
            assert!(
                budget < IDLE_TIMEOUT_MS,
                "budget {budget} >= IDLE_TIMEOUT_MS for rpc={rpc}"
            );
        }
        for command in [
            DAEMON_GET_STATUS,
            DAEMON_MODEL_META_GET,
            DAEMON_MODEL_META_SET,
            DAEMON_MODEL_IMPORT_STATUS,
            DAEMON_MODEL_IMPORT_HISTORY,
            DAEMON_MODEL_AVATAR_FETCH,
        ] {
            assert_eq!(request_timeout_ms(1000, command), 1000);
        }
    }
    use super::*;

    fn socketpair() -> (Seqpacket, Seqpacket) {
        let mut fds = [0; 2];
        // SAFETY: fds 指向可写数组；AF_UNIX + SOCK_SEQPACKET 由内核支持。
        let rc =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "socketpair: {}", io::Error::last_os_error());
        // SAFETY: fds 内是新建且未复制的文件描述符。
        unsafe {
            (
                Seqpacket {
                    fd: OwnedFd::from_raw_fd(fds[0]),
                },
                Seqpacket {
                    fd: OwnedFd::from_raw_fd(fds[1]),
                },
            )
        }
    }

    #[test]
    fn header_bytes_match_c_layout() {
        let bytes = Header::new(DAEMON_HELLO, 0x0102_0304, 5).to_bytes();
        assert_eq!(&bytes[0..4], b"MCTL");
        assert_eq!(&bytes[4..6], &VERSION.to_le_bytes());
        assert_eq!(&bytes[6..8], &DAEMON_HELLO.to_le_bytes());
        assert_eq!(&bytes[8..12], &0x0102_0304u32.to_le_bytes());
        assert_eq!(&bytes[12..16], &5u32.to_le_bytes());
    }

    #[test]
    fn language_chain_command_numbers_match_c_header() {
        assert_eq!(DAEMON_TRANSLATE_SET, 0x0106);
        assert_eq!(DAEMON_SPEECH_SET, 0x0107);
        assert_eq!(DAEMON_SPEECH_STOP, 0x0108);
        assert_eq!(DAEMON_SPEECH_CLEAR, 0x0109);
        assert_eq!(PRE_SPEECH_STOP, 0x0205);
        assert_eq!(ASR_HELLO, 0x0401);
        assert_eq!(ASR_GET_STATUS, 0x0402);
        assert_eq!(BRIDGE_HELLO, 0x0501);
        assert_eq!(BRIDGE_GET_STATUS, 0x0502);
        assert_eq!(BRIDGE_TRANSLATE_SET, 0x0503);
        assert_eq!(BRIDGE_SPEECH_SET, 0x0504);
        assert_eq!(BRIDGE_SPEECH_STOP, 0x0505);
        assert_eq!(BRIDGE_SPEECH_CLEAR, 0x0506);
        assert_eq!(TTS_HELLO, 0x0601);
        assert_eq!(TTS_GET_STATUS, 0x0602);
        assert_eq!(TTS_LOAD_MODEL, 0x0603);
        assert_eq!(TTS_UNLOAD_MODEL, 0x0604);
        assert_eq!(TTS_JOB_SUBMIT, 0x0610);
        assert_eq!(TTS_JOB_REPLY, 0x0611);
        assert_eq!(TTS_JOB_STOP, 0x0612);
    }

    #[test]
    fn file_chain_command_numbers_match_c_header() {
        assert_eq!(DAEMON_FILE_SUBMIT, 0x0110);
        assert_eq!(DAEMON_FILE_PAUSE, 0x0111);
        assert_eq!(DAEMON_FILE_RESUME, 0x0112);
        assert_eq!(DAEMON_FILE_CANCEL, 0x0113);
        assert_eq!(DAEMON_FILE_FETCH, 0x0114);
        assert_eq!(DAEMON_FILE_STATUS, 0x0115);
        assert_eq!(DAEMON_FILE_LIST, 0x0116);
        assert_eq!(DAEMON_MODEL_LIST, 0x0117);
        assert_eq!(DAEMON_RESTART, 0x0118);
        assert_eq!(DAEMON_DEVICE_LIST, 0x0119);
        assert_eq!(DAEMON_CONFIG_SET, 0x011A);
        assert_eq!(DAEMON_CONFIG_GET, 0x011B);
        assert_eq!(DAEMON_CONFIG_SAVE, 0x011C);
        assert_eq!(DAEMON_PRESET_SAVE, 0x011D);
        assert_eq!(DAEMON_PRESET_USE, 0x011E);
        assert_eq!(DAEMON_PRESET_LIST, 0x011F);
        assert_eq!(DAEMON_MODEL_USE, 0x0120);
        assert_eq!(DAEMON_DEVICE_USE, 0x0121);
        assert_eq!(DAEMON_OUTPUT_MODE_SET, 0x0122);
        assert_eq!(DAEMON_SERVICES_START, 0x0123);
        assert_eq!(DAEMON_SERVICES_STOP, 0x0124);
        assert_eq!(DAEMON_MIC_MIXER_SET, 0x0125);
        assert_eq!(DAEMON_MODEL_META_GET, 0x0126);
        assert_eq!(DAEMON_MODEL_META_SET, 0x0127);
        assert_eq!(DAEMON_MODEL_IMPORT_SUBMIT, 0x0128);
        assert_eq!(DAEMON_MODEL_IMPORT_STATUS, 0x0129);
        assert_eq!(DAEMON_MODEL_IMPORT_CANCEL, 0x012A);
        assert_eq!(DAEMON_MODEL_REMOVE, 0x012B);
        assert_eq!(DAEMON_MODEL_RELOAD, 0x012C);
        assert_eq!(DAEMON_MODEL_AVATAR_FETCH, 0x012D);
        assert_eq!(DAEMON_RVC_CALIBRATE, 0x012E);
        assert_eq!(DAEMON_FINDER_WAKE, 0x012F);
        assert_eq!(DAEMON_MODEL_IMPORT_BATCH_SUBMIT, 0x0130);
        assert_eq!(DAEMON_MODEL_IMPORT_HISTORY, 0x0131);
        assert_eq!(DAEMON_FINDER_CONFIG_SET, 0x0132);
        assert_eq!(RVC_LIST_MODELS, 0x0307);
        assert_eq!(RVC_SET_PARAMS, 0x0308);
        assert_eq!(RVC_RELOAD_REGISTRY, 0x0309);
        assert_eq!(RVC_CALIBRATE, 0x030A);
        assert_eq!(RVC_UNLOAD_MODEL, 0x030B);
        assert_eq!(PRE_SET_FILE_MODE, 0x0206);
        assert_eq!(PRE_SET_DSP, 0x0207);
        assert_eq!(PRE_SET_DEVICE, 0x0208);
        assert_eq!(PRE_SET_PLAYOUT, 0x0209);
        assert_eq!(PRE_SET_AEC, 0x020A);
        assert_eq!(PRE_SET_CAPTURE_GAIN, 0x020B);
        assert_eq!(PRE_SET_MIC_MIXER, 0x020C);
        assert_eq!(PRE_SET_DENOISE, 0x020D);
        assert_eq!(ENHANCE_HELLO, 0x0701);
        assert_eq!(ENHANCE_GET_STATUS, 0x0702);
    }

    /// 全部命令号清单：唯一性与分段检查用，新增命令必须登记。
    const ALL_COMMANDS: &[(&str, u16)] = &[
        ("DAEMON_HELLO", DAEMON_HELLO),
        ("DAEMON_GET_STATUS", DAEMON_GET_STATUS),
        ("DAEMON_ROUTE_SET", DAEMON_ROUTE_SET),
        ("DAEMON_MUTE_SET", DAEMON_MUTE_SET),
        ("DAEMON_SHUTDOWN", DAEMON_SHUTDOWN),
        ("DAEMON_TRANSLATE_SET", DAEMON_TRANSLATE_SET),
        ("DAEMON_SPEECH_SET", DAEMON_SPEECH_SET),
        ("DAEMON_SPEECH_STOP", DAEMON_SPEECH_STOP),
        ("DAEMON_SPEECH_CLEAR", DAEMON_SPEECH_CLEAR),
        ("DAEMON_FILE_SUBMIT", DAEMON_FILE_SUBMIT),
        ("DAEMON_FILE_PAUSE", DAEMON_FILE_PAUSE),
        ("DAEMON_FILE_RESUME", DAEMON_FILE_RESUME),
        ("DAEMON_FILE_CANCEL", DAEMON_FILE_CANCEL),
        ("DAEMON_FILE_FETCH", DAEMON_FILE_FETCH),
        ("DAEMON_FILE_STATUS", DAEMON_FILE_STATUS),
        ("DAEMON_FILE_LIST", DAEMON_FILE_LIST),
        ("DAEMON_MODEL_LIST", DAEMON_MODEL_LIST),
        ("DAEMON_RESTART", DAEMON_RESTART),
        ("DAEMON_DEVICE_LIST", DAEMON_DEVICE_LIST),
        ("DAEMON_CONFIG_SET", DAEMON_CONFIG_SET),
        ("DAEMON_CONFIG_GET", DAEMON_CONFIG_GET),
        ("DAEMON_CONFIG_SAVE", DAEMON_CONFIG_SAVE),
        ("DAEMON_PRESET_SAVE", DAEMON_PRESET_SAVE),
        ("DAEMON_PRESET_USE", DAEMON_PRESET_USE),
        ("DAEMON_PRESET_LIST", DAEMON_PRESET_LIST),
        ("DAEMON_MODEL_USE", DAEMON_MODEL_USE),
        ("DAEMON_DEVICE_USE", DAEMON_DEVICE_USE),
        ("DAEMON_OUTPUT_MODE_SET", DAEMON_OUTPUT_MODE_SET),
        ("DAEMON_SERVICES_START", DAEMON_SERVICES_START),
        ("DAEMON_SERVICES_STOP", DAEMON_SERVICES_STOP),
        ("DAEMON_MIC_MIXER_SET", DAEMON_MIC_MIXER_SET),
        ("DAEMON_MODEL_META_GET", DAEMON_MODEL_META_GET),
        ("DAEMON_MODEL_META_SET", DAEMON_MODEL_META_SET),
        ("DAEMON_MODEL_IMPORT_SUBMIT", DAEMON_MODEL_IMPORT_SUBMIT),
        ("DAEMON_MODEL_IMPORT_STATUS", DAEMON_MODEL_IMPORT_STATUS),
        ("DAEMON_MODEL_IMPORT_CANCEL", DAEMON_MODEL_IMPORT_CANCEL),
        ("DAEMON_MODEL_REMOVE", DAEMON_MODEL_REMOVE),
        ("DAEMON_MODEL_RELOAD", DAEMON_MODEL_RELOAD),
        ("DAEMON_MODEL_AVATAR_FETCH", DAEMON_MODEL_AVATAR_FETCH),
        ("DAEMON_RVC_CALIBRATE", DAEMON_RVC_CALIBRATE),
        ("DAEMON_FINDER_WAKE", DAEMON_FINDER_WAKE),
        (
            "DAEMON_MODEL_IMPORT_BATCH_SUBMIT",
            DAEMON_MODEL_IMPORT_BATCH_SUBMIT,
        ),
        ("DAEMON_MODEL_IMPORT_HISTORY", DAEMON_MODEL_IMPORT_HISTORY),
        ("DAEMON_FINDER_CONFIG_SET", DAEMON_FINDER_CONFIG_SET),
        ("PRE_HELLO", PRE_HELLO),
        ("PRE_SET_ROUTE", PRE_SET_ROUTE),
        ("PRE_SET_MUTE", PRE_SET_MUTE),
        ("PRE_GET_STATUS", PRE_GET_STATUS),
        ("PRE_SPEECH_STOP", PRE_SPEECH_STOP),
        ("PRE_SET_FILE_MODE", PRE_SET_FILE_MODE),
        ("PRE_SET_DSP", PRE_SET_DSP),
        ("PRE_SET_DEVICE", PRE_SET_DEVICE),
        ("PRE_SET_PLAYOUT", PRE_SET_PLAYOUT),
        ("PRE_SET_AEC", PRE_SET_AEC),
        ("PRE_SET_CAPTURE_GAIN", PRE_SET_CAPTURE_GAIN),
        ("PRE_SET_MIC_MIXER", PRE_SET_MIC_MIXER),
        ("PRE_SET_DENOISE", PRE_SET_DENOISE),
        ("RVC_HELLO", RVC_HELLO),
        ("RVC_LOAD_MODEL", RVC_LOAD_MODEL),
        ("RVC_START_STREAM", RVC_START_STREAM),
        ("RVC_STOP_STREAM", RVC_STOP_STREAM),
        ("RVC_RESET_STREAM", RVC_RESET_STREAM),
        ("RVC_GET_STATUS", RVC_GET_STATUS),
        ("RVC_LIST_MODELS", RVC_LIST_MODELS),
        ("RVC_SET_PARAMS", RVC_SET_PARAMS),
        ("RVC_RELOAD_REGISTRY", RVC_RELOAD_REGISTRY),
        ("RVC_CALIBRATE", RVC_CALIBRATE),
        ("RVC_UNLOAD_MODEL", RVC_UNLOAD_MODEL),
        ("ASR_HELLO", ASR_HELLO),
        ("ASR_GET_STATUS", ASR_GET_STATUS),
        ("BRIDGE_HELLO", BRIDGE_HELLO),
        ("BRIDGE_GET_STATUS", BRIDGE_GET_STATUS),
        ("BRIDGE_TRANSLATE_SET", BRIDGE_TRANSLATE_SET),
        ("BRIDGE_SPEECH_SET", BRIDGE_SPEECH_SET),
        ("BRIDGE_SPEECH_STOP", BRIDGE_SPEECH_STOP),
        ("BRIDGE_SPEECH_CLEAR", BRIDGE_SPEECH_CLEAR),
        ("TTS_HELLO", TTS_HELLO),
        ("TTS_GET_STATUS", TTS_GET_STATUS),
        ("TTS_LOAD_MODEL", TTS_LOAD_MODEL),
        ("TTS_UNLOAD_MODEL", TTS_UNLOAD_MODEL),
        ("TTS_JOB_SUBMIT", TTS_JOB_SUBMIT),
        ("TTS_JOB_REPLY", TTS_JOB_REPLY),
        ("TTS_JOB_STOP", TTS_JOB_STOP),
        ("ENHANCE_HELLO", ENHANCE_HELLO),
        ("ENHANCE_GET_STATUS", ENHANCE_GET_STATUS),
    ];

    #[test]
    fn command_numbers_unique_and_segmented() {
        for (i, (name, value)) in ALL_COMMANDS.iter().enumerate() {
            for (other_name, other) in &ALL_COMMANDS[i + 1..] {
                assert_ne!(value, other, "{name} 与 {other_name} 命令号重复");
            }
            // 命令号按平面分段：高字节是平面号（ctl.h 注释）。
            let plane = match name.split('_').next().unwrap() {
                "DAEMON" => 0x01u16,
                "PRE" => 0x02,
                "RVC" => 0x03,
                "ASR" => 0x04,
                "BRIDGE" => 0x05,
                "TTS" => 0x06,
                "ENHANCE" => 0x07,
                other => panic!("未知命令平面：{other}"),
            };
            assert_eq!(value >> 8, plane, "{name} 不在 0x{plane:02x}xx 段");
        }
    }

    #[test]
    fn all_commands_match_c_header_definitions() {
        let header_path = concat!(env!("CARGO_MANIFEST_DIR"), "/include/mozart/ctl.h");
        let header = std::fs::read_to_string(header_path)
            .unwrap_or_else(|err| panic!("读不到控制头 {header_path}: {err}"));
        let mut c_commands = std::collections::HashMap::new();
        for line in header.lines() {
            let trimmed = line.split("//").next().unwrap_or("").trim();
            if let Some(rest) = trimmed.strip_prefix("MOZART_CTL_") {
                if let Some((name, value_part)) = rest.split_once('=') {
                    let name = name.trim();
                    let raw = value_part.trim().trim_end_matches(',').trim();
                    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                        let parsed = u16::from_str_radix(hex, 16)
                            .unwrap_or_else(|e| panic!("解析 ctl.h 枚举 {name}={raw} 失败: {e}"));
                        c_commands.insert(name.to_string(), parsed);
                    }
                }
            }
        }
        assert_eq!(
            c_commands.len(),
            ALL_COMMANDS.len(),
            "ctl.h 与 Rust ALL_COMMANDS 命令数量不一致"
        );
        for &(name, value) in ALL_COMMANDS {
            let c_value = c_commands
                .get(name)
                .unwrap_or_else(|| panic!("ctl.h 缺少 MOZART_CTL_{name}"));
            assert_eq!(*c_value, value, "MOZART_CTL_{name} 与 Rust 常量不一致");
        }
    }

    #[test]
    fn bridge_switch_commands_roundtrip() {
        let (a, b) = socketpair();
        a.send(BRIDGE_TRANSLATE_SET, 7, br#"{"enabled":true}"#)
            .unwrap();
        a.send(BRIDGE_SPEECH_STOP, 8, b"").unwrap();

        let first = b.recv(Some(Duration::from_secs(1))).unwrap();
        let first_type = first.header.type_;
        let first_request = first.header.request_id;
        assert_eq!(first_type, BRIDGE_TRANSLATE_SET);
        assert_eq!(first_request, 7);
        assert_eq!(first.body, br#"{"enabled":true}"#);

        let second = b.recv(Some(Duration::from_secs(1))).unwrap();
        let second_type = second.header.type_;
        assert_eq!(second_type, BRIDGE_SPEECH_STOP);
        assert!(second.body.is_empty());
    }

    #[test]
    fn header_decode_rejects_bad_frames() {
        assert_eq!(
            Header::from_bytes(&[0u8; 15]),
            Err(ProtocolError::ShortFrame)
        );

        let mut bytes = Header::new(PRE_HELLO, 1, 0).to_bytes();
        bytes[0] ^= 0xFF;
        assert_eq!(Header::from_bytes(&bytes), Err(ProtocolError::BadMagic));

        let mut bytes = Header::new(PRE_HELLO, 1, 0).to_bytes();
        bytes[12..16].copy_from_slice(&(MAX_BODY_BYTES as u32 + 1).to_le_bytes());
        assert_eq!(Header::from_bytes(&bytes), Err(ProtocolError::BodyTooLarge));

        let mut bytes = Header::new(PRE_HELLO, 1, 0).to_bytes();
        bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
        let header = Header::from_bytes(&bytes).unwrap();
        assert_eq!(header.ensure_version(), Err(ProtocolError::BadVersion));
    }

    #[test]
    fn seqpacket_roundtrip_preserves_boundaries() {
        let (a, b) = socketpair();
        a.send(DAEMON_GET_STATUS, 42, br#"{"x":1}"#).unwrap();
        a.send(DAEMON_MUTE_SET, 43, b"").unwrap();

        let first = b.recv(Some(Duration::from_secs(1))).unwrap();
        let first_type = first.header.type_;
        let first_request = first.header.request_id;
        assert_eq!(first_type, DAEMON_GET_STATUS);
        assert_eq!(first_request, 42);
        assert_eq!(first.body, br#"{"x":1}"#);

        let second = b.recv(Some(Duration::from_secs(1))).unwrap();
        let second_type = second.header.type_;
        assert_eq!(second_type, DAEMON_MUTE_SET);
        assert!(second.body.is_empty());
    }

    #[test]
    fn seqpacket_recv_timeout() {
        let (_a, b) = socketpair();
        let err = b.recv(Some(Duration::from_millis(10))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn recv_raw_preserves_boundaries_without_envelope() {
        let (a, b) = socketpair();
        // SAFETY: a 是测试内创建的 SEQPACKET 套接字；裸 JSON 不带控制信封。
        let first = br#"{"type":"partial"}"#;
        let sent = unsafe {
            libc::send(
                a.fd.as_raw_fd(),
                first.as_ptr().cast(),
                first.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        assert_eq!(sent as usize, first.len());
        let second = br#"{"type":"final"}"#;
        let sent = unsafe {
            libc::send(
                a.fd.as_raw_fd(),
                second.as_ptr().cast(),
                second.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        assert_eq!(sent as usize, second.len());

        assert_eq!(b.recv_raw(Some(Duration::from_secs(1))).unwrap(), first);
        assert_eq!(b.recv_raw(Some(Duration::from_secs(1))).unwrap(), second);
    }

    #[test]
    fn recv_raw_timeout_and_peer_close() {
        let (a, b) = socketpair();
        let err = b.recv_raw(Some(Duration::from_millis(10))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        drop(a);
        let err = b.recv_raw(Some(Duration::from_secs(1))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn send_rejects_oversized_body() {
        let (a, _b) = socketpair();
        let body = vec![0u8; MAX_BODY_BYTES + 1];
        let err = a.send(DAEMON_HELLO, 1, &body).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn recv_rejects_body_length_mismatch() {
        let (a, b) = socketpair();
        let mut packet = Header::new(PRE_GET_STATUS, 3, 5).to_bytes().to_vec();
        packet.extend_from_slice(b"{}");
        // SAFETY: packet 缓冲区有效；a 是测试内创建的 SEQPACKET 套接字。
        let sent = unsafe {
            libc::send(
                a.fd.as_raw_fd(),
                packet.as_ptr().cast(),
                packet.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        assert_eq!(sent as usize, packet.len());
        let err = b.recv(Some(Duration::from_secs(1))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn connect_timeout_bounds_backlog_wait() {
        let dir = std::env::temp_dir().join(format!("mozart-ctl-connect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("listen.sock");
        let _ = std::fs::remove_file(&path);

        let listener = Seqpacket::bind(&path).unwrap();
        listener.listen(1).unwrap();
        // 内核对积压的比较是严格大于：backlog=1 实际容许两条未 accept 连接。
        let first = Seqpacket::connect(&path).unwrap();
        let second = Seqpacket::connect(&path).unwrap();

        let started = Instant::now();
        let err = Seqpacket::connect_timeout(&path, Some(Duration::from_millis(120))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        // poll 毫秒超时允许内核略提前醒来，留 5 ms 容差。
        assert!(started.elapsed() >= Duration::from_millis(115));

        // accept 释放积压后，重试方在超时内接通。
        let retry_path = path.clone();
        let retry = std::thread::spawn(move || {
            Seqpacket::connect_timeout(&retry_path, Some(Duration::from_secs(2)))
        });
        std::thread::sleep(Duration::from_millis(50));
        let accepted_first = listener.accept().unwrap();
        retry.join().unwrap().unwrap();
        let accepted_second = listener.accept().unwrap();

        drop(accepted_first);
        drop(accepted_second);
        drop(first);
        drop(second);
        drop(listener);
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn send_timeout_when_peer_stalls() {
        let (a, _b) = socketpair();
        // SAFETY: setsockopt 只作用于测试内创建的套接字。Unix 套接字的流控
        // 记在发送方 sndbuf 上：内核按 2×8192 生效，两条 8 KiB 消息必然放不下第二条。
        let sndbuf: libc::c_int = 8192;
        let rc = unsafe {
            libc::setsockopt(
                a.fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&sndbuf as *const libc::c_int).cast(),
                mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0);

        let body = vec![0u8; 8192];
        a.send_timeout(PRE_HELLO, 1, &body, Some(Duration::from_secs(1)))
            .unwrap();
        let started = Instant::now();
        let err = a
            .send_timeout(PRE_HELLO, 2, &body, Some(Duration::from_millis(120)))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        // poll 毫秒超时允许内核略提前醒来，留 5 ms 容差。
        assert!(started.elapsed() >= Duration::from_millis(115));
    }

    #[test]
    fn listen_accept_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mozart-ctl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("listen.sock");
        let _ = std::fs::remove_file(&path);

        let listener = Seqpacket::bind(&path).unwrap();
        listener.listen(1).unwrap();

        let client_path = path.clone();
        let client = std::thread::spawn(move || {
            let conn = Seqpacket::connect(&client_path).unwrap();
            conn.send(PRE_GET_STATUS, 9, br#"{"probe":true}"#).unwrap();
        });

        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(1))).unwrap();
        let msg_type = msg.header.type_;
        let request_id = msg.header.request_id;
        assert_eq!(msg_type, PRE_GET_STATUS);
        assert_eq!(request_id, 9);
        client.join().unwrap();

        drop(conn);
        drop(listener);
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn services_lifecycle_commands_use_extended_timeout() {
        assert_eq!(request_timeout_ms(2000, DAEMON_SERVICES_START), 15_000);
        assert_eq!(request_timeout_ms(2000, DAEMON_SERVICES_STOP), 15_000);
        assert_eq!(request_timeout_ms(3000, DAEMON_SERVICES_STOP), 18_000);
        for command in [TTS_LOAD_MODEL, RVC_LOAD_MODEL] {
            assert!(request_timeout_ms(0, command) >= 30_000);
            assert_eq!(request_timeout_ms(1000, command), 30_000);
            assert_eq!(request_timeout_ms(35_000, command), 35_000);
        }
    }
}
