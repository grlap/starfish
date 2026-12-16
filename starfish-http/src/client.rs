//! Unified HTTP client with redirect following, TLS, cookies, and proxying.
//!
//! [`HttpClient`] routes HTTP/1.1 requests over plain TCP or TLS, follows
//! redirects, reuses pooled connections, stores cookies, and supports HTTP and
//! SOCKS5 proxies. Its independent raw and decoded response-body ceilings are
//! propagated to every per-request [`H1Client`]; this unified client does not
//! drive HTTP/3. The client probes transports before pool admission and
//! at checkout. An expired checkout can be replaced before the first write.
//! Transport errors never trigger automatic replay. Cookie storage and
//! the generated Cookie header have independent bounds.

mod cookie_date;

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::str::FromStr;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, RootCertStore};
use starfish_reactor::cooperative_io::async_read::{AsyncRead, AsyncReadExtension};
use starfish_reactor::cooperative_io::async_write::{AsyncWrite, AsyncWriteExtension};
use starfish_reactor::cooperative_io::io_timeout::IOTimeout;
use starfish_reactor::cooperative_io::tcp_stream::TcpStream;
use starfish_tls::error::TlsError;
use starfish_tls::tls_client::TlsClient;

use crate::error::HttpError;
use crate::h1::client::H1Client;
use crate::h1::connection::H1Connection;
use crate::h1::parser::ResponseParser;
use crate::pool::{ConnectionPool, PoolKey};
use crate::{DEFAULT_MAX_DECODED_BODY_SIZE, MAX_INFORMATIONAL_RESPONSES};

/// Default maximum idle time for pooled connections (60 seconds).
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_IDLE_CONNECTIONS: usize = 64;
const MAX_COOKIE_BYTES: usize = 4096;
const MAX_COOKIES_PER_DOMAIN: usize = 50;
const MAX_COOKIES: usize = 3000;
const MAX_COOKIE_HEADER_BYTES: usize = 4096;

/// Default maximum number of redirects to follow.
const DEFAULT_MAX_REDIRECTS: u32 = 10;

type PooledConnection = H1Connection<ClientTransport>;

struct BufferedTcpStream {
    stream: TcpStream,
    read_ahead: VecDeque<u8>,
    // Control TLS record delivery while keeping the real socket idle probe.
    #[cfg(test)]
    tls_peer: Option<Box<tests::TlsPeer>>,
}

impl BufferedTcpStream {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            read_ahead: VecDeque::new(),
            #[cfg(test)]
            tls_peer: None,
        }
    }

    fn idle(&self) -> bool {
        self.read_ahead.is_empty() && matches!(self.stream.is_read_ready(), Ok(false))
    }

    fn push_read_ahead(&mut self, bytes: &[u8]) {
        self.read_ahead.extend(bytes.iter().copied());
    }
}

impl AsyncRead for BufferedTcpStream {
    async fn read_with_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<usize> {
        // Preserve AsyncRead's empty-buffer contract without consulting or
        // consuming queued CONNECT-tunnel bytes. Callers must not interpret
        // this zero-length operation as evidence that read-ahead is exhausted.
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.read_ahead.is_empty() {
            let count = buf.len().min(self.read_ahead.len());
            let contiguous = self.read_ahead.make_contiguous();
            buf[..count].copy_from_slice(&contiguous[..count]);
            self.read_ahead.drain(..count);
            return Ok(count);
        }
        #[cfg(test)]
        if let Some(peer) = &mut self.tls_peer {
            assert!(!self.stream.is_read_ready()?);
            return peer.read_with_timeout(buf, timeout).await;
        }
        self.stream.read_with_timeout(buf, timeout).await
    }
}

impl AsyncWrite for BufferedTcpStream {
    async fn write_with_timeout(
        &mut self,
        buf: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> io::Result<usize> {
        #[cfg(test)]
        if let Some(peer) = &mut self.tls_peer {
            return peer.write_with_timeout(buf, timeout).await;
        }
        self.stream.write_with_timeout(buf, timeout).await
    }

    async fn flush_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
        self.stream.flush_with_timeout(timeout).await
    }

    async fn shutdown_write_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
        self.stream.shutdown_write_with_timeout(timeout).await
    }
}

/// Supported outbound proxy schemes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyKind {
    /// HTTP proxy. Plain HTTP requests use absolute-form URIs; HTTPS uses CONNECT.
    Http,
    /// SOCKS5 proxy without authentication.
    Socks5,
}

/// Proxy configuration for [`HttpClient`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyConfig {
    kind: ProxyKind,
    host: String,
    port: u16,
}

impl ProxyConfig {
    /// Parse a proxy URI such as `http://127.0.0.1:8080` or `socks5://127.0.0.1:1080`.
    pub fn parse(proxy_uri: &str) -> Result<Self, HttpError> {
        let uri: http::Uri = proxy_uri
            .parse()
            .map_err(|e| HttpError::Parse(format!("invalid proxy URI: {e}")))?;
        let kind = match uri.scheme_str() {
            Some("http") => ProxyKind::Http,
            Some("socks5") | Some("socks5h") => ProxyKind::Socks5,
            Some(other) => {
                return Err(HttpError::Parse(format!(
                    "unsupported proxy scheme: {other}"
                )));
            }
            None => return Err(HttpError::Parse("proxy URI is missing a scheme".into())),
        };
        let default_port = match kind {
            ProxyKind::Http => 8080,
            ProxyKind::Socks5 => 1080,
        };
        let (host, port) = host_and_port(&uri, default_port)?;
        Ok(Self {
            kind,
            host: host.to_string(),
            port,
        })
    }

    fn pool_key(&self) -> String {
        let scheme = match self.kind {
            ProxyKind::Http => "http",
            ProxyKind::Socks5 => "socks5",
        };
        format!("{scheme}://{}:{}", self.host, self.port)
    }
}

enum ClientTransport {
    Tcp(BufferedTcpStream),
    Tls(Box<TlsClient<BufferedTcpStream>>),
}

impl ClientTransport {
    // Discard unread bytes or a closed socket before sending anything. A
    // peer can still close after this snapshot. Do not replay failed writes.
    fn idle(&mut self) -> bool {
        match self {
            Self::Tcp(tcp) => tcp.idle(),
            Self::Tls(tls) => !tls.has_buffered_input() && tls.get_ref().idle(),
        }
    }
}

impl AsyncRead for ClientTransport {
    async fn read_with_timeout(
        &mut self,
        buf: &mut [u8],
        timeout: &Option<IOTimeout>,
    ) -> std::io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read_with_timeout(buf, timeout).await,
            Self::Tls(stream) => stream.read_with_timeout(buf, timeout).await,
        }
    }
}

impl AsyncWrite for ClientTransport {
    async fn write_with_timeout(
        &mut self,
        buf: &[u8],
        timeout: &Option<IOTimeout>,
    ) -> std::io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write_with_timeout(buf, timeout).await,
            Self::Tls(stream) => stream.write_with_timeout(buf, timeout).await,
        }
    }

    async fn flush_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> std::io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush_with_timeout(timeout).await,
            Self::Tls(stream) => stream.flush_with_timeout(timeout).await,
        }
    }

    async fn shutdown_write_with_timeout(&mut self, timeout: &Option<IOTimeout>) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.shutdown_write_with_timeout(timeout).await,
            Self::Tls(stream) => stream.shutdown_write_with_timeout(timeout).await,
        }
    }

    async fn close(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.close().await,
            Self::Tls(stream) => stream.close().await,
        }
    }
}

#[derive(Default)]
struct CookieJar {
    cookies: Vec<StoredCookie>,
    // Logical access time keeps consecutive requests distinct even on
    // coarse clocks. All cookies in one outgoing field share a timestamp.
    access_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    secure: bool,
    host_only: bool,
    expiry: CookieExpiry,
    last_access: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CookieExpiry {
    Session,
    Absolute(time::OffsetDateTime),
    Relative {
        received: Instant,
        lifetime: Duration,
    },
}

impl CookieExpiry {
    fn expired(&self, now: Instant, utc: time::OffsetDateTime) -> bool {
        match self {
            Self::Session => false,
            Self::Absolute(deadline) => *deadline <= utc,
            Self::Relative { received, lifetime } => {
                now.saturating_duration_since(*received) >= *lifetime
            }
        }
    }
}

impl CookieJar {
    fn store(&mut self, uri: &http::Uri, headers: &http::HeaderMap) {
        let Some(host) = uri.host() else {
            return;
        };
        let default_path = default_cookie_path(uri);
        let secure_origin = uri.scheme_str() == Some("https");

        self.remove_expired();
        for header_value in headers.get_all(http::header::SET_COOKIE) {
            if header_value.as_bytes().len() > MAX_COOKIE_BYTES {
                continue;
            }
            let Ok(raw) = header_value.to_str() else {
                continue;
            };
            if let Some(cookie) = parse_set_cookie(raw, host, &default_path, secure_origin) {
                self.upsert(cookie, secure_origin);
            }
        }
    }

    fn apply(&mut self, uri: &http::Uri, headers: &mut http::HeaderMap) {
        if headers.contains_key(http::header::COOKIE) {
            return;
        }

        let Some(host) = uri.host() else {
            return;
        };
        self.remove_expired();

        let request_path = uri.path();
        let secure = uri.scheme_str() == Some("https");
        let mut matching: Vec<&mut StoredCookie> = self
            .cookies
            .iter_mut()
            .filter(|cookie| cookie.matches(host, request_path, secure))
            .collect();
        matching.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));

        if matching.is_empty() {
            return;
        }

        let mut cookie_header = String::new();
        let mut included = 0;
        for cookie in &matching {
            let separator = if cookie_header.is_empty() { "" } else { "; " };
            let size = separator.len() + cookie.name.len() + 1 + cookie.value.len();
            if size > MAX_COOKIE_HEADER_BYTES - cookie_header.len() {
                break;
            }
            cookie_header.push_str(separator);
            cookie_header.push_str(&cookie.name);
            cookie_header.push('=');
            cookie_header.push_str(&cookie.value);
            included += 1;
        }
        if let Ok(value) = http::HeaderValue::from_str(&cookie_header) {
            headers.insert(http::header::COOKIE, value);
            self.access_sequence = self.access_sequence.saturating_add(1);
            for cookie in matching.into_iter().take(included) {
                cookie.last_access = self.access_sequence;
            }
        }
    }

    fn upsert(&mut self, mut cookie: StoredCookie, secure_origin: bool) {
        if !secure_origin
            && self.cookies.iter().any(|existing| {
                existing.secure
                    && existing.name == cookie.name
                    && (domain_matches(&existing.domain, &cookie.domain)
                        || domain_matches(&cookie.domain, &existing.domain))
                    && path_matches(&cookie.path, &existing.path)
            })
        {
            return;
        }
        let index = self.cookies.iter().position(|existing| {
            existing.name == cookie.name
                && existing.domain == cookie.domain
                && existing.path == cookie.path
        });
        if cookie
            .expiry
            .expired(Instant::now(), time::OffsetDateTime::now_utc())
        {
            if let Some(index) = index {
                self.cookies.remove(index);
            }
            return;
        }
        // Deletions store no value. Only live cookies need room for the
        // implicit domain and default path in addition to the wire pair.
        if cookie.name.len() + cookie.value.len() + cookie.domain.len() + cookie.path.len() + 1
            > MAX_COOKIE_BYTES
        {
            return;
        }
        self.access_sequence = self.access_sequence.saturating_add(1);
        cookie.last_access = self.access_sequence;
        if let Some(index) = index {
            // Refresh the access time without changing equal-path header order.
            self.cookies[index] = cookie;
        } else {
            // An insecure origin must not bypass the overlay check by
            // displacing a Secure cookie first. Free at most one slot, in
            // this domain if necessary. Break access ties by creation order.
            let domain_full = self
                .cookies
                .iter()
                .filter(|stored| stored.domain == cookie.domain)
                .count()
                >= MAX_COOKIES_PER_DOMAIN;
            if domain_full || self.cookies.len() >= MAX_COOKIES {
                let Some((oldest, _)) = self
                    .cookies
                    .iter()
                    .enumerate()
                    .filter(|(_, stored)| {
                        (!domain_full || stored.domain == cookie.domain)
                            && (secure_origin || !stored.secure)
                    })
                    .min_by_key(|(_, stored)| stored.last_access)
                else {
                    return;
                };
                self.cookies.remove(oldest);
            }
            self.cookies.push(cookie);
        }
    }

    fn remove_expired(&mut self) {
        let now = Instant::now();
        let utc = time::OffsetDateTime::now_utc();
        self.cookies
            .retain(|cookie| !cookie.expiry.expired(now, utc));
    }
}

impl StoredCookie {
    fn matches(&self, host: &str, request_path: &str, secure: bool) -> bool {
        if self.secure && !secure {
            return false;
        }
        if self.host_only {
            if !host.eq_ignore_ascii_case(&self.domain) {
                return false;
            }
        } else if !domain_matches(host, &self.domain) {
            return false;
        }

        path_matches(request_path, &self.path)
    }
}

/// Unified HTTP client supporting HTTP/1.1 over TCP or TLS.
pub struct HttpClient {
    pool: ConnectionPool<PooledConnection>,
    max_redirects: u32,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    max_raw_response_body_size: usize,
    max_decoded_body_size: usize,
    tls_config: ClientConfig,
    cookie_jar: CookieJar,
    proxy: Option<ProxyConfig>,
}

impl HttpClient {
    /// Create a new HttpClient with default settings.
    pub fn new() -> Self {
        Self {
            pool: ConnectionPool::new(8),
            max_redirects: DEFAULT_MAX_REDIRECTS,
            read_timeout: None,
            write_timeout: None,
            max_raw_response_body_size: crate::DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE,
            max_decoded_body_size: DEFAULT_MAX_DECODED_BODY_SIZE,
            tls_config: default_tls_config(),
            cookie_jar: CookieJar::default(),
            proxy: None,
        }
    }

    /// Replace the TLS configuration used for `https://` requests.
    /// The client accepts HTTP/1.1 or no ALPN selection. Other selections
    /// fail before any HTTP request is sent through the TLS session.
    pub fn set_tls_config(&mut self, tls_config: ClientConfig) {
        self.tls_config = tls_config;
        self.pool.clear();
    }

    /// Configure an outbound proxy or clear proxying with `None`.
    pub fn set_proxy(&mut self, proxy: Option<ProxyConfig>) {
        self.proxy = proxy;
        self.pool.clear();
    }

    /// Set the read timeout for response reads. The shorter configured read or
    /// write timeout also governs TCP connection attempts, proxy negotiation
    /// and the TLS handshake together. Name resolution is synchronous.
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    /// Set the write timeout for request writes. This also participates in the
    /// connection setup deadline described by [`Self::set_read_timeout`].
    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    /// Set the maximum response-body bytes buffered before content decoding.
    ///
    /// The default is [`crate::DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE`]. This
    /// independent wire-size ceiling applies to identity and encoded HTTP/1.1
    /// responses before any content decoder is constructed.
    pub fn set_max_raw_response_body_size(&mut self, max: usize) {
        self.max_raw_response_body_size = max;
    }

    /// Set the maximum response-body size after content decoding.
    ///
    /// The default is [`DEFAULT_MAX_DECODED_BODY_SIZE`]. This sets only the
    /// final decoded HTTP/1.1 representation ceiling; the crate-level content-
    /// decoding policy documents the separate cumulative-work and decoder-
    /// window bounds. Identity bodies and `206 Partial Content` retain
    /// their original bytes and use [`Self::set_max_raw_response_body_size`].
    pub fn set_max_decoded_body_size(&mut self, max: usize) {
        self.max_decoded_body_size = max;
    }

    /// Set the maximum number of redirects to follow. Default is 10.
    pub fn set_max_redirects(&mut self, max: u32) {
        self.max_redirects = max;
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpClient {
    /// Send an HTTP request, automatically following redirects.
    ///
    /// Follows 301/302/303/307/308 redirects up to `max_redirects` hops.
    /// For 301/302, POST changes to GET. For 303, methods other than GET
    /// and HEAD change to GET. A method change drops the body and its headers.
    /// For 307/308, the method and body are preserved.
    /// Sensitive headers (`Authorization`, `Cookie`) are stripped on
    /// cross-origin redirects.
    /// `Proxy-Authorization` is sent only to a configured HTTP proxy. For
    /// HTTPS it accompanies CONNECT. Requests carrying proxy credentials use
    /// a dedicated connection to that proxy.
    ///
    /// A content-decoding failure returns no response metadata, so response
    /// headers such as `Set-Cookie` are not applied. If the HTTP/1.1 response
    /// was fully framed, its healthy transport may still be reused.
    pub async fn send(
        &mut self,
        request: http::Request<Vec<u8>>,
    ) -> Result<http::Response<Vec<u8>>, HttpError> {
        let (parts, original_body) = request.into_parts();
        let mut headers = parts.headers;
        let mut method = parts.method;
        let mut uri = parts.uri;
        let mut key = pool_key_for_uri(&uri, self.proxy.as_ref())?;
        let mut body = original_body;
        let mut strip_body_headers = false;
        let mut redirects_remaining = self.max_redirects;

        loop {
            let req = build_redirect_request(&method, &uri, &headers, &body, strip_body_headers)?;
            self.pool
                .prune_idle(POOL_IDLE_TIMEOUT, MAX_IDLE_CONNECTIONS);
            let response = self.send_single(req, &key).await?;

            let status = response.status().as_u16();
            if redirects_remaining == 0 || !matches!(status, 301..=303 | 307 | 308) {
                return Ok(response);
            }

            let location = match response.headers().get(http::header::LOCATION) {
                Some(loc) => loc
                    .to_str()
                    .map_err(|_| HttpError::Parse("invalid Location header".into()))?,
                None => return Ok(response),
            };

            let new_uri = resolve_redirect_uri(&uri, location)?;

            let new_key = pool_key_for_uri(&new_uri, self.proxy.as_ref())?;
            if key != new_key {
                headers.remove(http::header::AUTHORIZATION);
                headers.remove(http::header::COOKIE);
            }
            if (matches!(status, 301 | 302) && method == http::Method::POST)
                || (status == 303 && method != http::Method::GET && method != http::Method::HEAD)
            {
                method = http::Method::GET;
                body = Vec::new();
                strip_body_headers = true;
            }
            key = new_key;
            uri = new_uri;
            redirects_remaining -= 1;
        }
    }

    async fn send_single(
        &mut self,
        request: http::Request<Vec<u8>>,
        key: &PoolKey,
    ) -> Result<http::Response<Vec<u8>>, HttpError> {
        let uri = request.uri().clone();
        let proxy = self.proxy.as_ref();
        let is_tls = key.is_tls;
        let proxy_authorization = match proxy.map(|p| p.kind) {
            Some(ProxyKind::Http) => request
                .headers()
                .get(http::header::PROXY_AUTHORIZATION)
                .cloned(),
            _ => None,
        };
        // An established tunnel has already been authorized. Keep per-request
        // proxy credentials off connections that could serve a different identity.
        let use_pool = proxy_authorization.is_none();
        let mut request = prepare_request_for_transport(request, proxy, is_tls)?;
        let caller_cookie = request.headers().contains_key(http::header::COOKIE);
        loop {
            let pooled = if use_pool { self.pool.take(key) } else { None };
            let idle_limit = pooled.as_ref().map(|_| POOL_IDLE_TIMEOUT);
            let conn = if let Some(mut conn) = pooled {
                if !conn.stream_mut().idle() {
                    continue;
                }
                conn
            } else {
                let stream = connect_transport(
                    key,
                    proxy,
                    proxy_authorization.as_ref(),
                    &self.tls_config,
                    &self.read_timeout,
                    &self.write_timeout,
                )
                .await?;
                H1Connection::new(stream)
            };
            let mut client = H1Client::from_connection(conn);
            client.set_read_timeout(self.read_timeout);
            client.set_write_timeout(self.write_timeout);
            client.set_max_raw_response_body_size(self.max_raw_response_body_size);
            client.set_max_decoded_body_size(self.max_decoded_body_size);
            self.cookie_jar.apply(&uri, request.headers_mut());
            let result = match client
                .try_send(&mut request, idle_limit, ClientTransport::idle)
                .await
            {
                Ok(None) if idle_limit.is_some() => {
                    // The pooled connection is no longer idle. Recompute
                    // generated cookies after checkout in case setup takes time.
                    if !caller_cookie {
                        request.headers_mut().remove(http::header::COOKIE);
                    }
                    continue;
                }
                Ok(None) => return Err(HttpError::ConnectionClosed),
                Ok(Some(response)) => {
                    self.cookie_jar.store(&uri, response.headers());
                    Ok(response)
                }
                Err(error) => Err(error),
            };
            // A complete response can precede a fatal TLS record in the
            // same read. Reject that transport before it can evict a peer.
            if use_pool
                && (result.is_ok()
                    || result
                        .as_ref()
                        .is_err_and(|error| error.is_content_decoding()))
                && client.is_reusable_with(ClientTransport::idle)
            {
                self.pool.return_idle_at(
                    key,
                    client.into_connection(),
                    Instant::now(),
                    POOL_IDLE_TIMEOUT,
                    MAX_IDLE_CONNECTIONS,
                );
            }
            return result;
        }
    }
}

fn default_tls_config() -> ClientConfig {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let root_store = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.into(),
    };
    let mut config = ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

async fn connect_transport(
    key: &PoolKey,
    proxy: Option<&ProxyConfig>,
    proxy_authorization: Option<&http::HeaderValue>,
    tls_config: &ClientConfig,
    read_timeout: &Option<Duration>,
    write_timeout: &Option<Duration>,
) -> Result<ClientTransport, HttpError> {
    let host = key.host.as_str();
    let port = key.port;
    let deadline = setup_deadline(read_timeout, write_timeout);
    let (tcp_host, tcp_port) = proxy.map_or((host, port), |p| (p.host.as_str(), p.port));
    let mut stream = BufferedTcpStream::new(connect_tcp(tcp_host, tcp_port, &deadline).await?);

    match proxy.map(|p| p.kind) {
        Some(ProxyKind::Http) if key.is_tls => {
            let read_ahead =
                establish_http_tunnel(&mut stream, host, port, proxy_authorization, &deadline)
                    .await?;
            stream.push_read_ahead(&read_ahead);
        }
        Some(ProxyKind::Socks5) => {
            establish_socks5_tunnel(&mut stream, host, port, &deadline).await?
        }
        _ => {}
    }

    if key.is_tls {
        let tls = TlsClient::new_with_timeout(stream, tls_config.clone(), host, &deadline)
            .await
            .map_err(|error| match error {
                TlsError::Io(e) if e.kind() == io::ErrorKind::TimedOut => HttpError::Timeout,
                other => HttpError::Tls(other),
            })?;
        if tls
            .alpn_protocol()
            .is_some_and(|protocol| protocol != b"http/1.1")
        {
            return Err(HttpError::LocalPolicy(
                "TLS negotiated an application protocol other than HTTP/1.1".into(),
            ));
        }
        Ok(ClientTransport::Tls(Box::new(tls)))
    } else {
        Ok(ClientTransport::Tcp(stream))
    }
}

fn setup_deadline(
    read_timeout: &Option<Duration>,
    write_timeout: &Option<Duration>,
) -> Option<IOTimeout> {
    match (read_timeout, write_timeout) {
        (Some(read), Some(write)) => Some((*read).min(*write)),
        (Some(read), None) => Some(*read),
        (None, Some(write)) => Some(*write),
        (None, None) => None,
    }
    .map(IOTimeout::monotonic)
}

fn resolve_socket_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, HttpError> {
    let addrs = (host.trim_start_matches('[').trim_end_matches(']'), port)
        .to_socket_addrs()
        .map_err(|e| HttpError::Parse(format!("failed to resolve {host}:{port}: {e}")))?
        .collect::<Vec<_>>();

    if addrs.is_empty() {
        return Err(HttpError::Parse(format!(
            "no addresses found for {host}:{port}"
        )));
    }

    Ok(addrs)
}

async fn connect_tcp(
    host: &str,
    port: u16,
    deadline: &Option<IOTimeout>,
) -> Result<TcpStream, HttpError> {
    let addrs = resolve_socket_addrs(host, port)?;
    let mut last_err = None;

    for addr in addrs {
        if deadline.is_some_and(|t| t.remaining_duration().is_zero()) {
            return Err(HttpError::Timeout);
        }
        match TcpStream::connect_with_timeout(addr, deadline).await {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some((addr, err)),
        }
    }

    let (addr, err) = last_err.expect("resolved address list was non-empty");
    Err(map_timeout_error(io::Error::new(
        err.kind(),
        format!("failed to connect to {host}:{port} via {addr}: {err}"),
    )))
}

async fn establish_http_tunnel<S: AsyncRead + AsyncWrite>(
    stream: &mut S,
    host: &str,
    port: u16,
    proxy_authorization: Option<&http::HeaderValue>,
    timeout: &Option<IOTimeout>,
) -> Result<Vec<u8>, HttpError> {
    let authority = format_authority(host, port);
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n"
    )
    .into_bytes();
    if let Some(value) = proxy_authorization {
        request.extend_from_slice(b"Proxy-Authorization: ");
        request.extend_from_slice(value.as_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    stream
        .write_all_with_timeout(&request, timeout)
        .await
        .map_err(map_timeout_error)?;
    stream
        .flush_with_timeout(timeout)
        .await
        .map_err(map_timeout_error)?;

    // This parser deliberately stops at every CONNECT response header. The
    // transport is handed off on success and dropped on failure, so no body is
    // accumulated and the ordinary response-body ceiling is inapplicable.
    let mut parser = ResponseParser::new();
    // Parse ordinary chunks, returning any bytes beyond the successful CONNECT
    // header so the transport wrapper can replay them to the TLS/tunnel
    // protocol. This preserves the exact handoff boundary without paying one
    // awaited read per header byte.
    let mut read_buf = [0u8; 4096];
    let mut informational_responses = 0usize;
    loop {
        let n = stream
            .read_with_timeout(&mut read_buf, timeout)
            .await
            .map_err(map_timeout_error)?;
        if n == 0 {
            return Err(HttpError::UnexpectedEof);
        }
        let mut offset = 0usize;
        while offset < n {
            let (consumed, complete) = parser.feed_connect_tunnel_response(&read_buf[offset..n])?;
            offset += consumed;
            if !complete {
                if offset != n {
                    return Err(HttpError::Parse(
                        "incomplete proxy response parser left unconsumed socket bytes".into(),
                    ));
                }
                break;
            }

            let response = parser.take_response()?;
            if response.status() == http::StatusCode::SWITCHING_PROTOCOLS {
                return Err(HttpError::Parse(
                    "proxy CONNECT returned unsupported 101 Switching Protocols".into(),
                ));
            }
            if response.status().is_informational() {
                informational_responses += 1;
                if informational_responses > MAX_INFORMATIONAL_RESPONSES {
                    return Err(HttpError::Parse(format!(
                        "proxy CONNECT returned more than {MAX_INFORMATIONAL_RESPONSES} informational responses"
                    )));
                }
                parser = ResponseParser::new();
                continue;
            }
            if !response.status().is_success() {
                return Err(HttpError::Parse(format!(
                    "proxy CONNECT failed with status {}",
                    response.status()
                )));
            }
            return Ok(read_buf[offset..n].to_vec());
        }
    }
}

async fn establish_socks5_tunnel<S: AsyncRead + AsyncWrite>(
    stream: &mut S,
    host: &str,
    port: u16,
    timeout: &Option<IOTimeout>,
) -> Result<(), HttpError> {
    stream
        .write_all_with_timeout(&[0x05, 0x01, 0x00], timeout)
        .await
        .map_err(map_timeout_error)?;
    stream
        .flush_with_timeout(timeout)
        .await
        .map_err(map_timeout_error)?;

    let mut greeting = [0u8; 2];
    stream
        .read_exact_with_timeout(&mut greeting, timeout)
        .await
        .map_err(map_timeout_error)?;
    if greeting != [0x05, 0x00] {
        return Err(HttpError::Parse(
            "SOCKS5 proxy rejected no-auth handshake".into(),
        ));
    }

    let mut request = vec![0x05, 0x01, 0x00];
    if let Ok(ip) = IpAddr::from_str(host) {
        match ip {
            IpAddr::V4(ip) => {
                request.push(0x01);
                request.extend_from_slice(&ip.octets());
            }
            IpAddr::V6(ip) => {
                request.push(0x04);
                request.extend_from_slice(&ip.octets());
            }
        }
    } else {
        let host_bytes = host.as_bytes();
        if host_bytes.len() > u8::MAX as usize {
            return Err(HttpError::Parse("SOCKS5 host name is too long".into()));
        }
        request.push(0x03);
        request.push(host_bytes.len() as u8);
        request.extend_from_slice(host_bytes);
    }
    request.extend_from_slice(&port.to_be_bytes());

    stream
        .write_all_with_timeout(&request, timeout)
        .await
        .map_err(map_timeout_error)?;
    stream
        .flush_with_timeout(timeout)
        .await
        .map_err(map_timeout_error)?;

    let mut reply_head = [0u8; 4];
    stream
        .read_exact_with_timeout(&mut reply_head, timeout)
        .await
        .map_err(map_timeout_error)?;
    if reply_head[0] != 0x05 {
        return Err(HttpError::Parse(
            "invalid SOCKS5 proxy response version".into(),
        ));
    }
    if reply_head[1] != 0x00 {
        return Err(HttpError::Parse(format!(
            "SOCKS5 proxy connect failed with code 0x{:02x}",
            reply_head[1]
        )));
    }

    let addr_len = match reply_head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact_with_timeout(&mut len, timeout)
                .await
                .map_err(map_timeout_error)?;
            len[0] as usize
        }
        _ => return Err(HttpError::Parse("invalid SOCKS5 address type".into())),
    };

    let mut discard = vec![0u8; addr_len + 2];
    stream
        .read_exact_with_timeout(&mut discard, timeout)
        .await
        .map_err(map_timeout_error)?;
    Ok(())
}

fn format_authority(host: &str, port: u16) -> String {
    match IpAddr::from_str(host) {
        Ok(IpAddr::V6(_)) => format!("[{host}]:{port}"),
        _ => format!("{host}:{port}"),
    }
}

fn map_timeout_error(error: std::io::Error) -> HttpError {
    if error.kind() == std::io::ErrorKind::TimedOut {
        HttpError::Timeout
    } else {
        HttpError::Io(error)
    }
}

fn prepare_request_for_transport(
    mut request: http::Request<Vec<u8>>,
    proxy: Option<&ProxyConfig>,
    is_tls: bool,
) -> Result<http::Request<Vec<u8>>, HttpError> {
    let forward_proxy = matches!(proxy.map(|proxy| proxy.kind), Some(ProxyKind::Http)) && !is_tls;
    if !forward_proxy {
        request
            .headers_mut()
            .remove(http::header::PROXY_AUTHORIZATION);
    }
    if request.method() == http::Method::CONNECT {
        let (host, port) = host_and_port(request.uri(), if is_tls { 443 } else { 80 })?;
        let authority = format_authority(host, port)
            .parse::<http::uri::Authority>()
            .map_err(|e| HttpError::Parse(format!("invalid CONNECT destination: {e}")))?;
        *request.uri_mut() = authority.into();
    } else if !forward_proxy {
        let path = request
            .uri()
            .path_and_query()
            .map(|value| value.as_str())
            .unwrap_or("/");
        *request.uri_mut() = path
            .parse()
            .map_err(|e| HttpError::Parse(format!("invalid request path: {e}")))?;
    }
    Ok(request)
}

fn parse_set_cookie(
    raw: &str,
    response_host: &str,
    default_path: &str,
    secure_origin: bool,
) -> Option<StoredCookie> {
    let mut segments = raw.split(';').map(str::trim);
    let (name, value) = segments.next()?.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }

    let mut domain_attr = None;
    let mut path = default_path;
    let mut secure = false;
    let mut expires = None;
    let mut max_age = None;
    for attr in segments {
        let (key, value) = attr.split_once('=').unwrap_or((attr, ""));
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "domain" if !value.is_empty() => domain_attr = Some(value),
            "path" => {
                path = if value.starts_with('/') {
                    value
                } else {
                    default_path
                }
            }
            "secure" if !secure_origin => return None,
            "secure" => secure = true,
            "expires" => {
                if let Some(date) = cookie_date::parse(value) {
                    expires = Some(date);
                }
            }
            "max-age" => {
                if let Some(age) = parse_cookie_max_age(value) {
                    max_age = Some(age);
                }
            }
            _ => {}
        }
    }

    let mut domain = response_host.to_ascii_lowercase();
    let mut host_only = true;
    if let Some(attribute) = domain_attr {
        let candidate = attribute
            .strip_prefix('.')
            .unwrap_or(attribute)
            .to_ascii_lowercase();
        if candidate.is_empty() || !domain_matches(&domain, &candidate) {
            return None;
        }
        let suffix_name = candidate.trim_end_matches('.');
        if psl::suffix_str(suffix_name) == Some(suffix_name) {
            if domain != candidate {
                return None;
            }
        } else {
            domain = candidate;
            host_only = false;
        }
    }

    let expiry = match (max_age, expires) {
        (Some(lifetime), _) => CookieExpiry::Relative {
            received: Instant::now(),
            lifetime,
        },
        (None, Some(date)) => CookieExpiry::Absolute(date),
        (None, None) => CookieExpiry::Session,
    };
    Some(StoredCookie {
        name: name.to_owned(),
        value: value.trim().to_owned(),
        domain,
        path: path.to_owned(),
        secure,
        host_only,
        expiry,
        last_access: 0,
    })
}

fn parse_cookie_max_age(value: &str) -> Option<Duration> {
    let digits = value.strip_prefix('-').unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds = if value.starts_with('-') {
        0
    } else {
        digits.parse().unwrap_or(u64::MAX)
    };
    Some(Duration::from_secs(seconds))
}

fn default_cookie_path(uri: &http::Uri) -> String {
    let path = uri.path();
    if !path.starts_with('/') || path == "/" {
        return "/".into();
    }
    match path.rfind('/') {
        Some(0) | None => "/".into(),
        Some(index) => path[..index].to_string(),
    }
}

fn domain_matches(host: &str, domain: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let domain = domain.to_ascii_lowercase();
    host == domain
        || (host
            .strip_suffix(&domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
            && !host.starts_with('[')
            && host.parse::<IpAddr>().is_err())
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if !request_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/') || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
}

/// Build a request for the current redirect hop.
///
/// Updates Host for the target URI and drops representation and framing headers
/// when the redirect changes the request to a bodyless GET.
fn build_redirect_request(
    method: &http::Method,
    uri: &http::Uri,
    original_headers: &http::HeaderMap,
    body: &[u8],
    strip_body_headers: bool,
) -> Result<http::Request<Vec<u8>>, HttpError> {
    let mut builder = http::Request::builder()
        .method(method.clone())
        .uri(uri.clone());

    for (name, value) in original_headers {
        if name == http::header::HOST {
            continue;
        }
        if strip_body_headers
            && (matches!(name.as_str(), "content-digest" | "digest" | "repr-digest")
                || matches!(
                    name,
                    &http::header::CONTENT_LENGTH
                        | &http::header::TRANSFER_ENCODING
                        | &http::header::TRAILER
                        | &http::header::CONTENT_ENCODING
                        | &http::header::CONTENT_LANGUAGE
                        | &http::header::CONTENT_LOCATION
                        | &http::header::CONTENT_RANGE
                        | &http::header::CONTENT_TYPE
                        | &http::header::LAST_MODIFIED
                        | &http::header::EXPECT
                ))
        {
            continue;
        }
        builder = builder.header(name, value);
    }

    if let Some(authority) = uri.authority() {
        builder = builder.header(http::header::HOST, authority.as_str());
    }

    builder
        .body(body.to_vec())
        .map_err(|e| HttpError::Parse(format!("build request: {e}")))
}

/// Resolve a redirect `Location` URI against the current request URI.
///
/// Handles absolute URIs, protocol-relative URIs, absolute paths, and
/// relative paths.
fn resolve_redirect_uri(base: &http::Uri, location: &str) -> Result<http::Uri, HttpError> {
    let base_text = if base.scheme().is_none() {
        format!("http://{base}")
    } else {
        base.to_string()
    };
    let base = fluent_uri::Uri::parse(base_text.as_str())
        .map_err(|e| HttpError::Parse(format!("invalid redirect base: {e}")))?;
    let reference = fluent_uri::UriRef::parse(location)
        .map_err(|e| HttpError::Parse(format!("invalid Location: {e}")))?;
    let resolved = reference
        .resolve_against(&base)
        .map_err(|e| HttpError::Parse(format!("invalid redirect URI: {e}")))?;
    let scheme = resolved.scheme().as_str();
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || resolved.authority().is_none()
    {
        return Err(HttpError::Parse(
            "redirect requires an HTTP or HTTPS authority".into(),
        ));
    }
    resolved
        .strip_fragment()
        .as_str()
        .parse()
        .map_err(|e| HttpError::Parse(format!("invalid redirect URI: {e}")))
}

/// Canonical destination shared by redirect origin checks and idle connection lookup.
fn pool_key_for_uri(uri: &http::Uri, proxy: Option<&ProxyConfig>) -> Result<PoolKey, HttpError> {
    let is_tls = match uri.scheme_str() {
        None | Some("http") => false,
        Some("https") => true,
        Some(scheme) => {
            return Err(HttpError::Parse(format!(
                "unsupported HTTP URI scheme: {scheme}"
            )))
        }
    };
    let (host, port) = host_and_port(uri, if is_tls { 443 } else { 80 })?;
    Ok(PoolKey {
        host: host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase(),
        port,
        is_tls,
        proxy: proxy.map(ProxyConfig::pool_key),
    })
}

fn host_and_port(uri: &http::Uri, default_port: u16) -> Result<(&str, u16), HttpError> {
    let authority = uri
        .authority()
        .ok_or_else(|| HttpError::Parse("missing host in URI".into()))?;
    if authority.as_str().contains('@') {
        return Err(HttpError::Parse(
            "userinfo is not supported in HTTP client URIs".into(),
        ));
    }
    let host = authority.host();
    if host.is_empty() {
        return Err(HttpError::Parse("missing host in URI".into()));
    }
    let port = match &authority.as_str()[host.len()..] {
        "" | ":" => default_port,
        _ => authority
            .port_u16()
            .ok_or_else(|| HttpError::Parse("invalid port in HTTP URI".into()))?,
    };
    Ok((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_url_emits_authority_form_on_each_transport_route() {
        let http_proxy = ProxyConfig::parse("http://127.0.0.1:8080").unwrap();
        for (url, tls, proxy, authority, keep_auth) in [
            (
                "http://example.test/path",
                false,
                None,
                "example.test:80",
                false,
            ),
            (
                "http://[::1]:8081/path?q=1",
                false,
                Some(&http_proxy),
                "[::1]:8081",
                true,
            ),
            (
                "https://example.test/path",
                true,
                Some(&http_proxy),
                "example.test:443",
                false,
            ),
        ] {
            let req = http::Request::builder()
                .method("CONNECT")
                .uri(url)
                .header(http::header::PROXY_AUTHORIZATION, "test")
                .body(Vec::new())
                .unwrap();
            let req = prepare_request_for_transport(req, proxy, tls).unwrap();
            assert_eq!(
                req.headers()
                    .contains_key(http::header::PROXY_AUTHORIZATION),
                keep_auth
            );
            let wire = crate::h1::encoder::encode_request(&req).unwrap();
            assert!(wire.starts_with(
                format!("CONNECT {authority} HTTP/1.1\r\nhost: {authority}\r\n").as_bytes()
            ));
        }
    }
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::io;
    use std::rc::Rc;

    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
    use starfish_reactor::cooperative_io::io_timeout::IOTimeout;

    #[derive(Default)]
    struct MockState {
        reads: VecDeque<io::Result<Vec<u8>>>,
        written: Vec<u8>,
        flushes: usize,
    }

    #[derive(Clone, Default)]
    struct MockStream {
        state: Rc<RefCell<MockState>>,
    }

    impl MockStream {
        fn with_reads(reads: Vec<io::Result<Vec<u8>>>) -> Self {
            Self {
                state: Rc::new(RefCell::new(MockState {
                    reads: VecDeque::from(reads),
                    written: Vec::new(),
                    flushes: 0,
                })),
            }
        }

        fn written_bytes(&self) -> Vec<u8> {
            self.state.borrow().written.clone()
        }

        fn flush_count(&self) -> usize {
            self.state.borrow().flushes
        }
    }

    impl AsyncRead for MockStream {
        fn read_with_timeout(
            &mut self,
            buf: &mut [u8],
            _timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<usize>> {
            let state = self.state.clone();

            async move {
                let next = state
                    .borrow_mut()
                    .reads
                    .pop_front()
                    .unwrap_or_else(|| Ok(Vec::new()));
                let mut chunk = next?;
                let n = chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&chunk[..n]);
                if n < chunk.len() {
                    chunk.drain(..n);
                    state.borrow_mut().reads.push_front(Ok(chunk));
                }
                Ok(n)
            }
        }
    }

    impl AsyncWrite for MockStream {
        fn write_with_timeout(
            &mut self,
            buf: &[u8],
            _timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<usize>> {
            let state = self.state.clone();
            let data = buf.to_vec();
            async move {
                state.borrow_mut().written.extend_from_slice(&data);
                Ok(data.len())
            }
        }

        fn flush_with_timeout(
            &mut self,
            _timeout: &Option<IOTimeout>,
        ) -> impl Future<Output = io::Result<()>> {
            let state = self.state.clone();
            async move {
                state.borrow_mut().flushes += 1;
                Ok(())
            }
        }
    }

    #[test]
    fn resolve_absolute_uri() {
        let base: http::Uri = "http://example.com/old".parse().unwrap();
        let result = resolve_redirect_uri(&base, "http://other.com/new").unwrap();
        assert_eq!(result, "http://other.com/new");
    }

    #[test]
    fn resolve_absolute_path() {
        let base: http::Uri = "http://example.com/old/page".parse().unwrap();
        let result = resolve_redirect_uri(&base, "/new/page").unwrap();
        assert_eq!(result, "http://example.com/new/page");
    }

    #[test]
    fn resolve_relative_path() {
        let base: http::Uri = "http://example.com/dir/page".parse().unwrap();
        let result = resolve_redirect_uri(&base, "other").unwrap();
        assert_eq!(result, "http://example.com/dir/other");
    }

    #[test]
    fn resolve_query_only_redirect_preserves_the_resource_path() {
        let base: http::Uri = "https://example.com/api/items?page=1".parse().unwrap();
        let result = resolve_redirect_uri(&base, "?page=2#next").unwrap();
        assert_eq!(result, "https://example.com/api/items?page=2");
        assert_eq!(
            resolve_redirect_uri(&base, "?").unwrap(),
            "https://example.com/api/items?"
        );
        assert_eq!(resolve_redirect_uri(&base, "#section").unwrap(), base);
    }

    #[test]
    fn resolve_protocol_relative() {
        let base: http::Uri = "https://example.com/page".parse().unwrap();
        let result = resolve_redirect_uri(&base, "//other.com/new").unwrap();
        assert_eq!(result, "https://other.com/new");
    }

    #[test]
    fn redirect_resolution_merges_paths_without_rewriting_query_data() {
        let base: http::Uri = "https://example.test/a/b/start?old".parse().unwrap();
        for (location, expected) in [
            (
                "../next/./item?x=../a#part",
                "https://example.test/a/next/item?x=../a",
            ),
            ("/a/b/../../", "https://example.test/"),
            ("../../../leaf/", "https://example.test/leaf/"),
            ("//other.test/a/../b", "https://other.test/b"),
            ("HTTP://other.test/a/../b", "http://other.test/b"),
            ("../a%2Fb//last", "https://example.test/a/a%2Fb//last"),
        ] {
            assert_eq!(
                resolve_redirect_uri(&base, location).unwrap(),
                expected,
                "{location}"
            );
        }
        assert!(resolve_redirect_uri(&base, "ftp://other.test/file").is_err());
    }

    #[test]
    fn same_origin_check() {
        let a: http::Uri = "http://example.com/a".parse().unwrap();
        let b: http::Uri = "http://example.com/b".parse().unwrap();
        let c: http::Uri = "https://example.com/a".parse().unwrap();
        let d: http::Uri = "http://other.com/a".parse().unwrap();

        let key = |uri: &http::Uri| pool_key_for_uri(uri, None).unwrap();
        assert_eq!(key(&a), key(&b));
        assert_eq!(key(&a), key(&"http://EXAMPLE.com:80/next".parse().unwrap()));
        assert_ne!(key(&a), key(&"http://example.com:81/next".parse().unwrap()));
        assert_ne!(key(&a), key(&c));
        assert_ne!(key(&a), key(&d));
        assert_eq!(key(&"https://[::1]:443/x".parse().unwrap()).host, "::1");
    }

    #[test]
    fn http_targets_validate_ports_and_resolve_ipv6_literals() {
        for uri in [
            "ftp://example.test/path",
            "http://example.test:70000/path",
            "http://example.test:abc/path",
        ] {
            assert!(
                pool_key_for_uri(&uri.parse().unwrap(), None).is_err(),
                "{uri}"
            );
        }
        let key = pool_key_for_uri(&"https://[::1]:8443/path".parse().unwrap(), None).unwrap();
        assert_eq!(
            resolve_socket_addrs(&key.host, key.port).unwrap(),
            ["[::1]:8443".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(format_authority(&key.host, key.port), "[::1]:8443");
    }

    #[test]
    fn redirect_body_rewrite_strips_framing_and_representation_headers() {
        let redirected_uri: http::Uri = "https://example.com/result".parse().unwrap();
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::CONTENT_LENGTH, "4".parse().unwrap());
        headers.insert(http::header::TRANSFER_ENCODING, "chunked".parse().unwrap());
        headers.insert(http::header::TRAILER, "x-checksum".parse().unwrap());
        headers.insert(http::header::CONTENT_ENCODING, "gzip".parse().unwrap());
        headers.insert(http::header::CONTENT_LANGUAGE, "en".parse().unwrap());
        headers.insert(http::header::CONTENT_LOCATION, "/source".parse().unwrap());
        headers.insert(http::header::CONTENT_RANGE, "bytes 0-3/8".parse().unwrap());
        headers.insert("content-digest", "sha-256=:YWJjZA==:".parse().unwrap());
        headers.insert("repr-digest", "sha-256=:YWJjZA==:".parse().unwrap());
        headers.insert("digest", "sha-256=YWJjZA==".parse().unwrap());
        headers.insert(
            http::header::LAST_MODIFIED,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        headers.insert(http::header::RANGE, "bytes=4-".parse().unwrap());
        headers.insert(http::header::CONTENT_TYPE, "text/plain".parse().unwrap());
        headers.insert("x-preserved", "yes".parse().unwrap());

        let request =
            build_redirect_request(&http::Method::GET, &redirected_uri, &headers, &[], true)
                .unwrap();

        for name in [
            http::header::CONTENT_LENGTH,
            http::header::TRANSFER_ENCODING,
            http::header::TRAILER,
            http::header::CONTENT_ENCODING,
            http::header::CONTENT_LANGUAGE,
            http::header::CONTENT_LOCATION,
            http::header::CONTENT_RANGE,
            http::header::CONTENT_TYPE,
            http::header::LAST_MODIFIED,
        ] {
            assert!(!request.headers().contains_key(name));
        }
        for name in ["content-digest", "digest", "repr-digest"] {
            assert!(!request.headers().contains_key(name));
        }
        assert_eq!(request.headers()[http::header::RANGE], "bytes=4-");
        assert_eq!(request.headers()["x-preserved"], "yes");
        assert!(request.body().is_empty());
    }

    #[test]
    fn default_client_settings() {
        let client = HttpClient::new();
        assert_eq!(client.max_redirects, DEFAULT_MAX_REDIRECTS);
        assert!(client.read_timeout.is_none());
        assert!(client.write_timeout.is_none());
        assert!(client.proxy.is_none());
        assert_eq!(
            client.max_raw_response_body_size,
            crate::DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE
        );
        assert_eq!(client.max_decoded_body_size, DEFAULT_MAX_DECODED_BODY_SIZE);
    }

    #[test]
    fn expired_setup_deadline_stops_before_tcp_connect() {
        let deadline = setup_deadline(&Some(Duration::MAX), &Some(Duration::ZERO));
        assert!(matches!(
            deadline,
            Some(IOTimeout::Monotonic {
                duration: Duration::ZERO,
                ..
            })
        ));
        for timeout in [
            deadline,
            Some(IOTimeout::at_time(std::time::SystemTime::UNIX_EPOCH)),
        ] {
            let result = connect_tcp("127.0.0.1", 443, &timeout).unwrap_result();
            assert!(matches!(result, Err(HttpError::Timeout)));
        }
    }

    #[test]
    fn client_set_timeouts() {
        let mut client = HttpClient::new();
        client.set_read_timeout(Some(Duration::from_secs(30)));
        client.set_write_timeout(Some(Duration::from_secs(10)));
        client.set_max_redirects(5);
        client.set_max_raw_response_body_size(2048);
        client.set_max_decoded_body_size(1024);
        assert_eq!(client.read_timeout, Some(Duration::from_secs(30)));
        assert_eq!(client.write_timeout, Some(Duration::from_secs(10)));
        assert_eq!(client.max_redirects, 5);
        assert_eq!(client.max_raw_response_body_size, 2048);
        assert_eq!(client.max_decoded_body_size, 1024);
    }

    #[test]
    fn proxy_config_parses_supported_schemes() {
        let http_proxy = ProxyConfig::parse("http://127.0.0.1:8080").unwrap();
        assert_eq!(http_proxy.kind, ProxyKind::Http);
        assert_eq!(http_proxy.host, "127.0.0.1");
        assert_eq!(http_proxy.port, 8080);

        let socks_proxy = ProxyConfig::parse("socks5://localhost:1080").unwrap();
        assert_eq!(socks_proxy.kind, ProxyKind::Socks5);
        assert_eq!(socks_proxy.host, "localhost");
        assert_eq!(socks_proxy.port, 1080);
    }

    #[test]
    fn proxy_uri_rejects_invalid_ports_and_unsupported_userinfo() {
        for uri in [
            "http://localhost:65536",
            "socks5://localhost:invalid",
            "http://user@localhost:8080",
        ] {
            assert!(ProxyConfig::parse(uri).is_err(), "{uri}");
        }
        let proxy = ProxyConfig::parse("http://[::1]:3128").unwrap();
        assert_eq!(proxy.port, 3128);
    }

    #[test]
    fn only_plain_http_forward_proxy_receives_proxy_authorization_in_the_request() {
        let http_proxy = ProxyConfig::parse("http://localhost:8080").unwrap();
        let socks_proxy = ProxyConfig::parse("socks5://localhost:1080").unwrap();
        for (proxy, tls, expected) in [
            (None, false, false),
            (None, true, false),
            (Some(&socks_proxy), false, false),
            (Some(&socks_proxy), true, false),
            (Some(&http_proxy), false, true),
            (Some(&http_proxy), true, false),
        ] {
            let uri = if tls {
                "https://example.test/"
            } else {
                "http://example.test/"
            };
            let request = http::Request::get(uri)
                .header(http::header::PROXY_AUTHORIZATION, "Bearer proxy")
                .header(http::header::AUTHORIZATION, "Bearer origin")
                .body(Vec::new())
                .unwrap();
            let request = prepare_request_for_transport(request, proxy, tls).unwrap();
            assert_eq!(
                request
                    .headers()
                    .contains_key(http::header::PROXY_AUTHORIZATION),
                expected
            );
            assert_eq!(
                request.headers()[http::header::AUTHORIZATION],
                "Bearer origin"
            );
        }
    }

    #[test]
    fn prepare_request_uses_origin_form_without_plain_http_proxy() {
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://example.com/a/b?c=1")
            .body(Vec::new())
            .unwrap();

        let request = prepare_request_for_transport(request, None, true).unwrap();
        assert_eq!(request.uri(), &"/a/b?c=1");
    }

    #[test]
    fn prepare_request_preserves_absolute_form_for_http_proxy() {
        let request = http::Request::builder()
            .method(http::Method::GET)
            .uri("http://example.com/a/b?c=1")
            .body(Vec::new())
            .unwrap();

        let proxy = ProxyConfig::parse("http://127.0.0.1:8080").unwrap();
        let request = prepare_request_for_transport(request, Some(&proxy), false).unwrap();
        assert_eq!(request.uri(), &"http://example.com/a/b?c=1");
    }

    #[test]
    fn cookie_jar_applies_matching_cookie_only() {
        let mut jar = CookieJar::default();
        let response_uri: http::Uri = "https://example.com/app/index".parse().unwrap();
        let mut headers = http::HeaderMap::new();
        headers.append(
            http::header::SET_COOKIE,
            http::HeaderValue::from_static("session=abc; Path=/app; Secure"),
        );
        headers.append(
            http::header::SET_COOKIE,
            http::HeaderValue::from_static("theme=dark; Path=/other"),
        );

        jar.store(&response_uri, &headers);

        let mut request_headers = http::HeaderMap::new();
        let request_uri: http::Uri = "https://example.com/app/dashboard".parse().unwrap();
        jar.apply(&request_uri, &mut request_headers);

        assert_eq!(
            request_headers
                .get(http::header::COOKIE)
                .and_then(|value| value.to_str().ok()),
            Some("session=abc")
        );
    }

    fn store_cookie(jar: &mut CookieJar, uri: &http::Uri, value: &str) {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::SET_COOKIE,
            http::HeaderValue::from_str(value).unwrap(),
        );
        jar.store(uri, &headers);
    }

    fn cookie_header(jar: &mut CookieJar, uri: &http::Uri) -> Option<String> {
        let mut headers = http::HeaderMap::new();
        jar.apply(uri, &mut headers);
        headers
            .get(http::header::COOKIE)
            .map(|value| value.to_str().unwrap().to_owned())
    }

    fn https_pool_fixture() -> (HttpClient, rustls::ServerConfig) {
        let mut client = HttpClient::new();
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        client.set_tls_config(
            ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
            )
            .unwrap();
        config.send_tls13_tickets = 0;
        let timeout = Duration::from_secs(5);
        client.set_read_timeout(Some(timeout));
        client.set_write_timeout(Some(timeout));
        (client, config)
    }

    // Keep the application data and damaged record in exactly one read.
    pub(super) struct TlsPeer {
        conn: rustls::Connection,
        message: Option<&'static [u8]>,
    }

    impl AsyncWrite for TlsPeer {
        async fn write_with_timeout(
            &mut self,
            mut buf: &[u8],
            _: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            let n = self.conn.read_tls(&mut buf)?;
            self.conn.process_new_packets().map_err(io::Error::other)?;
            Ok(n)
        }
    }

    impl AsyncRead for TlsPeer {
        async fn read_with_timeout(
            &mut self,
            mut buf: &mut [u8],
            _: &Option<IOTimeout>,
        ) -> io::Result<usize> {
            if self.conn.wants_write() {
                return self.conn.write_tls(&mut buf);
            }
            let message = self
                .message
                .take()
                .expect("transport read after fatal record");
            let mut wire = Vec::new();
            for data in [message, b"bad"] {
                std::io::Write::write_all(&mut self.conn.writer(), data)?;
                while self.conn.wants_write() {
                    self.conn.write_tls(&mut wire)?;
                }
            }
            *wire.last_mut().unwrap() ^= 1;
            buf[..wire.len()].copy_from_slice(&wire);
            Ok(wire.len())
        }
    }

    #[test]
    fn direct_reuse_check_rejects_saved_tls_failure_on_a_quiet_transport() {
        let (client, config) = https_pool_fixture();
        let peer = TlsPeer {
            conn: rustls::ServerConnection::new(config.into()).unwrap().into(),
            message: Some(b"HTTP/1.1 204 No Content\r\n\r\n"),
        };
        let tls = TlsClient::new(peer, client.tls_config, "127.0.0.1")
            .unwrap_result()
            .unwrap();
        let mut h1 = H1Client::new(tls);
        let req = http::Request::get("/")
            .header("Host", "127.0.0.1")
            .body(Vec::new())
            .unwrap();
        assert_eq!(h1.send(req).unwrap_result().unwrap().status(), 204);
        assert!(h1.is_reusable(), "HTTP framing alone permits reuse");
        assert!(!h1.is_reusable_with(|tls| {
            assert!(tls.get_ref().message.is_none(), "peer still has input");
            !tls.has_buffered_input()
        }));
        let mut tls = h1.into_connection().into_stream();
        let fatal = tls.read(&mut [0]).unwrap_result().unwrap_err();
        assert!(fatal
            .get_ref()
            .is_some_and(|cause| cause.is::<rustls::Error>()));
    }

    #[test]
    fn https_server_receives_a_complete_request_before_a_fatal_record() {
        use starfish_tls::tls_server::TlsServer;

        let (client, config) = https_pool_fixture();
        let peer = TlsPeer {
            conn: rustls::ClientConnection::new(
                client.tls_config.into(),
                "127.0.0.1".try_into().unwrap(),
            )
            .unwrap()
            .into(),
            message: Some(b"GET /once HTTP/1.1\r\nHost: example.test\r\n\r\n"),
        };
        let tls = TlsServer::new(peer, config).unwrap_result().unwrap();
        let mut server = crate::H1Server::new(tls);
        let request = server.recv_request().unwrap_result().unwrap().unwrap();
        assert_eq!(request.uri(), "/once");
        assert!(matches!(server.recv_request().unwrap_result(),
            Err(HttpError::Io(e)) if e.get_ref().is_some_and(|cause| cause.is::<rustls::Error>())));
        assert!(!server.is_reusable());
        assert!(server.recv_request().unwrap_result().unwrap().is_none());
    }

    #[test]
    fn failed_tls_input_cannot_evict_a_healthy_connection_at_pool_capacity() {
        use starfish_reactor::{cooperative_io::tcp_listener::TcpListener, reactor::Reactor};

        let reactor = Reactor::new();
        let exchange = reactor.spawn_with_result(async {
            let (mut client, config) = https_pool_fixture();
            let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let mut peers = Vec::new();
            let mut keys = Vec::new();
            let deadline = Some(IOTimeout::monotonic(Duration::from_secs(10)));
            for i in 0..MAX_IDLE_CONNECTIONS {
                let tcp = TcpStream::connect_with_timeout(address, &deadline)
                    .await
                    .unwrap();
                peers.push(listener.accept_with_timeout(&deadline).await.unwrap().0);
                let uri = format!("http://idle-{i}.test/").parse().unwrap();
                let key = pool_key_for_uri(&uri, None).unwrap();
                client.pool.put(
                    key.clone(),
                    H1Connection::new(ClientTransport::Tcp(BufferedTcpStream::new(tcp))),
                );
                keys.push(key);
            }
            // Give rustls both records in one read. The open socket has no
            // bytes, so its readiness probe cannot cause rejection.
            let tcp = TcpStream::connect_with_timeout(address, &deadline)
                .await
                .unwrap();
            peers.push(listener.accept_with_timeout(&deadline).await.unwrap().0);
            let mut stream = BufferedTcpStream::new(tcp);
            stream.tls_peer = Some(Box::new(TlsPeer {
                conn: rustls::ServerConnection::new(config.into()).unwrap().into(),
                message: Some(b"HTTP/1.1 204 No Content\r\n\r\n"),
            }));
            let tls = TlsClient::new(stream, client.tls_config.clone(), "127.0.0.1")
                .await
                .unwrap();
            drop(listener);
            let uri: http::Uri = format!("https://{address}/").parse().unwrap();
            let key = pool_key_for_uri(&uri, None).unwrap();
            // Stage one extra checkout. send_single takes it immediately,
            // leaving exactly MAX_IDLE_CONNECTIONS healthy entries at return.
            client.pool.put(
                key.clone(),
                H1Connection::new(ClientTransport::Tls(Box::new(tls))),
            );
            let request = http::Request::get(uri)
                .header("Host", "127.0.0.1")
                .body(Vec::new())
                .unwrap();
            assert_eq!(
                client.send_single(request, &key).await.unwrap().status(),
                204
            );
            assert!(
                client.pool.take(&key).is_none(),
                "failed TLS transport admitted"
            );
            for key in keys {
                assert!(client.pool.take(&key).unwrap().stream.idle());
            }
        });
        reactor.run();
        exchange.unwrap_result();
    }

    #[test]
    fn https_checkout_rejects_a_tls_fragment_even_when_tcp_is_quiet() {
        use starfish_reactor::reactor::Reactor;
        use std::io::{Read, Write};
        use std::sync::Arc;
        let (mut client, config) = https_pool_fixture();
        let timeout = Duration::from_secs(5);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri: http::Uri = format!("https://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let key = pool_key_for_uri(&uri, None).unwrap();
        let serve = move |listener: std::net::TcpListener| {
            let config = config.clone();
            std::thread::spawn(move || {
                // Bound the second accept even if a broken checkout reuses the
                // old socket and never initiates a replacement connection.
                listener.set_nonblocking(true).unwrap();
                let start = Instant::now();
                let tcp = loop {
                    match listener.accept() {
                        Ok((tcp, _)) => break tcp,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(start.elapsed() < timeout);
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                tcp.set_nonblocking(false).unwrap();
                tcp.set_read_timeout(Some(timeout)).unwrap();
                tcp.set_write_timeout(Some(timeout)).unwrap();
                let conn = rustls::ServerConnection::new(Arc::new(config)).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, tcp);
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    tls.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                tls.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
                tls.flush().unwrap();
                (listener, tls.sock)
            })
        };
        let reactor = Reactor::new();
        let exchange = reactor.spawn_with_result(async move {
            let request = || http::Request::get(uri.clone()).body(Vec::new()).unwrap();
            let peer = serve(listener);
            assert_eq!(client.send(request()).await.unwrap().status(), 204);
            let mut idle = client.pool.take(&key).unwrap();
            assert!(idle.stream.idle());

            // Send the prefix only after the HTTP exchange. Drive a separate
            // TLS read until it needs the missing tail, then check both layers.
            let (listener, mut tcp) = peer.join().unwrap();
            tcp.write_all(&[23, 3, 3, 0, 40, 1]).unwrap();
            let ClientTransport::Tls(tls) = idle.stream_mut() else {
                panic!("expected TLS")
            };
            let start = Instant::now();
            while tls.get_ref().idle() {
                assert!(start.elapsed() < timeout);
                starfish_reactor::cooperative_synchronization::delayed_future::cooperative_sleep(
                    Duration::from_millis(1),
                )
                .await;
            }
            // A stalled TLS read cannot release its own peer. Keep the old
            // socket open through checkout, but close it independently if
            // the reactor ever fails to cancel the read.
            let (release, done) = std::sync::mpsc::channel();
            let watchdog = std::thread::spawn(move || {
                let result = done.recv_timeout(timeout * 2);
                drop(tcp);
                result
            });
            let wait = Some(IOTimeout::Duration(Duration::from_millis(500)));
            let error = tls.read_with_timeout(&mut [0], &wait).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(tls.has_buffered_input());
            assert!(tls.get_ref().idle());
            client.pool.put(key, idle);
            let fresh = serve(listener);
            assert_eq!(client.send(request()).await.unwrap().status(), 204);
            fresh.join().unwrap();
            release.send(()).unwrap();
            watchdog.join().unwrap().expect("old TLS peer closed early");
        });
        reactor.run();
        exchange.unwrap_result();
    }

    #[test]
    fn checkout_replaces_closed_or_readable_idle_sockets() {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
        use starfish_reactor::{
            cooperative_io::tcp_listener::TcpListener,
            cooperative_synchronization::delayed_future::cooperative_sleep, reactor::Reactor,
        };

        async fn respond(listener: &mut TcpListener, deadline: &Option<IOTimeout>) -> TcpStream {
            let (mut socket, _) = listener.accept_with_timeout(deadline).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut buf = [0; 512];
                let n = socket.read_with_timeout(&mut buf, deadline).await.unwrap();
                assert!(n != 0 && head.len() < 8192);
                head.extend_from_slice(&buf[..n]);
            }
            socket
                .write_all_with_timeout(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", deadline)
                .await
                .unwrap();
            socket
        }

        for send_idle_response in [false, true] {
            let reactor = Reactor::new();
            let exchange = reactor.spawn_with_result(async move {
                let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}/", listener.local_addr().unwrap());
                let key = pool_key_for_uri(&url.parse().unwrap(), None).unwrap();
                let timeout = Duration::from_secs(5);
                let end = IOTimeout::from_duration(timeout);
                let deadline = Some(end);
                let get = |mut client: HttpClient| {
                    let request = http::Request::get(&url).body(Vec::new()).unwrap();
                    Reactor::with_local(|r| {
                        r.spawn_with_result(async move {
                            assert_eq!(client.send(request).await.unwrap().body(), b"ok");
                            client
                        })
                    })
                };
                let mut client = HttpClient::new();
                client.set_read_timeout(Some(timeout));
                client.set_write_timeout(Some(timeout));
                let first = get(client);
                let mut socket = respond(&mut listener, &deadline).await;
                let mut client = first.await;
                // The response has been consumed and the socket was pooled.
                let mut idle = client.pool.take(&key).unwrap();
                assert!(idle.stream.idle());
                if send_idle_response {
                    socket
                        .write_all_with_timeout(
                            b"HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\n\r\n",
                            &deadline,
                        )
                        .await
                        .unwrap();
                } else {
                    socket.shutdown_write_with_timeout(&deadline).await.unwrap();
                }
                // Wait for the notification, not an arbitrary network delay.
                while idle.stream.idle() {
                    assert!(!end.remaining_duration().is_zero());
                    cooperative_sleep(Duration::from_millis(1)).await;
                }
                client.pool.put(key, idle);
                let second = get(client);
                let _fresh = respond(&mut listener, &deadline).await;
                second.await;
            });
            reactor.run();
            exchange.unwrap_result();
        }
    }

    #[test]
    fn expired_checkout_replaces_only_an_unsent_post() {
        use starfish_reactor::{cooperative_io::tcp_listener::TcpListener, reactor::Reactor};

        #[derive(Clone, Copy, PartialEq)]
        enum Expiry {
            AfterPruning,
            AfterEncoding,
            ReadableAfterEncoding,
            Never,
        }
        for expiry in [
            Expiry::AfterPruning,
            Expiry::AfterEncoding,
            Expiry::ReadableAfterEncoding,
            Expiry::Never,
        ] {
            let reactor = Reactor::new();
            let exchange = reactor.spawn_with_result(async move {
                let timeout = Duration::from_secs(5);
                let end = IOTimeout::monotonic(timeout);
                let deadline = Some(end);
                let mut listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let uri: http::Uri = format!("http://{address}/submit").parse().unwrap();
                let key = pool_key_for_uri(&uri, None).unwrap();
                let mut client = HttpClient::new();
                client.set_read_timeout(Some(timeout));
                client.set_write_timeout(Some(timeout));
                // A synchronous peer can queue bytes from the encoding hook
                // without yielding control between encoding and the probe.
                let injector = (expiry != Expiry::Never)
                    .then(|| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
                let old_address = injector
                    .as_ref()
                    .map_or(address, |l| l.local_addr().unwrap());
                let tcp = TcpStream::connect_with_timeout(old_address, &deadline)
                    .await
                    .unwrap();
                let original = injector.map(|listener| {
                    listener.set_nonblocking(true).unwrap();
                    let peer = loop {
                        match listener.accept() {
                            Ok((peer, _)) => break peer,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                assert!(!end.remaining_duration().is_zero());
                                std::thread::yield_now();
                            }
                            Err(e) => panic!("failed to accept pooled connection: {e}"),
                        }
                    };
                    peer.set_nonblocking(false).unwrap();
                    peer.set_read_timeout(Some(timeout)).unwrap();
                    peer
                });
                let mut conn = H1Connection::new(ClientTransport::Tcp(BufferedTcpStream::new(tcp)));
                conn.idle_timeout = Some(Duration::from_secs(30));
                client.pool.put(key.clone(), conn);
                client
                    .pool
                    .prune_idle(POOL_IDLE_TIMEOUT, MAX_IDLE_CONNECTIONS);
                let mut candidate = client.pool.take(&key).unwrap();
                assert!(candidate.is_reusable() && candidate.stream.idle());
                match expiry {
                    Expiry::AfterPruning => candidate.elapse_peer_idle(Duration::from_secs(30)),
                    Expiry::AfterEncoding => {
                        candidate.after_encode = Some(Box::new(|conn| {
                            assert!(conn.is_reusable());
                            conn.elapse_peer_idle(Duration::from_secs(30));
                        }));
                    }
                    Expiry::ReadableAfterEncoding => {
                        use std::io::Write;
                        let mut peer = original.as_ref().unwrap().try_clone().unwrap();
                        peer.set_write_timeout(Some(timeout)).unwrap();
                        candidate.after_encode = Some(Box::new(move |conn| {
                            assert!(conn.stream.idle());
                            peer.write_all(
                                b"HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\n\r\n",
                            )
                            .unwrap();
                            while conn.stream.idle() {
                                assert!(!end.remaining_duration().is_zero());
                                std::thread::yield_now();
                            }
                        }));
                    }
                    Expiry::Never => {}
                }
                client.pool.put(key.clone(), candidate);
                let request = http::Request::post(uri)
                    .header("host", address.to_string())
                    .body(b"once".to_vec())
                    .unwrap();
                let sending = Reactor::with_local(|r| {
                    r.spawn_with_result(async move { client.send_single(request, &key).await })
                });
                let (mut receiving, _) = listener.accept_with_timeout(&deadline).await.unwrap();
                let mut wire = Vec::new();
                while !wire.ends_with(b"\r\n\r\nonce") {
                    let mut buf = [0; 512];
                    let n = receiving
                        .read_with_timeout(&mut buf, &deadline)
                        .await
                        .unwrap();
                    assert!(n != 0 && wire.len() < 8192);
                    wire.extend_from_slice(&buf[..n]);
                }
                assert!(wire.starts_with(b"POST /submit HTTP/1.1\r\n"));
                if let Some(mut original) = original {
                    use std::io::Read;
                    // Closing with unread input can reset the old socket.
                    match original.read(&mut [0]) {
                        Ok(0) => {}
                        Err(e)
                            if expiry == Expiry::ReadableAfterEncoding
                                && e.kind() == io::ErrorKind::ConnectionReset => {}
                        other => {
                            panic!("unexpected data or error on discarded connection: {other:?}")
                        }
                    }
                    receiving
                        .write_all_with_timeout(b"HTTP/1.1 204 No Content\r\n\r\n", &deadline)
                        .await
                        .unwrap();
                    assert_eq!(sending.await.unwrap().status(), 204);
                } else {
                    // The original peer consumed the POST. EOF must propagate
                    // directly, even though another connection could be opened.
                    drop(receiving);
                    assert!(matches!(sending.await, Err(HttpError::UnexpectedEof)));
                }
            });
            reactor.run();
            exchange.unwrap_result();
        }
    }

    #[test]
    fn cookie_limits_evict_least_recently_used_after_expiration_and_replacement() {
        let uri: http::Uri = "https://example.com/".parse().unwrap();
        let mut jar = CookieJar::default();
        for i in 0..50 {
            store_cookie(&mut jar, &uri, &format!("k{i}=test"));
        }
        store_cookie(&mut jar, &uri, "k1=replaced");
        assert_eq!(jar.cookies.len(), 50);
        assert_eq!(jar.cookies[1].value, "replaced");
        store_cookie(&mut jar, &uri, "k2=gone; Max-Age=0");
        store_cookie(&mut jar, &uri, "a=b");
        assert_eq!(jar.cookies[0].name, "k0");
        store_cookie(&mut jar, &uri, "b=c");
        assert_eq!(jar.cookies.len(), 50);
        assert_eq!(jar.cookies[0].name, "k1");

        // Fill distinct domains without re-running 3000 header parses.
        let template = jar.cookies[0].clone();
        jar.cookies = (0..3000)
            .map(|i| StoredCookie {
                domain: format!("d{i}.test"),
                ..template.clone()
            })
            .collect();
        store_cookie(&mut jar, &uri, "new=value");
        assert_eq!(jar.cookies.len(), 3000);
        assert_eq!(jar.cookies[0].domain, "d1.test");
        assert_eq!(jar.cookies.last().unwrap().name, "new");
    }

    #[test]
    fn sending_and_replacing_cookies_refresh_access_at_both_limits() {
        let root = "https://example.com/".parse().unwrap();
        let use_path = "https://example.com/use".parse().unwrap();
        for limit in [MAX_COOKIES_PER_DOMAIN, MAX_COOKIES] {
            let mut jar = CookieJar::default();
            store_cookie(&mut jar, &root, "sent=a; Path=/use");
            store_cookie(&mut jar, &root, "updated=b; Path=/other");
            store_cookie(&mut jar, &root, "idle=c; Path=/other");
            store_cookie(&mut jar, &root, "filler=d; Path=/other");
            for i in 4..limit {
                let mut entry = jar.cookies[3].clone();
                entry.name = format!("filler{i}");
                if limit == MAX_COOKIES {
                    entry.domain = format!("d{i}.test");
                }
                jar.cookies.push(entry);
            }
            assert_eq!(
                cookie_header(&mut jar, &use_path).as_deref(),
                Some("sent=a")
            );
            store_cookie(&mut jar, &root, "updated=fresh; Path=/other");
            store_cookie(&mut jar, &root, "new=e");
            assert_eq!(jar.cookies.len(), limit);
            assert_eq!(jar.cookies[0].name, "sent");
            assert_eq!(jar.cookies[1].value, "fresh");
            assert!(!jar.cookies.iter().any(|cookie| cookie.name == "idle"));
            assert_eq!(jar.cookies.last().unwrap().name, "new");
        }
    }

    #[test]
    fn plaintext_cannot_displace_secure_cookies_at_either_limit() {
        let https = "https://example.com/".parse().unwrap();
        let http = "http://example.com/".parse().unwrap();
        for limit in [MAX_COOKIES_PER_DOMAIN, MAX_COOKIES] {
            let mut jar = CookieJar::default();
            store_cookie(&mut jar, &https, "session=protected; Secure");
            let protected = jar.cookies[0].clone();
            for i in 1..limit {
                let mut cookie = protected.clone();
                cookie.name = format!("k{i}");
                if limit == MAX_COOKIES {
                    cookie.domain = format!("d{i}.test");
                }
                jar.cookies.push(cookie);
            }

            // No eligible victim. Refuse the new cookie and preserve the
            // existing check against a later conflicting plaintext update.
            store_cookie(&mut jar, &http, "new=value");
            store_cookie(&mut jar, &http, "session=replaced");
            assert_eq!(jar.cookies.len(), limit);
            assert_eq!(jar.cookies[0], protected);
            assert!(cookie_header(&mut jar, &http).is_none());

            // Skip the protected entry and evict the oldest eligible one.
            jar.cookies[1].secure = false;
            jar.cookies[2].secure = false;
            store_cookie(&mut jar, &http, "new=value");
            assert_eq!(jar.cookies.len(), limit);
            assert_eq!(jar.cookies[0], protected);
            assert_eq!(jar.cookies[1].name, "k2");
            assert_eq!(jar.cookies.last().unwrap().name, "new");
        }
    }

    #[test]
    fn cookie_deletion_checks_wire_and_secure_policy_but_needs_no_storage() {
        let https = "https://example.com/app/item".parse().unwrap();
        let http = "http://example.com/app/item".parse().unwrap();
        let mut jar = CookieJar::default();
        store_cookie(&mut jar, &https, "id=original; Secure");

        // The field fits exactly, but retaining its value with the implicit
        // domain and default path would exceed the stored-cookie limit.
        let value = "x".repeat(MAX_COOKIE_BYTES - "id=; Max-Age=0".len());
        let deletion = format!("id={value}; Max-Age=0");
        assert_eq!(deletion.len(), MAX_COOKIE_BYTES);
        assert!("id=example.com/app".len() + value.len() > MAX_COOKIE_BYTES);
        store_cookie(&mut jar, &https, &format!("id={value}x; Max-Age=0"));
        store_cookie(&mut jar, &http, &deletion);
        store_cookie(&mut jar, &https, &format!("id={value}"));
        assert_eq!(
            cookie_header(&mut jar, &https).as_deref(),
            Some("id=original")
        );
        store_cookie(&mut jar, &https, &deletion);
        assert_eq!(cookie_header(&mut jar, &https), None);
    }

    #[test]
    fn cookie_size_limits_keep_complete_pairs_and_prefer_longer_paths() {
        let uri: http::Uri = "https://example.com/app/item".parse().unwrap();
        let mut jar = CookieJar::default();
        let value = "x".repeat(4096 - "a=example.com/".len());
        store_cookie(&mut jar, &uri, &format!("a={value}z"));
        assert!(jar.cookies.is_empty()); // default path /app counts too
        let root: http::Uri = "https://example.com/".parse().unwrap();
        store_cookie(&mut jar, &root, &format!("a={value}"));
        assert_eq!(jar.cookies.len(), 1);
        store_cookie(&mut jar, &root, &format!("a={value}z"));
        assert_eq!(jar.cookies[0].value, value);
        store_cookie(
            &mut jar,
            &root,
            &format!("b=x; unused={}", "x".repeat(4096)),
        );
        assert_eq!(jar.cookies.len(), 1);
        store_cookie(&mut jar, &uri, "path=12345; Path=/app");
        assert_eq!(
            cookie_header(&mut jar, &uri).unwrap(),
            format!("path=12345; a={value}")
        );
        store_cookie(&mut jar, &uri, "path=123456; Path=/app");
        let before = jar.cookies[0].last_access;
        assert_eq!(cookie_header(&mut jar, &uri).unwrap(), "path=123456");
        assert_eq!(
            jar.cookies[0].last_access, before,
            "omitted cookie was refreshed"
        );
        let sent = jar.cookies[1].last_access;
        assert!(sent > before);
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::COOKIE,
            http::HeaderValue::from_static("caller=value"),
        );
        jar.apply(&uri, &mut headers);
        assert_eq!(headers[http::header::COOKIE], "caller=value");
        assert_eq!(jar.cookies[1].last_access, sent);
    }

    #[test]
    fn cookie_expiry_and_last_valid_max_age_control_replacement() {
        let uri = "https://example.com/shop/items".parse().unwrap();
        let mut jar = CookieJar::default();
        store_cookie(&mut jar, &uri, "theme=light");
        store_cookie(
            &mut jar,
            &uri,
            "theme=old; Expires=Wed, 09 Jun 2021 10:18:14 GMT",
        );
        assert_eq!(cookie_header(&mut jar, &uri), None);
        store_cookie(
            &mut jar,
            &uri,
            "theme=new; Max-Age=60; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        );
        assert_eq!(cookie_header(&mut jar, &uri).as_deref(), Some("theme=new"));
        store_cookie(&mut jar, &uri, "theme=gone; Max-Age=0; Max-Age=invalid");
        assert_eq!(cookie_header(&mut jar, &uri), None);
    }

    #[test]
    fn updating_a_cookie_keeps_its_creation_order() {
        let uri = "https://example.com/shop/items".parse().unwrap();
        let mut jar = CookieJar::default();
        for value in [
            "theme=light",
            "view=list",
            "theme=dark",
            "sort=date; Path=/shop/items",
        ] {
            store_cookie(&mut jar, &uri, value);
        }
        assert_eq!(
            cookie_header(&mut jar, &uri).as_deref(),
            Some("sort=date; theme=dark; view=list")
        );
        store_cookie(&mut jar, &uri, "theme=; Max-Age=0");
        store_cookie(&mut jar, &uri, "theme = blue ");
        assert_eq!(
            cookie_header(&mut jar, &uri).as_deref(),
            Some("sort=date; view=list; theme=blue")
        );
    }

    #[test]
    fn domain_cookies_respect_ip_literals_and_public_suffixes() {
        assert!(domain_matches("docs.example.org", "example.org"));
        assert!(domain_matches("127.0.0.1", "127.0.0.1"));
        assert!(!domain_matches("127.0.0.1", "0.0.1"));
        assert!(parse_set_cookie("lang=pl; Domain=co.uk", "example.co.uk", "/", true).is_none());
        let mut jar = CookieJar::default();
        let local = "https://co.uk/".parse().unwrap();
        store_cookie(&mut jar, &local, "lang=pl; Domain=co.uk");
        assert_eq!(cookie_header(&mut jar, &local).as_deref(), Some("lang=pl"));
        assert_eq!(
            cookie_header(&mut jar, &"https://example.co.uk/".parse().unwrap()),
            None
        );
    }

    #[test]
    fn secure_cookie_updates_require_a_secure_origin_for_overlapping_paths() {
        let https = "https://shop.example.com/app/item".parse().unwrap();
        let http = "http://shop.example.com/app/item".parse().unwrap();
        let mut jar = CookieJar::default();
        store_cookie(&mut jar, &https, "theme=dark; Secure; Path=/app");
        store_cookie(&mut jar, &http, "theme=; Max-Age=0; Path=/app");
        store_cookie(
            &mut jar,
            &http,
            "theme=compact; Path=/app/item; Domain=example.com",
        );
        assert_eq!(
            cookie_header(&mut jar, &https).as_deref(),
            Some("theme=dark")
        );
        store_cookie(&mut jar, &http, "theme=general; Path=/");
        assert_eq!(
            cookie_header(&mut jar, &http).as_deref(),
            Some("theme=general")
        );
        store_cookie(&mut jar, &https, "theme=; Max-Age=0; Path=/app");
        assert_eq!(
            cookie_header(&mut jar, &https).as_deref(),
            Some("theme=general")
        );
    }

    #[test]
    fn cookie_max_age_handles_large_intervals_and_expires_at_the_boundary() {
        let uri = "https://example.com/".parse().unwrap();
        let mut jar = CookieJar::default();
        store_cookie(&mut jar, &uri, "view=compact; Max-Age=99999999999999999999");
        assert_eq!(
            cookie_header(&mut jar, &uri).as_deref(),
            Some("view=compact")
        );
        let received = Instant::now();
        let lifetime = Duration::from_secs(2);
        let expiry = CookieExpiry::Relative { received, lifetime };
        let utc = time::OffsetDateTime::now_utc();
        assert!(!expiry.expired(received, utc));
        assert!(expiry.expired(received + lifetime, utc));
        store_cookie(&mut jar, &uri, "view=; Max-Age=-99999999999999999999");
        assert_eq!(cookie_header(&mut jar, &uri), None);
    }

    #[test]
    fn cookie_parser_rejects_foreign_domain() {
        let result = parse_set_cookie("session=abc; Domain=other.test", "example.com", "/", false);
        assert!(result.is_none());
    }

    #[test]
    fn http_connect_tunnel_accepts_header_only_success_response() {
        let stream = MockStream::with_reads(vec![
            Ok(b"HTTP/1.1 200 Connection Established\r\n".to_vec()),
            Ok(b"Proxy-Agent: test\r\n\r\n".to_vec()),
        ]);
        let mut stream = stream.clone();

        establish_http_tunnel(&mut stream, "example.test", 443, None, &None)
            .unwrap_result()
            .unwrap();

        assert_eq!(stream.flush_count(), 1);
        let written = String::from_utf8(stream.written_bytes()).unwrap();
        assert_eq!(
            written,
            "CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\nProxy-Connection: Keep-Alive\r\n\r\n"
        );
    }

    #[test]
    fn http_connect_tunnel_consumes_bounded_informational_responses() {
        let mut stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 Connection Established\r\n\r\n".to_vec(),
        )]);

        establish_http_tunnel(&mut stream, "example.test", 443, None, &None)
            .unwrap_result()
            .unwrap();
    }

    #[test]
    fn http_connect_tunnel_ignores_success_framing_and_preserves_tunnel_read_ahead() {
        for header in [
            "Content-Length: 10",
            "Transfer-Encoding: chunked",
            "Content-Length: 10\r\nTransfer-Encoding: gzip",
        ] {
            let wire =
                format!("HTTP/1.1 200 Connection Established\r\n{header}\r\n\r\ntunnel bytes");
            let mut stream = MockStream::with_reads(vec![Ok(wire.into_bytes())]);

            let read_ahead = establish_http_tunnel(&mut stream, "example.test", 443, None, &None)
                .unwrap_result()
                .unwrap();
            assert_eq!(read_ahead, b"tunnel bytes");
        }
    }

    #[test]
    fn http_connect_tunnel_reports_status_without_charging_an_unread_error_body() {
        let mut stream = MockStream::with_reads(vec![Ok(
            b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\nContent-Length: 18446744073709551615\r\n\r\n"
                .to_vec(),
        )]);

        let error = establish_http_tunnel(&mut stream, "example.test", 443, None, &None)
            .unwrap_result()
            .unwrap_err();

        assert!(matches!(
            error,
            HttpError::Parse(message) if message == "proxy CONNECT failed with status 407 Proxy Authentication Required"
        ));
    }
}
