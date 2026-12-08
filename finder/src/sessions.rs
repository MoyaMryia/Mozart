//! 有界历史对话持久化（默认保留最近 20 个会话，自动脱敏凭据，支持增量检查点与并发写串行化，SPEC-14）。

use crate::error::ApiError;
use crate::secrets::redact_secrets_in_text;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
    /// 助手轮次运行态：`"running"` | `"completed"` | `"failed"` | `"cancelled"`（用户消息通常为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 运行中检查点已落盘对应的 SSE 事件序号（终态时清空），供 `/sessions/{id}` 与 `/stream?after=` 无竞态对齐。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_seq: Option<u64>,
    pub timestamp_unix_ms: u64,
}

impl SessionMessage {
    pub fn to_http_view(&self, index: usize) -> Value {
        let status_summary = (!self.status_hints.is_empty()).then(|| self.status_hints.join("；"));
        json!({
            "id": format!("msg_{index}"),
            "role": self.role,
            "text": self.content,
            "content": self.content,
            "status": self.status,
            "error": self.error,
            "status_summary": status_summary,
            "status_hints": self.status_hints,
            "cards": self.cards,
            "proposals": self.proposals,
            "timestamp_unix_ms": self.timestamp_unix_ms,
            "created_at": format_unix_ms_label(self.timestamp_unix_ms),
        })
    }
}

/// 内存中活跃运行的叠加视图（与落盘会话合并输出到 HTTP 接口）。
#[derive(Debug, Clone, Default)]
pub struct SessionRunView {
    pub running: bool,
    pub active_run_id: Option<String>,
    pub last_event_seq: u64,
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
        self.to_http_view_with_run(&SessionRunView::default())
    }

    pub fn to_http_view_with_run(&self, run: &SessionRunView) -> Value {
        let messages: Vec<Value> = self
            .messages
            .iter()
            .enumerate()
            .map(|(idx, m)| m.to_http_view(idx))
            .collect();
        let last_event_seq = if run.running {
            self.running_checkpoint_seq().unwrap_or(0)
        } else {
            run.last_event_seq
        };
        json!({
            "id": self.id,
            "session_id": self.id,
            "title": self.title,
            "created_unix_ms": self.created_unix_ms,
            "updated_unix_ms": self.updated_unix_ms,
            "updated_at": format_unix_ms_label(self.updated_unix_ms),
            "running": run.running,
            "active_run_id": run.active_run_id,
            "last_event_seq": last_event_seq,
            "messages": messages,
        })
    }

    pub fn running_checkpoint_seq(&self) -> Option<u64> {
        self.messages
            .last()
            .filter(|m| m.role == "assistant" && m.status.as_deref() == Some("running"))
            .and_then(|m| m.checkpoint_seq)
    }

    pub fn last_run_status(&self) -> Option<String> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.status.clone())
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
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_run_id: Option<String>,
    pub last_event_seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run_status: Option<String>,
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
    io_lock: Arc<Mutex<()>>,
}

impl SessionStore {
    pub fn new(dir: PathBuf, max_sessions: usize) -> Self {
        Self {
            dir,
            max_sessions: max_sessions.max(1),
            io_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn new_session_id() -> String {
        let ms = now_unix_ms();
        let seq = SESSION_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("sess_{ms}_{seq}")
    }

    pub fn list_summaries(&self) -> Result<Vec<SessionSummary>, ApiError> {
        self.list_summaries_with_runs(|_| SessionRunView::default())
    }

    pub fn list_summaries_with_runs(
        &self,
        lookup: impl Fn(&str) -> SessionRunView,
    ) -> Result<Vec<SessionSummary>, ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut records = self.load_all_records_unlocked()?;
        records.sort_by(|a, b| b.updated_unix_ms.cmp(&a.updated_unix_ms));
        Ok(records
            .into_iter()
            .map(|r| {
                let run = lookup(&r.id);
                let last_run_status = if run.running {
                    Some("running".to_string())
                } else {
                    r.last_run_status()
                };
                let last_event_seq = if run.running {
                    r.running_checkpoint_seq().unwrap_or(0)
                } else {
                    run.last_event_seq
                };
                SessionSummary {
                    session_id: r.id.clone(),
                    id: r.id,
                    title: r.title,
                    message_count: r.messages.len(),
                    created_unix_ms: r.created_unix_ms,
                    updated_unix_ms: r.updated_unix_ms,
                    updated_at: format_unix_ms_label(r.updated_unix_ms),
                    running: run.running,
                    active_run_id: run.active_run_id,
                    last_event_seq,
                    last_run_status,
                }
            })
            .collect())
    }

    pub fn get(&self, id: &str) -> Result<SessionRecord, ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.get_unlocked(id)
    }

    pub fn save(
        &self,
        record: SessionRecord,
        secrets: &[String],
    ) -> Result<SessionRecord, ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.save_unlocked(record, secrets)
    }

    pub fn delete(&self, id: &str) -> Result<(), ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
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

    /// 原子更新或插入末尾 `status == "running"` 的助手消息检查点（保留并发更新过的卡片/提案状态），
    /// 并同步写入本次检查点对应的精确 `checkpoint_seq`。
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_running_assistant_message(
        &self,
        session_id: &str,
        content: String,
        cards: Vec<Value>,
        proposals: Vec<Value>,
        status_hints: Vec<String>,
        checkpoint_seq: Option<u64>,
        secrets: &[String],
    ) -> Result<SessionRecord, ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut record = self.get_unlocked(session_id)?;
        let now = now_unix_ms();
        upsert_assistant_locked(
            &mut record,
            content,
            cards,
            proposals,
            status_hints,
            "running",
            None,
            checkpoint_seq,
            now,
        );
        self.save_unlocked(record, secrets)
    }

    /// 终态落盘助手消息（`"completed"` / `"failed"` / `"cancelled"`），绝不遗留无助手记录的悬空用户消息。
    #[allow(clippy::too_many_arguments)]
    pub fn finalize_assistant_message(
        &self,
        session_id: &str,
        content: String,
        cards: Vec<Value>,
        proposals: Vec<Value>,
        status_hints: Vec<String>,
        status: &str,
        error: Option<String>,
        secrets: &[String],
    ) -> Result<SessionRecord, ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut record = self.get_unlocked(session_id)?;
        let now = now_unix_ms();
        upsert_assistant_locked(
            &mut record,
            content,
            cards,
            proposals,
            status_hints,
            status,
            error,
            None,
            now,
        );
        self.save_unlocked(record, secrets)
    }

    /// 将指定提案的新状态（`confirmed` / `rejected`）原子写回会话记录。
    pub fn update_proposal_status(
        &self,
        session_id: &str,
        proposal_id: &str,
        status: &str,
    ) -> Result<bool, ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut record = match self.get_unlocked(session_id) {
            Ok(r) => r,
            Err(err) if err.code == "NotFound" => return Ok(false),
            Err(err) => return Err(err),
        };
        let mut changed = false;
        for msg in &mut record.messages {
            for prop in &mut msg.proposals {
                if prop.get("proposal_id").and_then(Value::as_str) == Some(proposal_id) {
                    if let Some(obj) = prop.as_object_mut() {
                        obj.insert("status".to_string(), json!(status));
                        changed = true;
                    }
                }
            }
        }
        if changed {
            record.updated_unix_ms = now_unix_ms();
            self.save_unlocked(record, &[])?;
        }
        Ok(changed)
    }

    /// 将指定候选卡片的下载/入库状态与 `item_id` 原子写回会话记录。
    pub fn update_candidate_state(
        &self,
        session_id: &str,
        candidate_id: &str,
        state: &str,
        item_id: Option<&str>,
    ) -> Result<bool, ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut record = match self.get_unlocked(session_id) {
            Ok(r) => r,
            Err(err) if err.code == "NotFound" => return Ok(false),
            Err(err) => return Err(err),
        };
        let mut changed = false;
        for msg in &mut record.messages {
            for card in &mut msg.cards {
                if card.get("candidate_id").and_then(Value::as_str) == Some(candidate_id) {
                    if let Some(obj) = card.as_object_mut() {
                        obj.insert("download_state".to_string(), json!(state));
                        obj.insert("state".to_string(), json!(state));
                        if let Some(iid) = item_id {
                            obj.insert("item_id".to_string(), json!(iid));
                        }
                        changed = true;
                    }
                }
            }
        }
        if changed {
            record.updated_unix_ms = now_unix_ms();
            self.save_unlocked(record, &[])?;
        }
        Ok(changed)
    }

    /// 向会话追加一条可见事件备注（使用 `role: "user"` 以保持前端消息角色契约兼容）。
    pub fn append_system_note(
        &self,
        session_id: &str,
        note: String,
        secrets: &[String],
    ) -> Result<SessionRecord, ApiError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut record = self.get_unlocked(session_id)?;
        let now = now_unix_ms();
        record.messages.push(SessionMessage {
            role: "user".to_string(),
            content: note,
            cards: Vec::new(),
            proposals: Vec::new(),
            status_hints: Vec::new(),
            status: Some("system_note".to_string()),
            error: None,
            checkpoint_seq: None,
            timestamp_unix_ms: now,
        });
        record.updated_unix_ms = now;
        self.save_unlocked(record, secrets)
    }

    fn get_unlocked(&self, id: &str) -> Result<SessionRecord, ApiError> {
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

    fn save_unlocked(
        &self,
        mut record: SessionRecord,
        secrets: &[String],
    ) -> Result<SessionRecord, ApiError> {
        validate_session_id(&record.id)?;
        fs::create_dir_all(&self.dir)
            .map_err(|e| ApiError::internal(format!("failed to create sessions directory: {e}")))?;

        sanitize_record(&mut record, secrets);

        let path = self.session_path(&record.id);
        write_json_atomic_0600(&path, &record)?;
        self.prune_excess_unlocked()?;
        Ok(record)
    }

    fn session_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn load_all_records_unlocked(&self) -> Result<Vec<SessionRecord>, ApiError> {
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
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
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

    fn prune_excess_unlocked(&self) -> Result<(), ApiError> {
        let mut records = self.load_all_records_unlocked()?;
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

#[allow(clippy::too_many_arguments)]
fn upsert_assistant_locked(
    record: &mut SessionRecord,
    content: String,
    mut cards: Vec<Value>,
    mut proposals: Vec<Value>,
    status_hints: Vec<String>,
    status: &str,
    error: Option<String>,
    checkpoint_seq: Option<u64>,
    now: u64,
) {
    let replace_tail = record
        .messages
        .last()
        .is_some_and(|m| m.role == "assistant" && m.status.as_deref() == Some("running"));

    if replace_tail {
        if let Some(prev) = record.messages.last() {
            preserve_persisted_interactive_states(prev, &mut cards, &mut proposals);
        }
        if let Some(tail) = record.messages.last_mut() {
            tail.content = content;
            tail.cards = cards;
            tail.proposals = proposals;
            tail.status_hints = status_hints;
            tail.status = Some(status.to_string());
            tail.error = error;
            tail.checkpoint_seq = checkpoint_seq;
            tail.timestamp_unix_ms = now;
        }
    } else {
        record.messages.push(SessionMessage {
            role: "assistant".to_string(),
            content,
            cards,
            proposals,
            status_hints,
            status: Some(status.to_string()),
            error,
            checkpoint_seq,
            timestamp_unix_ms: now,
        });
    }
    record.updated_unix_ms = now;
}

/// 防止检查点回写把用户并发确认/拒绝的提案状态或已启动下载的卡片状态覆盖回初始态。
fn preserve_persisted_interactive_states(
    prev: &SessionMessage,
    cards: &mut [Value],
    proposals: &mut [Value],
) {
    let mut prop_states: HashMap<&str, &str> = HashMap::new();
    for p in &prev.proposals {
        if let (Some(pid), Some(st)) = (
            p.get("proposal_id").and_then(Value::as_str),
            p.get("status").and_then(Value::as_str),
        ) {
            if st != "pending" {
                prop_states.insert(pid, st);
            }
        }
    }
    for p in proposals.iter_mut() {
        if let Some(pid) = p.get("proposal_id").and_then(Value::as_str) {
            if let Some(&saved_st) = prop_states.get(pid) {
                if let Some(obj) = p.as_object_mut() {
                    obj.insert("status".to_string(), json!(saved_st));
                }
            }
        }
    }

    let mut card_states: HashMap<&str, (Option<Value>, Option<Value>, Option<Value>)> =
        HashMap::new();
    for c in &prev.cards {
        if let Some(cid) = c.get("candidate_id").and_then(Value::as_str) {
            let dl_st = c.get("download_state").cloned();
            let st = c.get("state").cloned();
            let item_id = c.get("item_id").cloned();
            if dl_st.is_some() || st.is_some() || item_id.is_some() {
                card_states.insert(cid, (dl_st, st, item_id));
            }
        }
    }
    for c in cards.iter_mut() {
        if let Some(cid) = c.get("candidate_id").and_then(Value::as_str) {
            if let Some((dl_st, st, item_id)) = card_states.get(cid) {
                if let Some(obj) = c.as_object_mut() {
                    if let Some(v) = dl_st {
                        obj.insert("download_state".to_string(), v.clone());
                    }
                    if let Some(v) = st {
                        obj.insert("state".to_string(), v.clone());
                    }
                    if let Some(v) = item_id {
                        obj.insert("item_id".to_string(), v.clone());
                    }
                }
            }
        }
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
        if let Some(ref mut err) = msg.error {
            *err = redact_secrets_in_text(err, secrets);
        }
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
