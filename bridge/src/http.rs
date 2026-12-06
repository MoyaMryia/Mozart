//! llama-server HTTP 客户端（SPEC-05 翻译）：Unix socket + 原生 HTTP/1.1，
//! POST /v1/chat/completions，按 `LlmModelConfig` 与 `PromptProfile` 策略构造请求。
//! 每请求一连（Connection: close），不维护长连接；连通状态由调用方
//! 按请求结果记入共享状态（GetStatus 的 llama_connected 与最近成功失败）。
//! 收发用 poll 分步等待：停止标志置位即放弃在途请求（daemon 2 s 宽限），
//! 单请求总时限 REQUEST_TIMEOUT。

use crate::checks::ContextItem;
use mozart_core::config::{LlmModelConfig, PromptProfile, TargetLanguage};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// 双向翻译共用的忠实度要求。
const TRANSLATION_RULES: &str = "Return only the translation. Preserve names, years, numbers, negation and uncertainty exactly. \
Use Arabic numerals for years and large quantities. \
Do not invent context, people, relationships or events. \
Keep direct address as direct address, not a possession or a family relationship.";

/// 单请求总时限（含收发）。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 连接时限：监听积压满时 connect 不无限阻塞。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// connect 重试步长：AF_UNIX 积压满时轮询重试的粒度（与 core Seqpacket 一致）。
const CONNECT_RETRY_STEP: Duration = Duration::from_millis(10);
/// poll 步长：停止标志与总时限的检查粒度。
const POLL_STEP: Duration = Duration::from_millis(100);
/// 响应体上限：翻译输出远小于此，超限按坏响应处理。
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// 一次翻译请求的输入载荷：待译源文、历史上下文与命中的术语对。
#[derive(Debug, Clone, Copy)]
pub struct TranslateRequest<'a> {
    pub target: TargetLanguage,
    pub text: &'a str,
    pub context: &'a [ContextItem],
    pub glossary: &'a [(String, String)],
    /// 续译模式：同一句已累积的目标语译文；请求只译新增片段并与之衔接。
    /// None 表示整句独立翻译（正式译文路径）。
    pub continuation: Option<&'a str>,
}

impl<'a> TranslateRequest<'a> {
    #[cfg(test)]
    pub fn plain(text: &'a str) -> Self {
        Self {
            target: TargetLanguage::En,
            text,
            context: &[],
            glossary: &[],
            continuation: None,
        }
    }
}

/// 一次推理结果：译文正文与结束原因（质检需要 finish_reason=length 判截断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub content: String,
    pub finish_reason: Option<String>,
}

pub struct LlamaClient {
    socket: PathBuf,
    model: LlmModelConfig,
    timeout: Duration,
}

impl LlamaClient {
    /// 兼容入口：以旧单模型默认配置构造客户端（仅单测使用）。
    #[cfg(test)]
    pub fn new(socket: PathBuf) -> Self {
        Self::with_model(socket, LlmModelConfig::legacy_default(PathBuf::new()))
    }

    pub fn with_model(socket: PathBuf, model: LlmModelConfig) -> Self {
        Self {
            socket,
            model,
            timeout: REQUEST_TIMEOUT,
        }
    }

    /// 质检拒绝后“去上下文轻量重试”是否会产生实质变化：
    /// 仅当首次请求实际注入了非空上文，或 `temperature > 0.0`（非确定性采样）时为 true；
    /// 否则重发逐字节相同请求必得同结果，跳过无效重试。
    pub fn qc_retry_has_effect(&self, context: &[ContextItem]) -> bool {
        if self.model.temperature > 0.0 {
            return true;
        }
        let uses_context = match self.model.prompt_profile {
            PromptProfile::HyMt => true,
            PromptProfile::Custom => self
                .model
                .user_template
                .as_deref()
                .is_some_and(|tpl| tpl.contains("{context}")),
            PromptProfile::QwenChat => false,
        };
        uses_context && !format_context_lines(recent_context(context, self.model.context_window)).is_empty()
    }

    /// 测试用短时限；生产路径一律走 with_model。
    #[cfg(test)]
    pub fn with_timeout(socket: PathBuf, timeout: Duration) -> Self {
        Self {
            socket,
            model: LlmModelConfig::legacy_default(PathBuf::new()),
            timeout,
        }
    }

    /// 一次纯文本翻译请求（无上下文与术语）。
    #[cfg(test)]
    pub fn translate(&self, text: &str, stop: &AtomicBool) -> Result<Completion, String> {
        self.translate_with(&TranslateRequest::plain(text), stop)
    }

    /// 按当前模型策略发起翻译请求。失败返回原因（连接、超时、HTTP 状态、响应解析）；
    /// 停止标志置位时尽快返回 Err，由调用方决定是否计数。
    pub fn translate_with(
        &self,
        request: &TranslateRequest<'_>,
        stop: &AtomicBool,
    ) -> Result<Completion, String> {
        let stream = connect_timeout(&self.socket, CONNECT_TIMEOUT)
            .map_err(|err| format!("connect {}：{err}", self.socket.display()))?;
        let raw = exchange(
            &stream,
            &build_request_for(&self.model, request),
            self.timeout,
            stop,
        )?;
        parse_response(&raw)
    }

    /// 流式请求并记录词级到达时刻（MOZART_BRIDGE_TOKEN_LOG 插桩专用）。
    /// 返回 Completion 与逐 token 译文片段的 (相对请求起点毫秒, 文本) 序列。
    pub fn translate_with_timings(
        &self,
        request: &TranslateRequest<'_>,
        stop: &AtomicBool,
    ) -> Result<(Completion, Vec<(u64, String)>), String> {
        let stream = connect_timeout(&self.socket, CONNECT_TIMEOUT)
            .map_err(|err| format!("connect {}：{err}", self.socket.display()))?;
        let (raw, timings) = exchange_timed(
            &stream,
            &build_request_stream_for(&self.model, request),
            self.timeout,
            stop,
        )?;
        parse_stream_response(&raw, &timings)
    }
}

/// 带超时的 Unix STREAM 连接：非阻塞 connect 重试到时限。
/// AF_UNIX 积压满时 connect 返回 EAGAIN 且无异步完成通知，须轮询重试
/// （与 core Seqpacket::connect_timeout 同法），不能用 poll 等待可写。
fn connect_timeout(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    // SAFETY: socket() 不访问其他内存；CLOEXEC|NONBLOCK 标志有效。
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: raw 是新建且未复制的文件描述符。
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let (addr, len) = sockaddr_un(path)?;
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: fd 有效；addr 指向已零初始化的 sockaddr_un。
        let rc = unsafe {
            libc::connect(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len)
        };
        if rc == 0 {
            return into_blocking_stream(fd);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) | Some(libc::EINPROGRESS) | Some(libc::EAGAIN) => {}
            Some(libc::EISCONN) => return into_blocking_stream(fd),
            _ => return Err(err),
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timeout"));
        }
        std::thread::sleep(CONNECT_RETRY_STEP.min(deadline - now));
    }
}

/// 连接成功后转回阻塞模式并把所有权移交 UnixStream。
fn into_blocking_stream(fd: OwnedFd) -> io::Result<UnixStream> {
    set_nonblocking(&fd, false)?;
    // SAFETY: fd 是已连接的 STREAM 套接字，所有权移交 UnixStream。
    Ok(unsafe { UnixStream::from_raw_fd(fd.into_raw_fd()) })
}

fn set_nonblocking(fd: &OwnedFd, nonblocking: bool) -> io::Result<()> {
    // SAFETY: fcntl 只读写该 fd 的标志位。
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let target = if nonblocking {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    // SAFETY: target 由上一次 F_GETFL 结果派生。
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, target) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn sockaddr_un(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: sockaddr_un 可由全零位模式表示。
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path too long"));
    }
    for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let len = mem::size_of::<libc::sa_family_t>() + bytes.len() + 1;
    Ok((addr, len as libc::socklen_t))
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'static str,
    content: std::borrow::Cow<'a, str>,
}

#[derive(Serialize)]
struct ChatTemplateKwargs {
    enable_thinking: bool,
}

#[derive(Serialize)]
struct ChatRequestBody<'a> {
    model: &'static str,
    messages: Vec<ChatMessage<'a>>,
    max_tokens: u32,
    #[serde(serialize_with = "serialize_f32_clean")]
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<ChatTemplateKwargs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

fn serialize_f32_clean<S: Serializer>(value: &f32, serializer: S) -> Result<S::Ok, S::Error> {
    if *value == 0.0 {
        serializer.serialize_u8(0)
    } else {
        serializer.serialize_f32(*value)
    }
}

fn recent_context<'a>(context: &'a [ContextItem], window: usize) -> &'a [ContextItem] {
    if window == 0 || context.is_empty() {
        return &[];
    }
    let start = context.len().saturating_sub(window);
    &context[start..]
}

fn format_context_lines(context: &[ContextItem]) -> String {
    context
        .iter()
        .map(|item| item.source.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_glossary_lines(glossary: &[(String, String)]) -> String {
    glossary
        .iter()
        .map(|(src, tgt)| format!("{src} 翻译成 {tgt}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 单遍替换 `{text}` / `{context}` / `{glossary}`，避免源文含占位符字面量时发生二次展开。
fn render_template(template: &str, text: &str, context: &str, glossary: &str) -> String {
    let mut out = String::with_capacity(template.len() + text.len());
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{text}") {
            out.push_str(text);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{context}") {
            out.push_str(context);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{glossary}") {
            out.push_str(glossary);
            rest = after;
        } else {
            let ch = rest.chars().next().expect("non-empty rest");
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

fn build_hymt_prompt(target: TargetLanguage, text: &str, context: &str, glossary: &str) -> String {
    let language = match target {
        TargetLanguage::En => "英文",
        TargetLanguage::Zh => "中文",
    };
    match (context.is_empty(), glossary.is_empty()) {
        (true, true) => format!(
            "将以下文本翻译为{language}，注意只需要输出翻译后的结果，不要额外解释：\n{text}"
        ),
        (true, false) => format!(
            "参考下面的翻译：\n{glossary}\n将以下文本翻译为{language}，注意只需要输出翻译后的结果，不要额外解释：\n{text}"
        ),
        (false, true) => format!(
            "{context}\n参考上面的信息，把下面的文本翻译为{language}，注意不需要翻译上文，也不要额外解释：\n{text}"
        ),
        (false, false) => format!(
            "{context}\n参考上面的信息，并参考下面的翻译：\n{glossary}\n把下面的文本翻译为{language}，注意不需要翻译上文，也不要额外解释：\n{text}"
        ),
    }
}

fn build_messages<'a>(
    model: &'a LlmModelConfig,
    req: &TranslateRequest<'a>,
) -> Vec<ChatMessage<'a>> {
    use std::borrow::Cow;
    let mut messages = build_messages_base(model, req);
    if let Some(acc) = req.continuation {
        // 续译模式：说明已有译文，要求只译新增并与已有内容衔接，不重复。
        for msg in messages.iter_mut() {
            if msg.role == "user" {
                msg.content = Cow::Owned(format!(
                    "这句翻译尚未结束。已输出的译文：\n{acc}\n请只翻译下面的新增片段，与已有译文自然衔接，不要重复已有内容，不要额外解释：\n{msg_text}",
                    msg_text = msg.content
                ));
            }
        }
    }
    messages
}

fn build_messages_base<'a>(
    model: &'a LlmModelConfig,
    req: &TranslateRequest<'a>,
) -> Vec<ChatMessage<'a>> {
    use std::borrow::Cow;
    match model.prompt_profile {
        PromptProfile::QwenChat => {
            let system = model
                .system_prompt
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(Cow::Borrowed)
                .unwrap_or_else(|| {
                    let direction = match req.target {
                        TargetLanguage::En => "Translate the Chinese utterance into English.",
                        TargetLanguage::Zh => "Translate the English utterance into Chinese.",
                    };
                    Cow::Owned(format!("{direction} {TRANSLATION_RULES}"))
                });
            vec![
                ChatMessage {
                    role: "system",
                    content: system,
                },
                ChatMessage {
                    role: "user",
                    content: Cow::Borrowed(req.text),
                },
            ]
        }
        PromptProfile::HyMt => {
            let context = format_context_lines(recent_context(req.context, model.context_window));
            let glossary = format_glossary_lines(req.glossary);
            vec![ChatMessage {
                role: "user",
                content: Cow::Owned(build_hymt_prompt(req.target, req.text, &context, &glossary)),
            }]
        }
        PromptProfile::Custom => {
            let context = format_context_lines(recent_context(req.context, model.context_window));
            let glossary = format_glossary_lines(req.glossary);
            let template = model
                .user_template
                .as_deref()
                .expect("custom user_template validated at config entry");
            let user = render_template(template, req.text, &context, &glossary);
            let mut messages = Vec::with_capacity(2);
            if let Some(system) = model
                .system_prompt
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                messages.push(ChatMessage {
                    role: "system",
                    content: Cow::Borrowed(system),
                });
            }
            messages.push(ChatMessage {
                role: "user",
                content: Cow::Owned(user),
            });
            messages
        }
    }
}

/// 按旧单模型默认配置构造请求报文（兼容测试入口）。
#[cfg(test)]
pub fn build_request(text: &str) -> Vec<u8> {
    let model = LlmModelConfig::legacy_default(PathBuf::new());
    build_request_for(&model, &TranslateRequest::plain(text))
}

/// 按模型配置与提示词策略构造 HTTP 请求报文。
pub fn build_request_for(model: &LlmModelConfig, req: &TranslateRequest<'_>) -> Vec<u8> {
    build_request_inner(model, req, None)
}

/// 流式插桩用：同报文但开启 SSE 流式响应（MOZART_BRIDGE_TOKEN_LOG 时专用）。
fn build_request_stream_for(model: &LlmModelConfig, req: &TranslateRequest<'_>) -> Vec<u8> {
    build_request_inner(model, req, Some(true))
}

fn build_request_inner(
    model: &LlmModelConfig,
    req: &TranslateRequest<'_>,
    stream: Option<bool>,
) -> Vec<u8> {
    let chat_template_kwargs = match model.prompt_profile {
        PromptProfile::QwenChat => Some(ChatTemplateKwargs {
            enable_thinking: model.enable_thinking.unwrap_or(false),
        }),
        PromptProfile::HyMt => None,
        PromptProfile::Custom => model
            .enable_thinking
            .map(|enable_thinking| ChatTemplateKwargs { enable_thinking }),
    };
    let payload = ChatRequestBody {
        model: "default",
        messages: build_messages(model, req),
        max_tokens: model.max_tokens,
        temperature: model.temperature,
        repeat_penalty: model.repeat_penalty,
        chat_template_kwargs,
        stream,
    };
    let body = serde_json::to_vec(&payload).expect("request body is JSON-serializable");
    let mut request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\n\
         Host: localhost\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(&body);
    request
}

/// 非阻塞收发，poll 分步等待；停止或超时即放弃。
fn exchange(
    mut stream: &UnixStream,
    request: &[u8],
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<Vec<u8>, String> {
    exchange_inner(stream, request, timeout, stop, None).map(|(raw, _)| raw)
}

/// 同 exchange，但记录每次 read 到达时刻（自请求起点毫秒）与字节区间；
/// 流式响应（无 Content-Length）依赖对端 Connection: close 收尾，不能用 response_complete 判完。
fn exchange_timed(
    mut stream: &UnixStream,
    request: &[u8],
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<(Vec<u8>, Vec<(u64, u64, usize)>), String> {
    let mut timings = Vec::new();
    let raw = exchange_inner(stream, request, timeout, stop, Some(&mut timings))?;
    Ok(raw)
}

/// 非阻塞收发；`timings` 为 Some 时逐次 read 记录（到达毫秒，区间起点，长度），
/// 为 None 时（默认非插桩路径）零额外开销且用 response_complete 判完。
fn exchange_inner(
    mut stream: &UnixStream,
    request: &[u8],
    timeout: Duration,
    stop: &AtomicBool,
    mut timings: Option<&mut Vec<(u64, u64, usize)>>,
) -> Result<(Vec<u8>, Vec<(u64, u64, usize)>), String> {
    stream
        .set_nonblocking(true)
        .map_err(|err| format!("set_nonblocking：{err}"))?;
    let started = Instant::now();
    let deadline = started + timeout;
    let timed = timings.is_some();

    let mut written = 0;
    while written < request.len() {
        check_wait(stop, deadline)?;
        match stream.write(&request[written..]) {
            Ok(0) => return Err("connection closed during write".to_string()),
            Ok(n) => written += n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                poll_wait(stream, libc::POLLOUT)?;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("write：{err}")),
        }
    }

    let mut response = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        check_wait(stop, deadline)?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(t) = timings.as_mut() {
                    t.push((started.elapsed().as_millis() as u64, response.len() as u64, n));
                }
                response.extend_from_slice(&chunk[..n]);
                if response.len() > MAX_RESPONSE_BYTES {
                    return Err("response exceeds 1 MiB limit".to_string());
                }
                // 流式响应无 Content-Length，response_complete 对已收缓冲的每次扫描是 O(n²)，跳过。
                if !timed && response_complete(&response)? {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                poll_wait(stream, libc::POLLIN)?;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("read：{err}")),
        }
    }
    let collected = timings.as_deref_mut().map(std::mem::take).unwrap_or_default();
    Ok((response, collected))
}

fn check_wait(stop: &AtomicBool, deadline: Instant) -> Result<(), String> {
    if stop.load(Relaxed) {
        return Err("aborted: stopping".to_string());
    }
    if Instant::now() >= deadline {
        return Err("request timeout".to_string());
    }
    Ok(())
}

/// 等待可读/可写一个步长；超时返回 Ok 由外层复查时限，POLLHUP 交给 read 收尾。
fn poll_wait(stream: &UnixStream, events: libc::c_short) -> Result<(), String> {
    let mut pollfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: pollfd 指向单个已初始化的 pollfd。
    let rc = unsafe { libc::poll(&mut pollfd, 1, POLL_STEP.as_millis() as libc::c_int) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll：{err}"));
        }
    }
    Ok(())
}

/// 头部未收齐返回 false；收齐后按 Content-Length 判满，
/// 无长度信息时读到对端关闭（请求带 Connection: close）。
fn response_complete(response: &[u8]) -> Result<bool, String> {
    let Some(head_end) = find_subslice(response, b"\r\n\r\n") else {
        return Ok(false);
    };
    let head = std::str::from_utf8(&response[..head_end])
        .map_err(|_| "response head is not UTF-8".to_string())?;
    for line in head.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let len: usize = value
                .trim()
                .parse()
                .map_err(|_| format!("invalid Content-Length: {}", value.trim()))?;
            return Ok(response.len() >= head_end + 4 + len);
        }
    }
    Ok(false)
}

/// 解析响应头：状态码、是否 chunked、正文起点。parse_response 与
/// parse_stream_response 共用，限制只定义一处。
struct ResponseHead {
    code: u16,
    chunked: bool,
    body_start: usize,
}

fn parse_response_head(raw: &[u8]) -> Result<ResponseHead, String> {
    let head_end = find_subslice(raw, b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response: no header terminator".to_string())?;
    let head = std::str::from_utf8(&raw[..head_end])
        .map_err(|_| "response head is not UTF-8".to_string())?;
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default();
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|token| token.parse().ok())
        .ok_or_else(|| format!("malformed status line: {status_line}"))?;
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        })
    });
    Ok(ResponseHead { code, chunked, body_start: head_end + 4 })
}

/// 解析响应：状态码、分帧（Content-Length/chunked/关闭）、choices[0] 的正文与结束原因。
pub fn parse_response(raw: &[u8]) -> Result<Completion, String> {
    let head = parse_response_head(raw)?;
    if head.code != 200 {
        let snippet = String::from_utf8_lossy(&raw[head.body_start..(raw.len()).min(head.body_start + 120)]);
        return Err(format!("HTTP {}: {snippet}", head.code));
    }
    let body = if head.chunked {
        decode_chunks(&raw[head.body_start..])?
    } else {
        raw[head.body_start..].to_vec()
    };
    let value: Value = serde_json::from_slice(&body)
        .map_err(|err| format!("invalid response JSON: {err}"))?;
    let choice = &value["choices"][0];
    let content = choice["message"]["content"]
        .as_str()
        .map(|content| content.to_string())
        .ok_or_else(|| "missing choices[0].message.content".to_string())?;
    let finish_reason = choice["finish_reason"].as_str().map(|reason| reason.to_string());
    Ok(Completion {
        content,
        finish_reason,
    })
}

/// chunked 解码：尺寸行（十六进制，忽略扩展）+ 数据块，0 块结束（忽略尾部）。
fn decode_chunks(mut body: &[u8]) -> Result<Vec<u8>, String> {
    decode_chunks_with_offsets(body).map(|(out, _)| out)
}

/// 同上，另返回映射表：(chunk 原始体起始偏移, 解码后起始偏移)，用于把解码流
/// 中的事件位置映射回原始响应字节位置，再由调用侧映射回到达时刻。
fn decode_chunks_with_offsets(body: &[u8]) -> Result<(Vec<u8>, Vec<(u64, usize)>), String> {
    let mut out = Vec::new();
    let mut offsets = Vec::new();
    let mut rest = body;
    loop {
        let line_end =
            find_subslice(rest, b"\r\n").ok_or_else(|| "bad chunk size line".to_string())?;
        let size_line = std::str::from_utf8(&rest[..line_end])
            .map_err(|_| "chunk size line is not UTF-8".to_string())?;
        let size = usize::from_str_radix(size_line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| format!("invalid chunk size: {size_line}"))?;
        let data_start = rest.as_ptr() as u64 - body.as_ptr() as u64 + (line_end + 2) as u64;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Ok((out, offsets));
        }
        if rest.len() < size + 2 {
            return Err("truncated chunk body".to_string());
        }
        offsets.push((data_start, out.len()));
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

/// 解析流式 SSE 响应：拼接 delta.content 为 Completion，逐 token 记录到达时刻。
/// 时刻 = 携带该事件的原始响应字节区间对应的 read 到达毫秒（自请求起点计）；
/// 映射不到区间的事件直接丢弃（不记假 0），让缺失自证。
fn parse_stream_response(
    raw: &[u8],
    timings: &[(u64, u64, usize)],
) -> Result<(Completion, Vec<(u64, String)>), String> {
    let head = parse_response_head(raw)?;
    if head.code != 200 {
        let body = &raw[head.body_start..];
        let snippet = String::from_utf8_lossy(&body[..body.len().min(120)]);
        return Err(format!("HTTP {}: {snippet}", head.code));
    }
    let (decoded, offsets) = if head.chunked {
        decode_chunks_with_offsets(&raw[head.body_start..])?
    } else {
        (raw[head.body_start..].to_vec(), vec![(0_u64, 0_usize)])
    };

    // 解码位置 -> 原始响应字节位置（body 起点计，加回头部长度）-> read 到达毫秒。
    let body_base = head.body_start as u64;
    let elapsed_at = |decoded_pos: usize| -> Option<u64> {
        let raw_pos = offsets
            .iter()
            .rev()
            .find(|(_, decoded_start)| *decoded_start <= decoded_pos)
            .map(|(raw_start, decoded_start)| {
                raw_start + body_base + (decoded_pos - decoded_start) as u64
            })?;
        timings
            .iter()
            .find(|(_, start, len)| raw_pos >= *start && raw_pos < start + *len as u64)
            .map(|(elapsed, _, _)| *elapsed)
    };

    let mut content = String::new();
    let mut finish_reason = None;
    let mut words: Vec<(u64, String)> = Vec::new();
    // 按行扫描：避免把 JSON 载荷内部的 "data: " 字面量误当事件起点；
    // 行首不匹配前缀的行（含 "data:" 无空格变体）按 SSE 契约跳过。
    let mut line_start = 0_usize;
    while line_start < decoded.len() {
        let line_end = find_subslice(&decoded[line_start..], b"\n")
            .map(|rel| line_start + rel)
            .unwrap_or(decoded.len());
        let line = &decoded[line_start..line_end];
        if line.starts_with(b"data: ") {
            let payload = std::str::from_utf8(&line[6..])
                .map_err(|_| "SSE line is not UTF-8".to_string())?
                .trim();
            if !(payload == "[DONE]" || payload.is_empty()) {
                let value: Value = serde_json::from_str(payload)
                    .map_err(|err| format!("bad SSE json：{err}"))?;
                let delta =
                    value["choices"][0]["delta"]["content"].as_str().unwrap_or("");
                if !delta.is_empty() {
                    if let Some(ms) = elapsed_at(line_start) {
                        words.push((ms, delta.to_string()));
                    }
                    content.push_str(delta);
                }
                if let Some(reason) = value["choices"][0]["finish_reason"].as_str() {
                    finish_reason = Some(reason.to_string());
                }
            }
        }
        line_start = line_end + 1;
    }
    Ok((Completion { content, finish_reason }, words))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{http_response, temp_dir, MockLlama};
    use std::sync::{mpsc, Arc};

    #[test]
    fn request_format_matches_contract() {
        let request = build_request("你好");
        let text = String::from_utf8(request.clone()).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert!(head.contains("Content-Type: application/json\r\n"));
        assert!(head.ends_with("Connection: close"));
        assert!(head.contains(&format!("Content-Length: {}\r\n", body.len())));
        let value: Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["model"], "default");
        assert_eq!(value["max_tokens"], 256);
        assert_eq!(value["temperature"], 0);
        assert!(value.get("repeat_penalty").is_none());
        assert_eq!(value["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(value["messages"][0]["role"], "system");
        // 旧实现原文逐字对拍，防止提示词被改写。
        assert_eq!(
            value["messages"][0]["content"],
            "Translate the Chinese utterance into English. Return only the translation. \
             Preserve names, years, numbers, negation and uncertainty exactly. \
             Use Arabic numerals for years and large quantities. \
             Do not invent context, people, relationships or events. \
             Keep direct address as direct address, not a possession or a family relationship."
        );
        assert_eq!(value["messages"][1]["role"], "user");
        assert_eq!(value["messages"][1]["content"], "你好");
    }

    fn parse_request_body(raw: Vec<u8>) -> Value {
        let text = String::from_utf8(raw).unwrap();
        let (_, body) = text.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn qwen_chat_supports_custom_system_prompt_and_repeat_penalty() {
        let model = LlmModelConfig {
            id: "qwen-custom".to_string(),
            path: PathBuf::from("/models/qwen.gguf"),
            prompt_profile: PromptProfile::QwenChat,
            max_tokens: 192,
            temperature: 0.2,
            repeat_penalty: Some(1.05),
            enable_thinking: Some(true),
            system_prompt: Some("Custom system prompt.".to_string()),
            ..LlmModelConfig::default()
        };
        let value = parse_request_body(build_request_for(&model, &TranslateRequest::plain("测试")));
        assert_eq!(value["max_tokens"], 192);
        assert_eq!(value["temperature"], 0.2);
        assert_eq!(value["repeat_penalty"], 1.05);
        assert_eq!(value["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(value["messages"][0]["content"], "Custom system prompt.");
        assert_eq!(value["messages"][1]["content"], "测试");
    }

    #[test]
    fn continuation_mode_wraps_user_message_with_accumulated_text() {
        let model = LlmModelConfig {
            id: "hymt".to_string(),
            path: PathBuf::from("/models/hymt.gguf"),
            prompt_profile: PromptProfile::HyMt,
            ..LlmModelConfig::default()
        };
        let req = TranslateRequest {
            continuation: Some("Maybe they're all six or seven."),
            ..TranslateRequest::plain("个小时")
        };
        let body = parse_request_body(build_request_for(&model, &req));
        let content = body["messages"][0]["content"].as_str().unwrap();
        assert!(
            content.contains("Maybe they're all six or seven."),
            "续译提示词应携带已累积译文：{content}"
        );
        assert!(content.contains("个小时"), "应携带新增片段：{content}");
        assert!(content.contains("尚未结束"), "应说明续译语义：{content}");
        assert!(
            !content.contains("，  "),
            "续译提示词逗号后不应含多余空格：{content}"
        );
    }

    #[test]
    fn hy_mt_builds_single_user_prompts_for_all_modes() {
        let model = LlmModelConfig {
            id: "hymt".to_string(),
            path: PathBuf::from("/models/hymt.gguf"),
            prompt_profile: PromptProfile::HyMt,
            repeat_penalty: Some(1.05),
            context_window: 2,
            ..LlmModelConfig::default()
        };
        let context = vec![
            ContextItem {
                source: "最早一句".to_string(),
                translation: "Earliest.".to_string(),
            },
            ContextItem {
                source: "第一句上文".to_string(),
                translation: "First.".to_string(),
            },
            ContextItem {
                source: "第二句上文".to_string(),
                translation: "Second.".to_string(),
            },
        ];
        let glossary = vec![
            ("量子计算".to_string(), "quantum computing".to_string()),
            ("纠错".to_string(), "error correction".to_string()),
        ];

        let reverse = TranslateRequest {
            target: TargetLanguage::Zh,
            ..TranslateRequest::plain("Good night.")
        };
        let zh = parse_request_body(build_request_for(&model, &reverse));
        assert_eq!(zh["messages"][0]["content"],
            "将以下文本翻译为中文，注意只需要输出翻译后的结果，不要额外解释：\nGood night.");

        // 1. 纯单句：无 system，无 chat_template_kwargs。
        let plain = parse_request_body(build_request_for(&model, &TranslateRequest::plain("你好")));
        assert!(plain.get("chat_template_kwargs").is_none());
        assert_eq!(plain["repeat_penalty"], 1.05);
        assert_eq!(plain["messages"].as_array().unwrap().len(), 1);
        assert_eq!(plain["messages"][0]["role"], "user");
        assert_eq!(
            plain["messages"][0]["content"],
            "将以下文本翻译为英文，注意只需要输出翻译后的结果，不要额外解释：\n你好"
        );

        // 2. 仅术语。
        let gloss_only = parse_request_body(build_request_for(
            &model,
            &TranslateRequest {
                target: TargetLanguage::En,
                text: "量子计算需要纠错",
                context: &[],
                glossary: &glossary,
                continuation: None,
            },
        ));
        assert!(gloss_only.get("chat_template_kwargs").is_none());
        assert_eq!(gloss_only["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            gloss_only["messages"][0]["content"],
            "参考下面的翻译：\n量子计算 翻译成 quantum computing\n纠错 翻译成 error correction\n\
             将以下文本翻译为英文，注意只需要输出翻译后的结果，不要额外解释：\n量子计算需要纠错"
        );

        // 3. 仅上文（只取最近 context_window=2 条源文）。
        let ctx_only = parse_request_body(build_request_for(
            &model,
            &TranslateRequest {
                target: TargetLanguage::En,
                text: "接下来怎么办",
                context: &context,
                glossary: &[],
                continuation: None,
            },
        ));
        assert!(ctx_only.get("chat_template_kwargs").is_none());
        assert_eq!(ctx_only["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            ctx_only["messages"][0]["content"],
            "第一句上文\n第二句上文\n\
             参考上面的信息，把下面的文本翻译为英文，注意不需要翻译上文，也不要额外解释：\n接下来怎么办"
        );

        // 4. 术语 + 上文。
        let both = parse_request_body(build_request_for(
            &model,
            &TranslateRequest {
                target: TargetLanguage::En,
                text: "量子计算需要纠错",
                context: &context,
                glossary: &glossary,
                continuation: None,
            },
        ));
        assert!(both.get("chat_template_kwargs").is_none());
        assert_eq!(both["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            both["messages"][0]["content"],
            "第一句上文\n第二句上文\n\
             参考上面的信息，并参考下面的翻译：\n量子计算 翻译成 quantum computing\n纠错 翻译成 error correction\n\
             把下面的文本翻译为英文，注意不需要翻译上文，也不要额外解释：\n量子计算需要纠错"
        );
    }

    #[test]
    fn custom_profile_renders_template_and_optional_system_prompt() {
        let context = vec![ContextItem {
            source: "前文".to_string(),
            translation: "Prev.".to_string(),
        }];
        let glossary = vec![("术语".to_string(), "term".to_string())];

        let with_sys = LlmModelConfig {
            id: "c1".to_string(),
            path: PathBuf::from("/models/c.gguf"),
            prompt_profile: PromptProfile::Custom,
            context_window: 1,
            system_prompt: Some("You are a translator.".to_string()),
            user_template: Some("CTX={context}\nGLOSS={glossary}\nTEXT={text}".to_string()),
            ..LlmModelConfig::default()
        };
        let value = parse_request_body(build_request_for(
            &with_sys,
            &TranslateRequest {
                target: TargetLanguage::En,
                text: "含{glossary}的术语",
                context: &context,
                glossary: &glossary,
                continuation: None,
            },
        ));
        assert!(value.get("chat_template_kwargs").is_none());
        assert_eq!(value["messages"].as_array().unwrap().len(), 2);
        assert_eq!(value["messages"][0]["role"], "system");
        assert_eq!(value["messages"][0]["content"], "You are a translator.");
        assert_eq!(value["messages"][1]["role"], "user");
        // 单遍替换：源文中的 `{glossary}` 字面量不被二次展开。
        assert_eq!(
            value["messages"][1]["content"],
            "CTX=前文\nGLOSS=术语 翻译成 term\nTEXT=含{glossary}的术语"
        );

        let no_sys = LlmModelConfig {
            system_prompt: None,
            enable_thinking: Some(false),
            ..with_sys
        };
        let value = parse_request_body(build_request_for(&no_sys, &TranslateRequest::plain("原文")));
        assert_eq!(value["messages"].as_array().unwrap().len(), 1);
        assert_eq!(value["messages"][0]["role"], "user");
        assert_eq!(value["messages"][0]["content"], "CTX=\nGLOSS=\nTEXT=原文");
        assert_eq!(value["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn translate_success_over_unix_socket() {
        let dir = temp_dir("http-ok");
        let path = dir.join("llama.sock");
        let mock = MockLlama::bind(&path);
        let body = r#"{"choices":[{"message":{"content":"Hello."}}]}"#;
        let server = mock.spawn(vec![http_response(200, body)]);

        let client = LlamaClient::new(path);
        let stop = AtomicBool::new(false);
        assert_eq!(client.translate("你好", &stop).unwrap().content, "Hello.");

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        let text = String::from_utf8(requests[0].clone()).unwrap();
        assert!(text.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        let (_, body) = text.split_once("\r\n\r\n").unwrap();
        let value: Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["messages"][1]["content"], "你好");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunked_and_eof_framing_are_parsed() {
        let dir = temp_dir("http-framing");
        let path = dir.join("llama.sock");
        let mock = MockLlama::bind(&path);
        // chunked 尺寸按实际字节数生成，避免手算十六进制。
        let body = r#"{"choices":[{"message":{"content":"Hi there."}}]}"#;
        let split = 27;
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            split,
            &body[..split],
            body.len() - split,
            &body[split..]
        );
        // 第二路无 Content-Length：读到对端关闭为止。
        let eof = "HTTP/1.1 200 OK\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"Bye.\"}}]}";
        let server = mock.spawn(vec![chunked, eof.to_string()]);

        let client = LlamaClient::new(path);
        let stop = AtomicBool::new(false);
        assert_eq!(client.translate("甲", &stop).unwrap().content, "Hi there.");
        assert_eq!(client.translate("乙", &stop).unwrap().content, "Bye.");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_error_status_is_reported() {
        let dir = temp_dir("http-500");
        let path = dir.join("llama.sock");
        let mock = MockLlama::bind(&path);
        let server = mock.spawn(vec![http_response(500, "{\"error\":\"busy\"}")]);
        let client = LlamaClient::new(path);
        let err = client.translate("你好", &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("HTTP 500"), "{err}");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeout_and_stop_abort_are_prompt() {
        let dir = temp_dir("http-timeout");
        let path = dir.join("llama.sock");
        let mock = MockLlama::bind(&path);
        // 收下请求后不应答：验证总时限与停止放弃。
        let (stall_tx, stall_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = mock.spawn_stall(2, stall_tx, release_rx);

        let client = LlamaClient::with_timeout(path.clone(), Duration::from_millis(200));
        let started = Instant::now();
        let err = client.translate("你好", &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("timeout"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        stall_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // 停止标志：在途请求立即放弃，不等总时限。
        let stop = Arc::new(AtomicBool::new(false));
        let stopper = stop.clone();
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            stopper.store(true, Relaxed);
        });
        let started = Instant::now();
        let err = client.translate("你好", &stop).unwrap_err();
        assert!(err.contains("stopping"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        timer.join().unwrap();
        drop(release_tx);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_failure_reports_reason() {
        let dir = temp_dir("http-absent");
        let client = LlamaClient::new(dir.join("missing.sock"));
        let err = client.translate("你好", &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("connect"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 监听积压满时 connect 不无限阻塞，按 CONNECT_TIMEOUT 返回 TimedOut（C4）。
    #[test]
    fn connect_timeout_fires_when_backlog_full() {
        let dir = temp_dir("http-connect-full");
        let path = dir.join("llama.sock");
        // SAFETY: socket() 不访问其他内存；CLOEXEC 标志有效。
        let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(raw >= 0, "socket: {}", io::Error::last_os_error());
        // SAFETY: raw 是新建且未复制的文件描述符。
        let listener = unsafe { OwnedFd::from_raw_fd(raw) };
        let (addr, len) = sockaddr_un(&path).unwrap();
        // SAFETY: listener 有效；addr 指向已初始化的 sockaddr_un。
        let rc =
            unsafe { libc::bind(listener.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len) };
        assert_eq!(rc, 0, "bind: {}", io::Error::last_os_error());
        // SAFETY: listener 已 bind。
        let rc = unsafe { libc::listen(listener.as_raw_fd(), 1) };
        assert_eq!(rc, 0, "listen: {}", io::Error::last_os_error());

        // 非阻塞 connect 占满积压直到 EAGAIN（内核可能允许 backlog+1，逐条探测）。
        let mut fillers = Vec::new();
        loop {
            // SAFETY: socket() 不访问其他内存；NONBLOCK|CLOEXEC 标志有效。
            let raw = unsafe {
                libc::socket(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    0,
                )
            };
            assert!(raw >= 0);
            // SAFETY: raw 是新建且未复制的文件描述符。
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            // SAFETY: fd 有效；addr 指向已初始化的 sockaddr_un。
            let rc =
                unsafe { libc::connect(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len) };
            if rc == 0 {
                fillers.push(fd);
                continue;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN) | Some(libc::EINPROGRESS) => break,
                _ => panic!("filler connect：{err}"),
            }
        }
        assert!(!fillers.is_empty(), "积压应已被占满");

        let started = Instant::now();
        let err = connect_timeout(&path, Duration::from_millis(200)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(150), "过早返回：{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "超时未生效：{elapsed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sockaddr_un_rejects_overlong_path() {
        let long = PathBuf::from("/").join("x".repeat(200));
        let err = sockaddr_un(&long).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn parse_response_rejects_bad_bodies() {
        let cases: Vec<Vec<u8>> = vec![
            b"not http".to_vec(),
            b"HTTP/1.1\r\n\r\n{}".to_vec(),
            b"HTTP/1.1 200 OK\r\n\r\n{not json".to_vec(),
            b"HTTP/1.1 200 OK\r\n\r\n{\"choices\":[]}".to_vec(),
            b"HTTP/1.1 200 OK\r\n\r\n{\"choices\":[{\"message\":{}}]}".to_vec(),
        ];
        for raw in cases {
            assert!(parse_response(&raw).is_err(), "应拒绝：{raw:?}");
        }
        // Content-Length 非法。
        assert!(response_complete(b"HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n").is_err());
        // chunked 坏帧。
        assert!(decode_chunks(b"zz\r\n").is_err());
        assert!(decode_chunks(b"5\r\nabc").is_err());
    }

    #[test]
    fn parse_response_reads_finish_reason() {
        let raw = b"HTTP/1.1 200 OK\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"Hello.\"},\"finish_reason\":\"length\"}]}";
        let completion = parse_response(raw).unwrap();
        assert_eq!(completion.content, "Hello.");
        assert_eq!(completion.finish_reason.as_deref(), Some("length"));
        // 缺 finish_reason 时为 None（不触发截断判定）。
        let raw = b"HTTP/1.1 200 OK\r\n\r\n{\"choices\":[{\"message\":{\"content\":\"Hi.\"}}]}";
        assert_eq!(parse_response(raw).unwrap().finish_reason, None);
    }

    #[test]
    fn response_complete_waits_for_content_length() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n";
        let mut raw = head.to_vec();
        assert!(!response_complete(&raw).unwrap());
        raw.extend_from_slice(b"1234");
        assert!(!response_complete(&raw).unwrap());
        raw.extend_from_slice(b"5");
        assert!(response_complete(&raw).unwrap());
        // 无长度信息：等待对端关闭。
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\n\r\n{}").unwrap());
    }

    #[test]
    fn oversized_response_is_rejected() {
        let dir = temp_dir("http-big");
        let path = dir.join("llama.sock");
        let mock = MockLlama::bind(&path);
        let big = "x".repeat(MAX_RESPONSE_BYTES + 1);
        let server = mock.spawn(vec![http_response(200, &big)]);
        let client = LlamaClient::new(path);
        let err = client.translate("你好", &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("1 MiB"), "{err}");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_stream_response_maps_word_arrivals() {
        // 两个 read 到达：chunk1 在第 100 ms，chunk2 在第 250 ms；每个 SSE 事件一个 chunk。
        let sse1 = b"data: {\"choices\":[{\"delta\":{\"content\":\"hello \"}}]}\n\n";
        let sse2 = b"data: {\"choices\":[{\"delta\":{\"content\":\"world\"}}]}\n\ndata: [DONE]\n\n";
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        let mut chunk1 = format!("{:x}\r\n", sse1.len()).into_bytes();
        chunk1.extend_from_slice(sse1);
        chunk1.extend_from_slice(b"\r\n");
        let mut chunk2 = format!("{:x}\r\n", sse2.len()).into_bytes();
        chunk2.extend_from_slice(sse2);
        chunk2.extend_from_slice(b"\r\n");
        let mut raw = head.clone();
        let c1_start = raw.len();
        raw.extend_from_slice(&chunk1);
        let c2_start = raw.len();
        raw.extend_from_slice(&chunk2);
        raw.extend_from_slice(b"0\r\n\r\n");
        let timings = vec![
            (100_u64, c1_start as u64, chunk1.len()),
            (250_u64, c2_start as u64, chunk2.len()),
        ];
        let (completion, words) = parse_stream_response(&raw, &timings).unwrap();
        assert_eq!(completion.content, "hello world");
        assert_eq!(words.len(), 2);
        assert_eq!(words[0], (100, "hello ".to_string()));
        assert_eq!(words[1], (250, "world".to_string()));
    }
}
