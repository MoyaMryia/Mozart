//! `mozart-finder` HTTP/SSE 路由（Unix Domain Socket）、配置持久化与空闲自动退出（SPEC-14）。

use crate::agent::{
    build_system_preamble, run_agent_turn, AgentEvent, AgentTurnParams, CandidateRegistry,
    ProposalActionType, ProposalRegistry, ProposalStatus, RegisteredCandidate, ToolRuntime,
};
use crate::daemon_client::DaemonClient;
use crate::error::{ok, ApiError};
use crate::net::{validate_llm_base_url, SafeHttpClient};
use crate::secrets::{redact_secrets_in_text, SecretsPatch, SecretsStore};
use crate::sessions::{
    make_session_title, now_unix_ms, SessionMessage, SessionRecord, SessionStore,
};
use crate::skills::SkillRegistry;
use crate::workspace::{
    validate_tier, CurateRequest, DownloadGuard, FetchTarget, FetchedFile, Workspace,
    WorkspaceConfig,
};
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Path as AxumPath, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use mozart_core::config::{Config, FinderConfig};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    ModelImportBatchSubmitRequest, ModelImportState, ModelImportSubmitRequest,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::sync::{mpsc, Notify};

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
    last_activity_ms: AtomicU64,
    active_ops: AtomicUsize,
    shutdown_notify: Arc<Notify>,
}

/// 活跃操作守卫（对话流或下载期间暂停空闲退出看门狗）。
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

        Ok(Arc::new(Self {
            config_path,
            finder_config: RwLock::new(finder_cfg),
            secrets,
            skills: RwLock::new(skills),
            http,
            workspace,
            sessions,
            daemon,
            candidates: Arc::new(CandidateRegistry::default()),
            proposals: Arc::new(ProposalRegistry::default()),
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
        .route("/api/v1/finder/staging", get(handle_get_staging))
        .route(
            "/api/v1/finder/staging/download",
            post(handle_staging_download),
        )
        .route("/api/v1/finder/staging/cancel", post(handle_staging_cancel))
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
            if active > 0 || watchdog_state.workspace.is_download_active() {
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

/// 若此前因提交安装冻结下载，向 daemon 查询编译状态并在结束后解除冻结。
async fn refresh_downloads_frozen(state: &AppState) {
    if state.workspace.is_downloads_frozen() {
        if let Ok(st) = state.daemon.model_import_status().await {
            if !matches!(
                st.state,
                ModelImportState::Running | ModelImportState::Cancelling
            ) {
                state.workspace.set_downloads_frozen(false);
            }
        }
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
        Some(list) => list.clone(),
        None => state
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
        if steps == 0 || steps > 32 {
            return Err(ApiError::invalid("max_tool_steps must be within 1..=32"));
        }
    }

    // 1. 敏感凭据只写入 0600 secrets_path，绝不写入 mozart.toml。
    if req.llm_api_key.is_some() || req.source_tokens.is_some() {
        let key_patch = req
            .llm_api_key
            .map(|opt| opt.unwrap_or_default());
        state.secrets.apply_patch(SecretsPatch {
            llm_api_key: key_patch,
            source_tokens: req.source_tokens,
        })?;
    }

    // 2. 更新内存非敏感配置，并在配置文件可写时同步 [finder] 非敏感字段。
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

    if let Some(ref cfg_path) = state.config_path {
        if let Err(err) = persist_finder_non_sensitive_toml(cfg_path, &updated_cfg) {
            eprintln!("mozart-finder: skipped persisting [finder] to config file: {err}");
        }
    }

    if sources_changed {
        state.reload_skills();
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
    let summaries = reg.summaries(|slot| state.secrets.has_source_token(slot));
    ok(json!({
        "reloaded": true,
        "sources": summaries,
        "rejected": reg.rejected,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatRequest {
    message: String,
    #[serde(default)]
    session_id: Option<String>,
    /// 可选：写入会话历史供用户阅读的简短文案（用于下载完成后的自动接力，避免把内部路径存进可见历史）。
    #[serde(default)]
    display_message: Option<String>,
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

    let mut session = match req.session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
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

    let prior_history = session.messages.clone();
    // 在发送 `event: session` 与启动 LLM 前先落盘用户消息，避免首轮报错或中断导致后续续聊 404。
    let now = now_unix_ms();
    session.messages.push(SessionMessage {
        role: "user".to_string(),
        content: stored_user_message,
        cards: Vec::new(),
        proposals: Vec::new(),
        status_hints: Vec::new(),
        timestamp_unix_ms: now,
    });
    session.updated_unix_ms = now;
    let initial_secrets = state.secrets.secret_values_for_redaction();
    session = state.sessions.save(session, &initial_secrets)?;

    let skills = state.skills_snapshot();
    let preamble = build_system_preamble(&skills);
    let policy = Arc::new(skills.policy);

    let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
    let _ = tx.send(AgentEvent::Session {
        session_id: session.id.clone(),
        title: session.title.clone(),
    });
    let runtime = ToolRuntime {
        http: state.http.clone(),
        policy,
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx.clone(),
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
    };

    let task_state = state.clone();
    tokio::spawn(async move {
        let _op_guard = ActiveOpGuard::acquire(task_state.clone());
        let outcome = run_agent_turn(AgentTurnParams {
            llm_base_url: cfg.llm_base_url,
            llm_model: cfg.llm_model,
            llm_api_key,
            max_tool_steps: cfg.max_tool_steps,
            preamble,
            history: prior_history,
            user_message,
            runtime,
        })
        .await;

        let secrets = task_state.secrets.secret_values_for_redaction();
        match outcome {
            Ok(turn) => {
                session.messages.push(SessionMessage {
                    role: "assistant".to_string(),
                    content: turn.assistant_text.clone(),
                    cards: turn.cards,
                    proposals: turn.proposals,
                    status_hints: turn.status_hints,
                    timestamp_unix_ms: now_unix_ms(),
                });
                session.updated_unix_ms = now_unix_ms();
                if let Err(err) = task_state.sessions.save(session.clone(), &secrets) {
                    eprintln!(
                        "mozart-finder: failed to persist session '{}': {err}",
                        session.id
                    );
                }
                let _ = tx.send(AgentEvent::Done {
                    session_id: session.id,
                    message: turn.assistant_text,
                });
            }
            Err(err) => {
                let safe_reason = redact_secrets_in_text(&err.reason, &secrets);
                let _ = tx.send(AgentEvent::Error {
                    code: err.code,
                    reason: safe_reason,
                });
            }
        }
    });

    let stream = async_stream::stream! {
        while let Some(ev) = rx.recv().await {
            let (name, payload) = match ev {
                AgentEvent::Session { session_id, title } => {
                    ("session", json!({ "session_id": session_id, "title": title }))
                }
                AgentEvent::StatusHint { text } => ("status_hint", json!({ "text": text })),
                AgentEvent::TextDelta { delta } => ("text_delta", json!({ "delta": delta })),
                AgentEvent::Cards { cards } => ("cards", json!({ "cards": cards })),
                AgentEvent::ActionProposal(p) => ("action_proposal", p),
                AgentEvent::Done { session_id, message } => {
                    ("done", json!({ "session_id": session_id, "message": message }))
                }
                AgentEvent::Error { code, reason } => {
                    ("error", json!({ "code": code, "reason": reason }))
                }
            };
            let data = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
            yield Ok::<Event, Infallible>(Event::default().event(name).data(data));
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
    Ok(resp)
}

async fn handle_list_sessions(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    state.touch_activity();
    let sessions = state.sessions.list_summaries()?;
    Ok(ok(json!({ "sessions": sessions })))
}

async fn handle_get_session(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    let session = state.sessions.get(&id)?;
    Ok(ok(session.to_http_view()))
}

async fn handle_delete_session(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.touch_activity();
    state.sessions.delete(&id)?;
    Ok(ok(json!({ "id": id, "session_id": id, "deleted": true })))
}

async fn handle_get_staging(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    state.touch_activity();
    refresh_downloads_frozen(&state).await;
    let overview = state.workspace.overview()?;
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
        "download": download_view,
        "active_download": overview.active_download,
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
    /// 为 true 时只下载原始文件并回传相对路径，下载完成后由前端自动唤醒同会话 AI 核验、补头像与整理。
    #[serde(default)]
    handoff_to_agent: bool,
    #[serde(default)]
    tier: Option<String>,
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

    refresh_downloads_frozen(&state).await;

    let candidate = state
        .candidates
        .take(req.candidate_id.trim())
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "candidate '{}' not found or already consumed",
                req.candidate_id
            ))
        })?;

    let weight_targets = candidate.download_urls.clone();
    let total_files = weight_targets.len() + usize::from(candidate.avatar_url.is_some());

    let dl_guard = match state.workspace.try_begin_download(
        Some(candidate.display_name.clone()),
        Some(req.candidate_id.clone()),
        total_files,
    ) {
        Ok(g) => g,
        Err(err) => {
            // 未真正启动时按原 candidate_id 归还令牌，便于用户取消前一个下载后重试。
            state.candidates.restore(candidate);
            return Err(err);
        }
    };

    let download_id = dl_guard.download_id().to_string();
    let candidate_id = req.candidate_id.clone();
    let bg_candidate_id = candidate_id.clone();
    let auto_install = req.auto_install;
    let handoff_to_agent = req.handoff_to_agent;
    let tier = req.tier;
    let bg_state = state.clone();

    tokio::spawn(async move {
        let _op_guard = ActiveOpGuard::acquire(bg_state.clone());
        let policy = Arc::new(bg_state.skills_snapshot().policy);

        // 1. 先下载权重/索引/压缩包主文件；失败立即记录错误终态。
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
                dl_guard.finish_error(err.reason);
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
            dl_guard.finish_downloaded(rel_paths);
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
    })))
}

/// 整理已下载的候选文件，并在 `auto_install == true` 时直接向 `daemon` 提交安装，
/// 任何阶段错误均记录到 `DownloadProgress.error` 供前端轮询感知。
pub async fn curate_fetched_and_maybe_install(
    state: &AppState,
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
        match submit_install_items(state, &[manifest.item_id.clone()], tier, None, false).await {
            Ok(_) => {
                dl_guard.finish_success(Some(manifest.item_id), "installing");
            }
            Err(err) => {
                dl_guard.finish_error(err.reason);
            }
        }
    } else {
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
    let data = submit_install_items(&state, &targets, req.tier, req.model_id, use_batch).await?;
    Ok(ok(data))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallBatchRequest {
    item_ids: Vec<String>,
    confirm_stop_services: bool,
    #[serde(default)]
    tier: Option<String>,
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
    let data = submit_install_items(&state, &req.item_ids, req.tier, None, true).await?;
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
            // 先占位防止并发双击重复提交；若 daemon 提交失败立即回滚为 Pending 以便重试。
            let proposal = state
                .proposals
                .transition_if_pending(&proposal_id, ProposalStatus::Confirmed)?;
            let install_data = match submit_install_items(
                &state,
                &proposal.item_ids,
                effective_tier,
                None,
                force_batch,
            )
            .await
            {
                Ok(data) => data,
                Err(err) => {
                    state.proposals.restore_pending(&proposal_id);
                    return Err(err);
                }
            };
            let job_id = install_data.get("job_id").cloned().unwrap_or(Value::Null);
            let batch_id = install_data.get("batch_id").cloned().unwrap_or(Value::Null);
            Ok(ok(json!({
                "proposal_id": proposal.proposal_id,
                "action_type": proposal.action_type,
                "status": "confirmed",
                "job_id": job_id,
                "batch_id": batch_id,
                "result": install_data,
            })))
        }
        ProposalActionType::DeleteStaging => {
            let proposal = state
                .proposals
                .transition_if_pending(&proposal_id, ProposalStatus::Confirmed)?;
            let mut deleted_items = Vec::new();
            let mut freed_bytes: u64 = 0;
            for item_id in &proposal.item_ids {
                match state.workspace.delete_item(item_id) {
                    Ok(freed) => {
                        freed_bytes = freed_bytes.saturating_add(freed);
                        deleted_items.push(item_id.clone());
                    }
                    Err(err) => {
                        if deleted_items.is_empty() {
                            state.proposals.restore_pending(&proposal_id);
                        }
                        return Err(err);
                    }
                }
            }
            Ok(ok(json!({
                "proposal_id": proposal.proposal_id,
                "action_type": proposal.action_type,
                "status": "confirmed",
                "deleted_ids": deleted_items,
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
) -> Result<Response, ApiError> {
    state.touch_activity();
    let proposal = state
        .proposals
        .transition_if_pending(&proposal_id, ProposalStatus::Rejected)?;
    Ok(ok(json!({
        "proposal_id": proposal.proposal_id,
        "action_type": proposal.action_type,
        "status": "rejected",
    })))
}

async fn submit_install_items(
    state: &AppState,
    item_ids: &[String],
    tier: Option<String>,
    single_model_id_override: Option<String>,
    use_batch_command: bool,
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
            confirm_stop_services: true,
        });
    }

    // 提交编译期间冻结新下载，让出 8 GB 统一内存给 daemon 导出与编译进程；
    // 禁止在此处提前 `?` 跳出，确保任何提交失败都可靠解除冻结。
    state.workspace.set_downloads_frozen(true);
    let submit_res: Result<Value, ApiError> = async {
        if !use_batch_command && requests.len() == 1 {
            let req = requests.remove(0);
            let data = state.daemon.model_import_submit(req).await?;
            if let Err(err) = state.workspace.mark_installed(&item_ids[0], &data.model_id) {
                eprintln!(
                    "mozart-finder: failed to mark staging item '{}' installed: {err}",
                    item_ids[0]
                );
            }
            Ok(json!({
                "item_id": item_ids[0],
                "job_id": data.job_id,
                "model_id": data.model_id,
                "state": data.state,
            }))
        } else {
            let batch_req = ModelImportBatchSubmitRequest {
                items: requests,
                confirm_stop_services: true,
            };
            let data = state.daemon.model_import_batch_submit(batch_req).await?;
            for (item_id, job) in item_ids.iter().zip(data.jobs.iter()) {
                if let Err(err) = state.workspace.mark_installed(item_id, &job.model_id) {
                    eprintln!(
                        "mozart-finder: failed to mark staging item '{item_id}' installed: {err}"
                    );
                }
            }
            Ok(json!({
                "batch_id": data.batch_id,
                "jobs": data.jobs,
            }))
        }
    }
    .await;

    if submit_res.is_err() {
        state.workspace.set_downloads_frozen(false);
    }
    submit_res
}

/// 仅将 `[finder]` 段中的非敏感字段写回 `mozart.toml`（严禁写入密钥）。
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
