//! mozart-asr：识别服务进程（SPEC-05）。
//! 线程结构：收包（输入 DGRAM → SPSC 环）→ 解码（流式识别 + endpoint 切句 + 整句移交复核）
//! → 复核（独立队列容量 2，SenseVoice 离线）；输出线程独占事件 SEQPACKET（桥连接），
//! 控制线程独立服务 asr.sock。计数全部原子，控制只读。
//! 停止：SIGTERM/SIGINT 置停止标志；解码喂 0.3 s 静音切出最后 final，复核限时 1 s 排空、
//! 剩余标 skipped。句音频缓冲超 1500 帧（30 s）即致命退出，由 daemon 重启。

mod control;
mod decoder;
mod event;
mod ffi;
mod output;
mod receiver;
mod review;
mod sava;
mod segmenter;
mod smart_turn;
mod state;
#[cfg(test)]
mod tests;

use clap::Parser;
use decoder::{TurnBackend, TurnTuning, ValleyTuning};
use mozart_core::config::Config;
use mozart_core::dgram::FrameSocket;
use mozart_core::ring::Ring;
use mozart_core::thread::{bind_socket, guard_panic, spawn_thread};
use mozart_core::{InputFrame, INPUT_SAMPLE_RATE};
use receiver::Inbox;
use state::Shared;
use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

/// 停止标志：信号处理器与各线程共用。
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_signal: libc::c_int) {
    // 只做原子存储，异步信号安全。
    STOP.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    // SAFETY: handler 只做原子存储；signal 其余语义不受影响。
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
}

#[derive(Parser)]
#[command(name = "mozart-asr", version, about = "Mozart 识别服务")]
struct Cli {
    /// 控制面 socket 路径（daemon 传入）
    #[arg(long, value_name = "PATH")]
    socket: PathBuf,
    /// 配置文件；缺省按 MOZART_CONFIG、./mozart.toml 顺序查找
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
}

/// 生成 8 位十六进制启动号：优先 /dev/urandom，失败兜底时间+pid。
fn new_startup_id() -> String {
    let mut bytes = [0u8; 4];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok()
    {
        return bytes.iter().map(|b| format!("{b:02x}")).collect();
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mixed = nanos ^ ((std::process::id() as u64) << 32);
    format!("{:08x}", mixed as u32)
}

/// 线程致命错误传播：绑定本进程全局 STOP（逻辑见 core::thread）。
fn stop_on_fatal(result: Result<(), String>) -> Result<(), String> {
    mozart_core::thread::stop_on_fatal(&STOP, result)
}

/// 依序回收线程：绑定本进程全局 STOP（逻辑见 core::thread）。
fn join_threads(handles: Vec<(&'static str, JoinHandle<Result<(), String>>)>) -> Option<String> {
    mozart_core::thread::join_threads(&STOP, handles)
}

const TURN_MODEL: &str = "MOZART_ASR_TURN_MODEL";
const SAVA_THRESHOLD: &str = "MOZART_ASR_SAVA_THRESHOLD";
const SAVA_DEFAULT_THRESHOLD: f32 = 0.85;
const TURN_P_HIGH: &str = "MOZART_ASR_TURN_P_HIGH";
const TURN_P_MID: &str = "MOZART_ASR_TURN_P_MID";
const TURN_SILENCE: &str = "MOZART_ASR_TURN_MID_SILENCE_FRAMES";
const VALLEY_EARLY: &str = "MOZART_ASR_VALLEY_EARLY";
const VALLEY_RATIO_ENV: &str = "MOZART_ASR_VALLEY_RATIO";
const VALLEY_DIP_RATIO_ENV: &str = "MOZART_ASR_VALLEY_DIP_RATIO";
/// 切句前补数字静音、继续解码的时长，用于把尚未吐出的尾词冲刷出来。
const TAIL_FLUSH_ENV: &str = "MOZART_ASR_TAIL_FLUSH_MS";
/// 未设置时的默认值：0 表示保持原行为。
const TAIL_FLUSH_DEFAULT_MS: u32 = 0;
/// 上限：超过 2 s 只会拖慢字幕，不会改善识别。
const TAIL_FLUSH_MAX_MS: u32 = 2000;
/// SenseVoice 离线复核语言配置环境变量（默认 auto 自动语种识别）。
const REVIEW_LANGUAGE_ENV: &str = "MOZART_ASR_REVIEW_LANGUAGE";
const REVIEW_LANGUAGE_DEFAULT: &str = "auto";
const REVIEW_LANGUAGES: &[&str] = &["auto", "zh", "en", "ja", "ko", "yue"];

fn parse_review_language(get: impl Fn(&str) -> Option<OsString>) -> Result<String, String> {
    let Some(raw) = get(REVIEW_LANGUAGE_ENV) else {
        return Ok(REVIEW_LANGUAGE_DEFAULT.to_string());
    };
    raw.to_str()
        .filter(|lang| REVIEW_LANGUAGES.contains(lang))
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "{REVIEW_LANGUAGE_ENV}={raw:?} 不合法，合法取值：{}",
                REVIEW_LANGUAGES.join(" | ")
            )
        })
}

/// 缺省项保留默认值；已设置的项（包括非 UTF-8 值）不得静默回退。
fn turn_value<T: std::str::FromStr>(
    name: &str,
    raw: Option<OsString>,
    default: T,
    range: std::fmt::Arguments<'_>,
    valid: impl FnOnce(&T) -> bool,
) -> Result<T, String> {
    let Some(raw) = raw else { return Ok(default) };
    raw.to_str()
        .and_then(|s| s.parse().ok())
        .filter(valid)
        .ok_or_else(|| format!("{name}={raw:?} 不合法，合法范围：{range}"))
}

fn parse_turn_tuning(get: impl Fn(&str) -> Option<OsString>) -> Result<(TurnTuning, bool), String> {
    let high = get(TURN_P_HIGH);
    let mid = get(TURN_P_MID);
    let silence = get(TURN_SILENCE);
    let overridden = high.is_some() || mid.is_some() || silence.is_some();
    let defaults = TurnTuning::default();
    let (min, max) = (0.0, 1.0);
    let probability = |name, raw, default| {
        turn_value(
            name,
            raw,
            default,
            format_args!("({min:.1}, {max:.1}]"),
            |&p| p > min && p <= max,
        )
    };
    let p_high = probability(TURN_P_HIGH, high, defaults.p_high)?;
    let p_mid = probability(TURN_P_MID, mid, defaults.p_mid)?;
    if p_mid > p_high {
        return Err(format!(
            "{TURN_P_MID}={p_mid} 不合法，合法范围：({min}, {p_high}]（{TURN_P_HIGH}={p_high}）"
        ));
    }
    let frames = 1..=200;
    let mid_silence_frames = turn_value(
        TURN_SILENCE,
        silence,
        defaults.mid_silence_frames,
        format_args!("{frames:?}"),
        |n| frames.contains(n),
    )?;
    Ok((
        TurnTuning {
            p_high,
            p_mid,
            mid_silence_frames,
        },
        overridden,
    ))
}

/// 换气谷软切开关：`MOZART_ASR_VALLEY_EARLY=1` 打开提前软切（默认关闭，行为不变）。
/// 打开后可用 `MOZART_ASR_VALLEY_RATIO` 覆盖低谷阈值系数。
fn parse_valley_tuning(
    get: impl Fn(&str) -> Option<OsString>,
) -> Result<(ValleyTuning, bool), String> {
    let early = match get(VALLEY_EARLY) {
        None => false,
        Some(raw) => matches!(raw.to_str(), Some("1") | Some("true")),
    };
    if !early {
        if let Some(raw) = get(VALLEY_EARLY) {
            if !matches!(raw.to_str(), Some("0") | Some("false")) {
                return Err(format!("{VALLEY_EARLY}={raw:?} 不合法，合法取值：0 | 1"));
            }
        }
        return Ok((ValleyTuning::default(), false));
    }
    let mut tuning = ValleyTuning::early();
    let raw = get(VALLEY_RATIO_ENV);
    let overridden = raw.is_some();
    tuning.ratio = turn_value(
        VALLEY_RATIO_ENV,
        raw,
        tuning.ratio,
        format_args!("(0.0, 1.0)"),
        |&r| r > 0.0 && r < 1.0,
    )?;
    let raw = get(VALLEY_DIP_RATIO_ENV);
    let dip_overridden = raw.is_some();
    tuning.dip_ratio = turn_value(
        VALLEY_DIP_RATIO_ENV,
        raw,
        tuning.dip_ratio,
        format_args!("(0.0, 1.0)"),
        |&r| r > 0.0 && r < 1.0,
    )?;
    Ok((tuning, overridden || dip_overridden))
}

fn parse_tail_flush(get: impl Fn(&str) -> Option<OsString>) -> Result<usize, String> {
    let per_ms = INPUT_SAMPLE_RATE as usize / 1000;
    match get(TAIL_FLUSH_ENV) {
        None => Ok(TAIL_FLUSH_DEFAULT_MS as usize * per_ms),
        Some(raw) => {
            let text = raw
                .to_str()
                .ok_or_else(|| format!("{TAIL_FLUSH_ENV} 不是合法 UTF-8"))?;
            let ms: u32 = text
                .trim()
                .parse()
                .map_err(|_| format!("{TAIL_FLUSH_ENV}={text:?} 不是整数毫秒"))?;
            if ms > TAIL_FLUSH_MAX_MS {
                return Err(format!("{TAIL_FLUSH_ENV}={ms} 超过上限 {TAIL_FLUSH_MAX_MS} ms"));
            }
            Ok(ms as usize * per_ms)
        }
    }
}

fn parse_turn_backend(
    get: impl Fn(&str) -> Option<OsString>,
    valley: &ValleyTuning,
) -> Result<(TurnBackend, bool), String> {
    let model = get(TURN_MODEL);
    let threshold = get(SAVA_THRESHOLD);
    let parse_sava = |explicit, threshold| {
        if valley.early {
            let prefix = if explicit {
                format!("{TURN_MODEL}=sava")
            } else {
                format!("默认 {TURN_MODEL}=sava")
            };
            return Err(format!(
                "{prefix} 与 {VALLEY_EARLY}=1 不能同时使用（需显式设 {TURN_MODEL}=smart-turn）"
            ));
        }
        let threshold = turn_value(
            SAVA_THRESHOLD,
            threshold,
            SAVA_DEFAULT_THRESHOLD,
            format_args!("(0.0, 1.0]"),
            |&p| p > 0.0 && p <= 1.0,
        )?;
        Ok((TurnBackend::Sava { threshold, explicit }, false))
    };
    match model.as_deref().map(|raw| raw.to_str()) {
        None => parse_sava(false, threshold),
        Some(Some("sava")) => parse_sava(true, threshold),
        Some(Some("smart-turn")) => {
            if threshold.is_some() {
                return Err(format!("{SAVA_THRESHOLD} 仅适用于 {TURN_MODEL}=sava"));
            }
            let (tuning, overridden) = parse_turn_tuning(get)?;
            Ok((TurnBackend::SmartTurn(tuning), overridden))
        }
        Some(_) => Err(format!("{TURN_MODEL}={model:?} 不合法，合法取值：smart-turn | sava")),
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let (valley, valley_overridden) = parse_valley_tuning(|name| std::env::var_os(name))?;
    let (turn, overridden) = parse_turn_backend(|name| std::env::var_os(name), &valley)?;
    let tail_flush = parse_tail_flush(|name| std::env::var_os(name))?;
    let review_language = parse_review_language(|name| std::env::var_os(name))?;
    decoder::set_tail_flush(tail_flush);
    if tail_flush > 0 {
        eprintln!(
            "mozart-asr: 切句尾词冲刷已启用 {} ms",
            tail_flush / (INPUT_SAMPLE_RATE as usize / 1000)
        );
    }
    if valley.early {
        eprintln!(
            "mozart-asr: 换气谷提前软切已启用 start={} 帧 ratio={} hold={} 帧 rebound={} 帧 ref={} 帧{}",
            valley.start_frames,
            valley.ratio,
            valley.hold_frames,
            valley.rebound_frames,
            valley.ref_frames,
            if valley_overridden { "（阈值已覆盖）" } else { "" }
        );
    }
    match &turn {
        TurnBackend::SmartTurn(tuning) if overridden => eprintln!(
            "mozart-asr: Smart Turn 阈值覆盖 p_high={} p_mid={} mid_silence_frames={}",
            tuning.p_high, tuning.p_mid, tuning.mid_silence_frames
        ),
        TurnBackend::Sava { .. } if [TURN_P_HIGH, TURN_P_MID, TURN_SILENCE].iter().any(|name| std::env::var_os(name).is_some()) => {
            eprintln!("mozart-asr: SAVA 模式不使用 Smart Turn 阈值覆盖");
        }
        _ => {}
    }
    // 入口校验一次：[asr] 配置合法性在 Config::load 内完成。
    let config = Config::load(cli.config.as_deref()).map_err(|err| err.to_string())?;
    install_signal_handlers();

    let shared = Arc::new(Shared::new(new_startup_id()));
    // 容量已由配置校验保证 ≥ 1。
    let ring = Arc::new(Ring::<Inbox>::new(config.asr.ring_capacity as usize));

    let (events_tx, events_rx) = mpsc::sync_channel::<event::Event>(event::EVENT_QUEUE_CAPACITY);
    let review_enabled = !config.asr.review_model_dir.as_os_str().is_empty();
    let (review_tx, review_rx) = if review_enabled {
        let (tx, rx) = mpsc::sync_channel::<review::ReviewJob>(review::QUEUE_CAPACITY);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // 先加载在线识别器与 SAVA 再绑定数据面 socket，消除启动期输入环溢出丢帧。
    let decoder = decoder::prepare(
        &config.asr,
        turn,
        valley,
        review_tx,
        events_tx.clone(),
        shared.clone(),
    )?;
    if STOP.load(Ordering::Relaxed) {
        return Ok(());
    }

    let listener = bind_socket(&cli.socket)?;
    listener.listen(4).map_err(|err| format!("listen：{err}"))?;
    let input = FrameSocket::<InputFrame>::bind(
        &config.asr_input_socket(),
        config.asr.ring_capacity as usize,
    )
    .map_err(|err| format!("绑定 {}：{err}", config.asr_input_socket().display()))?;
    let events_listener = output::EventListener::bind(&config.asr_events_socket())
        .map_err(|err| format!("绑定 {}：{err}", config.asr_events_socket().display()))?;

    eprintln!(
        "mozart-asr: startup_id={} input={} events={} review={} review_lang={}",
        shared.startup_id,
        config.asr_input_socket().display(),
        config.asr_events_socket().display(),
        review_enabled,
        review_language,
    );

    let receiver_handle = {
        let ring = ring.clone();
        let shared = shared.clone();
        spawn_thread("mozart-asr-recv", move || {
            stop_on_fatal(guard_panic(move || {
                receiver::run(input, ring, shared, &STOP)
            }))
        })
        .map_err(|err| format!("启动收包线程：{err}"))?
    };
    let decoder_handle = {
        let ring = ring.clone();
        spawn_thread("mozart-asr-decode", move || {
            stop_on_fatal(guard_panic(move || {
                decoder::run_with(decoder, ring, &STOP)
            }))
        })
        .map_err(|err| format!("启动解码线程：{err}"))?
    };
    let review_handle = match review_rx {
        Some(rx) => {
            let shared = shared.clone();
            let events = events_tx.clone();
            let model_dir = config.asr.review_model_dir.clone();
            let threads = config.asr.threads;
            Some(
                spawn_thread("mozart-asr-review", move || {
                    guard_panic(move || {
                        review::run(rx, model_dir, threads, review_language, events, shared, &STOP);
                        Ok(())
                    })
                })
                .map_err(|err| format!("启动复核线程：{err}"))?,
            )
        }
        None => None,
    };
    let output_handle = {
        let shared = shared.clone();
        let capacity = config.asr.output_queue_capacity as usize;
        spawn_thread("mozart-asr-output", move || {
            guard_panic(move || {
                output::run(events_listener, events_rx, shared, capacity);
                Ok(())
            })
        })
        .map_err(|err| format!("启动输出线程：{err}"))?
    };
    let control_handle = {
        let shared = shared.clone();
        let ring = ring.clone();
        spawn_thread("mozart-asr-control", move || {
            guard_panic(move || {
                control::serve(listener, shared, ring, &STOP);
                Ok(())
            })
        })
        .map_err(|err| format!("启动控制线程：{err}"))?
    };
    // events_tx 的原始持有者在此释放：解码/复核退出后输出线程收到 Disconnected。
    drop(events_tx);

    let mut handles = vec![("receiver", receiver_handle), ("decoder", decoder_handle)];
    if let Some(handle) = review_handle {
        handles.push(("review", handle));
    }
    handles.push(("output", output_handle));
    handles.push(("control", control_handle));
    match join_threads(handles) {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("mozart-asr: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn cli_contract_matches_supervisor() {
        let cli = Cli::try_parse_from(["mozart-asr", "--socket", "/run/mozart/asr.sock"]).unwrap();
        assert_eq!(cli.socket, PathBuf::from("/run/mozart/asr.sock"));
        assert!(cli.config.is_none());

        let cli = Cli::try_parse_from([
            "mozart-asr",
            "--socket",
            "asr.sock",
            "--config",
            "mozart.toml",
        ])
        .unwrap();
        assert_eq!(cli.config, Some(PathBuf::from("mozart.toml")));

        assert!(Cli::try_parse_from(["mozart-asr"]).is_err());
        assert!(Cli::try_parse_from(["mozart-asr", "--socket"]).is_err());
        assert!(Cli::try_parse_from(["mozart-asr", "--socket", "s", "--bogus"]).is_err());
    }

    #[test]
    fn turn_backend_defaults_to_sava_and_accepts_smart_turn_override() {
        let valley = ValleyTuning::default();
        let parse = |vars: &[(&str, &str)]| {
            parse_turn_backend(
                |name| vars.iter().find(|(key, _)| *key == name).map(|(_, val)| OsString::from(val)),
                &valley,
            )
        };
        let (
            TurnBackend::Sava {
                threshold: default_th,
                explicit: default_exp,
            },
            default_overridden,
        ) = parse(&[]).unwrap()
        else {
            panic!("默认应选择 SAVA");
        };
        assert_eq!(default_th, SAVA_DEFAULT_THRESHOLD);
        assert!(!default_exp);
        assert!(!default_overridden);

        let (
            TurnBackend::Sava {
                threshold: default_custom,
                explicit: false,
            },
            false,
        ) = parse(&[(SAVA_THRESHOLD, "0.9")]).unwrap()
        else {
            panic!("默认 SAVA 应接受阈值覆盖");
        };
        assert_eq!(default_custom, 0.9);

        let (
            TurnBackend::Sava {
                threshold: explicit_th,
                explicit: true,
            },
            false,
        ) = parse(&[(TURN_MODEL, "sava"), (SAVA_THRESHOLD, "0.9")]).unwrap()
        else {
            panic!("显式选择 SAVA 应标记 explicit=true");
        };
        assert_eq!(explicit_th, 0.9);

        assert!(matches!(
            parse(&[(TURN_MODEL, "smart-turn")]).unwrap(),
            (TurnBackend::SmartTurn(_), false)
        ));
        for raw in ["0", "NaN", "1.01"] {
            assert!(parse(&[(SAVA_THRESHOLD, raw)])
                .unwrap_err()
                .contains(SAVA_THRESHOLD));
            assert!(parse(&[(TURN_MODEL, "sava"), (SAVA_THRESHOLD, raw)])
                .unwrap_err()
                .contains(SAVA_THRESHOLD));
        }
        assert!(parse(&[(TURN_MODEL, "smart-turn"), (SAVA_THRESHOLD, "0.9")]).is_err());
        assert!(parse(&[(TURN_MODEL, "unknown")]).unwrap_err().contains(TURN_MODEL));
        assert!(parse_turn_backend(|_| None, &ValleyTuning::early())
            .unwrap_err()
            .contains(VALLEY_EARLY));
        assert!(parse_turn_backend(
            |name| (name == TURN_MODEL).then(|| OsString::from("sava")),
            &ValleyTuning::early(),
        )
        .unwrap_err()
        .contains(VALLEY_EARLY));
        assert!(matches!(
            parse_turn_backend(
                |name| (name == TURN_MODEL).then(|| OsString::from("smart-turn")),
                &ValleyTuning::early(),
            )
            .unwrap(),
            (TurnBackend::SmartTurn(_), false)
        ));
    }

    #[test]
    fn tail_flush_defaults_off_and_validates_range() {
        let parse = |vars: &[(&str, &str)]| {
            parse_tail_flush(
                |name| vars.iter().find(|(key, _)| *key == name).map(|(_, val)| OsString::from(val)),
            )
        };
        // 未设置时为 0，保持原有切句行为。
        assert_eq!(parse(&[]).unwrap(), 0);
        assert_eq!(parse(&[(TAIL_FLUSH_ENV, "0")]).unwrap(), 0);
        assert_eq!(parse(&[(TAIL_FLUSH_ENV, "800")]).unwrap(), 800 * 16);
        assert_eq!(parse(&[(TAIL_FLUSH_ENV, "2000")]).unwrap(), 2000 * 16);
        assert!(parse(&[(TAIL_FLUSH_ENV, "2001")]).unwrap_err().contains(TAIL_FLUSH_ENV));
        assert!(parse(&[(TAIL_FLUSH_ENV, "abc")]).unwrap_err().contains(TAIL_FLUSH_ENV));
        assert!(parse(&[(TAIL_FLUSH_ENV, "-1")]).unwrap_err().contains(TAIL_FLUSH_ENV));
    }

    #[test]
    fn review_language_defaults_to_auto_and_validates() {
        let parse = |vars: &[(&str, &str)]| {
            parse_review_language(|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, val)| OsString::from(val))
            })
        };
        assert_eq!(parse(&[]).unwrap(), "auto");
        for valid in ["auto", "zh", "en", "ja", "ko", "yue"] {
            assert_eq!(parse(&[(REVIEW_LANGUAGE_ENV, valid)]).unwrap(), valid);
        }
        for invalid in ["", "fr", "ZH", "auto "] {
            let err = parse(&[(REVIEW_LANGUAGE_ENV, invalid)]).unwrap_err();
            assert!(err.contains(REVIEW_LANGUAGE_ENV), "{err}");
        }
    }

    #[test]
    fn startup_id_is_eight_hex_chars() {
        let id = new_startup_id();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        // 两次启动号不同（随机源）。
        assert_ne!(id, new_startup_id());
    }
}
