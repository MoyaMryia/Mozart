//! 有界历史对话持久化（默认保留最近 20 个会话，自动脱敏凭据，SPEC-14）。

use crate::error::ApiError;
use crate::secrets::redact_secrets_in_text;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SESSION_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMessage {
    pub role: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposals: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status_hints: Vec<String>,
    pub timestamp_unix_ms: u64,
}

impl SessionMessage {
    pub fn to_http_view(&self, index: usize) -> Value {
        let status_summary = (!self.status_hints.is_empty()).then(|| self.status_hints.join("；"));
        serde_json::json!({
            "id": format!("msg_{index}"),
            "role": self.role,
            "text": self.content,
            "content": self.content,
            "status_summary": status_summary,
            "status_hints": self.status_hints,
            "cards": self.cards,
            "proposals": self.proposals,
            "timestamp_unix_ms": self.timestamp_unix_ms,
            "created_at": format_unix_ms_label(self.timestamp_unix_ms),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub title: String,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub messages: Vec<SessionMessage>,
}

impl SessionRecord {
    pub fn to_http_view(&self) -> Value {
        let messages: Vec<Value> = self
            .messages
            .iter()
            .enumerate()
            .map(|(idx, m)| m.to_http_view(idx))
            .collect();
        serde_json::json!({
            "id": self.id,
            "session_id": self.id,
            "title": self.title,
            "created_unix_ms": self.created_unix_ms,
            "updated_unix_ms": self.updated_unix_ms,
            "updated_at": format_unix_ms_label(self.updated_unix_ms),
            "messages": messages,
        })
    }
}

/// 面向 `GET /api/v1/finder/sessions` 的轻量摘要（不含消息全文）。
#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub message_count: usize,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
    pub updated_at: String,
}

/// 将 Unix 毫秒时间戳格式化为 RFC 3339 UTC 字符串（`YYYY-MM-DDTHH:MM:SSZ`）。
pub fn format_unix_ms_label(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant civil_from_days 算法（无闰秒，精确覆盖公历全部闰年）。
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
    max_sessions: usize,
}

impl SessionStore {
    pub fn new(dir: PathBuf, max_sessions: usize) -> Self {
        Self {
            dir,
            max_sessions: max_sessions.max(1),
        }
    }

    pub fn new_session_id() -> String {
        let ms = now_unix_ms();
        let seq = SESSION_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("sess_{ms}_{seq}")
    }

    pub fn list_summaries(&self) -> Result<Vec<SessionSummary>, ApiError> {
        let mut records = self.load_all_records()?;
        records.sort_by(|a, b| b.updated_unix_ms.cmp(&a.updated_unix_ms));
        Ok(records
            .into_iter()
            .map(|r| SessionSummary {
                session_id: r.id.clone(),
                id: r.id,
                title: r.title,
                message_count: r.messages.len(),
                created_unix_ms: r.created_unix_ms,
                updated_unix_ms: r.updated_unix_ms,
                updated_at: format_unix_ms_label(r.updated_unix_ms),
            })
            .collect())
    }

    pub fn get(&self, id: &str) -> Result<SessionRecord, ApiError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ApiError::not_found(format!("session '{id}' not found")));
            }
            Err(e) => {
                return Err(ApiError::internal(format!("failed to stat session: {e}")));
            }
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(ApiError::forbidden("invalid session file"));
            }
            Ok(_) => {}
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| ApiError::internal(format!("failed to read session: {e}")))?;
        serde_json::from_str(&raw)
            .map_err(|e| ApiError::internal(format!("corrupt session file: {e}")))
    }

    pub fn save(&self, mut record: SessionRecord, secrets: &[String]) -> Result<SessionRecord, ApiError> {
        validate_session_id(&record.id)?;
        fs::create_dir_all(&self.dir)
            .map_err(|e| ApiError::internal(format!("failed to create sessions directory: {e}")))?;

        sanitize_record(&mut record, secrets);

        let path = self.session_path(&record.id);
        write_json_atomic_0600(&path, &record)?;
        self.prune_excess()?;
        Ok(record)
    }

    pub fn delete(&self, id: &str) -> Result<(), ApiError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ApiError::not_found(format!("session '{id}' not found")));
            }
            Err(e) => {
                return Err(ApiError::internal(format!("failed to stat session: {e}")));
            }
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(ApiError::forbidden("invalid session file"));
            }
            Ok(_) => {}
        }
        fs::remove_file(&path)
            .map_err(|e| ApiError::internal(format!("failed to delete session: {e}")))
    }

    fn session_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn load_all_records(&self) -> Result<Vec<SessionRecord>, ApiError> {
        let read_dir = match fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(ApiError::internal(format!(
                    "failed to list sessions directory: {e}"
                )));
            }
        };
        let mut records = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
                continue;
            };
            if ext != "json" {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(record) = serde_json::from_str::<SessionRecord>(&raw) {
                    records.push(record);
                }
            }
        }
        Ok(records)
    }

    fn prune_excess(&self) -> Result<(), ApiError> {
        let mut records = self.load_all_records()?;
        if records.len() <= self.max_sessions {
            return Ok(());
        }
        records.sort_by(|a, b| b.updated_unix_ms.cmp(&a.updated_unix_ms));
        for stale in records.into_iter().skip(self.max_sessions) {
            let _ = fs::remove_file(self.session_path(&stale.id));
        }
        Ok(())
    }
}

pub fn validate_session_id(id: &str) -> Result<(), ApiError> {
    let bytes = id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(ApiError::invalid("invalid session_id"));
    }
    Ok(())
}

pub fn make_session_title(first_user_msg: &str) -> String {
    let trimmed = first_user_msg.trim();
    let chars: Vec<char> = trimmed.chars().take(36).collect();
    if trimmed.chars().count() > 36 {
        format!("{}…", chars.into_iter().collect::<String>())
    } else if chars.is_empty() {
        "新对话".to_string()
    } else {
        chars.into_iter().collect()
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sanitize_record(record: &mut SessionRecord, secrets: &[String]) {
    record.title = redact_secrets_in_text(&record.title, secrets);
    for msg in &mut record.messages {
        msg.content = redact_secrets_in_text(&msg.content, secrets);
        for hint in &mut msg.status_hints {
            *hint = redact_secrets_in_text(hint, secrets);
        }
        for card in &mut msg.cards {
            redact_json_value(card, secrets);
        }
        for proposal in &mut msg.proposals {
            redact_json_value(proposal, secrets);
        }
    }
}

fn redact_json_value(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(s) => *s = redact_secrets_in_text(s, secrets),
        Value::Array(items) => {
            for item in items {
                redact_json_value(item, secrets);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                redact_json_value(v, secrets);
            }
        }
        _ => {}
    }
}

fn write_json_atomic_0600(path: &Path, record: &SessionRecord) -> Result<(), ApiError> {
    let parent = path
        .parent()
        .ok_or_else(|| ApiError::internal("session path has no parent"))?;
    let payload = serde_json::to_vec_pretty(record)
        .map_err(|e| ApiError::internal(format!("failed to serialize session: {e}")))?;
    let seq = SESSION_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".sess.{}.{}.tmp", std::process::id(), seq));

    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&payload)?;
        f.sync_all()?;
        fs::set_permissions(&tmp, Permissions::from_mode(0o600))?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(ApiError::internal(format!(
            "failed to save session atomically: {err}"
        )));
    }
    Ok(())
}
