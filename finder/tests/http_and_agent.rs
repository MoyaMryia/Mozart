use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use mozart_core::config::{Config, FinderConfig, ModelImportConfig};
use mozart_core::ctl::{self, Seqpacket};
use mozart_finder::agent::{
    build_system_preamble, run_agent_turn_with_transport, AgentEvent, AgentTurnParams,
    ProposalActionType, RegisteredCandidate, ToolRuntime,
};
use mozart_finder::server::{build_router, curate_fetched_and_maybe_install, AppState};
use mozart_finder::sessions::{now_unix_ms, SessionMessage, SessionRecord};
use mozart_finder::workspace::{CurateRequest, FetchTarget, FetchedFile};
use rig_core::http_client::{
    self as rig_http, BoxedStream, Bytes, HttpClientExt, LazyBody, MultipartForm,
    Request as RigRequest, Response as RigResponse, StreamingResponse,
};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::mpsc;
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
    let daemon_thread = std::thread::spawn(move || {
        let conn = listener.accept().unwrap();
        let req = conn.recv(Some(Duration::from_secs(3))).unwrap();
        let req_type = req.header.type_;
        assert_eq!(req_type, ctl::DAEMON_MODEL_IMPORT_SUBMIT);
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

    // Confirm with confirm_stop_services: true submits to mock daemon and marks item installed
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
    assert!(state.workspace.get_item(&item_a.item_id).unwrap().installed);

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
    let daemon_thread = std::thread::spawn(move || {
        let conn = listener.accept().unwrap();
        let req = conn.recv(Some(Duration::from_secs(3))).unwrap();
        let req_type = req.header.type_;
        assert_eq!(req_type, ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT);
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

    // Raw weights preserved after install, then explicitly deleted via DELETE /staging/{item_id}
    assert!(state.workspace.get_item(&item_x.item_id).unwrap().installed);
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
        created_unix_ms: now_unix_ms(),
    };

    let daemon_sock = dir.path().join("daemon.sock");
    let listener = Seqpacket::bind(&daemon_sock).unwrap();
    listener.listen(4).unwrap();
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

    // downloads_frozen is true right after submit, then GET /staging queries daemon (idle) and unfreezes it!
    assert!(state.workspace.is_downloads_frozen());
    let (status, staging_body, _) =
        send_json(&router, Method::GET, "/api/v1/finder/staging", None).await;
    assert_eq!(status, StatusCode::OK);
    daemon_thread.join().unwrap();
    let _ = fs::remove_file(&daemon_sock);

    assert!(!state.workspace.is_downloads_frozen());
    let dl = &staging_body["data"]["download"];
    assert_eq!(dl["active"], false);
    assert_eq!(dl["candidate_id"], "cand_auto_ok");
    let auto_item_id = dl["item_id"].as_str().expect("item_id must be reported on DownloadProgress");
    assert!(dl.get("error").is_none() || dl["error"].is_null());
    assert!(state.workspace.get_item(auto_item_id).unwrap().installed);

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
    assert!(state.workspace.get_item(&fail_item_id).unwrap().installed);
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

    // Extract session_id from `event: session` line and verify GET /sessions/{id} returns 200 (not 404!)
    let session_data_line = sse_text
        .lines()
        .skip_while(|l| l.trim() != "event: session")
        .nth(1)
        .and_then(|l| l.strip_prefix("data:"))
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
    assert_eq!(sess_body["data"]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(sess_body["data"]["messages"][0]["role"], "user");
    assert_eq!(sess_body["data"]["messages"][0]["text"], "找一个温和音色");

    let updated_at = sess_body["data"]["updated_at"].as_str().unwrap();
    assert_eq!(
        updated_at.len(),
        20,
        "session updated_at must be RFC 3339 UTC, got {updated_at}"
    );
    assert!(updated_at.ends_with('Z'));
}
