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
use crate::services::{self, Services};
use crate::state::{lock_state, State};
use crate::state_file::BridgeRestore;
use mozart_core::config::{
    append_model_entry, model_import_history_path, Config, ModelEntry as ConfigModelEntry,
    ModelImportConfig, MODEL_IMPORT_POST_RELOAD_READY_TIMEOUT_MIN_MS,
};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    sanitize_diagnostic_paths, Activity, ModelEntry, ModelImportBatchItemResult,
    ModelImportBatchSubmitData, ModelImportBatchSubmitRequest, ModelImportCancelData,
    ModelImportCancelRequest, ModelImportFailureClass, ModelImportHistoryData,
    ModelImportHistoryRecord, ModelImportStage, ModelImportState, ModelImportStatus,
    ModelImportSubmitData, ModelImportSubmitRequest, ModelMetaInput, ModelMetaSetRequest,
    ProcessState, SculptorParamsInput, MODEL_IMPORT_HISTORY_DEFAULT_LIMIT,
    MODEL_IMPORT_HISTORY_MAX_RECORDS,
};
use mozart_core::model_meta::{
    validate_model_id, ModelMetaInfo, VoiceHint, MODEL_ID_MAX_LEN, MODEL_SOURCE_MAX_CHARS,
};
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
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
const HISTORY_DEGRADED_PREFIX: &str = "model import history:";
const LOG_TAIL_MAX_LINES: usize = 20;
const LOG_TAIL_MAX_BYTES: usize = 2048;
const LOG_TAIL_READ_WINDOW_BYTES: u64 = 16 * 1024;
const ITEM_ID_MAX_LEN: usize = 128;
/// 合法文件链编译档位集合（对应 `tools/model/file_chain_tiers.json`，SPEC-12 / SPEC-14）。
pub const VALID_IMPORT_TIERS: [&str; 4] = ["compact", "balanced", "large", "max"];
/// 单次顺次批编译队列上限（SPEC-14）。
pub const MAX_BATCH_IMPORT_ITEMS: usize = 16;
const MAX_STAGING_MANIFEST_BYTES: u64 = 256 * 1024;
const STAGING_AVATAR_EXTS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

/// 活跃导入期间拒收业务控制命令的统一提示（单一来源）。
pub(crate) const IMPORT_IN_PROGRESS_REASON: &str = "model import is in progress";

pub struct ModelImportManager {
    config: SharedConfig,
    config_path: Option<PathBuf>,
    history_path: PathBuf,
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
    failure_class: Option<ModelImportFailureClass>,
    batch_id: Option<String>,
    batch_index: Option<u32>,
    batch_total: Option<u32>,
    batch_results: Vec<ModelImportBatchItemResult>,
    history: Vec<ModelImportHistoryRecord>,
    cancel_requested: bool,
    worker_thread: Option<JoinHandle<()>>,
}

impl ImportInner {
    fn new(history: Vec<ModelImportHistoryRecord>) -> Self {
        Self {
            preflight_in_progress: false,
            state: ModelImportState::Idle,
            job_id: None,
            model_id: None,
            display_name: None,
            stage: None,
            percent: 0,
            error: None,
            failure_class: None,
            batch_id: None,
            batch_index: None,
            batch_total: None,
            batch_results: Vec::new(),
            history,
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

struct PreparedItem {
    job_id: String,
    model_id: String,
    display_name: String,
    item_id: Option<String>,
    source_copy: PathBuf,
    index_copy: Option<PathBuf>,
    avatar_copy: Option<PathBuf>,
    meta: Option<ModelMetaInput>,
    voice_hint: Option<VoiceHint>,
    sculptor_json_data: Option<String>,
    tier: Option<String>,
    staging_job_dir: PathBuf,
    staging_out: PathBuf,
    staging_work: PathBuf,
}

struct BuildBatch {
    batch_id: Option<String>,
    items: Vec<PreparedItem>,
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

/// 兜底守卫：即便工作线程意外 panic，也释放活跃占位并清理全部暂存目录。
struct WorkerFinishGuard<'a> {
    manager: &'a ModelImportManager,
    staging_dirs: Vec<PathBuf>,
    finished: bool,
}

impl WorkerFinishGuard<'_> {
    fn cleanup_all_now(&mut self) {
        for dir in self.staging_dirs.drain(..) {
            remove_staging_dir(&dir);
        }
    }
}

impl Drop for WorkerFinishGuard<'_> {
    fn drop(&mut self) {
        self.cleanup_all_now();
        if !self.finished {
            let _transition = self.manager.services.transition();
            lock_state(&self.manager.state).set_model_import_active(false);
            let mut inner = self.manager.lock_inner();
            if inner.is_active() {
                inner.state = ModelImportState::Failed;
                inner.error = Some("model import worker terminated unexpectedly".to_string());
                inner.failure_class = Some(ModelImportFailureClass::ResourceOrTimeout);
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
        let history_path = model_import_history_path();
        let initial_history = match load_import_history(&history_path) {
            Ok(records) => records,
            Err(err) => {
                eprintln!(
                    "mozart-daemon: load model import history {}: {err}",
                    history_path.display()
                );
                lock_state(&state).push_degraded(format!(
                    "{HISTORY_DEGRADED_PREFIX} failed to load persisted history: {err}"
                ));
                Vec::new()
            }
        };
        Self {
            config,
            config_path,
            history_path,
            state,
            services,
            file,
            bridge_restore,
            toml_lock,
            meta_lock,
            running,
            services_active,
            inner: Mutex::new(ImportInner::new(initial_history)),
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

    /// `DAEMON_MODEL_IMPORT_HISTORY`（`0x0131`）：按时间倒序返回最近 `limit` 条终态导入历史。
    pub fn history(&self, limit: Option<u32>) -> Result<ModelImportHistoryData, (String, String)> {
        let count = match limit {
            None => MODEL_IMPORT_HISTORY_DEFAULT_LIMIT as usize,
            Some(n) if n >= 1 && (n as usize) <= MODEL_IMPORT_HISTORY_MAX_RECORDS => n as usize,
            Some(_) => {
                return Err((
                    ctl::CODE_INVALID_ARGUMENT.to_string(),
                    format!("limit must be within 1..={MODEL_IMPORT_HISTORY_MAX_RECORDS}"),
                ));
            }
        };
        let inner = self.lock_inner();
        let records = inner.history.iter().take(count).cloned().collect();
        Ok(ModelImportHistoryData { records })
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
            failure_class: inner.failure_class,
            max_upload_bytes: effective.max_upload_bytes,
            batch_id: inner.batch_id.clone(),
            batch_index: inner.batch_index,
            batch_total: inner.batch_total,
            batch_results: inner.batch_results.clone(),
        }
    }

    /// `DAEMON_MODEL_IMPORT_SUBMIT`（`0x0128`）：停服前全量校验 + `--check-only` 预检，
    /// 全部通过后才在 `transition` 锁内占位并拉起后台导入工作线程。
    pub fn submit(
        self: &Arc<Self>,
        request: ModelImportSubmitRequest,
    ) -> Result<ModelImportSubmitData, (String, String)> {
        if !request.confirm_stop_services {
            return Err((
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                "confirm_stop_services must be true to start model import".to_string(),
            ));
        }
        let tier = validate_tier(request.tier.as_deref())?;
        validate_optional_sculptor_params(request.sculptor_params)?;

        let config = self.config.snapshot();
        let toolchain = probe_toolchain(&config, self.config_path.as_deref())
            .map_err(|reason| (ctl::CODE_NOT_READY.to_string(), reason))?;
        let preflight_guard = PreflightGuard::acquire(self)?;
        self.check_disk_and_staging_root(&toolchain)?;

        let log_path = config.log_dir().join(IMPORT_LOG_FILE);
        let mut reserved_ids = HashSet::new();
        let prepared = self.prepare_and_preflight_item(
            request,
            tier,
            &config,
            &toolchain,
            &log_path,
            &mut reserved_ids,
        )?;
        let jobs = self.launch_batch(None, vec![prepared], &toolchain, log_path, preflight_guard)?;
        Ok(jobs.into_iter().next().expect("single submit produces one job"))
    }

    /// `DAEMON_MODEL_IMPORT_BATCH_SUBMIT`（`0x0130`）：单次停服顺序批编译队列（SPEC-14）。
    /// 停服前完成整批校验与 `--check-only` 预检（任一不合法即当场拒绝、绝不停服），
    /// 通过后停服一次、按序编译与原子发布，整批结束后按原状恢复一次业务服务。
    pub fn submit_batch(
        self: &Arc<Self>,
        request: ModelImportBatchSubmitRequest,
    ) -> Result<ModelImportBatchSubmitData, (String, String)> {
        if !request.confirm_stop_services {
            return Err((
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                "confirm_stop_services must be true to start batch model import".to_string(),
            ));
        }
        if request.items.is_empty() {
            return Err((
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                "batch items must not be empty".to_string(),
            ));
        }
        if request.items.len() > MAX_BATCH_IMPORT_ITEMS {
            return Err((
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                format!("batch item count exceeds limit ({MAX_BATCH_IMPORT_ITEMS})"),
            ));
        }

        // 快速入口校验：检查每项 tier 与批内显式重复 model_id，避免无效请求触碰磁盘或预检子进程。
        let mut validated_tiers = Vec::with_capacity(request.items.len());
        let mut explicit_ids = HashSet::new();
        for item in &request.items {
            validated_tiers.push(validate_tier(item.tier.as_deref())?);
            validate_optional_sculptor_params(item.sculptor_params)?;
            if let Some(id) = item.model_id.as_deref() {
                if !explicit_ids.insert(id) {
                    return Err((
                        ctl::CODE_INVALID_ARGUMENT.to_string(),
                        format!("duplicate model_id '{id}' in batch"),
                    ));
                }
            }
        }

        let config = self.config.snapshot();
        let toolchain = probe_toolchain(&config, self.config_path.as_deref())
            .map_err(|reason| (ctl::CODE_NOT_READY.to_string(), reason))?;
        let preflight_guard = PreflightGuard::acquire(self)?;
        self.check_disk_and_staging_root(&toolchain)?;

        let log_path = config.log_dir().join(IMPORT_LOG_FILE);
        let mut reserved_ids = HashSet::new();
        let mut prepared = Vec::with_capacity(request.items.len());
        for (item, tier) in request.items.into_iter().zip(validated_tiers) {
            prepared.push(self.prepare_and_preflight_item(
                item,
                tier,
                &config,
                &toolchain,
                &log_path,
                &mut reserved_ids,
            )?);
        }

        let batch_id = next_import_batch_id();
        let jobs = self.launch_batch(
            Some(batch_id.clone()),
            prepared,
            &toolchain,
            log_path,
            preflight_guard,
        )?;
        Ok(ModelImportBatchSubmitData { batch_id, jobs })
    }

    fn check_disk_and_staging_root(
        &self,
        toolchain: &ResolvedToolchain,
    ) -> Result<(), (String, String)> {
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
        ensure_staging_root(&toolchain.staging_root)?;
        ensure_same_filesystem(&toolchain.staging_root, &toolchain.models_dir)?;
        Ok(())
    }

    fn prepare_and_preflight_item(
        &self,
        request: ModelImportSubmitRequest,
        tier: Option<String>,
        config: &Config,
        toolchain: &ResolvedToolchain,
        log_path: &Path,
        reserved_ids: &mut HashSet<String>,
    ) -> Result<(PreparedItem, StagingCleanup), (String, String)> {
        let finder_staging_dir = config.effective_finder().staging_dir;
        let explicit_item_id = validate_optional_item_id(request.item_id.as_deref())?;
        let resolved = resolve_and_validate_import_sources(&request, &finder_staging_dir)?;
        let item_id = explicit_item_id.or(resolved.item_id);

        let mut display_name_override = None;
        let mut voice_hint = None;
        if let Some(meta_input) = &resolved.meta {
            let mut probe = ModelMetaInfo::new_empty();
            meta_input
                .apply_to(&mut probe)
                .map_err(|reason| (ctl::CODE_INVALID_ARGUMENT.to_string(), reason))?;
            display_name_override = probe.display_name;
            voice_hint = probe.voice_hint;
        }
        let sculptor_json_data = request
            .sculptor_params
            .map(|params| {
                serde_json::to_string(&params).map_err(|err| {
                    (
                        ctl::CODE_INTERNAL.to_string(),
                        format!("serialize sculptor_params: {err}"),
                    )
                })
            })
            .transpose()?;

        let source_ext = validate_source_extension(&resolved.source_path)?;
        if let Some(raw_index) = &resolved.index_path {
            validate_index_extension(raw_index)?;
        }
        let prepared_avatar = match &resolved.avatar_path {
            Some(raw_avatar) => Some(
                model_meta::read_and_validate_avatar(raw_avatar)
                    .map_err(MetaError::into_rejection)?,
            ),
            None => None,
        };

        let model_id = resolve_model_id_with_reserved(
            request.model_id,
            Path::new(&resolved.source_path),
            config,
            &toolchain.models_dir,
            reserved_ids,
        )?;
        reserved_ids.insert(model_id.clone());
        let display_name = display_name_override.unwrap_or_else(|| model_id.clone());

        let job_id = next_import_job_id();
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
        let staging_cleanup = StagingCleanup::new(staging_job_dir.clone());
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
            &resolved.source_path,
            &source_copy,
            "source",
            remaining_upload,
            toolchain.cfg.max_upload_bytes,
        )?;
        remaining_upload -= source_bytes;

        let index_copy = if let Some(raw_index) = &resolved.index_path {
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
        append_sculptor_cli_args(
            &mut check_cmd,
            sculptor_json_data.as_deref(),
            voice_hint,
            None,
            None,
        );

        let preflight_timeout = Duration::from_millis(
            toolchain
                .cfg
                .timeout_ms
                .min(ctl::MODEL_IMPORT_PREFLIGHT_TIMEOUT_MS),
        );
        match self.run_import_subprocess(
            check_cmd,
            preflight_timeout,
            log_path,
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

        let item = PreparedItem {
            job_id,
            model_id,
            display_name,
            item_id,
            source_copy,
            index_copy,
            avatar_copy,
            meta: resolved.meta,
            voice_hint,
            sculptor_json_data,
            tier,
            staging_job_dir,
            staging_out,
            staging_work,
        };
        Ok((item, staging_cleanup))
    }

    fn launch_batch(
        self: &Arc<Self>,
        batch_id: Option<String>,
        prepared: Vec<(PreparedItem, StagingCleanup)>,
        toolchain: &ResolvedToolchain,
        log_path: PathBuf,
        mut preflight_guard: PreflightGuard<'_>,
    ) -> Result<Vec<ModelImportSubmitData>, (String, String)> {
        let (items, mut cleanups): (Vec<PreparedItem>, Vec<StagingCleanup>) =
            prepared.into_iter().unzip();
        let jobs_summary: Vec<ModelImportSubmitData> = items
            .iter()
            .map(|item| ModelImportSubmitData {
                job_id: item.job_id.clone(),
                model_id: item.model_id.clone(),
                state: ModelImportState::Running,
            })
            .collect();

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
            for item in &items {
                if !check_target_free(&latest_cfg, &toolchain.models_dir, &item.model_id)? {
                    return Err((
                        ctl::CODE_INVALID_ARGUMENT.to_string(),
                        format!("model_id '{}' already exists", item.model_id),
                    ));
                }
            }

            let was_services_active = self.services_active.load(Ordering::Acquire);
            let (initial_stage, initial_percent) = initial_import_progress(was_services_active);
            let total = items.len() as u32;
            let batch_meta = batch_id.as_ref().map(|id| (id.clone(), 1u32, total));
            let initial_job_id = items[0].job_id.clone();
            let initial_model_id = items[0].model_id.clone();
            let initial_display_name = items[0].display_name.clone();

            let batch = BuildBatch {
                batch_id,
                items,
                models_dir: toolchain.models_dir.clone(),
                config_path: toolchain.config_path.clone(),
                python_bin: toolchain.cfg.python_bin.clone(),
                script_path: toolchain.script_path.clone(),
                rvc_source: toolchain.cfg.rvc_source.clone(),
                trtexec: toolchain.trtexec.clone(),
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
                inner.job_id = Some(initial_job_id);
                inner.model_id = Some(initial_model_id);
                inner.display_name = Some(initial_display_name);
                inner.stage = Some(initial_stage);
                inner.percent = initial_percent;
                inner.error = None;
                inner.failure_class = None;
                match batch_meta {
                    Some((id, index, total)) => {
                        inner.batch_id = Some(id);
                        inner.batch_index = Some(index);
                        inner.batch_total = Some(total);
                    }
                    None => {
                        inner.batch_id = None;
                        inner.batch_index = None;
                        inner.batch_total = None;
                    }
                }
                inner.batch_results.clear();
                inner.cancel_requested = false;
            }
            lock_state(&self.state).set_model_import_active(true);

            let manager = Arc::clone(self);
            let handle = match thread::Builder::new()
                .name("mozart-model-import".to_string())
                .spawn(move || manager.run_worker(batch))
            {
                Ok(handle) => handle,
                Err(err) => {
                    lock_state(&self.state).set_model_import_active(false);
                    let mut inner = self.lock_inner();
                    inner.state = ModelImportState::Failed;
                    inner.error = Some(format!("spawn model import worker: {err}"));
                    inner.failure_class = Some(ModelImportFailureClass::ResourceOrTimeout);
                    inner.cancel_requested = false;
                    return Err((
                        ctl::CODE_INTERNAL.to_string(),
                        format!("spawn model import worker: {err}"),
                    ));
                }
            };

            for cleanup in &mut cleanups {
                cleanup.disarm();
            }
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

        Ok(jobs_summary)
    }

    /// `DAEMON_MODEL_IMPORT_CANCEL`（`0x012A`）：校验可选 `job_id`（支持当前 `job_id` 或 `batch_id`）并触发进程组终止。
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
        let active_batch_id = inner.batch_id.clone();
        if let Some(req_id) = request.job_id.as_deref() {
            let matches_job = req_id == active_id;
            let matches_batch = active_batch_id.as_deref() == Some(req_id);
            if !matches_job && !matches_batch {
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

    fn run_worker(self: Arc<Self>, batch: BuildBatch) {
        let mut guard = WorkerFinishGuard {
            manager: &self,
            staging_dirs: batch
                .items
                .iter()
                .map(|item| item.staging_job_dir.clone())
                .collect(),
            finished: false,
        };

        let mut execution = self.execute_pipeline(&batch);

        // 无论成功、失败或取消，先彻底删除全部暂存目录，再按导入前原状恢复一次业务服务。
        guard.cleanup_all_now();
        let published_models: Vec<String> = execution
            .items
            .iter()
            .filter(|item| item.published)
            .map(|item| item.record.model_id.clone())
            .collect();

        let restore_result = if batch.was_services_active && self.running.load(Ordering::Acquire) {
            self.restore_services(
                matches!(execution.outcome, PipelineOutcome::Completed),
                &published_models,
            )
        } else {
            Ok(())
        };

        let mut restore_failed_batch: Option<(HashSet<String>, String)> = None;
        match restore_result {
            Ok(()) => {
                if batch.was_services_active && self.running.load(Ordering::Acquire) {
                    let verified_at = now_unix_ms();
                    for item in &mut execution.items {
                        if item.published {
                            item.record.stage = ModelImportStage::RestoringServices;
                            item.record.finished_unix_ms = verified_at;
                        }
                    }
                }
            }
            Err(RestoreError::ReadyTimeout { reason }) => {
                if !published_models.is_empty() {
                    let failed_set: HashSet<String> = published_models.iter().cloned().collect();
                    let sanitized = sanitize_diagnostic_paths(&reason);
                    let failed_at = now_unix_ms();
                    for item in &mut execution.items {
                        if item.published {
                            item.record.state = ModelImportState::Failed;
                            item.record.stage = ModelImportStage::RestoringServices;
                            item.record.failure_class =
                                Some(ModelImportFailureClass::ResourceOrTimeout);
                            item.record.error = Some(sanitized.clone());
                            item.record.finished_unix_ms = failed_at;
                        }
                    }
                    if matches!(execution.outcome, PipelineOutcome::Completed) {
                        execution.outcome = PipelineOutcome::Failed(
                            reason.clone(),
                            ModelImportFailureClass::ResourceOrTimeout,
                        );
                    }
                    restore_failed_batch = Some((failed_set, reason));
                }
            }
            Err(RestoreError::ModelsMissing {
                reason,
                missing_models,
            }) => {
                let missing_set: HashSet<String> = missing_models.into_iter().collect();
                let sanitized = sanitize_diagnostic_paths(&reason);
                let failed_at = now_unix_ms();
                for item in &mut execution.items {
                    if item.published && missing_set.contains(&item.record.model_id) {
                        item.record.state = ModelImportState::Failed;
                        item.record.stage = ModelImportStage::RestoringServices;
                        item.record.failure_class =
                            Some(ModelImportFailureClass::ResourceOrTimeout);
                        item.record.error = Some(sanitized.clone());
                        item.record.finished_unix_ms = failed_at;
                    }
                }
                if matches!(execution.outcome, PipelineOutcome::Completed) {
                    execution.outcome = PipelineOutcome::Failed(
                        reason.clone(),
                        ModelImportFailureClass::ResourceOrTimeout,
                    );
                }
                restore_failed_batch = Some((missing_set, reason));
            }
        }

        // 先在仍占活跃态时更新历史并落盘（锁外 I/O），确保客户端一旦看到终态，
        // 历史查询与磁盘文件均已同步完成，避免终态后的关停/重启竞态。
        let new_records: Vec<ModelImportHistoryRecord> = execution
            .items
            .into_iter()
            .map(|item| item.record)
            .rev()
            .collect();
        if !new_records.is_empty() {
            let history_snapshot = {
                let mut inner = self.lock_inner();
                let mut updated = new_records;
                updated.append(&mut inner.history);
                updated.truncate(MODEL_IMPORT_HISTORY_MAX_RECORDS);
                inner.history = updated;
                inner.history.clone()
            };
            self.persist_history(&history_snapshot);
        }

        {
            let _transition = self.services.transition();
            lock_state(&self.state).set_model_import_active(false);
            let mut inner = self.lock_inner();
            if let Some((failed_models, failed_reason)) = restore_failed_batch {
                for item in &mut inner.batch_results {
                    if failed_models.contains(&item.model_id) {
                        item.state = ModelImportState::Failed;
                        item.error = Some(failed_reason.clone());
                        item.failure_class = Some(ModelImportFailureClass::ResourceOrTimeout);
                    }
                }
            }
            match execution.outcome {
                PipelineOutcome::Completed => {
                    inner.state = ModelImportState::Completed;
                    inner.stage = None;
                    inner.percent = 100;
                    inner.error = None;
                    inner.failure_class = None;
                }
                PipelineOutcome::Cancelled => {
                    inner.state = ModelImportState::Cancelled;
                    inner.error = None;
                    inner.failure_class = None;
                }
                PipelineOutcome::Failed(reason, failure_class) => {
                    inner.state = ModelImportState::Failed;
                    inner.error = Some(reason);
                    inner.failure_class = Some(failure_class);
                }
            }
            inner.cancel_requested = false;
        }
        guard.finished = true;
        self.cancel_cv.notify_all();
    }

    fn persist_history(&self, records: &[ModelImportHistoryRecord]) {
        let data = ModelImportHistoryData {
            records: records.to_vec(),
        };
        match save_import_history(&self.history_path, &data) {
            Ok(()) => {
                lock_state(&self.state).clear_degraded_prefix(HISTORY_DEGRADED_PREFIX);
            }
            Err(err) => {
                eprintln!(
                    "mozart-daemon: persist model import history {}: {err}",
                    self.history_path.display()
                );
                lock_state(&self.state).push_degraded(format!(
                    "{HISTORY_DEGRADED_PREFIX} failed to persist history: {err}"
                ));
            }
        }
    }

    fn execute_pipeline(self: &Arc<Self>, batch: &BuildBatch) -> PipelineExecution {
        let is_batch = batch.batch_id.is_some();
        let total = batch.items.len();
        let batch_started_ms = now_unix_ms();
        let mut item_records: Vec<ExecutedItemRecord> = Vec::with_capacity(total);
        let initial_stage = if batch.was_services_active {
            ModelImportStage::StoppingServices
        } else {
            ModelImportStage::Exporting
        };

        // 步骤 A：若导入前业务服务处于运行态，仅停重型推理/音频业务服务释放 8 GB GPU/内存，
        // 保持 mozart-finder 与 web-adapter 在线，整批只停一次。
        if self.is_cancelled_or_stopping() {
            if is_batch {
                self.record_remaining_cancelled(&batch.items);
            }
            push_cancelled_history_items(
                &mut item_records,
                batch.batch_id.as_deref(),
                &batch.items,
                initial_stage,
                batch_started_ms,
                now_unix_ms(),
            );
            return PipelineExecution {
                outcome: PipelineOutcome::Cancelled,
                items: item_records,
            };
        }

        if batch.was_services_active {
            let stop_pct = if is_batch { 5 } else { 10 };
            self.update_progress(ModelImportStage::StoppingServices, stop_pct);
            let stop_result = {
                let _transition = self.services.transition();
                stop_business_services_locked(
                    &self.state,
                    &self.bridge_restore,
                    &self.services_active,
                )
            };
            if let Err((_, reason)) = stop_result {
                let err_reason = format!("stop business services failed: {reason}");
                let sanitized = sanitize_diagnostic_paths(&err_reason);
                let finished_ms = now_unix_ms();
                for item in &batch.items {
                    item_records.push(ExecutedItemRecord {
                        record: ModelImportHistoryRecord {
                            job_id: item.job_id.clone(),
                            batch_id: batch.batch_id.clone(),
                            model_id: item.model_id.clone(),
                            display_name: Some(item.display_name.clone()),
                            item_id: item.item_id.clone(),
                            state: ModelImportState::Failed,
                            stage: ModelImportStage::StoppingServices,
                            failure_class: Some(ModelImportFailureClass::ResourceOrTimeout),
                            error: Some(sanitized.clone()),
                            log_tail: None,
                            started_unix_ms: batch_started_ms,
                            finished_unix_ms: finished_ms,
                        },
                        published: false,
                    });
                }
                return PipelineExecution {
                    outcome: PipelineOutcome::Failed(
                        err_reason,
                        ModelImportFailureClass::ResourceOrTimeout,
                    ),
                    items: item_records,
                };
            }
        }

        if self.is_cancelled_or_stopping() {
            if is_batch {
                self.record_remaining_cancelled(&batch.items);
            }
            push_cancelled_history_items(
                &mut item_records,
                batch.batch_id.as_deref(),
                &batch.items,
                initial_stage,
                batch_started_ms,
                now_unix_ms(),
            );
            return PipelineExecution {
                outcome: PipelineOutcome::Cancelled,
                items: item_records,
            };
        }

        // 步骤 B：按序编译、原子发布与写回 [[models]]；批模式单项失败记录归因并清理其暂存后继续剩余条目。
        let mut first_failure: Option<(String, String, ModelImportFailureClass)> = None;
        let mut failed_count: usize = 0;

        for (idx, item) in batch.items.iter().enumerate() {
            if self.is_cancelled_or_stopping() {
                let cancelled_at = now_unix_ms();
                if is_batch {
                    self.record_remaining_cancelled(&batch.items[idx..]);
                }
                push_cancelled_history_items(
                    &mut item_records,
                    batch.batch_id.as_deref(),
                    &batch.items[idx..],
                    ModelImportStage::Exporting,
                    cancelled_at,
                    cancelled_at,
                );
                return PipelineExecution {
                    outcome: PipelineOutcome::Cancelled,
                    items: item_records,
                };
            }

            let item_started_ms = now_unix_ms();
            let item_log_offset = file_len(&batch.log_path);
            let item_stage = Arc::new(AtomicU8::new(stage_to_u8(ModelImportStage::Exporting)));

            {
                let mut inner = self.lock_inner();
                inner.job_id = Some(item.job_id.clone());
                inner.model_id = Some(item.model_id.clone());
                inner.display_name = Some(item.display_name.clone());
                if is_batch {
                    inner.batch_index = Some((idx + 1) as u32);
                }
                inner.apply_progress(
                    ModelImportStage::Exporting,
                    map_item_progress(is_batch, idx, total, 15),
                );
            }

            let item_outcome =
                self.execute_single_item(batch, item, is_batch, idx, total, &item_stage);
            let item_finished_ms = now_unix_ms();
            let final_stage = stage_from_u8(item_stage.load(Ordering::Relaxed));
            // 单项结束后立即清理其暂存目录，防止多模型批编译期间暂存累积占满磁盘。
            remove_staging_dir(&item.staging_job_dir);

            match item_outcome {
                PipelineOutcome::Completed => {
                    item_records.push(ExecutedItemRecord {
                        record: ModelImportHistoryRecord {
                            job_id: item.job_id.clone(),
                            batch_id: batch.batch_id.clone(),
                            model_id: item.model_id.clone(),
                            display_name: Some(item.display_name.clone()),
                            item_id: item.item_id.clone(),
                            state: ModelImportState::Completed,
                            stage: final_stage,
                            failure_class: None,
                            error: None,
                            log_tail: None,
                            started_unix_ms: item_started_ms,
                            finished_unix_ms: item_finished_ms,
                        },
                        published: true,
                    });
                    if is_batch {
                        self.lock_inner().batch_results.push(ModelImportBatchItemResult {
                            model_id: item.model_id.clone(),
                            display_name: Some(item.display_name.clone()),
                            state: ModelImportState::Completed,
                            error: None,
                            failure_class: None,
                        });
                    }
                }
                PipelineOutcome::Cancelled => {
                    let log_tail = capture_sanitized_log_tail(&batch.log_path, item_log_offset);
                    item_records.push(ExecutedItemRecord {
                        record: ModelImportHistoryRecord {
                            job_id: item.job_id.clone(),
                            batch_id: batch.batch_id.clone(),
                            model_id: item.model_id.clone(),
                            display_name: Some(item.display_name.clone()),
                            item_id: item.item_id.clone(),
                            state: ModelImportState::Cancelled,
                            stage: final_stage,
                            failure_class: None,
                            error: None,
                            log_tail,
                            started_unix_ms: item_started_ms,
                            finished_unix_ms: item_finished_ms,
                        },
                        published: false,
                    });
                    if idx + 1 < total {
                        push_cancelled_history_items(
                            &mut item_records,
                            batch.batch_id.as_deref(),
                            &batch.items[idx + 1..],
                            ModelImportStage::Exporting,
                            item_finished_ms,
                            item_finished_ms,
                        );
                    }
                    if is_batch {
                        self.record_remaining_cancelled(&batch.items[idx..]);
                    }
                    return PipelineExecution {
                        outcome: PipelineOutcome::Cancelled,
                        items: item_records,
                    };
                }
                PipelineOutcome::Failed(reason, failure_class) => {
                    let log_tail = capture_sanitized_log_tail(&batch.log_path, item_log_offset);
                    item_records.push(ExecutedItemRecord {
                        record: ModelImportHistoryRecord {
                            job_id: item.job_id.clone(),
                            batch_id: batch.batch_id.clone(),
                            model_id: item.model_id.clone(),
                            display_name: Some(item.display_name.clone()),
                            item_id: item.item_id.clone(),
                            state: ModelImportState::Failed,
                            stage: final_stage,
                            failure_class: Some(failure_class),
                            error: Some(sanitize_diagnostic_paths(&reason)),
                            log_tail,
                            started_unix_ms: item_started_ms,
                            finished_unix_ms: item_finished_ms,
                        },
                        published: false,
                    });
                    if !is_batch {
                        return PipelineExecution {
                            outcome: PipelineOutcome::Failed(reason, failure_class),
                            items: item_records,
                        };
                    }
                    failed_count += 1;
                    if first_failure.is_none() {
                        first_failure = Some((item.model_id.clone(), reason.clone(), failure_class));
                    }
                    self.lock_inner().batch_results.push(ModelImportBatchItemResult {
                        model_id: item.model_id.clone(),
                        display_name: Some(item.display_name.clone()),
                        state: ModelImportState::Failed,
                        error: Some(reason),
                        failure_class: Some(failure_class),
                    });
                }
            }
        }

        if let Some((model_id, reason, failure_class)) = first_failure {
            let summary = if failed_count == 1 && total == 1 {
                reason
            } else if failed_count == 1 {
                format!("1 of {total} models failed ({model_id}: {reason})")
            } else {
                format!("{failed_count} of {total} models failed (first: {model_id}: {reason})")
            };
            return PipelineExecution {
                outcome: PipelineOutcome::Failed(summary, failure_class),
                items: item_records,
            };
        }

        PipelineExecution {
            outcome: PipelineOutcome::Completed,
            items: item_records,
        }
    }

    fn record_remaining_cancelled(&self, items: &[PreparedItem]) {
        let mut inner = self.lock_inner();
        for item in items {
            inner.batch_results.push(ModelImportBatchItemResult {
                model_id: item.model_id.clone(),
                display_name: Some(item.display_name.clone()),
                state: ModelImportState::Cancelled,
                error: None,
                failure_class: None,
            });
        }
    }

    fn execute_single_item(
        self: &Arc<Self>,
        batch: &BuildBatch,
        item: &PreparedItem,
        is_batch: bool,
        item_idx: usize,
        batch_total: usize,
        item_stage: &Arc<AtomicU8>,
    ) -> PipelineOutcome {
        let mut build_cmd = Command::new(&batch.python_bin);
        build_cmd
            .arg(&batch.script_path)
            .arg("--source")
            .arg(&item.source_copy)
            .arg("--model-id")
            .arg(&item.model_id)
            .arg("--output-dir")
            .arg(&item.staging_out)
            .arg("--work-dir")
            .arg(&item.staging_work)
            .arg("--rvc-source")
            .arg(&batch.rvc_source)
            .arg("--max-extract-bytes")
            .arg(batch.max_extract_bytes.to_string());
        if let Some(index) = &item.index_copy {
            build_cmd.arg("--index").arg(index);
        }
        build_cmd.arg("--trtexec").arg(&batch.trtexec);
        if let Some(tier) = &item.tier {
            build_cmd.arg("--tier").arg(tier);
        }
        let final_dir = batch.models_dir.join(&item.model_id);
        append_sculptor_cli_args(
            &mut build_cmd,
            item.sculptor_json_data.as_deref(),
            item.voice_hint,
            Some(&batch.models_dir),
            Some(&final_dir),
        );

        let progress_target = Arc::clone(self);
        let stage_target = Arc::clone(item_stage);
        let done_event = match self.run_import_subprocess(
            build_cmd,
            batch.timeout,
            &batch.log_path,
            move |stage, percent| {
                stage_target.store(stage_to_u8(stage), Ordering::Relaxed);
                progress_target.update_progress(
                    stage,
                    map_item_progress(is_batch, item_idx, batch_total, percent),
                );
            },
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
                    let norm_code = normalize_error_code(&err_ev.code, status);
                    let class = classify_failure(Some(&norm_code), &err_ev.reason);
                    return PipelineOutcome::Failed(err_ev.reason, class);
                }
                if !status.success() {
                    let reason = format!("model import build failed ({status})");
                    let code = if status.code() == Some(2) {
                        Some(ctl::CODE_INVALID_ARGUMENT)
                    } else {
                        Some(ctl::CODE_INFERENCE_FAILED)
                    };
                    let class = classify_failure(code, &reason);
                    return PipelineOutcome::Failed(reason, class);
                }
                match done {
                    Some(ev) => ev,
                    None => {
                        return PipelineOutcome::Failed(
                            "model import script exited without completion event".to_string(),
                            ModelImportFailureClass::ResourceOrTimeout,
                        );
                    }
                }
            }
            SubprocessOutcome::Cancelled => return PipelineOutcome::Cancelled,
            SubprocessOutcome::TimedOut => {
                return PipelineOutcome::Failed(
                    format!(
                        "model import build timed out after {} ms",
                        batch.timeout.as_millis()
                    ),
                    ModelImportFailureClass::ResourceOrTimeout,
                );
            }
            SubprocessOutcome::SpawnFailed(err) => {
                eprintln!("mozart-daemon: spawn model import build: {err}");
                let reason = format!("failed to start model import: {err}");
                let class = if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) {
                    ModelImportFailureClass::ToolchainUnavailable
                } else {
                    classify_failure(Some(ctl::CODE_INTERNAL), &reason)
                };
                return PipelineOutcome::Failed(reason, class);
            }
        };

        if self.is_cancelled_or_stopping() {
            return PipelineOutcome::Cancelled;
        }

        item_stage.store(stage_to_u8(ModelImportStage::Publishing), Ordering::Relaxed);
        self.update_progress(
            ModelImportStage::Publishing,
            map_item_progress(is_batch, item_idx, batch_total, 96),
        );
        if let Err(reason) =
            self.publish_staged_model(batch, item, done_event.extracted_avatar.as_deref())
        {
            return if self.is_cancelled_or_stopping() {
                PipelineOutcome::Cancelled
            } else {
                let class = classify_failure(None, &reason);
                PipelineOutcome::Failed(reason, class)
            };
        }

        PipelineOutcome::Completed
    }

    fn publish_staged_model(
        &self,
        batch: &BuildBatch,
        item: &PreparedItem,
        extracted_avatar: Option<&str>,
    ) -> Result<(), String> {
        if !item.staging_out.is_dir() || !item.staging_out.join("config.json").is_file() {
            return Err("staged model directory is incomplete (missing config.json)".to_string());
        }

        // 1. 先在暂存成品目录写入初始 meta/（独立上传头像优先于压缩包内提取头像）。
        write_initial_meta(item, extracted_avatar)?;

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
        match check_target_free(&current_cfg, &batch.models_dir, &item.model_id) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!("model_id '{}' already exists", item.model_id));
            }
            Err((_, reason)) => return Err(reason),
        }

        let final_dir = batch.models_dir.join(&item.model_id);
        fs::rename(&item.staging_out, &final_dir).map_err(|err| {
            eprintln!(
                "mozart-daemon: rename staged model {} -> {}: {err}",
                item.staging_out.display(),
                final_dir.display()
            );
            "failed to atomically publish model directory".to_string()
        })?;

        if let Err(err) = append_model_entry(&batch.config_path, &item.model_id, "rvc", &final_dir)
        {
            // 尽量回滚目录：先尝试移回 staging_out，失败则删除 final_dir。
            if let Err(move_err) = fs::rename(&final_dir, &item.staging_out) {
                eprintln!(
                    "mozart-daemon: rollback rename {} -> {}: {move_err}",
                    final_dir.display(),
                    item.staging_out.display()
                );
                if let Err(rm_err) = fs::remove_dir_all(&final_dir) {
                    eprintln!(
                        "mozart-daemon: rollback remove {}: {rm_err}",
                        final_dir.display()
                    );
                    lock_state(&self.state).push_degraded(format!(
                        "model import rollback '{}': failed to remove published directory after config write error",
                        item.model_id
                    ));
                }
            }
            eprintln!(
                "mozart-daemon: append_model_entry {} for '{}': {err}",
                batch.config_path.display(),
                item.model_id
            );
            return Err("failed to register model in config".to_string());
        }

        let mut fresh = (*current_cfg).clone();
        fresh.models.push(ConfigModelEntry {
            id: item.model_id.clone(),
            model_type: "rvc".to_string(),
            path: final_dir,
        });
        self.config.replace(fresh);
        Ok(())
    }

    fn restore_services(
        &self,
        succeeded: bool,
        published_models: &[String],
    ) -> Result<(), RestoreError> {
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
                return Ok(());
            }
            let _ = start_business_services_locked(
                &self.config,
                &self.state,
                &self.bridge_restore,
                &self.services_active,
            );
            self.services.reset_device_observation();
        }

        // 等业务服务（pre/rvc）拉起且 rvc 轮询就绪；使用 >= 30 s 的专属恢复超时，避免真机
        // TensorRT/模型加载慢于默认 start_timeout_ms 时误判完成。
        let timeout_ms = self
            .config
            .snapshot()
            .daemon
            .start_timeout_ms
            .max(MODEL_IMPORT_POST_RELOAD_READY_TIMEOUT_MIN_MS);
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if !self.running.load(Ordering::Acquire) {
                return Ok(());
            }
            let ready = {
                let state = lock_state(&self.state);
                let snap = state.status();
                snap.processes.pre.state == ProcessState::Running
                    && snap.processes.rvc.state == ProcessState::Running
                    && state.rvc_ready()
            };
            if ready {
                break;
            }
            if Instant::now() >= deadline {
                let reason = format!(
                    "timed out after {timeout_ms} ms waiting for rvc to become ready after model import"
                );
                lock_state(&self.state).push_degraded(format!("{RESTORE_DEGRADED_PREFIX} {reason}"));
                return Err(RestoreError::ReadyTimeout { reason });
            }
            thread::sleep(SERVICE_WAIT_POLL);
        }

        if published_models.is_empty() {
            lock_state(&self.state).clear_degraded_prefix(RESTORE_DEGRADED_PREFIX);
            return Ok(());
        }

        // 校验 rvc 模型清单确已包含全部本次新发布模型且 exists == true；若首次未列出则主动触发一次
        // RVC_RELOAD_REGISTRY 后复查，仍缺失则明确失败而不是静默报 Completed。
        let mut reloaded_once = false;
        loop {
            if !self.running.load(Ordering::Acquire) {
                return Ok(());
            }
            let check_result = {
                let _transition = self.services.transition();
                match services::list_models(&self.services) {
                    Ok(models) => {
                        let missing = find_missing_published_models(&models, published_models);
                        if missing.is_empty() {
                            Ok(None)
                        } else if !reloaded_once {
                            let cfg = self.config.snapshot();
                            match services::reload_rvc_registry(&self.state, &self.services, &cfg) {
                                Ok(_) => {
                                    reloaded_once = true;
                                    match services::list_models(&self.services) {
                                        Ok(after_models) => {
                                            let still_missing = find_missing_published_models(
                                                &after_models,
                                                published_models,
                                            );
                                            if still_missing.is_empty() {
                                                Ok(None)
                                            } else {
                                                Ok(Some(still_missing))
                                            }
                                        }
                                        Err((_, err_reason)) => Err(err_reason),
                                    }
                                }
                                Err((_, err_reason)) => {
                                    eprintln!(
                                        "mozart-daemon: post-import rvc reload failed: {err_reason}"
                                    );
                                    Err(err_reason)
                                }
                            }
                        } else {
                            Ok(Some(missing))
                        }
                    }
                    Err((_, err_reason)) => Err(err_reason),
                }
            };

            match check_result {
                Ok(None) => {
                    lock_state(&self.state).clear_degraded_prefix(RESTORE_DEGRADED_PREFIX);
                    return Ok(());
                }
                Ok(Some(missing_models)) => {
                    let reason = format!(
                        "rvc did not list newly imported model(s) after reload: {}",
                        missing_models.join(", ")
                    );
                    lock_state(&self.state)
                        .push_degraded(format!("{RESTORE_DEGRADED_PREFIX} {reason}"));
                    return Err(RestoreError::ModelsMissing {
                        reason,
                        missing_models,
                    });
                }
                Err(err_reason) => {
                    if Instant::now() >= deadline {
                        let reason = format!(
                            "rvc failed to verify newly imported model(s) within {timeout_ms} ms: {err_reason}"
                        );
                        lock_state(&self.state)
                            .push_degraded(format!("{RESTORE_DEGRADED_PREFIX} {reason}"));
                        return Err(RestoreError::ReadyTimeout { reason });
                    }
                    thread::sleep(SERVICE_WAIT_POLL);
                }
            }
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
    Failed(String, ModelImportFailureClass),
}

struct ExecutedItemRecord {
    record: ModelImportHistoryRecord,
    published: bool,
}

struct PipelineExecution {
    outcome: PipelineOutcome,
    items: Vec<ExecutedItemRecord>,
}

enum RestoreError {
    ReadyTimeout {
        reason: String,
    },
    ModelsMissing {
        reason: String,
        missing_models: Vec<String>,
    },
}

fn find_missing_published_models(models: &[ModelEntry], expected_ids: &[String]) -> Vec<String> {
    expected_ids
        .iter()
        .filter(|id| !models.iter().any(|entry| entry.id == **id && entry.exists))
        .cloned()
        .collect()
}

fn push_cancelled_history_items(
    out: &mut Vec<ExecutedItemRecord>,
    batch_id: Option<&str>,
    items: &[PreparedItem],
    stage: ModelImportStage,
    started_unix_ms: u64,
    finished_unix_ms: u64,
) {
    for item in items {
        out.push(ExecutedItemRecord {
            record: ModelImportHistoryRecord {
                job_id: item.job_id.clone(),
                batch_id: batch_id.map(str::to_string),
                model_id: item.model_id.clone(),
                display_name: Some(item.display_name.clone()),
                item_id: item.item_id.clone(),
                state: ModelImportState::Cancelled,
                stage,
                failure_class: None,
                error: None,
                log_tail: None,
                started_unix_ms,
                finished_unix_ms,
            },
            published: false,
        });
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn stage_to_u8(stage: ModelImportStage) -> u8 {
    match stage {
        ModelImportStage::Preflight => 0,
        ModelImportStage::StoppingServices => 1,
        ModelImportStage::Exporting => 2,
        ModelImportStage::CompilingRealtime => 3,
        ModelImportStage::CompilingFile => 4,
        ModelImportStage::Publishing => 5,
        ModelImportStage::RestoringServices => 6,
    }
}

fn stage_from_u8(raw: u8) -> ModelImportStage {
    match raw {
        0 => ModelImportStage::Preflight,
        1 => ModelImportStage::StoppingServices,
        2 => ModelImportStage::Exporting,
        3 => ModelImportStage::CompilingRealtime,
        4 => ModelImportStage::CompilingFile,
        5 => ModelImportStage::Publishing,
        6 => ModelImportStage::RestoringServices,
        _ => ModelImportStage::Exporting,
    }
}

fn validate_optional_item_id(raw: Option<&str>) -> Result<Option<String>, (String, String)> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > ITEM_ID_MAX_LEN
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!(
                "invalid item_id: must be <= {ITEM_ID_MAX_LEN} chars without control characters or path separators"
            ),
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_optional_sculptor_params(
    params: Option<SculptorParamsInput>,
) -> Result<(), (String, String)> {
    if let Some(params) = params {
        params
            .validate()
            .map_err(|reason| (ctl::CODE_INVALID_ARGUMENT.to_string(), reason))?;
    }
    Ok(())
}

fn append_sculptor_cli_args(
    cmd: &mut Command,
    sculptor_json_data: Option<&str>,
    voice_hint: Option<VoiceHint>,
    shared_sculptor_dir: Option<&Path>,
    final_dir: Option<&Path>,
) {
    if let Some(raw_json) = sculptor_json_data {
        cmd.arg("--sculptor-json-data").arg(raw_json);
    }
    if let Some(hint) = voice_hint {
        cmd.arg("--voice-hint").arg(hint.as_str());
    }
    if let Some(shared_dir) = shared_sculptor_dir {
        cmd.arg("--shared-sculptor-dir").arg(shared_dir);
    }
    if let Some(final_dir) = final_dir {
        cmd.arg("--final-dir").arg(final_dir);
    }
}

const MAX_HISTORY_FILE_BYTES: u64 = 4 * 1024 * 1024;

fn load_import_history(path: &Path) -> io::Result<Vec<ModelImportHistoryRecord>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut text = String::new();
    let read_bytes = file
        .take(MAX_HISTORY_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    if (read_bytes as u64) > MAX_HISTORY_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "model import history file exceeds size limit",
        ));
    }
    let mut data: ModelImportHistoryData = serde_json::from_str(&text)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("parse history: {err}")))?;
    data.records.truncate(MODEL_IMPORT_HISTORY_MAX_RECORDS);
    Ok(data.records)
}

fn save_import_history(path: &Path, data: &ModelImportHistoryData) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "history path has no parent"))?;
    fs::create_dir_all(parent)?;

    let mut bytes = serde_json::to_vec_pretty(data)
        .map_err(|err| io::Error::other(format!("serialize history: {err}")))?;
    bytes.push(b'\n');

    let tmp_name = format!(
        ".model-import-history.json.tmp.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp_path = parent.join(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)?;
    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// 截断提取本次失败/取消子进程写入 `model-import.log` 的尾部诊断：
/// 仅读自 `start_offset` 之后的最后 16 KiB，取末尾至多 20 行，脱敏宿主机绝对路径后按 UTF-8 字符边界限制在 2 KiB 内。
fn capture_sanitized_log_tail(log_path: &Path, start_offset: u64) -> Option<String> {
    let mut file = File::open(log_path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= start_offset {
        return None;
    }
    let read_start = start_offset.max(len.saturating_sub(LOG_TAIL_READ_WINDOW_BYTES));
    file.seek(SeekFrom::Start(read_start)).ok()?;
    let mut buf = Vec::new();
    file.take(LOG_TAIL_READ_WINDOW_BYTES)
        .read_to_end(&mut buf)
        .ok()?;
    let text = String::from_utf8_lossy(&buf);
    let slice = if read_start > start_offset {
        text.split_once('\n').map_or(text.as_ref(), |(_, rest)| rest)
    } else {
        text.as_ref()
    };
    let mut lines: Vec<&str> = slice.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return None;
    }
    let start_line = lines.len().saturating_sub(LOG_TAIL_MAX_LINES);
    let joined = lines[start_line..].join("\n");
    let sanitized = sanitize_diagnostic_paths(&joined);
    let bounded = truncate_tail_utf8(&sanitized, LOG_TAIL_MAX_BYTES);
    (!bounded.trim().is_empty()).then_some(bounded)
}

fn truncate_tail_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut start = input.len() - max_bytes;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    input[start..].to_string()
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

fn write_initial_meta(job: &PreparedItem, extracted_avatar: Option<&str>) -> Result<(), String> {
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

fn map_item_progress(is_batch: bool, item_idx: usize, batch_total: usize, raw_pct: u8) -> u8 {
    if !is_batch || batch_total <= 1 {
        return raw_pct.min(99);
    }
    let span_start = 10 + (85 * item_idx) / batch_total;
    let span_end = 10 + (85 * (item_idx + 1)) / batch_total;
    let scaled = span_start + ((span_end - span_start) * usize::from(raw_pct.min(100))) / 100;
    scaled.min(99) as u8
}

/// 校验可选文件链编译档位（`compact` / `balanced` / `large` / `max`）。
pub(crate) fn validate_tier(tier: Option<&str>) -> Result<Option<String>, (String, String)> {
    let Some(raw) = tier else {
        return Ok(None);
    };
    if VALID_IMPORT_TIERS.contains(&raw) {
        Ok(Some(raw.to_string()))
    } else {
        Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!(
                "invalid tier '{}'; expected one of: {}",
                raw,
                VALID_IMPORT_TIERS.join(", ")
            ),
        ))
    }
}

/// 将导入/编译失败归类为三类结构化原因（SPEC-14），供前端与 AI 给出可执行下一步。
pub(crate) fn classify_failure(code: Option<&str>, reason: &str) -> ModelImportFailureClass {
    let lower = reason.to_ascii_lowercase();

    let is_trtexec_missing = lower.contains("trtexec")
        && (lower.contains("not found")
            || lower.contains("not executable")
            || lower.contains("missing")
            || lower.contains("no such file"));
    let is_models_dir_missing = lower.contains("models_dir")
        && (lower.contains("not configured") || lower.contains("does not exist"));
    let is_spawn_missing = lower.contains("failed to start model import")
        && (lower.contains("no such file")
            || lower.contains("not found")
            || lower.contains("permission denied"));
    if is_trtexec_missing
        || is_models_dir_missing
        || is_spawn_missing
        || lower.contains("toolchain")
        || lower.contains("python_bin")
        || lower.contains("import_model.py")
        || lower.contains("rvc_source")
        || lower.contains("rvc source")
        || lower.contains("model import is disabled")
        || lower.contains("config file baseline")
        || lower.contains("pytorch is required")
        || lower.contains("onnx package is required")
        || lower.contains("no module named")
    {
        return ModelImportFailureClass::ToolchainUnavailable;
    }

    let is_incompatible_text = lower.contains("unsupported rvc version")
        || lower.contains("requires 'v2'")
        || lower.contains("f0-enabled")
        || lower.contains("f0=1")
        || lower.contains("missing f0")
        || lower.contains("without f0")
        || lower.contains("sampling_rate")
        || lower.contains("sample_rate")
        || lower.contains("sample rate")
        || lower.contains("emb_channels")
        || (lower.contains("checkpoint")
            && (lower.contains("invalid")
                || lower.contains("missing")
                || lower.contains("unsupported")
                || lower.contains("weights_only")
                || lower.contains("must be a dictionary")
                || lower.contains("corrupt")))
        || (lower.contains(".pth")
            && (lower.contains("no .pth")
                || lower.contains("expected exactly 1")
                || lower.contains("unsupported")
                || lower.contains("invalid")
                || lower.contains("corrupt")))
        || lower.contains("invalid zip")
        || lower.contains("archive contains")
        || lower.contains("zip contains")
        || lower.contains("zip file count")
        || lower.contains("zip extracted size")
        || lower.contains("sculptor.")
        || lower.contains("unsupported source");

    if code == Some(ctl::CODE_INVALID_ARGUMENT) || is_incompatible_text {
        return ModelImportFailureClass::IncompatibleWeight;
    }

    ModelImportFailureClass::ResourceOrTimeout
}

struct ResolvedImportSources {
    source_path: String,
    index_path: Option<String>,
    avatar_path: Option<String>,
    meta: Option<ModelMetaInput>,
    item_id: Option<String>,
}

/// 信任 `finder.staging_dir` 内的已整理原料条目，并严格拦截路径穿越与符号链接：
/// - 若路径落在或试图穿越 `finder.staging_dir`，入口逐段校验无 `..`、无符号链接、规范化后严格位于 `staging_dir` 内部；
/// - 支持指向已整理条目目录（自动定位其中的单个 `.pth`、可选 `.index`/头像与 `manifest.json`）或直接指向条目内文件；
/// - 存在 `manifest.json` 且请求未显式指定 `meta.source` 时，自动写入来源站点/仓库/协议摘要；同时提取可选 `item_id`。
fn resolve_and_validate_import_sources(
    request: &ModelImportSubmitRequest,
    finder_staging_dir: &Path,
) -> Result<ResolvedImportSources, (String, String)> {
    let canon_staging = fs::symlink_metadata(finder_staging_dir)
        .ok()
        .filter(|md| !md.file_type().is_symlink() && md.file_type().is_dir())
        .and_then(|_| fs::canonicalize(finder_staging_dir).ok());

    let mut source_path = request.source_path.clone();
    let mut index_path = request.index_path.clone();
    let mut avatar_path = request.avatar_path.clone();
    let mut meta = request.meta.clone();
    let mut item_id = None;

    if is_staging_related(&request.source_path, finder_staging_dir, canon_staging.as_deref()) {
        let (canon_source, canon_root) =
            validate_strict_staging_path(&request.source_path, finder_staging_dir, "source")?;
        let entry_dir = if canon_source.is_dir() {
            let discovered = inspect_curated_staging_dir(&canon_source)?;
            source_path = discovered.pth_path.to_string_lossy().into_owned();
            if index_path.is_none() {
                index_path = discovered
                    .index_path
                    .map(|p| p.to_string_lossy().into_owned());
            }
            if avatar_path.is_none() {
                avatar_path = discovered
                    .avatar_path
                    .map(|p| p.to_string_lossy().into_owned());
            }
            Some(canon_source)
        } else {
            source_path = canon_source.to_string_lossy().into_owned();
            canon_source
                .parent()
                .filter(|p| *p != canon_root && p.starts_with(&canon_root))
                .map(Path::to_path_buf)
        };

        if let Some(dir) = entry_dir {
            let hint = read_staging_manifest_hint(&dir);
            if let Some(source_summary) = hint.source {
                let target_meta = meta.get_or_insert_with(ModelMetaInput::default);
                if target_meta.source.is_none() {
                    target_meta.source = Some(source_summary);
                }
            }
            item_id = hint.item_id;
        }
    }

    if let Some(raw_index) = &request.index_path {
        if is_staging_related(raw_index, finder_staging_dir, canon_staging.as_deref()) {
            let (canon_index, _) =
                validate_strict_staging_path(raw_index, finder_staging_dir, "index")?;
            index_path = Some(canon_index.to_string_lossy().into_owned());
        }
    }

    if let Some(raw_avatar) = &request.avatar_path {
        if is_staging_related(raw_avatar, finder_staging_dir, canon_staging.as_deref()) {
            let (canon_avatar, _) =
                validate_strict_staging_path(raw_avatar, finder_staging_dir, "avatar")?;
            avatar_path = Some(canon_avatar.to_string_lossy().into_owned());
        }
    }

    Ok(ResolvedImportSources {
        source_path,
        index_path,
        avatar_path,
        meta,
        item_id,
    })
}

fn is_staging_related(
    raw_path: &str,
    staging_dir: &Path,
    canon_staging: Option<&Path>,
) -> bool {
    if raw_path.trim().is_empty() || staging_dir.as_os_str().is_empty() {
        return false;
    }
    let path = Path::new(raw_path);
    if path.starts_with(staging_dir) {
        return true;
    }
    if let Some(canon_root) = canon_staging {
        if path.starts_with(canon_root) {
            return true;
        }
        if let Ok(canon_p) = fs::canonicalize(path) {
            if canon_p.starts_with(canon_root) {
                return true;
            }
        }
    }
    false
}

fn normalize_absolute_no_parent(path: &Path, label: &str) -> Result<PathBuf, (String, String)> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| {
                eprintln!("mozart-daemon: current_dir while validating staging {label}: {err}");
                (
                    ctl::CODE_INTERNAL.to_string(),
                    "failed to resolve staging path".to_string(),
                )
            })?
            .join(path)
    };
    let mut clean = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                return Err((
                    ctl::CODE_INVALID_ARGUMENT.to_string(),
                    format!("{label} path traversal is not allowed in finder staging directory"),
                ));
            }
            _ => clean.push(comp.as_os_str()),
        }
    }
    Ok(clean)
}

fn validate_strict_staging_path(
    raw_path: &str,
    staging_dir: &Path,
    label: &str,
) -> Result<(PathBuf, PathBuf), (String, String)> {
    let path = Path::new(raw_path);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} path traversal is not allowed in finder staging directory"),
        ));
    }

    let staging_md = fs::symlink_metadata(staging_dir).map_err(|_| {
        (
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "finder staging directory not found".to_string(),
        )
    })?;
    if staging_md.file_type().is_symlink() || !staging_md.file_type().is_dir() {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "finder staging directory is invalid or a symbolic link".to_string(),
        ));
    }
    let canon_staging = fs::canonicalize(staging_dir).map_err(|_| {
        (
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "finder staging directory not found".to_string(),
        )
    })?;

    // 逐段检查符号链接：落在已配置 staging_dir / canon_staging 下的检查相对段，
    // 词法位于其外的路径检查全部祖先与末端节点，拦截经外部符号链接指入 staging 的绕过。
    let clean_abs = normalize_absolute_no_parent(path, label)?;
    let clean_staging = normalize_absolute_no_parent(staging_dir, label).ok();
    let (mut current, to_check) = if let Ok(rel) = clean_abs.strip_prefix(&canon_staging) {
        (canon_staging.clone(), rel)
    } else if let Some((base, rel)) = clean_staging
        .as_deref()
        .and_then(|base| clean_abs.strip_prefix(base).ok().map(|rel| (base, rel)))
    {
        (base.to_path_buf(), rel)
    } else {
        (PathBuf::new(), clean_abs.as_path())
    };
    for comp in to_check.components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => current.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err((
                    ctl::CODE_INVALID_ARGUMENT.to_string(),
                    format!("{label} path traversal is not allowed in finder staging directory"),
                ));
            }
            Component::Normal(seg) => {
                current.push(seg);
                let md = fs::symlink_metadata(&current).map_err(|err| {
                    eprintln!(
                        "mozart-daemon: stat staging {label} {}: {err}",
                        current.display()
                    );
                    (
                        ctl::CODE_INVALID_ARGUMENT.to_string(),
                        format!("{label} file not found in finder staging directory"),
                    )
                })?;
                if md.file_type().is_symlink() {
                    return Err((
                        ctl::CODE_INVALID_ARGUMENT.to_string(),
                        format!(
                            "{label} must not traverse or reference a symbolic link in finder staging directory"
                        ),
                    ));
                }
            }
        }
    }

    let canon_path = fs::canonicalize(&clean_abs).map_err(|err| {
        eprintln!(
            "mozart-daemon: canonicalize staging {label} {}: {err}",
            clean_abs.display()
        );
        (
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} file not found in finder staging directory"),
        )
    })?;
    if canon_path == canon_staging || !canon_path.starts_with(&canon_staging) {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("{label} path must be strictly inside finder staging directory"),
        ));
    }
    Ok((canon_path, canon_staging))
}

struct CuratedDirFiles {
    pth_path: PathBuf,
    index_path: Option<PathBuf>,
    avatar_path: Option<PathBuf>,
}

fn inspect_curated_staging_dir(dir: &Path) -> Result<CuratedDirFiles, (String, String)> {
    let entries = fs::read_dir(dir).map_err(|err| {
        eprintln!("mozart-daemon: read staging entry {}: {err}", dir.display());
        (
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "failed to inspect curated finder staging entry".to_string(),
        )
    })?;
    let mut pths = Vec::new();
    let mut indexes = Vec::new();
    let mut avatars = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            eprintln!("mozart-daemon: iterate staging entry {}: {err}", dir.display());
            (
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                "failed to inspect curated finder staging entry".to_string(),
            )
        })?;
        let path = entry.path();
        let md = fs::symlink_metadata(&path).map_err(|err| {
            eprintln!("mozart-daemon: stat staging child {}: {err}", path.display());
            (
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                "failed to inspect curated finder staging entry".to_string(),
            )
        })?;
        if md.file_type().is_symlink() {
            return Err((
                ctl::CODE_INVALID_ARGUMENT.to_string(),
                "curated finder staging entry must not contain symbolic links".to_string(),
            ));
        }
        if !md.file_type().is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if ext == "pth" {
            pths.push(path);
        } else if ext == "index" {
            indexes.push(path);
        } else if STAGING_AVATAR_EXTS.contains(&ext.as_str()) {
            avatars.push(path);
        }
    }
    if pths.len() != 1 {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!(
                "curated finder staging entry contains {} .pth files; expected exactly 1",
                pths.len()
            ),
        ));
    }
    if indexes.len() > 1 {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!(
                "curated finder staging entry contains {} .index files; expected at most 1",
                indexes.len()
            ),
        ));
    }
    let avatar_path = if avatars.len() == 1 {
        avatars.pop()
    } else {
        avatars
            .into_iter()
            .find(|p| p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("avatar")))
    };
    Ok(CuratedDirFiles {
        pth_path: pths.pop().unwrap(),
        index_path: indexes.pop(),
        avatar_path,
    })
}

#[derive(Default)]
struct StagingManifestHint {
    source: Option<String>,
    item_id: Option<String>,
}

fn read_staging_manifest_hint(entry_dir: &Path) -> StagingManifestHint {
    let manifest_path = entry_dir.join("manifest.json");
    let Ok(md) = fs::symlink_metadata(&manifest_path) else {
        return StagingManifestHint::default();
    };
    if md.file_type().is_symlink() || !md.file_type().is_file() || md.len() > MAX_STAGING_MANIFEST_BYTES {
        return StagingManifestHint::default();
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&manifest_path)
    else {
        return StagingManifestHint::default();
    };
    let mut text = String::new();
    if file
        .take(MAX_STAGING_MANIFEST_BYTES)
        .read_to_string(&mut text)
        .is_err()
    {
        return StagingManifestHint::default();
    }
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return StagingManifestHint::default();
    };
    let non_empty = |key: &str| {
        val.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let source_id = non_empty("source_id");
    let repo_id = non_empty("repo_id");
    let license = non_empty("license");
    let page_url = non_empty("page_url");
    let item_id = validate_optional_item_id(non_empty("item_id"))
        .ok()
        .flatten();

    let source = match (source_id, repo_id) {
        (Some(src), Some(repo)) => Some(format!("{src}: {repo}")),
        (Some(src), None) => Some(src.to_string()),
        (None, Some(repo)) => Some(repo.to_string()),
        (None, None) => page_url.map(str::to_string),
    }
    .and_then(|mut summary| {
        if let Some(lic) = license {
            summary.push_str(&format!(" ({lic})"));
        }
        let bounded: String = summary.chars().take(MODEL_SOURCE_MAX_CHARS).collect();
        (!bounded.is_empty()).then_some(bounded)
    });

    StagingManifestHint { source, item_id }
}

#[cfg(test)]
fn resolve_model_id(
    explicit: Option<String>,
    source_path: &Path,
    config: &Config,
    models_dir: &Path,
) -> Result<String, (String, String)> {
    resolve_model_id_with_reserved(explicit, source_path, config, models_dir, &HashSet::new())
}

fn resolve_model_id_with_reserved(
    explicit: Option<String>,
    source_path: &Path,
    config: &Config,
    models_dir: &Path,
    reserved: &HashSet<String>,
) -> Result<String, (String, String)> {
    let is_available = |candidate: &str| -> Result<bool, (String, String)> {
        if reserved.contains(candidate) {
            return Ok(false);
        }
        check_target_free(config, models_dir, candidate)
    };

    if let Some(id) = explicit {
        validate_model_id(&id)
            .map_err(|reason| (ctl::CODE_INVALID_ARGUMENT.to_string(), reason.to_string()))?;
        if !is_available(&id)? {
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
        if is_available(&base_slug)? {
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
            if is_available(&candidate)? {
                return Ok(candidate);
            }
        }
    }

    let date = model_meta::now_yyyymmdd_utc();
    for _ in 0..1024 {
        let short = next_short_hex4();
        let candidate = format!("voice-{date}-{short}");
        if is_available(&candidate)? {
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

fn next_import_batch_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("batch_{micros}_{seq}")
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
        let inner = RefCell::new(ImportInner::new(Vec::new()));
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

    #[test]
    fn validate_tier_accepts_known_and_rejects_unknown() {
        assert_eq!(validate_tier(None).unwrap(), None);
        for tier in VALID_IMPORT_TIERS {
            assert_eq!(validate_tier(Some(tier)).unwrap().as_deref(), Some(tier));
        }
        for bad in ["", "small", "ultra", "LARGE", " compact "] {
            let err = validate_tier(Some(bad)).unwrap_err();
            assert_eq!(err.0, ctl::CODE_INVALID_ARGUMENT, "tier={bad}");
        }
    }

    #[test]
    fn classify_failure_maps_all_three_classes() {
        assert_eq!(
            classify_failure(Some(ctl::CODE_INTERNAL), "trtexec executable not found"),
            ModelImportFailureClass::ToolchainUnavailable
        );
        assert_eq!(
            classify_failure(
                Some(ctl::CODE_NOT_READY),
                "model import python_bin not found or not executable"
            ),
            ModelImportFailureClass::ToolchainUnavailable
        );
        assert_eq!(
            classify_failure(
                Some(ctl::CODE_INVALID_ARGUMENT),
                "RVC source directory not found"
            ),
            ModelImportFailureClass::ToolchainUnavailable
        );

        assert_eq!(
            classify_failure(
                Some(ctl::CODE_INVALID_ARGUMENT),
                "unsupported RVC version 'v1'; Mozart requires 'v2'"
            ),
            ModelImportFailureClass::IncompatibleWeight
        );
        assert_eq!(
            classify_failure(
                None,
                "Mozart requires an F0-enabled RVC checkpoint (f0=1)"
            ),
            ModelImportFailureClass::IncompatibleWeight
        );
        assert_eq!(
            classify_failure(None, "unsupported sampling_rate 24000"),
            ModelImportFailureClass::IncompatibleWeight
        );
        assert_eq!(
            classify_failure(None, "archive contains 2 .pth files; expected exactly 1"),
            ModelImportFailureClass::IncompatibleWeight
        );

        assert_eq!(
            classify_failure(Some(ctl::CODE_INFERENCE_FAILED), "trtexec out of memory"),
            ModelImportFailureClass::ResourceOrTimeout
        );
        assert_eq!(
            classify_failure(
                Some(ctl::CODE_INFERENCE_FAILED),
                "model import build timed out after 1800000 ms"
            ),
            ModelImportFailureClass::ResourceOrTimeout
        );
        assert_eq!(
            classify_failure(
                Some(ctl::CODE_INFERENCE_FAILED),
                "model import build failed (signal: 9 (SIGKILL))"
            ),
            ModelImportFailureClass::ResourceOrTimeout
        );
    }

    #[test]
    fn staging_source_trust_validates_containment_manifest_and_blocks_escapes() {
        let dir = temp_dir("staging-trust");
        let staging_root = dir.join("finder-staging");
        let item_dir = staging_root.join("item-demo-1");
        let outside_dir = dir.join("outside");
        fs::create_dir_all(&item_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let pth = item_dir.join("demo-voice.pth");
        let idx = item_dir.join("demo-voice.index");
        let avatar = item_dir.join("avatar.png");
        fs::write(&pth, b"weights").unwrap();
        fs::write(&idx, b"index").unwrap();
        fs::write(&avatar, b"\x89PNG\r\n\x1a\nimg").unwrap();
        fs::write(
            item_dir.join("manifest.json"),
            r#"{"item_id":"item-demo-1","source_id":"huggingface","repo_id":"example/demo-voice","license":"mit"}"#,
        )
        .unwrap();

        // 1. 指向已整理目录：自动发现 .pth/.index/avatar 并从 manifest.json 写入 meta.source 与 item_id。
        let dir_req = ModelImportSubmitRequest {
            source_path: item_dir.to_string_lossy().into_owned(),
            index_path: None,
            model_id: Some("demo-voice".to_string()),
            meta: None,
            avatar_path: None,
            tier: Some("balanced".to_string()),
            item_id: None,
            sculptor_params: None,
            confirm_stop_services: true,
        };
        let resolved = resolve_and_validate_import_sources(&dir_req, &staging_root).unwrap();
        assert_eq!(Path::new(&resolved.source_path), fs::canonicalize(&pth).unwrap());
        assert_eq!(
            resolved.index_path.as_deref().map(Path::new),
            Some(fs::canonicalize(&idx).unwrap().as_path())
        );
        assert_eq!(
            resolved.avatar_path.as_deref().map(Path::new),
            Some(fs::canonicalize(&avatar).unwrap().as_path())
        );
        assert_eq!(
            resolved.meta.as_ref().and_then(|m| m.source.as_deref()),
            Some("huggingface: example/demo-voice (mit)")
        );
        assert_eq!(resolved.item_id.as_deref(), Some("item-demo-1"));

        // 2. 路径穿越（..）必须被拒绝。
        let outside_pth = outside_dir.join("escape.pth");
        fs::write(&outside_pth, b"outside").unwrap();
        let traversal_req = ModelImportSubmitRequest {
            source_path: format!("{}/../../outside/escape.pth", item_dir.display()),
            index_path: None,
            model_id: None,
            meta: None,
            avatar_path: None,
            tier: None,
            item_id: None,
            sculptor_params: None,
            confirm_stop_services: true,
        };
        let err = resolve_and_validate_import_sources(&traversal_req, &staging_root)
            .err()
            .unwrap();
        assert_eq!(err.0, ctl::CODE_INVALID_ARGUMENT);
        assert!(err.1.contains("traversal"), "{}", err.1);

        // 3. 中间符号链接目录逃逸、外部符号链接指入 staging 以及文件符号链接均须拒绝。
        let link_dir = staging_root.join("link-dir");
        std::os::unix::fs::symlink(&outside_dir, &link_dir).unwrap();
        let sym_dir_req = ModelImportSubmitRequest {
            source_path: link_dir.join("escape.pth").to_string_lossy().into_owned(),
            index_path: None,
            model_id: None,
            meta: None,
            avatar_path: None,
            tier: None,
            item_id: None,
            sculptor_params: None,
            confirm_stop_services: true,
        };
        let err = resolve_and_validate_import_sources(&sym_dir_req, &staging_root)
            .err()
            .unwrap();
        assert_eq!(err.0, ctl::CODE_INVALID_ARGUMENT);
        assert!(err.1.contains("symbolic link"), "{}", err.1);

        let outside_alias = outside_dir.join("alias-to-staging-item");
        std::os::unix::fs::symlink(&item_dir, &outside_alias).unwrap();
        let alias_into_staging_req = ModelImportSubmitRequest {
            source_path: outside_alias
                .join("demo-voice.pth")
                .to_string_lossy()
                .into_owned(),
            index_path: None,
            model_id: None,
            meta: None,
            avatar_path: None,
            tier: None,
            item_id: None,
            sculptor_params: None,
            confirm_stop_services: true,
        };
        let err = resolve_and_validate_import_sources(&alias_into_staging_req, &staging_root)
            .err()
            .unwrap();
        assert_eq!(err.0, ctl::CODE_INVALID_ARGUMENT);
        assert!(err.1.contains("symbolic link"), "{}", err.1);

        // 4. staging 根目录本身不是合法条目。
        let root_req = ModelImportSubmitRequest {
            source_path: staging_root.to_string_lossy().into_owned(),
            index_path: None,
            model_id: None,
            meta: None,
            avatar_path: None,
            tier: None,
            item_id: None,
            sculptor_params: None,
            confirm_stop_services: true,
        };
        assert_eq!(
            resolve_and_validate_import_sources(&root_req, &staging_root)
                .err()
                .unwrap()
                .0,
            ctl::CODE_INVALID_ARGUMENT
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn map_item_progress_is_monotonic_across_batch() {
        assert_eq!(map_item_progress(false, 0, 1, 55), 55);
        let a = map_item_progress(true, 0, 2, 0);
        let b = map_item_progress(true, 0, 2, 100);
        let c = map_item_progress(true, 1, 2, 0);
        let d = map_item_progress(true, 1, 2, 100);
        assert!(a < b && b <= c && c < d && d <= 99, "{a} {b} {c} {d}");
    }

    #[test]
    fn import_history_persists_caps_and_recovers_missing_or_corrupt() {
        let dir = temp_dir("history");
        let path = dir.join("state/model-import-history.json");

        // 缺失文件视为空列表。
        assert!(load_import_history(&path).unwrap().is_empty());

        let mut records = Vec::new();
        for idx in 0..(MODEL_IMPORT_HISTORY_MAX_RECORDS + 5) {
            records.push(ModelImportHistoryRecord {
                job_id: format!("imp-{idx}"),
                batch_id: None,
                model_id: format!("voice-{idx}"),
                display_name: Some(format!("Voice {idx}")),
                item_id: Some(format!("item-{idx}")),
                state: ModelImportState::Completed,
                stage: ModelImportStage::RestoringServices,
                failure_class: None,
                error: None,
                log_tail: None,
                started_unix_ms: 1_000 + idx as u64,
                finished_unix_ms: 2_000 + idx as u64,
            });
        }
        save_import_history(&path, &ModelImportHistoryData { records }).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let loaded = load_import_history(&path).unwrap();
        assert_eq!(loaded.len(), MODEL_IMPORT_HISTORY_MAX_RECORDS);
        assert_eq!(loaded[0].job_id, "imp-0");
        assert_eq!(loaded[0].item_id.as_deref(), Some("item-0"));

        // 损坏 JSON 返回明确错误，由调用方记录 degraded 并回退为空列表。
        fs::write(&path, "{broken json").unwrap();
        assert!(load_import_history(&path).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_sanitized_log_tail_bounds_lines_bytes_utf8_and_redacts_paths() {
        let dir = temp_dir("log-tail");
        let log_path = dir.join("model-import.log");
        fs::write(&log_path, "old-job-line\n").unwrap();
        let offset = file_len(&log_path);

        // 无新增日志返回 None。
        assert!(capture_sanitized_log_tail(&log_path, offset).is_none());

        // 追加 30 行含路径与中文字符的日志：仅截取本次偏移后的最后 20 行并脱敏宿主机路径。
        let mut appended = String::new();
        for i in 1..=30 {
            appended.push_str(&format!(
                "line-{i}: failed reading /home/example-user/models/.import-staging/job-{i}/voice.pth 中文诊断\n"
            ));
        }
        OpenOptions::new()
            .append(true)
            .open(&log_path)
            .unwrap()
            .write_all(appended.as_bytes())
            .unwrap();

        let tail = capture_sanitized_log_tail(&log_path, offset).unwrap();
        assert!(!tail.contains("old-job-line"), "{tail}");
        assert!(!tail.contains("line-10:"), "{tail}");
        assert!(tail.contains("line-11:"), "{tail}");
        assert!(tail.contains("line-30:"), "{tail}");
        assert!(!tail.contains("/home/example-user"), "{tail}");
        assert!(tail.contains("<path>/voice.pth"), "{tail}");
        assert!(tail.len() <= LOG_TAIL_MAX_BYTES, "len={}", tail.len());

        // 超长单行含多字节 UTF-8 截断到 <= 2 KiB 且不 panic。
        let huge_offset = file_len(&log_path);
        let huge_line = format!("{}\n", "错".repeat(1200));
        OpenOptions::new()
            .append(true)
            .open(&log_path)
            .unwrap()
            .write_all(huge_line.as_bytes())
            .unwrap();
        let huge_tail = capture_sanitized_log_tail(&log_path, huge_offset).unwrap();
        assert!(huge_tail.len() <= LOG_TAIL_MAX_BYTES);
        assert!(huge_tail.ends_with("错"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_optional_item_id_rejects_traversal_and_control_chars() {
        assert_eq!(validate_optional_item_id(None).unwrap(), None);
        assert_eq!(validate_optional_item_id(Some("   ")).unwrap(), None);
        assert_eq!(
            validate_optional_item_id(Some(" item-abc_123 ")).unwrap().as_deref(),
            Some("item-abc_123")
        );
        for bad in ["../escape", "a/b", "a\\b", "bad\nid", &"a".repeat(ITEM_ID_MAX_LEN + 1)] {
            assert_eq!(
                validate_optional_item_id(Some(bad)).unwrap_err().0,
                ctl::CODE_INVALID_ARGUMENT,
                "item_id={bad}"
            );
        }
    }

    #[test]
    fn find_missing_published_models_requires_exists_true() {
        let models = vec![
            ModelEntry {
                id: "alpha".to_string(),
                exists: true,
                loaded: false,
                meta: None,
                capabilities: None,
            },
            ModelEntry {
                id: "ghost".to_string(),
                exists: false,
                loaded: false,
                meta: None,
                capabilities: None,
            },
        ];
        assert!(find_missing_published_models(&models, &["alpha".to_string()]).is_empty());
        assert_eq!(
            find_missing_published_models(
                &models,
                &["alpha".to_string(), "ghost".to_string(), "absent".to_string()]
            ),
            vec!["ghost".to_string(), "absent".to_string()]
        );
    }

    #[test]
    fn sculptor_params_validation_and_cli_arg_forwarding() {
        let valid = SculptorParamsInput {
            gender: 1,
            target_f0: 244.0,
            target_f0_std: 3.0,
            softness: 0.68,
        };
        assert!(validate_optional_sculptor_params(None).is_ok());
        assert!(validate_optional_sculptor_params(Some(valid)).is_ok());

        let invalid = SculptorParamsInput {
            gender: 0,
            ..valid
        };
        let err = validate_optional_sculptor_params(Some(invalid)).unwrap_err();
        assert_eq!(err.0, ctl::CODE_INVALID_ARGUMENT);
        assert!(err.1.contains("gender"), "{}", err.1);

        let serialized = serde_json::to_string(&valid).unwrap();
        let mut cmd = Command::new("/usr/bin/python3");
        append_sculptor_cli_args(
            &mut cmd,
            Some(&serialized),
            Some(VoiceHint::Female),
            Some(Path::new("/assets/models/rvc")),
            Some(Path::new("/assets/models/rvc/demo-voice")),
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--sculptor-json-data".to_string(),
                serialized,
                "--voice-hint".to_string(),
                "female".to_string(),
                "--shared-sculptor-dir".to_string(),
                "/assets/models/rvc".to_string(),
                "--final-dir".to_string(),
                "/assets/models/rvc/demo-voice".to_string(),
            ]
        );

        let mut bare_cmd = Command::new("/usr/bin/python3");
        append_sculptor_cli_args(&mut bare_cmd, None, None, None, None);
        assert_eq!(bare_cmd.get_args().count(), 0);
    }
}
