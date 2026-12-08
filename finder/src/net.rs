//! SSRF 安全的出口 HTTPS 客户端与 `rig-core` HTTP 传输适配器（SPEC-14）。
//!
//! 硬性安全底线：
//! - 强制 `https://`（初始请求与全部重定向跳）；
//! - 手动重定向循环（`Policy::none()`，上限 5 跳），每跳均复验 `DomainPolicy` 与 DNS 公网 IP；
//! - 自定义 `reqwest::dns::Resolve` 在真正建连前拦截任意环回/私网/链路本地/组播/保留 IP，消除 DNS 重绑定窗口；
//! - 仅向精确匹配的 `api_hosts` 自动注入 `Authorization: Bearer <token>`，跨主机重定向立即剥离凭据头；
//! - `http_read` 按类型硬截断（JSON 64 KB / 纯文本 8 KB）并包裹不可信数据隔离块。

use crate::secrets::SecretsStore;
use crate::skills::DomainPolicy;
use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE, LOCATION,
    USER_AGENT as HEADER_USER_AGENT,
};
use reqwest::redirect::Policy;
use reqwest::{Client, Method, Response, StatusCode};
use rig_core::http_client::{
    self as rig_http, BoxedStream, Bytes, Error as RigHttpError, HttpClientExt, LazyBody,
    MultipartForm, Request as RigRequest, Response as RigResponse, StreamingResponse,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use url::{Host, Url};

pub const USER_AGENT: &str = "mozart-finder/0.1";
pub const MAX_REDIRECT_HOPS: usize = 5;
pub const HTTP_READ_JSON_LIMIT_BYTES: usize = 64 * 1024;
pub const HTTP_READ_TEXT_LIMIT_BYTES: usize = 8 * 1024;
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const HOST_UNREACHABLE_COOLDOWN: Duration = Duration::from_secs(60);
const LLM_ERROR_BODY_LIMIT_BYTES: usize = 32 * 1024;

const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);
const LLM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const LLM_READ_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlMode {
    ReadApi,
    Download,
}

#[derive(Debug, Error)]
pub enum NetError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("only https:// URLs are allowed (got scheme '{0}')")]
    InsecureScheme(String),
    #[error("host '{0}' is not permitted by DomainPolicy")]
    HostNotAllowed(String),
    #[error("SSRF blocked: host '{host}' resolved to non-public IP {ip}")]
    PrivateIpBlocked { host: String, ip: IpAddr },
    #[error("DNS lookup failed for '{host}': {reason}")]
    DnsFailed { host: String, reason: String },
    #[error("SourceUnavailable: host '{host}' is temporarily unreachable ({reason}); switch to another enabled source immediately instead of retrying this host")]
    SourceUnavailable { host: String, reason: String },
    #[error("HTTP method '{0}' is not allowed (only GET, POST, PUT)")]
    MethodNotAllowed(String),
    #[error("header '{0}' cannot be supplied by caller")]
    ForbiddenHeader(String),
    #[error("rate limit exceeded for source '{source_id}' ({rpm} req/min)")]
    RateLimited { source_id: String, rpm: u32 },
    #[error("too many redirects (exceeded {MAX_REDIRECT_HOPS} hops)")]
    TooManyRedirects,
    #[error("redirect response missing valid Location header")]
    InvalidRedirect,
    #[error("HTTP transport error: {0}")]
    Transport(String),
}

/// 严格判定 IP 是否属于可安全访问的公网单播地址（拒绝环回、私网、链路本地、CGNAT、文档、组播、保留段）。
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    if ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
    {
        return false;
    }
    // 0.0.0.0/8 ("this network")
    if a == 0 {
        return false;
    }
    // 100.64.0.0/10 (Carrier-Grade NAT / Shared Address Space, RFC 6598)
    if a == 100 && (b & 0b1100_0000) == 64 {
        return false;
    }
    // 192.0.0.0/24 (IETF Protocol Assignments)
    if a == 192 && b == 0 && c == 0 {
        return false;
    }
    // 198.18.0.0/15 (Benchmarking, RFC 2544)
    if a == 198 && (b & 0b1111_1110) == 18 {
        return false;
    }
    // 240.0.0.0/4 (Reserved for future use)
    if a >= 240 {
        return false;
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    let segs = ip.segments();
    // IPv4-compatible deprecated ::a.b.c.d
    if segs[0..6] == [0, 0, 0, 0, 0, 0] {
        return false;
    }
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    // Unique Local Address fc00::/7
    if (segs[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // Link-local fe80::/10
    if (segs[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // Deprecated site-local fec0::/10
    if (segs[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // Documentation 2001:db8::/32
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return false;
    }
    // Discard-only 100::/64
    if segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 {
        return false;
    }
    // NAT64 well-known prefix 64:ff9b::/96 -> inspect embedded IPv4
    if segs[0] == 0x0064
        && segs[1] == 0xff9b
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_public_ipv4(embedded);
    }
    true
}

/// 解析主机并校验全部返回地址均为公网 IP；任一非公网地址即整条拒绝。
pub async fn resolve_and_verify_host(host: &str, port: u16) -> Result<Vec<SocketAddr>, NetError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(NetError::PrivateIpBlocked {
                host: host.to_string(),
                ip,
            });
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let lookup_res = tokio::time::timeout(
        HTTP_CONNECT_TIMEOUT,
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| NetError::DnsFailed {
        host: host.to_string(),
        reason: format!(
            "DNS lookup timed out after {}s",
            HTTP_CONNECT_TIMEOUT.as_secs()
        ),
    })?;

    let addrs: Vec<SocketAddr> = lookup_res
        .map_err(|e| NetError::DnsFailed {
            host: host.to_string(),
            reason: e.to_string(),
        })?
        .collect();

    if addrs.is_empty() {
        return Err(NetError::DnsFailed {
            host: host.to_string(),
            reason: "no DNS records returned".to_string(),
        });
    }

    for addr in &addrs {
        if !is_public_ip(addr.ip()) {
            return Err(NetError::PrivateIpBlocked {
                host: host.to_string(),
                ip: addr.ip(),
            });
        }
    }

    Ok(addrs)
}

/// 注入到 `reqwest::Client` 的防 SSRF 解析器：在建连瞬间二次校验 DNS，阻断 DNS 重绑定。
#[derive(Debug, Default)]
pub struct SsrfSafeDnsResolver;

impl Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = resolve_and_verify_host(&host, 0).await.map_err(|err| {
                Box::new(io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))
                    as Box<dyn std::error::Error + Send + Sync>
            })?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// 校验出口 URL 的协议、主机格式与 `DomainPolicy` 白名单（不含网络 I/O）。
pub fn validate_outbound_url(
    raw_url: &str,
    policy: &DomainPolicy,
    mode: UrlMode,
) -> Result<Url, NetError> {
    let url = Url::parse(raw_url.trim()).map_err(|e| NetError::InvalidUrl(e.to_string()))?;
    if url.scheme() != "https" {
        return Err(NetError::InsecureScheme(url.scheme().to_string()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(NetError::InvalidUrl(
            "embedded URL credentials are forbidden".to_string(),
        ));
    }

    let host = match url.host() {
        Some(Host::Domain(domain)) => domain,
        Some(Host::Ipv4(ip)) => {
            let addr = IpAddr::V4(ip);
            if !is_public_ip(addr) {
                return Err(NetError::PrivateIpBlocked {
                    host: ip.to_string(),
                    ip: addr,
                });
            }
            return Err(NetError::HostNotAllowed(ip.to_string()));
        }
        Some(Host::Ipv6(ip)) => {
            let addr = IpAddr::V6(ip);
            if !is_public_ip(addr) {
                return Err(NetError::PrivateIpBlocked {
                    host: ip.to_string(),
                    ip: addr,
                });
            }
            return Err(NetError::HostNotAllowed(ip.to_string()));
        }
        None => return Err(NetError::InvalidUrl("URL has no host".to_string())),
    };

    let allowed = match mode {
        UrlMode::ReadApi => policy.match_api_host(host).is_some(),
        UrlMode::Download => policy.is_download_host_allowed(host),
    };
    if !allowed {
        return Err(NetError::HostNotAllowed(host.to_string()));
    }

    Ok(url)
}

/// 校验用户配置的云端 LLM 接口基地址（强制 `https://` 且禁私网 IP 字面量）。
pub fn validate_llm_base_url(raw_url: &str) -> Result<Url, NetError> {
    let url = Url::parse(raw_url.trim()).map_err(|e| NetError::InvalidUrl(e.to_string()))?;
    if url.scheme() != "https" {
        return Err(NetError::InsecureScheme(url.scheme().to_string()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(NetError::InvalidUrl(
            "embedded URL credentials are forbidden".to_string(),
        ));
    }
    match url.host() {
        Some(Host::Domain(domain)) if !domain.is_empty() => Ok(url),
        Some(Host::Ipv4(ip)) if is_public_ipv4(ip) => Ok(url),
        Some(Host::Ipv6(ip)) if is_public_ipv6(ip) => Ok(url),
        Some(Host::Ipv4(ip)) => Err(NetError::PrivateIpBlocked {
            host: ip.to_string(),
            ip: IpAddr::V4(ip),
        }),
        Some(Host::Ipv6(ip)) => Err(NetError::PrivateIpBlocked {
            host: ip.to_string(),
            ip: IpAddr::V6(ip),
        }),
        _ => Err(NetError::InvalidUrl("URL has no host".to_string())),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HttpReadOutput {
    pub status: u16,
    pub final_url: String,
    pub content_type: String,
    pub truncated: bool,
    pub body: String,
}

pub struct DownloadStream {
    pub response: Response,
    pub final_url: Url,
    pub content_length: Option<u64>,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone)]
struct UnreachableEntry {
    until: Instant,
    reason: String,
}

pub struct SafeHttpClient {
    api_client: Client,
    download_client: Client,
    rate_limiter: Mutex<HashMap<String, VecDeque<Instant>>>,
    unreachable_hosts: Mutex<HashMap<String, UnreachableEntry>>,
}

impl SafeHttpClient {
    pub fn new() -> Result<Self, NetError> {
        let resolver = Arc::new(SsrfSafeDnsResolver);
        let api_client = Client::builder()
            .user_agent(USER_AGENT)
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .read_timeout(HTTP_READ_TIMEOUT)
            .dns_resolver(resolver.clone())
            .build()
            .map_err(|e| NetError::Transport(e.to_string()))?;

        let download_client = Client::builder()
            .user_agent(USER_AGENT)
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .read_timeout(DOWNLOAD_READ_TIMEOUT)
            .dns_resolver(resolver)
            .build()
            .map_err(|e| NetError::Transport(e.to_string()))?;

        Ok(Self {
            api_client,
            download_client,
            rate_limiter: Mutex::new(HashMap::new()),
            unreachable_hosts: Mutex::new(HashMap::new()),
        })
    }

    /// 查询某主机当前是否处于不可达熔断冷却期内。
    pub fn is_host_unreachable(&self, host: &str) -> bool {
        self.check_host_circuit(host).is_err()
    }

    /// 清空全部主机不可达熔断状态（例如用户切换网络或刷新数据源后）。
    pub fn clear_unreachable_hosts(&self) {
        self.unreachable_hosts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    fn check_host_circuit(&self, host: &str) -> Result<(), NetError> {
        let key = normalize_circuit_host(host);
        if key.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        let mut map = self
            .unreachable_hosts
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut expired = false;
        if let Some(entry) = map.get(&key) {
            if entry.until > now {
                let remaining_secs = entry.until.duration_since(now).as_secs().max(1);
                return Err(NetError::SourceUnavailable {
                    host: key,
                    reason: format!(
                        "temporarily skipped for {remaining_secs}s after {}",
                        entry.reason
                    ),
                });
            }
            expired = true;
        }
        if expired {
            map.remove(&key);
        }
        Ok(())
    }

    fn mark_host_unreachable(&self, host: &str, reason: &str) {
        self.mark_host_unreachable_for(host, reason, HOST_UNREACHABLE_COOLDOWN);
    }

    fn mark_host_unreachable_for(&self, host: &str, reason: &str, ttl: Duration) {
        let key = normalize_circuit_host(host);
        if key.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut map = self
            .unreachable_hosts
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.retain(|_, entry| entry.until > now);
        map.insert(
            key,
            UnreachableEntry {
                until: now + ttl,
                reason: reason.to_string(),
            },
        );
    }

    async fn resolve_host_or_trip_circuit(&self, host: &str, port: u16) -> Result<(), NetError> {
        match resolve_and_verify_host(host, port).await {
            Ok(_) => Ok(()),
            Err(NetError::DnsFailed { host, reason }) => {
                let summary = format!("DNS lookup failed: {reason}");
                self.mark_host_unreachable(&host, &summary);
                Err(NetError::SourceUnavailable {
                    host,
                    reason: summary,
                })
            }
            Err(other) => Err(other),
        }
    }

    fn handle_send_error(&self, host: &str, err: &reqwest::Error) -> NetError {
        if let Some(reason) = classify_unreachable_reqwest_error(err) {
            self.mark_host_unreachable(host, &reason);
            return NetError::SourceUnavailable {
                host: host.to_string(),
                reason,
            };
        }
        NetError::Transport(sanitize_reqwest_error(err))
    }

    fn check_rate_limit(&self, source_id: &str, rpm: u32) -> Result<(), NetError> {
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let mut map = self
            .rate_limiter
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let queue = map.entry(source_id.to_string()).or_default();
        while let Some(&front) = queue.front() {
            if now.duration_since(front) >= window {
                queue.pop_front();
            } else {
                break;
            }
        }
        if queue.len() >= rpm as usize {
            return Err(NetError::RateLimited {
                source_id: source_id.to_string(),
                rpm,
            });
        }
        queue.push_back(now);
        Ok(())
    }

    /// 执行受 `DomainPolicy.api_hosts` 保护的只读远端请求（`GET`/`POST`/`PUT`），
    /// 截断响应体并用 `[UNTRUSTED_EXTERNAL_DATA]` 围栏隔离。
    pub async fn http_read(
        &self,
        policy: &DomainPolicy,
        secrets: &SecretsStore,
        method_str: &str,
        raw_url: &str,
        extra_headers: Option<&BTreeMap<String, String>>,
        json_body: Option<&Value>,
    ) -> Result<HttpReadOutput, NetError> {
        let mut method = match method_str.trim().to_ascii_uppercase().as_str() {
            "GET" => Method::GET,
            "POST" => Method::POST,
            "PUT" => Method::PUT,
            other => return Err(NetError::MethodNotAllowed(other.to_string())),
        };

        let mut current_url = validate_outbound_url(raw_url, policy, UrlMode::ReadApi)?;
        let caller_headers = build_safe_caller_headers(extra_headers)?;

        let initial_host = current_url.host_str().unwrap_or_default().to_ascii_lowercase();
        self.check_host_circuit(&initial_host)?;
        if let Some(host_policy) = policy.match_api_host(&initial_host) {
            self.check_rate_limit(&host_policy.source_id, host_policy.rate_limit_rpm)?;
        }

        let mut body_opt = json_body.cloned();

        for hop in 0..=MAX_REDIRECT_HOPS {
            let host = current_url.host_str().unwrap_or_default().to_ascii_lowercase();
            let port = current_url.port_or_known_default().unwrap_or(443);
            if hop > 0 {
                self.check_host_circuit(&host)?;
            }
            self.resolve_host_or_trip_circuit(&host, port).await?;

            let mut hop_headers = caller_headers.clone();
            apply_policy_user_agent_header(&mut hop_headers, policy, &host);
            let mut req = self.api_client.request(method.clone(), current_url.clone());
            req = req.headers(hop_headers);

            // 仅对初始域或同域注入凭据槽位，跨主机重定向不带 Authorization。
            if hop == 0 || host == initial_host {
                if let Some(slot) = policy.token_slot_for_host(&host) {
                    if let Some(token) = secrets.source_token(slot) {
                        req = req.bearer_auth(token);
                    }
                }
            }

            if let Some(ref json) = body_opt {
                req = req.json(json);
            }

            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(err) => return Err(self.handle_send_error(&host, &err)),
            };

            if is_redirect_status(resp.status()) {
                if hop >= MAX_REDIRECT_HOPS {
                    return Err(NetError::TooManyRedirects);
                }
                let next_url = resolve_redirect_url(&current_url, resp.headers())?;
                current_url = validate_outbound_url(next_url.as_str(), policy, UrlMode::ReadApi)?;
                if resp.status() == StatusCode::SEE_OTHER
                    || ((resp.status() == StatusCode::MOVED_PERMANENTLY
                        || resp.status() == StatusCode::FOUND)
                        && method != Method::GET)
                {
                    method = Method::GET;
                    body_opt = None;
                }
                continue;
            }

            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("text/plain")
                .to_string();
            let is_json = is_json_content_type(&content_type);
            let limit = if is_json {
                HTTP_READ_JSON_LIMIT_BYTES
            } else {
                HTTP_READ_TEXT_LIMIT_BYTES
            };

            let (raw_text, truncated) = read_bounded_text(resp, limit).await?;
            let fenced = wrap_untrusted_data(&raw_text, truncated);

            return Ok(HttpReadOutput {
                status,
                final_url: current_url.to_string(),
                content_type,
                truncated,
                body: fenced,
            });
        }

        Err(NetError::TooManyRedirects)
    }

    /// 打开受 `DomainPolicy.download_hosts` 保护的流式下载通道（每跳重定向均复验域名与公网 IP）。
    pub async fn open_download_stream(
        &self,
        policy: &DomainPolicy,
        secrets: &SecretsStore,
        raw_url: &str,
    ) -> Result<DownloadStream, NetError> {
        let mut current_url = validate_outbound_url(raw_url, policy, UrlMode::Download)?;
        let initial_host = current_url.host_str().unwrap_or_default().to_ascii_lowercase();

        for hop in 0..=MAX_REDIRECT_HOPS {
            let host = current_url.host_str().unwrap_or_default().to_ascii_lowercase();
            let port = current_url.port_or_known_default().unwrap_or(443);
            self.check_host_circuit(&host)?;
            self.resolve_host_or_trip_circuit(&host, port).await?;

            let mut hop_headers = HeaderMap::new();
            apply_policy_user_agent_header(&mut hop_headers, policy, &host);
            let mut req = self.download_client.get(current_url.clone());
            if !hop_headers.is_empty() {
                req = req.headers(hop_headers);
            }

            // 仅在首跳且命中精确 api_hosts 时携带 Bearer Token，跳转 CDN 时剥离，避免凭据泄露或签名冲突。
            if hop == 0 {
                if let Some(slot) = policy.token_slot_for_host(&initial_host) {
                    if let Some(token) = secrets.source_token(slot) {
                        req = req.bearer_auth(token);
                    }
                }
            }

            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(err) => return Err(self.handle_send_error(&host, &err)),
            };

            if is_redirect_status(resp.status()) {
                if hop >= MAX_REDIRECT_HOPS {
                    return Err(NetError::TooManyRedirects);
                }
                let next_url = resolve_redirect_url(&current_url, resp.headers())?;
                current_url =
                    validate_outbound_url(next_url.as_str(), policy, UrlMode::Download)?;
                continue;
            }

            if !resp.status().is_success() {
                return Err(NetError::Transport(format!(
                    "remote server returned HTTP {}",
                    resp.status().as_u16()
                )));
            }

            let content_length = resp.content_length();
            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);

            return Ok(DownloadStream {
                response: resp,
                final_url: current_url,
                content_length,
                content_type,
            });
        }

        Err(NetError::TooManyRedirects)
    }
}

fn normalize_circuit_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn apply_policy_user_agent_header(headers: &mut HeaderMap, policy: &DomainPolicy, host: &str) {
    if let Some(ua) = policy.user_agent_for_host(host) {
        if let Ok(val) = HeaderValue::from_str(ua) {
            headers.insert(HEADER_USER_AGENT, val);
        }
    }
}

fn classify_unreachable_reqwest_error(err: &reqwest::Error) -> Option<String> {
    let sanitized = sanitize_reqwest_error(err);
    if sanitized.contains("SSRF blocked") {
        return None;
    }
    if err.is_connect() {
        if err.is_timeout() || has_io_error_kind(err, io::ErrorKind::TimedOut) {
            return Some("connection timed out".to_string());
        }
        if has_io_error_kind(err, io::ErrorKind::ConnectionRefused) {
            return Some("connection refused".to_string());
        }
        if has_io_error_kind(err, io::ErrorKind::ConnectionReset) {
            return Some("connection reset during handshake".to_string());
        }
        return Some(format!("connection failed: {sanitized}"));
    }
    if err.is_timeout() || has_io_error_kind(err, io::ErrorKind::TimedOut) {
        return Some("request timed out".to_string());
    }
    if has_io_error_kind(err, io::ErrorKind::ConnectionRefused) {
        return Some("connection refused".to_string());
    }
    None
}

fn has_io_error_kind(err: &(dyn std::error::Error + 'static), target: io::ErrorKind) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(io_err) = e.downcast_ref::<io::Error>() {
            if io_err.kind() == target {
                return true;
            }
        }
        cur = e.source();
    }
    false
}

fn build_safe_caller_headers(
    extra: Option<&BTreeMap<String, String>>,
) -> Result<HeaderMap, NetError> {
    let mut map = HeaderMap::new();
    let Some(extra) = extra else {
        return Ok(map);
    };
    for (k, v) in extra {
        let lower = k.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "authorization" | "cookie" | "host" | "proxy-authorization" | "x-forwarded-for"
        ) {
            return Err(NetError::ForbiddenHeader(k.clone()));
        }
        let name = HeaderName::from_bytes(lower.as_bytes())
            .map_err(|_| NetError::ForbiddenHeader(k.clone()))?;
        let val = HeaderValue::from_str(v.trim())
            .map_err(|_| NetError::ForbiddenHeader(k.clone()))?;
        map.insert(name, val);
    }
    Ok(map)
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn resolve_redirect_url(current: &Url, headers: &HeaderMap) -> Result<Url, NetError> {
    let loc = headers
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(NetError::InvalidRedirect)?;
    current.join(loc).map_err(|_| NetError::InvalidRedirect)
}

fn is_json_content_type(ct: &str) -> bool {
    let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    mime == "application/json" || mime.ends_with("+json")
}

async fn read_bounded_text(resp: Response, limit: usize) -> Result<(String, bool), NetError> {
    let mut buf = Vec::with_capacity(limit.min(8192));
    let mut truncated = false;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| NetError::Transport(sanitize_reqwest_error(&e)))?;
        if buf.len() + chunk.len() > limit {
            let remaining = limit.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

pub fn wrap_untrusted_data(content: &str, truncated: bool) -> String {
    // 消除外部响应内嵌的闭合/开启围栏字面量，防止提示词注入逃逸隔离块。
    let neutralized = content
        .replace("[/UNTRUSTED_EXTERNAL_DATA]", "[/UNTRUSTED_EXTERNAL_DATA_ESCAPED]")
        .replace("[UNTRUSTED_EXTERNAL_DATA]", "[UNTRUSTED_EXTERNAL_DATA_ESCAPED]");
    if truncated {
        format!(
            "[UNTRUSTED_EXTERNAL_DATA]\n{neutralized}\n... [truncated]\n[/UNTRUSTED_EXTERNAL_DATA]"
        )
    } else {
        format!("[UNTRUSTED_EXTERNAL_DATA]\n{neutralized}\n[/UNTRUSTED_EXTERNAL_DATA]")
    }
}

fn sanitize_reqwest_error(err: &reqwest::Error) -> String {
    let mut msg = err.to_string();
    if let Some(url) = err.url() {
        let redacted = format!("{}://{}{}", url.scheme(), url.host_str().unwrap_or(""), url.path());
        msg = msg.replace(url.as_str(), &redacted);
    }
    msg
}

/// 供 `rig-core` `OpenAIConfig::connect(...)` 使用的防 SSRF HTTPS 传输实现。
#[derive(Clone, Debug)]
pub struct ReqwestRigTransport {
    client: Client,
}

impl ReqwestRigTransport {
    pub fn new() -> Result<Self, NetError> {
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(LLM_CONNECT_TIMEOUT)
            .read_timeout(LLM_READ_TIMEOUT)
            .dns_resolver(Arc::new(SsrfSafeDnsResolver))
            .build()
            .map_err(|e| NetError::Transport(e.to_string()))?;
        Ok(Self { client })
    }

    fn build_request(&self, req: RigRequest<Bytes>) -> Result<reqwest::RequestBuilder, RigHttpError> {
        let (parts, body) = req.into_parts();
        let method = Method::from_bytes(parts.method.as_str().as_bytes())
            .map_err(|e| RigHttpError::permanent(e))?;
        let url = parts.uri.to_string();
        // 拦截 http:// 与私网 IP 字面量（reqwest 对 IP 字面量不走自定义 dns_resolver）。
        validate_llm_base_url(&url).map_err(|e| {
            RigHttpError::permanent(io::Error::new(io::ErrorKind::PermissionDenied, e.to_string()))
        })?;
        let mut builder = self.client.request(method, &url);
        for (name, value) in &parts.headers {
            if let (Ok(rname), Ok(rval)) = (
                HeaderName::from_bytes(name.as_str().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                if rname != AUTHORIZATION || url.starts_with("https://") {
                    builder = builder.header(rname, rval);
                }
            }
        }
        if !body.is_empty() {
            builder = builder.body(body);
        }
        Ok(builder)
    }
}

async fn map_non_success(resp: Response) -> RigHttpError {
    let status = rig_http::StatusCode::from_u16(resp.status().as_u16())
        .unwrap_or(rig_http::StatusCode::BAD_GATEWAY);
    let mut headers = rig_http::HeaderMap::new();
    copy_response_headers(resp.headers(), &mut headers);
    let body = read_bounded_text(resp, LLM_ERROR_BODY_LIMIT_BYTES)
        .await
        .map(|(text, _)| text)
        .unwrap_or_default();
    RigHttpError::non_success_with_details(status, headers, body)
}

fn copy_response_headers(src: &HeaderMap, dst: &mut rig_http::HeaderMap) {
    for (k, v) in src {
        if let (Ok(name), Ok(val)) = (
            k.as_str().parse::<axum::http::HeaderName>(),
            rig_http::HeaderValue::from_bytes(v.as_bytes()),
        ) {
            dst.append(name, val);
        }
    }
}

impl HttpClientExt for ReqwestRigTransport {
    fn send(
        &self,
        req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        let built = self.build_request(req);
        async move {
            let builder = built?;
            let resp = builder
                .send()
                .await
                .map_err(|e| RigHttpError::transient(e))?;
            if !resp.status().is_success() {
                return Err(map_non_success(resp).await);
            }
            let status = rig_http::StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(rig_http::StatusCode::OK);
            let mut out = RigResponse::builder().status(status);
            if let Some(h) = out.headers_mut() {
                copy_response_headers(resp.headers(), h);
            }
            let body: LazyBody = Box::pin(async move {
                resp.bytes().await.map_err(|e| RigHttpError::transient(e))
            });
            out.body(body).map_err(RigHttpError::Protocol)
        }
    }

    fn send_multipart(
        &self,
        _req: RigRequest<MultipartForm>,
    ) -> impl std::future::Future<Output = rig_http::Result<RigResponse<LazyBody>>> + Send + 'static {
        std::future::ready(Err(RigHttpError::permanent(io::Error::new(
            io::ErrorKind::Unsupported,
            "multipart requests are not used by mozart-finder",
        ))))
    }

    fn send_streaming(
        &self,
        req: RigRequest<Bytes>,
    ) -> impl std::future::Future<Output = rig_http::Result<StreamingResponse>> + Send {
        let built = self.build_request(req);
        async move {
            let builder = built?;
            let resp = builder
                .send()
                .await
                .map_err(|e| RigHttpError::transient(e))?;
            if !resp.status().is_success() {
                return Err(map_non_success(resp).await);
            }
            let status = rig_http::StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(rig_http::StatusCode::OK);
            let mut out = RigResponse::builder().status(status);
            if let Some(h) = out.headers_mut() {
                copy_response_headers(resp.headers(), h);
            }
            let stream: BoxedStream = Box::pin(
                resp.bytes_stream()
                    .map(|chunk| chunk.map_err(|e| RigHttpError::transient(e))),
            );
            out.body(stream).map_err(RigHttpError::Protocol)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{parse_skill_document, SkillOrigin, BROWSER_USER_AGENT};
    use tempfile::tempdir;

    #[test]
    fn apply_policy_user_agent_replaces_existing_header_only_for_browser_ua_hosts() {
        let baike = parse_skill_document(
            "---\n\
             name: baike\n\
             display_name: 百度百科\n\
             asset_kinds: [avatar]\n\
             api_hosts: [baike.baidu.com]\n\
             download_hosts:\n  - bkimg.cdn.bcebos.com\n  - \"*.bcebos.com\"\n\
             user_agent: browser\n\
             ---\n\
             Guide.\n",
            "baike",
            SkillOrigin::Builtin,
        )
        .unwrap();
        let modelscope = parse_skill_document(
            "---\n\
             name: modelscope\n\
             display_name: ModelScope\n\
             asset_kinds: [rvc]\n\
             api_hosts: [www.modelscope.cn]\n\
             download_hosts: [www.modelscope.cn]\n\
             ---\n\
             Guide.\n",
            "modelscope",
            SkillOrigin::Builtin,
        )
        .unwrap();
        let policy = DomainPolicy::compile(&[baike, modelscope]);
        let client = SafeHttpClient::new().unwrap();

        // Caller-supplied User-Agent must be replaced cleanly (no duplicate User-Agent headers).
        let mut baike_headers = HeaderMap::new();
        baike_headers.insert(HEADER_USER_AGENT, HeaderValue::from_static("caller-ua/1.0"));
        apply_policy_user_agent_header(&mut baike_headers, &policy, "baike.baidu.com");
        let baike_req = client
            .api_client
            .get("https://baike.baidu.com/api/openapi/BaikeLemmaCardApi")
            .headers(baike_headers)
            .build()
            .unwrap();
        let baike_uas: Vec<&str> = baike_req
            .headers()
            .get_all(HEADER_USER_AGENT)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(baike_uas, vec![BROWSER_USER_AGENT]);

        let mut img_headers = HeaderMap::new();
        apply_policy_user_agent_header(&mut img_headers, &policy, "bkimg.cdn.bcebos.com");
        let img_req = client
            .download_client
            .get("https://bkimg.cdn.bcebos.com/pic/demo")
            .headers(img_headers)
            .build()
            .unwrap();
        assert_eq!(
            img_req
                .headers()
                .get(HEADER_USER_AGENT)
                .and_then(|v| v.to_str().ok()),
            Some(BROWSER_USER_AGENT)
        );

        let mut wildcard_headers = HeaderMap::new();
        apply_policy_user_agent_header(&mut wildcard_headers, &policy, "img0.bcebos.com");
        let wildcard_req = client
            .download_client
            .get("https://img0.bcebos.com/pic/demo")
            .headers(wildcard_headers)
            .build()
            .unwrap();
        assert_eq!(
            wildcard_req
                .headers()
                .get(HEADER_USER_AGENT)
                .and_then(|v| v.to_str().ok()),
            Some(BROWSER_USER_AGENT)
        );

        let mut ms_headers = HeaderMap::new();
        apply_policy_user_agent_header(&mut ms_headers, &policy, "www.modelscope.cn");
        let ms_req = client
            .api_client
            .get("https://www.modelscope.cn/api/v1/dolphin/models")
            .headers(ms_headers)
            .build()
            .unwrap();
        assert!(matches!(
            ms_req
                .headers()
                .get(HEADER_USER_AGENT)
                .and_then(|v| v.to_str().ok()),
            None | Some(USER_AGENT)
        ));
    }

    #[tokio::test]
    async fn circuit_breaker_fast_fails_respects_security_order_and_expires() {
        let bangumi = parse_skill_document(
            "---\n\
             name: bangumi\n\
             display_name: Bangumi\n\
             asset_kinds: [avatar]\n\
             api_hosts: [api.bgm.tv]\n\
             download_hosts: [lain.bgm.tv]\n\
             ---\n\
             Guide.\n",
            "bangumi",
            SkillOrigin::Builtin,
        )
        .unwrap();
        let policy = DomainPolicy::compile(&[bangumi]);
        let dir = tempdir().unwrap();
        let secrets = SecretsStore::load(dir.path().join("secrets.json")).unwrap();
        let client = SafeHttpClient::new().unwrap();

        client.mark_host_unreachable_for(
            "api.bgm.tv",
            "connection timed out",
            Duration::from_secs(60),
        );
        assert!(client.is_host_unreachable("api.bgm.tv"));
        assert!(client.is_host_unreachable("API.BGM.TV."));
        assert!(!client.is_host_unreachable("lain.bgm.tv"));

        // Security checks must still run BEFORE the circuit breaker.
        assert!(matches!(
            client
                .http_read(
                    &policy,
                    &secrets,
                    "GET",
                    "http://api.bgm.tv/v0/search/characters",
                    None,
                    None
                )
                .await,
            Err(NetError::InsecureScheme(_))
        ));
        assert!(matches!(
            client
                .http_read(
                    &policy,
                    &secrets,
                    "DELETE",
                    "https://api.bgm.tv/v0/search/characters",
                    None,
                    None
                )
                .await,
            Err(NetError::MethodNotAllowed(_))
        ));

        // Valid HTTPS request to tripped host fails fast with SourceUnavailable.
        let err = client
            .http_read(
                &policy,
                &secrets,
                "GET",
                "https://api.bgm.tv/v0/search/characters",
                None,
                None,
            )
            .await
            .unwrap_err();
        match err {
            NetError::SourceUnavailable { host, reason } => {
                assert_eq!(host, "api.bgm.tv");
                assert!(reason.contains("connection timed out"), "unexpected reason: {reason}");
                assert!(reason.contains("temporarily skipped"), "unexpected reason: {reason}");
            }
            other => panic!("expected SourceUnavailable, got {other:?}"),
        }

        // Download stream also honors circuit breaker.
        client.mark_host_unreachable_for(
            "lain.bgm.tv",
            "connection refused",
            Duration::from_secs(60),
        );
        let dl_err = client
            .open_download_stream(&policy, &secrets, "https://lain.bgm.tv/pic.jpg")
            .await
            .err()
            .expect("expected SourceUnavailable on tripped download host");
        assert!(matches!(
            dl_err,
            NetError::SourceUnavailable { ref host, .. } if host == "lain.bgm.tv"
        ));

        // Explicit reset clears entries.
        client.clear_unreachable_hosts();
        assert!(!client.is_host_unreachable("api.bgm.tv"));
        assert!(!client.is_host_unreachable("lain.bgm.tv"));

        // Short TTL expires automatically.
        client.mark_host_unreachable_for("api.bgm.tv", "timed out", Duration::from_millis(15));
        assert!(client.is_host_unreachable("api.bgm.tv"));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!client.is_host_unreachable("api.bgm.tv"));
        assert!(client.check_host_circuit("api.bgm.tv").is_ok());
    }
}
