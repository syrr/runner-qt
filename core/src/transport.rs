//! Network transport for the own-daemon hub/companion stack:
//! HTTP JSON RPC to the hub plus WebSocket client/server
//! framing for the relay and direct (LAN/Tailscale) routes.
//! Protocol shapes, limits and state machines live in
//! [`crate::hub`]; this module only moves bytes
//! (`docs/protocol/02-hub-companion.md` §2, §4.1, §5).
//!
//! Wiring (not done here, separate reviewed step):
//! `pub mod transport;` in `lib.rs`, plus in `core/Cargo.toml`:
//!
//! ```toml
//! tungstenite = { version = "0.28", default-features = false, features = ["handshake"] }
//! rustls = { version = "0.23", default-features = false, features = ["ring", "std", "tls12"] }
//! webpki-roots = "0.26"
//! ```
//!
//! Dependency choice / size (measured 2027-01-02, Linux,
//! fat-LTO + strip + opt-3, same profile as the workspace):
//! a serde_json-only stub was 379 KiB; adding tungstenite
//! (handshake only, no `url` feature) + rustls/ring +
//! webpki-roots was 1,975 KiB (+1.60 MiB, almost all of it
//! rustls+ring+webpki; plain tungstenite alone was 528 KiB).
//! Adding ureq 2 on top cost a further +470 KiB (its `url`/
//! idna/ICU tree) while still leaving WebSocket TLS to us,
//! and its proxy support would cover RPC only, not the relay
//! upgrade. So RPC is a deliberately small HTTP/1.1 POST
//! client over the same socket/TLS/proxy layer as the
//! WebSocket upgrade: one TLS stack, one CONNECT-proxy path
//! for both. `rustls-native-certs` measured only ~28 KiB
//! smaller than webpki-roots on Linux and adds an OS-store
//! failure mode, so roots are bundled; revisit if boss wants
//! Windows-store/enterprise roots. `ring` over the rustls
//! default `aws-lc-rs`: smaller and no cmake/nasm in the
//! Windows build.
//!
//! Boundaries / honesty:
//! * Blocking I/O only, one owner thread per connection.
//!   [`WsConnection::recv_timeout`] is the polling primitive
//!   the presence/channel drivers use (ping cadence, send
//!   queues); there is no async runtime and no split
//!   reader/writer handle.
//! * Credentials arrive as `&str` at send time (resolved by
//!   the caller from the secret store; [`crate::hub`] holds
//!   only `CredentialRef`s), are format-checked before use,
//!   never logged, and server-supplied text is passed through
//!   [`crate::hub::redact`] before it reaches an error.
//! * No redirects, no gzip (identity only), no cookies, no
//!   HTTP/2, no system/env proxy discovery: an HTTP CONNECT
//!   proxy is used only when explicitly configured in
//!   [`TransportConfig`] (direct-route dials ignore it).
//!   DNS resolution is the blocking std resolver and is not
//!   covered by the connect deadline.
//! * TLS is rustls + webpki roots, SNI + ALPN `http/1.1`,
//!   TLS 1.2/1.3. Plain `http`/`ws` is refused except for
//!   loopback hub origins and the direct route, mirroring
//!   the origin rule in 02 §2 (direct confidentiality is
//!   Noise's job, §5.2).

use crate::hub::{
    self, Origin, RpcErrorCode, RpcRequest, DIRECT_CHANNEL_PATH, MAX_CONTROL_BYTES,
    MAX_FRAME_BYTES, MAX_RELAY_HOST_FRAME_BYTES, RELAY_CLIENT_SUBPROTOCOL, RELAY_HOST_SUBPROTOCOL,
};
use serde_json::Value;
use std::fmt;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tungstenite::client::client_with_config;
use tungstenite::handshake::server::{
    ErrorResponse, Request as WsServerRequest, Response as WsServerResponse,
};
use tungstenite::protocol::{frame::coding::CloseCode, CloseFrame, WebSocketConfig};
use tungstenite::{ClientRequestBuilder, Message, WebSocket};

/// Cap on an HTTP response head / proxy CONNECT head /
/// WebSocket upgrade request head we are willing to parse.
const MAX_HEAD_BYTES: usize = 32 * 1024;
const MAX_HEADERS: usize = 100;

// ---------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------

/// An explicitly configured HTTP CONNECT proxy. Used for hub
/// RPC and relay upgrades; direct-route dials never use it
/// (a LAN/Tailscale address must be reached directly).
#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    /// Optional Basic credentials for the proxy itself.
    pub username: Option<String>,
    pub password: Option<String>,
}
impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct TransportConfig {
    /// Per-address TCP connect budget (DNS excluded). The
    /// caller's overall deadline still caps the whole dial.
    pub connect_timeout: Duration,
    pub proxy: Option<Proxy>,
    pub user_agent: String,
}
impl Default for TransportConfig {
    fn default() -> Self {
        TransportConfig {
            connect_timeout: Duration::from_secs(10),
            proxy: None,
            user_agent: concat!("runner-qt/", env!("CARGO_PKG_VERSION")).to_string(),
        }
    }
}

// ---------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// Malformed URL, or a scheme we refuse (plain http/ws to
    /// a non-loopback hub). Never contains a credential.
    InvalidUrl(String),
    /// `RpcRequest.auth` and the supplied credential disagree,
    /// or the credential fails the `rhc_…` format check.
    /// Nothing was sent.
    CredentialMismatch(&'static str),
    Dns(String),
    Connect {
        addr: String,
        message: String,
    },
    /// A deadline expired (connect, TLS, handshake, RPC, or a
    /// `recv` with a read timeout set). Retryable by policy.
    Timeout(&'static str),
    Tls(String),
    ProxyRejected {
        status: u16,
    },
    /// Non-200 hub RPC response, body parsed as the Connect
    /// style `{"code","message"}` error (02 §2.1). 3xx lands
    /// here too: redirects are never followed.
    HttpStatus {
        status: u16,
        retry_after_secs: Option<u64>,
        code: RpcErrorCode,
        message: String,
    },
    /// WebSocket upgrade refused with an HTTP status (relay
    /// 400/401/403/429 drive the enrollment machine, 02 §3.2).
    UpgradeRejected {
        status: u16,
        retry_after_secs: Option<u64>,
    },
    /// Direct-listener gate refused the upgrade before any
    /// bytes were written back (02 §5.2): wrong path, an
    /// `Origin` header, or an unexpected subprotocol.
    HandshakeRejected(&'static str),
    ResponseTooLarge {
        limit: usize,
    },
    FrameTooLarge {
        len: usize,
        limit: usize,
    },
    InvalidResponse(String),
    Json(String),
    Protocol(String),
    WriteBufferFull,
    WsClosed,
    Io {
        kind: io::ErrorKind,
        message: String,
    },
}

impl TransportError {
    pub fn is_timeout(&self) -> bool {
        matches!(self, TransportError::Timeout(_))
    }
    /// HTTP status behind `HttpStatus`/`UpgradeRejected`/
    /// `ProxyRejected`, for the enrollment/presence drivers.
    pub fn http_status(&self) -> Option<u16> {
        match self {
            TransportError::HttpStatus { status, .. }
            | TransportError::UpgradeRejected { status, .. }
            | TransportError::ProxyRejected { status } => Some(*status),
            _ => None,
        }
    }
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            TransportError::HttpStatus {
                retry_after_secs, ..
            }
            | TransportError::UpgradeRejected {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }
}
impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::InvalidUrl(m) => write!(f, "invalid url: {m}"),
            TransportError::CredentialMismatch(m) => {
                write!(f, "credential mismatch: {m}")
            }
            TransportError::Dns(m) => write!(f, "dns: {m}"),
            TransportError::Connect { addr, message } => {
                write!(f, "connect {addr}: {message}")
            }
            TransportError::Timeout(what) => write!(f, "timeout: {what}"),
            TransportError::Tls(m) => write!(f, "tls: {m}"),
            TransportError::ProxyRejected { status } => {
                write!(f, "proxy CONNECT rejected: HTTP {status}")
            }
            TransportError::HttpStatus {
                status,
                code,
                message,
                ..
            } => {
                write!(f, "hub rpc HTTP {status} ({code:?}): {message}")
            }
            TransportError::UpgradeRejected { status, .. } => {
                write!(f, "websocket upgrade rejected: HTTP {status}")
            }
            TransportError::HandshakeRejected(m) => {
                write!(f, "websocket handshake rejected: {m}")
            }
            TransportError::ResponseTooLarge { limit } => {
                write!(f, "response exceeds {limit} bytes")
            }
            TransportError::FrameTooLarge { len, limit } => {
                write!(f, "frame of {len} bytes exceeds limit {limit}")
            }
            TransportError::InvalidResponse(m) => {
                write!(f, "invalid response: {m}")
            }
            TransportError::Json(m) => write!(f, "json: {m}"),
            TransportError::Protocol(m) => write!(f, "protocol: {m}"),
            TransportError::WriteBufferFull => write!(f, "write buffer full"),
            TransportError::WsClosed => write!(f, "websocket closed"),
            TransportError::Io { message, .. } => write!(f, "io: {message}"),
        }
    }
}
impl std::error::Error for TransportError {}
pub type TransportResult<T> = Result<T, TransportError>;

fn io_err(e: io::Error, what: &'static str) -> TransportError {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => TransportError::Timeout(what),
        kind => TransportError::Io {
            kind,
            message: e.to_string(),
        },
    }
}

// ---------------------------------------------------------------------
// URL parsing (the three shapes we dial; no `url` crate)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedUrl {
    scheme: String,
    /// Host without brackets (IPv6 literal unwrapped).
    host: String,
    port: u16,
    explicit_port: bool,
    path_and_query: String,
}
impl ParsedUrl {
    fn is_tls(&self) -> bool {
        matches!(self.scheme.as_str(), "https" | "wss")
    }
    fn is_loopback(&self) -> bool {
        self.host == "localhost"
            || self
                .host
                .parse::<IpAddr>()
                .map(|ip| ip.is_loopback())
                .unwrap_or(false)
    }
    fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.explicit_port {
            format!("{host}:{}", self.port)
        } else {
            host
        }
    }
    fn authority(&self) -> String {
        // CONNECT target always carries the effective port.
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{host}:{}", self.port)
    }
}

fn parse_url(raw: &str, schemes: &[&str]) -> TransportResult<ParsedUrl> {
    let bad = |m: &str| TransportError::InvalidUrl(m.to_string());
    if raw.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(bad("whitespace/control in url"));
    }
    let (scheme, rest) = raw.split_once("://").ok_or_else(|| bad("missing scheme"))?;
    if !schemes.contains(&scheme) {
        return Err(bad("unsupported scheme"));
    }
    if rest.contains('#') {
        return Err(bad("fragment not allowed"));
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.contains('@') {
        return Err(bad("userinfo not allowed"));
    }
    let default_port = if matches!(scheme, "https" | "wss") {
        443
    } else {
        80
    };
    let (host, port, explicit_port) = if let Some(rest6) = authority.strip_prefix('[') {
        let (host, tail) = rest6.split_once(']').ok_or_else(|| bad("bad ipv6 host"))?;
        match tail.strip_prefix(':') {
            Some(p) => (host.to_string(), parse_port(p)?, true),
            None if tail.is_empty() => (host.to_string(), default_port, false),
            None => return Err(bad("bad authority")),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() => (h.to_string(), parse_port(p)?, true),
            _ => (authority.to_string(), default_port, false),
        }
    };
    if host.is_empty() {
        return Err(bad("empty host"));
    }
    Ok(ParsedUrl {
        scheme: scheme.to_string(),
        host,
        port,
        explicit_port,
        path_and_query: path.to_string(),
    })
}
fn parse_port(p: &str) -> TransportResult<u16> {
    let port: u16 = p
        .parse()
        .map_err(|_| TransportError::InvalidUrl("bad port".into()))?;
    if port == 0 {
        return Err(TransportError::InvalidUrl("port 0".into()));
    }
    Ok(port)
}

/// Hub endpoints must be TLS unless loopback (02 §2), even if
/// a request/URL was hand-built instead of coming from
/// [`Origin`]/[`RpcRequest`] constructors.
fn require_hub_tls(url: &ParsedUrl) -> TransportResult<()> {
    if !url.is_tls() && !url.is_loopback() {
        return Err(TransportError::InvalidUrl(
            "plain http/ws only allowed for loopback hub".into(),
        ));
    }
    Ok(())
}

fn check_header_value(what: &'static str, v: &str) -> TransportResult<()> {
    if v.bytes().any(|b| b < b' ' || b == 0x7f) {
        return Err(TransportError::InvalidUrl(format!("control in {what}")));
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Socket layer: TCP [+ CONNECT proxy] [+ rustls]
// ---------------------------------------------------------------------

struct PrefixedStream {
    prefix: Cursor<Vec<u8>>,
    inner: TcpStream,
}
impl Read for PrefixedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.prefix.read(buf)?;
        if n > 0 {
            Ok(n)
        } else {
            self.inner.read(buf)
        }
    }
}
impl Write for PrefixedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
    /// Accepted direct connection whose upgrade head was
    /// pre-read for the §5.2 gate and is replayed to
    /// tungstenite.
    Prefixed(Box<PrefixedStream>),
}
impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => &s.sock,
            Stream::Prefixed(s) => &s.inner,
        }
    }
    fn set_timeouts(&self, read: Option<Duration>, write: Option<Duration>) {
        let _ = self.tcp().set_read_timeout(read);
        let _ = self.tcp().set_write_timeout(write);
    }
}
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
            Stream::Prefixed(s) => s.read(buf),
        }
    }
}
impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
            Stream::Prefixed(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
            Stream::Prefixed(s) => s.flush(),
        }
    }
}

struct Deadline(Instant);
impl Deadline {
    fn after(d: Duration) -> Deadline {
        Deadline(Instant::now() + d)
    }
    fn remaining(&self, what: &'static str) -> TransportResult<Duration> {
        self.0
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or(TransportError::Timeout(what))
    }
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.into(),
        };
        // ring has no post-quantum key exchange (hence the
        // deprecation); accepted for size/build simplicity,
        // revisit if the hub ever requires MLKEM.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("ring provider supports default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    })
    .clone()
}

fn connect_tcp(
    cfg: &TransportConfig,
    host: &str,
    port: u16,
    deadline: &Deadline,
    what: &'static str,
) -> TransportResult<TcpStream> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| TransportError::Dns(format!("{host}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(TransportError::Dns(format!("{host}: no addresses")));
    }
    let mut last: Option<TransportError> = None;
    for addr in addrs {
        let budget = cfg.connect_timeout.min(deadline.remaining(what)?);
        match TcpStream::connect_timeout(&addr, budget) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => {
                last = Some(match e.kind() {
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                        TransportError::Timeout(what)
                    }
                    _ => TransportError::Connect {
                        addr: addr.to_string(),
                        message: e.to_string(),
                    },
                });
            }
        }
    }
    Err(last.expect("at least one address was tried"))
}

/// Read an HTTP head byte-wise (proxy CONNECT replies are
/// small; byte-wise avoids over-reading bytes that belong to
/// the tunnelled stream).
fn read_head_bytewise(
    s: &mut TcpStream,
    deadline: &Deadline,
    what: &'static str,
) -> TransportResult<String> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        s.set_read_timeout(Some(deadline.remaining(what)?))
            .map_err(|e| io_err(e, what))?;
        match s.read(&mut byte) {
            Ok(0) => return Err(TransportError::InvalidResponse("eof in http head".into())),
            Ok(_) => {
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    break;
                }
                if buf.len() > MAX_HEAD_BYTES {
                    return Err(TransportError::ResponseTooLarge {
                        limit: MAX_HEAD_BYTES,
                    });
                }
            }
            Err(e) => return Err(io_err(e, what)),
        }
    }
    String::from_utf8(buf).map_err(|_| TransportError::InvalidResponse("non-utf8 http head".into()))
}

fn proxy_connect(
    cfg: &TransportConfig,
    proxy: &Proxy,
    target: &ParsedUrl,
    deadline: &Deadline,
) -> TransportResult<TcpStream> {
    check_header_value("proxy host", &proxy.host)?;
    let mut s = connect_tcp(cfg, &proxy.host, proxy.port, deadline, "proxy connect")?;
    let mut req = format!(
        "CONNECT {} HTTP/1.1\r\nHost: {}\r\nProxy-Connection: keep-alive\r\n",
        target.authority(),
        target.authority()
    );
    if let Some(user) = &proxy.username {
        check_header_value("proxy username", user)?;
        let pass = proxy.password.as_deref().unwrap_or("");
        check_header_value("proxy password", pass)?;
        req.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            hub::b64_encode(format!("{user}:{pass}").as_bytes())
        ));
    }
    req.push_str("\r\n");
    s.set_write_timeout(Some(deadline.remaining("proxy connect")?))
        .map_err(|e| io_err(e, "proxy connect"))?;
    s.write_all(req.as_bytes())
        .map_err(|e| io_err(e, "proxy connect"))?;
    let head = read_head_bytewise(&mut s, deadline, "proxy connect")?;
    let status = parse_status_line(head.lines().next().unwrap_or(""))?;
    if status != 200 {
        return Err(TransportError::ProxyRejected { status });
    }
    Ok(s)
}

/// Dial `url`: TCP (via CONNECT proxy if configured and
/// `use_proxy`), then TLS if the scheme demands it. Socket
/// timeouts are left at the deadline remainder; callers
/// reset them once their handshake/RPC phase ends.
fn dial(
    cfg: &TransportConfig,
    url: &ParsedUrl,
    use_proxy: bool,
    deadline: &Deadline,
    what: &'static str,
) -> TransportResult<Stream> {
    let tcp = match (&cfg.proxy, use_proxy) {
        (Some(proxy), true) => proxy_connect(cfg, proxy, url, deadline)?,
        _ => connect_tcp(cfg, &url.host, url.port, deadline, what)?,
    };
    let remain = deadline.remaining(what)?;
    let _ = tcp.set_read_timeout(Some(remain));
    let _ = tcp.set_write_timeout(Some(remain));
    if !url.is_tls() {
        return Ok(Stream::Plain(tcp));
    }
    let server_name = rustls::pki_types::ServerName::try_from(url.host.as_str())
        .map_err(|_| TransportError::Tls(format!("bad server name {}", url.host)))?
        .to_owned();
    let conn = rustls::ClientConnection::new(tls_config(), server_name)
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    // Drive the handshake now so certificate/ALPN failures
    // surface as dial errors, not mid-RPC surprises.
    tls.conn
        .complete_io(&mut tls.sock)
        .map_err(|e| match e.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => TransportError::Timeout(what),
            _ => TransportError::Tls(hub::redact(&e.to_string())),
        })?;
    Ok(Stream::Tls(Box::new(tls)))
}

fn parse_status_line(line: &str) -> TransportResult<u16> {
    let mut parts = line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(TransportError::InvalidResponse(format!(
            "bad status line: {}",
            hub::redact(line)
        )));
    }
    parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|s| (100..600).contains(s))
        .ok_or_else(|| TransportError::InvalidResponse("bad status code".into()))
}

fn parse_retry_after(headers: &[(String, String)]) -> Option<u64> {
    // Delta-seconds form only; an HTTP-date value yields
    // None and the caller falls back to its default wait.
    headers
        .iter()
        .find(|(k, _)| k == "retry-after")
        .and_then(|(_, v)| v.trim().parse::<u64>().ok())
}

// ---------------------------------------------------------------------
// Hub RPC: POST JSON, 15 s, 128 KiB, no redirects (02 §2.1)
// ---------------------------------------------------------------------

/// Execute one hub RPC built by [`crate::hub`]
/// (`start_enrollment_request` etc.). `credential` is the
/// resolved enrollment credential and must be `Some` exactly
/// when `req.auth` is; it is format-checked and never
/// logged. Returns the decoded JSON body (`Null` for an
/// empty 200 body).
pub fn execute_rpc(
    cfg: &TransportConfig,
    req: &RpcRequest,
    credential: Option<&str>,
) -> TransportResult<Value> {
    match (&req.auth, credential) {
        (Some(_), None) => {
            return Err(TransportError::CredentialMismatch(
                "request needs a credential, none supplied",
            ))
        }
        (None, Some(_)) => {
            return Err(TransportError::CredentialMismatch(
                "credential supplied for an unauthenticated request",
            ))
        }
        (Some(_), Some(c)) if !hub::valid_credential_format(c) => {
            return Err(TransportError::CredentialMismatch(
                "credential fails rhc_ format check",
            ))
        }
        _ => {}
    }
    post_json(
        cfg,
        &req.url,
        &req.body,
        credential,
        Duration::from_secs(req.timeout_secs),
        req.max_response_bytes,
    )
}

/// The POST itself, exposed for tests/future RPC shapes.
/// Hub TLS rules apply (https, loopback http excepted).
pub fn post_json(
    cfg: &TransportConfig,
    url: &str,
    body: &Value,
    bearer: Option<&str>,
    timeout: Duration,
    max_response_bytes: usize,
) -> TransportResult<Value> {
    let url = parse_url(url, &["http", "https"])?;
    require_hub_tls(&url)?;
    check_header_value("user-agent", &cfg.user_agent)?;
    if let Some(b) = bearer {
        check_header_value("authorization", b)?;
    }
    let payload = serde_json::to_vec(body).map_err(|e| TransportError::Json(e.to_string()))?;
    let deadline = Deadline::after(timeout);
    let stream = dial(cfg, &url, true, &deadline, "rpc connect")?;
    let mut reader = BufReader::with_capacity(8192, stream);

    let mut head = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Accept: application/json\r\nAccept-Encoding: identity\r\n\
         User-Agent: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        url.path_and_query,
        url.host_header(),
        cfg.user_agent,
        payload.len()
    );
    if let Some(b) = bearer {
        head.push_str(&format!("Authorization: Bearer {b}\r\n"));
    }
    head.push_str("\r\n");
    reader.get_mut().set_timeouts(
        Some(deadline.remaining("rpc")?),
        Some(deadline.remaining("rpc")?),
    );
    reader
        .get_mut()
        .write_all(head.as_bytes())
        .and_then(|_| reader.get_mut().write_all(&payload))
        .and_then(|_| reader.get_mut().flush())
        .map_err(|e| io_err(e, "rpc write"))?;

    // Response head.
    let mut status_line = String::new();
    read_line_capped(&mut reader, &mut status_line, MAX_HEAD_BYTES)?;
    let status = parse_status_line(status_line.trim_end())?;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut head_bytes = status_line.len();
    loop {
        let mut line = String::new();
        let n = read_line_capped(&mut reader, &mut line, MAX_HEAD_BYTES)?;
        head_bytes += n;
        if head_bytes > MAX_HEAD_BYTES || headers.len() > MAX_HEADERS {
            return Err(TransportError::ResponseTooLarge {
                limit: MAX_HEAD_BYTES,
            });
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if n == 0 {
            return Err(TransportError::InvalidResponse(
                "eof in response head".into(),
            ));
        }
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| TransportError::InvalidResponse("bad header".into()))?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    if let Some(enc) = header("content-encoding") {
        if !enc.eq_ignore_ascii_case("identity") {
            return Err(TransportError::InvalidResponse(format!(
                "unsupported content-encoding {enc}"
            )));
        }
    }
    reader
        .get_mut()
        .set_timeouts(Some(deadline.remaining("rpc")?), None);
    let body_bytes = read_body(&mut reader, &headers, max_response_bytes)?;

    if status != 200 {
        let (code, message) = serde_json::from_slice::<Value>(&body_bytes)
            .map(|v| hub::parse_rpc_error(&v))
            .unwrap_or((RpcErrorCode::Unknown, String::new()));
        return Err(TransportError::HttpStatus {
            status,
            retry_after_secs: parse_retry_after(&headers),
            code,
            message: hub::redact(&message),
        });
    }
    if body_bytes.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&body_bytes).map_err(|e| TransportError::Json(e.to_string()))
}

fn read_line_capped(
    reader: &mut impl BufRead,
    out: &mut String,
    cap: usize,
) -> TransportResult<usize> {
    let mut limited = reader.by_ref().take(cap as u64 + 1);
    let n = limited.read_line(out).map_err(|e| io_err(e, "rpc read"))?;
    if out.len() > cap {
        return Err(TransportError::ResponseTooLarge { limit: cap });
    }
    Ok(n)
}

fn read_body(
    reader: &mut BufReader<Stream>,
    headers: &[(String, String)],
    max: usize,
) -> TransportResult<Vec<u8>> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let mut out = Vec::new();
    if header("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false)
    {
        loop {
            let mut line = String::new();
            read_line_capped(reader, &mut line, 1024)?;
            let size_str = line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_str, 16)
                .map_err(|_| TransportError::InvalidResponse("bad chunk size".into()))?;
            if size == 0 {
                // Trailers until the empty line.
                loop {
                    let mut trailer = String::new();
                    let n = read_line_capped(reader, &mut trailer, MAX_HEAD_BYTES)?;
                    if n == 0 || trailer.trim().is_empty() {
                        break;
                    }
                }
                break;
            }
            if out.len() + size > max {
                return Err(TransportError::ResponseTooLarge { limit: max });
            }
            let start = out.len();
            out.resize(start + size, 0);
            reader
                .read_exact(&mut out[start..])
                .map_err(|e| io_err(e, "rpc read"))?;
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .map_err(|e| io_err(e, "rpc read"))?;
            if &crlf != b"\r\n" {
                return Err(TransportError::InvalidResponse(
                    "bad chunk terminator".into(),
                ));
            }
        }
        return Ok(out);
    }
    if let Some(len) = header("content-length") {
        let len: usize = len
            .trim()
            .parse()
            .map_err(|_| TransportError::InvalidResponse("bad content-length".into()))?;
        if len > max {
            return Err(TransportError::ResponseTooLarge { limit: max });
        }
        out.resize(len, 0);
        reader
            .read_exact(&mut out)
            .map_err(|e| io_err(e, "rpc read"))?;
        return Ok(out);
    }
    // No length: read to EOF (we sent Connection: close).
    reader
        .by_ref()
        .take(max as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| io_err(e, "rpc read"))?;
    if out.len() > max {
        return Err(TransportError::ResponseTooLarge { limit: max });
    }
    Ok(out)
}

// ---------------------------------------------------------------------
// WebSocket connections (relay host/client, direct client/server)
// ---------------------------------------------------------------------

/// Which wire role a connection plays; fixes the frame caps
/// from 02 §2.2/§6.1 (host binary carries the 4-byte channel
/// prefix, host text is control JSON ≤ 64 KiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsRole {
    RelayHost,
    RelayClient,
    DirectClient,
    DirectServer,
}
impl WsRole {
    pub fn max_binary_bytes(&self) -> usize {
        match self {
            WsRole::RelayHost => MAX_RELAY_HOST_FRAME_BYTES,
            _ => MAX_FRAME_BYTES,
        }
    }
    pub fn max_text_bytes(&self) -> usize {
        match self {
            WsRole::RelayHost => MAX_CONTROL_BYTES,
            _ => MAX_FRAME_BYTES,
        }
    }
    fn config(&self) -> WebSocketConfig {
        WebSocketConfig::default()
            // 16 channels/pool: keep per-connection buffers
            // small; eager writes keep terminal latency low.
            .read_buffer_size(16 * 1024)
            .write_buffer_size(0)
            .max_write_buffer_size(1024 * 1024)
            .max_message_size(Some(self.max_binary_bytes().max(self.max_text_bytes())))
            .max_frame_size(Some(self.max_binary_bytes().max(self.max_text_bytes())))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsEvent {
    Text(String),
    Binary(Vec<u8>),
    /// A pong has already been queued/flushed for you.
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close {
        code: Option<u16>,
        reason: String,
    },
}

/// Relay-host view of one event (02 §2.2): text is control
/// JSON, binary is `[channel u32 BE][channel frame]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayHostEvent {
    Control(String),
    Channel { channel: u32, frame: Vec<u8> },
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close { code: Option<u16>, reason: String },
}

pub struct WsConnection {
    ws: WebSocket<Stream>,
    role: WsRole,
    close_delivered: bool,
    closed: bool,
}
impl fmt::Debug for WsConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsConnection")
            .field("role", &self.role)
            .field("peer", &self.peer_addr())
            .field("closed", &self.closed)
            .finish()
    }
}

impl WsConnection {
    pub fn role(&self) -> WsRole {
        self.role
    }
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.ws.get_ref().tcp().peer_addr().ok()
    }
    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        let _ = self.ws.get_ref().tcp().set_read_timeout(timeout);
    }
    pub fn set_write_timeout(&self, timeout: Option<Duration>) {
        let _ = self.ws.get_ref().tcp().set_write_timeout(timeout);
    }
    pub fn set_nodelay(&self, nodelay: bool) {
        let _ = self.ws.get_ref().tcp().set_nodelay(nodelay);
    }
    /// Hard-drop the socket without a close handshake
    /// (sleep/pause path, 02 §4.1).
    pub fn shutdown(&self) {
        let _ = self.ws.get_ref().tcp().shutdown(Shutdown::Both);
    }

    fn send_msg(&mut self, msg: Message) -> TransportResult<()> {
        if self.closed {
            return Err(TransportError::WsClosed);
        }
        self.ws.send(msg).map_err(map_ws_error)
    }
    pub fn send_text(&mut self, text: &str) -> TransportResult<()> {
        let limit = self.role.max_text_bytes();
        if text.len() > limit {
            return Err(TransportError::FrameTooLarge {
                len: text.len(),
                limit,
            });
        }
        self.send_msg(Message::Text(text.to_string().into()))
    }
    /// Relay-host control JSON (hello/closeChannel).
    pub fn send_control(&mut self, value: &Value) -> TransportResult<()> {
        let text = serde_json::to_string(value).map_err(|e| TransportError::Json(e.to_string()))?;
        self.send_text(&text)
    }
    pub fn send_binary(&mut self, data: &[u8]) -> TransportResult<()> {
        let limit = self.role.max_binary_bytes();
        if data.len() > limit {
            return Err(TransportError::FrameTooLarge {
                len: data.len(),
                limit,
            });
        }
        self.send_msg(Message::Binary(data.to_vec().into()))
    }
    /// Relay-host channel data: wraps with the 4-byte channel
    /// prefix via [`hub::wrap_relay_frame`].
    pub fn send_relay_channel(&mut self, channel: u32, frame: &[u8]) -> TransportResult<()> {
        let wrapped = hub::wrap_relay_frame(channel, frame)
            .map_err(|e| TransportError::Protocol(e.to_string()))?;
        self.send_binary(&wrapped)
    }
    pub fn send_ping(&mut self, payload: &[u8]) -> TransportResult<()> {
        if payload.len() > 125 {
            return Err(TransportError::FrameTooLarge {
                len: payload.len(),
                limit: 125,
            });
        }
        self.send_msg(Message::Ping(payload.to_vec().into()))
    }
    pub fn flush(&mut self) -> TransportResult<()> {
        self.ws.flush().map_err(map_ws_error)
    }
    /// Send a close frame (`1000` normal, `1001` going away;
    /// 3000–4999 application codes also accepted). The peer's
    /// answering close still arrives via `recv`.
    pub fn close(&mut self, code: u16, reason: &str) -> TransportResult<()> {
        if !(code == 1000 || code == 1001 || (3000..5000).contains(&code)) {
            return Err(TransportError::Protocol(format!(
                "close code {code} not sendable"
            )));
        }
        if reason.len() > 123 {
            return Err(TransportError::FrameTooLarge {
                len: reason.len(),
                limit: 123,
            });
        }
        let frame = CloseFrame {
            code: CloseCode::from(code),
            reason: reason.to_string().into(),
        };
        self.ws.close(Some(frame)).map_err(map_ws_error)
    }

    /// Blocking receive. With a read timeout set, expiry is
    /// `Err(Timeout)`; prefer [`Self::recv_timeout`].
    pub fn recv(&mut self) -> TransportResult<WsEvent> {
        if self.close_delivered {
            return Err(TransportError::WsClosed);
        }
        match self.ws.read() {
            Ok(Message::Text(t)) => {
                let text: String = t.to_string();
                if text.len() > self.role.max_text_bytes() {
                    self.closed = true;
                    return Err(TransportError::FrameTooLarge {
                        len: text.len(),
                        limit: self.role.max_text_bytes(),
                    });
                }
                Ok(WsEvent::Text(text))
            }
            Ok(Message::Binary(b)) => {
                let data: Vec<u8> = b.into();
                if data.len() > self.role.max_binary_bytes() {
                    self.closed = true;
                    return Err(TransportError::FrameTooLarge {
                        len: data.len(),
                        limit: self.role.max_binary_bytes(),
                    });
                }
                Ok(WsEvent::Binary(data))
            }
            Ok(Message::Ping(p)) => {
                // tungstenite queues the pong; flush it now so
                // presence liveness does not wait for our next
                // application send.
                let _ = self.ws.flush();
                Ok(WsEvent::Ping(p.into()))
            }
            Ok(Message::Pong(p)) => Ok(WsEvent::Pong(p.into())),
            Ok(Message::Close(frame)) => {
                self.closed = true;
                self.close_delivered = true;
                // Answer the close handshake if we have not.
                let _ = self.ws.flush();
                Ok(match frame {
                    Some(f) => WsEvent::Close {
                        code: Some(u16::from(f.code)),
                        reason: hub::redact(&f.reason),
                    },
                    None => WsEvent::Close {
                        code: None,
                        reason: String::new(),
                    },
                })
            }
            Ok(Message::Frame(_)) => Err(TransportError::Protocol("raw frame surfaced".into())),
            Err(tungstenite::Error::ConnectionClosed) => {
                self.closed = true;
                self.close_delivered = true;
                Ok(WsEvent::Close {
                    code: None,
                    reason: String::new(),
                })
            }
            Err(e) => Err(map_ws_error(e)),
        }
    }

    /// Receive with a deadline: `Ok(None)` on expiry. Safe to
    /// retry after `None` (partial frames stay buffered in
    /// tungstenite/rustls); this is the driver polling loop.
    /// Leaves the socket with no read timeout afterwards.
    pub fn recv_timeout(&mut self, timeout: Duration) -> TransportResult<Option<WsEvent>> {
        self.set_read_timeout(Some(timeout));
        let result = self.recv();
        self.set_read_timeout(None);
        match result {
            Err(TransportError::Timeout(_)) => Ok(None),
            other => other.map(Some),
        }
    }

    /// Relay-host receive: splits control text from
    /// channel-prefixed binary (02 §2.2).
    pub fn recv_relay_host(&mut self) -> TransportResult<RelayHostEvent> {
        Ok(match self.recv()? {
            WsEvent::Text(t) => RelayHostEvent::Control(t),
            WsEvent::Binary(b) => {
                let (channel, frame) = hub::unwrap_relay_frame(&b)
                    .map_err(|e| TransportError::Protocol(e.to_string()))?;
                RelayHostEvent::Channel {
                    channel,
                    frame: frame.to_vec(),
                }
            }
            WsEvent::Ping(p) => RelayHostEvent::Ping(p),
            WsEvent::Pong(p) => RelayHostEvent::Pong(p),
            WsEvent::Close { code, reason } => RelayHostEvent::Close { code, reason },
        })
    }
    pub fn recv_relay_host_timeout(
        &mut self,
        timeout: Duration,
    ) -> TransportResult<Option<RelayHostEvent>> {
        self.set_read_timeout(Some(timeout));
        let result = self.recv_relay_host();
        self.set_read_timeout(None);
        match result {
            Err(TransportError::Timeout(_)) => Ok(None),
            other => other.map(Some),
        }
    }
}

fn map_ws_error(e: tungstenite::Error) -> TransportError {
    use tungstenite::Error as E;
    match e {
        E::ConnectionClosed | E::AlreadyClosed => TransportError::WsClosed,
        E::Io(io) => io_err(io, "websocket io"),
        E::Http(resp) => TransportError::UpgradeRejected {
            status: resp.status().as_u16(),
            retry_after_secs: resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok()),
        },
        E::WriteBufferFull(_) => TransportError::WriteBufferFull,
        E::Capacity(c) => TransportError::Protocol(format!("capacity: {c}")),
        other => TransportError::Protocol(hub::redact(&other.to_string())),
    }
}

// --- client dials ----------------------------------------------------

pub struct WsConnectOptions<'a> {
    pub role: WsRole,
    pub bearer: Option<&'a str>,
    pub subprotocol: Option<&'a str>,
    /// Whole dial: TCP + proxy + TLS + upgrade.
    pub timeout: Duration,
    /// Relay/hub dials may use the configured proxy; direct
    /// dials must not.
    pub use_proxy: bool,
    /// Enforce hub TLS rules (wss, loopback ws excepted).
    /// Direct dials set this false: plain ws by design.
    pub require_tls: bool,
}

/// Generic WebSocket client dial. tungstenite verifies the
/// 101 status, `Sec-WebSocket-Accept`, and that the echoed
/// subprotocol is exactly the one requested (02 §2.2);
/// non-101 becomes [`TransportError::UpgradeRejected`].
pub fn connect_ws(
    cfg: &TransportConfig,
    url: &str,
    opts: WsConnectOptions<'_>,
) -> TransportResult<WsConnection> {
    let parsed = parse_url(url, &["ws", "wss"])?;
    if opts.require_tls {
        require_hub_tls(&parsed)?;
    }
    if let Some(b) = opts.bearer {
        check_header_value("authorization", b)?;
    }
    if let Some(p) = opts.subprotocol {
        check_header_value("subprotocol", p)?;
    }
    check_header_value("user-agent", &cfg.user_agent)?;
    let uri: tungstenite::http::Uri = url
        .parse()
        .map_err(|_| TransportError::InvalidUrl("bad websocket uri".into()))?;
    let mut builder =
        ClientRequestBuilder::new(uri).with_header("User-Agent", cfg.user_agent.clone());
    if let Some(b) = opts.bearer {
        builder = builder.with_header("Authorization", format!("Bearer {b}"));
    }
    if let Some(p) = opts.subprotocol {
        builder = builder.with_sub_protocol(p.to_string());
    }
    let deadline = Deadline::after(opts.timeout);
    let stream = dial(cfg, &parsed, opts.use_proxy, &deadline, "ws connect")?;
    stream.set_timeouts(
        Some(deadline.remaining("ws handshake")?),
        Some(deadline.remaining("ws handshake")?),
    );
    let (ws, _response) =
        client_with_config(builder, stream, Some(opts.role.config())).map_err(|e| {
            use tungstenite::handshake::HandshakeError;
            match e {
                HandshakeError::Failure(err) => map_ws_error(err),
                HandshakeError::Interrupted(_) => TransportError::Timeout("ws handshake"),
            }
        })?;
    let conn = WsConnection {
        ws,
        role: opts.role,
        close_delivered: false,
        closed: false,
    };
    conn.set_read_timeout(None);
    conn.set_write_timeout(None);
    Ok(conn)
}

fn check_credential(credential: &str) -> TransportResult<()> {
    if hub::valid_credential_format(credential) {
        Ok(())
    } else {
        Err(TransportError::CredentialMismatch(
            "credential fails rhc_ format check",
        ))
    }
}

/// Host presence connection: `wss://…/relay/host`, Bearer +
/// `runner-relay.v1` (02 §2.2). `relay_url` is the value
/// from PollEnrollment, re-validated against the origin.
/// Caller sends control `hello` first and awaits `welcome`.
pub fn connect_relay_host(
    cfg: &TransportConfig,
    origin: &Origin,
    relay_url: &str,
    credential: &str,
    timeout: Duration,
) -> TransportResult<WsConnection> {
    check_credential(credential)?;
    origin
        .validate_relay_host_url(relay_url)
        .map_err(|e| TransportError::InvalidUrl(e.to_string()))?;
    connect_ws(
        cfg,
        relay_url,
        WsConnectOptions {
            role: WsRole::RelayHost,
            bearer: Some(credential),
            subprotocol: Some(RELAY_HOST_SUBPROTOCOL),
            timeout,
            use_proxy: true,
            require_tls: true,
        },
    )
}

/// Client channel connection: `/relay/client?host=<id>`,
/// Bearer + `runner-client.v1`; binary channel frames only.
pub fn connect_relay_client(
    cfg: &TransportConfig,
    origin: &Origin,
    relay_host_id: u64,
    credential: &str,
    timeout: Duration,
) -> TransportResult<WsConnection> {
    check_credential(credential)?;
    connect_ws(
        cfg,
        &origin.relay_client_url(relay_host_id),
        WsConnectOptions {
            role: WsRole::RelayClient,
            bearer: Some(credential),
            subprotocol: Some(RELAY_CLIENT_SUBPROTOCOL),
            timeout,
            use_proxy: true,
            require_tls: true,
        },
    )
}

/// Direct-route client dial: plain `ws://addr/runner/v1/channel`,
/// no Authorization, no subprotocol, no Origin, never via
/// proxy (02 §5.2). Caller supplies the route dial timeout
/// (LAN 2 s / Tailscale 3 s).
pub fn connect_direct(
    cfg: &TransportConfig,
    addr: SocketAddr,
    timeout: Duration,
) -> TransportResult<WsConnection> {
    let url = match addr {
        SocketAddr::V4(_) => format!("ws://{addr}{DIRECT_CHANNEL_PATH}"),
        SocketAddr::V6(v6) => {
            format!("ws://[{}]:{}{}", v6.ip(), v6.port(), DIRECT_CHANNEL_PATH)
        }
    };
    connect_ws(
        cfg,
        &url,
        WsConnectOptions {
            role: WsRole::DirectClient,
            bearer: None,
            subprotocol: None,
            timeout,
            use_proxy: false,
            require_tls: false,
        },
    )
}

// --- direct server ---------------------------------------------------

/// Bind the direct listener. Refuses unspecified addresses:
/// the caller binds only filtered LAN/Tailscale addresses,
/// never `0.0.0.0`/`::` (02 §5.2).
pub fn bind_direct(addr: SocketAddr) -> TransportResult<TcpListener> {
    if addr.ip().is_unspecified() {
        return Err(TransportError::InvalidUrl(
            "direct listener must bind a specific address".into(),
        ));
    }
    TcpListener::bind(addr).map_err(|e| io_err(e, "bind"))
}

/// Accept one direct-route upgrade on an already-accepted
/// socket (caller does the per-IP open/handshake accounting
/// first, 02 §5.2). The upgrade head is pre-read and gated —
/// path exactly `/runner/v1/channel`, no `Origin`, no
/// subprotocol — and a refused connection gets zero bytes
/// back, matching upstream. `handshake_timeout` bounds the
/// whole upgrade (upstream: 10 s).
pub fn accept_direct(
    stream: TcpStream,
    handshake_timeout: Duration,
) -> TransportResult<WsConnection> {
    accept_ws(
        stream,
        DIRECT_CHANNEL_PATH,
        None,
        WsRole::DirectServer,
        handshake_timeout,
    )
}

/// Generic server-side upgrade with the same pre-read gate.
/// `expected_subprotocol: Some(p)` requires the client to
/// offer exactly `p` and echoes it; `None` requires none.
pub fn accept_ws(
    mut stream: TcpStream,
    expected_path: &str,
    expected_subprotocol: Option<&str>,
    role: WsRole,
    handshake_timeout: Duration,
) -> TransportResult<WsConnection> {
    let deadline = Deadline::after(handshake_timeout);
    let _ = stream.set_nodelay(true);
    // Pre-read the upgrade head (bounded), gate it, then
    // replay it into tungstenite for full handshake checks
    // (key/version/masking rules stay tungstenite's).
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(TransportError::HandshakeRejected("upgrade head too large"));
        }
        stream
            .set_read_timeout(Some(deadline.remaining("ws accept")?))
            .map_err(|e| io_err(e, "ws accept"))?;
        match stream.read(&mut chunk) {
            Ok(0) => return Err(TransportError::HandshakeRejected("eof in upgrade head")),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(io_err(e, "ws accept")),
        }
    };
    let head = std::str::from_utf8(&buf[..head_end])
        .map_err(|_| TransportError::HandshakeRejected("non-utf8 upgrade head"))?;
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if method != "GET" || target != expected_path {
        return Err(TransportError::HandshakeRejected("unexpected path"));
    }
    let mut offered_subprotocol: Option<String> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "origin" => return Err(TransportError::HandshakeRejected("origin header present")),
                "sec-websocket-protocol" => {
                    offered_subprotocol = Some(v.trim().to_string());
                }
                _ => {}
            }
        }
    }
    match (expected_subprotocol, offered_subprotocol.as_deref()) {
        (None, None) => {}
        (Some(want), Some(got)) if want == got => {}
        _ => return Err(TransportError::HandshakeRejected("subprotocol mismatch")),
    }

    let prefixed = Stream::Prefixed(Box::new(PrefixedStream {
        prefix: Cursor::new(buf),
        inner: stream,
    }));
    prefixed.set_timeouts(
        Some(deadline.remaining("ws accept")?),
        Some(deadline.remaining("ws accept")?),
    );
    let echo = expected_subprotocol.map(str::to_string);
    let callback = move |_req: &WsServerRequest,
                         mut resp: WsServerResponse|
          -> Result<WsServerResponse, ErrorResponse> {
        if let Some(p) = &echo {
            if let Ok(v) = p.parse() {
                resp.headers_mut().insert("Sec-WebSocket-Protocol", v);
            }
        }
        Ok(resp)
    };
    let ws = tungstenite::accept_hdr_with_config(prefixed, callback, Some(role.config())).map_err(
        |e| {
            use tungstenite::handshake::HandshakeError;
            match e {
                HandshakeError::Failure(err) => map_ws_error(err),
                HandshakeError::Interrupted(_) => TransportError::Timeout("ws accept"),
            }
        },
    )?;
    let conn = WsConnection {
        ws,
        role,
        close_delivered: false,
        closed: false,
    };
    conn.set_read_timeout(None);
    conn.set_write_timeout(None);
    Ok(conn)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------
// Tests (loopback only; no hub, no TLS fixture)
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::thread;

    fn cfg() -> TransportConfig {
        TransportConfig::default()
    }

    /// One-shot HTTP server: captures the request head+body,
    /// replies with `response`.
    fn http_server(response: Vec<u8>) -> (SocketAddr, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read head, then Content-Length body bytes.
            let (head_end, content_len) = loop {
                let n = s.read(&mut chunk).unwrap();
                assert!(n > 0, "eof in request");
                raw.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..pos]).to_string();
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    break (pos + 4, len);
                }
            };
            while raw.len() < head_end + content_len {
                let n = s.read(&mut chunk).unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&chunk[..n]);
            }
            s.write_all(&response).unwrap();
            String::from_utf8_lossy(&raw).to_string()
        });
        (addr, handle)
    }

    #[test]
    fn rpc_content_length_and_auth_header() {
        let body = br#"{"hosts":[]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes()
        .into_iter()
        .chain(body.iter().copied())
        .collect();
        let (addr, server) = http_server(resp);
        let origin = Origin::parse(&format!("http://127.0.0.1:{}", addr.port())).unwrap();
        let cred = format!("rhc_{}", "a".repeat(43));
        let req = hub::list_account_hosts_request(&origin, hub::CredentialRef::new("k"));
        let v = execute_rpc(&cfg(), &req, Some(&cred)).unwrap();
        assert_eq!(v, json!({"hosts": []}));
        let seen = server.join().unwrap();
        assert!(seen
            .starts_with("POST /api/runner_server.v1.HostClientService/ListAccountHosts HTTP/1.1"));
        assert!(seen.contains(&format!("Authorization: Bearer {cred}")));
        assert!(seen.contains("Content-Type: application/json"));
    }

    #[test]
    fn rpc_chunked_error_and_retry_after() {
        let payload = br#"{"code":"resource_exhausted","message":"slow down"}"#;
        let resp = format!(
            "HTTP/1.1 429 Too Many\r\nTransfer-Encoding: chunked\r\nRetry-After: 60\r\n\r\n{:x}\r\n",
            payload.len()
        )
        .into_bytes()
        .into_iter()
        .chain(payload.iter().copied())
        .chain(b"\r\n0\r\n\r\n".iter().copied())
        .collect();
        let (addr, server) = http_server(resp);
        let err = post_json(
            &cfg(),
            &format!("http://127.0.0.1:{}/api/x", addr.port()),
            &json!({}),
            None,
            Duration::from_secs(5),
            128 * 1024,
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(err.http_status(), Some(429));
        assert_eq!(err.retry_after_secs(), Some(60));
        match err {
            TransportError::HttpStatus { code, message, .. } => {
                assert_eq!(code, RpcErrorCode::ResourceExhausted);
                assert_eq!(message, "slow down");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rpc_redirect_not_followed_and_oversize() {
        let (addr, server) = http_server(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/\r\nContent-Length: 0\r\n\r\n"
                .to_vec(),
        );
        let err = post_json(
            &cfg(),
            &format!("http://127.0.0.1:{}/api/x", addr.port()),
            &json!({}),
            None,
            Duration::from_secs(5),
            1024,
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(err.http_status(), Some(302));

        let (addr, server) =
            http_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2048\r\n\r\n".to_vec());
        let err = post_json(
            &cfg(),
            &format!("http://127.0.0.1:{}/api/x", addr.port()),
            &json!({}),
            None,
            Duration::from_secs(5),
            1024,
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(err, TransportError::ResponseTooLarge { limit: 1024 });
    }

    #[test]
    fn rpc_refuses_plain_http_and_credential_mismatch() {
        let err = post_json(
            &cfg(),
            "http://hub.example/api/x",
            &json!({}),
            None,
            Duration::from_secs(1),
            1024,
        )
        .unwrap_err();
        assert!(matches!(err, TransportError::InvalidUrl(_)));

        let origin = Origin::default_hub();
        let req = hub::poll_enrollment_request(&origin, "device");
        let err = execute_rpc(&cfg(), &req, Some("rhc_whatever")).unwrap_err();
        assert!(matches!(err, TransportError::CredentialMismatch(_)));
        let req = hub::sign_out_host_request(&origin, hub::CredentialRef::new("k"));
        let err = execute_rpc(&cfg(), &req, Some("not-a-credential")).unwrap_err();
        assert!(matches!(err, TransportError::CredentialMismatch(_)));
    }

    #[test]
    fn rpc_via_connect_proxy() {
        // Proxy that checks CONNECT then splices to the RPC server.
        let (rpc_addr, rpc_server) =
            http_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let proxy = thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                client.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            assert!(head.starts_with(&format!("CONNECT 127.0.0.1:{} ", rpc_addr.port())));
            let mut upstream = TcpStream::connect(rpc_addr).unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .unwrap();
            let mut c2 = client.try_clone().unwrap();
            let mut u2 = upstream.try_clone().unwrap();
            let pump = thread::spawn(move || {
                let _ = io::copy(&mut c2, &mut u2);
            });
            let _ = io::copy(&mut upstream, &mut client);
            let _ = pump.join();
        });
        let mut config = cfg();
        config.proxy = Some(Proxy {
            host: "127.0.0.1".into(),
            port: proxy_addr.port(),
            username: None,
            password: None,
        });
        let v = post_json(
            &config,
            &format!("http://127.0.0.1:{}/api/x", rpc_addr.port()),
            &json!({}),
            None,
            Duration::from_secs(5),
            1024,
        )
        .unwrap();
        assert_eq!(v, json!({}));
        rpc_server.join().unwrap();
        proxy.join().unwrap();
    }

    /// Relay-shaped echo server: requires Bearer + subprotocol
    /// echo via accept_ws, then echoes one binary, pings, closes.
    #[test]
    fn ws_relay_shape_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut conn = accept_ws(
                s,
                "/relay/host",
                Some(RELAY_HOST_SUBPROTOCOL),
                WsRole::RelayHost,
                Duration::from_secs(5),
            )
            .unwrap();
            match conn.recv_relay_host().unwrap() {
                RelayHostEvent::Control(t) => assert!(t.contains("\"hello\"")),
                other => panic!("{other:?}"),
            }
            conn.send_control(&json!({"type": "welcome"})).unwrap();
            match conn.recv_relay_host().unwrap() {
                RelayHostEvent::Channel { channel, frame } => {
                    assert_eq!(channel, 17);
                    conn.send_relay_channel(channel, &frame).unwrap();
                }
                other => panic!("{other:?}"),
            }
            // Answer the client's ping (auto-pong) and close.
            loop {
                match conn.recv().unwrap() {
                    WsEvent::Ping(_) => {}
                    WsEvent::Close { code, .. } => {
                        assert_eq!(code, Some(1000));
                        break;
                    }
                    other => panic!("{other:?}"),
                }
            }
        });
        let mut conn = connect_ws(
            &cfg(),
            &format!("ws://127.0.0.1:{}/relay/host", addr.port()),
            WsConnectOptions {
                role: WsRole::RelayHost,
                bearer: Some("rhc_test"),
                subprotocol: Some(RELAY_HOST_SUBPROTOCOL),
                timeout: Duration::from_secs(5),
                use_proxy: false,
                require_tls: true, // loopback ws allowed
            },
        )
        .unwrap();
        conn.send_control(&hub::build_control_hello(&hub::HostInfo {
            hostname: "h".into(),
            platform: "windows".into(),
            ..Default::default()
        }))
        .unwrap();
        match conn.recv_relay_host().unwrap() {
            RelayHostEvent::Control(t) => assert!(t.contains("welcome")),
            other => panic!("{other:?}"),
        }
        conn.send_relay_channel(17, &[1, 2, 3]).unwrap();
        match conn.recv_relay_host().unwrap() {
            RelayHostEvent::Channel { channel, frame } => {
                assert_eq!((channel, frame), (17, vec![1, 2, 3]));
            }
            other => panic!("{other:?}"),
        }
        // Oversize sends are refused locally, connection stays up.
        assert!(matches!(
            conn.send_binary(&vec![0u8; MAX_RELAY_HOST_FRAME_BYTES + 1]),
            Err(TransportError::FrameTooLarge { .. })
        ));
        conn.send_ping(b"hb").unwrap();
        match conn.recv_timeout(Duration::from_secs(5)).unwrap() {
            Some(WsEvent::Pong(p)) => assert_eq!(p, b"hb"),
            other => panic!("{other:?}"),
        }
        // Idle recv_timeout expires cleanly and is retryable.
        assert_eq!(conn.recv_timeout(Duration::from_millis(50)).unwrap(), None);
        conn.close(1000, "bye").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn ws_upgrade_rejected_status() {
        let (addr, server) = http_server(
            b"HTTP/1.1 401 Unauthorized\r\nRetry-After: 30\r\nContent-Length: 0\r\n\r\n".to_vec(),
        );
        let err = connect_ws(
            &cfg(),
            &format!("ws://127.0.0.1:{}/relay/host", addr.port()),
            WsConnectOptions {
                role: WsRole::RelayHost,
                bearer: Some("rhc_test"),
                subprotocol: Some(RELAY_HOST_SUBPROTOCOL),
                timeout: Duration::from_secs(5),
                use_proxy: false,
                require_tls: true,
            },
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(err.http_status(), Some(401));
        assert_eq!(err.retry_after_secs(), Some(30));
    }

    #[test]
    fn direct_roundtrip_and_gate() {
        let listener = bind_direct("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(bind_direct("0.0.0.0:0".parse().unwrap()).is_err());
        let server = thread::spawn(move || {
            // 1: good direct client.
            let (s, _) = listener.accept().unwrap();
            let mut conn = accept_direct(s, Duration::from_secs(5)).unwrap();
            match conn.recv().unwrap() {
                WsEvent::Binary(b) => conn.send_binary(&b).unwrap(),
                other => panic!("{other:?}"),
            }
            // 2: browser-like Origin header -> zero-byte refusal.
            let (s, _) = listener.accept().unwrap();
            let err = accept_direct(s, Duration::from_secs(5)).unwrap_err();
            assert!(matches!(err, TransportError::HandshakeRejected(_)));
            // 3: wrong path -> refusal.
            let (s, _) = listener.accept().unwrap();
            let err = accept_direct(s, Duration::from_secs(5)).unwrap_err();
            assert!(matches!(err, TransportError::HandshakeRejected(_)));
        });
        let mut conn = connect_direct(&cfg(), addr, Duration::from_secs(5)).unwrap();
        conn.send_binary(&[9, 8, 7]).unwrap();
        match conn.recv().unwrap() {
            WsEvent::Binary(b) => assert_eq!(b, vec![9, 8, 7]),
            other => panic!("{other:?}"),
        }
        drop(conn);

        for raw in [
            format!(
                "GET {DIRECT_CHANNEL_PATH} HTTP/1.1\r\nHost: x\r\nOrigin: http://evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            ),
            "GET /other HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                .to_string(),
        ] {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all(raw.as_bytes()).unwrap();
            let mut buf = [0u8; 64];
            // Zero bytes back: immediate EOF.
            assert_eq!(s.read(&mut buf).unwrap(), 0);
        }
        server.join().unwrap();
    }

    #[test]
    fn url_parsing() {
        let u = parse_url("wss://hub.example/relay/client?host=42", &["ws", "wss"]).unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.path_and_query.as_str()),
            ("hub.example", 443, "/relay/client?host=42")
        );
        let u = parse_url("ws://[fd7a::1]:41920/runner/v1/channel", &["ws"]).unwrap();
        assert_eq!(u.host, "fd7a::1");
        assert_eq!(u.host_header(), "[fd7a::1]:41920");
        assert!(parse_url("https://user@hub.example/", &["https"]).is_err());
        assert!(parse_url("https://hub.example/#frag", &["https"]).is_err());
        assert!(parse_url("ftp://hub.example/", &["https"]).is_err());
    }
}
