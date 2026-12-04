//! 模型元数据 `meta/`、头像读写与安全获取、热重载及空闲模型删除集成测试（SPEC-13）。
//! 使用真实 `mozart-daemon` + `rvc_stub` + 临时目录，端到端覆盖全部控制面契约。

mod common;

use common::{call, example, status, submit_file, wait_ready, wait_until, DaemonProcess};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    ModelAvatarFetchData, ModelEntry, ModelMetaData, ModelReloadData, ModelRemoveData, Route,
    VoiceHint,
};
use mozart_core::model_meta::{
    MODEL_AVATAR_MAX_BYTES, MODEL_AVATAR_MIME_JPEG, MODEL_AVATAR_MIME_PNG, MODEL_AVATAR_MIME_WEBP,
    MODEL_META_VERSION,
};
use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mozart-model-meta-it-{tag}-{}-{}",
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
    out.extend_from_slice(b"integration-png-bytes");
    out
}

fn sample_jpeg() -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0];
    out.extend_from_slice(b"integration-jpeg-bytes");
    out
}

fn sample_webp() -> Vec<u8> {
    let mut out = b"RIFF\x18\x00\x00\x00WEBP".to_vec();
    out.extend_from_slice(b"integration-webp-bytes");
    out
}

fn create_model_assets(
    dir: &Path,
    model_id: &str,
    sample_rate: u32,
    has_file: bool,
    has_realtime: bool,
    has_sculptor: bool,
) {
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
    if has_file {
        fs::write(dir.join(format!("{model_id}.engine")), b"file-engine").unwrap();
    }
    if has_realtime {
        fs::write(dir.join(format!("{model_id}-front.engine")), b"rt-front").unwrap();
        fs::write(dir.join(format!("{model_id}-decoder.onnx")), b"rt-decoder").unwrap();
    }
    if has_sculptor {
        fs::write(dir.join("sculptor.json"), r#"{"gender":1}"#).unwrap();
        fs::write(dir.join("sculptor.engine"), b"sculptor").unwrap();
    }
}

fn list_models(conn: &ctl::Seqpacket) -> Vec<ModelEntry> {
    let reply = call(conn, ctl::DAEMON_MODEL_LIST, b"{}");
    assert_eq!(reply.status, "ok", "model list failed: {:?}", reply);
    serde_json::from_value(reply.data["models"].clone()).unwrap()
}

#[test]
fn legacy_meta_fallback_hot_update_and_corrupt_list_tolerance() {
    let ws = TempDir::new("meta-hot");
    let models_dir = ws.path().join("models");
    let alpha_dir = models_dir.join("alpha");
    let broken_dir = models_dir.join("broken");
    create_model_assets(&alpha_dir, "alpha", 48_000, true, true, true);
    create_model_assets(&broken_dir, "broken", 40_000, true, false, false);

    // 给 broken 放置一个版本不合法的 meta/info.json，验证列表容错而单点接口报错。
    fs::create_dir_all(broken_dir.join("meta")).unwrap();
    fs::write(
        broken_dir.join("meta/info.json"),
        r#"{"version": 99, "display_name": "bad"}"#,
    )
    .unwrap();

    let cfg = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[rvc]
models_dir = {models_dir:?}
model_id = "alpha"

[[models]]
id = "alpha"
type = "rvc"
path = {alpha_dir:?}

[[models]]
id = "broken"
type = "rvc"
path = {broken_dir:?}
"#,
        models_dir = models_dir.to_string_lossy(),
        alpha_dir = alpha_dir.to_string_lossy(),
        broken_dir = broken_dir.to_string_lossy(),
    );

    let daemon = DaemonProcess::start_with_config(
        "meta-hot",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 1. 老模型缺 meta/ 时，DAEMON_MODEL_LIST 回退展示名并带能力摘要；broken 坏 meta 不拖垮列表。
    let models = list_models(&conn);
    let alpha = models.iter().find(|m| m.id == "alpha").unwrap();
    let alpha_meta = alpha.meta.as_ref().unwrap();
    assert_eq!(alpha_meta.display_name, "alpha");
    assert!(alpha_meta.tags.is_empty());
    assert!(alpha_meta.note.is_none());
    assert!(alpha_meta.avatar_version.is_none());
    let alpha_caps = alpha.capabilities.as_ref().unwrap();
    assert_eq!(alpha_caps.sample_rate, Some(48_000));
    assert!(alpha_caps.has_file);
    assert!(alpha_caps.has_realtime);
    assert!(alpha_caps.has_sculptor);

    let broken = models.iter().find(|m| m.id == "broken").unwrap();
    assert_eq!(broken.meta.as_ref().unwrap().display_name, "broken");
    let broken_caps = broken.capabilities.as_ref().unwrap();
    assert_eq!(broken_caps.sample_rate, Some(40_000));
    assert!(broken_caps.has_file);
    assert!(!broken_caps.has_realtime);
    assert!(!broken_caps.has_sculptor);

    // broken 的单点 META_GET / META_SET 必须明确报错且不静默覆盖。
    let bad_get = call(
        &conn,
        ctl::DAEMON_MODEL_META_GET,
        br#"{"model_id":"broken"}"#,
    );
    assert_eq!(bad_get.status, "error");
    assert_eq!(bad_get.code, ctl::CODE_INTERNAL);
    let bad_set = call(
        &conn,
        ctl::DAEMON_MODEL_META_SET,
        br#"{"model_id":"broken","display_name":"overwrite"}"#,
    );
    assert_eq!(bad_set.status, "error");
    assert_eq!(bad_set.code, ctl::CODE_INTERNAL);

    // 2. 老模型 DAEMON_MODEL_META_GET 返回版本 1 默认空结构。
    let get_reply = call(
        &conn,
        ctl::DAEMON_MODEL_META_GET,
        br#"{"model_id":"alpha"}"#,
    );
    assert_eq!(get_reply.status, "ok", "{:?}", get_reply);
    let get_data: ModelMetaData = serde_json::from_value(get_reply.data).unwrap();
    assert_eq!(get_data.model_id, "alpha");
    assert_eq!(get_data.meta.version, MODEL_META_VERSION);
    assert!(get_data.meta.display_name.is_none());
    assert!(get_data.meta.tags.is_empty());

    // 3. 切到实时 RVC 变声流，验证修改元数据不碰 rvc 进程且不断流。
    let route_reply = call(&conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"rvc"}"#);
    assert_eq!(route_reply.status, "ok", "{:?}", route_reply);
    assert!(wait_until(Duration::from_secs(3), || {
        let s = status(&conn);
        s.rvc
            .as_ref()
            .is_some_and(|r| r.state == "streaming" && r.model_id.as_deref() == Some("alpha"))
    }));
    let rvc_pid_before = status(&conn).processes.rvc.pid.unwrap();

    let set_body = json!({
        "model_id": "alpha",
        "display_name": "  芙莉莲  ",
        "tags": [" 动漫 ", "48k", "动漫", " "],
        "note": "轻柔平稳女声",
        "voice_hint": "female",
        "source": "自备素材"
    })
    .to_string();
    let set_reply = call(&conn, ctl::DAEMON_MODEL_META_SET, set_body.as_bytes());
    assert_eq!(set_reply.status, "ok", "{:?}", set_reply);
    let updated: ModelMetaData = serde_json::from_value(set_reply.data).unwrap();
    assert_eq!(updated.meta.display_name.as_deref(), Some("芙莉莲"));
    assert_eq!(updated.meta.tags, vec!["动漫", "48k"]);
    assert_eq!(updated.meta.note.as_deref(), Some("轻柔平稳女声"));
    assert_eq!(updated.meta.voice_hint, Some(VoiceHint::Female));
    assert_eq!(updated.meta.source.as_deref(), Some("自备素材"));
    assert!(updated.meta.updated_at.is_some());

    // 确认 rvc 仍在同一个进程与实时流中，且 DAEMON_MODEL_LIST 立即生效。
    let s_after = status(&conn);
    assert_eq!(s_after.processes.rvc.pid, Some(rvc_pid_before));
    assert_eq!(s_after.route.active, Route::Rvc);
    assert_eq!(s_after.rvc.as_ref().unwrap().state, "streaming");

    let models_after = list_models(&conn);
    let alpha_after = models_after.iter().find(|m| m.id == "alpha").unwrap();
    let summary = alpha_after.meta.as_ref().unwrap();
    assert_eq!(summary.display_name, "芙莉莲");
    assert_eq!(summary.tags, vec!["动漫", "48k"]);
    assert_eq!(summary.note.as_deref(), Some("轻柔平稳女声"));
    assert_eq!(summary.voice_hint, Some(VoiceHint::Female));
    assert_eq!(summary.source.as_deref(), Some("自备素材"));

    // 4. 清除部分字段（null / 空串 / 空数组），省略字段保持不变。
    let clear_body = json!({
        "model_id": "alpha",
        "note": "",
        "tags": [],
        "voice_hint": null
    })
    .to_string();
    let clear_reply = call(&conn, ctl::DAEMON_MODEL_META_SET, clear_body.as_bytes());
    assert_eq!(clear_reply.status, "ok", "{:?}", clear_reply);
    let cleared: ModelMetaData = serde_json::from_value(clear_reply.data).unwrap();
    assert_eq!(cleared.meta.display_name.as_deref(), Some("芙莉莲"));
    assert!(cleared.meta.tags.is_empty());
    assert!(cleared.meta.note.is_none());
    assert!(cleared.meta.voice_hint.is_none());
    assert_eq!(cleared.meta.source.as_deref(), Some("自备素材"));

    // 5. 未知模型回 InvalidArgument，且停服态依然可读写元数据（不依赖 rvc）。
    let missing = call(
        &conn,
        ctl::DAEMON_MODEL_META_GET,
        br#"{"model_id":"nonexistent"}"#,
    );
    assert_eq!(missing.code, ctl::CODE_INVALID_ARGUMENT);

    let stop = call(&conn, ctl::DAEMON_SERVICES_STOP, b"{}");
    assert_eq!(stop.status, "ok", "{:?}", stop);
    let get_stopped = call(
        &conn,
        ctl::DAEMON_MODEL_META_GET,
        br#"{"model_id":"alpha"}"#,
    );
    assert_eq!(get_stopped.status, "ok", "{:?}", get_stopped);
    assert_eq!(get_stopped.data["meta"]["display_name"], "芙莉莲");
}

#[test]
fn avatar_upload_magic_validation_fetch_safe_errors_and_clear() {
    let ws = TempDir::new("avatar");
    let models_dir = ws.path().join("models");
    let alpha_dir = models_dir.join("alpha");
    create_model_assets(&alpha_dir, "alpha", 48_000, true, true, false);

    let cfg = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[rvc]
models_dir = {models_dir:?}
model_id = "alpha"

[[models]]
id = "alpha"
type = "rvc"
path = {alpha_dir:?}
"#,
        models_dir = models_dir.to_string_lossy(),
        alpha_dir = alpha_dir.to_string_lossy(),
    );

    let daemon = DaemonProcess::start_with_config(
        "avatar",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 1. 无头像时 AVATAR_FETCH 回 NotReady 且绝不泄露绝对路径。
    let empty_fetch = call(
        &conn,
        ctl::DAEMON_MODEL_AVATAR_FETCH,
        br#"{"model_id":"alpha"}"#,
    );
    assert_eq!(empty_fetch.status, "error");
    assert_eq!(empty_fetch.code, ctl::CODE_NOT_READY);
    assert!(
        !empty_fetch.reason.contains(&ws.path().display().to_string()),
        "错误不得泄露本机绝对路径：{}",
        empty_fetch.reason
    );

    // 2. 上传 PNG → 换 JPEG → 换 WebP，验证真实魔数识别与旧图清理。
    let uploads = ws.path().join("uploads");
    fs::create_dir_all(&uploads).unwrap();
    let png_src = uploads.join("raw.bin");
    let jpg_src = uploads.join("photo.png"); // 故意伪造扩展名，应识别为 JPEG
    let webp_src = uploads.join("banner.jpg"); // 故意伪造扩展名，应识别为 WebP
    fs::write(&png_src, sample_png()).unwrap();
    fs::write(&jpg_src, sample_jpeg()).unwrap();
    fs::write(&webp_src, sample_webp()).unwrap();

    for (src, expected_file, expected_mime, expected_bytes) in [
        (&png_src, "avatar.png", MODEL_AVATAR_MIME_PNG, sample_png()),
        (
            &jpg_src,
            "avatar.jpg",
            MODEL_AVATAR_MIME_JPEG,
            sample_jpeg(),
        ),
        (
            &webp_src,
            "avatar.webp",
            MODEL_AVATAR_MIME_WEBP,
            sample_webp(),
        ),
    ] {
        let body = json!({
            "model_id": "alpha",
            "avatar_path": src.to_str().unwrap(),
        })
        .to_string();
        let reply = call(&conn, ctl::DAEMON_MODEL_META_SET, body.as_bytes());
        assert_eq!(reply.status, "ok", "{:?}", reply);
        let data: ModelMetaData = serde_json::from_value(reply.data).unwrap();
        let avatar = data.meta.avatar.unwrap();
        assert_eq!(avatar.file, expected_file);
        assert_eq!(avatar.mime, expected_mime);
        assert_eq!(avatar.sha256.len(), 64);

        // Fetch 应返回规范路径、MIME、sha256，且文件内容逐字节一致。
        let fetch = call(
            &conn,
            ctl::DAEMON_MODEL_AVATAR_FETCH,
            br#"{"model_id":"alpha"}"#,
        );
        assert_eq!(fetch.status, "ok", "{:?}", fetch);
        let fetched: ModelAvatarFetchData = serde_json::from_value(fetch.data).unwrap();
        assert_eq!(fetched.model_id, "alpha");
        assert_eq!(fetched.mime, expected_mime);
        assert_eq!(fetched.sha256, avatar.sha256);
        assert_eq!(fs::read(&fetched.avatar_path).unwrap(), expected_bytes);

        // DAEMON_MODEL_LIST 的 avatar_version 同步更新。
        let list = list_models(&conn);
        let entry = list.iter().find(|m| m.id == "alpha").unwrap();
        assert_eq!(
            entry.meta.as_ref().unwrap().avatar_version.as_deref(),
            Some(avatar.sha256.as_str())
        );
    }

    // 替换完成后，旧的 .png 与 .jpg 必须已清理，只剩 avatar.webp。
    assert!(!alpha_dir.join("meta/avatar.png").exists());
    assert!(!alpha_dir.join("meta/avatar.jpg").exists());
    assert!(alpha_dir.join("meta/avatar.webp").is_file());

    // 3. 伪造扩展名的非法文件内容、超 2 MiB、符号链接、参数冲突均被拦截。
    let fake_png = uploads.join("evil.png");
    fs::write(&fake_png, b"<svg onload=alert(1)></svg>").unwrap();
    let bad_magic = call(
        &conn,
        ctl::DAEMON_MODEL_META_SET,
        json!({"model_id":"alpha","avatar_path":fake_png.to_str().unwrap()})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(bad_magic.code, ctl::CODE_INVALID_ARGUMENT);

    let oversize = uploads.join("huge.png");
    let mut huge = sample_png();
    huge.resize(MODEL_AVATAR_MAX_BYTES + 1, 0);
    fs::write(&oversize, &huge).unwrap();
    let too_big = call(
        &conn,
        ctl::DAEMON_MODEL_META_SET,
        json!({"model_id":"alpha","avatar_path":oversize.to_str().unwrap()})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(too_big.code, ctl::CODE_INVALID_ARGUMENT);

    let link_avatar = uploads.join("link.png");
    symlink(&png_src, &link_avatar).unwrap();
    let sym_err = call(
        &conn,
        ctl::DAEMON_MODEL_META_SET,
        json!({"model_id":"alpha","avatar_path":link_avatar.to_str().unwrap()})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(sym_err.code, ctl::CODE_INVALID_ARGUMENT);

    let conflict = call(
        &conn,
        ctl::DAEMON_MODEL_META_SET,
        json!({
            "model_id": "alpha",
            "avatar_path": png_src.to_str().unwrap(),
            "clear_avatar": true
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(conflict.code, ctl::CODE_INVALID_ARGUMENT);

    // 4. 磁盘头像意外缺失时 AVATAR_FETCH 回 NotReady 且不泄露绝对路径。
    fs::remove_file(alpha_dir.join("meta/avatar.webp")).unwrap();
    let missing_file = call(
        &conn,
        ctl::DAEMON_MODEL_AVATAR_FETCH,
        br#"{"model_id":"alpha"}"#,
    );
    assert_eq!(missing_file.code, ctl::CODE_NOT_READY);
    assert!(
        !missing_file.reason.contains(&ws.path().display().to_string()),
        "缺失文件错误不得泄露路径：{}",
        missing_file.reason
    );

    // 重新写入有效头像后执行 clear_avatar，验证文件与元数据均被清除。
    let restore = call(
        &conn,
        ctl::DAEMON_MODEL_META_SET,
        json!({"model_id":"alpha","avatar_path":png_src.to_str().unwrap()})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(restore.status, "ok", "{:?}", restore);
    assert!(alpha_dir.join("meta/avatar.png").is_file());

    let clear = call(
        &conn,
        ctl::DAEMON_MODEL_META_SET,
        br#"{"model_id":"alpha","clear_avatar":true}"#,
    );
    assert_eq!(clear.status, "ok", "{:?}", clear);
    assert!(clear.data["meta"]["avatar"].is_null());
    assert!(!alpha_dir.join("meta/avatar.png").exists());
}

#[test]
fn model_reload_hot_refreshes_rvc_without_disrupting_active_stream() {
    let ws = TempDir::new("reload");
    let models_dir = ws.path().join("models");
    let alpha_dir = models_dir.join("alpha");
    let beta_dir = models_dir.join("beta");
    create_model_assets(&alpha_dir, "alpha", 48_000, true, true, false);
    create_model_assets(&beta_dir, "beta", 40_000, true, true, true);

    let cfg = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[rvc]
models_dir = {models_dir:?}
model_id = "alpha"

[[models]]
id = "alpha"
type = "rvc"
path = {alpha_dir:?}
"#,
        models_dir = models_dir.to_string_lossy(),
        alpha_dir = alpha_dir.to_string_lossy(),
    );

    let daemon = DaemonProcess::start_with_config(
        "reload",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 切到实时变声流，验证热重载不断流。
    let route = call(&conn, ctl::DAEMON_ROUTE_SET, br#"{"route":"rvc"}"#);
    assert_eq!(route.status, "ok", "{:?}", route);
    assert!(wait_until(Duration::from_secs(3), || {
        status(&conn)
            .rvc
            .as_ref()
            .is_some_and(|r| r.state == "streaming")
    }));
    let rvc_pid = status(&conn).processes.rvc.pid.unwrap();

    // 手动向配置文件追加 beta 注册项。
    let config_path = daemon.dir.join("config.toml");
    let mut text = fs::read_to_string(&config_path).unwrap();
    text.push_str(&format!(
        "\n[[models]]\nid = \"beta\"\ntype = \"rvc\"\npath = {:?}\n",
        beta_dir.to_string_lossy()
    ));
    fs::write(&config_path, text).unwrap();

    // 触发 DAEMON_MODEL_RELOAD，立即生效且不重启 rvc。
    let reload = call(&conn, ctl::DAEMON_MODEL_RELOAD, b"{}");
    assert_eq!(reload.status, "ok", "{:?}", reload);
    let data: ModelReloadData = serde_json::from_value(reload.data).unwrap();
    assert_eq!(data.count, 2);

    let s = status(&conn);
    assert_eq!(s.processes.rvc.pid, Some(rvc_pid));
    assert_eq!(s.rvc.as_ref().unwrap().state, "streaming");

    let models = list_models(&conn);
    assert_eq!(models.len(), 2);
    let beta = models.iter().find(|m| m.id == "beta").unwrap();
    assert_eq!(beta.meta.as_ref().unwrap().display_name, "beta");
    let beta_caps = beta.capabilities.as_ref().unwrap();
    assert_eq!(beta_caps.sample_rate, Some(40_000));
    assert!(beta_caps.has_sculptor);
}

#[test]
fn model_remove_guards_active_and_queued_and_handles_managed_vs_external_dirs() {
    let ws = TempDir::new("remove");
    let models_dir = ws.path().join("models");
    let active_dir = models_dir.join("active-voice");
    let loaded_dir = models_dir.join("loaded-voice");
    let managed_idle_dir = models_dir.join("managed-idle");
    let external_idle_dir = ws.path().join("external").join("custom-voice");
    let file_storage = ws.path().join("file-storage");

    create_model_assets(&active_dir, "active-voice", 48_000, true, true, false);
    create_model_assets(&loaded_dir, "loaded-voice", 48_000, true, true, false);
    create_model_assets(&managed_idle_dir, "managed-idle", 48_000, true, true, false);
    create_model_assets(
        &external_idle_dir,
        "external-idle",
        40_000,
        true,
        false,
        false,
    );

    let cfg = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[file]
storage_dir = {file_storage:?}

[rvc]
models_dir = {models_dir:?}
model_id = "active-voice"

[[models]]
id = "active-voice"
type = "rvc"
path = {active_dir:?}

[[models]]
id = "loaded-voice"
type = "rvc"
path = {loaded_dir:?}

[[models]]
id = "managed-idle"
type = "rvc"
path = {managed_idle_dir:?}

[[models]]
id = "external-idle"
type = "rvc"
path = {external_idle_dir:?}
"#,
        file_storage = file_storage.to_string_lossy(),
        models_dir = models_dir.to_string_lossy(),
        active_dir = active_dir.to_string_lossy(),
        loaded_dir = loaded_dir.to_string_lossy(),
        managed_idle_dir = managed_idle_dir.to_string_lossy(),
        external_idle_dir = external_idle_dir.to_string_lossy(),
    );

    let daemon = DaemonProcess::start_with_config(
        "remove",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 1. 删除 `[rvc].model_id` 指向的活跃目标回 Busy。
    let rm_cfg_active = call(
        &conn,
        ctl::DAEMON_MODEL_REMOVE,
        br#"{"model_id":"active-voice"}"#,
    );
    assert_eq!(rm_cfg_active.code, ctl::CODE_BUSY, "{:?}", rm_cfg_active);
    assert!(active_dir.is_dir());

    // 2. 通过 model use 加载 loaded-voice 后，删除当前已加载模型回 Busy。
    let use_reply = call(
        &conn,
        ctl::DAEMON_MODEL_USE,
        br#"{"model_id":"loaded-voice"}"#,
    );
    assert_eq!(use_reply.status, "ok", "{:?}", use_reply);
    let rm_loaded = call(
        &conn,
        ctl::DAEMON_MODEL_REMOVE,
        br#"{"model_id":"loaded-voice"}"#,
    );
    assert_eq!(rm_loaded.code, ctl::CODE_BUSY, "{:?}", rm_loaded);
    assert!(loaded_dir.is_dir());

    // 3. 暂停文件队列并排队一个引用 managed-idle 的文件任务：删除必须回 Busy。
    let pause = call(&conn, ctl::DAEMON_FILE_PAUSE, b"{}");
    assert_eq!(pause.status, "ok", "{:?}", pause);
    let sample_wav = ws.path().join("clip.wav");
    fs::write(&sample_wav, b"riff-placeholder").unwrap();
    let submitted = submit_file(&conn, &sample_wav, Some("managed-idle"));
    assert_eq!(submitted.status, "ok", "{:?}", submitted);
    let job_id = submitted.data["job_id"].as_str().unwrap().to_string();

    let rm_queued = call(
        &conn,
        ctl::DAEMON_MODEL_REMOVE,
        br#"{"model_id":"managed-idle"}"#,
    );
    assert_eq!(rm_queued.code, ctl::CODE_BUSY, "{:?}", rm_queued);
    assert!(managed_idle_dir.is_dir());

    // 取消该排队任务后，受管目录空闲模型即可成功删除（deleted_files = true）。
    let cancel = call(
        &conn,
        ctl::DAEMON_FILE_CANCEL,
        json!({"job_id": job_id}).to_string().as_bytes(),
    );
    assert_eq!(cancel.status, "ok", "{:?}", cancel);

    let rm_managed = call(
        &conn,
        ctl::DAEMON_MODEL_REMOVE,
        br#"{"model_id":"managed-idle"}"#,
    );
    assert_eq!(rm_managed.status, "ok", "{:?}", rm_managed);
    let managed_data: ModelRemoveData = serde_json::from_value(rm_managed.data).unwrap();
    assert_eq!(managed_data.model_id, "managed-idle");
    assert!(managed_data.deleted_files);
    assert!(!managed_idle_dir.exists(), "受管子目录应被递归删除");

    // 确认热移除已立即反映到 DAEMON_MODEL_LIST 与 TOML。
    let remaining = list_models(&conn);
    assert!(!remaining.iter().any(|m| m.id == "managed-idle"));
    let toml_text = fs::read_to_string(daemon.dir.join("config.toml")).unwrap();
    assert!(!toml_text.contains("managed-idle"), "{toml_text}");

    // 4. 删除外部路径空闲模型：只摘除注册表，不删外部目录（deleted_files = false）。
    let rm_external = call(
        &conn,
        ctl::DAEMON_MODEL_REMOVE,
        br#"{"model_id":"external-idle"}"#,
    );
    assert_eq!(rm_external.status, "ok", "{:?}", rm_external);
    let external_data: ModelRemoveData = serde_json::from_value(rm_external.data).unwrap();
    assert_eq!(external_data.model_id, "external-idle");
    assert!(!external_data.deleted_files);
    assert!(external_idle_dir.is_dir(), "外部自定义目录绝不得删除");
    let remaining = list_models(&conn);
    assert!(!remaining.iter().any(|m| m.id == "external-idle"));

    // 5. 再次删除已移除或未知模型回 InvalidArgument。
    let rm_again = call(
        &conn,
        ctl::DAEMON_MODEL_REMOVE,
        br#"{"model_id":"external-idle"}"#,
    );
    assert_eq!(rm_again.code, ctl::CODE_INVALID_ARGUMENT);
}

struct SpawnedDaemonGuard {
    child: std::process::Child,
    dir: PathBuf,
}

impl Drop for SpawnedDaemonGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn model_remove_blocks_preloaded_rvc_model_even_when_config_target_empty() {
    let ws = TempDir::new("remove-preloaded");
    let models_dir = ws.path().join("models");
    let preloaded_dir = models_dir.join("preloaded-voice");
    create_model_assets(&preloaded_dir, "preloaded-voice", 48_000, true, true, false);

    let dir = std::env::temp_dir().join(format!(
        "mozart-daemon-{}-remove-preloaded",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    let cfg = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[rvc]
models_dir = {models_dir:?}
model_id = ""

[[models]]
id = "preloaded-voice"
type = "rvc"
path = {preloaded_dir:?}
"#,
        models_dir = models_dir.to_string_lossy(),
        preloaded_dir = preloaded_dir.to_string_lossy(),
    );
    fs::write(&config_path, cfg).unwrap();

    let child = std::process::Command::new(env!("CARGO_BIN_EXE_mozart-daemon"))
        .arg("--config")
        .arg(&config_path)
        .env("MOZART_RUN_DIR", &dir)
        .env("MOZART_STATE_DIR", dir.join("state"))
        .env("MOZART_PRE_BIN", example("pre_stub"))
        .env("MOZART_RVC_BIN", example("rvc_stub"))
        .env("MOZART_ASR_BIN", example("asr_stub"))
        .env("MOZART_TTS_BIN", example("tts_stub"))
        .env("MOZART_BRIDGE_BIN", example("bridge_stub"))
        .env("MOZART_LLAMA_BIN", example("llama_stub"))
        .env("MOZART_POLL_INTERVAL_MS", "100")
        .env("MOZART_STARTUP_MODE", "manual")
        .env("MOZART_RVC_STUB_PRELOAD", "preloaded-voice")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap();
    let _guard = SpawnedDaemonGuard {
        child,
        dir: dir.clone(),
    };

    let conn = common::connect(&dir.join("daemon.sock"));
    wait_ready(&conn);
    assert_eq!(
        status(&conn)
            .rvc
            .as_ref()
            .and_then(|r| r.model_id.as_deref()),
        Some("preloaded-voice")
    );

    let reply = call(
        &conn,
        ctl::DAEMON_MODEL_REMOVE,
        br#"{"model_id":"preloaded-voice"}"#,
    );
    assert_eq!(reply.code, ctl::CODE_BUSY, "{:?}", reply);
    assert!(preloaded_dir.is_dir());
}

#[test]
fn model_remove_protects_shared_alias_and_parent_dir_traversal() {
    let ws = TempDir::new("remove-alias-traversal");
    let models_dir = ws.path().join("models");
    let primary_dir = models_dir.join("primary");
    let shared_dir = models_dir.join("shared");
    let sub_dir = models_dir.join("sub");
    let tricky_dir = models_dir.join("tricky");
    create_model_assets(&primary_dir, "primary", 48_000, true, true, false);
    create_model_assets(&shared_dir, "shared", 48_000, true, true, false);
    create_model_assets(&tricky_dir, "tricky", 48_000, true, true, false);
    fs::create_dir_all(&sub_dir).unwrap();

    // 路径中间含 `..` 穿越（词法上不合规但 canonicalize 后落在 models_dir/tricky）。
    let tricky_traversal = models_dir.join("sub").join("..").join("tricky");

    let cfg = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[rvc]
models_dir = {models_dir:?}
model_id = "primary"

[[models]]
id = "primary"
type = "rvc"
path = {primary_dir:?}

[[models]]
id = "alias-a"
type = "rvc"
path = {shared_dir:?}

[[models]]
id = "alias-b"
type = "rvc"
path = {shared_dir:?}

[[models]]
id = "tricky"
type = "rvc"
path = {tricky_traversal:?}
"#,
        models_dir = models_dir.to_string_lossy(),
        primary_dir = primary_dir.to_string_lossy(),
        shared_dir = shared_dir.to_string_lossy(),
        tricky_traversal = tricky_traversal.to_string_lossy(),
    );

    let daemon = DaemonProcess::start_with_config(
        "remove-alias-traversal",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 1. 删除双别名之一 alias-a：仍有 alias-b 指向同一受管目录，不得删盘。
    let rm_a = call(&conn, ctl::DAEMON_MODEL_REMOVE, br#"{"model_id":"alias-a"}"#);
    assert_eq!(rm_a.status, "ok", "{:?}", rm_a);
    let data_a: ModelRemoveData = serde_json::from_value(rm_a.data).unwrap();
    assert!(!data_a.deleted_files, "双别名存在时不得删除共享目录");
    assert!(shared_dir.is_dir());

    // 剩余别名 alias-b 仍可正常读取元数据。
    let meta_b = call(
        &conn,
        ctl::DAEMON_MODEL_META_GET,
        br#"{"model_id":"alias-b"}"#,
    );
    assert_eq!(meta_b.status, "ok", "{:?}", meta_b);

    // 2. 删除最后一个别名 alias-b：已无其他引用，受管目录被安全删除。
    let rm_b = call(&conn, ctl::DAEMON_MODEL_REMOVE, br#"{"model_id":"alias-b"}"#);
    assert_eq!(rm_b.status, "ok", "{:?}", rm_b);
    let data_b: ModelRemoveData = serde_json::from_value(rm_b.data).unwrap();
    assert!(data_b.deleted_files);
    assert!(!shared_dir.exists());

    // 3. 删除中间含 `..` 的 tricky：只摘除注册表，不删磁盘目录。
    let rm_tricky = call(&conn, ctl::DAEMON_MODEL_REMOVE, br#"{"model_id":"tricky"}"#);
    assert_eq!(rm_tricky.status, "ok", "{:?}", rm_tricky);
    let data_tricky: ModelRemoveData = serde_json::from_value(rm_tricky.data).unwrap();
    assert!(!data_tricky.deleted_files, "含 .. 的路径不得删盘");
    assert!(tricky_dir.is_dir());
}

#[test]
fn reload_and_remove_succeed_while_services_stopped_and_apply_on_start() {
    let ws = TempDir::new("stopped-ops");
    let models_dir = ws.path().join("models");
    let alpha_dir = models_dir.join("alpha");
    let beta_dir = models_dir.join("beta");
    let gamma_dir = models_dir.join("gamma");
    create_model_assets(&alpha_dir, "alpha", 48_000, true, true, false);
    create_model_assets(&beta_dir, "beta", 48_000, true, true, false);
    create_model_assets(&gamma_dir, "gamma", 48_000, true, true, false);

    let cfg = format!(
        r#"[daemon]
rpc_timeout_ms = 500

[rvc]
models_dir = {models_dir:?}
model_id = "alpha"

[[models]]
id = "alpha"
type = "rvc"
path = {alpha_dir:?}

[[models]]
id = "beta"
type = "rvc"
path = {beta_dir:?}
"#,
        models_dir = models_dir.to_string_lossy(),
        alpha_dir = alpha_dir.to_string_lossy(),
        beta_dir = beta_dir.to_string_lossy(),
    );

    let daemon = DaemonProcess::start_with_config(
        "stopped-ops",
        &example("pre_stub"),
        &example("rvc_stub"),
        &cfg,
    );
    let conn = daemon.connect();
    wait_ready(&conn);

    // 停服后 DAEMON_MODEL_LIST 保持既有 NotReady 语义。
    let stop = call(&conn, ctl::DAEMON_SERVICES_STOP, b"{}");
    assert_eq!(stop.status, "ok", "{:?}", stop);
    let list_stopped = call(&conn, ctl::DAEMON_MODEL_LIST, b"{}");
    assert_eq!(list_stopped.code, ctl::CODE_NOT_READY);

    // 停服期手动向 TOML 追加 gamma 并执行 DAEMON_MODEL_RELOAD（不强连 rvc）。
    let config_path = daemon.dir.join("config.toml");
    let mut text = fs::read_to_string(&config_path).unwrap();
    text.push_str(&format!(
        "\n[[models]]\nid = \"gamma\"\ntype = \"rvc\"\npath = {:?}\n",
        gamma_dir.to_string_lossy()
    ));
    fs::write(&config_path, text).unwrap();

    let reload = call(&conn, ctl::DAEMON_MODEL_RELOAD, b"{}");
    assert_eq!(reload.status, "ok", "{:?}", reload);
    let reload_data: ModelReloadData = serde_json::from_value(reload.data).unwrap();
    assert_eq!(reload_data.count, 3);

    // 停服期删除空闲受管模型 beta。
    let rm = call(&conn, ctl::DAEMON_MODEL_REMOVE, br#"{"model_id":"beta"}"#);
    assert_eq!(rm.status, "ok", "{:?}", rm);
    let rm_data: ModelRemoveData = serde_json::from_value(rm.data).unwrap();
    assert!(rm_data.deleted_files);
    assert!(!beta_dir.exists());

    // 恢复起服后，rvc 直接读取最新 TOML，列表仅含 alpha 与 gamma。
    let start = call(&conn, ctl::DAEMON_SERVICES_START, b"{}");
    assert_eq!(start.status, "ok", "{:?}", start);
    wait_ready(&conn);

    let models = list_models(&conn);
    let mut ids: Vec<String> = models.into_iter().map(|m| m.id).collect();
    ids.sort();
    assert_eq!(ids, vec!["alpha", "gamma"]);
}
