//! 进程级集成测试（stub 模式，无需 sherpa 库）：spawn mozart-tts 二进制，
//! 控制面 Hello/GetStatus，任务面提交/受理应答，输出帧计数，SIGTERM 收尾。
//! v1 输出侧 pre 绑定 tts-out.sock、TTS 连接发送：用例先绑定接收方模拟 pre，
//! 验证 OutputFrame 逐帧送达；音频内容正确性由 resample/output 单元测试钉住。

use mozart_core::ctl::{self, Seqpacket};
use mozart_core::dgram::FrameSocket;
use mozart_core::SpeechFrame;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// 子进程守卫：断言失败也不留孤儿进程。
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 用例独立运行目录（pid + 序号防并行碰撞）。
fn run_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mozart-tts-proc-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 写配置并拉起进程；tts_extra 追加 [tts] 段键值。
fn spawn_tts(dir: &Path, tts_extra: &str) -> ChildGuard {
    spawn_tts_args(dir, tts_extra, &[])
}

fn spawn_tts_args(dir: &Path, tts_extra: &str, extra_args: &[&str]) -> ChildGuard {
    let config = dir.join("mozart.toml");
    std::fs::write(
        &config,
        format!(
            "[daemon]\nrun_dir = \"{}\"\n[tts]\nthreads = 1\n{tts_extra}",
            dir.display()
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_mozart-tts"));
    command
        .arg("--socket")
        .arg(dir.join("tts.sock"))
        .arg("--config")
        .arg(&config);
    for arg in extra_args {
        command.arg(arg);
    }
    command
        .env_remove("MOZART_CONFIG")
        .env_remove("MOZART_RUN_DIR")
        .env("MOZART_TTS_STUB", "1");
    ChildGuard(command.spawn().expect("启动 mozart-tts"))
}

/// 控制面原始请求：返回完整信封。
fn call_raw(conn: &Seqpacket, type_: u16, request_id: u32, body: &[u8]) -> Value {
    conn.send(type_, request_id, body).unwrap();
    let reply = conn.recv(Some(Duration::from_secs(5))).unwrap();
    let reply_type = reply.header.type_;
    let reply_request = reply.header.request_id;
    assert_eq!(reply_type, type_);
    assert_eq!(reply_request, request_id);
    serde_json::from_slice(&reply.body).unwrap()
}

fn wait_until(what: &str, timeout: Duration, pred: impl Fn() -> bool) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 两个绑定 socket 就绪（控制面 + 任务面）。输出面 tts-out.sock 由接收方
/// （pre 或本用例）绑定，TTS 惰性连接，不在 TTS 侧创建。
fn wait_sockets(dir: &Path) {
    wait_until("socket 就绪", Duration::from_secs(5), || {
        dir.join("tts.sock").exists() && dir.join("tts-jobs.sock").exists()
    });
}

/// 控制面请求：回 ok 信封的 data。
fn call_ok(conn: &Seqpacket, type_: u16, request_id: u32) -> Value {
    conn.send(type_, request_id, b"").unwrap();
    let reply = conn.recv(Some(Duration::from_secs(2))).unwrap();
    let reply_type = reply.header.type_;
    let reply_request = reply.header.request_id;
    assert_eq!(reply_type, type_);
    assert_eq!(reply_request, request_id);
    let envelope: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(envelope["status"], "ok", "控制应答：{envelope}");
    envelope["data"].clone()
}

fn get_status(conn: &Seqpacket) -> Value {
    call_ok(conn, ctl::TTS_GET_STATUS, 1)
}

/// 任务面提交：回标准信封（type 回显请求号），校验命令号与 request_id 回显。
fn submit_job(conn: &Seqpacket, request_id: u32, body: &Value) -> Value {
    let bytes = serde_json::to_vec(body).unwrap();
    conn.send(ctl::TTS_JOB_SUBMIT, request_id, &bytes).unwrap();
    let reply = conn.recv(Some(Duration::from_secs(2))).unwrap();
    let reply_type = reply.header.type_;
    let reply_request = reply.header.request_id;
    assert_eq!(reply_type, ctl::TTS_JOB_SUBMIT);
    assert_eq!(reply_request, request_id);
    serde_json::from_slice(&reply.body).expect("受理应答是 JSON")
}

fn sigterm(child: &Child) {
    // SAFETY: kill 只发信号；pid 来自本用例 spawn 的子进程。
    let rc = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "SIGTERM: {}", std::io::Error::last_os_error());
}

/// 限时等待退出，返回退出状态。
fn wait_exit(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "SIGTERM 后未在时限内退出");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 生成 16-bit PCM 单声道 WAV（参考音色夹具）。
fn write_wav(path: &Path, rate: u32, samples: &[i16]) {
    let data: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    std::fs::write(path, out).unwrap();
}

#[test]
fn stub_process_control_and_clean_exit() {
    let dir = run_dir("plain");
    let mut child = spawn_tts(&dir, "");
    wait_sockets(&dir);

    let control = Seqpacket::connect(&dir.join("tts.sock")).unwrap();
    let hello = call_ok(&control, ctl::TTS_HELLO, 7);
    assert!(hello["version"].as_str().is_some());

    wait_until("模型加载", Duration::from_secs(5), || {
        get_status(&control)["model_loaded"] == true
    });
    let status = get_status(&control);
    assert_eq!(status["state"], "idle");
    assert_eq!(status["synthesized"], 0);
    assert_eq!(status["failed"], 0);
    assert_eq!(status["skipped"], 0);
    assert_eq!(status["queue_depth"], 0);
    assert_eq!(status["frames_out"], 0);
    assert_eq!(status["output_dropped"], 0);
    assert_eq!(status["last_error"], Value::Null);

    // SIGTERM：无在途任务，daemon 2 s 宽限内干净退出。
    sigterm(&child.0);
    let status = wait_exit(&mut child.0, Duration::from_secs(2));
    assert!(status.success(), "退出状态：{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn job_submit_reply_and_output_frames() {
    let dir = run_dir("job");
    // 接收方先绑定 tts-out.sock（模拟 pre）：TTS 惰性建链后逐帧送达。
    let rx = FrameSocket::<SpeechFrame>::bind(&dir.join("tts-out.sock"), 8).unwrap();
    let mut child = spawn_tts(&dir, "");
    wait_sockets(&dir);

    let control = Seqpacket::connect(&dir.join("tts.sock")).unwrap();
    wait_until("模型加载", Duration::from_secs(5), || {
        get_status(&control)["model_loaded"] == true
    });
    let jobs = Seqpacket::connect(&dir.join("tts-jobs.sock")).unwrap();

    let issued_ns = mozart_core::speech::monotonic_ns();
    let reply = submit_job(
        &jobs,
        42,
        &json!({"text": "Hello world", "utterance_id": "ab12cd34:1", "issued_ns": issued_ns}),
    );
    assert_eq!(reply["status"], "ok");
    assert_eq!(reply["code"], ctl::CODE_OK);
    assert_eq!(reply["data"]["utterance_id"], "ab12cd34:1");

    // stub 合成 0.1 s @ 24 kHz → 4800 samples @ 48 kHz → 恰 5 契约帧。
    wait_until("合成完成", Duration::from_secs(5), || {
        get_status(&control)["synthesized"] == 1
    });
    let status = get_status(&control);
    assert_eq!(status["failed"], 0);
    assert_eq!(status["queue_depth"], 0);
    assert_eq!(status["state"], "idle");
    assert_eq!(status["frames_out"], 5);
    // 接收方在场：帧全部送达，无丢弃。
    assert_eq!(status["output_dropped"], 0);

    // 5 个 OutputFrame 逐帧送达，meta 时序正确（音频内容由单元测试钉住）。
    for idx in 0..5u32 {
        let frame = rx.recv(Some(Duration::from_secs(2))).unwrap();
        // packed 字段经解构按值读取，不能取引用。
        let stamp = frame.issued_ns;
        assert_eq!(stamp, issued_ns);
        let mozart_core::FrameMeta { frame_idx, pts_ns, vad_flag, .. } = frame.frame.meta;
        assert_eq!(frame_idx, idx);
        assert_eq!(pts_ns, idx as u64 * 20_000_000);
        assert_eq!(vad_flag, 1);
    }

    sigterm(&child.0);
    let status = wait_exit(&mut child.0, Duration::from_secs(2));
    assert!(status.success(), "退出状态：{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn queue_full_burst_conserves_jobs() {
    let dir = run_dir("burst");
    let mut child = spawn_tts(&dir, "queue_capacity = 1\n");
    wait_sockets(&dir);

    let control = Seqpacket::connect(&dir.join("tts.sock")).unwrap();
    wait_until("模型加载", Duration::from_secs(5), || {
        get_status(&control)["model_loaded"] == true
    });
    let jobs = Seqpacket::connect(&dir.join("tts-jobs.sock")).unwrap();

    // 容量 1：突发 32 句，受理只有 submitted/skipped 两种；
    // 每句要么入队合成、要么队满拒收，总数守恒。
    const BURST: u32 = 32;
    let mut submitted = 0u32;
    let mut skipped = 0u32;
    for idx in 0..BURST {
        let reply = submit_job(
            &jobs,
            idx,
            &json!({"text": "Burst sentence", "utterance_id": format!("ab12cd34:{}", idx + 1)}),
        );
        match reply["code"].as_str().unwrap() {
            ctl::CODE_OK => submitted += 1,
            ctl::CODE_BUSY => {
                skipped += 1;
                assert_eq!(reply["reason"], "queue full");
            }
            other => panic!("意外受理码：{other}"),
        }
    }
    assert!(skipped > 0, "容量 1 突发 {BURST} 句应有队满拒收");
    wait_until("突发处理完毕", Duration::from_secs(10), || {
        let status = get_status(&control);
        status["synthesized"].as_u64().unwrap() + status["skipped"].as_u64().unwrap()
            == BURST as u64
    });
    let status = get_status(&control);
    assert_eq!(status["synthesized"].as_u64().unwrap(), submitted as u64);
    assert_eq!(status["skipped"].as_u64().unwrap(), skipped as u64);
    assert_eq!(status["failed"], 0);
    assert_eq!(status["queue_depth"], 0);

    sigterm(&child.0);
    let status = wait_exit(&mut child.0, Duration::from_secs(2));
    assert!(status.success(), "退出状态：{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_jobs_reply_failed_and_process_continues() {
    let dir = run_dir("invalid");
    let mut child = spawn_tts(&dir, "");
    wait_sockets(&dir);

    let control = Seqpacket::connect(&dir.join("tts.sock")).unwrap();
    wait_until("模型加载", Duration::from_secs(5), || {
        get_status(&control)["model_loaded"] == true
    });
    let jobs = Seqpacket::connect(&dir.join("tts-jobs.sock")).unwrap();

    let bad_bodies = [
        json!({"text": "", "utterance_id": "x:1"}),
        json!({"text": "hi"}),
        json!({"text": "hi", "utterance_id": "x:1", "voice_params": 42}),
    ];
    for (idx, body) in bad_bodies.iter().enumerate() {
        let reply = submit_job(&jobs, idx as u32, body);
        assert_eq!(reply["status"], "error", "body: {body}");
        assert_eq!(reply["code"], ctl::CODE_INVALID_ARGUMENT);
        assert!(!reply["reason"].as_str().unwrap().is_empty());
    }
    // 未知命令号同样回 error，type 回显请求号。
    jobs.send(ctl::TTS_HELLO, 99, b"").unwrap();
    let reply = jobs.recv(Some(Duration::from_secs(2))).unwrap();
    let reply_type = reply.header.type_;
    assert_eq!(reply_type, ctl::TTS_HELLO);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["status"], "error");
    assert_eq!(body["code"], ctl::CODE_UNKNOWN_COMMAND);

    // 无效请求不入队：后续合法任务正常受理。
    let reply = submit_job(
        &jobs,
        100,
        &json!({"text": "Still alive", "utterance_id": "x:2"}),
    );
    assert_eq!(reply["status"], "ok");
    wait_until("合法任务合成", Duration::from_secs(5), || {
        get_status(&control)["synthesized"] == 1
    });
    assert_eq!(get_status(&control)["queue_depth"], 0);

    sigterm(&child.0);
    let status = wait_exit(&mut child.0, Duration::from_secs(2));
    assert!(status.success(), "退出状态：{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn moss_without_assets_never_uses_pocket_stub() {
    for dir_key in ["", "moss_dir = '/nonexistent/mozart-moss-test'"] {
        let dir = run_dir("missing-moss");
        let mut child = spawn_tts(&dir, &format!("engine = 'moss'\n{dir_key}\n"));
        assert!(!wait_exit(&mut child.0, Duration::from_secs(5)).success());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// 设备独占实测：通过真实任务 socket 提交，捕获输出 socket 而非引擎私有缓冲。
#[test]
#[ignore = "需设置 MOSS_SMOKE_DIR、MOSS_SMOKE_LIB、MOSS_SMOKE_REF 与 MOSS_SMOKE_WAV"]
fn moss_chinese_wav() {
    let env = |key| std::env::var(key).unwrap();
    let dir = run_dir("moss");
    let rx = FrameSocket::<SpeechFrame>::bind(&dir.join("tts-out.sock"), 32).unwrap();
    let mut child = spawn_tts(&dir, &format!("engine='moss'\nmoss_dir={:?}\nort_dylib={:?}\nreference_wav={:?}\nprovider={:?}\n",
        env("MOSS_SMOKE_DIR"), env("MOSS_SMOKE_LIB"), env("MOSS_SMOKE_REF"), std::env::var("MOSS_SMOKE_PROVIDER").unwrap_or_else(|_| "cpu".into())));
    wait_sockets(&dir);
    let ctl = Seqpacket::connect(&dir.join("tts.sock")).unwrap();
    wait_until("MOSS 模型加载", Duration::from_secs(180), || get_status(&ctl)["model_loaded"] == true);
    let jobs = Seqpacket::connect(&dir.join("tts-jobs.sock")).unwrap();
    let start = Instant::now();
    let reply = submit_job(&jobs, 1, &json!({"text":"你好，欢迎使用语音合成。", "utterance_id":"moss:1"}));
    assert_eq!(reply["status"], "ok");
    let mut samples = Vec::new();
    let mut last = Duration::ZERO;
    loop {
        assert!(start.elapsed() < Duration::from_secs(120));
        match rx.recv(Some(Duration::from_millis(250))) {
            Ok(frame) => {
                last = start.elapsed();
                if samples.is_empty() { eprintln!("首包 {last:?}"); }
                let pcm = frame.frame.pcm;
                samples.extend(pcm[..frame.frame.valid_samples as usize].iter().map(|v| (v * 32767.0) as i16));
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                let status = get_status(&ctl);
                assert_eq!(status["failed"], 0, "{status}");
                assert_eq!(status["output_dropped"], 0);
                if status["synthesized"] == 1 { break; }
            }
            Err(e) => panic!("接收播报帧：{e}"),
        }
    }
    assert!(samples.len() >= 24000 && samples.iter().any(|x| x.unsigned_abs() > 100));
    let rss = std::fs::read_to_string(format!("/proc/{}/status", child.0.id())).unwrap();
    eprintln!("末包 {last:?}；样本数 {}；{}", samples.len(), rss.lines().find(|s| s.starts_with("VmHWM:")).unwrap());
    write_wav(Path::new(&env("MOSS_SMOKE_WAV")), mozart_core::OUTPUT_SAMPLE_RATE, &samples);
    sigterm(&child.0);
    assert!(wait_exit(&mut child.0, Duration::from_secs(5)).success());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn bad_reference_wav_fails_startup() {
    let dir = run_dir("badwav");
    std::fs::write(dir.join("ref.wav"), b"not a wav file").unwrap();
    let mut child = spawn_tts(
        &dir,
        &format!("reference_wav = \"{}\"\n", dir.join("ref.wav").display()),
    );
    let status = wait_exit(&mut child.0, Duration::from_secs(5));
    assert!(!status.success(), "坏参考 WAV 应启动失败：{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reference_wav_loads_at_startup() {
    let dir = run_dir("wav");
    let samples: Vec<i16> = (0..2400).map(|i| ((i % 100) as i16 - 50) * 100).collect();
    write_wav(&dir.join("ref.wav"), 24000, &samples);
    let mut child = spawn_tts(
        &dir,
        &format!("reference_wav = \"{}\"\n", dir.join("ref.wav").display()),
    );
    wait_sockets(&dir);

    let control = Seqpacket::connect(&dir.join("tts.sock")).unwrap();
    wait_until("模型加载", Duration::from_secs(5), || {
        get_status(&control)["model_loaded"] == true
    });
    let jobs = Seqpacket::connect(&dir.join("tts-jobs.sock")).unwrap();
    let reply = submit_job(
        &jobs,
        1,
        &json!({"text": "With reference", "utterance_id": "wav:1"}),
    );
    assert_eq!(reply["status"], "ok");
    wait_until("合成完成", Duration::from_secs(5), || {
        get_status(&control)["synthesized"] == 1
    });

    sigterm(&child.0);
    let status = wait_exit(&mut child.0, Duration::from_secs(2));
    assert!(status.success(), "退出状态：{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn defer_load_lifecycle_gates_jobs_and_rejects_unload_when_busy() {
    let dir = run_dir("defer-load");
    let rx = FrameSocket::<SpeechFrame>::bind(&dir.join("tts-out.sock"), 16).unwrap();
    let mut child = spawn_tts_args(&dir, "queue_capacity = 16\n", &["--defer-load"]);
    wait_sockets(&dir);

    let control = Seqpacket::connect(&dir.join("tts.sock")).unwrap();
    let jobs = Seqpacket::connect(&dir.join("tts-jobs.sock")).unwrap();

    // 1. --defer-load 启动后初始 model_loaded == false，且提交任务返回 NotReady。
    let status = get_status(&control);
    assert_eq!(status["model_loaded"], false);
    assert_eq!(status["state"], "idle");

    let rejected = submit_job(
        &jobs,
        1,
        &json!({"text": "Not ready yet", "utterance_id": "dl:0"}),
    );
    assert_eq!(rejected["status"], "error");
    assert_eq!(rejected["code"], ctl::CODE_NOT_READY);
    assert!(rejected["reason"].as_str().unwrap().contains("not loaded"));

    // 2. TTS_LOAD_MODEL 后 model_loaded == true，任务可正常合成。
    let load_reply = call_ok(&control, ctl::TTS_LOAD_MODEL, 2);
    assert_eq!(load_reply["model_loaded"], true);
    assert_eq!(get_status(&control)["model_loaded"], true);

    let ok_reply = submit_job(
        &jobs,
        3,
        &json!({"text": "Now loaded", "utterance_id": "dl:1"}),
    );
    assert_eq!(ok_reply["status"], "ok");
    wait_until("首句合成完成", Duration::from_secs(5), || {
        get_status(&control)["synthesized"] == 1
    });
    for _ in 0..5 {
        assert!(rx.recv(Some(Duration::from_secs(2))).is_ok());
    }

    // 3. 多句在途/排队播放期间 TTS_UNLOAD_MODEL 返回 Busy。
    for idx in 2..12u32 {
        let reply = submit_job(
            &jobs,
            idx + 10,
            &json!({"text": "Busy sentence", "utterance_id": format!("dl:{idx}")}),
        );
        assert_eq!(reply["status"], "ok");
    }
    let busy_reply = call_raw(&control, ctl::TTS_UNLOAD_MODEL, 99, b"{}");
    assert_eq!(busy_reply["status"], "error", "在途期间卸载应返回 Busy: {busy_reply}");
    assert_eq!(busy_reply["code"], ctl::CODE_BUSY);
    assert_eq!(get_status(&control)["model_loaded"], true);

    wait_until("队列排空", Duration::from_secs(10), || {
        let st = get_status(&control);
        st["synthesized"] == 11 && st["state"] == "idle" && st["queue_depth"] == 0
    });

    // 4. 空闲后 TTS_UNLOAD_MODEL 成功，model_loaded == false，后续任务再次被拒。
    let unload_reply = call_ok(&control, ctl::TTS_UNLOAD_MODEL, 100);
    assert_eq!(unload_reply["model_loaded"], false);
    assert_eq!(get_status(&control)["model_loaded"], false);

    let rejected_after = submit_job(
        &jobs,
        101,
        &json!({"text": "After unload", "utterance_id": "dl:12"}),
    );
    assert_eq!(rejected_after["status"], "error");
    assert_eq!(rejected_after["code"], ctl::CODE_NOT_READY);

    sigterm(&child.0);
    let status = wait_exit(&mut child.0, Duration::from_secs(2));
    assert!(status.success(), "退出状态：{status}");
    let _ = std::fs::remove_dir_all(&dir);
}