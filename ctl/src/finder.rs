//! `mozart-ctl finder` 子命令客户端（SPEC-14）：
//! - 纯标准库 HTTP/1.1（含 `Transfer-Encoding: chunked` 与 SSE 流式读取）经 `UnixStream` 直连 `finder.sock`；
//! - 若 `finder.sock` 尚未监听，自动经 `daemon.sock` 调用 `DAEMON_FINDER_WAKE` 按需唤醒；
//! - 复用 `mozart-ctl` 统一的退出码（0/1/2/3/4/5）、`--json` 与交互确认守卫。

use crate::{
    body_json, call_with_timeout, classify_io, confirm_interactive, is_unreachable, CliError,
    TierArg, EXIT_ERROR, EXIT_REJECTED, EXIT_USAGE,
};
use clap::Subcommand;
use mozart_core::config::Config;
use mozart_core::ctl;
use mozart_core::ctl::schema::DaemonFinderWakeData;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

const SSE_READ_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_HTTP_HEADER_LINES: usize = 128;

#[derive(Subcommand)]
pub(crate) enum FinderAction {
    /// 查看权重检索配置、原料工作区摘要与活跃下载状态
    Status,
    /// 管理数据源与头像源 Skill
    Sources {
        #[command(subcommand)]
        action: FinderSourcesAction,
    },
    /// 向 AI 权重检索助手发起自然语言检索
    Ask {
        /// 自然语言检索需求
        prompt: String,
        /// 可选延续已有会话 id
        #[arg(long, value_name = "SESSION_ID")]
        session_id: Option<String>,
    },
    /// 管理原料工作区条目
    Staging {
        #[command(subcommand)]
        action: FinderStagingAction,
    },
}

#[derive(Subcommand)]
pub(crate) enum FinderSourcesAction {
    /// 列出已加载的权重源与头像源 Skill
    List,
    /// 重新扫描受管 Skill 目录并重建域名策略
    Reload,
}

#[derive(Subcommand)]
pub(crate) enum FinderStagingAction {
    /// 列出原料工作区条目、预检状态与空间配额
    List,
    /// 提交单条或多条已整理原料走 daemon 安装（将暂停业务服务）
    Install {
        /// 一个或多个原料条目 id
        #[arg(required = true, num_args = 1.., value_name = "ITEM_ID")]
        item_ids: Vec<String>,
        /// 可选文件链编译档位（compact/balanced/large/max）
        #[arg(long, value_enum)]
        tier: Option<TierArg>,
        /// 跳过停服交互确认（非交互终端必填）
        #[arg(long)]
        yes: bool,
    },
    /// 删除原料工作区中的指定条目以释放空间
    Remove {
        /// 原料条目 id
        item_id: String,
        /// 跳过删除确认（非交互终端必填）
        #[arg(long)]
        yes: bool,
    },
}

pub(crate) fn run(config: &Config, action: FinderAction, json_output: bool) -> Result<(), CliError> {
    match action {
        FinderAction::Status => finder_status(config, json_output),
        FinderAction::Sources { action } => match action {
            FinderSourcesAction::List => finder_sources_list(config, json_output),
            FinderSourcesAction::Reload => finder_sources_reload(config, json_output),
        },
        FinderAction::Ask { prompt, session_id } => {
            finder_ask(config, &prompt, session_id.as_deref(), json_output)
        }
        FinderAction::Staging { action } => match action {
            FinderStagingAction::List => finder_staging_list(config, json_output),
            FinderStagingAction::Install {
                item_ids,
                tier,
                yes,
            } => finder_staging_install(config, &item_ids, tier, yes, json_output),
            FinderStagingAction::Remove { item_id, yes } => {
                finder_staging_remove(config, &item_id, yes, json_output)
            }
        },
    }
}

fn finder_status(config: &Config, json_output: bool) -> Result<(), CliError> {
    let timeout = default_http_timeout(config);
    let cfg = http_json(config, "GET", "/api/v1/finder/config", None, timeout)?;
    let staging = http_json(config, "GET", "/api/v1/finder/staging", None, timeout)?;
    if json_output {
        println!("{}", json!({"config": cfg, "staging": staging}));
        return Ok(());
    }
    print!("{}", format_finder_status(&cfg, &staging));
    Ok(())
}

fn finder_sources_list(config: &Config, json_output: bool) -> Result<(), CliError> {
    let timeout = default_http_timeout(config);
    let data = http_json(config, "GET", "/api/v1/finder/sources", None, timeout)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    print!("{}", format_sources_table(&data));
    Ok(())
}

fn finder_sources_reload(config: &Config, json_output: bool) -> Result<(), CliError> {
    let timeout = default_http_timeout(config);
    let data = http_json(
        config,
        "POST",
        "/api/v1/finder/sources/reload",
        Some(b"{}"),
        timeout,
    )?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    let count = data
        .get("count")
        .and_then(Value::as_u64)
        .or_else(|| {
            data.get("sources")
                .and_then(Value::as_array)
                .map(|a| a.len() as u64)
        });
    match count {
        Some(n) => println!("sources reloaded: {n}"),
        None => println!("sources reloaded"),
    }
    Ok(())
}

fn finder_ask(
    config: &Config,
    prompt: &str,
    session_id: Option<&str>,
    json_output: bool,
) -> Result<(), CliError> {
    if prompt.trim().is_empty() {
        return Err(CliError::new(EXIT_USAGE, "prompt must not be empty"));
    }
    let mut payload = serde_json::Map::new();
    payload.insert("message".to_string(), Value::String(prompt.to_string()));
    if let Some(sid) = session_id {
        payload.insert("session_id".to_string(), Value::String(sid.to_string()));
    }
    let body = body_json(&Value::Object(payload))?;

    let mut stream = connect_finder(config)?;
    let write_timeout = Duration::from_millis(config.daemon.rpc_timeout_ms.max(5_000));
    stream
        .set_write_timeout(Some(write_timeout))
        .map_err(classify_io)?;
    stream
        .set_read_timeout(Some(SSE_READ_TIMEOUT))
        .map_err(classify_io)?;

    write_http_request(
        &mut stream,
        "POST",
        "/api/v1/finder/chat",
        "text/event-stream",
        Some(&body),
    )
    .map_err(classify_io)?;

    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader)?;
    let body_reader = HttpBodyReader::from_head(reader, &head);
    if !(200..300).contains(&head.status_code) {
        let mut raw = Vec::new();
        let mut body_reader = body_reader;
        body_reader.read_to_end(&mut raw).map_err(classify_io)?;
        return Err(parse_finder_json(head.status_code, &raw)
            .expect_err("non-2xx HTTP status always maps to CliError"));
    }

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    consume_sse_stream(
        BufReader::new(body_reader),
        json_output,
        &mut stdout,
        &mut stderr,
    )
}

fn finder_staging_list(config: &Config, json_output: bool) -> Result<(), CliError> {
    let timeout = default_http_timeout(config);
    let data = http_json(config, "GET", "/api/v1/finder/staging", None, timeout)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    print!("{}", format_staging_list(&data));
    Ok(())
}

fn finder_staging_install(
    config: &Config,
    item_ids: &[String],
    tier: Option<TierArg>,
    yes: bool,
    json_output: bool,
) -> Result<(), CliError> {
    for id in item_ids {
        validate_item_id(id)?;
    }
    let prompt = if item_ids.len() == 1 {
        format!(
            "确认来源合规与个人设备自用，并从原料工作区安装 '{}'（将暂停实时音频与语音服务数分钟，完成后自动恢复），是否继续？",
            item_ids[0]
        )
    } else {
        format!(
            "确认来源合规与个人设备自用，并从原料工作区按序批量安装 {} 个模型（将暂停实时音频与语音服务，完成后自动恢复），是否继续？",
            item_ids.len()
        )
    };
    confirm_interactive(
        yes,
        &prompt,
        "finder staging install requires interactive confirmation or --yes",
    )?;

    let (path, payload) = if item_ids.len() == 1 {
        let mut obj = serde_json::Map::new();
        obj.insert("confirm_stop_services".to_string(), Value::Bool(true));
        obj.insert("compliance_confirmed".to_string(), Value::Bool(true));
        if let Some(t) = tier {
            obj.insert("tier".to_string(), Value::String(t.as_str().to_string()));
        }
        (
            format!("/api/v1/finder/staging/{}/install", item_ids[0]),
            Value::Object(obj),
        )
    } else {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "item_ids".to_string(),
            Value::Array(item_ids.iter().cloned().map(Value::String).collect()),
        );
        obj.insert("confirm_stop_services".to_string(), Value::Bool(true));
        obj.insert("compliance_confirmed".to_string(), Value::Bool(true));
        if let Some(t) = tier {
            obj.insert("tier".to_string(), Value::String(t.as_str().to_string()));
        }
        (
            "/api/v1/finder/staging/install-batch".to_string(),
            Value::Object(obj),
        )
    };
    let body = body_json(&payload)?;
    let timeout = Duration::from_millis(ctl::request_timeout_ms(
        config.daemon.rpc_timeout_ms,
        ctl::DAEMON_MODEL_IMPORT_SUBMIT,
    ));
    let data = http_json(config, "POST", &path, Some(&body), timeout)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    if item_ids.len() == 1 {
        let job_id = data.get("job_id").and_then(Value::as_str).unwrap_or("-");
        let model_id = data.get("model_id").and_then(Value::as_str).unwrap_or("-");
        let state = data.get("state").and_then(Value::as_str).unwrap_or("running");
        println!("import started: job={job_id} model={model_id} state={state}");
    } else {
        let batch_id = data.get("batch_id").and_then(Value::as_str).unwrap_or("-");
        let count = data
            .get("jobs")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(item_ids.len());
        println!("batch import started: batch={batch_id} jobs={count}");
        if let Some(jobs) = data.get("jobs").and_then(Value::as_array) {
            for job in jobs {
                let job_id = job.get("job_id").and_then(Value::as_str).unwrap_or("-");
                let model_id = job.get("model_id").and_then(Value::as_str).unwrap_or("-");
                let state = job.get("state").and_then(Value::as_str).unwrap_or("running");
                println!("  job={job_id} model={model_id} state={state}");
            }
        }
    }
    Ok(())
}

fn finder_staging_remove(
    config: &Config,
    item_id: &str,
    yes: bool,
    json_output: bool,
) -> Result<(), CliError> {
    validate_item_id(item_id)?;
    confirm_interactive(
        yes,
        &format!("将删除原料工作区条目 '{item_id}'，是否继续？"),
        "finder staging remove requires interactive confirmation or --yes",
    )?;
    let timeout = default_http_timeout(config);
    let path = format!("/api/v1/finder/staging/{item_id}");
    let data = http_json(config, "DELETE", &path, None, timeout)?;
    if json_output {
        println!("{data}");
        return Ok(());
    }
    println!("staging removed: {item_id}");
    Ok(())
}

fn validate_item_id(item_id: &str) -> Result<(), CliError> {
    if item_id.is_empty()
        || item_id == "."
        || item_id == ".."
        || item_id.contains('/')
        || item_id.contains('\\')
        || item_id.contains('?')
        || item_id.contains('#')
        || item_id.contains('%')
        || item_id
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(CliError::new(
            EXIT_USAGE,
            format!("invalid staging item_id: '{item_id}'"),
        ));
    }
    Ok(())
}

fn default_http_timeout(config: &Config) -> Duration {
    Duration::from_millis(ctl::config_set_timeout_ms(config.daemon.rpc_timeout_ms))
}

fn connect_finder(config: &Config) -> Result<UnixStream, CliError> {
    let finder_sock = config.finder_socket();
    match UnixStream::connect(&finder_sock) {
        Ok(stream) => Ok(stream),
        Err(err) if is_unreachable(&err) => {
            let wake_timeout = ctl::request_timeout_ms(
                config.daemon.rpc_timeout_ms,
                ctl::DAEMON_FINDER_WAKE,
            )
            .max(config.daemon.start_timeout_ms.saturating_add(1_000));
            let wake_data = call_with_timeout(config, ctl::DAEMON_FINDER_WAKE, b"{}", wake_timeout)?;
            let wake: DaemonFinderWakeData = serde_json::from_value(wake_data).map_err(|err| {
                CliError::new(EXIT_ERROR, format!("invalid finder wake payload: {err}"))
            })?;
            let target = if wake.socket_path.is_empty() {
                finder_sock
            } else {
                PathBuf::from(wake.socket_path)
            };
            UnixStream::connect(&target).map_err(classify_io)
        }
        Err(err) => Err(classify_io(err)),
    }
}

fn http_json(
    config: &Config,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    read_timeout: Duration,
) -> Result<Value, CliError> {
    let mut stream = connect_finder(config)?;
    let write_timeout = Duration::from_millis(config.daemon.rpc_timeout_ms.max(5_000));
    stream
        .set_write_timeout(Some(write_timeout))
        .map_err(classify_io)?;
    stream
        .set_read_timeout(Some(read_timeout))
        .map_err(classify_io)?;

    write_http_request(&mut stream, method, path, "application/json", body).map_err(classify_io)?;
    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader)?;
    let mut body_reader = HttpBodyReader::from_head(reader, &head);
    let mut raw = Vec::new();
    body_reader.read_to_end(&mut raw).map_err(classify_io)?;
    parse_finder_json(head.status_code, &raw)
}

fn write_http_request(
    writer: &mut impl Write,
    method: &str,
    path: &str,
    accept: &str,
    body: Option<&[u8]>,
) -> io::Result<()> {
    write!(
        writer,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: {accept}\r\nConnection: close\r\n"
    )?;
    if let Some(bytes) = body {
        write!(
            writer,
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            bytes.len()
        )?;
    }
    writer.write_all(b"\r\n")?;
    if let Some(bytes) = body {
        writer.write_all(bytes)?;
    }
    writer.flush()
}

struct HttpHead {
    status_code: u16,
    content_length: Option<u64>,
    chunked: bool,
}

fn read_http_head(reader: &mut impl BufRead) -> Result<HttpHead, CliError> {
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line).map_err(classify_io)?;
    if n == 0 {
        return Err(CliError::new(EXIT_ERROR, "finder closed connection before HTTP status"));
    }
    let mut parts = status_line.trim().split_whitespace();
    let proto = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    let status_code: u16 = code_str.parse().map_err(|_| {
        CliError::new(
            EXIT_ERROR,
            format!("invalid HTTP status line from finder: {}", status_line.trim()),
        )
    })?;
    if !proto.starts_with("HTTP/1.") {
        return Err(CliError::new(
            EXIT_ERROR,
            format!("unsupported HTTP protocol from finder: {proto}"),
        ));
    }

    let mut content_length = None;
    let mut chunked = false;
    for _ in 0..MAX_HTTP_HEADER_LINES {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(classify_io)?;
        if n == 0 {
            return Err(CliError::new(
                EXIT_ERROR,
                "finder closed connection inside HTTP headers",
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Ok(HttpHead {
                status_code,
                content_length,
                chunked,
            });
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = value.parse::<u64>() {
                    content_length = Some(len);
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    Err(CliError::new(EXIT_ERROR, "HTTP response headers exceed limit"))
}

enum HttpBodyReader<R: BufRead> {
    Chunked(ChunkedReader<R>),
    Fixed { reader: R, remaining: u64 },
    Eof(R),
}

impl<R: BufRead> HttpBodyReader<R> {
    fn from_head(reader: R, head: &HttpHead) -> Self {
        if head.chunked {
            Self::Chunked(ChunkedReader::new(reader))
        } else if let Some(len) = head.content_length {
            Self::Fixed {
                reader,
                remaining: len,
            }
        } else {
            Self::Eof(reader)
        }
    }
}

impl<R: BufRead> Read for HttpBodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Chunked(chunked) => chunked.read(buf),
            Self::Fixed { reader, remaining } => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let max = (buf.len() as u64).min(*remaining) as usize;
                let n = reader.read(&mut buf[..max])?;
                *remaining -= n as u64;
                Ok(n)
            }
            Self::Eof(reader) => reader.read(buf),
        }
    }
}

enum ChunkState {
    Size,
    Data(usize),
    TrailerCrlf,
    Done,
}

struct ChunkedReader<R: BufRead> {
    inner: R,
    state: ChunkState,
}

impl<R: BufRead> ChunkedReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            state: ChunkState::Size,
        }
    }
}

impl<R: BufRead> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.state {
                ChunkState::Done => return Ok(0),
                ChunkState::TrailerCrlf => {
                    let mut line = String::new();
                    let n = self.inner.read_line(&mut line)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "unexpected EOF after HTTP chunk",
                        ));
                    }
                    self.state = ChunkState::Size;
                }
                ChunkState::Size => {
                    let mut line = String::new();
                    let n = self.inner.read_line(&mut line)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "unexpected EOF reading HTTP chunk size",
                        ));
                    }
                    let size_part = line
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim();
                    let size = usize::from_str_radix(size_part, 16).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid HTTP chunk size: {size_part}"),
                        )
                    })?;
                    if size == 0 {
                        loop {
                            let mut trailer = String::new();
                            let n = self.inner.read_line(&mut trailer)?;
                            if n == 0 || trailer.trim_end_matches(['\r', '\n']).is_empty() {
                                break;
                            }
                        }
                        self.state = ChunkState::Done;
                        return Ok(0);
                    }
                    self.state = ChunkState::Data(size);
                }
                ChunkState::Data(rem) => {
                    let max = buf.len().min(rem);
                    let n = self.inner.read(&mut buf[..max])?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "unexpected EOF inside HTTP chunk payload",
                        ));
                    }
                    let left = rem - n;
                    self.state = if left == 0 {
                        ChunkState::TrailerCrlf
                    } else {
                        ChunkState::Data(left)
                    };
                    return Ok(n);
                }
            }
        }
    }
}

fn parse_finder_json(status_code: u16, raw: &[u8]) -> Result<Value, CliError> {
    if raw.is_empty() {
        return if (200..300).contains(&status_code) {
            Ok(json!({}))
        } else {
            Err(CliError::new(EXIT_REJECTED, format!("HTTP {status_code}")))
        };
    }
    let val: Value = match serde_json::from_slice(raw) {
        Ok(val) => val,
        Err(err) => {
            if !(200..300).contains(&status_code) {
                let text = String::from_utf8_lossy(raw);
                return Err(CliError::new(
                    EXIT_REJECTED,
                    format!("HTTP {status_code}: {}", text.trim()),
                ));
            }
            return Err(CliError::new(
                EXIT_ERROR,
                format!("invalid JSON response from finder: {err}"),
            ));
        }
    };

    if let Some(obj) = val.as_object() {
        if let Some(status) = obj.get("status").and_then(Value::as_str) {
            if status == "ok" && (200..300).contains(&status_code) {
                return Ok(obj.get("data").cloned().unwrap_or(Value::Null));
            }
            if status == "error" || status_code >= 400 {
                let code = obj.get("code").and_then(Value::as_str).unwrap_or("Error");
                let reason = obj.get("reason").and_then(Value::as_str).unwrap_or("");
                return Err(CliError::new(EXIT_REJECTED, format!("{code}: {reason}")));
            }
        }
    }
    if (200..300).contains(&status_code) {
        Ok(val)
    } else {
        Err(CliError::new(
            EXIT_REJECTED,
            format!("HTTP {status_code}: {val}"),
        ))
    }
}

fn consume_sse_stream(
    mut reader: impl BufRead,
    json_output: bool,
    out: &mut impl Write,
    err_out: &mut impl Write,
) -> Result<(), CliError> {
    let mut event_name = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut need_newline = false;
    let mut stream_error: Option<CliError> = None;

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(classify_io)?;
        if n == 0 {
            if !data_lines.is_empty() {
                if let Err(err) = dispatch_sse_event(
                    &event_name,
                    &data_lines.join("\n"),
                    json_output,
                    &mut need_newline,
                    out,
                    err_out,
                ) {
                    stream_error = Some(err);
                }
            }
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if !data_lines.is_empty() {
                let joined = data_lines.join("\n");
                let res = dispatch_sse_event(
                    &event_name,
                    &joined,
                    json_output,
                    &mut need_newline,
                    out,
                    err_out,
                );
                event_name.clear();
                data_lines.clear();
                if let Err(err) = res {
                    stream_error = Some(err);
                    break;
                }
            } else {
                event_name.clear();
            }
            continue;
        }
        if trimmed.starts_with(':') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("event:") {
            event_name = rest.trim().to_string();
        } else if let Some(rest) = trimmed.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(value.to_string());
        }
    }

    if !json_output && need_newline {
        let _ = writeln!(out);
        let _ = out.flush();
    }
    match stream_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn dispatch_sse_event(
    raw_event: &str,
    raw_data: &str,
    json_output: bool,
    need_newline: &mut bool,
    out: &mut impl Write,
    err_out: &mut impl Write,
) -> Result<(), CliError> {
    let parsed = serde_json::from_str::<Value>(raw_data).ok();
    let event_type = if !raw_event.is_empty() {
        raw_event.to_string()
    } else if let Some(val) = &parsed {
        val.get("event")
            .or_else(|| val.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("message")
            .to_string()
    } else {
        "message".to_string()
    };

    if json_output {
        let data_val = parsed.clone().unwrap_or_else(|| Value::String(raw_data.to_string()));
        writeln!(out, "{}", json!({"event": event_type, "data": data_val}))
            .and_then(|()| out.flush())
            .map_err(|err| CliError::new(EXIT_ERROR, format!("write output: {err}")))?;
        if event_type == "error" {
            let (code, reason) = extract_error_fields(parsed.as_ref(), raw_data);
            return Err(CliError::new(EXIT_REJECTED, format!("{code}: {reason}")));
        }
        return Ok(());
    }

    match event_type.as_str() {
        "text_delta" => {
            let text = parsed
                .as_ref()
                .and_then(|v| {
                    v.get("delta")
                        .or_else(|| v.get("text"))
                        .or_else(|| v.get("content"))
                        .and_then(Value::as_str)
                        .or_else(|| v.as_str())
                })
                .unwrap_or(raw_data);
            write!(out, "{text}")
                .and_then(|()| out.flush())
                .map_err(|err| CliError::new(EXIT_ERROR, format!("write output: {err}")))?;
            *need_newline = !text.ends_with('\n');
        }
        "status_hint" => {
            let hint = parsed
                .as_ref()
                .and_then(|v| {
                    v.get("message")
                        .or_else(|| v.get("text"))
                        .or_else(|| v.get("hint"))
                        .and_then(Value::as_str)
                        .or_else(|| v.as_str())
                })
                .unwrap_or(raw_data);
            if !hint.trim().is_empty() {
                let _ = writeln!(err_out, "[status] {hint}");
                let _ = err_out.flush();
            }
        }
        "cards" => {
            if *need_newline {
                let _ = writeln!(out);
                *need_newline = false;
            }
            if let Some(val) = &parsed {
                render_cards(val, out)?;
            } else {
                let _ = writeln!(out, "{raw_data}");
            }
            let _ = out.flush();
        }
        "action_proposal" => {
            if *need_newline {
                let _ = writeln!(out);
                *need_newline = false;
            }
            if let Some(val) = &parsed {
                render_proposal(val, out)?;
            } else {
                let _ = writeln!(out, "proposal: {raw_data}");
            }
            let _ = out.flush();
        }
        "done" => {
            if *need_newline {
                let _ = writeln!(out);
                *need_newline = false;
            }
            let _ = out.flush();
        }
        "error" => {
            if *need_newline {
                let _ = writeln!(out);
                *need_newline = false;
            }
            let (code, reason) = extract_error_fields(parsed.as_ref(), raw_data);
            return Err(CliError::new(EXIT_REJECTED, format!("{code}: {reason}")));
        }
        _ => {}
    }
    Ok(())
}

fn extract_error_fields<'a>(parsed: Option<&'a Value>, raw: &'a str) -> (&'a str, &'a str) {
    if let Some(val) = parsed {
        let code = val.get("code").and_then(Value::as_str).unwrap_or("Error");
        let reason = val
            .get("reason")
            .or_else(|| val.get("message"))
            .and_then(Value::as_str)
            .unwrap_or(raw);
        (code, reason)
    } else {
        ("Error", raw)
    }
}

fn render_cards(val: &Value, out: &mut impl Write) -> Result<(), CliError> {
    let cards: Vec<&Value> = if let Some(arr) = val.get("cards").and_then(Value::as_array) {
        arr.iter().collect()
    } else if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else {
        vec![val]
    };
    for card in cards {
        let title = card
            .get("display_name")
            .or_else(|| card.get("title"))
            .or_else(|| card.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let id = card
            .get("candidate_id")
            .or_else(|| card.get("item_id"))
            .and_then(Value::as_str);
        let source = card.get("source_id").and_then(Value::as_str);
        let repo = card.get("repo_id").and_then(Value::as_str);
        let license = card.get("license").and_then(Value::as_str);
        let size = card
            .get("size_bytes")
            .or_else(|| card.get("total_bytes"))
            .and_then(Value::as_u64)
            .map(format_bytes);
        let url = card.get("page_url").and_then(Value::as_str);

        let mut meta = Vec::new();
        if let Some(id) = id {
            meta.push(format!("id={id}"));
        }
        match (source, repo) {
            (Some(s), Some(r)) => meta.push(format!("source={s}:{r}")),
            (Some(s), None) => meta.push(format!("source={s}")),
            (None, Some(r)) => meta.push(format!("repo={r}")),
            (None, None) => {}
        }
        if let Some(lic) = license {
            meta.push(format!("license={lic}"));
        }
        if let Some(sz) = size {
            meta.push(format!("size={sz}"));
        }
        if meta.is_empty() {
            writeln!(out, "- {title}")
        } else {
            writeln!(out, "- {title} ({})", meta.join(", "))
        }
        .map_err(|err| CliError::new(EXIT_ERROR, format!("write output: {err}")))?;
        if let Some(url) = url {
            writeln!(out, "  url: {url}")
                .map_err(|err| CliError::new(EXIT_ERROR, format!("write output: {err}")))?;
        }
    }
    Ok(())
}

fn render_proposal(val: &Value, out: &mut impl Write) -> Result<(), CliError> {
    let proposal_id = val
        .get("proposal_id")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let action_type = val
        .get("action_type")
        .and_then(Value::as_str)
        .unwrap_or("action");
    let summary = val
        .get("summary")
        .or_else(|| val.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("");
    writeln!(out, "[proposal {proposal_id}] {action_type}: {summary}")
        .map_err(|err| CliError::new(EXIT_ERROR, format!("write output: {err}")))
}

fn format_finder_status(cfg: &Value, staging: &Value) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let enabled = cfg
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let llm_model = cfg
        .get("llm_model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let llm_base_url = cfg
        .get("llm_base_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let key_configured = cfg
        .get("api_key_configured")
        .or_else(|| cfg.get("has_api_key"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let key_hint = cfg
        .get("api_key_hint")
        .or_else(|| cfg.get("api_key_masked"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let _ = writeln!(&mut out, "enabled  {}", if enabled { "yes" } else { "no" });
    let _ = writeln!(&mut out, "llm      model={llm_model} base_url={llm_base_url}");
    match (key_configured, key_hint) {
        (true, Some(hint)) => {
            let _ = writeln!(&mut out, "api_key  configured ({hint})");
        }
        (true, None) => {
            let _ = writeln!(&mut out, "api_key  configured");
        }
        (false, _) => {
            let _ = writeln!(&mut out, "api_key  not-configured");
        }
    }
    if let Some(steps) = cfg.get("max_tool_steps").and_then(Value::as_u64) {
        if steps == 0 {
            let _ = writeln!(&mut out, "steps    unlimited");
        } else {
            let _ = writeln!(&mut out, "steps    {steps}");
        }
    }

    let items_count = staging
        .get("items")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let used_bytes = staging
        .get("used_bytes")
        .or_else(|| staging.get("total_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let max_bytes = staging
        .get("max_staging_bytes")
        .or_else(|| staging.get("quota_bytes"))
        .or_else(|| cfg.get("max_staging_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if max_bytes > 0 {
        let _ = writeln!(
            &mut out,
            "staging  items={items_count} used={}/{}",
            format_bytes(used_bytes),
            format_bytes(max_bytes)
        );
    } else {
        let _ = writeln!(
            &mut out,
            "staging  items={items_count} used={}",
            format_bytes(used_bytes)
        );
    }
    if let Some(dl) = staging
        .get("active_download")
        .filter(|v| v.get("active").and_then(Value::as_bool) == Some(true))
    {
        let stage = dl
            .get("stage")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("downloading");
        let mut parts = vec![stage.to_string()];
        if let Some(pct) = dl.get("percent").and_then(Value::as_u64) {
            parts.push(format!("{pct}%"));
        }
        if let Some(title) = dl
            .get("title")
            .or_else(|| dl.get("current_file"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(title.to_string());
        }
        if let Some(err) = dl
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("error={err}"));
        }
        let _ = writeln!(&mut out, "download {}", parts.join(" "));
    }
    out
}

fn format_sources_table(data: &Value) -> String {
    use std::fmt::Write as _;
    let sources = data
        .get("sources")
        .and_then(Value::as_array)
        .or_else(|| data.as_array());
    let Some(sources) = sources else {
        return "no sources\n".to_string();
    };
    if sources.is_empty() {
        return "no sources\n".to_string();
    }
    let mut out = String::new();
    let _ = writeln!(
        &mut out,
        "{:<18} {:<20} {:<14} ENABLED",
        "SOURCE", "NAME", "KINDS"
    );
    for src in sources {
        let name = src
            .get("name")
            .or_else(|| src.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let display = src
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(name);
        let kinds = src
            .get("asset_kinds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_string());
        let enabled = src.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let _ = writeln!(
            &mut out,
            "{:<18} {:<20} {:<14} {}",
            name,
            display,
            kinds,
            if enabled { "yes" } else { "no" }
        );
    }
    out
}

fn format_staging_list(data: &Value) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let used = data
        .get("used_bytes")
        .or_else(|| data.get("total_bytes"))
        .and_then(Value::as_u64);
    let max = data
        .get("max_staging_bytes")
        .or_else(|| data.get("quota_bytes"))
        .and_then(Value::as_u64);
    if let (Some(u), Some(m)) = (used, max) {
        let _ = writeln!(&mut out, "quota    {}/{}", format_bytes(u), format_bytes(m));
    }
    let items = data
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| data.as_array());
    let Some(items) = items else {
        let _ = writeln!(&mut out, "no staging items");
        return out;
    };
    if items.is_empty() {
        let _ = writeln!(&mut out, "no staging items");
        return out;
    }
    let _ = writeln!(
        &mut out,
        "{:<22} {:<18} {:<18} {:<10} STATUS",
        "ITEM", "MODEL_ID", "NAME", "SIZE"
    );
    for item in items {
        let id = item.get("item_id").and_then(Value::as_str).unwrap_or("-");
        let model_id = item
            .get("model_id")
            .or_else(|| item.get("suggested_model_id"))
            .and_then(Value::as_str)
            .unwrap_or("-");
        let name = item
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let size = item
            .get("total_bytes")
            .or_else(|| item.get("size_bytes"))
            .and_then(Value::as_u64)
            .map(format_bytes)
            .unwrap_or_else(|| "-".to_string());
        let installed = item.get("installed").and_then(Value::as_bool) == Some(true);
        let preflight = item
            .get("preflight")
            .and_then(Value::as_str)
            .or_else(|| item.get("preflight_status").and_then(Value::as_str))
            .or_else(|| {
                item.get("preflight_detail")
                    .and_then(|d| d.get("status"))
                    .and_then(Value::as_str)
            });
        let status = if installed {
            "installed"
        } else {
            preflight.unwrap_or("unknown")
        };
        let _ = writeln!(
            &mut out,
            "{:<22} {:<18} {:<18} {:<10} {}",
            id, model_id, name, size, status
        );
    }
    out
}

fn format_bytes(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_finder_status_hides_idle_download_and_renders_active_download() {
        let cfg = json!({
            "enabled": true,
            "llm_model": "demo-chat",
            "llm_base_url": "https://api.example.invalid/v1",
            "api_key_configured": true,
            "api_key_hint": "sk-...demo",
            "max_tool_steps": 0,
            "max_staging_bytes": 2_147_483_648u64
        });
        let idle_staging = json!({
            "items": [],
            "used_bytes": 0,
            "max_staging_bytes": 2_147_483_648u64,
            "active_download": {
                "active": false,
                "bytes_downloaded": 0,
                "downloaded_bytes": 0,
                "files_done": 0,
                "files_total": 0
            }
        });
        let idle_text = format_finder_status(&cfg, &idle_staging);
        assert!(idle_text.contains("steps    unlimited"), "{idle_text}");
        assert!(!idle_text.contains("download "), "{idle_text}");

        let capped_cfg = json!({
            "enabled": true,
            "llm_model": "demo-chat",
            "llm_base_url": "https://api.example.invalid/v1",
            "api_key_configured": true,
            "max_tool_steps": 24
        });
        let capped_text = format_finder_status(&capped_cfg, &idle_staging);
        assert!(capped_text.contains("steps    24"), "{capped_text}");

        let active_staging = json!({
            "items": [],
            "used_bytes": 1_048_576u64,
            "max_staging_bytes": 2_147_483_648u64,
            "active_download": {
                "active": true,
                "stage": "downloading",
                "percent": 42,
                "title": "Demo Voice",
                "bytes_downloaded": 1_048_576u64,
                "downloaded_bytes": 1_048_576u64,
                "files_done": 0,
                "files_total": 1
            }
        });
        let active_text = format_finder_status(&cfg, &active_staging);
        assert!(
            active_text.contains("download downloading 42% Demo Voice"),
            "{active_text}"
        );
    }

    #[test]
    fn format_staging_list_displays_real_preflight_states() {
        let staging = json!({
            "used_bytes": 10_485_760u64,
            "max_staging_bytes": 2_147_483_648u64,
            "items": [
                {
                    "item_id": "item-ok",
                    "model_id": "demo-ok",
                    "display_name": "Demo OK",
                    "total_bytes": 5_242_880u64,
                    "preflight": "ok",
                    "installed": false
                },
                {
                    "item_id": "item-bad",
                    "model_id": "demo-bad",
                    "display_name": "Demo Bad",
                    "total_bytes": 5_242_880u64,
                    "preflight": "incompatible",
                    "installed": false
                },
                {
                    "item_id": "item-done",
                    "model_id": "demo-done",
                    "display_name": "Demo Done",
                    "total_bytes": 5_242_880u64,
                    "preflight": "ok",
                    "installed": true
                }
            ]
        });
        let rendered = format_staging_list(&staging);
        assert!(rendered.contains("item-ok") && rendered.contains(" ok\n"), "{rendered}");
        assert!(
            rendered.contains("item-bad") && rendered.contains(" incompatible\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("item-done") && rendered.contains(" installed\n"),
            "{rendered}"
        );
        assert!(!rendered.contains("ready"), "{rendered}");
    }
}
