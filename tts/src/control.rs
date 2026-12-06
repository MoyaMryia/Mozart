//! 控制面服务端（SPEC-05）：tts.sock SEQPACKET + core 信封，Hello/GetStatus。
//! 只读原子计数，不碰合成热路径。连接逐个服务，断开回到 accept。

use crate::state::{Shared, VERSION};
use crate::synth::{SynthCmd, SynthError};
use mozart_core::ctl::schema::{error_body, ok_body};
use mozart_core::ctl::{self, Message, Seqpacket, IDLE_TIMEOUT};
// 任务面（jobs.rs）复用同一 accept/recv 节拍。
pub(crate) use mozart_core::ctl::{ACCEPT_POLL, RECV_POLL};
use serde::Deserialize;
use serde_json::json;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::time::Duration;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyBody {}

fn parse_empty_body(body: &[u8]) -> Result<(), Vec<u8>> {
    if body.is_empty() {
        return Ok(());
    }
    serde_json::from_slice::<EmptyBody>(body)
        .map(|_| ())
        .map_err(|err| error_body(ctl::CODE_INVALID_ARGUMENT, &format!("invalid body: {err}")))
}

/// 服务循环：绑定与监听由调用方完成；停止标志置位后返回。
pub fn serve(
    listener: Seqpacket,
    shared: Arc<Shared>,
    cmd_tx: mpsc::Sender<SynthCmd>,
    stop: &'static AtomicBool,
) {
    while !stop.load(Relaxed) {
        if let Err(err) = listener.wait_readable(Some(ACCEPT_POLL)) {
            if err.kind() == io::ErrorKind::TimedOut {
                continue;
            }
            eprintln!("mozart-tts: control poll: {err}");
            continue;
        }
        let conn = match listener.accept() {
            Ok(conn) => conn,
            Err(err) => {
                eprintln!("mozart-tts: control accept: {err}");
                continue;
            }
        };
        serve_connection(&conn, &shared, &cmd_tx, stop);
    }
}

fn serve_connection(
    conn: &Seqpacket,
    shared: &Shared,
    cmd_tx: &mpsc::Sender<SynthCmd>,
    stop: &AtomicBool,
) {
    let mut idle = Duration::ZERO;
    while !stop.load(Relaxed) {
        let msg = match conn.recv(Some(RECV_POLL)) {
            Ok(msg) => msg,
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                idle += RECV_POLL;
                if idle >= IDLE_TIMEOUT {
                    return;
                }
                continue;
            }
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return,
            Err(err) => {
                eprintln!("mozart-tts: control recv: {err}");
                return;
            }
        };
        idle = Duration::ZERO;
        let type_ = msg.header.type_;
        let request_id = msg.header.request_id;
        let reply = dispatch_with_cmd(&msg, shared, cmd_tx);
        if conn.send(type_, request_id, &reply).is_err() {
            return;
        }
    }
}

/// 命令分发（无合成控制通道重载，供单元测试直接调用）。
#[cfg(test)]
pub fn dispatch(msg: &Message, shared: &Shared) -> Vec<u8> {
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    dispatch_with_cmd(msg, shared, &cmd_tx)
}

/// 命令分发。Hello/GetStatus/LoadModel/UnloadModel/JobStop；未知命令拒绝。
pub fn dispatch_with_cmd(
    msg: &Message,
    shared: &Shared,
    cmd_tx: &mpsc::Sender<SynthCmd>,
) -> Vec<u8> {
    match msg.header.type_ {
        ctl::TTS_HELLO => ok_body(json!({"version": VERSION})),
        ctl::TTS_JOB_STOP => crate::jobs::stop_reply(&msg.body, shared),
        ctl::TTS_GET_STATUS => match serde_json::to_value(shared.status()) {
            Ok(value) => ok_body(value),
            Err(err) => error_body(ctl::CODE_INTERNAL, &err.to_string()),
        },
        ctl::TTS_LOAD_MODEL => handle_load_model(&msg.body, shared, cmd_tx),
        ctl::TTS_UNLOAD_MODEL => handle_unload_model(&msg.body, shared, cmd_tx),
        _ => error_body(ctl::CODE_UNKNOWN_COMMAND, "unknown command"),
    }
}

fn handle_load_model(
    body: &[u8],
    shared: &Shared,
    cmd_tx: &mpsc::Sender<SynthCmd>,
) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body) {
        return reply;
    }
    if shared.model_loaded() {
        return ok_body(json!({"model_loaded": true}));
    }
    if shared.is_busy() {
        return error_body(ctl::CODE_BUSY, "tts synthesis is active");
    }
    let (tx, rx) = mpsc::channel();
    if cmd_tx.send(SynthCmd::Load(tx)).is_err() {
        return error_body(ctl::CODE_INTERNAL, "synth worker stopped");
    }
    match rx.recv() {
        Ok(Ok(())) => ok_body(json!({"model_loaded": true})),
        Ok(Err(SynthError::Busy(reason))) => error_body(ctl::CODE_BUSY, &reason),
        Ok(Err(SynthError::Failed(reason))) => error_body(ctl::CODE_INTERNAL, &reason),
        Err(_) => error_body(ctl::CODE_INTERNAL, "synth worker stopped"),
    }
}

fn handle_unload_model(
    body: &[u8],
    shared: &Shared,
    cmd_tx: &mpsc::Sender<SynthCmd>,
) -> Vec<u8> {
    if let Err(reply) = parse_empty_body(body) {
        return reply;
    }
    if !shared.model_loaded() && !shared.model_loading() {
        return ok_body(json!({"model_loaded": false}));
    }
    if shared.is_busy() {
        return error_body(ctl::CODE_BUSY, "tts synthesis is active");
    }
    let (tx, rx) = mpsc::channel();
    if cmd_tx.send(SynthCmd::Unload(tx)).is_err() {
        return error_body(ctl::CODE_INTERNAL, "synth worker stopped");
    }
    match rx.recv() {
        Ok(Ok(())) => ok_body(json!({"model_loaded": false})),
        Ok(Err(SynthError::Busy(reason))) => error_body(ctl::CODE_BUSY, &reason),
        Ok(Err(SynthError::Failed(reason))) => error_body(ctl::CODE_INTERNAL, &reason),
        Err(_) => error_body(ctl::CODE_INTERNAL, "synth worker stopped"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mozart_core::ctl::Header;
    use serde_json::Value;

    fn message(type_: u16) -> Message {
        Message {
            header: Header::new(type_, 7, 0),
            body: Vec::new(),
        }
    }

    fn data(reply: &[u8]) -> Value {
        let envelope: Value = serde_json::from_slice(reply).unwrap();
        assert_eq!(envelope["status"], "ok");
        envelope["data"].clone()
    }

    #[test]
    fn hello_reports_version() {
        let shared = Shared::new();
        let reply = dispatch(&message(ctl::TTS_HELLO), &shared);
        assert_eq!(data(&reply)["version"], VERSION);
    }

    #[test]
    fn get_status_covers_spec_fields() {
        let shared = Shared::new();
        shared.add_synthesized(3);
        shared.add_failed(1);
        shared.add_skipped(2);
        shared.set_model_loaded(true);
        shared.set_synthesizing(true);
        let status = data(&dispatch(&message(ctl::TTS_GET_STATUS), &shared));
        assert_eq!(status["state"], "synthesizing");
        assert_eq!(status["synthesized"], 3);
        assert_eq!(status["failed"], 1);
        assert_eq!(status["skipped"], 2);
        assert_eq!(status["model_loaded"], true);
        assert_eq!(status["queue_depth"], 0);
        assert_eq!(status["frames_out"], 0);
        assert_eq!(status["output_dropped"], 0);
        assert_eq!(status["last_error"], Value::Null);
        assert_eq!(status["version"], VERSION);
    }

    #[test]
    fn unknown_command_is_rejected() {
        let shared = Shared::new();
        let reply = dispatch(&message(ctl::ASR_HELLO), &shared);
        let envelope: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(envelope["status"], "error");
        assert_eq!(envelope["code"], ctl::CODE_UNKNOWN_COMMAND);
    }

    #[test]
    fn load_and_unload_validate_body_and_busy_guards() {
        let shared = Shared::new();
        let (cmd_tx, cmd_rx) = mpsc::channel();

        // 非空或未知字段被拒。
        let bad = Message {
            header: Header::new(ctl::TTS_LOAD_MODEL, 1, 9),
            body: br#"{"x":1}"#.to_vec(),
        };
        let env: Value = serde_json::from_slice(&dispatch_with_cmd(&bad, &shared, &cmd_tx)).unwrap();
        assert_eq!(env["code"], ctl::CODE_INVALID_ARGUMENT);

        // 已卸载时 Unload 幂等返回 false；已加载时 Load 幂等返回 true。
        let env: Value = serde_json::from_slice(&dispatch_with_cmd(
            &message(ctl::TTS_UNLOAD_MODEL),
            &shared,
            &cmd_tx,
        ))
        .unwrap();
        assert_eq!(env["status"], "ok");
        assert_eq!(env["data"]["model_loaded"], false);

        shared.set_model_loaded(true);
        let env: Value = serde_json::from_slice(&dispatch_with_cmd(
            &message(ctl::TTS_LOAD_MODEL),
            &shared,
            &cmd_tx,
        ))
        .unwrap();
        assert_eq!(env["status"], "ok");
        assert_eq!(env["data"]["model_loaded"], true);

        // 合成/排队中 Unload 被 Busy 拒绝，不发向 synth。
        shared.queue_push();
        let env: Value = serde_json::from_slice(&dispatch_with_cmd(
            &message(ctl::TTS_UNLOAD_MODEL),
            &shared,
            &cmd_tx,
        ))
        .unwrap();
        assert_eq!(env["status"], "error");
        assert_eq!(env["code"], ctl::CODE_BUSY);
        assert!(cmd_rx.try_recv().is_err());
    }
}