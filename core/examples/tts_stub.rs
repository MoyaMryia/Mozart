//! TTS 进程协议桩：只实现 SPEC-05 控制面（Hello/GetStatus/LoadModel/UnloadModel），不合成、不重采样。

mod stub_common;

use mozart_core::ctl::schema::TtsStatus;
use mozart_core::ctl::{self, Message};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use stub_common::{body, expect_known, fail, ok, parse_args_with_defer_load, serve};

struct State {
    model_loaded: AtomicBool,
    busy_file: Option<PathBuf>,
}

impl State {
    fn is_busy(&self) -> bool {
        self.busy_file.as_ref().is_some_and(|path| path.exists())
    }
}

fn main() {
    let (args, defer_load) = parse_args_with_defer_load("mozart-tts-stub");
    let state = State {
        model_loaded: AtomicBool::new(!defer_load),
        busy_file: std::env::var_os("MOZART_TTS_STUB_BUSY_FILE").map(PathBuf::from),
    };
    serve(args, move |msg| handle(msg, &state));
}

fn handle(msg: &Message, state: &State) -> Vec<u8> {
    let known = [
        ctl::TTS_HELLO,
        ctl::TTS_GET_STATUS,
        ctl::TTS_LOAD_MODEL,
        ctl::TTS_UNLOAD_MODEL,
        ctl::TTS_JOB_STOP,
    ];
    if let Err(reply) = expect_known(msg, &known) {
        return reply;
    }
    if let Err(reply) = body(msg) {
        return reply;
    }
    match msg.header.type_ {
        ctl::TTS_HELLO => ok(json!({"version": "0.1.0", "stub": true})),
        ctl::TTS_LOAD_MODEL => {
            if !state.model_loaded.load(Ordering::SeqCst) && state.is_busy() {
                return fail(ctl::CODE_BUSY, "tts synthesis is active");
            }
            state.model_loaded.store(true, Ordering::SeqCst);
            ok(json!({"model_loaded": true}))
        }
        ctl::TTS_UNLOAD_MODEL => {
            if state.is_busy() {
                return fail(ctl::CODE_BUSY, "tts synthesis is active");
            }
            state.model_loaded.store(false, Ordering::SeqCst);
            ok(json!({"model_loaded": false}))
        }
        ctl::TTS_JOB_STOP if std::env::var_os("MOZART_TTS_STUB_STOP_FAULT")
            .is_some_and(|path| std::path::Path::new(&path).exists()) => fail(ctl::CODE_NOT_READY, "stop fault"),
        ctl::TTS_JOB_STOP => match serde_json::from_slice::<mozart_core::speech::StopFence>(&msg.body) {
            Ok(fence) => ok(json!({"stopped": true, "cutoff_ns": fence.cutoff_ns})),
            Err(_) => fail(ctl::CODE_INVALID_ARGUMENT, "missing stop fence"),
        },
        ctl::TTS_GET_STATUS => {
            let busy = state.is_busy();
            let status = TtsStatus {
                state: if busy { "synthesizing" } else { "idle" }.to_string(),
                queue_depth: u32::from(busy),
                model_loaded: state.model_loaded.load(Ordering::SeqCst),
                version: "0.1.0".to_string(),
                ..Default::default()
            };
            ok(serde_json::to_value(status).expect("TtsStatus is JSON-serializable"))
        }
        _ => unreachable!("expect_known covers all commands"),
    }
}