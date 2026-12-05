//! Real daemon supervising real web-adapter, ctl, and protocol stubs; not an inference test.
use axum::http::StatusCode;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Harness {
    dir: tempfile::TempDir,
    config_path: PathBuf,
    models_dir: PathBuf,
    wrapper: PathBuf,
    port: u16,
}

impl Harness {
    fn new(model: bool) -> Self {
        Self::build(model, false)
    }

    fn with_managed_models() -> Self {
        Self::build(true, true)
    }

    fn build(model: bool, register_models: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bin = Path::new(env!("CARGO_BIN_EXE_mozart-web-adapter"))
            .parent()
            .unwrap();
        assert!(!root.to_string_lossy().contains('\'') && !bin.to_string_lossy().contains('\''));
        for name in [
            "mozart-daemon",
            "mozart-ctl",
            "mozart-web-adapter",
            "examples/pre_stub",
            "examples/rvc_stub",
            "examples/asr_stub",
            "examples/tts_stub",
            "examples/bridge_stub",
            "examples/llama_stub",
        ] {
            assert!(
                bin.join(name).is_file(),
                "missing {}; run tools/ci-local.sh adapter to build the integration fixtures",
                bin.join(name).display()
            );
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let static_dir = root.join("static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), "page").unwrap();
        let upload_dir = root.join("uploads");
        let models_dir = root.join("models");
        let config = root.join("config.toml");
        let mut toml = format!(
            "[daemon]\nrun_dir = {:?}\nrpc_timeout_ms = 300\npoll_interval_ms = 137\nstartup_mode = \"manual\"\n\n[web]\nlisten = \"127.0.0.1:{port}\"\nstatic_dir = {:?}\nupload_dir = {:?}\nallowed_origins = [\"http://127.0.0.1:{port}\"]\n\n[rvc]\nmodel_id = {:?}\n",
            root.join("run"),
            static_dir,
            upload_dir,
            if model { "demo" } else { "" },
        );
        if register_models {
            let demo_dir = models_dir.join("demo");
            std::fs::create_dir_all(&demo_dir).unwrap();
            std::fs::write(
                demo_dir.join("config.json"),
                r#"{"data":{"sampling_rate":48000}}"#,
            )
            .unwrap();
            std::fs::write(demo_dir.join("demo.onnx"), b"stub").unwrap();
            toml.push_str(&format!("models_dir = {:?}\n", models_dir));
        }
        toml.push_str(&format!(
            "\n[file]\nstorage_dir = {:?}\nmax_upload_bytes = 100000\n",
            root.join("storage"),
        ));
        if register_models {
            toml.push_str(&format!(
                "\n[[models]]\nid = \"demo\"\ntype = \"rvc\"\npath = {:?}\n",
                models_dir.join("demo"),
            ));
        }
        std::fs::write(&config, toml).unwrap();

        let wrapper = root.join("ctl");
        let script = format!(
            "#!/bin/sh\nexec env -i PATH=/usr/bin:/bin HOME='{root}' MOZART_STATE_DIR='{root}/state' MOZART_DAEMON_BIN='{bin}/mozart-daemon' MOZART_WEB_BIN='{bin}/mozart-web-adapter' MOZART_PRE_BIN='{bin}/examples/pre_stub' MOZART_RVC_BIN='{bin}/examples/rvc_stub' MOZART_ASR_BIN='{bin}/examples/asr_stub' MOZART_TTS_BIN='{bin}/examples/tts_stub' MOZART_BRIDGE_BIN='{bin}/examples/bridge_stub' MOZART_LLAMA_BIN='{bin}/examples/llama_stub' '{bin}/mozart-ctl' --config '{config}' \"$@\"\n",
            config = config.display(),
            root = root.display(),
            bin = bin.display(),
        );
        std::fs::write(&wrapper, script).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            dir,
            config_path: config,
            models_dir,
            wrapper,
            port,
        }
    }

    fn ctl(&self, args: &[&str]) -> Output {
        Command::new(&self.wrapper).args(args).output().unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = Command::new(&self.wrapper)
            .args(["down", "--json"])
            .output();
    }
}

async fn http_call_headers(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<(StatusCode, HashMap<String, String>, Vec<u8>)> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut raw = head.into_bytes();
    raw.extend_from_slice(body);
    stream.write_all(&raw).await?;
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "http timeout"))??;
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing CRLFCRLF"))?;
    let header_block = String::from_utf8_lossy(&response[..split]);
    let status = header_block
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .and_then(|code| StatusCode::from_u16(code).ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad status line"))?;
    let mut map = HashMap::new();
    for line in header_block.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Ok((status, map, response[split + 4..].to_vec()))
}

async fn http_call(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> std::io::Result<(StatusCode, String, Vec<u8>)> {
    let (status, headers, bytes) = http_call_headers(port, method, path, content_type, &[], body).await?;
    Ok((status, headers.get("content-type").cloned().unwrap_or_default(), bytes))
}

async fn json_call(port: u16, method: &str, path: &str, body: &str) -> (StatusCode, Value) {
    let ct = if body.is_empty() {
        None
    } else {
        Some("application/json")
    };
    let (status, ct, bytes) = http_call(port, method, path, ct, body.as_bytes())
        .await
        .unwrap();
    assert_eq!(ct, "application/json", "unexpected content type for {path}");
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn read_first_sse_status(port: u16) -> Value {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let req = format!(
        "GET /api/v1/events/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "timed out reading SSE status frame");
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut tmp))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "SSE stream closed before emitting status event");
        buf.extend_from_slice(&tmp[..n]);
        let text = String::from_utf8_lossy(&buf);
        if let Some((_, body)) = text.split_once("\r\n\r\n") {
            if let Some(frame_end) = body.find("\n\n") {
                let frame = &body[..frame_end];
                let data_line = frame
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap_or_else(|| panic!("missing data line in SSE frame: {frame}"));
                return serde_json::from_str(data_line).unwrap();
            }
        }
    }
}

async fn wait_adapter_up(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok((StatusCode::OK, ct, bytes)) = http_call(port, "GET", "/api/v1/health", None, b"").await {
            if ct == "application/json" {
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                if body["data"]["adapter"] == "running" {
                    return;
                }
            }
        }
        assert!(Instant::now() < deadline, "supervised web-adapter did not become ready on port {port}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn wav_fixture() -> Vec<u8> {
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&32036u32.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16000u32.to_le_bytes());
    wav.extend_from_slice(&32000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&32000u32.to_le_bytes());
    for i in 0..16000 {
        let sample: i16 = if i % 2 == 0 { 8192 } else { -8192 };
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

fn verify_wav(bytes: &[u8]) {
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(
        u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize + 8,
        bytes.len()
    );
    let mut pos = 12;
    let mut fmt = None;
    let mut data = None;
    while pos + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let chunk = &bytes[pos + 8..pos + 8 + size];
        match &bytes[pos..pos + 4] {
            b"fmt " => fmt = Some(chunk),
            b"data" => data = Some(chunk),
            _ => {}
        }
        pos += 8 + size + size % 2;
    }
    let f = fmt.unwrap();
    let tag = u16::from_le_bytes(f[0..2].try_into().unwrap());
    assert!(tag == 3 || (tag == 0xfffe && u16::from_le_bytes(f[24..26].try_into().unwrap()) == 3));
    assert_eq!(u16::from_le_bytes(f[2..4].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(f[4..8].try_into().unwrap()), 48000);
    assert_eq!(u16::from_le_bytes(f[14..16].try_into().unwrap()), 32);
    let data = data.unwrap();
    assert_eq!(data.len(), 48000 * 4);
    for (i, chunk) in data.chunks_exact(4).enumerate().take(960) {
        let actual = f32::from_le_bytes(chunk.try_into().unwrap());
        let expected = if (i / 3) % 2 == 0 { 0.25 } else { -0.25 };
        assert!(
            (actual - expected).abs() < 1e-6,
            "sample {i}: {actual} != {expected}"
        );
    }
}

#[tokio::test]
async fn real_daemon_supervises_web_lifecycle_and_file() {
    let h = Harness::new(true);
    let up_out = h.ctl(&["up", "--json"]);
    assert!(
        up_out.status.success(),
        "ctl up failed: {}",
        String::from_utf8_lossy(&up_out.stderr)
    );
    let p = h.port;
    wait_adapter_up(p).await;

    let deadline = Instant::now() + Duration::from_secs(8);
    let web_pid = loop {
        let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{status}");
        assert_eq!(status["data"]["services_active"], true);
        assert_eq!(status["data"]["daemon"]["poll_interval_ms"], 137);
        assert_eq!(status["data"]["file_limits"]["max_upload_bytes"], 100000);
        assert!(status["data"]["api_capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("file_fetch_safe_errors_v1")));
        assert_eq!(status["data"]["processes"]["web"]["state"], "running");
        if !status["data"]["rvc"].is_null() && !status["data"]["pre"].is_null() {
            break status["data"]["processes"]["web"]["pid"].as_u64().unwrap();
        }
        assert!(Instant::now() < deadline, "children not ready: {status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let (code, set) = json_call(
        p,
        "PUT",
        "/api/v1/config",
        r#"{"key":"rvc.pitch_shift","value":"3"}"#,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{set}");
    assert_eq!(set["data"]["key"], "rvc.pitch_shift");
    let (code, bad) = json_call(
        p,
        "PUT",
        "/api/v1/config",
        r#"{"key":"rvc.pitch_shift","value":"999"}"#,
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}");
    assert_eq!(bad["status"], "error");
    let (code, bad) = json_call(p, "PUT", "/api/v1/route", r#"{"route":"bogus"}"#).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}");
    assert_eq!(bad["status"], "error");
    let (code, config) = json_call(p, "GET", "/api/v1/config?key=rvc.pitch_shift", "").await;
    assert_eq!(code, StatusCode::OK, "{config}");
    assert_eq!(config["data"]["value"], 3);
    let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
    assert_eq!(code, StatusCode::OK, "{status}");
    assert_eq!(status["data"]["rvc_params"]["pitch_shift"], 3);
    assert_eq!(status["data"]["rvc_manual_params"], false);
    let params = status["data"]["rvc_params"].clone();
    for (raw, enabled) in [("true", true), ("false", false)] {
        let body = json!({"key": "rvc.manual_params", "value": raw}).to_string();
        let (code, set) = json_call(p, "PUT", "/api/v1/config", &body).await;
        assert_eq!(code, StatusCode::OK, "{set}");
        assert_eq!(set["data"]["restart_required"], false);
        let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{status}");
        assert_eq!(status["data"]["rvc_manual_params"], enabled);
        assert_eq!(status["data"]["rvc_params"], params);
    }

    // Restore neutral pitch_shift for deterministic echo fixture.
    let (code, value) = json_call(
        p,
        "PUT",
        "/api/v1/config",
        r#"{"key":"rvc.pitch_shift","value":"0"}"#,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{value}");

    let mut multipart = b"--boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"tone.wav\"\r\nContent-Type: audio/wav\r\n\r\n".to_vec();
    multipart.extend_from_slice(&wav_fixture());
    multipart.extend_from_slice(b"\r\n--boundary\r\nContent-Disposition: form-data; name=\"model_id\"\r\n\r\ndemo\r\n--boundary--\r\n");
    let (code, _, body) = http_call(
        p,
        "POST",
        "/api/v1/files",
        Some("multipart/form-data; boundary=boundary"),
        &multipart,
    )
    .await
    .unwrap();
    let submitted: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(code, StatusCode::ACCEPTED, "{submitted}");
    let id = submitted["data"]["job_id"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (code, job) = json_call(p, "GET", &format!("/api/v1/files/{id}"), "").await;
        assert_eq!(code, StatusCode::OK, "{job}");
        let state = job["data"]["state"].as_str().unwrap();
        if state == "completed" {
            assert_eq!(job["data"]["result_ready"], true);
            break;
        }
        assert!(!["failed", "cancelled"].contains(&state), "{job}");
        assert!(Instant::now() < deadline, "job timeout: {job}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (code, ct, wav) = http_call(p, "GET", &format!("/api/v1/files/{id}/result"), None, b"")
        .await
        .unwrap();
    assert_eq!(code, StatusCode::OK);
    assert_eq!(ct, "audio/wav");
    verify_wav(&wav);

    // Web system/down stops audio+AI business services while keeping daemon and web online.
    let (code, down) = json_call(p, "POST", "/api/v1/system/down", "{}").await;
    assert_eq!(code, StatusCode::OK, "{down}");
    assert_eq!(down["data"]["state"], "stopped");

    let (code, health) = json_call(p, "GET", "/api/v1/health", "").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(health["data"]["adapter"], "running");

    let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
    assert_eq!(code, StatusCode::OK, "{status}");
    assert_eq!(status["data"]["services_active"], false);
    assert_eq!(status["data"]["processes"]["web"]["state"], "running");
    assert_eq!(status["data"]["processes"]["web"]["pid"], web_pid);
    for role in ["enhance", "pre", "rvc", "asr", "tts", "bridge", "llama"] {
        assert_eq!(
            status["data"]["processes"][role]["state"], "stopped",
            "role {role} should be stopped"
        );
    }

    let (code, gated) = json_call(p, "PUT", "/api/v1/route", r#"{"route":"rvc"}"#).await;
    assert_eq!(code, StatusCode::CONFLICT, "{gated}");
    assert_eq!(gated["code"], "NotReady");

    // Web system/up restores business services without dropping daemon or web.
    let (code, up) = json_call(p, "POST", "/api/v1/system/up", "{}").await;
    assert_eq!(code, StatusCode::OK, "{up}");
    assert_eq!(up["data"]["state"], "running");

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{status}");
        if status["data"]["services_active"] == true
            && !status["data"]["pre"].is_null()
            && !status["data"]["rvc"].is_null()
        {
            break;
        }
        assert!(Instant::now() < deadline, "services did not recover: {status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Full host shutdown stops daemon and supervised web-adapter together.
    let down_out = h.ctl(&["down", "--json"]);
    assert!(
        down_out.status.success(),
        "ctl down failed: {}",
        String::from_utf8_lossy(&down_out.stderr)
    );
    let proc_path = format!("/proc/{web_pid}");
    let deadline = Instant::now() + Duration::from_secs(4);
    while Path::new(&proc_path).exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !Path::new(&proc_path).exists(),
        "supervised web-adapter (pid {web_pid}) survived ctl down"
    );
    assert!(http_call(p, "GET", "/api/v1/health", None, b"").await.is_err());
}

#[tokio::test]
async fn real_daemon_rejects_rvc_route_without_model() {
    let h = Harness::new(false);
    let up_out = h.ctl(&["up", "--json"]);
    assert!(
        up_out.status.success(),
        "ctl up failed: {}",
        String::from_utf8_lossy(&up_out.stderr)
    );
    let p = h.port;
    wait_adapter_up(p).await;

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{status}");
        if status["data"]["services_active"] == true && !status["data"]["rvc"].is_null() {
            break;
        }
        assert!(Instant::now() < deadline, "rvc did not become ready: {status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (code, rejection) = json_call(p, "PUT", "/api/v1/route", r#"{"route":"rvc"}"#).await;
    assert_eq!(code, StatusCode::CONFLICT, "{rejection}");
    assert_eq!(rejection["code"], "NotReady");
    assert!(rejection["reason"].as_str().unwrap().contains("model_id"), "{rejection}");
    let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
    assert_eq!(code, StatusCode::OK, "{status}");
    assert_eq!(status["data"]["route"]["active"], "direct");
}

#[tokio::test]
async fn real_daemon_model_meta_avatar_reload_remove_and_import_status() {
    let h = Harness::with_managed_models();
    let up_out = h.ctl(&["up", "--json"]);
    assert!(
        up_out.status.success(),
        "ctl up failed: {}",
        String::from_utf8_lossy(&up_out.stderr)
    );
    let p = h.port;
    wait_adapter_up(p).await;

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{status}");
        if status["data"]["services_active"] == true && !status["data"]["rvc"].is_null() {
            break;
        }
        assert!(Instant::now() < deadline, "rvc did not become ready: {status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 1. Initial GET /models and GET /models/demo/meta fallback view.
    let (code, list) = json_call(p, "GET", "/api/v1/models", "").await;
    assert_eq!(code, StatusCode::OK, "{list}");
    assert_eq!(list["data"]["models"][0]["id"], "demo");
    assert_eq!(list["data"]["models"][0]["meta"]["display_name"], "demo");
    assert_eq!(list["data"]["models"][0]["capabilities"]["sample_rate"], 48000);
    assert_eq!(list["data"]["models"][0]["capabilities"]["has_file"], true);

    let (code, meta) = json_call(p, "GET", "/api/v1/models/demo/meta", "").await;
    assert_eq!(code, StatusCode::OK, "{meta}");
    assert_eq!(meta["data"]["meta"]["version"], 1);
    assert!(meta["data"]["meta"].get("display_name").is_none());

    // 2. PUT /models/demo/meta sets metadata, then selective null clears only requested fields.
    let (code, updated) = json_call(
        p,
        "PUT",
        "/api/v1/models/demo/meta",
        r#"{"display_name":"  示例角色  ","tags":["动漫","48k","动漫"],"note":"温柔声线","voice_hint":"female","source":"自备"}"#,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["meta"]["display_name"], "示例角色");
    assert_eq!(updated["data"]["meta"]["tags"], json!(["动漫", "48k"]));
    assert_eq!(updated["data"]["meta"]["voice_hint"], "female");

    let (code, cleared) = json_call(
        p,
        "PUT",
        "/api/v1/models/demo/meta",
        r#"{"note":null,"voice_hint":null}"#,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{cleared}");
    assert_eq!(cleared["data"]["meta"]["display_name"], "示例角色");
    assert_eq!(cleared["data"]["meta"]["tags"], json!(["动漫", "48k"]));
    assert_eq!(cleared["data"]["meta"]["source"], "自备");
    assert!(cleared["data"]["meta"].get("note").is_none());
    assert!(cleared["data"]["meta"].get("voice_hint").is_none());

    // 3. PUT /models/demo/avatar uploads real PNG magic bytes, then GET streams with ETag / Cache-Control / 304.
    let png: Vec<u8> = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRdemo-avatar-payload".to_vec();
    let mut mp = b"--b\r\nContent-Disposition: form-data; name=\"avatar\"; filename=\"icon.png\"\r\nContent-Type: image/png\r\n\r\n".to_vec();
    mp.extend_from_slice(&png);
    mp.extend_from_slice(b"\r\n--b--\r\n");
    let (code, ct, body) = http_call(
        p,
        "PUT",
        "/api/v1/models/demo/avatar",
        Some("multipart/form-data; boundary=b"),
        &mp,
    )
    .await
    .unwrap();
    assert_eq!(code, StatusCode::OK);
    assert_eq!(ct, "application/json");
    let av_set: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(av_set["data"]["meta"]["avatar"]["mime"], "image/png");
    let sha = av_set["data"]["meta"]["avatar"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(sha.len(), 64);

    // GET without ?v= -> 200, nosniff, no-store, exact PNG bytes.
    let (code, headers, raw) =
        http_call_headers(p, "GET", "/api/v1/models/demo/avatar", None, &[], b"")
            .await
            .unwrap();
    assert_eq!(code, StatusCode::OK);
    assert_eq!(headers.get("content-type").map(String::as_str), Some("image/png"));
    assert_eq!(headers.get("x-content-type-options").map(String::as_str), Some("nosniff"));
    assert_eq!(headers.get("cache-control").map(String::as_str), Some("no-store"));
    let etag = format!("\"{sha}\"");
    assert_eq!(headers.get("etag").map(String::as_str), Some(etag.as_str()));
    assert_eq!(raw, png);

    // GET with matching ?v=<sha> -> immutable cache header.
    let versioned = format!("/api/v1/models/demo/avatar?v={sha}");
    let (code, headers, raw) = http_call_headers(p, "GET", &versioned, None, &[], b"")
        .await
        .unwrap();
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("private, max-age=31536000, immutable")
    );
    assert_eq!(raw, png);

    // GET with matching ?v=<sha> and If-None-Match -> 304 Not Modified.
    let (code, headers, raw) = http_call_headers(
        p,
        "GET",
        &versioned,
        None,
        &[("If-None-Match", &etag)],
        b"",
    )
    .await
    .unwrap();
    assert_eq!(code, StatusCode::NOT_MODIFIED);
    assert_eq!(headers.get("etag").map(String::as_str), Some(etag.as_str()));
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("private, max-age=31536000, immutable")
    );
    assert!(raw.is_empty());

    // DELETE /models/demo/avatar clears avatar; subsequent GET returns 409 without leaking local path.
    let (code, cleared_av) = json_call(p, "DELETE", "/api/v1/models/demo/avatar", "").await;
    assert_eq!(code, StatusCode::OK, "{cleared_av}");
    assert!(cleared_av["data"]["meta"].get("avatar").is_none());
    let (code, missing_av) = json_call(p, "GET", "/api/v1/models/demo/avatar", "").await;
    assert_eq!(code, StatusCode::CONFLICT, "{missing_av}");
    assert!(
        !missing_av.to_string().contains(h.dir.path().to_str().unwrap()),
        "avatar error leaked local path: {missing_av}"
    );

    // 4. Add a second idle model to config.toml and trigger POST /api/v1/models/reload.
    let extra_dir = h.models_dir.join("extra");
    std::fs::create_dir_all(&extra_dir).unwrap();
    let mut cfg_text = std::fs::read_to_string(&h.config_path).unwrap();
    cfg_text.push_str(&format!(
        "\n[[models]]\nid = \"extra\"\ntype = \"rvc\"\npath = {:?}\n",
        extra_dir
    ));
    std::fs::write(&h.config_path, cfg_text).unwrap();
    let (code, reloaded) = json_call(p, "POST", "/api/v1/models/reload", "{}").await;
    assert_eq!(code, StatusCode::OK, "{reloaded}");
    assert_eq!(reloaded["data"]["count"], 2);
    let (code, list) = json_call(p, "GET", "/api/v1/models", "").await;
    assert_eq!(code, StatusCode::OK, "{list}");
    assert_eq!(list["data"]["models"].as_array().unwrap().len(), 2);

    // DELETE idle model succeeds and deletes managed dir; DELETE active model is rejected with 409 Busy.
    let (code, removed) = json_call(p, "DELETE", "/api/v1/models/extra", "").await;
    assert_eq!(code, StatusCode::OK, "{removed}");
    assert_eq!(removed["data"]["deleted_files"], true);
    assert!(!extra_dir.exists());
    let (code, busy) = json_call(p, "DELETE", "/api/v1/models/demo", "").await;
    assert_eq!(code, StatusCode::CONFLICT, "{busy}");
    assert_eq!(busy["code"], "Busy");

    // 5. GET /api/v1/models/import, GET /api/v1/status, and SSE /api/v1/events/status
    //    sanitize unavailable_reason to null while daemon/CLI retains the diagnostic reason.
    let cli_out = h.ctl(&["model", "import-status", "--json"]);
    assert!(
        cli_out.status.success(),
        "ctl model import-status failed: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_json: Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(cli_json["available"], false, "{cli_json}");
    let cli_reason = cli_json["unavailable_reason"]
        .as_str()
        .expect("CLI/daemon retains diagnostic unavailable_reason");
    assert!(!cli_reason.is_empty());
    assert!(
        !cli_reason.contains('/'),
        "daemon unavailable_reason must not contain host absolute path: {cli_reason}"
    );

    let (code, import_status) = json_call(p, "GET", "/api/v1/models/import", "").await;
    assert_eq!(code, StatusCode::OK, "{import_status}");
    assert_eq!(import_status["data"]["state"], "idle");
    assert_eq!(import_status["data"]["available"], false);
    assert!(
        import_status["data"]["unavailable_reason"].is_null(),
        "HTTP /models/import must sanitize unavailable_reason: {import_status}"
    );
    assert!(
        import_status["data"]["max_upload_bytes"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "{import_status}"
    );

    let (code, http_status) = json_call(p, "GET", "/api/v1/status", "").await;
    assert_eq!(code, StatusCode::OK, "{http_status}");
    assert_eq!(http_status["data"]["model_import"]["available"], false);
    assert!(
        http_status["data"]["model_import"]["unavailable_reason"].is_null(),
        "HTTP /status must sanitize model_import.unavailable_reason: {http_status}"
    );

    // SSE /api/v1/events/status initial status frame also sanitizes unavailable_reason.
    let sse_status = read_first_sse_status(p).await;
    assert_eq!(sse_status["model_import"]["available"], false);
    assert!(
        sse_status["model_import"]["unavailable_reason"].is_null(),
        "SSE /events/status must sanitize model_import.unavailable_reason: {sse_status}"
    );

    // 6. All temporary uploads were cleaned up cleanly.
    let (code, health) = json_call(p, "GET", "/api/v1/health", "").await;
    assert_eq!(code, StatusCode::OK, "{health}");
    assert_eq!(health["data"]["uploads"]["active"], 0);
    assert_eq!(health["data"]["uploads"]["retained"], 0);
}

#[tokio::test]
async fn real_daemon_rvc_calibrate_roundtrip_and_zero_writeback() {
    let h = Harness::new(true);
    let up_out = h.ctl(&["up", "--json"]);
    assert!(
        up_out.status.success(),
        "ctl up failed: {}",
        String::from_utf8_lossy(&up_out.stderr)
    );
    let p = h.port;
    wait_adapter_up(p).await;

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (code, status) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{status}");
        if status["data"]["services_active"] == true
            && !status["data"]["pre"].is_null()
            && !status["data"]["rvc"].is_null()
        {
            break;
        }
        assert!(Instant::now() < deadline, "children not ready: {status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 1. Before RVC route is activated, rvc_stub has no model loaded -> 409 NotLoaded, plus 400 invalid body.
    let (code, not_loaded) = json_call(p, "POST", "/api/v1/rvc/calibrate", "{}").await;
    assert_eq!(code, StatusCode::CONFLICT, "{not_loaded}");
    assert_eq!(not_loaded["code"], "NotLoaded");
    assert!(not_loaded["data"].is_null());

    let (code, bad_body) = json_call(p, "POST", "/api/v1/rvc/calibrate", r#"{"extra":1}"#).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{bad_body}");
    assert_eq!(bad_body["code"], "BadRequest");
    assert!(bad_body["data"].is_null());

    // 2. Switch to RVC route (loads demo + starts realtime stream) and enable mute to verify restoration.
    let (code, route_rvc) = json_call(p, "PUT", "/api/v1/route", r#"{"route":"rvc"}"#).await;
    assert_eq!(code, StatusCode::OK, "{route_rvc}");
    let (code, mute_on) = json_call(p, "PUT", "/api/v1/mute", r#"{"mute":true}"#).await;
    assert_eq!(code, StatusCode::OK, "{mute_on}");

    let before_cfg = std::fs::read(&h.config_path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let before_status = loop {
        let (code, st) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{st}");
        if st["data"]["route"]["active"] == "rvc"
            && st["data"]["rvc"]["state"] == "streaming"
            && st["data"]["rvc"]["stream_kind"] == "realtime"
        {
            break st;
        }
        assert!(Instant::now() < deadline, "rvc did not reach streaming: {st}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    };

    let (code, calibrated) = json_call(p, "POST", "/api/v1/rvc/calibrate", "{}").await;
    assert_eq!(code, StatusCode::OK, "{calibrated}");
    assert_eq!(calibrated["status"], "ok");
    assert_eq!(calibrated["code"], "Ok");
    let data: mozart_core::ctl::schema::RvcCalibrateData =
        serde_json::from_value(calibrated["data"].clone()).unwrap();
    assert_eq!(data.pitch_shift, -3);
    assert_eq!(data.index_rate, 0.5);
    assert_eq!(data.protect, 0.15);
    assert_eq!(data.rms_mix_rate, 0.25);
    assert_eq!(data.diagnostics.voiced_frames, 158);
    assert!(data.diagnostics.has_index);
    assert!(data.diagnostics.user_median_f0_hz.is_finite());
    assert!(data.diagnostics.target_f0_hz.is_finite());
    assert!(data.diagnostics.voiced_duration_s.is_finite());
    assert!(data.diagnostics.input_peak_dbfs.is_finite());
    assert!(data.diagnostics.noise_floor_dbfs.is_finite());
    assert!(data.diagnostics.snr_db.is_finite());

    let deadline = Instant::now() + Duration::from_secs(3);
    let after_status = loop {
        let (code, st) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{st}");
        if st["data"]["rvc"]["state"] == "streaming"
            && st["data"]["rvc"]["stream_kind"] == "realtime"
        {
            break st;
        }
        assert!(Instant::now() < deadline, "rvc did not restore streaming: {st}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    assert_eq!(after_status["data"]["route"]["active"], "rvc");
    assert_eq!(after_status["data"]["mute"], true);
    assert_eq!(after_status["data"]["pre"]["mute"], true);
    assert_eq!(after_status["data"]["rvc_manual_params"], false);
    assert_eq!(
        after_status["data"]["rvc_params"],
        before_status["data"]["rvc_params"]
    );
    assert_eq!(
        after_status["data"]["degraded"],
        before_status["data"]["degraded"],
        "calibration must not introduce any degraded items: {after_status}"
    );
    assert_eq!(std::fs::read(&h.config_path).unwrap(), before_cfg);

    let (code, mute_off) = json_call(p, "PUT", "/api/v1/mute", r#"{"mute":false}"#).await;
    assert_eq!(code, StatusCode::OK, "{mute_off}");

    // 3. Switch to direct route (model remains loaded) -> 200 OK; then system/down -> 409 NotReady.
    let (code, route_direct) = json_call(p, "PUT", "/api/v1/route", r#"{"route":"direct"}"#).await;
    assert_eq!(code, StatusCode::OK, "{route_direct}");
    let (code, direct_cal) = json_call(p, "POST", "/api/v1/rvc/calibrate", "{}").await;
    assert_eq!(code, StatusCode::OK, "{direct_cal}");
    let deadline = Instant::now() + Duration::from_secs(3);
    let direct_status = loop {
        let (code, st) = json_call(p, "GET", "/api/v1/status", "").await;
        assert_eq!(code, StatusCode::OK, "{st}");
        if st["data"]["route"]["active"] == "direct"
            && st["data"]["rvc"]["state"] == "loaded"
            && st["data"]["pre"]["mute"] == false
        {
            break st;
        }
        assert!(Instant::now() < deadline, "direct status did not settle: {st}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    assert_eq!(direct_status["data"]["mute"], false);
    assert_eq!(direct_status["data"]["pre"]["mute"], false);

    let (code, down) = json_call(p, "POST", "/api/v1/system/down", "{}").await;
    assert_eq!(code, StatusCode::OK, "{down}");
    let (code, not_ready) = json_call(p, "POST", "/api/v1/rvc/calibrate", "{}").await;
    assert_eq!(code, StatusCode::CONFLICT, "{not_ready}");
    assert_eq!(not_ready["code"], "NotReady");
    assert!(not_ready["data"].is_null());
}
