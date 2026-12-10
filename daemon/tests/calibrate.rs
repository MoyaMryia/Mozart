//! `DAEMON_RVC_CALIBRATE`（`0x012E`）端到端集成测试（SPEC-04）。
//! 使用真实 `mozart-daemon` + `pre_stub` + `rvc_stub` + `MOZART_STUB_LOG`，覆盖：
//! 1. 请求体严格空对象 `{}` 校验（拒绝 `b""`、非对象、未知字段、尾随字节）；
//! 2. 准入拒绝（`services_active == false`、`rvc` 不可达、未加载模型、文件任务占 GPU、模式过渡中、活跃模型导入）；
//! 3. 三路由（`Direct` / `Rvc` / `Broadcast`）校准、`PRE_SET_MUTE` 恢复与零写回不变量；
//! 4. `!pre.mode_asserted` 首轮窗口先补发 `PRE_SET_FILE_MODE { active: false }` 并交付干声帧；
//! 5. `RVC_CALIBRATE` 远端报错与 `15_000 ms` 超时下无条件静音与实时流恢复；
//! 6. `PRE_SET_MUTE` 恢复失败记录 `degraded`、`poller` 追平与 `services stop` 清理；
//! 7. 校准期间 `DAEMON_GET_STATUS` 非阻塞与 `listen(64)` 并发积压连接。

mod common;

use common::{
    call, call_timeout, example, status, submit_file, wait_job_state, wait_ready, wait_until,
    DaemonProcess,
};
use mozart_core::ctl::schema::{
    Activity, FileJobState, ModelImportState, OutputMode, OutputPhase, PlayoutPolicy, ProcessState,
    Response, Route, RvcCalibrateData, Status,
};
use mozart_core::ctl::{self, Seqpacket};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const POLL_TIMEOUT: Duration = Duration::from_secs(5);
const CALIBRATE_CLIENT_TIMEOUT: Duration = Duration::from_millis(20_000);

#[derive(Debug)]
struct LogEntry {
    stub: String,
    type_: u16,
    body: Value,
}

fn parse_entry(line: &str) -> Option<LogEntry> {
    let mut parts = line.splitn(3, ' ');
    let stub = parts.next()?.to_string();
    let type_ = parts.next()?.parse::<u16>().ok()?;
    let body = serde_json::from_str(parts.next()?).ok()?;
    Some(LogEntry { stub, type_, body })
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mozart-calibrate-it-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct CalibrateHarness {
    daemon: DaemonProcess,
    conn: Seqpacket,
    log: PathBuf,
    _wrappers: TempDir,
}

impl CalibrateHarness {
    fn new(
        tag: &str,
        config_body: &str,
        pre_env: &[(&str, &str)],
        rvc_env: &[(&str, &str)],
    ) -> Self {
        let wrappers = TempDir::new(tag);
        let log = wrappers.path().join("commands.log");
        let pre_script = write_stub_wrapper(
            wrappers.path(),
            "pre.sh",
            &log,
            &example("pre_stub"),
            pre_env,
        );
        let rvc_script = write_stub_wrapper(
            wrappers.path(),
            "rvc.sh",
            &log,
            &example("rvc_stub"),
            rvc_env,
        );
        let daemon = DaemonProcess::start_with_config(tag, &pre_script, &rvc_script, config_body);
        let conn = daemon.connect();
        wait_ready(&conn);
        Self {
            daemon,
            conn,
            log,
            _wrappers: wrappers,
        }
    }

    fn clear_log(&self) {
        fs::write(&self.log, "").unwrap();
    }

    fn entries(&self) -> Vec<LogEntry> {
        let text = fs::read_to_string(&self.log).unwrap_or_default();
        text.lines().filter_map(parse_entry).collect()
    }

    fn status(&self) -> Status {
        status(&self.conn)
    }

    fn calibrate(&self) -> Response {
        let timeout = Duration::from_millis(ctl::request_timeout_ms(1000, ctl::DAEMON_RVC_CALIBRATE));
        call_timeout(&self.conn, ctl::DAEMON_RVC_CALIBRATE, b"{}", timeout)
    }
}

fn write_stub_wrapper(
    dir: &Path,
    name: &str,
    log: &Path,
    bin: &Path,
    env: &[(&str, &str)],
) -> PathBuf {
    let script = dir.join(name);
    let mut text = format!("#!/bin/sh\nexport MOZART_STUB_LOG='{}'\n", log.display());
    for (key, value) in env {
        text.push_str(&format!("export {key}='{value}'\n"));
    }
    text.push_str(&format!("exec '{}' \"$@\"\n", bin.display()));
    fs::write(&script, text).unwrap();
    let mut perms = fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).unwrap();
    script
}

fn create_wav(path: &Path, frames: u32) {
    let sample_rate = 16_000u32;
    let samples = frames * 320;
    let data_bytes = samples * 2;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    wav.resize(44 + data_bytes as usize, 0);
    fs::write(path, wav).unwrap();
}

#[test]
fn calibrate_rejects_non_empty_and_malformed_request_bodies() {
    let harness = CalibrateHarness::new(
        "cal-body",
        "[daemon]\nrpc_timeout_ms = 500\n\n[rvc]\nmodel_id = \"demo\"\n",
        &[],
        &[("MOZART_RVC_STUB_PRELOAD", "demo")],
    );

    for bad in [
        b"".as_slice(),
        b"null",
        b"[]",
        b"123",
        b"true",
        b"\"{}\"",
        br#"{"extra":1}"#,
        b"{} junk",
        b"not json",
    ] {
        let reply = call(&harness.conn, ctl::DAEMON_RVC_CALIBRATE, bad);
        assert_eq!(reply.status, "error", "body={:?}", String::from_utf8_lossy(bad));
        assert_eq!(reply.code, ctl::CODE_INVALID_ARGUMENT);
        assert!(reply.data.is_null(), "error data must be null: {:?}", reply.data);
    }
}

#[test]
fn calibrate_admission_rejections_cover_all_guards() {
    let work = TempDir::new("cal-admit");
    let status_fail_file = work.path().join("rvc-status-fail");
    let storage = work.path().join("files");
    let models_dir = work.path().join("models");
    fs::create_dir_all(&models_dir).unwrap();
    let src_wav = work.path().join("in.wav");
    create_wav(&src_wav, 4);

    let cfg = format!(
        "[daemon]\nrpc_timeout_ms = 500\n\n[rvc]\nmodels_dir = \"{}\"\n\n[file]\nstorage_dir = \"{}\"\n",
        models_dir.display(),
        storage.display()
    );
    let fail_file_str = status_fail_file.display().to_string();
    let harness = CalibrateHarness::new(
        "cal-admit-main",
        &cfg,
        &[],
        &[
            ("MOZART_RVC_STUB_STATUS_FAIL_FILE", &fail_file_str),
            ("MOZART_RVC_STUB_FILE_DELAY_MS", "2000"),
        ],
    );

    // 1. Idle rvc (no model loaded) -> NotLoaded
    let r1 = harness.calibrate();
    assert_eq!(r1.status, "error");
    assert_eq!(r1.code, ctl::CODE_NOT_LOADED);
    assert!(r1.data.is_null());

    // 2. rvc unreachable -> NotReady
    fs::write(&status_fail_file, "1").unwrap();
    let r2 = harness.calibrate();
    assert_eq!(r2.status, "error");
    assert_eq!(r2.code, ctl::CODE_NOT_READY);
    assert!(r2.data.is_null());
    fs::remove_file(&status_fail_file).unwrap();

    // 3. Active file job (gpu_owner == File) -> Busy
    let submit = submit_file(&harness.conn, &src_wav, Some("demo"));
    assert_eq!(submit.status, "ok", "{}", submit.reason);
    let job_id = submit.data["job_id"].as_str().unwrap().to_string();
    assert!(
        wait_until(POLL_TIMEOUT, || {
            harness.status().arbiter.gpu.owner == Some(Activity::File)
        }),
        "file job did not claim GPU"
    );
    let r3 = harness.calibrate();
    assert_eq!(r3.status, "error");
    assert_eq!(r3.code, ctl::CODE_BUSY);
    assert!(r3.data.is_null());
    wait_job_state(&harness.conn, &job_id, FileJobState::Completed, Duration::from_secs(10));
    assert!(
        wait_until(POLL_TIMEOUT, || {
            harness.status().arbiter.gpu.owner.is_none()
                && !harness.status().arbiter.file_return_pending
        }),
        "file GPU lease did not return"
    );

    // 4. services stop -> NotReady
    let stopped = call(&harness.conn, ctl::DAEMON_SERVICES_STOP, b"{}");
    assert_eq!(stopped.status, "ok", "{}", stopped.reason);
    let r4 = harness.calibrate();
    assert_eq!(r4.status, "error");
    assert_eq!(r4.code, ctl::CODE_NOT_READY);
    assert!(r4.data.is_null());
    let started = call(&harness.conn, ctl::DAEMON_SERVICES_START, b"{}");
    assert_eq!(started.status, "ok", "{}", started.reason);
    wait_ready(&harness.conn);

    // 5. Transitional output_mode (ClosingSpeech blocked by /bin/false TTS) -> Busy
    let daemon_no_tts = DaemonProcess::start_full(
        "cal-admit-mode",
        &example("pre_stub"),
        &example("rvc_stub"),
        &example("asr_stub"),
        Path::new("/bin/false"),
        &example("bridge_stub"),
        &example("llama_stub"),
        "[daemon]\nrpc_timeout_ms = 500\n\n[rvc]\nmodel_id = \"demo\"\n",
    );
    let conn_mode = daemon_no_tts.connect();
    wait_ready(&conn_mode);
    let mode_set = call(
        &conn_mode,
        ctl::DAEMON_OUTPUT_MODE_SET,
        br#"{"mode":"broadcast"}"#,
    );
    assert_eq!(mode_set.status, "ok", "{}", mode_set.reason);
    assert_eq!(
        harness_output_phase(&conn_mode),
        Some(OutputPhase::ClosingSpeech)
    );
    let r5 = call_timeout(
        &conn_mode,
        ctl::DAEMON_RVC_CALIBRATE,
        b"{}",
        CALIBRATE_CLIENT_TIMEOUT,
    );
    assert_eq!(r5.status, "error");
    assert_eq!(r5.code, ctl::CODE_BUSY);
    assert!(r5.data.is_null());
}

fn harness_output_phase(conn: &Seqpacket) -> Option<OutputPhase> {
    status(conn).output_mode.map(|m| m.phase)
}

#[test]
fn calibrate_rejects_with_busy_during_active_model_import() {
    let work = TempDir::new("cal-import-busy");
    let models_dir = work.path().join("models");
    let staging_dir = work.path().join("staging");
    let tools_dir = work.path().join("tools");
    let rvc_source = work.path().join("rvc-src");
    let source = work.path().join("demo.pth");
    let script = tools_dir.join("import_model.py");
    let gate = work.path().join("gate");
    let started_marker = work.path().join("started");
    fs::create_dir_all(&models_dir).unwrap();
    fs::create_dir_all(&tools_dir).unwrap();
    fs::create_dir_all(&rvc_source).unwrap();
    fs::write(&source, b"fake-pth").unwrap();
    let py = format!(
        r#"#!/usr/bin/env python3
import argparse, json, time
from pathlib import Path
p = argparse.ArgumentParser()
p.add_argument("--check-only", action="store_true")
p.add_argument("--model-id")
p.add_argument("--source")
p.add_argument("--output-dir")
p.add_argument("--work-dir")
p.add_argument("--index")
p.add_argument("--rvc-source")
p.add_argument("--trtexec")
p.add_argument("--sculptor-json-data")
p.add_argument("--voice-hint")
p.add_argument("--shared-sculptor-dir")
p.add_argument("--final-dir")
p.add_argument("--max-extract-bytes")
a = p.parse_args()
if a.check_only:
    print(json.dumps({{
        "event": "done",
        "model_id": a.model_id,
        "sample_rate": 40000,
        "emb_channels": 768,
        "has_index": False,
        "has_sculptor": False,
        "extracted_avatar": None,
    }}), flush=True)
    raise SystemExit(0)
Path("{}").write_text("1")
while not Path("{}").exists():
    time.sleep(0.05)
raise SystemExit(1)
"#,
        started_marker.display(),
        gate.display()
    );
    fs::write(&script, py).unwrap();
    let mut perms = fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).unwrap();
    let fake_trtexec = work.path().join("trtexec");
    fs::write(&fake_trtexec, "#!/bin/sh\nexit 0\n").unwrap();
    let mut tperms = fs::metadata(&fake_trtexec).unwrap().permissions();
    tperms.set_mode(0o755);
    fs::set_permissions(&fake_trtexec, tperms).unwrap();

    let cfg = format!(
        r#"[daemon]
rpc_timeout_ms = 500
start_timeout_ms = 5000

[rvc]
models_dir = "{}"

[model_import]
enabled = true
python_bin = "/usr/bin/python3"
tools_dir = "{}"
rvc_source = "{}"
trtexec = "{}"
staging_dir = "{}"
min_free_disk_bytes = 1024
"#,
        models_dir.display(),
        tools_dir.display(),
        rvc_source.display(),
        fake_trtexec.display(),
        staging_dir.display()
    );
    let daemon = DaemonProcess::start_with_config("cal-import", &example("pre_stub"), &example("rvc_stub"), &cfg);
    let conn = daemon.connect();
    wait_ready(&conn);

    let submit_req = json!({
        "model_id": "imported-voice",
        "source_path": source,
        "confirm_stop_services": true
    })
    .to_string();
    let submit = call_timeout(&conn, ctl::DAEMON_MODEL_IMPORT_SUBMIT, submit_req.as_bytes(), Duration::from_secs(10));
    assert_eq!(submit.status, "ok", "{}", submit.reason);
    assert!(
        wait_until(POLL_TIMEOUT, || started_marker.exists()),
        "import worker did not enter active wait gate"
    );
    let imp_status: mozart_core::ctl::schema::ModelImportStatus =
        serde_json::from_value(call(&conn, ctl::DAEMON_MODEL_IMPORT_STATUS, b"{}").data).unwrap();
    assert_eq!(imp_status.state, ModelImportState::Running);

    let reply = call_timeout(&conn, ctl::DAEMON_RVC_CALIBRATE, b"{}", CALIBRATE_CLIENT_TIMEOUT);
    assert_eq!(reply.status, "error");
    assert_eq!(reply.code, ctl::CODE_BUSY);
    assert!(reply.data.is_null());

    fs::write(&gate, "release").unwrap();
    let _ = wait_until(POLL_TIMEOUT, || {
        let s: mozart_core::ctl::schema::ModelImportStatus =
            serde_json::from_value(call(&conn, ctl::DAEMON_MODEL_IMPORT_STATUS, b"{}").data).unwrap();
        s.state != ModelImportState::Running
    });
}

#[test]
fn calibrate_three_routes_and_zero_writeback() {
    let work = TempDir::new("cal-routes");
    let models_dir = work.path().join("models");
    let demo_preset_dir = models_dir.join("demo").join("presets");
    fs::create_dir_all(&demo_preset_dir).unwrap();
    let preset_path = demo_preset_dir.join("default.toml");
    let initial_preset = "version = 1\npitch_shift = 2\nindex_rate = 0.0\nrms_mix_rate = 1.0\nprotect = 0.33\nf0_method = \"rmvpe\"\n";
    fs::write(&preset_path, initial_preset).unwrap();

    let cfg = format!(
        "[daemon]\nrpc_timeout_ms = 500\n\n[rvc]\nmodel_id = \"demo\"\nmodels_dir = \"{}\"\npitch_shift = 2\nindex_rate = 0.0\nrms_mix_rate = 1.0\nprotect = 0.33\nmanual_params = false\n\n[[models]]\nid = \"demo\"\ntype = \"rvc\"\npath = \"{}\"\n",
        models_dir.display(),
        models_dir.join("demo").display()
    );

    let harness = CalibrateHarness::new(
        "cal-routes",
        &cfg,
        &[("MOZART_PRE_STUB_FLOOD", "1")],
        &[
            ("MOZART_RVC_STUB_PRELOAD", "demo"),
            ("MOZART_RVC_STUB_CALIBRATE_REQUIRE_FRAMES", "8"),
        ],
    );

    let config_path = harness.daemon.dir.join("config.toml");
    let state_json_path = harness.daemon.dir.join("state").join("state.json");

    // ---- Route 1: Direct (with saved_mute = false, then saved_mute = true) ----
    for saved_mute in [false, true] {
        let m = call(
            &harness.conn,
            ctl::DAEMON_MUTE_SET,
            json!({"mute": saved_mute}).to_string().as_bytes(),
        );
        assert_eq!(m.status, "ok", "{}", m.reason);
        assert!(
            wait_until(POLL_TIMEOUT, || {
                harness.status().pre.is_some_and(|p| p.mute == saved_mute)
            }),
            "pre snapshot did not reflect mute={saved_mute} before calibrate"
        );
        let before_config = fs::read(&config_path).unwrap();
        let before_preset = fs::read(&preset_path).unwrap();
        let before_state_json = fs::read(&state_json_path).ok();
        harness.clear_log();

        let reply = harness.calibrate();
        assert_eq!(reply.status, "ok", "direct calibrate failed: {}", reply.reason);
        let data: RvcCalibrateData = serde_json::from_value(reply.data).unwrap();
        assert_eq!(data.pitch_shift, -3);
        assert!(data.diagnostics.has_index);

        let entries = harness.entries();
        let rvc_cmds: Vec<u16> = entries
            .iter()
            .filter(|e| e.stub == "mozart-rvc-stub")
            .map(|e| e.type_)
            .collect();
        assert!(rvc_cmds.contains(&ctl::RVC_CALIBRATE));
        assert!(!rvc_cmds.contains(&ctl::RVC_STOP_STREAM), "Direct must not StopStream: {rvc_cmds:?}");
        assert!(!rvc_cmds.contains(&ctl::RVC_START_STREAM), "Direct must not StartStream: {rvc_cmds:?}");

        let pre_mutes: Vec<bool> = entries
            .iter()
            .filter(|e| e.stub == "mozart-pre-stub" && e.type_ == ctl::PRE_SET_MUTE)
            .map(|e| e.body["mute"].as_bool().unwrap())
            .collect();
        assert_eq!(pre_mutes, vec![true, saved_mute], "Direct must mute then restore");

        let st = harness.status();
        assert_eq!(st.mute, saved_mute);
        assert!(
            wait_until(POLL_TIMEOUT, || {
                harness.status().pre.is_some_and(|p| p.mute == saved_mute)
            }),
            "pre snapshot did not converge back to saved_mute={saved_mute}"
        );
        assert_eq!(fs::read(&config_path).unwrap(), before_config, "Direct calibrate wrote config.toml");
        assert_eq!(fs::read(&preset_path).unwrap(), before_preset, "Direct calibrate wrote presets/default.toml");
        assert_eq!(fs::read(&state_json_path).ok(), before_state_json, "Direct calibrate wrote state.json");
    }

    // Reset mute to false for Route 2
    assert_eq!(call(&harness.conn, ctl::DAEMON_MUTE_SET, br#"{"mute":false}"#).status, "ok");

    // ---- Route 2: Rvc (realtime streaming) ----
    let rvc_route = call(&harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"rvc"}"#);
    assert_eq!(rvc_route.status, "ok", "{}", rvc_route.reason);
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.route.active == Route::Rvc
                && s.pre.as_ref().is_some_and(|p| !p.mute)
                && s.rvc.as_ref().is_some_and(|r| r.state == "streaming" && r.stream_kind.as_deref() == Some("realtime"))
        }),
        "route did not reach Rvc streaming"
    );

    let before_config = fs::read(&config_path).unwrap();
    let before_preset = fs::read(&preset_path).unwrap();
    let before_state_json = fs::read(&state_json_path).ok();
    harness.clear_log();
    let reply = harness.calibrate();
    assert_eq!(reply.status, "ok", "rvc calibrate failed: {}", reply.reason);
    let data: RvcCalibrateData = serde_json::from_value(reply.data).unwrap();
    assert_eq!(data.pitch_shift, -3);

    let entries = harness.entries();
    let rvc_seq: Vec<u16> = entries
        .iter()
        .filter(|e| e.stub == "mozart-rvc-stub")
        .map(|e| e.type_)
        .collect();
    let pos_stop = rvc_seq.iter().position(|&c| c == ctl::RVC_STOP_STREAM).unwrap();
    let pos_cal = rvc_seq.iter().position(|&c| c == ctl::RVC_CALIBRATE).unwrap();
    let pos_load = rvc_seq.iter().position(|&c| c == ctl::RVC_LOAD_MODEL).unwrap();
    let pos_start = rvc_seq.iter().position(|&c| c == ctl::RVC_START_STREAM).unwrap();
    assert!(pos_stop < pos_cal && pos_cal < pos_load && pos_load < pos_start, "unexpected rvc order: {rvc_seq:?}");

    // Resumed StartStream must carry original model_id & unchanged config.rvc params!
    let load_entry = entries
        .iter()
        .find(|e| e.stub == "mozart-rvc-stub" && e.type_ == ctl::RVC_LOAD_MODEL)
        .unwrap();
    assert_eq!(load_entry.body["model_id"], "demo");
    let start_entry = entries
        .iter()
        .find(|e| e.stub == "mozart-rvc-stub" && e.type_ == ctl::RVC_START_STREAM)
        .unwrap();
    assert_eq!(start_entry.body["kind"], "realtime");
    assert_eq!(start_entry.body["pitch_shift"], 2);
    assert_eq!(start_entry.body["index_rate"], 0.0);
    assert_eq!(start_entry.body["rms_mix_rate"], 1.0);
    assert_eq!(start_entry.body["protect"], 0.33);
    assert_eq!(start_entry.body["manual_params"], false);

    let pre_mutes: Vec<bool> = entries
        .iter()
        .filter(|e| e.stub == "mozart-pre-stub" && e.type_ == ctl::PRE_SET_MUTE)
        .map(|e| e.body["mute"].as_bool().unwrap())
        .collect();
    assert_eq!(pre_mutes, vec![true, false]);
    assert_eq!(fs::read(&config_path).unwrap(), before_config, "Rvc calibrate wrote config.toml");
    assert_eq!(fs::read(&preset_path).unwrap(), before_preset, "Rvc calibrate wrote presets/default.toml");
    assert_eq!(fs::read(&state_json_path).ok(), before_state_json, "Rvc calibrate wrote state.json");

    // ---- Route 3: Broadcast ----
    let bcast = call(&harness.conn, ctl::DAEMON_OUTPUT_MODE_SET, br#"{"mode":"broadcast"}"#);
    assert_eq!(bcast.status, "ok", "{}", bcast.reason);
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.output_mode
                .as_ref()
                .is_some_and(|m| m.phase == OutputPhase::Applied && m.applied == Some(OutputMode::Broadcast))
                && s.bridge.as_ref().is_some_and(|b| b.speech_enabled)
                && s.pre.as_ref().is_some_and(|p| p.playout_policy == PlayoutPolicy::BroadcastOnly)
        }),
        "output_mode did not reach Broadcast"
    );
    let before_config = fs::read(&config_path).unwrap();
    let before_preset = fs::read(&preset_path).unwrap();
    let before_state_json = fs::read(&state_json_path).ok();
    harness.clear_log();
    let reply = harness.calibrate();
    assert_eq!(reply.status, "ok", "broadcast calibrate failed: {}", reply.reason);
    let st = harness.status();
    assert_eq!(st.output_mode.as_ref().unwrap().applied, Some(OutputMode::Broadcast));
    assert!(st.bridge.as_ref().unwrap().speech_enabled);
    assert_eq!(st.pre.as_ref().unwrap().playout_policy, PlayoutPolicy::BroadcastOnly);
    assert!(!st.mute);
    assert!(!st.pre.as_ref().unwrap().mute);

    // Zero writeback invariants
    assert_eq!(fs::read(&config_path).unwrap(), before_config, "config.toml must never be modified by calibration");
    assert_eq!(fs::read(&preset_path).unwrap(), before_preset, "presets/default.toml must never be modified by calibration");
    assert_eq!(fs::read(&state_json_path).ok(), before_state_json, "state.json must not be modified by calibration");
    let params = st.rvc_params.unwrap();
    assert_eq!(params.pitch_shift, 2);
    assert_eq!(params.index_rate, 0.0);
    assert_eq!(params.rms_mix_rate, 1.0);
    assert_eq!(params.protect, 0.33);
    assert!(!st.rvc_manual_params);
}

#[test]
fn calibrate_reasserts_pre_mode_before_first_poll_when_mode_unasserted() {
    let harness = CalibrateHarness::new(
        "cal-pre-assert",
        "[daemon]\nrpc_timeout_ms = 500\nrestart_backoff_ms = 50\n\n[rvc]\nmodel_id = \"demo\"\n",
        &[("MOZART_PRE_STUB_FLOOD", "1")],
        &[
            ("MOZART_RVC_STUB_PRELOAD", "demo"),
            ("MOZART_RVC_STUB_CALIBRATE_REQUIRE_FRAMES", "10"),
        ],
    );

    // Slow down poller to 5000 ms and let any in-flight 100ms poll sleep enter the 5000ms sleep.
    let cfg_set = call(
        &harness.conn,
        ctl::DAEMON_CONFIG_SET,
        br#"{"key":"daemon.poll_interval_ms","value":"5000"}"#,
    );
    assert_eq!(cfg_set.status, "ok", "{}", cfg_set.reason);
    std::thread::sleep(Duration::from_millis(350));

    let pre_sock = harness.daemon.dir.join("pre.sock");
    let old_pre_pid = harness.status().processes.pre.pid.unwrap();
    let _ = fs::remove_file(&pre_sock);
    // SAFETY: old_pre_pid is the supervised pre_stub spawned by this test's DaemonProcess.
    assert_eq!(unsafe { libc::kill(old_pre_pid as i32, libc::SIGKILL) }, 0);
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.processes.pre.state == ProcessState::Running
                && s.processes.pre.pid.is_some_and(|p| p != old_pre_pid)
                && pre_sock.exists()
        }),
        "pre_stub did not respawn and bind pre.sock"
    );
    std::thread::sleep(Duration::from_millis(30));
    harness.clear_log();

    let reply = harness.calibrate();
    assert_eq!(reply.status, "ok", "calibrate after pre restart failed: {}", reply.reason);

    let pre_cmds: Vec<(u16, Value)> = harness
        .entries()
        .into_iter()
        .filter(|e| e.stub == "mozart-pre-stub")
        .map(|e| (e.type_, e.body))
        .collect();
    let pos_fm = pre_cmds
        .iter()
        .position(|(t, b)| *t == ctl::PRE_SET_FILE_MODE && b["active"] == false)
        .expect("must send PRE_SET_FILE_MODE(false) when !pre.mode_asserted");
    let pos_mute = pre_cmds
        .iter()
        .position(|(t, b)| *t == ctl::PRE_SET_MUTE && b["mute"] == true)
        .expect("must send PRE_SET_MUTE(true)");
    assert!(pos_fm < pos_mute, "PRE_SET_FILE_MODE(false) must precede PRE_SET_MUTE(true): {pre_cmds:?}");
}

#[test]
fn calibrate_error_and_15s_timeout_restore_mute_and_realtime_stream() {
    let work = TempDir::new("cal-err-timeout");
    let fail_file = work.path().join("cal-fail");
    let fail_file_str = fail_file.display().to_string();

    let harness = CalibrateHarness::new(
        "cal-err",
        "[daemon]\nrpc_timeout_ms = 500\n\n[rvc]\nmodel_id = \"demo\"\n",
        &[],
        &[
            ("MOZART_RVC_STUB_PRELOAD", "demo"),
            ("MOZART_RVC_STUB_CALIBRATE_FAIL_FILE", &fail_file_str),
        ],
    );

    assert_eq!(call(&harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"rvc"}"#).status, "ok");
    assert_eq!(call(&harness.conn, ctl::DAEMON_MUTE_SET, br#"{"mute":true}"#).status, "ok");
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.route.active == Route::Rvc
                && s.rvc.as_ref().is_some_and(|r| r.state == "streaming")
                && s.pre.as_ref().is_some_and(|p| p.mute)
        }),
        "setup did not converge"
    );

    // Part A: RVC_CALIBRATE remote error preserves code & numeric diagnostics and restores stream + mute
    fs::write(&fail_file, "InvalidArgument:low SNR (4.50 dB < 10.0 dB, noise_floor=-35.00 dBFS)").unwrap();
    harness.clear_log();
    let err_reply = harness.calibrate();
    assert_eq!(err_reply.status, "error");
    assert_eq!(err_reply.code, ctl::CODE_INVALID_ARGUMENT);
    assert!(err_reply.reason.contains("4.50 dB"), "{}", err_reply.reason);
    assert!(err_reply.data.is_null());

    let st = harness.status();
    assert!(st.mute);
    assert!(st.pre.unwrap().mute);
    assert_eq!(st.rvc.unwrap().state, "streaming");
    drop(harness);

    // Part B: real 15_000 ms ServiceLink timeout with 16_000 ms rvc_stub delay inside 20_000 ms client budget
    let timeout_storage = work.path().join("timeout-files");
    let timeout_wav = work.path().join("timeout-in.wav");
    create_wav(&timeout_wav, 4);
    let timeout_cfg = format!(
        "[daemon]\nrpc_timeout_ms = 500\n\n[rvc]\nmodel_id = \"demo\"\n\n[file]\nstorage_dir = \"{}\"\n",
        timeout_storage.display()
    );
    let timeout_harness = CalibrateHarness::new(
        "cal-15s",
        &timeout_cfg,
        &[],
        &[
            ("MOZART_RVC_STUB_PRELOAD", "demo"),
            ("MOZART_RVC_STUB_CALIBRATE_DELAY_MS", "16000"),
        ],
    );
    assert_eq!(call(&timeout_harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"rvc"}"#).status, "ok");
    assert_eq!(call(&timeout_harness.conn, ctl::DAEMON_MUTE_SET, br#"{"mute":true}"#).status, "ok");
    assert!(wait_until(POLL_TIMEOUT, || {
        let s = timeout_harness.status();
        s.route.active == Route::Rvc && s.rvc.as_ref().is_some_and(|r| r.state == "streaming")
    }));

    timeout_harness.clear_log();
    let started_at = Instant::now();
    let timeout_reply = timeout_harness.calibrate();
    let elapsed = started_at.elapsed();
    assert_eq!(timeout_reply.status, "error");
    assert_eq!(timeout_reply.code, ctl::CODE_INTERNAL);
    assert!(timeout_reply.reason.contains("timed out"), "{}", timeout_reply.reason);
    assert!(timeout_reply.data.is_null());
    assert!(elapsed >= Duration::from_millis(14_800), "timed out too early: {elapsed:?}");
    assert!(elapsed < CALIBRATE_CLIENT_TIMEOUT, "exceeded client budget: {elapsed:?}");

    // Mute must be restored immediately and unconditionally even when RVC_CALIBRATE timed out!
    let pre_mutes: Vec<bool> = timeout_harness
        .entries()
        .into_iter()
        .filter(|e| e.stub == "mozart-pre-stub" && e.type_ == ctl::PRE_SET_MUTE)
        .map(|e| e.body["mute"].as_bool().unwrap())
        .collect();
    assert_eq!(pre_mutes, vec![true, true]);
    let post_timeout_st = timeout_harness.status();
    assert!(post_timeout_st.mute);
    assert_eq!(post_timeout_st.arbiter.gpu.owner, Some(Activity::Realtime));

    // Submit a file job during/after timeout recovery on Route::Rvc: it must stay Queued behind Realtime!
    let submit = submit_file(&timeout_harness.conn, &timeout_wav, Some("demo"));
    assert_eq!(submit.status, "ok", "{}", submit.reason);
    let timeout_job_id = submit.data["job_id"].as_str().unwrap().to_string();

    // Once rvc_stub exits the remaining ~1s sleep, poller converges realtime stream back to streaming.
    assert!(
        wait_until(Duration::from_secs(6), || {
            let s = timeout_harness.status();
            s.rvc
                .as_ref()
                .is_some_and(|r| r.state == "streaming" && r.stream_kind.as_deref() == Some("realtime"))
                && !s.degraded.iter().any(|d| {
                    d.starts_with("rvc calibrate stream restore:")
                        || d.starts_with("rvc realtime return:")
                })
        }),
        "poller did not recover realtime stream and clear degraded after 15s timeout"
    );

    // Let additional poll ticks run, then verify Realtime GPU ownership, no extra StopStream, and Queued file job.
    std::thread::sleep(Duration::from_millis(350));
    let recovered_st = timeout_harness.status();
    assert_eq!(recovered_st.route.active, Route::Rvc);
    assert_eq!(recovered_st.arbiter.gpu.owner, Some(Activity::Realtime));
    assert!(
        !recovered_st.degraded.iter().any(|d| {
            d.starts_with("rvc calibrate stream restore:")
                || d.starts_with("rvc realtime return:")
        }),
        "stale degraded remained after recovery: {:?}",
        recovered_st.degraded
    );
    let rvc_cmds_after_cal: Vec<u16> = timeout_harness
        .entries()
        .into_iter()
        .filter(|e| e.stub == "mozart-rvc-stub")
        .map(|e| e.type_)
        .skip_while(|&t| t != ctl::RVC_CALIBRATE)
        .skip(1)
        .collect();
    let last_start_pos = rvc_cmds_after_cal
        .iter()
        .rposition(|&t| t == ctl::RVC_START_STREAM)
        .expect("expected recovery RVC_START_STREAM after 15s timeout");
    assert!(
        !rvc_cmds_after_cal[last_start_pos + 1..].contains(&ctl::RVC_STOP_STREAM),
        "poller must not stop the recovered realtime stream: {rvc_cmds_after_cal:?}"
    );
    let job_after_recover = call(
        &timeout_harness.conn,
        ctl::DAEMON_FILE_STATUS,
        json!({"job_id": timeout_job_id}).to_string().as_bytes(),
    );
    assert_eq!(job_after_recover.data["state"], "queued");

    assert_eq!(call(&timeout_harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"direct"}"#).status, "ok");
    wait_job_state(&timeout_harness.conn, &timeout_job_id, FileJobState::Completed, Duration::from_secs(10));
}

#[test]
fn calibrate_step2_stop_fault_and_step4_start_fail_preserve_realtime_lease_and_queue_file_jobs() {
    let work = TempDir::new("cal-fault-recover");
    let stop_fault_file = work.path().join("stop-fault");
    let start_fail_file = work.path().join("start-fail");
    let storage = work.path().join("files");
    let wav = work.path().join("in.wav");
    create_wav(&wav, 4);

    let cfg = format!(
        "[daemon]\nrpc_timeout_ms = 350\n\n[rvc]\nmodel_id = \"demo\"\n\n[file]\nstorage_dir = \"{}\"\n",
        storage.display()
    );
    let stop_fault_str = stop_fault_file.display().to_string();
    let start_fail_str = start_fail_file.display().to_string();
    let harness = CalibrateHarness::new(
        "cal-step2-step4",
        &cfg,
        &[],
        &[
            ("MOZART_RVC_STUB_PRELOAD", "demo"),
            ("MOZART_RVC_STUB_STOP_FAULT_FILE", &stop_fault_str),
            ("MOZART_RVC_STUB_START_FAIL_FILE", &start_fail_str),
        ],
    );

    assert_eq!(call(&harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"rvc"}"#).status, "ok");
    assert!(wait_until(POLL_TIMEOUT, || {
        let s = harness.status();
        s.route.active == Route::Rvc
            && s.rvc.as_ref().is_some_and(|r| r.state == "streaming")
            && s.arbiter.gpu.owner == Some(Activity::Realtime)
    }));

    // ---- Part A: Step 2 RVC_STOP_STREAM fault ("after") on Route::Rvc ----
    fs::write(&stop_fault_file, "after").unwrap();
    harness.clear_log();
    let step2_reply = harness.calibrate();
    assert_eq!(step2_reply.status, "error");
    assert_eq!(step2_reply.code, ctl::CODE_NOT_READY);
    assert_eq!(harness.status().arbiter.gpu.owner, Some(Activity::Realtime));

    let submit_a = submit_file(&harness.conn, &wav, Some("demo"));
    assert_eq!(submit_a.status, "ok", "{}", submit_a.reason);
    let job_a = submit_a.data["job_id"].as_str().unwrap().to_string();

    fs::remove_file(&stop_fault_file).unwrap();
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.rvc
                .as_ref()
                .is_some_and(|r| r.state == "streaming" && r.stream_kind.as_deref() == Some("realtime"))
                && !s.degraded.iter().any(|d| {
                    d.starts_with("rvc calibrate stream restore:")
                        || d.starts_with("rvc realtime return:")
                })
        }),
        "poller did not recover Route::Rvc after Step 2 StopStream fault"
    );
    std::thread::sleep(Duration::from_millis(350));

    let st_a = harness.status();
    assert_eq!(st_a.route.active, Route::Rvc);
    assert_eq!(st_a.arbiter.gpu.owner, Some(Activity::Realtime));
    assert!(
        !st_a.degraded.iter().any(|d| {
            d.starts_with("rvc calibrate stream restore:")
                || d.starts_with("rvc realtime return:")
        }),
        "stale degraded after Step 2 recovery: {:?}",
        st_a.degraded
    );
    let rvc_cmds_a: Vec<u16> = harness
        .entries()
        .into_iter()
        .filter(|e| e.stub == "mozart-rvc-stub")
        .map(|e| e.type_)
        .collect();
    let start_pos_a = rvc_cmds_a
        .iter()
        .rposition(|&t| t == ctl::RVC_START_STREAM)
        .expect("expected recovery RVC_START_STREAM after Step 2 fault");
    assert!(
        !rvc_cmds_a[start_pos_a + 1..].contains(&ctl::RVC_STOP_STREAM),
        "poll() must not send RVC_STOP_STREAM after Step 2 recovery: {rvc_cmds_a:?}"
    );
    let job_a_status = call(
        &harness.conn,
        ctl::DAEMON_FILE_STATUS,
        json!({"job_id": job_a}).to_string().as_bytes(),
    );
    assert_eq!(job_a_status.data["state"], "queued");

    assert_eq!(call(&harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"direct"}"#).status, "ok");
    wait_job_state(&harness.conn, &job_a, FileJobState::Completed, Duration::from_secs(10));

    // ---- Part B: Step 4 RVC_START_STREAM failure on Route::Rvc ----
    assert_eq!(call(&harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"rvc"}"#).status, "ok");
    assert!(wait_until(POLL_TIMEOUT, || {
        let s = harness.status();
        s.route.active == Route::Rvc
            && s.rvc.as_ref().is_some_and(|r| r.state == "streaming")
            && s.arbiter.gpu.owner == Some(Activity::Realtime)
    }));

    fs::write(&start_fail_file, "1").unwrap();
    harness.clear_log();
    let step4_reply = harness.calibrate();
    assert_eq!(step4_reply.status, "ok", "{}", step4_reply.reason);
    let mid_st = harness.status();
    assert_eq!(mid_st.arbiter.gpu.owner, Some(Activity::Realtime));
    assert!(mid_st.degraded.iter().any(|d| d.starts_with("rvc calibrate stream restore:")));
    assert!(mid_st.degraded.iter().any(|d| d.starts_with("rvc realtime return:")));

    // While StartStream continues failing (rvc_route_ready == false), GPU owner stays Realtime and job stays Queued!
    let submit_b = submit_file(&harness.conn, &wav, Some("demo"));
    assert_eq!(submit_b.status, "ok", "{}", submit_b.reason);
    let job_b = submit_b.data["job_id"].as_str().unwrap().to_string();
    std::thread::sleep(Duration::from_millis(350));
    let still_recovering = harness.status();
    assert_eq!(still_recovering.arbiter.gpu.owner, Some(Activity::Realtime));
    assert_eq!(
        call(
            &harness.conn,
            ctl::DAEMON_FILE_STATUS,
            json!({"job_id": job_b}).to_string().as_bytes(),
        )
        .data["state"],
        "queued"
    );

    // Clear start_fail_file -> poller recovers stream without StopStream, clears degraded, keeps file job Queued.
    fs::remove_file(&start_fail_file).unwrap();
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.rvc
                .as_ref()
                .is_some_and(|r| r.state == "streaming" && r.stream_kind.as_deref() == Some("realtime"))
                && !s.degraded.iter().any(|d| {
                    d.starts_with("rvc calibrate stream restore:")
                        || d.starts_with("rvc realtime return:")
                })
        }),
        "poller did not recover Route::Rvc after Step 4 StartStream failure"
    );
    std::thread::sleep(Duration::from_millis(350));

    let st_b = harness.status();
    assert_eq!(st_b.route.active, Route::Rvc);
    assert_eq!(st_b.arbiter.gpu.owner, Some(Activity::Realtime));
    assert!(
        !st_b.degraded.iter().any(|d| {
            d.starts_with("rvc calibrate stream restore:")
                || d.starts_with("rvc realtime return:")
        }),
        "stale degraded after Step 4 recovery: {:?}",
        st_b.degraded
    );
    let rvc_cmds_b: Vec<u16> = harness
        .entries()
        .into_iter()
        .filter(|e| e.stub == "mozart-rvc-stub")
        .map(|e| e.type_)
        .collect();
    let start_pos_b = rvc_cmds_b
        .iter()
        .rposition(|&t| t == ctl::RVC_START_STREAM)
        .expect("expected recovery RVC_START_STREAM after Step 4 failure");
    assert!(
        !rvc_cmds_b[start_pos_b + 1..].contains(&ctl::RVC_STOP_STREAM),
        "poll() must not send RVC_STOP_STREAM after Step 4 recovery: {rvc_cmds_b:?}"
    );
    let job_b_status = call(
        &harness.conn,
        ctl::DAEMON_FILE_STATUS,
        json!({"job_id": job_b}).to_string().as_bytes(),
    );
    assert_eq!(job_b_status.data["state"], "queued");

    assert_eq!(call(&harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"direct"}"#).status, "ok");
    wait_job_state(&harness.conn, &job_b, FileJobState::Completed, Duration::from_secs(10));
}

#[test]
fn calibrate_mute_restore_failure_degrades_and_converges_and_services_stop_clears() {
    let harness = CalibrateHarness::new(
        "cal-mute-fail",
        "[daemon]\nrpc_timeout_ms = 400\nrestart_backoff_ms = 2000\n\n[rvc]\nmodel_id = \"demo\"\n",
        &[],
        &[
            ("MOZART_RVC_STUB_PRELOAD", "demo"),
            ("MOZART_RVC_STUB_CALIBRATE_DELAY_MS", "700"),
        ],
    );
    assert_eq!(call(&harness.conn, ctl::DAEMON_MUTE_SET, br#"{"mute":true}"#).status, "ok");
    assert!(wait_until(POLL_TIMEOUT, || {
        harness.status().pre.is_some_and(|p| p.mute)
    }));

    // Phase 1: (a) mute-restore failure records degraded -> (c) poller convergence clears it.
    harness.clear_log();
    let cal_conn = harness.daemon.connect();
    let handle = std::thread::spawn(move || {
        call_timeout(&cal_conn, ctl::DAEMON_RVC_CALIBRATE, b"{}", CALIBRATE_CLIENT_TIMEOUT)
    });

    // Wait until PRE_SET_MUTE(true) and RVC_CALIBRATE have started, then kill pre_stub before Step 4 restore!
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let entries = harness.entries();
            entries.iter().any(|e| e.stub == "mozart-pre-stub" && e.type_ == ctl::PRE_SET_MUTE)
                && entries.iter().any(|e| e.stub == "mozart-rvc-stub" && e.type_ == ctl::RVC_CALIBRATE)
        }),
        "calibration did not reach RVC_CALIBRATE in time"
    );
    let pre_pid = harness.status().processes.pre.pid.unwrap();
    // SAFETY: pre_pid belongs to supervised pre_stub in this test.
    assert_eq!(unsafe { libc::kill(pre_pid as i32, libc::SIGKILL) }, 0);

    let reply = handle.join().unwrap();
    assert_eq!(reply.status, "ok", "{}", reply.reason);
    let st = harness.status();
    assert!(st.mute, "State::mute must stay true");
    assert!(
        st.degraded.iter().any(|d| d.starts_with("rvc calibrate mute restore:")),
        "expected mute restore degraded reason right after failure, got: {:?}",
        st.degraded
    );

    // Wait for pre_stub respawn (boots with mute=false) and poller to converge pre.mute back to true
    // and clear rvc calibrate mute restore: from degraded!
    assert!(
        wait_until(Duration::from_secs(6), || {
            let s = harness.status();
            s.processes.pre.pid.is_some_and(|p| p != pre_pid)
                && s.pre.as_ref().is_some_and(|p| p.mute)
                && !s.degraded.iter().any(|d| d.starts_with("rvc calibrate mute restore:"))
        }),
        "poller did not converge pre.mute back to saved_mute=true and clear degraded"
    );

    // Phase 2: (b) services stop clears rvc calibrate mute restore: while pre is still down/unconverged.
    harness.clear_log();
    let cal_conn2 = harness.daemon.connect();
    let handle2 = std::thread::spawn(move || {
        call_timeout(&cal_conn2, ctl::DAEMON_RVC_CALIBRATE, b"{}", CALIBRATE_CLIENT_TIMEOUT)
    });
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let entries = harness.entries();
            entries.iter().any(|e| e.stub == "mozart-pre-stub" && e.type_ == ctl::PRE_SET_MUTE)
                && entries.iter().any(|e| e.stub == "mozart-rvc-stub" && e.type_ == ctl::RVC_CALIBRATE)
        }),
        "second calibration did not reach RVC_CALIBRATE in time"
    );
    let pre_pid2 = harness.status().processes.pre.pid.unwrap();
    // SAFETY: pre_pid2 belongs to supervised pre_stub in this test.
    assert_eq!(unsafe { libc::kill(pre_pid2 as i32, libc::SIGKILL) }, 0);
    let reply2 = handle2.join().unwrap();
    assert_eq!(reply2.status, "ok", "{}", reply2.reason);
    assert!(
        wait_until(Duration::from_millis(1000), || harness.status().pre.is_none()),
        "poller did not observe pre down during 2000ms backoff"
    );
    let st2 = harness.status();
    assert!(st2.pre.is_none(), "pre should still be down/unconverged during 2000ms backoff");
    assert!(
        st2.degraded.iter().any(|d| d.starts_with("rvc calibrate mute restore:")),
        "expected mute restore degraded reason while pre is down, got: {:?}",
        st2.degraded
    );

    let stop = call(&harness.conn, ctl::DAEMON_SERVICES_STOP, b"{}");
    assert_eq!(stop.status, "ok", "{}", stop.reason);
    let after_stop = harness.status();
    assert!(
        !after_stop.degraded.iter().any(|d| d.starts_with("rvc calibrate mute restore:")),
        "services stop must clear rvc calibrate mute restore reason while pre was unconverged: {:?}",
        after_stop.degraded
    );
}

#[test]
fn calibrate_keeps_get_status_non_blocking_and_supports_64_backlog() {
    let harness = CalibrateHarness::new(
        "cal-nonblock",
        "[daemon]\nrpc_timeout_ms = 500\n\n[rvc]\nmodel_id = \"demo\"\n",
        &[],
        &[
            ("MOZART_RVC_STUB_PRELOAD", "demo"),
            ("MOZART_RVC_STUB_CALIBRATE_DELAY_MS", "900"),
        ],
    );

    harness.clear_log();
    let cal_conn = harness.daemon.connect();
    let handle = std::thread::spawn(move || {
        call_timeout(&cal_conn, ctl::DAEMON_RVC_CALIBRATE, b"{}", CALIBRATE_CLIENT_TIMEOUT)
    });

    assert!(
        wait_until(POLL_TIMEOUT, || {
            harness
                .entries()
                .iter()
                .any(|e| e.stub == "mozart-rvc-stub" && e.type_ == ctl::RVC_CALIBRATE)
        }),
        "RVC_CALIBRATE did not start"
    );

    // 1. DAEMON_GET_STATUS must respond well under 200 ms while RVC_CALIBRATE holds transition lock.
    let t0 = Instant::now();
    let st_reply = call(&harness.conn, ctl::DAEMON_GET_STATUS, b"{}");
    let status_elapsed = t0.elapsed();
    assert_eq!(st_reply.status, "ok");
    assert!(
        status_elapsed < Duration::from_millis(200),
        "DAEMON_GET_STATUS blocked during calibration: {status_elapsed:?}"
    );

    // 2. Concurrent client burst (> 8 old backlog limit, testing listen(64))
    let sock = harness.daemon.socket.clone();
    let burst: Vec<_> = (0..24)
        .map(|_| {
            let sock = sock.clone();
            std::thread::spawn(move || {
                let conn = Seqpacket::connect_timeout(&sock, Some(Duration::from_secs(2)))
                    .expect("connect inside listen(64) backlog must succeed");
                let r = call(&conn, ctl::DAEMON_GET_STATUS, b"{}");
                assert_eq!(r.status, "ok");
            })
        })
        .collect();
    for th in burst {
        th.join().unwrap();
    }

    let reply = handle.join().unwrap();
    assert_eq!(reply.status, "ok", "{}", reply.reason);
}

#[test]
fn calibrate_route_set_and_output_mode_direct_unblock_during_returning_realtime() {
    let work = TempDir::new("cal-direct-unblock");
    let start_fail_file = work.path().join("start-fail");
    let storage = work.path().join("files");
    let wav = work.path().join("in.wav");
    create_wav(&wav, 4);

    let cfg = format!(
        "[daemon]\nrpc_timeout_ms = 350\n\n[rvc]\nmodel_id = \"demo\"\n\n[file]\nstorage_dir = \"{}\"\n",
        storage.display()
    );
    let start_fail_str = start_fail_file.display().to_string();
    let harness = CalibrateHarness::new(
        "cal-direct-unblock",
        &cfg,
        &[],
        &[
            ("MOZART_RVC_STUB_PRELOAD", "demo"),
            ("MOZART_RVC_STUB_START_FAIL_FILE", &start_fail_str),
        ],
    );

    // ---- Corner 2A: DAEMON_ROUTE_SET({"route":"direct"}) during ReturningRealtime on Route::Rvc ----
    assert_eq!(call(&harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"rvc"}"#).status, "ok");
    assert!(wait_until(POLL_TIMEOUT, || {
        let s = harness.status();
        s.route.active == Route::Rvc
            && s.rvc.as_ref().is_some_and(|r| r.state == "streaming")
            && s.arbiter.gpu.owner == Some(Activity::Realtime)
    }));

    fs::write(&start_fail_file, "1").unwrap();
    let cal_a = harness.calibrate();
    assert_eq!(cal_a.status, "ok", "{}", cal_a.reason);
    let mid_a = harness.status();
    assert_eq!(mid_a.route.active, Route::Rvc);
    assert_eq!(mid_a.arbiter.gpu.owner, Some(Activity::Realtime));
    assert!(mid_a.degraded.iter().any(|d| d.starts_with("rvc calibrate stream restore:")));
    assert!(mid_a.degraded.iter().any(|d| d.starts_with("rvc realtime return:")));

    // Confirm DAEMON_MODEL_USE rejects cleanly with Busy while ReturningRealtime is set on Route::Rvc.
    let model_use = call(&harness.conn, ctl::DAEMON_MODEL_USE, br#"{"model_id":"demo"}"#);
    assert_eq!(model_use.status, "error");
    assert_eq!(model_use.code, ctl::CODE_BUSY);

    // Queue a file job while ReturningRealtime is active, then switch to Direct while fail file still exists.
    let submit_a = submit_file(&harness.conn, &wav, Some("demo"));
    assert_eq!(submit_a.status, "ok", "{}", submit_a.reason);
    let job_a = submit_a.data["job_id"].as_str().unwrap().to_string();
    assert_eq!(
        call(
            &harness.conn,
            ctl::DAEMON_FILE_STATUS,
            json!({"job_id": job_a}).to_string().as_bytes(),
        )
        .data["state"],
        "queued"
    );

    let route_direct = call(&harness.conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"direct"}"#);
    assert_eq!(route_direct.status, "ok", "{}", route_direct.reason);
    assert_eq!(route_direct.data["route"], "direct");

    let after_direct = harness.status();
    assert_eq!(after_direct.route.active, Route::Direct);
    assert_eq!(after_direct.route.desired, Route::Direct);
    assert_eq!(after_direct.arbiter.gpu.owner, None);
    assert!(
        !after_direct.degraded.iter().any(|d| {
            d.starts_with("rvc calibrate") || d.starts_with("rvc realtime return:")
        }),
        "unexpected calibrate/realtime-return degraded after switching direct: {:?}",
        after_direct.degraded
    );

    // Remove start_fail_file so the queued file job can start and complete cleanly.
    fs::remove_file(&start_fail_file).unwrap();
    wait_job_state(&harness.conn, &job_a, FileJobState::Completed, Duration::from_secs(10));
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.arbiter.gpu.owner.is_none() && !s.arbiter.file_return_pending
        }),
        "file GPU lease did not return"
    );
    let final_a = harness.status();
    assert_eq!(final_a.route.active, Route::Direct);
    assert_eq!(final_a.route.desired, Route::Direct);
    assert_eq!(final_a.arbiter.gpu.owner, None);
    assert!(
        !final_a.degraded.iter().any(|d| {
            d.starts_with("rvc calibrate") || d.starts_with("rvc realtime return:")
        }),
        "stale degraded remained after Corner 2A: {:?}",
        final_a.degraded
    );

    // ---- Corner 2B: DAEMON_OUTPUT_MODE_SET({"mode":"direct"}) during ReturningRealtime on Route::Rvc ----
    assert_eq!(
        call(&harness.conn, ctl::DAEMON_OUTPUT_MODE_SET, br#"{"mode":"rvc"}"#).status,
        "ok"
    );
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.output_mode
                .as_ref()
                .is_some_and(|m| m.applied == Some(OutputMode::Rvc) && m.phase == OutputPhase::Applied)
                && s.route.active == Route::Rvc
                && s.rvc.as_ref().is_some_and(|r| r.state == "streaming")
        }),
        "did not enter OutputMode::Rvc"
    );

    fs::write(&start_fail_file, "1").unwrap();
    let cal_b = harness.calibrate();
    assert_eq!(cal_b.status, "ok", "{}", cal_b.reason);
    let mid_b = harness.status();
    assert_eq!(mid_b.route.active, Route::Rvc);
    assert_eq!(mid_b.arbiter.gpu.owner, Some(Activity::Realtime));
    assert!(mid_b.degraded.iter().any(|d| d.starts_with("rvc calibrate stream restore:")));
    assert!(mid_b.degraded.iter().any(|d| d.starts_with("rvc realtime return:")));

    // Even while start_fail_file is STILL active, OutputMode::Direct must converge cleanly without stalling in phase="routing"!
    assert_eq!(
        call(&harness.conn, ctl::DAEMON_OUTPUT_MODE_SET, br#"{"mode":"direct"}"#).status,
        "ok"
    );
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = harness.status();
            s.output_mode
                .as_ref()
                .is_some_and(|m| m.applied == Some(OutputMode::Direct) && m.phase == OutputPhase::Applied)
                && s.route.active == Route::Direct
                && s.route.desired == Route::Direct
                && s.arbiter.gpu.owner.is_none()
                && !s.degraded.iter().any(|d| {
                    d.starts_with("rvc calibrate") || d.starts_with("rvc realtime return:")
                })
        }),
        "OutputMode::Direct stalled while start_fail_file was active: {:?}",
        harness.status()
    );
    fs::remove_file(&start_fail_file).unwrap();
}

#[test]
fn calibrate_direct_and_broadcast_idle_rvc_swap_and_restore_vram_exclusion() {
    let work = TempDir::new("cal-vram-swap");
    let log = work.path().join("commands.log");
    let cfg = format!(
        "[daemon]\nrpc_timeout_ms = 500\n\n[rvc]\nmodel_id = \"demo\"\n\n[process.env]\nMOZART_STUB_LOG = \"{}\"\nMOZART_PRE_STUB_FLOOD = \"1\"\nMOZART_RVC_STUB_CALIBRATE_REQUIRE_FRAMES = \"8\"\n",
        log.display()
    );
    let daemon = DaemonProcess::start_with_config(
        "cal-vram-swap",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);
    let entries = || {
        let text = fs::read_to_string(&log).unwrap_or_default();
        text.lines().filter_map(parse_entry).collect::<Vec<_>>()
    };

    // 1. Managed Direct：RVC 为 idle，校准临时加载 -> 校准 -> 卸载回 idle。
    assert_eq!(
        call(&conn, ctl::DAEMON_OUTPUT_MODE_SET, br#"{"mode":"direct"}"#).status,
        "ok"
    );
    assert!(wait_until(POLL_TIMEOUT, || {
        let s = status(&conn);
        s.output_mode
            .as_ref()
            .is_some_and(|m| m.applied == Some(OutputMode::Direct) && m.phase == OutputPhase::Applied)
            && s.rvc.as_ref().is_some_and(|r| r.state == "idle")
    }));
    fs::write(&log, "").unwrap();
    let direct_cal = call_timeout(
        &conn,
        ctl::DAEMON_RVC_CALIBRATE,
        b"{}",
        Duration::from_millis(ctl::request_timeout_ms(1000, ctl::DAEMON_RVC_CALIBRATE)),
    );
    assert_eq!(direct_cal.status, "ok", "{}", direct_cal.reason);
    assert!(
        wait_until(POLL_TIMEOUT, || {
            status(&conn).rvc.as_ref().is_some_and(|r| r.state == "idle")
        }),
        "Direct 校准后 RVC 必须卸载回 idle"
    );
    let direct_rvc_cmds: Vec<u16> = entries()
        .into_iter()
        .filter(|e| e.stub == "mozart-rvc-stub")
        .map(|e| e.type_)
        .collect();
    let pos_load = direct_rvc_cmds.iter().position(|&c| c == ctl::RVC_LOAD_MODEL).unwrap();
    let pos_cal = direct_rvc_cmds.iter().position(|&c| c == ctl::RVC_CALIBRATE).unwrap();
    let pos_unload = direct_rvc_cmds.iter().position(|&c| c == ctl::RVC_UNLOAD_MODEL).unwrap();
    assert!(pos_load < pos_cal && pos_cal < pos_unload, "{direct_rvc_cmds:?}");

    // 2. Managed Broadcast：TTS 已加载且 RVC 为 idle；校准先卸 TTS -> 载 RVC -> 校准 -> 卸 RVC -> 复载 TTS。
    assert_eq!(
        call(&conn, ctl::DAEMON_OUTPUT_MODE_SET, br#"{"mode":"broadcast"}"#).status,
        "ok"
    );
    assert!(wait_until(POLL_TIMEOUT, || {
        let s = status(&conn);
        s.output_mode
            .as_ref()
            .is_some_and(|m| m.applied == Some(OutputMode::Broadcast) && m.phase == OutputPhase::Applied)
            && s.tts.as_ref().is_some_and(|t| t.model_loaded)
            && s.rvc.as_ref().is_some_and(|r| r.state == "idle")
    }));
    fs::write(&log, "").unwrap();
    let bcast_cal = call_timeout(
        &conn,
        ctl::DAEMON_RVC_CALIBRATE,
        b"{}",
        Duration::from_millis(ctl::request_timeout_ms(1000, ctl::DAEMON_RVC_CALIBRATE)),
    );
    assert_eq!(bcast_cal.status, "ok", "{}", bcast_cal.reason);
    assert!(
        wait_until(POLL_TIMEOUT, || {
            let s = status(&conn);
            s.tts.as_ref().is_some_and(|t| t.model_loaded)
                && s.rvc.as_ref().is_some_and(|r| r.state == "idle")
        }),
        "Broadcast 校准后必须卸载 RVC 并恢复 TTS"
    );
    let bcast_cmds: Vec<(String, u16)> = entries()
        .into_iter()
        .filter(|e| e.stub == "mozart-rvc-stub" || e.stub == "mozart-tts-stub")
        .map(|e| (e.stub, e.type_))
        .collect();
    let p_tts_unload = bcast_cmds
        .iter()
        .position(|(s, c)| s == "mozart-tts-stub" && *c == ctl::TTS_UNLOAD_MODEL)
        .unwrap();
    let p_rvc_load = bcast_cmds
        .iter()
        .position(|(s, c)| s == "mozart-rvc-stub" && *c == ctl::RVC_LOAD_MODEL)
        .unwrap();
    let p_rvc_cal = bcast_cmds
        .iter()
        .position(|(s, c)| s == "mozart-rvc-stub" && *c == ctl::RVC_CALIBRATE)
        .unwrap();
    let p_rvc_unload = bcast_cmds
        .iter()
        .position(|(s, c)| s == "mozart-rvc-stub" && *c == ctl::RVC_UNLOAD_MODEL)
        .unwrap();
    let p_tts_load = bcast_cmds
        .iter()
        .position(|(s, c)| s == "mozart-tts-stub" && *c == ctl::TTS_LOAD_MODEL)
        .unwrap();
    assert!(
        p_tts_unload < p_rvc_load
            && p_rvc_load < p_rvc_cal
            && p_rvc_cal < p_rvc_unload
            && p_rvc_unload < p_tts_load,
        "Broadcast 校准显存交换顺序错误：{bcast_cmds:?}"
    );
}
