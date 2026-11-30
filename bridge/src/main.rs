//! mozart-bridge：字幕桥进程（SPEC-05）。
//! 线程结构：事件（连接 asr-events.sock，读循环只入队）→ 字幕（记录表合并 +
//! subtitles.jsonl 逐行落盘 + final 入待翻译队列）→ 翻译（预处理 + llama-server
//! 推理 + 质检 + 译文落盘 + 入待播报队列）→ 播报投递（tts-jobs.sock 发译文）；
//! 控制线程独立服务 bridge.sock（Hello/GetStatus + 翻译/播报开关）。
//! 开关启动取 TOML 基线，运行时覆盖由 daemon 统一存 `state.json` 并在就绪/重启时下发。
//! 停止：SIGTERM/SIGINT 置停止标志；停收新事件，放弃在途翻译/播报请求，
//! 丢弃在途队列，字幕存档已逐行 flush，在 daemon 2 s 宽限内退出。

mod control;
mod checks;
mod events;
mod http;
mod preprocess;
mod quality;
mod speech;
mod state;
mod subtitles;
#[cfg(test)]
mod testutil;
mod translate;

use clap::Parser;
use mozart_core::config::{Config, LlmModelConfig};
use mozart_core::thread::{bind_socket, guard_panic, spawn_thread};
use state::{Queues, Shared, Switches};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// 停止标志：信号处理器与各线程共用。
static STOP: AtomicBool = AtomicBool::new(false);

/// 事件→字幕有界通道容量（几十句量级，板端实测后定）。
const EVENT_QUEUE_CAPACITY: usize = 64;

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
#[command(name = "mozart-bridge", version, about = "Mozart 字幕桥")]
struct Cli {
    /// 控制面 socket 路径（daemon 传入）
    #[arg(long, value_name = "PATH")]
    socket: PathBuf,
    /// 配置文件；缺省按 MOZART_CONFIG、./mozart.toml 顺序查找
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
}

/// 线程致命错误传播：绑定本进程全局 STOP（逻辑见 core::thread）。
fn stop_on_fatal(result: Result<(), String>) -> Result<(), String> {
    mozart_core::thread::stop_on_fatal(&STOP, result)
}

/// 依序回收线程：绑定本进程全局 STOP（逻辑见 core::thread）。
fn join_threads(handles: Vec<(&'static str, JoinHandle<Result<(), String>>)>) -> Option<String> {
    mozart_core::thread::join_threads(&STOP, handles)
}

fn run(cli: Cli) -> Result<(), String> {
    // 入口校验一次：[bridge] 等配置段的合法性在 Config::load 内完成。
    let config = Config::load(cli.config.as_deref()).map_err(|err| err.to_string())?;
    install_signal_handlers();

    // 开关：启动取 TOML 基线；运行时覆盖由 daemon 存 state.json 并在就绪/重启时下发。
    let switches = Switches {
        translate_enabled: config.bridge.translate_enabled,
        speech_enabled: config.bridge.speech_enabled
            && std::env::var_os(mozart_core::speech::SUPERVISED_BRIDGE_BOOT_ENV).as_deref() != Some(std::ffi::OsStr::new("1")),
    };

    let shared = Arc::new(Shared::for_target(
        switches,
        config.bridge.subtitles_path.clone(),
        config.bridge.target_language,
    ));
    // partial 暂定翻译：配置期决定的静态开关。
    shared.set_provisional_translate(config.bridge.provisional_translate);
    // 容量已由配置校验保证 ≥ 1。
    let queues = Arc::new(Queues::new(
        config.bridge.translate_queue_capacity as usize,
        config.bridge.speech_queue_capacity as usize,
    ));

    let listener = bind_socket(&cli.socket)?;
    listener
        .listen(4)
        .map_err(|err| format!("listen：{err}"))?;
    let writer = subtitles::JsonlWriter::open(&config.bridge.subtitles_path)
        .map_err(|err| format!("打开字幕 {}：{err}", config.bridge.subtitles_path.display()))?;
    // 纠错表：内置表叠加可选配置文件（文件条目覆盖同键词条）。
    let mut corrections = preprocess::builtin_corrections();
    if let Some(path) = &config.bridge.corrections_path {
        let extra = preprocess::load_corrections(path)?;
        corrections = preprocess::merge_corrections(corrections, extra);
    }
    // 术语表：入口加载校验，中文键并入同音纠错索引，命中对注入翻译提示词。
    let glossary = match &config.bridge.glossary_path {
        Some(path) => preprocess::Glossary::load(path)?,
        None => preprocess::Glossary::empty(),
    };
    let store = Arc::new(subtitles::SubtitleStore::with_terms(
        writer,
        config.bridge.subtitles_path.clone(),
        corrections,
        preprocess::correction_terms(&glossary),
    ));
    let llm_model = config
        .active_llm_model()
        .unwrap_or_else(|| LlmModelConfig::legacy_default(PathBuf::new()));
    let llama = http::LlamaClient::with_model(config.llama_socket(), llm_model);
    let tts_jobs_path = config.tts_jobs_socket();

    // 事件→字幕有界通道：partial 满丢计数，final/refined 阻塞保留（SPEC-05）。
    let (events_tx, events_rx) = mpsc::sync_channel::<events::Event>(EVENT_QUEUE_CAPACITY);

    eprintln!(
        "mozart-bridge: events={} subtitles={} llama={} tts_jobs={} translate={} speech={}",
        config.asr_events_socket().display(),
        config.bridge.subtitles_path.display(),
        config.llama_socket().display(),
        tts_jobs_path.display(),
        switches.translate_enabled,
        switches.speech_enabled,
    );

    let events_handle = {
        let path = config.asr_events_socket();
        let shared = shared.clone();
        spawn_thread("mozart-bridge-events", move || {
            stop_on_fatal(guard_panic(move || {
                events::run(path, events_tx, shared, &STOP)
            }))
        })
        .map_err(|err| format!("启动事件线程：{err}"))?
    };
    let subtitles_handle = {
        let shared = shared.clone();
        let queues = queues.clone();
        let store = store.clone();
        spawn_thread("mozart-bridge-subtitles", move || {
            stop_on_fatal(guard_panic(move || {
                subtitles::run(events_rx, store, queues, shared, &STOP)
            }))
        })
        .map_err(|err| format!("启动字幕线程：{err}"))?
    };
    let translate_handle = {
        let shared = shared.clone();
        let queues = queues.clone();
        let store = store.clone();
        let retry_max = config.bridge.retry_max;
        let config_fragment_hold = config.bridge.fragment_hold_ms;
        spawn_thread("mozart-bridge-translate", move || {
            stop_on_fatal(guard_panic(move || {
                translate::run(
                    queues,
                    shared,
                    store,
                    llama,
                    glossary,
                    retry_max,
                    Duration::from_millis(config_fragment_hold),
                    &STOP,
                )
            }))
        })
        .map_err(|err| format!("启动翻译线程：{err}"))?
    };
    let control_tts_path = tts_jobs_path.clone();
    let speech_handle = {
        let shared = shared.clone();
        let queues = queues.clone();
        spawn_thread("mozart-bridge-speech", move || {
            stop_on_fatal(guard_panic(move || {
                speech::run(queues, shared, tts_jobs_path, &STOP)
            }))
        })
        .map_err(|err| format!("启动投递线程：{err}"))?
    };
    let control_handle = {
        let shared = shared.clone();
        let queues = queues.clone();
        spawn_thread("mozart-bridge-control", move || {
            guard_panic(move || {
                control::serve(listener, shared, queues, control_tts_path, &STOP);
                Ok(())
            })
        })
        .map_err(|err| format!("启动控制线程：{err}"))?
    };

    let failure = join_threads(vec![
        ("events", events_handle),
        ("subtitles", subtitles_handle),
        ("translate", translate_handle),
        ("speech", speech_handle),
        ("control", control_handle),
    ]);
    // 收尾：丢弃在途队列（SPEC-05）；字幕存档已逐行 flush，无需额外写盘。
    queues.discard();
    match failure {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("mozart-bridge: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_contract_matches_supervisor() {
        let cli =
            Cli::try_parse_from(["mozart-bridge", "--socket", "/run/mozart/bridge.sock"]).unwrap();
        assert_eq!(cli.socket, PathBuf::from("/run/mozart/bridge.sock"));
        assert!(cli.config.is_none());

        let cli = Cli::try_parse_from([
            "mozart-bridge",
            "--socket",
            "bridge.sock",
            "--config",
            "mozart.toml",
        ])
        .unwrap();
        assert_eq!(cli.config, Some(PathBuf::from("mozart.toml")));

        assert!(Cli::try_parse_from(["mozart-bridge"]).is_err());
        assert!(Cli::try_parse_from(["mozart-bridge", "--socket"]).is_err());
        assert!(Cli::try_parse_from(["mozart-bridge", "--socket", "s", "--bogus"]).is_err());
    }
}