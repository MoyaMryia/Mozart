use axum::{body::{Body, to_bytes}, http::{Request, StatusCode, header}};
use mozart_core::config::WebAdapterConfig;
use tower::ServiceExt;
use mozart_core::ctl::{self, Seqpacket};
use serde_json::{json, Value};
use std::time::Duration;

async fn setup(dir: &tempfile::TempDir) -> mozart_web_adapter::Application {
    std::fs::write(dir.path().join("config.toml"), format!("[daemon]\nrun_dir = {:?}\nsocket = \"test.sock\"\n", dir.path().to_str().unwrap())).unwrap();
    let mut cfg = WebAdapterConfig::load_from(Some(&dir.path().join("config.toml"))).unwrap();
    cfg.web.static_dir = dir.path().join("static");
    cfg.web.upload_dir = dir.path().join("uploads");
    cfg.web.allowed_origins = vec!["http://localhost:8080".into()];
    std::fs::create_dir_all(&cfg.web.static_dir).unwrap();
    std::fs::write(cfg.web.static_dir.join("index.html"), "page").unwrap();
    mozart_web_adapter::build(cfg, Some(dir.path().join("config.toml"))).await.unwrap()
}
fn request(method: &str, uri: &str, host: &str, body: &'static str) -> Request<Body> {
    Request::builder().method(method).uri(uri).header(header::HOST, host).body(Body::from(body)).unwrap()
}

#[tokio::test]
async fn boundary_routes_and_static() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let router = app.router;
    let denied = router.clone().oneshot(request("GET", "/api/v1/health", "attacker", "")).await.unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let cross = Request::builder().uri("/api/v1/health").header(header::HOST, "localhost:8080").header(header::ORIGIN, "http://evil:8080").body(Body::empty()).unwrap();
    assert_eq!(router.clone().oneshot(cross).await.unwrap().status(), StatusCode::FORBIDDEN);
    let unknown = router.clone().oneshot(request("GET", "/api/v1/no-such-route", "localhost:8080", "")).await.unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert_eq!(unknown.headers()[header::CACHE_CONTROL], "no-store");
    let method = router.clone().oneshot(request("POST", "/api/v1/status", "localhost:8080", "")).await.unwrap();
    assert_eq!(method.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(method.headers()[header::ALLOW], "GET");
    let bad_type = router.clone().oneshot(request("PUT", "/api/v1/mute", "localhost:8080", "{}")).await.unwrap();
    assert_eq!(bad_type.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let invalid = Request::builder().method("PUT").uri("/api/v1/mute").header(header::HOST, "localhost:8080").header(header::CONTENT_TYPE, "application/json").body(Body::from(r#"{"mute":true,"extra":1}"#)).unwrap();
    assert_eq!(router.clone().oneshot(invalid).await.unwrap().status(), StatusCode::BAD_REQUEST);
    let oversized = Request::builder().method("PUT").uri("/api/v1/mute").header(header::HOST, "localhost:8080").header(header::CONTENT_TYPE, "application/json").body(Body::from(vec![b' '; mozart_core::ctl::MAX_BODY_BYTES + 1])).unwrap();
    assert_eq!(router.clone().oneshot(oversized).await.unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);
    let dup = router.clone().oneshot(request("GET", "/api/v1/devices?all=true&all=false", "localhost:8080", "")).await.unwrap();
    assert_eq!(dup.status(), StatusCode::BAD_REQUEST);
    let bad_tail = router.clone().oneshot(request("GET", "/api/v1/events/subtitles?tail=yes", "localhost:8080", "")).await.unwrap();
    assert_eq!(bad_tail.status(), StatusCode::BAD_REQUEST);
    let ok_tail = router.clone().oneshot(request("GET", "/api/v1/events/subtitles?tail=true", "localhost:8080", "")).await.unwrap();
    assert_eq!(ok_tail.status(), StatusCode::OK);
    assert_eq!(ok_tail.headers()[header::CONTENT_TYPE], "text/event-stream");
    drop(ok_tail);
    app.streams.shutdown();
    let nav = Request::builder().uri("/some-page").header(header::HOST, "localhost:8080").header(header::ACCEPT, "text/html").body(Body::empty()).unwrap();
    let page = router.clone().oneshot(nav).await.unwrap();
    assert_eq!(&to_bytes(page.into_body(), 1024).await.unwrap()[..], b"page");
    let traversal = router.clone().oneshot(request("GET", "/%2e%2e/secret", "localhost:8080", "")).await.unwrap();
    assert_eq!(traversal.status(), StatusCode::FORBIDDEN);
    #[cfg(unix)]
    {
        std::fs::write(dir.path().join("secret"), "private").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret"), dir.path().join("static/leak")).unwrap();
        let escaped = router.oneshot(request("GET", "/leak", "localhost:8080", "")).await.unwrap();
        assert_eq!(escaped.status(), StatusCode::FORBIDDEN);
    }
}

// Each inner list is one connection, preserving the session boundary.
fn mock(dir: &tempfile::TempDir, sessions: Vec<Vec<(u16, Value)>>) -> std::thread::JoinHandle<()> {
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();
    std::thread::spawn(move || {
        for session in sessions {
            let conn = listener.accept().unwrap();
            for (command, data) in session {
                let msg = conn.recv(Some(Duration::from_secs(5))).unwrap();
                let type_ = msg.header.type_;
                assert_eq!(type_, command);
                let request: Value = serde_json::from_slice(&msg.body).unwrap();
                if command == ctl::DAEMON_FILE_FETCH { assert_eq!(request, json!({"job_id":"job"})); }
                if command == ctl::DAEMON_FILE_SUBMIT {
                    assert_eq!(request["model_id"], "voice");
                    assert!(std::path::Path::new(request["path"].as_str().unwrap()).is_file());
                }
                let reply = serde_json::to_vec(&json!({"status":"ok", "code":"Ok", "reason":"", "data":data})).unwrap();
                conn.send(command, msg.header.request_id, &reply).unwrap();
            }
            assert!(conn.recv(Some(Duration::from_secs(5))).is_err(), "unexpected extra request on session");
        }
    })
}

fn web_request(method: &str, uri: &str, content_type: &str, body: Vec<u8>) -> Request<Body> {
    Request::builder().method(method).uri(uri).header(header::HOST, "localhost:8080")
        .header(header::CONTENT_TYPE, content_type).body(Body::from(body)).unwrap()
}

fn multipart(size: usize, duplicate: bool) -> Vec<u8> {
    let mut body = b"--test-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n".to_vec();
    body.resize(body.len() + size, b'a');
    body.extend_from_slice(b"\r\n--test-boundary\r\nContent-Disposition: form-data; name=\"model_id\"\r\n\r\nvoice\r\n");
    if duplicate { body.extend_from_slice(b"--test-boundary\r\nContent-Disposition: form-data; name=\"model_id\"\r\n\r\nother\r\n"); }
    body.extend_from_slice(b"--test-boundary--\r\n");
    body
}

#[tokio::test]
async fn multipart_uses_daemon_limit_not_axum_limit() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let size = 2 * 1024 * 1024 + 1024;
    let status = |limit| (ctl::DAEMON_GET_STATUS, json!({"file_limits":{"max_upload_bytes":limit}}));
    let server = mock(&dir, vec![vec![status(size - 1)], vec![status(size)],
        vec![(ctl::DAEMON_FILE_SUBMIT, json!({"job_id":"job","state":"queued","queue_position":1}))], vec![status(size)]]);
    let send = |data| web_request("POST", "/api/v1/files", "multipart/form-data; boundary=test-boundary", data);
    let rejected = app.router.clone().oneshot(send(multipart(size, false))).await.unwrap();
    assert_eq!(rejected.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let accepted = app.router.clone().oneshot(send(multipart(size, false))).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    assert_eq!(accepted.headers()[header::LOCATION], "/api/v1/files/job");
    let duplicate = app.router.clone().oneshot(send(multipart(1, true))).await.unwrap();
    assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST);
    server.join().unwrap();
}

#[tokio::test]
async fn download_requires_capability_and_streams_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let path = dir.path().join("result.wav");
    std::fs::write(&path, b"RIFFtestWAVE").unwrap();
    let cap = || (ctl::DAEMON_GET_STATUS, json!({"api_capabilities":["file_fetch_safe_errors_v1"]}));
    let fetch = |p: &std::path::Path| (ctl::DAEMON_FILE_FETCH, json!({"output_path":p,"name":"声音.wav"}));
    let missing = dir.path().join("missing.wav");
    let fifo = dir.path().join("fifo");
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    let server = mock(&dir, vec![vec![(ctl::DAEMON_GET_STATUS, json!({}))], vec![cap(), fetch(&path)], vec![cap(), fetch(&missing)], vec![cap(), fetch(&fifo)]]);
    let get = || request("GET", "/api/v1/files/job/result", "localhost:8080", "");
    assert_eq!(app.router.clone().oneshot(get()).await.unwrap().status(), StatusCode::NOT_IMPLEMENTED);
    let response = app.router.clone().oneshot(get()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "audio/wav");
    assert_eq!(response.headers()[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''%E5%A3%B0%E9%9F%B3%2Ewav");
    assert_eq!(&to_bytes(response.into_body(), 1024).await.unwrap()[..], b"RIFFtestWAVE");
    for _ in 0..2 {
        let response = tokio::time::timeout(Duration::from_secs(2), app.router.clone().oneshot(get())).await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains(dir.path().to_str().unwrap()));
    }
    for query in ["output=x", "path=x"] {
        let response = app.router.clone().oneshot(request("GET", &format!("/api/v1/files/job/result?{query}"), "localhost:8080", "")).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    server.join().unwrap();
}

#[tokio::test]
async fn model_preset_and_output_mode_routes_relay_and_validate() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();
    let server = std::thread::spawn(move || {
        let cases = [
            (ctl::DAEMON_MODEL_USE, json!({"model_id":"voice-a"}), json!({"status":"ok","code":"Ok","reason":"","data":{"model_id":"voice-a","previous_model_id":"old"}})),
            (ctl::DAEMON_OUTPUT_MODE_SET, json!({"mode":"broadcast"}), json!({"status":"ok","code":"Ok","reason":"","data":{"requested":"broadcast","applied":null,"phase":"closing_speech","last_error":null}})),
            (ctl::DAEMON_SPEECH_CLEAR, json!({}), json!({"status":"ok","code":"Ok","reason":"","data":{"speech_enabled":true,"queue_cleared":2,"cutoff_ns":123}})),
            (ctl::DAEMON_PRESET_LIST, json!({}), json!({"status":"ok","code":"Ok","reason":"","data":{"model_id":"voice-a","preset":"default","dirty":true}})),
            (ctl::DAEMON_PRESET_SAVE, json!({}), json!({"status":"ok","code":"Ok","reason":"","data":{"saved":42}})),
            (ctl::DAEMON_PRESET_USE, json!({}), json!({"status":"error","code":"Busy","reason":"provider busy","data":null})),
        ];
        for (command, expected, reply) in cases {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
            let type_ = msg.header.type_;
            assert_eq!(type_, command);
            assert_eq!(serde_json::from_slice::<Value>(&msg.body).unwrap(), expected);
            conn.send(command, msg.header.request_id, &serde_json::to_vec(&reply).unwrap()).unwrap();
        }
    });
    let cases = [
        ("PUT", "/api/v1/model", r#"{"model_id":"voice-a"}"#, StatusCode::OK, json!({"status":"ok","code":"Ok","reason":"","data":{"model_id":"voice-a","previous_model_id":"old"}})),
        ("PUT", "/api/v1/mode", r#"{"mode":"broadcast"}"#, StatusCode::OK, json!({"status":"ok","code":"Ok","reason":"","data":{"requested":"broadcast","applied":null,"phase":"closing_speech","last_error":null}})),
        ("POST", "/api/v1/speech/clear", "{}", StatusCode::OK, json!({"status":"ok","code":"Ok","reason":"","data":{"speech_enabled":true,"queue_cleared":2,"cutoff_ns":123}})),
        ("GET", "/api/v1/preset", "", StatusCode::OK, json!({"status":"ok","code":"Ok","reason":"","data":{"model_id":"voice-a","preset":"default","dirty":true}})),
        ("POST", "/api/v1/preset/save", "{}", StatusCode::OK, json!({"status":"ok","code":"Ok","reason":"","data":{"saved":42}})),
        ("POST", "/api/v1/preset/use", "{}", StatusCode::CONFLICT, json!({"status":"error","code":"Busy","reason":"provider busy","data":null})),
    ];
    for (method, path, body, status, expected) in cases {
        let response = app.router.clone().oneshot(web_request(method, path, "application/json", body.as_bytes().to_vec())).await.unwrap();
        assert_eq!(response.status(), status, "{path}");
        let actual: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(actual, expected);
    }
    server.join().unwrap();
    for (method, path, body, status) in [
        ("POST", "/api/v1/model", "{}", StatusCode::METHOD_NOT_ALLOWED),
        ("GET", "/api/v1/mode", "", StatusCode::METHOD_NOT_ALLOWED),
        ("PUT", "/api/v1/mode", r#"{"mode":"file"}"#, StatusCode::BAD_REQUEST),
        ("GET", "/api/v1/speech/clear", "", StatusCode::METHOD_NOT_ALLOWED),
        ("POST", "/api/v1/speech/clear", r#"{"extra":1}"#, StatusCode::BAD_REQUEST),
        ("PUT", "/api/v1/preset", "{}", StatusCode::METHOD_NOT_ALLOWED),
        ("GET", "/api/v1/preset/save", "", StatusCode::METHOD_NOT_ALLOWED),
        ("PUT", "/api/v1/preset/use", "{}", StatusCode::METHOD_NOT_ALLOWED),
        ("PUT", "/api/v1/model", "[]", StatusCode::BAD_REQUEST),
        ("PUT", "/api/v1/model", r#"{"model_id":1}"#, StatusCode::BAD_REQUEST),
        ("PUT", "/api/v1/model", r#"{"model_id":"a","extra":1}"#, StatusCode::BAD_REQUEST),
        ("POST", "/api/v1/preset/save", "[]", StatusCode::BAD_REQUEST),
        ("POST", "/api/v1/preset/use", r#"{"extra":1}"#, StatusCode::BAD_REQUEST),
        ("GET", "/api/v1/preset?extra=1", "", StatusCode::BAD_REQUEST),
    ] {
        let response = app.router.clone().oneshot(web_request(method, path, "application/json", body.as_bytes().to_vec())).await.unwrap();
        assert_eq!(response.status(), status, "{method} {path} {body}");
    }
}

#[tokio::test]
async fn model_and_preset_writes_are_not_retried_after_disconnect() {
    use std::os::fd::AsRawFd;
    for (method, path, body, command, expected) in [
        ("PUT", "/api/v1/model", r#"{"model_id":"voice"}"#, ctl::DAEMON_MODEL_USE, json!({"model_id":"voice"})),
        ("POST", "/api/v1/preset/save", "{}", ctl::DAEMON_PRESET_SAVE, json!({})),
        ("POST", "/api/v1/preset/use", "{}", ctl::DAEMON_PRESET_USE, json!({})),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let app = setup(&dir).await;
        let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
        listener.listen(8).unwrap();
        let server = std::thread::spawn(move || {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
            let type_ = msg.header.type_;
            assert_eq!(type_, command);
            assert_eq!(serde_json::from_slice::<Value>(&msg.body).unwrap(), expected);
            drop(conn);
            let mut fd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 500) }, 0, "unexpected retry connection");
        });
        let response = app.router.clone().oneshot(web_request(method, path, "application/json", body.as_bytes().to_vec())).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("执行结果未知"));
        server.join().unwrap();
    }
}

#[tokio::test]
async fn system_up_and_down_relay_to_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let server = mock(&dir, vec![
        vec![(ctl::DAEMON_SERVICES_START, json!({"state":"running"}))],
        vec![(ctl::DAEMON_SERVICES_STOP, json!({"state":"stopped"}))],
    ]);
    for (path, expected) in [
        ("/api/v1/system/up", json!({"status":"ok","code":"Ok","reason":"","data":{"state":"running"}})),
        ("/api/v1/system/down", json!({"status":"ok","code":"Ok","reason":"","data":{"state":"stopped"}})),
    ] {
        let response = app.router.clone().oneshot(web_request("POST", path, "application/json", b"{}".to_vec())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let actual: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(actual, expected);
    }
    server.join().unwrap();
    for (method, path, body, status) in [
        ("GET", "/api/v1/system/up", "", StatusCode::METHOD_NOT_ALLOWED),
        ("GET", "/api/v1/system/down", "", StatusCode::METHOD_NOT_ALLOWED),
        ("POST", "/api/v1/system/up", r#"{"extra":1}"#, StatusCode::BAD_REQUEST),
        ("POST", "/api/v1/system/down", "[]", StatusCode::BAD_REQUEST),
    ] {
        let response = app.router.clone().oneshot(web_request(method, path, "application/json", body.as_bytes().to_vec())).await.unwrap();
        assert_eq!(response.status(), status, "{method} {path} {body}");
    }
}

#[tokio::test]
async fn capture_mixer_relays_to_daemon_and_checks_method() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let mixer_data = json!({"supported":true,"card_name":"Audio","volume_percent":60,"agc_supported":false});
    let server = mock(&dir, vec![vec![(ctl::DAEMON_MIC_MIXER_SET, mixer_data.clone())]]);
    let ok_resp = app.router.clone().oneshot(web_request(
        "PUT",
        "/api/v1/devices/capture-mixer",
        "application/json",
        br#"{"volume_percent":60}"#.to_vec(),
    )).await.unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let actual: Value = serde_json::from_slice(&to_bytes(ok_resp.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(actual, json!({"status":"ok","code":"Ok","reason":"","data":mixer_data}));
    server.join().unwrap();

    for (method, body, status) in [
        ("GET", "", StatusCode::METHOD_NOT_ALLOWED),
        ("PUT", r#"{"volume_percent":60,"extra":1}"#, StatusCode::BAD_REQUEST),
    ] {
        let resp = app.router.clone().oneshot(web_request(
            method,
            "/api/v1/devices/capture-mixer",
            "application/json",
            body.as_bytes().to_vec(),
        )).await.unwrap();
        assert_eq!(resp.status(), status, "{method} {body}");
    }
}

#[tokio::test]
async fn device_use_relays_and_validates_http_boundaries() {
    use std::os::fd::AsRawFd;

    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();
    let server = std::thread::spawn(move || {
        let cases = [
            (
                json!({"kind":"capture","device":"plughw:CARD=MIC,DEV=0"}),
                json!({"status":"ok","code":"Ok","reason":"","data":{"kind":"capture","device":"plughw:CARD=MIC,DEV=0","previous_device":"default"}}),
            ),
            (
                json!({"kind":"playback","device":"default"}),
                json!({"status":"ok","code":"Ok","reason":"","data":{"kind":"playback","device":"default","previous_device":"plughw:CARD=SPK,DEV=0"}}),
            ),
            (
                json!({"kind":"capture","device":"missing"}),
                json!({"status":"error","code":"InvalidArgument","reason":"device not found","data":null}),
            ),
            (
                json!({"kind":"playback","device":"default"}),
                json!({"status":"error","code":"NotReady","reason":"services stopped","data":null}),
            ),
        ];
        for (expected, reply) in cases {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
            let type_ = msg.header.type_;
            assert_eq!(type_, ctl::DAEMON_DEVICE_USE);
            assert!(serde_json::from_slice::<ctl::schema::DeviceUseRequest>(&msg.body).is_ok());
            assert_eq!(serde_json::from_slice::<Value>(&msg.body).unwrap(), expected);
            conn.send(ctl::DAEMON_DEVICE_USE, msg.header.request_id, &serde_json::to_vec(&reply).unwrap()).unwrap();
        }
    });

    for (body, status, expected) in [
        (
            r#"{"kind":"capture","device":"plughw:CARD=MIC,DEV=0"}"#,
            StatusCode::OK,
            json!({"status":"ok","code":"Ok","reason":"","data":{"kind":"capture","device":"plughw:CARD=MIC,DEV=0","previous_device":"default"}}),
        ),
        (
            r#"{"kind":"playback","device":"default"}"#,
            StatusCode::OK,
            json!({"status":"ok","code":"Ok","reason":"","data":{"kind":"playback","device":"default","previous_device":"plughw:CARD=SPK,DEV=0"}}),
        ),
        (
            r#"{"kind":"capture","device":"missing"}"#,
            StatusCode::BAD_REQUEST,
            json!({"status":"error","code":"InvalidArgument","reason":"device not found","data":null}),
        ),
        (
            r#"{"kind":"playback","device":"default"}"#,
            StatusCode::CONFLICT,
            json!({"status":"error","code":"NotReady","reason":"services stopped","data":null}),
        ),
    ] {
        let resp = app
            .router
            .clone()
            .oneshot(web_request("PUT", "/api/v1/devices/use", "application/json", body.as_bytes().to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "{body}");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        let actual: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(actual, expected);
    }
    server.join().unwrap();

    for m in ["GET", "POST", "DELETE"] {
        let resp = app
            .router
            .clone()
            .oneshot(request(m, "/api/v1/devices/use", "localhost:8080", ""))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{m}");
        assert_eq!(resp.headers()[header::ALLOW], "PUT", "{m}");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store", "{m}");
    }

    for ct in ["", "text/plain"] {
        let mut builder = Request::builder()
            .method("PUT")
            .uri("/api/v1/devices/use")
            .header(header::HOST, "localhost:8080");
        if !ct.is_empty() {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        let resp = app
            .router
            .clone()
            .oneshot(builder.body(Body::from(r#"{"kind":"capture","device":"default"}"#)).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "ct={ct}");
    }

    let query_resp = app
        .router
        .clone()
        .oneshot(web_request(
            "PUT",
            "/api/v1/devices/use?foo=1",
            "application/json",
            br#"{"kind":"capture","device":"default"}"#.to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(query_resp.status(), StatusCode::BAD_REQUEST);

    for bad_body in [
        "{}",
        r#"{"kind":"duplex","device":"default"}"#,
        r#"{"kind":"capture"}"#,
        r#"{"kind":"capture","device":"default","extra":1}"#,
        r#"{"kind":"capture","device":123}"#,
        "[]",
        "not json",
    ] {
        let resp = app
            .router
            .clone()
            .oneshot(web_request(
                "PUT",
                "/api/v1/devices/use",
                "application/json",
                bad_body.as_bytes().to_vec(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "body={bad_body}");
    }

    // Disconnect after send returns 502 with unknown-result reason and does not retry.
    let drop_dir = tempfile::tempdir().unwrap();
    let drop_app = setup(&drop_dir).await;
    let drop_listener = Seqpacket::bind(&drop_dir.path().join("test.sock")).unwrap();
    drop_listener.listen(8).unwrap();
    let drop_server = std::thread::spawn(move || {
        let conn = drop_listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let type_ = msg.header.type_;
        assert_eq!(type_, ctl::DAEMON_DEVICE_USE);
        drop(conn);
        let mut fd = libc::pollfd { fd: drop_listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 500) }, 0, "unexpected retry connection");
    });
    let resp = drop_app
        .router
        .clone()
        .oneshot(web_request(
            "PUT",
            "/api/v1/devices/use",
            "application/json",
            br#"{"kind":"capture","device":"default"}"#.to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let bytes = to_bytes(resp.into_body(), 4096).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("执行结果未知"));
    drop_server.join().unwrap();
}

async fn setup_with_rpc_timeout(dir: &tempfile::TempDir, rpc_timeout_ms: u64) -> mozart_web_adapter::Application {
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "[daemon]\nrun_dir = {:?}\nsocket = \"test.sock\"\nrpc_timeout_ms = {rpc_timeout_ms}\n",
            dir.path().to_str().unwrap()
        ),
    )
    .unwrap();
    let mut cfg = WebAdapterConfig::load_from(Some(&dir.path().join("config.toml"))).unwrap();
    cfg.web.static_dir = dir.path().join("static");
    cfg.web.upload_dir = dir.path().join("uploads");
    cfg.web.allowed_origins = vec!["http://localhost:8080".into()];
    std::fs::create_dir_all(&cfg.web.static_dir).unwrap();
    std::fs::write(cfg.web.static_dir.join("index.html"), "page").unwrap();
    mozart_web_adapter::build(cfg, Some(dir.path().join("config.toml"))).await.unwrap()
}

fn calibrate_sample_data() -> Value {
    json!({
        "pitch_shift": 4,
        "index_rate": 0.5,
        "protect": 0.0,
        "rms_mix_rate": 0.0,
        "diagnostics": {
            "user_median_f0_hz": 185.07,
            "target_f0_hz": 228.0,
            "voiced_frames": 158,
            "voiced_duration_s": 1.58,
            "input_peak_dbfs": -2.39,
            "noise_floor_dbfs": -49.59,
            "snr_db": 26.33,
            "has_index": true
        }
    })
}

#[tokio::test]
async fn rvc_calibrate_relays_success_and_validates_http_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let payload = calibrate_sample_data();
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();
    let expected_data = payload.clone();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(5))).unwrap();
            let type_ = msg.header.type_;
            assert_eq!(type_, ctl::DAEMON_RVC_CALIBRATE);
            assert!(
                serde_json::from_slice::<ctl::schema::RvcCalibrateRequest>(&msg.body).is_ok(),
                "request body must deserialize as RvcCalibrateRequest"
            );
            assert_eq!(serde_json::from_slice::<Value>(&msg.body).unwrap(), json!({}));
            let reply = serde_json::to_vec(&json!({
                "status": "ok",
                "code": "Ok",
                "reason": "",
                "data": expected_data,
            }))
            .unwrap();
            conn.send(ctl::DAEMON_RVC_CALIBRATE, msg.header.request_id, &reply).unwrap();
        }
    });

    for valid_body in [b"{}".as_slice(), b" { } ".as_slice()] {
        let resp = app
            .router
            .clone()
            .oneshot(web_request("POST", "/api/v1/rvc/calibrate", "application/json", valid_body.to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
        let actual: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(actual, json!({"status": "ok", "code": "Ok", "reason": "", "data": payload}));
        let parsed: ctl::schema::RvcCalibrateData = serde_json::from_value(actual["data"].clone()).unwrap();
        assert_eq!(parsed.pitch_shift, 4);
        assert_eq!(parsed.diagnostics.voiced_frames, 158);
        assert!(parsed.diagnostics.has_index);
    }
    server.join().unwrap();

    for m in ["GET", "PUT", "DELETE"] {
        let resp = app
            .router
            .clone()
            .oneshot(request(m, "/api/v1/rvc/calibrate", "localhost:8080", ""))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{m}");
        assert_eq!(resp.headers()[header::ALLOW], "POST", "{m}");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store", "{m}");
        let body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["code"], "MethodNotAllowed");
        assert!(body["data"].is_null());
    }

    for ct in ["", "text/plain"] {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/v1/rvc/calibrate")
            .header(header::HOST, "localhost:8080");
        if !ct.is_empty() {
            builder = builder.header(header::CONTENT_TYPE, ct);
        }
        let resp = app.router.clone().oneshot(builder.body(Body::from("{}")).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "ct={ct}");
        let body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["code"], "UnsupportedMediaType");
        assert!(body["data"].is_null());
    }

    let oversized = app
        .router
        .clone()
        .oneshot(web_request(
            "POST",
            "/api/v1/rvc/calibrate",
            "application/json",
            vec![b' '; ctl::MAX_BODY_BYTES + 1],
        ))
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let oversized_body: Value = serde_json::from_slice(&to_bytes(oversized.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(oversized_body["code"], "PayloadTooLarge");
    assert!(oversized_body["data"].is_null());

    let query_resp = app
        .router
        .clone()
        .oneshot(web_request("POST", "/api/v1/rvc/calibrate?foo=1", "application/json", b"{}".to_vec()))
        .await
        .unwrap();
    assert_eq!(query_resp.status(), StatusCode::BAD_REQUEST);
    let query_body: Value = serde_json::from_slice(&to_bytes(query_resp.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(query_body["code"], "BadRequest");
    assert!(query_body["data"].is_null());

    for invalid_payload in [
        r#"{"extra":1}"#,
        r#"{"pitch_shift":0}"#,
        "[]",
        "null",
        "true",
        "123",
        r#""{}""#,
        "",
        "not json",
    ] {
        let resp = app
            .router
            .clone()
            .oneshot(web_request(
                "POST",
                "/api/v1/rvc/calibrate",
                "application/json",
                invalid_payload.as_bytes().to_vec(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "payload={invalid_payload}");
        let body: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["status"], "error");
        assert_eq!(body["code"], "BadRequest");
        assert!(body["data"].is_null());
    }
}

#[tokio::test]
async fn rvc_calibrate_maps_daemon_and_transport_errors_without_retry() {
    use std::os::fd::AsRawFd;

    // 1. Daemon error mappings (400 / 409 / 500) + verbatim envelope with data: null
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();
    let error_cases = vec![
        ("InvalidArgument", "voiced_frames=12 < 50; snr_db=6.2", StatusCode::BAD_REQUEST),
        ("NotLoaded", "model not loaded", StatusCode::CONFLICT),
        ("NotReady", "sculptor.json missing", StatusCode::CONFLICT),
        ("Busy", "file job active", StatusCode::CONFLICT),
        ("InferenceFailed", "calibration failed", StatusCode::INTERNAL_SERVER_ERROR),
        ("Internal", "mute restore failed", StatusCode::INTERNAL_SERVER_ERROR),
    ];
    let server_cases: Vec<(String, String)> = error_cases
        .iter()
        .map(|(code, reason, _)| ((*code).to_string(), (*reason).to_string()))
        .collect();
    let server = std::thread::spawn(move || {
        for (code, reason) in server_cases {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(5))).unwrap();
            let type_ = msg.header.type_;
            assert_eq!(type_, ctl::DAEMON_RVC_CALIBRATE);
            let reply = serde_json::to_vec(&json!({
                "status": "error",
                "code": code,
                "reason": reason,
                "data": null,
            }))
            .unwrap();
            conn.send(ctl::DAEMON_RVC_CALIBRATE, msg.header.request_id, &reply).unwrap();
        }
    });
    for (code, reason, expected_status) in error_cases {
        let resp = app
            .router
            .clone()
            .oneshot(web_request("POST", "/api/v1/rvc/calibrate", "application/json", b"{}".to_vec()))
            .await
            .unwrap();
        assert_eq!(resp.status(), expected_status, "{code}");
        let actual: Value = serde_json::from_slice(&to_bytes(resp.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(actual, json!({"status": "error", "code": code, "reason": reason, "data": null}));
    }
    server.join().unwrap();

    // 2. 503 UpstreamUnavailable when daemon socket does not exist
    let missing_dir = tempfile::tempdir().unwrap();
    let missing_app = setup(&missing_dir).await;
    let resp_503 = missing_app
        .router
        .clone()
        .oneshot(web_request("POST", "/api/v1/rvc/calibrate", "application/json", b"{}".to_vec()))
        .await
        .unwrap();
    assert_eq!(resp_503.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body_503: Value = serde_json::from_slice(&to_bytes(resp_503.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body_503["code"], "UpstreamUnavailable");
    assert!(body_503["data"].is_null());

    // 3. 502 BadGateway on peer disconnect after send + zero retry
    let drop_dir = tempfile::tempdir().unwrap();
    let drop_app = setup(&drop_dir).await;
    let drop_listener = Seqpacket::bind(&drop_dir.path().join("test.sock")).unwrap();
    drop_listener.listen(8).unwrap();
    let drop_server = std::thread::spawn(move || {
        let conn = drop_listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(5))).unwrap();
        let type_ = msg.header.type_;
        assert_eq!(type_, ctl::DAEMON_RVC_CALIBRATE);
        drop(conn);
        let mut fd = libc::pollfd { fd: drop_listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 500) }, 0, "unexpected retry after disconnect");
    });
    let resp_502 = drop_app
        .router
        .clone()
        .oneshot(web_request("POST", "/api/v1/rvc/calibrate", "application/json", b"{}".to_vec()))
        .await
        .unwrap();
    assert_eq!(resp_502.status(), StatusCode::BAD_GATEWAY);
    let body_502: Value = serde_json::from_slice(&to_bytes(resp_502.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body_502["code"], "BadGateway");
    assert!(body_502["reason"].as_str().unwrap().contains("执行结果未知"));
    assert!(body_502["data"].is_null());
    drop_server.join().unwrap();
}

#[tokio::test]
async fn rvc_calibrate_inherits_extended_timeout_and_maps_504() {
    use std::os::fd::AsRawFd;

    // Even with rpc_timeout_ms = 1000, DAEMON_RVC_CALIBRATE gets >= 20_000 ms budget.
    let dir = tempfile::tempdir().unwrap();
    let app = setup_with_rpc_timeout(&dir, 1000).await;
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let sample = calibrate_sample_data();
    let server = std::thread::spawn(move || {
        // Subcase A: 1500 ms delay (> 1000 ms rpc_timeout_ms) still succeeds.
        let conn_a = listener.accept().unwrap();
        let msg_a = conn_a.recv(Some(Duration::from_secs(5))).unwrap();
        let type_a = msg_a.header.type_;
        assert_eq!(type_a, ctl::DAEMON_RVC_CALIBRATE);
        std::thread::sleep(Duration::from_millis(1500));
        let reply = serde_json::to_vec(&json!({
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": sample,
        }))
        .unwrap();
        conn_a.send(ctl::DAEMON_RVC_CALIBRATE, msg_a.header.request_id, &reply).unwrap();

        // Subcase B: stalling triggers 504 GatewayTimeout at >= 20 s with zero retry.
        let conn_b = listener.accept().unwrap();
        let msg_b = conn_b.recv(Some(Duration::from_secs(5))).unwrap();
        let type_b = msg_b.header.type_;
        assert_eq!(type_b, ctl::DAEMON_RVC_CALIBRATE);
        let _ = rx.recv_timeout(Duration::from_secs(25));
        let mut fd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 300) }, 0, "unexpected retry after 504 timeout");
        drop(conn_b);
    });

    let ok_resp = app
        .router
        .clone()
        .oneshot(web_request("POST", "/api/v1/rvc/calibrate", "application/json", b"{}".to_vec()))
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);

    let start = std::time::Instant::now();
    let timeout_resp = app
        .router
        .clone()
        .oneshot(web_request("POST", "/api/v1/rvc/calibrate", "application/json", b"{}".to_vec()))
        .await
        .unwrap();
    let elapsed = start.elapsed();
    let _ = tx.send(());
    assert_eq!(timeout_resp.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        elapsed >= Duration::from_millis(19_500),
        "expected >= 20 s calibrate timeout budget, elapsed={elapsed:?}"
    );
    let body_504: Value = serde_json::from_slice(&to_bytes(timeout_resp.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body_504["code"], "GatewayTimeout");
    assert!(body_504["reason"].as_str().unwrap().contains("执行结果未知"));
    assert!(body_504["data"].is_null());
    server.join().unwrap();
}
