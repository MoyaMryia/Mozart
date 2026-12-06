//! 进程内测试：线程交接、队列满丢弃、SIGTERM 收尾、输出断连补发。
//! 识别器用假实现经 run_with 注入；socket 用真实临时路径，事件按 JSON 校验。
//! 停止标志每用例独立（'static 泄漏），并行用例互不置位；操纵全局 STOP 的
//! 用例用互斥锁串行（同 pre 的纪律）。

use crate::decoder::{self, Decoder, TurnTuning, MAX_UTTERANCE_FRAMES};
use crate::event::{
    Event, FINAL, PARTIAL, REFINED, REVIEW_COMPLETED, REVIEW_FAILED, REVIEW_SKIPPED,
};
use crate::ffi::{OfflineRecognizer, Recognizer, Stream, TokenPiece};
use crate::output::{self, EventListener};
use crate::receiver::{self, Inbox};
use crate::review::{self, ReviewJob};
use crate::state::Shared;
use mozart_core::dgram::FrameSocket;
use mozart_core::ring::Ring;
use mozart_core::{FrameMeta, InputFrame, INPUT_SAMPLES};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::decoder::FRAME_NS;

/// 每用例独立的停止标志：run_with 系列要求 &'static，泄漏换取隔离。
fn stop_flag() -> &'static AtomicBool {
    Box::leak(Box::new(AtomicBool::new(false)))
}

/// 用例独立临时目录（pid + 序号防并行碰撞）。
fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mozart-asr-test-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn zipformer_prefers_int8_per_component() {
    let dir = temp_dir("zipformer");
    let encoder = dir.join("encoder-epoch-99-avg-1.int8.onnx");
    let decoder = dir.join("decoder-epoch-99-avg-1.onnx");
    let joiner = dir.join("joiner-epoch-99-avg-1.int8.onnx");
    for path in [
        &encoder,
        &decoder,
        &joiner,
        &dir.join("encoder-epoch-99-avg-1.onnx"),
    ] {
        std::fs::File::create(path).unwrap();
    }

    for (component, expected) in [
        ("encoder", encoder),
        ("decoder", decoder),
        ("joiner", joiner),
    ] {
        assert_eq!(
            crate::ffi::zipformer_model_path(&dir, component).unwrap(),
            expected
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// 取证环境变量是进程级全局，相关用例必须串行，否则互相看到对方的文件。
static TRACE_ENV_LOCK: Mutex<()> = Mutex::new(());

fn frame_amp(idx: u32, amp: f32) -> InputFrame {
    let mut f = frame(idx);
    f.pcm = [amp; INPUT_SAMPLES];
    f
}

fn frame_amp_vad(idx: u32, amp: f32, vad_flag: u8) -> InputFrame {
    let mut f = frame_amp(idx, amp);
    f.meta.vad_flag = vad_flag;
    f
}

fn frame(idx: u32) -> InputFrame {
    InputFrame {
        meta: FrameMeta {
            pts_ns: idx as u64 * FRAME_NS,
            frame_idx: idx,
            vad_flag: 1,
            energy_db: 0,
            conf: 0,
            segment_id: 0,
        },
        pcm: [0.25; INPUT_SAMPLES],
    }
}

/// 轮询等待条件成立，超时失败（线程交接的确定性等待）。
fn wait_until(what: &str, timeout: Duration, pred: impl Fn() -> bool) {
    let deadline = Instant::now() + timeout;
    while !pred() {
        assert!(Instant::now() < deadline, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 收集通道中当前全部事件（发送方已释放后调用）。
fn events_now(rx: &Receiver<Event>) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

fn final_event(seq: u64) -> Event {
    Event::final_utterance(
        "teststart",
        seq,
        format!("在线{seq}"),
        Some(0),
        Some(FRAME_NS),
        true,
    )
}

fn review_job(seq: u64) -> ReviewJob {
    ReviewJob {
        final_event: final_event(seq),
        pcm: vec![0.1; review::MIN_REVIEW_SAMPLES],
    }
}

/// 构造 sockaddr_un（同 core 约定），供原始套接字与事件客户端使用。
fn sockaddr(path: &Path) -> (libc::sockaddr_un, libc::socklen_t) {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: sockaddr_un 可由全零位模式表示。
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    assert!(bytes.len() < addr.sun_path.len());
    for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1;
    (addr, len as libc::socklen_t)
}

/// 最小 SEQPACKET 事件客户端：连接 + 带超时收一条完整消息。
struct EventClient {
    fd: OwnedFd,
}

impl EventClient {
    fn connect(path: &Path) -> Self {
        // SAFETY: socket() 不访问其他内存。
        let raw =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
        assert!(raw >= 0, "socket: {}", io::Error::last_os_error());
        let (addr, len) = sockaddr(path);
        // SAFETY: fd 有效；addr 指向已初始化的 sockaddr_un。
        let rc = unsafe { libc::connect(raw, (&addr as *const libc::sockaddr_un).cast(), len) };
        assert_eq!(rc, 0, "connect: {}", io::Error::last_os_error());
        // SAFETY: raw 是刚创建且未复制的文件描述符。
        Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        }
    }

    fn recv(&self, timeout: Duration) -> io::Result<Vec<u8>> {
        let mut pollfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
        // SAFETY: pollfd 指向单个已初始化结构。
        let rc = unsafe { libc::poll(&mut pollfd, 1, ms) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if rc == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "事件等待超时"));
        }
        let mut buf = vec![0u8; 65536];
        // SAFETY: buf 有效且长度与传入一致。
        let n = unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(n as usize);
        Ok(buf)
    }
}

fn read_event(client: &EventClient) -> serde_json::Value {
    let bytes = client.recv(Duration::from_secs(2)).expect("读事件");
    serde_json::from_slice(&bytes).expect("事件是 JSON")
}

// ---------------------------------------------------------------------------
// 假识别器
// ---------------------------------------------------------------------------

/// 假流式识别器状态：句号从 1 起，reset 递增；记录收尾喂入的零样本与 finished。
struct FakeState {
    utterance: u64,
    fed: usize,
    tail_zeros: usize,
    finished: bool,
}

/// 每句文本「第N句」，喂满 frames_per_utterance 帧触发 endpoint。
struct FakeOnline {
    state: Arc<Mutex<FakeState>>,
    frames_per_utterance: usize,
}

impl FakeOnline {
    fn new(frames_per_utterance: usize) -> (Box<dyn Recognizer>, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState {
            utterance: 1,
            fed: 0,
            tail_zeros: 0,
            finished: false,
        }));
        (
            Box::new(Self {
                state: state.clone(),
                frames_per_utterance,
            }),
            state,
        )
    }
}

impl Recognizer for FakeOnline {
    fn create_stream(&self) -> Box<dyn Stream> {
        Box::new(FakeStream {
            state: self.state.clone(),
            frames_per_utterance: self.frames_per_utterance,
        })
    }
}

struct FakeStream {
    state: Arc<Mutex<FakeState>>,
    frames_per_utterance: usize,
}

impl Stream for FakeStream {
    fn accept_waveform(&mut self, samples: &[f32]) {
        let mut state = self.state.lock().unwrap();
        state.fed += 1;
        if samples.iter().all(|&sample| sample == 0.0) {
            state.tail_zeros += samples.len();
        } else {
            state.tail_zeros = 0;
        }
    }
    fn decode(&mut self) {}
    fn get_result(&self) -> String {
        format!("第{}句", self.state.lock().unwrap().utterance)
    }
    fn reset(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.utterance += 1;
        state.fed = 0;
    }
    fn is_endpoint(&self) -> bool {
        self.state.lock().unwrap().fed >= self.frames_per_utterance
    }
    fn input_finished(&mut self) {
        self.state.lock().unwrap().finished = true;
    }
}

/// 假离线识别器：固定文本，可配延迟；started 计数供测试等待首句开解码。
struct FakeOffline {
    text: String,
    delay: Duration,
    started: Arc<AtomicU64>,
}

impl FakeOffline {
    fn new(text: &str, delay: Duration) -> (Box<dyn OfflineRecognizer>, Arc<AtomicU64>) {
        let started = Arc::new(AtomicU64::new(0));
        (
            Box::new(Self {
                text: text.to_string(),
                delay,
                started: started.clone(),
            }),
            started,
        )
    }
}

impl OfflineRecognizer for FakeOffline {
    fn decode(&self, _samples: &[f32]) -> Result<String, String> {
        self.started.fetch_add(1, Relaxed);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        Ok(self.text.clone())
    }
}

// ---------------------------------------------------------------------------
// 解码线程
// ---------------------------------------------------------------------------

/// 注入当前用例的环境，不修改并行测试共用的进程环境。
fn parse_turn_env(vars: &[(&str, &str)]) -> Result<(TurnTuning, bool), String> {
    crate::parse_turn_tuning(|name| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, v)| (*v).into())
    })
}

#[test]
fn turn_tuning_defaults_and_independent_overrides() {
    let (defaults, overridden) = parse_turn_env(&[]).unwrap();
    assert!(!overridden);
    assert_eq!(
        (defaults.p_high, defaults.p_mid, defaults.mid_silence_frames),
        (0.8, 0.5, 15)
    );
    for (key, value, expected) in [
        ("MOZART_ASR_TURN_P_HIGH", "1", (1.0, 0.5, 15)),
        ("MOZART_ASR_TURN_P_MID", "0.8", (0.8, 0.8, 15)),
        ("MOZART_ASR_TURN_MID_SILENCE_FRAMES", "1", (0.8, 0.5, 1)),
        ("MOZART_ASR_TURN_MID_SILENCE_FRAMES", "200", (0.8, 0.5, 200)),
        ("MOZART_ASR_TURN_P_HIGH", "0.8", (0.8, 0.5, 15)),
    ] {
        let (t, overridden) = parse_turn_env(&[(key, value)]).unwrap();
        assert!(overridden);
        assert_eq!((t.p_high, t.p_mid, t.mid_silence_frames), expected);
    }
}

#[test]
fn turn_tuning_rejects_invalid_overrides() {
    for (key, value, range) in [
        ("MOZART_ASR_TURN_P_HIGH", "1.5", "(0.0, 1.0]"),
        ("MOZART_ASR_TURN_P_HIGH", "NaN", "(0.0, 1.0]"),
        ("MOZART_ASR_TURN_P_MID", "0", "(0.0, 1.0]"),
        ("MOZART_ASR_TURN_MID_SILENCE_FRAMES", "0", "1..=200"),
        ("MOZART_ASR_TURN_MID_SILENCE_FRAMES", "201", "1..=200"),
        ("MOZART_ASR_TURN_MID_SILENCE_FRAMES", "", "1..=200"),
    ] {
        let err = parse_turn_env(&[(key, value)]).unwrap_err();
        assert!(
            err.contains(&format!("{key}={value:?}")) && err.contains(range),
            "{err}"
        );
    }
    let err = parse_turn_env(&[("MOZART_ASR_TURN_P_HIGH", "0.4")]).unwrap_err();
    assert!(
        err.contains("MOZART_ASR_TURN_P_MID=0.5") && err.contains("MOZART_ASR_TURN_P_HIGH=0.4"),
        "{err}"
    );
}

#[test]
fn decoder_turn_overrides_change_cut_frame() {
    // 无标点。相同概率下比较默认与覆盖：高阈值不等静音，中阈值等到指定帧数。
    let cases = [
        (None, 0.45, None),
        (Some(("MOZART_ASR_TURN_P_MID", "0.4")), 0.45, Some(15)),
        (None, 0.75, Some(15)),
        (Some(("MOZART_ASR_TURN_P_HIGH", "0.7")), 0.75, Some(0)),
        (
            Some(("MOZART_ASR_TURN_MID_SILENCE_FRAMES", "8")),
            0.75,
            Some(8),
        ),
    ];
    for (var, p, cut_after_quiet_frames) in cases {
        let (tuning, _) = parse_turn_env(var.as_slice()).unwrap();
        let (fake, _) = FakeOnline::new(usize::MAX);
        let shared = Arc::new(Shared::new("teststart".to_string()));
        let (tx, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
        let mut dec = Decoder::new(fake, None, tx, shared.clone(), tuning);
        let (mailbox, (results, rx)) = decoder::turn_channels();
        dec.enable_turn(mailbox, rx);
        for idx in 0..99 {
            dec.feed(frame(idx)).unwrap();
        }
        // 第 100 帧仍有声，随后是 15 帧静音。逐帧送入新概率，不复用旧结果。
        for quiet_frames in 0..=15 {
            let mut input = frame(99 + quiet_frames);
            if quiet_frames > 0 {
                input.pcm = [0.0; INPUT_SAMPLES];
            }
            results.send((0, p)).unwrap();
            dec.feed(input).unwrap();
            let expected = cut_after_quiet_frames.is_some_and(|n| quiet_frames >= n);
            assert_eq!(
                shared.status(0).finals,
                u64::from(expected),
                "{var:?}，静音 {quiet_frames} 帧"
            );
        }
    }
}

#[test]
fn decoder_endpoint_cuts_final_and_submits_review() {
    let (fake, _state) = FakeOnline::new(2);
    let (review_tx, review_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(
        fake,
        Some(review_tx),
        tx,
        shared.clone(),
        TurnTuning::default(),
    );

    dec.feed(frame(0)).unwrap();
    dec.feed(frame(1)).unwrap(); // endpoint → 第 1 句
    dec.feed(frame(2)).unwrap();
    dec.feed(frame(3)).unwrap(); // endpoint → 第 2 句
    drop(dec);

    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 2);
    assert_eq!(finals[0].seq, 1);
    assert_eq!(finals[0].utterance_id, "teststart:1");
    assert_eq!(finals[0].text, "第1句");
    assert_eq!(finals[0].audio_start_pts_ns, Some(0));
    assert_eq!(finals[0].audio_end_pts_ns, Some(2 * FRAME_NS));
    assert_eq!(finals[0].refinement_status.as_deref(), Some("pending"));
    // 第二句起点接在第一句之后（流复用，缓冲已清空）。
    assert_eq!(finals[1].seq, 2);
    assert_eq!(finals[1].utterance_id, "teststart:2");
    assert_eq!(finals[1].text, "第2句");
    assert_eq!(finals[1].audio_start_pts_ns, Some(2 * FRAME_NS));
    assert_eq!(finals[1].audio_end_pts_ns, Some(4 * FRAME_NS));

    // 整句 PCM 所有权移交复核：每句 2 帧。
    let job1 = review_rx.try_recv().unwrap();
    assert_eq!(job1.final_event.seq, 1);
    assert_eq!(job1.pcm.len(), 2 * INPUT_SAMPLES);
    let job2 = review_rx.try_recv().unwrap();
    assert_eq!(job2.final_event.seq, 2);
    assert!(review_rx.try_recv().is_err());
    assert_eq!(shared.status(0).finals, 2);
}

#[test]
fn decoder_smart_turn_mailbox_keeps_only_latest_request_and_decides_per_frame() {
    let (fake, _) = FakeOnline::new(1);
    let (events, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(fake, None, events, shared.clone(), TurnTuning::default());
    let mailbox = Arc::new((Mutex::new(None), AtomicBool::new(false)));
    let (results, rx) = mpsc::channel();
    dec.enable_turn(mailbox, rx);

    // 不消费信箱：每次投递覆盖旧请求，信箱只留最后一次（latest-value 语义）。
    for idx in 0..120 {
        dec.feed(frame(idx)).unwrap();
    }
    assert_eq!(dec.turn_pending_tail_len(), Some(120 * INPUT_SAMPLES));
    results.send((0, 0.9)).unwrap();
    results.send((0, 0.6)).unwrap();
    dec.feed(frame(120)).unwrap(); // 只取最新概率（0.6），此时没有停顿。
    for idx in 121..136 {
        let mut quiet = frame(idx);
        quiet.pcm = [0.0; INPUT_SAMPLES];
        dec.feed(quiet).unwrap();
    }
    assert_eq!(shared.status(0).finals, 0); // 后来的静音不复用旧概率。
    results.send((0, 0.6)).unwrap();
    let mut quiet = frame(136);
    quiet.pcm = [0.03125; INPUT_SAMPLES];
    dec.feed(quiet).unwrap();
    assert_eq!(shared.status(0).finals, 1);

    // 迟到的上一句结果不能污染新句；最后一帧没有触发切句，靠输入结束收尾。
    results.send((0, 1.0)).unwrap();
    dec.feed(frame(137)).unwrap();
    dec.finish_utterance();
    assert_eq!(shared.status(0).finals, 2);
}

#[test]
fn decoder_turn_trace_is_opt_in_and_appends_jsonl() {
    let dir = temp_dir("turn-trace");
    let path = dir.join("cuts.jsonl");
    // 只在子进程设置环境变量，其他并行用例的 Decoder 不会打开本文件。
    let run = |trace_path: Option<&Path>| {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.current_dir(&dir).args([
            "--exact",
            "tests::decoder_smart_turn_mailbox_keeps_only_latest_request_and_decides_per_frame",
            "--nocapture",
        ]);
        cmd.env_remove("MOZART_ASR_TURN_TRACE");
        if let Some(path) = trace_path {
            cmd.env("MOZART_ASR_TURN_TRACE", path);
        }
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        let cuts: Vec<_> = stderr
            .lines()
            .filter(|line| line.starts_with("mozart-asr: cut reason="))
            .collect();
        assert_eq!(
            cuts,
            [
                "mozart-asr: cut reason=st_p_mid_silence frames=137 silence=16",
                "mozart-asr: cut reason=input_finished frames=1 silence=0",
            ]
        );
        stderr
    };
    run(None);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    // 目录不能作为追加文件打开；两次切句都成功，且只报告一次打开失败。
    assert_eq!(run(Some(&dir)).matches("无法打开切句取证文件").count(), 1);

    std::fs::write(&path, "{}\n").unwrap();
    run(Some(&path));
    let rows: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0], serde_json::json!({}));
    let row = &rows[1];
    assert_eq!(row["reason"], "st_p_mid_silence");
    assert_eq!(row["frames"], 137);
    assert_eq!(row["dur_s"], 2.74);
    assert_eq!(row["p_last"], 0.6_f32 as f64);
    assert_eq!(row["p_min"], 0.6_f32 as f64);
    assert_eq!(row["p_max"], 0.9_f32 as f64);
    assert_eq!(row["trailing_silence"], 16);
    assert_eq!(row["silence_s"], 0.32);
    assert_eq!(row["cut_rms"], 0.03125);
    let speech_rms = row["speech_rms"].as_f64().unwrap();
    assert!(speech_rms > 0.03125 && speech_rms <= 0.25);
    assert!((row["rms_ratio"].as_f64().unwrap() - 0.03125 / speech_rms).abs() < 1e-6);
    assert_eq!(row["text_chars"], 3);
    let tail = &rows[2];
    assert_eq!(tail["reason"], "input_finished");
    assert_eq!(tail["frames"], 1);
    assert_eq!(tail["trailing_silence"], 0);
    for key in ["p_last", "p_min", "p_max", "cut_rms", "rms_ratio"] {
        assert_eq!(tail.get(key), Some(&serde_json::Value::Null), "{key}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn decoder_smart_turn_disconnect_restores_endpoint_on_next_frame() {
    let (fake, _) = FakeOnline::new(1);
    let (events, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(fake, None, events, shared.clone(), TurnTuning::default());
    let mailbox = Arc::new((Mutex::new(None), AtomicBool::new(false)));
    let (results, rx) = mpsc::channel();
    dec.enable_turn(mailbox, rx);
    dec.feed(frame(0)).unwrap();
    assert_eq!(shared.status(0).finals, 0);
    drop(results);
    dec.feed(frame(1)).unwrap();
    assert_eq!(shared.status(0).finals, 1);
}

#[test]
fn decoder_partial_throttled_and_deduplicated() {
    let (fake, _state) = FakeOnline::new(1000);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(fake, None, tx, shared, TurnTuning::default());

    // 首帧距构造 ≥ 100 ms 才发 partial。
    std::thread::sleep(Duration::from_millis(110));
    dec.feed(frame(0)).unwrap();
    let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(event.kind, PARTIAL);
    assert_eq!(event.seq, 1);
    assert_eq!(event.utterance_id, "teststart:1");
    assert_eq!(event.text, "第1句");
    assert!(event.refinement_status.is_none());

    // 节流窗口内同文本：不发。
    dec.feed(frame(1)).unwrap();
    assert!(rx.try_recv().is_err());
    // 窗口外同文本：去重不发。
    std::thread::sleep(Duration::from_millis(110));
    dec.feed(frame(2)).unwrap();
    assert!(rx.try_recv().is_err());
}

#[test]
fn decoder_utterance_cap_is_fatal() {
    let (fake, _state) = FakeOnline::new(usize::MAX); // 永不 endpoint
    let ring = Arc::new(Ring::new(MAX_UTTERANCE_FRAMES + 16));
    for idx in 0..=(MAX_UTTERANCE_FRAMES as u32) {
        ring.push(Inbox::Frame(frame(idx)));
    }
    let (tx, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let dec = Decoder::new(fake, None, tx, shared, TurnTuning::default());
    let result = decoder::run_with(dec, ring, stop_flag());
    let message = result.unwrap_err();
    assert!(message.contains("1500"), "致命错误应带上限：{message}");
}

#[test]
fn sigterm_flush_feeds_silence_and_cuts_final() {
    let (fake, state) = FakeOnline::new(1000); // 不 endpoint，靠收尾切句
    let ring = Arc::new(Ring::new(8));
    ring.push(Inbox::Frame(frame(0)));
    ring.push(Inbox::Frame(frame(1)));
    let (review_tx, review_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let stop = stop_flag();
    let worker_shared = shared.clone();
    let handle = std::thread::spawn(move || {
        let dec = Decoder::new(
            fake,
            Some(review_tx),
            tx,
            worker_shared,
            TurnTuning::default(),
        );
        decoder::run_with(dec, ring, stop)
    });

    wait_until("解码消费两帧", Duration::from_secs(2), || {
        state.lock().unwrap().fed >= 2
    });
    stop.store(true, Relaxed);
    handle.join().unwrap().unwrap();

    // 收尾喂 0.3 s 静音（4800 零样本）并标记输入结束。
    let state = state.lock().unwrap();
    assert_eq!(state.tail_zeros, 4800);
    assert!(state.finished);
    drop(state);

    let events = events_now(&rx);
    let final_event = events.iter().find(|e| e.kind == FINAL).expect("收尾 final");
    assert_eq!(final_event.seq, 1);
    assert_eq!(final_event.text, "第1句");
    // 静音只喂识别器，不进句音频。
    let job = review_rx.try_recv().unwrap();
    assert_eq!(job.pcm.len(), 2 * INPUT_SAMPLES);
    assert_eq!(shared.status(0).state, "idle");
}

#[test]
fn decoder_empty_pcm_finish_marks_review_disabled() {
    let (fake, _state) = FakeOnline::new(1);
    let (review_tx, review_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(fake, Some(review_tx), tx, shared, TurnTuning::default());

    // 首帧 endpoint 切句并消耗掉所有句音频；随后喂静音收尾若再切出残余文本（空 PCM），
    // 不得发出 refinement_status = pending 的挂起事件。
    dec.feed(frame(0)).unwrap();
    dec.finish_utterance();

    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 2);
    assert_eq!(finals[0].refinement_status.as_deref(), Some("pending"));
    assert_eq!(finals[1].refinement_status.as_deref(), Some("disabled"));
    assert_eq!(review_rx.try_recv().unwrap().final_event.seq, 1);
    assert!(review_rx.try_recv().is_err());
}

// ---------------------------------------------------------------------------
// SAVA 连续软切
// ---------------------------------------------------------------------------

/// 脚本化 token 流：喂满 `at` 帧后吐出该 token；reset 与吐出的 token 都计数。
struct ScriptedRecognizer {
    script: Arc<Vec<(usize, String, f32)>>,
    resets: Arc<AtomicU64>,
}

struct ScriptedStream {
    script: Arc<Vec<(usize, String, f32)>>,
    resets: Arc<AtomicU64>,
    fed: usize,
    released: usize,
}

impl Recognizer for ScriptedRecognizer {
    fn create_stream(&self) -> Box<dyn Stream> {
        Box::new(ScriptedStream {
            script: self.script.clone(),
            resets: self.resets.clone(),
            fed: 0,
            released: 0,
        })
    }
}

impl Stream for ScriptedStream {
    fn accept_waveform(&mut self, _samples: &[f32]) {
        self.fed += 1;
        while self.released < self.script.len() && self.script[self.released].0 <= self.fed {
            self.released += 1;
        }
    }
    fn decode(&mut self) {}
    fn get_result(&self) -> String {
        self.get_result_tokens().text
    }
    fn get_result_tokens(&self) -> crate::ffi::StreamResult {
        let tokens: Vec<TokenPiece> = self.script[..self.released]
            .iter()
            .map(|(_, text, ts)| TokenPiece {
                text: text.clone(),
                timestamp_s: *ts,
            })
            .collect();
        let text: String = tokens.iter().map(|token| token.text.as_str()).collect();
        crate::ffi::StreamResult { text, tokens }
    }
    fn reset(&mut self) {
        self.resets.fetch_add(1, Relaxed);
        self.fed = 0;
        self.released = 0;
    }
    fn is_endpoint(&self) -> bool {
        false
    }
    fn input_finished(&mut self) {}
}

/// 脚本化 SAVA：每两次 20 ms 调用推进一个 40 ms 模型帧并返回固定概率。
struct ScriptedTurn {
    probability: f32,
    pushes: usize,
}

impl crate::sava::TurnModel for ScriptedTurn {
    fn push(&mut self, _frame: &[f32; INPUT_SAMPLES]) -> Result<Option<f32>, String> {
        self.pushes += 1;
        Ok(self.pushes.is_multiple_of(2).then_some(self.probability))
    }
    fn reset(&mut self) {}
}

/// 组装 sava 模式的解码器：脚本化 token 流 + 固定概率 + 复核队列。
fn sava_decoder(
    script: &[(usize, &str, f32)],
    probability: f32,
) -> (
    Decoder,
    Arc<Shared>,
    Arc<AtomicU64>,
    Receiver<Event>,
    Receiver<ReviewJob>,
) {
    let resets = Arc::new(AtomicU64::new(0));
    let recognizer: Box<dyn Recognizer> = Box::new(ScriptedRecognizer {
        script: Arc::new(
            script
                .iter()
                .map(|(at, text, ts)| (*at, text.to_string(), *ts))
                .collect(),
        ),
        resets: resets.clone(),
    });
    let (review_tx, review_rx) = mpsc::sync_channel::<ReviewJob>(4);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(
        recognizer,
        Some(review_tx),
        tx,
        shared.clone(),
        TurnTuning::default(),
    );
    dec.enable_sava(
        Box::new(ScriptedTurn {
            probability,
            pushes: 0,
        }),
        0.85,
    );
    (dec, shared, resets, rx, review_rx)
}

/// 喂帧直到句数达到 `finals`；超过 `frames` 帧仍未达到即失败。
fn feed_until_final(
    dec: &mut Decoder,
    shared: &Shared,
    frames: u32,
    finals: u64,
    amp: impl Fn(u32) -> f32,
) {
    for idx in 0..frames {
        dec.feed(frame_amp(idx, amp(idx))).unwrap();
        if shared.status(0).finals >= finals {
            return;
        }
    }
    panic!("等待第 {finals} 个 final 超时");
}

#[test]
fn sava_soft_cut_keeps_the_stream_and_slices_pcm_by_token_timestamp() {
    // 0.54 s 静音后触发，前瞻窗口到期时切在最后一个 token 的末尾（0.74 s → 第 37 帧）。
    let script = [
        (8, "你", 0.1),
        (18, "好", 0.3),
        (28, "世", 0.5),
        (38, "界", 0.7),
        (150, "下一", 2.9),
    ];
    let (mut dec, shared, resets, rx, review_rx) = sava_decoder(&script, 1.0);
    feed_until_final(
        &mut dec,
        &shared,
        200,
        1,
        |idx| {
            if idx < 80 {
                0.25
            } else {
                0.0
            }
        },
    );

    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 1);
    assert_eq!(finals[0].text, "你好世界");
    // 切点 0.7 s + TOKEN_TAIL_FRAMES → 0..40 帧归本句。
    let expect_frames = 35 + crate::segmenter::TOKEN_TAIL_FRAMES;
    assert_eq!(finals[0].audio_start_pts_ns, Some(0));
    assert_eq!(finals[0].audio_end_pts_ns, Some(expect_frames * FRAME_NS));
    let job = review_rx.try_recv().unwrap();
    assert_eq!(job.pcm.len(), expect_frames as usize * INPUT_SAMPLES);
    // 软切不立即复位连续流：识别器上下文与 SAVA 状态都保留。
    assert_eq!(resets.load(Relaxed), 0);

    // 切句后的 partial 只含未提交增量，不重复已切文本（有声续说不触发长静音兜底或空闲复位）。
    for idx in 80..145 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(110));
    for idx in 145..160 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    let events = events_now(&rx);
    let partials: Vec<&Event> = events.iter().filter(|e| e.kind == PARTIAL).collect();
    assert_eq!(
        partials.last().map(|event| event.text.as_str()),
        Some("下一"),
        "切句后的 partial 只含未提交增量"
    );
    assert_eq!(shared.status(0).finals, 1, "续说期间不应额外切句");
    assert_eq!(resets.load(Relaxed), 0, "续说期间应保持连续流不复位");
}

#[test]
fn sava_cut_defers_to_the_word_end_when_a_fragment_arrives() {
    // MOTHER 之后在静音期间补出 BOARD：切点顺延到整个词结束。
    let script = [
        (47, " I", 1.2),
        (52, " PULLED", 1.4),
        (57, " THE", 1.6),
        (105, " MOTHER", 2.0),
        (140, "BOARD", 2.06),
    ];
    let (mut dec, shared, resets, rx, review_rx) = sava_decoder(&script, 1.0);
    feed_until_final(&mut dec, &shared, 200, 1, |idx| {
        if idx < 105 {
            0.25
        } else {
            0.0
        }
    });

    let events = events_now(&rx);
    let final_event = events.iter().find(|e| e.kind == FINAL).expect("应有 final");
    assert_eq!(final_event.text, "I PULLED THE MOTHERBOARD");
    // 切点顺延到 2.06 s + TOKEN_TAIL_FRAMES，不落在 MOTHER 之后。
    let expect_frames = 103 + crate::segmenter::TOKEN_TAIL_FRAMES;
    assert_eq!(final_event.audio_end_pts_ns, Some(expect_frames * FRAME_NS));
    assert_eq!(
        review_rx.try_recv().unwrap().pcm.len(),
        expect_frames as usize * INPUT_SAMPLES
    );
    assert_eq!(resets.load(Relaxed), 0);
}

#[test]
fn sava_pure_silence_advances_at_the_cap_without_cutting() {
    let (mut dec, shared, resets, rx, _review_rx) = sava_decoder(&[], 0.0);
    // 纯静音期按空闲复位定期清理缓冲，不发空 final，也不触发 30 s 缓冲致命退出。
    for idx in 0..1200 {
        dec.feed(frame_amp(idx, 0.0)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 0);
    assert!(resets.load(Relaxed) >= 1, "纯静音期应复位连续流");
    let events = events_now(&rx);
    assert!(events.iter().all(|e| e.kind != FINAL));
}

#[test]
fn sava_non_silent_without_tokens_advances_at_the_cap_without_cutting() {
    let (mut dec, shared, resets, rx, _review_rx) = sava_decoder(&[], 0.0);
    // 持续非静音（如音乐/稳态噪声）但无 token：不触发空闲复位，满 20 s 上限走 AdvanceEmpty 前移复位。
    for idx in 0..1050 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 0);
    assert_eq!(resets.load(Relaxed), 1, "20 s 无 token 应经 AdvanceEmpty 复位 1 次");
    let events = events_now(&rx);
    assert!(events.iter().all(|e| e.kind != FINAL));
}

#[test]
fn sava_finish_utterance_flushes_remaining_tokens_and_pcm() {
    let script = [(1, "你", 0.1), (4, "好", 0.3), (7, "世", 0.5)];
    let (mut dec, shared, _, rx, review_rx) = sava_decoder(&script, 0.0);
    for idx in 0..50 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    dec.finish_utterance();

    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 1);
    assert_eq!(finals[0].text, "你好世");
    assert_eq!(finals[0].audio_end_pts_ns, Some(50 * FRAME_NS));
    assert_eq!(review_rx.try_recv().unwrap().pcm.len(), 50 * INPUT_SAMPLES);
    assert_eq!(shared.status(0).state, "idle");

    // 收尾后再喂帧会重建流，token 游标从零开始。
    dec.feed(frame_amp(50, 0.25)).unwrap();
    dec.finish_utterance();
    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 1);
    // 新流从脚本帧 0 重新计数：一帧输入加一次收尾静音只吐出「你」。
    assert_eq!(finals[0].text, "你");
    assert_eq!(finals[0].audio_start_pts_ns, Some(50 * FRAME_NS));
}

#[test]
fn sava_long_silence_fallback_cuts_short_phrase_and_preserves_stream_until_idle_reset() {
    // 2 个 token（< 4）且 SAVA 恒低（0.1）：靠长静音兜底在 ~1.0 s 内切句且不立即复位流（< 2.0 s），
    // 继续静音直到空闲阈值才复位。
    let script = [(8, "好", 0.1), (18, "的", 0.3)];
    let (mut dec, shared, resets, rx, review_rx) = sava_decoder(&script, 0.1);
    feed_until_final(&mut dec, &shared, 150, 1, |idx| {
        if idx < 25 {
            0.25
        } else {
            0.0
        }
    });

    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 1);
    assert_eq!(finals[0].text, "好的");
    let expect_frames = 15 + crate::segmenter::TOKEN_TAIL_FRAMES;
    assert_eq!(finals[0].audio_start_pts_ns, Some(0));
    assert_eq!(finals[0].audio_end_pts_ns, Some(expect_frames * FRAME_NS));
    assert_eq!(
        review_rx.try_recv().unwrap().pcm.len(),
        expect_frames as usize * INPUT_SAMPLES
    );
    assert_eq!(
        resets.load(Relaxed),
        0,
        "1.20 s 静音兜底切句（< 2.0 s 复位门）应保持连续流不复位"
    );
    // 继续喂静音满 3.0 s 空闲阈值后触发复位。
    for idx in 150..320 {
        dec.feed(frame_amp(idx, 0.0)).unwrap();
    }
    assert!(resets.load(Relaxed) >= 1, "持续静音达空闲门限后应复位连续流");
}

#[test]
fn sava_idle_silence_resets_stream_to_bound_leading_silence() {
    // 仅在收到非零人声后才按帧吐词的脚本流，用于模拟长时间纯静音后再开口的真实场景。
    struct SpeechTriggeredRecognizer {
        script: Arc<Vec<(usize, String, f32)>>,
        resets: Arc<AtomicU64>,
    }
    struct SpeechTriggeredStream {
        script: Arc<Vec<(usize, String, f32)>>,
        resets: Arc<AtomicU64>,
        fed: usize,
        speech_started: bool,
        speech_fed: usize,
        released: usize,
    }
    impl Recognizer for SpeechTriggeredRecognizer {
        fn create_stream(&self) -> Box<dyn Stream> {
            Box::new(SpeechTriggeredStream {
                script: self.script.clone(),
                resets: self.resets.clone(),
                fed: 0,
                speech_started: false,
                speech_fed: 0,
                released: 0,
            })
        }
    }
    impl Stream for SpeechTriggeredStream {
        fn accept_waveform(&mut self, samples: &[f32]) {
            self.fed += 1;
            if samples.iter().any(|&s| s.abs() > 0.05) {
                self.speech_started = true;
            }
            if self.speech_started {
                self.speech_fed += 1;
                while self.released < self.script.len()
                    && self.script[self.released].0 <= self.speech_fed
                {
                    self.released += 1;
                }
            }
        }
        fn decode(&mut self) {}
        fn get_result(&self) -> String {
            self.get_result_tokens().text
        }
        fn get_result_tokens(&self) -> crate::ffi::StreamResult {
            let offset_s = (self.fed.saturating_sub(self.speech_fed)) as f32 * 0.02;
            let tokens: Vec<TokenPiece> = self.script[..self.released]
                .iter()
                .map(|(_, text, ts)| TokenPiece {
                    text: text.clone(),
                    timestamp_s: offset_s + *ts,
                })
                .collect();
            let text: String = tokens.iter().map(|t| t.text.as_str()).collect();
            crate::ffi::StreamResult { text, tokens }
        }
        fn reset(&mut self) {
            self.resets.fetch_add(1, Relaxed);
            self.fed = 0;
            self.speech_started = false;
            self.speech_fed = 0;
            self.released = 0;
        }
        fn is_endpoint(&self) -> bool {
            false
        }
        fn input_finished(&mut self) {}
    }

    let resets = Arc::new(AtomicU64::new(0));
    let script = Arc::new(vec![
        (10, "你".to_string(), 0.2),
        (20, "好".to_string(), 0.4),
        (30, "世".to_string(), 0.6),
        (40, "界".to_string(), 0.8),
    ]);
    let recognizer: Box<dyn Recognizer> = Box::new(SpeechTriggeredRecognizer {
        script,
        resets: resets.clone(),
    });
    let (review_tx, review_rx) = mpsc::sync_channel::<ReviewJob>(4);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(
        recognizer,
        Some(review_tx),
        tx,
        shared.clone(),
        TurnTuning::default(),
    );
    dec.enable_sava(
        Box::new(ScriptedTurn {
            probability: 1.0,
            pushes: 0,
        }),
        0.85,
    );

    // 先经历 10 s（500 帧）纯静音，空闲静音复位应定期清空段前空白（保留 20 帧预卷，每 130 帧复一次）。
    for idx in 0..500 {
        dec.feed(frame_amp(idx, 0.0)).unwrap();
    }
    assert_eq!(resets.load(Relaxed), 3, "500 帧纯静音应在第 150/280/410 帧复位 3 次");
    assert_eq!(shared.status(0).finals, 0);

    // 从第 500 帧开口说一句（500..560 有声，之后静音），送复核的 PCM 不应夹带 10 s 空白。
    for idx in 500..700 {
        let amp = if idx < 560 { 0.25 } else { 0.0 };
        dec.feed(frame_amp(idx, amp)).unwrap();
        if shared.status(0).finals >= 1 {
            break;
        }
    }
    assert_eq!(shared.status(0).finals, 1);
    let events = events_now(&rx);
    let final_event = events.iter().find(|e| e.kind == FINAL).expect("应有 final");
    assert_eq!(final_event.text, "你好世界");
    // 第 410 帧复位时保留 20 帧预卷（origin = 390），句首音频起点为 390 帧（前导静音仅 2.2 s），而不是 0。
    assert_eq!(final_event.audio_start_pts_ns, Some(390 * FRAME_NS));
    let job = review_rx.try_recv().unwrap();
    assert!(
        job.pcm.len() <= 200 * INPUT_SAMPLES,
        "送复核 PCM 不应夹带 10 s 空白，实际 {} 帧",
        job.pcm.len() / INPUT_SAMPLES
    );
}

#[test]
fn sava_long_segment_silence_fallback_keeps_stream_when_pause_below_reset_threshold() {
    // 10 s 长段在 0.86 s 停顿（43 帧 < 60 帧复位门）处经长静音兜底切句：保持连续流不复位。
    let script = [
        (10, "这", 0.2),
        (200, "是", 4.0),
        (350, "长", 7.0),
        (440, "句", 8.8),
        (450, "的", 9.0),
    ];
    let (mut dec, shared, resets, rx, review_rx) = sava_decoder(&script, 0.15);
    feed_until_final(&mut dec, &shared, 560, 1, |idx| {
        if idx < 460 {
            0.25
        } else {
            0.0
        }
    });
    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 1);
    assert_eq!(finals[0].text, "这是长句的");
    let expect_frames = 450 + crate::segmenter::TOKEN_TAIL_FRAMES;
    assert_eq!(finals[0].audio_end_pts_ns, Some(expect_frames * FRAME_NS));
    assert_eq!(
        review_rx.try_recv().unwrap().pcm.len(),
        expect_frames as usize * INPUT_SAMPLES
    );
    assert_eq!(resets.load(Relaxed), 0, "静音未满 1.2 s 应保持连续流不复位");
}

#[test]
fn sava_idle_reset_fires_after_soft_cut_silence_and_skips_uncommitted_tokens() {
    // 软切后不立即复位，若随后持续静音满 3 s（无未提交 token）应空闲复位且不泄漏旧 token。
    let script = [
        (8, "你", 0.1),
        (18, "好", 0.3),
        (28, "世", 0.5),
        (38, "界", 0.7),
    ];
    let (mut dec, shared, resets, rx, _review_rx) = sava_decoder(&script, 1.0);
    feed_until_final(&mut dec, &shared, 200, 1, |idx| {
        if idx < 80 {
            0.25
        } else {
            0.0
        }
    });
    assert_eq!(resets.load(Relaxed), 0);
    let _ = events_now(&rx);
    // 再喂 120 帧静音，使累计静音满 150 帧触发空闲复位。
    for idx in 200..320 {
        dec.feed(frame_amp(idx, 0.0)).unwrap();
    }
    assert!(resets.load(Relaxed) >= 1, "软切后持续静音满 3 s 应触发空闲复位");
    let events = events_now(&rx);
    assert!(
        events.iter().all(|e| e.kind != PARTIAL && e.kind != FINAL),
        "空闲复位期间不得泄漏旧词"
    );
}

// ---------------------------------------------------------------------------
// 复核线程
// ---------------------------------------------------------------------------

#[test]
fn review_queue_full_marks_skipped() {
    let (fake, _state) = FakeOnline::new(1); // 每帧 endpoint
    let (review_tx, review_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(
        fake,
        Some(review_tx),
        tx,
        shared.clone(),
        TurnTuning::default(),
    );

    // 复核队列容量 2 且不消费：第 3 句队满标 skipped。
    for idx in 0..3 {
        dec.feed(frame(idx)).unwrap();
    }
    drop(dec);

    let events = events_now(&rx);
    let kinds: Vec<(&str, u64)> = events.iter().map(|e| (e.kind, e.seq)).collect();
    assert_eq!(
        kinds,
        vec![(FINAL, 1), (FINAL, 2), (FINAL, 3), (REFINED, 3)]
    );
    let skipped = &events[3];
    assert_eq!(skipped.refinement_status.as_deref(), Some(REVIEW_SKIPPED));
    assert!(skipped
        .refinement_error
        .as_deref()
        .unwrap()
        .contains("队列"));
    assert_eq!(shared.status(0).review_skipped, 1);
    assert_eq!(shared.status(0).finals, 3);
    // 前两句仍在队列，所有权已移交。
    assert_eq!(review_rx.try_recv().unwrap().final_event.seq, 1);
    assert_eq!(review_rx.try_recv().unwrap().final_event.seq, 2);
    assert!(review_rx.try_recv().is_err());
}

#[test]
fn review_load_failure_reports_each_utterance() {
    let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let worker_shared = shared.clone();
    let handle = std::thread::spawn(move || {
        review::run_with(
            job_rx,
            Err("模型加载失败".to_string()),
            tx,
            worker_shared,
            stop_flag(),
        )
    });
    job_tx.send(review_job(1)).unwrap();
    job_tx.send(review_job(2)).unwrap();
    drop(job_tx);
    handle.join().unwrap();

    let events = events_now(&rx);
    assert_eq!(events.len(), 2);
    for (event, seq) in events.iter().zip([1, 2]) {
        assert_eq!(event.kind, REFINED);
        assert_eq!(event.seq, seq);
        assert_eq!(event.refinement_status.as_deref(), Some(REVIEW_FAILED));
        assert_eq!(event.refinement_error.as_deref(), Some("模型加载失败"));
        // 在线文本保留。
        assert_eq!(event.text, format!("在线{seq}"));
    }
    let status = shared.status(0);
    assert_eq!(status.review_failed, 2);
    assert_eq!(status.last_error.as_deref(), Some("模型加载失败"));
}

#[test]
fn review_completed_event() {
    let (fake, _started) = FakeOffline::new("复核文本", Duration::ZERO);
    let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let worker_shared = shared.clone();
    let handle = std::thread::spawn(move || {
        review::run_with(job_rx, Ok(fake), tx, worker_shared, stop_flag())
    });
    job_tx.send(review_job(1)).unwrap();
    drop(job_tx);
    handle.join().unwrap();

    let events = events_now(&rx);
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.kind, REFINED);
    assert_eq!(event.refinement_status.as_deref(), Some(REVIEW_COMPLETED));
    assert_eq!(event.refined_text.as_deref(), Some("复核文本"));
    assert_eq!(event.text, "在线1");
    assert!(event.final_decode_ms.is_some());
    assert_eq!(shared.status(0).review_failed, 0);
}

#[test]
fn review_empty_text_is_failed() {
    let (fake, _started) = FakeOffline::new("", Duration::ZERO);
    let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let worker_shared = shared.clone();
    let handle = std::thread::spawn(move || {
        review::run_with(job_rx, Ok(fake), tx, worker_shared, stop_flag())
    });
    job_tx.send(review_job(1)).unwrap();
    drop(job_tx);
    handle.join().unwrap();

    let events = events_now(&rx);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].refinement_status.as_deref(), Some(REVIEW_FAILED));
    assert!(events[0].refinement_error.is_some());
    assert_eq!(shared.status(0).review_failed, 1);
}

#[test]
fn review_punctuation_only_text_is_failed() {
    for punct in ["。", "？..."] {
        let (fake, _started) = FakeOffline::new(punct, Duration::ZERO);
        let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
        let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
        let shared = Arc::new(Shared::new("teststart".to_string()));
        let worker_shared = shared.clone();
        let handle = std::thread::spawn(move || {
            review::run_with(job_rx, Ok(fake), tx, worker_shared, stop_flag())
        });
        job_tx.send(review_job(1)).unwrap();
        drop(job_tx);
        handle.join().unwrap();

        let events = events_now(&rx);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.refinement_status.as_deref(), Some(REVIEW_FAILED));
        assert!(event.refined_text.is_none());
        assert!(event.refinement_error.is_some());
        assert_eq!(event.text, "在线1");
        assert_eq!(shared.status(0).review_failed, 1);
    }
}

#[test]
fn review_drain_deadline_skips_remaining() {
    // 每句解码 1.5 s：停止后第 1 句在途完成，限时窗口（1 s）内第 2 句完成，
    // 第 3 句出窗时已超时限 → skipped。
    let (fake, started) = FakeOffline::new("慢复核", Duration::from_millis(1500));
    let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let stop = stop_flag();
    let worker_shared = shared.clone();
    let handle =
        std::thread::spawn(move || review::run_with(job_rx, Ok(fake), tx, worker_shared, stop));

    job_tx.try_send(review_job(1)).unwrap();
    wait_until("首句开解码", Duration::from_secs(2), || {
        started.load(Relaxed) == 1
    });
    job_tx.try_send(review_job(2)).unwrap();
    job_tx.try_send(review_job(3)).unwrap();
    stop.store(true, Relaxed);
    drop(job_tx);
    handle.join().unwrap();

    let events = events_now(&rx);
    let statuses: Vec<(u64, &str)> = events
        .iter()
        .map(|e| (e.seq, e.refinement_status.as_deref().unwrap()))
        .collect();
    assert_eq!(
        statuses,
        vec![
            (1, REVIEW_COMPLETED),
            (2, REVIEW_COMPLETED),
            (3, REVIEW_SKIPPED)
        ]
    );
    assert_eq!(shared.status(0).review_skipped, 1);
}

// ---------------------------------------------------------------------------
// 收包线程
// ---------------------------------------------------------------------------

#[test]
fn receiver_counts_rejects_and_idle_cuts() {
    let dir = temp_dir("recv");
    let path = dir.join("in.sock");
    let socket = FrameSocket::<InputFrame>::bind(&path, 8).unwrap();
    let ring = Arc::new(Ring::new(8));
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let stop = stop_flag();
    let worker_shared = shared.clone();
    let worker_ring = ring.clone();
    let handle =
        std::thread::spawn(move || receiver::run(socket, worker_ring, worker_shared, stop));

    let sender = FrameSocket::<InputFrame>::connect(&path, 8).unwrap();
    sender.send(&frame(0)).unwrap();
    match ring.pop(Some(Duration::from_secs(2))).unwrap() {
        Inbox::Frame(got) => {
            let meta = got.meta;
            let idx = meta.frame_idx;
            assert_eq!(idx, 0);
        }
        Inbox::EndOfInput => panic!("首包应是音频帧"),
    }
    let status = shared.status(0);
    assert_eq!(status.frames_received, 1);
    assert!(status.last_packet_unix_ms > 0);

    // 坏魔数包：拒收计数，不影响后续好包。
    // SAFETY: socket() 不访问其他内存。
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    assert!(raw >= 0);
    let (addr, len) = sockaddr(&path);
    let bad = [0xFFu8; 1300];
    // SAFETY: bad 有效；addr 指向已初始化的 sockaddr_un。
    let sent = unsafe {
        libc::sendto(
            raw,
            bad.as_ptr().cast(),
            bad.len(),
            libc::MSG_NOSIGNAL,
            (&addr as *const libc::sockaddr_un).cast(),
            len,
        )
    };
    assert_eq!(sent as usize, bad.len());
    // SAFETY: raw 是本用例创建且未复制的文件描述符。
    drop(unsafe { OwnedFd::from_raw_fd(raw) });
    wait_until("拒收计数", Duration::from_secs(2), || {
        shared.status(0).frames_rejected == 1
    });

    // 1 s 空闲兜底：环中出现切句标记。
    match ring.pop(Some(Duration::from_secs(2))).unwrap() {
        Inbox::EndOfInput => {}
        Inbox::Frame(_) => panic!("空闲后应是切句标记"),
    }

    // 新帧恢复收包，停止后线程有序退出。
    sender.send(&frame(1)).unwrap();
    match ring.pop(Some(Duration::from_secs(2))).unwrap() {
        Inbox::Frame(got) => {
            let meta = got.meta;
            let idx = meta.frame_idx;
            assert_eq!(idx, 1);
        }
        Inbox::EndOfInput => panic!("恢复后应是音频帧"),
    }
    stop.store(true, Relaxed);
    handle.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn receiver_ring_overflow_drops_oldest() {
    let dir = temp_dir("overflow");
    let path = dir.join("in.sock");
    let socket = FrameSocket::<InputFrame>::bind(&path, 8).unwrap();
    let ring = Arc::new(Ring::new(2));
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let stop = stop_flag();
    let worker_shared = shared.clone();
    let worker_ring = ring.clone();
    let handle =
        std::thread::spawn(move || receiver::run(socket, worker_ring, worker_shared, stop));

    // 无消费者：5 帧入容量 2 的环，丢最旧 3 帧。
    let sender = FrameSocket::<InputFrame>::connect(&path, 8).unwrap();
    for idx in 0..5 {
        sender.send(&frame(idx)).unwrap();
    }
    wait_until("收齐 5 帧", Duration::from_secs(2), || {
        shared.status(0).frames_received == 5
    });
    assert_eq!(ring.dropped(), 3);
    assert_eq!(ring.depth(), 2);
    for expect in [3, 4] {
        match ring.pop(Some(Duration::from_secs(2))).unwrap() {
            Inbox::Frame(got) => {
                let meta = got.meta;
                let idx = meta.frame_idx;
                assert_eq!(idx, expect);
            }
            Inbox::EndOfInput => panic!("应是音频帧"),
        }
    }
    stop.store(true, Relaxed);
    handle.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 输出线程
// ---------------------------------------------------------------------------

#[test]
fn output_buffers_replays_and_drops_oldest() {
    let dir = temp_dir("output");
    let path = dir.join("events.sock");
    let listener = EventListener::bind(&path).unwrap();
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let worker_shared = shared.clone();
    let handle = std::thread::spawn(move || output::run(listener, rx, worker_shared, 4));

    // 桥未连接：final 入缓冲，partial 丢。
    tx.send(final_event(1)).unwrap();
    tx.send(Event::partial(
        "teststart",
        2,
        "中间".to_string(),
        None,
        None,
    ))
    .unwrap();
    tx.send(final_event(2)).unwrap();
    std::thread::sleep(Duration::from_millis(150));

    let client = EventClient::connect(&path);
    wait_until("桥连接", Duration::from_secs(2), || {
        shared.status(0).bridge_connected
    });
    // 按序补发 1、2；partial 不出现。
    assert_eq!(read_event(&client)["seq"], 1);
    assert_eq!(read_event(&client)["seq"], 2);

    // 断连：final 3 转缓冲；重连补发。
    drop(client);
    tx.send(final_event(3)).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let client = EventClient::connect(&path);
    wait_until("桥重连", Duration::from_secs(2), || {
        shared.status(0).bridge_connected
    });
    assert_eq!(read_event(&client)["seq"], 3);

    // 超限丢最旧：容量 4，入 5 句（4..8）丢 4，计数 1。
    drop(client);
    for seq in 4..=8 {
        tx.send(final_event(seq)).unwrap();
    }
    wait_until("丢句计数", Duration::from_secs(2), || {
        shared.status(0).event_buffer_dropped == 1
    });
    let client = EventClient::connect(&path);
    for seq in 5..=8 {
        assert_eq!(read_event(&client)["seq"], seq);
    }

    // 发送方全释放：输出线程排空后退出。
    drop(tx);
    handle.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 主线程传播链与 stub 契约
// ---------------------------------------------------------------------------

/// 操纵全局 STOP 的用例串行（同 pre 的纪律）。
static STOP_TEST_MUTEX: Mutex<()> = Mutex::new(());

#[test]
fn fatal_and_panic_propagate_to_stop_flag() {
    let _guard = STOP_TEST_MUTEX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::STOP.store(false, Relaxed);
    assert!(crate::stop_on_fatal(Err("致命".to_string())).is_err());
    assert!(crate::STOP.load(Relaxed));
    crate::STOP.store(false, Relaxed);
    assert!(crate::stop_on_fatal(Ok(())).is_ok());
    assert!(!crate::STOP.load(Relaxed));

    let handle = std::thread::spawn(|| Err::<(), String>("线程失败".to_string()));
    assert_eq!(
        crate::join_threads(vec![("worker", handle)]),
        Some("worker: 线程失败".to_string())
    );
    assert!(crate::STOP.load(Relaxed));
    crate::STOP.store(false, Relaxed);

    // panic 转 Err，走同一条传播链。
    let result = crate::guard_panic(|| panic!("解码 panic {}", 42));
    assert_eq!(result, Err("解码 panic 42".to_string()));
    assert!(!crate::STOP.load(Relaxed), "guard_panic 本身不置位");
}

#[cfg(not(has_sherpa))]
#[test]
fn stub_returns_empty_results_by_default() {
    // 本进程内只有本用例读 stub 注入口，清除以固定默认契约。
    std::env::remove_var("MOZART_ASR_STUB_TEXT");
    let online = crate::ffi::load_online(Path::new(""), 1).unwrap();
    let stream = online.create_stream();
    assert_eq!(stream.get_result(), "");
    assert!(!stream.is_endpoint());
    let offline = crate::ffi::load_offline(Path::new(""), 1, "auto").unwrap();
    assert_eq!(offline.decode(&[0.0; INPUT_SAMPLES]).unwrap(), "");
}
#[test]
fn smart_turn_mel_matches_whisper_golden() {
    // 金标：asr/fixtures/mel_golden_440.bin（whisper.log_mel_spectrogram，440 Hz 正弦 1 s，
    // 输出 [80, 100] 特征）。允许 float32 累加顺序带来的 1e-3 级误差。
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let filters_bytes = std::fs::read(dir.join("mel_filters_80.bin")).expect("滤波器组缺失");
    let filters: Vec<f32> = filters_bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let golden_bytes = std::fs::read(dir.join("mel_golden_440.bin")).expect("金标缺失");
    let golden: Vec<f32> = golden_bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();

    let mut signal: Vec<f32> = (0..16_000)
        .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / 16_000.0).sin())
        .collect();
    // 金标为 1 s 输入的完整归一化输出：帧数按输入长度计算，不能补静音（归一化用整段峰值）。
    let mel = crate::smart_turn::log_mel_for_test(&mut signal, &filters, 80, 400, 160, 16_000);
    assert_eq!(mel.len(), 80 * 100);
    let mut max_diff = 0f32;
    for frame in 0..100 {
        for bin in 0..80 {
            let got = mel[frame * 80 + bin];
            let want = golden[frame * 80 + bin];
            max_diff = max_diff.max((got - want).abs());
        }
    }
    assert!(
        max_diff < 2e-2,
        "mel 与 whisper 金标偏差过大：max_diff={max_diff}"
    );
}

#[test]
fn early_valley_requires_rebound_and_is_off_by_default() {
    let _env = TRACE_ENV_LOCK.lock().unwrap();
    use crate::decoder::ValleyTuning;

    // 关闭（默认）：8 s 处的低谷不触发软切，行为与旧实现一致。
    let (fake, _) = FakeOnline::new(10_000);
    let (events, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::with_valley(
        fake,
        None,
        events,
        shared.clone(),
        TurnTuning::default(),
        ValleyTuning::default(),
    );
    for idx in 0..405 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    for idx in 405..411 {
        dec.feed(frame_amp(idx, 0.01)).unwrap();
    }
    for idx in 411..420 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 0);

    // 打开：同样的语音—换气—回升形状应在谷后回升时切出 soft_valley。
    let trace = std::env::temp_dir().join(format!("mozart-asr-valley-{}", std::process::id()));
    std::fs::remove_file(&trace).ok();
    std::env::set_var("MOZART_ASR_TURN_TRACE", &trace);
    let (fake, _) = FakeOnline::new(10_000);
    let (events, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::with_valley(
        fake,
        None,
        events,
        shared.clone(),
        TurnTuning::default(),
        ValleyTuning::early(),
    );
    for idx in 0..405 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    for idx in 405..425 {
        dec.feed(frame_amp(idx, 0.01)).unwrap();
    }
    for idx in 425..435 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    std::env::remove_var("MOZART_ASR_TURN_TRACE");
    assert_eq!(shared.status(0).finals, 1, "谷后回升应切出一句");
    let body = std::fs::read_to_string(&trace).unwrap();
    assert!(
        body.contains("\"reason\":\"soft_valley\""),
        "切分原因应为 soft_valley：{body}"
    );
    std::fs::remove_file(&trace).ok();
}

#[test]
fn early_valley_ignores_quiet_without_rebound() {
    let _env = TRACE_ENV_LOCK.lock().unwrap();
    use crate::decoder::ValleyTuning;

    // 谷后一直安静（没有回升）：不算换气谷，不得切出。
    let (fake, _) = FakeOnline::new(10_000);
    let (events, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::with_valley(
        fake,
        None,
        events,
        shared.clone(),
        TurnTuning::default(),
        ValleyTuning::early(),
    );
    for idx in 0..405 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    for idx in 405..470 {
        dec.feed(frame_amp(idx, 0.01)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 0);
}

#[test]
fn early_valley_confirms_after_a_long_pause() {
    let _env = TRACE_ENV_LOCK.lock().unwrap();
    use crate::decoder::ValleyTuning;

    // 换气停顿长达 30 帧（0.6 s）：回升窗口必须从最后安静帧起算，否则会被丢弃。
    let trace = std::env::temp_dir().join(format!("mozart-asr-longpause-{}", std::process::id()));
    std::fs::remove_file(&trace).ok();
    std::env::set_var("MOZART_ASR_TURN_TRACE", &trace);
    let (fake, _) = FakeOnline::new(10_000);
    let (events, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::with_valley(
        fake,
        None,
        events,
        shared.clone(),
        TurnTuning::default(),
        ValleyTuning::early(),
    );
    for idx in 0..405 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    for idx in 405..435 {
        dec.feed(frame_amp(idx, 0.01)).unwrap();
    }
    for idx in 435..445 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    std::env::remove_var("MOZART_ASR_TURN_TRACE");
    assert_eq!(shared.status(0).finals, 1, "长停顿后的回升也应切出");
    let body = std::fs::read_to_string(&trace).unwrap();
    assert!(body.contains("\"reason\":\"soft_valley\""), "{body}");
    std::fs::remove_file(&trace).ok();
}

#[test]
fn early_valley_state_does_not_leak_across_utterances() {
    use crate::decoder::ValleyTuning;

    // 回归：谷候选若跨句残留，下一句帧号从头开始会让帧号相减下溢，曾导致 ASR 崩溃重启。
    let (fake, _) = FakeOnline::new(10_000);
    let (events, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::with_valley(
        fake,
        None,
        events,
        shared.clone(),
        TurnTuning::default(),
        ValleyTuning::early(),
    );
    // 第一句：建立谷候选后直接手工切句（模拟 st_force 路径绕过谷切分支）。
    for idx in 0..405 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    for idx in 405..415 {
        dec.feed(frame_amp(idx, 0.01)).unwrap();
    }
    dec.cut_for_test("st_force");
    // 第二句：帧号从 0 重新开始，若候选残留会 panic。
    for idx in 0..420 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    for idx in 420..430 {
        dec.feed(frame_amp(idx, 0.01)).unwrap();
    }
    for idx in 430..440 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    assert!(shared.status(0).finals >= 1);
}

#[test]
fn sava_ignores_transient_spike_and_gates_vad_zero_frames() {
    let script = [
        (8, "你", 0.1),
        (16, "好", 0.3),
        (24, "世", 0.5),
        (30, "界", 0.6),
    ];
    // 1. vad_flag=0 的瞬态尖峰（0.90）不得污染 speech_rms。
    let (mut dec, shared, _, _rx, _review_rx) = sava_decoder(&script, 1.0);
    for idx in 0..32 {
        dec.feed(frame_amp_vad(idx, 0.10, 1)).unwrap();
    }
    dec.feed(frame_amp_vad(32, 0.90, 0)).unwrap();
    for idx in 33..70 {
        dec.feed(frame_amp_vad(idx, 0.10, 1)).unwrap();
    }
    assert_eq!(
        shared.status(0).finals,
        0,
        "非语音尖峰不得拉高 speech_rms 导致后续 0.10 语音被误判静音"
    );

    // 2. vad_flag=1 的单帧瞬态敲击（0.90）受斜率限幅保护，也不会使 0.10 语音落入停顿门。
    let (mut dec, shared, _, rx, _review_rx) = sava_decoder(&script, 1.0);
    for idx in 0..32 {
        dec.feed(frame_amp_vad(idx, 0.10, 1)).unwrap();
    }
    dec.feed(frame_amp_vad(32, 0.90, 1)).unwrap();
    for idx in 33..70 {
        dec.feed(frame_amp_vad(idx, 0.10, 1)).unwrap();
    }
    assert_eq!(
        shared.status(0).finals,
        0,
        "单帧脉冲限幅后不得导致后续正常语音被误判静音"
    );

    // 3. 进入 vad_flag=0 的 0.03 噪声期后应干净触发切句。
    for idx in 70..140 {
        dec.feed(frame_amp_vad(idx, 0.03, 0)).unwrap();
        if shared.status(0).finals >= 1 {
            break;
        }
    }
    assert_eq!(shared.status(0).finals, 1);
    let events = events_now(&rx);
    assert!(events.iter().any(|e| e.kind == FINAL && e.text == "你好世界"));
}

#[test]
fn sava_noise_floor_gates_hangover_after_quiet_pause() {
    // 真实噪声底 0.03 略高于 0.06 * 0.40 = 0.024：即使前段语音结束时 VAD 仍在 500 ms 拖尾期（vad=1），
    // 跌入 0.025（< noise_rms * 1.35）也应立即判为 quiet 并切出句子。
    let script = [
        (25, "你", 0.5),
        (35, "好", 0.7),
        (45, "世", 0.9),
        (55, "界", 1.1),
    ];
    let (mut dec, shared, _, rx, _review_rx) = sava_decoder(&script, 0.1);
    for idx in 0..20 {
        dec.feed(frame_amp_vad(idx, 0.03, 0)).unwrap();
    }
    for idx in 20..70 {
        dec.feed(frame_amp_vad(idx, 0.06, 1)).unwrap();
    }
    for idx in 70..170 {
        dec.feed(frame_amp_vad(idx, 0.025, 1)).unwrap();
        if shared.status(0).finals >= 1 {
            break;
        }
    }
    assert_eq!(shared.status(0).finals, 1);
    let events = events_now(&rx);
    assert!(events.iter().any(|e| e.kind == FINAL && e.text == "你好世界"));
}

#[test]
fn sava_token_cache_matches_uncached_tokens_and_invalidates_on_reset() {
    struct CachedCountingRecognizer {
        script: Arc<Vec<(usize, String, f32)>>,
        resets: Arc<AtomicU64>,
        full_reads: Arc<AtomicU64>,
    }
    struct CachedCountingStream {
        script: Arc<Vec<(usize, String, f32)>>,
        resets: Arc<AtomicU64>,
        full_reads: Arc<AtomicU64>,
        fed: usize,
        released: usize,
    }
    impl Recognizer for CachedCountingRecognizer {
        fn create_stream(&self) -> Box<dyn Stream> {
            Box::new(CachedCountingStream {
                script: self.script.clone(),
                resets: self.resets.clone(),
                full_reads: self.full_reads.clone(),
                fed: 0,
                released: 0,
            })
        }
    }
    impl Stream for CachedCountingStream {
        fn accept_waveform(&mut self, _samples: &[f32]) {
            self.fed += 1;
            while self.released < self.script.len() && self.script[self.released].0 <= self.fed {
                self.released += 1;
            }
        }
        fn decode(&mut self) {}
        fn get_result(&self) -> String {
            self.script[..self.released]
                .iter()
                .map(|(_, text, _)| text.as_str())
                .collect()
        }
        fn get_result_tokens(&self) -> crate::ffi::StreamResult {
            self.full_reads.fetch_add(1, Relaxed);
            let tokens: Vec<TokenPiece> = self.script[..self.released]
                .iter()
                .map(|(_, text, ts)| TokenPiece {
                    text: text.clone(),
                    timestamp_s: *ts,
                })
                .collect();
            let text: String = tokens.iter().map(|t| t.text.as_str()).collect();
            crate::ffi::StreamResult { text, tokens }
        }
        fn get_result_tokens_if_changed(&self, prev_text: &str) -> Option<crate::ffi::StreamResult> {
            let current = self.get_result();
            if current == prev_text {
                None
            } else {
                Some(self.get_result_tokens())
            }
        }
        fn reset(&mut self) {
            self.resets.fetch_add(1, Relaxed);
            self.fed = 0;
            self.released = 0;
        }
        fn is_endpoint(&self) -> bool {
            false
        }
        fn input_finished(&mut self) {}
    }

    let script = Arc::new(vec![
        (47, " I".to_string(), 1.2),
        (52, " PULLED".to_string(), 1.4),
        (57, " THE".to_string(), 1.6),
        (105, " MOTHER".to_string(), 2.0),
        (140, "BOARD".to_string(), 2.06),
    ]);
    let resets = Arc::new(AtomicU64::new(0));
    let full_reads = Arc::new(AtomicU64::new(0));
    let recognizer: Box<dyn Recognizer> = Box::new(CachedCountingRecognizer {
        script,
        resets: resets.clone(),
        full_reads: full_reads.clone(),
    });
    let (review_tx, _review_rx) = mpsc::sync_channel::<ReviewJob>(4);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(
        recognizer,
        Some(review_tx),
        tx,
        shared.clone(),
        TurnTuning::default(),
    );
    dec.enable_sava(
        Box::new(ScriptedTurn {
            probability: 1.0,
            pushes: 0,
        }),
        0.85,
    );

    for idx in 0..200 {
        let amp = if idx < 105 { 0.25 } else { 0.0 };
        dec.feed(frame_amp(idx, amp)).unwrap();
    }
    let events = events_now(&rx);
    let final_event = events.iter().find(|e| e.kind == FINAL).expect("应有 final");
    assert_eq!(final_event.text, "I PULLED THE MOTHERBOARD");
    let expect_frames = 103 + crate::segmenter::TOKEN_TAIL_FRAMES;
    assert_eq!(final_event.audio_end_pts_ns, Some(expect_frames * FRAME_NS));
    assert!(
        full_reads.load(Relaxed) <= 15,
        "文本未变化时应命中缓存，实际全量读取 {} 次",
        full_reads.load(Relaxed)
    );

    // 连续静音触发空闲复位后，新句仍可正常重新建立缓存并解码。
    for idx in 200..320 {
        dec.feed(frame_amp(idx, 0.0)).unwrap();
    }
    assert!(resets.load(Relaxed) >= 1, "空闲静音应触发流复位");
    for idx in 320..420 {
        dec.feed(frame_amp(idx, 0.25)).unwrap();
    }
    dec.finish_utterance();
    let after_reset = events_now(&rx);
    assert!(
        after_reset
            .iter()
            .any(|e| e.kind == FINAL && e.text == "I PULLED THE MOTHERBOARD"),
        "复位后新流应干净重建缓存"
    );
}

#[test]
fn review_trims_whitespace_and_rejects_blank_only() {
    let (fake_padded, _) = FakeOffline::new("  你好世界 \n\t ", Duration::ZERO);
    let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let worker_shared = shared.clone();
    let handle = std::thread::spawn(move || {
        review::run_with(job_rx, Ok(fake_padded), tx, worker_shared, stop_flag())
    });
    job_tx.send(review_job(1)).unwrap();
    drop(job_tx);
    handle.join().unwrap();

    let events = events_now(&rx);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].refinement_status.as_deref(), Some(REVIEW_COMPLETED));
    assert_eq!(events[0].refined_text.as_deref(), Some("你好世界"));

    let (fake_blank, _) = FakeOffline::new("   \n\t ", Duration::ZERO);
    let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let worker_shared = shared.clone();
    let handle = std::thread::spawn(move || {
        review::run_with(job_rx, Ok(fake_blank), tx, worker_shared, stop_flag())
    });
    job_tx.send(review_job(2)).unwrap();
    drop(job_tx);
    handle.join().unwrap();

    let events = events_now(&rx);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].refinement_status.as_deref(), Some(REVIEW_FAILED));
    assert_eq!(shared.status(0).review_failed, 1);
}

#[test]
fn review_short_pcm_is_skipped_without_calling_recognizer() {
    let (fake, started) = FakeOffline::new("はよ。", Duration::ZERO);
    let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
    let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let worker_shared = shared.clone();
    let handle = std::thread::spawn(move || {
        review::run_with(job_rx, Ok(fake), tx, worker_shared, stop_flag())
    });
    job_tx
        .send(ReviewJob {
            final_event: final_event(1),
            pcm: vec![0.1; review::MIN_REVIEW_SAMPLES - 1],
        })
        .unwrap();
    drop(job_tx);
    handle.join().unwrap();

    assert_eq!(started.load(Relaxed), 0, "短于 0.5 s 不得调用离线复核识别器");
    let events = events_now(&rx);
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.kind, REFINED);
    assert_eq!(event.refinement_status.as_deref(), Some(REVIEW_SKIPPED));
    assert_eq!(event.refined_text, None);
    assert_eq!(event.text, "在线1");
    let status = shared.status(0);
    assert_eq!(status.review_skipped, 1);
    assert_eq!(status.review_failed, 0);
}

#[test]
fn sava_soft_speech_with_vad_zero_does_not_reset_stream_between_short_turns() {
    // 模拟带限/轻声语音期间前置 vad_flag=0 但 RMS 仍高于门限：feed_sava 不得凭 !vad_active 累加静音并复位流，
    // 且 1.5 s（75 帧 < 100 帧）真实停顿后 cut 也不得抹掉连续流。
    let script = [
        (10, "好", 0.1),
        (20, "的", 0.3),
        (160, "明", 3.1),
        (170, "白", 3.3),
        (180, "收", 3.5),
        (190, "到", 3.7),
    ];
    let (mut dec, shared, resets, _rx, _review_rx) = sava_decoder(&script, 1.0);
    // 第 1 轮：0.25 语音，即使 vad_flag=0 且 RMS=0.12（高于 0.25*0.40=0.10），不应判静音。
    for idx in 0..25 {
        dec.feed(frame_amp_vad(idx, 0.25, 1)).unwrap();
    }
    for idx in 25..75 {
        dec.feed(frame_amp_vad(idx, 0.12, 0)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 0);
    assert_eq!(resets.load(Relaxed), 0);

    // 75 帧（1.5 s < 100 帧）真实静音切出第 1 句，流应保持不复位。
    for idx in 75..150 {
        dec.feed(frame_amp_vad(idx, 0.0, 0)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 1);
    assert_eq!(
        resets.load(Relaxed),
        0,
        "1.5 s（75 帧 < SAVA_RESET_SILENCE_FRAMES=100）停顿切句后应保留连续流"
    );
}

#[test]
fn sava_cold_noise_triggers_idle_reset() {
    let (mut dec, shared, resets, _rx, _review_rx) = sava_decoder(&[], 1.0);
    // 冷启动阶段 speech_rms == 0.0 且 vad_flag=0：0.003 底噪必须被判定为 quiet 并在 150 帧时触发空闲复位。
    for idx in 0..200 {
        dec.feed(frame_amp_vad(idx, 0.003, 0)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 0, "纯底噪不得误触发 final");
    assert!(
        resets.load(Relaxed) >= 1,
        "冷启动 0.003 底噪在 speech_rms=0 时仍应触发空闲流复位"
    );
}

#[test]
fn sava_post_speech_noise_triggers_double_idle_reset() {
    struct AmpGatedRecognizer {
        script: Arc<Vec<(usize, String, f32)>>,
        resets: Arc<AtomicU64>,
    }
    struct AmpGatedStream {
        script: Arc<Vec<(usize, String, f32)>>,
        resets: Arc<AtomicU64>,
        speech_started: bool,
        speech_fed: usize,
        released: usize,
    }
    impl Recognizer for AmpGatedRecognizer {
        fn create_stream(&self) -> Box<dyn Stream> {
            Box::new(AmpGatedStream {
                script: self.script.clone(),
                resets: self.resets.clone(),
                speech_started: false,
                speech_fed: 0,
                released: 0,
            })
        }
    }
    impl Stream for AmpGatedStream {
        fn accept_waveform(&mut self, samples: &[f32]) {
            if samples.iter().any(|&s| s.abs() > 0.02) {
                self.speech_started = true;
            }
            if self.speech_started {
                self.speech_fed += 1;
                while self.released < self.script.len()
                    && self.script[self.released].0 <= self.speech_fed
                {
                    self.released += 1;
                }
            }
        }
        fn decode(&mut self) {}
        fn get_result(&self) -> String {
            self.get_result_tokens().text
        }
        fn get_result_tokens(&self) -> crate::ffi::StreamResult {
            let tokens: Vec<TokenPiece> = self.script[..self.released]
                .iter()
                .map(|(_, text, ts)| TokenPiece {
                    text: text.clone(),
                    timestamp_s: *ts,
                })
                .collect();
            let text: String = tokens.iter().map(|t| t.text.as_str()).collect();
            crate::ffi::StreamResult { text, tokens }
        }
        fn reset(&mut self) {
            self.resets.fetch_add(1, Relaxed);
            self.speech_started = false;
            self.speech_fed = 0;
            self.released = 0;
        }
        fn is_endpoint(&self) -> bool {
            false
        }
        fn input_finished(&mut self) {}
    }

    let resets = Arc::new(AtomicU64::new(0));
    let script = Arc::new(vec![
        (10, "你".to_string(), 0.2),
        (20, "好".to_string(), 0.4),
        (30, "世".to_string(), 0.6),
        (40, "界".to_string(), 0.8),
    ]);
    let recognizer: Box<dyn Recognizer> = Box::new(AmpGatedRecognizer {
        script,
        resets: resets.clone(),
    });
    let (review_tx, _review_rx) = mpsc::sync_channel::<ReviewJob>(4);
    let (tx, _rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
    let shared = Arc::new(Shared::new("teststart".to_string()));
    let mut dec = Decoder::new(
        recognizer,
        Some(review_tx),
        tx,
        shared.clone(),
        TurnTuning::default(),
    );
    dec.enable_sava(
        Box::new(ScriptedTurn {
            probability: 1.0,
            pushes: 0,
        }),
        0.85,
    );
    for idx in 0..60 {
        dec.feed(frame_amp_vad(idx, 0.05, 1)).unwrap();
    }
    // 话后连续 400 帧（8.0 s）0.003 稳态底噪：首次空闲复位衰减 speech_rms 后，仍应保持 quiet 并触发第二次空闲复位。
    for idx in 60..460 {
        dec.feed(frame_amp_vad(idx, 0.003, 0)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 1, "语音结束进入稳态底噪应正常切句");
    assert!(
        resets.load(Relaxed) >= 2,
        "400 帧话后 0.003 稳态底噪应触发至少 2 次空闲流复位，实际 {}",
        resets.load(Relaxed)
    );
}

#[test]
fn sava_active_soft_speech_in_noise_is_not_falsely_silenced() {
    let script = [
        (30, "你", 0.5),
        (40, "好", 0.7),
        (50, "世", 0.9),
        (60, "界", 1.1),
    ];
    let (mut dec, shared, _resets, rx, _review_rx) = sava_decoder(&script, 1.0);
    // 先用 0.003 建立环境噪底。
    for idx in 0..20 {
        dec.feed(frame_amp_vad(idx, 0.003, 0)).unwrap();
    }
    // 随后 0.004 活跃轻声（vad_flag=1）略高于 0.003 底噪，不应被 SAVA_NOISE_MARGIN=1.35 判为静音而过早切句。
    for idx in 20..120 {
        dec.feed(frame_amp_vad(idx, 0.004, 1)).unwrap();
    }
    assert_eq!(
        shared.status(0).finals,
        0,
        "0.004 活跃轻声（vad_flag=1）在 0.003 底噪中不得被误判为静音切句"
    );
    // 真正回到 0.003 非活跃底噪后应干净切句。
    for idx in 120..220 {
        dec.feed(frame_amp_vad(idx, 0.003, 0)).unwrap();
        if shared.status(0).finals >= 1 {
            break;
        }
    }
    assert_eq!(shared.status(0).finals, 1);
    let events = events_now(&rx);
    assert!(events.iter().any(|e| e.kind == FINAL && e.text == "你好世界"));
}

#[test]
fn sava_silent_lag_token_is_dropped() {
    let _env = TRACE_ENV_LOCK.lock().unwrap();
    let trace = temp_dir("silent-tail").join("turn_trace.jsonl");
    std::env::set_var("MOZART_ASR_TURN_TRACE", &trace);
    // 前 45 帧（0.9 s）正常说话并于第 113 帧切出第 1 句（0..46 帧）；随后 0.0001 纯静音期间
    // Zipformer 滞后吐出幻觉词 "啦"（第 120 帧），活跃语音帧 < 3 且峰值 RMS < 0.015，
    // emit_sava_cut 应丢弃并记 sava_silent_tail，不发第 2 个 Final。
    let script = [
        (10, "今", 0.2),
        (20, "天", 0.4),
        (30, "很", 0.6),
        (40, "好", 0.8),
        (120, "啦", 2.3),
    ];
    let (mut dec, shared, _, rx, review_rx) = sava_decoder(&script, 1.0);
    for idx in 0..45 {
        dec.feed(frame_amp_vad(idx, 0.15, 1)).unwrap();
    }
    for idx in 45..210 {
        dec.feed(frame_amp_vad(idx, 0.0001, 0)).unwrap();
    }
    std::env::remove_var("MOZART_ASR_TURN_TRACE");

    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 1, "纯静音滞后尾词不得发出第二个 Final");
    assert_eq!(finals[0].text, "今天很好");
    assert_eq!(shared.status(0).finals, 1);
    assert!(review_rx.try_recv().is_ok());
    assert!(review_rx.try_recv().is_err(), "静音尾词不得送入复核");
    let body = std::fs::read_to_string(&trace).unwrap();
    assert!(
        body.contains("\"reason\":\"sava_silent_tail\""),
        "应记录 sava_silent_tail 取证：{body}"
    );
    std::fs::remove_dir_all(trace.parent().unwrap()).ok();
}

#[test]
fn sava_short_orphan_vetoed_when_next_sentence_starts() {
    // 第 1 句在 113 帧切出，随后边界残留的 1-token "YET" 在短暂停顿后迎来下一句 "WE"/"CAN"/"TRY"/"NOW"，
    // confirm() 应否决孤立 1-token 碎片并与下一句合并，而非切出 1-token 孤立句。
    let script = [
        (10, " I", 0.2),
        (20, " DID", 0.4),
        (30, " NOT", 0.6),
        (40, " GO", 0.8),
        (125, " YET", 2.4),
        (178, " WE", 3.5),
        (188, " CAN", 3.7),
        (198, " TRY", 3.9),
        (208, " NOW", 4.1),
    ];
    let (mut dec, shared, _, rx, _review_rx) = sava_decoder(&script, 1.0);
    // 第 1 句（0..50 有声，50..120 静音于第 113 帧切出）。
    for idx in 0..120 {
        let (amp, vad) = if idx < 50 { (0.15, 1) } else { (0.0001, 0) };
        dec.feed(frame_amp_vad(idx, amp, vad)).unwrap();
    }
    assert_eq!(shared.status(0).finals, 1);
    // "YET" 在 125 帧吐出，随后短停顿到 175 帧时进入下一句；confirm() 期间下一句 "WE" 到达。
    for idx in 120..300 {
        let (amp, vad) = if (175..220).contains(&idx) {
            (0.15, 1)
        } else {
            (0.0001, 0)
        };
        dec.feed(frame_amp_vad(idx, amp, vad)).unwrap();
    }
    let events = events_now(&rx);
    let finals: Vec<&Event> = events.iter().filter(|e| e.kind == FINAL).collect();
    assert_eq!(finals.len(), 2, "不得切出孤立 1-token 'YET' 碎片：{finals:?}");
    assert_eq!(finals[0].text, "I DID NOT GO");
    assert_eq!(finals[1].text, "YET WE CAN TRY NOW");
}

#[test]
fn review_rejects_hangul_and_kana_hallucinations() {
    for bogus in ["그.", "どうだ。", "안녕", "こんにちは"] {
        let (fake, _started) = FakeOffline::new(bogus, Duration::ZERO);
        let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
        let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
        let shared = Arc::new(Shared::new("teststart".to_string()));
        let worker_shared = shared.clone();
        let handle = std::thread::spawn(move || {
            review::run_with(job_rx, Ok(fake), tx, worker_shared, stop_flag())
        });
        job_tx.send(review_job(1)).unwrap();
        drop(job_tx);
        handle.join().unwrap();

        let events = events_now(&rx);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.kind, REFINED);
        assert_eq!(event.refinement_status.as_deref(), Some(REVIEW_FAILED));
        assert_eq!(event.refined_text, None);
        assert_eq!(event.text, "在线1", "拒绝非目标语种后须保留在线文本");
        assert_eq!(shared.status(0).review_failed, 1);
    }

    for valid in ["好的。谢谢。", "Yes. Got it. 12.5%", "在Jetson上运行3次。"] {
        let (fake, _started) = FakeOffline::new(valid, Duration::ZERO);
        let (job_tx, job_rx) = mpsc::sync_channel::<ReviewJob>(2);
        let (tx, rx) = mpsc::sync_channel(crate::event::EVENT_QUEUE_CAPACITY);
        let shared = Arc::new(Shared::new("teststart".to_string()));
        let worker_shared = shared.clone();
        let handle = std::thread::spawn(move || {
            review::run_with(job_rx, Ok(fake), tx, worker_shared, stop_flag())
        });
        job_tx.send(review_job(1)).unwrap();
        drop(job_tx);
        handle.join().unwrap();

        let events = events_now(&rx);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.refinement_status.as_deref(), Some(REVIEW_COMPLETED));
        assert_eq!(event.refined_text.as_deref(), Some(valid));
        assert_eq!(shared.status(0).review_failed, 0);
    }
}
