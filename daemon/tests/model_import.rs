//! `daemon` 单实例模型导入托管端到端集成测试（SPEC-13）。
//! 使用真实 `mozart-daemon` + `pre_stub`/`rvc_stub` + 轻量 Python 桩脚本，覆盖：
//! 1. 业务运行态完整导入：停服前预检 → 自动停服 → 阶段跟踪 → 原子发布 + `meta/` + `[[models]]` → 自动恢复 → `DAEMON_MODEL_LIST` 立即可见；
//! 2. `confirm_stop_services = false` 拒绝且不停服；
//! 3. 预检失败（`--check-only` 报错）拒绝、业务服务保持原 PID 不停服、暂存目录清理干净；
//! 4. 显式重名 ID 拒覆盖与省略 ID 自动 slug 避重；
//! 5. 构建中途取消（含孙进程组强杀、暂存清理、状态 `cancelled`、原运行业务服务自动恢复）；
//! 6. 活跃导入期间拒绝业务控制命令（回 `Busy`）而只读/取消/关停可用，且 daemon 关停时回收子进程组与暂存目录；
//! 7. 显式 `enabled = false` 或工具链缺失时 daemon 正常启动、`available == false`、提交回 `NotReady`。

mod common;

use common::{call, call_timeout, example, status, submit_file, wait_ready, wait_until, DaemonProcess};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    Activity, ModelEntry, ModelImportCancelData, ModelImportFailureClass, ModelImportHistoryData,
    ModelImportStage, ModelImportState, ModelImportStatus, ModelImportSubmitData, ProcessState,
    VoiceHint,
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
            "mozart-model-import-it-{tag}-{}-{}",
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
    out.extend_from_slice(b"import-integration-png");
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

/// 轻量 Python 桩 `import_model.py`：完全遵循真实脚本 CLI 参数与 stdout JSON 事件契约，
/// 支持通过标记文件控制 `--check-only` 失败、阶段暂停门闩、派生孙进程（验证进程组取消）
/// 与输出压缩包提取头像。
const STUB_IMPORT_SCRIPT: &str = r#"#!/usr/bin/env python3
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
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
    p.add_argument("--sculptor-json-data", default=None)
    p.add_argument("--voice-hint", default=None)
    p.add_argument("--shared-sculptor-dir", type=Path, default=None)
    p.add_argument("--final-dir", type=Path, default=None)
    p.add_argument("--max-extract-bytes", type=int, default=0)
    p.add_argument("--check-only", action="store_true")
    args = p.parse_args()

    ctrl_dir = Path(__file__).resolve().parent / "ctrl"
    sculptor_record = {
        "sculptor_json_data": args.sculptor_json_data,
        "voice_hint": args.voice_hint,
        "shared_sculptor_dir": str(args.shared_sculptor_dir) if args.shared_sculptor_dir else None,
        "final_dir": str(args.final_dir) if args.final_dir else None,
    }
    record_name = (
        f"seen_check_sculptor_{args.model_id}.json"
        if args.check_only
        else f"seen_build_sculptor_{args.model_id}.json"
    )
    (ctrl_dir / record_name).write_text(json.dumps(sculptor_record), encoding="utf-8")

    emit({"event": "stage", "stage": "preflight", "percent": 5, "detail": "checking"})
    if not args.source.is_file():
        emit({"event": "error", "code": "InvalidArgument", "reason": "missing source"})
        return 2

    fail_check = ctrl_dir / "fail_check"
    if args.check_only and fail_check.exists():
        reason = fail_check.read_text(encoding="utf-8").strip() or "unsupported checkpoint"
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

    emit({"event": "stage", "stage": "exporting", "percent": 25, "detail": "exporting onnx"})

    # 如测试要求：派生一个不响应默认逻辑的孙进程并记录 PID，用于验证整个进程组被回收。
    grandchild_pid_file = ctrl_dir / "grandchild_pid"
    grandchild = None
    if (ctrl_dir / "spawn_grandchild").exists():
        grandchild = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(60)"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        grandchild_pid_file.write_text(str(grandchild.pid), encoding="utf-8")

    emit({"event": "stage", "stage": "compiling_realtime", "percent": 55, "detail": "compiling rt"})

    entered_file = ctrl_dir / "entered_build"
    entered_file.write_text(str(os.getpid()), encoding="utf-8")

    gate_file = ctrl_dir / "release_gate"
    if (ctrl_dir / "wait_gate").exists():
        while not gate_file.exists():
            time.sleep(0.05)

    fail_build = ctrl_dir / "fail_build"
    if fail_build.exists():
        reason = fail_build.read_text(encoding="utf-8").strip() or "build failed"
        emit({"event": "error", "code": "InferenceFailed", "reason": reason})
        return 1

    if grandchild is not None:
        grandchild.terminate()
        grandchild.wait()

    emit({"event": "stage", "stage": "compiling_file", "percent": 85, "detail": "compiling file"})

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

    extracted_avatar = None
    bundled_avatar_src = ctrl_dir / "bundled_avatar_bytes"
    if bundled_avatar_src.exists() and args.work_dir is not None:
        args.work_dir.mkdir(parents=True, exist_ok=True)
        dst = args.work_dir / "avatar.png"
        shutil.copy2(bundled_avatar_src, dst)
        extracted_avatar = str(dst)

    emit({
        "event": "done",
        "model_id": args.model_id,
        "sample_rate": 40000,
        "emb_channels": 768,
        "has_index": args.index is not None,
        "has_sculptor": False,
        "extracted_avatar": extracted_avatar,
    })
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
"#;

struct ImportTestEnv {
    ws: TempDir,
    models_dir: PathBuf,
    staging_dir: PathBuf,
    tools_dir: PathBuf,
    ctrl_dir: PathBuf,
    rvc_source: PathBuf,
    python_bin: PathBuf,
    trtexec: PathBuf,
}

impl ImportTestEnv {
    fn new(tag: &str) -> Self {
        let ws = TempDir::new(tag);
        let models_dir = ws.path().join("models");
        let staging_dir = models_dir.join(".import-staging");
        let tools_dir = ws.path().join("tools");
        let ctrl_dir = tools_dir.join("ctrl");
        let rvc_source = ws.path().join("rvc-src");
        fs::create_dir_all(&models_dir).unwrap();
        fs::create_dir_all(&ctrl_dir).unwrap();
        fs::create_dir_all(&rvc_source).unwrap();

        let script = tools_dir.join("import_model.py");
        fs::write(&script, STUB_IMPORT_SCRIPT).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let trtexec = ws.path().join("trtexec-stub");
        fs::write(&trtexec, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&trtexec, fs::Permissions::from_mode(0o755)).unwrap();

        let python_bin = PathBuf::from("/usr/bin/python3");
        assert!(python_bin.is_file(), "/usr/bin/python3 is required for stub tests");

        Self {
            ws,
            models_dir,
            staging_dir,
            tools_dir,
            ctrl_dir,
            rvc_source,
            python_bin,
            trtexec,
        }
    }

    fn base_config(&self, alpha_dir: &Path, extra_import: &str) -> String {
        format!(
            r#"[daemon]
rpc_timeout_ms = 500
start_timeout_ms = 5000

[rvc]
models_dir = {models_dir:?}
model_id = "alpha"

[model_import]
enabled = true
python_bin = {python_bin:?}
tools_dir = {tools_dir:?}
rvc_source = {rvc_source:?}
trtexec = {trtexec:?}
min_free_disk_bytes = 1024
{extra_import}

[[models]]
id = "alpha"
type = "rvc"
path = {alpha_dir:?}
"#,
            models_dir = self.models_dir.to_string_lossy(),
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

fn pid_alive(pid: i32) -> bool {
    // SAFETY: kill(pid, 0) 仅探测进程存在性。
    let rc = unsafe { libc::kill(pid, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
        return false;
    }
    // 沙箱内 PID 1 可能暂不回收僵尸进程，排除已终止的 Z/X 态。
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
fn end_to_end_import_stops_services_tracks_stages_publishes_and_restores() {
    let env = ImportTestEnv::new("e2e");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    // 开启阶段门闩，确保测试能稳定观测到停服态与 compiling_realtime 阶段。
    fs::write(env.ctrl_dir.join("wait_gate"), "1").unwrap();

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "import-e2e",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // GetStatus 应包含可用导入摘要。
    let init_status = status(&conn);
    let init_import = init_status.model_import.expect("model_import in status");
    assert!(init_import.available);
    assert_eq!(init_import.state, ModelImportState::Idle);

    let pth = env.write_upload("Frieren_40k.pth", b"fake-pth-weights");
    let index = env.write_upload("Frieren_40k.index", b"fake-index");
    let avatar = env.write_upload("face.png", &sample_png());

    let submit_body = json!({
        "source_path": pth.to_str().unwrap(),
        "index_path": index.to_str().unwrap(),
        "model_id": "frieren-40k",
        "meta": {
            "display_name": "芙莉莲",
            "tags": ["动漫", "40k"],
            "note": "轻柔女声",
            "voice_hint": "female",
            "source": "自备素材"
        },
        "avatar_path": avatar.to_str().unwrap(),
        "confirm_stop_services": true
    })
    .to_string();
    let reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        submit_body.as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(reply.status, "ok", "{reply:?}");
    let submitted: ModelImportSubmitData = serde_json::from_value(reply.data).unwrap();
    assert_eq!(submitted.model_id, "frieren-40k");
    assert_eq!(submitted.state, ModelImportState::Running);

    // 模拟适配器在 submit 返回后立即删除原始上传临时文件，验证受管副本隔离。
    fs::remove_file(&pth).unwrap();
    fs::remove_file(&index).unwrap();
    fs::remove_file(&avatar).unwrap();

    // 等待进入编译阶段，确认业务服务已被自动暂停且阶段进度已解析。
    assert!(
        wait_until(Duration::from_secs(8), || {
            let st = import_status(&conn);
            let sys = status(&conn);
            st.state == ModelImportState::Running
                && st.stage == Some(ModelImportStage::CompilingRealtime)
                && st.percent == 55
                && !sys.services_active
                && sys.processes.rvc.state == ProcessState::Stopped
        }),
        "未观测到停服与 compiling_realtime 阶段：{:?}",
        import_status(&conn)
    );

    // 放行构建完成。
    fs::write(env.ctrl_dir.join("release_gate"), "1").unwrap();

    assert!(
        wait_until(Duration::from_secs(10), || {
            import_status(&conn).state == ModelImportState::Completed
        }),
        "导入未完成：{:?}",
        import_status(&conn)
    );

    let done = import_status(&conn);
    assert_eq!(done.percent, 100);
    assert_eq!(done.model_id.as_deref(), Some("frieren-40k"));
    assert!(done.error.is_none());

    // 确认原子发布产物完整且暂存目录已清空。
    let published = env.models_dir.join("frieren-40k");
    assert!(published.join("config.json").is_file());
    assert!(published.join("frieren-40k.engine").is_file());
    assert!(published.join("frieren-40k-front.engine").is_file());
    assert!(published.join("frieren-40k-decoder.engine").is_file());
    assert!(published.join("frieren-40k.index").is_file());
    assert!(published.join("meta/info.json").is_file());
    assert!(published.join("meta/avatar.png").is_file());
    assert!(staging_is_empty(&env.staging_dir), "暂存目录应已清空");

    // 确认 [[models]] 已写回配置，且业务服务已自动恢复并立即可查 DAEMON_MODEL_LIST。
    let toml_text = fs::read_to_string(daemon.dir.join("config.toml")).unwrap();
    assert!(toml_text.contains("id = \"frieren-40k\""), "{toml_text}");

    let sys_after = status(&conn);
    assert!(sys_after.services_active);
    assert_eq!(sys_after.processes.rvc.state, ProcessState::Running);

    let models = list_models(&conn);
    let frieren = models
        .iter()
        .find(|m| m.id == "frieren-40k")
        .expect("新导入模型必须在 DAEMON_MODEL_LIST 中立即可见");
    let meta = frieren.meta.as_ref().unwrap();
    assert_eq!(meta.display_name, "芙莉莲");
    assert_eq!(meta.tags, vec!["动漫", "40k"]);
    assert_eq!(meta.voice_hint, Some(VoiceHint::Female));
    assert!(meta.avatar_version.is_some());
    let caps = frieren.capabilities.as_ref().unwrap();
    assert_eq!(caps.sample_rate, Some(40_000));
    assert!(caps.has_realtime);
    assert!(caps.has_file);

    // 额外验证：压缩包内非法头像应记录日志跳过而不毁掉整个导入，且省略 model_id 自动生成 slug。
    let _ = fs::remove_file(env.ctrl_dir.join("wait_gate"));
    fs::write(env.ctrl_dir.join("bundled_avatar_bytes"), b"not-an-image").unwrap();
    let pth2 = env.write_upload("Frieren_40k.pth", b"fake-pth-2");
    let reply2 = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth2.to_str().unwrap(),
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(reply2.status, "ok", "{reply2:?}");
    let submitted2: ModelImportSubmitData = serde_json::from_value(reply2.data).unwrap();
    assert_eq!(submitted2.model_id, "frieren-40k-2");
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).state == ModelImportState::Completed
    }));
    let published2 = env.models_dir.join("frieren-40k-2");
    assert!(published2.join("meta/info.json").is_file());
    assert!(!published2.join("meta/avatar.png").exists());
}

#[test]
fn rejects_unconfirmed_preflight_failure_and_duplicate_without_stopping_services() {
    let env = ImportTestEnv::new("preflight-guard");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);
    // 磁盘已存在但未注册的同名目录也必须拒覆盖。
    fs::create_dir_all(env.models_dir.join("disk-only")).unwrap();

    let cfg = env.base_config(&alpha_dir, "max_upload_bytes = 64");
    let daemon = DaemonProcess::start_with_config(
        "import-preflight",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);
    let rvc_pid_before = status(&conn).processes.rvc.pid.unwrap();
    let pre_pid_before = status(&conn).processes.pre.pid.unwrap();

    let pth = env.write_upload("test.pth", b"fake-pth");

    // 0. 符号链接源与超限上传当场拒绝且不停服。
    let link_pth = env.ws.path().join("uploads/link.pth");
    std::os::unix::fs::symlink(&pth, &link_pth).unwrap();
    let sym_resp = call(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": link_pth.to_str().unwrap(),
            "model_id": "sym-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(sym_resp.code, ctl::CODE_INVALID_ARGUMENT);

    let big_pth = env.write_upload("big.pth", &[b'x'; 128]);
    let big_resp = call(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": big_pth.to_str().unwrap(),
            "model_id": "big-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(big_resp.code, ctl::CODE_INVALID_ARGUMENT);

    // 1. confirm_stop_services = false 当场拒绝。
    let unconfirmed = call(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "new-voice",
            "confirm_stop_services": false
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(unconfirmed.status, "error");
    assert_eq!(unconfirmed.code, ctl::CODE_INVALID_ARGUMENT);

    // 2. 重名 ID（注册表已有 alpha，或磁盘已有 disk-only）当场拒绝覆盖。
    for dup_id in ["alpha", "disk-only"] {
        let dup = call(
            &conn,
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            json!({
                "source_path": pth.to_str().unwrap(),
                "model_id": dup_id,
                "confirm_stop_services": true
            })
            .to_string()
            .as_bytes(),
        );
        assert_eq!(dup.status, "error", "应拒绝重名：{dup_id}");
        assert_eq!(dup.code, ctl::CODE_INVALID_ARGUMENT);
    }

    // 3. 预检子进程（--check-only）失败当场拒绝，绝不停服，暂存目录清理干净。
    fs::write(env.ctrl_dir.join("fail_check"), "unsupported RVC version v1").unwrap();
    let bad_ckpt = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "bad-v1",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(bad_ckpt.status, "error");
    assert_eq!(bad_ckpt.code, ctl::CODE_INVALID_ARGUMENT);
    assert!(bad_ckpt.reason.contains("v1"), "reason: {}", bad_ckpt.reason);

    // 确认业务服务全程未被暂停（PID 不变、services_active 保持 true）、暂存干净。
    let sys = status(&conn);
    assert!(sys.services_active);
    assert_eq!(sys.processes.rvc.pid, Some(rvc_pid_before));
    assert_eq!(sys.processes.pre.pid, Some(pre_pid_before));
    assert_eq!(import_status(&conn).state, ModelImportState::Idle);
    assert!(staging_is_empty(&env.staging_dir));
}

#[test]
fn cancel_mid_build_kills_process_group_cleans_staging_and_restores_services() {
    let env = ImportTestEnv::new("cancel");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    fs::write(env.ctrl_dir.join("wait_gate"), "1").unwrap();
    fs::write(env.ctrl_dir.join("spawn_grandchild"), "1").unwrap();

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "import-cancel",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 空闲态取消应回 NotReady。
    let idle_cancel = call(&conn, ctl::DAEMON_MODEL_IMPORT_CANCEL, b"{}");
    assert_eq!(idle_cancel.code, ctl::CODE_NOT_READY);

    let pth = env.write_upload("slow.pth", b"fake-pth");
    let reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "cancelled-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(reply.status, "ok", "{reply:?}");
    let submitted: ModelImportSubmitData = serde_json::from_value(reply.data).unwrap();

    // 等构建子进程进入并派生孙进程。
    let grandchild_file = env.ctrl_dir.join("grandchild_pid");
    assert!(
        wait_until(Duration::from_secs(8), || {
            grandchild_file.is_file() && env.ctrl_dir.join("entered_build").is_file()
        }),
        "桩脚本未进入构建阶段"
    );
    let grandchild_pid: i32 = fs::read_to_string(&grandchild_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_alive(grandchild_pid), "孙进程应在取消前存活");

    // 传入不匹配的 job_id 必须回 InvalidArgument。
    let wrong_id = call(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_CANCEL,
        br#"{"job_id":"import_wrong"}"#,
    );
    assert_eq!(wrong_id.code, ctl::CODE_INVALID_ARGUMENT);

    // 正式取消。
    let cancel_reply = call(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_CANCEL,
        json!({"job_id": submitted.job_id}).to_string().as_bytes(),
    );
    assert_eq!(cancel_reply.status, "ok", "{cancel_reply:?}");
    let cancel_data: ModelImportCancelData = serde_json::from_value(cancel_reply.data).unwrap();
    assert_eq!(cancel_data.job_id, submitted.job_id);
    assert_eq!(cancel_data.state, ModelImportState::Cancelling);

    // 等取消落终态。
    assert!(
        wait_until(Duration::from_secs(10), || {
            import_status(&conn).state == ModelImportState::Cancelled
        }),
        "导入未转为 cancelled：{:?}",
        import_status(&conn)
    );

    // 验证孙进程组已彻底退出、暂存已清、未产生目标目录、未写回 TOML、且业务服务已恢复。
    assert!(
        wait_until(Duration::from_secs(2), || !pid_alive(grandchild_pid)),
        "孙进程 {grandchild_pid} 未随进程组终止"
    );
    assert!(staging_is_empty(&env.staging_dir));
    assert!(!env.models_dir.join("cancelled-voice").exists());
    let toml_text = fs::read_to_string(daemon.dir.join("config.toml")).unwrap();
    assert!(!toml_text.contains("cancelled-voice"));

    let sys = status(&conn);
    assert!(sys.services_active);
    assert_eq!(sys.processes.rvc.state, ProcessState::Running);
    assert!(sys.rvc.is_some());
}

#[test]
fn active_import_blocks_conflicting_commands_and_shutdown_reaps_process_group() {
    let env = ImportTestEnv::new("busy-and-shutdown");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);
    let beta_dir = env.models_dir.join("beta");
    create_model_assets(&beta_dir, "beta", 48_000);

    fs::write(env.ctrl_dir.join("wait_gate"), "1").unwrap();
    fs::write(env.ctrl_dir.join("spawn_grandchild"), "1").unwrap();

    let cfg = format!(
        "{}\n[[models]]\nid = \"beta\"\ntype = \"rvc\"\npath = {:?}\n",
        env.base_config(&alpha_dir, ""),
        beta_dir.to_string_lossy()
    );
    let mut daemon = DaemonProcess::start_with_config(
        "import-busy",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    let pth = env.write_upload("busy.pth", b"fake-pth");
    let wav = env.write_upload("clip.wav", b"fake-wav");

    let reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "busy-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(reply.status, "ok", "{reply:?}");

    let grandchild_file = env.ctrl_dir.join("grandchild_pid");
    assert!(wait_until(Duration::from_secs(8), || {
        grandchild_file.is_file() && env.ctrl_dir.join("entered_build").is_file()
    }));
    let grandchild_pid: i32 = fs::read_to_string(&grandchild_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // 活跃导入期间：拒绝全部冲突业务命令并统一返回 Busy（含 services_stop 与业务服务 restart）。
    for (cmd, body) in [
        (
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            json!({"source_path": pth.to_str().unwrap(), "model_id": "second", "confirm_stop_services": true}).to_string(),
        ),
        (ctl::DAEMON_SERVICES_START, "{}".to_string()),
        (ctl::DAEMON_SERVICES_STOP, "{}".to_string()),
        (ctl::DAEMON_RESTART, r#"{"service":"pre"}"#.to_string()),
        (ctl::DAEMON_RESTART, r#"{"service":"rvc"}"#.to_string()),
        (ctl::DAEMON_ROUTE_SET, r#"{"route":"rvc"}"#.to_string()),
        (
            ctl::DAEMON_OUTPUT_MODE_SET,
            r#"{"mode":"direct"}"#.to_string(),
        ),
        (ctl::DAEMON_MODEL_USE, r#"{"model_id":"beta"}"#.to_string()),
        (
            ctl::DAEMON_FILE_SUBMIT,
            json!({"path": wav.to_str().unwrap(), "model_id": "alpha"}).to_string(),
        ),
        (ctl::DAEMON_MODEL_REMOVE, r#"{"model_id":"beta"}"#.to_string()),
        (ctl::DAEMON_MODEL_RELOAD, "{}".to_string()),
    ] {
        let resp = call(&conn, cmd, body.as_bytes());
        assert_eq!(resp.status, "error", "命令 {cmd:#06x} 应被拒绝");
        assert_eq!(
            resp.code,
            ctl::CODE_BUSY,
            "命令 {cmd:#06x} 应回 Busy，实际：{resp:?}"
        );
        assert!(
            resp.reason.contains("model import is in progress"),
            "命令 {cmd:#06x} 应由活跃模型导入守卫拒绝，实际：{resp:?}"
        );
    }

    // 只读命令（GetStatus / ImportStatus / MetaGet / AvatarFetch）保持可用。
    let st = status(&conn);
    assert_eq!(
        st.model_import.as_ref().unwrap().state,
        ModelImportState::Running
    );
    let meta_get = call(&conn, ctl::DAEMON_MODEL_META_GET, br#"{"model_id":"alpha"}"#);
    assert_eq!(meta_get.status, "ok", "{meta_get:?}");
    let avatar_fetch = call(
        &conn,
        ctl::DAEMON_MODEL_AVATAR_FETCH,
        br#"{"model_id":"alpha"}"#,
    );
    assert_eq!(avatar_fetch.code, ctl::CODE_NOT_READY);

    // 直接触发 DAEMON_SHUTDOWN：必须终止导入子进程组并清理暂存目录，不留孤儿。
    let shut = call(&conn, ctl::DAEMON_SHUTDOWN, b"{}");
    assert_eq!(shut.status, "ok", "{shut:?}");
    let exit = common::wait_exit(&mut daemon.child, Duration::from_secs(10));
    assert!(exit.success(), "daemon 关停应正常退出：{exit:?}");
    assert!(
        wait_until(Duration::from_secs(2), || !pid_alive(grandchild_pid)),
        "daemon 关停后孙进程 {grandchild_pid} 不得残留"
    );
    assert!(staging_is_empty(&env.staging_dir), "daemon 关停后暂存应清空");
}

#[test]
fn stopped_services_stay_stopped_after_import() {
    let env = ImportTestEnv::new("stay-stopped");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "import-stopped",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 先手动停服。
    let stop = call_timeout(
        &conn,
        ctl::DAEMON_SERVICES_STOP,
        b"{}",
        Duration::from_secs(6),
    );
    assert_eq!(stop.status, "ok", "{stop:?}");
    assert!(!status(&conn).services_active);

    fs::write(env.ctrl_dir.join("wait_gate"), "1").unwrap();
    let pth = env.write_upload("offline.pth", b"fake-pth");
    let reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "offline-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(reply.status, "ok", "{reply:?}");
    // 原本已停服时，初始阶段直接进入 exporting 而非 stopping_services。
    let immediate = import_status(&conn);
    assert_ne!(
        immediate.stage,
        Some(ModelImportStage::StoppingServices),
        "原本停服时不得误报 stopping_services：{immediate:?}"
    );
    assert!(immediate.percent >= 15, "{immediate:?}");

    fs::write(env.ctrl_dir.join("release_gate"), "1").unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).state == ModelImportState::Completed
    }));

    // 导入前服务本来就是停的，完成后必须保持停服态。
    assert!(!status(&conn).services_active);
    assert!(env.models_dir.join("offline-voice/config.json").is_file());
}

#[test]
fn disabled_or_missing_toolchain_boots_cleanly_and_reports_not_ready() {
    let env = ImportTestEnv::new("disabled");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);
    let pth = env.write_upload("a.pth", b"fake");

    // 场景 1：显式 enabled = false。
    let cfg_disabled = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[rvc]
models_dir = {models_dir:?}
model_id = "alpha"

[model_import]
enabled = false
python_bin = {python_bin:?}
tools_dir = {tools_dir:?}
rvc_source = {rvc_source:?}
trtexec = {trtexec:?}

[[models]]
id = "alpha"
type = "rvc"
path = {alpha_dir:?}
"#,
        models_dir = env.models_dir.to_string_lossy(),
        python_bin = env.python_bin.to_string_lossy(),
        tools_dir = env.tools_dir.to_string_lossy(),
        rvc_source = env.rvc_source.to_string_lossy(),
        trtexec = env.trtexec.to_string_lossy(),
        alpha_dir = alpha_dir.to_string_lossy(),
    );
    {
        let daemon = DaemonProcess::start_with_config(
            "import-disabled",
            &example("pre_stub"),
            &example("rvc_stub"),
            &cfg_disabled,
        );
        let conn = daemon.connect();
        wait_ready(&conn);

        let st = status(&conn).model_import.unwrap();
        assert!(!st.available);
        assert_eq!(
            st.unavailable_reason.as_deref(),
            Some("model import is disabled by config")
        );
        let submit = call(
            &conn,
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            json!({"source_path": pth.to_str().unwrap(), "confirm_stop_services": true})
                .to_string()
                .as_bytes(),
        );
        assert_eq!(submit.code, ctl::CODE_NOT_READY);
    }

    // 场景 2：工具链缺失（python_bin 不存在），daemon 仍正常启动。
    let cfg_missing = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[rvc]
models_dir = {models_dir:?}
model_id = "alpha"

[model_import]
enabled = true
python_bin = "/nonexistent/mozart-python"
tools_dir = {tools_dir:?}
rvc_source = {rvc_source:?}
trtexec = {trtexec:?}

[[models]]
id = "alpha"
type = "rvc"
path = {alpha_dir:?}
"#,
        models_dir = env.models_dir.to_string_lossy(),
        tools_dir = env.tools_dir.to_string_lossy(),
        rvc_source = env.rvc_source.to_string_lossy(),
        trtexec = env.trtexec.to_string_lossy(),
        alpha_dir = alpha_dir.to_string_lossy(),
    );
    {
        let daemon = DaemonProcess::start_with_config(
            "import-missing",
            &example("pre_stub"),
            &example("rvc_stub"),
            &cfg_missing,
        );
        let conn = daemon.connect();
        wait_ready(&conn);

        let st = status(&conn).model_import.unwrap();
        assert!(!st.available);
        assert!(st.unavailable_reason.is_some());
        let submit = call(
            &conn,
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            json!({"source_path": pth.to_str().unwrap(), "confirm_stop_services": true})
                .to_string()
                .as_bytes(),
        );
        assert_eq!(submit.code, ctl::CODE_NOT_READY);
    }
}

#[test]
fn rejects_import_with_busy_when_file_job_holds_gpu() {
    let env = ImportTestEnv::new("file-gpu-busy");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    let file_storage = env.ws.path().join("file-storage");
    let slow_ffmpeg = env.ws.path().join("slow-ffmpeg");
    fs::write(&slow_ffmpeg, "#!/bin/sh\nsleep 30\n").unwrap();
    fs::set_permissions(&slow_ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = format!(
        "{}\n[file]\nstorage_dir = {:?}\nffmpeg_path = {:?}\n",
        env.base_config(&alpha_dir, ""),
        file_storage.to_string_lossy(),
        slow_ffmpeg.to_string_lossy(),
    );
    let daemon = DaemonProcess::start_with_config(
        "import-file-busy",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 提交文件任务并等待其占用 GPU。
    let wav = env.write_upload("clip.wav", b"RIFF-fake-wav-payload");
    let file_submit = submit_file(&conn, &wav, Some("alpha"));
    assert_eq!(file_submit.status, "ok", "{file_submit:?}");
    let file_job_id = file_submit.data["job_id"].as_str().unwrap().to_string();

    assert!(
        wait_until(Duration::from_secs(5), || {
            status(&conn).arbiter.gpu.owner == Some(Activity::File)
        }),
        "文件任务未占有 GPU"
    );

    // 文件任务占 GPU 期间提交模型导入必须回 Busy、不停服且不残留暂存目录。
    let pth = env.write_upload("blocked.pth", b"fake-pth");
    let import_reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "blocked-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(import_reply.status, "error");
    assert_eq!(import_reply.code, ctl::CODE_BUSY, "{import_reply:?}");
    assert!(status(&conn).services_active);
    assert!(staging_is_empty(&env.staging_dir));

    // 取消文件任务收尾，避免阻塞清理。
    let _ = call(
        &conn,
        ctl::DAEMON_FILE_CANCEL,
        json!({"job_id": file_job_id}).to_string().as_bytes(),
    );
}

#[test]
fn build_failure_cleans_staging_and_restores_running_services() {
    let env = ImportTestEnv::new("build-fail");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    fs::write(env.ctrl_dir.join("fail_build"), "trtexec out of memory").unwrap();

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "import-build-fail",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    let pth = env.write_upload("oom.pth", b"fake-pth");
    let reply = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "oom-voice",
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(reply.status, "ok", "{reply:?}");

    assert!(
        wait_until(Duration::from_secs(10), || {
            import_status(&conn).state == ModelImportState::Failed
        }),
        "构建失败未落 Failed：{:?}",
        import_status(&conn)
    );

    let failed = import_status(&conn);
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|e| e.contains("trtexec out of memory")),
        "失败原因丢失：{failed:?}"
    );
    assert!(staging_is_empty(&env.staging_dir), "构建失败后暂存必须清空");
    assert!(!env.models_dir.join("oom-voice").exists());
    let toml_text = fs::read_to_string(daemon.dir.join("config.toml")).unwrap();
    assert!(!toml_text.contains("oom-voice"));

    // 原运行中的业务服务必须已自动恢复。
    let sys = status(&conn);
    assert!(sys.services_active);
    assert_eq!(sys.processes.rvc.state, ProcessState::Running);
    assert!(sys.rvc.is_some());
}

#[test]
fn post_install_rvc_verification_reloads_or_fails_when_model_missing() {
    let env = ImportTestEnv::new("rvc-verify");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);
    let pth = env.write_upload("verify.pth", b"fake-pth");

    // 场景 A：rvc 重启后初始清单漏报新模型（MOZART_RVC_STUB_MODELS = "alpha"），
    // daemon 主动触发一次 RVC_RELOAD_REGISTRY 后复查成功，导入才落 Completed。
    {
        let cfg = env.base_config(
            &alpha_dir,
            "\n[process.env]\nMOZART_RVC_STUB_MODELS = \"alpha\"\n",
        );
        let daemon = DaemonProcess::start_with_config(
            "import-rvc-reload-ok",
            &example("pre_stub"),
            &example("rvc_stub"),
            &cfg,
        );
        let conn = daemon.connect();
        wait_ready(&conn);

        let reply = call_timeout(
            &conn,
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            json!({
                "source_path": pth.to_str().unwrap(),
                "model_id": "reloaded-voice",
                "confirm_stop_services": true
            })
            .to_string()
            .as_bytes(),
            Duration::from_secs(10),
        );
        assert_eq!(reply.status, "ok", "{reply:?}");
        assert!(
            wait_until(Duration::from_secs(10), || {
                import_status(&conn).state == ModelImportState::Completed
            }),
            "经 RVC_RELOAD_REGISTRY 补刷后应完成：{:?}",
            import_status(&conn)
        );
        assert!(list_models(&conn).iter().any(|m| m.id == "reloaded-voice" && m.exists));
    }

    // 场景 B：rvc 忽略重载且始终不列出新模型，导入必须在 restoring_services 阶段明确 Failed，
    // 绝不静默上报 Completed，且历史与 degraded 均记录诊断信息。
    {
        let cfg = env.base_config(
            &alpha_dir,
            "\n[process.env]\nMOZART_RVC_STUB_MODELS = \"alpha\"\nMOZART_RVC_STUB_IGNORE_RELOAD = \"1\"\n",
        );
        let daemon = DaemonProcess::start_with_config(
            "import-rvc-missing-fail",
            &example("pre_stub"),
            &example("rvc_stub"),
            &cfg,
        );
        let conn = daemon.connect();
        wait_ready(&conn);

        let reply = call_timeout(
            &conn,
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            json!({
                "source_path": pth.to_str().unwrap(),
                "model_id": "ghost-voice",
                "confirm_stop_services": true
            })
            .to_string()
            .as_bytes(),
            Duration::from_secs(10),
        );
        assert_eq!(reply.status, "ok", "{reply:?}");
        assert!(
            wait_until(Duration::from_secs(10), || {
                import_status(&conn).state == ModelImportState::Failed
            }),
            "rvc 漏报模型时不得静默 Completed：{:?}",
            import_status(&conn)
        );

        let st = import_status(&conn);
        assert_eq!(st.stage, Some(ModelImportStage::RestoringServices));
        assert_eq!(st.failure_class, Some(ModelImportFailureClass::ResourceOrTimeout));
        assert!(
            st.error
                .as_deref()
                .is_some_and(|e| e.contains("ghost-voice") && e.contains("did not list")),
            "{st:?}"
        );
        let sys = status(&conn);
        assert!(
            sys.degraded
                .iter()
                .any(|d| d.contains("model import service restore:") && d.contains("ghost-voice")),
            "{:?}",
            sys.degraded
        );

        let hist_reply = call(&conn, ctl::DAEMON_MODEL_IMPORT_HISTORY, b"{}");
        assert_eq!(hist_reply.status, "ok", "{hist_reply:?}");
        let hist: ModelImportHistoryData = serde_json::from_value(hist_reply.data).unwrap();
        assert_eq!(hist.records.len(), 1);
        assert_eq!(hist.records[0].model_id, "ghost-voice");
        assert_eq!(hist.records[0].state, ModelImportState::Failed);
        assert_eq!(hist.records[0].stage, ModelImportStage::RestoringServices);
        assert!(hist.records[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("ghost-voice")));
    }
}

#[test]
fn sculptor_params_validation_and_cli_forwarding_end_to_end() {
    let env = ImportTestEnv::new("sculptor-fwd");
    let alpha_dir = env.models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000);

    let cfg = env.base_config(&alpha_dir, "");
    let daemon = DaemonProcess::start_with_config(
        "import-sculptor-fwd",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);
    let rvc_pid_before = status(&conn).processes.rvc.pid.unwrap();
    let pth = env.write_upload("sculptor.pth", b"fake-pth");

    // 1. 非法 sculptor_params 在 RPC 入口当场拒绝（InvalidArgument），绝不停服。
    for bad_sculptor in [
        json!({"gender": 0, "target_f0": 230.0, "target_f0_std": 2.6, "softness": 0.7}),
        json!({"gender": 1, "target_f0": -5.0, "target_f0_std": 2.6, "softness": 0.7}),
        json!({"gender": 1, "target_f0": 230.0, "target_f0_std": -0.5, "softness": 0.7}),
        json!({"gender": 1, "target_f0": 230.0, "target_f0_std": 2.6, "softness": 1.2}),
    ] {
        let bad = call(
            &conn,
            ctl::DAEMON_MODEL_IMPORT_SUBMIT,
            json!({
                "source_path": pth.to_str().unwrap(),
                "model_id": "bad-sculptor",
                "sculptor_params": bad_sculptor,
                "confirm_stop_services": true
            })
            .to_string()
            .as_bytes(),
        );
        assert_eq!(bad.status, "error", "{bad:?}");
        assert_eq!(bad.code, ctl::CODE_INVALID_ARGUMENT, "{bad:?}");
    }
    assert_eq!(status(&conn).processes.rvc.pid, Some(rvc_pid_before));

    // 2. 合法 sculptor_params + meta.voice_hint：预检与构建均透传，构建额外透传 shared/final 目录。
    let r1 = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "sculptor-explicit",
            "meta": { "voice_hint": "female" },
            "sculptor_params": {
                "gender": 1,
                "target_f0": 244.0,
                "target_f0_std": 3.0,
                "softness": 0.68
            },
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(r1.status, "ok", "{r1:?}");
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).state == ModelImportState::Completed
    }));

    let seen_check: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.ctrl_dir.join("seen_check_sculptor_sculptor-explicit.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(seen_check["voice_hint"], "female");
    let check_params: serde_json::Value =
        serde_json::from_str(seen_check["sculptor_json_data"].as_str().unwrap()).unwrap();
    assert_eq!(check_params["gender"], 1);
    assert_eq!(check_params["target_f0"], 244.0);
    assert_eq!(check_params["target_f0_std"], 3.0);
    assert_eq!(check_params["softness"], 0.68);
    assert!(seen_check["shared_sculptor_dir"].is_null());

    let seen_build: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.ctrl_dir.join("seen_build_sculptor_sculptor-explicit.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(seen_build["voice_hint"], "female");
    let build_params: serde_json::Value =
        serde_json::from_str(seen_build["sculptor_json_data"].as_str().unwrap()).unwrap();
    assert_eq!(build_params, check_params);
    assert_eq!(
        PathBuf::from(seen_build["shared_sculptor_dir"].as_str().unwrap()),
        env.models_dir
    );
    assert_eq!(
        PathBuf::from(seen_build["final_dir"].as_str().unwrap()),
        env.models_dir.join("sculptor-explicit")
    );

    // 3. 仅传 meta.voice_hint = "child"（省略 sculptor_params）：构建仅透传 --voice-hint child 与目录。
    let r2 = call_timeout(
        &conn,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
        json!({
            "source_path": pth.to_str().unwrap(),
            "model_id": "sculptor-child",
            "meta": { "voice_hint": "child" },
            "confirm_stop_services": true
        })
        .to_string()
        .as_bytes(),
        Duration::from_secs(10),
    );
    assert_eq!(r2.status, "ok", "{r2:?}");
    assert!(wait_until(Duration::from_secs(10), || {
        import_status(&conn).model_id.as_deref() == Some("sculptor-child")
            && import_status(&conn).state == ModelImportState::Completed
    }));

    let seen_child: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(env.ctrl_dir.join("seen_build_sculptor_sculptor-child.json")).unwrap(),
    )
    .unwrap();
    assert!(seen_child["sculptor_json_data"].is_null());
    assert_eq!(seen_child["voice_hint"], "child");
    assert_eq!(
        PathBuf::from(seen_child["shared_sculptor_dir"].as_str().unwrap()),
        env.models_dir
    );
    assert_eq!(
        PathBuf::from(seen_child["final_dir"].as_str().unwrap()),
        env.models_dir.join("sculptor-child")
    );
}
