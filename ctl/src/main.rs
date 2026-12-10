mod finder;

use clap::{Parser, Subcommand, ValueEnum};
use finder::FinderAction;
use mozart_core::config::{ensure_log_dir, ensure_run_dir, Config, RvcSessionValues, StartupMode};
use mozart_core::ctl::schema::{
    Activity, ConfigGetRequest, ConfigSetRequest, DeviceEntry, DeviceKind, DeviceListRequest,
    DeviceUseRequest, FileCancelRequest, FileFetchRequest, FileJob, FileJobState, FileProgress,
    FileStatusRequest, FileSubmitRequest, ModelCapabilitiesSummary, ModelEntry,
    ModelImportCancelData, ModelImportCancelRequest, ModelImportFailureClass,
    ModelImportHistoryData, ModelImportHistoryRequest, ModelImportStage, ModelImportState,
    ModelImportStatus, ModelImportSubmitData, ModelImportSubmitRequest, ModelMetaData,
    ModelMetaGetRequest, ModelMetaInput, ModelMetaSetRequest, ModelReloadData, ModelRemoveData,
    ModelRemoveRequest, PresetApplyData, PresetListData, ProcessState, Response, RestartRequest,
    Route, Status, VoiceHint, MODEL_IMPORT_HISTORY_MAX_RECORDS,
};
use mozart_core::ctl::{self, Seqpacket};
use serde_json::{json, Value};
use std::fs;
use std::fs::OpenOptions;
use std::io::{self, IsTerminal};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

pub(crate) const EXIT_ERROR: u8 = 1;
pub(crate) const EXIT_USAGE: u8 = 2;
const EXIT_UNREACHABLE: u8 = 3;
pub(crate) const EXIT_REJECTED: u8 = 4;
const EXIT_TIMEOUT: u8 = 5;

/// 多 RPC 命令（config set / preset / model use）在 daemon 侧最多串行约 7 次
/// RPC：model use 失败恢复最长（状态、停流、LoadModel、提交时状态、起流、
/// 恢复 LoadModel、恢复起流）。客户端超时必须覆盖，否则误报超时。
const CONFIG_SET_RPC_BUDGET: u64 = 7;
const CONFIG_SET_TIMEOUT_FLOOR_MS: u64 = 15_000;

#[derive(Parser)]
#[command(name = "mozart-ctl", version, about = "Mozart 控制面客户端")]
struct Cli {
    /// 配置文件；缺省按 MOZART_CONFIG、./mozart.toml 顺序查找
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// 输出稳定 JSON 数据
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// 启动 daemon 并等待控制 socket 就绪
    Up,
    /// 停止 daemon 及其子进程
    Down,
    /// 查询整机状态
    Status,
    /// 设置输出模式
    Mode {
        #[arg(value_enum)]
        mode: ModeArg,
    },
    /// 切换音频路由
    Route {
        #[command(subcommand)]
        action: RouteAction,
    },
    /// 设置静音
    Mute {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// 字幕翻译开关（经 daemon 转发到桥）
    Translate {
        #[arg(value_enum)]
        state: OnOff,
    },
    /// 翻译播报开关与急停（经 daemon 转发到桥）
    Speech {
        #[command(subcommand)]
        action: SpeechAction,
    },
    /// 文件转换任务
    File {
        #[command(subcommand)]
        action: FileAction,
    },
    /// 模型清单、元数据、导入与热重载
    Model {
        #[command(subcommand)]
        action: ModelAction,
    },
    /// 重启单个服务（重读配置生效，整栈不动）
    Restart {
        #[arg(value_enum)]
        service: ServiceArg,
    },
    /// 启停音频与 AI 业务子服务组（保持 daemon 与 web 在线）
    Services {
        #[command(subcommand)]
        action: ServicesAction,
    },
    /// 音频设备
    Device {
        #[command(subcommand)]
        action: DeviceAction,
    },
    /// 配置持久基线（SPEC-04）
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// 当前已加载模型的预设（SPEC-11）
    Preset {
        #[command(subcommand)]
        action: PresetAction,
    },
    /// AI 权重检索与原料工作区（SPEC-14）
    Finder {
        #[command(subcommand)]
        action: FinderAction,
    },
}

#[derive(Subcommand)]
enum RouteAction {
    Set {
        #[arg(value_enum)]
        route: RouteArg,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Direct,
    Rvc,
    Broadcast,
}

#[derive(Clone, Copy, ValueEnum)]
enum RouteArg {
    Direct,
    Rvc,
}

#[derive(Clone, Copy, ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Subcommand)]
enum SpeechAction {
    /// 开启播报
    On,
    /// 关闭播报（在途自然播完）
    Off,
    /// 关播报并清空待播报队列（在途丢弃）
    Stop,
    /// 清空待播报队列并中止当前播报，保持播报开启
    Clear,
}

#[derive(Subcommand)]
enum FileAction {
    /// 提交本地文件入队（daemon 复制到受管存储）
    Submit {
        /// 源文件路径
        path: PathBuf,
        /// 模型 id；缺省用当前已加载模型
        #[arg(long, value_name = "ID")]
        model: Option<String>,
    },
    /// 暂停队列：不再启动新任务，在跑任务跑完
    Pause,
    /// 恢复队列：继续启动排队任务
    Resume,
    /// 取消任务
    Cancel {
        /// 任务 id
        job_id: String,
    },
    /// 查询任务状态与进度
    Status {
        /// 任务 id
        job_id: String,
    },
    /// 列出队列任务
    List,
    /// 取回结果文件（复制到本地）
    Fetch {
        /// 任务 id
        job_id: String,
        /// 目标路径；缺省当前目录下原文件名主干 + .wav
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VoiceHintPatch(Option<VoiceHint>);

fn parse_voice_hint_patch(raw: &str) -> Result<VoiceHintPatch, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(VoiceHintPatch(None))
    } else {
        VoiceHint::parse(trimmed).map(|hint| VoiceHintPatch(Some(hint)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum TierArg {
    Compact,
    Balanced,
    Large,
    Max,
}

impl TierArg {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Balanced => "balanced",
            Self::Large => "large",
            Self::Max => "max",
        }
    }
}

#[derive(Subcommand)]
enum ModelAction {
    /// 列出模型（id、展示名、是否存在、是否已加载与能力摘要）
    List {
        /// 只列资产存在的模型（exists=true）；缺省列全部
        #[arg(long)]
        available: bool,
    },
    /// 切换当前加载的 RVC 模型（实时流期间会短暂断流重启）
    Use {
        /// 目标模型 id
        id: String,
    },
    /// 导入本地 .pth 或 .zip 权重转化为完整 Mozart 模型资产
    Import {
        /// 输入 .pth 权重文件或 .zip 压缩包路径
        #[arg(value_name = "SOURCE")]
        source: PathBuf,
        /// 可选独立 .index 文件路径
        #[arg(long, value_name = "PATH")]
        index: Option<PathBuf>,
        /// 可选模型主键（缺省按文件名自动生成）
        #[arg(long = "id", value_name = "MODEL_ID")]
        model_id: Option<String>,
        /// 展示名称（支持中文）
        #[arg(long, value_name = "DISPLAY_NAME")]
        name: Option<String>,
        /// 标签（可重复传入多个 --tag）
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// 简短备注
        #[arg(long, value_name = "NOTE")]
        note: Option<String>,
        /// 音域或声线提示（female/male/child/neutral）
        #[arg(long, value_name = "HINT", value_parser = VoiceHint::parse)]
        voice_hint: Option<VoiceHint>,
        /// 来源或作者标注
        #[arg(long = "source", value_name = "SOURCE_LABEL")]
        source_label: Option<String>,
        /// 独立头像图片路径（PNG/JPEG/WebP，≤ 2 MiB）
        #[arg(long, value_name = "IMAGE_PATH")]
        avatar: Option<PathBuf>,
        /// 可选文件链编译档位（compact/balanced/large/max）
        #[arg(long, value_enum)]
        tier: Option<TierArg>,
        /// 跳过停服交互确认（非交互终端必填）
        #[arg(long)]
        yes: bool,
    },
    /// 查询模型导入可用性与当前/最近任务状态
    ImportStatus,
    /// 查询持久化的模型导入终态历史记录（倒序）
    ImportHistory {
        /// 最多返回条数（1..=50，默认 20）
        #[arg(long, value_name = "N")]
        limit: Option<u32>,
    },
    /// 取消进行中的模型导入任务
    ImportCancel {
        /// 可选指定要取消的导入任务 id
        #[arg(long, value_name = "ID")]
        job_id: Option<String>,
    },
    /// 查询或更新模型展示元数据（meta/info.json）
    Meta {
        #[command(subcommand)]
        action: ModelMetaAction,
    },
    /// 设置或清除模型头像
    Avatar {
        #[command(subcommand)]
        action: ModelAvatarAction,
    },
    /// 删除空闲模型（摘除 [[models]] 并视受管路径清理目录）
    Remove {
        /// 目标模型 id
        model_id: String,
        /// 跳过删除确认（非交互终端必填）
        #[arg(long)]
        yes: bool,
    },
    /// 重读 mozart.toml 的 [[models]] 并热重载 rvc 注册表
    Reload,
}

#[derive(Subcommand)]
enum ModelMetaAction {
    /// 读取单个模型的完整元数据
    Get {
        /// 目标模型 id
        model_id: String,
    },
    /// 更新模型展示元数据（至少指定一项修改；空串可清除对应文本字段）
    Set {
        /// 目标模型 id
        model_id: String,
        /// 展示名称（传空串 "" 清除）
        #[arg(long, value_name = "DISPLAY_NAME")]
        name: Option<String>,
        /// 标签（可重复传入多个 --tag）
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// 清空全部标签
        #[arg(long, conflicts_with = "tags")]
        clear_tags: bool,
        /// 简短备注（传空串 "" 清除）
        #[arg(long, value_name = "NOTE")]
        note: Option<String>,
        /// 音域或声线提示（female/male/child/neutral，传空串 "" 清除）
        #[arg(long, value_name = "VAL", value_parser = parse_voice_hint_patch)]
        voice_hint: Option<VoiceHintPatch>,
        /// 来源或作者标注（传空串 "" 清除）
        #[arg(long = "source", value_name = "SOURCE_LABEL")]
        source_label: Option<String>,
    },
}

#[derive(Subcommand)]
enum ModelAvatarAction {
    /// 为模型设置头像图片（PNG/JPEG/WebP，≤ 2 MiB）
    Set {
        /// 目标模型 id
        model_id: String,
        /// 本地图片路径
        image_path: PathBuf,
    },
    /// 清除模型头像
    Clear {
        /// 目标模型 id
        model_id: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ServiceArg {
    Pre,
    Enhance,
    Rvc,
    Asr,
    Tts,
    Bridge,
    Llama,
    Web,
}

#[derive(Subcommand)]
enum ServicesAction {
    /// 启动业务子服务组
    Start,
    /// 停止业务子服务组（保持 daemon 与 web 在线）
    Stop,
}

#[derive(Clone, Copy, ValueEnum)]
enum DeviceKindArg {
    Capture,
    Playback,
}

#[derive(Subcommand)]
enum DeviceAction {
    /// 列出采集/播放设备（ALSA 名、人读标签、方向）
    List {
        /// 列出完整 ALSA 别名清单；缺省只列配置首选（plughw 与 default）
        #[arg(long)]
        all: bool,
    },
    /// 实时临时热切换采集或播放设备（不写回 mozart.toml）
    Use {
        /// 设备方向：capture 或 playback
        kind: DeviceKindArg,
        /// 目标 ALSA 设备名（用 device list 查看）
        device: String,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// 用 daemon 配置加载器离线检查配置；--json 输出模式托管、模型配置与启动期 RVC 预期
    Validate,
    /// 改单个键的持久基线；重启键返回需重启提示
    Set {
        /// 配置键，如 pre.capture_device
        key: String,
        /// 新值；允许负数（如 pitch_shift -6），不被当作选项
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// 读配置基线；缺省键读整份，待重启键在值后提示
    Get {
        /// 配置键；缺省读整份
        key: Option<String>,
    },
    /// 把运行时状态覆盖批量写回基线并清空状态文件（无需重启）
    Save,
}

#[derive(Subcommand)]
enum PresetAction {
    /// 把当前 live 五参数保存到当前模型的 default 预设
    Save,
    /// 载入当前模型的 default 预设，丢弃未保存调参
    Use,
    /// 查看当前模型预设值与 live 值及差异
    List,
}

#[derive(Debug)]
pub(crate) struct CliError {
    code: u8,
    message: String,
}

impl CliError {
    pub(crate) fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mozart-ctl: {}", err.message);
            ExitCode::from(err.code)
        }
    }
}

fn run(cli: Cli) -> Result<(), CliError> {
    let config_path = Config::resolve_path(cli.config.as_deref());
    let config = Config::load_from(config_path.as_deref())
        .map_err(|err| CliError::new(EXIT_ERROR, err.to_string()))?;
    match cli.command {
        Action::Up => up(&config, config_path.as_deref(), cli.json),
        Action::Down => down(&config, cli.json),
        Action::Status => status(&config, cli.json),
        Action::Mode { mode } => {
            let mode = match mode {
                ModeArg::Direct => ctl::schema::OutputMode::Direct,
                ModeArg::Rvc => ctl::schema::OutputMode::Rvc,
                ModeArg::Broadcast => ctl::schema::OutputMode::Broadcast,
            };
            let body = body_json(&ctl::schema::OutputModeSetRequest { mode })?;
            let command = ctl::DAEMON_OUTPUT_MODE_SET;
            let timeout = ctl::request_timeout_ms(config.daemon.rpc_timeout_ms, command);
            let data = call_with_timeout(&config, command, &body, timeout)?;
            println!("{data}");
            Ok(())
        },
        Action::Route { action } => {
            let RouteAction::Set { route } = action;
            route_set(&config, route, cli.json)
        }
        Action::Mute { state } => mute(&config, state == "on", cli.json),
        Action::Translate { state } => translate(&config, matches!(state, OnOff::On), cli.json),
        Action::Speech { action } => speech(&config, action, cli.json),
        Action::File { action } => file_command(&config, action, cli.json),
        Action::Model { action } => model_command(&config, action, cli.json),
        Action::Restart { service } => restart(&config, service, cli.json),
        Action::Services { action } => services_control(&config, action, cli.json),
        Action::Device { action } => match action {
            DeviceAction::List { all } => device_list(&config, cli.json, all),
            DeviceAction::Use { kind, device } => device_use(&config, cli.json, kind, &device),
        },
        Action::Config { action } => match action {
            ConfigAction::Validate => {
                if cli.json {
                    let configured = !config.rvc.model_id.is_empty();
                    println!("{}", json!({
                        "output_mode_managed": config.daemon.startup_mode != StartupMode::Manual,
                        "rvc_model_configured": configured,
                        "startup_rvc_expected": config.daemon.startup_mode == StartupMode::Rvc && configured,
                    }));
                }
                Ok(())
            },
            ConfigAction::Set { key, value } => config_set(&config, &key, &value, cli.json),
            ConfigAction::Get { key } => config_get(&config, key.as_deref(), cli.json),
            ConfigAction::Save => config_save(&config, cli.json),
        },
        Action::Preset { action } => preset_command(&config, action, cli.json),
        Action::Finder { action } => finder::run(&config, action, cli.json),
    }
}

fn up(config: &Config, config_path: Option<&Path>, json_output: bool) -> Result<(), CliError> {
    if probe(config).is_ok() {
        print_state(json_output, "already-running", "daemon already running");
        return Ok(());
    }

    ensure_run_dir(&config.daemon.run_dir).map_err(|err| {
        CliError::new(
            EXIT_ERROR,
            format!("prepare {}: {err}", config.daemon.run_dir.display()),
        )
    })?;
    ensure_log_dir(&config.log_dir()).map_err(|err| {
        CliError::new(
            EXIT_ERROR,
            format!("create {}: {err}", config.log_dir().display()),
        )
    })?;
    let mut child = spawn_daemon(config, config_path)?;

    let deadline = Instant::now() + Duration::from_millis(config.daemon.start_timeout_ms);
    let mut spawn_exit: Option<String> = None;
    loop {
        if spawn_exit.is_none() {
            if let Some(status) = child
                .try_wait()
                .map_err(|err| CliError::new(EXIT_ERROR, err.to_string()))?
            {
                // 并发 up 时本实例可能抢锁失败退出；另一实例正在就绪，继续等 socket，
                // 保持命令幂等。
                spawn_exit = Some(format!("daemon exited during startup: {status}"));
            }
        }
        match probe(config) {
            Ok(_) => {
                if spawn_exit.is_none() {
                    print_state(json_output, "running", "daemon started");
                } else {
                    print_state(json_output, "already-running", "daemon already running");
                }
                return Ok(());
            }
            Err(err) => {
                if Instant::now() >= deadline {
                    return Err(match spawn_exit {
                        Some(message) => CliError::new(EXIT_ERROR, message),
                        None => CliError::new(
                            EXIT_TIMEOUT,
                            format!("daemon did not become ready: {err}"),
                        ),
                    });
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn down(config: &Config, json_output: bool) -> Result<(), CliError> {
    let conn = match Seqpacket::connect_timeout(&config.daemon_socket(), rpc_timeout(config)) {
        Ok(conn) => conn,
        Err(err) if is_unreachable(&err) => {
            print_state(json_output, "not-running", "daemon not running");
            return Ok(());
        }
        Err(err) => return Err(CliError::new(EXIT_UNREACHABLE, format!("connect: {err}"))),
    };
    let response = request(
        &conn,
        ctl::DAEMON_SHUTDOWN,
        b"{}",
        config.daemon.rpc_timeout_ms,
    )
    .map_err(classify_io)?;
    expect_ok(response)?;

    let deadline = Instant::now() + Duration::from_millis(config.daemon.start_timeout_ms);
    loop {
        if Seqpacket::connect_timeout(&config.daemon_socket(), rpc_timeout(config)).is_err() {
            print_state(json_output, "stopped", "daemon stopped");
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(CliError::new(EXIT_TIMEOUT, "daemon did not stop in time"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn status(config: &Config, json_output: bool) -> Result<(), CliError> {
    let conn = connect(config)?;
    let response = request(
        &conn,
        ctl::DAEMON_GET_STATUS,
        b"{}",
        config.daemon.rpc_timeout_ms,
    )
    .map_err(classify_io)?;
    let data = expect_ok(response)?;
    let status: Status = serde_json::from_value(data)
        .map_err(|err| CliError::new(EXIT_ERROR, format!("invalid status payload: {err}")))?;
    if json_output {
        let text = serde_json::to_string_pretty(&status)
            .map_err(|err| CliError::new(EXIT_ERROR, err.to_string()))?;
        println!("{text}");
    } else {
        print_status(&status);
    }
    Ok(())
}

fn route_set(config: &Config, route: RouteArg, json_output: bool) -> Result<(), CliError> {
    let target = match route {
        RouteArg::Direct => Route::Direct,
        RouteArg::Rvc => Route::Rvc,
    };
    let conn = connect(config)?;
    let body = json!({"route": target}).to_string();
    let response = request(
        &conn,
        ctl::DAEMON_ROUTE_SET,
        body.as_bytes(),
        config.daemon.rpc_timeout_ms,
    )
    .map_err(classify_io)?;
    let data = expect_ok(response)?;
    if json_output {
        println!("{data}");
    } else {
        println!("route: {}", route_name(target));
    }
    Ok(())
}

fn mute(config: &Config, mute: bool, json_output: bool) -> Result<(), CliError> {
    let conn = connect(config)?;
    let body = json!({"mute": mute}).to_string();
    let response = request(
        &conn,
        ctl::DAEMON_MUTE_SET,
        body.as_bytes(),
        config.daemon.rpc_timeout_ms,
    )
    .map_err(classify_io)?;
    let data = expect_ok(response)?;
    if json_output {
        println!("{data}");
    } else {
        println!("mute: {}", on_off(mute));
    }
    Ok(())
}

fn translate(config: &Config, enabled: bool, json_output: bool) -> Result<(), CliError> {
    let conn = connect(config)?;
    let body = json!({"enabled": enabled}).to_string();
    let response = request(
        &conn,
        ctl::DAEMON_TRANSLATE_SET,
        body.as_bytes(),
        config.daemon.rpc_timeout_ms,
    )
    .map_err(classify_io)?;
    let data = expect_ok(response)?;
    if json_output {
        println!("{data}");
    } else {
        println!("translate: {}", on_off(enabled));
    }
    Ok(())
}

fn speech(config: &Config, action: SpeechAction, json_output: bool) -> Result<(), CliError> {
    let (type_, body, human) = match action {
        SpeechAction::On => (
            ctl::DAEMON_SPEECH_SET,
            json!({"enabled": true}).to_string(),
            "speech: on",
        ),
        SpeechAction::Off => (
            ctl::DAEMON_SPEECH_SET,
            json!({"enabled": false}).to_string(),
            "speech: off",
        ),
        SpeechAction::Stop => (ctl::DAEMON_SPEECH_STOP, "{}".to_string(), "speech: stopped"),
        SpeechAction::Clear => (
            ctl::DAEMON_SPEECH_CLEAR,
            "{}".to_string(),
            "speech: queue cleared",
        ),
    };
    let conn = connect(config)?;
    let budget = ctl::request_timeout_ms(config.daemon.rpc_timeout_ms, type_);
    let response = request(&conn, type_, body.as_bytes(), budget).map_err(classify_io)?;
    let data = expect_ok(response)?;
    if json_output {
        println!("{data}");
    } else {
        println!("{human}");
    }
    Ok(())
}

fn file_command(config: &Config, action: FileAction, json_output: bool) -> Result<(), CliError> {
    match action {
        FileAction::Submit { path, model } => file_submit(config, path, model, json_output),
        FileAction::Pause => file_pause_resume(config, ctl::DAEMON_FILE_PAUSE, json_output),
        FileAction::Resume => file_pause_resume(config, ctl::DAEMON_FILE_RESUME, json_output),
        FileAction::Cancel { job_id } => file_cancel(config, &job_id, json_output),
        FileAction::Status { job_id } => file_status(config, &job_id, json_output),
        FileAction::List => file_list(config, json_output),
        FileAction::Fetch { job_id, output } => file_fetch(config, &job_id, output, json_output),
    }
}

fn file_submit(
    config: &Config,
    path: PathBuf,
    model: Option<String>,
    json_output: bool,
) -> Result<(), CliError> {
    // 路径按原样交给 daemon：存在性/扩展名/大小由 daemon 入口校验。
    let body = body_json(&FileSubmitRequest {
        path: path.to_string_lossy().into_owned(),
        model_id: model,
    })?;
    let data = call(config, ctl::DAEMON_FILE_SUBMIT, &body)?;
    if json_output {
        println!("{data}");
    } else {
        print_job_ack(&data)?;
    }
    Ok(())
}

fn file_pause_resume(config: &Config, type_: u16, json_output: bool) -> Result<(), CliError> {
    let data = call(config, type_, b"{}")?;
    if json_output {
        println!("{data}");
    } else {
        let paused = bool_field(&data, "paused")?;
        println!("file queue: {}", if paused { "paused" } else { "running" });
    }
    Ok(())
}

fn file_cancel(config: &Config, job_id: &str, json_output: bool) -> Result<(), CliError> {
    let body = body_json(&FileCancelRequest {
        job_id: job_id.to_string(),
    })?;
    let data = call(config, ctl::DAEMON_FILE_CANCEL, &body)?;
    if json_output {
        println!("{data}");
    } else {
        print_job_ack(&data)?;
    }
    Ok(())
}

fn file_status(config: &Config, job_id: &str, json_output: bool) -> Result<(), CliError> {
    let body = body_json(&FileStatusRequest {
        job_id: job_id.to_string(),
    })?;
    let data = call(config, ctl::DAEMON_FILE_STATUS, &body)?;
    if json_output {
        println!("{data}");
    } else {
        let job: FileJob = serde_json::from_value(data)
            .map_err(|err| CliError::new(EXIT_ERROR, format!("invalid file job payload: {err}")))?;
        print_file_job(&job);
    }
    Ok(())
}

fn file_list(config: &Config, json_output: bool) -> Result<(), CliError> {
    let data = call(config, ctl::DAEMON_FILE_LIST, b"{}")?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let jobs = data
        .get("jobs")
        .ok_or_else(|| CliError::new(EXIT_ERROR, "invalid file list payload: missing jobs"))?;
    let jobs: Vec<FileJob> = serde_json::from_value(jobs.clone())
        .map_err(|err| CliError::new(EXIT_ERROR, format!("invalid file list payload: {err}")))?;
    let paused = bool_field(&data, "paused")?;
    print_file_table(&jobs, paused);
    Ok(())
}

fn file_fetch(
    config: &Config,
    job_id: &str,
    output: Option<PathBuf>,
    json_output: bool,
) -> Result<(), CliError> {
    let body = body_json(&FileFetchRequest {
        job_id: job_id.to_string(),
        output: output
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
    })?;
    let data = call(config, ctl::DAEMON_FILE_FETCH, &body)?;
    // v1 同机：daemon 回受管结果绝对路径与缺省名，CLI 复制到目标。
    let source = PathBuf::from(text_field(&data, "output_path")?);
    let dest = match output {
        Some(path) => path,
        None => PathBuf::from(text_field(&data, "name")?),
    };
    copy_result(&source, &dest)?;
    if json_output {
        println!(
            "{}",
            json!({"job_id": job_id, "output_path": dest.to_string_lossy()})
        );
    } else {
        println!("fetched: {}", dest.display());
    }
    Ok(())
}

fn model_command(config: &Config, action: ModelAction, json_output: bool) -> Result<(), CliError> {
    match action {
        ModelAction::List { available } => model_list(config, json_output, available),
        ModelAction::Use { id } => model_use(config, json_output, &id),
        ModelAction::Import {
            source,
            index,
            model_id,
            name,
            tags,
            note,
            voice_hint,
            source_label,
            avatar,
            tier,
            yes,
        } => model_import(
            config,
            ModelImportCliArgs {
                source,
                index,
                model_id,
                name,
                tags,
                note,
                voice_hint,
                source_label,
                avatar,
                tier,
                yes,
            },
            json_output,
        ),
        ModelAction::ImportStatus => model_import_status(config, json_output),
        ModelAction::ImportHistory { limit } => model_import_history(config, limit, json_output),
        ModelAction::ImportCancel { job_id } => model_import_cancel(config, job_id, json_output),
        ModelAction::Meta { action } => match action {
            ModelMetaAction::Get { model_id } => model_meta_get(config, &model_id, json_output),
            ModelMetaAction::Set {
                model_id,
                name,
                tags,
                clear_tags,
                note,
                voice_hint,
                source_label,
            } => model_meta_set(
                config,
                model_id,
                name,
                tags,
                clear_tags,
                note,
                voice_hint,
                source_label,
                json_output,
            ),
        },
        ModelAction::Avatar { action } => match action {
            ModelAvatarAction::Set {
                model_id,
                image_path,
            } => model_avatar_set(config, model_id, image_path, json_output),
            ModelAvatarAction::Clear { model_id } => {
                model_avatar_clear(config, model_id, json_output)
            }
        },
        ModelAction::Remove { model_id, yes } => model_remove(config, model_id, yes, json_output),
        ModelAction::Reload => model_reload(config, json_output),
    }
}

struct ModelImportCliArgs {
    source: PathBuf,
    index: Option<PathBuf>,
    model_id: Option<String>,
    name: Option<String>,
    tags: Vec<String>,
    note: Option<String>,
    voice_hint: Option<VoiceHint>,
    source_label: Option<String>,
    avatar: Option<PathBuf>,
    tier: Option<TierArg>,
    yes: bool,
}

fn model_list(config: &Config, json_output: bool, available: bool) -> Result<(), CliError> {
    let data = call(config, ctl::DAEMON_MODEL_LIST, b"{}")?;
    let models = data
        .get("models")
        .ok_or_else(|| CliError::new(EXIT_ERROR, "invalid model list payload: missing models"))?;
    let mut models: Vec<ModelEntry> = serde_json::from_value(models.clone())
        .map_err(|err| CliError::new(EXIT_ERROR, format!("invalid model list payload: {err}")))?;
    // SPEC-10 滤空：CLI 侧过滤，不改 ListModels 协议；缺省显示全部。
    if available {
        models.retain(|model| model.exists);
    }
    if json_output {
        println!("{}", json!({"models": models}));
        return Ok(());
    }
    if models.is_empty() {
        println!("no models");
        return Ok(());
    }
    print!("{}", format_model_list_table(&models));
    Ok(())
}

fn format_model_list_table(models: &[ModelEntry]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "{:<24} {:<18} {:<7} {:<7} CAPS",
        "MODEL", "NAME", "EXISTS", "LOADED"
    );
    for model in models {
        let name = model
            .meta
            .as_ref()
            .map(|m| m.display_name.as_str())
            .unwrap_or("-");
        let caps = model
            .capabilities
            .as_ref()
            .map(format_model_capabilities)
            .unwrap_or_else(|| "-".to_string());
        let _ = writeln!(
            &mut out,
            "{:<24} {:<18} {:<7} {:<7} {}",
            model.id,
            name,
            yes_no(model.exists),
            yes_no(model.loaded),
            caps
        );
    }
    out
}

fn format_model_capabilities(caps: &ModelCapabilitiesSummary) -> String {
    let mut parts = Vec::new();
    if let Some(sr) = caps.sample_rate {
        if sr % 1000 == 0 {
            parts.push(format!("{}k", sr / 1000));
        } else {
            parts.push(format!("{sr}Hz"));
        }
    }
    if caps.has_realtime {
        parts.push("rt".to_string());
    }
    if caps.has_file {
        parts.push("file".to_string());
    }
    if caps.has_sculptor {
        parts.push("sculptor".to_string());
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(",")
    }
}

fn model_use(config: &Config, json_output: bool, id: &str) -> Result<(), CliError> {
    let body = serde_json::to_string(&json!({"model_id": id}))
        .map_err(|err| CliError::new(EXIT_ERROR, format!("encode request: {err}")))?;
    let data = call_with_timeout(
        config,
        ctl::DAEMON_MODEL_USE,
        body.as_bytes(),
        config_set_timeout_ms(config),
    )?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let previous = data
        .get("previous_model_id")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    println!("model switched: {previous} -> {id}");
    Ok(())
}

fn resolve_local_path(path: &Path) -> Result<String, CliError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| CliError::new(EXIT_ERROR, format!("current directory: {err}")))?
            .join(path)
    };
    Ok(abs.to_string_lossy().into_owned())
}

fn confirm_action(
    yes: bool,
    is_tty: bool,
    prompt: &str,
    non_tty_reason: &str,
    reader: &mut impl io::BufRead,
    writer: &mut impl io::Write,
) -> Result<(), CliError> {
    if yes {
        return Ok(());
    }
    if !is_tty {
        return Err(CliError::new(EXIT_USAGE, non_tty_reason));
    }
    write!(writer, "{prompt} [y/N]: ")
        .and_then(|()| writer.flush())
        .map_err(|err| CliError::new(EXIT_ERROR, format!("prompt failed: {err}")))?;
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|err| CliError::new(EXIT_ERROR, format!("read confirmation: {err}")))?;
    if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(CliError::new(EXIT_ERROR, "operation cancelled"))
    }
}

pub(crate) fn confirm_interactive(
    yes: bool,
    prompt: &str,
    non_tty_reason: &str,
) -> Result<(), CliError> {
    let stdin = io::stdin();
    let is_tty = stdin.is_terminal();
    let mut reader = stdin.lock();
    let mut stderr = io::stderr();
    confirm_action(yes, is_tty, prompt, non_tty_reason, &mut reader, &mut stderr)
}

fn build_import_request(args: ModelImportCliArgs) -> Result<ModelImportSubmitRequest, CliError> {
    let source_path = resolve_local_path(&args.source)?;
    let index_path = args
        .index
        .as_deref()
        .map(resolve_local_path)
        .transpose()?;
    let avatar_path = args
        .avatar
        .as_deref()
        .map(resolve_local_path)
        .transpose()?;
    let meta = ModelMetaInput {
        display_name: args.name,
        tags: if args.tags.is_empty() {
            None
        } else {
            Some(args.tags)
        },
        note: args.note,
        voice_hint: args.voice_hint.map(Some),
        source: args.source_label,
    };
    let meta = (!meta.is_empty()).then_some(meta);
    Ok(ModelImportSubmitRequest {
        source_path,
        index_path,
        model_id: args.model_id,
        meta,
        avatar_path,
        tier: args.tier.map(|tier| tier.as_str().to_string()),
        item_id: None,
        sculptor_params: None,
        confirm_stop_services: true,
    })
}

fn model_import(
    config: &Config,
    args: ModelImportCliArgs,
    json_output: bool,
) -> Result<(), CliError> {
    confirm_interactive(
        args.yes,
        "导入模型将暂停实时音频与语音服务数分钟，完成后自动恢复，是否继续？",
        "model import requires interactive confirmation or --yes",
    )?;
    let request = build_import_request(args)?;
    let body = body_json(&request)?;
    let timeout = ctl::request_timeout_ms(
        config.daemon.rpc_timeout_ms,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
    );
    let data = call_with_timeout(config, ctl::DAEMON_MODEL_IMPORT_SUBMIT, &body, timeout)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let submitted: ModelImportSubmitData = serde_json::from_value(data).map_err(|err| {
        CliError::new(
            EXIT_ERROR,
            format!("invalid model import submit payload: {err}"),
        )
    })?;
    println!(
        "import started: job={} model={} state={}",
        submitted.job_id,
        submitted.model_id,
        import_state_name(submitted.state)
    );
    Ok(())
}

fn model_import_status(config: &Config, json_output: bool) -> Result<(), CliError> {
    let data = call(config, ctl::DAEMON_MODEL_IMPORT_STATUS, b"{}")?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let status: ModelImportStatus = serde_json::from_value(data).map_err(|err| {
        CliError::new(
            EXIT_ERROR,
            format!("invalid model import status payload: {err}"),
        )
    })?;
    print!("{}", format_model_import_status(&status));
    Ok(())
}

fn model_import_history(
    config: &Config,
    limit: Option<u32>,
    json_output: bool,
) -> Result<(), CliError> {
    if let Some(n) = limit {
        if n == 0 || (n as usize) > MODEL_IMPORT_HISTORY_MAX_RECORDS {
            return Err(CliError::new(
                EXIT_USAGE,
                format!("limit must be within 1..={MODEL_IMPORT_HISTORY_MAX_RECORDS}"),
            ));
        }
    }
    let body = body_json(&ModelImportHistoryRequest { limit })?;
    let data = call(config, ctl::DAEMON_MODEL_IMPORT_HISTORY, &body)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let history: ModelImportHistoryData = serde_json::from_value(data).map_err(|err| {
        CliError::new(
            EXIT_ERROR,
            format!("invalid model import history payload: {err}"),
        )
    })?;
    print!("{}", format_model_import_history(&history));
    Ok(())
}

fn format_model_import_history(history: &ModelImportHistoryData) -> String {
    use std::fmt::Write as _;
    if history.records.is_empty() {
        return "no model import history\n".to_string();
    }
    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "{:<22} {:<20} {:<10} {:<18} DETAIL",
        "JOB", "MODEL", "STATE", "STAGE"
    );
    for rec in &history.records {
        let mut detail = String::new();
        if let Some(class) = rec.failure_class {
            let _ = write!(&mut detail, "[{}]", import_failure_class_name(class));
        }
        if let Some(err) = rec.error.as_deref() {
            if !detail.is_empty() {
                detail.push(' ');
            }
            detail.push_str(err);
        } else if detail.is_empty() {
            detail.push('-');
        }
        let _ = writeln!(
            &mut out,
            "{:<22} {:<20} {:<10} {:<18} {}",
            rec.job_id,
            rec.model_id,
            import_state_name(rec.state),
            import_stage_name(rec.stage),
            detail
        );
    }
    out
}

fn format_model_import_status(status: &ModelImportStatus) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    match (status.available, status.unavailable_reason.as_deref()) {
        (true, _) => {
            let _ = writeln!(&mut out, "available yes");
        }
        (false, Some(reason)) => {
            let _ = writeln!(&mut out, "available no ({reason})");
        }
        (false, None) => {
            let _ = writeln!(&mut out, "available no");
        }
    }
    let _ = writeln!(&mut out, "state     {}", import_state_name(status.state));
    if let Some(job_id) = &status.job_id {
        let _ = writeln!(&mut out, "job       {job_id}");
    }
    if let Some(model_id) = &status.model_id {
        match status.display_name.as_deref() {
            Some(name) if name != model_id => {
                let _ = writeln!(&mut out, "model     {model_id} ({name})");
            }
            _ => {
                let _ = writeln!(&mut out, "model     {model_id}");
            }
        }
    }
    if let Some(stage) = status.stage {
        let _ = writeln!(
            &mut out,
            "progress  {} {}%",
            import_stage_name(stage),
            status.percent
        );
    } else if status.state == ModelImportState::Completed {
        let _ = writeln!(&mut out, "progress  {}%", status.percent);
    }
    if let Some(error) = &status.error {
        let _ = writeln!(&mut out, "error     {error}");
    }
    if let Some(class) = status.failure_class {
        let _ = writeln!(&mut out, "class     {}", import_failure_class_name(class));
    }
    if let Some(batch_id) = &status.batch_id {
        match (status.batch_index, status.batch_total) {
            (Some(idx), Some(total)) => {
                let _ = writeln!(&mut out, "batch     {batch_id} ({idx}/{total})");
            }
            _ => {
                let _ = writeln!(&mut out, "batch     {batch_id}");
            }
        }
        for item in &status.batch_results {
            let class_suffix = item
                .failure_class
                .map(|c| format!(" [{}]", import_failure_class_name(c)))
                .unwrap_or_default();
            let err_suffix = item
                .error
                .as_deref()
                .map(|e| format!(": {e}"))
                .unwrap_or_default();
            let _ = writeln!(
                &mut out,
                "  item    {} {}{class_suffix}{err_suffix}",
                item.model_id,
                import_state_name(item.state)
            );
        }
    }
    if status.max_upload_bytes > 0 {
        let _ = writeln!(
            &mut out,
            "max_upload {} MiB",
            status.max_upload_bytes / (1024 * 1024)
        );
    }
    out
}

fn model_import_cancel(
    config: &Config,
    job_id: Option<String>,
    json_output: bool,
) -> Result<(), CliError> {
    let body = body_json(&ModelImportCancelRequest { job_id })?;
    let timeout = ctl::request_timeout_ms(
        config.daemon.rpc_timeout_ms,
        ctl::DAEMON_MODEL_IMPORT_CANCEL,
    );
    let data = call_with_timeout(config, ctl::DAEMON_MODEL_IMPORT_CANCEL, &body, timeout)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let cancelled: ModelImportCancelData = serde_json::from_value(data).map_err(|err| {
        CliError::new(
            EXIT_ERROR,
            format!("invalid model import cancel payload: {err}"),
        )
    })?;
    println!(
        "import: {} ({})",
        cancelled.job_id,
        import_state_name(cancelled.state)
    );
    Ok(())
}

fn model_meta_get(config: &Config, model_id: &str, json_output: bool) -> Result<(), CliError> {
    let body = body_json(&ModelMetaGetRequest {
        model_id: model_id.to_string(),
    })?;
    let data = call(config, ctl::DAEMON_MODEL_META_GET, &body)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let meta: ModelMetaData = serde_json::from_value(data).map_err(|err| {
        CliError::new(EXIT_ERROR, format!("invalid model meta payload: {err}"))
    })?;
    print!("{}", format_model_meta(&meta));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_meta_set_request(
    model_id: String,
    name: Option<String>,
    tags: Vec<String>,
    clear_tags: bool,
    note: Option<String>,
    voice_hint: Option<VoiceHintPatch>,
    source_label: Option<String>,
) -> Result<ModelMetaSetRequest, CliError> {
    let tags_patch = if clear_tags {
        Some(Vec::new())
    } else if !tags.is_empty() {
        Some(tags)
    } else {
        None
    };
    let req = ModelMetaSetRequest {
        model_id,
        display_name: name,
        tags: tags_patch,
        note,
        voice_hint: voice_hint.map(|patch| patch.0),
        source: source_label,
        avatar_path: None,
        clear_avatar: false,
    };
    if req.meta_input().is_empty() {
        return Err(CliError::new(
            EXIT_USAGE,
            "at least one field must be specified (--name, --tag, --clear-tags, --note, --voice-hint, or --source)",
        ));
    }
    Ok(req)
}

#[allow(clippy::too_many_arguments)]
fn model_meta_set(
    config: &Config,
    model_id: String,
    name: Option<String>,
    tags: Vec<String>,
    clear_tags: bool,
    note: Option<String>,
    voice_hint: Option<VoiceHintPatch>,
    source_label: Option<String>,
    json_output: bool,
) -> Result<(), CliError> {
    let req = build_meta_set_request(
        model_id,
        name,
        tags,
        clear_tags,
        note,
        voice_hint,
        source_label,
    )?;
    let body = body_json(&req)?;
    let data = call(config, ctl::DAEMON_MODEL_META_SET, &body)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let meta: ModelMetaData = serde_json::from_value(data).map_err(|err| {
        CliError::new(EXIT_ERROR, format!("invalid model meta payload: {err}"))
    })?;
    print!("{}", format_model_meta(&meta));
    Ok(())
}

fn format_model_meta(data: &ModelMetaData) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(&mut out, "model        {}", data.model_id);
    let _ = writeln!(
        &mut out,
        "display_name {}",
        data.meta.display_name.as_deref().unwrap_or("-")
    );
    let tags = if data.meta.tags.is_empty() {
        "-".to_string()
    } else {
        data.meta.tags.join(", ")
    };
    let _ = writeln!(&mut out, "tags         {tags}");
    let _ = writeln!(
        &mut out,
        "note         {}",
        data.meta.note.as_deref().unwrap_or("-")
    );
    let _ = writeln!(
        &mut out,
        "voice_hint   {}",
        data.meta
            .voice_hint
            .map(VoiceHint::as_str)
            .unwrap_or("-")
    );
    let _ = writeln!(
        &mut out,
        "source       {}",
        data.meta.source.as_deref().unwrap_or("-")
    );
    let avatar = data
        .meta
        .avatar
        .as_ref()
        .map(|a| format!("{} ({})", a.file, a.mime))
        .unwrap_or_else(|| "-".to_string());
    let _ = writeln!(&mut out, "avatar       {avatar}");
    let _ = writeln!(
        &mut out,
        "updated_at   {}",
        data.meta.updated_at.as_deref().unwrap_or("-")
    );
    out
}

fn model_avatar_set(
    config: &Config,
    model_id: String,
    image_path: PathBuf,
    json_output: bool,
) -> Result<(), CliError> {
    let abs_path = resolve_local_path(&image_path)?;
    let req = ModelMetaSetRequest {
        model_id: model_id.clone(),
        display_name: None,
        tags: None,
        note: None,
        voice_hint: None,
        source: None,
        avatar_path: Some(abs_path),
        clear_avatar: false,
    };
    let body = body_json(&req)?;
    let data = call(config, ctl::DAEMON_MODEL_META_SET, &body)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let updated: ModelMetaData = serde_json::from_value(data).map_err(|err| {
        CliError::new(EXIT_ERROR, format!("invalid model meta payload: {err}"))
    })?;
    if let Some(avatar) = &updated.meta.avatar {
        println!(
            "avatar updated: {} ({}, {})",
            updated.model_id, avatar.file, avatar.mime
        );
    } else {
        println!("avatar updated: {}", updated.model_id);
    }
    Ok(())
}

fn model_avatar_clear(
    config: &Config,
    model_id: String,
    json_output: bool,
) -> Result<(), CliError> {
    let req = ModelMetaSetRequest {
        model_id: model_id.clone(),
        display_name: None,
        tags: None,
        note: None,
        voice_hint: None,
        source: None,
        avatar_path: None,
        clear_avatar: true,
    };
    let body = body_json(&req)?;
    let data = call(config, ctl::DAEMON_MODEL_META_SET, &body)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    println!("avatar cleared: {model_id}");
    Ok(())
}

fn model_remove(
    config: &Config,
    model_id: String,
    yes: bool,
    json_output: bool,
) -> Result<(), CliError> {
    confirm_interactive(
        yes,
        &format!("将从注册表移除模型 '{model_id}'（受管目录文件也将删除），是否继续？"),
        "model remove requires interactive confirmation or --yes",
    )?;
    let body = body_json(&ModelRemoveRequest {
        model_id: model_id.clone(),
    })?;
    let timeout = ctl::request_timeout_ms(config.daemon.rpc_timeout_ms, ctl::DAEMON_MODEL_REMOVE);
    let data = call_with_timeout(config, ctl::DAEMON_MODEL_REMOVE, &body, timeout)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let removed: ModelRemoveData = serde_json::from_value(data).map_err(|err| {
        CliError::new(EXIT_ERROR, format!("invalid model remove payload: {err}"))
    })?;
    println!(
        "model removed: {} (files deleted: {})",
        removed.model_id,
        yes_no(removed.deleted_files)
    );
    Ok(())
}

fn model_reload(config: &Config, json_output: bool) -> Result<(), CliError> {
    let timeout = ctl::request_timeout_ms(config.daemon.rpc_timeout_ms, ctl::DAEMON_MODEL_RELOAD);
    let data = call_with_timeout(config, ctl::DAEMON_MODEL_RELOAD, b"{}", timeout)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let reloaded: ModelReloadData = serde_json::from_value(data).map_err(|err| {
        CliError::new(EXIT_ERROR, format!("invalid model reload payload: {err}"))
    })?;
    println!("models reloaded: {}", reloaded.count);
    Ok(())
}

fn import_state_name(state: ModelImportState) -> &'static str {
    match state {
        ModelImportState::Idle => "idle",
        ModelImportState::Running => "running",
        ModelImportState::Cancelling => "cancelling",
        ModelImportState::Completed => "completed",
        ModelImportState::Failed => "failed",
        ModelImportState::Cancelled => "cancelled",
    }
}

fn import_stage_name(stage: ModelImportStage) -> &'static str {
    match stage {
        ModelImportStage::Preflight => "preflight",
        ModelImportStage::StoppingServices => "stopping_services",
        ModelImportStage::Exporting => "exporting",
        ModelImportStage::CompilingRealtime => "compiling_realtime",
        ModelImportStage::CompilingFile => "compiling_file",
        ModelImportStage::Publishing => "publishing",
        ModelImportStage::RestoringServices => "restoring_services",
    }
}

fn import_failure_class_name(class: ModelImportFailureClass) -> &'static str {
    match class {
        ModelImportFailureClass::IncompatibleWeight => "incompatible_weight",
        ModelImportFailureClass::ResourceOrTimeout => "resource_or_timeout",
        ModelImportFailureClass::ToolchainUnavailable => "toolchain_unavailable",
    }
}

/// 文件/模型命令共用：连接 → 发命令 → 收应答 → ok 取 data。
fn call(config: &Config, type_: u16, body: &[u8]) -> Result<Value, CliError> {
    call_with_timeout(config, type_, body, config.daemon.rpc_timeout_ms)
}

/// 同 `call`，客户端超时由调用方指定：config set、preset 与 model use 覆盖
/// daemon 的多次串行 RPC（含 LoadModel），其他命令沿用 rpc_timeout_ms。
pub(crate) fn call_with_timeout(
    config: &Config,
    type_: u16,
    body: &[u8],
    timeout_ms: u64,
) -> Result<Value, CliError> {
    let conn = connect(config)?;
    let response = request(&conn, type_, body, timeout_ms).map_err(classify_io)?;
    expect_ok(response)
}

fn restart(config: &Config, service: ServiceArg, json_output: bool) -> Result<(), CliError> {
    let name = service_name(service);
    let body = body_json(&RestartRequest {
        service: name.to_string(),
    })?;
    let data = call(config, ctl::DAEMON_RESTART, &body)?;
    if json_output {
        println!("{data}");
    } else {
        println!("{name}: {}", text_field(&data, "state")?);
    }
    Ok(())
}

fn service_name(service: ServiceArg) -> &'static str {
    match service {
        ServiceArg::Pre => "pre",
        ServiceArg::Enhance => "enhance",
        ServiceArg::Rvc => "rvc",
        ServiceArg::Asr => "asr",
        ServiceArg::Tts => "tts",
        ServiceArg::Bridge => "bridge",
        ServiceArg::Llama => "llama",
        ServiceArg::Web => "web",
    }
}

fn services_control(
    config: &Config,
    action: ServicesAction,
    json_output: bool,
) -> Result<(), CliError> {
    let command = match action {
        ServicesAction::Start => ctl::DAEMON_SERVICES_START,
        ServicesAction::Stop => ctl::DAEMON_SERVICES_STOP,
    };
    let data = call_with_timeout(
        config,
        command,
        b"{}",
        ctl::request_timeout_ms(config.daemon.rpc_timeout_ms, command),
    )?;
    if json_output {
        println!("{data}");
    } else {
        println!("services: {}", text_field(&data, "state")?);
    }
    Ok(())
}

fn device_list(config: &Config, json_output: bool, all: bool) -> Result<(), CliError> {
    let body = body_json(&DeviceListRequest { all })?;
    let data = call(config, ctl::DAEMON_DEVICE_LIST, &body)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let devices = data
        .get("devices")
        .ok_or_else(|| CliError::new(EXIT_ERROR, "invalid device list payload: missing devices"))?;
    let devices: Vec<DeviceEntry> = serde_json::from_value(devices.clone())
        .map_err(|err| CliError::new(EXIT_ERROR, format!("invalid device list payload: {err}")))?;
    if devices.is_empty() {
        println!("no devices");
        return Ok(());
    }
    println!("{:<24} {:<9} LABEL", "DEVICE", "KIND");
    for device in &devices {
        println!("{:<24} {:<9} {}", device.id, device.kind, device.label);
    }
    Ok(())
}

fn device_use(
    config: &Config,
    json_output: bool,
    kind: DeviceKindArg,
    device: &str,
) -> Result<(), CliError> {
    let kind = match kind {
        DeviceKindArg::Capture => DeviceKind::Capture,
        DeviceKindArg::Playback => DeviceKind::Playback,
    };
    let body = body_json(&DeviceUseRequest {
        kind,
        device: device.to_string(),
    })?;
    let data = call_with_timeout(
        config,
        ctl::DAEMON_DEVICE_USE,
        &body,
        config_set_timeout_ms(config),
    )?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let previous = data
        .get("previous_device")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    println!("{} device switched: {previous} -> {device}", kind.as_str());
    Ok(())
}

fn config_set(config: &Config, key: &str, value: &str, json_output: bool) -> Result<(), CliError> {
    let body = body_json(&ConfigSetRequest {
        key: key.to_string(),
        value: value.to_string(),
    })?;
    let data = call_with_timeout(
        config,
        ctl::DAEMON_CONFIG_SET,
        &body,
        ctl::request_timeout_ms(config.daemon.rpc_timeout_ms, ctl::DAEMON_CONFIG_SET),
    )?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    println!("{key} = {value}");
    let restart_required = data["restart_required"].as_bool().ok_or_else(|| {
        CliError::new(
            EXIT_ERROR,
            "invalid config set payload: missing restart_required",
        )
    })?;
    if restart_required {
        let affected = data["affected"].as_array().ok_or_else(|| {
            CliError::new(EXIT_ERROR, "invalid config set payload: missing affected")
        })?;
        let services = affected
            .iter()
            .filter_map(|service| service.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        println!("需重启生效：mozart-ctl restart {services}");
    }
    Ok(())
}

fn config_get(config: &Config, key: Option<&str>, json_output: bool) -> Result<(), CliError> {
    let body = body_json(&ConfigGetRequest {
        key: key.map(str::to_string),
    })?;
    let data = call(config, ctl::DAEMON_CONFIG_GET, &body)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let value = data
        .get("value")
        .ok_or_else(|| CliError::new(EXIT_ERROR, "invalid config get payload: missing value"))?;
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| CliError::new(EXIT_ERROR, err.to_string()))?;
    println!("{text}");
    // 基线值可能尚未生效：值后追加待重启键，标记不进值里（--json 契约与人读值都不变形）。
    // 缺字段按空还原（旧 daemon）；字段在但类型错属契约破坏，报错不静默当无待重启。
    let pending: Vec<String> = match data.get("pending_restart_keys") {
        None => Vec::new(),
        Some(Value::Array(keys)) => keys
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    CliError::new(
                        EXIT_ERROR,
                        "invalid config get payload: pending_restart_keys 元素须为字符串",
                    )
                })
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(CliError::new(
                EXIT_ERROR,
                "invalid config get payload: pending_restart_keys 须为数组",
            ))
        }
    };
    // 按段读（如 `config get pre`）时，该段下的待重启键同样要提示。
    let marked: Vec<String> = match key {
        Some(key) => pending
            .into_iter()
            .filter(|name| name == key || name.starts_with(&format!("{key}.")))
            .collect(),
        None => pending,
    };
    if !marked.is_empty() {
        println!("{}", pending_hint(&marked));
    }
    Ok(())
}

fn config_save(config: &Config, json_output: bool) -> Result<(), CliError> {
    let data = call(config, ctl::DAEMON_CONFIG_SAVE, b"{}")?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let saved = data
        .get("saved")
        .and_then(Value::as_u64)
        .ok_or_else(|| CliError::new(EXIT_ERROR, "invalid config save payload: missing saved"))?;
    println!("config saved: {saved} keys");
    Ok(())
}

fn preset_command(
    config: &Config,
    action: PresetAction,
    json_output: bool,
) -> Result<(), CliError> {
    // 三个命令都在 daemon 侧抢 transition 锁并查一次 rvc 状态，poller 持锁
    // 对账会拖长应答：短超时会在服务端已完成写入时报超时。预算同 config set。
    let timeout_ms = ctl::config_set_timeout_ms(config.daemon.rpc_timeout_ms);
    match action {
        PresetAction::Save => {
            let data = call_with_timeout(config, ctl::DAEMON_PRESET_SAVE, b"{}", timeout_ms)?;
            print_preset_apply(&data, "saved", json_output)
        }
        PresetAction::Use => {
            let data = call_with_timeout(config, ctl::DAEMON_PRESET_USE, b"{}", timeout_ms)?;
            print_preset_apply(&data, "loaded", json_output)
        }
        PresetAction::List => {
            let data = call_with_timeout(config, ctl::DAEMON_PRESET_LIST, b"{}", timeout_ms)?;
            if json_output {
                println!("{data}");
                return Ok(());
            }
            let list: PresetListData = serde_json::from_value(data).map_err(|err| {
                CliError::new(EXIT_ERROR, format!("invalid preset list payload: {err}"))
            })?;
            println!(
                "preset {} model={} dirty={}",
                list.preset,
                list.model_id,
                yes_no(list.dirty)
            );
            print_preset_values("preset", &list.preset_values);
            print_preset_values("live  ", &list.live_values);
            Ok(())
        }
    }
}

fn print_preset_apply(data: &Value, action: &str, json_output: bool) -> Result<(), CliError> {
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let apply: PresetApplyData = serde_json::from_value(data.clone())
        .map_err(|err| CliError::new(EXIT_ERROR, format!("invalid preset payload: {err}")))?;
    println!(
        "preset {}: {} (model {})",
        action, apply.preset, apply.model_id
    );
    print_preset_values("values", &apply.values);
    Ok(())
}

fn print_preset_values(prefix: &str, values: &RvcSessionValues) {
    println!(
        "{prefix} pitch={} index={} rms={} protect={} f0={}",
        values.pitch_shift,
        values.index_rate,
        values.rms_mix_rate,
        values.protect,
        values.f0_method
    );
}

pub(crate) fn body_json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, CliError> {
    serde_json::to_vec(value).map_err(|err| CliError::new(EXIT_ERROR, err.to_string()))
}

fn text_field<'a>(data: &'a Value, key: &str) -> Result<&'a str, CliError> {
    data.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| CliError::new(EXIT_ERROR, format!("invalid payload: missing {key}")))
}

fn bool_field(data: &Value, key: &str) -> Result<bool, CliError> {
    data.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| CliError::new(EXIT_ERROR, format!("invalid payload: missing {key}")))
}

/// submit/cancel 应答的人读行：job_id 与 state。
fn print_job_ack(data: &Value) -> Result<(), CliError> {
    let job_id = text_field(data, "job_id")?;
    let state = text_field(data, "state")?;
    println!("job: {job_id} ({state})");
    Ok(())
}

fn print_file_job(job: &FileJob) {
    println!(
        "job      {} name={} model={}",
        job.job_id, job.name, job.model_id
    );
    println!("state    {}", file_state_name(job.state));
    println!("progress {}", progress_text(&job.progress));
    println!("result   {}", if job.result_ready { "ready" } else { "-" });
    if let Some(error) = &job.error {
        println!("error    {error}");
    }
}

fn print_file_table(jobs: &[FileJob], paused: bool) {
    if paused {
        println!("queue paused");
    }
    if jobs.is_empty() {
        println!("no jobs");
        return;
    }
    println!(
        "{:<22} {:<20} {:<12} {:<10} PROGRESS",
        "JOB", "NAME", "MODEL", "STATE"
    );
    for job in jobs {
        println!(
            "{:<22} {:<20} {:<12} {:<10} {}",
            job.job_id,
            job.name,
            job.model_id,
            file_state_name(job.state),
            progress_text(&job.progress)
        );
    }
}

fn progress_text(progress: &FileProgress) -> String {
    let blocks = match (progress.blocks_done, progress.blocks_total) {
        (Some(done), Some(total)) => format!(" blocks={done}/{total}"),
        _ => String::new(),
    };
    format!("{} {}%{blocks}", progress.stage, progress.percent)
}

fn file_state_name(state: FileJobState) -> &'static str {
    match state {
        FileJobState::Queued => "queued",
        FileJobState::Processing => "processing",
        FileJobState::Cancelling => "cancelling",
        FileJobState::Completed => "completed",
        FileJobState::Failed => "failed",
        FileJobState::Cancelled => "cancelled",
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

/// 复制结果到目标。目标已存在时不覆盖：同一文件（含硬链接/符号链接）视为
/// 已取回，幂等成功；不同文件报错退出，不静默清掉用户数据。
/// 用 symlink_metadata 判定已存在（不跟随符号链接，悬空链接也拒绝，避免写穿）。
/// 复制先写目标目录下的临时文件再原子改名：中途失败（ENOSPC、源被驱逐）只清
/// 临时文件，不留半成品目标挡住后续重试。
fn copy_result(source: &Path, dest: &Path) -> Result<(), CliError> {
    if fs::symlink_metadata(dest).is_ok() {
        let same = same_file(source, dest).map_err(|err| {
            CliError::new(EXIT_ERROR, format!("fetch {}: {err}", source.display()))
        })?;
        if same {
            return Ok(());
        }
        return Err(CliError::new(
            EXIT_ERROR,
            format!("destination exists: {}", dest.display()),
        ));
    }
    let dir = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "result".to_string());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{name}.fetch-{}-{stamp}.tmp", std::process::id()));
    let copied = (|| -> io::Result<()> {
        let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let mut input = fs::File::open(source)?;
        io::copy(&mut input, &mut out)?;
        out.sync_all()?;
        fs::rename(&tmp, dest)
    })();
    if copied.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    copied.map_err(|err| {
        CliError::new(
            EXIT_ERROR,
            format!("copy {} -> {}: {err}", source.display(), dest.display()),
        )
    })?;
    Ok(())
}

/// 同一文件判定：设备号 + inode（metadata 跟随符号链接，硬链接也算同一文件）。
/// b 为悬空符号链接时 metadata 失败，视为不同文件：调用方按已存在拒绝，不写穿。
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let a = fs::metadata(a)?;
    let b = match fs::metadata(b) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

fn probe(config: &Config) -> io::Result<Response> {
    let conn = Seqpacket::connect_timeout(&config.daemon_socket(), rpc_timeout(config))?;
    request(
        &conn,
        ctl::DAEMON_HELLO,
        b"{}",
        config.daemon.rpc_timeout_ms,
    )
}

fn spawn_daemon(config: &Config, config_path: Option<&Path>) -> Result<Child, CliError> {
    let bin = daemon_binary();
    let log_path = config.log_dir().join("daemon.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|err| CliError::new(EXIT_ERROR, format!("open {}: {err}", log_path.display())))?;
    let stderr = log
        .try_clone()
        .map_err(|err| CliError::new(EXIT_ERROR, err.to_string()))?;

    let mut command = Command::new(&bin);
    if let Some(path) = config_path {
        command.arg("--config").arg(path);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    // SAFETY: setsid 不访问共享内存；失败时返回错误而不是继续。
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .spawn()
        .map_err(|err| CliError::new(EXIT_ERROR, format!("spawn {}: {err}", bin.display())))
}

fn daemon_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("MOZART_DAEMON_BIN") {
        return PathBuf::from(path);
    }
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("mozart-daemon")));
    sibling
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("mozart-daemon"))
}

fn rpc_timeout(config: &Config) -> Option<Duration> {
    Some(Duration::from_millis(config.daemon.rpc_timeout_ms))
}

/// 多 RPC 命令共用的客户端超时：覆盖 daemon 的串行 RPC 预算，且不低于 15 s。
fn config_set_timeout_ms(config: &Config) -> u64 {
    config
        .daemon
        .rpc_timeout_ms
        .saturating_mul(CONFIG_SET_RPC_BUDGET)
        .max(CONFIG_SET_TIMEOUT_FLOOR_MS)
}

fn connect(config: &Config) -> Result<Seqpacket, CliError> {
    Seqpacket::connect_timeout(&config.daemon_socket(), rpc_timeout(config)).map_err(|err| {
        if is_unreachable(&err) {
            CliError::new(EXIT_UNREACHABLE, format!("daemon not reachable: {err}"))
        } else {
            CliError::new(EXIT_UNREACHABLE, format!("connect: {err}"))
        }
    })
}

pub(crate) fn is_unreachable(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

pub(crate) fn classify_io(err: io::Error) -> CliError {
    match err.kind() {
        io::ErrorKind::TimedOut => CliError::new(EXIT_TIMEOUT, err.to_string()),
        io::ErrorKind::NotFound
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::NotConnected => CliError::new(EXIT_UNREACHABLE, err.to_string()),
        _ => CliError::new(EXIT_ERROR, err.to_string()),
    }
}

fn request(conn: &Seqpacket, type_: u16, body: &[u8], timeout_ms: u64) -> io::Result<Response> {
    let timeout = Duration::from_millis(timeout_ms);
    conn.send_timeout(type_, 1, body, Some(timeout))?;
    let msg = conn.recv(Some(timeout))?;
    serde_json::from_slice(&msg.body).map_err(io::Error::other)
}

fn expect_ok(response: Response) -> Result<Value, CliError> {
    if response.status == "ok" {
        Ok(response.data)
    } else {
        Err(CliError::new(
            EXIT_REJECTED,
            format!("{}: {}", response.code, response.reason),
        ))
    }
}

fn print_state(json_output: bool, state: &str, human: &str) {
    if json_output {
        println!("{}", json!({"state": state}));
    } else {
        println!("{human}");
    }
}

fn print_status(status: &Status) {
    println!(
        "daemon   running pid={} version={} uptime={}s",
        status.daemon.pid, status.daemon.version, status.daemon.uptime_s
    );
    if !status.services_active {
        println!("services stopped (daemon/web online)");
    }
    println!(
        "route    {} (desired {}, gpu {})",
        route_name(status.route.active),
        route_name(status.route.desired),
        activity_name(status.arbiter.gpu.owner)
    );
    println!("mute     {}", on_off(status.mute));
    for (name, info) in [
        ("pre", &status.processes.pre),
        ("enhance", &status.processes.enhance),
        ("rvc", &status.processes.rvc),
        ("asr", &status.processes.asr),
        ("tts", &status.processes.tts),
        ("bridge", &status.processes.bridge),
        ("llama", &status.processes.llama),
        ("web", &status.processes.web),
    ] {
        let pid = info
            .pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "-".to_string());
        let last_error = info
            .last_error
            .as_deref()
            .map(|err| format!(" last_error={err}"))
            .unwrap_or_default();
        println!(
            "process  {name} {} pid={pid} restarts={}{last_error}",
            process_state_name(info.state),
            info.restarts
        );
    }
    if let Some(pre) = &status.pre {
        println!(
            "pre      route={} mute={} speaker={} frames={}/{}/{} queue={}",
            route_name(pre.route),
            on_off(pre.mute),
            pre.speaker_state,
            pre.frames_captured,
            pre.frames_played,
            pre.frames_dropped,
            pre.queue_depth
        );
    }
    if let Some(enhance) = &status.enhance {
        println!("enhance  backend={} frames={}/{} delay_samples={}",
            enhance.backend, enhance.frames_in, enhance.frames_out, enhance.algorithm_delay_samples);
    }
    if let Some(rvc) = &status.rvc {
        println!(
            "rvc      state={} kind={} frames={}/{}/{} queue={}",
            rvc.state,
            rvc.stream_kind.as_deref().unwrap_or("-"),
            rvc.frames_in,
            rvc.frames_out,
            rvc.frames_dropped,
            rvc.queue_depth
        );
    }
    if let Some(params) = &status.rvc_params {
        println!(
            "rvc params pitch={} index={} rms={} protect={} f0={}",
            params.pitch_shift,
            params.index_rate,
            params.rms_mix_rate,
            params.protect,
            params.f0_method
        );
    }
    if let Some(asr) = &status.asr {
        println!(
            "asr      state={} finals={} frames={} bridge={}",
            asr.state,
            asr.finals,
            asr.frames_received,
            on_off(asr.bridge_connected)
        );
    }
    if let Some(tts) = &status.tts {
        println!(
            "tts      state={} synthesized={} failed={} queue={} model={}",
            tts.state,
            tts.synthesized,
            tts.failed,
            tts.queue_depth,
            on_off(tts.model_loaded)
        );
    }
    if let Some(bridge) = &status.bridge {
        println!(
            "bridge   translate={} speech={} translated={} delivered={} llama={} tts={}",
            on_off(bridge.translate_enabled),
            on_off(bridge.speech_enabled),
            bridge.translated,
            bridge.speech_delivered,
            on_off(bridge.llama_connected),
            on_off(bridge.tts_connected)
        );
    }
    if let Some(import) = &status.model_import {
        if import.state != ModelImportState::Idle || !import.available {
            let stage = import
                .stage
                .map(|s| format!(" stage={} {}%", import_stage_name(s), import.percent))
                .unwrap_or_default();
            let model = import
                .model_id
                .as_deref()
                .map(|m| format!(" model={m}"))
                .unwrap_or_default();
            println!(
                "import   available={} state={}{model}{stage}",
                yes_no(import.available),
                import_state_name(import.state)
            );
        }
    }
    if let Some(hw) = &status.hw {
        let cpu = hw
            .cpu_percent
            .map(|value| format!("{value:.1}%"))
            .unwrap_or_else(|| "-".to_string());
        let gpu = hw
            .gpu
            .load_percent
            .map(|value| format!("{value:.1}%"))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "hw       cpu={} mem={}/{} MiB gpu={}",
            cpu,
            hw.memory.used_bytes / (1024 * 1024),
            hw.memory.total_bytes / (1024 * 1024),
            gpu
        );
    }
    if status.degraded.is_empty() {
        println!("degraded -");
    } else {
        println!("degraded {}", status.degraded.join("; "));
    }
    if !status.pending_restart.is_empty() {
        println!("{}", pending_hint(&status.pending_restart));
    }
}

/// 待重启提示行：status 列服务名，config get 列键名，措辞同一来源。
fn pending_hint(names: &[String]) -> String {
    format!(
        "pending  {}（待重启：mozart-ctl restart 生效）",
        names.join(" ")
    )
}

fn route_name(route: Route) -> &'static str {
    match route {
        Route::Direct => "direct",
        Route::Rvc => "rvc",
    }
}

fn activity_name(activity: Option<Activity>) -> &'static str {
    match activity {
        Some(Activity::Realtime) => "realtime",
        Some(Activity::File) => "file",
        None => "-",
    }
}

fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

fn process_state_name(state: ProcessState) -> &'static str {
    match state {
        ProcessState::Stopped => "stopped",
        ProcessState::Starting => "starting",
        ProcessState::Running => "running",
        ProcessState::Restarting => "restarting",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("mozart-ctl").chain(args.iter().copied()))
    }

    #[test]
    fn translate_parses_on_off() {
        assert!(matches!(
            parse(&["translate", "on"]).unwrap().command,
            Action::Translate { state: OnOff::On }
        ));
        assert!(matches!(
            parse(&["translate", "off"]).unwrap().command,
            Action::Translate { state: OnOff::Off }
        ));
        assert!(parse(&["translate", "bogus"]).is_err());
        assert!(parse(&["translate"]).is_err());
    }

    #[test]
    fn speech_parses_on_off_stop() {
        assert!(matches!(
            parse(&["speech", "on"]).unwrap().command,
            Action::Speech {
                action: SpeechAction::On
            }
        ));
        assert!(matches!(
            parse(&["speech", "off"]).unwrap().command,
            Action::Speech {
                action: SpeechAction::Off
            }
        ));
        assert!(matches!(
            parse(&["speech", "stop"]).unwrap().command,
            Action::Speech {
                action: SpeechAction::Stop
            }
        ));
        assert!(matches!(
            parse(&["speech", "clear"]).unwrap().command,
            Action::Speech {
                action: SpeechAction::Clear
            }
        ));
        assert!(parse(&["speech", "bogus"]).is_err());
        assert!(parse(&["speech"]).is_err());
    }

    #[test]
    fn global_flags_parse_with_language_commands() {
        let cli = parse(&["--json", "translate", "on"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Action::Translate { state: OnOff::On }
        ));
        let cli = parse(&["speech", "stop", "--json"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Action::Speech {
                action: SpeechAction::Stop
            }
        ));
    }

    #[test]
    fn file_submit_parses_path_and_optional_model() {
        let cli = parse(&["file", "submit", "/tmp/a.wav"]).unwrap();
        match cli.command {
            Action::File {
                action: FileAction::Submit { path, model },
            } => {
                assert_eq!(path, PathBuf::from("/tmp/a.wav"));
                assert_eq!(model, None);
            }
            _ => panic!("expected file submit"),
        }
        let cli = parse(&["file", "submit", "/tmp/a.wav", "--model", "demo"]).unwrap();
        match cli.command {
            Action::File {
                action: FileAction::Submit { model, .. },
            } => assert_eq!(model.as_deref(), Some("demo")),
            _ => panic!("expected file submit"),
        }
        assert!(parse(&["file", "submit"]).is_err());
        assert!(parse(&["file", "submit", "/tmp/a.wav", "--model"]).is_err());
    }

    #[test]
    fn file_queue_and_job_commands_parse() {
        assert!(matches!(
            parse(&["file", "pause"]).unwrap().command,
            Action::File {
                action: FileAction::Pause
            }
        ));
        assert!(matches!(
            parse(&["file", "resume"]).unwrap().command,
            Action::File {
                action: FileAction::Resume
            }
        ));
        assert!(matches!(
            parse(&["file", "list"]).unwrap().command,
            Action::File {
                action: FileAction::List
            }
        ));
        match parse(&["file", "cancel", "job_1"]).unwrap().command {
            Action::File {
                action: FileAction::Cancel { job_id },
            } => assert_eq!(job_id, "job_1"),
            _ => panic!("expected file cancel"),
        }
        match parse(&["file", "status", "job_1"]).unwrap().command {
            Action::File {
                action: FileAction::Status { job_id },
            } => assert_eq!(job_id, "job_1"),
            _ => panic!("expected file status"),
        }
        assert!(parse(&["file", "cancel"]).is_err());
        assert!(parse(&["file", "status"]).is_err());
        assert!(parse(&["file", "bogus"]).is_err());
        assert!(parse(&["file"]).is_err());
    }

    #[test]
    fn file_fetch_parses_output_short_and_long() {
        for flag in ["-o", "--output"] {
            let cli = parse(&["file", "fetch", "job_1", flag, "/tmp/out.wav"]).unwrap();
            match cli.command {
                Action::File {
                    action: FileAction::Fetch { job_id, output },
                } => {
                    assert_eq!(job_id, "job_1");
                    assert_eq!(output, Some(PathBuf::from("/tmp/out.wav")));
                }
                _ => panic!("expected file fetch"),
            }
        }
        let cli = parse(&["file", "fetch", "job_1"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::File {
                action: FileAction::Fetch { output: None, .. }
            }
        ));
        assert!(parse(&["file", "fetch"]).is_err());
        assert!(parse(&["file", "fetch", "job_1", "-o"]).is_err());
    }

    #[test]
    fn model_list_parses_and_global_flags_apply() {
        let cli = parse(&["model", "list", "--json"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Action::Model {
                action: ModelAction::List { available: false }
            }
        ));
        assert!(matches!(
            parse(&["model", "list", "--available"]).unwrap().command,
            Action::Model {
                action: ModelAction::List { available: true }
            }
        ));
        let cli = parse(&["--json", "file", "list"]).unwrap();
        assert!(cli.json);
        assert!(parse(&["model"]).is_err());
        assert!(parse(&["model", "bogus"]).is_err());
    }

    #[test]
    fn restart_parses_all_service_names() {
        assert!(matches!(
            parse(&["restart", "enhance"]).unwrap().command,
            Action::Restart { service: ServiceArg::Enhance }
        ));
        assert!(matches!(
            parse(&["restart", "pre"]).unwrap().command,
            Action::Restart {
                service: ServiceArg::Pre
            }
        ));
        assert!(matches!(
            parse(&["restart", "rvc"]).unwrap().command,
            Action::Restart {
                service: ServiceArg::Rvc
            }
        ));
        assert!(matches!(
            parse(&["restart", "asr"]).unwrap().command,
            Action::Restart {
                service: ServiceArg::Asr
            }
        ));
        assert!(matches!(
            parse(&["restart", "tts"]).unwrap().command,
            Action::Restart {
                service: ServiceArg::Tts
            }
        ));
        assert!(matches!(
            parse(&["restart", "bridge"]).unwrap().command,
            Action::Restart {
                service: ServiceArg::Bridge
            }
        ));
        assert!(matches!(
            parse(&["restart", "llama"]).unwrap().command,
            Action::Restart {
                service: ServiceArg::Llama
            }
        ));
        assert!(matches!(
            parse(&["restart", "web"]).unwrap().command,
            Action::Restart {
                service: ServiceArg::Web
            }
        ));
        assert!(parse(&["restart", "bogus"]).is_err());
        assert!(parse(&["restart"]).is_err());
        let cli = parse(&["restart", "rvc", "--json"]).unwrap();
        assert!(cli.json);
    }

    #[test]
    fn services_parses_start_and_stop() {
        assert!(matches!(
            parse(&["services", "start"]).unwrap().command,
            Action::Services {
                action: ServicesAction::Start
            }
        ));
        let cli = parse(&["--json", "services", "stop"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Action::Services {
                action: ServicesAction::Stop
            }
        ));
        assert!(parse(&["services"]).is_err());
        assert!(parse(&["services", "bogus"]).is_err());
    }

    #[test]
    fn device_list_parses_and_global_flags_apply() {
        let cli = parse(&["device", "list", "--json"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Action::Device {
                action: DeviceAction::List { all: false }
            }
        ));
        let cli = parse(&["device", "list", "--all"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Device {
                action: DeviceAction::List { all: true }
            }
        ));
        assert!(parse(&["device"]).is_err());
        assert!(parse(&["device", "bogus"]).is_err());
    }

    #[test]
    fn config_set_timeout_covers_serial_rpcs() {
        let mut config = Config::default();
        config.daemon.rpc_timeout_ms = 1000;
        assert_eq!(
            ctl::config_set_timeout_ms(config.daemon.rpc_timeout_ms),
            15_000,
            "低于下限时取 15 s"
        );
        config.daemon.rpc_timeout_ms = 3000;
        assert_eq!(config_set_timeout_ms(&config), 21_000, "7 倍 RPC 超时覆盖串行调用");
    }

    #[test]
    fn config_set_get_parse() {
        let cli = parse(&["config", "set", "pre.capture_device", "plughw:CARD=X,DEV=0"]).unwrap();
        match cli.command {
            Action::Config {
                action: ConfigAction::Set { key, value },
            } => {
                assert_eq!(key, "pre.capture_device");
                assert_eq!(value, "plughw:CARD=X,DEV=0");
            }
            _ => panic!("expected config set"),
        }
        let cli = parse(&["config", "get"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Config {
                action: ConfigAction::Get { key: None }
            }
        ));
        assert!(matches!(
            parse(&["config", "save"]).unwrap().command,
            Action::Config {
                action: ConfigAction::Save
            }
        ));
        assert!(parse(&["config"]).is_err());
        assert!(parse(&["config", "set", "onlykey"]).is_err());
    }

    #[test]
    fn config_set_accepts_negative_value_without_separator() {
        // pitch_shift 范围 -12..=12，负值是正常用法，不该要求用户加 `--`。
        for raw in ["-6", "-12", "-0.5"] {
            let cli = parse(&["config", "set", "rvc.pitch_shift", raw]).unwrap();
            match cli.command {
                Action::Config {
                    action: ConfigAction::Set { key, value },
                } => {
                    assert_eq!(key, "rvc.pitch_shift");
                    assert_eq!(value, raw, "负值须原样传入");
                }
                _ => panic!("expected config set"),
            }
        }
        // `--` 分隔仍然可用。
        let cli = parse(&["config", "set", "rvc.pitch_shift", "--", "-6"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Config { action: ConfigAction::Set { value, .. } } if value == "-6"
        ));
    }

    #[test]
    fn preset_parses_save_use_list_and_json() {
        assert!(matches!(
            parse(&["preset", "save"]).unwrap().command,
            Action::Preset {
                action: PresetAction::Save
            }
        ));
        assert!(matches!(
            parse(&["preset", "use"]).unwrap().command,
            Action::Preset {
                action: PresetAction::Use
            }
        ));
        let cli = parse(&["--json", "preset", "list"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Action::Preset {
                action: PresetAction::List
            }
        ));
        assert!(parse(&["preset"]).is_err());
        assert!(parse(&["preset", "bogus"]).is_err());
        assert!(parse(&["preset", "use", "default"]).is_err());
    }

    #[test]
    fn device_use_parses_kind_and_device() {
        let cli = parse(&["device", "use", "capture", "plughw:CARD=MIC,DEV=0"]).unwrap();
        assert!(matches!(
            cli.command,
            Action::Device {
                action: DeviceAction::Use {
                    kind: DeviceKindArg::Capture,
                    device,
                }
            } if device == "plughw:CARD=MIC,DEV=0"
        ));
        let cli = parse(&["--json", "device", "use", "playback", "default"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Action::Device {
                action: DeviceAction::Use {
                    kind: DeviceKindArg::Playback,
                    device,
                }
            } if device == "default"
        ));
        assert!(parse(&["device", "use"]).is_err());
        assert!(parse(&["device", "use", "duplex", "default"]).is_err());
        assert!(parse(&["device", "use", "capture"]).is_err());
    }

    #[test]
    fn model_import_parses_all_options_and_positional_vs_source_flag() {
        let cli = parse(&[
            "model",
            "import",
            "/tmp/voice.zip",
            "--index",
            "/tmp/voice.index",
            "--id",
            "frieren-40k",
            "--name",
            "芙莉莲",
            "--tag",
            "动漫",
            "--tag",
            "40k",
            "--note",
            "轻柔女声",
            "--voice-hint",
            "female",
            "--source",
            "自备素材",
            "--avatar",
            "/tmp/avatar.png",
            "--tier",
            "balanced",
            "--yes",
            "--json",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Action::Model {
                action:
                    ModelAction::Import {
                        source,
                        index,
                        model_id,
                        name,
                        tags,
                        note,
                        voice_hint,
                        source_label,
                        avatar,
                        tier,
                        yes,
                    },
            } => {
                assert_eq!(source, PathBuf::from("/tmp/voice.zip"));
                assert_eq!(index, Some(PathBuf::from("/tmp/voice.index")));
                assert_eq!(model_id.as_deref(), Some("frieren-40k"));
                assert_eq!(name.as_deref(), Some("芙莉莲"));
                assert_eq!(tags, vec!["动漫", "40k"]);
                assert_eq!(note.as_deref(), Some("轻柔女声"));
                assert_eq!(voice_hint, Some(VoiceHint::Female));
                assert_eq!(source_label.as_deref(), Some("自备素材"));
                assert_eq!(avatar, Some(PathBuf::from("/tmp/avatar.png")));
                assert_eq!(tier, Some(TierArg::Balanced));
                assert!(yes);
            }
            _ => panic!("expected model import"),
        }
        assert!(parse(&["model", "import"]).is_err());
        assert!(parse(&["model", "import", "/tmp/a.pth", "--voice-hint", "robot"]).is_err());
        assert!(parse(&["model", "import", "/tmp/a.pth", "--tier", "invalid"]).is_err());
    }

    #[test]
    fn model_management_subcommands_parse_cleanly() {
        assert!(matches!(
            parse(&["model", "import-status"]).unwrap().command,
            Action::Model {
                action: ModelAction::ImportStatus
            }
        ));
        assert!(matches!(
            parse(&["model", "import-history"]).unwrap().command,
            Action::Model {
                action: ModelAction::ImportHistory { limit: None }
            }
        ));
        assert!(matches!(
            parse(&["model", "import-history", "--limit", "10"])
                .unwrap()
                .command,
            Action::Model {
                action: ModelAction::ImportHistory { limit: Some(10) }
            }
        ));
        assert!(matches!(
            parse(&["model", "import-cancel"]).unwrap().command,
            Action::Model {
                action: ModelAction::ImportCancel { job_id: None }
            }
        ));
        assert!(matches!(
            parse(&["model", "import-cancel", "--job-id", "import_1"])
                .unwrap()
                .command,
            Action::Model {
                action: ModelAction::ImportCancel { job_id: Some(ref id) }
            } if id == "import_1"
        ));
        assert!(matches!(
            parse(&["model", "meta", "get", "demo"]).unwrap().command,
            Action::Model {
                action: ModelAction::Meta {
                    action: ModelMetaAction::Get { ref model_id }
                }
            } if model_id == "demo"
        ));
        match parse(&[
            "model",
            "meta",
            "set",
            "demo",
            "--name",
            "新名",
            "--tag",
            "a",
            "--tag",
            "b",
            "--note",
            "备注",
            "--voice-hint",
            "neutral",
            "--source",
            "自制",
        ])
        .unwrap()
        .command
        {
            Action::Model {
                action:
                    ModelAction::Meta {
                        action:
                            ModelMetaAction::Set {
                                model_id,
                                name,
                                tags,
                                clear_tags,
                                note,
                                voice_hint,
                                source_label,
                            },
                    },
            } => {
                assert_eq!(model_id, "demo");
                assert_eq!(name.as_deref(), Some("新名"));
                assert_eq!(tags, vec!["a", "b"]);
                assert!(!clear_tags);
                assert_eq!(note.as_deref(), Some("备注"));
                assert_eq!(voice_hint, Some(VoiceHintPatch(Some(VoiceHint::Neutral))));
                assert_eq!(source_label.as_deref(), Some("自制"));
            }
            _ => panic!("expected model meta set"),
        }
        // --clear-tags 与 --tag 互斥；--voice-hint "" 解析为显式清除。
        assert!(parse(&["model", "meta", "set", "demo", "--clear-tags", "--tag", "x"]).is_err());
        match parse(&["model", "meta", "set", "demo", "--clear-tags", "--voice-hint", ""])
            .unwrap()
            .command
        {
            Action::Model {
                action:
                    ModelAction::Meta {
                        action:
                            ModelMetaAction::Set {
                                clear_tags,
                                voice_hint,
                                ..
                            },
                    },
            } => {
                assert!(clear_tags);
                assert_eq!(voice_hint, Some(VoiceHintPatch(None)));
            }
            _ => panic!("expected model meta set clear"),
        }
        assert!(matches!(
            parse(&["model", "avatar", "set", "demo", "/tmp/a.png"])
                .unwrap()
                .command,
            Action::Model {
                action: ModelAction::Avatar {
                    action: ModelAvatarAction::Set {
                        ref model_id,
                        ref image_path,
                    }
                }
            } if model_id == "demo" && image_path == Path::new("/tmp/a.png")
        ));
        assert!(matches!(
            parse(&["model", "avatar", "clear", "demo"]).unwrap().command,
            Action::Model {
                action: ModelAction::Avatar {
                    action: ModelAvatarAction::Clear { ref model_id }
                }
            } if model_id == "demo"
        ));
        assert!(matches!(
            parse(&["model", "remove", "demo", "--yes"]).unwrap().command,
            Action::Model {
                action: ModelAction::Remove {
                    ref model_id,
                    yes: true,
                }
            } if model_id == "demo"
        ));
        assert!(matches!(
            parse(&["model", "reload"]).unwrap().command,
            Action::Model {
                action: ModelAction::Reload
            }
        ));
    }

    #[test]
    fn confirm_action_enforces_yes_and_tty_semantics() {
        let mut out = Vec::new();
        // --yes 直接通过。
        assert!(confirm_action(true, false, "提示", "need yes", &mut io::empty(), &mut out).is_ok());
        assert!(out.is_empty());

        // 非交互无 --yes 退出码 2。
        let err =
            confirm_action(false, false, "提示", "need yes", &mut io::empty(), &mut out).unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);
        assert!(err.message.contains("need yes"));

        // 交互确认 y / yes 通过，n / 空输入取消退出码 1。
        for accepted in [b"y\n".as_slice(), b"YES\n".as_slice()] {
            out.clear();
            let mut reader = io::Cursor::new(accepted);
            assert!(confirm_action(false, true, "将暂停服务", "need yes", &mut reader, &mut out).is_ok());
            assert!(String::from_utf8_lossy(&out).contains("将暂停服务"));
        }
        for rejected in [b"n\n".as_slice(), b"\n".as_slice()] {
            out.clear();
            let mut reader = io::Cursor::new(rejected);
            let err =
                confirm_action(false, true, "将暂停服务", "need yes", &mut reader, &mut out)
                    .unwrap_err();
            assert_eq!(err.code, EXIT_ERROR);
        }
    }

    #[test]
    fn build_meta_set_and_import_requests_serialize_expected_envelopes() {
        // 无任何字段时退出码 2。
        let err = build_meta_set_request(
            "demo".to_string(),
            None,
            Vec::new(),
            false,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);

        // 清除标签与 voice_hint 时序列化为 [] 和 null。
        let clear_req = build_meta_set_request(
            "demo".to_string(),
            None,
            Vec::new(),
            true,
            None,
            Some(VoiceHintPatch(None)),
            None,
        )
        .unwrap();
        let val = serde_json::to_value(&clear_req).unwrap();
        assert_eq!(val["model_id"], "demo");
        assert_eq!(val["tags"], json!([]));
        assert!(val.get("voice_hint").is_some() && val["voice_hint"].is_null());
        assert!(val.get("display_name").is_none());

        // 相对路径会展开为绝对路径。
        let import_req = build_import_request(ModelImportCliArgs {
            source: PathBuf::from("voice.zip"),
            index: Some(PathBuf::from("voice.index")),
            model_id: Some("voice-a".to_string()),
            name: Some("星野".to_string()),
            tags: vec!["48k".to_string()],
            note: None,
            voice_hint: Some(VoiceHint::Female),
            source_label: None,
            avatar: Some(PathBuf::from("face.png")),
            tier: Some(TierArg::Compact),
            yes: true,
        })
        .unwrap();
        assert!(Path::new(&import_req.source_path).is_absolute());
        assert!(Path::new(import_req.index_path.as_deref().unwrap()).is_absolute());
        assert!(Path::new(import_req.avatar_path.as_deref().unwrap()).is_absolute());
        assert_eq!(import_req.tier.as_deref(), Some("compact"));
        assert!(import_req.confirm_stop_services);
        let meta = import_req.meta.unwrap();
        assert_eq!(meta.display_name.as_deref(), Some("星野"));
        assert_eq!(meta.voice_hint, Some(Some(VoiceHint::Female)));
    }

    #[test]
    fn format_model_tables_and_status_include_meta_and_capabilities() {
        let models = vec![
            ModelEntry {
                id: "frieren-40k".to_string(),
                exists: true,
                loaded: true,
                meta: Some(mozart_core::ctl::schema::ModelMetaSummary {
                    display_name: "芙莉莲".to_string(),
                    tags: vec!["动漫".to_string()],
                    note: None,
                    voice_hint: Some(VoiceHint::Female),
                    source: None,
                    avatar_version: None,
                }),
                capabilities: Some(ModelCapabilitiesSummary {
                    sample_rate: Some(40_000),
                    has_realtime: true,
                    has_file: true,
                    has_sculptor: true,
                }),
            },
            ModelEntry {
                id: "legacy".to_string(),
                exists: false,
                loaded: false,
                meta: None,
                capabilities: None,
            },
        ];
        let table = format_model_list_table(&models);
        assert!(table.contains("frieren-40k") && table.contains("芙莉莲"));
        assert!(table.contains("40k,rt,file,sculptor"));
        assert!(table.contains("legacy"));

        let import_status = ModelImportStatus {
            available: true,
            unavailable_reason: None,
            state: ModelImportState::Running,
            job_id: Some("import_1".to_string()),
            model_id: Some("frieren-40k".to_string()),
            display_name: Some("芙莉莲".to_string()),
            stage: Some(ModelImportStage::CompilingRealtime),
            percent: 60,
            error: None,
            failure_class: None,
            max_upload_bytes: 512 * 1024 * 1024,
            batch_id: None,
            batch_index: None,
            batch_total: None,
            batch_results: Vec::new(),
        };
        let rendered = format_model_import_status(&import_status);
        assert!(rendered.contains("available yes"));
        assert!(rendered.contains("running"));
        assert!(rendered.contains("frieren-40k (芙莉莲)"));
        assert!(rendered.contains("compiling_realtime 60%"));
        assert!(rendered.contains("512 MiB"));
    }

    #[test]
    fn finder_subcommands_parse_cleanly() {
        use crate::finder::{FinderSourcesAction, FinderStagingAction};

        assert!(matches!(
            parse(&["finder", "status"]).unwrap().command,
            Action::Finder {
                action: FinderAction::Status
            }
        ));
        assert!(matches!(
            parse(&["finder", "sources", "list"]).unwrap().command,
            Action::Finder {
                action: FinderAction::Sources {
                    action: FinderSourcesAction::List
                }
            }
        ));
        assert!(matches!(
            parse(&["finder", "sources", "reload"]).unwrap().command,
            Action::Finder {
                action: FinderAction::Sources {
                    action: FinderSourcesAction::Reload
                }
            }
        ));
        match parse(&["finder", "ask", "find a clear voice", "--json"])
            .unwrap()
            .command
        {
            Action::Finder {
                action: FinderAction::Ask { prompt, session_id },
            } => {
                assert_eq!(prompt, "find a clear voice");
                assert!(session_id.is_none());
            }
            _ => panic!("expected finder ask"),
        }
        assert!(matches!(
            parse(&["finder", "staging", "list"]).unwrap().command,
            Action::Finder {
                action: FinderAction::Staging {
                    action: FinderStagingAction::List
                }
            }
        ));
        match parse(&[
            "finder",
            "staging",
            "install",
            "item-1",
            "item-2",
            "--tier",
            "compact",
            "--yes",
        ])
        .unwrap()
        .command
        {
            Action::Finder {
                action:
                    FinderAction::Staging {
                        action:
                            FinderStagingAction::Install {
                                item_ids,
                                tier,
                                yes,
                            },
                    },
            } => {
                assert_eq!(item_ids, vec!["item-1", "item-2"]);
                assert_eq!(tier, Some(TierArg::Compact));
                assert!(yes);
            }
            _ => panic!("expected finder staging install"),
        }
        match parse(&["finder", "staging", "remove", "item-1", "--yes"])
            .unwrap()
            .command
        {
            Action::Finder {
                action:
                    FinderAction::Staging {
                        action: FinderStagingAction::Remove { item_id, yes },
                    },
            } => {
                assert_eq!(item_id, "item-1");
                assert!(yes);
            }
            _ => panic!("expected finder staging remove"),
        }
        assert!(parse(&["finder"]).is_err());
        assert!(parse(&["finder", "staging", "install"]).is_err());
        assert!(parse(&["finder", "staging", "install", "item-1", "--tier", "bogus"]).is_err());
    }
}
