//! Abort a stalled SSE connection without waiting for its TCP send queue to drain.
use axum::{extract::connect_info::Connected, serve::IncomingStream};
use futures_util::task::AtomicWaker;
use std::{io, net::SocketAddr, os::fd::AsRawFd, pin::Pin, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, task::{Context, Poll}, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite, ReadBuf}, net::{TcpListener, TcpStream}};

#[derive(serde::Serialize)]
struct AcceptHealth { retrying: bool, last_error: Option<String> }
static ACCEPT_HEALTH: Mutex<AcceptHealth> = Mutex::new(AcceptHealth { retrying: false, last_error: None });
const ACCEPT_BACKOFF: Duration = Duration::from_millis(250);
pub fn health() -> serde_json::Value {
    serde_json::to_value(&*ACCEPT_HEALTH.lock().expect("accept health lock poisoned")).expect("accept health is serializable")
}
struct Control { aborted: AtomicBool, waker: AtomicWaker }
#[derive(Clone)]
pub struct Transport(Arc<Control>);
impl Transport {
    pub(crate) fn close(&self) { self.0.aborted.store(true, Ordering::Release); self.0.waker.wake(); }
}
pub struct Listener { inner: TcpListener }
impl Listener {
    pub fn from_std(listener: std::net::TcpListener) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        Ok(Self { inner: TcpListener::from_std(listener)? })
    }
    pub async fn bind(address: SocketAddr) -> io::Result<Self> { Ok(Self { inner: TcpListener::bind(address).await? }) }
    pub fn local_addr(&self) -> io::Result<SocketAddr> { self.inner.local_addr() }
}
pub struct Connection { inner: TcpStream, transport: Transport, abort_linger: bool }
impl Connection {
    fn set_abort_linger(&mut self) {
        if self.abort_linger || !self.transport.0.aborted.load(Ordering::Acquire) { return; }
        self.abort_linger = true;
        let linger = libc::linger { l_onoff: 1, l_linger: 0 };
        // The connection owns this live socket. Zero linger discards queued data on close.
        let result = unsafe { libc::setsockopt(self.inner.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER,
            (&linger as *const libc::linger).cast(), std::mem::size_of_val(&linger) as libc::socklen_t) };
        if result != 0 { eprintln!("SSE abort linger: {}", io::Error::last_os_error()); }
    }
    fn ready(&mut self, cx: &Context<'_>) -> io::Result<()> {
        self.transport.0.waker.register(cx.waker());
        if self.transport.0.aborted.load(Ordering::Acquire) {
            self.set_abort_linger();
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "SSE client buffer exceeded"))
        } else { Ok(()) }
    }
}
impl Drop for Connection { fn drop(&mut self) { self.set_abort_linger(); } }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptAction {
    Continue,
    Backoff,
    Fatal,
}

fn handle_accept_error(error: &io::Error) -> AcceptAction {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    ) {
        eprintln!("TCP accept interrupted: {error}");
        return AcceptAction::Continue;
    }
    if matches!(
        error.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK)
    ) {
        {
            let mut health = ACCEPT_HEALTH.lock().expect("accept health lock poisoned");
            health.retrying = false;
            health.last_error = Some(error.to_string());
        }
        eprintln!("TCP accept listener fd permanently invalid, terminating for supervisor restart: {error}");
        return AcceptAction::Fatal;
    }
    {
        let mut health = ACCEPT_HEALTH.lock().expect("accept health lock poisoned");
        health.retrying = true;
        health.last_error = Some(error.to_string());
    }
    if matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    ) {
        eprintln!("TCP accept temporarily exhausted resources: {error}");
    } else {
        eprintln!("TCP accept unexpected error, backing off: {error}");
    }
    AcceptAction::Backoff
}

impl axum::serve::Listener for Listener {
    type Io = Connection;
    type Addr = SocketAddr;
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((inner, address)) => {
                    ACCEPT_HEALTH.lock().expect("accept health lock poisoned").retrying = false;
                    return (
                        Connection {
                            inner,
                            transport: Transport(Arc::new(Control {
                                aborted: AtomicBool::new(false),
                                waker: AtomicWaker::new(),
                            })),
                            abort_linger: false,
                        },
                        address,
                    );
                }
                Err(error) => match handle_accept_error(&error) {
                    AcceptAction::Continue => {}
                    AcceptAction::Backoff => tokio::time::sleep(ACCEPT_BACKOFF).await,
                    AcceptAction::Fatal => std::process::exit(1),
                },
            }
        }
    }
    fn local_addr(&self) -> io::Result<Self::Addr> { self.inner.local_addr() }
}
impl Connected<IncomingStream<'_, Listener>> for Transport {
    fn connect_info(stream: IncomingStream<'_, Listener>) -> Self { stream.io().transport.clone() }
}
impl AsyncRead for Connection {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if let Err(error) = self.ready(cx) { return Poll::Ready(Err(error)); }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}
impl AsyncWrite for Connection {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if let Err(error) = self.ready(cx) { return Poll::Ready(Err(error)); }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Err(error) = self.ready(cx) { return Poll::Ready(Err(error)); }
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Err(error) = self.ready(cx) { return Poll::Ready(Err(error)); }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::serve::Listener as AxumListener;

    #[tokio::test]
    async fn accept_error_handling_never_panics_and_tracks_health() {
        {
            let mut guard = ACCEPT_HEALTH.lock().unwrap();
            guard.retrying = false;
            guard.last_error = None;
        }
        // Transient connection error continues immediately without marking retrying.
        let transient = io::Error::new(io::ErrorKind::ConnectionAborted, "aborted before accept");
        assert_eq!(handle_accept_error(&transient), AcceptAction::Continue);
        assert_eq!(health()["retrying"], false);
        assert!(health()["last_error"].is_null());

        // Resource exhaustion backs off and records health.
        let emfile = io::Error::from_raw_os_error(libc::EMFILE);
        assert_eq!(handle_accept_error(&emfile), AcceptAction::Backoff);
        let h = health();
        assert_eq!(h["retrying"], true);
        assert!(h["last_error"].as_str().is_some_and(|s| !s.is_empty()));

        // Uncovered recoverable OS errors back off and record health instead of panicking.
        for code in [libc::EPROTO, libc::ENETDOWN] {
            let unexpected = io::Error::from_raw_os_error(code);
            let expected_msg = unexpected.to_string();
            assert_eq!(handle_accept_error(&unexpected), AcceptAction::Backoff);
            let h = health();
            assert_eq!(h["retrying"], true);
            assert_eq!(h["last_error"], expected_msg);
        }

        // Permanent listener fd invalidation errors are classified as Fatal so supervisor restarts adapter.
        for code in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK] {
            let fatal = io::Error::from_raw_os_error(code);
            let expected_msg = fatal.to_string();
            assert_eq!(handle_accept_error(&fatal), AcceptAction::Fatal);
            let h = health();
            assert_eq!(h["retrying"], false);
            assert_eq!(h["last_error"], expected_msg);
        }

        // Subsequent successful accept clears retrying while keeping last_error observable.
        let recoverable = io::Error::from_raw_os_error(libc::EPROTO);
        let expected_msg = recoverable.to_string();
        assert_eq!(handle_accept_error(&recoverable), AcceptAction::Backoff);
        let mut listener = Listener::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connector = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (_conn, _peer) = listener.accept().await;
        connector.await.unwrap();
        let recovered = health();
        assert_eq!(recovered["retrying"], false);
        assert_eq!(recovered["last_error"], expected_msg);
    }
}
