//! 文件转换协调层：队列 + 受管存储 + GPU 仲裁 + 命令入口。
//! 数据面（解码/喂帧/编码）在 worker/decode/encode 子模块，跑在独立 worker
//! 线程：阻塞 I/O 期间不持 State 锁；GPU 归属的每次变更都在 Services
//! transition 锁内，与实时路由切换互斥。

pub mod arbitrate;
mod decode;
mod encode;
mod ffmpeg;
mod queue;
mod storage;
pub mod worker;

use crate::preset::PresetManager;
use crate::runtime::SharedConfig;
use crate::services::{self, Services};
use crate::state::{lock_state, State};
use mozart_core::config::Config;
use mozart_core::ctl;
use mozart_core::dgram::OutputSocket;
use mozart_core::ctl::schema::{
    Activity, FileFetchRequest, FileJob, FileJobState, FileProgress, FileSubmitRequest,
};
use queue::{FileQueue, QueueError};
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use storage::Storage;

/// 契约帧时间轴步长（20 ms）：数据面合成 pts_ns 用，取 core 的 FRAME_MS。
pub(crate) const FRAME_NS: u64 = mozart_core::FRAME_MS as u64 * 1_000_000;

/// pre 重启丢失文件交接的失败原因（任务 error 可查）。
const HANDOFF_LOST_REASON: &str = "pre restarted during file job; handoff lost";

/// 文件数据面钩子。run 在独立 worker 线程调用：阻塞 I/O 期间不得持 State 锁；
/// 各阶段以 ctx.is_cancelled() 作取消检查点，关停时也经它退出。
pub trait Worker: Send + Sync {
    fn run(&self, ctx: JobContext) -> Outcome;
}

/// worker 收尾结果，协调器据此落终态、清临时、驱逐并释放 GPU。
pub enum Outcome {
    Completed,
    Failed(String),
    Cancelled,
}

/// 数据面步骤错误：取消与失败分开表达，收尾据此选 Outcome。
#[derive(Debug)]
pub(crate) enum StepError {
    Cancelled,
    Failed(String),
}

impl From<StepError> for Outcome {
    fn from(err: StepError) -> Self {
        match err {
            StepError::Cancelled => Outcome::Cancelled,
            StepError::Failed(reason) => Outcome::Failed(reason),
        }
    }
}

/// 传给 worker 的句柄集合。协调器在启动任务时快照任务信息，
/// worker 经 queue 更新进度/查取消，经 services 下发 rvc 控制命令，
/// 经 state 记录可查询的降级原因。
pub struct JobContext {
    pub job: FileJob,
    pub source: PathBuf,
    pub storage: Arc<Storage>,
    pub queue: Arc<Mutex<FileQueue>>,
    pub services: Arc<Services>,
    pub state: Arc<Mutex<State>>,
    pub config: Arc<Config>,
    pub presets: Arc<PresetManager>,
    pub running: Arc<AtomicBool>,
    /// 文件工作线程持有已确认的 pre 交接；用于重启后重新断言。
    pub handoff_active: Arc<AtomicBool>,
    returned_handoff: Arc<Mutex<Option<ReturnedHandoff>>>,
}

struct ReturnedHandoff {
    stop_needed: bool,
    output: Option<(PathBuf, Option<OutputSocket>)>,
}

impl ReturnedHandoff {
    /// Retain each uncertain step. A confirmed step is never repeated.
    fn advance(&mut self, services: &Services) -> Result<(), String> {
        if self.stop_needed {
            services.stop_stream().map_err(|(code, reason)| format!("stop stream: {code}: {reason}"))?;
            self.stop_needed = false;
        }
        if let Some((path, socket)) = &mut self.output {
            drop(socket.take());
            match fs::remove_file(path) {
                Ok(()) => {},
                Err(err) if err.kind() == io::ErrorKind::NotFound => {},
                Err(err) => return Err(format!("unlink output socket: {err}")),
            }
            self.output = None;
        }
        services.pre_set_file_mode(false).map_err(|(code, reason)| format!("restore pre: {code}: {reason}"))
    }
}

fn lock_return(slot: &Mutex<Option<ReturnedHandoff>>) -> MutexGuard<'_, Option<ReturnedHandoff>> {
    slot.lock().unwrap_or_else(|err| err.into_inner())
}

impl JobContext {
    /// 用户取消（cancelling）或 daemon 关停。
    pub fn is_cancelled(&self) -> bool {
        !self.running.load(Ordering::Acquire)
            || lock_queue(&self.queue).state_of(&self.job.job_id) == Some(FileJobState::Cancelling)
    }

    /// 阶段进度更新（D5），随队列落盘。
    pub fn set_progress(&self, progress: FileProgress) -> Result<(), (String, String)> {
        lock_queue(&self.queue)
            .set_progress(&self.job.job_id, progress)
            .map_err(QueueError::into_rejection)
    }

    /// 非致命降级（停流超时、进度落盘失败等）：记原因，status 可查。
    pub fn push_degraded(&self, reason: String) {
        lock_state(&self.state).push_degraded(reason);
    }
}

fn lock_queue(queue: &Mutex<FileQueue>) -> MutexGuard<'_, FileQueue> {
    queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const FINISH_QUEUE_REASON: &str = "file queue finish:";

pub struct FileCoordinator {
    queue: Arc<Mutex<FileQueue>>,
    storage: Arc<Storage>,
    worker: Arc<dyn Worker>,
    state: Arc<Mutex<State>>,
    services: Arc<Services>,
    config: SharedConfig,
    presets: Arc<PresetManager>,
    running: Arc<AtomicBool>,
    /// 串行化 submit 与 finish 驱逐：submit 全程（reserve_job_id → 复制 → 入队）
    /// 持此锁，finish 快照保护集合并驱逐时也持此锁。两者互斥，新排队任务的
    /// 源副本不会落在驱逐保护集合之外。不用队列锁，复制期间 list/status 仍可应答。
    submit_lock: Mutex<()>,
    /// 在跑任务的 id 与线程句柄：panic 时 finish 不会执行，reap 据 id 落终态。
    job_thread: Mutex<Option<(String, JoinHandle<()>)>>,
    // Only one job can retire; a failed commit blocks further file scheduling.
    pending_settlement: Mutex<Option<(String, Outcome)>>,
    /// 当前任务的文件交接标志（与 JobContext 共享）：tick 失接管检测用。
    handoff_active: Arc<AtomicBool>,
    returned_handoff: Arc<Mutex<Option<ReturnedHandoff>>>,
    /// 失接管两轮确认：首轮 false 可能是交接建立前的陈旧 pre 快照。
    handoff_lost_seen: AtomicBool,
}

impl FileCoordinator {
    pub fn new(
        config: SharedConfig,
        state: Arc<Mutex<State>>,
        services: Arc<Services>,
        presets: Arc<PresetManager>,
        running: Arc<AtomicBool>,
        worker: Arc<dyn Worker>,
    ) -> io::Result<Self> {
        let snapshot = config.snapshot();
        let storage = Arc::new(Storage::new(&snapshot)?);
        let queue = FileQueue::load(storage.dir(), snapshot.file.queue_capacity)?;
        Ok(Self {
            queue: Arc::new(Mutex::new(queue)),
            storage,
            worker,
            state,
            services,
            config,
            presets,
            running,
            submit_lock: Mutex::new(()),
            job_thread: Mutex::new(None),
            pending_settlement: Mutex::new(None),
            handoff_active: Arc::new(AtomicBool::new(false)),
            returned_handoff: Arc::new(Mutex::new(None)),
            handoff_lost_seen: AtomicBool::new(false),
        })
    }

    /// 运行时键即时生效（SPEC-04）：[file] 容量与大小阈值更新到队列与存储。
    /// denoise/时长上限/ffmpeg 等键由 worker 每任务读配置快照，无需在此处理。
    pub fn apply_file_config(&self, config: &Config) {
        lock_queue(&self.queue).set_capacity(config.file.queue_capacity);
        self.storage.set_limits(
            config.file.max_upload_bytes,
            config.file.storage_limit_bytes,
        );
    }

    /// poller 每 tick 驱动一次仲裁。
    pub fn tick(self: &Arc<Self>) {
        self.reap_job_thread();
        let _transition = self.services.transition();
        if !self.running.load(Ordering::Acquire) || lock_state(&self.state).model_import_active() {
            return;
        }
        let settled = self.retry_settlement();
        // finish can release the lease before its thread returns. Do not overwrite that handle.
        let retiring = self.job_thread.lock().unwrap_or_else(|err| err.into_inner()).is_some();
        self.restore_handoff_on_pre_restart();
        let return_pending = lock_state(&self.state).file_return_pending();
        if return_pending {
            self.advance_file_return();
        }
        let (owner, desired, active, rvc_ready, managed, reserved) = {
            let state = lock_state(&self.state);
            let reserved = state.output_mode.as_ref().is_some_and(|mode| {
                matches!(
                    mode.requested,
                    mozart_core::ctl::schema::OutputMode::Rvc
                        | mozart_core::ctl::schema::OutputMode::Broadcast
                ) || mode.phase != mozart_core::ctl::schema::OutputPhase::Applied
            }) || state.tts_model_loaded();
            (
                state.gpu_owner(),
                state.route_desired(),
                state.route_active(),
                state.rvc_ready(),
                state.output_mode.is_some(),
                reserved,
            )
        };
        let (paused, next) = {
            let queue = lock_queue(&self.queue);
            (queue.paused(), queue.next_queued())
        };
        match arbitrate::next_action(owner, paused || reserved || !settled || retiring, next.as_deref(), desired, active, rvc_ready) {
            arbitrate::Action::StartJob(job_id) => self.start_job(&job_id),
            arbitrate::Action::ApplyRoute(route) if !managed => {
                if let Err((code, reason)) = services::route_set_locked(
                    &self.state,
                    &self.services,
                    &self.config.snapshot(),
                    &self.presets,
                    route,
                ) {
                    lock_state(&self.state)
                        .push_degraded(format!("file arbiter route apply: {code}: {reason}"));
                }
            }
            // The managed state machine alone advances its route phase.
            arbitrate::Action::ApplyRoute(_) | arbitrate::Action::Idle => {}
        }
    }

    /// pre 重启后恢复文件交接（SPEC-04 单一权威根因治愈）：pre 启动门控后重启
    /// 处于未断言静默态——不 reclaim 输出 socket、不恒发污染输入，文件数据面
    /// （daemon↔rvc）不受影响。检测到 pre.file_mode=false（重启丢失断言）时重新
    /// 断言文件接管态恢复一致，任务继续；仅 pre 持续不可达（重断言失败）才两轮
    /// 确认后带原因中止。
    ///
    /// 两轮确认：poll 先读 pre，worker 可能在同一轮内才完成 begin，首轮
    /// false 可能是交接建立前的陈旧快照；decode 段（未暂停）与 finish（已恢复）
    /// 由交接标志门控，不参与判定。
    fn restore_handoff_on_pre_restart(&self) {
        if !self.handoff_active.load(Ordering::Acquire) {
            self.handoff_lost_seen.store(false, Ordering::Release);
            return;
        }
        let lost = {
            let state = lock_state(&self.state);
            state.gpu_owner() == Some(Activity::File) && state.pre_file_mode() == Some(false)
        };
        if !lost {
            self.handoff_lost_seen.store(false, Ordering::Release);
            return;
        }
        // 重新断言文件接管态：pre 可达即恢复交接，任务继续（根因治愈）。
        if self.services.pre_set_file_mode(true).is_ok() {
            self.handoff_lost_seen.store(false, Ordering::Release);
            return;
        }
        // pre 不可达：两轮确认后中止（首轮可能是陈旧快照或瞬时不可达）。
        if !self.handoff_lost_seen.swap(true, Ordering::AcqRel) {
            return;
        }
        let job_id = {
            let slot = self
                .job_thread
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match slot.as_ref() {
                Some((id, _)) => id.clone(),
                None => return,
            }
        };
        if let Err(err) = lock_queue(&self.queue).abort(&job_id, HANDOFF_LOST_REASON.to_string()) {
            self.report_queue_error("abort lost handoff", err);
        }
    }

    /// 关停：running 已置 false，worker 经取消检查点退出；
    /// 任务保持 processing 落盘，重启读回重跑（D3）。
    /// 此处不落终态，故 join 的 panic 也留给重启重跑，不在关停路径改写状态。
    pub fn shutdown(&self) {
        let handle = self
            .job_thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some((_, handle)) = handle {
            let _ = handle.join();
        }
    }

    pub fn submit(&self, request: FileSubmitRequest) -> Result<Value, (String, String)> {
        let _submit = self
            .submit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 停服期拒收新任务（SPEC-04）：已有排队任务保留，恢复服务后按原仲裁继续。
        // 这里只入队不起流（起流由 poller 的 tick 在 transition 锁内驱动），故不取
        // transition：与 services stop 竞态最坏是多一条排队任务，不会打到已停的 rvc。
        lock_state(&self.state).ensure_services_active()?;
        let model_id = self.resolve_model(request.model_id)?;
        let source = Path::new(&request.path);
        let name = source
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| request.path.clone());
        let job_id = lock_queue(&self.queue).reserve_job_id();
        // submit 全程持 submit_lock，finish 驱逐也持此锁：复制与入队期间
        // 不会有并发驱逐，新任务源副本无需额外的在途保护标记。
        let copy = self
            .storage
            .copy_in(&job_id, source)
            .map_err(|err| err.into_rejection())?;
        let result = lock_queue(&self.queue).submit(job_id.clone(), name, model_id);
        match result {
            Ok(job) => {
                let position = lock_queue(&self.queue).queued_count();
                Ok(json!({
                    "job_id": job.job_id,
                    "state": job.state,
                    "queue_position": position,
                }))
            }
            Err(err) => {
                // 容量拒收：副本不留。
                let _ = fs::remove_file(copy);
                Err(err.into_rejection())
            }
        }
    }

    pub fn pause(&self) -> Result<Value, (String, String)> {
        let paused = lock_queue(&self.queue)
            .pause()
            .map_err(QueueError::into_rejection)?;
        Ok(json!({"paused": paused}))
    }

    pub fn resume(&self) -> Result<Value, (String, String)> {
        let paused = lock_queue(&self.queue)
            .resume()
            .map_err(QueueError::into_rejection)?;
        Ok(json!({"paused": paused}))
    }

    pub fn cancel(&self, job_id: &str) -> Result<Value, (String, String)> {
        let state = lock_queue(&self.queue)
            .cancel(&self.storage, job_id)
            .map_err(QueueError::into_rejection)?;
        Ok(json!({"job_id": job_id, "state": state}))
    }

    pub fn status(&self, job_id: &str) -> Result<Value, (String, String)> {
        let job = lock_queue(&self.queue)
            .status(job_id)
            .ok_or_else(|| QueueError::UnknownJob(job_id.to_string()).into_rejection())?;
        serde_json::to_value(job).map_err(|err| (ctl::CODE_INTERNAL.to_string(), err.to_string()))
    }

    pub fn list(&self) -> Result<Value, (String, String)> {
        let queue = lock_queue(&self.queue);
        Ok(json!({"jobs": queue.list(), "paused": queue.paused()}))
    }

    /// 检查队列中是否存在引用该模型的未完成任务（queued/processing/cancelling）。
    pub fn has_unfinished_for_model(&self, model_id: &str) -> bool {
        lock_queue(&self.queue).has_unfinished_for_model(model_id)
    }

    /// 检查是否有文件任务正在执行或待收尾（供模型导入在 transition 锁内互斥复核）。
    pub fn has_active_job(&self) -> bool {
        let thread_active = self
            .job_thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|(_, handle)| !handle.is_finished());
        if thread_active {
            return true;
        }
        let settling = self
            .pending_settlement
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some();
        settling || lock_queue(&self.queue).has_active_job()
    }

    /// 取结果（v1 同机）：daemon 不复制文件，回受管结果的绝对路径与缺省名
    /// （源文件名主干 + `.wav`），由 CLI 复制到目标；请求里的 `output` 是
    /// CLI 的目标路径，daemon 不使用。未知 job 拒绝 InvalidArgument（同
    /// status/cancel）；未完成或结果文件不在（含已驱逐）拒绝 NotReady。
    pub fn fetch(&self, request: FileFetchRequest) -> Result<Value, (String, String)> {
        let job = lock_queue(&self.queue)
            .status(&request.job_id)
            .ok_or_else(|| QueueError::UnknownJob(request.job_id.clone()).into_rejection())?;
        if job.state != FileJobState::Completed || !job.result_ready {
            return Err((
                ctl::CODE_NOT_READY.to_string(),
                format!("result not available: job {} not completed", job.job_id),
            ));
        }
        let path = self.storage.result_path(&job.job_id);
        // result_ready 是发布时标记，驱逐删文件不改它：以盘上实际存在为准。
        if !path.is_file() {
            eprintln!("result file missing: {}", path.display());
            return Err((
                ctl::CODE_NOT_READY.to_string(),
                "result not available: result file missing".to_string(),
            ));
        }
        // storage_dir 可配相对路径：canonicalize 收敛为绝对路径供同机 CLI 复制。
        let output_path = fs::canonicalize(&path).map_err(|err| {
            eprintln!("canonicalize result {}: {err}", path.display());
            (
                ctl::CODE_INTERNAL.to_string(),
                "result not available".to_string(),
            )
        })?;
        let stem = Path::new(&job.name)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| job.job_id.clone());
        Ok(json!({
            "job_id": job.job_id,
            "output_path": output_path,
            "name": format!("{stem}.wav"),
        }))
    }

    /// 显式 --model 原样入队，不预检存在性：缺失/损坏统一由推理层
    /// LoadModel 运行时报错（SPEC-10），任务标 failed 带原因、队列继续。
    /// 缺省用当前已加载模型。
    fn resolve_model(&self, requested: Option<String>) -> Result<String, (String, String)> {
        match requested {
            Some(model_id) => Ok(model_id),
            None => self.services.rvc_status()?.model_id.ok_or_else(|| {
                (
                    ctl::CODE_NOT_READY.to_string(),
                    "no model loaded; submit with model_id".to_string(),
                )
            }),
        }
    }

    /// 启动任务（调用方持 transition 锁，仲裁已确认 GPU 空闲、路由 direct）。
    fn start_job(self: &Arc<Self>, job_id: &str) {
        // 队列锁内检查并流转：与取消并发时让位，不 claim GPU。
        // 先绑定结果再匹配：match  scrutinee 的临时锁守卫会活到整个 match 结束。
        let marked = lock_queue(&self.queue).mark_processing(job_id);
        let job = match marked {
            Ok(true) => {
                lock_state(&self.state).clear_degraded_prefix("file queue mark processing:");
                lock_queue(&self.queue).status(job_id).expect("job just marked processing")
            }
            Ok(false) => return,
            Err(err) => {
                self.report_queue_error("mark processing", err);
                return;
            }
        };
        let source = match self.storage.source_path(job_id) {
            Some(path) => path,
            None => {
                self.settle_locked(job_id, Outcome::Failed("source copy missing".to_string()));
                return;
            }
        };
        lock_state(&self.state).claim_gpu_file();
        // 新任务从「未交接」起：decode 段 pre 未暂停属合法。
        self.handoff_active.store(false, Ordering::Release);
        self.handoff_lost_seen.store(false, Ordering::Release);

        let ctx = JobContext {
            job,
            source,
            storage: self.storage.clone(),
            queue: self.queue.clone(),
            services: self.services.clone(),
            state: self.state.clone(),
            config: self.config.snapshot(),
            presets: self.presets.clone(),
            running: self.running.clone(),
            handoff_active: self.handoff_active.clone(),
            returned_handoff: self.returned_handoff.clone(),
        };
        let worker = self.worker.clone();
        let coordinator = Arc::clone(self);
        let id = job_id.to_string();
        let spawned = thread::Builder::new()
            .name(format!("mozart-file-{job_id}"))
            .spawn(move || {
                let outcome = worker.run(ctx);
                coordinator.finish(&id, outcome);
            });
        match spawned {
            Ok(handle) => {
                *self
                    .job_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    Some((job_id.to_string(), handle));
            }
            Err(err) => {
                lock_state(&self.state).release_gpu_file();
                self.settle_locked(job_id, Outcome::Failed(format!("spawn file worker: {err}")));
            }
        }
    }

    /// worker 线程收尾：先尝试提交终态，归还租约独立完成。
    fn finish(&self, job_id: &str, outcome: Outcome) {
        let _transition = self.services.transition();
        self.settle_locked(job_id, outcome);
        self.advance_file_return();
    }

    fn settle_locked(&self, job_id: &str, outcome: Outcome) {
        if self.running.load(Ordering::Acquire) {
            *self.pending_settlement.lock().unwrap_or_else(|err| err.into_inner()) =
                Some((job_id.to_owned(), outcome));
            self.retry_settlement();
        }
        // 关停时保留 processing 快照，由下次启动重新排队。
    }

    /// 锁序：transition → pending_settlement → submit_lock → queue。
    /// 终态未提交时保留源文件及结果，不启动下一文件。
    fn retry_settlement(&self) -> bool {
        let mut pending = self.pending_settlement.lock().unwrap_or_else(|err| err.into_inner());
        let Some((job_id, outcome)) = pending.as_ref() else { return true };
        let _submit = self.submit_lock.lock().unwrap_or_else(|err| err.into_inner());
        let (settled, protected) = {
            let mut queue = lock_queue(&self.queue);
            let settled = match outcome {
                Outcome::Completed => queue.mark_completed(job_id, self.storage.result_path(job_id).is_file()),
                Outcome::Failed(reason) => queue.mark_failed(job_id, reason.clone()),
                Outcome::Cancelled => queue.mark_cancelled(job_id),
            };
            (settled, queue.unfinished_ids())
        };
        let mut state = lock_state(&self.state);
        state.clear_degraded_prefix(FINISH_QUEUE_REASON);
        if let Err(err) = &settled {
            state.push_degraded(format!("{FINISH_QUEUE_REASON} {err:?}"));
            return false;
        }
        drop(state);
        if matches!(settled, Ok(FileJobState::Cancelled)) {
            self.storage.remove_source(job_id);
        }
        self.storage.cleanup_temp(job_id);
        if let Err(err) = self.storage.evict(&protected) {
            lock_state(&self.state).push_degraded(format!("file storage evict: {err}"));
        }
        *pending = None;
        true
    }

    /// 调用方持 transition 锁；与交接重申、起流和队列调度串行。
    fn advance_file_return(&self) {
        let mut slot = lock_return(&self.returned_handoff);
        if let Some(handoff) = slot.as_mut() {
            if let Err(reason) = handoff.advance(&self.services) {
                lock_state(&self.state).record_file_return_pending(reason);
                return;
            }
            *slot = None;
        }
        let in_direct_mode = lock_state(&self.state)
            .output_mode
            .as_ref()
            .is_some_and(|mode| mode.requested == mozart_core::ctl::schema::OutputMode::Direct);
        if in_direct_mode {
            if let Err((code, reason)) = services::unload_rvc_for_mode(&self.state, &self.services)
            {
                lock_state(&self.state).push_degraded(format!("file rvc unload: {code}: {reason}"));
            } else {
                lock_state(&self.state).clear_degraded_prefix("file rvc unload:");
            }
        }
        lock_state(&self.state).release_gpu_file();
    }

    fn report_queue_error(&self, op: &str, err: QueueError) {
        let (code, reason) = err.into_rejection();
        lock_state(&self.state).push_degraded(format!("file queue {op}: {code}: {reason}"));
    }

    /// 回收已结束的 worker 线程。正常路径 finish 已落终态；worker panic 时
    /// finish 不会执行，join 拿到 Err，在此落 failed 并释放 GPU——否则任务
    /// 永远停在 processing、GPU 永远归 File，整个队列被卡死。
    fn reap_job_thread(&self) {
        let finished = {
            let mut slot = self
                .job_thread
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match slot.as_ref() {
                Some((_, handle)) if handle.is_finished() => slot.take(),
                _ => None,
            }
        };
        let Some((job_id, handle)) = finished else {
            return;
        };
        if let Err(panic) = handle.join() {
            self.recover_panicked_job(&job_id, &panic_payload(&panic));
        }
    }

    /// panic 也用统一终态提交与租约归还。
    fn recover_panicked_job(&self, job_id: &str, reason: &str) {
        let _transition = self.services.transition();
        self.settle_locked(job_id, Outcome::Failed(format!("file worker panicked: {reason}")));
        self.advance_file_return();
    }
}

/// panic 载荷取可读文本：&str / String 之外的载荷只记未知。
fn panic_payload(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    pub fn temp_dir(tag: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mozart-file-{}-{tag}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::testutil::temp_dir;
    use crate::preset::PresetManager;
    use crate::state_file::StateFile;
    use mozart_core::ctl::schema::{Activity, PreStatus, Route, RvcStatus};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// 可控桩 worker：报告启动后阻塞，等测试放行或观察取消。
    struct StubWorker {
        started: mpsc::Sender<String>,
        release: Mutex<mpsc::Receiver<Outcome>>,
    }

    impl Worker for StubWorker {
        fn run(&self, ctx: JobContext) -> Outcome {
            self.started.send(ctx.job.job_id.clone()).unwrap();
            loop {
                if ctx.is_cancelled() {
                    return Outcome::Cancelled;
                }
                match self
                    .release
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .try_recv()
                {
                    Ok(outcome) => return outcome,
                    Err(mpsc::TryRecvError::Empty) => thread::sleep(Duration::from_millis(1)),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Outcome::Failed("stub control closed".to_string())
                    }
                }
            }
        }
    }

    fn fake_rvc_status() -> RvcStatus {
        serde_json::from_value(json!({
            "state": "loaded",
            "model_id": "demo",
            "model_version": null,
            "capabilities": [],
            "stream_kind": null,
            "frames_in": 0,
            "frames_out": 0,
            "frames_dropped": 0,
            "blocks": 0,
            "inference_ms_last": null,
            "inference_ms_avg": null,
            "inference_ms_p95": null,
            "queue_depth": 0,
            "last_error": null
        }))
        .unwrap()
    }

    fn pre_status(file_mode: bool) -> PreStatus {
        serde_json::from_value(json!({
            "state": "ok", "route": "direct", "mute": false,
            "capture_device": "", "playback_device": "",
            "frames_captured": 0, "frames_played": 0, "frames_dropped": 0,
            "queue_depth": 0, "consumer_drops": {},
            "speaker_state": "realtime", "tts_frames_played": 0,
            "file_mode": file_mode, "last_error": null, "version": "0.1.0"
        }))
        .unwrap()
    }

    fn test_presets(
        config: &SharedConfig,
        state: &Arc<Mutex<State>>,
        services: &Arc<Services>,
        dir: &Path,
    ) -> Arc<PresetManager> {
        let state_file = Arc::new(Mutex::new(StateFile::load(dir.join("state.json")).unwrap()));
        Arc::new(PresetManager::new(
            config.clone(),
            state.clone(),
            services.clone(),
            state_file,
            None,
            Arc::new(Mutex::new(())),
        ))
    }

    /// rvc socket 不存在：任何误发的 RPC 都会以 NotReady 失败，
    /// 以此证明 File 占用期间的路由分流不碰实时链路。
    fn setup(
        tag: &str,
    ) -> (
        Arc<FileCoordinator>,
        mpsc::Receiver<String>,
        mpsc::Sender<Outcome>,
        PathBuf,
    ) {
        let dir = temp_dir(tag);
        let mut config = Config::default();
        config.file.storage_dir = dir.clone();
        let config = SharedConfig::new(config);
        let state = Arc::new(Mutex::new(State::new()));
        lock_state(&state).set_rvc_status(Some(fake_rvc_status()));
        let services = Arc::new(Services::new(&config));
        let presets = test_presets(&config, &state, &services, &dir);
        let running = Arc::new(AtomicBool::new(true));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = Arc::new(StubWorker {
            started: started_tx,
            release: Mutex::new(release_rx),
        });
        let coordinator = Arc::new(
            FileCoordinator::new(config, state, services, presets, running, worker).unwrap(),
        );
        (coordinator, started_rx, release_tx, dir)
    }

    fn enqueue(coordinator: &FileCoordinator, name: &str) -> String {
        let mut queue = lock_queue(&coordinator.queue);
        let job_id = queue.reserve_job_id();
        queue
            .submit(job_id.clone(), name.to_string(), "demo".to_string())
            .unwrap();
        drop(queue);
        let src = coordinator.storage.dir().join(format!("src-{name}"));
        fs::write(&src, b"riff").unwrap();
        coordinator.storage.copy_in(&job_id, &src).unwrap();
        job_id
    }

    fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn auto_start_claims_file_and_defers_route_until_finish() {
        let (coordinator, started, release, dir) = setup("arbiter-defer");
        let job_id = enqueue(&coordinator, "a.wav");
        coordinator.tick();
        assert_eq!(
            started.recv_timeout(Duration::from_secs(2)).unwrap(),
            job_id,
            "GPU 空闲应自动启动排队任务"
        );
        assert_eq!(
            lock_state(&coordinator.state).gpu_owner(),
            Some(Activity::File)
        );
        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_id),
            Some(FileJobState::Processing)
        );

        // route set rvc：接受意图、不抢 GPU、不发 RPC（socket 不存在）。
        let route = services::route_set(
            &coordinator.state,
            &coordinator.services,
            &coordinator.config.snapshot(),
            &coordinator.presets,
            Route::Rvc,
        )
        .unwrap();
        assert_eq!(route, Route::Rvc);
        {
            let state = lock_state(&coordinator.state);
            assert_eq!(state.route_desired(), Route::Rvc);
            assert_eq!(state.route_active(), Route::Direct);
            assert_eq!(state.gpu_owner(), Some(Activity::File));
        }

        // route set direct：清等待意图，同样不碰 rvc 流。
        services::route_set(
            &coordinator.state,
            &coordinator.services,
            &coordinator.config.snapshot(),
            &coordinator.presets,
            Route::Direct,
        )
        .unwrap();
        assert_eq!(
            lock_state(&coordinator.state).route_desired(),
            Route::Direct
        );
        assert_eq!(
            lock_state(&coordinator.state).gpu_owner(),
            Some(Activity::File)
        );

        // 再挂 rvc，任务结束后由 tick 应用。
        services::route_set(
            &coordinator.state,
            &coordinator.services,
            &coordinator.config.snapshot(),
            &coordinator.presets,
            Route::Rvc,
        )
        .unwrap();
        release.send(Outcome::Completed).unwrap();
        assert!(
            wait_until(Duration::from_secs(2), || {
                lock_state(&coordinator.state).gpu_owner().is_none()
            }),
            "任务结束应释放 GPU"
        );
        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_id),
            Some(FileJobState::Completed)
        );

        // tick 应用等待槽路由：rvc 不可达 → 降级原因可查询，意图保留。
        coordinator.tick();
        let status = lock_state(&coordinator.state).status();
        assert_eq!(status.route.desired, Route::Rvc);
        assert!(
            status
                .degraded
                .iter()
                .any(|reason| reason.contains("route apply")),
            "应用失败必须留下可查询原因：{:?}",
            status.degraded
        );
        coordinator.shutdown();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cancel_processing_worker_observes_and_cleans_source() {
        let (coordinator, started, _release, dir) = setup("arbiter-cancel");
        let job_id = enqueue(&coordinator, "a.wav");
        coordinator.tick();
        started.recv_timeout(Duration::from_secs(2)).unwrap();

        let reply = coordinator.cancel(&job_id).unwrap();
        assert_eq!(reply["state"], "cancelling");
        // 等到 GPU 释放（finish 的最后一步）再断言收尾后置条件：finish 先置
        // cancelled 态、后删源副本/释放 GPU，只等终态会抢在删源之前断言（竞态）。
        assert!(
            wait_until(Duration::from_secs(2), || {
                lock_queue(&coordinator.queue).state_of(&job_id) == Some(FileJobState::Cancelled)
                    && lock_state(&coordinator.state).gpu_owner().is_none()
            }),
            "worker 应观察 cancelling 并收尾"
        );
        assert!(coordinator.storage.source_path(&job_id).is_none());
        assert_eq!(lock_state(&coordinator.state).gpu_owner(), None);
        coordinator.shutdown();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn shutdown_keeps_processing_for_restart_requeue() {
        let (coordinator, started, _release, dir) = setup("arbiter-shutdown");
        let job_id = enqueue(&coordinator, "a.wav");
        coordinator.tick();
        started.recv_timeout(Duration::from_secs(2)).unwrap();

        coordinator.running.store(false, Ordering::Release);
        coordinator.shutdown();
        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_id),
            Some(FileJobState::Processing),
            "关停不落终态，重启从头重跑"
        );
        drop(coordinator);
        let reloaded = FileQueue::load(&dir, 50).unwrap();
        assert_eq!(reloaded.state_of(&job_id), Some(FileJobState::Queued));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pause_blocks_new_jobs_only() {
        let (coordinator, started, release, dir) = setup("arbiter-pause");
        let job_id = enqueue(&coordinator, "a.wav");
        coordinator.pause().unwrap();
        coordinator.tick();
        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_id),
            Some(FileJobState::Queued)
        );
        assert_eq!(lock_state(&coordinator.state).gpu_owner(), None);
        assert!(started.try_recv().is_err());

        coordinator.resume().unwrap();
        coordinator.tick();
        assert_eq!(
            started.recv_timeout(Duration::from_secs(2)).unwrap(),
            job_id
        );
        release.send(Outcome::Completed).unwrap();
        coordinator.shutdown();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_source_fails_job_and_frees_gpu() {
        let (coordinator, _started, _release, dir) = setup("arbiter-missing");
        let job_id = enqueue(&coordinator, "a.wav");
        coordinator.storage.remove_source(&job_id);
        coordinator.tick();
        let job = lock_queue(&coordinator.queue).status(&job_id).unwrap();
        assert_eq!(job.state, FileJobState::Failed);
        assert!(job.error.unwrap().contains("source"));
        assert_eq!(lock_state(&coordinator.state).gpu_owner(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn fetch_request(job_id: &str) -> FileFetchRequest {
        FileFetchRequest {
            job_id: job_id.to_string(),
            output: None,
        }
    }

    #[test]
    fn fetch_returns_absolute_result_path_and_default_name() {
        let (coordinator, _started, _release, dir) = setup("fetch-ok");
        let job_id = enqueue(&coordinator, "song.mp3");
        let result = coordinator.storage.result_path(&job_id);
        fs::write(&result, b"wav-bytes").unwrap();
        lock_queue(&coordinator.queue)
            .mark_completed(&job_id, true)
            .unwrap();

        let reply = coordinator.fetch(fetch_request(&job_id)).unwrap();
        assert_eq!(reply["job_id"], job_id);
        // 缺省名 = 源文件名主干 + .wav，与源扩展名无关。
        assert_eq!(reply["name"], "song.wav");
        let output_path = PathBuf::from(reply["output_path"].as_str().unwrap());
        assert!(output_path.is_absolute());
        assert_eq!(fs::read(&output_path).unwrap(), b"wav-bytes");
        coordinator.shutdown();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fetch_rejects_unknown_unfinished_and_missing_result() {
        let (coordinator, _started, _release, dir) = setup("fetch-reject");
        // 未知 job：InvalidArgument（同 status/cancel 口径）。
        let (code, _) = coordinator.fetch(fetch_request("job_42")).unwrap_err();
        assert_eq!(code, ctl::CODE_INVALID_ARGUMENT);

        // 未完成：NotReady 带原因。
        let job_id = enqueue(&coordinator, "a.wav");
        let (code, reason) = coordinator.fetch(fetch_request(&job_id)).unwrap_err();
        assert_eq!(code, ctl::CODE_NOT_READY);
        assert!(reason.contains("not available"), "{reason}");

        // completed 且 result_ready，但结果文件不在（已驱逐）：NotReady。
        lock_queue(&coordinator.queue)
            .mark_completed(&job_id, true)
            .unwrap();
        let (code, reason) = coordinator.fetch(fetch_request(&job_id)).unwrap_err();
        assert_eq!(code, ctl::CODE_NOT_READY);
        assert!(reason.contains("missing"), "{reason}");
        assert!(!reason.contains(dir.to_str().unwrap()), "{reason}");

        // 发布未成功（result_ready=false）：同样不可取。
        let other = enqueue(&coordinator, "b.wav");
        lock_queue(&coordinator.queue)
            .mark_completed(&other, false)
            .unwrap();
        let (code, _) = coordinator.fetch(fetch_request(&other)).unwrap_err();
        assert_eq!(code, ctl::CODE_NOT_READY);
        coordinator.shutdown();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn terminal_write_failure_defers_eviction_and_recovers_without_rerunning_job() {
        let (coordinator, started, release, dir) = setup("finish-write-fault");
        let first = enqueue(&coordinator, "a.wav");
        let second = enqueue(&coordinator, "b.wav");
        let source = coordinator.storage.source_path(&first).unwrap();
        coordinator.tick();
        assert_eq!(started.recv_timeout(Duration::from_secs(2)).unwrap(), first);
        let fault = dir.join(format!("{}.tmp", storage::QUEUE_FILE));
        fs::create_dir(&fault).unwrap();
        fs::write(coordinator.storage.result_path(&first), b"result").unwrap();
        release.send(Outcome::Completed).unwrap();
        let retired_without_commit = || {
            let pending = coordinator.pending_settlement.lock().unwrap().is_some();
            pending && lock_state(&coordinator.state).gpu_owner().is_none()
        };
        assert!(wait_until(Duration::from_secs(2), retired_without_commit));
        coordinator.tick();
        assert_eq!(lock_queue(&coordinator.queue).state_of(&first), Some(FileJobState::Processing));
        assert_eq!(lock_queue(&coordinator.queue).state_of(&second), Some(FileJobState::Queued));
        assert!(source.is_file());
        assert!(coordinator.storage.result_path(&first).is_file());
        assert!(lock_state(&coordinator.state).gpu_owner().is_none());
        fs::remove_dir(&fault).unwrap();
        assert!(wait_until(Duration::from_secs(2), || {
            coordinator.tick();
            lock_queue(&coordinator.queue).state_of(&first) == Some(FileJobState::Completed)
        }));
        assert!(lock_queue(&coordinator.queue).status(&first).unwrap().result_ready);
        assert!(wait_until(Duration::from_secs(2), || {
            coordinator.tick();
            lock_queue(&coordinator.queue).state_of(&second) == Some(FileJobState::Processing)
        }));
        assert_eq!(started.recv_timeout(Duration::from_secs(2)).unwrap(), second);

        // If shutdown wins before retry, keep the on-disk processing record for restart.
        fs::create_dir(&fault).unwrap();
        release.send(Outcome::Failed("second job failed".into())).unwrap();
        assert!(wait_until(Duration::from_secs(2), retired_without_commit));
        coordinator.running.store(false, Ordering::Release);
        fs::remove_dir(&fault).unwrap();
        coordinator.tick();
        assert_eq!(lock_queue(&coordinator.queue).state_of(&second), Some(FileJobState::Processing));
        coordinator.shutdown();
        let disk = FileQueue::load(&dir, 2).unwrap();
        assert_eq!(disk.state_of(&second), Some(FileJobState::Queued));
        fs::remove_dir_all(dir).unwrap();
    }

    /// 回归：worker panic 时 finish 不会执行，reap 必须落 failed 并释放 GPU。
    /// 旧代码忽略 join Err，任务永远停在 processing、GPU 永远归 File，队列卡死。
    struct PanickingWorker;

    impl Worker for PanickingWorker {
        fn run(&self, _ctx: JobContext) -> Outcome {
            panic!("file worker boom");
        }
    }

    #[test]
    fn worker_panic_fails_job_and_releases_gpu() {
        let dir = temp_dir("worker-panic");
        let mut config = Config::default();
        config.file.storage_dir = dir.clone();
        let config = SharedConfig::new(config);
        let state = Arc::new(Mutex::new(State::new()));
        lock_state(&state).set_rvc_status(Some(fake_rvc_status()));
        let services = Arc::new(Services::new(&config));
        let presets = test_presets(&config, &state, &services, &dir);
        let running = Arc::new(AtomicBool::new(true));
        let coordinator = Arc::new(
            FileCoordinator::new(
                config,
                state,
                services,
                presets,
                running,
                Arc::new(PanickingWorker),
            )
            .unwrap(),
        );
        let job_id = enqueue(&coordinator, "a.wav");
        // 临时文件残留：panic 收尾也要清掉。
        fs::write(coordinator.storage.decoded_path(&job_id), b"junk").unwrap();
        coordinator.tick();
        // 等到 GPU 释放（reap 收尾的最后一步）再断言：reap 先落 failed 态、
        // 后清临时/释放 GPU，只等终态会抢在清理之前断言（竞态）。
        assert!(
            wait_until(Duration::from_secs(2), || {
                coordinator.tick();
                lock_queue(&coordinator.queue).state_of(&job_id) == Some(FileJobState::Failed)
                    && lock_state(&coordinator.state).gpu_owner().is_none()
            }),
            "panic 后 reap 必须落 failed"
        );
        let job = lock_queue(&coordinator.queue).status(&job_id).unwrap();
        assert!(
            job.error.unwrap().contains("file worker boom"),
            "panic 原因必须可查询"
        );
        assert_eq!(lock_state(&coordinator.state).gpu_owner(), None);
        assert!(
            !coordinator.storage.decoded_path(&job_id).exists(),
            "panic 收尾也要清临时文件"
        );
        coordinator.shutdown();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// 安全网（pre 持续不可达）：本用例桩 services 无真 pre，失接管重断言
    /// 必然失败 → 两轮确认后带原因中止，worker 经取消检查点退出，落 failed
    /// 带可查原因、GPU 释放。pre 可达时走重断言恢复（见集成用例
    /// pre_restart_during_file_job_recovers_and_completes），不中止。
    #[test]
    fn lost_handoff_aborts_job_with_reason_and_frees_gpu() {
        let (coordinator, started, _release, dir) = setup("lost-handoff");
        let job_id = enqueue(&coordinator, "a.wav");
        coordinator.tick();
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        // 真实 worker 在 begin 成功后置位；桩 worker 不走数据面，此处代为置位。
        coordinator.handoff_active.store(true, Ordering::Release);
        lock_state(&coordinator.state).set_pre_status(Some(pre_status(false)));

        // 首轮 false 只确认不中止（可能是交接建立前的陈旧快照）。
        coordinator.tick();
        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_id),
            Some(FileJobState::Processing)
        );
        // 次轮仍 false → 中止。等到 GPU 释放（finish 最后一步）再断言终态。
        coordinator.tick();
        assert!(
            wait_until(Duration::from_secs(2), || {
                lock_queue(&coordinator.queue).state_of(&job_id) == Some(FileJobState::Failed)
                    && lock_state(&coordinator.state).gpu_owner().is_none()
            }),
            "失接管必须中止任务并释放 GPU（旧代码楔死在 processing）"
        );
        let job = lock_queue(&coordinator.queue).status(&job_id).unwrap();
        assert!(
            job.error.unwrap().contains("handoff lost"),
            "失接管原因必须可查询"
        );
        coordinator.shutdown();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// 检测门控不得误伤健康任务：decode 段 pre 尚未暂停（交接标志未置位），
    /// 以及置位后首轮 false 可能是交接建立前的陈旧快照——两者都不中止。
    #[test]
    fn lost_handoff_check_ignores_decode_and_stale_snapshot() {
        let (coordinator, started, release, dir) = setup("lost-handoff-immune");
        let job_id = enqueue(&coordinator, "a.wav");
        coordinator.tick();
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        lock_state(&coordinator.state).set_pre_status(Some(pre_status(false)));

        // decode 段（交接未建立）：file_mode=false 合法，多轮也不中止。
        for _ in 0..3 {
            coordinator.tick();
        }
        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_id),
            Some(FileJobState::Processing)
        );

        // 交接建立 + 首轮 false：只确认；次轮 pre 恢复 true 即清除嫌疑。
        coordinator.handoff_active.store(true, Ordering::Release);
        coordinator.tick();
        lock_state(&coordinator.state).set_pre_status(Some(pre_status(true)));
        coordinator.tick();
        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_id),
            Some(FileJobState::Processing)
        );

        release.send(Outcome::Completed).unwrap();
        assert!(
            wait_until(Duration::from_secs(2), || {
                lock_state(&coordinator.state).gpu_owner().is_none()
            }),
            "健康任务应正常收尾"
        );
        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_id),
            Some(FileJobState::Completed)
        );
        coordinator.shutdown();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// 回归（Important #1）：finish 快照保护集合与驱逐必须和 submit 串行。
    /// 旧代码 finish 不持 submit_lock：submit 的“入队 + 清在途标记”若落在 finish
    /// 快照之后、读在途标记之前，新排队任务的源副本既不在保护集合也不在在途标记里，
    /// 超限驱逐会删掉它，任务启动时报 source copy missing。
    /// 本测试持 submit_lock 模拟一个进行中的 submit，再放行 worker 触发 finish：
    /// 修复后 finish 必须阻塞在 submit_lock 上（任务保持 processing），旧代码则会
    /// 立即落终态并驱逐——据此断言串行化；随后释放锁，验证新任务源副本在驱逐后存活。
    #[test]
    fn finish_eviction_serializes_with_submit_and_protects_new_source() {
        let dir = temp_dir("evict-submit-race");
        let src_dir = temp_dir("evict-submit-race-src");
        let mut config = Config::default();
        config.file.storage_dir = dir.clone();
        config.file.storage_limit_bytes = 100;
        let config = SharedConfig::new(config);

        let state = Arc::new(Mutex::new(State::new()));
        lock_state(&state).set_rvc_status(Some(fake_rvc_status()));
        let services = Arc::new(Services::new(&config));
        let presets = test_presets(&config, &state, &services, &dir);
        let running = Arc::new(AtomicBool::new(true));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = Arc::new(StubWorker {
            started: started_tx,
            release: Mutex::new(release_rx),
        });
        let coordinator = Arc::new(
            FileCoordinator::new(config, state, services, presets, running, worker).unwrap(),
        );

        // 在队列快照中登记终态任务，再预置其旧文件供驱逐。
        let old_id = "job_0000000000000";
        {
            let mut queue = lock_queue(&coordinator.queue);
            queue.submit(old_id.to_string(), "old.wav".to_string(), "demo".to_string()).unwrap();
            queue.cancel(&coordinator.storage, old_id).unwrap();
        }
        let old = dir.join(format!("{old_id}.output.wav"));
        fs::write(&old, vec![0u8; 200]).unwrap();

        // 任务 A 进入 processing，worker 阻塞等放行。
        let job_a = enqueue(&coordinator, "a.wav");
        coordinator.tick();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            job_a
        );

        // 持 submit_lock 模拟进行中的 submit。新任务 B 的源文件较大且放在受管目录外，
        // 一旦失去保护就会被驱逐选中删除；放在目录外避免驱逐先删掉待复制的原始源。
        let submit_guard = coordinator
            .submit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let src_b = src_dir.join("b.wav");
        fs::write(&src_b, vec![0u8; 500]).unwrap();
        let submitter = {
            let coordinator = Arc::clone(&coordinator);
            let path = src_b.to_string_lossy().into_owned();
            thread::spawn(move || {
                coordinator.submit(FileSubmitRequest {
                    path,
                    model_id: Some("demo".to_string()),
                })
            })
        };

        // 放行 worker → finish 起跑。修复后它应阻塞在 submit_lock 上，A 保持 processing。
        release_tx
            .send(Outcome::Failed("done".to_string()))
            .unwrap();
        let settled_early = wait_until(Duration::from_millis(300), || {
            lock_queue(&coordinator.queue).state_of(&job_a) != Some(FileJobState::Processing)
        });
        assert!(
            !settled_early,
            "finish 必须等 submit_lock 释放后才能落终态/驱逐（旧代码会在此抢先驱逐）"
        );
        assert_eq!(
            lock_state(&coordinator.state).gpu_owner(),
            Some(Activity::File)
        );

        // 释放 submit_lock：submit 与 finish 串行推进，B 入队后受未完成任务保护。
        drop(submit_guard);
        let reply = submitter.join().unwrap().unwrap();
        let job_b = reply["job_id"].as_str().unwrap().to_string();
        coordinator.shutdown();

        assert_eq!(
            lock_queue(&coordinator.queue).state_of(&job_b),
            Some(FileJobState::Queued)
        );
        assert!(
            coordinator.storage.source_path(&job_b).is_some(),
            "新排队任务的源副本必须在驱逐后存活"
        );
        assert!(
            !old.exists(),
            "驱逐应已删除最旧的已完成文件（证明驱逐确实运行）"
        );
        drop(coordinator);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&src_dir).unwrap();
    }
}
