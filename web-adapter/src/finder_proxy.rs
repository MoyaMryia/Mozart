use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{
    body::{to_bytes, Body, Bytes},
    extract::Request,
    http::{header, HeaderValue, Method},
    response::Response,
};
use hyper_util::rt::TokioIo;
use mozart_core::ctl::{self, schema};
use serde_json::json;
use tokio::net::UnixStream;

use crate::{
    error::ApiError,
    routes::{ensure_json_content_type, validate_query_encoding, State},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const POST_WAKE_RETRY_DELAYS_MS: [u64; 4] = [0, 25, 50, 100];

async fn connect_unix(path: &Path) -> io::Result<UnixStream> {
    tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(path))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect finder socket timed out"))?
}

fn is_socket_absent(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

async fn connect_finder(state: &State) -> Result<UnixStream, ApiError> {
    let configured = &state.config.finder_socket;
    match connect_unix(configured).await {
        Ok(stream) => Ok(stream),
        Err(err) if is_socket_absent(&err) => {
            let wake_data = state
                .rpc
                .data(ctl::DAEMON_FINDER_WAKE, json!({}))
                .await?;
            let target = serde_json::from_value::<schema::DaemonFinderWakeData>(wake_data)
                .ok()
                .filter(|data| !data.socket_path.trim().is_empty())
                .map(|data| PathBuf::from(data.socket_path))
                .unwrap_or_else(|| configured.clone());

            let mut last_err = err;
            for delay_ms in POST_WAKE_RETRY_DELAYS_MS {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                match connect_unix(&target).await {
                    Ok(stream) => return Ok(stream),
                    Err(e) if is_socket_absent(&e) => {
                        last_err = e;
                    }
                    Err(e) => {
                        return Err(ApiError::code(
                            "UpstreamUnavailable",
                            format!("连接 finder 服务失败：{e}"),
                        ));
                    }
                }
            }
            Err(ApiError::code(
                "UpstreamUnavailable",
                format!("唤醒后仍无法连接 finder 服务：{last_err}"),
            ))
        }
        Err(err) => Err(ApiError::code(
            "UpstreamUnavailable",
            format!("连接 finder 服务失败：{err}"),
        )),
    }
}

/// 将 `/api/v1/finder` 与 `/api/v1/finder/*` 请求透传至 `mozart-finder` Unix socket，
/// 保持 SSE 与二进制头像响应零缓冲流式转发。
pub(crate) async fn proxy(state: &State, req: Request) -> Result<Response, ApiError> {
    if !state.config.finder_enabled {
        return Err(ApiError::code(
            "Unsupported",
            "weight finder service is disabled",
        ));
    }

    if let Some(q) = req.uri().query() {
        validate_query_encoding(q)?;
    }

    let method = req.method().clone();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_owned())
        .unwrap_or_else(|| req.uri().path().to_owned());
    let content_type = req.headers().get(header::CONTENT_TYPE).cloned();
    let accept = req.headers().get(header::ACCEPT).cloned();
    let last_event_id = req.headers().get("last-event-id").cloned();

    let body_bytes: Bytes = if method == Method::GET || method == Method::HEAD {
        Bytes::new()
    } else {
        let bytes = to_bytes(req.into_body(), ctl::MAX_BODY_BYTES)
            .await
            .map_err(|_| ApiError::code("PayloadTooLarge", "request body exceeds limit"))?;
        if !bytes.is_empty() {
            let ct = content_type
                .as_ref()
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            ensure_json_content_type(ct)?;
        }
        bytes
    };

    let stream = connect_finder(state).await?;
    let io = TokioIo::new(stream);
    let (mut sender, conn) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        hyper::client::conn::http1::handshake::<_, Body>(io),
    )
    .await
    .map_err(|_| ApiError::code("GatewayTimeout", "finder 握手超时"))?
    .map_err(|e| ApiError::code("BadGateway", format!("finder 握手失败：{e}")))?;

    tokio::spawn(async move {
        if let Err(err) = conn.await {
            eprintln!("finder proxy upstream connection error: {err}");
        }
    });

    let mut req_builder = hyper::Request::builder()
        .method(method.clone())
        .uri(path_and_query)
        .header(header::HOST, "localhost")
        .header(header::CONNECTION, "close");

    if let Some(ct) = content_type {
        req_builder = req_builder.header(header::CONTENT_TYPE, ct);
    }
    if let Some(ac) = accept {
        req_builder = req_builder.header(header::ACCEPT, ac);
    }
    if let Some(id) = last_event_id {
        req_builder = req_builder.header("last-event-id", id);
    }
    if !body_bytes.is_empty() {
        req_builder = req_builder.header(header::CONTENT_LENGTH, body_bytes.len());
    }

    let upstream_body = if body_bytes.is_empty() {
        Body::empty()
    } else {
        Body::from(body_bytes)
    };
    let upstream_req = req_builder
        .body(upstream_body)
        .map_err(|e| ApiError::code("Internal", format!("构造代理请求失败：{e}")))?;

    let upstream_resp = sender
        .send_request(upstream_req)
        .await
        .map_err(|e| ApiError::code("BadGateway", format!("finder 代理请求失败：{e}")))?;

    let status = upstream_resp.status();
    let upstream_headers = upstream_resp.headers().clone();
    let is_sse = upstream_headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        });

    let mut resp_builder = Response::builder().status(status);
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::ALLOW,
        header::X_CONTENT_TYPE_OPTIONS,
    ] {
        if let Some(value) = upstream_headers.get(&name) {
            resp_builder = resp_builder.header(name, value);
        }
    }
    if !upstream_headers.contains_key(header::X_CONTENT_TYPE_OPTIONS) {
        resp_builder = resp_builder.header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
    }
    if is_sse {
        resp_builder = resp_builder.header("x-accel-buffering", HeaderValue::from_static("no"));
    }

    // 刻意不透传上游 Cache-Control，交由 routes::dispatch 统一补齐 Cache-Control: no-store。
    let body = Body::new(upstream_resp.into_body());
    resp_builder
        .body(body)
        .map_err(|e| ApiError::code("Internal", format!("构造代理响应失败：{e}")))
}
