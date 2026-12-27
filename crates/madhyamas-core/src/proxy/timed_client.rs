//! Instrumented upstream HTTP/1.1 + HTTP/2 client capturing real per-phase
//! timing breakdowns (DNS lookup, TCP handshake, TLS handshake, request send,
//! and connection reuse) while keeping full connection pooling and ALPN `h2`
//! negotiation.
//!
//! Used by [`crate::proxy::pipeline::Pipeline`] for direct upstream requests.
//! When upstream proxy chaining is configured, the pipeline falls back to its
//! pooled `reqwest::Client`.

use crate::Error;
use bytes::Bytes;
use http::{Request, Response, Uri};
use http_body_util::Full;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use parking_lot::Mutex;
use pin_project_lite::pin_project;
use rustls::pki_types::ServerName;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tower::Service;

/// Default timeout for establishing a DNS + TCP + TLS connection.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

tokio::task_local! {
    /// Per-request timing collector visible to [`TimedConnector`] when
    /// `hyper_util::client::legacy::Client` opens a new connection inside the
    /// caller's `client.request(req)` future.
    static ACTIVE_TIMING: Arc<Mutex<RawConnTiming>>;
}

#[derive(Debug, Default)]
struct RawConnTiming {
    dns_ms: Option<u64>,
    tcp_ms: Option<u64>,
    tls_ms: Option<u64>,
    conn_reused: bool,
    connect_end: Option<Instant>,
    req_send_start: Option<Instant>,
    req_send_end: Option<Instant>,
}

/// Snapshot of real per-phase connection/send timings for a single request.
#[derive(Debug, Clone, Default)]
pub struct ConnectionTimingSnapshot {
    pub dns_ms: Option<u64>,
    pub tcp_ms: Option<u64>,
    pub tls_ms: Option<u64>,
    pub conn_reused: bool,
    pub request_sent_ms: u64,
    pub waiting_ms: u64,
}

impl RawConnTiming {
    fn into_snapshot(
        self,
        dispatch_start: Instant,
        headers_arrived: Instant,
        has_body: bool,
    ) -> ConnectionTimingSnapshot {
        let send_base = if !self.conn_reused {
            self.connect_end.unwrap_or(dispatch_start)
        } else {
            dispatch_start
        };

        let (request_sent_ms, waiting_ms) = if has_body {
            if let Some(send_end) = self.req_send_end {
                let send_start = self
                    .req_send_start
                    .map(|s| s.max(send_base))
                    .unwrap_or(send_base);
                let req_sent = send_end.saturating_duration_since(send_start).as_millis() as u64;
                let waiting = headers_arrived
                    .saturating_duration_since(send_end)
                    .as_millis() as u64;
                (req_sent, waiting)
            } else {
                (
                    0,
                    headers_arrived
                        .saturating_duration_since(send_base)
                        .as_millis() as u64,
                )
            }
        } else {
            // Headers-only request: written immediately after connect/pool checkout.
            let waiting = headers_arrived
                .saturating_duration_since(send_base)
                .as_millis() as u64;
            (0, waiting)
        };

        ConnectionTimingSnapshot {
            dns_ms: self.dns_ms,
            tcp_ms: self.tcp_ms,
            tls_ms: self.tls_ms,
            conn_reused: self.conn_reused,
            request_sent_ms,
            waiting_ms,
        }
    }
}

pin_project! {
    /// Outgoing request body wrapper that timestamps when the request body frames
    /// start and finish being handed to `hyper`.
    pub struct TimedBody {
        #[pin]
        inner: Full<Bytes>,
        timing: Arc<Mutex<RawConnTiming>>,
        started: bool,
        finished: bool,
    }
}

impl TimedBody {
    fn new(bytes: Bytes, timing: Arc<Mutex<RawConnTiming>>) -> Self {
        let is_empty = bytes.is_empty();
        Self {
            inner: Full::new(bytes),
            timing,
            started: false,
            finished: is_empty,
        }
    }
}

impl Body for TimedBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.project();
        let now = Instant::now();
        if !*this.started {
            *this.started = true;
            this.timing.lock().req_send_start.get_or_insert(now);
        }
        let poll = this.inner.poll_frame(cx);
        if matches!(poll, Poll::Ready(None)) && !*this.finished {
            *this.finished = true;
            this.timing
                .lock()
                .req_send_end
                .get_or_insert(Instant::now());
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Transport stream returned by [`TimedConnector`]: plain TCP or rustls TLS.
pub enum MaybeTlsStream {
    Http(TokioIo<TcpStream>),
    Https(Box<TokioIo<TlsStream<TcpStream>>>),
}

impl AsyncRead for MaybeTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s.inner_mut()).poll_read(cx, buf),
            Self::Https(s) => Pin::new(s.inner_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s.inner_mut()).poll_write(cx, buf),
            Self::Https(s) => Pin::new(s.inner_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s.inner_mut()).poll_flush(cx),
            Self::Https(s) => Pin::new(s.inner_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s.inner_mut()).poll_shutdown(cx),
            Self::Https(s) => Pin::new(s.inner_mut()).poll_shutdown(cx),
        }
    }
}

// `hyper_util::client::legacy::Client` expects `hyper::rt::{Read, Write}`.
impl hyper::rt::Read for MaybeTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s).poll_read(cx, buf),
            Self::Https(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl hyper::rt::Write for MaybeTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s).poll_write(cx, buf),
            Self::Https(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s).poll_flush(cx),
            Self::Https(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s).poll_shutdown(cx),
            Self::Https(s) => Pin::new(s).poll_shutdown(cx),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Http(s) => s.is_write_vectored(),
            Self::Https(s) => s.is_write_vectored(),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Http(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            Self::Https(s) => Pin::new(s).poll_write_vectored(cx, bufs),
        }
    }
}

impl Connection for MaybeTlsStream {
    fn connected(&self) -> Connected {
        match self {
            Self::Http(_) => Connected::new(),
            Self::Https(s) => {
                let connected = Connected::new();
                if s.inner().get_ref().1.alpn_protocol() == Some(b"h2") {
                    connected.negotiated_h2()
                } else {
                    connected
                }
            }
        }
    }
}

/// Custom connector measuring DNS lookup, TCP handshake, and TLS handshake
/// durations into the task-local [`ACTIVE_TIMING`] collector.
#[derive(Clone)]
pub struct TimedConnector {
    tls_connector: TlsConnector,
    connect_timeout: Duration,
}

impl TimedConnector {
    fn new(connect_timeout: Duration) -> Self {
        static TIMED_TLS_CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> =
            std::sync::OnceLock::new();
        let tls_config = TIMED_TLS_CONFIG
            .get_or_init(|| {
                let mut root_store = rustls::RootCertStore::empty();
                // Load OS native roots first (supports corporate/custom CAs installed
                // in macOS Keychain / Linux trust stores); supplement with webpki-roots
                // so minimal container images also work cleanly.
                let native = rustls_native_certs::load_native_certs();
                for cert in native.certs {
                    let _ = root_store.add(cert);
                }
                root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

                let mut cfg = crate::tls::ring_client_builder()
                    .with_root_certificates(root_store)
                    .with_no_client_auth();
                cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
                Arc::new(cfg)
            })
            .clone();

        Self {
            tls_connector: TlsConnector::from(tls_config),
            connect_timeout,
        }
    }
}

impl Service<Uri> for TimedConnector {
    type Response = MaybeTlsStream;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let tls_connector = self.tls_connector.clone();
        let connect_timeout = self.connect_timeout;
        let timing = ACTIVE_TIMING.try_with(|t| t.clone()).ok();

        Box::pin(async move {
            let is_https = match uri.scheme_str() {
                Some("https") => true,
                Some("http") => false,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("Unsupported URI scheme: {:?}", other),
                    ));
                }
            };
            let raw_host = uri.host().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "URI is missing host")
            })?;
            // Strip brackets from IPv6 literals for lookup_host / SNI.
            let host = raw_host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(raw_host)
                .to_string();
            let port = uri.port_u16().unwrap_or(if is_https { 443 } else { 80 });

            let deadline = tokio::time::Instant::now() + connect_timeout;

            // 1. DNS Lookup
            let addrs: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
                if let Some(ref t) = timing {
                    t.lock().dns_ms = Some(0);
                }
                vec![SocketAddr::new(ip, port)]
            } else {
                let dns_start = Instant::now();
                let resolved = tokio::time::timeout_at(
                    deadline,
                    tokio::net::lookup_host((host.as_str(), port)),
                )
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "DNS lookup timed out"))??;
                let dns_ms = dns_start.elapsed().as_millis() as u64;
                if let Some(ref t) = timing {
                    t.lock().dns_ms = Some(dns_ms);
                }
                let list: Vec<SocketAddr> = resolved.collect();
                if list.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("No IP addresses found for {host}"),
                    ));
                }
                list
            };

            // 2. Initial Connection (TCP Handshake)
            // Bound each individual IP attempt when multiple addresses exist so
            // a blackholed IPv6 address cannot starve IPv4 fallback or TLS.
            const PER_ADDR_CAP: Duration = Duration::from_secs(5);
            let tcp_start = Instant::now();
            let mut last_err = None;
            let mut connected_tcp = None;
            let addr_count = addrs.len();
            for (idx, addr) in addrs.into_iter().enumerate() {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("TCP connect timed out for {host}:{port}"),
                    ));
                }
                let attempt_timeout = if idx + 1 < addr_count {
                    remaining.min(PER_ADDR_CAP)
                } else {
                    remaining
                };
                match tokio::time::timeout(attempt_timeout, TcpStream::connect(addr)).await {
                    Ok(Ok(stream)) => {
                        let _ = stream.set_nodelay(true);
                        connected_tcp = Some(stream);
                        break;
                    }
                    Ok(Err(e)) => last_err = Some(e),
                    Err(_) => {
                        last_err = Some(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("TCP connect timed out for {addr}"),
                        ));
                    }
                }
            }
            let tcp = connected_tcp.ok_or_else(|| {
                last_err.unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        format!("Failed to connect to {host}:{port}"),
                    )
                })
            })?;
            let tcp_ms = tcp_start.elapsed().as_millis() as u64;
            if let Some(ref t) = timing {
                t.lock().tcp_ms = Some(tcp_ms);
            }

            // 3. SSL / TLS Handshake (HTTPS only)
            let stream = if is_https {
                let server_name = ServerName::try_from(host.clone()).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("Invalid TLS server name '{host}': {e}"),
                    )
                })?;
                let tls_start = Instant::now();
                let tls_stream =
                    tokio::time::timeout_at(deadline, tls_connector.connect(server_name, tcp))
                        .await
                        .map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::TimedOut,
                                format!("TLS handshake timed out for {host}:{port}"),
                            )
                        })?
                        .map_err(|e| {
                            io::Error::other(format!("TLS handshake failed for {host}:{port}: {e}"))
                        })?;
                let tls_ms = tls_start.elapsed().as_millis() as u64;
                if let Some(ref t) = timing {
                    let mut guard = t.lock();
                    guard.tls_ms = Some(tls_ms);
                    guard.conn_reused = false;
                    guard.connect_end = Some(Instant::now());
                }
                MaybeTlsStream::Https(Box::new(TokioIo::new(tls_stream)))
            } else {
                if let Some(ref t) = timing {
                    let mut guard = t.lock();
                    guard.tls_ms = None;
                    guard.conn_reused = false;
                    guard.connect_end = Some(Instant::now());
                }
                MaybeTlsStream::Http(TokioIo::new(tcp))
            };

            Ok(stream)
        })
    }
}

/// Pooled HTTP/1.1 + HTTP/2 client that records real DNS/TCP/TLS/Request-Sent/TTFB
/// timings per request.
pub struct TimedHttpClient {
    inner: Client<TimedConnector, TimedBody>,
}

impl TimedHttpClient {
    /// Create a new pooled timed HTTP client matching the proxy's pooling policy.
    pub fn new() -> Self {
        let connector = TimedConnector::new(DEFAULT_CONNECT_TIMEOUT);
        let inner = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(20)
            .http2_only(false)
            .build(connector);
        Self { inner }
    }

    /// Dispatch a request and return the response headers stream plus the
    /// real measured timing breakdown for this request.
    pub async fn send(
        &self,
        req: Request<Bytes>,
    ) -> crate::Result<(Response<Incoming>, ConnectionTimingSnapshot)> {
        let timing = Arc::new(Mutex::new(RawConnTiming {
            // Default to reused; TimedConnector flips this to false when a new
            // TCP/TLS connection is actually opened.
            conn_reused: true,
            ..Default::default()
        }));

        let (parts, body_bytes) = req.into_parts();
        let has_body = !body_bytes.is_empty();
        let timed_body = TimedBody::new(body_bytes, timing.clone());
        let req = Request::from_parts(parts, timed_body);

        let dispatch_start = Instant::now();
        let send_fut = self.inner.request(req);
        let result = ACTIVE_TIMING
            .scope(
                timing.clone(),
                tokio::time::timeout(Duration::from_secs(120), send_fut),
            )
            .await;

        let headers_arrived = Instant::now();
        let raw_timing = std::mem::take(&mut *timing.lock());
        let snapshot = raw_timing.into_snapshot(dispatch_start, headers_arrived, has_body);

        match result {
            Ok(Ok(resp)) => Ok((resp, snapshot)),
            Ok(Err(e)) => Err(Error::Proxy(format!("Upstream request failed: {e}"))),
            Err(_) => Err(Error::Proxy("Upstream request timed out".into())),
        }
    }
}

impl Default for TimedHttpClient {
    fn default() -> Self {
        Self::new()
    }
}
