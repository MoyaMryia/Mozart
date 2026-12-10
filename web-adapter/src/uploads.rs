use std::{collections::{HashMap, VecDeque}, fs::{self, File, OpenOptions}, io::Write, os::fd::AsRawFd, os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt}, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

use axum::{extract::{multipart::Field, FromRequest, Multipart, Request}, http::{header, HeaderValue, StatusCode}, response::{IntoResponse, Response}, Json};
use mozart_core::{config::WebAdapterConfig, ctl::{self, schema, MAX_BODY_BYTES}, model_meta::{VoiceHint, MODEL_AVATAR_MAX_BYTES}};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

use crate::{error::{control, ApiError}, rpc::RpcClient};

const MAX_ACKNOWLEDGED_JOBS: usize = 512;
const PASSIVE_RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
const ACK_JOBS_FILE: &str = ".mozart-acknowledged-jobs.json";
const ACK_JOBS_TMP: &str = ".mozart-acknowledged-jobs.tmp";

#[derive(Clone, Serialize, Deserialize)]
struct Peer {
    boot_id: String,
    pid: i32,
    starttime: String,
    source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submitted_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    excluded_job_ids: Vec<String>,
}

impl Peer {
    fn same_instance(&self, other: &Peer) -> bool {
        self.boot_id == other.boot_id && self.pid == other.pid && self.starttime == other.starttime
    }

    fn is_reconcilable_file_submit(&self) -> bool {
        self.command == Some(ctl::DAEMON_FILE_SUBMIT)
            && self.submitted_unix_ms.is_some()
            && self.source_file_name().is_some()
    }

    fn source_file_name(&self) -> Option<&str> {
        Path::new(&self.source).file_name().and_then(|n| n.to_str())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct AcknowledgedStore {
    #[serde(default)]
    jobs: VecDeque<String>,
    #[serde(default)]
    last_submitted_unix_ms: u64,
}

fn load_acknowledged_store(dir: &Path) -> Result<AcknowledgedStore, String> {
    let path = dir.join(ACK_JOBS_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(AcknowledgedStore::default()),
        Err(err) => {
            eprintln!("failed to read {}: {err}", path.display());
            return Err(format!("读取已确认任务记录失败（{:?}）", err.kind()));
        }
    };
    serde_json::from_slice(&bytes).map_err(|err| {
        eprintln!("failed to parse {}: {err}", path.display());
        "解析已确认任务记录失败".to_string()
    })
}

fn save_acknowledged_store(dir: &Path, store: &AcknowledgedStore) -> std::io::Result<()> {
    let tmp = dir.join(ACK_JOBS_TMP);
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    serde_json::to_writer(&mut file, store).map_err(std::io::Error::other)?;
    file.flush()?;
    file.sync_all()?;
    fs::rename(&tmp, dir.join(ACK_JOBS_FILE))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn retained_reason(command: Option<u16>) -> String {
    if command == Some(ctl::DAEMON_FILE_SUBMIT) {
        "提交结果未知，等待确认任务状态或原 daemon 实例退出".into()
    } else {
        "提交结果未知，等待原 daemon 实例退出".into()
    }
}

struct Retained {
    peer: Option<Peer>,
    reason: String,
    initializing: Option<((u64, u64), bool)>,
    identity_missing: bool,
    reclaiming: bool,
}

impl Retained {
    fn is_reconcilable_file_submit(&self) -> bool {
        !self.reclaiming
            && self.initializing.is_none()
            && !self.identity_missing
            && self.peer.as_ref().is_some_and(Peer::is_reconcilable_file_submit)
    }
}

#[derive(Default)]
struct State {
    active: usize,
    retained: HashMap<PathBuf, Retained>,
    acknowledged_file_jobs: VecDeque<String>,
    last_submitted_unix_ms: u64,
    ack_store_degraded: Option<String>,
}

impl State {
    fn record_acknowledged_job(&mut self, job_id: String) -> AcknowledgedStore {
        if !self.acknowledged_file_jobs.iter().any(|existing| existing == &job_id) {
            if self.acknowledged_file_jobs.len() >= MAX_ACKNOWLEDGED_JOBS {
                self.acknowledged_file_jobs.pop_front();
            }
            self.acknowledged_file_jobs.push_back(job_id);
        }
        AcknowledgedStore {
            jobs: self.acknowledged_file_jobs.clone(),
            last_submitted_unix_ms: self.last_submitted_unix_ms,
        }
    }

    fn next_submit_timestamp(&mut self) -> u64 {
        let ts = now_unix_ms().max(self.last_submitted_unix_ms);
        self.last_submitted_unix_ms = ts;
        ts
    }
}

pub struct UploadStore {
    dir: PathBuf,
    _lock: File,
    max: usize,
    timeout: Duration,
    rpc: RpcClient,
    state: Mutex<State>,
    reconcile_lock: Arc<tokio::sync::Mutex<()>>,
    last_passive_reconcile: Mutex<Option<Instant>>,
}

fn internal(e: impl std::fmt::Display) -> ApiError { ApiError::code("Internal", format!("上传存储失败：{e}")) }
fn bad(e: impl std::fmt::Display) -> ApiError { ApiError::code("BadRequest", format!("multipart 无效：{e}")) }
const OWNER_FILE: &str = ".mozart-upload-owner";
const OWNER_MARKER: &[u8] = b"mozart-web-adapter-upload-v1\n";
const SLOT_SOURCE: &str = "source";
const SLOT_INDEX: &str = "index";
const SLOT_AVATAR: &str = "avatar";
const UPLOAD_SLOTS: [&str; 3] = [SLOT_SOURCE, SLOT_INDEX, SLOT_AVATAR];

// A directory name alone is not evidence that it belongs to the adapter.
fn owned(path: &std::path::Path) -> std::io::Result<bool> {
    let meta = match fs::symlink_metadata(path.join(OWNER_FILE)) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_file() { return Ok(false); }
    Ok(fs::read(path.join(OWNER_FILE))? == OWNER_MARKER)
}

fn cleanup(path: &std::path::Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.file_type().is_dir() => return Err(std::io::Error::other("上传路径不是目录")),
        Ok(_) => {},
    }
    if !owned(path)? { return Err(std::io::Error::other("上传目录缺少有效的所有权标记")); }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if kind.is_dir() && name.to_str().is_some_and(|slot| UPLOAD_SLOTS.contains(&slot)) {
            let mut count = 0;
            for source in fs::read_dir(entry.path())? {
                let source = source?;
                count += 1;
                if count > 1 || !source.file_type()?.is_file() {
                    return Err(std::io::Error::other("上传源目录包含未知内容"));
                }
            }
        } else if !(kind.is_file() && (name == OWNER_FILE || name == "manifest.json" || name == "manifest.tmp")) {
            return Err(std::io::Error::other("上传目录包含未知内容"));
        }
    }
    // Keep the marker until every other entry is gone, including after partial failures.
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name() == OWNER_FILE { continue; }
        if entry.file_type()?.is_dir() { fs::remove_dir_all(entry.path())?; }
        else { fs::remove_file(entry.path())?; }
    }
    fs::remove_file(path.join(OWNER_FILE))?;
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Preserve ownership evidence if removing the now-empty directory fails.
            let mut marker = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path.join(OWNER_FILE))?;
            marker.write_all(OWNER_MARKER)?;
            marker.sync_all()?;
            File::open(path)?.sync_all()?;
            Err(e)
        }
    }
}

// Only directories created by this process can use this path. Never recurse or
// remove entries other than the marker created during initialization.
fn cleanup_initializing(path: &std::path::Path, identity: (u64, u64), marker_created: bool) -> std::io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_dir() || (meta.dev(), meta.ino()) != identity {
        return Err(std::io::Error::other("初始化上传目录的身份已改变"));
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !marker_created || entry.file_name() != OWNER_FILE || !entry.file_type()?.is_file() {
            return Err(std::io::Error::other("初始化上传目录包含未知内容"));
        }
    }
    match fs::remove_file(path.join(OWNER_FILE)) {
        Ok(()) => {},
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        Err(e) => return Err(e),
    }
    fs::remove_dir(path)
}

fn initialize(store: &UploadStore, dir: tempfile::TempDir) -> Result<PathBuf, ApiError> {
    let path = dir.path().to_owned();
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) => {
            let path = dir.keep();
            store.state.lock().unwrap().retained.insert(path.clone(), Retained {
                peer: None, initializing: None, identity_missing: true, reclaiming: false,
                reason: format!("读取初始化目录身份失败：{error}；尚未接收源文件，请检查并移除该空目录后重试：{}", path.display()),
            });
            return Err(internal(error));
        }
    };
    let identity = (meta.dev(), meta.ino());
    let mut marker_created = false;
    let result = (|| -> std::io::Result<()> {
        let mut marker = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path.join(OWNER_FILE))?;
        marker_created = true;
        marker.write_all(OWNER_MARKER)?;
        marker.sync_all()?;
        File::open(&path)?.sync_all()?;
        File::open(&store.dir)?.sync_all()?;
        Ok(())
    })();
    // Disable TempDir's implicit cleanup: failures must be recorded and retried.
    let path = dir.keep();
    match result {
        Ok(()) => Ok(path),
        Err(error) => {
            if let Err(cleanup_error) = cleanup_initializing(&path, identity, marker_created) {
                store.state.lock().unwrap().retained.insert(path, Retained {
                    peer: None, initializing: Some((identity, marker_created)), identity_missing: false, reclaiming: false,
                    reason: format!("初始化上传目录失败：{error}；清理上传目录失败：{cleanup_error}"),
                });
            }
            Err(internal(error))
        }
    }
}

fn read_boot() -> std::io::Result<String> { Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_owned()) }
fn starttime(pid: i32) -> std::io::Result<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let tail = stat.rsplit_once(')').ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid proc stat"))?.1;
    tail.split_whitespace().nth(19).map(str::to_owned).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing process start time"))
}
fn peer_for(fd: i32) -> std::io::Result<Peer> {
    // SAFETY: ucred contains integer fields, for which zero is valid.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len are writable buffers of the declared size.
    if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) } != 0 { return Err(std::io::Error::last_os_error()); }
    Ok(Peer {
        boot_id: read_boot()?,
        pid: cred.pid,
        starttime: starttime(cred.pid)?,
        source: String::new(),
        extra_sources: Vec::new(),
        command: None,
        model_id: None,
        submitted_unix_ms: None,
        excluded_job_ids: Vec::new(),
    })
}
fn exited(peer: &Peer) -> std::io::Result<bool> {
    if read_boot()? != peer.boot_id { return Ok(true); }
    match starttime(peer.pid) {
        Ok(start) => Ok(start != peer.starttime),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

fn ensure_private_upload_dir(raw: &std::path::Path) -> Result<PathBuf, ApiError> {
    use std::os::unix::fs::DirBuilderExt;
    let dir: PathBuf = raw.components().collect();
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    let created = match builder.create(&dir) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)
                    .map_err(|err| internal(format!("创建上传父目录 {} 失败：{err}", parent.display())))?;
            }
            match builder.create(&dir) {
                Ok(()) => true,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(err) => return Err(internal(format!("创建上传目录 {} 失败：{err}", dir.display()))),
            }
        }
        Err(e) => return Err(internal(format!("创建上传目录 {} 失败：{e}", dir.display()))),
    };
    if created {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| internal(format!("设置上传目录 {} 权限失败：{e}", dir.display())))?;
    }
    let meta = fs::symlink_metadata(&dir)
        .map_err(|e| internal(format!("读取上传目录 {} 元数据失败：{e}", dir.display())))?;
    if meta.file_type().is_symlink() {
        return Err(internal(format!("上传目录 {} 不能是符号链接", dir.display())));
    }
    if !meta.file_type().is_dir() {
        return Err(internal(format!("上传路径 {} 不是目录", dir.display())));
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(internal(format!(
            "上传目录 {} 属主 uid={} 与当前用户 uid={} 不一致",
            dir.display(),
            meta.uid(),
            euid
        )));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(internal(format!(
            "上传目录 {} 权限为 {:04o}，必须为当前用户私有 0700（请执行 chmod 700 后重试）",
            dir.display(),
            mode
        )));
    }
    Ok(dir)
}

impl UploadStore {
    pub fn new(config: &WebAdapterConfig, rpc: RpcClient) -> Result<Arc<Self>, ApiError> {
        let dir = ensure_private_upload_dir(&config.web.upload_dir)?;
        let lock = OpenOptions::new().read(true).write(true).create(true).mode(0o600).open(dir.join(".lock")).map_err(internal)?;
        // SAFETY: lock owns a valid descriptor during this call.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 { return Err(internal("上传目录已由其他实例占用")); }
        let (ack_store, ack_store_degraded) = match load_acknowledged_store(&dir) {
            Ok(loaded) => (loaded, None),
            Err(reason) => (AcknowledgedStore::default(), Some(reason)),
        };
        let initial_state = State {
            active: 0,
            retained: HashMap::new(),
            acknowledged_file_jobs: ack_store.jobs,
            last_submitted_unix_ms: ack_store.last_submitted_unix_ms,
            ack_store_degraded,
        };
        let store = Arc::new(Self {
            dir,
            _lock: lock,
            max: config.web.max_concurrent_uploads,
            timeout: Duration::from_millis(config.web.upload_timeout_ms),
            rpc,
            state: Mutex::new(initial_state),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_passive_reconcile: Mutex::new(None),
        });
        for entry in fs::read_dir(&store.dir).map_err(internal)? {
            let entry = entry.map_err(internal)?;
            if !entry.file_type().map_err(internal)?.is_dir() { continue; }
            let path = entry.path();
            if !owned(&path).map_err(internal)? { continue; }
            let manifest = path.join("manifest.json");
            match fs::read(&manifest) {
                Ok(bytes) => {
                    let peer = serde_json::from_slice::<Peer>(&bytes).map_err(|e| internal(format!("解析上传记录 {} 失败：{e}", manifest.display())))?;
                    let reason = retained_reason(peer.command);
                    store.state.lock().unwrap().retained.insert(path, Retained { peer: Some(peer), reason, initializing: None, identity_missing: false, reclaiming: false });
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if let Err(e) = cleanup(&path) { store.state.lock().unwrap().retained.insert(path, Retained { peer: None, reason: format!("清理上传目录失败：{e}"), initializing: None, identity_missing: false, reclaiming: false }); }
                }
                Err(e) => return Err(internal(format!("读取上传记录 {} 失败：{e}", manifest.display()))),
            }
        }
        store.reap();
        Ok(store)
    }

    fn reap(&self) {
        let mut state = self.state.lock().unwrap();
        let mut paths = Vec::new();
        for (path, retained) in &mut state.retained {
            if retained.reclaiming {
                continue;
            }
            if retained.identity_missing {
                match fs::symlink_metadata(path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => paths.push(path.clone()),
                    Err(error) => retained.reason = format!("检查初始化隔离目录失败：{error}；恢复访问后检查并移除目录：{}", path.display()),
                    Ok(_) => {},
                }
                continue;
            }
            if let Some(peer) = &retained.peer {
                match exited(peer) {
                    Ok(true) => paths.push(path.clone()),
                    Ok(false) => {},
                    Err(e) => retained.reason = format!("检查原 daemon 实例失败：{e}"),
                }
            } else {
                paths.push(path.clone());
            }
        }
        for path in paths {
            let retained = state.retained.get(&path).unwrap();
            let result = match retained.initializing {
                Some((identity, marker_created)) => cleanup_initializing(&path, identity, marker_created),
                None => cleanup(&path),
            };
            match result {
                Ok(()) => { state.retained.remove(&path); }
                Err(e) => { if let Some(r) = state.retained.get_mut(&path) { r.reason = format!("清理上传目录失败：{e}"); } }
            }
        }
    }

    pub fn health(&self) -> Value {
        self.reap();
        let state = self.state.lock().unwrap();
        json!({"active":state.active,"retained":state.retained.len(),"reasons":state.retained.values().map(|r| r.reason.clone()).collect::<Vec<_>>()})
    }

    fn has_reconcilable_retained(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.retained.values().any(Retained::is_reconcilable_file_submit)
    }

    /// Non-blocking, single-flight, rate-limited background trigger used by `/api/v1/health`
    /// so health checks never stall on `daemon.sock` or disk cleanup.
    pub fn trigger_reconcile(self: &Arc<Self>) {
        if !self.has_reconcilable_retained() {
            return;
        }
        let Ok(permit) = self.reconcile_lock.clone().try_lock_owned() else {
            return;
        };
        {
            let mut last = self.last_passive_reconcile.lock().unwrap();
            if last.is_some_and(|at| at.elapsed() < PASSIVE_RECONCILE_INTERVAL) {
                return;
            }
            *last = Some(Instant::now());
        }
        let store = self.clone();
        tokio::spawn(async move {
            store.reconcile_locked(permit).await;
        });
    }

    /// Single-flight reconciliation for retained `DAEMON_FILE_SUBMIT` entries.
    /// Reclaims exited peers locally first, then probes `daemon` (`DAEMON_FILE_LIST`)
    /// when safe to confirm without waiting for `daemon` to exit.
    pub async fn reconcile(&self) {
        self.reap();
        if !self.has_reconcilable_retained() {
            return;
        }
        let permit = self.reconcile_lock.clone().lock_owned().await;
        self.reconcile_locked(permit).await;
    }

    async fn reconcile_locked(&self, _permit: tokio::sync::OwnedMutexGuard<()>) {
        self.reap();
        {
            let mut state = self.state.lock().unwrap();
            if !state.retained.values().any(Retained::is_reconcilable_file_submit) {
                return;
            }
            if let Some(reason) = state.ack_store_degraded.clone() {
                for retained in state.retained.values_mut() {
                    if retained.is_reconcilable_file_submit() {
                        retained.reason = format!("提交结果未知，{reason}，保守等待原 daemon 实例退出");
                    }
                }
                return;
            }
            // Skip probing while any upload is actively in flight to avoid racing with an
            // unrecorded concurrent `DAEMON_FILE_SUBMIT` that has not yet returned its `job_id`.
            if state.active > 0 {
                return;
            }
        }

        let rpc = self.rpc.clone();
        let probe = tokio::task::spawn_blocking(
            move || -> Result<(Peer, Vec<schema::FileJob>), (String, String)> {
                let mut session = rpc
                    .connect(ctl::DAEMON_FILE_LIST)
                    .map_err(|e| (format!("connect: {e}"), format!("连接 daemon 失败（{}）", e.code)))?;
                let live_peer = peer_for(session.conn.as_raw_fd()).map_err(|e| {
                    (format!("peercred: {e}"), format!("读取 daemon 进程身份失败（{:?}）", e.kind()))
                })?;
                let response = session
                    .call(ctl::DAEMON_FILE_LIST, json!({}))
                    .map_err(|(e, _)| (format!("call: {e}"), format!("查询文件任务列表失败（{}）", e.code)))?;
                if response.status != "ok" {
                    return Err((
                        format!("remote {}: {}", response.code, response.reason),
                        format!("daemon 拒绝任务列表查询（{}）", response.code),
                    ));
                }
                let jobs_val = response.data.get("jobs").cloned().ok_or_else(|| {
                    ("missing jobs array".to_string(), "任务列表响应缺少 jobs 字段".to_string())
                })?;
                let jobs: Vec<schema::FileJob> = serde_json::from_value(jobs_val)
                    .map_err(|e| (format!("parse jobs: {e}"), "任务列表响应结构无效".to_string()))?;
                Ok((live_peer, jobs))
            },
        )
        .await;

        let (live_peer, jobs) = match probe {
            Ok(Ok(result)) => result,
            Ok(Err((log_detail, summary))) => {
                eprintln!("retained upload reconcile probe failed: {log_detail}");
                self.set_reconcilable_reason(format!("提交结果未知，{summary}，等待确认任务状态或原 daemon 实例退出"));
                return;
            }
            Err(join_err) => {
                eprintln!("retained upload reconcile task failed: {join_err}");
                let summary = if join_err.is_cancelled() {
                    "任务列表探测被取消"
                } else {
                    "任务列表探测任务异常终止"
                };
                self.set_reconcilable_reason(format!("提交结果未知，{summary}，等待确认任务状态或原 daemon 实例退出"));
                return;
            }
        };

        let (to_clean, ack_snapshot) = {
            let mut state = self.state.lock().unwrap();
            // Re-check after awaiting the probe: if a concurrent upload started or exclusion
            // persistence degraded in the meantime, defer cleanup to the next quiescent round.
            if state.active > 0 || state.ack_store_degraded.is_some() {
                return;
            }
            let candidates: Vec<ReconcileCandidate> = state
                .retained
                .iter_mut()
                .filter_map(|(path, retained)| {
                    if !retained.is_reconcilable_file_submit() {
                        return None;
                    }
                    let peer = retained.peer.as_ref()?;
                    if !peer.same_instance(&live_peer) {
                        return None;
                    }
                    retained.reason = retained_reason(peer.command);
                    Some(ReconcileCandidate {
                        path: path.clone(),
                        file_name: peer.source_file_name()?.to_owned(),
                        model_id: peer.model_id.clone(),
                        submitted_unix_ms: peer.submitted_unix_ms?,
                        excluded_job_ids: peer.excluded_job_ids.clone(),
                    })
                })
                .collect();
            let confirmed = match_retained_file_submits(&candidates, &jobs, &state.acknowledged_file_jobs);
            if confirmed.is_empty() {
                return;
            }
            let mut paths = Vec::with_capacity(confirmed.len());
            let mut snapshot = None;
            for (path, job_id) in confirmed {
                if let Some(retained) = state.retained.get_mut(&path) {
                    retained.reclaiming = true;
                }
                snapshot = Some(state.record_acknowledged_job(job_id));
                paths.push(path);
            }
            (paths, snapshot)
        };

        // Run disk persistence and directory cleanup off the Tokio worker and outside `state` mutex.
        let dir = self.dir.clone();
        let paths_for_task = to_clean.clone();
        let cleanup_task = tokio::task::spawn_blocking(move || {
            let save_err = ack_snapshot
                .as_ref()
                .and_then(|snap| save_acknowledged_store(&dir, snap).err());
            let results: Vec<(PathBuf, std::io::Result<()>)> = paths_for_task
                .into_iter()
                .map(|path| {
                    let res = cleanup(&path);
                    (path, res)
                })
                .collect();
            (save_err, results)
        })
        .await;

        let mut state = self.state.lock().unwrap();
        match cleanup_task {
            Ok((save_err, results)) => {
                if let Some(err) = save_err {
                    eprintln!("failed to persist acknowledged jobs: {err}");
                    state.ack_store_degraded = Some(format!("写入已确认任务记录失败（{:?}）", err.kind()));
                }
                for (path, result) in results {
                    match result {
                        Ok(()) => {
                            state.retained.remove(&path);
                        }
                        Err(err) => {
                            if let Some(retained) = state.retained.get_mut(&path) {
                                retained.reclaiming = false;
                                retained.peer = None;
                                retained.reason = format!("清理上传目录失败：{err}");
                            }
                        }
                    }
                }
            }
            Err(join_err) => {
                eprintln!("retained upload cleanup task failed: {join_err}");
                let reason = if join_err.is_cancelled() {
                    "清理上传目录任务被取消"
                } else {
                    "清理上传目录任务异常终止"
                };
                for path in to_clean {
                    if let Some(retained) = state.retained.get_mut(&path) {
                        retained.reclaiming = false;
                        retained.peer = None;
                        retained.reason = reason.into();
                    }
                }
            }
        }
    }

    fn set_reconcilable_reason(&self, reason: String) {
        let mut state = self.state.lock().unwrap();
        for retained in state.retained.values_mut() {
            if retained.is_reconcilable_file_submit() {
                retained.reason = reason.clone();
            }
        }
    }

    fn acquire_slot(self: &Arc<Self>) -> Result<UploadGuard, ApiError> {
        self.reap();
        {
            let mut state = self.state.lock().unwrap();
            // Initialization quarantines contain no source data and reserve no transfer slot.
            let reserved = state.retained.values().filter(|record| record.initializing.is_none() && !record.identity_missing).count();
            if state.active + reserved >= self.max { return Err(ApiError::code("UploadBusy", "上传并发额度已满")); }
            state.active += 1;
        }
        Ok(UploadGuard { store: self.clone(), path: None, retain: None })
    }

    async fn acquire_slot_async(self: &Arc<Self>) -> Result<UploadGuard, ApiError> {
        match self.acquire_slot() {
            Ok(guard) => Ok(guard),
            Err(err) if err.code == "UploadBusy" && self.has_reconcilable_retained() => {
                self.reconcile().await;
                self.acquire_slot()
            }
            Err(err) => Err(err),
        }
    }

    fn ensure_dir(&self, guard: &mut UploadGuard) -> Result<PathBuf, ApiError> {
        if let Some(path) = &guard.path {
            return Ok(path.clone());
        }
        let dir = tempfile::Builder::new().prefix("upload-").tempdir_in(&self.dir).map_err(internal)?;
        let path = initialize(self, dir)?;
        guard.path = Some(path.clone());
        Ok(path)
    }

    async fn write_slot_file(
        &self,
        guard: &mut UploadGuard,
        slot: &str,
        field: &mut Field<'_>,
        total_bytes: &mut u64,
        total_limit: u64,
        total_limit_msg: &'static str,
        file_limit: Option<(u64, &'static str)>,
    ) -> Result<PathBuf, ApiError> {
        let name = validate_upload_filename(field)?;
        let dir = self.ensure_dir(guard)?;
        let slot_dir = dir.join(slot);
        fs::create_dir(&slot_dir).map_err(internal)?;
        fs::set_permissions(&slot_dir, fs::Permissions::from_mode(0o700)).map_err(internal)?;
        let target = slot_dir.join(name);
        let mut out = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&target)
            .await
            .map_err(internal)?;
        let mut file_bytes = 0u64;
        while let Some(chunk) = field.chunk().await.map_err(bad)? {
            let chunk_len = chunk.len() as u64;
            if let Some((max_file, msg)) = file_limit {
                file_bytes = file_bytes
                    .checked_add(chunk_len)
                    .ok_or_else(|| ApiError::code("PayloadTooLarge", msg))?;
                if file_bytes > max_file {
                    return Err(ApiError::code("PayloadTooLarge", msg));
                }
            }
            *total_bytes = total_bytes
                .checked_add(chunk_len)
                .ok_or_else(|| ApiError::code("PayloadTooLarge", total_limit_msg))?;
            if *total_bytes > total_limit {
                return Err(ApiError::code("PayloadTooLarge", total_limit_msg));
            }
            out.write_all(&chunk).await.map_err(internal)?;
        }
        out.flush().await.map_err(internal)?;
        drop(out);
        Ok(target)
    }

    pub async fn handle(self: Arc<Self>, request: Request) -> Result<Response, ApiError> {
        ensure_multipart_header(&request)?;
        let mut guard = self.acquire_slot_async().await?;
        let receive = async {
            let status = self.rpc.data(ctl::DAEMON_GET_STATUS, json!({})).await?;
            let limit = status.get("file_limits").and_then(|v| v.get("max_upload_bytes")).and_then(Value::as_u64)
                .ok_or_else(|| ApiError::code("Unsupported", "daemon 未提供生效的上传大小上限"))?;
            let mut multipart = extract_multipart(request).await?;
            let mut file_path = None;
            let mut model_id: Option<String> = None;
            let mut size = 0u64;
            let mut text_bytes = 0usize;
            while let Some(mut field) = multipart.next_field().await.map_err(bad)? {
                match field.name() {
                    Some("file") => {
                        if file_path.is_some() { return Err(bad("重复 file 字段")); }
                        file_path = Some(self.write_slot_file(&mut guard, SLOT_SOURCE, &mut field, &mut size, limit, "文件超过上传上限", None).await?);
                    }
                    Some("model_id") => {
                        if model_id.is_some() { return Err(bad("重复 model_id 字段")); }
                        model_id = Some(read_text_field(&mut field, &mut text_bytes).await?);
                    }
                    _ => return Err(bad("未知字段")),
                }
            }
            Ok((file_path.ok_or_else(|| bad("缺少 file 字段"))?, model_id))
        };
        let (file, model) = tokio::time::timeout(self.timeout, receive).await.map_err(|_| ApiError::code("UploadTimeout", "接收上传超时"))??;
        let mut body = json!({"path": file});
        if let Some(model_ref) = &model { body["model_id"] = json!(model_ref); }
        let store = self.clone();
        // Move the entire guard into the blocking task, independent of HTTP cancellation.
        tokio::task::spawn_blocking(move || {
            guard.commit(ctl::DAEMON_FILE_SUBMIT, model, body, file, Vec::new(), |response| {
                let invalid = || ApiError::code("BadGateway", "受理响应结构无效；提交结果未知，请查询状态");
                let job = response.data.get("job_id").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(invalid)?;
                response.data.get("state").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(invalid)?;
                response.data.get("queue_position").and_then(Value::as_u64).ok_or_else(invalid)?;
                let ack_snapshot = store.state.lock().unwrap().record_acknowledged_job(job.to_owned());
                if let Err(err) = save_acknowledged_store(&store.dir, &ack_snapshot) {
                    eprintln!("failed to persist acknowledged jobs: {err}");
                    store.state.lock().unwrap().ack_store_degraded =
                        Some(format!("写入已确认任务记录失败（{:?}）", err.kind()));
                }
                let encoded: String = url::form_urlencoded::byte_serialize(job.as_bytes()).collect();
                let location = HeaderValue::from_str(&format!("/api/v1/files/{encoded}")).map_err(internal)?;
                Ok((StatusCode::ACCEPTED, [(header::LOCATION, location)], Json(response)).into_response())
            })
        })
        .await.map_err(|e| ApiError::code("Internal", format!("上传提交任务失败：{e}")))?
    }

    pub async fn handle_model_import(self: Arc<Self>, request: Request) -> Result<Response, ApiError> {
        ensure_multipart_header(&request)?;
        let mut guard = self.acquire_slot_async().await?;
        let receive = async {
            let status = self.rpc.data(ctl::DAEMON_GET_STATUS, json!({})).await?;
            let limit = status
                .get("model_import")
                .and_then(|v| v.get("max_upload_bytes"))
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .ok_or_else(|| ApiError::code("Unsupported", "daemon 未提供生效的模型导入上传大小上限"))?;
            let mut multipart = extract_multipart(request).await?;
            let mut file_path: Option<PathBuf> = None;
            let mut index_path: Option<PathBuf> = None;
            let mut avatar_path: Option<PathBuf> = None;
            let mut model_id: Option<String> = None;
            let mut display_name: Option<String> = None;
            let mut tags: Option<Vec<String>> = None;
            let mut note: Option<String> = None;
            let mut voice_hint: Option<Option<VoiceHint>> = None;
            let mut source: Option<String> = None;
            let mut confirm_stop_services: Option<bool> = None;
            let mut total_bytes = 0u64;
            let mut text_bytes = 0usize;
            while let Some(mut field) = multipart.next_field().await.map_err(bad)? {
                match field.name() {
                    Some("file") => {
                        if file_path.is_some() { return Err(bad("重复 file 字段")); }
                        file_path = Some(self.write_slot_file(&mut guard, SLOT_SOURCE, &mut field, &mut total_bytes, limit, "模型导入文件合计超过上传上限", None).await?);
                    }
                    Some("index") => {
                        if index_path.is_some() { return Err(bad("重复 index 字段")); }
                        index_path = Some(self.write_slot_file(&mut guard, SLOT_INDEX, &mut field, &mut total_bytes, limit, "模型导入文件合计超过上传上限", None).await?);
                    }
                    Some("avatar") => {
                        if avatar_path.is_some() { return Err(bad("重复 avatar 字段")); }
                        avatar_path = Some(self.write_slot_file(
                            &mut guard,
                            SLOT_AVATAR,
                            &mut field,
                            &mut total_bytes,
                            limit,
                            "模型导入文件合计超过上传上限",
                            Some((MODEL_AVATAR_MAX_BYTES as u64, "头像文件超过上传上限")),
                        ).await?);
                    }
                    Some("model_id") => {
                        if model_id.is_some() { return Err(bad("重复 model_id 字段")); }
                        model_id = Some(read_text_field(&mut field, &mut text_bytes).await?);
                    }
                    Some("display_name") => {
                        if display_name.is_some() { return Err(bad("重复 display_name 字段")); }
                        display_name = Some(read_text_field(&mut field, &mut text_bytes).await?);
                    }
                    Some("tags") => {
                        if tags.is_some() { return Err(bad("重复 tags 字段")); }
                        let raw = read_text_field(&mut field, &mut text_bytes).await?;
                        let parsed: Vec<String> = serde_json::from_str(&raw)
                            .map_err(|e| bad(format!("tags 必须为 JSON 字符串数组：{e}")))?;
                        tags = Some(parsed);
                    }
                    Some("note") => {
                        if note.is_some() { return Err(bad("重复 note 字段")); }
                        note = Some(read_text_field(&mut field, &mut text_bytes).await?);
                    }
                    Some("voice_hint") => {
                        if voice_hint.is_some() { return Err(bad("重复 voice_hint 字段")); }
                        let raw = read_text_field(&mut field, &mut text_bytes).await?;
                        let trimmed = raw.trim();
                        voice_hint = Some(if trimmed.is_empty() {
                            None
                        } else {
                            Some(VoiceHint::parse(trimmed).map_err(bad)?)
                        });
                    }
                    Some("source") => {
                        if source.is_some() { return Err(bad("重复 source 字段")); }
                        source = Some(read_text_field(&mut field, &mut text_bytes).await?);
                    }
                    Some("confirm_stop_services") => {
                        if confirm_stop_services.is_some() { return Err(bad("重复 confirm_stop_services 字段")); }
                        let raw = read_text_field(&mut field, &mut text_bytes).await?;
                        let parsed = match raw.as_str() {
                            "true" => true,
                            "false" => false,
                            _ => return Err(bad("confirm_stop_services 必须为 true 或 false")),
                        };
                        confirm_stop_services = Some(parsed);
                    }
                    _ => return Err(bad("未知字段")),
                }
            }
            let file_path = file_path.ok_or_else(|| bad("缺少 file 字段"))?;
            let confirm_stop_services = confirm_stop_services.ok_or_else(|| bad("缺少 confirm_stop_services 字段"))?;
            let meta = schema::ModelMetaInput { display_name, tags, note, voice_hint, source };
            let payload = schema::ModelImportSubmitRequest {
                source_path: path_to_utf8_string(&file_path)?,
                index_path: index_path.as_deref().map(path_to_utf8_string).transpose()?,
                model_id,
                meta: (!meta.is_empty()).then_some(meta),
                avatar_path: avatar_path.as_deref().map(path_to_utf8_string).transpose()?,
                tier: None,
                item_id: None,
                sculptor_params: None,
                confirm_stop_services,
            };
            let body = serde_json::to_value(payload).map_err(internal)?;
            let mut extras = Vec::new();
            if let Some(path) = index_path { extras.push(path); }
            if let Some(path) = avatar_path { extras.push(path); }
            Ok((file_path, extras, body))
        };
        let (primary, extras, body) = tokio::time::timeout(self.timeout, receive)
            .await
            .map_err(|_| ApiError::code("UploadTimeout", "接收上传超时"))??;
        tokio::task::spawn_blocking(move || {
            guard.commit(ctl::DAEMON_MODEL_IMPORT_SUBMIT, None, body, primary, extras, |response| {
                let invalid = || ApiError::code("BadGateway", "受理响应结构无效；提交结果未知，请查询状态");
                let data: schema::ModelImportSubmitData = serde_json::from_value(response.data.clone()).map_err(|_| invalid())?;
                if data.job_id.is_empty() || data.model_id.is_empty() {
                    return Err(invalid());
                }
                Ok((StatusCode::ACCEPTED, Json(response)).into_response())
            })
        })
        .await.map_err(|e| ApiError::code("Internal", format!("上传提交任务失败：{e}")))?
    }

    pub async fn handle_avatar_upload(self: Arc<Self>, model_id: String, request: Request) -> Result<Response, ApiError> {
        ensure_multipart_header(&request)?;
        let mut guard = self.acquire_slot_async().await?;
        let receive = async {
            let mut multipart = extract_multipart(request).await?;
            let mut avatar_path: Option<PathBuf> = None;
            let mut avatar_bytes = 0u64;
            while let Some(mut field) = multipart.next_field().await.map_err(bad)? {
                match field.name() {
                    Some("avatar") => {
                        if avatar_path.is_some() { return Err(bad("重复 avatar 字段")); }
                        avatar_path = Some(self.write_slot_file(&mut guard, SLOT_AVATAR, &mut field, &mut avatar_bytes, MODEL_AVATAR_MAX_BYTES as u64, "头像文件超过上传上限", None).await?);
                    }
                    _ => return Err(bad("未知字段")),
                }
            }
            let avatar_path = avatar_path.ok_or_else(|| bad("缺少 avatar 字段"))?;
            let payload = schema::ModelMetaSetRequest {
                model_id,
                display_name: None,
                tags: None,
                note: None,
                voice_hint: None,
                source: None,
                avatar_path: Some(path_to_utf8_string(&avatar_path)?),
                clear_avatar: false,
            };
            let body = serde_json::to_value(payload).map_err(internal)?;
            Ok((avatar_path, body))
        };
        let (avatar_path, body) = tokio::time::timeout(self.timeout, receive)
            .await
            .map_err(|_| ApiError::code("UploadTimeout", "接收上传超时"))??;
        tokio::task::spawn_blocking(move || {
            guard.commit(ctl::DAEMON_MODEL_META_SET, None, body, avatar_path, Vec::new(), |response| {
                let invalid = || ApiError::code("BadGateway", "头像更新响应结构无效；执行结果未知，请查询状态");
                let data: schema::ModelMetaData = serde_json::from_value(response.data.clone()).map_err(|_| invalid())?;
                if data.model_id.is_empty() {
                    return Err(invalid());
                }
                Ok(control(response))
            })
        })
        .await.map_err(|e| ApiError::code("Internal", format!("上传提交任务失败：{e}")))?
    }
}

struct ReconcileCandidate {
    path: PathBuf,
    file_name: String,
    model_id: Option<String>,
    submitted_unix_ms: u64,
    excluded_job_ids: Vec<String>,
}

/// Conservatively match retained `DAEMON_FILE_SUBMIT` entries against `DAEMON_FILE_LIST`.
///
/// Strategy boundary (without extending the `daemon` control protocol):
/// - `daemon` holds `submit_lock` across `storage.copy_in` and `queue.submit`, so a `FileJob`
///   appearing in `DAEMON_FILE_LIST` proves `copy_in` already finished and the adapter's temp
///   source path is no longer referenced.
/// - Because `FileJob` exposes `(job_id, name, model_id, created_unix_ms)` rather than the
///   original temp path, confirmation requires: same `daemon` instance (`SO_PEERCRED`), zero
///   concurrent active uploads (`state.active == 0`), intact persistent `acknowledged_file_jobs`,
///   `created_unix_ms >= submitted_unix_ms`, non-excluded `job_id`, matching optional `model_id`,
///   and a complete `N`-to-`N` bijection within each filename group (if fewer than `N` distinct
///   matching jobs exist, none in that group are reclaimed).
/// - Boundary: an external bypass client (e.g. `mozart-ctl file submit`) submitting the same
///   filename and model at/after `submitted_unix_ms` cannot be distinguished once `submit_lock`
///   is released; while `submit_lock` is still held by the timed-out submit, no external submit
///   can enter `DAEMON_FILE_LIST`, preserving the SPEC-06 timeout source retention invariant.
fn match_retained_file_submits(
    entries: &[ReconcileCandidate],
    jobs: &[schema::FileJob],
    acknowledged: &VecDeque<String>,
) -> Vec<(PathBuf, String)> {
    let mut by_name: HashMap<&str, Vec<&ReconcileCandidate>> = HashMap::new();
    for entry in entries {
        by_name.entry(entry.file_name.as_str()).or_default().push(entry);
    }
    let mut confirmed = Vec::new();
    for (file_name, mut group) in by_name {
        // Constrain more specific entries first (explicit model_id, then newest timestamp).
        group.sort_by(|a, b| {
            b.model_id
                .is_some()
                .cmp(&a.model_id.is_some())
                .then_with(|| b.submitted_unix_ms.cmp(&a.submitted_unix_ms))
        });
        let eligible: Vec<&schema::FileJob> = jobs
            .iter()
            .filter(|job| {
                job.name == file_name
                    && !acknowledged.iter().any(|known| known == &job.job_id)
            })
            .collect();
        if eligible.len() < group.len() {
            continue;
        }
        let mut used = vec![false; eligible.len()];
        let mut assignment = Vec::with_capacity(group.len());
        if find_complete_matching(&group, &eligible, 0, &mut used, &mut assignment) {
            for (idx, job_idx) in assignment.into_iter().enumerate() {
                confirmed.push((group[idx].path.clone(), eligible[job_idx].job_id.clone()));
            }
        }
    }
    confirmed
}

fn job_matches_candidate(candidate: &ReconcileCandidate, job: &schema::FileJob) -> bool {
    if job.created_unix_ms < candidate.submitted_unix_ms {
        return false;
    }
    if candidate.excluded_job_ids.iter().any(|excluded| excluded == &job.job_id) {
        return false;
    }
    candidate.model_id.as_deref().is_none_or(|m| job.model_id == m)
}

fn find_complete_matching(
    group: &[&ReconcileCandidate],
    eligible: &[&schema::FileJob],
    index: usize,
    used: &mut [bool],
    assignment: &mut Vec<usize>,
) -> bool {
    if index == group.len() {
        return true;
    }
    let candidate = group[index];
    for (job_idx, job) in eligible.iter().enumerate() {
        if used[job_idx] || !job_matches_candidate(candidate, job) {
            continue;
        }
        used[job_idx] = true;
        assignment.push(job_idx);
        if find_complete_matching(group, eligible, index + 1, used, assignment) {
            return true;
        }
        assignment.pop();
        used[job_idx] = false;
    }
    false
}

fn ensure_multipart_header(request: &Request) -> Result<(), ApiError> {
    let content_type = request.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !content_type.split(';').next().is_some_and(|v| v.trim().eq_ignore_ascii_case("multipart/form-data")) {
        return Err(ApiError::code("UnsupportedMediaType", "需要 multipart/form-data"));
    }
    Ok(())
}

async fn extract_multipart(request: Request) -> Result<Multipart, ApiError> {
    Multipart::from_request(request, &()).await.map_err(|e| {
        if e.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
            ApiError::code("UnsupportedMediaType", e.to_string())
        } else {
            bad(e)
        }
    })
}

fn validate_upload_filename(field: &Field<'_>) -> Result<String, ApiError> {
    field
        .file_name()
        .filter(|n| !n.is_empty() && *n != "." && *n != ".." && !n.contains(['/', '\\', '\0', '\r', '\n']))
        .ok_or_else(|| bad("非法文件名"))
        .map(str::to_owned)
}

async fn read_text_field(field: &mut Field<'_>, text_bytes: &mut usize) -> Result<String, ApiError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(bad)? {
        *text_bytes = text_bytes.saturating_add(chunk.len());
        if *text_bytes > MAX_BODY_BYTES {
            return Err(ApiError::code("PayloadTooLarge", "文本字段超过上限"));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(bad)
}

fn path_to_utf8_string(path: &Path) -> Result<String, ApiError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| internal("上传路径不是有效 UTF-8"))
}

struct UploadGuard { store: Arc<UploadStore>, path: Option<PathBuf>, retain: Option<Retained> }
impl UploadGuard {
    fn commit<F>(
        mut self,
        command: u16,
        model_id: Option<String>,
        body: Value,
        primary: PathBuf,
        extras: Vec<PathBuf>,
        on_ok: F,
    ) -> Result<Response, ApiError>
    where
        F: FnOnce(ctl::schema::Response) -> Result<Response, ApiError>,
    {
        let mut session = self.store.rpc.connect(command)?;
        let dir = self.path.as_ref().unwrap();
        let mut peer = peer_for(session.conn.as_raw_fd()).map_err(internal)?;
        peer.source = primary.strip_prefix(dir).map_err(internal)?.to_string_lossy().into_owned();
        peer.extra_sources = extras
            .iter()
            .map(|p| p.strip_prefix(dir).map(|rel| rel.to_string_lossy().into_owned()).map_err(internal))
            .collect::<Result<Vec<_>, _>>()?;
        peer.command = Some(command);
        peer.model_id = model_id;
        {
            let mut state = self.store.state.lock().unwrap();
            peer.submitted_unix_ms = Some(state.next_submit_timestamp());
            if command == ctl::DAEMON_FILE_SUBMIT {
                peer.excluded_job_ids = state.acknowledged_file_jobs.iter().cloned().collect();
            }
        }
        let temporary = dir.join("manifest.tmp");
        let mut manifest = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary).map_err(internal)?;
        serde_json::to_writer(&mut manifest, &peer).map_err(internal)?;
        manifest.flush().map_err(internal)?;
        manifest.sync_all().map_err(internal)?;
        fs::rename(temporary, dir.join("manifest.json")).map_err(internal)?;
        File::open(dir).and_then(|f| f.sync_all()).map_err(internal)?;
        self.retain = Some(Retained { peer: Some(peer), reason: retained_reason(Some(command)), initializing: None, identity_missing: false, reclaiming: false });
        let response = match session.call(command, body) {
            Ok(response) => response,
            Err((error, unknown)) => { if !unknown { self.retain = None; } return Err(error); }
        };
        if response.status == "error" { self.retain = None; return Err(ApiError::remote(response)); }
        let http = on_ok(response)?;
        self.retain = None;
        Ok(http)
    }
}
impl Drop for UploadGuard {
    fn drop(&mut self) {
        let mut state = self.store.state.lock().unwrap();
        state.active -= 1;
        if let Some(path) = self.path.take() {
            let retained = self.retain.take().or_else(|| match cleanup(&path) {
                Ok(()) => None,
                Err(e) => Some(Retained { peer: None, reason: format!("清理上传目录失败：{e}"), initializing: None, identity_missing: false, reclaiming: false }),
            });
            if let Some(retained) = retained { state.retained.insert(path, retained); }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use super::*;
    use axum::{body::Body, extract::DefaultBodyLimit};
    use mozart_core::ctl::Seqpacket;
    use std::{process::{Child, Command, Stdio}, time::Instant};

    const LIMIT: usize = 3 * 1024 * 1024;

    #[test]
    fn upload_directory_rejects_symlink_and_nonprivate_without_chmod() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut config = WebAdapterConfig::load_from(None).unwrap();
        config.web.upload_dir = link.clone();
        let link_err = UploadStore::new(&config, RpcClient::new(config.clone())).err().unwrap();
        assert!(link_err.reason.contains(&link.display().to_string()), "{}", link_err.reason);
        config.web.upload_dir = target.clone();
        let mode_err = UploadStore::new(&config, RpcClient::new(config.clone())).err().unwrap();
        assert!(mode_err.reason.contains(&target.display().to_string()), "{}", mode_err.reason);
        assert!(mode_err.reason.contains("0755"), "{}", mode_err.reason);
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o755);
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        config.web.upload_dir = link;
        assert!(UploadStore::new(&config, RpcClient::new(config.clone())).is_err());
        config.web.upload_dir = target;
        assert!(UploadStore::new(&config, RpcClient::new(config.clone())).is_ok());
    }

    #[test]
    fn upload_directory_creates_missing_parents_with_0700() {
        let root = tempfile::tempdir().unwrap();
        let upload_dir = root.path().join("nested/state/web-uploads");
        let mut config = WebAdapterConfig::load_from(None).unwrap();
        config.web.upload_dir = upload_dir.clone();
        assert!(UploadStore::new(&config, RpcClient::new(config.clone())).is_ok());
        let meta = fs::symlink_metadata(&upload_dir).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.mode() & 0o7777, 0o700);
    }

    // This test is invoked only as a separate process so SO_PEERCRED identifies it.
    #[test]
    #[ignore]
    fn mock_peer() {
        let socket = std::env::var_os("UPLOAD_MOCK_SOCKET").unwrap();
        let notice = PathBuf::from(std::env::var_os("UPLOAD_MOCK_NOTICE").unwrap());
        let mode = std::env::var("UPLOAD_MOCK_MODE").unwrap();
        let listener = Seqpacket::bind(Path::new(&socket)).unwrap();
        listener.listen(16).unwrap();
        fs::write(notice.with_extension("ready"), b"ready").unwrap();
        loop {
            let conn = listener.accept().unwrap();
            let notice = notice.clone();
            let mode = mode.clone();
            std::thread::spawn(move || {
                let request = conn.recv(Some(Duration::from_secs(5))).unwrap();
                let data = match request.header.type_ {
                    ctl::DAEMON_GET_STATUS => json!({
                        "file_limits": {"max_upload_bytes": LIMIT},
                        "model_import": {"available": true, "max_upload_bytes": LIMIT}
                    }),
                    ctl::DAEMON_FILE_SUBMIT => {
                        let body: Value = serde_json::from_slice(&request.body).unwrap();
                        let temp = tempfile::NamedTempFile::new_in(notice.parent().unwrap()).unwrap();
                        fs::write(temp.path(), serde_json::to_vec(&body).unwrap()).unwrap();
                        temp.persist(&notice).unwrap();
                        if mode == "hold" { std::thread::sleep(Duration::from_secs(60)); return; }
                        if mode == "drop_until_jobs" && !notice.with_extension("jobs").exists() { return; }
                        if mode == "invalid" { json!({"job_id":"job"}) }
                        else { json!({"job_id":"job", "state":"queued", "queue_position":1}) }
                    }
                    ctl::DAEMON_FILE_LIST => {
                        let jobs_path = notice.with_extension("jobs");
                        let jobs: Value = fs::read(&jobs_path)
                            .ok()
                            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                            .unwrap_or_else(|| json!([]));
                        json!({"jobs": jobs, "paused": false})
                    }
                    ctl::DAEMON_MODEL_IMPORT_SUBMIT => {
                        let body: Value = serde_json::from_slice(&request.body).unwrap();
                        let temp = tempfile::NamedTempFile::new_in(notice.parent().unwrap()).unwrap();
                        fs::write(temp.path(), serde_json::to_vec(&body).unwrap()).unwrap();
                        temp.persist(&notice).unwrap();
                        if mode == "drop" { return; }
                        if mode == "invalid" { json!({"job_id":"imp-1"}) }
                        else { json!({"job_id":"imp-1", "model_id":"frieren", "state":"running"}) }
                    }
                    ctl::DAEMON_MODEL_META_SET => {
                        let body: Value = serde_json::from_slice(&request.body).unwrap();
                        let temp = tempfile::NamedTempFile::new_in(notice.parent().unwrap()).unwrap();
                        fs::write(temp.path(), serde_json::to_vec(&body).unwrap()).unwrap();
                        temp.persist(&notice).unwrap();
                        if mode == "hold" { std::thread::sleep(Duration::from_secs(60)); return; }
                        if mode == "invalid" { json!({}) }
                        else { json!({"model_id":"frieren", "meta":{"version":1,"tags":[]}}) }
                    }
                    _ => panic!("unexpected command"),
                };
                let reply = json!({"status":"ok", "code":"Ok", "reason":"", "data":data});
                conn.send(request.header.type_, request.header.request_id, &serde_json::to_vec(&reply).unwrap()).unwrap();
            });
        }
    }

    struct Fixture { _dir: tempfile::TempDir, config: WebAdapterConfig, child: Child, notice: PathBuf }
    impl Fixture {
        fn new(mode: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut config = WebAdapterConfig::load_from(None).unwrap();
            config.daemon.run_dir = dir.path().to_owned();
            config.daemon.socket = "mock.sock".into();
            config.daemon.rpc_timeout_ms = 700;
            config.web.upload_dir = dir.path().join("uploads");
            let notice = dir.path().join("notice.json");
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "uploads::tests::mock_peer"])
                .env("UPLOAD_MOCK_SOCKET", config.daemon_socket())
                .env("UPLOAD_MOCK_NOTICE", &notice).env("UPLOAD_MOCK_MODE", mode)
                .stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let fixture = Self { _dir: dir, config, child, notice };
            let start = Instant::now();
            while !fixture.notice.with_extension("ready").exists() {
                assert!(start.elapsed() < Duration::from_secs(5), "mock peer did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
            fixture
        }
        fn store(&self) -> Arc<UploadStore> {
            UploadStore::new(&self.config, RpcClient::new(self.config.clone())).unwrap()
        }
        fn stop(&mut self) { self.child.kill().unwrap(); self.child.wait().unwrap(); }
        async fn submitted(&self) -> Value {
            let start = Instant::now();
            loop {
                if let Ok(data) = fs::read(&self.notice) { return serde_json::from_slice(&data).unwrap(); }
                assert!(start.elapsed() < Duration::from_secs(5), "submit not received");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
    }

    fn request(parts: Vec<(&str, Option<&str>, Vec<u8>)>) -> Request {
        let mut body = Vec::new();
        for (name, filename, data) in parts {
            body.extend_from_slice(format!("--test-boundary\r\nContent-Disposition: form-data; name=\"{name}\"{}\r\n\r\n", filename.map(|f| format!("; filename=\"{f}\"")).unwrap_or_default()).as_bytes());
            body.extend_from_slice(&data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"--test-boundary--\r\n");
        let mut request = Request::builder().header(header::CONTENT_TYPE, "multipart/form-data; boundary=test-boundary").body(Body::from(body)).unwrap();
        DefaultBodyLimit::disable().apply(&mut request);
        request
    }
    fn file(data: Vec<u8>) -> (&'static str, Option<&'static str>, Vec<u8>) { ("file", Some("voice.wav"), data) }
    fn model() -> (&'static str, Option<&'static str>, Vec<u8>) { ("model_id", None, b"voice".to_vec()) }

    #[test]
    fn recovery_preserves_unknown_and_cleans_owned_receiving_directory() {
        let fixture = Fixture::new("ack");
        let root = &fixture.config.web.upload_dir;
        let unknown = root.join("upload-preexisting");
        fs::create_dir_all(&unknown).unwrap();
        fs::set_permissions(&fixture.config.web.upload_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(unknown.join("valuable"), b"keep").unwrap();
        let receiving = root.join("upload-receiving");
        fs::create_dir(&receiving).unwrap();
        fs::write(receiving.join(OWNER_FILE), OWNER_MARKER).unwrap();
        fs::create_dir(receiving.join("source")).unwrap();
        fs::write(receiving.join("source/partial.wav"), b"partial").unwrap();
        let store = fixture.store();
        assert_eq!(store.health()["retained"], 0);
        assert_eq!(fs::read(unknown.join("valuable")).unwrap(), b"keep");
        assert!(!receiving.exists());
    }

    #[test]
    fn failed_cleanup_is_visible_and_retried() {
        let mut fixture = Fixture::new("ack");
        fixture.config.web.max_concurrent_uploads = 1;
        let store = fixture.store();
        let path = store.dir.join("upload-retry");
        fs::create_dir(&path).unwrap();
        fs::write(path.join(OWNER_FILE), OWNER_MARKER).unwrap();
        let source = path.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("partial.wav"), b"partial").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
        // Verify that this process actually enforces the permissions used by the test.
        assert!(fs::read_dir(&source).is_err(), "test requires effective directory permissions");
        store.state.lock().unwrap().active = 1;
        drop(UploadGuard { store: store.clone(), path: Some(path.clone()), retain: None });
        let health = store.health();
        assert_eq!(health["retained"], 1);
        assert!(health["reasons"][0].as_str().unwrap().contains("清理上传目录失败"));
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(store.health()["retained"], 0);
        let state = store.state.lock().unwrap();
        assert!(state.active + state.retained.len() < store.max);
        assert!(!path.exists());
    }

    #[test]
    fn marker_io_failure_cleans_or_retains_for_retry() {
        let mut fixture = Fixture::new("ack");
        fixture.config.web.max_concurrent_uploads = 1;
        let store = fixture.store();
        for block_cleanup in [false, true] {
            let dir = tempfile::Builder::new().prefix("upload-").tempdir_in(&store.dir).unwrap();
            let path = dir.path().to_owned();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
            assert!(File::create(path.join("permission-probe")).is_err(), "test requires effective directory permissions");
            if block_cleanup { fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o500)).unwrap(); }
            store.state.lock().unwrap().active = 1;
            let guard = UploadGuard { store: store.clone(), path: None, retain: None };
            assert!(initialize(&store, dir).is_err());
            drop(guard);
            let health = store.health();
            assert_eq!(health["active"], 0);
            assert_eq!(health["retained"], usize::from(block_cleanup));
            if block_cleanup {
                assert!(health["reasons"][0].as_str().unwrap().contains("清理上传目录失败"));
                assert!(path.exists());
                fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o700)).unwrap();
                assert_eq!(store.health()["retained"], 0);
            }
            assert!(!path.exists());
            let state = store.state.lock().unwrap();
            assert!(state.active + state.retained.len() < store.max);
        }
    }

    #[test]
    fn recovery_preserves_unexpected_contents_in_owned_directory() {
        let fixture = Fixture::new("ack");
        let path = fixture.config.web.upload_dir.join("upload-owned");
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&fixture.config.web.upload_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(path.join(OWNER_FILE), OWNER_MARKER).unwrap();
        fs::create_dir(path.join("unexpected")).unwrap();
        fs::write(path.join("unexpected/valuable"), b"keep").unwrap();
        let store = fixture.store();
        assert_eq!(store.health()["retained"], 1);
        assert_eq!(fs::read(path.join("unexpected/valuable")).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn multipart_both_orders_submit_and_cleanup() {
        let fixture = Fixture::new("ack");
        let store = fixture.store();
        for parts in [vec![file(vec![7; 2 * 1024 * 1024 + 1]), model()], vec![model(), file(b"audio".to_vec())]] {
            let response = store.clone().handle(request(parts)).await.unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            assert_eq!(response.headers()[header::LOCATION], "/api/v1/files/job");
            let submitted = fixture.submitted().await;
            assert_eq!(submitted["model_id"], "voice");
            assert!(!Path::new(submitted["path"].as_str().unwrap()).exists());
            fs::remove_file(&fixture.notice).unwrap();
            assert_eq!(store.health()["active"], 0);
            assert_eq!(store.health()["retained"], 0);
        }
    }

    #[tokio::test]
    async fn oversized_and_duplicate_fields_cleanup() {
        let fixture = Fixture::new("ack");
        let store = fixture.store();
        for (parts, code) in [(vec![file(vec![0; LIMIT + 1])], "PayloadTooLarge"), (vec![file(vec![1]), file(vec![2])], "BadRequest"), (vec![file(vec![1]), model(), model()], "BadRequest")] {
            assert_eq!(store.clone().handle(request(parts)).await.unwrap_err().code, code);
            assert_eq!(store.health()["active"], 0);
            assert_eq!(store.health()["retained"], 0);
        }
        assert!(!fixture.notice.exists());
        assert_eq!(fs::read_dir(&fixture.config.web.upload_dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn cancellation_timeout_recovery_and_peer_exit() {
        let mut fixture = Fixture::new("hold");
        let store = fixture.store();
        let task = tokio::spawn(store.clone().handle(request(vec![file(b"audio".to_vec())])));
        let submitted = fixture.submitted().await;
        let source = PathBuf::from(submitted["path"].as_str().unwrap());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(source.exists());
        assert_eq!(store.health()["active"], 1);
        let budget = Duration::from_millis(ctl::request_timeout_ms(
            fixture.config.daemon.rpc_timeout_ms,
            ctl::DAEMON_FILE_SUBMIT,
        ));
        let start = Instant::now();
        while store.health()["active"] != 0 {
            assert!(
                start.elapsed() < budget + Duration::from_secs(5),
                "timed out waiting for active upload cleanup after {:?}",
                budget
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            start.elapsed() >= budget.saturating_sub(Duration::from_secs(1)),
            "DAEMON_FILE_SUBMIT exited before configured budget {:?}",
            budget
        );
        assert_eq!(store.health()["retained"], 1);
        drop(store);
        let store = fixture.store();
        assert_eq!(store.health()["retained"], 1);
        assert!(source.exists());
        fixture.stop();
        assert_eq!(store.health()["retained"], 0);
        assert!(!source.exists());
    }

    #[tokio::test]
    async fn invalid_ack_retains_and_corrupt_manifest_stops_recovery() {
        let fixture = Fixture::new("invalid");
        let store = fixture.store();
        assert_eq!(store.clone().handle(request(vec![file(b"audio".to_vec())])).await.unwrap_err().code, "BadGateway");
        let submitted = fixture.submitted().await;
        let source = PathBuf::from(submitted["path"].as_str().unwrap());
        assert!(source.exists());
        assert_eq!(store.health()["retained"], 1);
        let manifest = source.parent().unwrap().parent().unwrap().join("manifest.json");
        drop(store);
        fs::write(&manifest, b"not json").unwrap();
        let result = UploadStore::new(&fixture.config, RpcClient::new(fixture.config.clone()));
        assert!(result.is_err());
        assert!(manifest.exists());
        assert!(source.exists());
    }

    #[tokio::test]
    async fn model_import_disconnect_retains_all_slots_without_retry_and_recovers_on_peer_exit() {
        let mut fixture = Fixture::new("drop");
        fixture.config.web.max_concurrent_uploads = 1;
        let store = fixture.store();
        let req = request(vec![
            ("avatar", Some("face.png"), b"\x89PNG\r\n\x1a\n1234".to_vec()),
            ("index", Some("voice.index"), b"idxdata".to_vec()),
            ("file", Some("voice.pth"), b"pthdata".to_vec()),
            ("confirm_stop_services", None, b"true".to_vec()),
        ]);
        let err = store.clone().handle_model_import(req).await.unwrap_err();
        assert_eq!(err.code, "BadGateway");
        assert!(err.reason.contains("执行结果未知"), "{}", err.reason);
        let submitted = fixture.submitted().await;
        let source = PathBuf::from(submitted["source_path"].as_str().unwrap());
        let index = PathBuf::from(submitted["index_path"].as_str().unwrap());
        let avatar = PathBuf::from(submitted["avatar_path"].as_str().unwrap());
        assert!(source.exists() && index.exists() && avatar.exists());
        assert_eq!(store.health()["active"], 0);
        assert_eq!(store.health()["retained"], 1);
        // Retained upload still occupies the single concurrency slot (no retry/overcommit).
        let busy_req = request(vec![
            ("file", Some("voice.pth"), b"pthdata".to_vec()),
            ("confirm_stop_services", None, b"true".to_vec()),
        ]);
        assert_eq!(store.clone().handle_model_import(busy_req).await.unwrap_err().code, "UploadBusy");
        // Restarting UploadStore preserves the retained directory while original peer lives.
        drop(store);
        let store = fixture.store();
        assert_eq!(store.health()["retained"], 1);
        assert!(source.exists() && index.exists() && avatar.exists());
        // Once original peer exits, reap cleans all slots and frees the concurrency slot.
        fixture.stop();
        assert_eq!(store.health()["retained"], 0);
        assert!(!source.exists() && !index.exists() && !avatar.exists());
        assert_eq!(fs::read_dir(&fixture.config.web.upload_dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn avatar_upload_timeout_retains_and_recovers_on_peer_exit() {
        let mut fixture = Fixture::new("hold");
        fixture.config.web.max_concurrent_uploads = 1;
        let store = fixture.store();
        let req = request(vec![("avatar", Some("face.png"), b"\x89PNG\r\n\x1a\n1234".to_vec())]);
        let err = store.clone().handle_avatar_upload("frieren".into(), req).await.unwrap_err();
        assert_eq!(err.code, "GatewayTimeout");
        assert!(err.reason.contains("执行结果未知"), "{}", err.reason);
        let submitted = fixture.submitted().await;
        let avatar = PathBuf::from(submitted["avatar_path"].as_str().unwrap());
        assert!(avatar.exists());
        assert_eq!(store.health()["retained"], 1);
        drop(store);
        let store = fixture.store();
        assert_eq!(store.health()["retained"], 1);
        assert!(avatar.exists());
        fixture.stop();
        assert_eq!(store.health()["retained"], 0);
        assert!(!avatar.exists());
    }

    #[tokio::test]
    async fn model_import_receive_timeout_cleans_up_partial_dir() {
        use futures_util::StreamExt;
        let mut fixture = Fixture::new("ack");
        fixture.config.web.upload_timeout_ms = 120;
        let store = fixture.store();
        let stream = futures_util::stream::once(async {
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                b"--test-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"slow.pth\"\r\n\r\npartial",
            ))
        })
        .chain(futures_util::stream::pending());
        let mut req = Request::builder()
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=test-boundary")
            .body(Body::from_stream(stream))
            .unwrap();
        DefaultBodyLimit::disable().apply(&mut req);
        let err = store.clone().handle_model_import(req).await.unwrap_err();
        assert_eq!(err.code, "UploadTimeout");
        assert_eq!(store.health()["active"], 0);
        assert_eq!(store.health()["retained"], 0);
        assert!(!fixture.notice.exists());
        assert_eq!(fs::read_dir(&fixture.config.web.upload_dir).unwrap().count(), 1);
    }

    fn sample_candidate(path: &str, name: &str, model_id: Option<&str>, submitted_unix_ms: u64, excluded: &[&str]) -> ReconcileCandidate {
        ReconcileCandidate {
            path: PathBuf::from(path),
            file_name: name.into(),
            model_id: model_id.map(str::to_owned),
            submitted_unix_ms,
            excluded_job_ids: excluded.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn sample_job(job_id: &str, name: &str, model_id: &str, state: schema::FileJobState, created_unix_ms: u64) -> schema::FileJob {
        schema::FileJob {
            job_id: job_id.into(),
            name: name.into(),
            model_id: model_id.into(),
            state,
            progress: schema::FileProgress {
                stage: "decode".into(),
                percent: 0,
                blocks_done: None,
                blocks_total: None,
            },
            error: None,
            result_ready: false,
            created_unix_ms,
        }
    }

    #[test]
    fn retained_file_matching_is_conservative_against_old_excluded_and_ambiguous_jobs() {
        let acknowledged = VecDeque::from(["job-ack".to_string()]);
        let make_c1 = || sample_candidate("/tmp/u1", "voice.wav", Some("m1"), 1000, &["job-old"]);
        let make_c2 = || sample_candidate("/tmp/u2", "voice.wav", Some("m1"), 1002, &[]);

        // Old timestamp, excluded job, already acknowledged job, and wrong model_id must never confirm.
        let rejected_jobs = vec![
            sample_job("job-early", "voice.wav", "m1", schema::FileJobState::Completed, 999),
            sample_job("job-old", "voice.wav", "m1", schema::FileJobState::Completed, 1000),
            sample_job("job-ack", "voice.wav", "m1", schema::FileJobState::Completed, 1005),
            sample_job("job-wrong-model", "voice.wav", "m2", schema::FileJobState::Queued, 1010),
        ];
        assert!(match_retained_file_submits(&[make_c1()], &rejected_jobs, &acknowledged).is_empty());

        // Two retained uploads with the same filename and only one new job are ambiguous -> confirm neither.
        let one_job = vec![sample_job("job-new-1", "voice.wav", "m1", schema::FileJobState::Queued, 1005)];
        assert!(match_retained_file_submits(&[make_c1(), make_c2()], &one_job, &acknowledged).is_empty());

        // Once both jobs appear, both retained uploads are confirmed with distinct job IDs.
        let two_jobs = vec![
            sample_job("job-new-1", "voice.wav", "m1", schema::FileJobState::Completed, 1001),
            sample_job("job-new-2", "voice.wav", "m1", schema::FileJobState::Queued, 1006),
        ];
        let matched = match_retained_file_submits(&[make_c1(), make_c2()], &two_jobs, &acknowledged);
        assert_eq!(matched.len(), 2);
        assert_ne!(matched[0].1, matched[1].1);
    }

    #[tokio::test]
    async fn reconcile_reclaims_confirmed_file_submit_and_frees_slot_without_peer_exit() {
        let mut fixture = Fixture::new("drop_until_jobs");
        fixture.config.web.max_concurrent_uploads = 1;
        let jobs_file = fixture.notice.with_extension("jobs");
        let store = fixture.store();

        // 1. Submit disconnects after send -> unknown result, retained, occupies the single slot.
        let err = store
            .clone()
            .handle(request(vec![file(b"audio-1".to_vec()), model()]))
            .await
            .unwrap_err();
        assert_eq!(err.code, "BadGateway");
        let submitted = fixture.submitted().await;
        let retained_source = PathBuf::from(submitted["path"].as_str().unwrap());
        assert!(retained_source.exists());
        assert_eq!(store.health()["retained"], 1);

        // 2. While daemon has not enqueued the job, reconcile MUST keep the source file intact
        //    and keep the slot occupied (SPEC-06 提交超时源文件保留约束).
        store.reconcile().await;
        assert_eq!(store.health()["retained"], 1);
        assert!(retained_source.exists());
        assert_eq!(
            store.clone().handle(request(vec![file(b"blocked".to_vec())])).await.unwrap_err().code,
            "UploadBusy"
        );

        // 3. Even across an adapter restart, empty or stale-timestamp file list must NOT delete source.
        drop(store);
        let store = fixture.store();
        fs::write(
            &jobs_file,
            serde_json::to_vec(&vec![sample_job("job-stale", "voice.wav", "voice", schema::FileJobState::Completed, 1)]).unwrap(),
        )
        .unwrap();
        store.reconcile().await;
        assert_eq!(store.health()["retained"], 1);
        assert!(retained_source.exists());

        // 4. Once daemon finishes copy_in and lists the newly created FileJob (peer STILL ALIVE!),
        //    a new upload triggers acquire_slot_async -> reconcile, reclaims the old retained dir,
        //    frees the concurrency slot, and succeeds with 202 Accepted.
        let confirmed_job = sample_job(
            "job-confirmed-1",
            "voice.wav",
            "voice",
            schema::FileJobState::Completed,
            now_unix_ms(),
        );
        fs::write(&jobs_file, serde_json::to_vec(&vec![confirmed_job]).unwrap()).unwrap();
        fs::remove_file(&fixture.notice).unwrap();

        let accepted = store
            .clone()
            .handle(request(vec![file(b"audio-2".to_vec()), model()]))
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);
        assert!(!retained_source.exists(), "confirmed retained source must be cleaned up");
        assert_eq!(store.health()["active"], 0);
        assert_eq!(store.health()["retained"], 0);
        let remaining_dirs = fs::read_dir(&fixture.config.web.upload_dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_type().unwrap().is_dir())
            .count();
        assert_eq!(remaining_dirs, 0);
    }

    #[tokio::test]
    async fn reconcile_skips_while_active_upload_in_flight_and_surfaces_sanitized_probe_error() {
        let mut fixture = Fixture::new("drop_until_jobs");
        fixture.config.web.max_concurrent_uploads = 2;
        let jobs_file = fixture.notice.with_extension("jobs");
        let store = fixture.store();

        let err = store
            .clone()
            .handle(request(vec![file(b"audio-1".to_vec()), model()]))
            .await
            .unwrap_err();
        assert_eq!(err.code, "BadGateway");
        let submitted = fixture.submitted().await;
        let retained_source = PathBuf::from(submitted["path"].as_str().unwrap());
        let confirmed_job = sample_job(
            "job-confirmed-active-test",
            "voice.wav",
            "voice",
            schema::FileJobState::Queued,
            now_unix_ms(),
        );
        fs::write(&jobs_file, serde_json::to_vec(&vec![confirmed_job]).unwrap()).unwrap();

        // While another upload is active, reconcile must defer cleanup to avoid racing its job_id.
        store.state.lock().unwrap().active = 1;
        store.reconcile().await;
        assert_eq!(store.health()["retained"], 1);
        assert!(retained_source.exists());

        // Once active drops to 0, non-blocking trigger_reconcile reclaims in the background.
        store.state.lock().unwrap().active = 0;
        store.trigger_reconcile();
        let start = Instant::now();
        while store.health()["retained"] != 0 {
            assert!(start.elapsed() < Duration::from_secs(3), "background trigger_reconcile did not reclaim");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!retained_source.exists());

        // When daemon socket is unreachable, reconcile records sanitized error without local paths.
        let offline_dir = tempfile::tempdir().unwrap();
        let mut offline_cfg = WebAdapterConfig::load_from(None).unwrap();
        offline_cfg.daemon.run_dir = offline_dir.path().to_owned();
        offline_cfg.daemon.socket = "missing.sock".into();
        offline_cfg.web.upload_dir = offline_dir.path().join("uploads");
        let offline_store = UploadStore::new(&offline_cfg, RpcClient::new(offline_cfg.clone())).unwrap();
        let fake_retained = offline_cfg.web.upload_dir.join("upload-offline");
        fs::create_dir(&fake_retained).unwrap();
        fs::write(fake_retained.join(OWNER_FILE), OWNER_MARKER).unwrap();
        let current_pid = std::process::id() as i32;
        offline_store.state.lock().unwrap().retained.insert(
            fake_retained,
            Retained {
                peer: Some(Peer {
                    boot_id: read_boot().unwrap(),
                    pid: current_pid,
                    starttime: starttime(current_pid).unwrap(),
                    source: "source/voice.wav".into(),
                    extra_sources: Vec::new(),
                    command: Some(ctl::DAEMON_FILE_SUBMIT),
                    model_id: None,
                    submitted_unix_ms: Some(now_unix_ms()),
                    excluded_job_ids: Vec::new(),
                }),
                reason: retained_reason(Some(ctl::DAEMON_FILE_SUBMIT)),
                initializing: None,
                identity_missing: false,
                reclaiming: false,
            },
        );
        offline_store.reconcile().await;
        let health = offline_store.health();
        assert_eq!(health["retained"], 1);
        let reason = health["reasons"][0].as_str().unwrap();
        assert!(reason.contains("UpstreamUnavailable"), "reason={reason}");
        assert!(
            !reason.contains(offline_dir.path().to_str().unwrap()),
            "probe error leaked local path: {reason}"
        );
    }

    #[tokio::test]
    async fn acknowledged_jobs_persist_across_restart_and_prevent_false_reclaim() {
        let mut fixture = Fixture::new("drop_until_jobs");
        fixture.config.web.max_concurrent_uploads = 1;
        let jobs_file = fixture.notice.with_extension("jobs");

        // Pre-create jobs file so first submit succeeds normally and records job_id = "job".
        fs::write(&jobs_file, b"[]").unwrap();
        let store = fixture.store();
        let ok_resp = store
            .clone()
            .handle(request(vec![file(b"first".to_vec()), model()]))
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::ACCEPTED);
        assert!(fixture.config.web.upload_dir.join(ACK_JOBS_FILE).is_file());

        // Restart UploadStore and force next submit to disconnect and become retained.
        drop(store);
        fs::remove_file(&jobs_file).unwrap();
        fs::remove_file(&fixture.notice).unwrap();
        let store = fixture.store();
        let err = store
            .clone()
            .handle(request(vec![file(b"second".to_vec()), model()]))
            .await
            .unwrap_err();
        assert_eq!(err.code, "BadGateway");
        let submitted = fixture.submitted().await;
        let retained_source = PathBuf::from(submitted["path"].as_str().unwrap());

        // Even if DAEMON_FILE_LIST shows the previously acknowledged job_id "job" with a fresh timestamp,
        // persisted acknowledged_file_jobs must prevent falsely confirming the retained upload.
        fs::write(
            &jobs_file,
            serde_json::to_vec(&vec![sample_job("job", "voice.wav", "voice", schema::FileJobState::Completed, now_unix_ms() + 1000)]).unwrap(),
        )
        .unwrap();
        store.reconcile().await;
        assert_eq!(store.health()["retained"], 1);
        assert!(retained_source.exists());
    }
}
