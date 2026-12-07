//! 受管原料工作区（`~/mozart-assets/finder/staging/`，SPEC-14）。
//!
//! 负责：
//! - 单并发可取消流式下载（实时进度、单文件与工作区总配额、磁盘余量 `statvfs` 校验）；
//! - 路径严格锁死在 `staging_dir` 内（拒绝 `..` 与符号链接）；
//! - 防炸弹只读 `.zip` 列树与按内部路径选择性提取；
//! - 复用 `tools/model/import_model.py --check-only` 执行 `.pth` 兼容性预检；
//! - 头像真实文件头魔数校验（仅 PNG/JPEG/WEBP <= 2 MiB，明确拒收 SVG）；
//! - 标准化待安装条目 `items/<item_id>/` 与原子 `manifest.json` 读写。

use crate::error::ApiError;
use crate::net::{NetError, SafeHttpClient};
use crate::secrets::SecretsStore;
use crate::sessions::{format_unix_ms_label, now_unix_ms};
use crate::skills::DomainPolicy;
use futures_util::StreamExt;
use mozart_core::config::{
    MODEL_IMPORT_MAX_EXTRACT_BYTES_DEFAULT, MODEL_IMPORT_MAX_UPLOAD_BYTES_DEFAULT,
    MODEL_IMPORT_MIN_FREE_DISK_BYTES_DEFAULT,
};
use mozart_core::ctl::MODEL_IMPORT_PREFLIGHT_TIMEOUT_MS;
use mozart_core::model_meta::{
    validate_model_id, ModelMetaInput, VoiceHint, MODEL_AVATAR_MAX_BYTES, MODEL_AVATAR_MIME_JPEG,
    MODEL_AVATAR_MIME_PNG, MODEL_AVATAR_MIME_WEBP, MODEL_DISPLAY_NAME_MAX_CHARS, MODEL_ID_MAX_LEN,
    MODEL_NOTE_MAX_CHARS, MODEL_SOURCE_MAX_CHARS, MODEL_TAGS_MAX_COUNT, MODEL_TAG_MAX_CHARS,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

pub const MAX_EXTRACT_FILES: usize = 256;
pub const VALID_FILE_CHAIN_TIERS: &[&str] = &["compact", "balanced", "large", "max"];

const DOWNLOADS_SUBDIR: &str = "downloads";
const ITEMS_SUBDIR: &str = "items";
const TMP_SUBDIR: &str = ".tmp";
const MANIFEST_FILE: &str = "manifest.json";
const MAX_INSPECT_DIR_ENTRIES: usize = 256;

static WORKSPACE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    pub staging_dir: PathBuf,
    pub max_staging_bytes: u64,
    pub max_upload_bytes: u64,
    pub max_extract_bytes: u64,
    pub min_free_disk_bytes: u64,
    pub python_bin: PathBuf,
    pub tools_dir: PathBuf,
}

impl WorkspaceConfig {
    pub fn with_defaults(staging_dir: PathBuf, max_staging_bytes: u64) -> Self {
        Self {
            staging_dir,
            max_staging_bytes,
            max_upload_bytes: MODEL_IMPORT_MAX_UPLOAD_BYTES_DEFAULT,
            max_extract_bytes: MODEL_IMPORT_MAX_EXTRACT_BYTES_DEFAULT,
            min_free_disk_bytes: MODEL_IMPORT_MIN_FREE_DISK_BYTES_DEFAULT,
            python_bin: PathBuf::from("python3"),
            tools_dir: PathBuf::from("tools/model"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DownloadProgress {
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_file: Option<String>,
    pub bytes_downloaded: u64,
    pub downloaded_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub downloaded_files: Vec<String>,
    pub files_done: usize,
    pub files_total: usize,
}

struct ActiveDownloadSlot {
    download_id: String,
    progress: DownloadProgress,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
}

/// 单并发下载生命周期守卫：离开作用域自动释放活跃占位，并保留终态快照供前端轮询错误或完成态。
pub struct DownloadGuard {
    slot: Arc<Mutex<Option<ActiveDownloadSlot>>>,
    last: Arc<Mutex<Option<DownloadProgress>>>,
    download_id: String,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    finished: AtomicBool,
}

impl DownloadGuard {
    pub fn download_id(&self) -> &str {
        &self.download_id
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Acquire)
    }

    pub fn set_stage(&self, stage: &str) {
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.as_mut() {
            active.progress.stage = Some(stage.to_string());
        }
    }

    pub fn set_item_id(&self, item_id: String) {
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.as_mut() {
            active.progress.item_id = Some(item_id);
        }
    }

    pub fn files_done(&self) -> usize {
        self.slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|a| a.progress.files_done)
            .unwrap_or(0)
    }

    pub fn set_files_done(&self, files_done: usize) {
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.as_mut() {
            active.progress.files_done = files_done;
        }
    }

    pub fn update_file(&self, file_name: &str, total_bytes: Option<u64>, files_done: usize) {
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.as_mut() {
            active.progress.current_file = Some(file_name.to_string());
            active.progress.bytes_downloaded = 0;
            active.progress.downloaded_bytes = 0;
            active.progress.total_bytes = total_bytes;
            active.progress.percent = total_bytes.map(|_| 0);
            active.progress.files_done = files_done;
        }
    }

    pub fn update_bytes(&self, bytes_downloaded: u64, total_bytes: Option<u64>) {
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.as_mut() {
            active.progress.bytes_downloaded = bytes_downloaded;
            active.progress.downloaded_bytes = bytes_downloaded;
            active.progress.total_bytes = total_bytes;
            active.progress.percent = total_bytes.and_then(|tot| {
                (tot > 0).then(|| ((bytes_downloaded.saturating_mul(100)) / tot).min(100) as u8)
            });
        }
    }

    pub fn finish_success(&self, item_id: Option<String>, stage: &str) {
        self.finished.store(true, Ordering::Release);
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut active) = guard.take() {
            active.progress.active = false;
            active.progress.item_id = item_id;
            active.progress.stage = Some(stage.to_string());
            active.progress.percent = Some(100);
            active.progress.error = None;
            *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(active.progress);
        }
    }

    /// 原始文件下载完成后直接交还给上层 Agent 核验、补头像与整理（不重复提前入库）。
    pub fn finish_downloaded(&self, downloaded_files: Vec<String>) {
        self.finished.store(true, Ordering::Release);
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut active) = guard.take() {
            active.progress.active = false;
            active.progress.item_id = None;
            active.progress.stage = Some("downloaded".to_string());
            active.progress.percent = Some(100);
            active.progress.error = None;
            active.progress.downloaded_files = downloaded_files;
            *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(active.progress);
        }
    }

    pub fn finish_error(&self, message: impl Into<String>) {
        self.finished.store(true, Ordering::Release);
        let msg = message.into();
        let stage = if self.is_cancelled() {
            "cancelled"
        } else {
            "failed"
        };
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut active) = guard.take() {
            active.progress.active = false;
            active.progress.stage = Some(stage.to_string());
            active.progress.error = Some(msg);
            *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(active.progress);
        }
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        let mut guard = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if guard
            .as_ref()
            .is_some_and(|a| a.download_id == self.download_id)
        {
            if let Some(mut active) = guard.take() {
                if !self.finished.load(Ordering::Acquire) {
                    active.progress.active = false;
                    active.progress.stage = Some(if self.is_cancelled() {
                        "cancelled".to_string()
                    } else {
                        "finished".to_string()
                    });
                    *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(active.progress);
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchTarget {
    pub url: String,
    pub filename: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchedFile {
    pub rel_path: String,
    pub bytes: u64,
    pub sha256: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreflightResult {
    /// `"ok"` | `"failed"` | `"toolchain_unavailable"`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatible: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emb_channels: Option<u32>,
    #[serde(default)]
    pub has_index: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestFileEntry {
    pub name: String,
    pub kind: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagingManifest {
    pub item_id: String,
    pub model_id: String,
    pub display_name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_hint: Option<VoiceHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    pub pth_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_mime: Option<String>,
    pub files: Vec<ManifestFileEntry>,
    pub total_bytes: u64,
    pub preflight: PreflightResult,
    #[serde(default)]
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_model_id: Option<String>,
    pub created_unix_ms: u64,
}

impl StagingManifest {
    pub fn has_avatar(&self) -> bool {
        self.avatar_file.is_some()
    }

    pub fn avatar_sha256(&self) -> Option<&str> {
        self.files
            .iter()
            .find(|f| f.kind == "avatar")
            .map(|f| f.sha256.as_str())
    }

    pub fn preflight_state_str(&self) -> &'static str {
        match self.preflight.status.as_str() {
            "ok" => "ok",
            "failed" => "incompatible",
            "pending" => "pending",
            _ => "unknown",
        }
    }

    /// 面向 HTTP `/api/v1/finder/staging` 的前端兼容条目视图。
    pub fn to_http_view(&self) -> serde_json::Value {
        serde_json::json!({
            "item_id": self.item_id,
            "model_id": self.model_id,
            "display_name": self.display_name,
            "tags": self.tags,
            "note": self.note,
            "voice_hint": self.voice_hint,
            "source": self.source,
            "source_id": self.source_id,
            "repo_id": self.repo_id,
            "page_url": self.page_url,
            "license": self.license,
            "pth_file": self.pth_file,
            "index_file": self.index_file,
            "avatar_file": self.avatar_file,
            "avatar_mime": self.avatar_mime,
            "has_avatar": self.has_avatar(),
            "avatar_version": self.avatar_sha256(),
            "files": self.files,
            "total_bytes": self.total_bytes,
            "preflight": self.preflight_state_str(),
            "preflight_ok": self.preflight.compatible,
            "preflight_note": self.preflight.detail,
            "preflight_detail": self.preflight,
            "installed": self.installed,
            "installed_model_id": self.installed_model_id,
            "created_unix_ms": self.created_unix_ms,
            "downloaded_at": format_unix_ms_label(self.created_unix_ms),
        })
    }

    pub fn to_meta_input(&self) -> ModelMetaInput {
        let source_text = self.source.clone().or_else(|| {
            let mut parts = Vec::new();
            if let Some(sid) = &self.source_id {
                parts.push(sid.clone());
            }
            if let Some(repo) = &self.repo_id {
                parts.push(repo.clone());
            }
            if let Some(lic) = &self.license {
                parts.push(format!("({lic})"));
            }
            if parts.is_empty() {
                self.page_url.clone()
            } else {
                Some(parts.join(" "))
            }
        });
        let source_clamped = source_text.map(|s| s.chars().take(MODEL_SOURCE_MAX_CHARS).collect());
        let clamped_tags = clamp_and_dedup_tags(&self.tags);
        ModelMetaInput {
            display_name: Some(
                self.display_name
                    .chars()
                    .take(MODEL_DISPLAY_NAME_MAX_CHARS)
                    .collect(),
            ),
            tags: if clamped_tags.is_empty() {
                None
            } else {
                Some(clamped_tags)
            },
            note: self
                .note
                .as_ref()
                .map(|n| n.chars().take(MODEL_NOTE_MAX_CHARS).collect()),
            voice_hint: self.voice_hint.map(Some),
            source: source_clamped,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StagingDirEntry {
    pub rel_path: String,
    pub is_dir: bool,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ZipEntrySummary {
    pub path: String,
    pub is_dir: bool,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
    pub suspicious: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InspectResult {
    Directory {
        path: String,
        entries: Vec<StagingDirEntry>,
        truncated: bool,
    },
    Zip {
        path: String,
        entries: Vec<ZipEntrySummary>,
        total_files: usize,
        total_uncompressed_bytes: u64,
        bomb_risk: bool,
        warnings: Vec<String>,
    },
    Pth {
        path: String,
        bytes: u64,
        preflight: PreflightResult,
    },
    Image {
        path: String,
        bytes: u64,
        valid: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Index {
        path: String,
        bytes: u64,
        oversized_warning: bool,
    },
    Other {
        path: String,
        bytes: u64,
    },
}

#[derive(Debug, Clone, Default)]
pub struct CurateRequest {
    pub source_path: String,
    pub zip_pth_entry: Option<String>,
    pub index_path: Option<String>,
    pub zip_index_entry: Option<String>,
    pub avatar_path: Option<String>,
    pub zip_avatar_entry: Option<String>,
    pub model_id: Option<String>,
    pub display_name: Option<String>,
    pub tags: Vec<String>,
    pub note: Option<String>,
    pub voice_hint: Option<VoiceHint>,
    pub source: Option<String>,
    pub source_id: Option<String>,
    pub repo_id: Option<String>,
    pub page_url: Option<String>,
    pub license: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StagingOverview {
    pub items: Vec<StagingManifest>,
    pub raw_files: Vec<StagingDirEntry>,
    pub used_bytes: u64,
    pub max_staging_bytes: u64,
    pub free_disk_bytes: Option<u64>,
    pub active_download: DownloadProgress,
}

#[derive(Debug, Clone)]
pub struct ItemAbsolutePaths {
    pub pth_path: PathBuf,
    pub index_path: Option<PathBuf>,
    pub avatar_path: Option<PathBuf>,
}

pub struct Workspace {
    cfg: WorkspaceConfig,
    active_download: Arc<Mutex<Option<ActiveDownloadSlot>>>,
    last_download: Arc<Mutex<Option<DownloadProgress>>>,
    downloads_frozen: AtomicBool,
}

impl Workspace {
    pub fn new(cfg: WorkspaceConfig) -> Self {
        Self {
            cfg,
            active_download: Arc::new(Mutex::new(None)),
            last_download: Arc::new(Mutex::new(None)),
            downloads_frozen: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> &WorkspaceConfig {
        &self.cfg
    }

    pub fn set_downloads_frozen(&self, frozen: bool) {
        self.downloads_frozen.store(frozen, Ordering::Release);
    }

    pub fn is_downloads_frozen(&self) -> bool {
        self.downloads_frozen.load(Ordering::Acquire)
    }

    pub fn is_download_active(&self) -> bool {
        self.active_download
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// 返回当前活跃下载进度，或空闲时的最近一次终态快照（含 `item_id` 或 `error`，且 `active: false`）。
    pub fn download_status(&self) -> Option<DownloadProgress> {
        if let Some(active) = self
            .active_download
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            return Some(active.progress.clone());
        }
        self.last_download
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn active_download_progress(&self) -> DownloadProgress {
        self.download_status().unwrap_or_default()
    }

    pub fn try_begin_download(
        &self,
        label: Option<String>,
        candidate_id: Option<String>,
        files_total: usize,
    ) -> Result<DownloadGuard, ApiError> {
        if self.downloads_frozen.load(Ordering::Acquire) {
            return Err(ApiError::busy(
                "downloads are paused while a model installation is in progress",
            ));
        }
        let mut guard = self
            .active_download
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard.is_some() {
            return Err(ApiError::busy(
                "another download is already in progress; cancel it or wait for completion",
            ));
        }
        let seq = WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let download_id = format!("dl_{}_{}", now_unix_ms(), seq);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(Notify::new());
        *self.last_download.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *guard = Some(ActiveDownloadSlot {
            download_id: download_id.clone(),
            progress: DownloadProgress {
                active: true,
                download_id: Some(download_id.clone()),
                candidate_id,
                item_id: None,
                title: label.clone(),
                label,
                current_file: None,
                bytes_downloaded: 0,
                downloaded_bytes: 0,
                total_bytes: None,
                percent: None,
                stage: Some("downloading".to_string()),
                error: None,
                downloaded_files: Vec::new(),
                files_done: 0,
                files_total,
            },
            cancel_flag: cancel_flag.clone(),
            cancel_notify: cancel_notify.clone(),
        });
        Ok(DownloadGuard {
            slot: self.active_download.clone(),
            last: self.last_download.clone(),
            download_id,
            cancel_flag,
            cancel_notify,
            finished: AtomicBool::new(false),
        })
    }

    pub fn cancel_active_download(&self) -> (bool, Option<String>) {
        let guard = self
            .active_download
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.as_ref() {
            active.cancel_flag.store(true, Ordering::Release);
            active.cancel_notify.notify_waiters();
            (true, Some(active.download_id.clone()))
        } else {
            (false, None)
        }
    }

    pub fn ensure_layout(&self) -> Result<(), ApiError> {
        for sub in [
            self.cfg.staging_dir.clone(),
            self.cfg.staging_dir.join(DOWNLOADS_SUBDIR),
            self.cfg.staging_dir.join(ITEMS_SUBDIR),
            self.cfg.staging_dir.join(TMP_SUBDIR),
        ] {
            fs::create_dir_all(&sub)
                .map_err(|e| ApiError::internal(format!("failed to prepare staging dir: {e}")))?;
        }
        Ok(())
    }

    pub fn used_bytes(&self) -> u64 {
        dir_size_bytes(&self.cfg.staging_dir.join(DOWNLOADS_SUBDIR))
            .saturating_add(dir_size_bytes(&self.cfg.staging_dir.join(ITEMS_SUBDIR)))
    }

    pub fn free_disk_bytes(&self) -> Option<u64> {
        available_disk_bytes(&self.cfg.staging_dir).ok()
    }

    pub fn check_disk_and_quota(&self, additional_bytes: u64) -> Result<u64, ApiError> {
        self.ensure_layout()?;
        let free = available_disk_bytes(&self.cfg.staging_dir).map_err(|e| {
            ApiError::internal(format!("failed to check free disk space: {e}"))
        })?;
        if free < self.cfg.min_free_disk_bytes {
            return Err(ApiError::not_ready(format!(
                "insufficient free disk space: {} MiB available, {} MiB required",
                free / (1024 * 1024),
                self.cfg.min_free_disk_bytes / (1024 * 1024),
            )));
        }
        let used = self.used_bytes();
        if used.saturating_add(additional_bytes) > self.cfg.max_staging_bytes {
            return Err(ApiError::code(
                "PayloadTooLarge",
                format!(
                    "staging workspace quota exceeded (limit {} MiB)",
                    self.cfg.max_staging_bytes / (1024 * 1024)
                ),
            ));
        }
        Ok(used)
    }

    /// 流式下载一组白名单文件到 `staging_dir/downloads/[subdir/]`。
    pub async fn fetch_files(
        &self,
        http: &SafeHttpClient,
        policy: &DomainPolicy,
        secrets: &SecretsStore,
        targets: &[FetchTarget],
        subdir: Option<&str>,
        existing_guard: Option<&DownloadGuard>,
    ) -> Result<Vec<FetchedFile>, ApiError> {
        if targets.is_empty() {
            return Err(ApiError::invalid("at least one download URL is required"));
        }
        if targets.len() > 8 {
            return Err(ApiError::invalid("at most 8 files may be fetched per call"));
        }

        let owned_guard;
        let dl_guard = match existing_guard {
            Some(g) => g,
            None => {
                owned_guard = self.try_begin_download(None, None, targets.len())?;
                &owned_guard
            }
        };

        let mut used = self.check_disk_and_quota(0)?;
        let dest_dir = match subdir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sub) => {
                let rel = format!("{DOWNLOADS_SUBDIR}/{sub}");
                let resolved = resolve_within_staging(&self.cfg.staging_dir, &rel, false)?;
                fs::create_dir_all(&resolved)
                    .map_err(|e| ApiError::internal(format!("create download subdir: {e}")))?;
                resolved
            }
            None => self.cfg.staging_dir.join(DOWNLOADS_SUBDIR),
        };

        let base_done = dl_guard.files_done();
        let mut results = Vec::with_capacity(targets.len());

        for (idx, target) in targets.iter().enumerate() {
            if dl_guard.is_cancelled() {
                return Err(ApiError::code("Rejected", "download cancelled by user"));
            }

            let file_name = derive_safe_filename(&target.url, target.filename.as_deref())?;
            let file_kind = classify_allowed_download_extension(&file_name)?;
            let per_file_cap = match file_kind {
                AllowedFileKind::Image => MODEL_AVATAR_MAX_BYTES as u64,
                AllowedFileKind::Weight | AllowedFileKind::Index | AllowedFileKind::Archive => {
                    self.cfg.max_upload_bytes
                }
            };

            let stream = http
                .open_download_stream(policy, secrets, &target.url)
                .await
                .map_err(map_net_error)?;

            if let Some(len) = stream.content_length {
                if len > per_file_cap {
                    return Err(ApiError::code(
                        "PayloadTooLarge",
                        format!("remote file '{file_name}' exceeds size limit ({per_file_cap} bytes)"),
                    ));
                }
                if used.saturating_add(len) > self.cfg.max_staging_bytes {
                    return Err(ApiError::code(
                        "PayloadTooLarge",
                        "download would exceed staging workspace quota",
                    ));
                }
            }

            dl_guard.update_file(&file_name, stream.content_length, base_done + idx);

            let tmp_name = format!(
                "fetch_{}_{}.part",
                std::process::id(),
                WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let tmp_path = self.cfg.staging_dir.join(TMP_SUBDIR).join(tmp_name);
            let stream_res = stream_response_to_file(
                stream.response,
                &tmp_path,
                per_file_cap,
                self.cfg.max_staging_bytes.saturating_sub(used),
                stream.content_length,
                dl_guard,
            )
            .await;

            let (written, sha256) = match stream_res {
                Ok(v) => v,
                Err(err) => {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(err);
                }
            };

            // 图片必须校验真实文件头魔数，拒绝伪装扩展名或 SVG。
            if file_kind == AllowedFileKind::Image {
                let bytes = fs::read(&tmp_path).map_err(|e| {
                    let _ = fs::remove_file(&tmp_path);
                    ApiError::internal(format!("read downloaded image: {e}"))
                })?;
                if sniff_allowed_image_magic(&bytes).is_none() {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(ApiError::code(
                        "UnsupportedMediaType",
                        format!("file '{file_name}' is not a valid PNG, JPEG, or WEBP image"),
                    ));
                }
            }

            let dest_path = unique_dest_path(&dest_dir, &file_name);
            fs::rename(&tmp_path, &dest_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                ApiError::internal(format!("finalize downloaded file: {e}"))
            })?;

            used = used.saturating_add(written);
            dl_guard.set_files_done(base_done + idx + 1);
            let rel_path = relative_to_staging(&self.cfg.staging_dir, &dest_path)?;
            results.push(FetchedFile {
                rel_path,
                bytes: written,
                sha256,
                kind: file_kind.as_str().to_string(),
            });
        }

        Ok(results)
    }

    /// 安全检查工作区内相对路径：自动按目录 / `.zip` / `.pth` / 图片 / `.index` 分派。
    pub async fn inspect(&self, raw_rel_path: &str) -> Result<InspectResult, ApiError> {
        self.ensure_layout()?;
        let trimmed = raw_rel_path.trim();
        let target = if trimmed.is_empty() || trimmed == "." {
            self.cfg.staging_dir.clone()
        } else {
            resolve_within_staging(&self.cfg.staging_dir, trimmed, true)?
        };

        // `resolve_within_staging` 已拒绝路径上的全部符号链接并完成规范化校验。
        let meta = fs::metadata(&target)
            .map_err(|_| ApiError::not_found(format!("path '{trimmed}' not found in staging")))?;

        let display_rel = relative_to_staging(&self.cfg.staging_dir, &target)?;

        if meta.is_dir() {
            let (entries, truncated) = list_dir_bounded(&self.cfg.staging_dir, &target)?;
            return Ok(InspectResult::Directory {
                path: display_rel,
                entries,
                truncated,
            });
        }

        let ext = target
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();

        match ext.as_str() {
            "zip" => inspect_zip_readonly(&target, &display_rel, self.cfg.max_extract_bytes),
            "pth" => {
                let preflight = self
                    .run_preflight_check(&target, None, "preflight-check")
                    .await;
                Ok(InspectResult::Pth {
                    path: display_rel,
                    bytes: meta.len(),
                    preflight,
                })
            }
            "svg" => Ok(InspectResult::Image {
                path: display_rel,
                bytes: meta.len(),
                valid: false,
                mime: None,
                sha256: None,
                reason: Some("SVG images are forbidden for security reasons".to_string()),
            }),
            "png" | "jpg" | "jpeg" | "webp" => {
                inspect_image_file(&target, &display_rel, meta.len())
            }
            "index" => Ok(InspectResult::Index {
                path: display_rel,
                bytes: meta.len(),
                oversized_warning: meta.len() > self.cfg.max_upload_bytes,
            }),
            _ => Ok(InspectResult::Other {
                path: display_rel,
                bytes: meta.len(),
            }),
        }
    }

    /// 整理工作区原始件（单个 `.pth` 或 `.zip` 压缩包/合集包）为标准待安装条目 `items/<item_id>/`。
    pub async fn curate(
        &self,
        req: CurateRequest,
        installed_model_ids: &[String],
    ) -> Result<StagingManifest, ApiError> {
        self.ensure_layout()?;
        let source_abs = resolve_within_staging(&self.cfg.staging_dir, &req.source_path, true)?;
        let source_meta = fs::metadata(&source_abs)
            .map_err(|_| ApiError::not_found("source_path not found in staging"))?;
        if !source_meta.is_file() {
            return Err(ApiError::invalid("source_path must be a regular file"));
        }

        let source_ext = source_abs
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();

        // 校验避免重名的已有 model_id 集合（已安装 + 已暂存条目）。
        let mut taken_ids: HashSet<String> = installed_model_ids.iter().cloned().collect();
        for item in self.list_items()? {
            taken_ids.insert(item.model_id);
        }

        let base_stem = req
            .model_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(req.display_name.as_deref())
            .or_else(|| {
                req.zip_pth_entry
                    .as_deref()
                    .and_then(|p| Path::new(p).file_stem().and_then(|s| s.to_str()))
            })
            .or_else(|| source_abs.file_stem().and_then(|s| s.to_str()))
            .unwrap_or("voice-model");
        let model_id = resolve_unique_model_id(base_stem, &taken_ids);
        let display_name = req
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&model_id)
            .chars()
            .take(MODEL_DISPLAY_NAME_MAX_CHARS)
            .collect::<String>();
        let clamped_tags = clamp_and_dedup_tags(&req.tags);
        let clamped_note = req
            .note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(MODEL_NOTE_MAX_CHARS).collect::<String>());
        let clamped_source = req
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(MODEL_SOURCE_MAX_CHARS).collect::<String>());

        let item_id = format!(
            "item_{}_{}",
            now_unix_ms(),
            WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let tmp_dir = self
            .cfg
            .staging_dir
            .join(TMP_SUBDIR)
            .join(format!("curate_{item_id}"));
        fs::create_dir_all(&tmp_dir)
            .map_err(|e| ApiError::internal(format!("create curate temp dir: {e}")))?;

        let curate_result = async {
            let mut extracted_bytes_total: u64 = 0;
            let mut files = Vec::new();
            let pth_file: String;
            let mut index_file: Option<String> = None;
            let mut avatar_file: Option<String> = None;
            let mut avatar_mime: Option<String> = None;

            match source_ext.as_str() {
                "zip" => {
                    let (chosen_pth, chosen_idx, chosen_avatar) = select_zip_members(
                        &source_abs,
                        req.zip_pth_entry.as_deref(),
                        req.zip_index_entry.as_deref(),
                        req.zip_avatar_entry.as_deref(),
                        self.cfg.max_extract_bytes,
                    )?;

                    let pth_dest_name = sanitize_leaf_name(&chosen_pth, "model.pth")?;
                    let (b, sha) = extract_single_zip_member(
                        &source_abs,
                        &chosen_pth,
                        &tmp_dir.join(&pth_dest_name),
                        self.cfg.max_upload_bytes,
                        &mut extracted_bytes_total,
                        self.cfg.max_extract_bytes,
                    )?;
                    pth_file = pth_dest_name.clone();
                    files.push(ManifestFileEntry {
                        name: pth_dest_name,
                        kind: "pth".to_string(),
                        bytes: b,
                        sha256: sha,
                    });

                    if let Some(idx_member) = chosen_idx {
                        let idx_name = sanitize_leaf_name(&idx_member, "model.index")?;
                        let (ib, isha) = extract_single_zip_member(
                            &source_abs,
                            &idx_member,
                            &tmp_dir.join(&idx_name),
                            self.cfg.max_upload_bytes,
                            &mut extracted_bytes_total,
                            self.cfg.max_extract_bytes,
                        )?;
                        index_file = Some(idx_name.clone());
                        files.push(ManifestFileEntry {
                            name: idx_name,
                            kind: "index".to_string(),
                            bytes: ib,
                            sha256: isha,
                        });
                    }

                    if let Some(av_member) = chosen_avatar {
                        let tmp_av = tmp_dir.join(".avatar.extract");
                        let (_ab, _asha) = extract_single_zip_member(
                            &source_abs,
                            &av_member,
                            &tmp_av,
                            MODEL_AVATAR_MAX_BYTES as u64,
                            &mut extracted_bytes_total,
                            self.cfg.max_extract_bytes,
                        )?;
                        let (fname, mime, ab, asha) =
                            finalize_validated_avatar(&tmp_av, &tmp_dir)?;
                        let _ = fs::remove_file(&tmp_av);
                        avatar_file = Some(fname.clone());
                        avatar_mime = Some(mime);
                        files.push(ManifestFileEntry {
                            name: fname,
                            kind: "avatar".to_string(),
                            bytes: ab,
                            sha256: asha,
                        });
                    }
                }
                "pth" => {
                    let pth_name = sanitize_leaf_name(
                        source_abs
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("model.pth"),
                        "model.pth",
                    )?;
                    let (b, sha) = copy_bounded_file(
                        &source_abs,
                        &tmp_dir.join(&pth_name),
                        self.cfg.max_upload_bytes,
                    )?;
                    pth_file = pth_name.clone();
                    files.push(ManifestFileEntry {
                        name: pth_name,
                        kind: "pth".to_string(),
                        bytes: b,
                        sha256: sha,
                    });
                }
                _ => {
                    return Err(ApiError::invalid(
                        "curate source_path must be a .pth or .zip file",
                    ));
                }
            }

            // 显式指定的独立 .index 文件（优先级高于 zip 内自动发现）。
            if let Some(raw_idx) = req.index_path.as_deref().filter(|s| !s.trim().is_empty()) {
                let idx_abs = resolve_within_staging(&self.cfg.staging_dir, raw_idx, true)?;
                let idx_ext = idx_abs
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if idx_ext != "index" {
                    return Err(ApiError::invalid("index_path must have .index extension"));
                }
                if let Some(old_idx) = index_file.take() {
                    let _ = fs::remove_file(tmp_dir.join(&old_idx));
                    files.retain(|f| f.kind != "index");
                }
                let idx_name = sanitize_leaf_name(
                    idx_abs
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("model.index"),
                    "model.index",
                )?;
                let (ib, isha) = copy_bounded_file(
                    &idx_abs,
                    &tmp_dir.join(&idx_name),
                    self.cfg.max_upload_bytes,
                )?;
                index_file = Some(idx_name.clone());
                files.push(ManifestFileEntry {
                    name: idx_name,
                    kind: "index".to_string(),
                    bytes: ib,
                    sha256: isha,
                });
            }

            // 显式指定的独立头像文件（校验魔数并拒收 SVG）。
            if let Some(raw_av) = req.avatar_path.as_deref().filter(|s| !s.trim().is_empty()) {
                let av_abs = resolve_within_staging(&self.cfg.staging_dir, raw_av, true)?;
                if av_abs
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
                {
                    return Err(ApiError::code(
                        "UnsupportedMediaType",
                        "SVG images are forbidden for avatar",
                    ));
                }
                if let Some(old_av) = avatar_file.take() {
                    let _ = fs::remove_file(tmp_dir.join(&old_av));
                    files.retain(|f| f.kind != "avatar");
                }
                let (fname, mime, ab, asha) = finalize_validated_avatar(&av_abs, &tmp_dir)?;
                avatar_file = Some(fname.clone());
                avatar_mime = Some(mime);
                files.push(ManifestFileEntry {
                    name: fname,
                    kind: "avatar".to_string(),
                    bytes: ab,
                    sha256: asha,
                });
            }

            let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
            self.check_disk_and_quota(total_bytes)?;

            let pth_in_tmp = tmp_dir.join(&pth_file);
            let idx_in_tmp = index_file.as_ref().map(|f| tmp_dir.join(f));
            let preflight = self
                .run_preflight_check(&pth_in_tmp, idx_in_tmp.as_deref(), &model_id)
                .await;

            let manifest = StagingManifest {
                item_id: item_id.clone(),
                model_id,
                display_name,
                tags: clamped_tags,
                note: clamped_note,
                voice_hint: req.voice_hint,
                source: clamped_source,
                source_id: req.source_id,
                repo_id: req.repo_id,
                page_url: req.page_url,
                license: req.license,
                pth_file,
                index_file,
                avatar_file,
                avatar_mime,
                files,
                total_bytes,
                preflight,
                installed: false,
                installed_model_id: None,
                created_unix_ms: now_unix_ms(),
            };

            write_manifest_atomic(&tmp_dir.join(MANIFEST_FILE), &manifest)?;
            let final_dir = self.cfg.staging_dir.join(ITEMS_SUBDIR).join(&item_id);
            fs::rename(&tmp_dir, &final_dir)
                .map_err(|e| ApiError::internal(format!("publish curated staging item: {e}")))?;
            Ok(manifest)
        }
        .await;

        if curate_result.is_err() {
            let _ = fs::remove_dir_all(&tmp_dir);
        }
        curate_result
    }

    pub async fn run_preflight_check(
        &self,
        pth_path: &Path,
        index_path: Option<&Path>,
        model_id: &str,
    ) -> PreflightResult {
        let script_path = self.cfg.tools_dir.join("import_model.py");
        if !script_path.is_file() {
            return PreflightResult {
                status: "toolchain_unavailable".to_string(),
                compatible: None,
                sample_rate: None,
                emb_channels: None,
                has_index: index_path.is_some(),
                detail: Some("import_model.py script not found on this host".to_string()),
            };
        }
        if self.cfg.python_bin.components().count() > 1 && !self.cfg.python_bin.is_file() {
            return PreflightResult {
                status: "toolchain_unavailable".to_string(),
                compatible: None,
                sample_rate: None,
                emb_channels: None,
                has_index: index_path.is_some(),
                detail: Some("configured Python interpreter not found on this host".to_string()),
            };
        }

        let mut cmd = tokio::process::Command::new(&self.cfg.python_bin);
        cmd.arg(&script_path)
            .arg("--check-only")
            .arg("--source")
            .arg(pth_path)
            .arg("--model-id")
            .arg(model_id)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(idx) = index_path {
            cmd.arg("--index").arg(idx);
        }

        let output_res = tokio::time::timeout(
            Duration::from_millis(MODEL_IMPORT_PREFLIGHT_TIMEOUT_MS),
            cmd.output(),
        )
        .await;

        let output = match output_res {
            Err(_) => {
                return PreflightResult {
                    status: "failed".to_string(),
                    compatible: Some(false),
                    sample_rate: None,
                    emb_channels: None,
                    has_index: index_path.is_some(),
                    detail: Some("preflight check timed out".to_string()),
                };
            }
            Ok(Err(e)) if e.kind() == io::ErrorKind::NotFound => {
                return PreflightResult {
                    status: "toolchain_unavailable".to_string(),
                    compatible: None,
                    sample_rate: None,
                    emb_channels: None,
                    has_index: index_path.is_some(),
                    detail: Some("Python toolchain is not installed on this host".to_string()),
                };
            }
            Ok(Err(e)) => {
                return PreflightResult {
                    status: "toolchain_unavailable".to_string(),
                    compatible: None,
                    sample_rate: None,
                    emb_channels: None,
                    has_index: index_path.is_some(),
                    detail: Some(format!("failed to invoke preflight helper: {e}")),
                };
            }
            Ok(Ok(out)) => out,
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut done_ev: Option<serde_json::Value> = None;
        let mut err_ev: Option<serde_json::Value> = None;

        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                match val.get("event").and_then(|v| v.as_str()) {
                    Some("done") => done_ev = Some(val),
                    Some("error") => err_ev = Some(val),
                    _ => {}
                }
            }
        }

        if let Some(err) = err_ev {
            let reason = err
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("incompatible checkpoint")
                .to_string();
            return PreflightResult {
                status: "failed".to_string(),
                compatible: Some(false),
                sample_rate: None,
                emb_channels: None,
                has_index: index_path.is_some(),
                detail: Some(reason),
            };
        }

        if output.status.success() {
            if let Some(done) = done_ev {
                return PreflightResult {
                    status: "ok".to_string(),
                    compatible: Some(true),
                    sample_rate: done
                        .get("sample_rate")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as u32),
                    emb_channels: done
                        .get("emb_channels")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as u32),
                    has_index: done
                        .get("has_index")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(index_path.is_some()),
                    detail: Some("RVC v2 F0 preflight passed".to_string()),
                };
            }
        }

        let stderr_tail: String = String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        PreflightResult {
            status: "failed".to_string(),
            compatible: Some(false),
            sample_rate: None,
            emb_channels: None,
            has_index: index_path.is_some(),
            detail: Some(if stderr_tail.is_empty() {
                format!("preflight exited with {}", output.status)
            } else {
                stderr_tail
            }),
        }
    }

    pub fn list_items(&self) -> Result<Vec<StagingManifest>, ApiError> {
        let items_root = self.cfg.staging_dir.join(ITEMS_SUBDIR);
        let read_dir = match fs::read_dir(&items_root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(ApiError::internal(format!("list staging items: {e}")));
            }
        };
        let mut items = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let manifest_path = path.join(MANIFEST_FILE);
            if let Ok(raw) = fs::read_to_string(&manifest_path) {
                if let Ok(m) = serde_json::from_str::<StagingManifest>(&raw) {
                    items.push(m);
                }
            }
        }
        items.sort_by(|a, b| b.created_unix_ms.cmp(&a.created_unix_ms));
        Ok(items)
    }

    pub fn overview(&self) -> Result<StagingOverview, ApiError> {
        let items = self.list_items()?;
        let downloads_dir = self.cfg.staging_dir.join(DOWNLOADS_SUBDIR);
        let raw_files = if downloads_dir.is_dir() {
            list_dir_bounded(&self.cfg.staging_dir, &downloads_dir)
                .map(|(entries, _)| entries)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(StagingOverview {
            items,
            raw_files,
            used_bytes: self.used_bytes(),
            max_staging_bytes: self.cfg.max_staging_bytes,
            free_disk_bytes: self.free_disk_bytes(),
            active_download: self.active_download_progress(),
        })
    }

    pub fn get_item(&self, item_id: &str) -> Result<StagingManifest, ApiError> {
        let item_dir = self.resolve_item_dir(item_id)?;
        read_manifest_from_dir(&item_dir, item_id)
    }

    pub fn item_absolute_paths(&self, item_id: &str) -> Result<ItemAbsolutePaths, ApiError> {
        let (_, paths) = self.item_manifest_and_paths(item_id)?;
        Ok(paths)
    }

    pub fn item_manifest_and_paths(
        &self,
        item_id: &str,
    ) -> Result<(StagingManifest, ItemAbsolutePaths), ApiError> {
        let item_dir = self.resolve_item_dir(item_id)?;
        let manifest = read_manifest_from_dir(&item_dir, item_id)?;
        let canon_dir = fs::canonicalize(&item_dir)
            .map_err(|e| ApiError::internal(format!("canonicalize item dir: {e}")))?;

        let resolve_child = |name: &str| -> Result<PathBuf, ApiError> {
            validate_leaf_name(name)?;
            let path = canon_dir.join(name);
            let meta = fs::symlink_metadata(&path)
                .map_err(|_| ApiError::not_found(format!("missing staged file '{name}'")))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ApiError::forbidden("staged file must be a regular file"));
            }
            let canon = fs::canonicalize(&path)
                .map_err(|e| ApiError::internal(format!("canonicalize staged file: {e}")))?;
            if !canon.starts_with(&canon_dir) {
                return Err(ApiError::forbidden("staged file escapes item directory"));
            }
            Ok(canon)
        };

        let pth_path = resolve_child(&manifest.pth_file)?;
        let index_path = manifest
            .index_file
            .as_deref()
            .map(resolve_child)
            .transpose()?;
        let avatar_path = manifest
            .avatar_file
            .as_deref()
            .map(resolve_child)
            .transpose()?;

        Ok((
            manifest,
            ItemAbsolutePaths {
                pth_path,
                index_path,
                avatar_path,
            },
        ))
    }

    pub fn read_item_avatar(&self, item_id: &str) -> Result<(Vec<u8>, &'static str), ApiError> {
        let paths = self.item_absolute_paths(item_id)?;
        let Some(avatar_path) = paths.avatar_path else {
            return Err(ApiError::not_found(format!(
                "staging item '{item_id}' has no avatar"
            )));
        };
        let meta = fs::metadata(&avatar_path)
            .map_err(|_| ApiError::not_found("avatar file not found"))?;
        if meta.len() > MODEL_AVATAR_MAX_BYTES as u64 {
            return Err(ApiError::code("PayloadTooLarge", "avatar exceeds 2 MiB limit"));
        }
        let bytes = fs::read(&avatar_path)
            .map_err(|e| ApiError::internal(format!("failed to read avatar: {e}")))?;
        let Some((mime, _ext)) = sniff_allowed_image_magic(&bytes) else {
            return Err(ApiError::code(
                "UnsupportedMediaType",
                "avatar failed raster magic verification",
            ));
        };
        Ok((bytes, mime))
    }

    pub fn delete_item(&self, item_id: &str) -> Result<u64, ApiError> {
        let item_dir = self.resolve_item_dir(item_id)?;
        let freed = dir_size_bytes(&item_dir);
        fs::remove_dir_all(&item_dir)
            .map_err(|e| ApiError::internal(format!("failed to delete staging item: {e}")))?;
        Ok(freed)
    }

    pub fn mark_installed(
        &self,
        item_id: &str,
        installed_model_id: &str,
    ) -> Result<StagingManifest, ApiError> {
        let item_dir = self.resolve_item_dir(item_id)?;
        let mut manifest = read_manifest_from_dir(&item_dir, item_id)?;
        manifest.installed = true;
        manifest.installed_model_id = Some(installed_model_id.to_string());
        write_manifest_atomic(&item_dir.join(MANIFEST_FILE), &manifest)?;
        Ok(manifest)
    }

    fn resolve_item_dir(&self, item_id: &str) -> Result<PathBuf, ApiError> {
        validate_item_id(item_id)?;
        let rel = format!("{ITEMS_SUBDIR}/{item_id}");
        let dir = resolve_within_staging(&self.cfg.staging_dir, &rel, true)?;
        if !dir.is_dir() {
            return Err(ApiError::not_found(format!(
                "staging item '{item_id}' not found"
            )));
        }
        Ok(dir)
    }
}

fn read_manifest_from_dir(item_dir: &Path, item_id: &str) -> Result<StagingManifest, ApiError> {
    let manifest_path = item_dir.join(MANIFEST_FILE);
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|_| ApiError::not_found(format!("staging item '{item_id}' not found")))?;
    serde_json::from_str(&raw)
        .map_err(|e| ApiError::internal(format!("corrupt staging manifest: {e}")))
}

/// 夹取并去重标签（复用 `mozart_core::model_meta` 单一上限常量），避免下游元数据校验拒收。
pub fn clamp_and_dedup_tags(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for tag in raw {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            continue;
        }
        let clamped: String = trimmed.chars().take(MODEL_TAG_MAX_CHARS).collect();
        if seen.insert(clamped.clone()) {
            out.push(clamped);
            if out.len() >= MODEL_TAGS_MAX_COUNT {
                break;
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllowedFileKind {
    Weight,
    Index,
    Archive,
    Image,
}

impl AllowedFileKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Weight => "pth",
            Self::Index => "index",
            Self::Archive => "zip",
            Self::Image => "image",
        }
    }
}

/// 严格校验允许的头像栅格魔数：仅允许 PNG / JPEG / WEBP，拒绝 SVG、HTML、GIF 等。
pub fn sniff_allowed_image_magic(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some((MODEL_AVATAR_MIME_PNG, "png"))
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some((MODEL_AVATAR_MIME_JPEG, "jpg"))
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some((MODEL_AVATAR_MIME_WEBP, "webp"))
    } else {
        None
    }
}

pub fn validate_tier(tier: &str) -> Result<(), ApiError> {
    if VALID_FILE_CHAIN_TIERS.contains(&tier) {
        Ok(())
    } else {
        Err(ApiError::invalid(format!(
            "invalid tier '{tier}'; expected one of: {}",
            VALID_FILE_CHAIN_TIERS.join(", ")
        )))
    }
}

pub fn validate_item_id(id: &str) -> Result<(), ApiError> {
    let bytes = id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(ApiError::invalid("invalid staging item_id"));
    }
    Ok(())
}

fn classify_allowed_download_extension(file_name: &str) -> Result<AllowedFileKind, ApiError> {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "pth" => Ok(AllowedFileKind::Weight),
        "index" => Ok(AllowedFileKind::Index),
        "zip" => Ok(AllowedFileKind::Archive),
        "png" | "jpg" | "jpeg" | "webp" => Ok(AllowedFileKind::Image),
        "svg" => Err(ApiError::code(
            "UnsupportedMediaType",
            "SVG images are forbidden for security reasons",
        )),
        other => Err(ApiError::code(
            "UnsupportedMediaType",
            format!("unsupported download file extension '.{other}'"),
        )),
    }
}

fn derive_safe_filename(raw_url: &str, explicit: Option<&str>) -> Result<String, ApiError> {
    let candidate = if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        name.to_string()
    } else {
        let parsed = url::Url::parse(raw_url)
            .map_err(|e| ApiError::invalid(format!("invalid download URL: {e}")))?;
        let from_query = parsed
            .query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case("FilePath") || k.eq_ignore_ascii_case("filename"))
            .map(|(_, v)| v.into_owned());
        let raw_seg = from_query
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .or_else(|| parsed.path_segments().and_then(|mut s| s.next_back()))
            .unwrap_or("");
        percent_decode_simple(raw_seg)
    };
    validate_leaf_name(&candidate)?;
    Ok(candidate)
}

fn percent_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn validate_leaf_name(name: &str) -> Result<(), ApiError> {
    if name.is_empty()
        || name.len() > 200
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        return Err(ApiError::invalid(format!("invalid filename '{name}'")));
    }
    Ok(())
}

fn sanitize_leaf_name(raw_path: &str, fallback: &str) -> Result<String, ApiError> {
    let leaf = raw_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(fallback)
        .trim();
    let cleaned: String = leaf
        .chars()
        .map(|c| {
            if c.is_control() || c == '/' || c == '\\' || c == '\0' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_start_matches('.').to_string();
    let final_name = if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    };
    validate_leaf_name(&final_name)?;
    Ok(final_name)
}

/// 将用户或 AI 提供的相对路径严格约束在 `staging_dir` 内，拒绝 `..`、绝对路径、驱动器前缀与任意符号链接。
pub fn resolve_within_staging(
    staging_dir: &Path,
    rel: &str,
    must_exist: bool,
) -> Result<PathBuf, ApiError> {
    if rel.is_empty() || rel.contains('\0') {
        return Err(ApiError::invalid("staging relative path must not be empty"));
    }
    if rel.starts_with('/') || rel.starts_with('\\') {
        return Err(ApiError::forbidden(
            "absolute paths are forbidden in staging workspace",
        ));
    }
    if rel.len() >= 2 && rel.as_bytes()[1] == b':' {
        return Err(ApiError::forbidden("drive-prefixed paths are forbidden"));
    }

    let canon_root = fs::canonicalize(staging_dir)
        .map_err(|e| ApiError::internal(format!("canonicalize staging_dir: {e}")))?;

    let mut cur = canon_root.clone();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s == TMP_SUBDIR {
                    return Err(ApiError::forbidden("access to internal temp dir is forbidden"));
                }
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(ApiError::forbidden(
                                "symlinks are forbidden inside staging workspace",
                            ));
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        if must_exist {
                            return Err(ApiError::not_found(format!(
                                "path '{rel}' not found in staging"
                            )));
                        }
                    }
                    Err(e) => {
                        return Err(ApiError::internal(format!("stat staging path: {e}")));
                    }
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ApiError::forbidden(
                    "path traversal outside staging workspace is forbidden",
                ));
            }
        }
    }

    if must_exist {
        let canon = fs::canonicalize(&cur)
            .map_err(|_| ApiError::not_found(format!("path '{rel}' not found in staging")))?;
        if !canon.starts_with(&canon_root) {
            return Err(ApiError::forbidden(
                "resolved path escapes staging workspace",
            ));
        }
        return Ok(canon);
    }

    Ok(cur)
}

fn relative_to_staging(staging_dir: &Path, abs: &Path) -> Result<String, ApiError> {
    let canon_root = fs::canonicalize(staging_dir)
        .map_err(|e| ApiError::internal(format!("canonicalize staging_dir: {e}")))?;
    let canon_abs = fs::canonicalize(abs).unwrap_or_else(|_| abs.to_path_buf());
    let rel = canon_abs
        .strip_prefix(&canon_root)
        .map_err(|_| ApiError::forbidden("path outside staging workspace"))?;
    let s = rel.to_string_lossy().replace('\\', "/");
    Ok(if s.is_empty() { ".".to_string() } else { s })
}

fn list_dir_bounded(
    staging_dir: &Path,
    dir: &Path,
) -> Result<(Vec<StagingDirEntry>, bool), ApiError> {
    let mut entries = Vec::new();
    let mut truncated = false;
    collect_dir_entries(staging_dir, dir, &mut entries, &mut truncated)?;
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((entries, truncated))
}

fn collect_dir_entries(
    staging_dir: &Path,
    dir: &Path,
    out: &mut Vec<StagingDirEntry>,
    truncated: &mut bool,
) -> Result<(), ApiError> {
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(ApiError::internal(format!("read staging dir: {e}"))),
    };
    let mut children: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    children.sort();
    for path in children {
        if out.len() >= MAX_INSPECT_DIR_ENTRIES {
            *truncated = true;
            return Ok(());
        }
        if path.file_name().and_then(|n| n.to_str()) == Some(TMP_SUBDIR) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let rel_path = relative_to_staging(staging_dir, &path)?;
        if meta.is_dir() {
            out.push(StagingDirEntry {
                rel_path,
                is_dir: true,
                bytes: 0,
            });
            collect_dir_entries(staging_dir, &path, out, truncated)?;
        } else if meta.is_file() {
            out.push(StagingDirEntry {
                rel_path,
                is_dir: false,
                bytes: meta.len(),
            });
        }
    }
    Ok(())
}

fn validate_zip_entry_name(name: &str) -> Result<(), String> {
    if name.contains('\0') {
        return Err("zip entry contains NUL byte".to_string());
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(format!("zip entry uses absolute path: {name}"));
    }
    if name.len() >= 2 && name.as_bytes()[1] == b':' {
        return Err(format!("zip entry uses drive prefix: {name}"));
    }
    for seg in name.split(['/', '\\']) {
        if seg == ".." {
            return Err(format!("zip entry contains path traversal '..': {name}"));
        }
    }
    Ok(())
}

fn is_zip_entry_symlink(unix_mode: Option<u32>) -> bool {
    unix_mode.is_some_and(|m| (m & 0o170000) == 0o120000)
}

fn inspect_zip_readonly(
    zip_path: &Path,
    display_rel: &str,
    max_extract_bytes: u64,
) -> Result<InspectResult, ApiError> {
    let file = File::open(zip_path)
        .map_err(|e| ApiError::internal(format!("open zip archive: {e}")))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| ApiError::invalid(format!("invalid or corrupt zip archive: {e}")))?;

    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut total_files = 0usize;
    let mut total_uncompressed: u64 = 0;
    let mut bomb_risk = false;

    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| ApiError::invalid(format!("corrupt zip entry #{i}: {e}")))?;
        let name = entry.name().to_string();
        let is_dir = entry.is_dir();
        let mut suspicious = false;

        if let Err(reason) = validate_zip_entry_name(&name) {
            suspicious = true;
            bomb_risk = true;
            warnings.push(reason);
        }
        if is_zip_entry_symlink(entry.unix_mode()) {
            suspicious = true;
            bomb_risk = true;
            warnings.push(format!("zip entry '{name}' is a symlink (forbidden)"));
        }

        if !is_dir {
            total_files += 1;
            total_uncompressed = total_uncompressed.saturating_add(entry.size());
        }

        if entries.len() < MAX_EXTRACT_FILES {
            entries.push(ZipEntrySummary {
                path: name,
                is_dir,
                compressed_bytes: entry.compressed_size(),
                uncompressed_bytes: entry.size(),
                suspicious,
            });
        }
    }

    if total_files > MAX_EXTRACT_FILES {
        bomb_risk = true;
        warnings.push(format!(
            "archive contains {total_files} files (limit {MAX_EXTRACT_FILES})"
        ));
    }
    if total_uncompressed > max_extract_bytes {
        bomb_risk = true;
        warnings.push(format!(
            "archive uncompressed size {} MiB exceeds limit {} MiB",
            total_uncompressed / (1024 * 1024),
            max_extract_bytes / (1024 * 1024)
        ));
    }

    Ok(InspectResult::Zip {
        path: display_rel.to_string(),
        entries,
        total_files,
        total_uncompressed_bytes: total_uncompressed,
        bomb_risk,
        warnings,
    })
}

fn select_zip_members(
    zip_path: &Path,
    explicit_pth: Option<&str>,
    explicit_index: Option<&str>,
    explicit_avatar: Option<&str>,
    max_extract_bytes: u64,
) -> Result<(String, Option<String>, Option<String>), ApiError> {
    let file = File::open(zip_path)
        .map_err(|e| ApiError::internal(format!("open zip archive: {e}")))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| ApiError::invalid(format!("invalid zip archive: {e}")))?;

    if archive.len() > MAX_EXTRACT_FILES * 4 {
        return Err(ApiError::code(
            "PayloadTooLarge",
            "zip archive contains too many entries",
        ));
    }

    let mut all_names = HashSet::new();
    let mut pths = Vec::new();
    let mut indices = Vec::new();
    let mut avatars = Vec::new();
    let mut file_count = 0usize;

    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| ApiError::invalid(format!("corrupt zip entry: {e}")))?;
        let name = entry.name().to_string();
        if entry.is_dir() || name.starts_with("__MACOSX/") {
            continue;
        }
        validate_zip_entry_name(&name).map_err(ApiError::forbidden)?;
        if is_zip_entry_symlink(entry.unix_mode()) {
            return Err(ApiError::forbidden(format!(
                "zip entry '{name}' is a symlink"
            )));
        }
        file_count += 1;
        if file_count > MAX_EXTRACT_FILES && explicit_pth.is_none() {
            return Err(ApiError::code(
                "PayloadTooLarge",
                format!("zip archive exceeds {MAX_EXTRACT_FILES} files; specify exact zip_pth_entry"),
            ));
        }
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".pth") {
            pths.push(name.clone());
        } else if lower.ends_with(".index") && entry.size() <= max_extract_bytes {
            indices.push(name.clone());
        } else if lower.ends_with(".png")
            || lower.ends_with(".jpg")
            || lower.ends_with(".jpeg")
            || lower.ends_with(".webp")
        {
            if entry.size() <= MODEL_AVATAR_MAX_BYTES as u64 {
                avatars.push(name.clone());
            }
        }
        all_names.insert(name);
    }

    let chosen_pth = match explicit_pth.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => {
            validate_zip_entry_name(p).map_err(ApiError::forbidden)?;
            if !p.to_ascii_lowercase().ends_with(".pth") {
                return Err(ApiError::invalid("zip_pth_entry must end with .pth"));
            }
            if !all_names.contains(p) {
                return Err(ApiError::not_found(format!(
                    "zip_pth_entry '{p}' not found in archive"
                )));
            }
            p.to_string()
        }
        None => match pths.len() {
            0 => return Err(ApiError::invalid("zip archive contains no .pth file")),
            1 => pths.remove(0),
            n => {
                return Err(ApiError::invalid(format!(
                    "zip archive contains {n} .pth files; inspect archive and specify zip_pth_entry"
                )));
            }
        },
    };

    let chosen_index = match explicit_index.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => {
            validate_zip_entry_name(p).map_err(ApiError::forbidden)?;
            if !p.to_ascii_lowercase().ends_with(".index") {
                return Err(ApiError::invalid("zip_index_entry must end with .index"));
            }
            if !all_names.contains(p) {
                return Err(ApiError::not_found(format!(
                    "zip_index_entry '{p}' not found in archive"
                )));
            }
            Some(p.to_string())
        }
        None if explicit_pth.is_none() && indices.len() == 1 => Some(indices.remove(0)),
        None => None,
    };

    let chosen_avatar = match explicit_avatar.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => {
            validate_zip_entry_name(p).map_err(ApiError::forbidden)?;
            if p.to_ascii_lowercase().ends_with(".svg") {
                return Err(ApiError::code(
                    "UnsupportedMediaType",
                    "SVG avatar entries are forbidden",
                ));
            }
            if !all_names.contains(p) {
                return Err(ApiError::not_found(format!(
                    "zip_avatar_entry '{p}' not found in archive"
                )));
            }
            Some(p.to_string())
        }
        None if explicit_pth.is_none() && avatars.len() == 1 => Some(avatars.remove(0)),
        None => None,
    };

    Ok((chosen_pth, chosen_index, chosen_avatar))
}

fn extract_single_zip_member(
    zip_path: &Path,
    member_name: &str,
    dest_path: &Path,
    member_limit: u64,
    cumulative_bytes: &mut u64,
    total_limit: u64,
) -> Result<(u64, String), ApiError> {
    validate_zip_entry_name(member_name).map_err(ApiError::forbidden)?;
    let file = File::open(zip_path)
        .map_err(|e| ApiError::internal(format!("open zip archive: {e}")))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| ApiError::invalid(format!("invalid zip archive: {e}")))?;
    let mut entry = archive
        .by_name(member_name)
        .map_err(|_| ApiError::not_found(format!("zip member '{member_name}' not found")))?;

    if entry.is_dir() {
        return Err(ApiError::invalid("cannot extract a directory entry as file"));
    }
    if is_zip_entry_symlink(entry.unix_mode()) {
        return Err(ApiError::forbidden("cannot extract symlink from zip archive"));
    }

    let mut out = File::create(dest_path)
        .map_err(|e| ApiError::internal(format!("create extracted file: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;

    loop {
        let n = entry
            .read(&mut buf)
            .map_err(|e| ApiError::invalid(format!("failed to decompress zip member: {e}")))?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        *cumulative_bytes = cumulative_bytes.saturating_add(n as u64);
        if written > member_limit || *cumulative_bytes > total_limit {
            let _ = fs::remove_file(dest_path);
            return Err(ApiError::code(
                "PayloadTooLarge",
                "zip extraction aborted: decompressed bytes exceeded safety limit",
            ));
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| ApiError::internal(format!("write extracted file: {e}")))?;
    }
    out.sync_all()
        .map_err(|e| ApiError::internal(format!("sync extracted file: {e}")))?;
    Ok((written, hex_lower(&hasher.finalize())))
}

fn inspect_image_file(
    path: &Path,
    display_rel: &str,
    len: u64,
) -> Result<InspectResult, ApiError> {
    if len > MODEL_AVATAR_MAX_BYTES as u64 {
        return Ok(InspectResult::Image {
            path: display_rel.to_string(),
            bytes: len,
            valid: false,
            mime: None,
            sha256: None,
            reason: Some("image exceeds 2 MiB avatar size limit".to_string()),
        });
    }
    let bytes =
        fs::read(path).map_err(|e| ApiError::internal(format!("read image file: {e}")))?;
    match sniff_allowed_image_magic(&bytes) {
        Some((mime, _ext)) => {
            let sha = hex_lower(&Sha256::digest(&bytes));
            Ok(InspectResult::Image {
                path: display_rel.to_string(),
                bytes: bytes.len() as u64,
                valid: true,
                mime: Some(mime.to_string()),
                sha256: Some(sha),
                reason: None,
            })
        }
        None => Ok(InspectResult::Image {
            path: display_rel.to_string(),
            bytes: bytes.len() as u64,
            valid: false,
            mime: None,
            sha256: None,
            reason: Some("file header is not valid PNG, JPEG, or WEBP".to_string()),
        }),
    }
}

fn finalize_validated_avatar(
    src_path: &Path,
    dest_dir: &Path,
) -> Result<(String, String, u64, String), ApiError> {
    let meta = fs::symlink_metadata(src_path)
        .map_err(|_| ApiError::not_found("avatar source not found"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ApiError::forbidden("avatar must be a regular file"));
    }
    if meta.len() > MODEL_AVATAR_MAX_BYTES as u64 {
        return Err(ApiError::code(
            "PayloadTooLarge",
            "avatar exceeds 2 MiB maximum size",
        ));
    }
    let bytes = fs::read(src_path)
        .map_err(|e| ApiError::internal(format!("read avatar file: {e}")))?;
    let Some((mime, ext)) = sniff_allowed_image_magic(&bytes) else {
        return Err(ApiError::code(
            "UnsupportedMediaType",
            "avatar must be a valid PNG, JPEG, or WEBP raster image (SVG rejected)",
        ));
    };
    let file_name = format!("avatar.{ext}");
    let dest = dest_dir.join(&file_name);
    fs::write(&dest, &bytes)
        .map_err(|e| ApiError::internal(format!("write avatar file: {e}")))?;
    let sha = hex_lower(&Sha256::digest(&bytes));
    Ok((file_name, mime.to_string(), bytes.len() as u64, sha))
}

fn copy_bounded_file(src: &Path, dst: &Path, max_bytes: u64) -> Result<(u64, String), ApiError> {
    let meta = fs::symlink_metadata(src)
        .map_err(|_| ApiError::not_found("source file not found"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ApiError::forbidden("source file must be a regular file"));
    }
    if meta.len() > max_bytes {
        return Err(ApiError::code(
            "PayloadTooLarge",
            format!("file exceeds limit ({max_bytes} bytes)"),
        ));
    }
    let mut reader = File::open(src)
        .map_err(|e| ApiError::internal(format!("open source file: {e}")))?;
    let mut writer = File::create(dst)
        .map_err(|e| ApiError::internal(format!("create destination file: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| ApiError::internal(format!("read source file: {e}")))?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if written > max_bytes {
            let _ = fs::remove_file(dst);
            return Err(ApiError::code("PayloadTooLarge", "file exceeded size limit"));
        }
        hasher.update(&buf[..n]);
        writer
            .write_all(&buf[..n])
            .map_err(|e| ApiError::internal(format!("write destination file: {e}")))?;
    }
    writer
        .sync_all()
        .map_err(|e| ApiError::internal(format!("sync destination file: {e}")))?;
    Ok((written, hex_lower(&hasher.finalize())))
}

async fn stream_response_to_file(
    resp: reqwest::Response,
    tmp_path: &Path,
    per_file_cap: u64,
    remaining_quota: u64,
    total_hint: Option<u64>,
    dl_guard: &DownloadGuard,
) -> Result<(u64, String), ApiError> {
    let effective_cap = per_file_cap.min(remaining_quota);
    let mut file = tokio::fs::File::create(tmp_path)
        .await
        .map_err(|e| ApiError::internal(format!("create download temp file: {e}")))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    let mut stream = resp.bytes_stream();

    loop {
        if dl_guard.is_cancelled() {
            return Err(ApiError::code("Rejected", "download cancelled by user"));
        }
        let next = tokio::select! {
            _ = dl_guard.cancel_notify.notified() => {
                return Err(ApiError::code("Rejected", "download cancelled by user"));
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk_res) = next else {
            break;
        };
        let chunk = chunk_res
            .map_err(|e| ApiError::code("BadGateway", format!("download stream failed: {e}")))?;
        written = written.saturating_add(chunk.len() as u64);
        if written > effective_cap {
            return Err(ApiError::code(
                "PayloadTooLarge",
                format!("download aborted: size exceeded limit ({effective_cap} bytes)"),
            ));
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| ApiError::internal(format!("write download chunk: {e}")))?;
        dl_guard.update_bytes(written, total_hint);
    }

    file.sync_all()
        .await
        .map_err(|e| ApiError::internal(format!("sync downloaded file: {e}")))?;
    Ok((written, hex_lower(&hasher.finalize())))
}

fn write_manifest_atomic(path: &Path, manifest: &StagingManifest) -> Result<(), ApiError> {
    let parent = path
        .parent()
        .ok_or_else(|| ApiError::internal("manifest path has no parent"))?;
    let payload = serde_json::to_vec_pretty(manifest)
        .map_err(|e| ApiError::internal(format!("serialize manifest: {e}")))?;
    let tmp = parent.join(format!(
        ".manifest.{}.tmp",
        WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(&payload)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(ApiError::internal(format!("write manifest: {err}")));
    }
    Ok(())
}

fn unique_dest_path(dir: &Path, file_name: &str) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for idx in 2..=1000 {
        let next = dir.join(format!("{stem}-{idx}{ext}"));
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!(
        "{stem}-{}{ext}",
        WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn resolve_unique_model_id(raw: &str, taken: &HashSet<String>) -> String {
    let base = sanitize_model_id(raw);
    if !taken.contains(&base) {
        return base;
    }
    for n in 2..=999 {
        let suffix = format!("-{n}");
        let max_prefix = MODEL_ID_MAX_LEN.saturating_sub(suffix.len());
        let prefix = base[..base.len().min(max_prefix)].trim_end_matches('-');
        let candidate = format!("{}{suffix}", if prefix.is_empty() { "voice" } else { prefix });
        if validate_model_id(&candidate).is_ok() && !taken.contains(&candidate) {
            return candidate;
        }
    }
    format!("voice-{}", now_unix_ms() % 1_000_000)
}

pub fn sanitize_model_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= MODEL_ID_MAX_LEN {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() || validate_model_id(&trimmed).is_err() {
        "voice-model".to_string()
    } else {
        trimmed
    }
}

pub fn available_disk_bytes(path: &Path) -> io::Result<u64> {
    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(p) if !p.as_os_str().is_empty() => probe = p,
            _ => break,
        }
    }
    let c_path = CString::new(probe.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` 是以 NUL 结尾的有效 C 字符串，`stat` 为有效可写缓冲区。
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            total = total.saturating_add(dir_size_bytes(&path));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn map_net_error(err: NetError) -> ApiError {
    match err {
        NetError::HostNotAllowed(_) | NetError::PrivateIpBlocked { .. } => {
            ApiError::forbidden(err.to_string())
        }
        NetError::InsecureScheme(_) | NetError::InvalidUrl(_) => {
            ApiError::invalid(err.to_string())
        }
        NetError::RateLimited { .. } => ApiError::code("RateLimited", err.to_string()),
        _ => ApiError::code("BadGateway", err.to_string()),
    }
}
