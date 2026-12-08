use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    body::{to_bytes, Body},
    extract::{Path as AxumPath, Query},
    http::{header, HeaderMap, Request, StatusCode},
    response::{
        sse::{Event, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use http_body_util::BodyExt;
use mozart_core::{
    config::WebAdapterConfig,
    ctl::{self, Seqpacket},
};
use serde_json::{json, Value};
use tokio::{net::UnixListener, sync::Notify};
use tower::ServiceExt;

async fn setup(dir: &tempfile::TempDir, finder_enabled: bool) -> mozart_web_adapter::Application {
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[daemon]\nrun_dir = {:?}\nsocket = \"daemon.sock\"\n[finder]\nenabled = {}\nsocket = \"finder.sock\"\n",
            dir.path().to_str().unwrap(),
            finder_enabled,
        ),
    )
    .unwrap();
    let mut cfg = WebAdapterConfig::load_from(Some(&config_path)).unwrap();
    cfg.web.static_dir = dir.path().join("static");
    cfg.web.upload_dir = dir.path().join("uploads");
    cfg.web.allowed_origins = vec!["http://localhost:8080".into()];
    std::fs::create_dir_all(&cfg.web.static_dir).unwrap();
    std::fs::write(cfg.web.static_dir.join("index.html"), "page").unwrap();
    mozart_web_adapter::build(cfg, Some(config_path))
        .await
        .unwrap()
}

fn spawn_mock_finder(socket_path: &Path, router: Router) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(socket_path).unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    })
}

fn req_get(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "localhost:8080")
        .body(Body::empty())
        .unwrap()
}

fn req_json(method: &str, uri: &str, body: impl Into<Vec<u8>>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.into()))
        .unwrap()
}

#[tokio::test]
async fn finder_disabled_returns_unsupported_envelope_and_no_store() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir, false).await;

    let resp = app
        .router
        .clone()
        .oneshot(req_get("/api/v1/finder/config"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    let body: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["status"], "error");
    assert_eq!(body["code"], "Unsupported");
    assert!(body["data"].is_null());
}

#[tokio::test]
async fn finder_json_proxy_guard_no_store_and_body_limit() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir, true).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();

    let mock_router = Router::new()
        .route(
            "/api/v1/finder",
            get(|| async {
                Json(json!({
                    "status": "ok",
                    "code": "Ok",
                    "reason": "",
                    "data": { "service": "finder" }
                }))
            }),
        )
        .route(
            "/api/v1/finder/config",
            get(
                |Query(params): Query<std::collections::HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    let accept = headers
                        .get(header::ACCEPT)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let forwarded_secret = headers.contains_key(header::AUTHORIZATION);
                    let mut resp = Json(json!({
                        "status": "ok",
                        "code": "Ok",
                        "reason": "",
                        "data": {
                            "scope": params.get("scope").cloned().unwrap_or_default(),
                            "accept": accept,
                            "forwarded_secret": forwarded_secret,
                            "llm_model": "demo-model",
                            "api_key_configured": true,
                            "api_key_hint": "sk-...demo"
                        }
                    }))
                    .into_response();
                    // Upstream tries to set cacheable header; adapter must enforce no-store.
                    resp.headers_mut().insert(
                        header::CACHE_CONTROL,
                        header::HeaderValue::from_static("public, max-age=3600"),
                    );
                    resp
                },
            )
            .put(move |Json(payload): Json<Value>| {
                let hits = hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "status": "ok",
                        "code": "Ok",
                        "reason": "",
                        "data": { "updated_model": payload["llm_model"] }
                    }))
                }
            }),
        );
    let _server = spawn_mock_finder(&dir.path().join("finder.sock"), mock_router);

    // 1. Exact `/api/v1/finder` route is proxied.
    let root_resp = app
        .router
        .clone()
        .oneshot(req_get("/api/v1/finder"))
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::OK);
    assert_eq!(root_resp.headers()[header::CACHE_CONTROL], "no-store");
    let root_json: Value =
        serde_json::from_slice(&to_bytes(root_resp.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(root_json["data"]["service"], "finder");

    // 2. GET with query & safe Accept header; sensitive Authorization header stripped; Cache-Control stays no-store.
    let get_req = Request::builder()
        .method("GET")
        .uri("/api/v1/finder/config?scope=basic")
        .header(header::HOST, "localhost:8080")
        .header(header::ACCEPT, "application/json")
        .header(header::AUTHORIZATION, "Bearer must-not-forward")
        .body(Body::empty())
        .unwrap();
    let get_resp = app.router.clone().oneshot(get_req).await.unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    assert_eq!(get_resp.headers()[header::CACHE_CONTROL], "no-store");
    let get_json: Value =
        serde_json::from_slice(&to_bytes(get_resp.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(get_json["data"]["scope"], "basic");
    assert_eq!(get_json["data"]["accept"], "application/json");
    assert_eq!(get_json["data"]["forwarded_secret"], false);

    // 3. PUT JSON body proxied cleanly.
    let put_resp = app
        .router
        .clone()
        .oneshot(req_json(
            "PUT",
            "/api/v1/finder/config",
            br#"{"llm_model":"demo-chat-v2"}"#.to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    assert_eq!(put_resp.headers()[header::CACHE_CONTROL], "no-store");
    let put_json: Value =
        serde_json::from_slice(&to_bytes(put_resp.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(put_json["data"]["updated_model"], "demo-chat-v2");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 4. Oversized non-GET JSON body rejected before reaching upstream.
    let oversized = req_json(
        "PUT",
        "/api/v1/finder/config",
        vec![b' '; ctl::MAX_BODY_BYTES + 1],
    );
    let too_large = app.router.clone().oneshot(oversized).await.unwrap();
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(too_large.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 5. Non-JSON content-type on non-empty body rejected with 415.
    let bad_ct = Request::builder()
        .method("PUT")
        .uri("/api/v1/finder/config")
        .header(header::HOST, "localhost:8080")
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from("hello"))
        .unwrap();
    let resp_415 = app.router.clone().oneshot(bad_ct).await.unwrap();
    assert_eq!(resp_415.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 6. guard() enforcement: bad host, cross-origin, sec-fetch-site cross-site, traversal.
    let bad_host = Request::builder()
        .uri("/api/v1/finder/config")
        .header(header::HOST, "evil.example:8080")
        .body(Body::empty())
        .unwrap();
    let r = app.router.clone().oneshot(bad_host).await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");

    let bad_origin = Request::builder()
        .uri("/api/v1/finder/config")
        .header(header::HOST, "localhost:8080")
        .header(header::ORIGIN, "http://evil.example:8080")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.router.clone().oneshot(bad_origin).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    let cross_site = Request::builder()
        .uri("/api/v1/finder/config")
        .header(header::HOST, "localhost:8080")
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.router.clone().oneshot(cross_site).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    let traversal = req_get("/api/v1/finder/%2e%2e/secrets");
    assert_eq!(
        app.router.clone().oneshot(traversal).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn finder_sse_streams_chunks_immediately_without_buffering() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir, true).await;
    let release_second = Arc::new(Notify::new());
    let release_clone = release_second.clone();

    let mock_router = Router::new().route(
        "/api/v1/finder/chat",
        post(move |Json(payload): Json<Value>| {
            let release = release_clone.clone();
            async move {
                let prompt = payload["message"].as_str().unwrap_or("").to_owned();
                let stream = async_stream::stream! {
                    yield Ok::<Event, std::convert::Infallible>(
                        Event::default().event("status_hint").data(json!({"text": format!("searching:{prompt}")}).to_string())
                    );
                    // Wait until test client confirms chunk 1 was received before emitting chunk 2.
                    release.notified().await;
                    yield Ok(Event::default().event("text_delta").data(json!({"delta": "demo-voice"}).to_string()));
                    yield Ok(Event::default().event("done").data(json!({"session_id": "sess-1"}).to_string()));
                };
                Sse::new(stream)
            }
        }),
    );
    let _server = spawn_mock_finder(&dir.path().join("finder.sock"), mock_router);

    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/finder/chat")
        .header(header::HOST, "localhost:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::from(r#"{"message":"warm voice"}"#))
        .unwrap();

    let resp = tokio::time::timeout(Duration::from_secs(3), app.router.clone().oneshot(req))
        .await
        .expect("SSE response headers must arrive before upstream finishes")
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(resp.headers()["x-accel-buffering"], "no");

    let mut body = resp.into_body();
    let mut first_buf = String::new();
    while !first_buf.contains("searching:warm voice") {
        let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .expect("first SSE chunk must stream without waiting for EOF")
            .expect("stream must yield first chunk")
            .expect("frame must succeed");
        if let Some(data) = frame.data_ref() {
            first_buf.push_str(&String::from_utf8_lossy(data));
        }
    }
    assert!(first_buf.contains("event: status_hint"));

    // Release second & final chunks only after proving first chunk already arrived.
    release_second.notify_one();

    let mut rest_buf = String::new();
    while let Some(frame) = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .expect("remaining SSE chunks must finish promptly")
    {
        let frame = frame.expect("frame must succeed");
        if let Some(data) = frame.data_ref() {
            rest_buf.push_str(&String::from_utf8_lossy(data));
        }
    }
    assert!(rest_buf.contains("event: text_delta"));
    assert!(rest_buf.contains("demo-voice"));
    assert!(rest_buf.contains("event: done"));
}

#[tokio::test]
async fn finder_avatar_binary_proxy_streams_bytes_and_headers() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir, true).await;
    let png_bytes: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x01, 0x02, 0x03, 0xFF, 0xFE,
    ];
    let expected = png_bytes.clone();

    let mock_router = Router::new().route(
        "/api/v1/finder/staging/{item_id}/avatar",
        get(move || {
            let bytes = png_bytes.clone();
            async move {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "image/png")
                    .header(header::CONTENT_LENGTH, bytes.len())
                    .body(Body::from(bytes))
                    .unwrap()
            }
        }),
    );
    let _server = spawn_mock_finder(&dir.path().join("finder.sock"), mock_router);

    let resp = app
        .router
        .clone()
        .oneshot(req_get("/api/v1/finder/staging/demo-item/avatar"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    let got = to_bytes(resp.into_body(), 4096).await.unwrap();
    assert_eq!(&got[..], &expected[..]);
}

#[tokio::test]
async fn finder_wakes_via_daemon_rpc_when_socket_initially_absent() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir, true).await;

    let wake_socket = dir.path().join("woken-finder.sock");
    let wake_socket_for_thread = wake_socket.clone();
    let handle = tokio::runtime::Handle::current();

    let daemon_listener = Seqpacket::bind(&dir.path().join("daemon.sock")).unwrap();
    daemon_listener.listen(4).unwrap();
    let wake_calls = Arc::new(AtomicUsize::new(0));
    let wake_calls_clone = wake_calls.clone();

    let daemon_thread = std::thread::spawn(move || {
        let conn = daemon_listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(3))).unwrap();
        let cmd = msg.header.type_;
        assert_eq!(cmd, ctl::DAEMON_FINDER_WAKE);
        wake_calls_clone.fetch_add(1, Ordering::SeqCst);

        // Bind mock finder socket on demand during DAEMON_FINDER_WAKE.
        let listener = std::os::unix::net::UnixListener::bind(&wake_socket_for_thread).unwrap();
        listener.set_nonblocking(true).unwrap();
        handle.spawn(async move {
            let tokio_listener = UnixListener::from_std(listener).unwrap();
            let mock_router = Router::new().route(
                "/api/v1/finder/sources",
                get(|| async {
                    Json(json!({
                        "status": "ok",
                        "code": "Ok",
                        "reason": "",
                        "data": { "sources": [{ "name": "demo-source", "display_name": "Demo Source", "enabled": true }] }
                    }))
                }),
            );
            let _ = axum::serve(tokio_listener, mock_router).await;
        });

        let reply = json!({
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": {
                "socket_path": wake_socket_for_thread.to_str().unwrap(),
                "state": "running"
            }
        });
        conn.send(
            ctl::DAEMON_FINDER_WAKE,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
    });

    // `finder.sock` does not exist yet; adapter must invoke DAEMON_FINDER_WAKE once and proxy via returned socket.
    let resp = app
        .router
        .clone()
        .oneshot(req_get("/api/v1/finder/sources"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    let body: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["data"]["sources"][0]["name"], "demo-source");
    assert_eq!(wake_calls.load(Ordering::SeqCst), 1);

    daemon_thread.join().unwrap();
}

#[tokio::test]
async fn sanitize_model_import_preserves_batch_and_failure_class_while_stripping_unavailable_reason() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir, true).await;

    let daemon_listener = Seqpacket::bind(&dir.path().join("daemon.sock")).unwrap();
    daemon_listener.listen(4).unwrap();
    let import_snapshot = json!({
        "available": false,
        "unavailable_reason": "internal toolchain missing at /opt/demo/bin",
        "state": "failed",
        "job_id": "imp-batch-2",
        "model_id": "demo-voice-2",
        "display_name": "Demo Voice 2",
        "stage": "compiling_file",
        "percent": 65,
        "error": "compilation timed out",
        "failure_class": "resource_or_timeout",
        "max_upload_bytes": 536870912,
        "batch_id": "batch-demo",
        "batch_index": 2,
        "batch_total": 2,
        "batch_results": [
            {
                "model_id": "demo-voice-1",
                "display_name": "Demo Voice 1",
                "state": "completed",
                "error": null,
                "failure_class": null
            },
            {
                "model_id": "demo-voice-2",
                "display_name": "Demo Voice 2",
                "state": "failed",
                "error": "compilation timed out",
                "failure_class": "resource_or_timeout"
            }
        ]
    });

    let snapshot_clone = import_snapshot.clone();
    let daemon_thread = std::thread::spawn(move || {
        for expected_cmd in [ctl::DAEMON_MODEL_IMPORT_STATUS, ctl::DAEMON_GET_STATUS] {
            let conn = daemon_listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(3))).unwrap();
            let cmd = msg.header.type_;
            assert_eq!(cmd, expected_cmd);
            let data = if expected_cmd == ctl::DAEMON_GET_STATUS {
                json!({ "model_import": snapshot_clone })
            } else {
                snapshot_clone.clone()
            };
            let reply = json!({
                "status": "ok",
                "code": "Ok",
                "reason": "",
                "data": data
            });
            conn.send(
                expected_cmd,
                msg.header.request_id,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        }
    });

    let import_resp = app
        .router
        .clone()
        .oneshot(req_get("/api/v1/models/import"))
        .await
        .unwrap();
    assert_eq!(import_resp.status(), StatusCode::OK);
    let import_json: Value =
        serde_json::from_slice(&to_bytes(import_resp.into_body(), 8192).await.unwrap()).unwrap();
    assert!(import_json["data"]["unavailable_reason"].is_null());
    assert_eq!(import_json["data"]["failure_class"], "resource_or_timeout");
    assert_eq!(import_json["data"]["batch_id"], "batch-demo");
    assert_eq!(import_json["data"]["batch_index"], 2);
    assert_eq!(import_json["data"]["batch_total"], 2);
    assert_eq!(import_json["data"]["batch_results"].as_array().unwrap().len(), 2);

    let status_resp = app
        .router
        .clone()
        .oneshot(req_get("/api/v1/status"))
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json: Value =
        serde_json::from_slice(&to_bytes(status_resp.into_body(), 8192).await.unwrap()).unwrap();
    let mi = &status_json["data"]["model_import"];
    assert!(mi["unavailable_reason"].is_null());
    assert_eq!(mi["failure_class"], "resource_or_timeout");
    assert_eq!(mi["batch_id"], "batch-demo");
    assert_eq!(mi["batch_index"], 2);
    assert_eq!(mi["batch_total"], 2);
    assert_eq!(mi["batch_results"][1]["failure_class"], "resource_or_timeout");

    daemon_thread.join().unwrap();
}

#[tokio::test]
async fn finder_session_stream_cancel_and_cleanup_orphans_proxy_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir, true).await;
    let release_second = Arc::new(Notify::new());
    let release_clone = release_second.clone();

    let mock_router = Router::new()
        .route(
            "/api/v1/finder/sessions/{id}/stream",
            get(
                move |AxumPath(id): AxumPath<String>,
                      Query(params): Query<std::collections::HashMap<String, String>>,
                      headers: HeaderMap| {
                    let release = release_clone.clone();
                    async move {
                        let after = params.get("after").cloned().unwrap_or_default();
                        let last_id = headers
                            .get("last-event-id")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let stream = async_stream::stream! {
                            yield Ok::<Event, std::convert::Infallible>(
                                Event::default()
                                    .id("8")
                                    .event("text_delta")
                                    .data(json!({
                                        "session_id": id,
                                        "after": after,
                                        "last_event_id": last_id,
                                    }).to_string())
                            );
                            release.notified().await;
                            yield Ok(
                                Event::default()
                                    .id("9")
                                    .event("done")
                                    .data(json!({"ok": true}).to_string())
                            );
                        };
                        Sse::new(stream)
                    }
                },
            ),
        )
        .route(
            "/api/v1/finder/sessions/{id}/cancel",
            post(|AxumPath(id): AxumPath<String>| async move {
                Json(json!({
                    "status": "ok",
                    "code": "Ok",
                    "reason": "",
                    "data": { "session_id": id, "cancelled": true }
                }))
            }),
        )
        .route(
            "/api/v1/finder/staging/cleanup-orphans",
            post(|| async {
                Json(json!({
                    "status": "ok",
                    "code": "Ok",
                    "reason": "",
                    "data": { "removed": 2, "freed_bytes": 4096 }
                }))
            }),
        );
    let _server = spawn_mock_finder(&dir.path().join("finder.sock"), mock_router);

    // 1. GET /api/v1/finder/sessions/{id}/stream?after=7 + Last-Event-ID 零缓冲流式透传。
    let stream_req = Request::builder()
        .method("GET")
        .uri("/api/v1/finder/sessions/sess-42/stream?after=7")
        .header(header::HOST, "localhost:8080")
        .header(header::ACCEPT, "text/event-stream")
        .header("last-event-id", "7")
        .body(Body::empty())
        .unwrap();
    let stream_resp = tokio::time::timeout(
        Duration::from_secs(3),
        app.router.clone().oneshot(stream_req),
    )
    .await
    .expect("SSE headers must arrive immediately")
    .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    assert_eq!(stream_resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(stream_resp.headers()["x-accel-buffering"], "no");

    let mut body = stream_resp.into_body();
    let mut first_buf = String::new();
    while !first_buf.contains("sess-42") {
        let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .expect("first SSE chunk must arrive before upstream ends")
            .expect("stream must yield frame")
            .expect("frame must succeed");
        if let Some(data) = frame.data_ref() {
            first_buf.push_str(&String::from_utf8_lossy(data));
        }
    }
    assert!(first_buf.contains(r#""after":"7""#), "{first_buf}");
    assert!(first_buf.contains(r#""last_event_id":"7""#), "{first_buf}");
    release_second.notify_one();

    let mut rest = String::new();
    while let Some(frame) = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .expect("remaining SSE frames must finish")
    {
        if let Some(data) = frame.unwrap().data_ref() {
            rest.push_str(&String::from_utf8_lossy(data));
        }
    }
    assert!(rest.contains("event: done"), "{rest}");

    // 2. POST /api/v1/finder/sessions/{id}/cancel：支持空 body 与 `{}` JSON body。
    let empty_cancel = Request::builder()
        .method("POST")
        .uri("/api/v1/finder/sessions/sess-42/cancel")
        .header(header::HOST, "localhost:8080")
        .body(Body::empty())
        .unwrap();
    let resp_cancel_empty = app.router.clone().oneshot(empty_cancel).await.unwrap();
    assert_eq!(resp_cancel_empty.status(), StatusCode::OK);
    assert_eq!(resp_cancel_empty.headers()[header::CACHE_CONTROL], "no-store");
    let cancel_json: Value =
        serde_json::from_slice(&to_bytes(resp_cancel_empty.into_body(), 4096).await.unwrap())
            .unwrap();
    assert_eq!(cancel_json["data"]["session_id"], "sess-42");
    assert_eq!(cancel_json["data"]["cancelled"], true);

    let json_cancel = req_json(
        "POST",
        "/api/v1/finder/sessions/sess-42/cancel",
        b"{}".to_vec(),
    );
    let resp_cancel_json = app.router.clone().oneshot(json_cancel).await.unwrap();
    assert_eq!(resp_cancel_json.status(), StatusCode::OK);
    assert_eq!(resp_cancel_json.headers()[header::CACHE_CONTROL], "no-store");

    // 3. POST /api/v1/finder/staging/cleanup-orphans：支持空 body 代理。
    let cleanup_req = Request::builder()
        .method("POST")
        .uri("/api/v1/finder/staging/cleanup-orphans")
        .header(header::HOST, "localhost:8080")
        .body(Body::empty())
        .unwrap();
    let resp_cleanup = app.router.clone().oneshot(cleanup_req).await.unwrap();
    assert_eq!(resp_cleanup.status(), StatusCode::OK);
    assert_eq!(resp_cleanup.headers()[header::CACHE_CONTROL], "no-store");
    let cleanup_json: Value =
        serde_json::from_slice(&to_bytes(resp_cleanup.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(cleanup_json["data"]["removed"], 2);
}

#[tokio::test]
async fn model_import_history_route_forwards_limit_validates_bounds_and_sanitizes_paths() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir, true).await;

    let daemon_listener = Seqpacket::bind(&dir.path().join("daemon.sock")).unwrap();
    daemon_listener.listen(4).unwrap();

    let daemon_thread = std::thread::spawn(move || {
        let expected_bodies = [json!({}), json!({ "limit": 5 })];
        for expected_req in expected_bodies {
            let conn = daemon_listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(3))).unwrap();
            let cmd = msg.header.type_;
            assert_eq!(cmd, ctl::DAEMON_MODEL_IMPORT_HISTORY);
            let req_body: Value = serde_json::from_slice(&msg.body).unwrap();
            assert_eq!(req_body, expected_req);

            let reply = json!({
                "status": "ok",
                "code": "Ok",
                "reason": "",
                "data": {
                    "records": [{
                        "job_id": "imp-1",
                        "model_id": "demo-voice",
                        "display_name": "Demo Voice",
                        "item_id": "item-1",
                        "state": "failed",
                        "stage": "compiling_file",
                        "failure_class": "resource_or_timeout",
                        "error": "failed opening /home/example-user/models/.import-staging/voice.pth (see https://example.com/docs)",
                        "log_tail": "trtexec stderr at /var/lib/mozart/work/engine.onnx: OOM",
                        "started_unix_ms": 1000,
                        "finished_unix_ms": 2000
                    }]
                }
            });
            conn.send(
                ctl::DAEMON_MODEL_IMPORT_HISTORY,
                msg.header.request_id,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        }
    });

    // 1. 无参数查询与 ?limit=5 均正常转发，且宿主机绝对路径在 HTTP 出口被脱敏。
    let r1 = app
        .router
        .clone()
        .oneshot(req_get("/api/v1/models/import/history"))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r1.headers()[header::CACHE_CONTROL], "no-store");
    let body1: Value =
        serde_json::from_slice(&to_bytes(r1.into_body(), 8192).await.unwrap()).unwrap();
    let rec = &body1["data"]["records"][0];
    assert_eq!(rec["job_id"], "imp-1");
    assert_eq!(rec["item_id"], "item-1");
    let err_str = rec["error"].as_str().unwrap();
    assert!(!err_str.contains("/home/example-user"), "{err_str}");
    assert!(err_str.contains("<path>/voice.pth"), "{err_str}");
    assert!(err_str.contains("https://example.com/docs"), "{err_str}");
    let tail_str = rec["log_tail"].as_str().unwrap();
    assert!(!tail_str.contains("/var/lib/mozart"), "{tail_str}");
    assert!(tail_str.contains("<path>/engine.onnx"), "{tail_str}");

    let r2 = app
        .router
        .clone()
        .oneshot(req_get("/api/v1/models/import/history?limit=5"))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(r2.headers()[header::CACHE_CONTROL], "no-store");

    // 2. 非法 limit / 未知参数 / 非法方法在 adapter 层拦截，不触达 daemon。
    for bad_uri in [
        "/api/v1/models/import/history?limit=0",
        "/api/v1/models/import/history?limit=51",
        "/api/v1/models/import/history?limit=abc",
        "/api/v1/models/import/history?extra=1",
    ] {
        let resp = app.router.clone().oneshot(req_get(bad_uri)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={bad_uri}");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    }

    let bad_method = req_json("POST", "/api/v1/models/import/history", b"{}".to_vec());
    let resp_405 = app.router.clone().oneshot(bad_method).await.unwrap();
    assert_eq!(resp_405.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(resp_405.headers()[header::ALLOW], "GET");

    daemon_thread.join().unwrap();
}
