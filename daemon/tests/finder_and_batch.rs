//! `daemon` SPEC-14 集成测试：
//! 1. 可选 `--tier` 透传与非法档位拦截（不停服）；
//! 2. `finder.staging_dir` 受管原料目录信任（含 `manifest.json` 写入 `meta.source`）与路径穿越/符号链接拦截；
//! 3. 单次停服顺次批编译（2 个模型只停服 1 次、只恢复 1 次）及批前预检失败快速拒绝；
//! 4. 批编译部分失败（第 1 个成功发布、第 2 个 OOM 失败记录 `batch_results` 与 `ResourceOrTimeout`、单次恢复）；
//! 5. 结构化失败归因（`ToolchainUnavailable` / `IncompatibleWeight` / `ResourceOrTimeout`）；
//! 6. `DAEMON_FINDER_WAKE`（禁用 `NotReady`、按需拉起、幂等 `already-running`、编译期让位退出、关停回收与早退报错）。

mod common;

use common::{call, call_timeout, example, status, wait_exit, wait_ready, wait_until, DaemonProcess};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    DaemonFinderWakeData, ModelEntry, ModelImportBatchSubmitData, ModelImportFailureClass,
    ModelImportState, ModelImportStatus, ModelImportSubmitData,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mozart-finder-batch-it-{tag}-{}-{}",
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

fn sample_png() -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend_from_slice(b"demo-avatar-payload");
    out
}

fn create_model_assets(dir: &Path, model_id: &str, sample_rate: u32) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("config.json"),
        json!({
            "data": { "sampling_rate": sample_rate },
            "model": { "emb_channels": 768 },
            "spk": { "id": 0 },
            "f0": true,
            "version": "v2"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(dir.join(format!("{model_id}.engine")), b"file-engine").unwrap();
    fs::write(dir.join(format!("{model_id}-front.engine")), b"rt-front").unwrap();
    fs::write(
        dir.join(format!("{model_id}-decoder.engine")),
        b"rt-decoder",
    )
    .unwrap();
}

/// 支持 `--tier` 记录、按 `model_id` 定向失败与错误码控制的 Python 桩 `import_model.py`。
const BATCH_STUB_IMPORT_SCRIPT: &str = r#"#!/usr/bin/env python3
import argparse
import json
from pathlib import Path
import shutil
import time


def emit(payload):
    print(json.dumps(payload, ensure_ascii=False, separators=(",", ":")), flush=True)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--source", type=Path, required=True)
    p.add_argument("--index", type=Path, default=None)
    p.add_argument("--model-id", required=True)
    p.add_argument("--output-dir", type=Path, default=None)
    p.add_argument("--work-dir", type=Path, default=None)
    p.add_argument("--rvc-source", type=Path, default=None)
    p.add_argument("--trtexec", type=Path, default=None)
    p.add_argument("--tier", default=None)
    p.add_argument("--max-extract-bytes", type=int, default=0)
    p.add_argument("--check-only", action="store_true")
    args = p.parse_args()

    ctrl_dir = Path(__file__).resolve().parent / "ctrl"

    emit({"event": "stage", "stage": "preflight", "percent": 5, "detail": "checking"})
    if not args.source.is_file():
        emit({"event": "error", "code": "InvalidArgument", "reason": "missing source"})
        return 2

    fail_check_per_id = ctrl_dir / f"fail_check_{args.model_id}"
    if args.check_only and fail_check_per_id.exists():
        reason = fail_check_per_id.read_text(encoding="utf-8").strip() or "unsupported checkpoint"
        emit({"event": "error", "code": "InvalidArgument", "reason": reason})
        return 2

    if args.check_only:
        emit({
            "event": "done",
            "model_id": args.model_id,
            "sample_rate": 40000,
            "emb_channels": 768,
            "has_index": args.index is not None,
            "has_sculptor": False,
            "extracted_avatar": None,
        })
        return 0

    if args.tier is not None:
        (ctrl_dir / f"seen_tier_{args.model_id}").write_text(args.tier, encoding="utf-8")

    emit({"event": "stage", "stage": "exporting", "percent": 25, "detail": "exporting"})
    emit({"event": "stage", "stage": "compiling_realtime", "percent": 55, "detail": "rt"})

    (ctrl_dir / "entered_build").write_text(str(args.model_id), encoding="utf-8")
    gate_file = ctrl_dir / "release_gate"
    if (ctrl_dir / "wait_gate").exists():
        while not gate_file.exists():
            time.sleep(0.05)

    fail_spec = ctrl_dir / f"fail_build_{args.model_id}"
    if fail_spec.exists():
        raw = fail_spec.read_text(encoding="utf-8").strip()
        if "|" in raw:
            code, reason = raw.split("|", 1)
        else:
            code, reason = "InferenceFailed", raw or "build failed"
        emit({"event": "error", "code": code, "reason": reason})
        return 2 if code == "InvalidArgument" else 1

    if (ctrl_dir / "slow_build").exists():
        time.sleep(0.15)

    emit({"event": "stage", "stage": "compiling_file", "percent": 85, "detail": "file"})

    assert args.output_dir is not None
    args.output_dir.mkdir(parents=True, exist_ok=True)
    (args.output_dir / "config.json").write_text(
        json.dumps({
            "version": "v2",
            "f0": True,
            "data": {"sampling_rate": 40000},
            "model": {"emb_channels": 768},
            "spk": {"id": 0, "count": 1},
        }),
        encoding="utf-8",
    )
    (args.output_dir / f"{args.model_id}.engine").write_bytes(b"file-engine")
    (args.output_dir / f"{args.model_id}-front.engine").write_bytes(b"rt-front")
    (args.output_dir / f"{args.model_id}-decoder.engine").write_bytes(b"rt-decoder")
    if args.index is not None:
        shutil.copy2(args.index, args.output_dir / f"{args.model_id}.index")

    emit({
        "event": "done",
        "model_id": args.model_id,
        "sample_rate": 40000,
        "emb_channels": 768,
        "has_index": args.index is not None,
        "has_sculptor": False,
        "extracted_avatar": None,
    })
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
"#;

/// 轻量 Python 桩 `mozart-finder`：校验 `--config` 参数、绑定 `run_dir/finder.sock` 并优雅处理 SIGTERM。
const STUB_FINDER_SCRIPT: &str = r#"#!/usr/bin/env python3
import argparse
import os
from pathlib import Path
import signal
import socket
import sys


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--config", type=Path, default=None)
    args = p.parse_args()

    run_dir = Path(os.environ["MOZART_RUN_DIR"])
    sock_path = run_dir / "finder.sock"
    pid_file = run_dir / "finder-stub.pid"
    cfg_record = run_dir / "finder-stub.config"

    if os.environ.get("STUB_FINDER_FAIL_EARLY") == "1":
        sys.stderr.write("stub finder intentional startup failure\n")
        sys.stderr.flush()
        return 1

    if args.config is not None:
        cfg_record.write_text(str(args.config), encoding="utf-8")
    pid_file.write_text(str(os.getpid()), encoding="utf-8")

    try:
        sock_path.unlink()
    except FileNotFoundError:
        pass

    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(str(sock_path))
    srv.listen(8)
    srv.settimeout(0.2)

    stopping = False

    def handle_term(_sig, _frame):
        nonlocal stopping
        stopping = True

    signal.signal(signal.SIGTERM, handle_term)
    signal.signal(signal.SIGINT, handle_term)
    print("stub finder ready", flush=True)

    try:
        while not stopping:
            try:
                conn, _ = srv.accept()
                conn.close()
            except socket.timeout:
                continue
            except OSError:
                break
    finally:
        srv.close()
        try:
            sock_path.unlink()
        except FileNotFoundError:
            pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
"#;

struct TestEnv {
    ws: TempDir,
    models_dir: PathBuf,
    import_staging_dir: PathBuf,
    finder_staging_dir: PathBuf,
    tools_dir: PathBuf,
    ctrl_dir: PathBuf,
    rvc_source: PathBuf,
    python_bin: PathBuf,
    trtexec: PathBuf,
    file_storage_dir: PathBuf,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let ws = TempDir::new(tag);
        let models_dir = ws.path().join("models");
        let import_staging_dir = models_dir.join(".import-staging");
        let finder_staging_dir = ws.path().join("finder-staging");
        let tools_dir = ws.path().join("tools");
        let ctrl_dir = tools_dir.join("ctrl");
        let rvc_source = ws.path().join("rvc-src");
        let file_storage_dir = ws.path().join("file-storage");
        fs::create_dir_all(&models_dir).unwrap();
        fs::create_dir_all(&finder_staging_dir).unwrap();
        fs::create_dir_all(&ctrl_dir).unwrap();
        fs::create_dir_all(&rvc_source).unwrap();

        let script = tools_dir.join("import_model.py");
        fs::write(&script, BATCH_STUB_IMPORT_SCRIPT).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let trtexec = ws.path().join("trtexec-stub");
        fs::write(&trtexec, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&trtexec, fs::Permissions::from_mode(0o755)).unwrap();

        let python_bin = PathBuf::from("/usr/bin/python3");
        assert!(python_bin.is_file(), "/usr/bin/python3 required");

        Self {
            ws,
            models_dir,
            import_staging_dir,
            finder_staging_dir,
            tools_dir,
            ctrl_dir,
            rvc_source,
            python_bin,
            trtexec,
            file_storage_dir,
        }
    }

    fn base_config(&self, alpha_dir: &Path, extra_toml: &str) -> String {
        format!(
            r#"[daemon]
rpc_timeout_ms = 500
start_timeout_ms = 5000

[rvc]
models_dir = {models_dir:?}
model_id = "alpha"

[file]
storage_dir = {file_storage:?}

[model_import]
enabled = true
python_bin = {python_bin:?}
tools_dir = {tools_dir:?}
rvc_source = {rvc_source:?}
trtexec = {trtexec:?}
min_free_disk_bytes = 1024

[[models]]
id = "alpha"
type = "rvc"
path = {alpha_dir:?}
{extra_toml}
"#,
            models_dir = self.models_dir.to_string_lossy(),
            file_storage = self.file_storage_dir.to_string_lossy(),
            python_bin = self.python_bin.to_string_lossy(),
            tools_dir = self.tools_dir.to_string_lossy(),
            rvc_source = self.rvc_source.to_string_lossy(),
            trtexec = self.trtexec.to_string_lossy(),
            alpha_dir = alpha_dir.to_string_lossy(),
        )
    }

    fn write_upload(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let dir = self.ws.path().join("uploads");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn write_counting_rvc_wrapper(&self) -> (PathBuf, PathBuf) {
        let log_file = self.ws.path().join("rvc_starts.log");
        let wrapper = self.ws.path().join("rvc_counting_wrapper.sh");
        let real_rvc = example("rvc_stub");
        let body = format!(
            "#!/bin/sh\necho start >> {:?}\nexec {:?} \"$@\"\n",
            log_file.to_string_lossy(),
            real_rvc.to_string_lossy(),
        );
        fs::write(&wrapper, body).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        (wrapper, log_file)
    }

    fn write_finder_stub(&self) -> PathBuf {
        let script = self.ws.path().join("finder_stub.py");
        fs::write(&script, STUB_FINDER_SCRIPT).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    }
}

fn import_status(conn: &ctl::Seqpacket) -> ModelImportStatus {
    let reply = call(conn, ctl::DAEMON_MODEL_IMPORT_STATUS, b"{}");
    assert_eq!(reply.status, "ok", "{reply:?}");
    serde_json::from_value(reply.data).unwrap()
}

fn list_models(conn: &ctl::Seqpacket) -> Vec<ModelEntry> {
    let reply = call(conn, ctl::DAEMON_MODEL_LIST, b"{}");
    assert_eq!(reply.status, "ok", "{reply:?}");
    serde_json::from_value(reply.data["models"].clone()).unwrap()
}

fn staging_is_empty(staging_dir: &Path) -> bool {
    match fs::read_dir(staging_dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => panic!("read staging dir: {err}"),
    }
}

fn start_count(log_file: &Path) -> usize {
    fs::read_to_string(log_file)
        .map(|text| text.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: kill(pid, 0) 仅探测进程存在性。
    let rc = unsafe { libc::kill(pid, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rfind(')')
        .and_then(|idx| stat.get(idx + 1..))
        .and_then(|rest| rest.split_whitespace().next());
    !matches!(state, Some("Z" | "X" | "x") | None)
}

#[test]
fn tier_forwarding_and_invalid_tier_rejection() {
    let env = TestEnv::new("tier");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "fb-tier",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);
    let rvc_pid_before = status(&conn).processes.rvc.pid.unwrap();

    let pth = env.write_upload("demo.pth", b"fake-pth");

    // 1. 非法 tier 当场返回 InvalidArgument，且不停服。
    let bad = call(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "demo-voice",
            "tier": "ultra",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(bad.status, "error");
    assert_eq!(bad.code, ctl::CODE_INVALID_ARGUMENT);
    assert_eq!(status(&conn).processes.rvc.pid, Some(rvc_pid_before));

    // 2. 合法 tier ("compact") 必须透传给 import_model.py。
    let ok = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "demo-voice",
            "tier": "compact",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(ok.status, "ok", "{ok:?}");
    let submitted: ModelImportSubmitData = serde_json::from_value(ok.data).unwrap();
    assert_eq!(submitted.model_id, "demo-voice");

    assert!(
        wait_until(Duration::from_secs(10), || {
            import_status(&conn).state == ModelImportState::Completed
        }),
        "status: {:?}",
        import_status(&conn)
    );
    assert_eq!(
        fs::read_to_string(env.ctrl_dir.join("seen_tier_demo-voice")).unwrap(),
        "compact"
    );
    assert!(env.models_dir.join("demo-voice/config.json").is_file());
}

#[test]
fn staging_curated_entry_trusted_and_escapes_rejected() {
    let env = TestEnv::new("staging-trust");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    let extra = format!(
        "\n[finder]\nenabled = true\nstaging_dir = {:?}\n",
        env.finder_staging_dir.to_string_lossy()
    );
    let cfg = env.base_config(&alpha_dir, &extra);
    let daemon = DaemonProcess::start_with_config(
        "fb-staging",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);
    let rvc_pid_before = status(&conn).processes.rvc.pid.unwrap();

    // 构造受管原料条目目录与外部逃逸目标。
    let item_dir = env.finder_staging_dir.join("item-demo-1");
    fs::create_dir_all(&item_dir).unwrap();
    fs::write(item_dir.join("demo-voice.pth"), b"curated-weights").unwrap();
    fs::write(item_dir.join("demo-voice.index"), b"curated-index").unwrap();
    fs::write(item_dir.join("avatar.png"), sample_png()).unwrap();
    fs::write(
        item_dir.join("manifest.json"),
        json!({
            "item_id": "item-demo-1",
            "source_id": "huggingface",
            "repo_id": "example/demo-voice",
            "license": "mit"
        })
        .to_string(),
    )
    .unwrap();

    let outside_pth = env.write_upload("outside.pth", b"outside");
    let link_dir = env.finder_staging_dir.join("escape-link");
    std::os::unix::fs::symlink(outside_pth.parent().unwrap(), &link_dir).unwrap();
    let outside_alias = env.ws.path().join("uploads/alias-to-staging");
    std::os::unix::fs::symlink(&item_dir, &outside_alias).unwrap();

    // 1. 路径穿越、staging 内符号链接逃逸、以及外部祖先符号链接指入 staging 均须拒绝且不停服。
    for bad_path in [
        format!("{}/../../uploads/outside.pth", item_dir.display()),
        link_dir.join("outside.pth").to_string_lossy().into_owned(),
        outside_alias
            .join("demo-voice.pth")
            .to_string_lossy()
            .into_owned(),
    ] {
        let resp = call(
            &conn,
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            json!({
                "source_path": bad_path,
                "model_id": "bad-escape",
                "confirm_stop_services": true
            })
            .to_string()
            .as_bytes(),
        );
        assert_eq!(resp.code, ctl::CODE_INVALID_ARGUMENT, "{resp:?}");
    }
    assert_eq!(status(&conn).processes.rvc.pid, Some(rvc_pid_before));

    // 2. 合法受管原料目录直接导入：自动读取 .pth/.index/avatar 并从 manifest.json 写入 meta.source。
    let resp = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": item_dir.to_str().unwrap(),
            "model_id": "curated-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(resp.status, "ok", "{resp:?}");
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).state == ModelImportState::Completed
    }));

    let models = list_models(&conn);
    let curated = models
        .iter()
        .find(|m| m.id == "curated-voice")
        .expect("curated model must appear in model list");
    let meta = curated.meta.as_ref().unwrap();
    assert_eq!(
        meta.source.as_deref(),
        Some("huggingface: example/demo-voice (mit)")
    );
    assert!(meta.avatar_version.is_some());
    assert!(env.models_dir.join("curated-voice/curated-voice.index").is_file());
}

#[test]
fn batch_compile_stops_once_and_restores_once_for_two_items() {
    let env = TestEnv::new("batch-ok");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);
    let (rvc_wrapper, rvc_starts_log) = env.write_counting_rvc_wrapper();

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "fb-batch-ok",
        &example("pre_stub"),
        &rvc_wrapper,
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);
    assert_eq!(start_count(&rvc_starts_log), 1, "初始启动应只拉起 1 次 rvc");

    let pth1 = env.write_upload("voice-one.pth", b"weights-1");
    let pth2 = env.write_upload("voice-two.pth", b"weights-2");

    // 1. 批前守卫：空批、重复显式 ID、预检失败均当场拒绝且绝不停服。
    let empty_resp = call(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT,
        json!({"items": [], "confirm_stop_services": true})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(empty_resp.code, ctl::CODE_INVALID_ARGUMENT);

    let dup_resp = call(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT,
        json!({
            "items": [
                {"source_path": pth1.to_str().unwrap(), "model_id": "dup-id", "confirm_stop_services": true},
                {"source_path": pth2.to_str().unwrap(), "model_id": "dup-id", "confirm_stop_services": true}
            ],
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(dup_resp.code, ctl::CODE_INVALID_ARGUMENT);

    fs::write(env.ctrl_dir.join("fail_check_voice-two"), "missing f0").unwrap();
    let preflight_fail = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT,
        json!({
            "items": [
                {"source_path": pth1.to_str().unwrap(), "model_id": "voice-one", "confirm_stop_services": true},
                {"source_path": pth2.to_str().unwrap(), "model_id": "voice-two", "confirm_stop_services": true}
            ],
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(preflight_fail.code, ctl::CODE_INVALID_ARGUMENT);
    assert_eq!(start_count(&rvc_starts_log), 1, "预检失败不得触发停服");
    assert!(staging_is_empty(&env.import_staging_dir));
    fs::remove_file(env.ctrl_dir.join("fail_check_voice-two")).unwrap();

    // 2. 正常 2 条顺次批编译：停服 1 次、恢复 1 次，两条均发布且注册可见。
    let batch_reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT,
        json!({
            "items": [
                {
                    "source_path": pth1.to_str().unwrap(),
                    "model_id": "voice-one",
                    "tier": "balanced",
                    "confirm_stop_services": true
                },
                {
                    "source_path": pth2.to_str().unwrap(),
                    "model_id": "voice-two",
                    "tier": "compact",
                    "confirm_stop_services": true
                }
            ],
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(batch_reply.status, "ok", "{batch_reply:?}");
    let submitted: ModelImportBatchSubmitData = serde_json::from_value(batch_reply.data).unwrap();
    assert!(!submitted.batch_id.is_empty());
    assert_eq!(submitted.jobs.len(), 2);
    assert_eq!(submitted.jobs[0].model_id, "voice-one");
    assert_eq!(submitted.jobs[1].model_id, "voice-two");

    assert!(
        wait_until(Duration::from_secs(12), || {
            import_status(&conn).state == ModelImportState::Completed
        }),
        "batch did not complete: {:?}",
        import_status(&conn)
    );

    let done = import_status(&conn);
    assert_eq!(done.batch_id.as_deref(), Some(submitted.batch_id.as_str()));
    assert_eq!(done.batch_index, Some(2));
    assert_eq!(done.batch_total, Some(2));
    assert_eq!(done.batch_results.len(), 2);
    assert_eq!(done.batch_results[0].model_id, "voice-one");
    assert_eq!(done.batch_results[0].state, ModelImportState::Completed);
    assert_eq!(done.batch_results[1].model_id, "voice-two");
    assert_eq!(done.batch_results[1].state, ModelImportState::Completed);
    assert!(done.failure_class.is_none());

    // 两个模型的 tier 均分别透传。
    assert_eq!(
        fs::read_to_string(env.ctrl_dir.join("seen_tier_voice-one")).unwrap(),
        "balanced"
    );
    assert_eq!(
        fs::read_to_string(env.ctrl_dir.join("seen_tier_voice-two")).unwrap(),
        "compact"
    );

    // 仅停服 1 次、恢复 1 次：总启动次数 = 初始 1 次 + 批末恢复 1 次 = 2 次。
    assert_eq!(
        start_count(&rvc_starts_log),
        2,
        "2 条批编译必须只停服 1 次并恢复 1 次"
    );
    assert!(staging_is_empty(&env.import_staging_dir));

    let models = list_models(&conn);
    assert!(models.iter().any(|m| m.id == "voice-one"));
    assert!(models.iter().any(|m| m.id == "voice-two"));
}

#[test]
fn batch_partial_failure_keeps_succeeded_item_and_reports_failure_class() {
    let env = TestEnv::new("batch-partial");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);
    let (rvc_wrapper, rvc_starts_log) = env.write_counting_rvc_wrapper();

    fs::write(
        env.ctrl_dir.join("fail_build_voice-oom"),
        "InferenceFailed|trtexec out of memory",
    )
    .unwrap();

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "fb-batch-partial",
        &example("pre_stub"),
        &rvc_wrapper,
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    let pth1 = env.write_upload("good.pth", b"weights-good");
    let pth2 = env.write_upload("oom.pth", b"weights-oom");

    let reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT,
        json!({
            "items": [
                {"source_path": pth1.to_str().unwrap(), "model_id": "voice-good", "confirm_stop_services": true},
                {"source_path": pth2.to_str().unwrap(), "model_id": "voice-oom", "confirm_stop_services": true}
            ],
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(reply.status, "ok", "{reply:?}");

    assert!(
        wait_until(Duration::from_secs(12), || {
            import_status(&conn).state == ModelImportState::Failed
        }),
        "batch did not settle Failed: {:?}",
        import_status(&conn)
    );

    let st = import_status(&conn);
    assert_eq!(st.failure_class, Some(ModelImportFailureClass::ResourceOrTimeout));
    assert_eq!(st.batch_total, Some(2));
    assert_eq!(st.batch_results.len(), 2);
    assert_eq!(st.batch_results[0].model_id, "voice-good");
    assert_eq!(st.batch_results[0].state, ModelImportState::Completed);
    assert!(st.batch_results[0].failure_class.is_none());
    assert_eq!(st.batch_results[1].model_id, "voice-oom");
    assert_eq!(st.batch_results[1].state, ModelImportState::Failed);
    assert_eq!(
        st.batch_results[1].failure_class,
        Some(ModelImportFailureClass::ResourceOrTimeout)
    );
    assert!(st.batch_results[1]
        .error
        .as_deref()
        .is_some_and(|e| e.contains("out of memory")));

    // 第 1 个成功模型已发布且可见；第 2 个失败模型不留目录与暂存；业务服务仅恢复 1 次。
    assert!(env.models_dir.join("voice-good/config.json").is_file());
    assert!(!env.models_dir.join("voice-oom").exists());
    assert!(staging_is_empty(&env.import_staging_dir));
    assert_eq!(start_count(&rvc_starts_log), 2);
    assert!(list_models(&conn).iter().any(|m| m.id == "voice-good"));
}

#[test]
fn structured_failure_class_distinguishes_toolchain_and_incompatible_weight() {
    let env = TestEnv::new("failure-class");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "fb-fail-class",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    let pth = env.write_upload("sample.pth", b"weights");

    // 1. 工具链不可用。
    fs::write(
        env.ctrl_dir.join("fail_build_voice-tc"),
        "Internal|trtexec executable not found",
    )
    .unwrap();
    let r1 = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "voice-tc",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(r1.status, "ok", "{r1:?}");
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).state == ModelImportState::Failed
    }));
    assert_eq!(
        import_status(&conn).failure_class,
        Some(ModelImportFailureClass::ToolchainUnavailable)
    );

    // 2. 权重不兼容。
    fs::write(
        env.ctrl_dir.join("fail_build_voice-incompat"),
        "InvalidArgument|unsupported RVC version 'v1'; Mozart requires 'v2'",
    )
    .unwrap();
    let r2 = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "voice-incompat",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(r2.status, "ok", "{r2:?}");
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).model_id.as_deref() == Some("voice-incompat")
            && import_status(&conn).state == ModelImportState::Failed
    }));
    assert_eq!(
        import_status(&conn).failure_class,
        Some(ModelImportFailureClass::IncompatibleWeight)
    );
}

#[test]
fn finder_wake_lifecycle_yields_on_import_and_terminates_on_shutdown() {
    let env = TestEnv::new("finder-wake");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);
    let finder_stub = env.write_finder_stub();

    // 场景 A：enabled = false 返回 NotReady。
    {
        let cfg_disabled = env.base_config(&alpha_dir, "\n[finder]\nenabled = false\n");
        let daemon = DaemonProcess::start_with_config(
            "fb-finder-off",
            &example("pre_stub"),
            &example("rvc_stub"),
            &cfg_disabled,
        );
        let conn = daemon.connect();
        wait_ready(&conn);
        let wake = call(&conn, ctl::DAEMON_FINDER_WAKE, b"{}");
        assert_eq!(wake.status, "error");
        assert_eq!(wake.code, ctl::CODE_NOT_READY);
    }

    // 场景 B：子进程启动即早退，返回 Internal。
    {
        let extra = format!(
            "\n[process]\nfinder_bin = {:?}\n\n[process.env]\nSTUB_FINDER_FAIL_EARLY = \"1\"\n\n[finder]\nenabled = true\n",
            finder_stub.to_string_lossy()
        );
        let cfg_fail = env.base_config(&alpha_dir, &extra);
        let daemon = DaemonProcess::start_with_config(
            "fb-finder-fail",
            &example("pre_stub"),
            &example("rvc_stub"),
            &cfg_fail,
        );
        let conn = daemon.connect();
        wait_ready(&conn);
        let wake = call_timeout(&conn, ctl::DAEMON_FINDER_WAKE, b"{}", Duration::from_secs(6));
        assert_eq!(wake.status, "error");
        assert_eq!(wake.code, ctl::CODE_INTERNAL);
        assert!(wake.reason.contains("exited"), "{wake:?}");
    }

    // 场景 C：正常按需拉起 → 幂等 already-running → 编译期让位退出 → 再次唤醒 → daemon 关停回收。
    let extra = format!(
        "\n[process]\nfinder_bin = {:?}\n\n[finder]\nenabled = true\n",
        finder_stub.to_string_lossy()
    );
    let cfg = env.base_config(&alpha_dir, &extra);
    let mut daemon = DaemonProcess::start_with_config(
        "fb-finder-ok",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    let wake1 = call_timeout(&conn, ctl::DAEMON_FINDER_WAKE, b"{}", Duration::from_secs(6));
    assert_eq!(wake1.status, "ok", "{wake1:?}");
    let data1: DaemonFinderWakeData = serde_json::from_value(wake1.data).unwrap();
    assert_eq!(data1.state, "running");
    assert_eq!(PathBuf::from(&data1.socket_path), daemon.dir.join("finder.sock"));
    assert!(daemon.dir.join("logs/finder.log").is_file());
    let passed_cfg = fs::read_to_string(daemon.dir.join("finder-stub.config")).unwrap();
    assert_eq!(PathBuf::from(passed_cfg.trim()), daemon.dir.join("config.toml"));
    let pid1: i32 = fs::read_to_string(daemon.dir.join("finder-stub.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_alive(pid1));

    // 二次唤醒返回 already-running，复用同一进程。
    let wake2 = call_timeout(&conn, ctl::DAEMON_FINDER_WAKE, b"{}", Duration::from_secs(6));
    assert_eq!(wake2.status, "ok", "{wake2:?}");
    let data2: DaemonFinderWakeData = serde_json::from_value(wake2.data).unwrap();
    assert_eq!(data2.state, "already-running");
    assert_eq!(data2.socket_path, data1.socket_path);
    assert!(pid_alive(pid1));

    // 触发模型导入：进入停服编译阶段前必须终止 mozart-finder 让出内存，且编译期间拒绝重新唤醒（Busy）。
    fs::write(env.ctrl_dir.join("wait_gate"), "1").unwrap();
    let pth = env.write_upload("yield.pth", b"weights");
    let imp = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "yield-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(imp.status, "ok", "{imp:?}");
    assert!(
        wait_until(Duration::from_secs(8), || {
            env.ctrl_dir.join("entered_build").is_file() && !pid_alive(pid1)
        }),
        "编译期 mozart-finder (pid {pid1}) 未退出让位"
    );

    // 活跃导入期间 DAEMON_FINDER_WAKE 必须返回 Busy，绝不重新拉起 mozart-finder。
    let busy_wake = call(&conn, ctl::DAEMON_FINDER_WAKE, b"{}");
    assert_eq!(busy_wake.status, "error", "{busy_wake:?}");
    assert_eq!(busy_wake.code, ctl::CODE_BUSY, "{busy_wake:?}");
    assert!(
        busy_wake.reason.contains("model import is in progress"),
        "{busy_wake:?}"
    );
    assert!(
        !daemon.dir.join("finder.sock").exists(),
        "编译期被 Busy 拒绝时不得拉起 finder.sock"
    );

    // 放行构建完成。
    fs::write(env.ctrl_dir.join("release_gate"), "1").unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).state == ModelImportState::Completed
    }));

    // 导入结束后可再次唤醒新的 mozart-finder。
    let wake3 = call_timeout(&conn, ctl::DAEMON_FINDER_WAKE, b"{}", Duration::from_secs(6));
    assert_eq!(wake3.status, "ok", "{wake3:?}");
    let data3: DaemonFinderWakeData = serde_json::from_value(wake3.data).unwrap();
    assert_eq!(data3.state, "running");
    let pid3: i32 = fs::read_to_string(daemon.dir.join("finder-stub.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_alive(pid3));
    assert_ne!(pid3, pid1);

    // daemon 关停时必须优雅回收 mozart-finder 子进程。
    let shut = call(&conn, ctl::DAEMON_SHUTDOWN, b"{}");
    assert_eq!(shut.status, "ok", "{shut:?}");
    let exit = wait_exit(&mut daemon.child, Duration::from_secs(10));
    assert!(exit.success(), "daemon shutdown failed: {exit:?}");
    assert!(
        wait_until(Duration::from_secs(3), || !pid_alive(pid3)),
        "daemon 关停后 mozart-finder (pid {pid3}) 不得残留"
    );
}
