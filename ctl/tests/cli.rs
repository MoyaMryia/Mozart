use mozart_core::ctl::schema::{
    error_body, ok_body, DeviceEntry, FileJob, FileJobState, ModelEntry, ProcessState, Status,
};
use mozart_core::ctl::{self, Seqpacket};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct CtlEnv {
    dir: PathBuf,
    config: PathBuf,
}

impl CtlEnv {
    fn new(tag: &str) -> Self {
        Self::with_config(
            tag,
            "[daemon]\nrpc_timeout_ms = 300\n\n[rvc]\nmodel_id = \"demo\"\n",
        )
    }

    fn with_config(tag: &str, config_body: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mozart-ctl-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, config_body).unwrap();
        Self { dir, config }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mozart-ctl"));
        command
            .env("MOZART_RUN_DIR", &self.dir)
            .env("MOZART_DAEMON_BIN", profile_dir().join("mozart-daemon"))
            .env("MOZART_PRE_BIN", example("pre_stub"))
            .env("MOZART_RVC_BIN", example("rvc_stub"))
            .env("MOZART_ASR_BIN", example("asr_stub"))
            .env("MOZART_TTS_BIN", example("tts_stub"))
            .env("MOZART_BRIDGE_BIN", example("bridge_stub"))
            .env("MOZART_LLAMA_BIN", example("llama_stub"))
            .env("MOZART_POLL_INTERVAL_MS", "100")
            .arg("--config")
            .arg(&self.config);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("daemon.sock")
    }
}

impl Drop for CtlEnv {
    fn drop(&mut self) {
        let _ = self.command().arg("down").output();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn profile_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let target = exe
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "target"))
        .expect("测试二进制不在 target 目录下");
    let profile = exe
        .strip_prefix(target)
        .expect("测试二进制不在 target 目录下")
        .components()
        .next()
        .expect("缺少 profile 目录");
    target.join(profile.as_os_str())
}

fn example(name: &str) -> PathBuf {
    let path = profile_dir().join("examples").join(name);
    assert!(
        path.is_file(),
        "找不到 {}；先运行 cargo build -p mozart-core --examples",
        path.display()
    );
    path
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "status: {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn status_json(env: &CtlEnv) -> Status {
    let output = env.run(&["status", "--json"]);
    assert_success(&output);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn config_validate_reports_startup_rvc_expectation_offline() {
    for (tag, body, configured, expected, managed) in [
        ("default", "[rvc]\nmodel_id = 'demo'", true, false, true),
        ("rvc", "[daemon]\nstartup_mode = 'rvc'\n[rvc]\nmodel_id = 'demo'", true, true, true),
        ("fallback", "[daemon]\nstartup_mode = 'rvc'", false, false, true),
        ("broadcast", "[daemon]\nstartup_mode = 'broadcast'\n[rvc]\nmodel_id = 'demo'", true, false, true),
        ("manual", "[daemon]\nstartup_mode = 'manual'\n[rvc]\nmodel_id = 'demo'", true, false, false),
    ] {
        let env = CtlEnv::with_config(tag, body);
        let output = env.command()
            .env_remove("MOZART_STARTUP_MODE")
            .args(["config", "validate", "--json"])
            .output()
            .unwrap();
        let data = stdout_json(&output);
        assert_eq!(data["rvc_model_configured"], configured, "{tag}");
        assert_eq!(data["startup_rvc_expected"], expected, "{tag}");
        assert_eq!(data["output_mode_managed"], managed, "{tag}");
    }
}

#[test]
fn up_status_route_mute_down() {
    let env = CtlEnv::new("flow");

    let up = env.run(&["up"]);
    assert_success(&up);
    assert!(
        String::from_utf8_lossy(&up.stdout).contains("daemon started"),
        "stdout: {}",
        String::from_utf8_lossy(&up.stdout)
    );

    let again = env.run(&["up"]);
    assert_success(&again);
    assert!(String::from_utf8_lossy(&again.stdout).contains("already running"));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = status_json(&env);
        if status.pre.is_some() && status.rvc.is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "children did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }

    let route = env.run(&["route", "set", "rvc"]);
    assert_success(&route);
    assert!(String::from_utf8_lossy(&route.stdout).contains("route: rvc"));

    let mute = env.run(&["mute", "on"]);
    assert_success(&mute);
    let status = status_json(&env);
    assert!(status.mute);

    let direct = env.run(&["route", "set", "direct"]);
    assert_success(&direct);

    let down = env.run(&["down"]);
    assert_success(&down);
    assert!(!env.socket().exists());

    let stopped = env.run(&["status"]);
    assert_eq!(
        stopped.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );

    let down_again = env.run(&["down"]);
    assert_success(&down_again);
}

#[test]
fn route_rejection_exits_4() {
    let env = CtlEnv::with_config("reject", "[daemon]\nrpc_timeout_ms = 300\n");
    let up = env.run(&["up"]);
    assert_success(&up);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = status_json(&env);
        if status.pre.is_some() && status.rvc.is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "children did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }

    let output = env.run(&["route", "set", "rvc"]);
    assert_eq!(
        output.status.code(),
        Some(4),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("NotReady"));
}

#[test]
fn concurrent_up_both_succeed() {
    let env = CtlEnv::new("race");
    let first = env
        .command()
        .arg("up")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let second = env
        .command()
        .arg("up")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let first_status = first.wait_with_output().unwrap().status;
    let second_status = second.wait_with_output().unwrap().status;
    assert!(
        first_status.success(),
        "first up failed: {:?}",
        first_status.code()
    );
    assert!(
        second_status.success(),
        "second up failed: {:?}",
        second_status.code()
    );
}

#[test]
fn rejects_unknown_route_argument() {
    let env = CtlEnv::new("usage");
    let output = env.run(&["route", "set", "bogus"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn translate_and_speech_forward_to_bridge() {
    let env = CtlEnv::new("language");
    assert_success(&env.run(&["up"]));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = status_json(&env);
        if status.bridge.is_some() && status.asr.is_some() && status.tts.is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "language children did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }

    // 开关命令的应答带桥的活状态；整机 status 是轮询读模型，下一秒才汇总。
    let off = env.run(&["translate", "off", "--json"]);
    assert_success(&off);
    let data: serde_json::Value = serde_json::from_slice(&off.stdout).unwrap();
    assert_eq!(data["translate_enabled"], false);
    assert!(wait_bridge(&env, |bridge| !bridge.translate_enabled));

    let speech_on = env.run(&["speech", "on"]);
    assert_success(&speech_on);
    assert!(String::from_utf8_lossy(&speech_on.stdout).contains("speech: on"));
    assert!(wait_bridge(&env, |bridge| bridge.speech_enabled));

    let clear = env.run(&["speech", "clear", "--json"]);
    assert_success(&clear);
    let data: serde_json::Value = serde_json::from_slice(&clear.stdout).unwrap();
    assert_eq!(data["speech_enabled"], true);
    assert!(wait_bridge(&env, |bridge| bridge.speech_enabled));

    let speech_off = env.run(&["speech", "off"]);
    assert_success(&speech_off);
    assert!(String::from_utf8_lossy(&speech_off.stdout).contains("speech: off"));
    assert!(wait_bridge(&env, |bridge| !bridge.speech_enabled));

    let stop = env.run(&["speech", "stop"]);
    assert_success(&stop);
    assert!(String::from_utf8_lossy(&stop.stdout).contains("speech: stopped"));

    let on = env.run(&["translate", "on", "--json"]);
    assert_success(&on);
    let data: serde_json::Value = serde_json::from_slice(&on.stdout).unwrap();
    assert_eq!(data["translate_enabled"], true);
    assert!(wait_bridge(&env, |bridge| bridge.translate_enabled));
}

/// 轮询读模型有传播延迟：在时限内等整机 status 的桥快照满足谓词。
fn wait_bridge(env: &CtlEnv, predicate: impl Fn(&mozart_core::ctl::schema::BridgeStatus) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(bridge) = status_json(env).bridge {
            if predicate(&bridge) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn rejects_unknown_language_arguments() {
    let env = CtlEnv::new("langusage");
    assert_eq!(env.run(&["translate", "bogus"]).status.code(), Some(2));
    assert_eq!(env.run(&["speech", "bogus"]).status.code(), Some(2));
    assert_eq!(env.run(&["speech"]).status.code(), Some(2));
}

// ---- 文件/模型命令：桩 daemon 校验组消息、--json schema、退出码与 fetch 复制 ----

/// 桩 daemon：按命令号回固定应答，记录收到的请求（type + JSON 体）。
/// 不依赖真实 daemon/ffmpeg，精确控制 fetch 的结果路径与缺省名。
struct StubDaemon {
    requests: Arc<Mutex<Vec<(u16, Value)>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StubDaemon {
    fn start(socket: &Path, replies: Vec<(u16, Vec<u8>)>) -> Self {
        let listener = Seqpacket::bind(socket).unwrap();
        listener.listen(4).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                if listener
                    .wait_readable(Some(Duration::from_millis(50)))
                    .is_err()
                {
                    continue;
                }
                let Ok(conn) = listener.accept() else {
                    continue;
                };
                while let Ok(msg) = conn.recv(Some(Duration::from_secs(1))) {
                    let body = serde_json::from_slice(&msg.body).unwrap_or(Value::Null);
                    thread_requests
                        .lock()
                        .unwrap()
                        .push((msg.header.type_, body));
                    let reply = replies
                        .iter()
                        .find(|(type_, _)| *type_ == msg.header.type_)
                        .map(|(_, reply)| reply.clone())
                        .unwrap_or_else(|| {
                            error_body(ctl::CODE_UNKNOWN_COMMAND, "stub: unknown command")
                        });
                    if conn
                        .send(msg.header.type_, msg.header.request_id, &reply)
                        .is_err()
                    {
                        break;
                    }
                }
            }
        });
        Self {
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<(u16, Value)> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for StubDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn stdout_json(output: &Output) -> Value {
    assert_success(output);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout 不是 JSON：{err}\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn file_submit_builds_request_and_formats_reply() {
    let env = CtlEnv::new("file-submit");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_SUBMIT,
            ok_body(json!({"job_id": "job_1", "state": "queued", "queue_position": 1})),
        )],
    );

    let output = env.run(&["file", "submit", "/tmp/a.wav", "--model", "demo", "--json"]);
    let data = stdout_json(&output);
    assert_eq!(
        data,
        json!({"job_id": "job_1", "state": "queued", "queue_position": 1})
    );
    let requests = stub.requests();
    assert_eq!(requests[0].0, ctl::DAEMON_FILE_SUBMIT);
    assert_eq!(
        requests[0].1,
        json!({"path": "/tmp/a.wav", "model_id": "demo"})
    );

    // 缺省模型：model_id 为 null；人读输出带 job_id 与 state。
    let human = env.run(&["file", "submit", "/tmp/a.wav"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("job_1") && text.contains("queued"), "stdout: {text}");
    assert_eq!(
        stub.requests()[1].1,
        json!({"path": "/tmp/a.wav", "model_id": null})
    );
}

#[test]
fn file_cancel_rejection_exits_4() {
    let env = CtlEnv::new("file-cancel");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_CANCEL,
            error_body(ctl::CODE_INVALID_ARGUMENT, "unknown job_id: job_9"),
        )],
    );
    let output = env.run(&["file", "cancel", "job_9"]);
    assert_eq!(output.status.code(), Some(4), "stderr: {}", stderr_text(&output));
    assert!(stderr_text(&output).contains("InvalidArgument"));
    assert!(output.stdout.is_empty());
    assert_eq!(stub.requests()[0].1, json!({"job_id": "job_9"}));
}

#[test]
fn file_and_model_commands_unreachable_exit_3() {
    let env = CtlEnv::new("file-unreachable");
    for args in [
        vec!["file", "list"],
        vec!["file", "status", "job_1"],
        vec!["file", "submit", "/tmp/a.wav"],
        vec!["file", "fetch", "job_1"],
        vec!["file", "pause"],
        vec!["model", "list"],
    ] {
        let output = env.run(&args);
        assert_eq!(output.status.code(), Some(3), "args: {args:?}");
    }
}

#[test]
fn file_fetch_copies_result_to_output() {
    let env = CtlEnv::new("file-fetch");
    let source = env.dir.join("result.wav");
    std::fs::write(&source, b"wav-payload").unwrap();
    let dest = env.dir.join("out.wav");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_FETCH,
            ok_body(json!({
                "job_id": "job_1",
                "output_path": source.to_str().unwrap(),
                "name": "tone.wav",
            })),
        )],
    );

    let output = env.run(&[
        "file",
        "fetch",
        "job_1",
        "-o",
        dest.to_str().unwrap(),
        "--json",
    ]);
    let data = stdout_json(&output);
    assert_eq!(data["job_id"], "job_1");
    assert_eq!(data["output_path"], dest.to_str().unwrap());
    assert_eq!(std::fs::read(&dest).unwrap(), b"wav-payload");
    let requests = stub.requests();
    assert_eq!(requests[0].0, ctl::DAEMON_FILE_FETCH);
    assert_eq!(
        requests[0].1,
        json!({"job_id": "job_1", "output": dest.to_str().unwrap()})
    );
}

#[test]
fn file_fetch_default_name_lands_in_cwd() {
    let env = CtlEnv::new("file-fetch-default");
    let source = env.dir.join("result.wav");
    std::fs::write(&source, b"wav-payload").unwrap();
    let cwd = env.dir.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_FETCH,
            ok_body(json!({
                "job_id": "job_1",
                "output_path": source.to_str().unwrap(),
                "name": "tone.wav",
            })),
        )],
    );

    let output = env
        .command()
        .current_dir(&cwd)
        .args(["file", "fetch", "job_1", "--json"])
        .output()
        .unwrap();
    let data = stdout_json(&output);
    assert_eq!(data["output_path"], "tone.wav");
    assert_eq!(std::fs::read(cwd.join("tone.wav")).unwrap(), b"wav-payload");
    assert_eq!(stub.requests()[0].1, json!({"job_id": "job_1", "output": null}));
}

#[test]
fn file_fetch_refuses_to_clobber_existing_destination() {
    let env = CtlEnv::new("file-fetch-clobber");
    let source = env.dir.join("result.wav");
    std::fs::write(&source, b"wav-payload").unwrap();
    let dest = env.dir.join("out.wav");
    std::fs::write(&dest, b"user-data").unwrap();
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_FETCH,
            ok_body(json!({
                "job_id": "job_1",
                "output_path": source.to_str().unwrap(),
                "name": "tone.wav",
            })),
        )],
    );

    let output = env.run(&["file", "fetch", "job_1", "-o", dest.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr_text(&output));
    assert!(stderr_text(&output).contains("exists"));
    // 用户数据未被覆盖。
    assert_eq!(std::fs::read(&dest).unwrap(), b"user-data");
}

#[test]
fn file_fetch_same_file_is_idempotent() {
    let env = CtlEnv::new("file-fetch-same");
    let source = env.dir.join("result.wav");
    std::fs::write(&source, b"wav-payload").unwrap();
    // 硬链接：路径不同但同一 inode，视为已取回。
    let dest = env.dir.join("hardlink.wav");
    std::fs::hard_link(&source, &dest).unwrap();
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_FETCH,
            ok_body(json!({
                "job_id": "job_1",
                "output_path": source.to_str().unwrap(),
                "name": "tone.wav",
            })),
        )],
    );

    let output = env.run(&["file", "fetch", "job_1", "-o", dest.to_str().unwrap()]);
    assert_success(&output);
    assert_eq!(std::fs::read(&dest).unwrap(), b"wav-payload");
    // -o 指向结果文件自身同样幂等成功。
    let output = env.run(&["file", "fetch", "job_1", "-o", source.to_str().unwrap()]);
    assert_success(&output);
}

#[test]
fn file_fetch_rejects_dangling_symlink_destination() {
    let env = CtlEnv::new("file-fetch-dangling");
    let source = env.dir.join("result.wav");
    std::fs::write(&source, b"wav-payload").unwrap();
    // 悬空符号链接：dest 指向不存在的目标。旧代码 dest.exists() 跟随链接判为
    // 「不存在」，fs::copy 写穿链接在目标处落盘；新代码按已存在拒绝，不写穿。
    let link_target = env.dir.join("link-target.wav");
    let dest = env.dir.join("out.wav");
    std::os::unix::fs::symlink(&link_target, &dest).unwrap();
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_FETCH,
            ok_body(json!({
                "job_id": "job_1",
                "output_path": source.to_str().unwrap(),
                "name": "tone.wav",
            })),
        )],
    );

    let output = env.run(&["file", "fetch", "job_1", "-o", dest.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr_text(&output));
    assert!(stderr_text(&output).contains("exists"), "stderr: {}", stderr_text(&output));
    // 未写穿链接：目标处不应出现文件，dest 仍是悬空链接。
    assert!(!link_target.exists(), "fetch 写穿了悬空符号链接");
    assert!(dest.symlink_metadata().unwrap().file_type().is_symlink());
    assert!(std::fs::metadata(&dest).is_err());
}

#[test]
fn file_fetch_missing_source_exits_1() {
    let env = CtlEnv::new("file-fetch-missing");
    let gone = env.dir.join("gone.wav");
    let dest = env.dir.join("out.wav");
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_FETCH,
            ok_body(json!({
                "job_id": "job_1",
                "output_path": gone.to_str().unwrap(),
                "name": "tone.wav",
            })),
        )],
    );

    let output = env.run(&["file", "fetch", "job_1", "-o", dest.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1), "stderr: {}", stderr_text(&output));
    assert!(!dest.exists());
}

#[test]
fn file_fetch_rejection_exits_4() {
    let env = CtlEnv::new("file-fetch-reject");
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_FILE_FETCH,
            error_body(ctl::CODE_NOT_READY, "result not available: job job_1 not completed"),
        )],
    );
    let output = env.run(&["file", "fetch", "job_1"]);
    assert_eq!(output.status.code(), Some(4), "stderr: {}", stderr_text(&output));
    assert!(stderr_text(&output).contains("result not available"));
}

#[test]
fn file_status_and_list_render_job_snapshots() {
    let env = CtlEnv::new("file-status");
    let completed = json!({
        "job_id": "job_1", "name": "tone.wav", "model_id": "demo",
        "state": "completed",
        "progress": {"stage": "publish", "percent": 100, "blocks_done": null, "blocks_total": null},
        "error": null, "result_ready": true, "created_unix_ms": 1_700_000_000_000u64
    });
    let processing = json!({
        "job_id": "job_2", "name": "song.mp3", "model_id": "demo",
        "state": "processing",
        "progress": {"stage": "infer", "percent": 60, "blocks_done": 12, "blocks_total": 20},
        "error": null, "result_ready": false, "created_unix_ms": 1_700_000_000_001u64
    });
    let stub = StubDaemon::start(
        &env.socket(),
        vec![
            (ctl::DAEMON_FILE_STATUS, ok_body(completed.clone())),
            (
                ctl::DAEMON_FILE_LIST,
                ok_body(json!({"jobs": [processing, completed], "paused": true})),
            ),
        ],
    );

    let status = env.run(&["file", "status", "job_1", "--json"]);
    let job: FileJob = serde_json::from_value(stdout_json(&status)).unwrap();
    assert_eq!(job.state, FileJobState::Completed);
    assert!(job.result_ready);
    assert_eq!(stub.requests()[0].1, json!({"job_id": "job_1"}));

    let human = env.run(&["file", "status", "job_1"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("completed") && text.contains("ready"), "stdout: {text}");

    let list = env.run(&["file", "list", "--json"]);
    let data = stdout_json(&list);
    assert_eq!(data["paused"], true);
    let jobs: Vec<FileJob> = serde_json::from_value(data["jobs"].clone()).unwrap();
    assert_eq!(jobs.len(), 2);
    // 请求顺序：status(--json)、status(人读)、list(--json)、list(人读)。
    assert_eq!(stub.requests()[2].0, ctl::DAEMON_FILE_LIST);

    let human = env.run(&["file", "list"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.contains("job_2") && text.contains("processing") && text.contains("60%"),
        "stdout: {text}"
    );
    assert!(text.contains("queue paused"), "stdout: {text}");
}

#[test]
fn file_status_shows_error() {
    let env = CtlEnv::new("file-status-error");
    let failed = json!({
        "job_id": "job_1", "name": "tone.wav", "model_id": "demo",
        "state": "failed",
        "progress": {"stage": "decode", "percent": 0, "blocks_done": null, "blocks_total": null},
        "error": "decode failed", "result_ready": false, "created_unix_ms": 1_700_000_000_000u64
    });
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(ctl::DAEMON_FILE_STATUS, ok_body(failed))],
    );
    let output = env.run(&["file", "status", "job_1"]);
    assert_success(&output);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("failed") && text.contains("decode failed"), "stdout: {text}");
}

#[test]
fn file_pause_and_resume_report_queue_flag() {
    let env = CtlEnv::new("file-pause");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![
            (ctl::DAEMON_FILE_PAUSE, ok_body(json!({"paused": true}))),
            (ctl::DAEMON_FILE_RESUME, ok_body(json!({"paused": false}))),
        ],
    );
    let pause = env.run(&["file", "pause", "--json"]);
    assert_eq!(stdout_json(&pause), json!({"paused": true}));
    let resume = env.run(&["file", "resume"]);
    assert_success(&resume);
    assert!(String::from_utf8_lossy(&resume.stdout).contains("running"));
    let requests = stub.requests();
    assert_eq!(requests[0].0, ctl::DAEMON_FILE_PAUSE);
    assert_eq!(requests[0].1, json!({}));
    assert_eq!(requests[1].0, ctl::DAEMON_FILE_RESUME);
}

#[test]
fn model_list_json_and_table() {
    let env = CtlEnv::new("model-list");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_MODEL_LIST,
            ok_body(json!({"models": [
                {"id": "demo", "exists": true, "loaded": true},
                {"id": "other", "exists": false, "loaded": false},
            ]})),
        )],
    );
    let output = env.run(&["model", "list", "--json"]);
    let data = stdout_json(&output);
    let models: Vec<ModelEntry> = serde_json::from_value(data["models"].clone()).unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "demo");
    assert!(models[0].loaded);
    assert_eq!(stub.requests()[0].0, ctl::DAEMON_MODEL_LIST);
    assert_eq!(stub.requests()[0].1, json!({}));

    let human = env.run(&["model", "list"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("demo") && text.contains("other"), "stdout: {text}");
    assert!(text.contains("yes") && text.contains("no"), "stdout: {text}");
}

#[test]
fn model_list_available_filters_missing_assets() {
    let env = CtlEnv::new("model-available");
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_MODEL_LIST,
            ok_body(json!({"models": [
                {"id": "demo", "exists": true, "loaded": true},
                {"id": "other", "exists": false, "loaded": false},
            ]})),
        )],
    );
    // --available 只留资产存在的条目，JSON 与人读同一口径。
    let data = stdout_json(&env.run(&["model", "list", "--available", "--json"]));
    let models: Vec<ModelEntry> = serde_json::from_value(data["models"].clone()).unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "demo");

    let human = env.run(&["model", "list", "--available"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("demo"), "stdout: {text}");
    assert!(!text.contains("other"), "stdout: {text}");
}

#[test]
fn model_list_available_empty_renders_no_models() {
    let env = CtlEnv::new("model-available-empty");
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_MODEL_LIST,
            ok_body(json!({"models": [
                {"id": "other", "exists": false, "loaded": false},
            ]})),
        )],
    );
    let data = stdout_json(&env.run(&["model", "list", "--available", "--json"]));
    assert_eq!(data, json!({"models": []}));
    let human = env.run(&["model", "list", "--available"]);
    assert_success(&human);
    assert!(String::from_utf8_lossy(&human.stdout).contains("no models"));
}

#[test]
fn rejects_unknown_file_and_model_arguments() {
    let env = CtlEnv::new("file-usage");
    for args in [
        vec!["file"],
        vec!["file", "bogus"],
        vec!["file", "submit"],
        vec!["file", "fetch"],
        vec!["file", "cancel"],
        vec!["file", "status"],
        vec!["model"],
        vec!["model", "bogus"],
    ] {
        assert_eq!(env.run(&args).status.code(), Some(2), "args: {args:?}");
    }
    assert_success(&env.run(&["file", "--help"]));
    assert_success(&env.run(&["file", "fetch", "--help"]));
    assert_success(&env.run(&["model", "list", "--help"]));
}

// ---- 文件命令：真实 daemon + 协议桩端到端 ----

#[test]
fn file_commands_round_trip_with_daemon() {
    let env = CtlEnv::new("file-flow");
    assert_success(&env.run(&["up"]));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = status_json(&env);
        if status.rvc.is_some() && status.processes.rvc.state == ProcessState::Running {
            break;
        }
        assert!(Instant::now() < deadline, "rvc did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }

    // model list 转发 rvc ListModels。
    let models = stdout_json(&env.run(&["model", "list", "--json"]));
    assert!(models["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|model| model["id"] == "demo"));

    // 暂停入队：占位源不启动数据面，无需 ffmpeg。
    assert_success(&env.run(&["file", "pause"]));
    let src = env.dir.join("a.wav");
    std::fs::write(&src, b"riff-placeholder").unwrap();
    let submit = stdout_json(&env.run(&[
        "file",
        "submit",
        src.to_str().unwrap(),
        "--model",
        "demo",
        "--json",
    ]));
    let job_id = submit["job_id"].as_str().unwrap().to_string();
    assert_eq!(submit["state"], "queued");

    let job: FileJob =
        serde_json::from_value(stdout_json(&env.run(&["file", "status", &job_id, "--json"])))
            .unwrap();
    assert_eq!(job.state, FileJobState::Queued);
    assert_eq!(job.name, "a.wav");

    let list = stdout_json(&env.run(&["file", "list", "--json"]));
    assert_eq!(list["paused"], true);
    assert!(list["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|job| job["job_id"] == job_id));

    // 未完成取结果 → 拒绝（exit 4）。
    let fetch = env.run(&["file", "fetch", &job_id]);
    assert_eq!(fetch.status.code(), Some(4), "stderr: {}", stderr_text(&fetch));

    let cancel = stdout_json(&env.run(&["file", "cancel", &job_id, "--json"]));
    assert_eq!(cancel["state"], "cancelled");
    // 终态再取消 → 拒绝。
    assert_eq!(env.run(&["file", "cancel", &job_id]).status.code(), Some(4));
    assert_success(&env.run(&["file", "resume"]));
}

// ---- restart / device list：桩 daemon 校验组消息与 --json，真实 daemon 端到端 ----

#[test]
fn restart_builds_request_and_formats_reply() {
    let env = CtlEnv::new("restart");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_RESTART,
            ok_body(json!({"service": "rvc", "state": "restarting"})),
        )],
    );

    let output = env.run(&["restart", "rvc", "--json"]);
    assert_eq!(
        stdout_json(&output),
        json!({"service": "rvc", "state": "restarting"})
    );
    assert_eq!(stub.requests()[0].0, ctl::DAEMON_RESTART);
    assert_eq!(stub.requests()[0].1, json!({"service": "rvc"}));

    let human = env.run(&["restart", "pre"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("pre: restarting"), "stdout: {text}");
    assert_eq!(stub.requests()[1].1, json!({"service": "pre"}));
}

#[test]
fn device_list_json_and_table() {
    let env = CtlEnv::new("device-list");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_DEVICE_LIST,
            ok_body(json!({"devices": [
                {"id": "hw:0,0", "label": "Loopback Capture", "kind": "capture"},
                {"id": "hw:0,0", "label": "Loopback Playback", "kind": "playback"},
            ]})),
        )],
    );

    let output = env.run(&["device", "list", "--json"]);
    let data = stdout_json(&output);
    let devices: Vec<DeviceEntry> = serde_json::from_value(data["devices"].clone()).unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].kind, "capture");
    assert_eq!(stub.requests()[0].0, ctl::DAEMON_DEVICE_LIST);
    assert_eq!(stub.requests()[0].1, json!({"all": false}));

    let human = env.run(&["device", "list"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.contains("hw:0,0") && text.contains("capture") && text.contains("playback"),
        "stdout: {text}"
    );
    assert!(text.contains("Loopback Capture"), "stdout: {text}");
}

#[test]
fn device_list_all_flag_forwarded() {
    let env = CtlEnv::new("device-all");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(ctl::DAEMON_DEVICE_LIST, ok_body(json!({"devices": []})))],
    );
    assert_success(&env.run(&["device", "list", "--all", "--json"]));
    assert_eq!(stub.requests()[0].1, json!({"all": true}));
}

#[test]
fn config_set_builds_request_and_restart_hint() {
    let env = CtlEnv::new("config-set");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_CONFIG_SET,
            ok_body(json!({
                "key": "pre.capture_device",
                "value": "plughw:CARD=X,DEV=0",
                "restart_required": true,
                "affected": ["pre"],
            })),
        )],
    );
    let output = env.run(&[
        "config", "set", "pre.capture_device", "plughw:CARD=X,DEV=0", "--json",
    ]);
    assert_eq!(stdout_json(&output)["restart_required"], json!(true));
    assert_eq!(stub.requests()[0].0, ctl::DAEMON_CONFIG_SET);
    assert_eq!(
        stub.requests()[0].1,
        json!({"key": "pre.capture_device", "value": "plughw:CARD=X,DEV=0"})
    );

    let human = env.run(&["config", "set", "pre.capture_device", "plughw:CARD=X,DEV=0"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("restart pre"), "stdout: {text}");
}

#[test]
fn config_set_manual_params_sends_the_boolean_as_a_string() {
    let env = CtlEnv::new("config-set-manual");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(ctl::DAEMON_CONFIG_SET, ok_body(json!({
            "key": "rvc.manual_params", "value": "true", "restart_required": false, "affected": [],
        })))],
    );
    let output = env.run(&["config", "set", "rvc.manual_params", "true", "--json"]);
    assert_success(&output);
    assert_eq!(stdout_json(&output)["restart_required"], false);
    assert_eq!(stub.requests()[0], (ctl::DAEMON_CONFIG_SET, json!({"key": "rvc.manual_params", "value": "true"})));
}

#[test]
fn config_get_builds_request() {
    let env = CtlEnv::new("config-get");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(ctl::DAEMON_CONFIG_GET, ok_body(json!({"value": "default"})))],
    );
    let output = env.run(&["config", "get", "pre.capture_device", "--json"]);
    assert_eq!(stdout_json(&output)["value"], json!("default"));
    assert_eq!(stub.requests()[0].1, json!({"key": "pre.capture_device"}));

    // 旧 daemon 无 pending_restart_keys：人读输出只有值，不追加提示。
    let human = env.run(&["config", "get", "pre.capture_device"]);
    assert_success(&human);
    assert_eq!(String::from_utf8_lossy(&human.stdout), "\"default\"\n");
}

/// 键级待重启标记：值原样打印，提示追加在值后；单键查询只提示该键。
#[test]
fn config_get_appends_pending_restart_keys() {
    let env = CtlEnv::new("config-get-pending");
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_CONFIG_GET,
            ok_body(json!({
                "value": "plughw:CARD=X,DEV=0",
                "pending_restart_keys": ["pre.capture_device", "pre.playback_device"],
            })),
        )],
    );

    let json = env.run(&["config", "get", "pre.capture_device", "--json"]);
    assert_success(&json);
    assert_eq!(
        stdout_json(&json)["pending_restart_keys"],
        json!(["pre.capture_device", "pre.playback_device"])
    );

    let hit = env.run(&["config", "get", "pre.capture_device"]);
    assert_success(&hit);
    let text = String::from_utf8_lossy(&hit.stdout);
    assert!(
        text.starts_with("\"plughw:CARD=X,DEV=0\"\n"),
        "值须原样在前：{text}"
    );
    assert!(
        text.contains("pending  pre.capture_device（待重启：mozart-ctl restart 生效）"),
        "stdout: {text}"
    );
    assert!(
        !text.contains("pre.playback_device"),
        "单键查询只提示该键：{text}"
    );

    let miss = env.run(&["config", "get", "rvc.pitch_shift"]);
    assert_success(&miss);
    assert!(
        !String::from_utf8_lossy(&miss.stdout).contains("pending"),
        "该键不待重启时不追加提示"
    );

    let all = env.run(&["config", "get"]);
    assert_success(&all);
    let text = String::from_utf8_lossy(&all.stdout);
    assert!(
        text.contains(
            "pending  pre.capture_device pre.playback_device（待重启：mozart-ctl restart 生效）"
        ),
        "整份基线列出全部待重启键：{text}"
    );
}

/// 按段查询（`config get pre`）须提示该段下的待重启键，别的段不提示。
#[test]
fn config_get_section_read_marks_child_keys() {
    let env = CtlEnv::new("config-get-section");
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_CONFIG_GET,
            ok_body(json!({
                "value": {"capture_device": "plughw:CARD=X,DEV=0"},
                "pending_restart_keys": ["pre.capture_device"],
            })),
        )],
    );

    let section = env.run(&["config", "get", "pre"]);
    assert_success(&section);
    let text = String::from_utf8_lossy(&section.stdout);
    assert!(
        text.contains("pending  pre.capture_device（待重启：mozart-ctl restart 生效）"),
        "按段查询须提示段下待重启键：{text}"
    );

    let other = env.run(&["config", "get", "rvc"]);
    assert_success(&other);
    assert!(
        !String::from_utf8_lossy(&other.stdout).contains("pending"),
        "别的段不提示"
    );
}

/// 字段类型错属契约破坏：报错，不静默当「无待重启」。
#[test]
fn config_get_rejects_malformed_pending_field() {
    let env = CtlEnv::new("config-get-bad-pending");
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_CONFIG_GET,
            ok_body(json!({"value": "x", "pending_restart_keys": "pre.capture_device"})),
        )],
    );
    let out = env.run(&["config", "get", "pre.capture_device"]);
    assert_eq!(out.status.code(), Some(1), "字段类型错须报错");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("pending_restart_keys"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn device_use_sends_kind_device_and_renders_output() {
    let env = CtlEnv::new("device-use");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![
            (
                ctl::DAEMON_DEVICE_USE,
                ok_body(json!({
                    "kind": "capture",
                    "device": "plughw:CARD=MIC,DEV=0",
                    "previous_device": "default"
                })),
            ),
            (
                ctl::DAEMON_DEVICE_USE,
                ok_body(json!({
                    "kind": "playback",
                    "device": "plughw:CARD=APE,DEV=0",
                    "previous_device": "default"
                })),
            ),
        ],
    );
    let json_out = env.run(&["device", "use", "capture", "plughw:CARD=MIC,DEV=0", "--json"]);
    assert_success(&json_out);
    assert_eq!(
        stdout_json(&json_out),
        json!({
            "kind": "capture",
            "device": "plughw:CARD=MIC,DEV=0",
            "previous_device": "default"
        })
    );
    let human_out = env.run(&["device", "use", "playback", "plughw:CARD=APE,DEV=0"]);
    assert_success(&human_out);
    assert!(
        String::from_utf8_lossy(&human_out.stdout)
            .contains("playback device switched: default -> plughw:CARD=APE,DEV=0")
    );
    let requests = stub.requests();
    assert_eq!(
        requests[0],
        (
            ctl::DAEMON_DEVICE_USE,
            json!({"kind": "capture", "device": "plughw:CARD=MIC,DEV=0"})
        )
    );
    assert_eq!(
        requests[1],
        (
            ctl::DAEMON_DEVICE_USE,
            json!({"kind": "playback", "device": "plughw:CARD=APE,DEV=0"})
        )
    );
}

#[test]
fn device_list_empty_renders_no_devices() {
    let env = CtlEnv::new("device-empty");
    let _stub = StubDaemon::start(
        &env.socket(),
        vec![(ctl::DAEMON_DEVICE_LIST, ok_body(json!({"devices": []})))],
    );
    let output = env.run(&["device", "list", "--json"]);
    assert_eq!(stdout_json(&output), json!({"devices": []}));
    let human = env.run(&["device", "list"]);
    assert_success(&human);
    assert!(String::from_utf8_lossy(&human.stdout).contains("no devices"));
}

#[test]
fn restart_and_device_unreachable_exit_3() {
    let env = CtlEnv::new("control-unreachable");
    for args in [vec!["restart", "rvc"], vec!["device", "list"]] {
        let output = env.run(&args);
        assert_eq!(output.status.code(), Some(3), "args: {args:?}");
    }
}

#[test]
fn rejects_unknown_restart_and_device_arguments() {
    let env = CtlEnv::new("control-usage");
    for args in [
        vec!["restart"],
        vec!["restart", "bogus"],
        vec!["device"],
        vec!["device", "bogus"],
    ] {
        assert_eq!(env.run(&args).status.code(), Some(2), "args: {args:?}");
    }
    assert_success(&env.run(&["restart", "--help"]));
    assert_success(&env.run(&["device", "list", "--help"]));
}

#[test]
fn restart_and_device_round_trip_with_daemon() {
    let env = CtlEnv::new("control-flow");
    assert_success(&env.run(&["up"]));
    let deadline = Instant::now() + Duration::from_secs(5);
    let old_pid = loop {
        let status = status_json(&env);
        if status.rvc.is_some() && status.processes.rvc.state == ProcessState::Running {
            break status.processes.rvc.pid.unwrap();
        }
        assert!(Instant::now() < deadline, "rvc did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    };

    let restart = stdout_json(&env.run(&["restart", "rvc", "--json"]));
    assert_eq!(restart["service"], "rvc");
    assert_eq!(restart["state"], "restarting");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = status_json(&env);
        if status.processes.rvc.state == ProcessState::Running
            && status.processes.rvc.pid.is_some_and(|pid| pid != old_pid)
        {
            break;
        }
        assert!(Instant::now() < deadline, "rvc was not restarted");
        std::thread::sleep(Duration::from_millis(50));
    }

    // 设备清单来自 daemon 的 ALSA 枚举；主机可能无声卡，容忍空数组。
    let devices = stdout_json(&env.run(&["device", "list", "--json"]));
    assert!(devices["devices"].is_array());
}

// ---- 模型管理全套子命令（SPEC-13）：桩 daemon 校验请求信封、确认守卫、JSON 与表格渲染 ----

#[test]
fn model_import_requires_yes_non_interactively_and_sends_full_envelope() {
    let env = CtlEnv::new("model-import-cli");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![(
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            ok_body(json!({
                "job_id": "import_42",
                "model_id": "frieren-40k",
                "state": "running"
            })),
        )],
    );

    // 非交互终端未传 --yes：直接退出码 2，且不得联系 daemon。
    let missing_yes = env.run(&["model", "import", "voice.zip"]);
    assert_eq!(
        missing_yes.status.code(),
        Some(2),
        "stderr: {}",
        stderr_text(&missing_yes)
    );
    assert!(stub.requests().is_empty(), "无确认时不得发请求给 daemon");

    // 传入相对路径与全量元数据选项，应解析为绝对路径并带上 confirm_stop_services=true。
    let cwd = env.dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let json_out = env
        .command()
        .current_dir(&cwd)
        .args([
            "model",
            "import",
            "voice.zip",
            "--index",
            "voice.index",
            "--id",
            "frieren-40k",
            "--name",
            "芙莉莲",
            "--tag",
            "动漫",
            "--tag",
            "40k",
            "--note",
            "轻柔女声",
            "--voice-hint",
            "female",
            "--source",
            "自备素材",
            "--avatar",
            "face.png",
            "--yes",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        stdout_json(&json_out),
        json!({"job_id": "import_42", "model_id": "frieren-40k", "state": "running"})
    );

    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, ctl::DAEMON_MODEL_IMPORT_SUBMIT);
    assert_eq!(
        reqs[0].1,
        json!({
            "source_path": cwd.join("voice.zip").to_string_lossy(),
            "index_path": cwd.join("voice.index").to_string_lossy(),
            "model_id": "frieren-40k",
            "meta": {
                "display_name": "芙莉莲",
                "tags": ["动漫", "40k"],
                "note": "轻柔女声",
                "voice_hint": "female",
                "source": "自备素材"
            },
            "avatar_path": cwd.join("face.png").to_string_lossy(),
            "confirm_stop_services": true
        })
    );

    let human = env.run(&["model", "import", "/tmp/voice.pth", "--yes"]);
    assert_success(&human);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.contains("import_42") && text.contains("frieren-40k") && text.contains("running"),
        "stdout: {text}"
    );
}

#[test]
fn model_import_status_and_cancel_round_trip() {
    let env = CtlEnv::new("model-import-ctl");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![
            (
                ctl::DAEMON_MODEL_IMPORT_STATUS,
                ok_body(json!({
                    "available": true,
                    "unavailable_reason": null,
                    "state": "running",
                    "job_id": "import_9",
                    "model_id": "frieren-40k",
                    "display_name": "芙莉莲",
                    "stage": "compiling_realtime",
                    "percent": 60,
                    "error": null,
                    "max_upload_bytes": 536870912u64
                })),
            ),
            (
                ctl::DAEMON_MODEL_IMPORT_CANCEL,
                ok_body(json!({
                    "job_id": "import_9",
                    "state": "cancelling"
                })),
            ),
        ],
    );

    let st_json = env.run(&["model", "import-status", "--json"]);
    assert_eq!(stdout_json(&st_json)["stage"], "compiling_realtime");
    let st_human = env.run(&["model", "import-status"]);
    assert_success(&st_human);
    let text = String::from_utf8_lossy(&st_human.stdout);
    assert!(
        text.contains("available yes")
            && text.contains("compiling_realtime 60%")
            && text.contains("frieren-40k (芙莉莲)"),
        "stdout: {text}"
    );

    let cancel_json = env.run(&["model", "import-cancel", "--job-id", "import_9", "--json"]);
    assert_eq!(
        stdout_json(&cancel_json),
        json!({"job_id": "import_9", "state": "cancelling"})
    );
    let cancel_human = env.run(&["model", "import-cancel"]);
    assert_success(&cancel_human);
    assert!(String::from_utf8_lossy(&cancel_human.stdout).contains("cancelling"));

    let reqs = stub.requests();
    assert_eq!(reqs[0], (ctl::DAEMON_MODEL_IMPORT_STATUS, json!({})));
    assert_eq!(
        reqs[2],
        (ctl::DAEMON_MODEL_IMPORT_CANCEL, json!({"job_id": "import_9"}))
    );
    assert_eq!(reqs[3], (ctl::DAEMON_MODEL_IMPORT_CANCEL, json!({})));
}

#[test]
fn model_meta_and_avatar_commands_serialize_and_render() {
    let env = CtlEnv::new("model-meta-cli");
    let meta_reply = json!({
        "model_id": "demo",
        "meta": {
            "version": 1,
            "display_name": "示例角色",
            "tags": ["动漫", "48k"],
            "note": "柔和女声",
            "voice_hint": "female",
            "source": "自备素材",
            "avatar": {
                "file": "avatar.png",
                "mime": "image/png",
                "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            },
            "updated_at": "2026-12-04T12:00:00Z"
        }
    });
    let stub = StubDaemon::start(
        &env.socket(),
        vec![
            (ctl::DAEMON_MODEL_META_GET, ok_body(meta_reply.clone())),
            (ctl::DAEMON_MODEL_META_SET, ok_body(meta_reply)),
        ],
    );

    // meta set 未传任何修改项必须退出码 2 且不发请求。
    let empty_set = env.run(&["model", "meta", "set", "demo"]);
    assert_eq!(empty_set.status.code(), Some(2));
    assert!(stub.requests().is_empty());

    let get_human = env.run(&["model", "meta", "get", "demo"]);
    assert_success(&get_human);
    let text = String::from_utf8_lossy(&get_human.stdout);
    assert!(
        text.contains("示例角色")
            && text.contains("动漫, 48k")
            && text.contains("female")
            && text.contains("avatar.png (image/png)"),
        "stdout: {text}"
    );

    let set_json = env.run(&[
        "model",
        "meta",
        "set",
        "demo",
        "--name",
        "示例角色",
        "--clear-tags",
        "--voice-hint",
        "",
        "--json",
    ]);
    assert_eq!(stdout_json(&set_json)["model_id"], "demo");

    let cwd = env.dir.join("imgcwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let avatar_set = env
        .command()
        .current_dir(&cwd)
        .args(["model", "avatar", "set", "demo", "pic.png"])
        .output()
        .unwrap();
    assert_success(&avatar_set);
    assert!(
        String::from_utf8_lossy(&avatar_set.stdout).contains("avatar updated: demo (avatar.png, image/png)")
    );

    let avatar_clear = env.run(&["model", "avatar", "clear", "demo", "--json"]);
    assert_eq!(stdout_json(&avatar_clear)["model_id"], "demo");

    let reqs = stub.requests();
    assert_eq!(reqs[0], (ctl::DAEMON_MODEL_META_GET, json!({"model_id": "demo"})));
    assert_eq!(
        reqs[1],
        (
            ctl::DAEMON_MODEL_META_SET,
            json!({
                "model_id": "demo",
                "display_name": "示例角色",
                "tags": [],
                "voice_hint": null,
                "clear_avatar": false
            })
        )
    );
    assert_eq!(
        reqs[2],
        (
            ctl::DAEMON_MODEL_META_SET,
            json!({
                "model_id": "demo",
                "avatar_path": cwd.join("pic.png").to_string_lossy(),
                "clear_avatar": false
            })
        )
    );
    assert_eq!(
        reqs[3],
        (
            ctl::DAEMON_MODEL_META_SET,
            json!({
                "model_id": "demo",
                "clear_avatar": true
            })
        )
    );
}

#[test]
fn model_remove_reload_and_enriched_list_render() {
    let env = CtlEnv::new("model-remove-reload");
    let stub = StubDaemon::start(
        &env.socket(),
        vec![
            (
                ctl::DAEMON_MODEL_REMOVE,
                ok_body(json!({"model_id": "old-voice", "deleted_files": true})),
            ),
            (ctl::DAEMON_MODEL_RELOAD, ok_body(json!({"count": 3}))),
            (
                ctl::DAEMON_MODEL_LIST,
                ok_body(json!({"models": [{
                    "id": "frieren-40k",
                    "exists": true,
                    "loaded": true,
                    "meta": {
                        "display_name": "芙莉莲",
                        "tags": ["动漫"],
                        "note": null,
                        "voice_hint": "female",
                        "source": null,
                        "avatar_version": null
                    },
                    "capabilities": {
                        "sample_rate": 40000,
                        "has_realtime": true,
                        "has_file": true,
                        "has_sculptor": false
                    }
                }]})),
            ),
        ],
    );

    // model remove 非交互未传 --yes 退出码 2 且不联系 daemon。
    let no_yes = env.run(&["model", "remove", "old-voice"]);
    assert_eq!(no_yes.status.code(), Some(2));
    assert!(stub.requests().is_empty());

    let rm_human = env.run(&["model", "remove", "old-voice", "--yes"]);
    assert_success(&rm_human);
    assert!(
        String::from_utf8_lossy(&rm_human.stdout)
            .contains("model removed: old-voice (files deleted: yes)")
    );
    let rm_json = env.run(&["model", "remove", "old-voice", "--yes", "--json"]);
    assert_eq!(
        stdout_json(&rm_json),
        json!({"model_id": "old-voice", "deleted_files": true})
    );

    let reload_human = env.run(&["model", "reload"]);
    assert_success(&reload_human);
    assert!(String::from_utf8_lossy(&reload_human.stdout).contains("models reloaded: 3"));
    let reload_json = env.run(&["model", "reload", "--json"]);
    assert_eq!(stdout_json(&reload_json), json!({"count": 3}));

    let list_human = env.run(&["model", "list"]);
    assert_success(&list_human);
    let text = String::from_utf8_lossy(&list_human.stdout);
    assert!(
        text.contains("frieren-40k") && text.contains("芙莉莲") && text.contains("40k,rt,file"),
        "stdout: {text}"
    );
    let list_json = stdout_json(&env.run(&["model", "list", "--json"]));
    assert_eq!(list_json["models"][0]["meta"]["display_name"], "芙莉莲");
    assert_eq!(list_json["models"][0]["capabilities"]["sample_rate"], 40000);

    let reqs = stub.requests();
    assert_eq!(
        reqs[0],
        (ctl::DAEMON_MODEL_REMOVE, json!({"model_id": "old-voice"}))
    );
    assert_eq!(reqs[2], (ctl::DAEMON_MODEL_RELOAD, json!({})));
}
