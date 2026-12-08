//! `daemon` SPEC-14 集成测试：
//! 1. 可选 `--tier` 透传与非法档位拦截（不停服）；
//! 2. `finder.staging_dir` 受管原料目录信任（含 `manifest.json` 写入 `meta.source`）与路径穿越/符号链接拦截；
//! 3. 单次停服顺次批编译（2 个模型只停服 1 次、只恢复 1 次）及批前预检失败快速拒绝；
//! 4. 批编译部分失败（第 1 个成功发布、第 2 个 OOM 失败记录 `batch_results` 与 `ResourceOrTimeout`、单次恢复）；
//! 5. 结构化失败归因（`ToolchainUnavailable` / `IncompatibleWeight` / `ResourceOrTimeout`）；
//! 6. `DAEMON_FINDER_WAKE`（禁用 `NotReady`、按需拉起、幂等 `already-running`、导入期保持在线且允许唤醒、关停回收与早退报错）；
//! 7. `DAEMON_MODEL_IMPORT_HISTORY`（终态落盘、批记录、失败日志脱敏截断与重启恢复）；
//! 8. `DAEMON_FINDER_CONFIG_SET`（保留注释更新 `[finder]`、清除 `enabled_sources`、拒绝密钥与越界参数）。

mod common;

use common::{call, call_timeout, example, status, wait_exit, wait_ready, wait_until, DaemonProcess};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    DaemonFinderConfigSetData, DaemonFinderWakeData, ModelEntry, ModelImportBatchSubmitData,
    ModelImportFailureClass, ModelImportHistoryData, ModelImportStage, ModelImportState,
    ModelImportStatus, ModelImportSubmitData,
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
import sys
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
    p.add_argument("--sculptor-json-data", default=None)
    p.add_argument("--voice-hint", default=None)
    p.add_argument("--shared-sculptor-dir", type=Path, default=None)
    p.add_argument("--final-dir", type=Path, default=None)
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
        sys.stderr.write(f"build stderr for /home/example-user/staging/{args.model_id}.pth: {reason}\n")
        sys.stderr.flush()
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
fn finder_wake_lifecycle_stays_alive_during_import_and_terminates_on_shutdown() {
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

    // 场景 C：正常按需拉起 → 幂等 already-running → 编译期保持在线且允许唤醒 → daemon 关停回收。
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

    // 触发模型导入：仅重型业务服务停服，mozart-finder 必须保持存活且 DAEMON_FINDER_WAKE 不得返 Busy。
    fs::write(env.ctrl_dir.join("wait_gate"), "1").unwrap();
    let pth = env.write_upload("keep-alive.pth", b"weights");
    let imp = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "keep-alive-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(imp.status, "ok", "{imp:?}");
    assert!(
        wait_until(Duration::from_secs(8), || {
            env.ctrl_dir.join("entered_build").is_file()
        }),
        "导入未进入编译阶段"
    );
    assert!(
        pid_alive(pid1),
        "编译期 mozart-finder (pid {pid1}) 必须保持存活"
    );
    assert!(
        daemon.dir.join("finder.sock").exists(),
        "编译期 finder.sock 必须保持可用"
    );

    let wake_during = call_timeout(&conn, ctl::DAEMON_FINDER_WAKE, b"{}", Duration::from_secs(6));
    assert_eq!(wake_during.status, "ok", "{wake_during:?}");
    let data_during: DaemonFinderWakeData = serde_json::from_value(wake_during.data).unwrap();
    assert_eq!(data_during.state, "already-running");
    assert_eq!(data_during.socket_path, data1.socket_path);
    assert!(pid_alive(pid1));

    // 放行构建完成，finder 仍为同一进程。
    fs::write(env.ctrl_dir.join("release_gate"), "1").unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).state == ModelImportState::Completed
    }));
    assert!(pid_alive(pid1));

    // daemon 关停时必须优雅回收 mozart-finder 子进程。
    let shut = call(&conn, ctl::DAEMON_SHUTDOWN, b"{}");
    assert_eq!(shut.status, "ok", "{shut:?}");
    let exit = wait_exit(&mut daemon.child, Duration::from_secs(10));
    assert!(exit.success(), "daemon shutdown failed: {exit:?}");
    assert!(
        wait_until(Duration::from_secs(3), || !pid_alive(pid1)),
        "daemon 关停后 mozart-finder (pid {pid1}) 不得残留"
    );

    // 场景 D：导入开始前 mozart-finder 尚未启动，活跃编译期间调用 DAEMON_FINDER_WAKE 必须能成功拉起。
    let _ = fs::remove_file(env.ctrl_dir.join("entered_build"));
    let _ = fs::remove_file(env.ctrl_dir.join("release_gate"));
    fs::write(env.ctrl_dir.join("wait_gate"), "1").unwrap();
    let mut daemon2 = DaemonProcess::start_with_config(
        "fb-finder-wake-mid-import",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn2 = daemon2.connect();
    wait_ready(&conn2);

    let pth2 = env.write_upload("wake-mid.pth", b"weights");
    let imp2 = call_timeout(
        &conn2,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth2.to_str().unwrap(),
            "model_id": "wake-mid-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(imp2.status, "ok", "{imp2:?}");
    assert!(wait_until(Duration::from_secs(8), || {
        env.ctrl_dir.join("entered_build").is_file()
    }));

    let wake_mid = call_timeout(&conn2, ctl::DAEMON_FINDER_WAKE, b"{}", Duration::from_secs(6));
    assert_eq!(wake_mid.status, "ok", "{wake_mid:?}");
    let data_mid: DaemonFinderWakeData = serde_json::from_value(wake_mid.data).unwrap();
    assert_eq!(data_mid.state, "running");
    let pid_mid: i32 = fs::read_to_string(daemon2.dir.join("finder-stub.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_alive(pid_mid));

    fs::write(env.ctrl_dir.join("release_gate"), "1").unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn2).state == ModelImportState::Completed
    }));
    let shut2 = call(&conn2, ctl::DAEMON_SHUTDOWN, b"{}");
    assert_eq!(shut2.status, "ok", "{shut2:?}");
    assert!(wait_exit(&mut daemon2.child, Duration::from_secs(10)).success());
    assert!(wait_until(Duration::from_secs(3), || !pid_alive(pid_mid)));
}

#[test]
fn model_import_history_persists_across_restart_and_captures_sanitized_log_tail() {
    let env = TestEnv::new("import-history");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    fs::write(
        env.ctrl_dir.join("fail_build_hist-fail"),
        "InferenceFailed|trtexec failed reading /home/example-user/private/hist-fail.pth",
    )
    .unwrap();

    let cfg = env.base_config(&alpha_dir, "");
    let mut daemon = DaemonProcess::start_full_fresh(
        "fb-history",
        &example("pre_stub"),
        &example("rvc_stub"),
        &example("asr_stub"),
        &example("tts_stub"),
        &example("bridge_stub"),
        &example("llama_stub"),
        &cfg,
        true,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 初始历史为空；非法 limit 返回 InvalidArgument。
    let empty_reply = call(&conn, ctl::DAEMON_MODEL_IMPORT_HISTORY, b"{}");
    assert_eq!(empty_reply.status, "ok", "{empty_reply:?}");
    let empty_data: ModelImportHistoryData = serde_json::from_value(empty_reply.data).unwrap();
    assert!(empty_data.records.is_empty());

    let bad_zero = call(&conn, ctl::DAEMON_MODEL_IMPORT_HISTORY, br#"{"limit":0}"#);
    assert_eq!(bad_zero.status, "error");
    assert_eq!(bad_zero.code, ctl::CODE_INVALID_ARGUMENT);
    let bad_hi = call(&conn, ctl::DAEMON_MODEL_IMPORT_HISTORY, br#"{"limit":51}"#);
    assert_eq!(bad_hi.status, "error");
    assert_eq!(bad_hi.code, ctl::CODE_INVALID_ARGUMENT);

    let pth1 = env.write_upload("hist-ok.pth", b"weights-ok");
    let pth2 = env.write_upload("hist-fail.pth", b"weights-fail");
    let batch_reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT,
        json!({
            "items": [
                {
                    "source_path": pth1.to_str().unwrap(),
                    "model_id": "hist-ok",
                    "item_id": "item-hist-ok",
                    "confirm_stop_services": true
                },
                {
                    "source_path": pth2.to_str().unwrap(),
                    "model_id": "hist-fail",
                    "item_id": "item-hist-fail",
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

    assert!(wait_until(Duration::from_secs(12), || {
        import_status(&conn).state == ModelImportState::Failed
    }));

    let hist_reply = call(&conn, ctl::DAEMON_MODEL_IMPORT_HISTORY, b"{}");
    assert_eq!(hist_reply.status, "ok", "{hist_reply:?}");
    let hist: ModelImportHistoryData = serde_json::from_value(hist_reply.data).unwrap();
    assert_eq!(hist.records.len(), 2, "{hist:?}");

    // 倒序返回：最新失败项在前，成功项在后，且宿主机路径已脱敏。
    let rec_fail = &hist.records[0];
    let rec_ok = &hist.records[1];
    assert_eq!(rec_fail.model_id, "hist-fail");
    assert_eq!(rec_fail.item_id.as_deref(), Some("item-hist-fail"));
    assert_eq!(rec_fail.state, ModelImportState::Failed);
    assert_eq!(
        rec_fail.failure_class,
        Some(ModelImportFailureClass::ResourceOrTimeout)
    );
    assert!(rec_fail.batch_id.is_some());
    assert_eq!(rec_fail.batch_id, rec_ok.batch_id);
    let err_text = rec_fail.error.as_deref().unwrap_or_default();
    assert!(!err_text.contains("/home/example-user"), "{err_text}");
    assert!(err_text.contains("<path>/hist-fail.pth"), "{err_text}");
    let tail_text = rec_fail.log_tail.as_deref().unwrap_or_default();
    assert!(!tail_text.is_empty(), "expected non-empty log_tail");
    assert!(!tail_text.contains("/home/example-user"), "{tail_text}");
    assert!(tail_text.contains("<path>/hist-fail.pth"), "{tail_text}");
    assert!(rec_fail.finished_unix_ms >= rec_fail.started_unix_ms);

    assert_eq!(rec_ok.model_id, "hist-ok");
    assert_eq!(rec_ok.item_id.as_deref(), Some("item-hist-ok"));
    assert_eq!(rec_ok.state, ModelImportState::Completed);
    assert_eq!(rec_ok.stage, ModelImportStage::RestoringServices);
    assert!(rec_ok.log_tail.is_none());

    // limit=1 仅返回最新 1 条。
    let lim1 = call(&conn, ctl::DAEMON_MODEL_IMPORT_HISTORY, br#"{"limit":1}"#);
    assert_eq!(lim1.status, "ok", "{lim1:?}");
    let lim1_data: ModelImportHistoryData = serde_json::from_value(lim1.data).unwrap();
    assert_eq!(lim1_data.records.len(), 1);
    assert_eq!(lim1_data.records[0].model_id, "hist-fail");

    // 重启 daemon 后历史记录依然存在。
    assert!(daemon.dir.join("state/model-import-history.json").is_file());
    let persisted_cfg = fs::read_to_string(daemon.dir.join("config.toml")).unwrap();
    assert_eq!(call(&conn, ctl::DAEMON_SHUTDOWN, b"{}").status, "ok");
    drop(conn);
    assert!(wait_exit(&mut daemon.child, Duration::from_secs(10)).success());
    std::mem::forget(daemon);

    let daemon_restarted = DaemonProcess::start_full_fresh(
        "fb-history",
        &example("pre_stub"),
        &example("rvc_stub"),
        &example("asr_stub"),
        &example("tts_stub"),
        &example("bridge_stub"),
        &example("llama_stub"),
        &persisted_cfg,
        false,
    );
    let conn_after = daemon_restarted.connect();
    wait_ready(&conn_after);

    let after_reply = call(&conn_after, ctl::DAEMON_MODEL_IMPORT_HISTORY, b"{}");
    assert_eq!(after_reply.status, "ok", "{after_reply:?}");
    let after_hist: ModelImportHistoryData = serde_json::from_value(after_reply.data).unwrap();
    assert_eq!(after_hist.records, hist.records);
}

#[test]
fn finder_config_set_preserves_comments_updates_toml_and_rejects_secrets() {
    let env = TestEnv::new("finder-cfg-set");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    let cfg = format!(
        "# top user comment\n{}",
        env.base_config(
            &alpha_dir,
            "\n# keep finder comment\n[finder]\nenabled = true\nmax_tool_steps = 12\n"
        )
    );
    let daemon = DaemonProcess::start_with_config(
        "fb-finder-cfg",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 1. 合法更新非敏感字段：保留注释与 [[models]]，支持 max_tool_steps = 0（不限步数）。
    let set_reply = call(
        &conn,
        ctl::DAEMON_FINDER_CONFIG_SET,
        json!({
            "llm_base_url": "https://api.example.com/v1",
            "llm_model": "gpt-4o-mini",
            "enabled_sources": ["modelscope", "moegirl"],
            "idle_timeout_secs": 900,
            "max_tool_steps": 0
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(set_reply.status, "ok", "{set_reply:?}");
    let set_data: DaemonFinderConfigSetData = serde_json::from_value(set_reply.data).unwrap();
    assert!(set_data.updated);

    let toml_text = fs::read_to_string(daemon.dir.join("config.toml")).unwrap();
    assert!(toml_text.contains("# top user comment"), "{toml_text}");
    assert!(toml_text.contains("# keep finder comment"), "{toml_text}");
    assert!(toml_text.contains("[[models]]"), "{toml_text}");
    assert!(toml_text.contains("id = \"alpha\""), "{toml_text}");

    let reloaded = mozart_core::config::Config::load_from(Some(&daemon.dir.join("config.toml")))
        .unwrap();
    let finder_cfg = reloaded.finder.unwrap();
    assert_eq!(finder_cfg.llm_base_url, "https://api.example.com/v1");
    assert_eq!(finder_cfg.llm_model, "gpt-4o-mini");
    assert_eq!(
        finder_cfg.enabled_sources,
        Some(vec!["modelscope".to_string(), "moegirl".to_string()])
    );
    assert_eq!(finder_cfg.idle_timeout_secs, 900);
    assert_eq!(finder_cfg.max_tool_steps, 0);

    // 2. enabled_sources = null 清除覆盖回到默认源集合。
    let clear_reply = call(
        &conn,
        ctl::DAEMON_FINDER_CONFIG_SET,
        br#"{"enabled_sources":null}"#,
    );
    assert_eq!(clear_reply.status, "ok", "{clear_reply:?}");
    let reloaded_clear =
        mozart_core::config::Config::load_from(Some(&daemon.dir.join("config.toml"))).unwrap();
    assert_eq!(reloaded_clear.finder.unwrap().enabled_sources, None);

    // 3. 空 patch 返回 updated = false。
    let noop_reply = call(&conn, ctl::DAEMON_FINDER_CONFIG_SET, b"{}");
    assert_eq!(noop_reply.status, "ok", "{noop_reply:?}");
    let noop_data: DaemonFinderConfigSetData = serde_json::from_value(noop_reply.data).unwrap();
    assert!(!noop_data.updated);

    // 4. 密钥字段与超界 max_tool_steps 必须被拒绝且不污染 TOML。
    let secret_reply = call(
        &conn,
        ctl::DAEMON_FINDER_CONFIG_SET,
        br#"{"llm_api_key":"sk-demo-never-write"}"#,
    );
    assert_eq!(secret_reply.status, "error");
    assert_eq!(secret_reply.code, ctl::CODE_INVALID_ARGUMENT);

    let bad_steps = call(
        &conn,
        ctl::DAEMON_FINDER_CONFIG_SET,
        br#"{"max_tool_steps":201}"#,
    );
    assert_eq!(bad_steps.status, "error");
    assert_eq!(bad_steps.code, ctl::CODE_INVALID_ARGUMENT);

    let final_toml = fs::read_to_string(daemon.dir.join("config.toml")).unwrap();
    assert!(!final_toml.contains("sk-demo-never-write"));
    assert!(!final_toml.contains("201"));
}
