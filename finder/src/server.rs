//! `mozart-finder` HTTP/SSE 路由（Unix Domain Socket）、后台解耦运行器、配置持久化与空闲自动退出（SPEC-14）。

use crate::agent::{
    build_system_preamble, load_persisted_registries, run_agent_turn_with_transport, AgentEvent,
    AgentTurnParams, CancelToken, CandidateRegistry, ProposalActionType, ProposalRegistry,
    ProposalStatus, RegisteredCandidate, ToolRuntime,
};
use crate::daemon_client::DaemonClient;
use crate::error::{ok, ApiError};
use crate::net::{validate_llm_base_url, ReqwestRigTransport, SafeHttpClient};
use crate::secrets::{redact_secrets_in_text, SecretsPatch, SecretsStore};
use crate::sessions::{
    make_session_title, now_unix_ms, SessionMessage, SessionRecord, SessionRunView, SessionStore,
};
use crate::skills::SkillRegistry;
use crate::workspace::{
    validate_tier, CurateRequest, DownloadGuard, FetchTarget, FetchedFile, Workspace,
    WorkspaceConfig,
};
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use mozart_core::config::{Config, FinderConfig, FINDER_MAX_TOOL_STEPS_MAX};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    DaemonFinderConfigSetRequest, ModelImportBatchSubmitRequest, ModelImportFailureClass,
    ModelImportState, ModelImportSubmitRequest,
};
use rig_core::http_client::HttpClientExt;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc, Notify};

const RUN_RETENTION_WINDOW: Duration = Duration::from_secs(300);
const RUN_BROADCAST_CAPACITY: usize = 512;
const MAX_BUFFERED_EVENTS_PER_RUN: usize = 4096;
const TEXT_CHECKPOINT_INTERVAL: Duration = Duration::from_millis(800);
const TEXT_CHECKPOINT_MIN_CHARS: usize = 120;
const INSTALL_WATCH_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const INSTALL_WATCH_MAX_DURATION: Duration = Duration::from_secs(30 * 60);
const INSTALL_WATCH_MAX_CONSECUTIVE_ERRORS: u32 = 20;

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);

// ============================================================================
// Decoupled Backend Agent Run Manager (`ActiveRunManager`)
// ============================================================================

struct RunEventBuffer {
    items: VecDeque<(u64, AgentEvent)>,
    next_seq: u64,
    finished: bool,
    finished_at: Option<Instant>,
}

impl Default for RunEventBuffer {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            next_seq: 1,
            finished: false,
            finished_at: None,
        }
    }
}

pub struct ActiveRun {
    pub run_id: String,
    pub session_id: String,
    pub cancel: CancelToken,
    started_unix_ms: u64,
    events: Mutex<RunEventBuffer>,
    tx: broadcast::Sender<(u64, AgentEvent)>,
}

impl ActiveRun {
    fn new(run_id: String, session_id: String) -> Self {
        let (tx, _) = broadcast::channel(RUN_BROADCAST_CAPACITY);
        Self {
            run_id,
            session_id,
            cancel: CancelToken::new(),
            started_unix_ms: now_unix_ms(),
            events: Mutex::new(RunEventBuffer::default()),
            tx,
        }
    }

    pub fn push(&self, event: AgentEvent) -> u64 {
        let is_terminal = is_terminal_event(&event);
        let seq = {
            let mut buf = self.events.lock().unwrap_or_else(|p| p.into_inner());
            let seq = buf.next_seq;
            buf.next_seq = buf.next_seq.saturating_add(1);
            if buf.items.len() >= MAX_BUFFERED_EVENTS_PER_RUN {
                buf.items.pop_front();
            }
            buf.items.push_back((seq, event.clone()));
            if is_terminal {
                buf.finished = true;
                buf.finished_at = Some(Instant::now());
            }
            seq
        };
        let _ = self.tx.send((seq, event));
        seq
    }

    pub fn snapshot_and_subscribe(
        &self,
        after_seq: u64,
    ) -> (
        Vec<(u64, AgentEvent)>,
        bool,
        broadcast::Receiver<(u64, AgentEvent)>,
    ) {
        let buf = self.events.lock().unwrap_or_else(|p| p.into_inner());
        let rx = self.tx.subscribe();
        let missed: Vec<(u64, AgentEvent)> = buf
            .items
            .iter()
            .filter(|(seq, _)| *seq > after_seq)
            .cloned()
            .collect();
        (missed, buf.finished, rx)
    }

    pub fn snapshot_after(&self, after_seq: u64) -> (Vec<(u64, AgentEvent)>, bool) {
        let buf = self.events.lock().unwrap_or_else(|p| p.into_inner());
        let missed: Vec<(u64, AgentEvent)> = buf
            .items
            .iter()
            .filter(|(seq, _)| *seq > after_seq)
            .cloned()
            .collect();
        (missed, buf.finished)
    }

    pub fn is_running(&self) -> bool {
        !self.events.lock().unwrap_or_else(|p| p.into_inner()).finished
    }

    pub fn last_event_seq(&self) -> u64 {
        let buf = self.events.lock().unwrap_or_else(|p| p.into_inner());
        buf.next_seq.saturating_sub(1)
    }

    fn is_expired(&self) -> bool {
        let buf = self.events.lock().unwrap_or_else(|p| p.into_inner());
        buf.finished
            && buf
                .finished_at
                .is_some_and(|at| at.elapsed() >= RUN_RETENTION_WINDOW)
    }
}

fn is_terminal_event(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. })
}

#[derive(Default)]
struct ActiveRunManagerInner {
    by_session: HashMap<String, Arc<ActiveRun>>,
    last_active_session_id: Option<String>,
}

#[derive(Default)]
pub struct ActiveRunManager {
    inner: Mutex<ActiveRunManagerInner>,
}

impl ActiveRunManager {
    fn prune_expired_locked(inner: &mut ActiveRunManagerInner) {
        inner.by_session.retain(|_, run| !run.is_expired());
    }

    pub fn start_run(&self, session_id: &str) -> Result<Arc<ActiveRun>, ApiError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune_expired_locked(&mut inner);
        if let Some(existing) = inner.by_session.get(session_id) {
            if existing.is_running() {
                return Err(ApiError::busy(
                    "该会话已有正在进行的检索任务，请等待完成或先点击停止",
                ));
            }
        }
        let run_id = format!(
            "run_{}_{}",
            now_unix_ms(),
            RUN_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let run = Arc::new(ActiveRun::new(run_id, session_id.to_string()));
        inner.by_session.insert(session_id.to_string(), run.clone());
        inner.last_active_session_id = Some(session_id.to_string());
        Ok(run)
    }

    pub fn get_run(&self, session_id: &str) -> Option<Arc<ActiveRun>> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune_expired_locked(&mut inner);
        inner.by_session.get(session_id).cloned()
    }

    pub fn remove_session(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(run) = inner.by_session.remove(session_id) {
            run.cancel.cancel();
        }
        if inner.last_active_session_id.as_deref() == Some(session_id) {
            inner.last_active_session_id = None;
        }
    }

    pub fn touch_session(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.last_active_session_id = Some(session_id.to_string());
    }

    pub fn run_view_for(&self, session_id: &str) -> SessionRunView {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune_expired_locked(&mut inner);
        match inner.by_session.get(session_id) {
            Some(run) => {
                let running = run.is_running();
                SessionRunView {
                    running,
                    active_run_id: running.then(|| run.run_id.clone()),
                    // 运行中时由磁盘检查点自身的 `checkpoint_seq` 填充，避免快照与序号竞态。
                    last_event_seq: if running { 0 } else { run.last_event_seq() },
                }
            }
            None => SessionRunView::default(),
        }
    }

    pub fn cancel_session(&self, session_id: &str) -> (bool, Option<String>) {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(run) = inner.by_session.get(session_id) {
            if run.is_running() {
                run.cancel.cancel();
                return (true, Some(run.run_id.clone()));
            }
            return (false, Some(run.run_id.clone()));
        }
        (false, None)
    }

    pub fn cancel_all(&self) {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for run in inner.by_session.values() {
            if run.is_running() {
                run.cancel.cancel();
            }
        }
    }

    pub fn active_run_count(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.by_session.values().filter(|r| r.is_running()).count()
    }

    pub fn has_running_runs(&self) -> bool {
        self.active_run_count() > 0
    }

    pub fn active_session_id(&self, store: &SessionStore) -> Option<String> {
        let (running_sid, last_sid) = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            Self::prune_expired_locked(&mut inner);
            let running = inner
                .by_session
                .values()
                .filter(|r| r.is_running())
                .max_by_key(|r| r.started_unix_ms)
                .map(|r| r.session_id.clone());
            (running, inner.last_active_session_id.clone())
        };

        if running_sid.is_some() {
            return running_sid;
        }
        if let Some(ref sid) = last_sid {
            if store.get(sid).is_ok() {
                return Some(sid.clone());
            }
        }
        store
            .list_summaries()
            .ok()
            .and_then(|list| list.into_iter().next().map(|s| s.id))
    }
}

// ============================================================================
// Application State & Lifecycle
// ============================================================================

pub struct AppState {
    pub config_path: Option<PathBuf>,
    pub finder_config: RwLock<FinderConfig>,
    pub secrets: Arc<SecretsStore>,
    pub skills: RwLock<SkillRegistry>,
    pub http: Arc<SafeHttpClient>,
    pub workspace: Arc<Workspace>,
    pub sessions: Arc<SessionStore>,
    pub daemon: Arc<DaemonClient>,
    pub candidates: Arc<CandidateRegistry>,
    pub proposals: Arc<ProposalRegistry>,
    pub runs: Arc<ActiveRunManager>,
    last_activity_ms: AtomicU64,
    active_ops: AtomicUsize,
    shutdown_notify: Arc<Notify>,
}

/// 活跃操作守卫（对话流、下载或安装监视期间暂停空闲退出看门狗）。
struct ActiveOpGuard {
    state: Arc<AppState>,
}

impl ActiveOpGuard {
    fn acquire(state: Arc<AppState>) -> Self {
        state.touch_activity();
        state.active_ops.fetch_add(1, Ordering::AcqRel);
        Self { state }
    }
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        self.state.touch_activity();
        self.state.active_ops.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AppState {
    pub fn from_config(config: &Config, config_path: Option<PathBuf>) -> Result<Arc<Self>, ApiError> {
        let finder_cfg = config.effective_finder();
        let import_cfg = config.effective_model_import();
        let secrets = Arc::new(SecretsStore::load(finder_cfg.secrets_path.clone())?);
        let skills = SkillRegistry::load(
            &finder_cfg.builtin_skills_dir,
            &finder_cfg.user_skills_dir,
            finder_cfg.enabled_sources.as_deref(),
        );
        let http = Arc::new(
            SafeHttpClient::new()
                .map_err(|e| ApiError::internal(format!("failed to initialize HTTP client: {e}")))?,
        );
        let workspace = Arc::new(Workspace::new(WorkspaceConfig {
            staging_dir: finder_cfg.staging_dir.clone(),
            max_staging_bytes: finder_cfg.max_staging_bytes,
            max_upload_bytes: import_cfg.max_upload_bytes,
            max_extract_bytes: import_cfg.max_extract_bytes,
            min_free_disk_bytes: import_cfg.min_free_disk_bytes,
            python_bin: import_cfg.python_bin,
            tools_dir: import_cfg.tools_dir,
        }));
        let sessions = Arc::new(SessionStore::new(
            finder_cfg.sessions_dir.clone(),
            finder_cfg.max_sessions,
        ));
        let daemon = Arc::new(DaemonClient::new(
            config.daemon_socket(),
            config.daemon.rpc_timeout_ms,
        ));
        let registries_path = finder_cfg
            .sessions_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&finder_cfg.sessions_dir)
            .join("registries.json");
        let (candidates, proposals) = load_persisted_registries(registries_path);

        Ok(Arc::new(Self {
            config_path,
            finder_config: RwLock::new(finder_cfg),
            secrets,
            skills: RwLock::new(skills),
            http,
            workspace,
            sessions,
            daemon,
            candidates,
            proposals,
            runs: Arc::new(ActiveRunManager::default()),
            last_activity_ms: AtomicU64::new(now_unix_ms()),
            active_ops: AtomicUsize::new(0),
            shutdown_notify: Arc::new(Notify::new()),
        }))
    }

    pub fn touch_activity(&self) {
        self.last_activity_ms
            .store(now_unix_ms(), Ordering::Release);
    }

    pub fn config_snapshot(&self) -> FinderConfig {
        self.finder_config
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn skills_snapshot(&self) -> SkillRegistry {
        self.skills
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn reload_skills(&self) -> SkillRegistry {
        let cfg = self.config_snapshot();
        let next = SkillRegistry::load(
            &cfg.builtin_skills_dir,
            &cfg.user_skills_dir,
            cfg.enabled_sources.as_deref(),
        );
        *self.skills.write().unwrap_or_else(|p| p.into_inner()) = next.clone();
        next
    }

    pub fn llm_ready(&self) -> bool {
        let cfg = self.config_snapshot();
        !cfg.llm_base_url.trim().is_empty()
            && !cfg.llm_model.trim().is_empty()
            && self.secrets.llm_api_key().is_some()
    }

    pub fn known_token_slots(&self) -> Vec<String> {
        let mut slots: Vec<String> = self
            .skills_snapshot()
            .skills
            .iter()
            .filter_map(|s| s.token_slot.clone())
            .collect();
        slots.sort();
        slots.dedup();
        slots
    }

    pub fn request_shutdown(&self) {
        self.shutdown_notify.notify_waiters();
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/finder/health", get(handle_health))
        .route(
            "/api/v1/finder/config",
            get(handle_get_config).put(handle_put_config),
        )
        .route("/api/v1/finder/sources", get(handle_get_sources))
        .route("/api/v1/finder/sources/reload", post(handle_reload_sources))
        .route("/api/v1/finder/chat", post(handle_chat))
        .route("/api/v1/finder/sessions", get(handle_list_sessions))
        .route(
            "/api/v1/finder/sessions/{id}",
            get(handle_get_session).delete(handle_delete_session),
        )
        .route(
            "/api/v1/finder/sessions/{id}/stream",
            get(handle_stream_session),
        )
        .route(
            "/api/v1/finder/sessions/{id}/cancel",
            post(handle_cancel_session),
        )
        .route("/api/v1/finder/staging", get(handle_get_staging))
        .route(
            "/api/v1/finder/staging/download",
            post(handle_staging_download),
        )
        .route("/api/v1/finder/staging/cancel", post(handle_staging_cancel))
        .route(
            "/api/v1/finder/staging/cleanup-orphans",
            post(handle_staging_cleanup_orphans),
        )
        .route(
            "/api/v1/finder/staging/install-batch",
            post(handle_staging_install_batch),
        )
        .route(
            "/api/v1/finder/staging/{item_id}/avatar",
            get(handle_staging_avatar),
        )
        .route(
            "/api/v1/finder/staging/{item_id}/install",
            post(handle_staging_install_single),
        )
        .route(
            "/api/v1/finder/staging/{item_id}",
            delete(handle_staging_delete),
        )
        .route(
            "/api/v1/finder/proposals/{proposal_id}/confirm",
            post(handle_proposal_confirm),
        )
        .route(
            "/api/v1/finder/proposals/{proposal_id}/reject",
            post(handle_proposal_reject),
        )
        .fallback(handle_not_found)
        .method_not_allowed_fallback(handle_method_not_allowed)
        .with_state(state)
}

/// 统一将 Axum `JsonRejection` 映射为 SPEC-06 四字段错误信封。
struct JsonBody<T>(T);

impl<S, T> FromRequest<S> for JsonBody<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(val)) => Ok(Self(val)),
            Err(JsonRejection::MissingJsonContentType(err)) => {
                Err(ApiError::code("UnsupportedMediaType", err.body_text()))
            }
            Err(err) => Err(ApiError::code("BadRequest", err.body_text())),
        }
    }
}

/// 可选 JSON 请求体提取器（空请求体取默认值，非法 JSON/未知字段返回 SPEC-06 四字段错误信封）。
struct OptionalJsonBody<T>(T);

impl<S, T> FromRequest<S> for OptionalJsonBody<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Default,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, _state: &S) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::to_bytes(req.into_body(), ctl::MAX_BODY_BYTES)
            .await
            .map_err(|_| ApiError::code("PayloadTooLarge", "JSON body exceeds limit"))?;
        if bytes.is_empty() || bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self(T::default()));
        }
        serde_json::from_slice::<T>(&bytes)
            .map(Self)
            .map_err(|e| ApiError::code("BadRequest", format!("invalid JSON body: {e}")))
    }
}

pub fn bind_unix_socket(socket_path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(socket_path) {
        if meta.file_type().is_socket() || meta.is_file() {
            fs::remove_file(socket_path)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("non-socket path exists at {}", socket_path.display()),
            ));
        }
    }
    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub async fn serve_unix(state: Arc<AppState>, socket_path: PathBuf) -> Result<(), io::Error> {
    let listener = bind_unix_socket(&socket_path)?;
    eprintln!("mozart-finder listening on {}", socket_path.display());

    let watchdog_state = state.clone();
    let watchdog = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            let timeout_secs = watchdog_state.config_snapshot().idle_timeout_secs;
            if timeout_secs == 0 {
                continue;
            }
            let active = watchdog_state.active_ops.load(Ordering::Acquire);
            if active > 0
                || watchdog_state.runs.has_running_runs()
                || watchdog_state.workspace.is_download_active()
            {
                continue;
            }
            let last = watchdog_state.last_activity_ms.load(Ordering::Acquire);
            let elapsed_ms = now_unix_ms().saturating_sub(last);
            if elapsed_ms >= timeout_secs.saturating_mul(1000) {
                eprintln!(
                    "mozart-finder idle for {}s (>= {}s), exiting cleanly to release memory",
                    elapsed_ms / 1000,
                    timeout_secs
                );
                watchdog_state.request_shutdown();
                break;
            }
        }
    });

    let router = build_router(state.clone());
    let shutdown_state = state.clone();
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
                _ = shutdown_state.shutdown_notify.notified() => {}
            }
            let _ = shutdown_state.workspace.cancel_active_download();
            shutdown_state.runs.cancel_all();
            // 给正在取消的后台任务留出短暂落盘窗口，避免退出时丢失已生成的部分内容。
            let deadline = Instant::now() + Duration::from_millis(500);
            while shutdown_state.runs.has_running_runs() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;

    watchdog.abort();
    let _ = fs::remove_file(&socket_path);
    result
}

// ============================================================================
// HTTP Handlers
// ============================================================================

async fn handle_not_found() -> Response {
    ApiError::not_found("finder route not found").into_response()
}

async fn handle_method_not_allowed() -> Response {
    ApiError::code("MethodNotAllowed", "method not allowed").into_response()
}

/// 查询 daemon 当前编译状态并同步刷新下载冻结标志，返回 `import_active`。
async fn refresh_import_and_frozen_state(state: &AppState) -> bool {
    match state.daemon.model_import_status().await {
        Ok(st) => {
            let active = matches!(
                st.state,
                ModelImportState::Running | ModelImportState::Cancelling
            );
            if !active && state.workspace.is_downloads_frozen() {
                state.workspace.set_downloads_frozen(false);
            }
            active
        }
        Err(_) => state.workspace.is_downloads_frozen(),
    }
}

async fn handle_health(State(state): State<Arc<AppState>>) -> Response {
    state.touch_activity();
    let reg = state.skills_snapshot();
    let enabled_count = reg.skills.iter().filter(|s| s.enabled).count();
    ok(json!({
        "service": "mozart-finder",
        "ready": true,
        "llm_ready": state.llm_ready(),
        "sources_enabled": enabled_count,
        "download_active": state.workspace.is_download_active(),
        "active_runs": state.runs.active_run_count(),
    }))
}

async fn handle_get_config(State(state): State<Arc<AppState>>) -> Response {
    state.touch_activity();
    ok(render_config_view(&state))
}

fn render_config_view(state: &AppState) -> Value {
    let cfg = state.config_snapshot();
    let known_slots = state.known_token_slots();
    let secrets = state.secrets.overview(&known_slots);
    let active_sources: Vec<String> = match &cfg.enabled_sources {
        Some(list) if !list.is_empty() => list.clone(),
        _ => state
            .skills_snapshot()
            .skills
            .into_iter()
            .filter(|s| s.enabled)
            .map(|s| s.name)
            .collect(),
    };
    json!({
        "enabled": cfg.enabled,
        "idle_timeout_secs": cfg.idle_timeout_secs,
        "llm_base_url": cfg.llm_base_url,
        "llm_model": cfg.llm_model,
        "api_key_configured": secrets.llm_api_key.configured,
        "api_key_hint": secrets.llm_api_key.hint,
        "max_staging_bytes": cfg.max_staging_bytes,
        "max_tool_steps": cfg.max_tool_steps,
        "max_sessions": cfg.max_sessions,
        "enabled_sources": active_sources,
        "token_slots": secrets.source_tokens,
        "llm_ready": state.llm_ready(),
        "secrets": secrets,
    })
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigUpdateRequest {
    #[serde(default)]
    llm_base_url: Option<String>,
    #[serde(default)]
    llm_model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    enabled_sources: Option<Option<Vec<String>>>,
    #[serde(default)]
    idle_timeout_secs: Option<u64>,
    #[serde(default)]
    max_tool_steps: Option<u32>,
    #[serde(
        default,
        alias = "api_key",
        deserialize_with = "deserialize_double_option"
    )]
    llm_api_key: Option<Option<String>>,
    #[serde(default, alias = "tokens")]
    source_tokens: Option<BTreeMap<String, Option<String>>>,
}

async fn handle_put_config(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<ConfigUpdateRequest>,
) -> Result<Response, ApiError> {
    state.touch_activity();

    if let Some(ref raw_url) = req.llm_base_url {
        let trimmed = raw_url.trim();
        if !trimmed.is_empty() {
            validate_llm_base_url(trimmed)
                .map_err(|e| ApiError::invalid(format!("invalid llm_base_url: {e}")))?;
        }
    }
    if let Some(steps) = req.max_tool_steps {
        if steps > FINDER_MAX_TOOL_STEPS_MAX {
            return Err(ApiError::invalid(format!(
                "max_tool_steps must be 0 (unlimited) or within 1..={FINDER_MAX_TOOL_STEPS_MAX}"
            )));
        }
    }

    // 1. 敏感凭据只写入 0600 secrets_path，绝不写入 mozart.toml 或传给 daemon。
    if req.llm_api_key.is_some() || req.source_tokens.is_some() {
        let key_patch = req.llm_api_key.map(|opt| opt.unwrap_or_default());
        state.secrets.apply_patch(SecretsPatch {
            llm_api_key: key_patch,
            source_tokens: req.source_tokens,
        })?;
    }

    // 2. 非敏感 [finder] 字段优先通过 daemon RPC (`DAEMON_FINDER_CONFIG_SET`) 保留注释落盘；
    //    仅在 daemon 套接字不可达（如离线单测）时回退到本地文件写盘。
    let daemon_patch = DaemonFinderConfigSetRequest {
        llm_base_url: req.llm_base_url.as_ref().map(|s| s.trim().to_string()),
        llm_model: req.llm_model.as_ref().map(|s| s.trim().to_string()),
        enabled_sources: req.enabled_sources.clone(),
        idle_timeout_secs: req.idle_timeout_secs,
        max_tool_steps: req.max_tool_steps,
    };
    let has_non_sensitive = !daemon_patch.is_empty();

    let mut persisted_via_daemon = false;
    if has_non_sensitive {
        match state.daemon.finder_config_set(daemon_patch).await {
            Ok(_) => {
                persisted_via_daemon = true;
            }
            Err(err) if err.code == "UpstreamUnavailable" => {}
            Err(err) => return Err(err),
        }
    }

    // 3. 更新内存非敏感配置，必要时回退本地 TOML 写盘。
    let mut sources_changed = false;
    let updated_cfg = {
        let mut cfg = state
            .finder_config
            .write()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(url) = req.llm_base_url {
            cfg.llm_base_url = url.trim().to_string();
        }
        if let Some(model) = req.llm_model {
            cfg.llm_model = model.trim().to_string();
        }
        if let Some(sources) = req.enabled_sources {
            cfg.enabled_sources = sources;
            sources_changed = true;
        }
        if let Some(timeout) = req.idle_timeout_secs {
            cfg.idle_timeout_secs = timeout;
        }
        if let Some(steps) = req.max_tool_steps {
            cfg.max_tool_steps = steps;
        }
        cfg.clone()
    };

    if has_non_sensitive && !persisted_via_daemon {
        if let Some(ref cfg_path) = state.config_path {
            if let Err(err) = persist_finder_non_sensitive_toml(cfg_path, &updated_cfg) {
                eprintln!("mozart-finder: skipped persisting [finder] to config file: {err}");
            }
        }
    }

    if sources_changed {
        state.reload_skills();
        state.http.clear_unreachable_hosts();
    }

    Ok(ok(render_config_view(&state)))
}

async fn handle_get_sources(State(state): State<Arc<AppState>>) -> Response {
    state.touch_activity();
    let reg = state.skills_snapshot();
    let summaries = reg.summaries(|slot| state.secrets.has_source_token(slot));
    ok(json!({
        "sources": summaries,
        "rejected": reg.rejected,
    }))
}

async fn handle_reload_sources(State(state): State<Arc<AppState>>) -> Response {
    state.touch_activity();
    let reg = state.reload_skills();
    state.http.clear_unreachable_hosts();
    let summaries = reg.summaries(|slot| state.secrets.has_source_token(slot));
    ok(json!({
        "reloaded": true,
        "sources": summaries,
        "rejected": reg.rejected,
    }))
}

// ============================================================================
// Chat, Decoupled Runs, SSE Replay & Cancellation
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatRequest {
    message: String,
    #[serde(default)]
    session_id: Option<String>,
    /// 可选：写入会话历史供用户阅读的简短文案（用于接力场景避免暴露内部指令细节）。
    #[serde(default)]
    display_message: Option<String>,
}

struct AutoInstallAfterHandoff {
    candidate_id: String,
    session_id: String,
    tier: Option<String>,
}

/// 启动解耦的后台 Agent 运行任务（与 HTTP SSE 连接生命周期完全隔离），支持增量检查点与断线重连。
fn spawn_session_run(
    state: Arc<AppState>,
    session_id: Option<String>,
    user_message: String,
    stored_user_message: String,
    user_message_status: Option<String>,
    auto_install_after: Option<AutoInstallAfterHandoff>,
    handoff_download_id: Option<String>,
) -> Result<Arc<ActiveRun>, ApiError> {
    let transport = ReqwestRigTransport::new()
        .map_err(|e| ApiError::internal(format!("build LLM HTTP transport: {e}")))?;
    spawn_session_run_inner(
        state,
        session_id,
        user_message,
        stored_user_message,
        user_message_status,
        auto_install_after,
        handoff_download_id,
        transport,
    )
}

/// 供离线单元测试注入自定义 `HttpClientExt` 验证完整后台运行、SSE 断线重放与显式取消链路。
pub fn spawn_session_run_with_transport<H: HttpClientExt + 'static>(
    state: Arc<AppState>,
    session_id: Option<String>,
    user_message: String,
    stored_user_message: String,
    handoff_download_id: Option<String>,
    transport: H,
) -> Result<Arc<ActiveRun>, ApiError> {
    spawn_session_run_inner(
        state,
        session_id,
        user_message,
        stored_user_message,
        None,
        None,
        handoff_download_id,
        transport,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_session_run_inner<H: HttpClientExt + 'static>(
    state: Arc<AppState>,
    session_id: Option<String>,
    user_message: String,
    stored_user_message: String,
    user_message_status: Option<String>,
    auto_install_after: Option<AutoInstallAfterHandoff>,
    handoff_download_id: Option<String>,
    transport: H,
) -> Result<Arc<ActiveRun>, ApiError> {
    let cfg = state.config_snapshot();
    let api_key = state.secrets.llm_api_key();
    if cfg.llm_base_url.trim().is_empty()
        || cfg.llm_model.trim().is_empty()
        || api_key.is_none()
    {
        return Err(ApiError::not_ready(
            "尚未配置大模型接口地址、模型名或 API 密钥，请先在设置中完成配置",
        ));
    }
    validate_llm_base_url(&cfg.llm_base_url)
        .map_err(|e| ApiError::invalid(format!("invalid llm_base_url: {e}")))?;
    let llm_api_key = api_key.unwrap();

    let mut session = match session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => state.sessions.get(id)?,
        None => {
            let now = now_unix_ms();
            SessionRecord {
                id: SessionStore::new_session_id(),
                title: make_session_title(&stored_user_message),
                created_unix_ms: now,
                updated_unix_ms: now,
                messages: Vec::new(),
            }
        }
    };

    // 先检查并占位活跃运行，避免并发冲突写入重复用户消息。
    let run = state.runs.start_run(&session.id)?;

    let prior_history = session.messages.clone();
    let now = now_unix_ms();
    session.messages.push(SessionMessage {
        role: "user".to_string(),
        content: stored_user_message,
        cards: Vec::new(),
        proposals: Vec::new(),
        status_hints: Vec::new(),
        status: user_message_status,
        error: None,
        checkpoint_seq: None,
        timestamp_unix_ms: now,
    });
    // 立即落盘 running 助手占位消息，确保任何时刻都不会留下悬空用户消息；
    // 初始 `checkpoint_seq = Some(1)` 对应紧随其后发出的 seq=1 `session` 事件。
    session.messages.push(SessionMessage {
        role: "assistant".to_string(),
        content: String::new(),
        cards: Vec::new(),
        proposals: Vec::new(),
        status_hints: Vec::new(),
        status: Some("running".to_string()),
        error: None,
        checkpoint_seq: Some(1),
        timestamp_unix_ms: now,
    });
    session.updated_unix_ms = now;
    let initial_secrets = state.secrets.secret_values_for_redaction();
    if let Err(err) = state.sessions.save(session.clone(), &initial_secrets) {
        state.runs.remove_session(&session.id);
        return Err(err);
    }

    run.push(AgentEvent::Session {
        session_id: session.id.clone(),
        title: session.title.clone(),
        run_id: Some(run.run_id.clone()),
    });

    // 在启动后台任务前同步绑定 `handoff_run_id` 与 `"running"` 状态，避免任务瞬时报错时与终态回写发生竞态。
    if let Some(ref dl_id) = handoff_download_id {
        state
            .workspace
            .set_last_download_handoff(dl_id, run.run_id.clone());
    }

    let skills = state.skills_snapshot();
    let preamble = build_system_preamble(&skills);
    let policy = Arc::new(skills.policy);

    let (tool_tx, mut tool_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let runtime = ToolRuntime {
        http: state.http.clone(),
        policy,
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tool_tx.clone(),
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: Some(session.id.clone()),
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };

    let task_state = state.clone();
    let task_run = run.clone();
    let sid = session.id.clone();
    tokio::spawn(async move {
        let _op_guard = ActiveOpGuard::acquire(task_state.clone());

        // 独立事件泵：实时转发事件到 `ActiveRun` 广播缓冲，并增量检查点落盘。
        let pump_state = task_state.clone();
        let pump_run = task_run.clone();
        let pump_sid = sid.clone();
        let pump_handle = tokio::spawn(async move {
            let mut acc_text = String::new();
            let mut acc_cards: Vec<Value> = Vec::new();
            let mut acc_proposals: Vec<Value> = Vec::new();
            let mut acc_hints: Vec<String> = Vec::new();
            let mut last_ckpt = Instant::now();
            let mut unsaved_chars: usize = 0;

            while let Some(ev) = tool_rx.recv().await {
                let mut should_checkpoint = false;
                match &ev {
                    AgentEvent::StatusHint { text } => {
                        if acc_hints.last().map(String::as_str) != Some(text.as_str()) {
                            acc_hints.push(text.clone());
                        }
                        should_checkpoint = true;
                    }
                    AgentEvent::Cards { cards } => {
                        acc_cards.extend(cards.clone());
                        should_checkpoint = true;
                    }
                    AgentEvent::ActionProposal(p) => {
                        acc_proposals.push(p.clone());
                        should_checkpoint = true;
                    }
                    AgentEvent::TextDelta { delta } => {
                        acc_text.push_str(delta);
                        unsaved_chars = unsaved_chars.saturating_add(delta.chars().count());
                        if unsaved_chars >= TEXT_CHECKPOINT_MIN_CHARS
                            || last_ckpt.elapsed() >= TEXT_CHECKPOINT_INTERVAL
                        {
                            should_checkpoint = true;
                        }
                    }
                    AgentEvent::Session { .. }
                    | AgentEvent::Done { .. }
                    | AgentEvent::Error { .. } => {}
                }

                let seq = pump_run.push(ev);
                if should_checkpoint {
                    let secrets = pump_state.secrets.secret_values_for_redaction();
                    if pump_state
                        .sessions
                        .upsert_running_assistant_message(
                            &pump_sid,
                            acc_text.clone(),
                            acc_cards.clone(),
                            acc_proposals.clone(),
                            acc_hints.clone(),
                            Some(seq),
                            &secrets,
                        )
                        .is_ok()
                    {
                        last_ckpt = Instant::now();
                        unsaved_chars = 0;
                    }
                }
            }

            (acc_text, acc_cards, acc_proposals, acc_hints)
        });

        let outcome = run_agent_turn_with_transport(
            AgentTurnParams {
                llm_base_url: cfg.llm_base_url,
                llm_model: cfg.llm_model,
                llm_api_key,
                max_tool_steps: cfg.max_tool_steps,
                preamble,
                history: prior_history,
                user_message,
                runtime,
                cancel: task_run.cancel.clone(),
            },
            transport,
        )
        .await;

        // 释放 `tool_tx`，等待事件泵把所有已发事件完整转发后再发终态事件，保证严格保序。
        drop(tool_tx);
        let (acc_text, acc_cards, acc_proposals, acc_hints) =
            pump_handle.await.unwrap_or_default();

        let secrets = task_state.secrets.secret_values_for_redaction();
        match outcome {
            Ok(mut turn) => {
                // 若下载接力带 `auto_install == true`，整理且预检未失败时自动提交安装并挂载安装监视器。
                if !turn.cancelled {
                    if let Some(auto) = auto_install_after {
                        if let Some(curated_id) = turn.curated_item_ids.last().cloned() {
                            if let Ok(manifest) = task_state.workspace.get_item(&curated_id) {
                                if manifest.preflight.compatible != Some(false) {
                                    let _ = task_state.sessions.update_candidate_state(
                                        &auto.session_id,
                                        &auto.candidate_id,
                                        "installing",
                                        Some(&curated_id),
                                    );
                                    let hint =
                                        "已完成整理与兼容性检查，正在自动提交后台编译安装…"
                                            .to_string();
                                    turn.status_hints.push(hint.clone());
                                    task_run.push(AgentEvent::StatusHint { text: hint });
                                    if let Err(err) = submit_install_items(
                                        task_state.clone(),
                                        &[curated_id],
                                        auto.tier,
                                        None,
                                        false,
                                        Some(auto.session_id),
                                    )
                                    .await
                                    {
                                        let note = format!(
                                            "\n\n（自动提交编译安装未成功：{}，您可稍后在原料区卡片中重新点击安装。）",
                                            err.reason
                                        );
                                        turn.assistant_text.push_str(&note);
                                        task_run.push(AgentEvent::TextDelta { delta: note });
                                    }
                                }
                            }
                        }
                    }
                }

                let final_status = if turn.cancelled {
                    "cancelled"
                } else {
                    "completed"
                };
                let cancel_err = turn.cancelled.then(|| "已停止本次生成".to_string());
                let curated_item_id = turn.curated_item_ids.last().cloned();
                task_state.workspace.update_download_handoff_outcome(
                    &task_run.run_id,
                    final_status,
                    cancel_err.clone(),
                    curated_item_id,
                );
                if let Err(err) = task_state.sessions.finalize_assistant_message(
                    &sid,
                    turn.assistant_text.clone(),
                    turn.cards,
                    turn.proposals,
                    turn.status_hints,
                    final_status,
                    cancel_err,
                    &secrets,
                ) {
                    eprintln!("mozart-finder: failed to persist session '{sid}': {err}");
                }
                task_run.push(AgentEvent::Done {
                    session_id: sid,
                    message: turn.assistant_text,
                    status: Some(final_status.to_string()),
                });
            }
            Err(err) => {
                let safe_reason = redact_secrets_in_text(&err.reason, &secrets);
                task_state.workspace.update_download_handoff_outcome(
                    &task_run.run_id,
                    "failed",
                    Some(safe_reason.clone()),
                    None,
                );
                if let Err(save_err) = task_state.sessions.finalize_assistant_message(
                    &sid,
                    acc_text,
                    acc_cards,
                    acc_proposals,
                    acc_hints,
                    "failed",
                    Some(safe_reason.clone()),
                    &secrets,
                ) {
                    eprintln!(
                        "mozart-finder: failed to persist failed session '{sid}': {save_err}"
                    );
                }
                task_run.push(AgentEvent::Error {
                    code: err.code,
                    reason: safe_reason,
                });
            }
        }
    });

    Ok(run)
}

fn try_spawn_continuation_run(
    state: Arc<AppState>,
    session_id: &str,
    display_message: String,
    prompt_message: String,
    auto_install_after: Option<AutoInstallAfterHandoff>,
    handoff_download_id: Option<String>,
) -> Result<Arc<ActiveRun>, String> {
    if !state.llm_ready() {
        return Err("尚未配置大模型接口地址、模型名或 API 密钥".to_string());
    }
    if state.sessions.get(session_id).is_err() {
        return Err("关联会话不存在或已清理".to_string());
    }
    match spawn_session_run(
        state.clone(),
        Some(session_id.to_string()),
        prompt_message,
        display_message,
        Some("system_note".to_string()),
        auto_install_after,
        handoff_download_id,
    ) {
        Ok(run) => Ok(run),
        Err(err) => {
            let secrets = state.secrets.secret_values_for_redaction();
            let safe_reason = redact_secrets_in_text(&err.reason, &secrets);
            eprintln!(
                "mozart-finder: skipped continuation run for session '{session_id}': {safe_reason}"
            );
            Err(safe_reason)
        }
    }
}

fn encode_sse_event(seq: u64, ev: AgentEvent) -> (Event, bool) {
    let terminal = is_terminal_event(&ev);
    let (name, payload) = match ev {
        AgentEvent::Session {
            session_id,
            title,
            run_id,
        } => (
            "session",
            json!({ "session_id": session_id, "title": title, "run_id": run_id }),
        ),
        AgentEvent::StatusHint { text } => ("status_hint", json!({ "text": text })),
        AgentEvent::TextDelta { delta } => ("text_delta", json!({ "delta": delta })),
        AgentEvent::Cards { cards } => ("cards", json!({ "cards": cards })),
        AgentEvent::ActionProposal(p) => ("action_proposal", p),
        AgentEvent::Done {
            session_id,
            message,
            status,
        } => (
            "done",
            json!({ "session_id": session_id, "message": message, "status": status }),
        ),
        AgentEvent::Error { code, reason } => {
            ("error", json!({ "code": code, "reason": reason }))
        }
    };
    let data = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    let sse_ev = Event::default().id(seq.to_string()).event(name).data(data);
    (sse_ev, terminal)
}

fn build_sse_response_for_run(run: Arc<ActiveRun>, after_seq: u64) -> Response {
    let (missed, already_finished, mut rx) = run.snapshot_and_subscribe(after_seq);
    let stream = async_stream::stream! {
        let mut last_sent = after_seq;
        let mut saw_terminal = false;
        for (seq, ev) in missed {
            if seq <= last_sent {
                continue;
            }
            last_sent = seq;
            let (sse_ev, terminal) = encode_sse_event(seq, ev);
            yield Ok::<Event, Infallible>(sse_ev);
            if terminal {
                saw_terminal = true;
                break;
            }
        }
        if saw_terminal || already_finished {
            return;
        }
        loop {
            match rx.recv().await {
                Ok((seq, ev)) => {
                    if seq <= last_sent {
                        continue;
                    }
                    last_sent = seq;
                    let (sse_ev, terminal) = encode_sse_event(seq, ev);
                    yield Ok::<Event, Infallible>(sse_ev);
                    if terminal {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (catchup, finished) = run.snapshot_after(last_sent);
                    let mut done = false;
                    for (seq, ev) in catchup {
                        if seq <= last_sent {
                            continue;
                        }
                        last_sent = seq;
                        let (sse_ev, terminal) = encode_sse_event(seq, ev);
                        yield Ok::<Event, Infallible>(sse_ev);
                        if terminal {
                            done = true;
                            break;
                        }
                    }
                    if done || finished {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    let mut resp = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("ping"),
        )
        .into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

async fn handle_chat(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<ChatRequest>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let user_message = req.message.trim().to_string();
    if user_message.is_empty() {
        return Err(ApiError::invalid("message must not be empty"));
    }
    let stored_user_message = req
        .display_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&user_message)
        .to_string();

    let run = spawn_session_run(
        state,
        req.session_id,
        user_message,
        stored_user_message,
        None,
        None,
        None,
    )?;
    Ok(build_sse_response_for_run(run, 0))
}

#[derive(Debug, Default, Deserialize)]
struct StreamQuery {
    #[serde(default)]
    after: Option<u64>,
}

async fn handle_stream_session(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let session = state.sessions.get(&id)?;
    state.runs.touch_session(&id);

    let after_seq = query.after.unwrap_or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    });

    if let Some(run) = state.runs.get_run(&id) {
        return Ok(build_sse_response_for_run(run, after_seq));
    }

    // 无内存活跃/近期运行：返回单条 `done` 终态事件并干净关闭。
    let last_msg = session
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "assistant");
    let message = last_msg.map(|m| m.content.clone()).unwrap_or_default();
    let status = last_msg
        .and_then(|m| m.status.clone())
        .unwrap_or_else(|| "completed".to_string());
    let done_payload = serde_json::to_string(&json!({
        "session_id": id,
        "message": message,
        "status": status,
    }))
    .unwrap_or_else(|_| "{}".to_string());

    let stream = async_stream::stream! {
        yield Ok::<Event, Infallible>(
            Event::default()
                .id(after_seq.to_string())
                .event("done")
                .data(done_payload),
        );
    };

    let mut resp = Sse::new(stream).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(resp)
}

async fn handle_cancel_session(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let _ = state.sessions.get(&id)?;
    let (cancelled, run_id) = state.runs.cancel_session(&id);
    Ok(ok(json!({
        "session_id": id,
        "cancelled": cancelled,
        "run_id": run_id,
    })))
}

async fn handle_list_sessions(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    state.touch_activity();
    let sessions = state
        .sessions
        .list_summaries_with_runs(|sid| state.runs.run_view_for(sid))?;
    let active_session_id = state.runs.active_session_id(&state.sessions);
    Ok(ok(json!({
        "sessions": sessions,
        "active_session_id": active_session_id,
    })))
}

async fn handle_get_session(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    // 先读内存运行态再读磁盘会话：因终态落盘必先于 `finished=true`，`!running` 必读到终态；
    // 若读取期间刚落终态，则同步修正 `running=false`；运行中时由磁盘自身的 `checkpoint_seq` 精确对齐序号。
    let mut run_view = state.runs.run_view_for(&id);
    let session = state.sessions.get(&id)?;
    if run_view.running
        && session
            .messages
            .last()
            .is_some_and(|m| m.role == "assistant" && m.status.as_deref() != Some("running"))
    {
        run_view.running = false;
        run_view.active_run_id = None;
        run_view.last_event_seq = state
            .runs
            .get_run(&id)
            .map(|r| r.last_event_seq())
            .unwrap_or(0);
    }
    state.runs.touch_session(&id);
    Ok(ok(session.to_http_view_with_run(&run_view)))
}

async fn handle_delete_session(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    state.runs.remove_session(&id);
    state.sessions.delete(&id)?;
    Ok(ok(json!({ "id": id, "session_id": id, "deleted": true })))
}

// ============================================================================
// Staging Workspace, Downloads, Orphan Cleanup & Backend Handoff
// ============================================================================

async fn handle_get_staging(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    state.touch_activity();
    let import_active = refresh_import_and_frozen_state(&state).await;

    // 尽力向 daemon 获取真实已装模型列表，动态对账每个暂存条目的 installed 状态。
    if let Ok(models) = state.daemon.list_models().await {
        let installed_ids: HashSet<String> = models.into_iter().map(|m| m.id).collect();
        let _ = state.workspace.reconcile_installed(&installed_ids);
    }

    let overview = state.workspace.overview()?;
    let orphan_download_bytes = state.workspace.orphan_download_bytes();
    let active_session_id = state.runs.active_session_id(&state.sessions);
    let items: Vec<Value> = overview.items.iter().map(|i| i.to_http_view()).collect();
    let download_view = state
        .workspace
        .download_status()
        .and_then(|d| serde_json::to_value(&d).ok());
    Ok(ok(json!({
        "items": items,
        "raw_files": overview.raw_files,
        "used_bytes": overview.used_bytes,
        "max_bytes": overview.max_staging_bytes,
        "max_staging_bytes": overview.max_staging_bytes,
        "free_disk_bytes": overview.free_disk_bytes,
        "orphan_download_bytes": orphan_download_bytes,
        "import_active": import_active,
        "active_session_id": active_session_id,
        "download": download_view,
        "active_download": overview.active_download,
    })))
}

async fn handle_staging_cleanup_orphans(
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let res = state.workspace.cleanup_orphan_downloads()?;
    Ok(ok(json!({
        "freed_bytes": res.freed_bytes,
        "removed_dirs": res.removed_dirs,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StagingDownloadRequest {
    candidate_id: String,
    #[serde(default)]
    auto_install: bool,
    #[serde(default)]
    confirm_stop_services: bool,
    /// 为 true 时只下载原始文件，下载结束后由后端自主唤醒同会话 AI 核验、补头像与整理。
    #[serde(default)]
    handoff_to_agent: bool,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(
        default,
        alias = "confirm_compliance",
        alias = "confirm_source_compliance"
    )]
    compliance_confirmed: Option<bool>,
}

async fn handle_staging_download(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<StagingDownloadRequest>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    if req.compliance_confirmed != Some(true) {
        return Err(ApiError::invalid(
            "请先确认来源合规与个人设备自用声明后再下载",
        ));
    }
    if req.auto_install {
        if !req.confirm_stop_services {
            return Err(ApiError::invalid(
                "confirm_stop_services must be true when auto_install is enabled",
            ));
        }
        if let Some(ref tier) = req.tier {
            validate_tier(tier)?;
        }
    }

    let _ = refresh_import_and_frozen_state(&state).await;

    let candidate = state
        .candidates
        .take(req.candidate_id.trim())
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "candidate '{}' not found or already consumed",
                req.candidate_id
            ))
        })?;

    let effective_session_id = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| candidate.session_id.clone());

    let weight_targets = candidate.download_urls.clone();
    let total_files = weight_targets.len() + usize::from(candidate.avatar_url.is_some());

    let dl_guard = match state.workspace.try_begin_download(
        Some(candidate.display_name.clone()),
        Some(req.candidate_id.clone()),
        total_files,
    ) {
        Ok(g) => g,
        Err(err) => {
            state.candidates.restore(candidate);
            return Err(err);
        }
    };
    dl_guard.set_session_id(effective_session_id.clone());

    if let Some(ref sid) = effective_session_id {
        state.runs.touch_session(sid);
        let _ = state
            .sessions
            .update_candidate_state(sid, &req.candidate_id, "downloading", None);
    }

    let download_id = dl_guard.download_id().to_string();
    let candidate_id = req.candidate_id.clone();
    let bg_candidate_id = candidate_id.clone();
    let bg_download_id = download_id.clone();
    let auto_install = req.auto_install;
    let handoff_to_agent = req.handoff_to_agent;
    let tier = req.tier;
    let bg_session_id = effective_session_id.clone();
    let bg_state = state.clone();

    tokio::spawn(async move {
        let _op_guard = ActiveOpGuard::acquire(bg_state.clone());
        let policy = Arc::new(bg_state.skills_snapshot().policy);

        // 1. 先下载权重/索引/压缩包主文件；失败记录错误终态并在 handoff 模式下自主触发 AI 续写分析。
        let weight_files = match bg_state
            .workspace
            .fetch_files(
                &bg_state.http,
                &policy,
                &bg_state.secrets,
                &weight_targets,
                Some(&bg_candidate_id),
                Some(&dl_guard),
            )
            .await
        {
            Ok(files) => files,
            Err(err) => {
                let reason = err.reason.clone();
                dl_guard.finish_error(reason.clone());
                if let Some(ref sid) = bg_session_id {
                    let _ = bg_state
                        .sessions
                        .update_candidate_state(sid, &bg_candidate_id, "failed", None);
                    if handoff_to_agent {
                        let prompt = format!(
                            "【系统通知】候选音色「{}」下载未成功，原因：{}。\
                             请用简洁温和的中文向用户说明原因，并给出下一步建议（例如重试、换用其他镜像/社区源或更换候选）。",
                            candidate.display_name, reason
                        );
                        if let Err(err_reason) = try_spawn_continuation_run(
                            bg_state.clone(),
                            sid,
                            format!("「{}」下载未能完成", candidate.display_name),
                            prompt,
                            None,
                            Some(bg_download_id.clone()),
                        ) {
                            bg_state
                                .workspace
                                .set_last_download_handoff_failed(&bg_download_id, err_reason);
                        }
                    }
                }
                return;
            }
        };

        // 2. 权重完成后尽力下载可选头像（404 / SVG / 超限仅告警跳过，绝不中断主流程）。
        let mut optional_avatar: Option<String> = None;
        if let Some(ref av_url) = candidate.avatar_url {
            let av_target = [FetchTarget {
                url: av_url.clone(),
                filename: None,
            }];
            match bg_state
                .workspace
                .fetch_files(
                    &bg_state.http,
                    &policy,
                    &bg_state.secrets,
                    &av_target,
                    Some(&bg_candidate_id),
                    Some(&dl_guard),
                )
                .await
            {
                Ok(mut fetched_av) => {
                    if let Some(first) = fetched_av.pop() {
                        optional_avatar = Some(first.rel_path);
                    }
                }
                Err(err) => {
                    eprintln!(
                        "mozart-finder: skipped optional avatar download for '{}': {err}",
                        candidate.display_name
                    );
                }
            }
        }

        if handoff_to_agent {
            let mut rel_paths: Vec<String> =
                weight_files.iter().map(|f| f.rel_path.clone()).collect();
            if let Some(ref av) = optional_avatar {
                rel_paths.push(av.clone());
            }
            dl_guard.finish_downloaded(rel_paths.clone());

            if let Some(ref sid) = bg_session_id {
                let _ = bg_state.sessions.update_candidate_state(
                    sid,
                    &bg_candidate_id,
                    "downloaded",
                    None,
                );
                let prompt = build_handoff_curation_prompt(
                    &candidate,
                    &rel_paths,
                    optional_avatar.is_some(),
                    auto_install,
                );
                let auto_hook = auto_install.then(|| AutoInstallAfterHandoff {
                    candidate_id: bg_candidate_id.clone(),
                    session_id: sid.clone(),
                    tier: tier.clone(),
                });
                if let Err(err_reason) = try_spawn_continuation_run(
                    bg_state.clone(),
                    sid,
                    format!("已下载「{}」，正在检查并整理…", candidate.display_name),
                    prompt,
                    auto_hook,
                    Some(bg_download_id.clone()),
                ) {
                    bg_state
                        .workspace
                        .set_last_download_handoff_failed(&bg_download_id, err_reason);
                }
            } else {
                bg_state.workspace.set_last_download_handoff_failed(
                    &bg_download_id,
                    "缺少关联会话，无法自动接力检查与整理".to_string(),
                );
            }
            return;
        }

        curate_fetched_and_maybe_install(
            &bg_state,
            &candidate,
            &weight_files,
            optional_avatar,
            &dl_guard,
            auto_install,
            tier,
        )
        .await;
    });

    Ok(ok(json!({
        "download_id": download_id,
        "candidate_id": candidate_id,
        "item_id": Value::Null,
        "state": "downloading",
        "status": "downloading",
        "auto_install": auto_install,
        "handoff_to_agent": handoff_to_agent,
        "session_id": effective_session_id,
    })))
}

/// 构造下载完成后自动交接给 AI 检查、补齐头像/人物资料并整理的续跑提示词。
pub fn build_handoff_curation_prompt(
    candidate: &RegisteredCandidate,
    rel_paths: &[String],
    has_avatar: bool,
    auto_install: bool,
) -> String {
    let files_joined = rel_paths.join(", ");
    let avatar_instruction = if has_avatar {
        "已随权重一并下载参考头像，整理时请直接传入 avatar_path。"
    } else {
        "当前尚未包含头像文件：若压缩包内没有自带栅格图，请优先复用前面查人物资料时已获得的合规头像链接直接调用 ws_fetch 拉取；若前面未取得，则按系统提示中已启用的人物情报与头像源规则查询并拉取合适头像到 downloads 子目录后再整理；确实无合适图片再留空。"
    };
    let install_instruction = if auto_install {
        "用户已勾选下载后自动安装：请你完成 ws_inspect、补齐头像与人物资料、ws_curate 并调用 present_cards 展示 staged_item 卡片；若兼容性预检通过，后端会自动接管提交编译安装（你无需再额外生成 install_models 提案）。"
    } else {
        "请完成 ws_inspect、补齐头像与人物资料、ws_curate，并调用 present_cards 展示 staged_item 卡片，然后用简洁中文告知整理结果与预检结论。"
    };
    format!(
        "【系统通知】候选音色「{}」（source_id={}，repo_id={}，license={}，page_url={}）的原始文件已下载至原料工作区：{}。\
         请立即依次执行：1) 调用 ws_inspect 检查下载文件结构与兼容性；2) {} 3) 调用 ws_curate 整理为标准待安装条目（结合本会话已查到的人物资料准确填写 display_name、tags、note、voice_hint 与贴合角色声线的 sculptor_params，并保留完整来源元数据）；4) {}",
        candidate.display_name,
        candidate.source_id.as_deref().unwrap_or("unknown"),
        candidate.repo_id.as_deref().unwrap_or("unknown"),
        candidate.license.as_deref().unwrap_or("unknown"),
        candidate.page_url.as_deref().unwrap_or(""),
        files_joined,
        avatar_instruction,
        install_instruction,
    )
}

/// 整理已下载的候选文件，并在 `auto_install == true` 时提交给 `daemon` 并挂载安装监视器（不提前置 `installed: true`）。
pub async fn curate_fetched_and_maybe_install(
    state: &Arc<AppState>,
    candidate: &RegisteredCandidate,
    weight_files: &[FetchedFile],
    optional_avatar: Option<String>,
    dl_guard: &DownloadGuard,
    auto_install: bool,
    tier: Option<String>,
) {
    let primary = weight_files
        .iter()
        .find(|f| f.kind == "pth" || f.kind == "zip")
        .map(|f| f.rel_path.clone());
    let index = weight_files
        .iter()
        .find(|f| f.kind == "index")
        .map(|f| f.rel_path.clone());
    let avatar = optional_avatar.or_else(|| {
        weight_files
            .iter()
            .find(|f| f.kind == "image")
            .map(|f| f.rel_path.clone())
    });

    let Some(source_path) = primary else {
        dl_guard.finish_error("下载完成但未找到可用的 .pth 或 .zip 权重文件");
        return;
    };

    dl_guard.set_stage("curating");
    let installed_ids: Vec<String> = state
        .daemon
        .list_models()
        .await
        .map(|list| list.into_iter().map(|m| m.id).collect())
        .unwrap_or_default();

    let manifest = match state
        .workspace
        .curate(
            CurateRequest {
                source_path,
                index_path: index,
                avatar_path: avatar,
                display_name: Some(candidate.display_name.clone()),
                tags: candidate.tags.clone(),
                note: candidate.summary.clone(),
                voice_hint: candidate.voice_hint,
                sculptor_params: None,
                source_id: candidate.source_id.clone(),
                repo_id: candidate.repo_id.clone(),
                page_url: candidate.page_url.clone(),
                license: candidate.license.clone(),
                ..CurateRequest::default()
            },
            &installed_ids,
        )
        .await
    {
        Ok(m) => m,
        Err(err) => {
            dl_guard.finish_error(err.reason);
            return;
        }
    };

    dl_guard.set_item_id(manifest.item_id.clone());

    if auto_install {
        dl_guard.set_stage("installing");
        match submit_install_items(
            state.clone(),
            &[manifest.item_id.clone()],
            tier,
            None,
            false,
            candidate.session_id.clone(),
        )
        .await
        {
            Ok(_) => {
                if let Some(ref sid) = candidate.session_id {
                    let _ = state.sessions.update_candidate_state(
                        sid,
                        &candidate.candidate_id,
                        "installing",
                        Some(&manifest.item_id),
                    );
                }
                dl_guard.finish_success(Some(manifest.item_id), "installing");
            }
            Err(err) => {
                dl_guard.finish_error(err.reason);
            }
        }
    } else {
        if let Some(ref sid) = candidate.session_id {
            let _ = state.sessions.update_candidate_state(
                sid,
                &candidate.candidate_id,
                "saved",
                Some(&manifest.item_id),
            );
        }
        dl_guard.finish_success(Some(manifest.item_id), "completed");
    }
}

async fn handle_staging_cancel(State(state): State<Arc<AppState>>) -> Response {
    state.touch_activity();
    let (cancelled, download_id) = state.workspace.cancel_active_download();
    ok(json!({
        "cancelled": cancelled,
        "download_id": download_id,
    }))
}

async fn handle_staging_avatar(
    State(state): State<Arc<AppState>>,
    AxumPath(item_id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let (bytes, mime) = state.workspace.read_item_avatar(&item_id)?;
    let resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static(mime))
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .body(Body::from(bytes))
        .map_err(|e| ApiError::internal(format!("build avatar response: {e}")))?;
    Ok(resp)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallSingleRequest {
    confirm_stop_services: bool,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    item_ids: Option<Vec<String>>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(
        default,
        alias = "confirm_compliance",
        alias = "confirm_source_compliance"
    )]
    compliance_confirmed: Option<bool>,
}

async fn handle_staging_install_single(
    State(state): State<Arc<AppState>>,
    AxumPath(item_id): AxumPath<String>,
    JsonBody(req): JsonBody<InstallSingleRequest>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    if !req.confirm_stop_services {
        return Err(ApiError::invalid(
            "confirm_stop_services must be true to install a model",
        ));
    }
    if req.compliance_confirmed == Some(false) {
        return Err(ApiError::invalid(
            "请先确认来源合规与个人设备自用声明后再安装",
        ));
    }
    let targets = match req.item_ids.filter(|list| !list.is_empty()) {
        Some(list) => list,
        None => vec![item_id],
    };
    let use_batch = targets.len() > 1;
    let session_id = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut data = submit_install_items(
        state,
        &targets,
        req.tier,
        req.model_id,
        use_batch,
        session_id.clone(),
    )
    .await?;
    if let Some(obj) = data.as_object_mut() {
        obj.insert("session_id".to_string(), json!(session_id));
    }
    Ok(ok(data))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallBatchRequest {
    item_ids: Vec<String>,
    confirm_stop_services: bool,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(
        default,
        alias = "confirm_compliance",
        alias = "confirm_source_compliance"
    )]
    compliance_confirmed: Option<bool>,
}

async fn handle_staging_install_batch(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<InstallBatchRequest>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    if req.item_ids.is_empty() {
        return Err(ApiError::invalid("item_ids must not be empty"));
    }
    if !req.confirm_stop_services {
        return Err(ApiError::invalid(
            "confirm_stop_services must be true to install models",
        ));
    }
    if req.compliance_confirmed == Some(false) {
        return Err(ApiError::invalid(
            "请先确认来源合规与个人设备自用声明后再安装",
        ));
    }
    let session_id = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut data = submit_install_items(
        state,
        &req.item_ids,
        req.tier,
        None,
        true,
        session_id.clone(),
    )
    .await?;
    if let Some(obj) = data.as_object_mut() {
        obj.insert("session_id".to_string(), json!(session_id));
    }
    Ok(ok(data))
}

async fn handle_staging_delete(
    State(state): State<Arc<AppState>>,
    AxumPath(item_id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let freed_bytes = state.workspace.delete_item(&item_id)?;
    Ok(ok(json!({
        "item_id": item_id,
        "deleted": true,
        "freed_bytes": freed_bytes,
    })))
}

// ============================================================================
// Level-3 Proposals: Confirm / Reject + Persisted Status + Auto Continuation
// ============================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalConfirmRequest {
    #[serde(default)]
    confirm_stop_services: Option<bool>,
    #[serde(
        default,
        alias = "confirm_compliance",
        alias = "confirm_source_compliance"
    )]
    compliance_confirmed: Option<bool>,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalRejectRequest {
    #[serde(default)]
    session_id: Option<String>,
}

async fn handle_proposal_confirm(
    State(state): State<Arc<AppState>>,
    AxumPath(proposal_id): AxumPath<String>,
    OptionalJsonBody(req): OptionalJsonBody<ProposalConfirmRequest>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let pending = state.proposals.peek(&proposal_id)?;
    if pending.status != ProposalStatus::Pending {
        return Err(ApiError::code(
            "Rejected",
            format!("proposal '{proposal_id}' is already {:?}", pending.status),
        ));
    }

    let effective_session_id = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| pending.session_id.clone());

    match pending.action_type {
        ProposalActionType::InstallModels => {
            if req.confirm_stop_services != Some(true) {
                return Err(ApiError::invalid(
                    "confirm_stop_services must be true to confirm model installation",
                ));
            }
            if req.compliance_confirmed == Some(false) {
                return Err(ApiError::invalid(
                    "请先确认来源合规与个人设备自用声明后再安装",
                ));
            }
            let effective_tier = req.tier.or(pending.tier.clone());
            let force_batch = pending.item_ids.len() > 1;
            let proposal = state
                .proposals
                .transition_if_pending(&proposal_id, ProposalStatus::Confirmed)?;
            let install_data = match submit_install_items(
                state.clone(),
                &proposal.item_ids,
                effective_tier,
                None,
                force_batch,
                effective_session_id.clone(),
            )
            .await
            {
                Ok(data) => data,
                Err(err) => {
                    state.proposals.restore_pending(&proposal_id);
                    return Err(err);
                }
            };
            if let Some(ref sid) = effective_session_id {
                let _ = state
                    .sessions
                    .update_proposal_status(sid, &proposal_id, "confirmed");
            }
            let job_id = install_data.get("job_id").cloned().unwrap_or(Value::Null);
            let batch_id = install_data.get("batch_id").cloned().unwrap_or(Value::Null);
            Ok(ok(json!({
                "proposal_id": proposal.proposal_id,
                "action_type": proposal.action_type,
                "status": "confirmed",
                "job_id": job_id,
                "batch_id": batch_id,
                "session_id": effective_session_id,
                "continuation_started": false,
                "run_id": Value::Null,
                "result": install_data,
            })))
        }
        ProposalActionType::DeleteStaging => {
            let proposal = state
                .proposals
                .transition_if_pending(&proposal_id, ProposalStatus::Confirmed)?;
            let mut deleted_items = Vec::new();
            let mut deleted_names = Vec::new();
            let mut freed_bytes: u64 = 0;
            for item_id in &proposal.item_ids {
                let label = state
                    .workspace
                    .get_item(item_id)
                    .map(|m| m.display_name)
                    .unwrap_or_else(|_| item_id.clone());
                match state.workspace.delete_item(item_id) {
                    Ok(freed) => {
                        freed_bytes = freed_bytes.saturating_add(freed);
                        deleted_items.push(item_id.clone());
                        deleted_names.push(label);
                    }
                    Err(err) => {
                        if deleted_items.is_empty() {
                            state.proposals.restore_pending(&proposal_id);
                        }
                        return Err(err);
                    }
                }
            }

            let mut continuation_run_id: Option<String> = None;
            if let Some(ref sid) = effective_session_id {
                let _ = state
                    .sessions
                    .update_proposal_status(sid, &proposal_id, "confirmed");
                let freed_mb = (freed_bytes as f64) / (1024.0 * 1024.0);
                let prompt = format!(
                    "【系统通知】用户已确认执行清理操作，已删除暂存条目：{}（共 {} 项，释放约 {:.1} MiB 空间）。\
                     请用 1~2 句简洁自然的中文向用户确认清理完成，并询问下一步需要。",
                    deleted_names.join("、"),
                    deleted_items.len(),
                    freed_mb
                );
                if let Ok(run) = try_spawn_continuation_run(
                    state.clone(),
                    sid,
                    format!("已确认清理 {} 项暂存原料", deleted_items.len()),
                    prompt,
                    None,
                    None,
                ) {
                    continuation_run_id = Some(run.run_id.clone());
                }
            }

            Ok(ok(json!({
                "proposal_id": proposal.proposal_id,
                "action_type": proposal.action_type,
                "status": "confirmed",
                "deleted_ids": deleted_items,
                "session_id": effective_session_id,
                "continuation_started": continuation_run_id.is_some(),
                "run_id": continuation_run_id,
                "result": {
                    "deleted_items": deleted_items,
                    "freed_bytes": freed_bytes,
                },
            })))
        }
    }
}

async fn handle_proposal_reject(
    State(state): State<Arc<AppState>>,
    AxumPath(proposal_id): AxumPath<String>,
    OptionalJsonBody(req): OptionalJsonBody<ProposalRejectRequest>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let proposal = state
        .proposals
        .transition_if_pending(&proposal_id, ProposalStatus::Rejected)?;

    let effective_session_id = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| proposal.session_id.clone());

    let mut continuation_run_id: Option<String> = None;
    if let Some(ref sid) = effective_session_id {
        let _ = state
            .sessions
            .update_proposal_status(sid, &proposal_id, "rejected");
        let action_label = match proposal.action_type {
            ProposalActionType::InstallModels => "模型编译安装",
            ProposalActionType::DeleteStaging => "清理暂存原料",
        };
        let prompt = format!(
            "【系统通知】用户已取消「{}」（摘要：{}），本机未做任何改动。\
             请用 1~2 句简洁自然的中文回应用户，告知已取消且设备未作改动，并询问下一步打算。",
            action_label, proposal.summary
        );
        if let Ok(run) = try_spawn_continuation_run(
            state.clone(),
            sid,
            format!("已取消{action_label}"),
            prompt,
            None,
            None,
        ) {
            continuation_run_id = Some(run.run_id.clone());
        }
    }

    Ok(ok(json!({
        "proposal_id": proposal.proposal_id,
        "action_type": proposal.action_type,
        "status": "rejected",
        "session_id": effective_session_id,
        "continuation_started": continuation_run_id.is_some(),
        "run_id": continuation_run_id,
    })))
}

// ============================================================================
// Install Submission & Background Install Watcher (NO premature installed=true)
// ============================================================================

async fn submit_install_items(
    state: Arc<AppState>,
    item_ids: &[String],
    tier: Option<String>,
    single_model_id_override: Option<String>,
    use_batch_command: bool,
    session_id: Option<String>,
) -> Result<Value, ApiError> {
    if let Some(ref t) = tier {
        validate_tier(t)?;
    }

    let mut requests = Vec::with_capacity(item_ids.len());
    for item_id in item_ids {
        let (manifest, paths) = state.workspace.item_manifest_and_paths(item_id)?;
        let model_id = if item_ids.len() == 1 {
            single_model_id_override
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| manifest.model_id.clone())
        } else {
            manifest.model_id.clone()
        };
        requests.push(ModelImportSubmitRequest {
            source_path: paths.pth_path.to_string_lossy().into_owned(),
            index_path: paths
                .index_path
                .map(|p| p.to_string_lossy().into_owned()),
            model_id: Some(model_id),
            meta: Some(manifest.to_meta_input()),
            avatar_path: paths
                .avatar_path
                .map(|p| p.to_string_lossy().into_owned()),
            tier: tier.clone(),
            item_id: Some(item_id.clone()),
            sculptor_params: manifest.sculptor_params,
            confirm_stop_services: true,
        });
    }

    // 提交编译期间冻结新下载，让出 8 GB 统一内存给 daemon 导出与编译进程；
    // 绝不在此处提前置 `installed = true`——改由后台 install-watcher 确认 Completed 且已注册到模型库后再标记。
    state.workspace.set_downloads_frozen(true);
    let submit_res: Result<(Value, Vec<(String, String)>, Option<String>), ApiError> = async {
        if !use_batch_command && requests.len() == 1 {
            let req = requests.remove(0);
            let data = state.daemon.model_import_submit(req).await?;
            let tracked = vec![(item_ids[0].clone(), data.model_id.clone())];
            let job_id = Some(data.job_id.clone());
            Ok((
                json!({
                    "item_id": item_ids[0],
                    "job_id": data.job_id,
                    "model_id": data.model_id,
                    "state": data.state,
                }),
                tracked,
                job_id,
            ))
        } else {
            let batch_req = ModelImportBatchSubmitRequest {
                items: requests,
                confirm_stop_services: true,
            };
            let data = state.daemon.model_import_batch_submit(batch_req).await?;
            let tracked: Vec<(String, String)> = item_ids
                .iter()
                .zip(data.jobs.iter())
                .map(|(iid, job)| (iid.clone(), job.model_id.clone()))
                .collect();
            let batch_id = Some(data.batch_id.clone());
            Ok((
                json!({
                    "batch_id": data.batch_id,
                    "jobs": data.jobs,
                }),
                tracked,
                batch_id,
            ))
        }
    }
    .await;

    match submit_res {
        Ok((value, tracked_items, tracking_id)) => {
            let watcher_state = state.clone();
            tokio::spawn(async move {
                watch_install_job(
                    watcher_state,
                    tracked_items,
                    tracking_id,
                    session_id,
                    INSTALL_WATCH_POLL_INTERVAL,
                )
                .await;
            });
            Ok(value)
        }
        Err(err) => {
            state.workspace.set_downloads_frozen(false);
            Err(err)
        }
    }
}

/// 后台轮询 `daemon.model_import_status()` 直至终态：
/// 仅当 `Completed` 且在 `daemon.list_models()` 中验证存在时才置暂存条目为 `installed = true`；
/// 终态后自动解冻下载并在关联会话触发后台 AI 续写总结。
pub async fn watch_install_job(
    state: Arc<AppState>,
    tracked_items: Vec<(String, String)>,
    tracking_id: Option<String>,
    session_id: Option<String>,
    poll_interval: Duration,
) {
    let _op_guard = ActiveOpGuard::acquire(state.clone());
    let deadline = Instant::now() + INSTALL_WATCH_MAX_DURATION;
    let mut consecutive_errors: u32 = 0;

    let final_status = loop {
        tokio::time::sleep(poll_interval).await;
        if Instant::now() >= deadline {
            break None;
        }
        match state.daemon.model_import_status().await {
            Ok(st) => {
                consecutive_errors = 0;
                if matches!(
                    st.state,
                    ModelImportState::Running | ModelImportState::Cancelling
                ) {
                    continue;
                }
                break Some(st);
            }
            Err(_) => {
                consecutive_errors += 1;
                if consecutive_errors >= INSTALL_WATCH_MAX_CONSECUTIVE_ERRORS {
                    break None;
                }
            }
        }
    };

    // 无论成功、失败或超时结束，立即解除下载冻结。
    state.workspace.set_downloads_frozen(false);

    let Some(st) = final_status else {
        return;
    };

    // 通过 `daemon.list_models()` 二次验证模型确实存在后才更新暂存条目 `installed = true`。
    let installed_set: HashSet<String> = state
        .daemon
        .list_models()
        .await
        .map(|list| list.into_iter().map(|m| m.id).collect())
        .unwrap_or_default();

    let mut verified_installed_models: Vec<String> = Vec::new();
    let mut missing_or_failed_models: Vec<String> = Vec::new();

    for (item_id, expected_model_id) in &tracked_items {
        let item_completed = if !st.batch_results.is_empty() {
            st.batch_results
                .iter()
                .find(|r| r.model_id == *expected_model_id)
                .is_some_and(|r| r.state == ModelImportState::Completed)
        } else {
            st.state == ModelImportState::Completed
        };

        if item_completed && installed_set.contains(expected_model_id) {
            let _ = state.workspace.mark_installed(item_id, expected_model_id);
            verified_installed_models.push(expected_model_id.clone());
        } else {
            missing_or_failed_models.push(expected_model_id.clone());
        }
    }

    if !installed_set.is_empty() {
        let _ = state.workspace.reconcile_installed(&installed_set);
    }

    let Some(ref sid) = session_id else {
        return;
    };

    let history_detail = state
        .daemon
        .model_import_history(Some(5))
        .await
        .ok()
        .and_then(|h| {
            h.records.into_iter().find(|r| {
                tracking_id
                    .as_deref()
                    .is_some_and(|tid| r.job_id == tid || r.batch_id.as_deref() == Some(tid))
                    || tracked_items.iter().any(|(_, mid)| r.model_id == *mid)
            })
        });

    let failure_class = st
        .failure_class
        .or_else(|| history_detail.as_ref().and_then(|r| r.failure_class));
    let err_text = st
        .error
        .clone()
        .or_else(|| history_detail.as_ref().and_then(|r| r.error.clone()));
    let guidance = match failure_class {
        Some(ModelImportFailureClass::ResourceOrTimeout) => {
            "（失败归因：显存或编译超时，建议用户改用更轻量的 balanced 或 compact 档位重试）"
        }
        Some(ModelImportFailureClass::IncompatibleWeight) => {
            "（失败归因：权重不兼容，Mozart 仅支持标准 RVC v2 且带 F0 的权重）"
        }
        Some(ModelImportFailureClass::ToolchainUnavailable) => {
            "（失败归因：设备导出或编译工具链不可用，需检查设备环境）"
        }
        None => "",
    };

    let (display_msg, prompt_msg) = match st.state {
        ModelImportState::Completed if !verified_installed_models.is_empty() && missing_or_failed_models.is_empty() => {
            (
                format!("模型安装完成：{}", verified_installed_models.join("、")),
                format!(
                    "【系统通知】模型编译安装已全部成功，并在设备模型库中验证可用：{}。\
                     请用简洁友好的中文向用户报喜，提醒可在「角色切换」页面立即切换试用，并顺带提示如需节省磁盘空间可以清理原料暂存文件。",
                    verified_installed_models.join("、")
                ),
            )
        }
        ModelImportState::Cancelled => (
            "已取消模型安装".to_string(),
            "【系统通知】模型编译安装已被用户取消，已恢复原服务状态。请用 1~2 句简洁中文告知用户已取消，并询问下一步需要。".to_string(),
        ),
        _ => {
            let reason = err_text.unwrap_or_else(|| {
                if !missing_or_failed_models.is_empty() {
                    format!(
                        "以下模型未在设备模型库中就绪：{}",
                        missing_or_failed_models.join("、")
                    )
                } else {
                    "编译安装未成功".to_string()
                }
            });
            (
                "模型安装未能完成".to_string(),
                format!(
                    "【系统通知】模型编译安装结束（状态：{:?}，成功：{}，未成功：{}），原因：{}{guidance}。\
                     请用清晰温和的中文向用户说明真实结果与原因，并给出具体可操作的下一步建议。",
                    st.state,
                    if verified_installed_models.is_empty() {
                        "无".to_string()
                    } else {
                        verified_installed_models.join("、")
                    },
                    if missing_or_failed_models.is_empty() {
                        "无".to_string()
                    } else {
                        missing_or_failed_models.join("、")
                    },
                    reason,
                ),
            )
        }
    };

    let _ = try_spawn_continuation_run(state, sid, display_msg, prompt_msg, None, None);
}

/// 仅在 daemon 不可达的离线场景下作为兜底，将 `[finder]` 非敏感字段写回 `mozart.toml`（严禁写入密钥）。
fn persist_finder_non_sensitive_toml(path: &Path, cfg: &FinderConfig) -> Result<(), String> {
    if !path.is_file() {
        return Err("config file does not exist".to_string());
    }
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut doc: toml::Value = toml::from_str(&raw).map_err(|e| e.to_string())?;
    let root = doc
        .as_table_mut()
        .ok_or_else(|| "root TOML is not a table".to_string())?;
    let finder_table = root
        .entry("finder".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| "[finder] is not a table".to_string())?;

    finder_table.insert(
        "llm_base_url".to_string(),
        toml::Value::String(cfg.llm_base_url.clone()),
    );
    finder_table.insert(
        "llm_model".to_string(),
        toml::Value::String(cfg.llm_model.clone()),
    );
    finder_table.insert(
        "idle_timeout_secs".to_string(),
        toml::Value::Integer(cfg.idle_timeout_secs as i64),
    );
    finder_table.insert(
        "max_tool_steps".to_string(),
        toml::Value::Integer(i64::from(cfg.max_tool_steps)),
    );
    match &cfg.enabled_sources {
        Some(list) => {
            finder_table.insert(
                "enabled_sources".to_string(),
                toml::Value::Array(list.iter().cloned().map(toml::Value::String).collect()),
            );
        }
        None => {
            finder_table.remove("enabled_sources");
        }
    }

    let rendered = toml::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".mozart-finder-cfg.{}.tmp", std::process::id()));
    fs::write(&tmp, rendered).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}
