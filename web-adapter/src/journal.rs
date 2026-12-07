use crate::error::ApiError;
use sha2::{Digest, Sha256};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::num::{NonZeroU64, NonZeroUsize};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Head/tail prefix verification window (4 KiB each; files <= 8 KiB are verified in full).
const FINGERPRINT_WINDOW: u64 = 4 * 1024;
/// Bounded replay window for `tail=true` connections without a matching cursor (128 KiB).
pub const TAIL_REPLAY_BYTES: NonZeroU64 = NonZeroU64::new(128 * 1024).unwrap();
const SCAN_BUFFER: usize = 8 * 1024;
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);

type Hash = [u8; 32];
type Identity = (u64, u64);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Fingerprint {
    head: Hash,
    tail: Hash,
}

fn empty_fingerprint() -> Fingerprint {
    let digest: Hash = Sha256::digest([]).into();
    Fingerprint { head: digest, tail: digest }
}

fn unavailable(reason: impl std::fmt::Display) -> ApiError {
    ApiError::code("SourceUnavailable", reason.to_string())
}

fn changed(reason: impl std::fmt::Display) -> ApiError {
    ApiError::source_changed(reason.to_string())
}

fn read_error(error: io::Error) -> ApiError {
    if error.kind() == io::ErrorKind::UnexpectedEof { changed(error) } else { unavailable(error) }
}

fn bad_cursor() -> ApiError {
    ApiError::code("BadRequest", "invalid subtitle cursor")
}

fn generation() -> String {
    let mut hash = Sha256::new();
    hash.update(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos().to_le_bytes());
    hash.update(std::process::id().to_le_bytes());
    hash.update(NEXT_GENERATION.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    format!("{:x}", hash.finalize())
}

fn identity(meta: &Metadata) -> Identity { (meta.dev(), meta.ino()) }

// Compare both timestamps and length to detect writes while a scan is in progress.
fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    identity(a) == identity(b) && a.len() == b.len()
        && a.mtime() == b.mtime() && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime() && a.ctime_nsec() == b.ctime_nsec()
}

fn open(path: &Path) -> Result<Option<File>, ApiError> {
    match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(path) {
        Ok(file) => {
            if !file.metadata().map_err(unavailable)?.is_file() {
                return Err(unavailable("subtitle source is not a regular file"));
            }
            Ok(Some(file))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(unavailable(e)),
    }
}

fn check_path(path: &Path, before: &Metadata, file: &File) -> Result<(), ApiError> {
    let after = file.metadata().map_err(unavailable)?;
    let current = std::fs::metadata(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound { changed(e) } else { unavailable(e) }
    })?;
    if !current.is_file() || !unchanged(before, &after) || !unchanged(&after, &current) {
        return Err(changed("subtitle source changed during read"));
    }
    Ok(())
}

fn hash_window(file: &mut File, start: u64, len: usize) -> Result<Hash, ApiError> {
    debug_assert!(len <= FINGERPRINT_WINDOW as usize);
    if len == 0 {
        return Ok(Sha256::digest([]).into());
    }
    file.seek(SeekFrom::Start(start)).map_err(unavailable)?;
    let mut buf = [0_u8; FINGERPRINT_WINDOW as usize];
    file.read_exact(&mut buf[..len]).map_err(read_error)?;
    Ok(Sha256::digest(&buf[..len]).into())
}

// Hash the first and last `FINGERPRINT_WINDOW` bytes of `0..len` in O(1) I/O.
// Files <= 2 * FINGERPRINT_WINDOW are covered completely; larger append-only journals avoid
// full-file SHA-256 rescans on every subtitle append while still catching same-inode rewrites.
fn fingerprint(file: &mut File, len: u64) -> Result<Fingerprint, ApiError> {
    let head = hash_window(file, 0, len.min(FINGERPRINT_WINDOW) as usize)?;
    let tail = if len <= FINGERPRINT_WINDOW {
        head
    } else {
        hash_window(file, len - FINGERPRINT_WINDOW, FINGERPRINT_WINDOW as usize)?
    };
    Ok(Fingerprint { head, tail })
}

// Called only when `len > prev_len` on the same inode to verify that `0..prev_len` was preserved.
fn prefix_preserved(
    file: &mut File,
    current: Fingerprint,
    prev_len: u64,
    prev: Fingerprint,
) -> Result<bool, ApiError> {
    if prev_len == 0 {
        return Ok(true);
    }
    let head_matches = if prev_len >= FINGERPRINT_WINDOW {
        current.head == prev.head
    } else {
        hash_window(file, 0, prev_len as usize)? == prev.head
    };
    if !head_matches {
        return Ok(false);
    }
    if prev_len <= FINGERPRINT_WINDOW {
        return Ok(true);
    }
    Ok(hash_window(file, prev_len - FINGERPRINT_WINDOW, FINGERPRINT_WINDOW as usize)? == prev.tail)
}

fn find_tail_line_boundary(file: &mut File, start: u64, len: u64, max_line_bytes: usize) -> Result<u64, ApiError> {
    debug_assert!(start > 0 && start < len);
    file.seek(SeekFrom::Start(start - 1)).map_err(unavailable)?;
    let mut prev = [0_u8; 1];
    file.read_exact(&mut prev).map_err(read_error)?;
    if prev[0] == b'\n' {
        return Ok(start);
    }
    let mut buf = [0_u8; SCAN_BUFFER];
    let mut pos = start;
    while pos < len {
        let n = (len - pos).min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n]).map_err(read_error)?;
        if let Some(rel) = buf[..n].iter().position(|&b| b == b'\n') {
            return Ok(pos + rel as u64 + 1);
        }
        pos += n as u64;
    }
    // No newline exists in `[start - 1 .. len]` (e.g., an incomplete or oversized trailing line).
    // Scan backward at most `max_line_bytes + 1` bytes from `len` so the scan stays O(max_line_bytes):
    // any valid partial line must have its preceding `\n` within this range; if none is found,
    // returning `min_pos` lets `read_lines_batch` report the overlong line immediately.
    let min_pos = len.saturating_sub(max_line_bytes as u64 + 1);
    let mut end = start - 1;
    while end > min_pos {
        let chunk_start = end.saturating_sub(buf.len() as u64).max(min_pos);
        let n = (end - chunk_start) as usize;
        file.seek(SeekFrom::Start(chunk_start)).map_err(unavailable)?;
        file.read_exact(&mut buf[..n]).map_err(read_error)?;
        if let Some(rel) = buf[..n].iter().rposition(|&b| b == b'\n') {
            return Ok(chunk_start + rel as u64 + 1);
        }
        end = chunk_start;
    }
    Ok(min_pos)
}

pub struct Journal {
    path: PathBuf,
    max_line_bytes: usize,
    generation: String,
    identity: Option<Identity>,
    len: u64,
    fingerprint: Fingerprint,
    captured: Option<Metadata>,
}

#[derive(Clone)]
pub struct Snapshot {
    pub generation: String,
    pub len: u64,
    path: PathBuf,
    max_line_bytes: usize,
    identity: Option<Identity>,
    captured: Option<Metadata>,
}

impl Journal {
    pub fn new(path: PathBuf, max_line_bytes: usize) -> Self {
        Self { path, max_line_bytes, generation: generation(), identity: None, len: 0, fingerprint: empty_fingerprint(), captured: None }
    }

    pub fn refresh(&mut self, force_reset: bool) -> Result<Snapshot, ApiError> {
        let (id, len, fp, prefix_matches, captured) = match open(&self.path)? {
            None => (None, 0, empty_fingerprint(), self.identity.is_none(), None),
            Some(mut file) => {
                let meta = file.metadata().map_err(unavailable)?;
                let len = meta.len();
                let id = Some(identity(&meta));
                let cached = !force_reset && self.len == len
                    && self.captured.as_ref().is_some_and(|old| unchanged(old, &meta));
                let cached = if cached {
                    match check_path(&self.path, &meta, &file) {
                        Ok(()) => true,
                        Err(error) if error.needs_refresh => false,
                        Err(error) => return Err(error),
                    }
                } else { false };
                if cached {
                    (id, len, self.fingerprint, true, Some(meta))
                } else {
                    // Non-cached `len == self.len` is either a same-size rewrite (must reset)
                    // or a concurrent-write race caught by `after`/`check_path` below.
                    let check_prefix = !force_reset && id == self.identity && len > self.len;
                    let fp = fingerprint(&mut file, len)?;
                    let prefix_ok = if check_prefix {
                        prefix_preserved(&mut file, fp, self.len, self.fingerprint)?
                    } else {
                        false
                    };
                    let after = file.metadata().map_err(unavailable)?;
                    if identity(&after) != identity(&meta) || after.len() < len {
                        return Err(changed("subtitle source changed during scan"));
                    }
                    if !unchanged(&meta, &after) {
                        let confirm = fingerprint(&mut file, len)?;
                        let confirm_prefix = if prefix_ok {
                            prefix_preserved(&mut file, confirm, self.len, self.fingerprint)?
                        } else {
                            false
                        };
                        if confirm != fp || confirm_prefix != prefix_ok {
                            return Err(changed("subtitle source prefix changed during scan"));
                        }
                    }
                    let captured = file.metadata().map_err(unavailable)?;
                    if !unchanged(&after, &captured) {
                        return Err(changed("subtitle source changed during digest confirmation"));
                    }
                    check_path(&self.path, &captured, &file)?;
                    (id, len, fp, prefix_ok, Some(captured))
                }
            }
        };
        if force_reset || id != self.identity || !prefix_matches {
            self.generation = generation();
        }
        self.identity = id;
        self.len = len;
        self.fingerprint = fp;
        self.captured = captured.clone();
        Ok(Snapshot { generation: self.generation.clone(), len, path: self.path.clone(), max_line_bytes: self.max_line_bytes, identity: id, captured })
    }
}

impl Snapshot {
    fn verify(&self, file: &File) -> Result<(), ApiError> {
        let captured = self.captured.as_ref().ok_or_else(|| changed("subtitle source changed"))?;
        check_path(&self.path, captured, file)
    }

    fn verified_file(&self) -> Result<Option<File>, ApiError> {
        let mut file = open(&self.path)?;
        match (&mut file, self.identity) {
            (Some(f), Some(_)) => self.verify(f)?,
            (None, None) => {},
            _ => return Err(changed("subtitle source changed")),
        }
        Ok(file)
    }

    /// Return a line-boundary byte offset within the trailing `window_bytes` of the snapshot.
    /// If no newline exists inside the window (e.g., an incomplete trailing line), scans backward
    /// up to `max_line_bytes + 1` bytes from EOF to find the preceding newline without reading the
    /// entire file.
    pub fn tail_offset(&self, window_bytes: NonZeroU64) -> Result<u64, ApiError> {
        let window = window_bytes.get();
        if self.len <= window {
            return Ok(0);
        }
        let mut file = self.verified_file()?.ok_or_else(|| changed("subtitle source disappeared"))?;
        let offset = find_tail_line_boundary(&mut file, self.len - window, self.len, self.max_line_bytes)?;
        self.verify(&file)?;
        Ok(offset)
    }

    pub fn cursor(&self, cursor: Option<&str>) -> Result<(u64, bool), ApiError> {
        self.cursor_with_tail(cursor, None)
    }

    pub fn cursor_with_tail(&self, cursor: Option<&str>, tail_bytes: Option<NonZeroU64>) -> Result<(u64, bool), ApiError> {
        let start_offset = || -> Result<u64, ApiError> {
            match tail_bytes {
                Some(window) => self.tail_offset(window),
                None => Ok(0),
            }
        };
        let Some(cursor) = cursor else { return Ok((start_offset()?, true)); };
        let (generation, digits) = cursor.split_once(':').ok_or_else(bad_cursor)?;
        if generation.is_empty() || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad_cursor());
        }
        let offset: u64 = digits.parse().map_err(|_| bad_cursor())?;
        if generation != self.generation { return Ok((start_offset()?, true)); }
        if offset > self.len { return Err(bad_cursor()); }
        if offset != 0 {
            let mut file = self.verified_file()?.ok_or_else(|| changed("subtitle source disappeared"))?;
            file.seek(SeekFrom::Start(offset - 1)).map_err(unavailable)?;
            let mut byte = [0];
            file.read_exact(&mut byte).map_err(read_error)?;
            self.verify(&file)?;
            if byte[0] != b'\n' { return Err(bad_cursor()); }
        }
        Ok((offset, false))
    }

    pub fn read_line(&self, offset: u64) -> Result<Option<(String, u64)>, ApiError> {
        Ok(self.read_lines_batch(offset, self.max_line_bytes, NonZeroUsize::MIN)?.pop())
    }

    /// Read up to `max_lines` complete JSONL records (bounded by `max_bytes` after the first line)
    /// using a single open + before/after snapshot verification pass.
    pub fn read_lines_batch(
        &self,
        offset: u64,
        max_bytes: usize,
        max_lines: NonZeroUsize,
    ) -> Result<Vec<(String, u64)>, ApiError> {
        let Some(mut file) = self.verified_file()? else { return Ok(Vec::new()); };
        file.seek(SeekFrom::Start(offset)).map_err(unavailable)?;
        let mut reader = BufReader::new((&mut file).take(self.len.saturating_sub(offset)));
        let mut batch = Vec::new();
        let mut cursor = offset;
        let mut batch_bytes = 0usize;
        let mut first_error: Option<ApiError> = None;
        let limit_lines = max_lines.get();

        while batch.len() < limit_lines && (batch.is_empty() || batch_bytes < max_bytes) {
            let mut line = Vec::new();
            let mut complete = false;
            let mut overlong = false;
            loop {
                let buf = reader.fill_buf().map_err(unavailable)?;
                if buf.is_empty() { break; }
                let end = buf.iter().position(|&b| b == b'\n');
                let count = end.unwrap_or(buf.len());
                if count > self.max_line_bytes.saturating_sub(line.len()) {
                    overlong = true;
                    break;
                }
                line.extend_from_slice(&buf[..count]);
                reader.consume(count + usize::from(end.is_some()));
                if end.is_some() { complete = true; break; }
            }
            if overlong {
                if batch.is_empty() {
                    first_error = Some(unavailable("subtitle line exceeds maximum length"));
                }
                break;
            }
            if !complete { break; }
            let parsed = String::from_utf8(line)
                .map_err(unavailable)
                .and_then(|raw| {
                    let raw_len = raw.len();
                    let value: serde_json::Value = serde_json::from_str(&raw).map_err(unavailable)?;
                    if !value.is_object() {
                        return Err(unavailable("subtitle line is not a JSON object"));
                    }
                    // JSON 仅解析一次；规范化编码避免 JSON 空白中的 CR 破坏 SSE 分行。
                    Ok((value.to_string(), raw_len))
                });
            match parsed {
                Ok((normalized, raw_len)) => {
                    cursor += raw_len as u64 + 1;
                    batch_bytes = batch_bytes.saturating_add(normalized.len());
                    batch.push((normalized, cursor));
                }
                Err(err) => {
                    if batch.is_empty() {
                        first_error = Some(err);
                    }
                    break;
                }
            }
        }
        drop(reader);
        self.verify(&file)?;
        if let Some(err) = first_error {
            return Err(err);
        }
        Ok(batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn setup(content: &[u8]) -> (tempfile::TempDir, PathBuf, Journal) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        std::fs::write(&path, content).unwrap();
        let journal = Journal::new(path.clone(), 128);
        (dir, path, journal)
    }

    #[test]
    fn append_keeps_generation_and_half_line_waits() {
        let (_dir, path, mut journal) = setup(b"{}\n{\"a\":");
        let a = journal.refresh(false).unwrap();
        let (_, offset) = a.read_line(0).unwrap().unwrap();
        assert!(a.read_line(offset).unwrap().is_none());
        OpenOptions::new().append(true).open(path).unwrap().write_all(b"1}\n").unwrap();
        let b = journal.refresh(false).unwrap();
        assert_eq!(a.generation, b.generation);
        assert_eq!(b.read_line(offset).unwrap().unwrap().0, "{\"a\":1}");
    }

    #[test]
    fn idle_refresh_reuses_digest() {
        let (_dir, _, mut journal) = setup(b"{}\n");
        let first = journal.refresh(false).unwrap();
        // A sentinel fingerprint makes reuse observable without instrumentation.
        let sentinel = Fingerprint { head: [42; 32], tail: [99; 32] };
        journal.fingerprint = sentinel;
        let second = journal.refresh(false).unwrap();
        assert_eq!(journal.fingerprint, sentinel);
        assert_eq!(first.generation, second.generation);
    }

    #[test]
    fn old_snapshot_requests_refresh_after_append() {
        let (_dir, path, mut journal) = setup(b"{}\n");
        let snapshot = journal.refresh(false).unwrap();
        OpenOptions::new().append(true).open(path).unwrap().write_all(b"{}\n").unwrap();
        let error = snapshot.read_line(0).unwrap_err();
        assert_eq!(error.code, "SourceUnavailable");
        assert!(error.needs_refresh);
        assert!(snapshot.cursor(Some(&format!("{}:3", snapshot.generation))).unwrap_err().needs_refresh);
    }

    #[test]
    fn same_size_identical_rewrite_resets() {
        let (_dir, path, mut journal) = setup(b"{}\n");
        // Ensure `std::fs::write` advances `mtime` reliably even on coarse kernel ticks (e.g. 4 ms).
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(1))
            .unwrap();
        let first = journal.refresh(false).unwrap();
        std::fs::write(&path, b"{}\n").unwrap();
        assert_ne!(first.generation, journal.refresh(false).unwrap().generation);
    }

    #[test]
    fn concurrent_append_refresh_replays_all_lines() {
        let (_dir, path, mut journal) = setup(b"");
        let writer = std::thread::spawn(move || {
            let mut file = OpenOptions::new().append(true).open(path).unwrap();
            for _ in 0..2000 { file.write_all(b"{}\n").unwrap(); std::thread::yield_now(); }
        });
        while !writer.is_finished() {
            if let Err(error) = journal.refresh(false) { assert!(error.needs_refresh, "{error}"); }
            std::thread::yield_now();
        }
        writer.join().unwrap();
        let snapshot = journal.refresh(false).unwrap();
        let mut offset = 0;
        let mut count = 0;
        while let Some((_, next)) = snapshot.read_line(offset).unwrap() { offset = next; count += 1; }
        assert_eq!(count, 2000);
        assert_eq!(offset, snapshot.len);
    }

    #[test]
    fn invalid_json_is_unavailable() {
        let (_dir, _, mut journal) = setup(b"[]\n");
        let s = journal.refresh(false).unwrap();
        let error = s.read_line(0).unwrap_err();
        assert_eq!(error.code, "SourceUnavailable");
        assert!(!error.needs_refresh);
    }

    #[test]
    fn cursor_boundaries_and_unknown_generation() {
        let (_dir, _, mut journal) = setup(b"{}\n{}\n");
        let s = journal.refresh(false).unwrap();
        assert_eq!(s.cursor(None).unwrap(), (0, true));
        assert_eq!(s.cursor(Some("unknown:3")).unwrap(), (0, true));
        assert_eq!(s.cursor(Some(&format!("{}:3", s.generation))).unwrap(), (3, false));
        assert_eq!(s.cursor(Some(&format!("{}:1", s.generation))).unwrap_err().code, "BadRequest");
        assert_eq!(s.cursor(Some(&format!("{}:7", s.generation))).unwrap_err().code, "BadRequest");
    }

    #[test]
    fn truncate_and_rewrite_same_inode_changes_generation() {
        let (_dir, path, mut journal) = setup(b"{\"old\":1}\n");
        let a = journal.refresh(false).unwrap();
        std::fs::write(path, b"{\"new\":123456}\n").unwrap();
        assert_eq!(a.read_line(0).unwrap_err().code, "SourceUnavailable");
        let b = journal.refresh(false).unwrap();
        assert_ne!(a.generation, b.generation);
    }

    #[test]
    fn forced_reset_changes_generation() {
        let (_dir, _, mut journal) = setup(b"{}\n");
        let a = journal.refresh(false).unwrap();
        let b = journal.refresh(true).unwrap();
        assert_ne!(a.generation, b.generation);
    }

    #[test]
    fn missing_file_waits_and_creation_resets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing");
        let mut journal = Journal::new(path.clone(), 128);
        let a = journal.refresh(false).unwrap();
        assert!(a.read_line(0).unwrap().is_none());
        std::fs::write(path, b"{}\n").unwrap();
        assert_eq!(a.read_line(0).unwrap_err().code, "SourceUnavailable");
        assert_ne!(a.generation, journal.refresh(false).unwrap().generation);
    }

    #[test]
    fn batch_read_delivers_valid_prefix_before_bad_line_and_stops_at_partial() {
        let max_lines = NonZeroUsize::new(16).unwrap();
        let (_dir, _, mut journal) = setup(b"{\"a\":1}\n{\"b\":2}\nnot-json\n");
        let snap = journal.refresh(false).unwrap();
        let batch = snap.read_lines_batch(0, 4096, max_lines).unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].0, "{\"a\":1}");
        assert_eq!(batch[1].0, "{\"b\":2}");
        let err = snap.read_lines_batch(batch[1].1, 4096, max_lines).unwrap_err();
        assert_eq!(err.code, "SourceUnavailable");
        assert!(!err.needs_refresh);

        let (_dir2, _, mut journal2) = setup(b"{\"a\":1}\n{\"b\":");
        let snap2 = journal2.refresh(false).unwrap();
        let batch2 = snap2.read_lines_batch(0, 4096, max_lines).unwrap();
        assert_eq!(batch2.len(), 1);
        assert!(snap2.read_lines_batch(batch2[0].1, 4096, max_lines).unwrap().is_empty());
    }

    #[test]
    fn large_file_append_and_same_inode_rewrite_detection() {
        let mut initial = Vec::new();
        for i in 0..400 {
            initial.extend_from_slice(format!("{{\"seq\":{i:04},\"pad\":\"{}\"}}\n", "x".repeat(40)).as_bytes());
        }
        assert!(initial.len() as u64 > FINGERPRINT_WINDOW * 2);
        let (_dir, path, mut journal) = setup(&initial);
        let snap1 = journal.refresh(false).unwrap();

        // Pure append keeps generation intact.
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"seq\":400}\n").unwrap();
        let snap2 = journal.refresh(false).unwrap();
        assert_eq!(snap1.generation, snap2.generation);

        // Same-inode rewrite with >= length changing head bytes resets generation.
        let mut rewritten_head = initial.clone();
        rewritten_head[2] = b'X';
        rewritten_head.extend_from_slice(b"{\"seq\":400}\n{\"seq\":401}\n");
        std::fs::write(&path, &rewritten_head).unwrap();
        let snap3 = journal.refresh(false).unwrap();
        assert_ne!(snap2.generation, snap3.generation);

        // Same-inode rewrite keeping head identical but changing previous tail boundary resets generation.
        let mut rewritten_tail = rewritten_head.clone();
        let flip_at = rewritten_head.len() - 10;
        rewritten_tail[flip_at] = if rewritten_tail[flip_at] == b'0' { b'9' } else { b'0' };
        rewritten_tail.extend_from_slice(b"{\"seq\":402}\n");
        std::fs::write(&path, &rewritten_tail).unwrap();
        let snap4 = journal.refresh(false).unwrap();
        assert_ne!(snap3.generation, snap4.generation);
    }

    #[test]
    fn tail_offset_always_lands_on_line_boundary_and_preserves_matching_cursor() {
        let w = |n| NonZeroU64::new(n).unwrap();
        let content = b"{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n";
        let (_dir, _, mut journal) = setup(content);
        let snap = journal.refresh(false).unwrap();
        // Window >= file size starts from 0.
        assert_eq!(snap.tail_offset(w(64)).unwrap(), 0);
        // Exact boundary (`start = 16`, preceded by `\n` at 15) returns 16.
        assert_eq!(snap.tail_offset(w(8)).unwrap(), 16);
        assert_eq!(snap.read_line(16).unwrap().unwrap().0, "{\"n\":3}");
        // Mid-line `start` advances past next `\n`.
        assert_eq!(snap.tail_offset(w(12)).unwrap(), 16);
        // Matching cursor resumes at exact offset even when tail is requested.
        assert_eq!(snap.cursor_with_tail(Some(&format!("{}:8", snap.generation)), Some(w(8))).unwrap(), (8, false));
        // Missing cursor or mismatched generation uses tail offset + reset.
        assert_eq!(snap.cursor_with_tail(None, Some(w(8))).unwrap(), (16, true));
        assert_eq!(snap.cursor_with_tail(Some("stale:8"), Some(w(8))).unwrap(), (16, true));

        // Trailing partial line with no newline inside window scans back to previous line boundary.
        let (_dir2, _, mut journal2) = setup(b"{\"n\":1}\n{\"partial\":\"abcdefg");
        let snap2 = journal2.refresh(false).unwrap();
        assert_eq!(snap2.tail_offset(w(8)).unwrap(), 8);

        // File without any newline falls back to 0 when within max_line_bytes.
        let (_dir3, _, mut journal3) = setup(b"{\"partial\":\"abcdefghijklmnop");
        let snap3 = journal3.refresh(false).unwrap();
        assert_eq!(snap3.tail_offset(w(8)).unwrap(), 0);

        // Oversized file without newlines caps backward scan to `max_line_bytes + 1` from EOF.
        let oversized = vec![b'a'; 512];
        let (_dir4, _, mut journal4) = setup(&oversized);
        let snap4 = journal4.refresh(false).unwrap();
        let offset4 = snap4.tail_offset(w(8)).unwrap();
        assert_eq!(offset4, 512 - 129);
        assert_eq!(snap4.read_line(offset4).unwrap_err().code, "SourceUnavailable");
    }
}
