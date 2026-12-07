//! SPEC-06 兼容的四字段 HTTP JSON 响应信封与错误映射。

use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub reason: String,
}

pub fn code_status(code: &str) -> StatusCode {
    match code {
        "Ok" => StatusCode::OK,
        "InvalidArgument" | "BadRequest" => StatusCode::BAD_REQUEST,
        "NotLoaded" | "NotReady" | "Busy" | "Rejected" | "ResultUnavailable" => {
            StatusCode::CONFLICT
        }
        "Unsupported" | "UnknownCommand" => StatusCode::NOT_IMPLEMENTED,
        "InferenceFailed" | "Internal" => StatusCode::INTERNAL_SERVER_ERROR,
        "NotFound" => StatusCode::NOT_FOUND,
        "MethodNotAllowed" => StatusCode::METHOD_NOT_ALLOWED,
        "PayloadTooLarge" => StatusCode::PAYLOAD_TOO_LARGE,
        "UnsupportedMediaType" => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "Forbidden" => StatusCode::FORBIDDEN,
        "UploadTimeout" => StatusCode::REQUEST_TIMEOUT,
        "UploadBusy" | "RateLimited" => StatusCode::TOO_MANY_REQUESTS,
        "UpstreamUnavailable" | "SourceUnavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "GatewayTimeout" => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    }
}

impl ApiError {
    pub fn new(status: StatusCode, code: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            reason: reason.into(),
        }
    }

    pub fn code(code: &str, reason: impl Into<String>) -> Self {
        Self::new(code_status(code), code, reason)
    }

    pub fn invalid(reason: impl Into<String>) -> Self {
        Self::code("InvalidArgument", reason)
    }

    pub fn not_found(reason: impl Into<String>) -> Self {
        Self::code("NotFound", reason)
    }

    pub fn not_ready(reason: impl Into<String>) -> Self {
        Self::code("NotReady", reason)
    }

    pub fn busy(reason: impl Into<String>) -> Self {
        Self::code("Busy", reason)
    }

    pub fn forbidden(reason: impl Into<String>) -> Self {
        Self::code("Forbidden", reason)
    }

    pub fn internal(reason: impl Into<String>) -> Self {
        Self::code("Internal", reason)
    }

    pub fn body(&self) -> Value {
        json!({
            "status": "error",
            "code": self.code,
            "reason": self.reason,
            "data": Value::Null,
        })
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.reason)
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut resp = (self.status, Json(self.body())).into_response();
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        resp
    }
}

pub fn ok(data: Value) -> Response {
    let mut resp = Json(json!({
        "status": "ok",
        "code": "Ok",
        "reason": "",
        "data": data,
    }))
    .into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}
