use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
};
use http_body_util::BodyExt;
use mozart_core::{
    config::WebAdapterConfig,
    ctl::{self, schema, Seqpacket},
    model_meta::{VoiceHint, MODEL_AVATAR_MAX_BYTES},
};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};
use tower::ServiceExt;

async fn setup(dir: &tempfile::TempDir) -> mozart_web_adapter::Application {
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "[daemon]\nrun_dir = {:?}\nsocket = \"test.sock\"\n",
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
    mozart_web_adapter::build(cfg, Some(dir.path().join("config.toml")))
        .await
        .unwrap()
}

fn req_empty(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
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

fn req_multipart(method: &str, uri: &str, parts: &[(&str, Option<&str>, &[u8])]) -> Request<Body> {
    let mut body = Vec::new();
    for (name, filename, data) in parts {
        body.extend_from_slice(
            format!(
                "--test-boundary\r\nContent-Disposition: form-data; name=\"{name}\"{}\r\n\r\n",
                filename
                    .map(|f| format!("; filename=\"{f}\""))
                    .unwrap_or_default()
            )
            .as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--test-boundary--\r\n");
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost:8080")
        .header(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=test-boundary",
        )
        .body(Body::from(body))
        .unwrap()
}

fn ok_envelope(data: Value) -> Value {
    json!({"status": "ok", "code": "Ok", "reason": "", "data": data})
}

fn err_envelope(code: &str, reason: &str) -> Value {
    json!({"status": "error", "code": code, "reason": reason, "data": null})
}

#[tokio::test]
async fn model_meta_get_and_put_preserve_omit_vs_clear_and_reject_unknown_fields() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();

    let server = std::thread::spawn(move || {
        // 1. GET /models/frieren/meta
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let type_ = msg.header.type_;
        assert_eq!(type_, ctl::DAEMON_MODEL_META_GET);
        assert_eq!(
            serde_json::from_slice::<Value>(&msg.body).unwrap(),
            json!({"model_id": "frieren"})
        );
        let reply = ok_envelope(json!({
            "model_id": "frieren",
            "meta": {"version": 1, "display_name": "芙莉莲", "tags": ["动漫"]}
        }));
        conn.send(
            ctl::DAEMON_MODEL_META_GET,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // 2. PUT partial update: only display_name set; other fields must be omitted.
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let type_ = msg.header.type_;
        assert_eq!(type_, ctl::DAEMON_MODEL_META_SET);
        let raw: Value = serde_json::from_slice(&msg.body).unwrap();
        assert_eq!(raw["model_id"], "frieren");
        assert_eq!(raw["display_name"], "新名字");
        assert!(raw.get("tags").is_none(), "omitted tags must stay absent: {raw}");
        assert!(raw.get("note").is_none(), "omitted note must stay absent: {raw}");
        assert!(raw.get("voice_hint").is_none(), "omitted voice_hint must stay absent: {raw}");
        assert!(raw.get("source").is_none(), "omitted source must stay absent: {raw}");
        let parsed: schema::ModelMetaSetRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(parsed.display_name.as_deref(), Some("新名字"));
        assert_eq!(parsed.tags, None);
        assert_eq!(parsed.voice_hint, None);
        let reply = ok_envelope(json!({
            "model_id": "frieren",
            "meta": {"version": 1, "display_name": "新名字", "tags": ["动漫"]}
        }));
        conn.send(
            ctl::DAEMON_MODEL_META_SET,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // 3. PUT clear semantics: null/empty clears while omitted source stays untouched.
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let type_ = msg.header.type_;
        assert_eq!(type_, ctl::DAEMON_MODEL_META_SET);
        let raw: Value = serde_json::from_slice(&msg.body).unwrap();
        assert!(raw.get("source").is_none(), "omitted source must stay absent: {raw}");
        let parsed: schema::ModelMetaSetRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(parsed.model_id, "frieren");
        assert_eq!(parsed.display_name.as_deref(), Some(""));
        assert_eq!(parsed.tags, Some(vec![]));
        assert_eq!(parsed.note.as_deref(), Some(""));
        assert_eq!(parsed.voice_hint, Some(None));
        assert_eq!(parsed.source, None);
        assert!(!parsed.clear_avatar);
        let reply = ok_envelope(json!({
            "model_id": "frieren",
            "meta": {"version": 1, "tags": [], "source": "保留来源"}
        }));
        conn.send(
            ctl::DAEMON_MODEL_META_SET,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // 4. PUT voice_hint "" also clears voice_hint to Some(None).
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let parsed: schema::ModelMetaSetRequest = serde_json::from_slice(&msg.body).unwrap();
        assert_eq!(parsed.voice_hint, Some(None));
        let reply = ok_envelope(json!({"model_id": "frieren", "meta": {"version": 1, "tags": []}}));
        conn.send(
            ctl::DAEMON_MODEL_META_SET,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
    });

    let got = app
        .router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/models/frieren/meta"))
        .await
        .unwrap();
    assert_eq!(got.status(), StatusCode::OK);
    assert_eq!(got.headers()[header::CACHE_CONTROL], "no-store");
    let got_json: Value = serde_json::from_slice(&to_bytes(got.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(got_json["data"]["meta"]["display_name"], "芙莉莲");

    let partial = app
        .router
        .clone()
        .oneshot(req_json(
            "PUT",
            "/api/v1/models/frieren/meta",
            r#"{"display_name":"新名字"}"#.as_bytes(),
        ))
        .await
        .unwrap();
    assert_eq!(partial.status(), StatusCode::OK);

    let cleared = app
        .router
        .clone()
        .oneshot(req_json(
            "PUT",
            "/api/v1/models/frieren/meta",
            br#"{"display_name":null,"tags":null,"note":"","voice_hint":null}"#,
        ))
        .await
        .unwrap();
    assert_eq!(cleared.status(), StatusCode::OK);

    let cleared_empty_hint = app
        .router
        .clone()
        .oneshot(req_json(
            "PUT",
            "/api/v1/models/frieren/meta",
            br#"{"voice_hint":""}"#,
        ))
        .await
        .unwrap();
    assert_eq!(cleared_empty_hint.status(), StatusCode::OK);

    server.join().unwrap();

    // Validation rejections (never hit daemon).
    for (body, status) in [
        (r#"{"extra":1}"#, StatusCode::BAD_REQUEST),
        (r#"{"model_id":"frieren"}"#, StatusCode::BAD_REQUEST),
        (r#"{"avatar_path":"/etc/passwd"}"#, StatusCode::BAD_REQUEST),
        (r#"{"clear_avatar":true}"#, StatusCode::BAD_REQUEST),
        (r#"{"voice_hint":"robot"}"#, StatusCode::BAD_REQUEST),
        ("[]", StatusCode::BAD_REQUEST),
    ] {
        let resp = app
            .router
            .clone()
            .oneshot(req_json("PUT", "/api/v1/models/frieren/meta", body.as_bytes()))
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "body={body}");
    }
    let bad_ct = app
        .router
        .clone()
        .oneshot(req_empty("PUT", "/api/v1/models/frieren/meta"))
        .await
        .unwrap();
    assert_eq!(bad_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn model_avatar_upload_fetch_cache_304_clear_and_security() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-body";
    let avatar_disk = dir.path().join("avatar.png");
    std::fs::write(&avatar_disk, png_bytes).unwrap();
    let missing_path = dir.path().join("vanished.png");
    let symlink_path = dir.path().join("avatar-link.png");
    std::os::unix::fs::symlink(&avatar_disk, &symlink_path).unwrap();
    let fifo_path = dir.path().join("avatar-fifo");
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    }
    let sha = "0123456789abcdef".repeat(4);

    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(16).unwrap();

    let avatar_disk_s = avatar_disk.clone();
    let missing_s = missing_path.clone();
    let symlink_s = symlink_path.clone();
    let fifo_s = fifo_path.clone();
    let sha_s = sha.clone();
    let server = std::thread::spawn(move || {
        // 1. PUT /models/frieren/avatar (normal PNG)
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let type_ = msg.header.type_;
        assert_eq!(type_, ctl::DAEMON_MODEL_META_SET);
        let req: schema::ModelMetaSetRequest = serde_json::from_slice(&msg.body).unwrap();
        assert_eq!(req.model_id, "frieren");
        assert!(!req.clear_avatar);
        let uploaded = req.avatar_path.as_deref().unwrap();
        assert_eq!(std::fs::read(uploaded).unwrap(), png_bytes);
        let reply = ok_envelope(json!({
            "model_id": "frieren",
            "meta": {
                "version": 1,
                "tags": [],
                "avatar": {"file": "avatar.png", "mime": "image/png", "sha256": sha_s}
            }
        }));
        conn.send(
            ctl::DAEMON_MODEL_META_SET,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // 2. PUT /models/frieren/avatar (exact MODEL_AVATAR_MAX_BYTES allowed)
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let req: schema::ModelMetaSetRequest = serde_json::from_slice(&msg.body).unwrap();
        assert_eq!(
            std::fs::metadata(req.avatar_path.as_deref().unwrap()).unwrap().len() as usize,
            MODEL_AVATAR_MAX_BYTES
        );
        let reply = ok_envelope(json!({"model_id": "frieren", "meta": {"version": 1, "tags": []}}));
        conn.send(
            ctl::DAEMON_MODEL_META_SET,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // 3..14: GET /models/frieren/avatar fetch responses
        let fetch_cases = vec![
            // Normal without ?v=
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/png","sha256":sha_s}),
            // Matching ?v=
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/png","sha256":sha_s}),
            // Mismatched ?v=
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/png","sha256":sha_s}),
            // If-None-Match without ?v=
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/png","sha256":sha_s}),
            // If-None-Match strong + matching ?v=
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/png","sha256":sha_s}),
            // If-None-Match weak + list + matching ?v=
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/png","sha256":sha_s}),
            // If-None-Match non-matching -> 200
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/png","sha256":sha_s}),
            // Bad MIME: text/html
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"text/html","sha256":sha_s}),
            // Bad MIME: image/svg+xml
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/svg+xml","sha256":sha_s}),
            // Bad sha256
            json!({"model_id":"frieren","avatar_path":avatar_disk_s,"mime":"image/png","sha256":"NOTHEX"}),
            // Missing file -> 409 ResultUnavailable
            json!({"model_id":"frieren","avatar_path":missing_s,"mime":"image/png","sha256":sha_s}),
            // Symlink -> 409 ResultUnavailable (O_NOFOLLOW)
            json!({"model_id":"frieren","avatar_path":symlink_s,"mime":"image/png","sha256":sha_s}),
            // FIFO -> 409 ResultUnavailable (O_NONBLOCK + !is_file)
            json!({"model_id":"frieren","avatar_path":fifo_s,"mime":"image/png","sha256":sha_s}),
        ];
        for data in fetch_cases {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
            let type_ = msg.header.type_;
            assert_eq!(type_, ctl::DAEMON_MODEL_AVATAR_FETCH);
            assert_eq!(
                serde_json::from_slice::<Value>(&msg.body).unwrap(),
                json!({"model_id": "frieren"})
            );
            let reply = ok_envelope(data);
            conn.send(
                ctl::DAEMON_MODEL_AVATAR_FETCH,
                msg.header.request_id,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        }

        // 15 & 16: DELETE /models/frieren/avatar (empty body and {} JSON body)
        for _ in 0..2 {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
            let type_ = msg.header.type_;
            assert_eq!(type_, ctl::DAEMON_MODEL_META_SET);
            let req: schema::ModelMetaSetRequest = serde_json::from_slice(&msg.body).unwrap();
            assert_eq!(req.model_id, "frieren");
            assert!(req.clear_avatar);
            assert!(req.avatar_path.is_none());
            let reply = ok_envelope(json!({"model_id": "frieren", "meta": {"version": 1, "tags": []}}));
            conn.send(
                ctl::DAEMON_MODEL_META_SET,
                msg.header.request_id,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        }
    });

    // 1. PUT normal avatar
    let put_ok = app
        .router
        .clone()
        .oneshot(req_multipart(
            "PUT",
            "/api/v1/models/frieren/avatar",
            &[("avatar", Some("face.png"), png_bytes)],
        ))
        .await
        .unwrap();
    assert_eq!(put_ok.status(), StatusCode::OK);
    // Temp upload directory must be cleaned immediately (only .lock remains).
    assert_eq!(std::fs::read_dir(dir.path().join("uploads")).unwrap().count(), 1);

    // 2. PUT exact limit allowed
    let exact = vec![b'x'; MODEL_AVATAR_MAX_BYTES];
    let put_exact = app
        .router
        .clone()
        .oneshot(req_multipart(
            "PUT",
            "/api/v1/models/frieren/avatar",
            &[("avatar", Some("exact.png"), &exact)],
        ))
        .await
        .unwrap();
    assert_eq!(put_exact.status(), StatusCode::OK);
    assert_eq!(std::fs::read_dir(dir.path().join("uploads")).unwrap().count(), 1);

    // 2b. PUT > MODEL_AVATAR_MAX_BYTES intercepted with 413 without hitting daemon
    let too_big = vec![b'x'; MODEL_AVATAR_MAX_BYTES + 1];
    let put_big = app
        .router
        .clone()
        .oneshot(req_multipart(
            "PUT",
            "/api/v1/models/frieren/avatar",
            &[("avatar", Some("big.png"), &too_big)],
        ))
        .await
        .unwrap();
    assert_eq!(put_big.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(std::fs::read_dir(dir.path().join("uploads")).unwrap().count(), 1);

    // 2c. PUT multipart rejections (never hit daemon)
    for parts in [
        vec![],
        vec![("file", Some("face.png"), png_bytes.as_slice())],
        vec![
            ("avatar", Some("a.png"), png_bytes.as_slice()),
            ("avatar", Some("b.png"), png_bytes.as_slice()),
        ],
        vec![("avatar", Some("../escape.png"), png_bytes.as_slice())],
        vec![("avatar", Some(".."), png_bytes.as_slice())],
        vec![("avatar", Some("bad\nname.png"), png_bytes.as_slice())],
        vec![("avatar", None, png_bytes.as_slice())],
    ] {
        let resp = app
            .router
            .clone()
            .oneshot(req_multipart("PUT", "/api/v1/models/frieren/avatar", &parts))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read_dir(dir.path().join("uploads")).unwrap().count(), 1);
    }
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json("PUT", "/api/v1/models/frieren/avatar", b"{}"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    let etag = format!("\"{sha}\"");

    // 3. GET without ?v=
    let r = app
        .router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/models/frieren/avatar"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(r.headers()[header::CONTENT_LENGTH], png_bytes.len().to_string().as_str());
    assert_eq!(r.headers()[header::ETAG], etag.as_str());
    assert_eq!(r.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(&to_bytes(r.into_body(), 1024).await.unwrap()[..], png_bytes);

    // 4. GET with matching ?v=<sha256>
    let r = app
        .router
        .clone()
        .oneshot(req_empty("GET", &format!("/api/v1/models/frieren/avatar?v={sha}")))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "private, max-age=31536000, immutable");
    assert_eq!(r.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(r.headers()[header::ETAG], etag.as_str());
    assert_eq!(&to_bytes(r.into_body(), 1024).await.unwrap()[..], png_bytes);

    // 5. GET with stale ?v=
    let r = app
        .router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/models/frieren/avatar?v=stale"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");

    // 6. GET If-None-Match without ?v= -> 304 + no-store
    let req_304 = Request::builder()
        .uri("/api/v1/models/frieren/avatar")
        .header(header::HOST, "localhost:8080")
        .header(header::IF_NONE_MATCH, &etag)
        .body(Body::empty())
        .unwrap();
    let r = app.router.clone().oneshot(req_304).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(r.headers()[header::ETAG], etag.as_str());
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(r.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(to_bytes(r.into_body(), 1024).await.unwrap().is_empty());

    // 7. GET If-None-Match strong + matching ?v= -> 304 + immutable
    let req_304_v = Request::builder()
        .uri(format!("/api/v1/models/frieren/avatar?v={sha}"))
        .header(header::HOST, "localhost:8080")
        .header(header::IF_NONE_MATCH, &etag)
        .body(Body::empty())
        .unwrap();
    let r = app.router.clone().oneshot(req_304_v).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(r.headers()[header::ETAG], etag.as_str());
    assert_eq!(r.headers()[header::CACHE_CONTROL], "private, max-age=31536000, immutable");
    assert!(to_bytes(r.into_body(), 1024).await.unwrap().is_empty());

    // 8. GET If-None-Match weak in list + matching ?v= -> 304 + immutable
    let req_304_weak = Request::builder()
        .uri(format!("/api/v1/models/frieren/avatar?v={sha}"))
        .header(header::HOST, "localhost:8080")
        .header(header::IF_NONE_MATCH, format!("\"other\", W/{etag}"))
        .body(Body::empty())
        .unwrap();
    let r = app.router.clone().oneshot(req_304_weak).await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "private, max-age=31536000, immutable");

    // 9. GET If-None-Match non-matching -> 200 with full body
    let req_miss = Request::builder()
        .uri(format!("/api/v1/models/frieren/avatar?v={sha}"))
        .header(header::HOST, "localhost:8080")
        .header(header::IF_NONE_MATCH, "\"different\"")
        .body(Body::empty())
        .unwrap();
    let r = app.router.clone().oneshot(req_miss).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(&to_bytes(r.into_body(), 1024).await.unwrap()[..], png_bytes);

    // 10..12. Illegal MIME / sha256 -> 502 BadGateway, no-store, no path leaked
    let dir_str = dir.path().to_str().unwrap();
    for _ in 0..3 {
        let r = app
            .router
            .clone()
            .oneshot(req_empty("GET", "/api/v1/models/frieren/avatar"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(r.into_body(), 4096).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains(dir_str));
    }

    // 13..15. Missing / symlink / FIFO -> 409 ResultUnavailable, no-store, no path leaked
    for _ in 0..3 {
        let r = tokio::time::timeout(
            Duration::from_secs(2),
            app.router
                .clone()
                .oneshot(req_empty("GET", "/api/v1/models/frieren/avatar")),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        assert_eq!(r.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(r.into_body(), 4096).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains(dir_str), "absolute path leaked in error: {text}");
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "ResultUnavailable");
    }

    // Unknown or duplicate query params on GET /avatar rejected with 400.
    for uri in [
        "/api/v1/models/frieren/avatar?foo=1",
        "/api/v1/models/frieren/avatar?v=a&v=b",
        "/api/v1/models/frieren/avatar?path=/etc/passwd",
    ] {
        assert_eq!(
            app.router
                .clone()
                .oneshot(req_empty("GET", uri))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "uri={uri}"
        );
    }

    // 16 & 17. DELETE /models/frieren/avatar (empty & {})
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_empty("DELETE", "/api/v1/models/frieren/avatar"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json("DELETE", "/api/v1/models/frieren/avatar", b"{}"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json(
                "DELETE",
                "/api/v1/models/frieren/avatar",
                br#"{"extra":1}"#,
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    server.join().unwrap();
}

#[tokio::test]
async fn model_import_submit_status_cancel_and_limits() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let limit: u64 = 1024;
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(16).unwrap();

    let server = std::thread::spawn(move || {
        // 1. GET /models/import
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let type_ = msg.header.type_;
        assert_eq!(type_, ctl::DAEMON_MODEL_IMPORT_STATUS);
        assert_eq!(serde_json::from_slice::<Value>(&msg.body).unwrap(), json!({}));
        let reply = ok_envelope(json!({
            "available": true,
            "state": "idle",
            "percent": 0,
            "max_upload_bytes": limit
        }));
        conn.send(
            ctl::DAEMON_MODEL_IMPORT_STATUS,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // 2. POST /models/import: missing model_import in GetStatus -> 501 Unsupported
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        let type_ = msg.header.type_;
        assert_eq!(type_, ctl::DAEMON_GET_STATUS);
        conn.send(
            ctl::DAEMON_GET_STATUS,
            msg.header.request_id,
            &serde_json::to_vec(&ok_envelope(json!({}))).unwrap(),
        )
        .unwrap();

        // 3. POST /models/import: arbitrary field order (text + avatar + index + file, same filename)
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        assert_eq!({ msg.header.type_ }, ctl::DAEMON_GET_STATUS);
        conn.send(
            ctl::DAEMON_GET_STATUS,
            msg.header.request_id,
            &serde_json::to_vec(&ok_envelope(json!({"model_import":{"max_upload_bytes":limit}})))
                .unwrap(),
        )
        .unwrap();
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        assert_eq!({ msg.header.type_ }, ctl::DAEMON_MODEL_IMPORT_SUBMIT);
        let req: schema::ModelImportSubmitRequest = serde_json::from_slice(&msg.body).unwrap();
        assert_eq!(req.model_id.as_deref(), Some("frieren-48k"));
        assert!(req.confirm_stop_services);
        assert_eq!(std::fs::read(&req.source_path).unwrap(), b"PTH-BYTES");
        assert_eq!(std::fs::read(req.index_path.as_deref().unwrap()).unwrap(), b"IDX-BYTES");
        assert_eq!(std::fs::read(req.avatar_path.as_deref().unwrap()).unwrap(), b"\x89PNG\r\n\x1a\nA");
        // Distinct slot dirs even when client sends identical filenames.
        assert_ne!(req.source_path, req.index_path.clone().unwrap());
        assert_ne!(req.source_path, req.avatar_path.clone().unwrap());
        let meta = req.meta.unwrap();
        assert_eq!(meta.display_name.as_deref(), Some("芙莉莲"));
        assert_eq!(meta.tags, Some(vec!["动漫".into(), "48k".into()]));
        assert_eq!(meta.note.as_deref(), Some("轻柔女声"));
        assert_eq!(meta.voice_hint, Some(Some(VoiceHint::Female)));
        assert_eq!(meta.source.as_deref(), Some("自备素材"));
        let reply = ok_envelope(json!({
            "job_id": "imp-1",
            "model_id": "frieren-48k",
            "state": "running"
        }));
        conn.send(
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // 4. POST /models/import with confirm_stop_services=false forwarded to daemon for single-point rejection
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        assert_eq!({ msg.header.type_ }, ctl::DAEMON_GET_STATUS);
        conn.send(
            ctl::DAEMON_GET_STATUS,
            msg.header.request_id,
            &serde_json::to_vec(&ok_envelope(json!({"model_import":{"max_upload_bytes":limit}})))
                .unwrap(),
        )
        .unwrap();
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        assert_eq!({ msg.header.type_ }, ctl::DAEMON_MODEL_IMPORT_SUBMIT);
        let req: schema::ModelImportSubmitRequest = serde_json::from_slice(&msg.body).unwrap();
        assert!(!req.confirm_stop_services);
        assert!(Path::new(&req.source_path).is_file());
        let reply = err_envelope("InvalidArgument", "confirm_stop_services must be true");
        conn.send(
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();

        // 5..21. Rejections during multipart receive (only GetStatus is called, never Submit)
        for _ in 0..17 {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
            assert_eq!({ msg.header.type_ }, ctl::DAEMON_GET_STATUS);
            conn.send(
                ctl::DAEMON_GET_STATUS,
                msg.header.request_id,
                &serde_json::to_vec(&ok_envelope(json!({"model_import":{"max_upload_bytes":limit}})))
                    .unwrap(),
            )
            .unwrap();
        }

        // 19 & 20. POST /models/import/cancel ({} and {"job_id":"imp-1"})
        for expected in [json!({}), json!({"job_id": "imp-1"})] {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
            assert_eq!({ msg.header.type_ }, ctl::DAEMON_MODEL_IMPORT_CANCEL);
            assert_eq!(serde_json::from_slice::<Value>(&msg.body).unwrap(), expected);
            let reply = ok_envelope(json!({"job_id": "imp-1", "state": "cancelling"}));
            conn.send(
                ctl::DAEMON_MODEL_IMPORT_CANCEL,
                msg.header.request_id,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        }
    });

    // 1. GET /models/import
    let st = app
        .router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/models/import"))
        .await
        .unwrap();
    assert_eq!(st.status(), StatusCode::OK);
    let st_json: Value = serde_json::from_slice(&to_bytes(st.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(st_json["data"]["max_upload_bytes"], limit);

    // 2. Missing model_import in GetStatus -> 501 Unsupported
    let unsup = app
        .router
        .clone()
        .oneshot(req_multipart(
            "POST",
            "/api/v1/models/import",
            &[
                ("file", Some("m.pth"), b"PTH"),
                ("confirm_stop_services", None, b"true"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(unsup.status(), StatusCode::NOT_IMPLEMENTED);

    // 3. Full multipart in arbitrary order (text -> avatar -> index -> file, identical filenames)
    let accepted = app
        .router
        .clone()
        .oneshot(req_multipart(
            "POST",
            "/api/v1/models/import",
            &[
                ("confirm_stop_services", None, b"true"),
                ("display_name", None, "芙莉莲".as_bytes()),
                ("tags", None, r#"["动漫","48k"]"#.as_bytes()),
                ("note", None, "轻柔女声".as_bytes()),
                ("voice_hint", None, b"female"),
                ("source", None, "自备素材".as_bytes()),
                ("avatar", Some("same.bin"), b"\x89PNG\r\n\x1a\nA"),
                ("index", Some("same.bin"), b"IDX-BYTES"),
                ("model_id", None, b"frieren-48k"),
                ("file", Some("same.bin"), b"PTH-BYTES"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    let body: Value = serde_json::from_slice(&to_bytes(accepted.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body["data"]["job_id"], "imp-1");
    assert_eq!(body["data"]["state"], "running");
    assert_eq!(std::fs::read_dir(dir.path().join("uploads")).unwrap().count(), 1);

    // 4. confirm_stop_services=false forwarded to daemon -> 400 & temp cleaned
    let rejected_confirm = app
        .router
        .clone()
        .oneshot(req_multipart(
            "POST",
            "/api/v1/models/import",
            &[
                ("file", Some("m.pth"), b"PTH"),
                ("confirm_stop_services", None, b"false"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(rejected_confirm.status(), StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read_dir(dir.path().join("uploads")).unwrap().count(), 1);

    // 5..21. Receive-phase size limit & validation rejections (17 cases)
    let over_limit = vec![b'a'; (limit + 1) as usize];
    let half_plus = vec![b'b'; (limit / 2 + 1) as usize];
    let exact_500 = vec![b'e'; 500];
    let small_25 = vec![b'f'; 25];
    let avatar_600 = vec![b'g'; 600];
    let over_avatar = vec![b'c'; MODEL_AVATAR_MAX_BYTES + 1];
    let over_text = vec![b'd'; ctl::MAX_BODY_BYTES + 1];
    let bad_cases: Vec<(Vec<(&str, Option<&str>, &[u8])>, StatusCode)> = vec![
        // 5. file alone > max_upload_bytes
        (
            vec![
                ("file", Some("m.pth"), &over_limit),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        // 6. file + index cumulative > max_upload_bytes
        (
            vec![
                ("index", Some("m.index"), &half_plus),
                ("file", Some("m.pth"), &half_plus),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        // 7. file + index <= limit, but file + index + avatar > limit (avatar counted in total_bytes)
        (
            vec![
                ("file", Some("m.pth"), &exact_500),
                ("index", Some("m.index"), &exact_500),
                ("avatar", Some("a.png"), &small_25),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        // 8. avatar first + file cumulative > limit
        (
            vec![
                ("avatar", Some("a.png"), &avatar_600),
                ("file", Some("m.pth"), &exact_500),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        // 9. avatar > limit when limit < MODEL_AVATAR_MAX_BYTES
        (
            vec![
                ("avatar", Some("a.png"), &over_limit),
                ("file", Some("m.pth"), b"ok"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        // 10. avatar > MODEL_AVATAR_MAX_BYTES
        (
            vec![
                ("avatar", Some("a.png"), &over_avatar),
                ("file", Some("m.pth"), b"ok"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        // 11. cumulative text fields > MAX_BODY_BYTES
        (
            vec![
                ("note", None, &over_text),
                ("file", Some("m.pth"), b"ok"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        // 12. missing file
        (
            vec![("confirm_stop_services", None, b"true")],
            StatusCode::BAD_REQUEST,
        ),
        // 13. missing confirm_stop_services
        (
            vec![("file", Some("m.pth"), b"ok")],
            StatusCode::BAD_REQUEST,
        ),
        // 14. non-boolean confirm_stop_services
        (
            vec![
                ("file", Some("m.pth"), b"ok"),
                ("confirm_stop_services", None, b"yes"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        // 15. tags invalid JSON
        (
            vec![
                ("file", Some("m.pth"), b"ok"),
                ("tags", None, b"not-json"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        // 16. tags non-string array
        (
            vec![
                ("file", Some("m.pth"), b"ok"),
                ("tags", None, b"[1,2]"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        // 17. invalid voice_hint
        (
            vec![
                ("file", Some("m.pth"), b"ok"),
                ("voice_hint", None, b"robot"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        // 18. duplicate field
        (
            vec![
                ("file", Some("m.pth"), b"ok"),
                ("model_id", None, b"a"),
                ("model_id", None, b"b"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        // 19. unknown field
        (
            vec![
                ("file", Some("m.pth"), b"ok"),
                ("unexpected", None, b"1"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        // 20. bad filename traversal
        (
            vec![
                ("file", Some("../evil.pth"), b"ok"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        // 21. bad index filename
        (
            vec![
                ("file", Some("m.pth"), b"ok"),
                ("index", Some("sub/a.index"), b"ok"),
                ("confirm_stop_services", None, b"true"),
            ],
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (idx, (parts, expected)) in bad_cases.into_iter().enumerate() {
        let resp = app
            .router
            .clone()
            .oneshot(req_multipart("POST", "/api/v1/models/import", &parts))
            .await
            .unwrap();
        assert_eq!(resp.status(), expected, "bad_case #{idx}");
        assert_eq!(
            std::fs::read_dir(dir.path().join("uploads")).unwrap().count(),
            1,
            "temp dir leaked in bad_case #{idx}"
        );
    }

    // Non-multipart POST /models/import returns 415 UnsupportedMediaType before touching daemon.
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json("POST", "/api/v1/models/import", b"{}"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(std::fs::read_dir(dir.path().join("uploads")).unwrap().count(), 1);

    // 19 & 20. POST /models/import/cancel
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json("POST", "/api/v1/models/import/cancel", b"{}"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/models/import/cancel",
                br#"{"job_id":"imp-1"}"#,
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/v1/models/import/cancel",
                br#"{"extra":1}"#,
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    server.join().unwrap();
}

#[tokio::test]
async fn model_remove_reload_and_method_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();

    let server = std::thread::spawn(move || {
        // 1 & 2. DELETE /models/idle-voice (empty body and {} JSON body)
        for _ in 0..2 {
            let conn = listener.accept().unwrap();
            let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
            assert_eq!({ msg.header.type_ }, ctl::DAEMON_MODEL_REMOVE);
            assert_eq!(
                serde_json::from_slice::<Value>(&msg.body).unwrap(),
                json!({"model_id": "idle-voice"})
            );
            let reply = ok_envelope(json!({"model_id": "idle-voice", "deleted_files": true}));
            conn.send(
                ctl::DAEMON_MODEL_REMOVE,
                msg.header.request_id,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
        }
        // 3. POST /models/reload
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        assert_eq!({ msg.header.type_ }, ctl::DAEMON_MODEL_RELOAD);
        assert_eq!(serde_json::from_slice::<Value>(&msg.body).unwrap(), json!({}));
        let reply = ok_envelope(json!({"count": 3}));
        conn.send(
            ctl::DAEMON_MODEL_RELOAD,
            msg.header.request_id,
            &serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
    });

    // DELETE with empty body & with {} JSON body
    let del1 = app
        .router
        .clone()
        .oneshot(req_empty("DELETE", "/api/v1/models/idle-voice"))
        .await
        .unwrap();
    assert_eq!(del1.status(), StatusCode::OK);
    let del2 = app
        .router
        .clone()
        .oneshot(req_json("DELETE", "/api/v1/models/idle-voice", b"{}"))
        .await
        .unwrap();
    assert_eq!(del2.status(), StatusCode::OK);

    // POST /models/reload
    let rel = app
        .router
        .clone()
        .oneshot(req_json("POST", "/api/v1/models/reload", b"{}"))
        .await
        .unwrap();
    assert_eq!(rel.status(), StatusCode::OK);
    let rel_json: Value = serde_json::from_slice(&to_bytes(rel.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(rel_json["data"]["count"], 3);

    server.join().unwrap();

    // 405 Method Not Allowed with exact Allow headers (crucial: DELETE /models/import & /models/reload must NOT hit DELETE /models/{id}!)
    for (method, uri, expected_allow) in [
        ("DELETE", "/api/v1/models/import", "GET, POST"),
        ("PUT", "/api/v1/models/import", "GET, POST"),
        ("DELETE", "/api/v1/models/reload", "POST"),
        ("GET", "/api/v1/models/reload", "POST"),
        ("GET", "/api/v1/models/idle-voice", "DELETE"),
        ("POST", "/api/v1/models/idle-voice", "DELETE"),
        ("GET", "/api/v1/models/import/cancel", "POST"),
        ("POST", "/api/v1/models/idle-voice/meta", "GET, PUT"),
        ("DELETE", "/api/v1/models/idle-voice/meta", "GET, PUT"),
        ("POST", "/api/v1/models/idle-voice/avatar", "GET, PUT, DELETE"),
        ("POST", "/api/v1/models", "GET"),
    ] {
        let resp = app
            .router
            .clone()
            .oneshot(req_empty(method, uri))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
        assert_eq!(resp.headers()[header::ALLOW], expected_allow, "{method} {uri}");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    }

    // 404 Not Found for unknown subroutes (never fall back to Vue SPA)
    for uri in [
        "/api/v1/models/idle-voice/cancel",
        "/api/v1/models/idle-voice/unknown",
        "/api/v1/models/import/extra",
    ] {
        let resp = app
            .router
            .clone()
            .oneshot(req_empty("GET", uri))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
    }

    // Invalid body rejections on DELETE /models/{id} and POST /models/reload
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json("DELETE", "/api/v1/models/idle-voice", br#"{"extra":1}"#))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_json("POST", "/api/v1/models/reload", br#"{"extra":1}"#))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Same-origin / CSRF guard applies to new write endpoints
    let cross_site = Request::builder()
        .method("DELETE")
        .uri("/api/v1/models/idle-voice")
        .header(header::HOST, "localhost:8080")
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.router.clone().oneshot(cross_site).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn model_import_http_and_sse_sanitize_unavailable_reason() {
    let dir = tempfile::tempdir().unwrap();
    let app = setup(&dir).await;
    let listener = Seqpacket::bind(&dir.path().join("test.sock")).unwrap();
    listener.listen(8).unwrap();

    let secret_reason = "python_bin missing at /opt/secret-venv/bin/python and trtexec not found";
    let import_status_payload = json!({
        "available": false,
        "unavailable_reason": secret_reason,
        "state": "idle",
        "percent": 0,
        "max_upload_bytes": 1024
    });
    let full_status_payload = json!({
        "daemon": {"poll_interval_ms": 60000},
        "model_import": import_status_payload
    });

    let server = std::thread::spawn(move || {
        // 1. GET /api/v1/status
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        assert_eq!({ msg.header.type_ }, ctl::DAEMON_GET_STATUS);
        conn.send(
            ctl::DAEMON_GET_STATUS,
            msg.header.request_id,
            &serde_json::to_vec(&ok_envelope(full_status_payload.clone())).unwrap(),
        )
        .unwrap();

        // 2. GET /api/v1/models/import
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        assert_eq!({ msg.header.type_ }, ctl::DAEMON_MODEL_IMPORT_STATUS);
        conn.send(
            ctl::DAEMON_MODEL_IMPORT_STATUS,
            msg.header.request_id,
            &serde_json::to_vec(&ok_envelope(import_status_payload)).unwrap(),
        )
        .unwrap();

        // 3. GET /api/v1/events/status (SSE)
        let conn = listener.accept().unwrap();
        let msg = conn.recv(Some(Duration::from_secs(2))).unwrap();
        assert_eq!({ msg.header.type_ }, ctl::DAEMON_GET_STATUS);
        conn.send(
            ctl::DAEMON_GET_STATUS,
            msg.header.request_id,
            &serde_json::to_vec(&ok_envelope(full_status_payload)).unwrap(),
        )
        .unwrap();
    });

    // 1. GET /api/v1/status
    let status_resp = app
        .router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/status"))
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_bytes = to_bytes(status_resp.into_body(), 8192).await.unwrap();
    let status_text = String::from_utf8_lossy(&status_bytes);
    assert!(!status_text.contains("/opt/secret-venv"), "{status_text}");
    assert!(!status_text.contains("python_bin"), "{status_text}");
    let status_json: Value = serde_json::from_slice(&status_bytes).unwrap();
    assert_eq!(status_json["data"]["model_import"]["available"], false);
    assert!(status_json["data"]["model_import"]["unavailable_reason"].is_null());

    // 2. GET /api/v1/models/import
    let imp_resp = app
        .router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/models/import"))
        .await
        .unwrap();
    assert_eq!(imp_resp.status(), StatusCode::OK);
    let imp_bytes = to_bytes(imp_resp.into_body(), 8192).await.unwrap();
    let imp_text = String::from_utf8_lossy(&imp_bytes);
    assert!(!imp_text.contains("/opt/secret-venv"), "{imp_text}");
    assert!(!imp_text.contains("python_bin"), "{imp_text}");
    let imp_json: Value = serde_json::from_slice(&imp_bytes).unwrap();
    assert_eq!(imp_json["data"]["available"], false);
    assert!(imp_json["data"]["unavailable_reason"].is_null());

    // 3. GET /api/v1/events/status (SSE)
    let sse_resp = app
        .router
        .clone()
        .oneshot(req_empty("GET", "/api/v1/events/status"))
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut body = sse_resp.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(3), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let sse_text = String::from_utf8_lossy(&frame);
    assert!(!sse_text.contains("/opt/secret-venv"), "{sse_text}");
    assert!(!sse_text.contains("python_bin"), "{sse_text}");
    let data_line = sse_text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("missing SSE data line");
    let sse_json: Value = serde_json::from_str(data_line).unwrap();
    assert_eq!(sse_json["model_import"]["available"], false);
    assert!(sse_json["model_import"]["unavailable_reason"].is_null());

    app.streams.shutdown();
    server.join().unwrap();
}
