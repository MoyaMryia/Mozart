use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use mozart_core::config::{Config, FinderConfig, ModelImportConfig};
use mozart_core::ctl::{self, schema::SculptorParamsInput, Seqpacket};
use mozart_core::model_meta::VoiceHint;
use mozart_finder::agent::{
    build_chat_history, build_system_preamble, http_read_parameters_schema,
    load_persisted_registries, run_agent_turn_with_transport, AgentEvent, AgentTurnParams,
    CancelToken, HttpReadArgs, HttpReadTool, ProposalActionType, RegisteredCandidate, ToolRuntime,
    WsCurateArgs, WsUpdateMetaArgs,
};
use mozart_finder::server::{
    build_router, curate_fetched_and_maybe_install, spawn_session_run_with_transport,
    watch_install_job, AppState,
};
use mozart_finder::sessions::{now_unix_ms, SessionMessage, SessionRecord};
use mozart_finder::workspace::{
    classify_download_kind, derive_best_model_id, finalize_image_filename, AllowedFileKind,
    CurateRequest, FetchTarget, FetchedFile, InspectResult, UpdateItemMetaRequest,
};
use rig_core::http_client::{
    self as rig_http, BoxedStream, Bytes, HttpClientExt, LazyBody, MultipartForm,
    Request as RigRequest, Response as RigResponse, StreamingResponse,
};
use rig_core::tool::{args_schema, tool_definition};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::{mpsc, Notify};
use tower::ServiceExt;

const MINIMAL_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde";

fn make_test_state(dir: &tempfile::TempDir) -> (Arc<AppState>, PathBuf) {
    let cfg_path = dir.path().join("mozart.toml");
    fs::write(&cfg_path, "[daemon]\nsocket = \"daemon.sock\"\n").unwrap();

    let mut config = Config::default();
    config.daemon.run_dir = dir.path().to_path_buf();
    config.daemon.socket = "daemon.sock".to_string();
    config.daemon.rpc_timeout_ms = 2000;
    config.model_import = Some(ModelImportConfig {
        min_free_disk_bytes: 1024,
        tools_dir: dir.path().join("tools"),
        python_bin: PathBuf::from("python3"),
        ..ModelImportConfig::default()
    });
    config.finder = Some(FinderConfig {
        enabled: true,
        socket: "finder.sock".to_string(),
        idle_timeout_secs: 0,
        builtin_skills_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("skills"),
        user_skills_dir: dir.path().join("user-skills"),
        staging_dir: dir.path().join("staging"),
        sessions_dir: dir.path().join("sessions"),
        secrets_path: dir.path().join("state").join("finder-secrets.json"),
        max_staging_bytes: 64 * 1024 * 1024,
        max_tool_steps: 4,
        max_sessions: 3,
        llm_base_url: String::new(),
        llm_model: String::new(),
        enabled_sources: None,
    });

    let state = AppState::from_config(&config, Some(cfg_path.clone())).unwrap();
    (state, cfg_path)
}

async fn send_json(
    router: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value, axum::http::HeaderMap) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = if let Some(val) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&val).unwrap())
    } else {
        Body::empty()
    };
    let resp = router.clone().oneshot(builder.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    (status, json, headers)
}

#[tokio::test]
async fn http_config_masking_sources_reload_and_sessions_crud() {
    let dir = tempdir().unwrap();
    let (state, cfg_path) = make_test_state(&dir);
    let router = build_router(state.clone());

    // 1. PUT config updates non-sensitive TOML + 0600 secrets without echoing raw key
    let raw_key = "sk-test-api-key-7788";
    let (status, body, headers) = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({
            "llm_base_url": "https://api.openai.com/v1",
            "llm_model": "gpt-4o-mini",
            "llm_api_key": raw_key,
            "source_tokens": { "hf_token": "hf_secret_12345678" },
            "enabled_sources": ["huggingface", "bangumi"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["code"], "Ok");
    assert_eq!(body["data"]["llm_ready"], true);
    assert_eq!(body["data"]["api_key_configured"], true);
    assert_eq!(body["data"]["api_key_hint"], "sk-...7788");
    assert_eq!(body["data"]["secrets"]["llm_api_key"]["hint"], "sk-...7788");
    assert_eq!(body["data"]["token_slots"]["hf_token"]["configured"], true);
    assert!(!body.to_string().contains(raw_key));

    // Also verify frontend alias payload (`api_key` / `tokens`) works seamlessly
    let (alias_status, alias_body, _) = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({
            "api_key": "sk-frontend-key-9911",
            "tokens": { "github_token": "ghp_secret_11223344" }
        })),
    )
    .await;
    assert_eq!(alias_status, StatusCode::OK);
    assert_eq!(alias_body["data"]["api_key_hint"], "sk-...9911");
    assert_eq!(alias_body["data"]["token_slots"]["github_token"]["configured"], true);
    assert!(!alias_body.to_string().contains("sk-frontend-key-9911"));
    assert!(!alias_body.to_string().contains("ghp_secret_11223344"));

    // Restore raw_key for session redaction assertions below
    let _ = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({ "api_key": raw_key })),
    )
    .await;

    // Verify TOML does NOT contain secret, while secrets file has 0600 mode
    let toml_text = fs::read_to_string(&cfg_path).unwrap();
    assert!(toml_text.contains("gpt-4o-mini"));
    assert!(!toml_text.contains(raw_key));
    let secrets_mode = fs::metadata(state.secrets.path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(secrets_mode, 0o600);

    // Insecure http:// llm_base_url rejected
    let (bad_status, bad_body, _) = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({ "llm_base_url": "http://127.0.0.1:8080/v1" })),
    )
    .await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_body["status"], "error");

    // 2. Add a new user skill and reload sources
    let custom_dir = dir.path().join("user-skills/custom-src");
    fs::create_dir_all(&custom_dir).unwrap();
    fs::write(
        custom_dir.join("SKILL.md"),
        "---\nname: custom-src\ndisplay_name: Custom Source\nasset_kinds: [rvc]\napi_hosts: [custom.example.org]\n---\nGuide.\n",
    )
    .unwrap();
    let (status, body, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/sources/reload",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["reloaded"], true);
    let sources = body["data"]["sources"].as_array().unwrap();
    assert!(sources.iter().any(|s| s["name"] == "custom-src"));

    // 3. Session persistence: bounded retention (max_sessions = 3) + secret redaction + delete
    let secrets_for_redact = state.secrets.secret_values_for_redaction();
    for i in 1..=4u64 {
        state
            .sessions
            .save(
                SessionRecord {
                    id: format!("sess_{i}"),
                    title: format!("Session {i}"),
                    created_unix_ms: i * 1000,
                    updated_unix_ms: i * 1000,
                    messages: vec![SessionMessage {
                        role: "user".to_string(),
                        content: format!("hello {raw_key} #{i}"),
                        cards: Vec::new(),
                        proposals: Vec::new(),
                        status_hints: Vec::new(),
                        status: None,
                        error: None,
                        checkpoint_seq: None,
                        timestamp_unix_ms: i * 1000,
                    }],
                },
                &secrets_for_redact,
            )
            .unwrap();
    }

    let (status, list_body, _) =
        send_json(&router, Method::GET, "/api/v1/finder/sessions", None).await;
    assert_eq!(status, StatusCode::OK);
    let list = list_body["data"]["sessions"].as_array().unwrap();
    assert_eq!(list.len(), 3, "oldest session should be pruned");
    assert_eq!(list[0]["id"], "sess_4");
    assert_eq!(list[0]["session_id"], "sess_4");
    assert!(list[0].get("messages").is_none());

    let (status, detail_body, _) =
        send_json(&router, Method::GET, "/api/v1/finder/sessions/sess_4", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail_body["data"]["session_id"], "sess_4");
    assert!(!detail_body.to_string().contains(raw_key));
    assert!(detail_body["data"]["messages"][0]["text"]
        .as_str()
        .unwrap()
        .contains("[REDACTED]"));

    let (status, _, _) =
        send_json(&router, Method::DELETE, "/api/v1/finder/sessions/sess_4", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) =
        send_json(&router, Method::GET, "/api/v1/finder/sessions/sess_4", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn http_staging_avatar_install_and_proposals_confirm_reject() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();

    // Seed two curated items
    fs::write(dir.path().join("staging/downloads/a.pth"), b"WEIGHT_A").unwrap();
    fs::write(dir.path().join("staging/downloads/b.pth"), b"WEIGHT_B").unwrap();
    fs::write(dir.path().join("staging/downloads/a.png"), MINIMAL_PNG).unwrap();

    let item_a = state
        .workspace
        .curate(
            CurateRequest {
                source_path: "downloads/a.pth".to_string(),
                avatar_path: Some("downloads/a.png".to_string()),
                model_id: Some("voice-a".to_string()),
                display_name: Some("Voice A".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    let item_b = state
        .workspace
        .curate(
            CurateRequest {
                source_path: "downloads/b.pth".to_string(),
                model_id: Some("voice-b".to_string()),
                display_name: Some("Voice B".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();

    let router = build_router(state.clone());

    // Chat returns NotReady cleanly when LLM isn't configured yet
    let (chat_status, chat_body, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/chat",
        Some(json!({ "message": "找一个温和女声" })),
    )
    .await;
    assert_eq!(chat_status, StatusCode::CONFLICT);
    assert_eq!(chat_body["code"], "NotReady");

    // GET /staging lists both curated items with frontend-compatible schema fields
    let (status, staging_body, _) =
        send_json(&router, Method::GET, "/api/v1/finder/staging", None).await;
    assert_eq!(status, StatusCode::OK);
    let staging_items = staging_body["data"]["items"].as_array().unwrap();
    assert_eq!(staging_items.len(), 2);
    assert!(staging_body["data"]["max_bytes"].as_u64().unwrap() > 0);
    assert_eq!(staging_items[0]["preflight"], "unknown");

    // GET /staging/{item_id}/avatar streams validated PNG
    let avatar_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/v1/finder/staging/{}/avatar", item_a.item_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(avatar_resp.status(), StatusCode::OK);
    assert_eq!(
        avatar_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    let avatar_bytes = avatar_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&avatar_bytes[..], MINIMAL_PNG);

    // Spawn mock daemon SEQPACKET server for install_models confirmation
    let daemon_sock = dir.path().join("daemon.sock");
    let listener = Seqpacket::bind(&daemon_sock).unwrap();
    listener.listen(2).unwrap();
    let expected_item_a_id = item_a.item_id.clone();
    let daemon_thread = std::thread::spawn(move || {
        let conn = listener.accept().unwrap();
        let req = conn.recv(Some(Duration::from_secs(3))).unwrap();
        let req_type = req.header.type_;
        assert_eq!(req_type, ctl::DAEMON_MODEL_IMPORT_SUBMIT);
        let req_json: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(req_json["item_id"], expected_item_a_id);
        let reply = json!({
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": {
                "job_id": "imp_1",
                "model_id": "voice-a",
                "state": "running"
            }
        });
        conn.send(
            req.header.type_,
            req.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
    });

    // Register install proposal; confirm without confirm_stop_services must fail without consuming
    let install_prop = state.proposals.register(
        ProposalActionType::InstallModels,
        vec![item_a.item_id.clone()],
        Some("balanced".to_string()),
        "安装 Voice A".to_string(),
    );
    let (status, _, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/proposals/{}/confirm", install_prop.proposal_id),
        Some(json!({ "confirm_stop_services": false })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Confirm with confirm_stop_services: true submits to mock daemon WITHOUT prematurely marking installed=true
    let (status, confirm_body, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/proposals/{}/confirm", install_prop.proposal_id),
        Some(json!({ "confirm_stop_services": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(confirm_body["data"]["status"], "confirmed");
    assert_eq!(confirm_body["data"]["result"]["job_id"], "imp_1");
    daemon_thread.join().unwrap();
    assert!(
        !state.workspace.get_item(&item_a.item_id).unwrap().installed,
        "submit must NOT prematurely mark staging item installed before import completes"
    );

    // Re-confirming the same proposal must fail with Conflict
    let (status, _, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/proposals/{}/confirm", install_prop.proposal_id),
        Some(json!({ "confirm_stop_services": true })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Delete staging proposal confirm deletes item_b; reject blocks another proposal
    let del_prop = state.proposals.register(
        ProposalActionType::DeleteStaging,
        vec![item_b.item_id.clone()],
        None,
        "清理 Voice B".to_string(),
    );
    let (status, del_body, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/proposals/{}/confirm", del_prop.proposal_id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(del_body["data"]["result"]["freed_bytes"].as_u64().unwrap() > 0);
    assert!(state.workspace.get_item(&item_b.item_id).is_err());

    let rej_prop = state.proposals.register(
        ProposalActionType::DeleteStaging,
        vec![item_a.item_id.clone()],
        None,
        "清理 Voice A".to_string(),
    );
    let (status, rej_body, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/proposals/{}/reject", rej_prop.proposal_id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rej_body["data"]["status"], "rejected");
    assert!(state.workspace.get_item(&item_a.item_id).is_ok());
}

/// 离线模拟 OpenAI Chat Completions 流式响应，验证 `rig-core = "0.47"` 多轮工具循环。
#[derive(Clone)]
struct MockOpenAiTransport {
    call_index: Arc<AtomicUsize>,
    responses: Arc<Vec<String>>,
}

impl HttpClientExt for MockOpenAiTransport {
    fn send(
        &self,
        _req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        std::future::ready(Err(rig_http::Error::permanent(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unary send unused in streaming test",
        ))))
    }

    fn send_multipart(
        &self,
        _req: RigRequest<MultipartForm>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        std::future::ready(Err(rig_http::Error::permanent(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "multipart unused",
        ))))
    }

    fn send_streaming(
        &self,
        _req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<StreamingResponse>> + Send {
        let idx = self.call_index.fetch_add(1, Ordering::SeqCst);
        let payload = self
            .responses
            .get(idx)
            .cloned()
            .unwrap_or_else(|| "data: [DONE]\n\n".to_string());
        async move {
            let stream: BoxedStream =
                Box::pin(futures_util::stream::once(async move { Ok(Bytes::from(payload)) }));
            RigResponse::builder()
                .status(rig_http::StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(stream)
                .map_err(rig_http::Error::Protocol)
        }
    }
}

#[tokio::test]
async fn rig_core_multi_turn_streaming_dispatches_tools_without_executing_level3_actions() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();
    fs::write(dir.path().join("staging/downloads/sample.pth"), b"WEIGHT").unwrap();
    let staged = state
        .workspace
        .curate(
            CurateRequest {
                source_path: "downloads/sample.pth".to_string(),
                model_id: Some("sample-voice".to_string()),
                display_name: Some("Sample Voice".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();

    // Turn 1: model invokes present_cards + propose_action (delete_staging)
    let present_args = json!({
        "cards": [{
            "kind": "remote_candidate",
            "display_name": "Open Speaker Demo",
            "source_id": "huggingface",
            "repo_id": "example-org/open-speaker",
            "page_url": "https://huggingface.co/example-org/open-speaker",
            "license": "MIT",
            "download_urls": [{
                "url": "https://huggingface.co/example-org/open-speaker/resolve/main/demo.pth"
            }]
        }]
    })
    .to_string();
    let propose_args = json!({
        "action_type": "delete_staging",
        "item_ids": [staged.item_id],
        "summary": "删除 Sample Voice 的原始暂存文件释放空间"
    })
    .to_string();

    let turn1_sse = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "present_cards", "arguments": present_args }
                        },
                        {
                            "index": 1,
                            "id": "call_2",
                            "type": "function",
                            "function": { "name": "propose_action", "arguments": propose_args }
                        }
                    ]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "tool_calls"
            }]
        }),
    );

    // Turn 2: model emits natural-language answer text deltas
    let turn2_sse = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": "chatcmpl-2",
            "object": "chat.completion.chunk",
            "created": 2,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "已为您展示候选音色并生成待确认清理卡片。" },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-2",
            "object": "chat.completion.chunk",
            "created": 2,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }]
        }),
    );

    let transport = MockOpenAiTransport {
        call_index: Arc::new(AtomicUsize::new(0)),
        responses: Arc::new(vec![turn1_sse, turn2_sse]),
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    let skills = state.skills_snapshot();
    let preamble = build_system_preamble(&skills);
    let runtime = ToolRuntime {
        http: state.http.clone(),
        policy: Arc::new(skills.policy),
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx,
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: None,
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };

    let result = run_agent_turn_with_transport(
        AgentTurnParams {
            llm_base_url: "https://api.openai.com/v1".to_string(),
            llm_model: "mock-model".to_string(),
            llm_api_key: "sk-mock-key-123456".to_string(),
            max_tool_steps: 4,
            preamble,
            history: vec![],
            user_message: "帮我找音色并准备清理旧原料".to_string(),
            runtime,
            cancel: CancelToken::new(),
        },
        transport,
    )
    .await
    .unwrap();

    assert!(result.assistant_text.contains("候选音色"));
    assert_eq!(result.cards.len(), 1);
    assert!(result.cards[0]["candidate_id"].as_str().unwrap().starts_with("cand_"));
    assert_eq!(result.proposals.len(), 1);
    assert!(result.proposals[0]["proposal_id"].as_str().unwrap().starts_with("prop_"));

    // Level-3 propose_action must NOT have deleted the staging item directly!
    assert!(state.workspace.get_item(&staged.item_id).is_ok());

    // Drain SSE events and confirm hints hide raw tool names
    let mut saw_text = false;
    let mut saw_cards = false;
    let mut saw_proposal = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            AgentEvent::StatusHint { text } => {
                assert!(!text.contains("present_cards"));
                assert!(!text.contains("propose_action"));
            }
            AgentEvent::TextDelta { .. } => saw_text = true,
            AgentEvent::Cards { .. } => saw_cards = true,
            AgentEvent::ActionProposal(_) => saw_proposal = true,
            _ => {}
        }
    }
    assert!(saw_text && saw_cards && saw_proposal);
    assert!(now_unix_ms() > 0);
}

#[tokio::test]
async fn http_batch_install_delete_download_guards_and_uds_0600_socket() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();

    fs::write(dir.path().join("staging/downloads/x.pth"), b"WEIGHT_X").unwrap();
    fs::write(dir.path().join("staging/downloads/y.pth"), b"WEIGHT_Y").unwrap();
    let item_x = state
        .workspace
        .curate(
            CurateRequest {
                source_path: "downloads/x.pth".to_string(),
                model_id: Some("batch-x".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    let item_y = state
        .workspace
        .curate(
            CurateRequest {
                source_path: "downloads/y.pth".to_string(),
                model_id: Some("batch-y".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();

    let router = build_router(state.clone());

    // Download rejects compliance_confirmed: false and unknown candidate_id
    let (status, _, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/staging/download",
        Some(json!({ "candidate_id": "cand_unknown", "compliance_confirmed": false })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/staging/download",
        Some(json!({ "candidate_id": "cand_unknown", "compliance_confirmed": true })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Cancel when idle returns cancelled: false
    let (status, cancel_body, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/staging/cancel",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancel_body["data"]["cancelled"], false);

    // Batch install against mock daemon socket
    let daemon_sock = dir.path().join("daemon.sock");
    let listener = Seqpacket::bind(&daemon_sock).unwrap();
    listener.listen(2).unwrap();
    let expected_x_id = item_x.item_id.clone();
    let expected_y_id = item_y.item_id.clone();
    let daemon_thread = std::thread::spawn(move || {
        let conn = listener.accept().unwrap();
        let req = conn.recv(Some(Duration::from_secs(3))).unwrap();
        let req_type = req.header.type_;
        assert_eq!(req_type, ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT);
        let req_json: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(req_json["items"][0]["item_id"], expected_x_id);
        assert_eq!(req_json["items"][1]["item_id"], expected_y_id);
        let reply = json!({
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": {
                "batch_id": "batch_1",
                "jobs": [
                    { "job_id": "imp_x", "model_id": "batch-x", "state": "running" },
                    { "job_id": "imp_y", "model_id": "batch-y", "state": "running" }
                ]
            }
        });
        conn.send(
            req.header.type_,
            req.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
    });

    let (status, batch_body, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/staging/install-batch",
        Some(json!({
            "item_ids": [item_x.item_id, item_y.item_id],
            "confirm_stop_services": true,
            "tier": "compact"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(batch_body["data"]["batch_id"], "batch_1");
    assert_eq!(batch_body["data"]["jobs"].as_array().unwrap().len(), 2);
    daemon_thread.join().unwrap();

    // Raw weights preserved & NOT prematurely marked installed after submit, then explicitly deleted via DELETE /staging/{item_id}
    assert!(!state.workspace.get_item(&item_x.item_id).unwrap().installed);
    let (status, del_body, _) = send_json(
        &router,
        Method::DELETE,
        &format!("/api/v1/finder/staging/{}", item_x.item_id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(del_body["data"]["deleted"], true);
    assert!(del_body["data"]["freed_bytes"].as_u64().unwrap() > 0);

    // UDS socket bind enforces 0600 and unlinks stale socket
    let sock_path = dir.path().join("finder.sock");
    let listener1 = mozart_finder::server::bind_unix_socket(&sock_path).unwrap();
    let mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    drop(listener1);
    let listener2 = mozart_finder::server::bind_unix_socket(&sock_path).unwrap();
    drop(listener2);
}

fn assert_spec06_error_envelope(body: &Value, headers: &axum::http::HeaderMap) {
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let obj = body.as_object().expect("error body must be JSON object");
    assert_eq!(obj.len(), 4, "SPEC-06 envelope must have exactly 4 fields: {body}");
    assert_eq!(obj.get("status").and_then(Value::as_str), Some("error"));
    assert!(obj.get("code").and_then(Value::as_str).is_some_and(|c| !c.is_empty()));
    assert!(obj.get("reason").and_then(Value::as_str).is_some_and(|r| !r.is_empty()));
    assert_eq!(obj.get("data"), Some(&Value::Null));
}

#[tokio::test]
async fn http_json_body_404_and_405_return_spec06_four_field_envelope() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    let router = build_router(state);

    // 1. Malformed JSON on JsonBody route -> 400 + 4-field envelope
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/finder/chat")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{not-valid-json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let headers = resp.headers().clone();
    let body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_spec06_error_envelope(&body, &headers);

    // 2. Unknown field on deny_unknown_fields JsonBody -> 400 + 4-field envelope
    let (status, body, headers) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/chat",
        Some(json!({ "message": "hello", "unexpected": true })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_spec06_error_envelope(&body, &headers);

    // 3. Missing Content-Type on JsonBody -> 415 + 4-field envelope
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/finder/chat")
                .body(Body::from(r#"{"message":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let headers = resp.headers().clone();
    let body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_spec06_error_envelope(&body, &headers);

    // 4. Malformed JSON on OptionalJsonBody -> 400 + 4-field envelope
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/finder/proposals/prop_1/confirm")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{bad"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let headers = resp.headers().clone();
    let body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_spec06_error_envelope(&body, &headers);

    // 5. Unknown route -> 404 + 4-field envelope
    let (status, body, headers) =
        send_json(&router, Method::GET, "/api/v1/finder/nonexistent", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "NotFound");
    assert_spec06_error_envelope(&body, &headers);

    // 6. Wrong HTTP method -> 405 + 4-field envelope
    let (status, body, headers) =
        send_json(&router, Method::DELETE, "/api/v1/finder/config", None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["code"], "MethodNotAllowed");
    assert_spec06_error_envelope(&body, &headers);
}

#[tokio::test]
async fn http_auto_install_download_error_visibility_unfreeze_and_proposal_retry() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();
    let router = build_router(state.clone());

    // 1. Download endpoint validation: requires explicit compliance confirmation & auto_install stop flag
    let (status, body, headers) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/staging/download",
        Some(json!({ "candidate_id": "cand_missing" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_spec06_error_envelope(&body, &headers);

    let (status, body, headers) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/staging/download",
        Some(json!({
            "candidate_id": "cand_missing",
            "confirm_source_compliance": true,
            "auto_install": true,
            "confirm_stop_services": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_spec06_error_envelope(&body, &headers);

    let (status, _, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/staging/download",
        Some(json!({
            "candidate_id": "cand_missing",
            "confirm_source_compliance": true,
            "auto_install": true,
            "confirm_stop_services": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 2. auto_install end-to-end with mock daemon (DAEMON_MODEL_IMPORT_SUBMIT + status unfreeze)
    fs::write(dir.path().join("staging/downloads/auto_ok.pth"), b"WEIGHT_AUTO_OK").unwrap();
    let candidate_ok = RegisteredCandidate {
        candidate_id: "cand_auto_ok".to_string(),
        display_name: "Auto Voice OK".to_string(),
        summary: Some("Demo".to_string()),
        source_id: Some("huggingface".to_string()),
        repo_id: Some("example-org/auto-ok".to_string()),
        page_url: Some("https://huggingface.co/example-org/auto-ok".to_string()),
        license: Some("MIT".to_string()),
        author: Some("example-org".to_string()),
        tags: vec!["warm".to_string()],
        voice_hint: None,
        size_bytes: Some(14),
        download_urls: vec![FetchTarget {
            url: "https://huggingface.co/example-org/auto-ok/resolve/main/auto_ok.pth".to_string(),
            filename: Some("auto_ok.pth".to_string()),
        }],
        avatar_url: None,
        session_id: None,
        created_unix_ms: now_unix_ms(),
    };

    let daemon_sock = dir.path().join("daemon.sock");
    let listener = Seqpacket::bind(&daemon_sock).unwrap();
    listener.listen(6).unwrap();
    let daemon_thread = std::thread::spawn(move || {
        // Call 1: list_models (from curate_fetched_and_maybe_install)
        let conn1 = listener.accept().unwrap();
        let req1 = conn1.recv(Some(Duration::from_secs(3))).unwrap();
        let req1_type = req1.header.type_;
        assert_eq!(req1_type, ctl::DAEMON_MODEL_LIST);
        let reply1 = json!({ "status": "ok", "code": "Ok", "reason": "", "data": { "models": [] } });
        conn1
            .send(req1.header.type_, req1.header.request_id, &serde_json::to_vec(&reply1).unwrap())
            .unwrap();

        // Call 2: model_import_submit (direct auto_install)
        let conn2 = listener.accept().unwrap();
        let req2 = conn2.recv(Some(Duration::from_secs(3))).unwrap();
        let req2_type = req2.header.type_;
        assert_eq!(req2_type, ctl::DAEMON_MODEL_IMPORT_SUBMIT);
        let reply2 = json!({
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": { "job_id": "imp_auto_1", "model_id": "auto-voice-ok", "state": "running" }
        });
        conn2
            .send(req2.header.type_, req2.header.request_id, &serde_json::to_vec(&reply2).unwrap())
            .unwrap();

        // Call 3: model_import_status (from GET /staging refreshing downloads_frozen -> idle unfreezes!)
        let conn3 = listener.accept().unwrap();
        let req3 = conn3.recv(Some(Duration::from_secs(3))).unwrap();
        let req3_type = req3.header.type_;
        assert_eq!(req3_type, ctl::DAEMON_MODEL_IMPORT_STATUS);
        let reply3 = json!({
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": { "available": true, "state": "idle" }
        });
        conn3
            .send(req3.header.type_, req3.header.request_id, &serde_json::to_vec(&reply3).unwrap())
            .unwrap();

        // Call 4: list_models (from GET /staging dynamic installed reconciliation!)
        let conn4 = listener.accept().unwrap();
        let req4 = conn4.recv(Some(Duration::from_secs(3))).unwrap();
        let req4_type = req4.header.type_;
        assert_eq!(req4_type, ctl::DAEMON_MODEL_LIST);
        let reply4 = json!({
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": {
                "models": [
                    { "id": "auto-voice-ok", "exists": true, "loaded": true }
                ]
            }
        });
        conn4
            .send(req4.header.type_, req4.header.request_id, &serde_json::to_vec(&reply4).unwrap())
            .unwrap();
    });

    let guard_ok = state
        .workspace
        .try_begin_download(
            Some(candidate_ok.display_name.clone()),
            Some("cand_auto_ok".to_string()),
            1,
        )
        .unwrap();
    curate_fetched_and_maybe_install(
        &state,
        &candidate_ok,
        &[FetchedFile {
            rel_path: "downloads/auto_ok.pth".to_string(),
            bytes: 14,
            sha256: "abc".to_string(),
            kind: "pth".to_string(),
        }],
        None,
        &guard_ok,
        true,
        Some("balanced".to_string()),
    )
    .await;
    drop(guard_ok);

    // downloads_frozen is true right after submit, item is NOT prematurely marked installed yet!
    assert!(state.workspace.is_downloads_frozen());
    let pre_dl = state.workspace.download_status().unwrap();
    let pre_item_id = pre_dl.item_id.as_deref().unwrap();
    assert!(
        !state.workspace.get_item(pre_item_id).unwrap().installed,
        "item must NOT be marked installed immediately on submit"
    );

    // GET /staging queries daemon (idle -> unfreezes) AND dynamically reconciles installed against list_models!
    let (status, staging_body, _) =
        send_json(&router, Method::GET, "/api/v1/finder/staging", None).await;
    assert_eq!(status, StatusCode::OK);
    daemon_thread.join().unwrap();
    let _ = fs::remove_file(&daemon_sock);

    assert!(!state.workspace.is_downloads_frozen());
    assert_eq!(staging_body["data"]["import_active"], false);
    let dl = &staging_body["data"]["download"];
    assert_eq!(dl["active"], false);
    assert_eq!(dl["candidate_id"], "cand_auto_ok");
    let auto_item_id = dl["item_id"].as_str().expect("item_id must be reported on DownloadProgress");
    assert!(dl.get("error").is_none() || dl["error"].is_null());
    assert!(
        state.workspace.get_item(auto_item_id).unwrap().installed,
        "GET /staging must dynamically reconcile installed=true once model exists in daemon"
    );

    // 3. auto_install when daemon is down: error surfaces in GET /staging, item NOT installed, unfreeze runs!
    fs::write(dir.path().join("staging/downloads/auto_fail.pth"), b"WEIGHT_FAIL").unwrap();
    let candidate_fail = RegisteredCandidate {
        candidate_id: "cand_auto_fail".to_string(),
        display_name: "Auto Voice Fail".to_string(),
        ..candidate_ok
    };
    let guard_fail = state
        .workspace
        .try_begin_download(
            Some(candidate_fail.display_name.clone()),
            Some("cand_auto_fail".to_string()),
            1,
        )
        .unwrap();
    curate_fetched_and_maybe_install(
        &state,
        &candidate_fail,
        &[FetchedFile {
            rel_path: "downloads/auto_fail.pth".to_string(),
            bytes: 11,
            sha256: "def".to_string(),
            kind: "pth".to_string(),
        }],
        None,
        &guard_fail,
        true,
        None,
    )
    .await;
    drop(guard_fail);

    assert!(
        !state.workspace.is_downloads_frozen(),
        "submit failure must ALWAYS unfreeze downloads"
    );
    let (status, staging_err_body, _) =
        send_json(&router, Method::GET, "/api/v1/finder/staging", None).await;
    assert_eq!(status, StatusCode::OK);
    let dl_err = &staging_err_body["data"]["download"];
    assert_eq!(dl_err["active"], false);
    assert_eq!(dl_err["candidate_id"], "cand_auto_fail");
    let fail_item_id = dl_err["item_id"].as_str().unwrap().to_string();
    assert!(
        dl_err["error"].as_str().is_some_and(|e| !e.is_empty()),
        "DownloadProgress.error must surface auto_install failure: {dl_err}"
    );
    assert!(!state.workspace.get_item(&fail_item_id).unwrap().installed);

    // 4. Proposal lifecycle: transient daemon failure restores Pending so user can retry!
    let retry_prop = state.proposals.register(
        ProposalActionType::InstallModels,
        vec![fail_item_id.clone()],
        Some("compact".to_string()),
        "重试安装 Auto Voice Fail".to_string(),
    );
    let (status, err_body, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/proposals/{}/confirm", retry_prop.proposal_id),
        Some(json!({ "confirm_stop_services": true })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err_body["code"], "UpstreamUnavailable");
    assert!(!state.workspace.is_downloads_frozen());
    assert!(!state.workspace.get_item(&fail_item_id).unwrap().installed);

    // Bring daemon online and confirm the SAME proposal again -> succeeds
    let listener2 = Seqpacket::bind(&daemon_sock).unwrap();
    listener2.listen(2).unwrap();
    let daemon_thread2 = std::thread::spawn(move || {
        let conn = listener2.accept().unwrap();
        let req = conn.recv(Some(Duration::from_secs(3))).unwrap();
        let req_type = req.header.type_;
        assert_eq!(req_type, ctl::DAEMON_MODEL_IMPORT_SUBMIT);
        let reply = json!({
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": { "job_id": "imp_retry_1", "model_id": "auto-voice-fail", "state": "running" }
        });
        conn.send(req.header.type_, req.header.request_id, &serde_json::to_vec(&reply).unwrap())
            .unwrap();
    });
    let (status, retry_ok_body, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/proposals/{}/confirm", retry_prop.proposal_id),
        Some(json!({ "confirm_stop_services": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retry_ok_body["data"]["status"], "confirmed");
    assert_eq!(retry_ok_body["data"]["job_id"], "imp_retry_1");
    daemon_thread2.join().unwrap();
    assert!(!state.workspace.get_item(&fail_item_id).unwrap().installed);
}

#[derive(Clone)]
struct Error401Transport {
    body: String,
}

impl HttpClientExt for Error401Transport {
    fn send(
        &self,
        _req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        let body = self.body.clone();
        std::future::ready(Err(rig_http::Error::non_success_with_details(
            rig_http::StatusCode::UNAUTHORIZED,
            rig_http::HeaderMap::new(),
            body,
        )))
    }

    fn send_multipart(
        &self,
        _req: RigRequest<MultipartForm>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        std::future::ready(Err(rig_http::Error::permanent(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "multipart unused",
        ))))
    }

    fn send_streaming(
        &self,
        _req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<StreamingResponse>> + Send {
        let body = self.body.clone();
        async move {
            Err(rig_http::Error::non_success_with_details(
                rig_http::StatusCode::UNAUTHORIZED,
                rig_http::HeaderMap::new(),
                body,
            ))
        }
    }
}

#[tokio::test]
async fn agent_redacts_upstream_llm_error_validates_page_url_and_persists_first_turn_session() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    let router = build_router(state.clone());

    // 1. Upstream LLM 401 leaking raw key is redacted before reaching ApiError / SSE
    let (tx, _rx) = mpsc::unbounded_channel();
    let skills = state.skills_snapshot();
    let runtime = ToolRuntime {
        http: state.http.clone(),
        policy: Arc::new(skills.policy.clone()),
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx,
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: None,
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };
    let leaked_key = "sk-upstream-leak-99887766";
    let err = run_agent_turn_with_transport(
        AgentTurnParams {
            llm_base_url: "https://api.openai.com/v1".to_string(),
            llm_model: "mock-model".to_string(),
            llm_api_key: leaked_key.to_string(),
            max_tool_steps: 2,
            preamble: build_system_preamble(&skills),
            history: vec![],
            user_message: "hello".to_string(),
            runtime,
            cancel: CancelToken::new(),
        },
        Error401Transport {
            body: format!("Invalid API key: Bearer {leaked_key}"),
        },
    )
    .await
    .err()
    .expect("expected 401 error");
    assert!(
        !err.reason.contains(leaked_key),
        "raw upstream key leaked in error reason: {}",
        err.reason
    );
    assert!(err.reason.contains("[REDACTED]"));

    // 2. PresentCardsTool rejects non-https page_url (e.g. javascript:)
    let bad_present_args = json!({
        "cards": [{
            "kind": "remote_candidate",
            "display_name": "Evil Link",
            "source_id": "huggingface",
            "page_url": "javascript:alert(1)",
            "download_urls": [{
                "url": "https://huggingface.co/example-org/open/resolve/main/a.pth"
            }]
        }]
    })
    .to_string();
    let bad_turn1 = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": "chatcmpl-bad",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_bad",
                        "type": "function",
                        "function": { "name": "present_cards", "arguments": bad_present_args }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-bad",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock-model",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    );
    let bad_turn2 = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": "chatcmpl-bad-2",
            "object": "chat.completion.chunk",
            "created": 2,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "链接校验未通过。" },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-bad-2",
            "object": "chat.completion.chunk",
            "created": 2,
            "model": "mock-model",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        }),
    );
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let runtime2 = ToolRuntime {
        http: state.http.clone(),
        policy: Arc::new(skills.policy.clone()),
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx2,
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: None,
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };
    let turn_res = run_agent_turn_with_transport(
        AgentTurnParams {
            llm_base_url: "https://api.openai.com/v1".to_string(),
            llm_model: "mock-model".to_string(),
            llm_api_key: "sk-mock-valid-123456".to_string(),
            max_tool_steps: 4,
            preamble: build_system_preamble(&skills),
            history: vec![],
            user_message: "test".to_string(),
            runtime: runtime2,
            cancel: CancelToken::new(),
        },
        MockOpenAiTransport {
            call_index: Arc::new(AtomicUsize::new(0)),
            responses: Arc::new(vec![bad_turn1, bad_turn2]),
        },
    )
    .await
    .unwrap();
    assert!(
        turn_res.cards.is_empty(),
        "invalid javascript: page_url must reject card emission"
    );

    // 3. First-turn HTTP /chat error still persists session (no 404 on follow-up) & formats RFC 3339 updated_at
    let first_turn_key = "sk-firstturn-secret-9999";
    let (cfg_status, _, _) = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({
            "llm_base_url": "https://nonexistent.invalid/v1",
            "llm_model": "mock-model",
            "llm_api_key": first_turn_key
        })),
    )
    .await;
    assert_eq!(cfg_status, StatusCode::OK);

    let chat_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/finder/chat")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "message": "找一个温和音色" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    let sse_bytes = chat_resp.into_body().collect().await.unwrap().to_bytes();
    let sse_text = String::from_utf8_lossy(&sse_bytes);
    assert!(sse_text.contains("event: session"), "missing session event: {sse_text}");
    assert!(sse_text.contains("event: error"), "expected error event in offline test: {sse_text}");
    assert!(
        !sse_text.contains(first_turn_key),
        "SSE error must never leak raw LLM key"
    );

    // Extract session_id from `event: session` block (field-order agnostic) and verify GET /sessions/{id} returns 200
    let session_data_line = sse_text
        .split("\n\n")
        .find(|block| block.lines().any(|l| l.trim() == "event: session"))
        .and_then(|block| block.lines().find_map(|l| l.strip_prefix("data:")))
        .map(str::trim)
        .expect("session event data line");
    let session_ev: Value = serde_json::from_str(session_data_line).unwrap();
    let session_id = session_ev["session_id"].as_str().unwrap();

    let (sess_status, sess_body, _) = send_json(
        &router,
        Method::GET,
        &format!("/api/v1/finder/sessions/{session_id}"),
        None,
    )
    .await;
    assert_eq!(
        sess_status,
        StatusCode::OK,
        "first-turn error must NOT leave session_id returning 404"
    );
    let msgs = sess_body["data"]["messages"].as_array().unwrap();
    assert_eq!(
        msgs.len(),
        2,
        "first-turn error must persist failed assistant record instead of leaving dangling user message"
    );
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["text"], "找一个温和音色");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["status"], "failed");
    assert!(msgs[1]["error"].as_str().is_some_and(|e| !e.is_empty()));
    assert!(!sess_body.to_string().contains(first_turn_key));

    let updated_at = sess_body["data"]["updated_at"].as_str().unwrap();
    assert_eq!(
        updated_at.len(),
        20,
        "session updated_at must be RFC 3339 UTC, got {updated_at}"
    );
    assert!(updated_at.ends_with('Z'));
}

fn make_tool_calls_sse(id: &str, calls: &[(&str, &str, String)]) -> String {
    let tc_json: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(idx, (call_id, name, args))| {
            json!({
                "index": idx,
                "id": call_id,
                "type": "function",
                "function": { "name": name, "arguments": args }
            })
        })
        .collect();
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "tool_calls": tc_json },
                "finish_reason": null
            }]
        }),
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock-model",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    )
}

fn make_text_sse(id: &str, content: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 2,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": content },
                "finish_reason": null
            }]
        }),
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": 2,
            "model": "mock-model",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        }),
    )
}

#[test]
fn http_read_schema_body_alias_and_stringified_json_parsing() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    let (tx, _rx) = mpsc::unbounded_channel();
    let skills = state.skills_snapshot();
    let rt = ToolRuntime {
        http: state.http.clone(),
        policy: Arc::new(skills.policy),
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx,
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: None,
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };

    // 1. Schema emitted via rig_core::tool_definition MUST declare single-string OpenAI-compatible type on json_body
    let def = tool_definition(&HttpReadTool::new(rt));
    assert_eq!(def.parameters, http_read_parameters_schema());
    assert_eq!(def.parameters["additionalProperties"], false);
    assert_eq!(
        def.parameters["properties"]["json_body"]["type"], "object",
        "json_body schema must declare explicit single-string OpenAI-compatible type"
    );
    assert_eq!(
        def.parameters["properties"]["json_body"]["additionalProperties"],
        true
    );

    // 2. Standard json_body object
    let a1: HttpReadArgs = serde_json::from_value(json!({
        "method": "PUT",
        "url": "https://www.modelscope.cn/api/v1/dolphin/models",
        "json_body": { "PageSize": 6, "Name": "yanami" }
    }))
    .unwrap();
    assert_eq!(a1.json_body.as_ref().unwrap()["PageSize"], 6);
    assert_eq!(a1.json_body.as_ref().unwrap()["Name"], "yanami");

    // 3. `body` alias object
    let a2: HttpReadArgs = serde_json::from_value(json!({
        "method": "PUT",
        "url": "https://www.modelscope.cn/api/v1/dolphin/models",
        "body": { "PageSize": 5, "Name": "anna" }
    }))
    .unwrap();
    assert_eq!(a2.json_body.as_ref().unwrap()["PageSize"], 5);

    // 4. Stringified JSON inside json_body or body alias parses transparently into Value::Object
    let a3: HttpReadArgs = serde_json::from_value(json!({
        "method": "POST",
        "url": "https://graphql.anilist.co/",
        "json_body": "{\"query\":\"query{}\"}"
    }))
    .unwrap();
    assert_eq!(a3.json_body.as_ref().unwrap()["query"], "query{}");

    let a4: HttpReadArgs = serde_json::from_value(json!({
        "method": "POST",
        "url": "https://graphql.anilist.co/",
        "body": "{\"variables\":{\"search\":\"Yanami\"}}"
    }))
    .unwrap();
    assert_eq!(
        a4.json_body.as_ref().unwrap()["variables"]["search"],
        "Yanami"
    );

    // 5. Unknown fields are rejected rather than silently dropping request bodies
    assert!(serde_json::from_value::<HttpReadArgs>(json!({
        "method": "PUT",
        "url": "https://www.modelscope.cn/api/v1/dolphin/models",
        "payload": { "PageSize": 6 }
    }))
    .is_err());
}

#[tokio::test]
async fn agent_unlimited_steps_soft_budget_summary_ws_update_meta_and_mozart_status_history() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();

    fs::write(dir.path().join("staging/downloads/base.pth"), b"WEIGHT_BASE").unwrap();
    fs::write(dir.path().join("staging/downloads/new_avatar.png"), MINIMAL_PNG).unwrap();
    let staged = state
        .workspace
        .curate(
            CurateRequest {
                source_path: "downloads/base.pth".to_string(),
                model_id: Some("yanami-v2".to_string()),
                display_name: Some("旧名称".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    // 故意把 staged 标记为陈旧 installed=true，验证 mozart_status 动态对账会纠正为 false。
    state
        .workspace
        .mark_installed(&staged.item_id, "yanami-v2")
        .unwrap();
    assert!(state.workspace.get_item(&staged.item_id).unwrap().installed);

    // Mock daemon serving mozart_status (list_models, model_import_status, model_import_history, get_status)
    let daemon_sock = dir.path().join("daemon.sock");
    let listener = Seqpacket::bind(&daemon_sock).unwrap();
    listener.listen(8).unwrap();
    let daemon_thread = std::thread::spawn(move || {
        for _ in 0..4 {
            let conn = listener.accept().unwrap();
            let req = conn.recv(Some(Duration::from_secs(3))).unwrap();
            let req_type = req.header.type_;
            let reply = match req_type {
                ctl::DAEMON_MODEL_LIST => json!({
                    "status": "ok", "code": "Ok", "reason": "",
                    "data": { "models": [] }
                }),
                ctl::DAEMON_MODEL_IMPORT_STATUS => json!({
                    "status": "ok", "code": "Ok", "reason": "",
                    "data": { "available": true, "state": "idle" }
                }),
                ctl::DAEMON_MODEL_IMPORT_HISTORY => json!({
                    "status": "ok", "code": "Ok", "reason": "",
                    "data": {
                        "records": [{
                            "job_id": "imp_hist_1",
                            "model_id": "yanami-v2",
                            "display_name": "八奈见杏菜",
                            "item_id": "item_old",
                            "state": "failed",
                            "stage": "compiling_file",
                            "failure_class": "resource_or_timeout",
                            "error": "OOM during TRT compile",
                            "log_tail": "trtexec killed (OOM)",
                            "started_unix_ms": 1000,
                            "finished_unix_ms": 2000
                        }]
                    }
                }),
                ctl::DAEMON_GET_STATUS => json!({
                    "status": "ok", "code": "Ok", "reason": "",
                    "data": { "services_active": true, "route": { "active": "direct" } }
                }),
                other => panic!("unexpected daemon rpc 0x{other:04x}"),
            };
            conn.send(
                req.header.type_,
                req.header.request_id,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        }
    });

    // Part 1: max_tool_steps = 0 (unlimited) + concurrent read-only batch + ws_update_meta + mozart_status
    let t1 = make_tool_calls_sse(
        "c1",
        &[
            ("call_ro_1", "ws_inspect", json!({ "path": "." }).to_string()),
            (
                "call_ro_2",
                "ws_inspect",
                json!({ "path": "downloads/new_avatar.png" }).to_string(),
            ),
            ("call_ro_3", "mozart_status", json!({}).to_string()),
        ],
    );
    let t2 = make_tool_calls_sse(
        "c2",
        &[(
            "call_meta",
            "ws_update_meta",
            json!({
                "item_id": staged.item_id,
                "display_name": "八奈见杏菜",
                "tags": ["动漫", "女声"],
                "note": "元气清亮",
                "voice_hint": "female",
                "avatar_path": "downloads/new_avatar.png"
            })
            .to_string(),
        )],
    );
    let t3 = make_text_sse("c3", "已更新 **八奈见杏菜** 的名称与头像，并核对到上次编译因显存不足失败。");

    let skills = state.skills_snapshot();
    let preamble = build_system_preamble(&skills);
    assert!(
        preamble.contains("Markdown"),
        "system preamble must allow clean Markdown instead of forbidding it"
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    let rt = ToolRuntime {
        http: state.http.clone(),
        policy: Arc::new(skills.policy.clone()),
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx,
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: Some("sess_unlimited".to_string()),
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };

    let res = run_agent_turn_with_transport(
        AgentTurnParams {
            llm_base_url: "https://api.openai.com/v1".to_string(),
            llm_model: "mock-model".to_string(),
            llm_api_key: "sk-mock-key-123456".to_string(),
            max_tool_steps: 0, // unlimited!
            preamble: preamble.clone(),
            history: vec![],
            user_message: "更新信息并检查安装历史".to_string(),
            runtime: rt,
            cancel: CancelToken::new(),
        },
        MockOpenAiTransport {
            call_index: Arc::new(AtomicUsize::new(0)),
            responses: Arc::new(vec![t1, t2, t3]),
        },
    )
    .await
    .unwrap();
    daemon_thread.join().unwrap();
    let _ = fs::remove_file(&daemon_sock);

    assert!(!res.cancelled);
    assert!(res.assistant_text.contains("八奈见杏菜"));
    // Adjacent duplicate ws_inspect hints must be deduplicated!
    assert!(
        res.status_hints.windows(2).all(|w| w[0] != w[1]),
        "adjacent duplicate hints must be deduplicated: {:?}",
        res.status_hints
    );
    // ws_update_meta updated item in-place AND mozart_status reconciled stale installed=true -> false!
    let updated = state.workspace.get_item(&staged.item_id).unwrap();
    assert_eq!(updated.display_name, "八奈见杏菜");
    assert_eq!(updated.tags, vec!["动漫", "女声"]);
    assert_eq!(updated.note.as_deref(), Some("元气清亮"));
    assert!(updated.has_avatar());
    assert!(!updated.installed, "stale installed=true must be reconciled to false");

    // Part 2: max_tool_steps = 1 soft budget -> injects nudge, allows present_cards, runs final tool-less summary!
    let sb_turn1 = make_tool_calls_sse(
        "sb1",
        &[("c_s1", "ws_inspect", json!({ "path": "." }).to_string())],
    );
    // Turn 2 exceeds soft budget (1): triggers SoftBudgetCardsAllowed without executing ws_inspect
    let sb_turn2_over = make_tool_calls_sse(
        "sb2",
        &[("c_s2", "ws_inspect", json!({ "path": "items" }).to_string())],
    );
    // Turn 3 (SoftBudgetCardsAllowed): model calls present_cards
    let sb_turn3_card = make_tool_calls_sse(
        "sb3",
        &[(
            "c_s3",
            "present_cards",
            json!({
                "cards": [{
                    "kind": "staged_item",
                    "item_id": staged.item_id
                }]
            })
            .to_string(),
        )],
    );
    // Turn 4 (FinalToollessSummary): final natural-language summary
    let sb_turn4_summary = make_text_sse("sb4", "预算到达上限，已为您呈现暂存卡片并汇总结果。");

    let (tx2, _rx2) = mpsc::unbounded_channel();
    let rt2 = ToolRuntime {
        http: state.http.clone(),
        policy: Arc::new(skills.policy),
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx2,
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: Some("sess_soft".to_string()),
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };
    let sb_res = run_agent_turn_with_transport(
        AgentTurnParams {
            llm_base_url: "https://api.openai.com/v1".to_string(),
            llm_model: "mock-model".to_string(),
            llm_api_key: "sk-mock-key-123456".to_string(),
            max_tool_steps: 1,
            preamble,
            history: vec![],
            user_message: "帮我检查暂存".to_string(),
            runtime: rt2,
            cancel: CancelToken::new(),
        },
        MockOpenAiTransport {
            call_index: Arc::new(AtomicUsize::new(0)),
            responses: Arc::new(vec![
                sb_turn1,
                sb_turn2_over,
                sb_turn3_card,
                sb_turn4_summary,
            ]),
        },
    )
    .await
    .unwrap();
    assert_eq!(sb_res.cards.len(), 1);
    assert!(sb_res.assistant_text.contains("呈现暂存卡片"));
}

/// 可控门控流式传输：发送首片内容后暂停在 `gate`，用于验证实时 `/stream` 附着与 `/cancel` 中止。
#[derive(Clone)]
struct GatedStreamTransport {
    first_chunk: String,
    second_chunk: String,
    first_sent: Arc<Notify>,
    release_gate: Arc<Notify>,
}

impl HttpClientExt for GatedStreamTransport {
    fn send(
        &self,
        _req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        std::future::ready(Err(rig_http::Error::permanent(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unused",
        ))))
    }

    fn send_multipart(
        &self,
        _req: RigRequest<MultipartForm>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        std::future::ready(Err(rig_http::Error::permanent(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unused",
        ))))
    }

    fn send_streaming(
        &self,
        _req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<StreamingResponse>> + Send {
        let first = self.first_chunk.clone();
        let second = self.second_chunk.clone();
        let first_sent = self.first_sent.clone();
        let gate = self.release_gate.clone();
        async move {
            let s = async_stream::stream! {
                yield Ok(Bytes::from(first));
                first_sent.notify_waiters();
                gate.notified().await;
                yield Ok(Bytes::from(second));
            };
            let stream: BoxedStream = Box::pin(s);
            RigResponse::builder()
                .status(rig_http::StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(stream)
                .map_err(rig_http::Error::Protocol)
        }
    }
}

#[tokio::test]
async fn decoupled_run_sse_replay_cancel_persisted_registries_and_proposal_continuation() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();
    let router = build_router(state.clone());

    // Configure LLM ready for background runs
    let (cfg_st, _, _) = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({
            "llm_base_url": "https://nonexistent.invalid/v1",
            "llm_model": "mock-model",
            "llm_api_key": "sk-test-decoupled-9999",
            "max_tool_steps": 0
        })),
    )
    .await;
    assert_eq!(cfg_st, StatusCode::OK);
    assert_eq!(state.config_snapshot().max_tool_steps, 0);

    // 1. Start a decoupled run that finishes quickly, then replay via GET /sessions/{id}/stream?after=1 & Last-Event-ID
    let quick_transport = MockOpenAiTransport {
        call_index: Arc::new(AtomicUsize::new(0)),
        responses: Arc::new(vec![make_text_sse("q1", "后台已完成检索总结。")]),
    };
    let quick_run = spawn_session_run_with_transport(
        state.clone(),
        None,
        "查找音色".to_string(),
        "查找音色".to_string(),
        None,
        quick_transport,
    )
    .unwrap();
    let quick_sid = quick_run.session_id.clone();

    // Wait briefly for quick run to reach terminal state
    for _ in 0..40 {
        if !quick_run.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!quick_run.is_running());

    // Replay from after=0 includes `id:` sequence numbers and both session + text_delta + done
    let stream_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/v1/finder/sessions/{quick_sid}/stream?after=0"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let replay_text = String::from_utf8_lossy(
        &stream_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .into_owned();
    assert!(replay_text.contains("id: 1"), "SSE must emit id: seq: {replay_text}");
    assert!(replay_text.contains("event: session"));
    assert!(replay_text.contains("后台已完成检索总结"));
    assert!(replay_text.contains("event: done"));

    // Replay with Last-Event-ID: 1 skips event 1 (session) and still delivers text_delta + done
    let resume_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/v1/finder/sessions/{quick_sid}/stream"))
                .header("last-event-id", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resume_resp.status(), StatusCode::OK);
    let resume_text = String::from_utf8_lossy(
        &resume_resp.into_body().collect().await.unwrap().to_bytes(),
    )
    .into_owned();
    assert!(!resume_text.contains("event: session"));
    assert!(resume_text.contains("后台已完成检索总结"));
    assert!(resume_text.contains("event: done"));

    // 2. Start a gated long-running decoupled run -> check running state -> POST /sessions/{id}/cancel -> saves partial + cancelled
    let first_sent = Arc::new(Notify::new());
    let release_gate = Arc::new(Notify::new());
    let first_chunk = format!(
        "data: {}\n\n",
        json!({
            "id": "g1",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "前半段已生成内容" },
                "finish_reason": null
            }]
        })
    );
    let second_chunk = "data: [DONE]\n\n".to_string();
    let gated = GatedStreamTransport {
        first_chunk,
        second_chunk,
        first_sent: first_sent.clone(),
        release_gate: release_gate.clone(),
    };
    let live_run = spawn_session_run_with_transport(
        state.clone(),
        None,
        "长任务".to_string(),
        "长任务".to_string(),
        None,
        gated,
    )
    .unwrap();
    let live_sid = live_run.session_id.clone();

    tokio::time::timeout(Duration::from_secs(3), first_sent.notified())
        .await
        .expect("first chunk should arrive");
    // Give event pump a moment to process chunk 1
    tokio::time::sleep(Duration::from_millis(50)).await;

    // GET /sessions lists active_session_id == live_sid and running == true
    let (list_st, list_body, _) =
        send_json(&router, Method::GET, "/api/v1/finder/sessions", None).await;
    assert_eq!(list_st, StatusCode::OK);
    assert_eq!(list_body["data"]["active_session_id"], live_sid);
    let live_summary = list_body["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == live_sid)
        .unwrap();
    assert_eq!(live_summary["running"], true);

    // Explicit POST /sessions/{id}/cancel cancels the backend run cleanly
    let (cancel_st, cancel_body, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/sessions/{live_sid}/cancel"),
        None,
    )
    .await;
    assert_eq!(cancel_st, StatusCode::OK);
    assert_eq!(cancel_body["data"]["cancelled"], true);
    release_gate.notify_waiters();

    for _ in 0..40 {
        if !live_run.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!live_run.is_running());

    let (detail_st, detail_body, _) = send_json(
        &router,
        Method::GET,
        &format!("/api/v1/finder/sessions/{live_sid}"),
        None,
    )
    .await;
    assert_eq!(detail_st, StatusCode::OK);
    assert_eq!(detail_body["data"]["running"], false);
    let detail_msgs = detail_body["data"]["messages"].as_array().unwrap();
    assert_eq!(detail_msgs.len(), 2);
    assert_eq!(detail_msgs[1]["status"], "cancelled");
    assert!(detail_msgs[1]["text"]
        .as_str()
        .unwrap()
        .contains("前半段已生成内容"));

    // 3. Persisted CandidateRegistry & ProposalRegistry survive reload with 0600 permissions and session_id intact
    let reg_path = dir.path().join("registries.json");
    let cand_id = state.candidates.register(RegisteredCandidate {
        candidate_id: String::new(),
        display_name: "Persisted Candidate".to_string(),
        summary: None,
        source_id: Some("modelscope".to_string()),
        repo_id: Some("owner/persisted".to_string()),
        page_url: None,
        license: Some("MIT".to_string()),
        author: None,
        tags: vec![],
        voice_hint: None,
        size_bytes: Some(100),
        download_urls: vec![FetchTarget {
            url: "https://www.modelscope.cn/models/owner/persisted/resolve/master/a.pth"
                .to_string(),
            filename: None,
        }],
        avatar_url: None,
        session_id: Some(quick_sid.clone()),
        created_unix_ms: now_unix_ms(),
    });
    fs::write(dir.path().join("staging/downloads/del_me.pth"), b"DEL_WEIGHT").unwrap();
    let del_item = state
        .workspace
        .curate(
            CurateRequest {
                source_path: "downloads/del_me.pth".to_string(),
                model_id: Some("del-me".to_string()),
                display_name: Some("待删除音色".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    let del_prop = state.proposals.register_for_session(
        ProposalActionType::DeleteStaging,
        vec![del_item.item_id.clone()],
        None,
        "删除待删除音色".to_string(),
        Some(quick_sid.clone()),
    );

    let reg_mode = fs::metadata(&reg_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(reg_mode, 0o600);
    let (reloaded_cands, reloaded_props) = load_persisted_registries(reg_path);
    assert_eq!(
        reloaded_cands.peek(&cand_id).unwrap().session_id.as_deref(),
        Some(quick_sid.as_str())
    );
    assert_eq!(
        reloaded_props
            .peek(&del_prop.proposal_id)
            .unwrap()
            .session_id
            .as_deref(),
        Some(quick_sid.as_str())
    );

    // 4. Proposal confirm (DeleteStaging) updates persisted proposal status in session.json AND starts continuation run!
    let mut sess_with_prop = state.sessions.get(&quick_sid).unwrap();
    sess_with_prop
        .messages
        .last_mut()
        .unwrap()
        .proposals
        .push(json!({
            "proposal_id": del_prop.proposal_id,
            "action_type": "delete_staging",
            "status": "pending",
            "summary": "删除待删除音色"
        }));
    state.sessions.save(sess_with_prop, &[]).unwrap();

    let (conf_st, conf_body, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/proposals/{}/confirm", del_prop.proposal_id),
        Some(json!({})),
    )
    .await;
    assert_eq!(conf_st, StatusCode::OK);
    assert_eq!(conf_body["data"]["status"], "confirmed");
    assert_eq!(conf_body["data"]["session_id"], quick_sid);
    assert_eq!(conf_body["data"]["continuation_started"], true);
    assert!(conf_body["data"]["run_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("run_")));
    assert!(state.workspace.get_item(&del_item.item_id).is_err());

    // Proposal status in session.json must be persisted as "confirmed" (never stuck as "pending")!
    let updated_sess = state.sessions.get(&quick_sid).unwrap();
    let persisted_prop_status = updated_sess
        .messages
        .iter()
        .flat_map(|m| m.proposals.iter())
        .find(|p| p["proposal_id"] == del_prop.proposal_id)
        .and_then(|p| p["status"].as_str());
    assert_eq!(persisted_prop_status, Some("confirmed"));
}

#[tokio::test]
async fn workspace_extensionless_avatar_hardlink_orphan_cleanup_model_id_and_install_watcher() {
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();
    let router = build_router(state.clone());

    // 1. Extensionless image URL classification (Baidu Baike / Moegirl) & SVG/HTML rejection
    assert_eq!(
        classify_download_kind("8cb1cb1349540923dd54b84b", Some("image/jpeg; charset=binary"))
            .unwrap(),
        AllowedFileKind::Image
    );
    assert_eq!(
        finalize_image_filename("8cb1cb1349540923dd54b84b", "jpg"),
        "8cb1cb1349540923dd54b84b.jpg"
    );
    assert_eq!(
        classify_download_kind("thumb_512", Some("image/png")).unwrap(),
        AllowedFileKind::Image
    );
    assert!(classify_download_kind("icon.svg", Some("image/svg+xml")).is_err());
    assert!(classify_download_kind("noext", Some("image/svg+xml")).is_err());
    assert!(classify_download_kind("error_page", Some("text/html; charset=utf-8")).is_err());

    // Inspect and curate an extensionless raster avatar file directly in downloads/
    let cand_dl_dir = dir.path().join("staging/downloads/cand_test_1");
    fs::create_dir_all(&cand_dl_dir).unwrap();
    fs::write(cand_dl_dir.join("rvc_e540.pth"), b"WEIGHT_YANAMI_DATA").unwrap();
    fs::write(cand_dl_dir.join("8cb1cb1349540923dd54b84b"), MINIMAL_PNG).unwrap();

    match state
        .workspace
        .inspect("downloads/cand_test_1/8cb1cb1349540923dd54b84b")
        .await
        .unwrap()
    {
        InspectResult::Image { valid, mime, .. } => {
            assert!(valid);
            assert_eq!(mime.as_deref(), Some("image/png"));
        }
        other => panic!("expected extensionless PNG to inspect as Image, got {other:?}"),
    }

    // 2. Improved model_id derivation skips non-ASCII display_name and generic `rvc_e540` in favor of repo_id
    let derived = derive_best_model_id(
        &CurateRequest {
            display_name: Some("八奈见杏菜".to_string()),
            repo_id: Some("alice/Yanami_Anna_RVC".to_string()),
            ..CurateRequest::default()
        },
        Path::new("rvc_e540.pth"),
    );
    assert_eq!(derived, "yanami-anna-rvc");

    // 3. Curate hardlinks .pth and cleans up source `downloads/cand_test_1` automatically!
    let curated = state
        .workspace
        .curate(
            CurateRequest {
                source_path: "downloads/cand_test_1/rvc_e540.pth".to_string(),
                avatar_path: Some("downloads/cand_test_1/8cb1cb1349540923dd54b84b".to_string()),
                display_name: Some("八奈见杏菜".to_string()),
                repo_id: Some("alice/Yanami_Anna_RVC".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    assert_eq!(curated.model_id, "yanami-anna-rvc");
    assert!(curated.has_avatar());
    assert!(
        !cand_dl_dir.exists(),
        "source downloads/<candidate_id> must be cleaned up after single-model curation"
    );

    // 4. Orphan download detection + POST /api/v1/finder/staging/cleanup-orphans
    let orphan_dir = dir.path().join("staging/downloads/cand_orphan_99");
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::write(orphan_dir.join("stale.pth"), vec![0u8; 4096]).unwrap();
    assert!(state.workspace.orphan_download_bytes() >= 4096);

    let (clean_st, clean_body, _) = send_json(
        &router,
        Method::POST,
        "/api/v1/finder/staging/cleanup-orphans",
        None,
    )
    .await;
    assert_eq!(clean_st, StatusCode::OK);
    assert!(clean_body["data"]["freed_bytes"].as_u64().unwrap() >= 4096);
    assert_eq!(clean_body["data"]["removed_dirs"], 1);
    assert_eq!(state.workspace.orphan_download_bytes(), 0);

    // 5. PUT /api/v1/finder/config accepts max_tool_steps = 0 / 200, rejects 201, and calls DAEMON_FINDER_CONFIG_SET
    let (bad_steps_st, _, _) = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({ "max_tool_steps": 201 })),
    )
    .await;
    assert_eq!(bad_steps_st, StatusCode::BAD_REQUEST);

    let daemon_sock = dir.path().join("daemon.sock");
    let listener = Seqpacket::bind(&daemon_sock).unwrap();
    listener.listen(8).unwrap();
    let cfg_daemon = std::thread::spawn(move || {
        let conn = listener.accept().unwrap();
        let req = conn.recv(Some(Duration::from_secs(3))).unwrap();
        let req_type = req.header.type_;
        assert_eq!(req_type, ctl::DAEMON_FINDER_CONFIG_SET);
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["max_tool_steps"], 200);
        let reply = json!({
            "status": "ok", "code": "Ok", "reason": "",
            "data": { "updated": true }
        });
        conn.send(
            req_type,
            req.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // Next: install watcher polls (Running -> Completed -> list_models confirms yanami-anna-rvc)
        let c1 = listener.accept().unwrap();
        let r1 = c1.recv(Some(Duration::from_secs(3))).unwrap();
        let r1_type = r1.header.type_;
        assert_eq!(r1_type, ctl::DAEMON_MODEL_IMPORT_STATUS);
        c1.send(
            r1_type,
            r1.header.request_id,
            &serde_json::to_vec(&json!({
                "status": "ok", "code": "Ok", "reason": "",
                "data": { "available": true, "state": "running", "job_id": "imp_w1", "model_id": "yanami-anna-rvc" }
            }))
            .unwrap(),
        )
        .unwrap();

        let c2 = listener.accept().unwrap();
        let r2 = c2.recv(Some(Duration::from_secs(3))).unwrap();
        let r2_type = r2.header.type_;
        assert_eq!(r2_type, ctl::DAEMON_MODEL_IMPORT_STATUS);
        c2.send(
            r2_type,
            r2.header.request_id,
            &serde_json::to_vec(&json!({
                "status": "ok", "code": "Ok", "reason": "",
                "data": { "available": true, "state": "completed", "job_id": "imp_w1", "model_id": "yanami-anna-rvc" }
            }))
            .unwrap(),
        )
        .unwrap();

        let c3 = listener.accept().unwrap();
        let r3 = c3.recv(Some(Duration::from_secs(3))).unwrap();
        let r3_type = r3.header.type_;
        assert_eq!(r3_type, ctl::DAEMON_MODEL_LIST);
        c3.send(
            r3_type,
            r3.header.request_id,
            &serde_json::to_vec(&json!({
                "status": "ok", "code": "Ok", "reason": "",
                "data": { "models": [{ "id": "yanami-anna-rvc", "exists": true, "loaded": true }] }
            }))
            .unwrap(),
        )
        .unwrap();
    });

    let (ok_steps_st, ok_steps_body, _) = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({ "max_tool_steps": 200 })),
    )
    .await;
    assert_eq!(ok_steps_st, StatusCode::OK);
    assert_eq!(ok_steps_body["data"]["max_tool_steps"], 200);

    // 6. Install watcher marks installed=true ONLY after Completed + verified in list_models, and unfreezes downloads
    state.workspace.set_downloads_frozen(true);
    assert!(!state.workspace.get_item(&curated.item_id).unwrap().installed);
    watch_install_job(
        state.clone(),
        vec![(curated.item_id.clone(), "yanami-anna-rvc".to_string())],
        Some("imp_w1".to_string()),
        None,
        Duration::from_millis(15),
    )
    .await;
    cfg_daemon.join().unwrap();

    assert!(!state.workspace.is_downloads_frozen());
    let final_item = state.workspace.get_item(&curated.item_id).unwrap();
    assert!(final_item.installed);
    assert_eq!(final_item.installed_model_id.as_deref(), Some("yanami-anna-rvc"));
}

#[derive(Clone)]
struct CapturingOpenAiTransport {
    call_index: Arc<AtomicUsize>,
    responses: Arc<Vec<String>>,
    captured_requests: Arc<Mutex<Vec<Value>>>,
}

impl HttpClientExt for CapturingOpenAiTransport {
    fn send(
        &self,
        _req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        std::future::ready(Err(rig_http::Error::permanent(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unary send unused in capturing streaming test",
        ))))
    }

    fn send_multipart(
        &self,
        _req: RigRequest<MultipartForm>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        std::future::ready(Err(rig_http::Error::permanent(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "multipart unused",
        ))))
    }

    fn send_streaming(
        &self,
        req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<StreamingResponse>> + Send {
        let (_parts, body) = req.into_parts();
        if let Ok(parsed) = serde_json::from_slice::<Value>(&body) {
            self.captured_requests
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(parsed);
        }
        let idx = self.call_index.fetch_add(1, Ordering::SeqCst);
        let payload = self
            .responses
            .get(idx)
            .cloned()
            .unwrap_or_else(|| "data: [DONE]\n\n".to_string());
        async move {
            let stream: BoxedStream =
                Box::pin(futures_util::stream::once(async move { Ok(Bytes::from(payload)) }));
            RigResponse::builder()
                .status(rig_http::StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(stream)
                .map_err(rig_http::Error::Protocol)
        }
    }
}

fn extract_openai_message_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("text").and_then(|t| t.as_str()))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[tokio::test]
async fn handoff_failure_propagates_to_download_progress_mozart_status_and_chat_history() {
    // 1. Direct build_chat_history check: empty-content failed/cancelled/interrupted assistant turns are never silently dropped
    let synthetic_history = vec![
        SessionMessage {
            role: "user".to_string(),
            content: "已下载「测试音色」，正在检查并整理…".to_string(),
            cards: vec![],
            proposals: vec![],
            status_hints: vec![],
            status: Some("system_note".to_string()),
            error: None,
            checkpoint_seq: None,
            timestamp_unix_ms: 1,
        },
        SessionMessage {
            role: "assistant".to_string(),
            content: String::new(),
            cards: vec![],
            proposals: vec![],
            status_hints: vec![],
            status: Some("failed".to_string()),
            error: Some("上游返回 HTTP 502".to_string()),
            checkpoint_seq: None,
            timestamp_unix_ms: 2,
        },
        SessionMessage {
            role: "user".to_string(),
            content: "重试一次".to_string(),
            cards: vec![],
            proposals: vec![],
            status_hints: vec![],
            status: None,
            error: None,
            checkpoint_seq: None,
            timestamp_unix_ms: 3,
        },
        SessionMessage {
            role: "assistant".to_string(),
            content: String::new(),
            cards: vec![],
            proposals: vec![],
            status_hints: vec![],
            status: Some("cancelled".to_string()),
            error: Some("已停止本次生成".to_string()),
            checkpoint_seq: None,
            timestamp_unix_ms: 4,
        },
        SessionMessage {
            role: "user".to_string(),
            content: "再试一次".to_string(),
            cards: vec![],
            proposals: vec![],
            status_hints: vec![],
            status: None,
            error: None,
            checkpoint_seq: None,
            timestamp_unix_ms: 5,
        },
        SessionMessage {
            role: "assistant".to_string(),
            content: String::new(),
            cards: vec![],
            proposals: vec![],
            status_hints: vec![],
            status: Some("running".to_string()),
            error: None,
            checkpoint_seq: None,
            timestamp_unix_ms: 6,
        },
    ];
    let built = build_chat_history(
        "sys".to_string(),
        &synthetic_history,
        "现在整理好了吗？".to_string(),
    );
    assert_eq!(
        built.len(),
        8,
        "build_chat_history must keep failed/cancelled/interrupted empty-content assistant turns"
    );

    // 2. End-to-end handoff failure -> DownloadProgress + redacted error -> mozart_status raw_files + chat history -> ws_curate recovery
    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();
    let router = build_router(state.clone());

    let secret_key = "sk-handoff-secret-4242";
    let (cfg_st, _, _) = send_json(
        &router,
        Method::PUT,
        "/api/v1/finder/config",
        Some(json!({
            "llm_base_url": "https://api.openai.com/v1",
            "llm_model": "mock-model",
            "llm_api_key": secret_key,
            "max_tool_steps": 0
        })),
    )
    .await;
    assert_eq!(cfg_st, StatusCode::OK);

    let dl_dir = dir.path().join("staging/downloads/cand_hf_fail");
    fs::create_dir_all(&dl_dir).unwrap();
    fs::write(dl_dir.join("yanami.pth"), b"WEIGHT_HANDOFF_TEST").unwrap();

    let dl_guard = state
        .workspace
        .try_begin_download(
            Some("八奈见杏菜".to_string()),
            Some("cand_hf_fail".to_string()),
            1,
        )
        .unwrap();
    let download_id = dl_guard.download_id().to_string();
    dl_guard.finish_downloaded(vec!["downloads/cand_hf_fail/yanami.pth".to_string()]);
    drop(dl_guard);

    // Simulate post-download handoff run failing with HTTP 401 containing the API key in error body
    let failed_run = spawn_session_run_with_transport(
        state.clone(),
        None,
        "【系统通知】请检查并整理 downloads/cand_hf_fail/yanami.pth".to_string(),
        "已下载「八奈见杏菜」，正在检查并整理…".to_string(),
        Some(download_id.clone()),
        Error401Transport {
            body: format!("unauthorized token {secret_key}"),
        },
    )
    .unwrap();
    let sid = failed_run.session_id.clone();

    for _ in 0..40 {
        if !failed_run.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!failed_run.is_running());

    // GET /api/v1/finder/staging must expose handoff_status == "failed" and redacted handoff_error
    let (st1, body1, _) =
        send_json(&router, Method::GET, "/api/v1/finder/staging", None).await;
    assert_eq!(st1, StatusCode::OK);
    let dl_after_fail = &body1["data"]["download"];
    assert_eq!(dl_after_fail["stage"], "downloaded");
    assert_eq!(dl_after_fail["handoff_started"], true);
    assert_eq!(dl_after_fail["handoff_run_id"], failed_run.run_id);
    assert_eq!(dl_after_fail["handoff_status"], "failed");
    let handoff_err = dl_after_fail["handoff_error"]
        .as_str()
        .expect("handoff_error must be present after failed handoff");
    assert!(!handoff_err.trim().is_empty());
    assert!(
        !handoff_err.contains(secret_key),
        "handoff_error must redact API secret: {handoff_err}"
    );

    // Follow-up user turn in the same session: calls mozart_status(scope=staging), then ws_curate
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let retry_transport = CapturingOpenAiTransport {
        call_index: Arc::new(AtomicUsize::new(0)),
        responses: Arc::new(vec![
            make_tool_calls_sse(
                "r1",
                &[(
                    "call_status",
                    "mozart_status",
                    json!({ "scope": "staging" }).to_string(),
                )],
            ),
            make_tool_calls_sse(
                "r2",
                &[(
                    "call_curate",
                    "ws_curate",
                    json!({
                        "source_path": "downloads/cand_hf_fail/yanami.pth",
                        "display_name": "八奈见杏菜"
                    })
                    .to_string(),
                )],
            ),
            make_text_sse("r3", "已重新检查并完成「八奈见杏菜」整理。"),
        ]),
        captured_requests: captured.clone(),
    };

    let retry_run = spawn_session_run_with_transport(
        state.clone(),
        Some(sid.clone()),
        "刚才怎么没有整理好？请帮我重新检查并整理".to_string(),
        "刚才怎么没有整理好？请帮我重新检查并整理".to_string(),
        None,
        retry_transport,
    )
    .unwrap();

    for _ in 0..80 {
        if !retry_run.is_running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!retry_run.is_running());

    let reqs = captured.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3, "expected status -> curate -> final text turns");

    // Verify first LLM request explicitly injected the failed empty-content assistant history entry
    let first_msgs = reqs[0]["messages"].as_array().unwrap();
    let failed_hist_text = first_msgs
        .iter()
        .filter(|m| m["role"] == "assistant")
        .map(extract_openai_message_text)
        .find(|t| t.contains("上一轮自动处理未能完成"))
        .expect("LLM request must include explicit failed-turn assistant history entry");
    assert!(
        !failed_hist_text.contains(secret_key),
        "injected history error must not leak API secret: {failed_hist_text}"
    );

    // Verify mozart_status tool output (sent in turn 2) includes raw_files AND failed handoff state
    let second_msgs = reqs[1]["messages"].as_array().unwrap();
    let status_tool_text = second_msgs
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(extract_openai_message_text)
        .next()
        .expect("second LLM request must contain mozart_status tool result");
    let status_json: Value = serde_json::from_str(&status_tool_text)
        .expect("mozart_status tool output should be valid JSON");
    let raw_files = status_json["staging"]["raw_files"]
        .as_array()
        .expect("mozart_status staging must expose raw_files");
    assert!(
        raw_files
            .iter()
            .any(|f| f["rel_path"] == "downloads/cand_hf_fail/yanami.pth"),
        "mozart_status raw_files must list uncurated downloaded file: {raw_files:?}"
    );
    assert_eq!(
        status_json["staging"]["active_download"]["handoff_status"],
        "failed"
    );
    assert!(
        status_json["staging"]["active_download"]["handoff_error"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && !s.contains(secret_key)),
        "mozart_status active_download must expose redacted handoff_error"
    );

    // Verify ws_curate flipped last_download handoff_status to "completed", cleared handoff_error, and recorded item_id
    let (st2, body2, _) =
        send_json(&router, Method::GET, "/api/v1/finder/staging", None).await;
    assert_eq!(st2, StatusCode::OK);
    let dl_after_curate = &body2["data"]["download"];
    assert_eq!(dl_after_curate["handoff_status"], "completed");
    assert!(
        dl_after_curate["handoff_error"].is_null(),
        "handoff_error must be cleared after ws_curate succeeds: {dl_after_curate:?}"
    );
    let curated_id = dl_after_curate["item_id"]
        .as_str()
        .expect("item_id must be recorded on DownloadProgress after ws_curate");
    let items = body2["data"]["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["item_id"] == curated_id));
}

#[tokio::test]
async fn sculptor_params_curate_update_validation_and_daemon_forwarding() {
    // 1. Tool JSON Schemas for ws_curate and ws_update_meta cleanly declare sculptor_params properties
    for schema in [
        args_schema::<WsCurateArgs>(),
        args_schema::<WsUpdateMetaArgs>(),
    ] {
        let sp = &schema["properties"]["sculptor_params"];
        assert!(
            sp.is_object(),
            "tool schema must declare sculptor_params: {schema}"
        );
        let sp_str = serde_json::to_string(sp).unwrap();
        for key in ["gender", "target_f0", "target_f0_std", "softness"] {
            assert!(
                sp_str.contains(key),
                "sculptor_params schema must include '{key}': {sp_str}"
            );
        }
    }

    let dir = tempdir().unwrap();
    let (state, _cfg) = make_test_state(&dir);
    state.workspace.ensure_layout().unwrap();
    let router = build_router(state.clone());

    let skills = state.skills_snapshot();
    let preamble = build_system_preamble(&skills);
    assert!(
        preamble.contains("sculptor_params") && preamble.contains("voice_hint"),
        "system preamble must instruct Agent to fill voice_hint and sculptor_params"
    );

    // 2. Direct Workspace validation rejects invalid sculptor_params on curate & update_item_meta
    let raw_pth = dir.path().join("staging/downloads/cand_sp/voice.pth");
    fs::create_dir_all(raw_pth.parent().unwrap()).unwrap();
    fs::write(&raw_pth, b"SCULPTOR_WEIGHT_BYTES").unwrap();

    for bad in [
        SculptorParamsInput {
            gender: 0,
            target_f0: 240.0,
            target_f0_std: 2.5,
            softness: 0.7,
        },
        SculptorParamsInput {
            gender: 1,
            target_f0: 0.0,
            target_f0_std: 2.5,
            softness: 0.7,
        },
        SculptorParamsInput {
            gender: 1,
            target_f0: 240.0,
            target_f0_std: -0.1,
            softness: 0.7,
        },
        SculptorParamsInput {
            gender: -1,
            target_f0: 120.0,
            target_f0_std: 2.5,
            softness: 1.05,
        },
    ] {
        assert!(
            state
                .workspace
                .curate(
                    CurateRequest {
                        source_path: "downloads/cand_sp/voice.pth".to_string(),
                        sculptor_params: Some(bad),
                        ..CurateRequest::default()
                    },
                    &[],
                )
                .await
                .is_err(),
            "curate must reject invalid sculptor_params: {bad:?}"
        );
    }
    assert!(state.workspace.list_items().unwrap().is_empty());

    // 3. Agent tools: ws_curate rejects invalid sculptor_params, accepts valid, and ws_update_meta preserves/updates
    let t1_bad_curate = make_tool_calls_sse(
        "sp1",
        &[(
            "call_curate_bad",
            "ws_curate",
            json!({
                "source_path": "downloads/cand_sp/voice.pth",
                "display_name": "非法参数测试",
                "voice_hint": "female",
                "sculptor_params": {
                    "gender": 2,
                    "target_f0": 244.0,
                    "target_f0_std": 3.0,
                    "softness": 0.68
                }
            })
            .to_string(),
        )],
    );
    let t2_good_curate = make_tool_calls_sse(
        "sp2",
        &[(
            "call_curate_ok",
            "ws_curate",
            json!({
                "source_path": "downloads/cand_sp/voice.pth",
                "model_id": "yanami-sculptor",
                "display_name": "八奈见杏菜",
                "voice_hint": "female",
                "sculptor_params": {
                    "gender": 1,
                    "target_f0": 244.0,
                    "target_f0_std": 3.0,
                    "softness": 0.68
                }
            })
            .to_string(),
        )],
    );
    let t3_done = make_text_sse("sp3", "已完成整理并配置自动塑形参数。");

    let (tx, _rx) = mpsc::unbounded_channel();
    let rt = ToolRuntime {
        http: state.http.clone(),
        policy: Arc::new(skills.policy.clone()),
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx,
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: Some("sess_sculptor".to_string()),
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };
    let turn = run_agent_turn_with_transport(
        AgentTurnParams {
            llm_base_url: "https://api.openai.com/v1".to_string(),
            llm_model: "mock-model".to_string(),
            llm_api_key: "sk-sculptor-test".to_string(),
            max_tool_steps: 0,
            preamble: preamble.clone(),
            history: vec![],
            user_message: "整理音色并填写自动塑形参数".to_string(),
            runtime: rt,
            cancel: CancelToken::new(),
        },
        MockOpenAiTransport {
            call_index: Arc::new(AtomicUsize::new(0)),
            responses: Arc::new(vec![t1_bad_curate, t2_good_curate, t3_done]),
        },
    )
    .await
    .unwrap();
    assert_eq!(turn.curated_item_ids.len(), 1);
    let item_id = turn.curated_item_ids[0].clone();

    let (st1, body1, _) =
        send_json(&router, Method::GET, "/api/v1/finder/staging", None).await;
    assert_eq!(st1, StatusCode::OK);
    let item_view = body1["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["item_id"] == item_id)
        .expect("curated item must appear in staging list");
    assert_eq!(item_view["voice_hint"], "female");
    assert_eq!(item_view["sculptor_params"]["gender"], 1);
    assert_eq!(item_view["sculptor_params"]["target_f0"], 244.0);
    assert_eq!(item_view["sculptor_params"]["target_f0_std"], 3.0);
    assert_eq!(item_view["sculptor_params"]["softness"], 0.68);

    // 4. ws_update_meta: omitting sculptor_params preserves existing; invalid rejected; valid updates
    assert!(state
        .workspace
        .update_item_meta(UpdateItemMetaRequest {
            item_id: item_id.clone(),
            sculptor_params: Some(SculptorParamsInput {
                gender: 1,
                target_f0: 240.0,
                target_f0_std: 2.5,
                softness: -0.2,
            }),
            ..UpdateItemMetaRequest::default()
        })
        .is_err());

    let u1_keep = make_tool_calls_sse(
        "up1",
        &[(
            "call_meta_keep",
            "ws_update_meta",
            json!({
                "item_id": item_id,
                "display_name": "八奈见杏菜（元气）"
            })
            .to_string(),
        )],
    );
    let u2_update = make_tool_calls_sse(
        "up2",
        &[(
            "call_meta_sp",
            "ws_update_meta",
            json!({
                "item_id": item_id,
                "sculptor_params": {
                    "gender": 1,
                    "target_f0": 248.0,
                    "target_f0_std": 2.8,
                    "softness": 0.72
                }
            })
            .to_string(),
        )],
    );
    let u3_done = make_text_sse("up3", "已更新展示名与自动塑形参数。");
    let (tx2, _rx2) = mpsc::unbounded_channel();
    let rt2 = ToolRuntime {
        http: state.http.clone(),
        policy: Arc::new(skills.policy.clone()),
        secrets: state.secrets.clone(),
        workspace: state.workspace.clone(),
        daemon: state.daemon.clone(),
        candidates: state.candidates.clone(),
        proposals: state.proposals.clone(),
        events: tx2,
        emitted_cards: Arc::new(Mutex::new(Vec::new())),
        emitted_proposals: Arc::new(Mutex::new(Vec::new())),
        emitted_hints: Arc::new(Mutex::new(Vec::new())),
        session_id: Some("sess_sculptor".to_string()),
        curated_item_ids: Arc::new(Mutex::new(Vec::new())),
    };
    run_agent_turn_with_transport(
        AgentTurnParams {
            llm_base_url: "https://api.openai.com/v1".to_string(),
            llm_model: "mock-model".to_string(),
            llm_api_key: "sk-sculptor-test".to_string(),
            max_tool_steps: 0,
            preamble,
            history: vec![],
            user_message: "微调名称和塑形参数".to_string(),
            runtime: rt2,
            cancel: CancelToken::new(),
        },
        MockOpenAiTransport {
            call_index: Arc::new(AtomicUsize::new(0)),
            responses: Arc::new(vec![u1_keep, u2_update, u3_done]),
        },
    )
    .await
    .unwrap();

    let updated = state.workspace.get_item(&item_id).unwrap();
    assert_eq!(updated.display_name, "八奈见杏菜（元气）");
    assert_eq!(
        updated.sculptor_params,
        Some(SculptorParamsInput {
            gender: 1,
            target_f0: 248.0,
            target_f0_std: 2.8,
            softness: 0.72,
        })
    );

    // 5. Submit install forwards sculptor_params to daemon in ModelImportSubmitRequest,
    //    and curate_fetched_and_maybe_install preserves voice_hint with sculptor_params = None.
    let daemon_sock = dir.path().join("daemon.sock");
    let listener = Seqpacket::bind(&daemon_sock).unwrap();
    listener.listen(8).unwrap();
    let seen_submit_1 = Arc::new(Mutex::new(None::<Value>));
    let seen_submit_2 = Arc::new(Mutex::new(None::<Value>));
    let seen_1_clone = seen_submit_1.clone();
    let seen_2_clone = seen_submit_2.clone();
    let daemon_thread = std::thread::spawn(move || {
        // Call 1: DAEMON_MODEL_IMPORT_SUBMIT from POST /staging/{item_id}/install
        let c1 = listener.accept().unwrap();
        let r1 = c1.recv(Some(Duration::from_secs(3))).unwrap();
        let r1_type = r1.header.type_;
        assert_eq!(r1_type, ctl::DAEMON_MODEL_IMPORT_SUBMIT);
        let body1: Value = serde_json::from_slice(&r1.body).unwrap();
        *seen_1_clone.lock().unwrap() = Some(body1);
        c1.send(
            r1_type,
            r1.header.request_id,
            &serde_json::to_vec(&json!({
                "status": "ok", "code": "Ok", "reason": "",
                "data": { "job_id": "imp_sp_1", "model_id": "yanami-sculptor", "state": "running" }
            }))
            .unwrap(),
        )
        .unwrap();

        // Call 2: DAEMON_MODEL_LIST from curate_fetched_and_maybe_install
        // Call 3: DAEMON_MODEL_IMPORT_SUBMIT from curate_fetched_and_maybe_install (auto_install = true)
        // Note: background watcher from call 1 may also poll DAEMON_MODEL_IMPORT_STATUS, so dispatch by req_type
        // until both submit #2 is observed.
        while seen_2_clone.lock().unwrap().is_none() {
            let conn = listener.accept().unwrap();
            let req = conn.recv(Some(Duration::from_secs(3))).unwrap();
            let req_type = req.header.type_;
            let reply = match req_type {
                ctl::DAEMON_MODEL_LIST => json!({
                    "status": "ok", "code": "Ok", "reason": "",
                    "data": { "models": [] }
                }),
                ctl::DAEMON_MODEL_IMPORT_STATUS => json!({
                    "status": "ok", "code": "Ok", "reason": "",
                    "data": { "available": true, "state": "completed", "job_id": "imp_sp_1", "model_id": "yanami-sculptor" }
                }),
                ctl::DAEMON_MODEL_IMPORT_SUBMIT => {
                    let b: Value = serde_json::from_slice(&req.body).unwrap();
                    *seen_2_clone.lock().unwrap() = Some(b);
                    json!({
                        "status": "ok", "code": "Ok", "reason": "",
                        "data": { "job_id": "imp_sp_2", "model_id": "male-fallback", "state": "running" }
                    })
                }
                other => panic!("unexpected daemon rpc 0x{other:04x}"),
            };
            conn.send(
                req_type,
                req.header.request_id,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        }
    });

    let (inst_st, _, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/finder/staging/{item_id}/install"),
        Some(json!({ "confirm_stop_services": true })),
    )
    .await;
    assert_eq!(inst_st, StatusCode::OK);

    // Unfreeze downloads for the second direct curation test
    state.workspace.set_downloads_frozen(false);
    let male_pth = dir.path().join("staging/downloads/cand_male/male.pth");
    fs::create_dir_all(male_pth.parent().unwrap()).unwrap();
    fs::write(&male_pth, b"MALE_WEIGHT").unwrap();
    let dl_guard = state
        .workspace
        .try_begin_download(Some("男声示例".to_string()), Some("cand_male".to_string()), 1)
        .unwrap();
    let male_cand = RegisteredCandidate {
        candidate_id: "cand_male".to_string(),
        display_name: "男声示例".to_string(),
        summary: Some("低沉男声".to_string()),
        source_id: Some("modelscope".to_string()),
        repo_id: Some("owner/male-fallback".to_string()),
        page_url: None,
        license: Some("MIT".to_string()),
        author: None,
        tags: vec!["男声".to_string()],
        voice_hint: Some(VoiceHint::Male),
        size_bytes: Some(11),
        download_urls: vec![],
        avatar_url: None,
        session_id: None,
        created_unix_ms: now_unix_ms(),
    };
    let fetched = vec![FetchedFile {
        rel_path: "downloads/cand_male/male.pth".to_string(),
        bytes: 11,
        sha256: "00".to_string(),
        kind: "pth".to_string(),
    }];
    curate_fetched_and_maybe_install(&state, &male_cand, &fetched, None, &dl_guard, true, None)
        .await;
    drop(dl_guard);

    daemon_thread.join().unwrap();

    let submit1 = seen_submit_1.lock().unwrap().clone().unwrap();
    assert_eq!(submit1["item_id"], item_id);
    assert_eq!(submit1["meta"]["voice_hint"], "female");
    assert_eq!(submit1["sculptor_params"]["gender"], 1);
    assert_eq!(submit1["sculptor_params"]["target_f0"], 248.0);
    assert_eq!(submit1["sculptor_params"]["target_f0_std"], 2.8);
    assert_eq!(submit1["sculptor_params"]["softness"], 0.72);

    let submit2 = seen_submit_2.lock().unwrap().clone().unwrap();
    assert_eq!(submit2["meta"]["voice_hint"], "male");
    assert!(
        submit2.get("sculptor_params").is_none() || submit2["sculptor_params"].is_null(),
        "curate_fetched_and_maybe_install should omit sculptor_params so daemon derives from voice_hint: {submit2}"
    );
}

#[test]
fn system_preamble_guides_upfront_profile_lookup_and_post_download_avatar_curation() {
    let builtin_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("skills");
    let empty_user = tempdir().unwrap();
    let reg = mozart_finder::skills::SkillRegistry::load(&builtin_dir, empty_user.path(), None);
    assert!(reg.rejected.is_empty());

    let preamble = build_system_preamble(&reg);
    assert!(preamble.contains("人物情报前置"));
    assert!(preamble.contains("1–2 轮"));
    assert!(preamble.contains("并行"));
    assert!(preamble.contains("候选出卡与安装前补齐头像分工"));
    assert!(preamble.contains("avatar_url"));
    assert!(preamble.contains("ws_curate"));
    assert!(preamble.contains("sculptor_params"));
    assert!(preamble.contains("Character Profile & Avatar Image Sources"));

    // Verify status_hint messages for profile & avatar queries across encyclopedia sources
    let all_enabled = vec![
        "moegirl".to_string(),
        "baike".to_string(),
        "anilist".to_string(),
        "bangumi".to_string(),
        "wikimedia".to_string(),
    ];
    let all_reg =
        mozart_finder::skills::SkillRegistry::load(&builtin_dir, empty_user.path(), Some(&all_enabled));
    assert_eq!(
        mozart_finder::agent::build_http_read_hint(
            "https://zh.moegirl.org.cn/api.php?action=opensearch&search=%E8%8A%99%E5%AE%81%E5%A8%9C",
            None,
            &all_reg.policy,
        ),
        "正在萌娘百科查询「芙宁娜」角色资料与头像…"
    );
    assert_eq!(
        mozart_finder::agent::build_http_read_hint(
            "https://baike.baidu.com/api/openapi/BaikeLemmaCardApi?bk_key=%E5%91%A8%E6%9D%B0%E4%BC%A6",
            None,
            &all_reg.policy,
        ),
        "正在百度百科查询「周杰伦」人物资料与头像…"
    );
    assert_eq!(
        mozart_finder::agent::build_http_read_hint(
            "https://graphql.anilist.co",
            Some(&json!({"variables": {"search": "Frieren"}})),
            &all_reg.policy,
        ),
        "正在 AniList 查询「Frieren」角色资料与头像…"
    );
    assert_eq!(
        mozart_finder::agent::build_http_read_hint(
            "https://api.bgm.tv/v0/search/characters",
            None,
            &all_reg.policy,
        ),
        "正在 Bangumi 查询角色资料与头像…"
    );
    assert_eq!(
        mozart_finder::agent::build_http_read_hint(
            "https://zh.wikipedia.org/api/rest_v1/page/summary/Furina",
            None,
            &all_reg.policy,
        ),
        "正在维基媒体查询人物资料与头像…"
    );

    // Verify post-download handoff curation prompt branches (has_avatar x auto_install)
    let cand = RegisteredCandidate {
        candidate_id: "cand_prompt_test".to_string(),
        display_name: "芙宁娜".to_string(),
        summary: None,
        source_id: Some("modelscope".to_string()),
        repo_id: Some("owner/furina-rvc".to_string()),
        page_url: Some("https://www.modelscope.cn/models/owner/furina-rvc".to_string()),
        license: Some("MIT".to_string()),
        author: Some("owner".to_string()),
        tags: vec![],
        voice_hint: Some(VoiceHint::Female),
        size_bytes: Some(1024),
        download_urls: vec![],
        avatar_url: None,
        session_id: Some("sess_1".to_string()),
        created_unix_ms: now_unix_ms(),
    };
    let rels = vec!["downloads/cand_prompt_test/furina.pth".to_string()];

    let no_av_auto = mozart_finder::server::build_handoff_curation_prompt(&cand, &rels, false, true);
    assert!(no_av_auto.contains("当前尚未包含头像文件"));
    assert!(no_av_auto.contains("优先复用前面查人物资料时已获得的合规头像链接"));
    assert!(no_av_auto.contains("已启用的人物情报与头像源规则"));
    assert!(no_av_auto.contains("结合本会话已查到的人物资料"));
    assert!(no_av_auto.contains("后端会自动接管提交编译安装"));
    assert!(!no_av_auto.contains("萌娘百科") && !no_av_auto.contains("百度百科"));

    let with_av_save =
        mozart_finder::server::build_handoff_curation_prompt(&cand, &rels, true, false);
    assert!(with_av_save.contains("已随权重一并下载参考头像，整理时请直接传入 avatar_path"));
    assert!(with_av_save.contains("告知整理结果与预检结论"));
    assert!(!with_av_save.contains("后端会自动接管提交编译安装"));
}
