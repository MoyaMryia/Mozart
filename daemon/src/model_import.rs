//! 单实例模型导入托管（SPEC-13）：
//! - 工具链可用性探测（`[model_import]` 或约定目录）；
//! - 停服前全量校验与 `--check-only` 预检（不合法当场拒绝、绝不停服）；
//! - 8 GB 内存仲裁：记录原 `services_active`、自动停服释放 GPU/内存、结束按原状恢复；
//! - 独立进程组（`setpgid(0, 0)`）运行 `tools/model/import_model.py`，实时解析 JSON 阶段；
//! - 支持运行中取消与 daemon 关停回收（`SIGTERM` → 5 s → `SIGKILL` + `wait()` + 清暂存）；
//! - 原子发布到 `<models_dir>/<model_id>` 并写回 `[[models]]` 与内存生效配置。
//!
//! 锁序严格无环：`transition → toml_lock → meta_lock`；本模块 `inner` 互斥锁始终为叶锁，
//! 持 `inner` 期间绝不获取其他锁。

use crate::file::FileCoordinator;
use crate::model_meta::{self, MetaError};
use crate::runtime::SharedConfig;
use crate::server::{start_business_services_locked, stop_business_services_locked};
use crate::services::Services;
use crate::state::{lock_state, State};
use crate::state_file::BridgeRestore;
use mozart_core::config::{append_model_entry, Config, ModelEntry as ConfigModelEntry, ModelImportConfig};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    Activity, ModelImportCancelData, ModelImportCancelRequest, ModelImportStage, ModelImportState,
    ModelImportStatus, ModelImportSubmitData, ModelImportSubmitRequest, ModelMetaInput,
    ModelMetaSetRequest, ProcessState,
};
use mozart_core::model_meta::{validate_model_id, ModelMetaInfo, MODEL_ID_MAX_LEN};
use serde_json::Value;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_STAGING_DIR_NAME: &str = ".import-staging";
const STANDARD_TRTEXEC_PATH: &str = "/usr/src/tensorrt/bin/trtexec";
const TRTEXEC_NOT_FOUND_REASON: &str =
    "trtexec executable not found in PATH or standard TensorRT location";
const IMPORT_LOG_FILE: &str = "model-import.log";
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const PROCESS_POLL: Duration = Duration::from_millis(50);
const SERVICE_WAIT_POLL: Duration = Duration::from_millis(25);
pub(crate) const RESTORE_DEGRADED_PREFIX: &str = "model import service restore:";

/// 活跃导入期间拒收业务控制命令的统一提示（单一来源）。
pub(crate) const IMPORT_IN_PROGRESS_REASON: &str = "model import is in progress";

pub struct ModelImportManager {
    config: SharedConfig,
    config_path: Option<PathBuf>,
    state: Arc<Mutex<State>>,
    services: Arc<Services>,
    file: Arc<FileCoordinator>,
    bridge_restore: Arc<Mutex<BridgeRestore>>,
    toml_lock: Arc<Mutex<()>>,
    meta_lock: Arc<RwLock<()>>,
    running: Arc<AtomicBool>,
    services_active: Arc<AtomicBool>,
    inner: Mutex<ImportInner>,
    cancel_cv: Condvar,
}

struct ImportInner {
    preflight_in_progress: bool,
    state: ModelImportState,
    job_id: Option<String>,
    model_id: Option<String>,
    display_name: Option<String>,
    stage: Option<ModelImportStage>,
    percent: u8,
    error: Option<String>,
    cancel_requested: bool,
    worker_thread: Option<JoinHandle<()>>,
}

impl ImportInner {
    fn new() -> Self {
        Self {
            preflight_in_progress: false,
            state: ModelImportState::Idle,
            job_id: None,
            model_id: None,
            display_name: None,
            stage: None,
            percent: 0,
            error: None,
            cancel_requested: false,
            worker_thread: None,
        }
    }

    fn is_active(&self) -> bool {
        matches!(
            self.state,
            ModelImportState::Running | ModelImportState::Cancelling
        )
    }

    fn apply_progress(&mut self, stage: ModelImportStage, percent: u8) {
        if self.is_active() {
            self.stage = Some(stage);
            self.percent = percent.min(99);
        }
    }
}

struct ResolvedToolchain {
    cfg: ModelImportConfig,
    script_path: PathBuf,
    models_dir: PathBuf,
    staging_root: PathBuf,
    config_path: PathBuf,
    trtexec: PathBuf,
}

struct BuildJob {
    model_id: String,
    source_copy: PathBuf,
    index_copy: Option<PathBuf>,
    avatar_copy: Option<PathBuf>,
    meta: Option<ModelMetaInput>,
    staging_job_dir: PathBuf,
    staging_out: PathBuf,
    staging_work: PathBuf,
    models_dir: PathBuf,
    config_path: PathBuf,
    python_bin: PathBuf,
    script_path: PathBuf,
    rvc_source: PathBuf,
    trtexec: PathBuf,
    max_extract_bytes: u64,
    timeout: Duration,
    log_path: PathBuf,
    was_services_active: bool,
}

/// 保证任意退出路径都删除本次任务的私有暂存目录。
struct StagingCleanup {
    dir: Option<PathBuf>,
}

impl StagingCleanup {
    fn new(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn disarm(&mut self) {
        self.dir = None;
    }

    fn cleanup_now(&mut self) {
        if let Some(dir) = self.dir.take() {
            remove_staging_dir(&dir);
        }
    }
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

/// 保证 preflight 早期返回时释放并发提交占位并通知等待方（如 shutdown）。
struct PreflightGuard<'a> {
    manager: &'a ModelImportManager,
    active: bool,
}

impl<'a> PreflightGuard<'a> {
    fn acquire(manager: &'a ModelImportManager) -> Result<Self, (String, String)> {
        let mut inner = manager.lock_inner();
        if inner.is_active() || inner.preflight_in_progress {
            return Err((
                ctl::CODE_BUSY.to_string(),
                IMPORT_IN_PROGRESS_REASON.to_string(),
            ));
        }
        inner.preflight_in_progress = true;
        Ok(Self {
            manager,
            active: true,
        })
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PreflightGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut inner = self.manager.lock_inner();
            inner.preflight_in_progress = false;
            self.manager.cancel_cv.notify_all();
        }
    }
}

/// 兜底守卫：即便工作线程意外 panic，也释放活跃占位并清理暂存目录。
struct WorkerFinishGuard<'a> {
    manager: &'a ModelImportManager,
    staging: StagingCleanup,
    finished: bool,
}

impl Drop for WorkerFinishGuard<'_> {
    fn drop(&mut self) {
        self.staging.cleanup_now();
        if !self.finished {
            let _transition = self.manager.services.transition();
            lock_state(&self.manager.state).set_model_import_active(false);
            let mut inner = self.manager.lock_inner();
            if inner.is_active() {
                inner.state = ModelImportState::Failed;
                inner.error = Some("model import worker terminated unexpectedly".to_string());
                inner.cancel_requested = false;
            }
            self.manager.cancel_cv.notify_all();
        }
    }
}

impl ModelImportManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: SharedConfig,
        config_path: Option<PathBuf>,
        state: Arc<Mutex<State>>,
        services: Arc<Services>,
        file: Arc<FileCoordinator>,
        bridge_restore: Arc<Mutex<BridgeRestore>>,
        toml_lock: Arc<Mutex<()>>,
        meta_lock: Arc<RwLock<()>>,
        running: Arc<AtomicBool>,
        services_active: Arc<AtomicBool>,
    ) -> Self {
        Self {
            config,
            config_path,
            state,
            services,
            file,
            bridge_restore,
            toml_lock,
            meta_lock,
            running,
            services_active,
            inner: Mutex::new(ImportInner::new()),
            cancel_cv: Condvar::new(),
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, ImportInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_active(&self) -> bool {
        self.lock_inner().is_active()
    }

    /// 返回当前/最近导入状态快照与实时工具链可用性（供 `GetStatus` 与 `DAEMON_MODEL_IMPORT_STATUS` 共用）。
    pub fn status(&self) -> ModelImportStatus {
        let config = self.config.snapshot();
        let effective = config.effective_model_import();
        let (available, unavailable_reason) =
            match probe_toolchain(&config, self.config_path.as_deref()) {
                Ok(_) => (true, None),
                Err(reason) => (false, Some(reason)),
            };
        let inner = self.lock_inner();
        ModelImportStatus {
            available,
            unavailable_reason,
            state: inner.state,
            job_id: inner.job_id.clone(),
            model_id: inner.model_id.clone(),
            display_name: inner.display_name.clone(),
            stage: inner.stage,
            percent: inner.percent,
            error: inner.error.clone(),
            max_upload_bytes: effective.max_upload_bytes,
        }
    }

    /// `DAEMON_MODEL_IMPORT_SUBMIT`（`0x0128`）：停服前全量校验 + `--check-only` 预检，
    /// 全部通过后才在 `transition` 锁内占位并拉起后台导入工作线程。
    pub fn submit(
        self: &Arc<Self>,
        request: ModelImportSubmitRequest,
    ) -> Result<ModelImportSubmitData, (String, String)> {
        // 1. 显式停服确认。
        if !request.confirm_stop_services {
            return Err((
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                "confirm_stop_services must be true to start model import".to_string(),
            ));
        }

        // 2. 探测工具链与成品根目录可用性。
        let config = self.config.snapshot();
        let toolchain = probe_toolchain(&config, self.config_path.as_deref())
            .map_err(|reason| (ctl::CODE_NOT_READY.to_string(), reason))?;

        // 3. 单实例提交互斥占位（防止并发 submit 同时跑预检或构建）。
        let mut preflight_guard = PreflightGuard::acquire(self)?;

        // 4. 提前校验可选元数据字段合法性（复用 core 单一校验源）。
        let mut display_name_override = None;
        if let Some(meta_input) = &request.meta {
            let mut probe = ModelMetaInfo::new_empty();
            meta_input
                .apply_to(&mut probe)
                .map_err(|reason| (ctl::CODE_INVALID_ARGUMENT.to_string(), reason))?;
            display_name_override = probe.display_name;
        }

        // 5. 校验输入文件扩展名与存在性、非符号链接、体积上限与头像真实魔数。
        let source_ext = validate_source_extension(&request.source_path)?;
        if let Some(raw_index) = &request.index_path {
            validate_index_extension(raw_index)?;
        }
        let prepared_avatar = match &request.avatar_path {
            Some(raw_avatar) => Some(
                model_meta::read_and_validate_avatar(raw_avatar)
                    .map_err(MetaError::into_rejection)?,
            ),
            None => None,
        };

        // 6. 解析并校验 model_id（显式严格校验且拒覆盖；缺省自动生成并避重）。
        let model_id = resolve_model_id(
            request.model_id,
            Path::new(&request.source_path),
            &config,
            &toolchain.models_dir,
        )?;
        let display_name = display_name_override.unwrap_or_else(|| model_id.clone());

        // 7. 检查目标文件系统可用磁盘空间 >= min_free_disk_bytes。
        let free_bytes = available_disk_bytes(&toolchain.models_dir).map_err(|err| {
            eprintln!(
                "mozart-daemon: statvfs {}: {err}",
                toolchain.models_dir.display()
            );
            (
                ctl::CODE_INTERNAL.to_string(),
                "failed to inspect free disk space for models_dir".to_string(),
            )
        })?;
        if free_bytes < toolchain.cfg.min_free_disk_bytes {
            return Err((
                ctl::CODE_NOT_READY.to_string(),
                format!(
                    "insufficient free disk space for model import: {} MiB available, {} MiB required",
                    free_bytes / (1024 * 1024),
                    toolchain.cfg.min_free_disk_bytes / (1024 * 1024)
                ),
            ));
        }

        // 8. 创建本次任务的私有暂存目录并校验与 models_dir 同文件系统，随后复制受管输入副本。
        let job_id = next_import_job_id();
        ensure_staging_root(&toolchain.staging_root)?;
        ensure_same_filesystem(&toolchain.staging_root, &toolchain.models_dir)?;
        let staging_job_dir = toolchain.staging_root.join(&job_id);
        fs::create_dir(&staging_job_dir).map_err(|err| {
            eprintln!(
                "mozart-daemon: create staging dir {}: {err}",
                staging_job_dir.display()
            );
            (
                ctl::CODE_INTERNAL.to_string(),
                "failed to create model import staging directory".to_string(),
            )
        })?;
        let mut staging_cleanup = StagingCleanup::new(staging_job_dir.clone());
        let inputs_dir = staging_job_dir.join("inputs");
        let preflight_work = staging_job_dir.join("preflight-work");
        let staging_work = staging_job_dir.join("work");
        let staging_out = staging_job_dir.join("out");
        fs::create_dir(&inputs_dir).map_err(|err| {
            eprintln!(
                "mozart-daemon: create staging inputs {}: {err}",
                inputs_dir.display()
            );
            (
                ctl::CODE_INTERNAL.to_string(),
                "failed to prepare model import staging directory".to_string(),
            )
        })?;

        let mut remaining_upload = toolchain.cfg.max_upload_bytes;
        let avatar_copy = if let Some(avatar) = prepared_avatar {
            let avatar_len = avatar.bytes.len() as u64;
            if avatar_len > remaining_upload {
                return Err((
                    ctl::CODE_INVALID_ARGUMENT.to_string(),
                    format!(
                        "total upload size exceeds limit ({} bytes)",
                        toolchain.cfg.max_upload_bytes
                    ),
                ));
            }
            remaining_upload -= avatar_len;
            let dest = inputs_dir.join(&avatar.file_name);
            write_private_file(&dest, &avatar.bytes)?;
            Some(dest)
        } else {
            None
        };

        let source_copy = inputs_dir.join(format!("source.{source_ext}"));
        let source_bytes = copy_bounded_regular_file(
            &request.source_path,
            &source_copy,
            "source",
            remaining_upload,
            toolchain.cfg.max_upload_bytes,
        )?;
        remaining_upload -= source_bytes;

        let index_copy = if let Some(raw_index) = &request.index_path {
            let dest = inputs_dir.join("source.index");
            copy_bounded_regular_file(
                raw_index,
                &dest,
                "index",
                remaining_upload,
                toolchain.cfg.max_upload_bytes,
            )?;
            Some(dest)
        } else {
            None
        };

        // 9. 停服前跑 `--check-only` 预检子进程（验证压缩包、单 .pth、weights_only=True、v2+f0）。
        let log_path = config.log_dir().join(IMPORT_LOG_FILE);
        let mut check_cmd = Command::new(&toolchain.cfg.python_bin);
        check_cmd
            .arg(&toolchain.script_path)
            .arg("--source")
            .arg(&source_copy)
            .arg("--model-id")
            .arg(&model_id)
            .arg("--max-extract-bytes")
            .arg(toolchain.cfg.max_extract_bytes.to_string())
            .arg("--work-dir")
            .arg(&preflight_work)
            .arg("--check-only");
        if let Some(index) = &index_copy {
            check_cmd.arg("--index").arg(index);
        }

        let preflight_timeout = Duration::from_millis(
            toolchain
                .cfg
                .timeout_ms
                .min(ctl::MODEL_IMPORT_PREFLIGHT_TIMEOUT_MS),
        );
        match self.run_import_subprocess(
            check_cmd,
            preflight_timeout,
            &log_path,
            |_, _| {},
            |_inner| false,
        ) {
            SubprocessOutcome::Exited {
                status,
                done,
                error,
            } => {
                if let Some(err_ev) = error {
                    return Err((normalize_error_code(&err_ev.code, status), err_ev.reason));
                }
                if !status.success() {
                    let code = if status.code() == Some(2) {
                        ctl::CODE_INVALID_ARGUMENT
                    } else {
                        ctl::CODE_INFERENCE_FAILED
                    };
                    return Err((
                        code.to_string(),
                        format!("model preflight check failed ({status})"),
                    ));
                }
                if done.is_none() {
                    return Err((
                        ctl::CODE_INFERENCE_FAILED.to_string(),
                        "model preflight check exited without completion event".to_string(),
                    ));
                }
            }
            SubprocessOutcome::Cancelled => {
                return Err((
                    ctl::CODE_BUSY.to_string(),
                    "daemon is shutting down".to_string(),
                ));
            }
            SubprocessOutcome::TimedOut => {
                return Err((
                    ctl::CODE_INFERENCE_FAILED.to_string(),
                    "model preflight check timed out".to_string(),
                ));
            }
            SubprocessOutcome::SpawnFailed(err) => {
                eprintln!("mozart-daemon: spawn model preflight check: {err}");
                return Err((
                    ctl::CODE_INTERNAL.to_string(),
                    format!("failed to start model preflight check: {err}"),
                ));
            }
        }
        remove_staging_dir(&preflight_work);

        // 10. 持 transition 锁复核互斥条件、登记活跃导入任务并拉起后台工作线程。
        let prev_handle = {
            let _transition = self.services.transition();
            if !self.running.load(Ordering::Acquire) || lock_state(&self.state).is_shutting_down() {
                return Err((
                    ctl::CODE_BUSY.to_string(),
                    "daemon is shutting down".to_string(),
                ));
            }
            {
                let state = lock_state(&self.state);
                if state.gpu_owner() == Some(Activity::File) || state.file_return_pending() {
                    return Err((
                        ctl::CODE_BUSY.to_string(),
                        "cannot import model while file job is active".to_string(),
                    ));
                }
            }
            if self.file.has_active_job() {
                return Err((
                    ctl::CODE_BUSY.to_string(),
                    "cannot import model while file job is active".to_string(),
                ));
            }
            let latest_cfg = self.config.snapshot();
            if !check_target_free(&latest_cfg, &toolchain.models_dir, &model_id)? {
                return Err((
                    ctl::CODE_INVALID_ARGUMENT.to_string(),
                    format!("model_id '{model_id}' already exists"),
                ));
            }

            let was_services_active = self.services_active.load(Ordering::Acquire);
            let (initial_stage, initial_percent) = initial_import_progress(was_services_active);
            let job = BuildJob {
                model_id: model_id.clone(),
                source_copy,
                index_copy,
                avatar_copy,
                meta: request.meta,
                staging_job_dir: staging_job_dir.clone(),
                staging_out,
                staging_work,
                models_dir: toolchain.models_dir,
                config_path: toolchain.config_path,
                python_bin: toolchain.cfg.python_bin,
                script_path: toolchain.script_path,
                rvc_source: toolchain.cfg.rvc_source,
                trtexec: toolchain.trtexec,
                max_extract_bytes: toolchain.cfg.max_extract_bytes,
                timeout: Duration::from_millis(toolchain.cfg.timeout_ms),
                log_path,
                was_services_active,
            };

            // 保持 preflight_in_progress = true 直到 worker_thread 写入完成，
            // 防止 shutdown() 在 spawn 窗口内错过 join；同时在 transition 锁内写
            // State.model_import_active = true，彻底堵死与 Poller 的竞态窗口。
            {
                let mut inner = self.lock_inner();
                debug_assert!(!inner.is_active());
                inner.state = ModelImportState::Running;
                inner.job_id = Some(job_id.clone());
                inner.model_id = Some(model_id.clone());
                inner.display_name = Some(display_name);
                inner.stage = Some(initial_stage);
                inner.percent = initial_percent;
                inner.error = None;
                inner.cancel_requested = false;
            }
            lock_state(&self.state).set_model_import_active(true);

            let manager = Arc::clone(self);
            let handle = match thread::Builder::new()
                .name("mozart-model-import".to_string())
                .spawn(move || manager.run_worker(job))
            {
                Ok(handle) => handle,
                Err(err) => {
                    lock_state(&self.state).set_model_import_active(false);
                    let mut inner = self.lock_inner();
                    inner.state = ModelImportState::Failed;
                    inner.error = Some(format!("spawn model import worker: {err}"));
                    inner.cancel_requested = false;
                    // preflight_guard 在 Err 返回 Drop 时自动置 preflight_in_progress = false 并唤醒 shutdown()。
                    return Err((
                        ctl::CODE_INTERNAL.to_string(),
                        format!("spawn model import worker: {err}"),
                    ));
                }
            };

            staging_cleanup.disarm();
            let prev_handle = {
                let mut inner = self.lock_inner();
                let prev = inner.worker_thread.replace(handle);
                inner.preflight_in_progress = false;
                prev
            };
            preflight_guard.disarm();
            self.cancel_cv.notify_all();
            prev_handle
        };

        if let Some(handle) = prev_handle {
            let _ = handle.join();
        }

        Ok(ModelImportSubmitData {
            job_id,
            model_id,
            state: ModelImportState::Running,
        })
    }

    /// `DAEMON_MODEL_IMPORT_CANCEL`（`0x012A`）：校验可选 `job_id` 并触发进程组终止。
    pub fn cancel(
        &self,
        request: ModelImportCancelRequest,
    ) -> Result<ModelImportCancelData, (String, String)> {
        let mut inner = self.lock_inner();
        if !inner.is_active() {
            return Err((
                ctl::CODE_NOT_READY.to_string(),
                "no active model import".to_string(),
            ));
        }
        let active_id = inner.job_id.clone().unwrap_or_default();
        if let Some(req_id) = request.job_id.as_deref() {
            if req_id != active_id {
                return Err((
                    ctl::CODE_INVALID_ARGUMENT.to_string(),
                    format!("active import job_id is '{active_id}', not '{req_id}'"),
                ));
            }
        }
        inner.state = ModelImportState::Cancelling;
        inner.cancel_requested = true;
        self.cancel_cv.notify_all();
        Ok(ModelImportCancelData {
            job_id: active_id,
            state: ModelImportState::Cancelling,
        })
    }

    /// daemon 关停时终止活跃导入/预检子进程组、等待工作线程退出并清理暂存目录。
    pub fn shutdown(&self) {
        let handle = {
            let mut inner = self.lock_inner();
            if inner.is_active() {
                inner.state = ModelImportState::Cancelling;
                inner.cancel_requested = true;
            }
            self.cancel_cv.notify_all();
            while inner.preflight_in_progress {
                let (guard, _) = self
                    .cancel_cv
                    .wait_timeout(inner, PROCESS_POLL)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inner = guard;
            }
            inner.worker_thread.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn is_cancelled_or_stopping(&self) -> bool {
        !self.running.load(Ordering::Acquire) || self.lock_inner().cancel_requested
    }

    fn update_progress(&self, stage: ModelImportStage, percent: u8) {
        self.lock_inner().apply_progress(stage, percent);
    }

    fn run_worker(self: Arc<Self>, job: BuildJob) {
        let mut guard = WorkerFinishGuard {
            manager: &self,
            staging: StagingCleanup::new(job.staging_job_dir.clone()),
            finished: false,
        };

        let result = self.execute_pipeline(&job);

        // 无论成功、失败或取消，先彻底删除暂存目录，再按导入前原状恢复业务服务。
        guard.staging.cleanup_now();
        if job.was_services_active && self.running.load(Ordering::Acquire) {
            self.restore_services(matches!(result, PipelineOutcome::Completed));
        }

        {
            let _transition = self.services.transition();
            lock_state(&self.state).set_model_import_active(false);
            let mut inner = self.lock_inner();
            match result {
                PipelineOutcome::Completed => {
                    inner.state = ModelImportState::Completed;
                    inner.stage = None;
                    inner.percent = 100;
                    inner.error = None;
                }
                PipelineOutcome::Cancelled => {
                    inner.state = ModelImportState::Cancelled;
                    inner.error = None;
                }
                PipelineOutcome::Failed(reason) => {
                    inner.state = ModelImportState::Failed;
                    inner.error = Some(reason);
                }
            }
            inner.cancel_requested = false;
        }
        guard.finished = true;
        self.cancel_cv.notify_all();
    }

    fn execute_pipeline(self: &Arc<Self>, job: &BuildJob) -> PipelineOutcome {
        // 步骤 A：若导入前业务服务处于运行态，停掉业务子服务组释放 8 GB GPU/内存。
        if self.is_cancelled_or_stopping() {
            return PipelineOutcome::Cancelled;
        }
        if job.was_services_active {
            self.update_progress(ModelImportStage::StoppingServices, 10);
            let stop_result = {
                let _transition = self.services.transition();
                stop_business_services_locked(
                    &self.state,
                    &self.bridge_restore,
                    &self.services_active,
                )
            };
            if let Err((_, reason)) = stop_result {
                return PipelineOutcome::Failed(format!("stop business services failed: {reason}"));
            }
        }

        if self.is_cancelled_or_stopping() {
            return PipelineOutcome::Cancelled;
        }

        // 步骤 B：在独立进程组拉起 import_model.py 并实时解析阶段进度。
        self.update_progress(ModelImportStage::Exporting, 15);
        let mut build_cmd = Command::new(&job.python_bin);
        build_cmd
            .arg(&job.script_path)
            .arg("--source")
            .arg(&job.source_copy)
            .arg("--model-id")
            .arg(&job.model_id)
            .arg("--output-dir")
            .arg(&job.staging_out)
            .arg("--work-dir")
            .arg(&job.staging_work)
            .arg("--rvc-source")
            .arg(&job.rvc_source)
            .arg("--max-extract-bytes")
            .arg(job.max_extract_bytes.to_string());
        if let Some(index) = &job.index_copy {
            build_cmd.arg("--index").arg(index);
        }
        build_cmd.arg("--trtexec").arg(&job.trtexec);

        let progress_target = Arc::clone(self);
        let done_event = match self.run_import_subprocess(
            build_cmd,
            job.timeout,
            &job.log_path,
            move |stage, percent| progress_target.update_progress(stage, percent),
            |inner| inner.cancel_requested,
        ) {
            SubprocessOutcome::Exited {
                status,
                done,
                error,
            } => {
                if self.is_cancelled_or_stopping() {
                    return PipelineOutcome::Cancelled;
                }
                if let Some(err_ev) = error {
                    return PipelineOutcome::Failed(err_ev.reason);
                }
                if !status.success() {
                    return PipelineOutcome::Failed(format!(
                        "model import build failed ({status})"
                    ));
                }
                match done {
                    Some(ev) => ev,
                    None => {
                        return PipelineOutcome::Failed(
                            "model import script exited without completion event".to_string(),
                        );
                    }
                }
            }
            SubprocessOutcome::Cancelled => return PipelineOutcome::Cancelled,
            SubprocessOutcome::TimedOut => {
                return PipelineOutcome::Failed(format!(
                    "model import build timed out after {} ms",
                    job.timeout.as_millis()
                ));
            }
            SubprocessOutcome::SpawnFailed(err) => {
                eprintln!("mozart-daemon: spawn model import build: {err}");
                return PipelineOutcome::Failed(format!("failed to start model import: {err}"));
            }
        };

        if self.is_cancelled_or_stopping() {
            return PipelineOutcome::Cancelled;
        }

        // 步骤 C：写入初始 meta/、持 transition → toml_lock → meta_lock.write() 原子发布并写回 [[models]]。
        self.update_progress(ModelImportStage::Publishing, 96);
        if let Err(reason) = self.publish_staged_model(job, done_event.extracted_avatar.as_deref()) {
            return if self.is_cancelled_or_stopping() {
                PipelineOutcome::Cancelled
            } else {
                PipelineOutcome::Failed(reason)
            };
        }

        PipelineOutcome::Completed
    }

    fn publish_staged_model(
        &self,
        job: &BuildJob,
        extracted_avatar: Option<&str>,
    ) -> Result<(), String> {
        if !job.staging_out.is_dir() || !job.staging_out.join("config.json").is_file() {
            return Err("staged model directory is incomplete (missing config.json)".to_string());
        }

        // 1. 先在暂存成品目录写入初始 meta/（独立上传头像优先于压缩包内提取头像）。
        write_initial_meta(job, extracted_avatar)?;

        // 2. 严格按无环锁序 transition → toml_lock → meta_lock.write() 原子发布并更新配置。
        let _transition = self.services.transition();
        let _toml = self
            .toml_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _meta = self
            .meta_lock
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if self.is_cancelled_or_stopping() {
            return Err("cancelled before publish".to_string());
        }

        let current_cfg = self.config.snapshot();
        match check_target_free(&current_cfg, &job.models_dir, &job.model_id) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!("model_id '{}' already exists", job.model_id));
            }
            Err((_, reason)) => return Err(reason),
        }

        let final_dir = job.models_dir.join(&job.model_id);
        fs::rename(&job.staging_out, &final_dir).map_err(|err| {
            eprintln!(
                "mozart-daemon: rename staged model {} -> {}: {err}",
                job.staging_out.display(),
                final_dir.display()
            );
            "failed to atomically publish model directory".to_string()
        })?;

        if let Err(err) = append_model_entry(&job.config_path, &job.model_id, "rvc", &final_dir) {
            // 尽量回滚目录：先尝试移回 staging_out，失败则删除 final_dir。
            if let Err(move_err) = fs::rename(&final_dir, &job.staging_out) {
                eprintln!(
                    "mozart-daemon: rollback rename {} -> {}: {move_err}",
                    final_dir.display(),
                    job.staging_out.display()
                );
                if let Err(rm_err) = fs::remove_dir_all(&final_dir) {
                    eprintln!(
                        "mozart-daemon: rollback remove {}: {rm_err}",
                        final_dir.display()
                    );
                    lock_state(&self.state).push_degraded(format!(
                        "model import rollback '{}': failed to remove published directory after config write error",
                        job.model_id
                    ));
                }
            }
            eprintln!(
                "mozart-daemon: append_model_entry {} for '{}': {err}",
                job.config_path.display(),
                job.model_id
            );
            return Err("failed to register model in config".to_string());
        }

        let mut fresh = (*current_cfg).clone();
        fresh.models.push(ConfigModelEntry {
            id: job.model_id.clone(),
            model_type: "rvc".to_string(),
            path: final_dir,
        });
        self.config.replace(fresh);
        Ok(())
    }

    fn restore_services(&self, succeeded: bool) {
        {
            let mut inner = self.lock_inner();
            if inner.is_active() {
                inner.stage = Some(ModelImportStage::RestoringServices);
                if succeeded {
                    inner.percent = 98;
                }
            }
        }

        {
            let _transition = self.services.transition();
            if !self.running.load(Ordering::Acquire) || lock_state(&self.state).is_shutting_down() {
                return;
            }
            let _ = start_business_services_locked(
                &self.config,
                &self.state,
                &self.bridge_restore,
                &self.services_active,
            );
            self.services.reset_device_observation();
        }

        // 等业务服务（pre/rvc）拉起且 rvc 轮询就绪，确保导入完成立即可用 `DAEMON_MODEL_LIST`。
        let timeout_ms = self.config.snapshot().daemon.start_timeout_ms;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if !self.running.load(Ordering::Acquire) {
                return;
            }
            let ready = {
                let state = lock_state(&self.state);
                let snap = state.status();
                snap.processes.pre.state == ProcessState::Running
                    && snap.processes.rvc.state == ProcessState::Running
                    && state.rvc_ready()
            };
            if ready {
                lock_state(&self.state).clear_degraded_prefix(RESTORE_DEGRADED_PREFIX);
                return;
            }
            if Instant::now() >= deadline {
                lock_state(&self.state).push_degraded(format!(
                    "{RESTORE_DEGRADED_PREFIX} timed out waiting for business services to recover"
                ));
                return;
            }
            thread::sleep(SERVICE_WAIT_POLL);
        }
    }

    /// 在独立进程组（`setpgid(0, 0)`）运行导入脚本，实时解析 stdout JSON 行，
    /// 并监控取消、关停与超时信号（`SIGTERM` → 5 s → `SIGKILL` + `wait()`）。
    fn run_import_subprocess<F, C>(
        &self,
        mut cmd: Command,
        timeout: Duration,
        log_path: &Path,
        on_stage: F,
        check_cancel: C,
    ) -> SubprocessOutcome
    where
        F: Fn(ModelImportStage, u8) + Send + 'static,
        C: Fn(&ImportInner) -> bool,
    {
        let stderr_stdio = match OpenOptions::new().create(true).append(true).open(log_path) {
            Ok(file) => Stdio::from(file),
            Err(err) => {
                eprintln!(
                    "mozart-daemon: open import log {}: {err}; falling back to stderr",
                    log_path.display()
                );
                Stdio::inherit()
            }
        };
        cmd.env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr_stdio);

        // SAFETY: pre_exec 仅调用异步信号安全的 POSIX 接口 setpgid/prctl/getppid。
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() == 1 {
                    return Err(io::Error::other("parent died before PDEATHSIG"));
                }
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => return SubprocessOutcome::SpawnFailed(err),
        };
        let pgid = child.id() as libc::pid_t;
        let stdout = child.stdout.take().expect("stdout piped");

        let reader_handle = match thread::Builder::new()
            .name("mozart-import-stdout".to_string())
            .spawn(move || read_import_events(stdout, on_stage))
        {
            Ok(handle) => handle,
            Err(err) => {
                eprintln!("mozart-daemon: spawn import stdout reader failed: {err}");
                terminate_process_group(&mut child, pgid, CANCEL_GRACE);
                return SubprocessOutcome::SpawnFailed(err);
            }
        };

        let deadline = Instant::now() + timeout;
        let exit_outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) => break LoopOutcome::Exited(status),
                Ok(None) => {}
                Err(err) => {
                    terminate_process_group(&mut child, pgid, CANCEL_GRACE);
                    break LoopOutcome::WaitFailed(err);
                }
            }

            if !self.running.load(Ordering::Acquire) {
                terminate_process_group(&mut child, pgid, CANCEL_GRACE);
                break LoopOutcome::Cancelled;
            }

            if Instant::now() >= deadline {
                terminate_process_group(&mut child, pgid, CANCEL_GRACE);
                break LoopOutcome::TimedOut;
            }

            let inner = self.lock_inner();
            if check_cancel(&inner) || !self.running.load(Ordering::Acquire) {
                drop(inner);
                terminate_process_group(&mut child, pgid, CANCEL_GRACE);
                break LoopOutcome::Cancelled;
            }
            let wait_for = deadline
                .saturating_duration_since(Instant::now())
                .min(PROCESS_POLL);
            let _ = self.cancel_cv.wait_timeout(inner, wait_for);
        };

        let parsed = reader_handle.join().unwrap_or_default();

        match exit_outcome {
            LoopOutcome::Exited(status) => SubprocessOutcome::Exited {
                status,
                done: parsed.done,
                error: parsed.error,
            },
            LoopOutcome::Cancelled => SubprocessOutcome::Cancelled,
            LoopOutcome::TimedOut => SubprocessOutcome::TimedOut,
            LoopOutcome::WaitFailed(err) => SubprocessOutcome::SpawnFailed(err),
        }
    }
}

enum PipelineOutcome {
    Completed,
    Cancelled,
    Failed(String),
}

enum LoopOutcome {
    Exited(ExitStatus),
    Cancelled,
    TimedOut,
    WaitFailed(io::Error),
}

enum SubprocessOutcome {
    Exited {
        status: ExitStatus,
        done: Option<DoneEvent>,
        error: Option<ErrorEvent>,
    },
    Cancelled,
    TimedOut,
    SpawnFailed(io::Error),
}

#[derive(Default)]
struct ParsedEvents {
    done: Option<DoneEvent>,
    error: Option<ErrorEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DoneEvent {
    extracted_avatar: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ErrorEvent {
    code: String,
    reason: String,
}

fn read_import_events<R: Read>(
    stdout: R,
    on_stage: impl Fn(ModelImportStage, u8),
) -> ParsedEvents {
    let mut events = ParsedEvents::default();
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let line = match line {
            Ok(line) => line,
            Err(err) => {
                eprintln!("mozart-daemon: read import stdout: {err}");
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        parse_event_line(trimmed, &mut events, &on_stage);
    }
    events
}

fn parse_event_line(
    line: &str,
    events: &mut ParsedEvents,
    on_stage: &impl Fn(ModelImportStage, u8),
) {
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        eprintln!("mozart-daemon: ignoring non-JSON import stdout line: {line}");
        return;
    };
    let Some(event) = val.get("event").and_then(Value::as_str) else {
        return;
    };
    match event {
        "stage" => {
            if let Some(stage_str) = val.get("stage").and_then(Value::as_str) {
                if let Some(stage) = parse_import_stage(stage_str) {
                    let percent = val
                        .get("percent")
                        .and_then(Value::as_u64)
                        .map(|p| p.min(u64::from(u8::MAX)) as u8)
                        .unwrap_or(0);
                    on_stage(stage, percent);
                }
            }
        }
        "done" => {
            let extracted_avatar = val
                .get("extracted_avatar")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string);
            events.done = Some(DoneEvent { extracted_avatar });
        }
        "error" => {
            let code = val
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or(ctl::CODE_INFERENCE_FAILED)
                .to_string();
            let reason = val
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("model import failed")
                .to_string();
            events.error = Some(ErrorEvent { code, reason });
        }
        _ => {}
    }
}

/// 仅映射构建期三阶段事件；忽略 `preflight` 等非构建阶段，避免已进入 `exporting` 后阶段与进度倒退。
fn parse_import_stage(raw: &str) -> Option<ModelImportStage> {
    match raw {
        "exporting" => Some(ModelImportStage::Exporting),
        "compiling_realtime" => Some(ModelImportStage::CompilingRealtime),
        "compiling_file" => Some(ModelImportStage::CompilingFile),
        _ => None,
    }
}

fn normalize_error_code(code: &str, status: ExitStatus) -> String {
    match code {
        ctl::CODE_INVALID_ARGUMENT
        | ctl::CODE_NOT_LOADED
        | ctl::CODE_NOT_READY
        | ctl::CODE_BUSY
        | ctl::CODE_UNSUPPORTED
        | ctl::CODE_INFERENCE_FAILED
        | ctl::CODE_INTERNAL => code.to_string(),
        _ if status.code() == Some(2) => ctl::CODE_INVALID_ARGUMENT.to_string(),
        _ => ctl::CODE_INFERENCE_FAILED.to_string(),
    }
}

/// 向整个子进程组发 `SIGTERM`，宽限 `grace`（5 s）轮询退出，超时再发 `SIGKILL` 并 `wait()` 回收。
fn terminate_process_group(child: &mut Child, pgid: libc::pid_t, grace: Duration) {
    // SAFETY: pgid 是子进程经 setpgid(0, 0) 建立的正进程组号。
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    let mut reaped = false;
    loop {
        if !reaped {
            match child.try_wait() {
                Ok(Some(_)) => reaped = true,
                Ok(None) => {}
                Err(_) => break,
            }
        }
        let group_alive = process_group_alive(pgid);
        if reaped && !group_alive {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(PROCESS_POLL);
    }
    // SAFETY: 宽限超时后强杀整个进程组，防止孙进程（如 trtexec）残留。
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
    if !reaped {
        let _ = child.wait();
    }
    let kill_deadline = Instant::now() + Duration::from_millis(500);
    while process_group_alive(pgid) && Instant::now() < kill_deadline {
        thread::sleep(Duration::from_millis(20));
    }
}

fn process_group_alive(pgid: libc::pid_t) -> bool {
    // SAFETY: 信号 0 仅探测进程组是否存在。
    let rc = unsafe { libc::kill(-pgid, 0) };
    if rc != 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    // 容器/沙箱下 PID 1 可能不回收已死僵尸孙进程，导致 kill(-pgid, 0) 仍返回 0；
    // 复核 /proc 排除已终止的 Z/X 态，避免白等 5 s 宽限。
    let Ok(entries) = fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        if let Ok(stat) = fs::read_to_string(entry.path().join("stat")) {
            if is_live_member_of_pgid(&stat, pgid) {
                return true;
            }
        }
    }
    false
}

fn is_live_member_of_pgid(stat: &str, pgid: libc::pid_t) -> bool {
    let Some(after_comm) = stat.rfind(')').and_then(|idx| stat.get(idx + 1..)) else {
        return false;
    };
    let mut fields = after_comm.split_whitespace();
    let Some(state) = fields.next() else {
        return false;
    };
    let _ppid = fields.next();
    let Some(pgrp) = fields.next().and_then(|v| v.parse::<libc::pid_t>().ok()) else {
        return false;
    };
    pgrp == pgid && !matches!(state, "Z" | "X" | "x")
}

fn write_initial_meta(job: &BuildJob, extracted_avatar: Option<&str>) -> Result<(), String> {
    let base = job.meta.clone().unwrap_or_default();
    let make_req = |avatar_path: Option<String>| ModelMetaSetRequest {
        model_id: job.model_id.clone(),
        display_name: base.display_name.clone(),
        tags: base.tags.clone(),
        note: base.note.clone(),
        voice_hint: base.voice_hint,
        source: base.source.clone(),
        avatar_path,
        clear_avatar: false,
    };

    if let Some(avatar_copy) = &job.avatar_copy {
        let req = make_req(Some(avatar_copy.to_string_lossy().into_owned()));
        model_meta::update_meta(&job.model_id, &job.staging_out, &req)
            .map_err(|err| format!("write initial model metadata: {err}"))?;
        return Ok(());
    }

    if let Some(raw_extracted) = extracted_avatar {
        match resolve_extracted_avatar(&job.staging_work, raw_extracted) {
            Ok(path) => {
                let req = make_req(Some(path.to_string_lossy().into_owned()));
                match model_meta::update_meta(&job.model_id, &job.staging_out, &req) {
                    Ok(_) => return Ok(()),
                    Err(MetaError::InvalidInput(msg)) => {
                        eprintln!(
                            "mozart-daemon: skipping invalid bundled avatar for '{}': {msg}",
                            job.model_id
                        );
                    }
                    Err(err) => return Err(format!("write initial model metadata: {err}")),
                }
            }
            Err(reason) => {
                eprintln!(
                    "mozart-daemon: skipping unsafe bundled avatar for '{}': {reason}",
                    job.model_id
                );
            }
        }
    }

    let req = make_req(None);
    model_meta::update_meta(&job.model_id, &job.staging_out, &req)
        .map_err(|err| format!("write initial model metadata: {err}"))?;
    Ok(())
}

/// 校验压缩包提取头像位于本次任务 `staging_work` 目录内且非符号链接，防止越界读取。
fn resolve_extracted_avatar(staging_work: &Path, raw_path: &str) -> Result<PathBuf, String> {
    let path = Path::new(raw_path);
    let md = fs::symlink_metadata(path).map_err(|err| format!("stat extracted avatar: {err}"))?;
    if md.file_type().is_symlink() || !md.file_type().is_file() {
        return Err("extracted avatar is not a regular file".to_string());
    }
    let canon_work =
        fs::canonicalize(staging_work).map_err(|err| format!("canonicalize work dir: {err}"))?;
    let canon_avatar =
        fs::canonicalize(path).map_err(|err| format!("canonicalize extracted avatar: {err}"))?;
    if !canon_avatar.starts_with(&canon_work) {
        return Err("extracted avatar escapes staging work directory".to_string());
    }
    Ok(canon_avatar)
}

fn probe_toolchain(config: &Config, config_path: Option<&Path>) -> Result<ResolvedToolchain, String> {
    let cfg = config.effective_model_import();
    if !cfg.enabled {
        return Err("model import is disabled by config".to_string());
    }
    let Some(config_path) = config_path else {
        return Err("model import requires a config file baseline".to_string());
    };
    if !config_path.is_file() {
        return Err("config file baseline not found".to_string());
    }
    if config.rvc.models_dir.trim().is_empty() {
        return Err("[rvc].models_dir is not configured".to_string());
    }
    let models_dir = PathBuf::from(&config.rvc.models_dir);
    if !models_dir.is_dir() {
        return Err("[rvc].models_dir does not exist".to_string());
    }
    if !is_executable_file(&cfg.python_bin) {
        return Err("model import python_bin not found or not executable".to_string());
    }
    let script_path = cfg.tools_dir.join("import_model.py");
    if !script_path.is_file() {
        return Err("model import script import_model.py not found".to_string());
    }
    if !cfg.rvc_source.is_dir() {
        return Err("model import rvc_source directory not found".to_string());
    }
    let trtexec = resolve_trtexec(cfg.trtexec.as_deref())?;
    let staging_root = cfg
        .staging_dir
        .clone()
        .unwrap_or_else(|| models_dir.join(DEFAULT_STAGING_DIR_NAME));
    Ok(ResolvedToolchain {
        cfg,
        script_path,
        models_dir,
        staging_root,
        config_path: config_path.to_path_buf(),
        trtexec,
    })
}

fn resolve_trtexec(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        if is_executable_file(path) {
            return Ok(path.to_path_buf());
        }
        return Err("configured trtexec executable not found or not executable".to_string());
    }
    if let Some(env_val) = std::env::var_os("TRTEXEC").filter(|v| !v.is_empty()) {
        let env_path = PathBuf::from(env_val);
        if let Some(found) = find_executable(&env_path) {
            return Ok(found);
        }
        return Err("TRTEXEC executable not found or not executable".to_string());
    }
    if let Some(found) = find_executable(Path::new("trtexec")) {
        return Ok(found);
    }
    let standard = Path::new(STANDARD_TRTEXEC_PATH);
    if is_executable_file(standard) {
        return Ok(standard.to_path_buf());
    }
    Err(TRTEXEC_NOT_FOUND_REASON.to_string())
}

fn initial_import_progress(was_services_active: bool) -> (ModelImportStage, u8) {
    if was_services_active {
        (ModelImportStage::StoppingServices, 10)
    } else {
        (ModelImportStage::Exporting, 15)
    }
}

fn find_executable(candidate: &Path) -> Option<PathBuf> {
    if candidate.components().count() > 1 {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let full = dir.join(candidate);
        if is_executable_file(&full) {
            return Some(full);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(md) = fs::metadata(path) else {
        return false;
    };
    if !md.is_file() || (md.permissions().mode() & 0o111) == 0 {
        return false;
    }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: cpath 为合法以 NUL 结尾的路径串。
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

fn validate_source_extension(raw_path: &str) -> Result<&'static str, (String, String)> {
    if raw_path.trim().is_empty() {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "source_path must not be empty".to_string(),
        ));
    }
    let ext = Path::new(raw_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "pth" => Ok("pth"),
        "zip" => Ok("zip"),
        _ => Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "unsupported source file extension; expected .pth or .zip".to_string(),
        )),
    }
}

fn validate_index_extension(raw_path: &str) -> Result<(), (String, String)> {
    if raw_path.trim().is_empty() {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "index_path must not be empty".to_string(),
        ));
    }
    let ok = Path::new(raw_path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("index"));
    if !ok {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "index_path must have .index extension".to_string(),
        ));
    }
    Ok(())
}

/// 校验目标 `model_id` 在 `[[models]]` 与 `models_dir` 磁盘上均不存在。
/// 非 `NotFound` I/O 错误向上返回，绝不吞错。
fn check_target_free(
    config: &Config,
    models_dir: &Path,
    model_id: &str,
) -> Result<bool, (String, String)> {
    if config.model_path(model_id, "rvc").is_some() {
        return Ok(false);
    }
    let target = models_dir.join(model_id);
    match fs::symlink_metadata(&target) {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(err) => {
            eprintln!("mozart-daemon: stat model target {}: {err}", target.display());
            Err((
                ctl::CODE_INTERNAL.to_string(),
                "failed to inspect target model directory".to_string(),
            ))
        }
    }
}

fn resolve_model_id(
    explicit: Option<String>,
    source_path: &Path,
    config: &Config,
    models_dir: &Path,
) -> Result<String, (String, String)> {
    if let Some(id) = explicit {
        validate_model_id(&id)
            .map_err(|reason| (ctl::CODE_INVALID_ARGUMENT.to_string(), reason.to_string()))?;
        if !check_target_free(config, models_dir, &id)? {
            return Err((
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                format!("model_id '{id}' already exists"),
            ));
        }
        return Ok(id);
    }

    let base_slug = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(slugify_ascii)
        .unwrap_or_default();

    if !base_slug.is_empty() {
        if check_target_free(config, models_dir, &base_slug)? {
            return Ok(base_slug);
        }
        for n in 2..=10_000u32 {
            let suffix = format!("-{n}");
            let max_base = MODEL_ID_MAX_LEN.saturating_sub(suffix.len());
            let trimmed = base_slug[..base_slug.len().min(max_base)].trim_end_matches('-');
            if trimmed.is_empty() {
                break;
            }
            let candidate = format!("{trimmed}{suffix}");
            if check_target_free(config, models_dir, &candidate)? {
                return Ok(candidate);
            }
        }
    }

    let date = model_meta::now_yyyymmdd_utc();
    for _ in 0..1024 {
        let short = next_short_hex4();
        let candidate = format!("voice-{date}-{short}");
        if check_target_free(config, models_dir, &candidate)? {
            return Ok(candidate);
        }
    }

    Err((
        ctl::CODE_INTERNAL.to_string(),
        "failed to allocate unique model_id".to_string(),
    ))
}

fn slugify_ascii(stem: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !out.is_empty() && !prev_sep {
            out.push('-');
            prev_sep = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > MODEL_ID_MAX_LEN {
        out.truncate(MODEL_ID_MAX_LEN);
        while out.ends_with('-') {
            out.pop();
        }
    }
    out
}

fn next_short_hex4() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 2];
    let filled_random = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    let val = if filled_random {
        u16::from_be_bytes(bytes)
    } else {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        ((nanos ^ (seq.wrapping_mul(0x9E37))) & 0xFFFF) as u16
    };
    format!("{val:04x}")
}

fn next_import_job_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("import_{micros}_{seq}")
}

fn available_disk_bytes(path: &Path) -> io::Result<u64> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: statvfs 由零初始化结构体接收内核返回的文件系统容量信息。
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let block_size = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    Ok((stat.f_bavail as u64).saturating_mul(block_size))
}

fn ensure_staging_root(staging_root: &Path) -> Result<(), (String, String)> {
    match fs::symlink_metadata(staging_root) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.file_type().is_dir() {
                eprintln!(
                    "mozart-daemon: staging root is invalid or symlink: {}",
                    staging_root.display()
                );
                return Err((
                    ctl::CODE_INTERNAL.to_string(),
                    "model import staging directory is invalid or a symbolic link".to_string(),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(staging_root).map_err(|err| {
                eprintln!(
                    "mozart-daemon: create staging root {}: {err}",
                    staging_root.display()
                );
                (
                    ctl::CODE_INTERNAL.to_string(),
                    "failed to create model import staging directory".to_string(),
                )
            })?;
            fs::set_permissions(staging_root, fs::Permissions::from_mode(0o700)).map_err(|err| {
                eprintln!(
                    "mozart-daemon: chmod staging root {}: {err}",
                    staging_root.display()
                );
                (
                    ctl::CODE_INTERNAL.to_string(),
                    "failed to secure model import staging directory".to_string(),
                )
            })?;
            Ok(())
        }
        Err(err) => {
            eprintln!(
                "mozart-daemon: stat staging root {}: {err}",
                staging_root.display()
            );
            Err((
                ctl::CODE_INTERNAL.to_string(),
                "failed to inspect model import staging directory".to_string(),
            ))
        }
    }
}

/// 停服前校验 `staging_root` 与 `models_dir` 位于同一文件系统，避免编译完成后 `rename` 才报 `EXDEV`。
fn ensure_same_filesystem(staging_root: &Path, models_dir: &Path) -> Result<(), (String, String)> {
    let staging_md = fs::metadata(staging_root).map_err(|err| {
        eprintln!(
            "mozart-daemon: stat staging root {}: {err}",
            staging_root.display()
        );
        (
            ctl::CODE_INTERNAL.to_string(),
            "failed to inspect model import staging directory".to_string(),
        )
    })?;
    let models_md = fs::metadata(models_dir).map_err(|err| {
        eprintln!(
            "mozart-daemon: stat models_dir {}: {err}",
            models_dir.display()
        );
        (
            ctl::CODE_INTERNAL.to_string(),
            "failed to inspect models_dir".to_string(),
        )
    })?;
    ensure_same_device(staging_md.dev(), models_md.dev())
}

fn ensure_same_device(staging_dev: u64, models_dev: u64) -> Result<(), (String, String)> {
    if staging_dev != models_dev {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "model_import.staging_dir must be on the same filesystem as [rvc].models_dir for atomic publish"
                .to_string(),
        ));
    }
    Ok(())
}

fn write_private_file(dest: &Path, bytes: &[u8]) -> Result<(), (String, String)> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .map_err(|err| {
            eprintln!("mozart-daemon: create {}: {err}", dest.display());
            (
                ctl::CODE_INTERNAL.to_string(),
                "failed to stage uploaded file".to_string(),
            )
        })?;
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(dest);
        eprintln!("mozart-daemon: write {}: {err}", dest.display());
        return Err((
            ctl::CODE_INTERNAL.to_string(),
            "failed to stage uploaded file".to_string(),
        ));
    }
    Ok(())
}

/// 入口校验并有界复制常规文件到受管暂存目录（拒绝符号链接、空文件与超限文件）。
fn copy_bounded_regular_file(
    raw_path: &str,
    dest: &Path,
    label: &str,
    remaining_budget: u64,
    total_limit: u64,
) -> Result<u64, (String, String)> {
    if raw_path.ends_with('/') {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} must be a regular file"),
        ));
    }
    let path = Path::new(raw_path);
    let md = fs::symlink_metadata(path).map_err(|err| {
        eprintln!("mozart-daemon: stat {label} {}: {err}", path.display());
        (
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} file not found or unreadable"),
        )
    })?;
    if md.file_type().is_symlink() {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} must not be a symbolic link"),
        ));
    }
    if !md.file_type().is_file() {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} must be a regular file"),
        ));
    }
    if md.len() == 0 {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} file is empty"),
        ));
    }
    if md.len() > remaining_budget {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("total upload size exceeds limit ({total_limit} bytes)"),
        ));
    }

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            eprintln!("mozart-daemon: open {label} {}: {err}", path.display());
            if err.raw_os_error() == Some(libc::ELOOP) {
                (
                    ctl::CODE_INVALID_ARGUMENT.to_string(),
                    format!("{label} must not be a symbolic link"),
                )
            } else {
                (
                    ctl::CODE_INVALID_ARGUMENT.to_string(),
                    format!("{label} file unreadable"),
                )
            }
        })?;
    let opened_md = file.metadata().map_err(|err| {
        eprintln!("mozart-daemon: fstat {label} {}: {err}", path.display());
        (
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} file unreadable"),
        )
    })?;
    if !opened_md.file_type().is_file() {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} must be a regular file"),
        ));
    }

    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .map_err(|err| {
            eprintln!("mozart-daemon: create staged {label} {}: {err}", dest.display());
            (
                ctl::CODE_INTERNAL.to_string(),
                format!("failed to stage {label} file"),
            )
        })?;
    let mut limited = file.take(remaining_budget.saturating_add(1));
    let copied = match io::copy(&mut limited, &mut out) {
        Ok(n) => n,
        Err(err) => {
            drop(out);
            let _ = fs::remove_file(dest);
            eprintln!("mozart-daemon: copy {label} {}: {err}", path.display());
            return Err((
                ctl::CODE_INTERNAL.to_string(),
                format!("failed to stage {label} file"),
            ));
        }
    };
    if copied == 0 {
        drop(out);
        let _ = fs::remove_file(dest);
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} file is empty"),
        ));
    }
    if copied > remaining_budget {
        drop(out);
        let _ = fs::remove_file(dest);
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("total upload size exceeds limit ({total_limit} bytes)"),
        ));
    }
    Ok(copied)
}

fn remove_staging_dir(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => eprintln!("mozart-daemon: cleanup staging {}: {err}", dir.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mozart-import-unit-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn slugify_ascii_normalizes_and_bounds_length() {
        assert_eq!(slugify_ascii("Frieren_40k"), "frieren-40k");
        assert_eq!(slugify_ascii("  My__Voice (v2)! "), "my-voice-v2");
        assert_eq!(slugify_ascii("---A---B---"), "a-b");
        assert_eq!(slugify_ascii("纯中文名称"), "");
        assert_eq!(slugify_ascii("角色_48k"), "48k");

        let long = "a".repeat(MODEL_ID_MAX_LEN + 20);
        let slug = slugify_ascii(&long);
        assert_eq!(slug.len(), MODEL_ID_MAX_LEN);
        assert!(validate_model_id(&slug).is_ok());
    }

    #[test]
    fn resolve_model_id_avoids_registry_and_disk_collisions() {
        let dir = temp_dir("slug-collision");
        let models_dir = dir.join("models");
        fs::create_dir_all(models_dir.join("frieren-40k")).unwrap();

        let mut cfg = Config::default();
        cfg.models.push(ConfigModelEntry {
            id: "frieren-40k-2".to_string(),
            model_type: "rvc".to_string(),
            path: models_dir.join("frieren-40k-2"),
        });

        // 显式重名必须拒绝覆盖。
        let dup = resolve_model_id(
            Some("frieren-40k".to_string()),
            Path::new("/tmp/Frieren_40k.zip"),
            &cfg,
            &models_dir,
        );
        assert_eq!(dup.unwrap_err().0, ctl::CODE_INVALID_ARGUMENT);

        // 省略 model_id 时自动顺延避开磁盘和注册表已有名称。
        let auto = resolve_model_id(
            None,
            Path::new("/tmp/Frieren_40k.zip"),
            &cfg,
            &models_dir,
        )
        .unwrap();
        assert_eq!(auto, "frieren-40k-3");
        assert!(validate_model_id(&auto).is_ok());

        // 纯中文文件名生成 voice-<YYYYMMDD>-<4位短码>。
        let fallback = resolve_model_id(
            None,
            Path::new("/tmp/芙莉莲.zip"),
            &cfg,
            &models_dir,
        )
        .unwrap();
        assert!(fallback.starts_with("voice-"), "got {fallback}");
        assert_eq!(fallback.len(), "voice-YYYYMMDD-xxxx".len());
        assert!(validate_model_id(&fallback).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_event_line_maps_only_build_stages_without_preflight_regression() {
        let inner = RefCell::new(ImportInner::new());
        {
            let mut st = inner.borrow_mut();
            st.state = ModelImportState::Running;
            st.stage = Some(ModelImportStage::Exporting);
            st.percent = 15;
        }
        let mut events = ParsedEvents::default();
        let on_stage = |stage: ModelImportStage, pct: u8| {
            inner.borrow_mut().apply_progress(stage, pct);
        };

        // 非 JSON 噪声与构建期重发的 preflight 5% 均须忽略，阶段与进度不得倒退。
        parse_event_line("not json warning", &mut events, &on_stage);
        parse_event_line(
            r#"{"event":"stage","stage":"preflight","percent":5,"detail":"check"}"#,
            &mut events,
            &on_stage,
        );
        assert_eq!(inner.borrow().stage, Some(ModelImportStage::Exporting));
        assert_eq!(inner.borrow().percent, 15);

        parse_event_line(
            r#"{"event":"stage","stage":"compiling_realtime","percent":60,"detail":"y"}"#,
            &mut events,
            &on_stage,
        );
        assert_eq!(
            inner.borrow().stage,
            Some(ModelImportStage::CompilingRealtime)
        );
        assert_eq!(inner.borrow().percent, 60);

        // apply_progress 统一夹取至 99%，100% 留给 Completed。
        parse_event_line(
            r#"{"event":"stage","stage":"compiling_file","percent":100,"detail":"z"}"#,
            &mut events,
            &on_stage,
        );
        assert_eq!(inner.borrow().stage, Some(ModelImportStage::CompilingFile));
        assert_eq!(inner.borrow().percent, 99);

        parse_event_line(
            r#"{"event":"done","model_id":"a","extracted_avatar":"/tmp/a.png"}"#,
            &mut events,
            &on_stage,
        );
        parse_event_line(
            r#"{"event":"error","code":"InvalidArgument","reason":"bad pth"}"#,
            &mut events,
            &on_stage,
        );
        assert_eq!(
            events.done,
            Some(DoneEvent {
                extracted_avatar: Some("/tmp/a.png".to_string())
            })
        );
        assert_eq!(
            events.error,
            Some(ErrorEvent {
                code: "InvalidArgument".to_string(),
                reason: "bad pth".to_string(),
            })
        );
    }

    #[test]
    fn ensure_same_filesystem_checks_device_match() {
        let dir = temp_dir("same-fs");
        let staging = dir.join("staging");
        let models = dir.join("models");
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&models).unwrap();
        assert!(ensure_same_filesystem(&staging, &models).is_ok());

        let err = ensure_same_device(1, 2).unwrap_err();
        assert_eq!(err.0, ctl::CODE_INVALID_ARGUMENT);
        assert!(err.1.contains("same filesystem"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_toolchain_reports_disabled_and_missing_paths() {
        let dir = temp_dir("probe");
        let cfg_file = dir.join("mozart.toml");
        fs::write(&cfg_file, "").unwrap();
        let models_dir = dir.join("models");
        fs::create_dir_all(&models_dir).unwrap();
        let tools_dir = dir.join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        fs::write(tools_dir.join("import_model.py"), "#!/usr/bin/env python3\n").unwrap();
        let rvc_source = dir.join("rvc");
        fs::create_dir_all(&rvc_source).unwrap();
        let py = dir.join("python");
        fs::write(&py, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&py, fs::Permissions::from_mode(0o755)).unwrap();
        let trt = dir.join("trtexec");
        fs::write(&trt, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&trt, fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.rvc.models_dir = models_dir.to_string_lossy().into_owned();
        cfg.model_import = Some(ModelImportConfig {
            enabled: false,
            python_bin: py.clone(),
            tools_dir: tools_dir.clone(),
            rvc_source: rvc_source.clone(),
            trtexec: Some(trt.clone()),
            ..ModelImportConfig::default()
        });
        assert_eq!(
            probe_toolchain(&cfg, Some(&cfg_file)).err().as_deref(),
            Some("model import is disabled by config")
        );

        cfg.model_import.as_mut().unwrap().enabled = true;
        assert!(probe_toolchain(&cfg, Some(&cfg_file)).is_ok());

        // 缺少 config_path 时不可用。
        assert!(probe_toolchain(&cfg, None).is_err());

        // 缺少 import_model.py 时不可用。
        fs::remove_file(tools_dir.join("import_model.py")).unwrap();
        assert!(probe_toolchain(&cfg, Some(&cfg_file)).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn available_disk_bytes_reports_positive_on_temp_dir() {
        let dir = temp_dir("disk");
        let bytes = available_disk_bytes(&dir).unwrap();
        assert!(bytes > 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_live_member_of_pgid_ignores_zombies_and_handles_parens_in_comm() {
        assert!(is_live_member_of_pgid("42 (python3 (sub)) S 1 40 40 0", 40));
        assert!(!is_live_member_of_pgid("42 (python3) Z 1 40 40 0", 40));
        assert!(!is_live_member_of_pgid("42 (python3) X 1 40 40 0", 40));
        assert!(!is_live_member_of_pgid("42 (python3) S 1 99 99 0", 40));
    }

    #[test]
    fn initial_import_progress_matches_service_activity() {
        assert_eq!(
            initial_import_progress(true),
            (ModelImportStage::StoppingServices, 10)
        );
        assert_eq!(
            initial_import_progress(false),
            (ModelImportStage::Exporting, 15)
        );
    }

    #[test]
    fn trtexec_errors_never_expose_host_paths() {
        let explicit_err = resolve_trtexec(Some(Path::new("/nonexistent/bin/trtexec"))).unwrap_err();
        assert!(!explicit_err.contains('/'), "{explicit_err}");
        assert!(
            !TRTEXEC_NOT_FOUND_REASON.contains('/'),
            "{TRTEXEC_NOT_FOUND_REASON}"
        );
        assert!(
            !TRTEXEC_NOT_FOUND_REASON.contains(STANDARD_TRTEXEC_PATH),
            "{TRTEXEC_NOT_FOUND_REASON}"
        );
    }
}
