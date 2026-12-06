//! 敏感凭据隔离存储（`0600` 原子读写与尾号脱敏，SPEC-14）。
//!
//! 云端大模型 `api_key` 与各站点只读 Token 独立存于 `secrets_path`，
//! 严禁写入 `mozart.toml`、日志、`GetStatus` 或历史会话。

use crate::error::ApiError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 磁盘凭据文件结构（自定义 Debug，永不打印明文）。
#[derive(Clone, Default, Serialize, Deserialize)]
struct SecretsFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    llm_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    source_tokens: BTreeMap<String, String>,
}

impl fmt::Debug for SecretsFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretsFile")
            .field("llm_api_key_configured", &self.llm_api_key.is_some())
            .field(
                "source_token_slots",
                &self.source_tokens.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// 面向配置查询接口的脱敏凭据状态（不含明文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecretStatus {
    pub configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// 整体凭据状态快照（供 `GET /api/v1/finder/config` 序列化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SecretsOverview {
    pub llm_api_key: SecretStatus,
    pub source_tokens: BTreeMap<String, SecretStatus>,
}

/// 凭据局部更新请求：
/// - `llm_api_key`: `None` 不改；`Some("")` 清除；`Some(non_empty)` 更新；
/// - `source_tokens`: 仅更新出现的槽位，`None` 或 `Some("")` 清除对应槽位。
#[derive(Default)]
pub struct SecretsPatch {
    pub llm_api_key: Option<String>,
    pub source_tokens: Option<BTreeMap<String, Option<String>>>,
}

impl fmt::Debug for SecretsPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretsPatch")
            .field("llm_api_key_provided", &self.llm_api_key.is_some())
            .field(
                "source_token_slots",
                &self
                    .source_tokens
                    .as_ref()
                    .map(|m| m.keys().collect::<Vec<_>>()),
            )
            .finish()
    }
}

pub struct SecretsStore {
    path: PathBuf,
    data: RwLock<SecretsFile>,
}

impl fmt::Debug for SecretsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretsStore")
            .field("path", &self.path)
            .finish()
    }
}

impl SecretsStore {
    pub fn load(path: PathBuf) -> Result<Self, ApiError> {
        let file_data = read_secrets_file(&path)?;
        Ok(Self {
            path,
            data: RwLock::new(file_data),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn llm_api_key(&self) -> Option<String> {
        self.data
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .llm_api_key
            .clone()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn source_token(&self, slot: &str) -> Option<String> {
        self.data
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .source_tokens
            .get(slot)
            .cloned()
            .filter(|s| !s.trim().is_empty())
    }

    pub fn has_source_token(&self, slot: &str) -> bool {
        self.source_token(slot).is_some()
    }

    pub fn overview(&self, known_slots: &[String]) -> SecretsOverview {
        let guard = self.data.read().unwrap_or_else(|p| p.into_inner());
        let llm_api_key = status_from_opt(guard.llm_api_key.as_deref());
        let mut source_tokens = BTreeMap::new();
        for slot in known_slots {
            source_tokens.insert(
                slot.clone(),
                status_from_opt(guard.source_tokens.get(slot).map(String::as_str)),
            );
        }
        for (slot, val) in &guard.source_tokens {
            source_tokens
                .entry(slot.clone())
                .or_insert_with(|| status_from_opt(Some(val.as_str())));
        }
        SecretsOverview {
            llm_api_key,
            source_tokens,
        }
    }

    /// 供会话持久化层脱敏使用，绝不外泄。
    pub fn secret_values_for_redaction(&self) -> Vec<String> {
        let guard = self.data.read().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        if let Some(key) = guard.llm_api_key.as_deref().filter(|s| s.len() >= 4) {
            out.push(key.to_string());
        }
        for token in guard.source_tokens.values() {
            if token.len() >= 4 {
                out.push(token.clone());
            }
        }
        out
    }

    pub fn apply_patch(&self, patch: SecretsPatch) -> Result<(), ApiError> {
        let mut guard = self.data.write().unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();

        if let Some(raw_key) = patch.llm_api_key {
            let trimmed = raw_key.trim();
            if trimmed.is_empty() {
                next.llm_api_key = None;
            } else {
                next.llm_api_key = Some(trimmed.to_string());
            }
        }

        if let Some(tokens) = patch.source_tokens {
            for (slot, value) in tokens {
                if !is_valid_slot_name(&slot) {
                    return Err(ApiError::invalid(format!("invalid token slot '{slot}'")));
                }
                match value.as_deref().map(str::trim) {
                    None | Some("") => {
                        next.source_tokens.remove(&slot);
                    }
                    Some(token) => {
                        next.source_tokens.insert(slot, token.to_string());
                    }
                }
            }
        }

        write_secrets_file_atomic(&self.path, &next)?;
        *guard = next;
        Ok(())
    }
}

fn status_from_opt(val: Option<&str>) -> SecretStatus {
    match val.map(str::trim).filter(|s| !s.is_empty()) {
        Some(secret) => SecretStatus {
            configured: true,
            hint: Some(mask_secret(secret)),
        },
        None => SecretStatus {
            configured: false,
            hint: None,
        },
    }
}

/// 生成安全的脱敏尾号提示（如 `sk-...8a2f`），永不暴露完整密钥。
pub fn mask_secret(raw: &str) -> String {
    let trimmed = raw.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 8 {
        return "****".to_string();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    if chars.len() >= 10 {
        for prefix in ["sk-", "hf_", "ghp_", "gho_", "ms-"] {
            if trimmed.starts_with(prefix) {
                return format!("{prefix}...{tail}");
            }
        }
    }
    format!("...{tail}")
}

fn is_valid_slot_name(slot: &str) -> bool {
    let bytes = slot.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 48
        && bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
}

fn read_secrets_file(path: &Path) -> Result<SecretsFile, ApiError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SecretsFile::default()),
        Err(e) => {
            return Err(ApiError::internal(format!(
                "failed to stat secrets file: {e}"
            )));
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ApiError::forbidden(
                    "secrets file must be a regular file, not a symlink",
                ));
            }
        }
    }

    let raw = fs::read_to_string(path)
        .map_err(|e| ApiError::internal(format!("failed to read secrets file: {e}")))?;
    if raw.trim().is_empty() {
        return Ok(SecretsFile::default());
    }
    serde_json::from_str(&raw)
        .map_err(|e| ApiError::internal(format!("failed to parse secrets file: {e}")))
}

fn write_secrets_file_atomic(path: &Path, secrets: &SecretsFile) -> Result<(), ApiError> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(ApiError::forbidden(
                "refusing to write secrets through symlink",
            ));
        }
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| ApiError::internal("secrets_path has no parent directory"))?;
    fs::create_dir_all(parent)
        .map_err(|e| ApiError::internal(format!("failed to create secrets directory: {e}")))?;

    let payload = serde_json::to_vec_pretty(secrets)
        .map_err(|e| ApiError::internal(format!("failed to serialize secrets: {e}")))?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".finder-secrets.{}.{}.tmp", std::process::id(), seq);
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;
        file.write_all(&payload)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::set_permissions(&tmp_path, Permissions::from_mode(0o600))?;
        fs::rename(&tmp_path, path)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ApiError::internal(format!(
            "failed to write secrets file atomically: {err}"
        )));
    }

    Ok(())
}

/// 将文本中所有已知明文凭据、`Bearer <token>` 以及常见密钥前缀（`sk-`/`hf_`/`ghp_`/`github_pat_`）脱敏。
pub fn redact_secrets_in_text(input: &str, secrets: &[String]) -> String {
    let mut out = input.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out = redact_bearer_tokens(&out);
    redact_prefixed_keys(&out)
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
}

fn redact_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 7 <= bytes.len() && bytes[i..i + 7].eq_ignore_ascii_case(b"bearer ") {
            let mut ws_end = i + 7;
            while ws_end < bytes.len() && bytes[ws_end] == b' ' {
                ws_end += 1;
            }
            let mut tok_end = ws_end;
            while tok_end < bytes.len() && is_token_byte(bytes[tok_end]) {
                tok_end += 1;
            }
            if tok_end - ws_end >= 4 {
                out.push_str(&input[i..ws_end]);
                out.push_str("[REDACTED]");
                i = tok_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_prefixed_keys(input: &str) -> String {
    const PREFIXES: &[&str] = &["sk-", "hf_", "ghp_", "gho_", "github_pat_"];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut matched = false;
        let at_boundary = i == 0 || !is_key_body_byte(bytes[i - 1]);
        if at_boundary {
            for prefix in PREFIXES {
                let plen = prefix.len();
                if i + plen <= bytes.len() && &bytes[i..i + plen] == prefix.as_bytes() {
                    let mut end = i + plen;
                    while end < bytes.len() && is_key_body_byte(bytes[end]) {
                        end += 1;
                    }
                    if end - (i + plen) >= 8 {
                        out.push_str("[REDACTED]");
                        i = end;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_key_body_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}
