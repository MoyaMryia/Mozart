use crate::device;
use crate::file::{worker::FileWorker, FileCoordinator};
use crate::finder::FinderSupervisor;
use crate::model_import::{ModelImportManager, IMPORT_IN_PROGRESS_REASON};
use crate::model_meta;
use crate::poller::Poller;
use crate::preset::PresetManager;
use crate::runtime::SharedConfig;
use crate::services::{self, Services};
use crate::state::{lock_state, Role, State, SERVICES_STOP_TIMEOUT_REASON};
use crate::state_file::{self, BridgeRestore, StateFile};
use crate::supervisor::{RestartHandle, Supervisor};
use mozart_core::config::{
    append_model_entry, device_key_kind, ensure_log_dir, ensure_run_dir, get_key,
    remove_model_entry, runtime_key_owner, save_overrides, set_key, state_file_path,
    validate_device_name, write_finder_config, Config, ConfigError,
};
use mozart_core::ctl::schema::{
    self, Activity, ConfigGetRequest, ConfigSetRequest, DaemonFinderConfigSetData,
    DaemonFinderConfigSetRequest, DeviceKind, DeviceListRequest, DeviceUseRequest,
    FileCancelRequest, FileFetchRequest, FileStatusRequest, FileSubmitRequest, MicMixerSetRequest,
    ModelAvatarFetchRequest, ModelImportBatchSubmitRequest, ModelImportCancelRequest,
    ModelImportHistoryRequest, ModelImportSubmitRequest, ModelMetaData, ModelMetaGetRequest,
    ModelMetaInfo, ModelMetaSetRequest, ModelReloadData, ModelRemoveData, ModelRemoveRequest,
    MuteSetRequest, RestartRequest, RouteSetRequest, RvcParams, SwitchSetRequest,
};
use mozart_core::ctl::{self, Message, Seqpacket};
use serde_json::json;
use signal_hook::iterator::Signals;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread;
use std::time::{Duration, Instant};

const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const SERVICES_STOP_TIMEOUT: Duration = Duration::from_secs(4);

/// 控制面共享上下文：每条控制连接持一份克隆。
#[derive(Clone)]
struct Ctx {
    state: Arc<Mutex<State>>,
    services: Arc<Services>,
    file: Arc<FileCoordinator>,
    finder: Arc<FinderSupervisor>,
    model_import: Arc<ModelImportManager>,
    presets: Arc<PresetManager>,
    config: SharedConfig,
    state_file: Arc<Mutex<StateFile>>,
    bridge_restore: Arc<Mutex<BridgeRestore>>,
    config_path: Option<PathBuf>,
    restarts: Arc<Vec<RestartHandle>>,
    /// TOML 写回串行锁：config set / config save / model reload / model remove / model import 的读改写不得交错。
    toml_lock: Arc<Mutex<()>>,
    /// 模型 `meta/` 读写锁：读端共享、写/删盘/导入发布独占，消除读/写撕裂竞态且不阻塞实时路由与 transition 锁。
    meta_lock: Arc<RwLock<()>>,
    running: Arc<AtomicBool>,
    services_active: Arc<AtomicBool>,
}

pub fn serve(config: &Config, config_path: Option<&Path>) -> io::Result<()> {
    ensure_run_dir(&config.daemon.run_dir)?;
    ensure_log_dir(&config.log_dir())?;
    let _lock = lock_instance(config)?;

    let socket_path = config.daemon_socket();
    let _ = std::fs::remove_file(&socket_path);
    let listener = Seqpacket::bind(&socket_path)?;
    listener.listen(64)?;
    eprintln!("mozart-daemon: listening on {}", socket_path.display());

    // 生效配置 = TOML 基线 + 运行时状态覆盖（SPEC-04）。状态文件是存档快照，
    // 启动叠加恢复一次；字幕开关覆盖待桥就绪后下发（bridge_restore）。
    let state_file = StateFile::load(state_file_path())?;
    let mut effective = config.clone();
    state_file::overlay(&mut effective, state_file.overrides());
    let mut initial_state = State::new();
    crate::mode::initialize(&mut initial_state, &effective);
    let mut restore = state_file.bridge_restore();
    if initial_state.output_mode.is_some() {
        restore.speech = None;
    }
    let bridge_restore = Arc::new(Mutex::new(restore));
    let state_file = Arc::new(Mutex::new(state_file));
    let shared = SharedConfig::new(effective);

    // 子进程与 daemon 读同一 TOML：解析出的路径随 spawn 传递（--config）。
    let config_path = config_path.map(|path| path.to_path_buf());
    let state = Arc::new(Mutex::new(initial_state));
    let services = Arc::new(Services::new(&shared));
    let running = Arc::new(AtomicBool::new(true));
    let services_active = Arc::new(AtomicBool::new(true));
    // 预设载入与 config set/save 共用 TOML 串行锁与 transition 锁。
    let toml_lock = Arc::new(Mutex::new(()));
    let meta_lock = Arc::new(RwLock::new(()));
    let presets = Arc::new(PresetManager::new(
        shared.clone(),
        state.clone(),
        services.clone(),
        state_file.clone(),
        config_path.clone(),
        toml_lock.clone(),
    ));
    // SIGTERM/SIGINT 与 Shutdown 同一优雅关停（SPEC-04），幂等。
    // signal-hook 经自管道递送：handler 只写管道（异步信号安全），状态改动
    // 在下面的迭代线程做。线程与 handler 常驻到进程退出：重复信号只是再次
    // 置标志；若中途注销 handler，第二发信号会按默认动作直接杀死进程。
    let mut signals = Signals::new([libc::SIGTERM, libc::SIGINT])
        .map_err(|err| io::Error::other(format!("signal handler: {err}")))?;
    let signal_state = state.clone();
    let signal_running = running.clone();
    thread::spawn(move || {
        for signal in signals.forever() {
            eprintln!("mozart-daemon: received signal {signal}, shutting down");
            lock_state(&signal_state).begin_shutdown();
            signal_running.store(false, Ordering::Release);
        }
    });
    let supervisors = Role::ALL
        .into_iter()
        .map(|role| {
        Supervisor::spawn(
            role,
            shared.clone(),
            config_path.clone(),
            state.clone(),
            running.clone(),
            services_active.clone(),
        )
    })
    .collect::<io::Result<Vec<_>>>()?;
    let restarts = Arc::new(
        supervisors
            .iter()
            .map(Supervisor::restart_handle)
            .collect::<Vec<_>>(),
    );
    if let Some(tts_restart) = restarts.iter().find(|h| h.role() == Role::Tts) {
        services.set_tts_restart(tts_restart.clone());
    }
    // 文件数据面：解码/喂帧/收帧/编码在独立 worker 线程跑，不占控制面。
    let file = Arc::new(FileCoordinator::new(
        shared.clone(),
        state.clone(),
        services.clone(),
        presets.clone(),
        running.clone(),
        Arc::new(FileWorker),
    )?);
    let finder = Arc::new(FinderSupervisor::spawn(
        shared.clone(),
        config_path.clone(),
        running.clone(),
    )?);
    let model_import = Arc::new(ModelImportManager::new(
        shared.clone(),
        config_path.clone(),
        state.clone(),
        services.clone(),
        file.clone(),
        bridge_restore.clone(),
        toml_lock.clone(),
        meta_lock.clone(),
        running.clone(),
        services_active.clone(),
    ));
    let poller = Poller::spawn(
        shared.clone(),
        state.clone(),
        services.clone(),
        presets.clone(),
        file.clone(),
        bridge_restore.clone(),
        state_file.clone(),
        running.clone(),
        services_active.clone(),
    )?;

    let ctx = Ctx {
        state,
        services,
        file,
        finder,
        model_import,
        presets,
        config: shared,
        state_file,
        bridge_restore,
        config_path,
        restarts,
        toml_lock,
        meta_lock,
        running,
        services_active,
    };
    let outcome = accept_loop(&listener, &ctx);
    ctx.running.store(false, Ordering::Release);
    ctx.model_import.shutdown();
    ctx.finder.shutdown();
    for supervisor in supervisors {
        supervisor.join();
    }
    poller.join();
    ctx.file.shutdown();
    drop(listener);
    let _ = std::fs::remove_file(&socket_path);
    outcome
}

fn lock_instance(config: &Config) -> io::Result<File> {
    let path = config.daemon.run_dir.join("daemon.lock");
    let file = OpenOptions::new().create(true).write(true).open(&path)?;
    file.try_lock().map_err(|err| match err {
        std::fs::TryLockError::WouldBlock => {
            io::Error::new(io::ErrorKind::AddrInUse, "daemon already running")
        }
        std::fs::TryLockError::Error(source) => source,
    })?;
    Ok(file)
}

fn lock_state_file(state_file: &Mutex<StateFile>) -> MutexGuard<'_, StateFile> {
    state_file
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_bridge_restore(restore: &Mutex<BridgeRestore>) -> MutexGuard<'_, BridgeRestore> {
    restore
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn accept_loop(listener: &Seqpacket, ctx: &Ctx) -> io::Result<()> {
    while ctx.running.load(Ordering::Acquire) {
        match listener.wait_readable(Some(Duration::from_millis(100))) {
            Ok(()) => match listener.accept() {
                Ok(conn) => {
                    let ctx = ctx.clone();
                    thread::spawn(move || {
                        if let Err(err) = serve_connection(&conn, &ctx) {
                            eprintln!("mozart-daemon: control connection: {err}");
                        }
                    });
                }
                Err(err) => eprintln!("mozart-daemon: accept: {err}"),
            },
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn serve_connection(conn: &Seqpacket, ctx: &Ctx) -> io::Result<()> {
    loop {
        let msg = match conn.recv(Some(IDLE_TIMEOUT)) {
            Ok(msg) => msg,
            Err(err)
                if err.kind() == io::ErrorKind::TimedOut
                    || err.kind() == io::ErrorKind::UnexpectedEof =>
            {
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let (reply, shutdown) = handle_request(ctx, &msg);
        let type_ = msg.header.type_;
        let request_id = msg.header.request_id;
        let rpc_timeout = ctx.config.snapshot().daemon.rpc_timeout_ms;
        conn.send_timeout(
            type_,
            request_id,
            &reply,
            Some(Duration::from_millis(rpc_timeout)),
        )?;
        if shutdown {
            ctx.running.store(false, Ordering::Release);
            return Ok(());
        }
    }
}

fn handle_request(ctx: &Ctx, msg: &Message) -> (Vec<u8>, bool) {
    let type_ = msg.header.type_;
    if type_ == ctl::DAEMON_SHUTDOWN {
        lock_state(&ctx.state).begin_shutdown();
        return (schema::ok_body(json!({})), true);
    }
    if lock_state(&ctx.state).is_shutting_down() {
        return (
            schema::error_body(ctl::CODE_BUSY, "daemon is shutting down"),
            false,
        );
    }
    match type_ {
        ctl::DAEMON_HELLO => (
            schema::ok_body(json!({"version": env!("CARGO_PKG_VERSION")})),
            false,
        ),
        ctl::DAEMON_GET_STATUS => {
            let mut status = lock_state(&ctx.state).status();
            // 当前生效配置里的会话参数：config set 失败回退后仍显示旧值。
            let effective = ctx.config.snapshot();
            let rvc = &effective.rvc;
            status.rvc_manual_params = rvc.manual_params;
            status.rvc_params = Some(RvcParams {
                pitch_shift: rvc.pitch_shift,
                index_rate: rvc.index_rate,
                rms_mix_rate: rvc.rms_mix_rate,
                protect: rvc.protect,
                f0_method: rvc.f0_method.clone(),
            });
            status.model_import = Some(ctx.model_import.status());
            match serde_json::to_value(status) {
                Ok(mut status) => {
                    status["daemon"]["poll_interval_ms"] = json!(effective.daemon.poll_interval_ms);
                    status["file_limits"] =
                        json!({"max_upload_bytes": effective.file.max_upload_bytes});
                    status["api_capabilities"] = json!(["file_fetch_safe_errors_v1"]);
                    (schema::ok_body(status), false)
                }
                Err(err) => (
                    schema::error_body(ctl::CODE_INTERNAL, &err.to_string()),
                    false,
                ),
            }
        }
        ctl::DAEMON_OUTPUT_MODE_SET => match parse_body::<schema::OutputModeSetRequest>(&msg.body) {
            Ok(request) => {
                let _transition = ctx.services.transition();
                if let Err(reply) = ensure_no_active_model_import(ctx) {
                    return (reply, false);
                }
                if let Err(reply) = ensure_services_active(ctx) {
                    return (reply, false);
                }
                let mut restore = lock_bridge_restore(&ctx.bridge_restore);
                restore.speech = None;
                let mode = crate::mode::request(&mut lock_state(&ctx.state), request.mode);
                (schema::ok_body(json!(mode)), false)
            }
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_SERVICES_START => (services_start_reply(ctx, &msg.body), false),
        ctl::DAEMON_SERVICES_STOP => (services_stop_reply(ctx, &msg.body), false),
        ctl::DAEMON_ROUTE_SET => match parse_body::<RouteSetRequest>(&msg.body) {
            Ok(request) => {
                let _transition = ctx.services.transition();
                if let Err(reply) = ensure_no_active_model_import(ctx) {
                    return (reply, false);
                }
                if let Err(reply) = ensure_services_active(ctx) {
                    return (reply, false);
                }
                crate::mode::unmanage(&mut lock_state(&ctx.state));
                let config = ctx.config.snapshot();
                match services::route_set_locked(
                    &ctx.state,
                    &ctx.services,
                    &config,
                    &ctx.presets,
                    request.route,
                ) {
                    Ok(route) => (schema::ok_body(json!({"route": route})), false),
                    Err((code, reason)) => (schema::error_body(&code, &reason), false),
                }
            }
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_MUTE_SET => match parse_body::<MuteSetRequest>(&msg.body) {
            Ok(request) => match services::mute_set(&ctx.state, &ctx.services, request.mute) {
                Ok(mute) => (schema::ok_body(json!({"mute": mute})), false),
                Err((code, reason)) => (schema::error_body(&code, &reason), false),
            },
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_TRANSLATE_SET => match parse_body::<SwitchSetRequest>(&msg.body) {
            Ok(request) => {
                let _transition = ctx.services.transition();
                if let Err(reply) = ensure_services_active(ctx) {
                    return (reply, false);
                }
                apply_bridge_switch(
                    ctx,
                    "bridge.translate_enabled",
                    request.enabled,
                    || services::translate_set(&ctx.services, request.enabled),
                )
            }
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_SPEECH_SET => match parse_body::<SwitchSetRequest>(&msg.body) {
            Ok(request) => (speech_set_reply(ctx, request.enabled), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_SPEECH_STOP => (speech_stop_reply(ctx, &msg.body), false),
        ctl::DAEMON_SPEECH_CLEAR => (speech_clear_reply(ctx, &msg.body), false),
        ctl::DAEMON_FILE_SUBMIT => match parse_body::<FileSubmitRequest>(&msg.body) {
            Ok(request) => {
                if let Err(reply) = ensure_no_active_model_import(ctx) {
                    return (reply, false);
                }
                file_reply(ctx.file.submit(request))
            }
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_FILE_PAUSE => file_reply(ctx.file.pause()),
        ctl::DAEMON_FILE_RESUME => file_reply(ctx.file.resume()),
        ctl::DAEMON_FILE_CANCEL => match parse_body::<FileCancelRequest>(&msg.body) {
            Ok(request) => file_reply(ctx.file.cancel(&request.job_id)),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_FILE_FETCH => match parse_body::<FileFetchRequest>(&msg.body) {
            Ok(request) => file_reply(ctx.file.fetch(request)),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_FILE_STATUS => match parse_body::<FileStatusRequest>(&msg.body) {
            Ok(request) => file_reply(ctx.file.status(&request.job_id)),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_FILE_LIST => file_reply(ctx.file.list()),
        ctl::DAEMON_MODEL_LIST => (model_list_reply(ctx), false),
        ctl::DAEMON_MODEL_USE => match parse_body::<schema::ModelUseRequest>(&msg.body) {
            Ok(request) => (model_use_reply(ctx, &request.model_id), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_MODEL_META_GET => match parse_body::<ModelMetaGetRequest>(&msg.body) {
            Ok(request) => (model_meta_get_reply(ctx, &request.model_id), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_MODEL_META_SET => match parse_body::<ModelMetaSetRequest>(&msg.body) {
            Ok(request) => (model_meta_set_reply(ctx, &request), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_MODEL_IMPORT_SUBMIT => match parse_body::<ModelImportSubmitRequest>(&msg.body) {
            Ok(request) => match ctx.model_import.submit(request) {
                Ok(data) => (serialize_ok_reply(data), false),
                Err((code, reason)) => (schema::error_body(&code, &reason), false),
            },
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT => {
            match parse_body::<ModelImportBatchSubmitRequest>(&msg.body) {
                Ok(request) => match ctx.model_import.submit_batch(request) {
                    Ok(data) => (serialize_ok_reply(data), false),
                    Err((code, reason)) => (schema::error_body(&code, &reason), false),
                },
                Err(reply) => (reply, false),
            }
        }
        ctl::DAEMON_MODEL_IMPORT_STATUS => (model_import_status_reply(ctx, &msg.body), false),
        ctl::DAEMON_MODEL_IMPORT_HISTORY => (model_import_history_reply(ctx, &msg.body), false),
        ctl::DAEMON_MODEL_IMPORT_CANCEL => (model_import_cancel_reply(ctx, &msg.body), false),
        ctl::DAEMON_FINDER_WAKE => (finder_wake_reply(ctx, &msg.body), false),
        ctl::DAEMON_FINDER_CONFIG_SET => {
            match parse_body::<DaemonFinderConfigSetRequest>(&msg.body) {
                Ok(request) => (finder_config_set_reply(ctx, &request), false),
                Err(reply) => (reply, false),
            }
        }
        ctl::DAEMON_MODEL_AVATAR_FETCH => match parse_body::<ModelAvatarFetchRequest>(&msg.body) {
            Ok(request) => (model_avatar_fetch_reply(ctx, &request.model_id), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_MODEL_RELOAD => (model_reload_reply(ctx, &msg.body), false),
        ctl::DAEMON_MODEL_REMOVE => match parse_body::<ModelRemoveRequest>(&msg.body) {
            Ok(request) => (model_remove_reply(ctx, &request.model_id), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_RESTART => match parse_body::<RestartRequest>(&msg.body) {
            Ok(request) => (restart_service(ctx, &request.service), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_DEVICE_LIST => match parse_body::<DeviceListRequest>(&msg.body) {
            Ok(request) => device::list_reply(request.all, device::list),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_DEVICE_USE => match parse_body::<DeviceUseRequest>(&msg.body) {
            Ok(request) => (device_use_reply(ctx, &request), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_MIC_MIXER_SET => match parse_body::<MicMixerSetRequest>(&msg.body) {
            Ok(request) => (mic_mixer_reply(ctx, &request), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_CONFIG_SET => match parse_body::<ConfigSetRequest>(&msg.body) {
            Ok(request) => (config_set_reply(ctx, &request), false),
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_CONFIG_GET => match parse_body::<ConfigGetRequest>(&msg.body) {
            Ok(request) => match get_key(ctx.config_path.as_deref(), request.key.as_deref()) {
                // 读到的基线值可能尚未生效：待重启键恒随应答给出，无则空数组。
                Ok(value) => {
                    let pending = lock_state(&ctx.state).pending_restart_keys();
                    let data = json!({"value": value, "pending_restart_keys": pending});
                    (schema::ok_body(data), false)
                }
                Err(err) => (
                    schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string()),
                    false,
                ),
            },
            Err(reply) => (reply, false),
        },
        ctl::DAEMON_CONFIG_SAVE => (config_save_reply(ctx), false),
        ctl::DAEMON_PRESET_SAVE => preset_reply(ctx.presets.save_current()),
        ctl::DAEMON_PRESET_USE => preset_reply(ctx.presets.use_default()),
        ctl::DAEMON_PRESET_LIST => preset_reply(ctx.presets.list()),
        ctl::DAEMON_RVC_CALIBRATE => match parse_body::<schema::RvcCalibrateRequest>(&msg.body) {
            Ok(_) => (rvc_calibrate_reply(ctx), false),
            Err(reply) => (reply, false),
        },
        _ => (
            schema::error_body(ctl::CODE_UNKNOWN_COMMAND, "unknown command"),
            false,
        ),
    }
}

/// 停服期准入。调用方须已持 transition 锁：锁外校验会与 `services stop` 竞态，
/// 放行后报的是子服务 socket 错误而不是 NotReady。
fn ensure_services_active(ctx: &Ctx) -> Result<(), Vec<u8>> {
    lock_state(&ctx.state)
        .ensure_services_active()
        .map_err(|(code, reason)| schema::error_body(&code, &reason))
}

/// 活跃模型导入期准入（SPEC-13）：统一返回 `Busy`；调用方须在 `ensure_services_active` 之前检查，
/// 避免停服期间误报 `NotReady`。
fn ensure_no_active_model_import(ctx: &Ctx) -> Result<(), Vec<u8>> {
    if ctx.model_import.is_active() {
        return Err(schema::error_body(ctl::CODE_BUSY, IMPORT_IN_PROGRESS_REASON));
    }
    Ok(())
}

fn parse_empty_body(body: &[u8], reason: &str) -> Result<(), Vec<u8>> {
    if !body.is_empty()
        && !serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(body)
            .is_ok_and(|value| value.is_empty())
    {
        return Err(schema::error_body(ctl::CODE_INVALID_ARGUMENT, reason));
    }
    Ok(())
}

pub(crate) enum ServicesStartOutcome {
    Running,
    AlreadyRunning,
}

pub(crate) enum ServicesStopOutcome {
    Stopped,
    NotRunning,
}

/// 业务子服务组启服原语（`services start` 与模型导入恢复共用）。调用方须已持 transition 锁。
pub(crate) fn start_business_services_locked(
    config: &SharedConfig,
    state: &Mutex<State>,
    bridge_restore: &Mutex<BridgeRestore>,
    services_active: &AtomicBool,
) -> ServicesStartOutcome {
    if services_active.load(Ordering::Acquire) {
        return ServicesStartOutcome::AlreadyRunning;
    }
    let effective = config.snapshot();
    {
        let mut restore = lock_bridge_restore(bridge_restore);
        let mut state = lock_state(state);
        state.finalize_services_stopped();
        crate::mode::initialize(&mut state, &effective);
        if state.output_mode.is_some() {
            restore.speech = None;
        }
        // 上一轮的播报停止屏障不得打到新起的服务。
        restore.speech_stop = None;
        restore.clear_fence = None;
        state.set_services_active(true);
    }
    services_active.store(true, Ordering::Release);
    ServicesStartOutcome::Running
}

/// 业务子服务组停服原语（`services stop` 与模型导入停服释放内存共用）。调用方须已持 transition 锁。
pub(crate) fn stop_business_services_locked(
    state: &Mutex<State>,
    bridge_restore: &Mutex<BridgeRestore>,
    services_active: &AtomicBool,
) -> Result<ServicesStopOutcome, (String, String)> {
    {
        let mut restore = lock_bridge_restore(bridge_restore);
        let mut guard = lock_state(state);
        if !services_active.load(Ordering::Acquire) && guard.all_business_stopped() {
            // 超时后进程才停完：重试路径同样收尾，不让旧快照与超时原因长留 status。
            guard.finalize_services_stopped();
            restore.speech_stop = None;
            restore.clear_fence = None;
            return Ok(ServicesStopOutcome::NotRunning);
        }
        if guard.gpu_owner() == Some(Activity::File) || guard.file_return_pending() {
            return Err((
                ctl::CODE_BUSY.to_string(),
                "cannot stop business services while file job is active".to_string(),
            ));
        }
    }
    services_active.store(false, Ordering::Release);
    lock_state(state).set_services_active(false);
    let deadline = Instant::now() + SERVICES_STOP_TIMEOUT;
    loop {
        if lock_state(state).all_business_stopped() {
            lock_state(state).finalize_services_stopped();
            return Ok(ServicesStopOutcome::Stopped);
        }
        if Instant::now() >= deadline {
            let reason = SERVICES_STOP_TIMEOUT_REASON.to_string();
            lock_state(state).push_degraded(reason.clone());
            return Err((ctl::CODE_INTERNAL.to_string(), reason));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// 在保持 daemon 与 web 在线前提下恢复启动音频与 AI 业务子服务组（SPEC-04 方案 1）。
fn services_start_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body, "services start body must be an empty object") {
        return reply;
    }
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_no_active_model_import(ctx) {
        return reply;
    }
    if !ctx.services_active.load(Ordering::Acquire) {
        if let Some(path) = ctx.config_path.as_deref() {
            match Config::load_from(Some(path)) {
                Ok(fresh) => {
                    let mut live = (*ctx.config.snapshot()).clone();
                    live.pre.capture_device = fresh.pre.capture_device;
                    live.pre.playback_device = fresh.pre.playback_device;
                    live.pre.capture_file = fresh.pre.capture_file;
                    ctx.services.reset_device_policy(&live, None);
                    ctx.config.replace(live);
                }
                Err(err) => {
                    return schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string());
                }
            }
        } else {
            ctx.services.reset_device_observation();
        }
    }
    let label = match start_business_services_locked(
        &ctx.config,
        &ctx.state,
        &ctx.bridge_restore,
        &ctx.services_active,
    ) {
        ServicesStartOutcome::AlreadyRunning => "already-running",
        ServicesStartOutcome::Running => "running",
    };
    schema::ok_body(json!({"state": label}))
}

/// 在保持 daemon 与 web 在线前提下停止全部音频与 AI 业务子服务组以释放资源（SPEC-04 方案 1）。
fn services_stop_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body, "services stop body must be an empty object") {
        return reply;
    }
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_no_active_model_import(ctx) {
        return reply;
    }
    match stop_business_services_locked(&ctx.state, &ctx.bridge_restore, &ctx.services_active) {
        Ok(ServicesStopOutcome::NotRunning) => schema::ok_body(json!({"state": "not-running"})),
        Ok(ServicesStopOutcome::Stopped) => schema::ok_body(json!({"state": "stopped"})),
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

/// 字幕开关转发与存档在 bridge_restore 锁内串行执行，避免与 Poller 的
/// 重载/恢复逻辑交错覆写（锁序：bridge_restore → state_file / services.bridge）。
/// 落盘失败只记降级：开关已在桥生效且内存 overrides 已更新供桥重启恢复，
/// 快照滞后原因经 status 可查，不阻断命令（仅 daemon 自身重启后会失去未落盘更改）。
fn apply_bridge_switch<F>(ctx: &Ctx, key: &str, enabled: bool, call: F) -> (Vec<u8>, bool)
where
    F: FnOnce() -> Result<serde_json::Value, (String, String)>,
{
    let mut restore = lock_bridge_restore(&ctx.bridge_restore);
    match call() {
        Ok(data) => {
            save_bridge_switch(ctx, &mut restore, key, enabled);
            (schema::ok_body(data), false)
        }
        Err((code, reason)) => (schema::error_body(&code, &reason), false),
    }
}

fn save_bridge_switch(ctx: &Ctx, restore: &mut BridgeRestore, key: &str, enabled: bool) {
    if let Err(err) = lock_state_file(&ctx.state_file).set_key(key, json!(enabled)) {
        lock_state(&ctx.state).push_degraded(format!("state file write {key}: {err}"));
    }
    match key {
        "bridge.translate_enabled" => restore.translate = None,
        "bridge.speech_enabled" => restore.speech = None,
        _ => {}
    }
}

fn speech_set_reply(ctx: &Ctx, enabled: bool) -> Vec<u8> {
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_services_active(ctx) {
        return reply;
    }
    crate::mode::unmanage(&mut lock_state(&ctx.state));
    let mut restore = lock_bridge_restore(&ctx.bridge_restore);
    if enabled && restore.speech_stop.is_some() {
        if let Err((code, reason)) = services::advance_speech_stop(&ctx.state, &ctx.services, &ctx.state_file, &mut restore) {
            return schema::error_body(&code, &reason);
        }
    }
    match services::speech_set(&ctx.services, enabled) {
        Ok(data) => {
            save_bridge_switch(ctx, &mut restore, "bridge.speech_enabled", enabled);
            schema::ok_body(data)
        }
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

fn speech_stop_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body, "speech stop body must be an empty object") {
        return reply;
    }
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_services_active(ctx) {
        return reply;
    }
    crate::mode::unmanage(&mut lock_state(&ctx.state));
    let mut restore = lock_bridge_restore(&ctx.bridge_restore);
    match services::advance_speech_stop(&ctx.state, &ctx.services, &ctx.state_file, &mut restore) {
        Ok(data) => schema::ok_body(data),
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

fn speech_clear_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body, "speech clear body must be an empty object") {
        return reply;
    }
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_services_active(ctx) {
        return reply;
    }
    let mut restore = lock_bridge_restore(&ctx.bridge_restore);
    match services::clear_speech_queue(&ctx.state, &ctx.services, &mut restore) {
        Ok(data) => schema::ok_body(data),
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

/// 单服务重启（SPEC-04 重启两粒度）：入口重读 TOML，失败拒绝、不动运行进程；
/// 成功则交监管线程停子进程后以新配置重起，整栈不受影响。重启受理即清待重启标记。
fn restart_service(ctx: &Ctx, service: &str) -> Vec<u8> {
    let _transition = ctx.services.transition();
    let _toml = ctx
        .toml_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(role) = Role::from_name(service) else {
        return schema::error_body(
            ctl::CODE_INVALID_ARGUMENT,
            &format!("unknown service: {service}"),
        );
    };
    if role.is_business() {
        if let Err(reply) = ensure_no_active_model_import(ctx) {
            return reply;
        }
        if !ctx.services_active.load(Ordering::Acquire) {
            return schema::error_body(ctl::CODE_BUSY, "business services are stopped");
        }
    }
    let config = match Config::load_from(ctx.config_path.as_deref()) {
        Ok(config) => config,
        Err(err) => return schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string()),
    };
    let active = ctx.config.snapshot();
    if matches!(role, Role::Pre | Role::Enhance)
        && config.enhance.is_some() != active.enhance.is_some()
    {
        return schema::error_body(
            ctl::CODE_INVALID_ARGUMENT,
            "changing [enhance] requires restarting daemon",
        );
    }
    let coupled = matches!(role, Role::Pre | Role::Enhance) && config.enhance.is_some();
    if matches!(role, Role::Pre) || coupled {
        let mut live = (*active).clone();
        // 显式 restart pre 清空 device use 与自动降级临时设备，回到 TOML 基线。
        live.pre.capture_device = config.pre.capture_device.clone();
        live.pre.playback_device = config.pre.playback_device.clone();
        live.pre.capture_file = config.pre.capture_file.clone();
        if coupled {
            ctx.services.refresh_enhance(&config);
            live.enhance = config.enhance.clone();
            live.process.enhance_bin = config.process.enhance_bin.clone();
        }
        let old_pre_startup_id = lock_state(&ctx.state)
            .status()
            .pre
            .map(|pre| pre.startup_id);
        ctx.services.reset_device_policy(&live, old_pre_startup_id);
        ctx.config.replace(live);
    }
    let config = Arc::new(config);
    for handle in ctx.restarts.iter().filter(|handle| {
        handle.role() == role || (coupled && matches!(handle.role(), Role::Pre | Role::Enhance))
    }) {
        if handle.restart(config.clone()).is_err() {
            return schema::error_body(ctl::CODE_BUSY, "daemon is shutting down");
        }
        lock_state(&ctx.state).clear_pending_restart(handle.role().name());
    }
    schema::ok_body(json!({"service": service, "state": "restarting"}))
}

/// 请求体解析：失败即 InvalidArgument 应答。
fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Vec<u8>> {
    serde_json::from_slice(body)
        .map_err(|err| schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string()))
}

fn file_reply(result: Result<serde_json::Value, (String, String)>) -> (Vec<u8>, bool) {
    match result {
        Ok(data) => (schema::ok_body(data), false),
        Err((code, reason)) => (schema::error_body(&code, &reason), false),
    }
}

fn preset_reply<T: serde::Serialize>(result: Result<T, (String, String)>) -> (Vec<u8>, bool) {
    match result {
        Ok(data) => match serde_json::to_value(data) {
            Ok(data) => (schema::ok_body(data), false),
            Err(err) => (
                schema::error_body(ctl::CODE_INTERNAL, &err.to_string()),
                false,
            ),
        },
        Err((code, reason)) => (schema::error_body(&code, &reason), false),
    }
}

fn validate_device_exists(device: &str, kind: &str) -> Result<(), (String, String)> {
    match device::exists(device, kind) {
        Ok(true) => Ok(()),
        Ok(false) => Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("设备不存在：{device}（{kind}；用 device list 查看可用设备）"),
        )),
        Err(err) => Err(err),
    }
}

fn device_use_reply(ctx: &Ctx, request: &DeviceUseRequest) -> Vec<u8> {
    if let Err(err) = validate_device_name(&request.device, request.kind.config_key()) {
        return schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string());
    }
    if let Err((code, reason)) = validate_device_exists(&request.device, request.kind.as_str()) {
        return schema::error_body(&code, &reason);
    }
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_services_active(ctx) {
        return reply;
    }
    match ctx.services.set_device(request) {
        Ok(data) => {
            let mut live = (*ctx.config.snapshot()).clone();
            match request.kind {
                DeviceKind::Capture => live.pre.capture_device = request.device.clone(),
                DeviceKind::Playback => live.pre.playback_device = request.device.clone(),
            }
            ctx.config.replace(live);
            ctx.services
                .record_manual_device_switch(request.kind, request.device.clone());
            schema::ok_body(data)
        }
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

fn mic_mixer_reply(ctx: &Ctx, request: &MicMixerSetRequest) -> Vec<u8> {
    if let Err(reason) = request.validate() {
        return schema::error_body(ctl::CODE_INVALID_ARGUMENT, reason);
    }
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_services_active(ctx) {
        return reply;
    }
    match ctx.services.set_mic_mixer(request) {
        Ok(data) => {
            if let Ok(status) =
                serde_json::from_value::<mozart_core::ctl::schema::PreMicMixerStatus>(data.clone())
            {
                lock_state(&ctx.state).patch_pre_status(|pre| pre.mic_mixer = Some(status));
            }
            schema::ok_body(data)
        }
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

/// config set（SPEC-04）：设备键先对照当前清单校验存在（防呆），再原子写基线，
/// 回重启提示契约 restart_required + affected，并登记待重启。daemon 运行时键与
/// rvc 会话参数键写基线后即时应用：daemon/file 键清覆盖并重建生效配置；rvc 会话
/// 参数按变更键下发 SetParams 或 StopStream→StartStream，失败保留旧生效配置。其余
/// 键由 core::set_key 分类拒绝。
fn config_set_reply(ctx: &Ctx, request: &ConfigSetRequest) -> Vec<u8> {
    if let Some(kind) = device_key_kind(&request.key) {
        if let Err((code, reason)) = validate_device_exists(&request.value, kind) {
            return schema::error_body(&code, &reason);
        }
    }
    // 锁顺序 transition → toml：预设载入在持 transition 时也要写 TOML 基线，
    // 反向加锁会与预设路径互等。非 rvc 键也持 transition，代价是短暂延后轮询。
    let _transition = ctx.services.transition();
    let _toml = ctx
        .toml_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // 写键前的生效配置：rvc 会话参数判断变化、降噪依赖校验与失败回退都以它为旧值。
    let old = ctx.config.snapshot();
    if matches!(request.key.as_str(), "pre.dsp.backend" | "pre.dsp.denoise_mode") {
        if let Some(backend) = mozart_core::denoise::DenoiseBackend::parse(&request.value) {
            if let Err(err) = old.validate_denoise_backend(Some(backend), old.enhance.as_ref()) {
                return schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string());
            }
        }
    }
    match set_key(ctx.config_path.as_deref(), &request.key, &request.value) {
        Ok(effect) => {
            if effect.restart_required {
                lock_state(&ctx.state).mark_pending_restart(&request.key, &effect.affected);
            } else if let Err((code, reason)) = apply_runtime_key(ctx, &request.key, &old) {
                return schema::error_body(&code, &reason);
            }
            schema::ok_body(json!({
                "key": request.key,
                "value": request.value,
                "restart_required": effect.restart_required,
                "affected": effect.affected,
            }))
        }
        Err(err) => schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string()),
    }
}

/// 实时换模型（SPEC-04 `model use <id>`）：StopStream → LoadModel → 预设提交
/// （model_id 基线 + 五键基线 + applied + 生效配置）→ StartStream，全程持
/// transition 锁。编排与失败恢复见 `services::switch_rvc_model_locked`：恢复
/// 一律用切换前的生效配置（旧模型 + 旧参数），不套用目标预设。
fn model_use_reply(ctx: &Ctx, model_id: &str) -> Vec<u8> {
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_no_active_model_import(ctx) {
        return reply;
    }
    if let Err(reply) = ensure_services_active(ctx) {
        return reply;
    }
    let old = ctx.config.snapshot();
    match services::switch_rvc_model_locked(&ctx.state, &ctx.services, &ctx.presets, &old, model_id)
    {
        Ok(previous) => schema::ok_body(json!({
            "model_id": model_id,
            "previous_model_id": previous,
        })),
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

/// `DAEMON_MODEL_LIST`（`0x0117`）：在 `rvc` 返回列表上叠加 `meta` 与能力摘要（SPEC-13）。
/// 停服期保持既有 `NotReady` 准入；叠加在释放 transition 锁后持 meta 读锁执行，不阻塞路由切换。
fn model_list_reply(ctx: &Ctx) -> Vec<u8> {
    let (models, config) = {
        let _transition = ctx.services.transition();
        if let Err(reply) = ensure_services_active(ctx) {
            return reply;
        }
        match services::list_models(&ctx.services) {
            Ok(models) => (models, ctx.config.snapshot()),
            Err((code, reason)) => return schema::error_body(&code, &reason),
        }
    };
    let _meta = ctx
        .meta_lock
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let enriched = model_meta::enrich_model_list(models, &config);
    schema::ok_body(json!({"models": enriched}))
}

/// `DAEMON_MODEL_META_GET`（`0x0126`）：持 `meta_lock` 读锁只读 `<model_dir>/meta/info.json`，
/// 不依赖 `rvc` 进程且不持 transition 锁；老模型缺 `meta/info.json` 时返回版本 1 默认空结构。
fn model_meta_get_reply(ctx: &Ctx, model_id: &str) -> Vec<u8> {
    let _meta = ctx
        .meta_lock
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let config = ctx.config.snapshot();
    let model_dir = match model_meta::resolve_rvc_model_dir(&config, model_id) {
        Ok(dir) => dir,
        Err((code, reason)) => return schema::error_body(&code, &reason),
    };
    match model_meta::read_meta(&model_dir) {
        Ok(meta) => {
            let data = ModelMetaData {
                model_id: model_id.to_string(),
                meta: meta.unwrap_or_else(ModelMetaInfo::new_empty),
            };
            serialize_ok_reply(data)
        }
        Err(err) => {
            let (code, reason) = err.into_rejection();
            schema::error_body(&code, &reason)
        }
    }
}

/// `DAEMON_MODEL_META_SET`（`0x0127`）：持 `meta_lock` 写锁原子更新元数据与头像，
/// 不碰 `rvc` 进程、不持 transition 锁，改完即时生效。
fn model_meta_set_reply(ctx: &Ctx, request: &ModelMetaSetRequest) -> Vec<u8> {
    let _meta = ctx
        .meta_lock
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let config = ctx.config.snapshot();
    let model_dir = match model_meta::resolve_rvc_model_dir(&config, &request.model_id) {
        Ok(dir) => dir,
        Err((code, reason)) => return schema::error_body(&code, &reason),
    };
    match model_meta::update_meta(&request.model_id, &model_dir, request) {
        Ok(data) => serialize_ok_reply(data),
        Err(err) => {
            let (code, reason) = err.into_rejection();
            schema::error_body(&code, &reason)
        }
    }
}

/// `DAEMON_MODEL_AVATAR_FETCH`（`0x012D`）：持 `meta_lock` 读锁校验并返回受管头像路径、MIME 与 sha256，
/// 不依赖 `rvc` 且不持 transition 锁；错误原因绝不泄露本机绝对路径。
fn model_avatar_fetch_reply(ctx: &Ctx, model_id: &str) -> Vec<u8> {
    let _meta = ctx
        .meta_lock
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let config = ctx.config.snapshot();
    let model_dir = match model_meta::resolve_rvc_model_dir(&config, model_id) {
        Ok(dir) => dir,
        Err((code, reason)) => return schema::error_body(&code, &reason),
    };
    match model_meta::fetch_avatar(model_id, &model_dir) {
        Ok(data) => serialize_ok_reply(data),
        Err(err) => {
            let (code, reason) = err.into_rejection();
            schema::error_body(&code, &reason)
        }
    }
}

/// `DAEMON_FINDER_WAKE`（`0x012F`）：按需唤醒 `mozart-finder` 子进程（SPEC-14）。
/// 模型导入期间允许保持与唤醒 `mozart-finder`，仅重型业务服务（`rvc`/`asr`/`tts` 等）停服让路。
fn finder_wake_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body, "finder wake body must be an empty object") {
        return reply;
    }
    match ctx.finder.wake() {
        Ok(data) => serialize_ok_reply(data),
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

/// `DAEMON_FINDER_CONFIG_SET`（`0x0132`）：保留注释原子更新 `[finder]` 非敏感配置并刷新内存配置（SPEC-14）。
/// 锁序：`transition → toml_lock`。绝不接受或写入任何密钥字段。
fn finder_config_set_reply(ctx: &Ctx, request: &DaemonFinderConfigSetRequest) -> Vec<u8> {
    let _transition = ctx.services.transition();
    let _toml = ctx
        .toml_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let updated = match write_finder_config(ctx.config_path.as_deref(), request) {
        Ok(updated) => updated,
        Err(err) => {
            let code = match err {
                ConfigError::Read { .. } | ConfigError::Write { .. } => ctl::CODE_INTERNAL,
                ConfigError::Parse { .. } | ConfigError::Invalid(_) => ctl::CODE_INVALID_ARGUMENT,
            };
            return schema::error_body(code, &err.to_string());
        }
    };
    if updated {
        match Config::load_from(ctx.config_path.as_deref()) {
            Ok(reloaded) => {
                let mut fresh = (*ctx.config.snapshot()).clone();
                fresh.finder = reloaded.finder;
                ctx.config.replace(fresh);
            }
            Err(err) => {
                return schema::error_body(
                    ctl::CODE_INTERNAL,
                    &format!("finder config saved but reload failed: {err}"),
                );
            }
        }
    }
    serialize_ok_reply(DaemonFinderConfigSetData { updated })
}

/// `DAEMON_MODEL_IMPORT_STATUS`（`0x0129`）：查询导入可用性与当前/最近任务快照。
fn model_import_status_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body, "model import status body must be an empty object") {
        return reply;
    }
    serialize_ok_reply(ctx.model_import.status())
}

/// `DAEMON_MODEL_IMPORT_HISTORY`（`0x0131`）：按时间倒序查询持久化终态导入历史（默认 20 条，最大 50 条）。
fn model_import_history_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    let request = if body.is_empty() {
        ModelImportHistoryRequest::default()
    } else {
        match parse_body::<ModelImportHistoryRequest>(body) {
            Ok(req) => req,
            Err(reply) => return reply,
        }
    };
    match ctx.model_import.history(request.limit) {
        Ok(data) => serialize_ok_reply(data),
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

/// `DAEMON_MODEL_IMPORT_CANCEL`（`0x012A`）：取消活跃的模型导入任务。
fn model_import_cancel_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    let request = if body.is_empty() {
        ModelImportCancelRequest::default()
    } else {
        match parse_body::<ModelImportCancelRequest>(body) {
            Ok(req) => req,
            Err(reply) => return reply,
        }
    };
    match ctx.model_import.cancel(request) {
        Ok(data) => serialize_ok_reply(data),
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

/// `DAEMON_MODEL_RELOAD`（`0x012C`）：重读 TOML 中的 `[[models]]` 更新共享配置并热刷 `rvc`。
/// 锁序：transition → toml_lock。
fn model_reload_reply(ctx: &Ctx, body: &[u8]) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body, "model reload body must be an empty object") {
        return reply;
    }
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_no_active_model_import(ctx) {
        return reply;
    }
    let _toml = ctx
        .toml_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let old = ctx.config.snapshot();
    let mut live = (*old).clone();
    if let Some(path) = ctx.config_path.as_deref() {
        let reloaded = match Config::load_from(Some(path)) {
            Ok(cfg) => cfg,
            Err(err) => return schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string()),
        };
        live.models = reloaded.models;
    }
    let count = match services::reload_rvc_registry(&ctx.state, &ctx.services, &live) {
        Ok(count) => count,
        Err((code, reason)) => return schema::error_body(&code, &reason),
    };
    ctx.config.replace(live);
    serialize_ok_reply(ModelReloadData { count })
}

/// `DAEMON_MODEL_REMOVE`（`0x012B`）：校验目标模型空闲且未被文件队列引用后，原子摘除
/// `[[models]]`、热刷 `rvc`，并仅在目标目录严格位于受管 `models_dir` 直接子目录且
/// 非符号链接时删除磁盘目录。锁序：transition → toml_lock，释放后 transition → meta_lock。
fn model_remove_reply(ctx: &Ctx, model_id: &str) -> Vec<u8> {
    if model_id.trim().is_empty() {
        return schema::error_body(ctl::CODE_INVALID_ARGUMENT, "model_id must not be empty");
    }
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_no_active_model_import(ctx) {
        return reply;
    }
    let old = ctx.config.snapshot();
    let Some(registered_path) = old.model_path(model_id, "rvc").map(Path::to_path_buf) else {
        return schema::error_body(
            ctl::CODE_INVALID_ARGUMENT,
            &format!("model not found in [[models]] registry: {model_id}"),
        );
    };
    if old.rvc.model_id == model_id {
        return schema::error_body(
            ctl::CODE_BUSY,
            &format!("model '{model_id}' is the active configured target ([rvc].model_id)"),
        );
    }
    let should_query_rvc = {
        let state = lock_state(&ctx.state);
        if state.rvc_model_id() == Some(model_id) {
            return schema::error_body(
                ctl::CODE_BUSY,
                &format!("model '{model_id}' is currently loaded in rvc"),
            );
        }
        state.rvc_ready() || state.rvc_process_active()
    };
    if should_query_rvc {
        match ctx.services.rvc_status() {
            Ok(status) => {
                if status.model_id.as_deref() == Some(model_id) {
                    return schema::error_body(
                        ctl::CODE_BUSY,
                        &format!("model '{model_id}' is currently loaded in rvc"),
                    );
                }
            }
            Err((code, reason)) => return schema::error_body(&code, &reason),
        }
    }
    if ctx.file.has_unfinished_for_model(model_id) {
        return schema::error_body(
            ctl::CODE_BUSY,
            &format!("model '{model_id}' is referenced by an unfinished file job"),
        );
    }
    let Some(path) = ctx.config_path.as_deref() else {
        return schema::error_body(
            ctl::CODE_UNSUPPORTED,
            "removing a model requires a config file baseline; start daemon with --config",
        );
    };

    let remaining_models = {
        let _toml = ctx
            .toml_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match remove_model_entry(path, model_id, "rvc") {
            Ok(true) => {}
            Ok(false) => {
                return schema::error_body(
                    ctl::CODE_INVALID_ARGUMENT,
                    &format!("model not found in config file: {model_id}"),
                );
            }
            Err(err) => return schema::error_body(ctl::CODE_INTERNAL, &err.to_string()),
        }
        let mut fresh = (*old).clone();
        fresh
            .models
            .retain(|entry| !(entry.id == model_id && entry.model_type == "rvc"));
        if let Err((code, reason)) = services::reload_rvc_registry(&ctx.state, &ctx.services, &fresh)
        {
            if let Err(restore_err) = append_model_entry(path, model_id, "rvc", &registered_path) {
                lock_state(&ctx.state).push_degraded(format!(
                    "model remove rollback '{model_id}': {restore_err}; TOML baseline may have removed entry while rvc kept it"
                ));
            }
            return schema::error_body(&code, &reason);
        }
        let remaining = fresh.models.clone();
        ctx.config.replace(fresh);
        remaining
    };

    let deleted_files = {
        let _meta = ctx
            .meta_lock
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match model_meta::remove_managed_model_dir(
            &old.rvc.models_dir,
            &registered_path,
            &remaining_models,
        ) {
            Ok(deleted) => deleted,
            Err(err) => {
                let (code, reason) = err.into_rejection();
                lock_state(&ctx.state).push_degraded(format!(
                    "model remove files '{model_id}': {reason}; registry entry was already removed"
                ));
                return schema::error_body(&code, &reason);
            }
        }
    };

    serialize_ok_reply(ModelRemoveData {
        model_id: model_id.to_string(),
        deleted_files,
    })
}

fn serialize_ok_reply<T: serde::Serialize>(data: T) -> Vec<u8> {
    match serde_json::to_value(data) {
        Ok(value) => schema::ok_body(value),
        Err(err) => schema::error_body(ctl::CODE_INTERNAL, &err.to_string()),
    }
}

/// `DAEMON_RVC_CALIBRATE`（`0x012E`）：持 transition 锁编排 5 s 闭环试音校准（SPEC-04）。
/// 不写回 TOML/状态/预设，也不修改 `State::mute`。
fn rvc_calibrate_reply(ctx: &Ctx) -> Vec<u8> {
    let _transition = ctx.services.transition();
    if let Err(reply) = ensure_no_active_model_import(ctx) {
        return reply;
    }
    let config = ctx.config.snapshot();
    match services::rvc_calibrate_locked(&ctx.state, &ctx.services, &config) {
        Ok(data) => serialize_ok_reply(data),
        Err((code, reason)) => schema::error_body(&code, &reason),
    }
}

fn patch_pre_dsp_state(
    pre: &mut schema::PreStatus,
    dsp: &mozart_core::config::PreDspConfig,
    backend: mozart_core::denoise::DenoiseBackend,
) {
    pre.denoise_backend = backend.as_str().to_string();
    pre.dsp = Some(mozart_core::config::PreDspConfig {
        denoise: dsp.denoise,
        backend: None,
        gate: dsp.gate,
        agc: dsp.agc,
        limiter: dsp.limiter,
    });
    if let Some(enhancement) = pre.enhancement.as_mut() {
        enhancement.enabled = dsp.denoise && backend.requires_enhance();
        enhancement.connected &= enhancement.enabled;
    }
}

/// 运行时键即时生效（SPEC-04）：清该键状态覆盖，重读 TOML 基线叠加剩余覆盖
/// 重建生效配置，更新共享句柄与文件队列/存储阈值。服务侧每次操作读最新快照。
/// rvc 会话键的生效配置只吸收本次写入的键（见 services::merge_session_key），
/// 再按变更键下发 SetParams 或重建实时流；编排与替换同处 transition 临界区，失败不替换生效配置
/// （TOML 新基线保留，下一次对应键写入或 daemon 重启再尝试）。
/// 调用方须已持 transition 锁。
fn apply_runtime_key(ctx: &Ctx, key: &str, old: &Config) -> Result<(), (String, String)> {
    lock_state_file(&ctx.state_file)
        .remove_key(key)
        .map_err(|err| (
            ctl::CODE_INTERNAL.to_string(),
            format!("TOML baseline written; clearing state override failed: {err}; retry config set"),
        ))?;
    let mut fresh = Config::load_from(ctx.config_path.as_deref())
        .map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))?;
    let overrides = lock_state_file(&ctx.state_file).overrides().clone();
    state_file::overlay(&mut fresh, &overrides);
    let requested_dsp = fresh.pre.dsp.clone();
    let requested_aec = fresh.pre.aec.clone();
    let requested_capture_gain_db = fresh.pre.capture_gain_db;
    crate::runtime::preserve_live_pre_state(&mut fresh, old);
    if runtime_key_owner(key) == Some("pre") {
        if key == "pre.aec.enabled" {
            fresh.pre.aec.enabled = requested_aec.enabled;
            if ctx.services_active.load(Ordering::Acquire) {
                ctx.services.set_aec(&fresh.pre.aec).map_err(|(code, reason)| {
                    (
                        code,
                        format!("pre SetAec: {reason}; effective AEC unchanged; TOML baseline kept; retry config set for the same key or restart daemon to apply"),
                    )
                })?;
                lock_state(&ctx.state).patch_pre_status(|pre| {
                    if let Some(aec) = pre.aec.as_mut() {
                        aec.enabled = fresh.pre.aec.enabled;
                    }
                });
            }
        } else if key == "pre.capture_gain_db" {
            fresh.pre.capture_gain_db = requested_capture_gain_db;
            if ctx.services_active.load(Ordering::Acquire) {
                ctx.services
                    .set_capture_gain(fresh.pre.capture_gain_db)
                    .map_err(|(code, reason)| {
                        (
                            code,
                            format!("pre SetCaptureGain: {reason}; effective capture gain unchanged; TOML baseline kept; retry config set for the same key or restart daemon to apply"),
                        )
                    })?;
                lock_state(&ctx.state).patch_pre_status(|pre| {
                    pre.capture_gain_db = fresh.pre.capture_gain_db;
                });
            }
        } else if key == "pre.dsp.backend" || key == "pre.dsp.denoise_mode" {
            let (enabled_opt, backend_opt) = if key == "pre.dsp.backend" {
                (None, requested_dsp.backend)
            } else if requested_dsp.denoise {
                (Some(true), requested_dsp.backend)
            } else {
                (Some(false), None)
            };
            if backend_opt.is_some() {
                fresh
                    .validate_denoise_backend(requested_dsp.backend, fresh.enhance.as_ref())
                    .map_err(|err| (ctl::CODE_INVALID_ARGUMENT.to_string(), err.to_string()))?;
                fresh.pre.dsp.backend = requested_dsp.backend;
            }
            if let Some(enabled) = enabled_opt {
                fresh.pre.dsp.denoise = enabled;
            }
            if ctx.services_active.load(Ordering::Acquire) {
                let (applied_enabled, applied_backend) = ctx
                    .services
                    .set_denoise(enabled_opt, backend_opt)
                    .map_err(|(code, reason)| {
                        (
                            code,
                            format!("pre SetDenoise: {reason}; effective DSP unchanged; TOML baseline kept; retry config set for the same key or restart daemon to apply"),
                        )
                    })?;
                fresh.pre.dsp.denoise = applied_enabled;
                if backend_opt.is_some() {
                    fresh.pre.dsp.backend = Some(applied_backend);
                }
                lock_state(&ctx.state).patch_pre_status(|pre| {
                    patch_pre_dsp_state(pre, &fresh.pre.dsp, applied_backend);
                });
            }
        } else {
            match key {
                "pre.dsp.denoise" => fresh.pre.dsp.denoise = requested_dsp.denoise,
                "pre.dsp.gate" => fresh.pre.dsp.gate = requested_dsp.gate,
                "pre.dsp.agc" => fresh.pre.dsp.agc = requested_dsp.agc,
                "pre.dsp.limiter" => fresh.pre.dsp.limiter = requested_dsp.limiter,
                _ => {
                    return Err((
                        ctl::CODE_INTERNAL.to_string(),
                        format!("no DSP orchestration for {key}"),
                    ))
                }
            }
            if ctx.services_active.load(Ordering::Acquire) {
                let active_backend = fresh.effective_denoise_backend();
                ctx.services.set_dsp(&fresh.pre.dsp).map_err(|(code, reason)| (
                    code,
                    format!("pre SetDsp: {reason}; effective DSP unchanged; TOML baseline kept; retry config set for the same key or restart daemon to apply"),
                ))?;
                lock_state(&ctx.state).patch_pre_status(|pre| {
                    patch_pre_dsp_state(pre, &fresh.pre.dsp, active_backend);
                });
            }
        }
    }
    if runtime_key_owner(key) == Some("rvc") {
        // 未生效的 rvc 基线（如失败恢复留下的 pitch）不得混入生效配置，
        // 否则 status 与在跑流不一致。merge_session_key 从旧生效配置克隆、
        // 只改本次写入的键，model_id 等非会话键天然保留。
        fresh.rvc = services::merge_session_key(key, &old.rvc, &fresh.rvc)?;
        // 替换与 Stop/Start 同处调用方持有的 transition 临界区：释放后再替换
        // 会给轮询留下用旧快照起流的窄窗口。失败路径不替换，TOML 新基线保留。
        services::apply_rvc_session_params_locked(&ctx.state, &ctx.services, &old.rvc, &fresh.rvc)
            .map_err(|(code, reason)| {
                (
                    code,
                    format!(
                        "{reason}; TOML baseline kept; retry config set for the same key or restart daemon to apply"
                    ),
                )
            })?;
        ctx.file.apply_file_config(&fresh);
        ctx.config.replace(fresh);
    } else {
        // 其他运行时键不得把尚未应用的 rvc 参数基线静默混入生效配置。
        fresh.rvc = old.rvc.clone();
        ctx.file.apply_file_config(&fresh);
        ctx.config.replace(fresh);
    }
    Ok(())
}

/// config save（SPEC-04）：状态文件覆盖批量写进 TOML 基线，随后清空状态文件。
/// 不改生效值（覆盖本已生效），无需重启。写 TOML 失败则保留状态文件。
fn config_save_reply(ctx: &Ctx) -> Vec<u8> {
    let _toml = ctx
        .toml_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut state_file = lock_state_file(&ctx.state_file);
    let overrides = state_file.overrides().clone();
    match save_overrides(ctx.config_path.as_deref(), &overrides) {
        Ok(saved) => {
            if let Err(err) = state_file.clear() {
                lock_state(&ctx.state).push_degraded(format!("state file clear: {err}"));
                return schema::error_body(ctl::CODE_INTERNAL, &format!(
                    "TOML baseline written; state overrides not cleared: {err}; retry config save"
                ));
            }
            lock_state(&ctx.state).clear_degraded_prefix("state file clear:");
            schema::ok_body(json!({"saved": saved}))
        }
        Err(err) => schema::error_body(ctl::CODE_INVALID_ARGUMENT, &err.to_string()),
    }
}
