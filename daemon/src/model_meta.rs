//! 模型展示元数据 `meta/`、头像校验与原子写、能力探测及受管目录安全删除（SPEC-13）。
//! 字段上限、版本、MIME 白名单与规范化规则全部复用 `mozart_core::model_meta` 单一定义源。

use mozart_core::config::{Config, ModelEntry as ConfigModelEntry};
use mozart_core::ctl;
use mozart_core::ctl::schema::{
    ModelAvatarFetchData, ModelEntry, ModelMetaData, ModelMetaSetRequest,
};
use mozart_core::model_meta::{
    avatar_extension_for_mime, is_valid_registry_model_id, ModelAvatarMeta,
    ModelCapabilitiesSummary, ModelMetaInfo, ModelMetaSummary, MODEL_AVATAR_ALLOWED_MIMES,
    MODEL_AVATAR_MAX_BYTES, MODEL_AVATAR_MIME_JPEG, MODEL_AVATAR_MIME_PNG, MODEL_AVATAR_MIME_WEBP,
};
use sha2::{Digest, Sha256};
use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const META_DIR_NAME: &str = "meta";
const META_INFO_FILE: &str = "info.json";
const CONFIG_JSON_FILE: &str = "config.json";
const SCULPTOR_JSON_FILE: &str = "sculptor.json";

#[derive(Debug)]
pub enum MetaError {
    /// 客户端请求参数或上传的外部头像不合法。
    InvalidInput(String),
    /// 模型无头像或磁盘头像缺失。
    NotFound(String),
    /// 磁盘 `meta/`、`info.json` 或受管头像损坏/存在符号链接违规。
    Corrupt(String),
    /// 文件系统 I/O 失败（不含本机绝对路径，路径细节仅写 stderr 日志）。
    Io(String),
}

impl MetaError {
    pub fn into_rejection(self) -> (String, String) {
        match self {
            MetaError::InvalidInput(reason) => (ctl::CODE_INVALID_ARGUMENT.to_string(), reason),
            MetaError::NotFound(reason) => (ctl::CODE_NOT_READY.to_string(), reason),
            MetaError::Corrupt(reason) | MetaError::Io(reason) => {
                (ctl::CODE_INTERNAL.to_string(), reason)
            }
        }
    }
}

impl fmt::Display for MetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MetaError::InvalidInput(msg)
            | MetaError::NotFound(msg)
            | MetaError::Corrupt(msg)
            | MetaError::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for MetaError {}

/// 统一的 RVC 模型目录查找口径（与 C++ `ModelManager` 对齐）：
/// 当 `[[models]]` 含 `type == "rvc"` 条目时严格只查注册表；否则回退 `models_dir/<id>`。
fn lookup_rvc_model_dir(config: &Config, model_id: &str) -> Option<PathBuf> {
    let has_rvc_registry = config.models.iter().any(|entry| entry.model_type == "rvc");
    if has_rvc_registry {
        config.model_path(model_id, "rvc").map(Path::to_path_buf)
    } else {
        config.rvc_model_dir(model_id)
    }
}

/// 解析已注册（或回退 `models_dir`）的 RVC 模型目录；入口校验一次，错误不泄露本机绝对路径。
pub fn resolve_rvc_model_dir(config: &Config, model_id: &str) -> Result<PathBuf, (String, String)> {
    if !is_valid_registry_model_id(model_id) {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            "model_id must be a non-empty plain identifier".to_string(),
        ));
    }
    let Some(model_dir) = lookup_rvc_model_dir(config, model_id) else {
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("model not found: {model_id}"),
        ));
    };
    if !model_dir.is_dir() {
        eprintln!(
            "mozart-daemon: model '{}' directory missing: {}",
            model_id,
            model_dir.display()
        );
        return Err((
            ctl::CODE_INVALID_ARGUMENT.to_string(),
            format!("model directory not found: {model_id}"),
        ));
    }
    Ok(model_dir)
}

/// 读取 `<model_dir>/meta/info.json` 并按单一来源契约校验规范化。
/// - `meta/` 或 `meta/info.json` 缺失返回 `Ok(None)`（兼容老模型）；
/// - 存在但损坏、版本不匹配、字段违规或为符号链接返回 `Err`。
pub fn read_meta(model_dir: &Path) -> Result<Option<ModelMetaInfo>, MetaError> {
    let meta_dir = model_dir.join(META_DIR_NAME);
    match fs::symlink_metadata(&meta_dir) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.file_type().is_dir() {
                eprintln!(
                    "mozart-daemon: meta path is not a regular directory: {}",
                    meta_dir.display()
                );
                return Err(MetaError::Corrupt(
                    "model meta directory is invalid or a symbolic link".to_string(),
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            eprintln!("mozart-daemon: stat {}: {err}", meta_dir.display());
            return Err(MetaError::Io("failed to inspect model meta directory".to_string()));
        }
    }

    let info_path = meta_dir.join(META_INFO_FILE);
    match fs::symlink_metadata(&info_path) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.file_type().is_file() {
                eprintln!(
                    "mozart-daemon: meta info is not a regular file: {}",
                    info_path.display()
                );
                return Err(MetaError::Corrupt(
                    "model meta info.json is invalid or a symbolic link".to_string(),
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            eprintln!("mozart-daemon: stat {}: {err}", info_path.display());
            return Err(MetaError::Io("failed to inspect model meta info.json".to_string()));
        }
    }

    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&info_path)
        .map_err(|err| {
            eprintln!("mozart-daemon: open {}: {err}", info_path.display());
            if err.raw_os_error() == Some(libc::ELOOP) {
                MetaError::Corrupt("model meta info.json must not be a symbolic link".to_string())
            } else {
                MetaError::Io("failed to read model meta info.json".to_string())
            }
        })?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|err| {
        eprintln!("mozart-daemon: read {}: {err}", info_path.display());
        MetaError::Io("failed to read model meta info.json".to_string())
    })?;

    let mut info: ModelMetaInfo = serde_json::from_str(&text)
        .map_err(|err| MetaError::Corrupt(format!("invalid model meta info.json: {err}")))?;
    info.validate_and_normalize()
        .map_err(|err| MetaError::Corrupt(format!("invalid model meta info.json: {err}")))?;
    Ok(Some(info))
}

/// 真实图片魔数检测（不只看扩展名）：PNG / JPEG / WebP。
pub fn detect_avatar_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some(MODEL_AVATAR_MIME_PNG);
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(MODEL_AVATAR_MIME_JPEG);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(MODEL_AVATAR_MIME_WEBP);
    }
    None
}

pub(crate) struct PreparedAvatar {
    pub(crate) bytes: Vec<u8>,
    pub(crate) file_name: String,
    pub(crate) mime: &'static str,
    pub(crate) sha256: String,
}

pub(crate) fn read_and_validate_avatar(raw_path: &str) -> Result<PreparedAvatar, MetaError> {
    if raw_path.trim().is_empty() {
        return Err(MetaError::InvalidInput(
            "avatar_path must not be empty".to_string(),
        ));
    }
    let path = Path::new(raw_path);
    let md = fs::symlink_metadata(path).map_err(|err| {
        eprintln!("mozart-daemon: stat avatar source {}: {err}", path.display());
        MetaError::InvalidInput("avatar source file not found or unreadable".to_string())
    })?;
    if md.file_type().is_symlink() {
        return Err(MetaError::InvalidInput(
            "avatar source must not be a symbolic link".to_string(),
        ));
    }
    if !md.file_type().is_file() {
        return Err(MetaError::InvalidInput(
            "avatar source must be a regular file".to_string(),
        ));
    }
    if md.len() == 0 {
        return Err(MetaError::InvalidInput("avatar file is empty".to_string()));
    }
    if md.len() > MODEL_AVATAR_MAX_BYTES as u64 {
        return Err(MetaError::InvalidInput(format!(
            "avatar file exceeds maximum size of {MODEL_AVATAR_MAX_BYTES} bytes"
        )));
    }

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            eprintln!("mozart-daemon: open avatar source {}: {err}", path.display());
            if err.raw_os_error() == Some(libc::ELOOP) {
                MetaError::InvalidInput("avatar source must not be a symbolic link".to_string())
            } else {
                MetaError::InvalidInput("avatar source file unreadable".to_string())
            }
        })?;
    let opened_md = file.metadata().map_err(|err| {
        eprintln!("mozart-daemon: fstat avatar source {}: {err}", path.display());
        MetaError::InvalidInput("avatar source file unreadable".to_string())
    })?;
    if !opened_md.file_type().is_file() {
        return Err(MetaError::InvalidInput(
            "avatar source must be a regular file".to_string(),
        ));
    }

    let mut bytes = Vec::with_capacity((opened_md.len() as usize).min(MODEL_AVATAR_MAX_BYTES));
    file.take((MODEL_AVATAR_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            eprintln!("mozart-daemon: read avatar source {}: {err}", path.display());
            MetaError::InvalidInput("failed to read avatar source file".to_string())
        })?;
    if bytes.is_empty() {
        return Err(MetaError::InvalidInput("avatar file is empty".to_string()));
    }
    if bytes.len() > MODEL_AVATAR_MAX_BYTES {
        return Err(MetaError::InvalidInput(format!(
            "avatar file exceeds maximum size of {MODEL_AVATAR_MAX_BYTES} bytes"
        )));
    }

    let mime = detect_avatar_mime(&bytes).ok_or_else(|| {
        MetaError::InvalidInput(
            "unsupported avatar image format (allowed: PNG, JPEG, WebP)".to_string(),
        )
    })?;
    let ext = avatar_extension_for_mime(mime)
        .expect("detected avatar MIME is in core allowed whitelist");
    let sha256 = sha256_hex(&bytes);
    Ok(PreparedAvatar {
        bytes,
        file_name: format!("avatar.{ext}"),
        mime,
        sha256,
    })
}

/// 原子更新 `meta/info.json` 与可选头像；调用方须已持 `meta_lock`。
pub fn update_meta(
    model_id: &str,
    model_dir: &Path,
    request: &ModelMetaSetRequest,
) -> Result<ModelMetaData, MetaError> {
    if request.avatar_path.is_some() && request.clear_avatar {
        return Err(MetaError::InvalidInput(
            "avatar_path and clear_avatar cannot be set together".to_string(),
        ));
    }

    let current = read_meta(model_dir)?.unwrap_or_else(ModelMetaInfo::new_empty);
    let old_avatar_file = current.avatar.as_ref().map(|a| a.file.clone());
    let mut next = current;
    request
        .meta_input()
        .apply_to(&mut next)
        .map_err(MetaError::InvalidInput)?;

    let prepared_avatar = match &request.avatar_path {
        Some(raw_path) => Some(read_and_validate_avatar(raw_path)?),
        None => None,
    };

    let meta_dir = ensure_meta_dir(model_dir)?;
    let info_path = meta_dir.join(META_INFO_FILE);

    if let Some(avatar) = prepared_avatar {
        let avatar_dest = meta_dir.join(&avatar.file_name);
        ensure_not_symlink_if_exists(&avatar_dest, "model avatar file")?;
        let replaced_different_file = old_avatar_file.as_deref() != Some(avatar.file_name.as_str());

        // 先原子落盘新头像，再原子落盘 info.json，最后清理不同扩展名的旧头像。
        atomic_write_bytes(&avatar_dest, &avatar.bytes)?;
        next.avatar = Some(ModelAvatarMeta {
            file: avatar.file_name.clone(),
            mime: avatar.mime.to_string(),
            sha256: avatar.sha256,
        });
        next.updated_at = Some(now_rfc3339_utc());
        let json_bytes = serialize_meta_info(&next)?;
        if let Err(err) = atomic_write_bytes(&info_path, &json_bytes) {
            if replaced_different_file {
                let _ = fs::remove_file(&avatar_dest);
            }
            return Err(err);
        }
        cleanup_stale_avatars(&meta_dir, old_avatar_file.as_deref(), Some(&avatar.file_name));
    } else if request.clear_avatar {
        next.avatar = None;
        next.updated_at = Some(now_rfc3339_utc());
        let json_bytes = serialize_meta_info(&next)?;
        // 先原子落盘清除 avatar 的 info.json，再删除磁盘旧头像文件。
        atomic_write_bytes(&info_path, &json_bytes)?;
        cleanup_stale_avatars(&meta_dir, old_avatar_file.as_deref(), None);
    } else {
        next.updated_at = Some(now_rfc3339_utc());
        let json_bytes = serialize_meta_info(&next)?;
        atomic_write_bytes(&info_path, &json_bytes)?;
    }

    Ok(ModelMetaData {
        model_id: model_id.to_string(),
        meta: next,
    })
}

/// 安全获取已注册模型的头像磁盘路径与元数据（绝不在错误 reason 中泄露本机绝对路径）。
pub fn fetch_avatar(model_id: &str, model_dir: &Path) -> Result<ModelAvatarFetchData, MetaError> {
    let Some(info) = read_meta(model_dir)? else {
        return Err(MetaError::NotFound("model has no avatar".to_string()));
    };
    let Some(avatar) = info.avatar else {
        return Err(MetaError::NotFound("model has no avatar".to_string()));
    };
    let meta_dir = model_dir.join(META_DIR_NAME);
    let avatar_path = meta_dir.join(&avatar.file);
    match fs::symlink_metadata(&avatar_path) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.file_type().is_file() {
                eprintln!(
                    "mozart-daemon: avatar file invalid or symlink: {}",
                    avatar_path.display()
                );
                return Err(MetaError::Corrupt(
                    "avatar file is invalid or a symbolic link".to_string(),
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            eprintln!("mozart-daemon: avatar file missing: {}", avatar_path.display());
            return Err(MetaError::NotFound(
                "avatar not available: avatar file missing".to_string(),
            ));
        }
        Err(err) => {
            eprintln!("mozart-daemon: stat avatar {}: {err}", avatar_path.display());
            return Err(MetaError::Io("avatar not available".to_string()));
        }
    }

    let canon_meta_dir = fs::canonicalize(&meta_dir).map_err(|err| {
        eprintln!(
            "mozart-daemon: canonicalize meta dir {}: {err}",
            meta_dir.display()
        );
        MetaError::Io("avatar not available".to_string())
    })?;
    let canon_avatar = fs::canonicalize(&avatar_path).map_err(|err| {
        eprintln!(
            "mozart-daemon: canonicalize avatar {}: {err}",
            avatar_path.display()
        );
        MetaError::Io("avatar not available".to_string())
    })?;
    if canon_avatar.parent() != Some(canon_meta_dir.as_path()) {
        eprintln!(
            "mozart-daemon: avatar escapes meta dir: {}",
            canon_avatar.display()
        );
        return Err(MetaError::Corrupt("avatar file is outside meta directory".to_string()));
    }
    let path_str = canon_avatar.to_str().ok_or_else(|| {
        eprintln!(
            "mozart-daemon: avatar path is not valid UTF-8: {}",
            canon_avatar.display()
        );
        MetaError::Io("avatar not available".to_string())
    })?;

    Ok(ModelAvatarFetchData {
        model_id: model_id.to_string(),
        avatar_path: path_str.to_string(),
        mime: avatar.mime,
        sha256: avatar.sha256,
    })
}

/// 轻量只读探测模型目录的能力摘要（不加载模型，不抛错）。
pub fn probe_capabilities(model_id: &str, model_dir: &Path) -> ModelCapabilitiesSummary {
    if !model_dir.is_dir() {
        return ModelCapabilitiesSummary::default();
    }
    let config_path = model_dir.join(CONFIG_JSON_FILE);
    let config_exists = config_path.is_file();
    let sample_rate = if config_exists {
        read_sampling_rate(&config_path)
    } else {
        None
    };

    let has_any = |a: String, b: String| model_dir.join(a).is_file() || model_dir.join(b).is_file();
    let has_file = config_exists
        && has_any(format!("{model_id}.engine"), format!("{model_id}.onnx"));
    let has_realtime = config_exists
        && has_any(
            format!("{model_id}-front.engine"),
            format!("{model_id}-front.onnx"),
        )
        && has_any(
            format!("{model_id}-decoder.engine"),
            format!("{model_id}-decoder.onnx"),
        );
    let has_sculptor = model_dir.join(SCULPTOR_JSON_FILE).is_file()
        && has_any("sculptor.engine".to_string(), "sculptor.onnx".to_string());

    ModelCapabilitiesSummary {
        sample_rate,
        has_realtime,
        has_file,
        has_sculptor,
    }
}

fn read_sampling_rate(config_path: &Path) -> Option<u32> {
    let text = fs::read_to_string(config_path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json.get("data")
        .and_then(|data| data.get("sampling_rate"))
        .and_then(|val| val.as_u64())
        .and_then(|sr| u32::try_from(sr).ok())
}

/// 为 `DAEMON_MODEL_LIST` 逐条叠加元数据摘要与能力摘要。
/// 单个损坏的 `meta/info.json` 记日志并回退缺省摘要，不拖垮整张列表。
pub fn enrich_model_list(mut models: Vec<ModelEntry>, config: &Config) -> Vec<ModelEntry> {
    for entry in &mut models {
        let model_dir = lookup_rvc_model_dir(config, &entry.id).filter(|dir| dir.is_dir());
        let Some(model_dir) = model_dir else {
            entry.meta = Some(ModelMetaSummary::fallback(&entry.id));
            entry.capabilities = Some(ModelCapabilitiesSummary::default());
            continue;
        };
        let summary = match read_meta(&model_dir) {
            Ok(Some(info)) => info.to_summary(&entry.id),
            Ok(None) => ModelMetaSummary::fallback(&entry.id),
            Err(err) => {
                eprintln!(
                    "mozart-daemon: model '{}' meta unreadable ({err}); using fallback summary",
                    entry.id
                );
                ModelMetaSummary::fallback(&entry.id)
            }
        };
        entry.meta = Some(summary);
        entry.capabilities = Some(probe_capabilities(&entry.id, &model_dir));
    }
    models
}

/// 判断目标路径是否严格位于受管 `models_dir` 的直接子目录内、自身及父路径段不经符号链接
/// 绕道、且不被其余已注册 `[[models]]` 条目引用（同目录或互为父子）；满足时递归删除磁盘
/// 目录返回 `Ok(true)`，否则不触碰磁盘返回 `Ok(false)`。非 `NotFound` 的 I/O 错误向上返回。
pub fn remove_managed_model_dir(
    models_dir: &str,
    target: &Path,
    remaining_models: &[ConfigModelEntry],
) -> Result<bool, MetaError> {
    if models_dir.is_empty() {
        return Ok(false);
    }
    // 显式拒绝任何包含 `..` 的路径（含中间 `..` 穿越）。
    if target.components().any(|c| matches!(c, Component::ParentDir)) {
        return Ok(false);
    }
    // 剥离尾部斜杠与 `/.`，防止 Linux `lstat("symlink/")` 跟随符号链接。
    let Some(name) = target.file_name() else {
        return Ok(false);
    };
    let (parent_dir, normalized) = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => (parent, parent.join(name)),
        _ => (Path::new("."), PathBuf::from(name)),
    };

    let Some(canon_root) = canonicalize_optional(Path::new(models_dir))? else {
        return Ok(false);
    };
    let Some(target_md) = symlink_metadata_optional(&normalized)? else {
        return Ok(false);
    };
    if target_md.file_type().is_symlink() || !target_md.file_type().is_dir() {
        return Ok(false);
    }
    let Some(parent_md) = symlink_metadata_optional(parent_dir)? else {
        return Ok(false);
    };
    if parent_md.file_type().is_symlink() || !parent_md.file_type().is_dir() {
        return Ok(false);
    }
    let Some(canon_parent) = canonicalize_optional(parent_dir)? else {
        return Ok(false);
    };
    if canon_parent != canon_root {
        return Ok(false);
    }
    // 防父路径段通过外部符号链接绕过直接子目录约束；若词法上不直接等于 models_dir 或 canon_root，
    // 则要求 parent_dir 自身所有路径前缀段均不含符号链接。
    let lexical_eq = |a: &Path, b: &Path| a.components().eq(b.components());
    if !lexical_eq(parent_dir, Path::new(models_dir))
        && !lexical_eq(parent_dir, &canon_root)
        && path_has_symlink_component(parent_dir)?
    {
        return Ok(false);
    }

    let Some(canon_target) = canonicalize_optional(&normalized)? else {
        return Ok(false);
    };
    if canon_target.parent() != Some(canon_root.as_path()) {
        return Ok(false);
    }

    // 双别名/父子路径保护：若剩余 [[models]] 中仍有条目指向同一目录或其父/子目录，拒绝删盘。
    for entry in remaining_models {
        if let Some(other_canon) = canonicalize_optional(&entry.path)? {
            if other_canon.starts_with(&canon_target) || canon_target.starts_with(&other_canon) {
                return Ok(false);
            }
        }
    }

    fs::remove_dir_all(&canon_target).map_err(|err| {
        eprintln!(
            "mozart-daemon: remove managed model dir {}: {err}",
            canon_target.display()
        );
        MetaError::Io("failed to remove managed model directory".to_string())
    })?;
    Ok(true)
}

fn symlink_metadata_optional(path: &Path) -> Result<Option<fs::Metadata>, MetaError> {
    match fs::symlink_metadata(path) {
        Ok(md) => Ok(Some(md)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            eprintln!(
                "mozart-daemon: stat model dir before remove {}: {err}",
                path.display()
            );
            Err(MetaError::Io("failed to inspect model directory".to_string()))
        }
    }
}

fn canonicalize_optional(path: &Path) -> Result<Option<PathBuf>, MetaError> {
    match fs::canonicalize(path) {
        Ok(canon) => Ok(Some(canon)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            eprintln!(
                "mozart-daemon: canonicalize model dir {}: {err}",
                path.display()
            );
            Err(MetaError::Io("failed to inspect model directory".to_string()))
        }
    }
}

fn path_has_symlink_component(path: &Path) -> Result<bool, MetaError> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        if matches!(component, Component::Normal(_)) {
            let Some(md) = symlink_metadata_optional(&prefix)? else {
                return Ok(true);
            };
            if md.file_type().is_symlink() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn ensure_meta_dir(model_dir: &Path) -> Result<PathBuf, MetaError> {
    let meta_dir = model_dir.join(META_DIR_NAME);
    match fs::symlink_metadata(&meta_dir) {
        Ok(md) => {
            if md.file_type().is_symlink() || !md.file_type().is_dir() {
                eprintln!(
                    "mozart-daemon: meta path is not a regular directory: {}",
                    meta_dir.display()
                );
                return Err(MetaError::Corrupt(
                    "model meta directory is invalid or a symbolic link".to_string(),
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(&meta_dir).map_err(|err| {
                eprintln!("mozart-daemon: create {}: {err}", meta_dir.display());
                MetaError::Io("failed to create model meta directory".to_string())
            })?;
        }
        Err(err) => {
            eprintln!("mozart-daemon: stat {}: {err}", meta_dir.display());
            return Err(MetaError::Io("failed to inspect model meta directory".to_string()));
        }
    }
    Ok(meta_dir)
}

fn ensure_not_symlink_if_exists(path: &Path, label: &str) -> Result<(), MetaError> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => {
            eprintln!("mozart-daemon: refusing symlink target {}", path.display());
            Err(MetaError::Corrupt(format!(
                "{label} must not be a symbolic link"
            )))
        }
        Ok(md) if !md.file_type().is_file() => {
            eprintln!(
                "mozart-daemon: refusing non-regular target {}",
                path.display()
            );
            Err(MetaError::Corrupt(format!("{label} is not a regular file")))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            eprintln!("mozart-daemon: stat {}: {err}", path.display());
            Err(MetaError::Io(format!("failed to inspect {label}")))
        }
    }
}

fn serialize_meta_info(info: &ModelMetaInfo) -> Result<Vec<u8>, MetaError> {
    let mut bytes = serde_json::to_vec_pretty(info)
        .map_err(|err| MetaError::Io(format!("serialize model meta: {err}")))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), MetaError> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".mozart-meta-{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|err| {
            eprintln!("mozart-daemon: create temp {}: {err}", tmp.display());
            MetaError::Io("failed to write model metadata".to_string())
        })?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        eprintln!("mozart-daemon: write temp {}: {err}", tmp.display());
        return Err(MetaError::Io("failed to write model metadata".to_string()));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        eprintln!(
            "mozart-daemon: rename {} -> {}: {err}",
            tmp.display(),
            path.display()
        );
        return Err(MetaError::Io("failed to commit model metadata".to_string()));
    }
    Ok(())
}

/// 清理不再引用的旧头像与残留不同扩展名头像；只删除普通文件，不跟随符号链接。
fn cleanup_stale_avatars(meta_dir: &Path, old_file: Option<&str>, keep_file: Option<&str>) {
    let mut candidates: Vec<String> = MODEL_AVATAR_ALLOWED_MIMES
        .iter()
        .filter_map(|mime| avatar_extension_for_mime(mime))
        .map(|ext| format!("avatar.{ext}"))
        .collect();
    if let Some(old) = old_file {
        if !candidates.iter().any(|item| item == old) {
            candidates.push(old.to_string());
        }
    }
    for name in candidates {
        if keep_file == Some(name.as_str()) {
            continue;
        }
        let path = meta_dir.join(&name);
        match fs::symlink_metadata(&path) {
            Ok(md) if !md.file_type().is_symlink() && md.file_type().is_file() => {
                if let Err(err) = fs::remove_file(&path) {
                    eprintln!(
                        "mozart-daemon: cleanup stale avatar {}: {err}",
                        path.display()
                    );
                }
            }
            _ => {}
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_rfc3339_utc() -> String {
    format_rfc3339_utc(now_unix_secs())
}

pub(crate) fn now_yyyymmdd_utc() -> String {
    let (year, month, day, _, _, _) = civil_from_unix_secs(now_unix_secs());
    format!("{year:04}{month:02}{day:02}")
}

fn civil_from_unix_secs(unix_secs: u64) -> (i64, u64, u64, u64, u64, u64) {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant `civil_from_days`（proleptic Gregorian calendar）。
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m, d, hour, minute, second)
}

fn format_rfc3339_utc(unix_secs: u64) -> String {
    let (year, m, d, hour, minute, second) = civil_from_unix_secs(unix_secs);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mozart_core::model_meta::{VoiceHint, MODEL_META_VERSION};
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mozart-meta-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(b"png-payload");
        bytes
    }

    fn sample_jpeg() -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
        bytes.extend_from_slice(b"jpeg-payload");
        bytes
    }

    fn sample_webp() -> Vec<u8> {
        let mut bytes = b"RIFF\x10\x00\x00\x00WEBP".to_vec();
        bytes.extend_from_slice(b"webp-payload");
        bytes
    }

    #[test]
    fn rfc3339_utc_formats_epoch_leap_year_and_recent_timestamps() {
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");
        // 2024-02-29T23:59:59Z
        assert_eq!(format_rfc3339_utc(1_709_251_199), "2024-02-29T23:59:59Z");
        // 2024-03-01T00:00:00Z
        assert_eq!(format_rfc3339_utc(1_709_251_200), "2024-03-01T00:00:00Z");
        // 2026-12-04T12:00:00Z
        assert_eq!(format_rfc3339_utc(1_796_385_600), "2026-12-04T12:00:00Z");
    }

    #[test]
    fn detect_avatar_mime_checks_magic_bytes_strictly() {
        assert_eq!(detect_avatar_mime(&sample_png()), Some(MODEL_AVATAR_MIME_PNG));
        assert_eq!(detect_avatar_mime(&sample_jpeg()), Some(MODEL_AVATAR_MIME_JPEG));
        assert_eq!(detect_avatar_mime(&sample_webp()), Some(MODEL_AVATAR_MIME_WEBP));
        assert_eq!(detect_avatar_mime(b""), None);
        assert_eq!(detect_avatar_mime(b"<svg></svg>"), None);
        assert_eq!(detect_avatar_mime(b"GIF89a......"), None);
        assert_eq!(detect_avatar_mime(b"RIFF\x10\x00\x00\x00WAVE"), None);
        assert_eq!(detect_avatar_mime(b"\x89PNG\r\n"), None);
    }

    #[test]
    fn read_meta_handles_missing_corrupt_version_mismatch_and_symlinks() {
        let dir = temp_dir("read");
        // 老模型无 meta/ 与无 info.json 均返回 Ok(None)。
        assert_eq!(read_meta(&dir).unwrap(), None);
        fs::create_dir(dir.join(META_DIR_NAME)).unwrap();
        assert_eq!(read_meta(&dir).unwrap(), None);

        // 损坏 JSON 与不识别版本均报错。
        let info_path = dir.join(META_DIR_NAME).join(META_INFO_FILE);
        fs::write(&info_path, "{not-json").unwrap();
        assert!(matches!(read_meta(&dir), Err(MetaError::Corrupt(_))));

        fs::write(&info_path, r#"{"version": 2}"#).unwrap();
        assert!(matches!(read_meta(&dir), Err(MetaError::Corrupt(_))));

        // info.json 是符号链接时拒绝。
        let outside = dir.join("outside.json");
        fs::write(&outside, r#"{"version": 1}"#).unwrap();
        fs::remove_file(&info_path).unwrap();
        symlink(&outside, &info_path).unwrap();
        assert!(matches!(read_meta(&dir), Err(MetaError::Corrupt(_))));

        // meta/ 本身是符号链接时拒绝。
        let dir2 = temp_dir("read-symlink-dir");
        let real_meta = dir2.join("real-meta");
        fs::create_dir(&real_meta).unwrap();
        fs::write(real_meta.join(META_INFO_FILE), r#"{"version": 1}"#).unwrap();
        symlink(&real_meta, dir2.join(META_DIR_NAME)).unwrap();
        assert!(matches!(read_meta(&dir2), Err(MetaError::Corrupt(_))));

        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(dir2);
    }

    #[test]
    fn update_and_fetch_avatar_lifecycle_replaces_old_extensions_and_validates_inputs() {
        let root = temp_dir("avatar-life");
        let model_dir = root.join("m1");
        fs::create_dir_all(&model_dir).unwrap();

        // 无头像 fetch 回 NotFound 且不泄露绝对路径。
        let err = fetch_avatar("m1", &model_dir).unwrap_err();
        assert!(matches!(err, MetaError::NotFound(_)));
        let (code, reason) = err.into_rejection();
        assert_eq!(code, ctl::CODE_NOT_READY);
        assert!(!reason.contains(&root.display().to_string()), "{reason}");

        // 1. 上传 PNG 头像 + 更新字段。
        let png_src = root.join("pic.anything");
        fs::write(&png_src, sample_png()).unwrap();
        let req: ModelMetaSetRequest = serde_json::from_value(serde_json::json!({
            "model_id": "m1",
            "display_name": "  星野  ",
            "tags": [" 动漫 ", "48k", "动漫"],
            "note": "温柔女声",
            "voice_hint": "female",
            "source": "自备",
            "avatar_path": png_src.to_str().unwrap(),
        }))
        .unwrap();
        let updated = update_meta("m1", &model_dir, &req).unwrap();
        assert_eq!(updated.meta.version, MODEL_META_VERSION);
        assert_eq!(updated.meta.display_name.as_deref(), Some("星野"));
        assert_eq!(updated.meta.tags, vec!["动漫", "48k"]);
        assert_eq!(updated.meta.voice_hint, Some(VoiceHint::Female));
        let avatar = updated.meta.avatar.as_ref().unwrap();
        assert_eq!(avatar.file, "avatar.png");
        assert_eq!(avatar.mime, MODEL_AVATAR_MIME_PNG);
        assert_eq!(avatar.sha256, sha256_hex(&sample_png()));
        assert!(updated.meta.updated_at.as_deref().unwrap().ends_with('Z'));
        assert!(model_dir.join("meta/avatar.png").is_file());

        let fetched = fetch_avatar("m1", &model_dir).unwrap();
        assert_eq!(fetched.mime, MODEL_AVATAR_MIME_PNG);
        assert_eq!(fetched.sha256, avatar.sha256);
        assert_eq!(fs::read(&fetched.avatar_path).unwrap(), sample_png());

        // 2. 替换为 WebP 头像：自动清理旧 avatar.png。
        let webp_src = root.join("pic.png"); // 故意伪造扩展名，必须按魔数识别为 webp
        fs::write(&webp_src, sample_webp()).unwrap();
        let req: ModelMetaSetRequest = serde_json::from_value(serde_json::json!({
            "model_id": "m1",
            "avatar_path": webp_src.to_str().unwrap(),
        }))
        .unwrap();
        let updated = update_meta("m1", &model_dir, &req).unwrap();
        assert_eq!(updated.meta.display_name.as_deref(), Some("星野"));
        let avatar = updated.meta.avatar.as_ref().unwrap();
        assert_eq!(avatar.file, "avatar.webp");
        assert_eq!(avatar.mime, MODEL_AVATAR_MIME_WEBP);
        assert!(model_dir.join("meta/avatar.webp").is_file());
        assert!(!model_dir.join("meta/avatar.png").exists());

        // 3. 冲突参数、伪造非图片、超 2 MiB、符号链接均拒绝。
        let conflict: ModelMetaSetRequest = serde_json::from_value(serde_json::json!({
            "model_id": "m1",
            "avatar_path": webp_src.to_str().unwrap(),
            "clear_avatar": true,
        }))
        .unwrap();
        assert!(matches!(
            update_meta("m1", &model_dir, &conflict),
            Err(MetaError::InvalidInput(_))
        ));

        let fake_png = root.join("fake.png");
        fs::write(&fake_png, b"not actually a png").unwrap();
        let bad_magic: ModelMetaSetRequest = serde_json::from_value(serde_json::json!({
            "model_id": "m1",
            "avatar_path": fake_png.to_str().unwrap(),
        }))
        .unwrap();
        assert!(matches!(
            update_meta("m1", &model_dir, &bad_magic),
            Err(MetaError::InvalidInput(_))
        ));

        let big_jpg = root.join("big.jpg");
        let mut big = sample_jpeg();
        big.resize(MODEL_AVATAR_MAX_BYTES + 1, 0);
        fs::write(&big_jpg, &big).unwrap();
        let too_big: ModelMetaSetRequest = serde_json::from_value(serde_json::json!({
            "model_id": "m1",
            "avatar_path": big_jpg.to_str().unwrap(),
        }))
        .unwrap();
        assert!(matches!(
            update_meta("m1", &model_dir, &too_big),
            Err(MetaError::InvalidInput(_))
        ));

        let link_src = root.join("link.webp");
        symlink(&webp_src, &link_src).unwrap();
        let sym_req: ModelMetaSetRequest = serde_json::from_value(serde_json::json!({
            "model_id": "m1",
            "avatar_path": link_src.to_str().unwrap(),
        }))
        .unwrap();
        assert!(matches!(
            update_meta("m1", &model_dir, &sym_req),
            Err(MetaError::InvalidInput(_))
        ));

        // 4. clear_avatar 清除字段并删除磁盘头像文件。
        let clear: ModelMetaSetRequest = serde_json::from_value(serde_json::json!({
            "model_id": "m1",
            "clear_avatar": true,
        }))
        .unwrap();
        let cleared = update_meta("m1", &model_dir, &clear).unwrap();
        assert!(cleared.meta.avatar.is_none());
        assert!(!model_dir.join("meta/avatar.webp").exists());
        assert!(matches!(
            fetch_avatar("m1", &model_dir),
            Err(MetaError::NotFound(_))
        ));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn probe_capabilities_detects_sample_rate_file_realtime_and_sculptor() {
        let root = temp_dir("caps");
        // 无 config.json
        fs::write(root.join("m1.onnx"), b"x").unwrap();
        assert_eq!(
            probe_capabilities("m1", &root),
            ModelCapabilitiesSummary::default()
        );

        // config.json + 离线 + 实时 + sculptor
        fs::write(
            root.join("config.json"),
            r#"{"data":{"sampling_rate":48000},"model":{"emb_channels":768}}"#,
        )
        .unwrap();
        fs::write(root.join("m1-front.engine"), b"x").unwrap();
        fs::write(root.join("m1-decoder.onnx"), b"x").unwrap();
        fs::write(root.join("sculptor.json"), r#"{"gender":1}"#).unwrap();
        fs::write(root.join("sculptor.engine"), b"x").unwrap();

        let caps = probe_capabilities("m1", &root);
        assert_eq!(caps.sample_rate, Some(48_000));
        assert!(caps.has_file);
        assert!(caps.has_realtime);
        assert!(caps.has_sculptor);

        // 缺少 decoder 时 has_realtime 必须为 false。
        fs::remove_file(root.join("m1-decoder.onnx")).unwrap();
        let caps = probe_capabilities("m1", &root);
        assert!(!caps.has_realtime);
        assert!(caps.has_file);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn remove_managed_model_dir_only_deletes_direct_non_symlink_children() {
        let root = temp_dir("managed-remove");
        let models_dir = root.join("models");
        let managed = models_dir.join("alpha");
        let sub_dir = models_dir.join("sub");
        let nested = models_dir.join("group").join("nested");
        let external = root.join("external").join("beta");
        fs::create_dir_all(&managed).unwrap();
        fs::write(managed.join("config.json"), b"{}").unwrap();
        fs::create_dir_all(&sub_dir).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&external).unwrap();

        let link = models_dir.join("link-ext");
        symlink(&external, &link).unwrap();
        let ext_models_link = root.join("ext-models-link");
        symlink(&models_dir, &ext_models_link).unwrap();
        let ext_root_link = root.join("ext-root-link");
        symlink(&root, &ext_root_link).unwrap();

        let models_str = models_dir.to_str().unwrap();

        // 外部路径不删。
        assert!(!remove_managed_model_dir(models_str, &external, &[]).unwrap());
        assert!(external.is_dir());

        // 中间含 `..` 穿越路径（即使解析后落回受管子目录）必须拒绝。
        let traversal = models_dir.join("sub").join("..").join("alpha");
        assert!(!remove_managed_model_dir(models_str, &traversal, &[]).unwrap());
        assert!(managed.is_dir());

        // 通过外部符号链接父段绕道必须拒绝。
        assert!(!remove_managed_model_dir(models_str, &ext_models_link.join("alpha"), &[]).unwrap());
        assert!(!remove_managed_model_dir(
            models_str,
            &ext_root_link.join("models").join("alpha"),
            &[]
        )
        .unwrap());
        assert!(managed.is_dir());

        // 符号链接（含带尾部斜杠）不删且不碰目标目录。
        assert!(!remove_managed_model_dir(models_str, &link, &[]).unwrap());
        let link_with_slash = PathBuf::from(format!("{}/", link.display()));
        assert!(!remove_managed_model_dir(models_str, &link_with_slash, &[]).unwrap());
        assert!(link.symlink_metadata().is_ok());
        assert!(external.is_dir());

        // 嵌套孙目录与 models_dir 本身不删。
        assert!(!remove_managed_model_dir(models_str, &nested, &[]).unwrap());
        assert!(nested.is_dir());
        assert!(!remove_managed_model_dir(models_str, &models_dir, &[]).unwrap());
        assert!(models_dir.is_dir());

        // models_dir 为空时不删。
        assert!(!remove_managed_model_dir("", &managed, &[]).unwrap());
        assert!(managed.is_dir());

        // 双别名或父子引用保护：仍有其他 [[models]] 指向同目录或子/父目录时不删。
        let same_alias = vec![ConfigModelEntry {
            id: "alpha-alias".to_string(),
            model_type: "rvc".to_string(),
            path: managed.clone(),
        }];
        assert!(!remove_managed_model_dir(models_str, &managed, &same_alias).unwrap());
        assert!(managed.is_dir());

        let child_dir = managed.join("nested-asset");
        fs::create_dir_all(&child_dir).unwrap();
        let child_ref = vec![ConfigModelEntry {
            id: "child-entry".to_string(),
            model_type: "asr".to_string(),
            path: child_dir,
        }];
        assert!(!remove_managed_model_dir(models_str, &managed, &child_ref).unwrap());
        assert!(managed.is_dir());

        let parent_ref = vec![ConfigModelEntry {
            id: "parent-entry".to_string(),
            model_type: "tts".to_string(),
            path: models_dir.clone(),
        }];
        assert!(!remove_managed_model_dir(models_str, &managed, &parent_ref).unwrap());
        assert!(managed.is_dir());

        // 无其他引用时，合法受管直接子目录成功删除。
        assert!(remove_managed_model_dir(models_str, &managed, &[]).unwrap());
        assert!(!managed.exists());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn remove_managed_model_dir_propagates_non_not_found_canonicalize_io_errors() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("跳过：root 下目录权限位不拦访问，无法构造 canonicalize EACCES");
            return;
        }
        let root = temp_dir("managed-io-err");
        let locked = root.join("locked");
        let models_dir = locked.join("models");
        let alpha = models_dir.join("alpha");
        fs::create_dir_all(&alpha).unwrap();

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let res = remove_managed_model_dir(models_dir.to_str().unwrap(), &alpha, &[]);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(res, Err(MetaError::Io(_))), "应传播非 NotFound 错误：{res:?}");
        assert!(alpha.is_dir());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn enrich_model_list_and_resolve_share_strict_registry_lookup() {
        let root = temp_dir("lookup-parity");
        let models_dir = root.join("models");
        let reg_dir = models_dir.join("registered");
        let stray_dir = models_dir.join("stray");
        fs::create_dir_all(&reg_dir).unwrap();
        fs::create_dir_all(&stray_dir).unwrap();
        fs::write(
            stray_dir.join("config.json"),
            r#"{"data":{"sampling_rate":48000}}"#,
        )
        .unwrap();
        fs::write(stray_dir.join("stray.engine"), b"x").unwrap();

        let mut cfg = Config::default();
        cfg.rvc.models_dir = models_dir.to_string_lossy().into_owned();
        cfg.models.push(ConfigModelEntry {
            id: "registered".to_string(),
            model_type: "rvc".to_string(),
            path: reg_dir,
        });

        // 存在 type=rvc 注册表时，stray 不在注册表：resolve 拒之，enrich 亦不回退探测其目录。
        assert!(resolve_rvc_model_dir(&cfg, "stray").is_err());
        let enriched = enrich_model_list(
            vec![ModelEntry {
                id: "stray".to_string(),
                exists: false,
                loaded: false,
                meta: None,
                capabilities: None,
            }],
            &cfg,
        );
        assert_eq!(
            enriched[0].capabilities,
            Some(ModelCapabilitiesSummary::default())
        );

        let _ = fs::remove_dir_all(root);
    }
}
