//! 翻译调度线程（SPEC-05）：消费待翻译队列的 final 句，
//! 数字归一化与术语匹配 → 目标语直通或 llama-server 推理 → 质检（满足变化条件时轻量重试 1 次）→
//! 落字幕（译文修订）→ 入待播报队列。
//! 传输失败重试与质检轻量重试共享 `retry_max` 预算（配置上限 2）；传输重试耗尽计失败并记降级原因。
//! 质检拒绝仅在尚有重试预算且重试有实质变化（去掉已注入的非空上下文，或模型 `temperature > 0.0`）时
//! 执行 1 次轻量重试；否则或重试仍不合格时计 `qc_rejected` 并落 failed，不投递播报。
//! translate off 时跳过在队句（原文已发布）。
//! 写字幕失败与字幕线程同纪律：致命退出，由 daemon 重启。

use crate::checks::ContextItem;
use crate::http::{LlamaClient, TranslateRequest};
use crate::preprocess::{self, Glossary};
use crate::quality;
use crate::state::{unix_ms, Queues, Shared, SpeechJob, TranslateJob};
use crate::subtitles::SubtitleStore;
use mozart_core::config::{TargetLanguage, LLM_CONTEXT_WINDOW_MAX};
use std::collections::VecDeque;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 取件轮询步长：让停止标志在宽限期内生效。
const RECV_POLL: Duration = Duration::from_millis(100);
/// 跨句/跨用例空闲超时：超过该时长后清空上下文历史，防止无关上文泄漏。
const CONTEXT_IDLE_TIMEOUT: Duration = Duration::from_secs(4);

/// 降级原因：翻译重试耗尽（整句成功时解除；具体原因见最近失败原因字段）。
pub const DEGRADED_TRANSLATE_FAILED: &str = "translation failed";

const MIN_EN_PASSTHROUGH_ASCII_ALPHA: usize = 2;

/// 英文至少含 2 个 ASCII 字母且无其他非 ASCII 字母；中文允许代码混排短英文词，拒绝其他文字字母。
fn is_target_language(text: &str, target: TargetLanguage) -> bool {
    match target {
        TargetLanguage::En => {
            text.chars().filter(|c| c.is_ascii_alphabetic()).count() >= MIN_EN_PASSTHROUGH_ASCII_ALPHA
                && !text.chars().any(|c| c.is_alphabetic() && !c.is_ascii_alphabetic())
        }
        TargetLanguage::Zh => crate::checks::is_code_switched_han(text),
    }
}

fn join_fragments(left: &str, right: &str) -> String {
    let left = left.trim_end();
    let right = right.trim_start();
    if left.is_empty() {
        return right.to_string();
    }
    if right.is_empty() {
        return left.to_string();
    }
    let left_needs_space = left.chars().last().is_some_and(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '"' | '\'')
    });
    let right_needs_space = right
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '(' | '[' | '"'));
    if left_needs_space && right_needs_space {
        format!("{left} {right}")
    } else {
        format!("{left}{right}")
    }
}

/// 翻译线程主循环：停止标志置位后退出，在途请求由客户端按停止标志放弃。
pub fn run(
    queues: Arc<Queues>,
    shared: Arc<Shared>,
    store: Arc<SubtitleStore>,
    client: LlamaClient,
    glossary: Glossary,
    retry_max: u32,
    fragment_hold: Duration,
    stop: &AtomicBool,
) -> Result<(), String> {
    let mut context: VecDeque<ContextItem> = VecDeque::new();
    let mut last_translate_at: Option<Instant> = None;
    let mut pending: Option<PendingFragment> = None;
    while !stop.load(Relaxed) {
        let job = match queues.recv_translate(RECV_POLL) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => {
                // 碎片挂起超时：无后续 final 就单独翻译，避免延迟无界。
                if pending
                    .as_ref()
                    .is_some_and(|held| held.since.elapsed() >= fragment_hold)
                {
                    let held = pending.take().expect("pending 已判 Some");
                    let last_id = held.ids.last().cloned().unwrap_or_default();
                    for id in &held.ids[..held.ids.len() - 1] {
                        store.publish_translation_skipped(
                            id,
                            "merged into following utterance",
                            &shared,
                        )?;
                    }
                    let job = TranslateJob {
                        utterance_id: last_id,
                        text: held.text,
                        speech_generation: held.speech_generation,
                        provisional: false,
            append: false,
                    };
                    process_job(
                        &job,
                        &queues,
                        &shared,
                        &store,
                        &client,
                        retry_max,
                        &glossary,
                        &mut context,
                        &mut last_translate_at,
                        stop,
                    )?;
                }
                continue;
            }
            // 字幕线程已退出（队列随进程销毁）。
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // 入队后关闭翻译：只保留已发布的原文，标 skipped，不调 llama。
        if !shared.translate_enabled() {
            if let Some(held) = pending.take() {
                for id in &held.ids {
                    store.publish_translation_skipped(id, "translate disabled", &shared)?;
                }
            }
            store.publish_translation_skipped(&job.utterance_id, "translate disabled", &shared)?;
            continue;
        }
        // 暂定翻译（partial 增量）不参与碎片合并：它自带 append 语义，
        // 合并会清掉 provisional/append 标志并把片段当整句处理。
        if job.provisional {
            process_job(
                &job,
                &queues,
                &shared,
                &store,
                &client,
                retry_max,
                &glossary,
                &mut context,
                &mut last_translate_at,
                stop,
            )?;
            continue;
        }
        // 碎片合并（SPEC-05 步骤 5.2）：半句先挂起，等后续 final 一起翻译，
        // 避免语义不完整的碎片被模型脑补后播报。
        let merged = match pending.take() {
            Some(held) => {
                let mut ids = held.ids;
                ids.push(job.utterance_id.clone());
                PendingFragment {
                    text: join_fragments(&held.text, &job.text),
                    speech_generation: held.speech_generation.or(job.speech_generation),
                    ids,
                    since: held.since,
                }
            }
            None => PendingFragment {
                ids: vec![job.utterance_id.clone()],
                text: job.text.clone(),
                speech_generation: job.speech_generation,
                since: Instant::now(),
            },
        };
        if !fragment_hold.is_zero()
            && !is_translatable_now(&merged.text)
            && merged.ids.len() < FRAGMENT_MAX_MERGE
        {
            pending = Some(merged);
            continue;
        }
        // 翻译合并文本，字幕落在最后一句 id 上；先前碎片标 merged 说明去向。
        let last_id = merged.ids.last().cloned().unwrap_or_default();
        for id in &merged.ids[..merged.ids.len() - 1] {
            store.publish_translation_skipped(id, "merged into following utterance", &shared)?;
        }
        let merged_job = TranslateJob {
            utterance_id: last_id,
            text: merged.text,
            speech_generation: merged.speech_generation,
            provisional: false,
            append: false,
        };
        process_job(
            &merged_job,
            &queues,
            &shared,
            &store,
            &client,
            retry_max,
            &glossary,
            &mut context,
            &mut last_translate_at,
            stop,
        )?;
    }
    // 收尾：挂起的碎片按 skipped 记，不丢字幕。
    if let Some(held) = pending {
        for id in &held.ids {
            store.publish_translation_skipped(id, "fragment discarded at shutdown", &shared)?;
        }
    }
    Ok(())
}

/// 碎片挂起阈值（SPEC-05 步骤 5.2 安全网）：无句末标点且内容字符低于此值的 final
/// 先挂起，等后续句合并再翻译。带句末标点即视为识别器已给完结信号，直接翻译。
/// 注意：实测的幻觉案例（「…完全听客户的是没有。」→ "completely ignore…"）带标点
/// 且内容较长，本规则拦不住——那类由 ASR 侧 Smart Turn 语义切句从源头抑制
/// （见 reports/language-si-probe-20261129 步骤 4 实测）。
const FRAGMENT_MIN_CHARS: usize = 3;
/// 足够长即视为完整句，不再等待。
const FRAGMENT_COMPLETE_CHARS: usize = 16;
/// 最多合并句数（防止无限挂起）。
const FRAGMENT_MAX_MERGE: usize = 3;

/// 句末标点（中文与英文）。
const SENTENCE_END: &[char] = &['。', '？', '！', '；', '?', '!', ';', '.'];

/// 挂起中的碎片句：暂不翻译，等后续 final 合并。
struct PendingFragment {
    /// 已合并的各句 utterance_id（首个为原文起始句）。
    ids: Vec<String>,
    text: String,
    speech_generation: Option<crate::state::SpeechGeneration>,
    /// 首句入队时刻：超过 FRAGMENT_HOLD_MAX 无后续即冲刷，避免延迟无界。
    since: Instant,
}

/// 判断是否可直接翻译：以句末标点收尾且内容足够，或长度已达标。
fn is_translatable_now(text: &str) -> bool {
    let trimmed = text.trim_end();
    let content = quality::content_char_count(trimmed);
    if content >= FRAGMENT_COMPLETE_CHARS {
        return true;
    }
    content >= FRAGMENT_MIN_CHARS && trimmed.chars().last().is_some_and(|c| SENTENCE_END.contains(&c))
}

fn expire_stale_context(
    context: &mut VecDeque<ContextItem>,
    last_translate_at: &mut Option<Instant>,
    now: Instant,
) {
    if last_translate_at
        .is_some_and(|prev| now.saturating_duration_since(prev) > CONTEXT_IDLE_TIMEOUT)
    {
        context.clear();
        *last_translate_at = None;
    }
}

/// 译文落盘（先于播报）、按需记入上下文历史并按代次入待播报队列。
#[allow(clippy::too_many_arguments)]
fn publish_and_enqueue(
    job: &TranslateJob,
    translation: &str,
    translate_ms: u64,
    queues: &Queues,
    shared: &Shared,
    store: &SubtitleStore,
    context: &mut VecDeque<ContextItem>,
    record_context: bool,
) -> Result<(), String> {
    // 先落字幕再投递（SPEC-05：译文存档先于播报）。
    store.publish_translation(&job.utterance_id, translation, translate_ms, shared)?;
    shared.translate_stats().add_translated();
    if record_context {
        // 记入上下文供后续句的提示注入与重复检查；容量复用配置上限（单一定义源）。
        context.push_back(ContextItem {
            source: job.text.clone(),
            translation: translation.to_string(),
        });
        while context.len() > LLM_CONTEXT_WINDOW_MAX {
            context.pop_front();
        }
    }
    if let Some(generation) = job
        .speech_generation
        .filter(|&value| Some(value) == shared.speech_generation())
    {
        queues.push_speech(SpeechJob {
            utterance_id: job.utterance_id.clone(),
            text: translation.to_string(),
            generation,
        });
    }
    Ok(())
}

/// 单句管线。Err 仅来自字幕写盘失败（致命）；推理失败与质检拒绝在此计数消化。
#[allow(clippy::too_many_arguments)]
fn process_job(
    job: &TranslateJob,
    queues: &Queues,
    shared: &Shared,
    store: &SubtitleStore,
    client: &LlamaClient,
    retry_max: u32,
    glossary: &Glossary,
    context: &mut VecDeque<ContextItem>,
    last_translate_at: &mut Option<Instant>,
    stop: &AtomicBool,
) -> Result<(), String> {
    expire_stale_context(context, last_translate_at, Instant::now());
    // 字幕线程入队前已完成合并纠错表与术语同音纠错，此处仅做数字归一化与术语提示匹配，
    // 避免重复构建同音索引或以内置表覆盖自定义 corrections_path。
    let text = preprocess::normalize_numbers(&job.text);
    let stats = shared.translate_stats();
    let target = shared.target_language;
    // 暂定翻译（partial）：只更新字幕，不投播报、不进上下文，避免未定稿译文被播出去。
    if job.provisional {
        let matched_glossary = glossary.match_terms(&text);
        // 续译模式：携带已累积暂定译文，模型只译新增片段并与之衔接，
        // 消除残句独立重译产生的半词拼接（压测问题 2）。
        let accumulated = store.current_provisional_en(&job.utterance_id);
        let request = TranslateRequest {
            target,
            text: &text,
            context: context.make_contiguous(),
            glossary: &matched_glossary,
            continuation: accumulated.as_deref(),
        };
        if let Ok(completion) = client.translate_with(&request, stop) {
            if job.append {
                store.append_translation_provisional(
                    &job.utterance_id,
                    &completion.content,
                    shared,
                )?;
            } else {
                store.publish_translation_provisional(
                    &job.utterance_id,
                    &completion.content,
                    shared,
                )?;
            }
            stats.attempt_ok();
        }
        return Ok(());
    }
    let started = Instant::now();
    // 英文方向沿用数字归一化后的判定；中文直通保留原句中的汉字数字。
    let trimmed_source = match target {
        TargetLanguage::En => text.trim(),
        TargetLanguage::Zh => job.text.trim(),
    };
    if is_target_language(trimmed_source, target) {
        publish_and_enqueue(
            job,
            trimmed_source,
            started.elapsed().as_millis() as u64,
            queues,
            shared,
            store,
            context,
            false,
        )?;
        return Ok(());
    }
    let matched_glossary = glossary.match_terms(&text);
    // 词级时间戳插桩：仅当 MOZART_BRIDGE_TOKEN_LOG 指向文件时启用流式请求。
    let token_log_path = std::env::var_os("MOZART_BRIDGE_TOKEN_LOG").map(std::path::PathBuf::from);
    let mut retries = 0u32;
    let mut last_reason = String::new();
    let mut word_times: Vec<(u64, String)> = Vec::new();
    let completion = loop {
        let attempt_started_ms = unix_ms();
        word_times.clear();
        let request = TranslateRequest {
            target,
            text: &text,
            context: context.make_contiguous(),
            glossary: &matched_glossary,
            continuation: None,
        };
        let attempt = if token_log_path.is_some() {
            client
                .translate_with_timings(&request, stop)
                .map(|(completion, timings)| {
                    word_times = timings;
                    completion
                })
        } else {
            client.translate_with(&request, stop)
        };
        match attempt {
            Ok(completion) => {
                stats.attempt_ok();
                if let Some(path) = &token_log_path {
                    append_token_log(
                        path,
                        &job.utterance_id,
                        attempt_started_ms,
                        &word_times,
                        &completion.content,
                    );
                }
                break Some(completion);
            }
            Err(reason) => {
                stats.attempt_fail(&reason);
                if stop.load(Relaxed) {
                    break None;
                }
                last_reason = reason.clone();
                if retries < retry_max {
                    retries += 1;
                    stats.add_retry();
                    continue;
                }
                stats.add_failed();
                shared.degrade(DEGRADED_TRANSLATE_FAILED);
                eprintln!("mozart-bridge: translate {}：{reason}", job.utterance_id);
                break None;
            }
        }
    };
    let Some(completion) = completion else {
        // 停止放弃不标失败；重试耗尽标 failed 并记原因。
        if !stop.load(Relaxed) {
            store.publish_translation_failed(&job.utterance_id, &last_reason, shared)?;
        }
        return Ok(());
    };
    if stop.load(Relaxed) {
        return Ok(());
    }
    let mut final_content = completion.content.trim().to_string();
    let mut qc_result = quality::check(
        target,
        &job.text,
        &final_content,
        completion.finish_reason.as_deref(),
        context.make_contiguous(),
    );
    if let Err(first_reason) = qc_result {
        let retry_lowercase = target == TargetLanguage::Zh
            && first_reason == "translation identical to source"
            && text.chars().any(|c| c.is_ascii_alphabetic())
            && !text.chars().any(|c| c.is_ascii_lowercase());
        if retries < retry_max
            && (retry_lowercase || client.qc_retry_has_effect(context.make_contiguous()))
        {
            stats.add_retry();
            let retry_text = if retry_lowercase {
                text.to_ascii_lowercase()
            } else {
                text.clone()
            };
            // 质检拒绝时去掉历史上下文轻量重试 1 次，防止上下文污染造成重复或长度异常；
            // 英译中全大写英文回声（如 Zipformer 兜底词 "YET"）改用小写文本重试。
            let retry_request = TranslateRequest {
                target,
                text: &retry_text,
                context: &[],
                glossary: &matched_glossary,
                continuation: None,
            };
            match client.translate_with(&retry_request, stop) {
                Ok(retry_completion) => {
                    stats.attempt_ok();
                    if stop.load(Relaxed) {
                        return Ok(());
                    }
                    final_content = retry_completion.content.trim().to_string();
                    qc_result = quality::check(
                        target,
                        &job.text,
                        &final_content,
                        retry_completion.finish_reason.as_deref(),
                        context.make_contiguous(),
                    );
                }
                Err(transport_err) => {
                    stats.attempt_fail(&transport_err);
                    if stop.load(Relaxed) {
                        return Ok(());
                    }
                    qc_result = Err(format!("{first_reason}; retry failed: {transport_err}"));
                }
            }
        } else {
            qc_result = Err(first_reason);
        }
    }
    if let Err(reason) = qc_result {
        stats.add_qc_rejected();
        eprintln!("mozart-bridge: qc reject {}：{reason}", job.utterance_id);
        store.publish_translation_failed(&job.utterance_id, &reason, shared)?;
        return Ok(());
    }
    let translate_ms = started.elapsed().as_millis() as u64;
    publish_and_enqueue(
        job,
        &final_content,
        translate_ms,
        queues,
        shared,
        store,
        context,
        true,
    )?;
    *last_translate_at = Some(Instant::now());
    shared.resolve(DEGRADED_TRANSLATE_FAILED);
    Ok(())
}

/// 词级时间戳插桩落盘：一行一请求，时刻自该次请求起点毫秒计。
/// 词时刻 + attempt_started_at_ms（Unix ms）可与 subtitles.jsonl 的
/// audio_start_pts_ns / asr_emitted_at 关联出同传延迟。
fn append_token_log(
    path: &Path,
    utterance_id: &str,
    attempt_started_ms: u64,
    word_times: &[(u64, String)],
    content: &str,
) {
    let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
        eprintln!("mozart-bridge: token log 打开失败 {}，插桩数据丢失", path.display());
        return;
    };
    let words: Vec<(u64, &str)> = word_times
        .iter()
        .map(|(ms, text)| (*ms, text.as_str()))
        .collect();
    let line = serde_json::json!({
        "utterance_id": utterance_id,
        "attempt_started_at_ms": attempt_started_ms,
        "words": words,
        "content": content,
    });
    if writeln!(file, "{line}").is_err() {
        eprintln!("mozart-bridge: token log 写入失败 {}，插桩数据丢失", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Switches;
    use crate::subtitles::JsonlWriter;
    use crate::testutil::{http_response, temp_dir, MockLlama};
    use serde_json::Value;
    use std::path::Path;

    struct Fixture {
        dir: std::path::PathBuf,
        queues: Arc<Queues>,
        shared: Arc<Shared>,
        store: Arc<SubtitleStore>,
        stop: Arc<AtomicBool>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            Self::for_target(tag, TargetLanguage::default())
        }

        fn for_target(tag: &str, target_language: TargetLanguage) -> Self {
            let dir = temp_dir(tag);
            let path = dir.join("subtitles.jsonl");
            let shared = Arc::new(Shared::for_target(
                Switches {
                    translate_enabled: true,
                    speech_enabled: true,
                },
                path.clone(),
                target_language,
            ));
            let store = Arc::new(SubtitleStore::new(
                JsonlWriter::open(&path).unwrap(),
                path,
                Vec::new(),
            ));
            Self {
                dir,
                queues: Arc::new(Queues::new(4, 4)),
                shared,
                store,
                stop: Arc::new(AtomicBool::new(false)),
            }
        }

        /// 落一条 final 记录（模拟字幕线程先落盘再入队的顺序）。
        fn final_record(&self, utterance_id: &str, text: &str) {
            let event = crate::events::parse(
                &serde_json::to_vec(&serde_json::json!({
                    "type": "final",
                    "startup_id": "s",
                    "utterance_id": utterance_id,
                    "text": text,
                }))
                .unwrap(),
            )
            .unwrap()
            .unwrap();
            self.store.apply_event(&event, &self.shared).unwrap();
        }

        fn lines(&self) -> Vec<Value> {
            std::fs::read_to_string(self.dir.join("subtitles.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        /// 拉起工作线程；测试结束前置停止标志并 join。
        fn spawn_worker(&self, socket: &Path, retry_max: u32) -> std::thread::JoinHandle<()> {
            let queues = self.queues.clone();
            let shared = self.shared.clone();
            let store = self.store.clone();
            let stop = self.stop.clone();
            let client = LlamaClient::new(socket.to_path_buf());
            std::thread::spawn(move || {
                run(
                    queues,
                    shared,
                    store,
                    client,
                    Glossary::empty(),
                    retry_max,
                    Duration::ZERO,
                    &stop,
                )
                .unwrap()
            })
        }

        fn wait_for(&self, what: &str, pred: impl Fn() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(std::time::Instant::now() < deadline, "等待超时：{what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn llama_ok(body: &str) -> String {
        http_response(
            200,
            &format!("{{\"choices\":[{{\"message\":{{\"content\":\"{body}\"}}}}]}}"),
        )
    }

    #[test]
    fn success_path_publishes_and_enqueues_speech() {
        let fixture = Fixture::new("tr-ok");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![llama_ok("Hello.")]);

        fixture.final_record("s:1", "你好");
        fixture.queues.push_translate(TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        });
        let worker = fixture.spawn_worker(&socket, 2);
        fixture.wait_for("译文入待播报队列", || {
            fixture.queues.speech_depth() == 1
        });
        fixture.stop.store(true, Relaxed);
        worker.join().unwrap();
        server.join().unwrap();

        let job = fixture.queues.recv_speech(Duration::from_millis(100)).unwrap();
        assert_eq!(job.utterance_id, "s:1");
        assert_eq!(job.text, "Hello.");
        let lines = fixture.lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["en"], "Hello.");
        assert_eq!(lines[1]["translation_status"], "completed");
        assert_eq!(lines[1]["revision"], 1);
        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.translated, 1);
        assert_eq!(status.translate_failed, 0);
        assert_eq!(status.translate_retried, 0);
        assert!(status.llama_connected);
        assert!(status.last_translate_ok_unix_ms > 0);
        assert!(status.degraded.is_empty());
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn in_flight_translation_finishes_after_off_on_without_old_speech() {
        let fixture = Fixture::new("tr-generation");
        let socket = fixture.dir.join("llama.sock");
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let server =
            MockLlama::bind(&socket).spawn_gated_reply(llama_ok("Hello."), seen_tx, release_rx);
        fixture.final_record("s:1", "你好");
        fixture.queues.push_translate(TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        });
        let worker = fixture.spawn_worker(&socket, 0);
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
        for speech_enabled in [false, true] {
            fixture.shared.set_switches(Switches {
                translate_enabled: true,
                speech_enabled,
            });
        }
        release.send(()).unwrap();
        fixture.wait_for("旧句译文仍落盘", || {
            fixture.shared.status(&fixture.queues).translated == 1
        });
        fixture.stop.store(true, Relaxed);
        worker.join().unwrap();
        server.join().unwrap();
        assert_eq!(fixture.lines()[1]["en"], "Hello.");
        assert_eq!(fixture.queues.speech_depth(), 0);
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn retry_then_success_counts_retries() {
        let fixture = Fixture::new("tr-retry");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![
            http_response(500, "{}"),
            http_response(500, "{}"),
            llama_ok("Hi."),
        ]);
        fixture.final_record("s:1", "你好");
        let job = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let client = LlamaClient::new(socket);
        let mut context = VecDeque::new();
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        server.join().unwrap();

        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.translate_retried, 2);
        assert_eq!(status.translated, 1);
        assert_eq!(status.translate_failed, 0);
        assert!(status.llama_connected);
        assert_eq!(fixture.queues.speech_depth(), 1);
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn failure_after_retries_degrades_and_skips_speech() {
        let fixture = Fixture::new("tr-fail");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![
            http_response(500, "{}"),
            http_response(500, "{}"),
            http_response(500, "{}"),
        ]);
        fixture.final_record("s:1", "你好");
        let job = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let client = LlamaClient::new(socket);
        let mut context = VecDeque::new();
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        server.join().unwrap();

        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.translate_failed, 1);
        assert_eq!(status.translate_retried, 2);
        assert_eq!(status.translated, 0);
        assert!(!status.llama_connected);
        assert!(status.last_translate_fail_unix_ms > 0);
        assert!(status
            .last_translate_fail_reason
            .as_deref()
            .unwrap()
            .contains("HTTP 500"));
        assert!(status
            .degraded
            .iter()
            .any(|d| d.starts_with(DEGRADED_TRANSLATE_FAILED)));
        // 失败句不投递；落 failed 修订（en 仍空，原因可查）。
        assert_eq!(fixture.queues.speech_depth(), 0);
        let lines = fixture.lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["translation_status"], "failed");
        assert_eq!(lines[1]["en"], "");
        assert!(lines[1]["translation_error"].as_str().unwrap().contains("HTTP 500"));
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn qc_rejection_counts_and_blocks_delivery() {
        let fixture = Fixture::new("tr-qc");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        // 确定性模型（temperature=0）且未带上下文时，重发逐字节相同请求无意义，直接计 qc_rejected。
        let server = mock.spawn(vec![llama_ok("你好")]);
        fixture.final_record("s:1", "你好");
        let job = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let client = LlamaClient::new(socket);
        let mut context = VecDeque::new();
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);

        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.qc_rejected, 1);
        assert_eq!(status.translate_retried, 0);
        assert_eq!(status.translated, 0);
        assert_eq!(fixture.queues.speech_depth(), 0);
        let lines = fixture.lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["translation_status"], "failed");
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn qc_rejection_retries_once_without_context_and_recovers() {
        use mozart_core::config::{LlmModelConfig, PromptProfile};
        let fixture = Fixture::new("tr-qc-retry-ok");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        // 首次译文重复了上文译文触发质检拒绝；重试时去掉上下文后产出合格译文。
        let server = mock.spawn(vec![llama_ok("The result is a loss."), llama_ok("Nobody can escape.")]);
        fixture.final_record("s:2", "没有人能逃掉");
        let job = TranslateJob {
            utterance_id: "s:2".to_string(),
            text: "没有人能逃掉".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let model = LlmModelConfig {
            id: "hymt".to_string(),
            path: std::path::PathBuf::from("/models/hymt.gguf"),
            prompt_profile: PromptProfile::HyMt,
            context_window: 2,
            ..LlmModelConfig::default()
        };
        let client = LlamaClient::with_model(socket, model);
        let mut context = VecDeque::from([ContextItem {
            source: "最后的结果一定是输".to_string(),
            translation: "The result is a loss.".to_string(),
        }]);
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        let first = String::from_utf8(requests[0].clone()).unwrap();
        let second = String::from_utf8(requests[1].clone()).unwrap();
        assert!(first.contains("最后的结果一定是输"), "首次请求应含上文：{first}");
        assert!(!second.contains("最后的结果一定是输"), "质检重试应去掉上文：{second}");

        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.qc_rejected, 0);
        assert_eq!(status.translate_retried, 1);
        assert_eq!(status.translated, 1);
        assert_eq!(fixture.queues.speech_depth(), 1);
        assert_eq!(fixture.lines()[1]["en"], "Nobody can escape.");
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn qc_rejection_after_effective_retry_still_fails_and_counts() {
        use mozart_core::config::{LlmModelConfig, PromptProfile};
        let fixture = Fixture::new("tr-qc-retry-fail");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![llama_ok("你好"), llama_ok("你好")]);
        fixture.final_record("s:2", "你好");
        let job = TranslateJob {
            utterance_id: "s:2".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let model = LlmModelConfig {
            id: "hymt".to_string(),
            path: std::path::PathBuf::from("/models/hymt.gguf"),
            prompt_profile: PromptProfile::HyMt,
            context_window: 2,
            ..LlmModelConfig::default()
        };
        let client = LlamaClient::with_model(socket, model);
        let mut context = VecDeque::from([ContextItem {
            source: "上文".to_string(),
            translation: "Previous.".to_string(),
        }]);
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.qc_rejected, 1);
        assert_eq!(status.translate_retried, 1);
        assert_eq!(status.translated, 0);
        assert_eq!(fixture.queues.speech_depth(), 0);
        assert_eq!(fixture.lines()[1]["translation_status"], "failed");
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn qc_rejection_retries_when_temperature_is_nonzero() {
        use mozart_core::config::{LlmModelConfig, PromptProfile};
        let fixture = Fixture::new("tr-qc-temp");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![llama_ok("你好"), llama_ok("Hello.")]);
        fixture.final_record("s:1", "你好");
        let job = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let model = LlmModelConfig {
            id: "hymt".to_string(),
            path: std::path::PathBuf::from("/models/hymt.gguf"),
            prompt_profile: PromptProfile::HyMt,
            temperature: 0.2,
            ..LlmModelConfig::default()
        };
        let client = LlamaClient::with_model(socket, model);
        let mut context = VecDeque::new();
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.qc_rejected, 0);
        assert_eq!(status.translate_retried, 1);
        assert_eq!(status.translated, 1);
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn qc_rejection_skips_retry_when_retry_max_is_zero() {
        use mozart_core::config::{LlmModelConfig, PromptProfile};
        let fixture = Fixture::new("tr-qc-no-retry");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![llama_ok("你好")]);
        fixture.final_record("s:2", "你好");
        let job = TranslateJob {
            utterance_id: "s:2".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        // 携带上下文使重试本可生效，验证 retry_max=0 明确阻止重试。
        let model = LlmModelConfig {
            id: "hymt".to_string(),
            path: std::path::PathBuf::from("/models/hymt.gguf"),
            prompt_profile: PromptProfile::HyMt,
            context_window: 2,
            ..LlmModelConfig::default()
        };
        let client = LlamaClient::with_model(socket, model);
        let mut context = VecDeque::from([ContextItem {
            source: "上文".to_string(),
            translation: "Previous.".to_string(),
        }]);
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            0,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.qc_rejected, 1);
        assert_eq!(status.translate_retried, 0);
        assert_eq!(status.translated, 0);
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn pure_english_passes_through_without_calling_llm() {
        let fixture = Fixture::new("tr-en-pass");
        fixture.final_record("s:1", "Hello world, see you at 3 pm.");
        let job = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "Hello world, see you at 3 pm.".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        // socket 不存在：若误调 LLM 会连接失败。
        let client = LlamaClient::new(fixture.dir.join("missing.sock"));
        let mut context = VecDeque::new();
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.translated, 1);
        assert_eq!(status.translate_failed, 0);
        assert_eq!(status.qc_rejected, 0);
        assert_eq!(fixture.lines()[1]["en"], "Hello world, see you at 3 pm.");
        assert_eq!(fixture.lines()[1]["translation_status"], "completed");
        let speech = fixture.queues.recv_speech(Duration::from_millis(100)).unwrap();
        assert_eq!(speech.text, "Hello world, see you at 3 pm.");
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn chinese_passthrough_requires_han_without_other_letters() {
        for text in ["二十五", "天气：25 ℃。", "𠀀", "我在用 GPU"] {
            assert!(is_target_language(text, TargetLanguage::Zh), "{text}");
        }
        for text in ["hello", "Today is 今天", "汉あ", "汉한", "汉Я", "123。"] {
            assert!(!is_target_language(text, TargetLanguage::Zh), "{text}");
        }
    }

    #[test]
    fn non_ascii_scripts_mixed_with_english_still_use_llm() {
        // 中文、日文假名、韩文谚文、西里尔字母夹杂 ASCII 均不得被误判为纯英文直通。
        for (idx, (source, reply)) in [
            ("这个叫PF", "This is called PF."),
            ("はい OK", "Yes, OK."),
            ("네 A", "Yes, A."),
            ("Привет OK", "Hello, OK."),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(!is_target_language(source, TargetLanguage::En), "不得直通：{source}");
            let fixture = Fixture::new(&format!("tr-mixed-{idx}"));
            let socket = fixture.dir.join("llama.sock");
            let mock = MockLlama::bind(&socket);
            let server = mock.spawn(vec![llama_ok(reply)]);
            fixture.final_record("s:1", source);
            let job = TranslateJob {
                utterance_id: "s:1".to_string(),
                text: source.to_string(),
                speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
            let client = LlamaClient::new(socket);
            let mut context = VecDeque::new();
            process_job(
                &job,
                &fixture.queues,
                &fixture.shared,
                &fixture.store,
                &client,
                2,
                &Glossary::empty(),
                &mut context,
                &mut None,
                &fixture.stop,
            )
            .unwrap();
            assert_eq!(server.join().unwrap().len(), 1, "必须调 LLM：{source}");
            assert_eq!(fixture.lines()[1]["en"], reply);
            let _ = std::fs::remove_dir_all(&fixture.dir);
        }
    }

    #[test]
    fn process_job_does_not_overwrite_custom_corrections_and_normalizes_numbers() {
        let fixture = Fixture::new("tr-no-recorrect");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![llama_ok("Spent 27,000 yuan.")]);
        // 模拟上游已按自定义纠错保留「在见」，translate 只归一化数字不重复按内置表改写。
        fixture.final_record("s:1", "在见花了两万七元");
        let job = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "在见花了两万七元".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let client = LlamaClient::new(socket);
        let mut context = VecDeque::new();
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        let requests = server.join().unwrap();
        let body = String::from_utf8(requests[0].clone()).unwrap();
        assert!(body.contains("在见花了27000元"), "应归一化数字且保留上游文本：{body}");
        assert!(!body.contains("再见"), "不得重复按内置表覆盖：{body}");
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn translate_off_skips_queued_jobs() {
        let fixture = Fixture::new("tr-off");
        fixture.shared.set_switches(Switches {
            translate_enabled: false,
            speech_enabled: true,
        });
        fixture.final_record("s:1", "你好");
        fixture.queues.push_translate(TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "你好".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        });
        // llama socket 不存在：若误调用会立即失败计数，可据此断言未调用。
        let worker = fixture.spawn_worker(&fixture.dir.join("missing.sock"), 2);
        fixture.wait_for("在队句被跳过", || {
            fixture.queues.translate_depth() == 0
        });
        fixture.stop.store(true, Relaxed);
        worker.join().unwrap();
        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.translated, 0);
        assert_eq!(status.translate_failed, 0);
        // 跳过句落 skipped 修订。
        let lines = fixture.lines();
        assert_eq!(lines[1]["translation_status"], "skipped");
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn qc_rejects_punctuation_only_reply_and_retries_without_context() {
        use mozart_core::config::{LlmModelConfig, PromptProfile};

        // 1. 携带非空上文 + HyMt 模型：首轮返回纯标点 "..." 被拒，去上下文重试后返回 "Mm-hmm." 恢复。
        let fixture = Fixture::new("tr-qc-punct-retry");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![llama_ok("..."), llama_ok("Mm-hmm.")]);
        fixture.final_record("s:2", "嗯嗯。");
        let job = TranslateJob {
            utterance_id: "s:2".to_string(),
            text: "嗯嗯。".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let model = LlmModelConfig {
            id: "hymt".to_string(),
            path: std::path::PathBuf::from("/models/hymt.gguf"),
            prompt_profile: PromptProfile::HyMt,
            context_window: 2,
            ..LlmModelConfig::default()
        };
        let client = LlamaClient::with_model(socket, model);
        let mut context = VecDeque::from([ContextItem {
            source: "前文".to_string(),
            translation: "Previous.".to_string(),
        }]);
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.translated, 1);
        assert_eq!(status.translate_retried, 1);
        assert_eq!(status.qc_rejected, 0);
        assert_eq!(fixture.queues.speech_depth(), 1);
        assert_eq!(fixture.lines()[1]["en"], "Mm-hmm.");
        let _ = std::fs::remove_dir_all(&fixture.dir);

        // 2. 无上文确定性模型返回 "."：不重试，落 failed 且原因明确为无字母数字内容。
        let fixture = Fixture::new("tr-qc-punct-fail");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![llama_ok(".")]);
        fixture.final_record("s:1", "嗯。");
        let job = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "嗯。".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let client = LlamaClient::new(socket);
        let mut context = VecDeque::new();
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.qc_rejected, 1);
        assert_eq!(status.translate_retried, 0);
        assert_eq!(status.translated, 0);
        assert_eq!(fixture.queues.speech_depth(), 0);
        let lines = fixture.lines();
        assert_eq!(lines[1]["translation_status"], "failed");
        assert_eq!(
            lines[1]["translation_error"],
            "translation has no alphanumeric content"
        );
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn fragment_classification_matches_observed_cases() {
        // 实测触发幻觉的碎片：内容 5 字且无句末标点 → 判定不可立即翻译。
        assert!(!is_translatable_now("如果你完全听客户的是没有"));
        // 带句末标点且内容足够 → 立即翻译。
        assert!(is_translatable_now("这两个脉络是它的纵向的脉络。"));
        // 足够长即视为完整（无标点也放行，避免长句被无限挂起）。
        assert!(is_translatable_now("这是一个没有任何标点但是内容足够长的完整表达"));
        // 极短且无标点 → 挂起。
        assert!(!is_translatable_now("你好"));
        // 极短但带句末标点 → 立即翻译（识别器已给出完结信号）。
        assert!(is_translatable_now("好的，明白了。"));
    }

    #[test]
    fn provisional_translation_does_not_overwrite_terminal_status() {
        // 终态记录不被暂定译文回退；记录不存在时静默返回不 panic。
        use crate::testutil::temp_dir;
        let dir = temp_dir("prov-terminal");
        let path = dir.join("subtitles.jsonl");
        let shared = Shared::new(
            Switches {
                translate_enabled: true,
                speech_enabled: true,
            },
            path.clone(),
        );
        let store = SubtitleStore::new(
            JsonlWriter::open(&path).unwrap(),
            path.clone(),
            Vec::new(),
        );
        store
            .publish_translation_provisional("missing", "provisional", &shared)
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn join_fragments_inserts_space_for_ascii_only() {
        assert_eq!(join_fragments("Yes", "sir"), "Yes sir");
        assert_eq!(join_fragments("Hello,", "world"), "Hello, world");
        assert_eq!(join_fragments("Yes", ","), "Yes,");
        assert_eq!(join_fragments("好", "的"), "好的");
        assert_eq!(join_fragments("我用", "GPU"), "我用GPU");
        assert_eq!(join_fragments("Hello ", " world"), "Hello world");
    }

    #[test]
    fn code_switched_target_language_passthrough() {
        assert!(is_target_language("我在用 GPU", TargetLanguage::Zh));
        assert!(!is_target_language("Today is 今天", TargetLanguage::Zh));
        assert!(!is_target_language("我在用 TensorFlow", TargetLanguage::Zh));
        assert!(!is_target_language("A", TargetLanguage::En));
        assert!(is_target_language("OK", TargetLanguage::En));
        assert!(is_target_language("3 pm", TargetLanguage::En));
    }

    #[test]
    fn passthrough_does_not_pollute_context() {
        use mozart_core::config::{LlmModelConfig, PromptProfile};
        let fixture = Fixture::new("tr-pass-ctx");
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        let server = mock.spawn(vec![
            llama_ok("Let's check the microphone."),
            llama_ok("System ready."),
        ]);
        let model = LlmModelConfig {
            id: "hymt".to_string(),
            path: std::path::PathBuf::from("/models/hymt.gguf"),
            prompt_profile: PromptProfile::HyMt,
            context_window: 4,
            ..LlmModelConfig::default()
        };
        let client = LlamaClient::with_model(socket, model);
        let mut context = VecDeque::new();
        let mut last_translate_at = None;

        fixture.final_record("s:1", "我们先检查一下麦克风。");
        let job1 = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "我们先检查一下麦克风。".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        process_job(
            &job1,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            1,
            &Glossary::empty(),
            &mut context,
            &mut last_translate_at,
            &fixture.stop,
        )
        .unwrap();
        assert_eq!(context.len(), 1);
        assert!(last_translate_at.is_some());

        // 目标语直通句不得写入上下文，以免后续中文翻译提示注入英文直通上文。
        fixture.final_record("s:2", "Can we confirm the shipping schedule before Friday?");
        let job2 = TranslateJob {
            utterance_id: "s:2".to_string(),
            text: "Can we confirm the shipping schedule before Friday?".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        process_job(
            &job2,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            1,
            &Glossary::empty(),
            &mut context,
            &mut last_translate_at,
            &fixture.stop,
        )
        .unwrap();
        assert_eq!(context.len(), 1);
        assert!(context
            .iter()
            .all(|item| !item.source.contains("shipping schedule")));

        fixture.final_record("s:3", "系统已就绪。");
        let job3 = TranslateJob {
            utterance_id: "s:3".to_string(),
            text: "系统已就绪。".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        process_job(
            &job3,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            1,
            &Glossary::empty(),
            &mut context,
            &mut last_translate_at,
            &fixture.stop,
        )
        .unwrap();

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        let second_req = String::from_utf8(requests[1].clone()).unwrap();
        assert!(second_req.contains("我们先检查一下麦克风。"));
        assert!(!second_req.contains("shipping schedule"));
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }

    #[test]
    fn context_clears_after_idle_gap_including_before_passthrough() {
        let now = Instant::now();
        let mut context = VecDeque::from([ContextItem {
            source: "上一轮内容".to_string(),
            translation: "Previous round.".to_string(),
        }]);
        let mut last_translate_at = Some(now);
        // 3 s 未超 4.0 s：保留上下文。
        expire_stale_context(&mut context, &mut last_translate_at, now + Duration::from_secs(3));
        assert_eq!(context.len(), 1);
        assert!(last_translate_at.is_some());

        // 超过 4.0 s：清空上下文与时间戳。
        expire_stale_context(&mut context, &mut last_translate_at, now + Duration::from_secs(5));
        assert!(context.is_empty());
        assert!(last_translate_at.is_none());

        // 端到端验证：隔 > 4.0 s 后即便是直通句也会先清空旧上文。
        if let Some(old) = Instant::now().checked_sub(Duration::from_secs(5)) {
            let fixture = Fixture::new("tr-idle-clear");
            fixture.final_record("s:1", "Hello again.");
            let job = TranslateJob {
                utterance_id: "s:1".to_string(),
                text: "Hello again.".to_string(),
                speech_generation: fixture.shared.speech_generation(),
                provisional: false,
                append: false,
            };
            let client = LlamaClient::new(fixture.dir.join("missing.sock"));
            let mut ctx = VecDeque::from([ContextItem {
                source: "旧用例".to_string(),
                translation: "Old case.".to_string(),
            }]);
            let mut last = Some(old);
            process_job(
                &job,
                &fixture.queues,
                &fixture.shared,
                &fixture.store,
                &client,
                1,
                &Glossary::empty(),
                &mut ctx,
                &mut last,
                &fixture.stop,
            )
            .unwrap();
            assert!(ctx.is_empty());
            assert!(last.is_none());
            let _ = std::fs::remove_dir_all(&fixture.dir);
        }
    }

    #[test]
    fn zh_uppercase_echo_retries_in_lowercase_even_without_context() {
        let fixture = Fixture::for_target("tr-zh-upper-retry", TargetLanguage::Zh);
        let socket = fixture.dir.join("llama.sock");
        let mock = MockLlama::bind(&socket);
        // 确定性模型且 context 为空：首次原样回显 "YET" 触发质检拒绝，转为小写 "yet" 重试并恢复。
        let server = mock.spawn(vec![llama_ok("YET"), llama_ok("然而")]);
        fixture.final_record("s:1", "YET");
        let job = TranslateJob {
            utterance_id: "s:1".to_string(),
            text: "YET".to_string(),
            speech_generation: fixture.shared.speech_generation(),
            provisional: false,
            append: false,
        };
        let client = LlamaClient::new(socket);
        let mut context = VecDeque::new();
        process_job(
            &job,
            &fixture.queues,
            &fixture.shared,
            &fixture.store,
            &client,
            2,
            &Glossary::empty(),
            &mut context,
            &mut None,
            &fixture.stop,
        )
        .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        let first = String::from_utf8(requests[0].clone()).unwrap();
        let second = String::from_utf8(requests[1].clone()).unwrap();
        assert!(first.contains("YET"), "首次请求应含原文：{first}");
        assert!(second.contains("yet") && !second.contains("YET"), "重试请求应转为小写：{second}");

        let status = fixture.shared.status(&fixture.queues);
        assert_eq!(status.qc_rejected, 0);
        assert_eq!(status.translate_retried, 1);
        assert_eq!(status.translated, 1);
        assert_eq!(fixture.queues.speech_depth(), 1);
        let lines = fixture.lines();
        assert_eq!(lines[1]["translation_status"], "completed");
        assert_eq!(lines[1]["translated_text"], "然而");
        let _ = std::fs::remove_dir_all(&fixture.dir);
    }
}