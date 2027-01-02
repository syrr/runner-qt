//! P1/P2 hub + companion v1 skeleton (platform-independent).
//!
//! Scope and honesty boundaries
//! -----------------------------
//! This module is *not wired in yet*: `lib.rs` does not declare
//! it (integration is a later, separately reviewed step), so
//! nothing here runs in the shipped client and the current
//! delegate-only behaviour is unchanged. It contains only pure
//! types, wire-shape builders/parsers and state machines based
//! on `docs/protocol/02-hub-companion.md` (which itself is
//! derived from the upstream snapshot cited there), plus the
//! attach/status shapes from 01/03. The only dependency is
//! `serde_json` (manual `Value` handling; no serde derive, no
//! base64 crate, no async, no sockets, no filesystem).
//!
//! Deliberately absent / placeholder-only:
//! * No real credentials are stored or generated. Enrollment
//!   credentials, identity private keys and client keys are
//!   represented by opaque [`CredentialRef`]/[`SecretKeyHandle`]
//!   references into a future secret store; parsers validate
//!   wire formats and then *drop* the secret material.
//! * No cryptography. Noise IK / XXpsk3 and CPace exist only as
//!   traits ([`NoiseHandshake`], [`TransportCipher`],
//!   [`CPace`]); the sole provided implementation,
//!   [`UnimplementedCrypto`], always errors. Nothing here may
//!   be presented as providing confidentiality or authenticity
//!   until a real, vector-tested implementation lands.
//! * No transport: HTTP RPC, WebSocket upgrade, relay sockets,
//!   timers and persistence are represented as *effects*
//!   returned by the state machines for a future driver to run.
//!   All clocks are injected (`now_secs`/`now_ms` parameters).
//! * `installationProofV1` is not modelled: it does not exist
//!   in the documented snapshot (02 §10, unverified upstream).
//!
//! Target compatibility: the official hub relay
//! (`runner.yeelinks.com.cn`) and companion v1 as spoken by
//! the iOS Runner15 client (`client:"ios"`, versions `[1]`);
//! see [`assess_runner15`].

#![allow(dead_code)]

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

// ---------------------------------------------------------------------
// Constants (02 §11)
// ---------------------------------------------------------------------

pub const DEFAULT_ORIGIN: &str = "https://runner.yeelinks.com.cn";
pub const RELAY_HOST_SUBPROTOCOL: &str = "runner-relay.v1";
pub const RELAY_CLIENT_SUBPROTOCOL: &str = "runner-client.v1";
pub const COMPANION_VERSION: u64 = 1;
pub const DEFAULT_DIRECT_PORT: u16 = 41920;
pub const DIRECT_CHANNEL_PATH: &str = "/runner/v1/channel";

pub const RPC_TIMEOUT_SECS: u64 = 15;
pub const RPC_MAX_RESPONSE_BYTES: usize = 128 * 1024;
pub const MAX_CONTROL_BYTES: usize = 64 * 1024;
pub const MAX_FRAME_BYTES: usize = 65_536;
pub const MAX_RELAY_HOST_FRAME_BYTES: usize = MAX_FRAME_BYTES + 4;
pub const MAX_COMPANION_MESSAGE_BYTES: usize = 1024 * 1024;
pub const MAX_RECORD_BODY_BYTES: usize = 65_518;
pub const RECORD_INITIAL_CREDIT: u64 = 512 * 1024;
pub const RECORD_CREDIT_RETURN_THRESHOLD: u64 = 64 * 1024;
pub const RECORD_MAX_IN_FLIGHT: u64 = 768 * 1024;
pub const MAX_CHANNELS_PER_POOL: usize = 16;
pub const HANDSHAKE_TIMEOUT_SECS: u64 = 30;
pub const PRESENCE_IDLE_PING_SECS: u64 = 10;
pub const PRESENCE_PONG_TIMEOUT_SECS: u64 = 5;
pub const PRESENCE_PROBE_TIMEOUT_SECS: u64 = 3;
pub const PRESENCE_CONNECTING_TIMEOUT_SECS: u64 = 10;
pub const DIRECTORY_CACHE_SECS: u64 = 5;
pub const DIRECTORY_CACHE_RATE_LIMITED_SECS: u64 = 60;
pub const LAN_DIAL_TIMEOUT_SECS: u64 = 2;
pub const TAILSCALE_DIAL_TIMEOUT_SECS: u64 = 3;
pub const RELAY_HEAD_START_MS: u64 = 500;
pub const PIN_LENGTH: usize = 6;
pub const PIN_MAX_FAILURES: u32 = 5;
pub const PAIRING_WINDOW_TTL_SECS: u64 = 300;
pub const PAIRING_WINDOW_MAX_FAILURES: u32 = 5;
pub const LINGER_SECS: u64 = 60;
pub const LINGER_BUFFER_BYTES: usize = 256 * 1024;

pub const PROLOGUE_PAIR_PIN: &str = "runner-pair-v1";
pub const PROLOGUE_PAIR_LINK: &str = "runner-pair-link-v1";
pub const PROLOGUE_CONNECT_IK: &str = "runner-connect-v1";
pub const NOISE_PATTERN_IK: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
pub const NOISE_PATTERN_XXPSK3: &str = "Noise_XXpsk3_25519_ChaChaPoly_SHA256";

// ---------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubError {
    InvalidOrigin(String),
    InvalidRelayUrl(String),
    InvalidField(&'static str),
    MissingField(&'static str),
    InvalidFingerprint,
    InvalidCredentialFormat,
    InvalidMessage(String),
    MessageTooLarge(usize),
    UnsupportedVersion,
    UnknownRequest(String),
    NotAttached(String),
    InvalidTransition(&'static str),
    CryptoNotImplemented(&'static str),
    CryptoFailed(&'static str),
    RouteUnavailable(&'static str),
}

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HubError::InvalidOrigin(m) => write!(f, "invalid origin: {m}"),
            HubError::InvalidRelayUrl(m) => write!(f, "invalid relay url: {m}"),
            HubError::InvalidField(n) => write!(f, "invalid field: {n}"),
            HubError::MissingField(n) => write!(f, "missing field: {n}"),
            HubError::InvalidFingerprint => write!(f, "invalid fingerprint"),
            HubError::InvalidCredentialFormat => {
                write!(f, "invalid enrollment credential format")
            }
            HubError::InvalidMessage(m) => write!(f, "invalid message: {m}"),
            HubError::MessageTooLarge(n) => write!(f, "message too large: {n} bytes"),
            HubError::UnsupportedVersion => write!(f, "unsupported companion version"),
            HubError::UnknownRequest(t) => write!(f, "unknown request type: {t}"),
            HubError::NotAttached(s) => {
                write!(f, "attach the terminal before sending input: {s}")
            }
            HubError::InvalidTransition(m) => write!(f, "invalid transition: {m}"),
            HubError::CryptoNotImplemented(w) => {
                write!(f, "crypto not implemented in skeleton: {w}")
            }
            HubError::CryptoFailed(w) => write!(f, "crypto operation failed: {w}"),
            HubError::RouteUnavailable(w) => write!(f, "route unavailable: {w}"),
        }
    }
}
impl std::error::Error for HubError {}

pub type HubResult<T> = Result<T, HubError>;

// ---------------------------------------------------------------------
// Small pure helpers: base64, percent-coding, redaction
// ---------------------------------------------------------------------

const B64: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding (companion terminal bytes).
pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

fn b64_value(c: u8, urlsafe: bool) -> Option<u32> {
    match c {
        b'A'..=b'Z' => Some((c - b'A') as u32),
        b'a'..=b'z' => Some((c - b'a' + 26) as u32),
        b'0'..=b'9' => Some((c - b'0' + 52) as u32),
        b'+' if !urlsafe => Some(62),
        b'/' if !urlsafe => Some(63),
        b'-' if urlsafe => Some(62),
        b'_' if urlsafe => Some(63),
        _ => None,
    }
}

fn b64_decode_inner(s: &str, urlsafe: bool) -> HubResult<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut vals: Vec<u32> = Vec::with_capacity(bytes.len());
    let mut padding = 0usize;
    for &c in bytes {
        if c == b'=' {
            padding += 1;
            continue;
        }
        if padding > 0 {
            return Err(HubError::InvalidMessage("base64 data after padding".into()));
        }
        vals.push(b64_value(c, urlsafe)
            .ok_or_else(|| HubError::InvalidMessage("invalid base64".into()))?);
    }
    if padding > 2 || (vals.len() + padding) % 4 == 1 {
        return Err(HubError::InvalidMessage("invalid base64 length".into()));
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4 + 3);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for i in 0..4 {
            n = (n << 6) | chunk.get(i).copied().unwrap_or(0);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 { out.push((n >> 8) as u8); }
        if chunk.len() > 3 { out.push(n as u8); }
    }
    Ok(out)
}

pub fn b64_decode(s: &str) -> HubResult<Vec<u8>> { b64_decode_inner(s, false) }
pub fn b64url_decode(s: &str) -> HubResult<Vec<u8>> { b64_decode_inner(s, true) }

pub fn b64url_encode(data: &[u8]) -> String {
    b64_encode(data).replace('+', "-").replace('/', "_").trim_end_matches('=').to_string()
}

fn percent_decode(s: &str) -> HubResult<String> {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() {
                return Err(HubError::InvalidMessage("truncated percent escape".into()));
            }
            let hex = std::str::from_utf8(&b[i + 1..i + 3])
                .map_err(|_| HubError::InvalidMessage("bad percent escape".into()))?;
            out.push(u8::from_str_radix(hex, 16)
                .map_err(|_| HubError::InvalidMessage("bad percent escape".into()))?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| HubError::InvalidMessage("percent-decoded value is not UTF-8".into()))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~') {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

/// Scrub enrollment credentials and pairing-link secrets from a
/// string before logging (02 §3.1 `redact()`).
pub fn redact(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        // Earliest of "rhc_<token>" and a pairing-link
        // "?k=<token>"/"&k=<token>" (not any bare "k=").
        let rhc = rest.find("rhc_");
        let k = ["?k=", "&k="].iter().filter_map(|p| rest.find(p))
            .min().map(|i| i + 1);
        let (idx, prefix_len) = match (rhc, k) {
            (Some(a), Some(b)) if b < a => (b, 2),
            (Some(a), _) => (a, 4),
            (None, Some(b)) => (b, 2),
            (None, None) => break,
        };
        out.push_str(&rest[..idx]);
        out.push_str(&rest[idx..idx + prefix_len]);
        out.push_str("<redacted>");
        let tail = &rest[idx + prefix_len..];
        let end = tail.find(|c: char| !(c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '+' | '/' | '=' | '.')))
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------
// Origin / relay URL validation (02 §2, remote/origin.rs)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub scheme: String, // "https", or "http" for localhost only
    pub host: String,
    pub port: Option<u16>,
}

impl Origin {
    pub fn parse(raw: &str) -> HubResult<Origin> {
        let (scheme, rest) = raw.split_once("://")
            .ok_or_else(|| HubError::InvalidOrigin("missing scheme".into()))?;
        if scheme != "https" && scheme != "http" {
            return Err(HubError::InvalidOrigin(format!("scheme {scheme}")));
        }
        if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
            return Err(HubError::InvalidOrigin(
                "path/userinfo/query/fragment not allowed".into()));
        }
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() => {
                let port: u16 = p.parse().map_err(|_| {
                    HubError::InvalidOrigin("bad port".into()) })?;
                if port == 0 {
                    return Err(HubError::InvalidOrigin("port 0".into()));
                }
                (h.to_string(), Some(port))
            }
            _ => (rest.to_string(), None),
        };
        if host.is_empty() || host.contains(char::is_whitespace) {
            return Err(HubError::InvalidOrigin("empty/whitespace host".into()));
        }
        if scheme == "http" && host != "localhost" && host != "127.0.0.1" {
            return Err(HubError::InvalidOrigin(
                "http only allowed for localhost/127.0.0.1".into()));
        }
        Ok(Origin { scheme: scheme.to_string(), host, port })
    }

    pub fn default_hub() -> Origin {
        Origin::parse(DEFAULT_ORIGIN).expect("constant origin is valid")
    }

    pub fn as_str(&self) -> String {
        match self.port {
            Some(p) => format!("{}://{}:{}", self.scheme, self.host, p),
            None => format!("{}://{}", self.scheme, self.host),
        }
    }

    fn effective_port(&self) -> u16 {
        self.port.unwrap_or(if self.scheme == "https" { 443 } else { 80 })
    }

    /// `relayUrl` from PollEnrollment: same host/port as the
    /// origin, wss (ws only for a localhost http origin), path
    /// exactly `/relay/host`, no query/fragment (02 §3.2 step 4).
    pub fn validate_relay_host_url(&self, url: &str) -> HubResult<()> {
        let (scheme, rest) = url.split_once("://")
            .ok_or_else(|| HubError::InvalidRelayUrl("missing scheme".into()))?;
        let want = if self.scheme == "https" { "wss" } else { "ws" };
        if scheme != want {
            return Err(HubError::InvalidRelayUrl(format!("scheme {scheme}")));
        }
        let (authority, path) = rest.split_once('/')
            .ok_or_else(|| HubError::InvalidRelayUrl("missing path".into()))?;
        if format!("/{path}") != "/relay/host" {
            return Err(HubError::InvalidRelayUrl(format!("path /{path}")));
        }
        if authority.contains('@') {
            return Err(HubError::InvalidRelayUrl("userinfo not allowed".into()));
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p.parse::<u16>().map_err(|_| {
                HubError::InvalidRelayUrl("bad port".into()) })?)),
            None => (authority, None),
        };
        let port = port.unwrap_or(443);
        if host != self.host || port != self.effective_port() {
            return Err(HubError::InvalidRelayUrl(
                "relay host/port differs from origin".into()));
        }
        Ok(())
    }

    pub fn relay_host_url(&self) -> String {
        let scheme = if self.scheme == "https" { "wss" } else { "ws" };
        match self.port {
            Some(p) => format!("{scheme}://{}:{p}/relay/host", self.host),
            None => format!("{scheme}://{}/relay/host", self.host),
        }
    }

    pub fn relay_client_url(&self, relay_host_id: u64) -> String {
        let scheme = if self.scheme == "https" { "wss" } else { "ws" };
        match self.port {
            Some(p) => format!(
                "{scheme}://{}:{p}/relay/client?host={relay_host_id}", self.host),
            None => format!("{scheme}://{}/relay/client?host={relay_host_id}", self.host),
        }
    }

    /// Verification URIs must be same-origin with the hub.
    pub fn validate_same_origin_uri(&self, uri: &str) -> HubResult<()> {
        let prefix = format!("{}://{}", self.scheme, self.host);
        let rest = uri.strip_prefix(&prefix)
            .ok_or_else(|| HubError::InvalidOrigin("uri is not same-origin".into()))?;
        // After the host must come end, ':', '/', '?' or '#'
        // (so "runner.yeelinks.com.cn.evil.example" is rejected),
        // and an explicit port must match.
        match rest.chars().next() {
            None => Ok(()),
            Some('/') | Some('?') | Some('#') => {
                if self.port.is_some() {
                    Err(HubError::InvalidOrigin("uri port missing".into()))
                } else { Ok(()) }
            }
            Some(':') => {
                let digits: String = rest[1..].chars()
                    .take_while(|c| c.is_ascii_digit()).collect();
                let port: u16 = digits.parse().map_err(|_| {
                    HubError::InvalidOrigin("bad uri port".into()) })?;
                if port == self.effective_port() { Ok(()) } else {
                    Err(HubError::InvalidOrigin("uri port differs".into()))
                }
            }
            _ => Err(HubError::InvalidOrigin("uri host differs".into())),
        }
    }
}

// ---------------------------------------------------------------------
// Identity placeholders (02 §3.1) — no secret material is held
// ---------------------------------------------------------------------

/// Host/client fingerprint: first 10 bytes of SHA-256(public
/// key), lowercase hex in 4-char groups (`300c 9c96 …`, 24
/// chars). The hash itself needs a crypto implementation, so
/// this type only *validates and carries* the formatted value;
/// deriving it from a public key is future work.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Fingerprint(String);

impl Fingerprint {
    pub fn parse(s: &str) -> HubResult<Fingerprint> {
        let groups: Vec<&str> = s.split(' ').collect();
        let ok = groups.len() == 5 && groups.iter().all(|g| {
            g.len() == 4 && g.chars().all(|c| c.is_ascii_hexdigit()
                && !c.is_ascii_uppercase())
        });
        if !ok { return Err(HubError::InvalidFingerprint); }
        Ok(Fingerprint(s.to_string()))
    }

    /// Pairing-link `fp` form: 20 compact hex chars.
    pub fn from_compact_hex(s: &str) -> HubResult<Fingerprint> {
        if s.len() != 20 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(HubError::InvalidFingerprint);
        }
        let lower = s.to_ascii_lowercase();
        let grouped: Vec<&str> = (0..5).map(|i| &lower[i * 4..i * 4 + 4]).collect();
        Ok(Fingerprint(grouped.join(" ")))
    }

    pub fn as_str(&self) -> &str { &self.0 }
    pub fn compact_hex(&self) -> String { self.0.replace(' ', "") }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
}

/// `rhc_` + 43 chars of `[A-Za-z0-9_-]` (02 §3.1).
pub fn valid_credential_format(s: &str) -> bool {
    s.len() == 47 && s.starts_with("rhc_")
        && s[4..].chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Opaque reference to an enrollment credential held by a
/// future secret store. The credential value itself never
/// enters this module's state; `Debug` is redacted by design.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialRef(String);

impl CredentialRef {
    /// `store_key` names the secret-store entry (e.g. the
    /// origin), never the credential value.
    pub fn new(store_key: impl Into<String>) -> CredentialRef {
        CredentialRef(store_key.into())
    }
    pub fn store_key(&self) -> &str { &self.0 }
}
impl fmt::Debug for CredentialRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CredentialRef(<redacted:{}>)", self.0)
    }
}

/// Opaque reference to a private key in a future secret store.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKeyHandle(String);
impl SecretKeyHandle {
    pub fn new(store_key: impl Into<String>) -> SecretKeyHandle {
        SecretKeyHandle(store_key.into())
    }
    pub fn store_key(&self) -> &str { &self.0 }
}
impl fmt::Debug for SecretKeyHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretKeyHandle(<redacted:{}>)", self.0)
    }
}

/// A 32-byte X25519 *public* key (public material, safe to hold).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicKey32(pub [u8; 32]);

impl PublicKey32 {
    pub fn from_b64(s: &str) -> HubResult<PublicKey32> {
        let bytes = b64_decode(s)?;
        let arr: [u8; 32] = bytes.try_into()
            .map_err(|_| HubError::InvalidField("hostKey"))?;
        Ok(PublicKey32(arr))
    }
    pub fn to_b64(&self) -> String { b64_encode(&self.0) }
}

/// Host identity as this skeleton can represent it: public key
/// + fingerprint + a handle to the private key. Generation and
/// fingerprint derivation require the future crypto layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostIdentity {
    /// No identity provisioned yet.
    Unprovisioned,
    Provisioned {
        public_key: PublicKey32,
        fingerprint: Fingerprint,
        private_key: SecretKeyHandle,
    },
}

impl HostIdentity {
    pub fn fingerprint(&self) -> Option<&Fingerprint> {
        match self {
            HostIdentity::Provisioned { fingerprint, .. } => Some(fingerprint),
            HostIdentity::Unprovisioned => None,
        }
    }
}

/// Per-host client key placeholder (02 §3.1): one key pair per
/// paired host, with the host public key pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientKeyRef {
    pub host_fingerprint: Fingerprint,
    pub pinned_host_public_key: PublicKey32,
    pub private_key: SecretKeyHandle,
}

/// Future secret-store boundary. Implementations must use the
/// OS store (Keychain / Credential Manager / 0600 files, 02 §7);
/// this skeleton ships no implementation.
pub trait SecretStore {
    fn load_credential(&self, origin: &Origin) -> HubResult<Option<CredentialRef>>;
    fn store_credential(&mut self, origin: &Origin,
                        credential_value: &str) -> HubResult<CredentialRef>;
    fn delete_credential(&mut self, origin: &Origin) -> HubResult<()>;
    fn load_host_identity(&self) -> HubResult<HostIdentity>;
    fn load_client_key(&self, host: &Fingerprint) -> HubResult<Option<ClientKeyRef>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub username: String,
    pub display_name: String,
}

impl Account {
    pub fn from_json(v: &Value) -> HubResult<Account> {
        Ok(Account {
            username: req_str(v, "username")?.to_string(),
            display_name: opt_str(v, "displayName").unwrap_or_default().to_string(),
        })
    }
    pub fn to_json(&self) -> Value {
        json!({"username": self.username, "displayName": self.display_name})
    }
}

/// `HostInfo` (02 §4.1). Mirrors upstream
/// `HostInfo::normalized` (runner-core remote/identity.rs,
/// verified against upstream main 1be9ae61 2027-01-02):
/// every field is trimmed, byte-capped and never empty
/// (empty becomes "unknown"). Sending an empty field --
/// osVersion was "" -- is outside what upstream ever
/// sends and the hub answers StartEnrollment with
/// invalid_argument (boss HP, 2027-01-02).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostInfo {
    pub hostname: String,
    pub platform: String,
    pub arch: String,
    pub os_version: String,
    pub runner_version: String,
}

fn bounded_host_field(value: &str, limit: usize) -> String {
    let value = value.trim();
    if value.is_empty() {
        return "unknown".into();
    }
    let mut end = value.len().min(limit);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].into()
}

impl HostInfo {
    /// Upstream normalisation, byte caps included:
    /// hostname 255, arch 16 (aarch64 -> arm64, other
    /// values lowercased to [a-z0-9_]), osVersion 64,
    /// runnerVersion 32; platform macos/windows, else
    /// linux.
    pub fn normalized(hostname: &str, platform: &str,
                      arch: &str, os_version: &str,
                      version: &str) -> HostInfo {
        HostInfo {
            hostname: bounded_host_field(hostname, 255),
            platform: match platform {
                "macos" => "macos",
                "windows" => "windows",
                _ => "linux",
            }.into(),
            arch: bounded_host_field(
                &if arch == "aarch64" {
                    "arm64".into()
                } else {
                    arch.to_lowercase()
                        .chars()
                        .filter(|c| c.is_ascii_lowercase()
                            || c.is_ascii_digit() || *c == '_')
                        .collect::<String>()
                }, 16),
            os_version: bounded_host_field(os_version, 64),
            runner_version: bounded_host_field(version, 32),
        }
    }
    pub fn validate(&self) -> HubResult<()> {
        for (name, value, limit) in [
            ("hostname", &self.hostname, 255),
            ("platform", &self.platform, 16),
            ("arch", &self.arch, 16),
            ("osVersion", &self.os_version, 64),
            ("runnerVersion", &self.runner_version, 32),
        ] {
            if value.trim().is_empty() {
                return Err(HubError::MissingField(name));
            }
            if value.len() > limit {
                return Err(HubError::InvalidField(name));
            }
        }
        Ok(())
    }
    pub fn to_json(&self) -> Value {
        json!({
            "hostname": self.hostname, "platform": self.platform,
            "arch": self.arch, "osVersion": self.os_version,
            "runnerVersion": self.runner_version,
        })
    }
    pub fn from_json(v: &Value) -> HubResult<HostInfo> {
        // Tolerant reader: missing/empty fields normalise
        // to "unknown" exactly as upstream's sender would
        // have produced them.
        Ok(HostInfo::normalized(
            opt_str(v, "hostname").unwrap_or_default(),
            opt_str(v, "platform").unwrap_or_default(),
            opt_str(v, "arch").unwrap_or_default(),
            opt_str(v, "osVersion").unwrap_or_default(),
            opt_str(v, "runnerVersion").unwrap_or_default(),
        ))
    }
}

// JSON field helpers (tolerant reader: unknown fields ignored).
pub(crate) fn opt_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}
pub(crate) fn req_str<'a>(v: &'a Value, key: &'static str) -> HubResult<&'a str> {
    opt_str(v, key).ok_or(HubError::MissingField(key))
}
pub(crate) fn opt_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}
pub(crate) fn opt_bool(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(Value::as_bool)
}

// ---------------------------------------------------------------------
// Hub RPC shapes (02 §2.1): POST {origin}/api/runner_server.v1.{Svc}/{Method}
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct RpcRequest {
    pub url: String,
    pub body: Value,
    /// `Some` = driver must attach `Authorization: Bearer …`
    /// resolved from the secret store at send time.
    pub auth: Option<CredentialRef>,
    pub timeout_secs: u64,
    pub max_response_bytes: usize,
}

fn rpc(origin: &Origin, service: &str, method: &str, body: Value,
       auth: Option<CredentialRef>) -> RpcRequest {
    RpcRequest {
        url: format!("{}/api/runner_server.v1.{service}/{method}", origin.as_str()),
        body, auth,
        timeout_secs: RPC_TIMEOUT_SECS,
        max_response_bytes: RPC_MAX_RESPONSE_BYTES,
    }
}

pub fn start_enrollment_request(origin: &Origin, host: &HostInfo,
                                host_public_key: &PublicKey32) -> HubResult<RpcRequest> {
    host.validate()?;
    Ok(rpc(origin, "HostEnrollmentService", "StartEnrollment",
           json!({"host": host.to_json(), "hostKey": host_public_key.to_b64()}), None))
}

pub fn poll_enrollment_request(origin: &Origin, device_code: &str) -> RpcRequest {
    rpc(origin, "HostEnrollmentService", "PollEnrollment",
        json!({"deviceCode": device_code}), None)
}

pub fn sign_out_host_request(origin: &Origin, auth: CredentialRef) -> RpcRequest {
    rpc(origin, "HostEnrollmentService", "SignOutHost", json!({}), Some(auth))
}

pub fn list_account_hosts_request(origin: &Origin, auth: CredentialRef) -> RpcRequest {
    rpc(origin, "HostClientService", "ListAccountHosts", json!({}), Some(auth))
}

/// Non-200 RPC error body `{"code","message"}`; unknown codes
/// normalise to `unknown` (02 §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcErrorCode {
    InvalidArgument, ResourceExhausted, Unauthenticated,
    Unavailable, Internal, Unknown,
}

impl RpcErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RpcErrorCode::InvalidArgument => "invalid_argument",
            RpcErrorCode::ResourceExhausted => "resource_exhausted",
            RpcErrorCode::Unauthenticated => "unauthenticated",
            RpcErrorCode::Unavailable => "unavailable",
            RpcErrorCode::Internal => "internal",
            RpcErrorCode::Unknown => "unknown",
        }
    }
    pub fn parse(s: &str) -> RpcErrorCode {
        match s {
            "invalid_argument" => RpcErrorCode::InvalidArgument,
            "resource_exhausted" => RpcErrorCode::ResourceExhausted,
            "unauthenticated" => RpcErrorCode::Unauthenticated,
            "unavailable" => RpcErrorCode::Unavailable,
            "internal" => RpcErrorCode::Internal,
            _ => RpcErrorCode::Unknown,
        }
    }
}

pub fn parse_rpc_error(body: &Value) -> (RpcErrorCode, String) {
    (RpcErrorCode::parse(opt_str(body, "code").unwrap_or("")),
     opt_str(body, "message").unwrap_or_default().to_string())
}

#[derive(Clone, PartialEq, Eq)]
pub struct StartEnrollmentResponse {
    /// Polling secret; held only for the enrollment attempt.
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in_secs: u64,
    pub interval_secs: u64,
}
impl fmt::Debug for StartEnrollmentResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartEnrollmentResponse")
            .field("device_code", &"<redacted>")
            .field("user_code", &self.user_code)
            .field("expires_in_secs", &self.expires_in_secs)
            .field("interval_secs", &self.interval_secs)
            .finish_non_exhaustive()
    }
}

pub fn parse_start_enrollment_response(origin: &Origin, v: &Value)
    -> HubResult<StartEnrollmentResponse> {
    let resp = StartEnrollmentResponse {
        device_code: req_str(v, "deviceCode")?.to_string(),
        user_code: req_str(v, "userCode")?.to_string(),
        verification_uri: req_str(v, "verificationUri")?.to_string(),
        verification_uri_complete: req_str(v, "verificationUriComplete")?.to_string(),
        expires_in_secs: opt_u64(v, "expiresIn")
            .ok_or(HubError::MissingField("expiresIn"))?,
        interval_secs: opt_u64(v, "interval")
            .ok_or(HubError::MissingField("interval"))?,
    };
    if resp.device_code.is_empty() || resp.user_code.is_empty()
        || resp.expires_in_secs == 0 || resp.interval_secs == 0 {
        return Err(HubError::InvalidMessage(
            "start response: empty code or non-positive expiry/interval".into()));
    }
    origin.validate_same_origin_uri(&resp.verification_uri)?;
    origin.validate_same_origin_uri(&resp.verification_uri_complete)?;
    Ok(resp)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentPollState { Pending, Denied, Expired, Approved }

impl EnrollmentPollState {
    /// Unknown/`UNSPECIFIED` values are treated as Pending (02 §3.2).
    pub fn parse(s: &str) -> EnrollmentPollState {
        match s {
            "ENROLLMENT_STATE_DENIED" => EnrollmentPollState::Denied,
            "ENROLLMENT_STATE_EXPIRED" => EnrollmentPollState::Expired,
            "ENROLLMENT_STATE_APPROVED" => EnrollmentPollState::Approved,
            _ => EnrollmentPollState::Pending,
        }
    }
}

/// Approved poll payload after validation. The credential value
/// is *not* retained: `credential_format_valid` records that it
/// passed validation, and the driver must hand the raw value
/// straight to the secret store (see `PollParse::Approved`
/// note in [`parse_poll_enrollment_response`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedEnrollment {
    pub host_id: String,
    pub relay_url: String,
    pub account: Account,
    pub claim_expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollParse {
    Pending,
    Denied,
    Expired,
    /// Driver action required: persist `credential_value` via
    /// [`SecretStore::store_credential`] immediately, then feed
    /// the resulting [`CredentialRef`] to the state machine.
    /// This enum is the single place the raw value transits.
    Approved { approved: ApprovedEnrollment, credential_value: String },
}

pub fn parse_poll_enrollment_response(origin: &Origin, v: &Value)
    -> HubResult<PollParse> {
    match EnrollmentPollState::parse(opt_str(v, "state").unwrap_or("")) {
        EnrollmentPollState::Pending => Ok(PollParse::Pending),
        EnrollmentPollState::Denied => Ok(PollParse::Denied),
        EnrollmentPollState::Expired => Ok(PollParse::Expired),
        EnrollmentPollState::Approved => {
            let credential = req_str(v, "credential")?;
            if !valid_credential_format(credential) {
                return Err(HubError::InvalidCredentialFormat);
            }
            let relay_url = req_str(v, "relayUrl")?.to_string();
            origin.validate_relay_host_url(&relay_url)?;
            let host_id = req_str(v, "hostId")?.to_string();
            if host_id.is_empty() { return Err(HubError::MissingField("hostId")); }
            let account = Account::from_json(
                v.get("account").ok_or(HubError::MissingField("account"))?)?;
            let claim = req_str(v, "claimExpiresAt")?.to_string();
            if claim.is_empty() {
                return Err(HubError::MissingField("claimExpiresAt"));
            }
            Ok(PollParse::Approved {
                approved: ApprovedEnrollment {
                    host_id, relay_url, account, claim_expires_at: claim,
                },
                credential_value: credential.to_string(),
            })
        }
    }
}

// ---------------------------------------------------------------------
// Enrollment / host-connection state machine (02 §3.2, §4.1)
// Pure transitions; side effects are returned, never performed.
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoppedReason {
    UpdateRequired, Removed, InUseElsewhere, Denied, Expired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnrollmentState {
    Idle,
    Starting,
    AwaitingApproval {
        user_code: String,
        verification_uri_complete: String,
        interval_secs: u64,
        /// Polling recovery window end (expiresIn + 5 min).
        poll_deadline_secs: u64,
    },
    ConfirmingAccount { approved: ApprovedEnrollment },
    Connecting { approved: ApprovedEnrollment, activated: bool },
    Connected { host_id: String, name: String, account: Account },
    Paused { host_id: String },
    Sleeping { was_connected: bool },
    Stopped { reason: StoppedReason },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnrollmentEvent {
    StartRequested,
    StartSucceeded(StartEnrollmentResponse),
    StartFailed(RpcErrorCode),
    PollPending,
    PollDenied,
    PollExpired,
    /// Credential already persisted by the driver.
    PollApproved(ApprovedEnrollment),
    /// Any validation failure on an APPROVED payload.
    PollApprovedInvalid,
    PollNetworkFailed,
    AccountConfirmed,
    AccountRejected,
    RelayWelcome { host_id: String, name: String, account: Account },
    RelayWelcomeMismatch,
    RelayUpgradeHttp { status: u16, retry_after_secs: Option<u64> },
    RelayClosed { code: u16 },
    RelayNetworkFailed,
    PauseRequested,
    ResumeRequested,
    LogoutRequested,
    ResetIdentityRequested { confirmed: bool },
    RetryRequested,
    Sleep,
    Wake,
    /// Claim deadline passed before first activation.
    ClaimExpired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnrollmentEffect {
    SendStartEnrollment,
    ShowUserCode { user_code: String, verification_uri_complete: String },
    SchedulePoll { after_secs: u64 },
    PersistEnrollment { activated: bool },
    ShowAccountConfirmation { account: Account },
    ConnectRelay,
    DisconnectRelay,
    ScheduleReconnect { after_ms: u64 },
    DeleteLocalEnrollment,
    SendSignOut,
    RegenerateIdentityAndClearTrust,
    ReportStopped { reason: StoppedReason },
    ReportSignOutMayRemainListed,
}

/// Full-jitter backoff cap: `min(1000 << min(attempt,6), 60000)` ms.
/// The driver supplies `jitter` (its RNG) and uses `jitter % cap`.
pub fn reconnect_backoff_cap_ms(attempt: u32) -> u64 {
    (1000u64 << attempt.min(6)).min(60_000)
}
pub fn reconnect_delay_ms(attempt: u32, jitter: u64) -> u64 {
    jitter % reconnect_backoff_cap_ms(attempt)
}

pub struct EnrollmentMachine {
    pub state: EnrollmentState,
    pub confirm_account: bool,
    pub reconnect_attempt: u32,
    /// Injected jitter source value for the next backoff.
    pub jitter: u64,
}

impl EnrollmentMachine {
    pub fn new(confirm_account: bool) -> EnrollmentMachine {
        EnrollmentMachine {
            state: EnrollmentState::Idle, confirm_account,
            reconnect_attempt: 0, jitter: 0,
        }
    }

    fn stopped(&mut self, reason: StoppedReason) -> Vec<EnrollmentEffect> {
        self.state = EnrollmentState::Stopped { reason };
        vec![EnrollmentEffect::ReportStopped { reason }]
    }

    fn backoff(&mut self) -> Vec<EnrollmentEffect> {
        let delay = reconnect_delay_ms(self.reconnect_attempt, self.jitter);
        self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
        vec![EnrollmentEffect::ScheduleReconnect { after_ms: delay }]
    }

    pub fn handle(&mut self, event: EnrollmentEvent, now_secs: u64)
        -> HubResult<Vec<EnrollmentEffect>> {
        use EnrollmentEvent as E;
        use EnrollmentState as S;
        match (&self.state, event) {
            (S::Idle, E::StartRequested)
            | (S::Stopped { .. }, E::RetryRequested) => {
                self.state = S::Starting;
                Ok(vec![EnrollmentEffect::SendStartEnrollment])
            }
            (S::Starting, E::StartSucceeded(resp)) => {
                let deadline = now_secs + resp.expires_in_secs + 300;
                let fx = vec![
                    EnrollmentEffect::ShowUserCode {
                        user_code: resp.user_code.clone(),
                        verification_uri_complete:
                            resp.verification_uri_complete.clone(),
                    },
                    EnrollmentEffect::SchedulePoll { after_secs: resp.interval_secs },
                ];
                self.state = S::AwaitingApproval {
                    user_code: resp.user_code,
                    verification_uri_complete: resp.verification_uri_complete,
                    interval_secs: resp.interval_secs,
                    poll_deadline_secs: deadline,
                };
                Ok(fx)
            }
            (S::Starting, E::StartFailed(code)) => Ok(match code {
                // resource_exhausted: retry later from Idle.
                RpcErrorCode::ResourceExhausted => {
                    self.state = S::Idle;
                    vec![EnrollmentEffect::ScheduleReconnect { after_ms: 60_000 }]
                }
                RpcErrorCode::InvalidArgument => self.stopped(StoppedReason::UpdateRequired),
                _ => { self.state = S::Idle; self.backoff() }
            }),
            (S::AwaitingApproval { interval_secs, poll_deadline_secs, .. },
             E::PollPending) => {
                let (interval, deadline) = (*interval_secs, *poll_deadline_secs);
                if now_secs > deadline {
                    Ok(self.stopped(StoppedReason::Expired))
                } else {
                    Ok(vec![EnrollmentEffect::SchedulePoll { after_secs: interval }])
                }
            }
            (S::AwaitingApproval { interval_secs, .. }, E::PollNetworkFailed) => {
                // Polling tolerates network failure with retry.
                Ok(vec![EnrollmentEffect::SchedulePoll { after_secs: *interval_secs }])
            }
            (S::AwaitingApproval { .. }, E::PollDenied) =>
                Ok(self.stopped(StoppedReason::Denied)),
            (S::AwaitingApproval { .. }, E::PollExpired) =>
                Ok(self.stopped(StoppedReason::Expired)),
            (S::AwaitingApproval { .. }, E::PollApprovedInvalid) =>
                Ok(self.stopped(StoppedReason::UpdateRequired)),
            (S::AwaitingApproval { .. }, E::PollApproved(approved)) => {
                let mut fx = vec![EnrollmentEffect::PersistEnrollment {
                    activated: false }];
                if self.confirm_account {
                    fx.push(EnrollmentEffect::ShowAccountConfirmation {
                        account: approved.account.clone() });
                    self.state = S::ConfirmingAccount { approved };
                } else {
                    fx.push(EnrollmentEffect::ConnectRelay);
                    self.state = S::Connecting { approved, activated: false };
                }
                Ok(fx)
            }
            (S::ConfirmingAccount { approved }, E::AccountConfirmed) => {
                let approved = approved.clone();
                self.state = S::Connecting { approved, activated: false };
                Ok(vec![EnrollmentEffect::ConnectRelay])
            }
            (S::ConfirmingAccount { .. }, E::AccountRejected) => {
                self.state = S::Idle;
                Ok(vec![EnrollmentEffect::DisconnectRelay,
                        EnrollmentEffect::DeleteLocalEnrollment,
                        EnrollmentEffect::SendSignOut])
            }
            (S::Connecting { approved, .. }, E::RelayWelcome {
                host_id, name, account }) => {
                if host_id != approved.host_id {
                    return Ok(self.stopped(StoppedReason::UpdateRequired));
                }
                self.reconnect_attempt = 0;
                self.state = S::Connected { host_id, name, account };
                Ok(vec![EnrollmentEffect::PersistEnrollment { activated: true }])
            }
            (S::Connecting { .. }, E::RelayWelcomeMismatch) =>
                Ok(self.stopped(StoppedReason::UpdateRequired)),
            (S::Connecting { .. } | S::Connected { .. },
             E::RelayUpgradeHttp { status, retry_after_secs }) => Ok(match status {
                400 | 403 => self.stopped(StoppedReason::UpdateRequired),
                401 => self.stopped(StoppedReason::Removed),
                429 => vec![EnrollmentEffect::ScheduleReconnect {
                    after_ms: retry_after_secs.unwrap_or(60) * 1000 }],
                _ => self.backoff(),
            }),
            (S::Connecting { .. } | S::Connected { .. },
             E::RelayClosed { code }) => Ok(match code {
                4001 => self.stopped(StoppedReason::InUseElsewhere),
                4003 => self.stopped(StoppedReason::Removed),
                // Server restart: reconnect after 1–10 s.
                1012 => vec![EnrollmentEffect::ScheduleReconnect {
                    after_ms: 1000 + self.jitter % 9000 }],
                _ => self.backoff(),
            }),
            (S::Connecting { .. } | S::Connected { .. }, E::RelayNetworkFailed) =>
                Ok(self.backoff()),
            (S::Connected { host_id, .. }, E::PauseRequested) => {
                let host_id = host_id.clone();
                self.state = S::Paused { host_id };
                Ok(vec![EnrollmentEffect::DisconnectRelay])
            }
            (S::Paused { host_id }, E::ResumeRequested) => {
                let approved = ApprovedEnrollment {
                    host_id: host_id.clone(), relay_url: String::new(),
                    account: Account { username: String::new(),
                                       display_name: String::new() },
                    claim_expires_at: String::new(),
                };
                self.state = S::Connecting { approved, activated: true };
                Ok(vec![EnrollmentEffect::ConnectRelay])
            }
            (_, E::LogoutRequested) => {
                self.state = S::Idle;
                Ok(vec![EnrollmentEffect::DisconnectRelay,
                        EnrollmentEffect::DeleteLocalEnrollment,
                        EnrollmentEffect::SendSignOut])
            }
            (_, E::ResetIdentityRequested { confirmed: true }) => {
                self.state = S::Idle;
                Ok(vec![EnrollmentEffect::DisconnectRelay,
                        EnrollmentEffect::DeleteLocalEnrollment,
                        EnrollmentEffect::SendSignOut,
                        EnrollmentEffect::RegenerateIdentityAndClearTrust])
            }
            (_, E::ResetIdentityRequested { confirmed: false }) =>
                Err(HubError::InvalidTransition(
                    "identity reset requires explicit confirmation")),
            (S::Connecting { activated: false, .. }, E::ClaimExpired) => {
                self.state = S::Idle;
                Ok(vec![EnrollmentEffect::DisconnectRelay,
                        EnrollmentEffect::DeleteLocalEnrollment])
            }
            (S::Connected { .. } | S::Connecting { .. }, E::Sleep) => {
                self.state = S::Sleeping { was_connected: true };
                Ok(vec![EnrollmentEffect::DisconnectRelay])
            }
            (S::Sleeping { was_connected: true }, E::Wake) => {
                // Driver re-enters Connecting with the saved record.
                self.state = S::Idle;
                Ok(vec![EnrollmentEffect::ConnectRelay])
            }
            _ => Err(HubError::InvalidTransition(
                "event not valid in current enrollment state")),
        }
    }

    /// A connection that survived ≥60 s resets the attempt count.
    pub fn note_connection_survived(&mut self, secs: u64) {
        if secs >= 60 { self.reconnect_attempt = 0; }
    }
}

// ---------------------------------------------------------------------
// Host presence heartbeat (02 §4.1)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceState { Disconnected, Connecting, Online, Sleeping }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceEffect { SendPing, DeclareDead, WelcomeTimedOut }

pub struct PresenceMachine {
    pub state: PresenceState,
    connecting_since: u64,
    last_frame_at: u64,
    last_ping_at: Option<u64>,
    probe_deadline: Option<u64>,
}

impl PresenceMachine {
    pub fn new() -> PresenceMachine {
        PresenceMachine {
            state: PresenceState::Disconnected, connecting_since: 0,
            last_frame_at: 0, last_ping_at: None, probe_deadline: None,
        }
    }
    pub fn begin_connect(&mut self, now: u64) {
        self.state = PresenceState::Connecting;
        self.connecting_since = now;
        self.last_frame_at = now;
        self.last_ping_at = None;
        self.probe_deadline = None;
    }
    pub fn on_welcome(&mut self, now: u64) {
        self.state = PresenceState::Online;
        self.last_frame_at = now;
    }
    /// Any inbound frame (Pong or other) refreshes liveness.
    pub fn on_frame(&mut self, now: u64) {
        self.last_frame_at = now;
        self.probe_deadline = None;
    }
    /// Network change / wake: probe immediately, 3 s budget.
    pub fn probe(&mut self, now: u64) -> Option<PresenceEffect> {
        if self.state != PresenceState::Online { return None; }
        self.probe_deadline = Some(now + PRESENCE_PROBE_TIMEOUT_SECS);
        self.last_ping_at = Some(now);
        Some(PresenceEffect::SendPing)
    }
    pub fn sleep(&mut self) { self.state = PresenceState::Sleeping; }
    pub fn disconnect(&mut self) { self.state = PresenceState::Disconnected; }

    pub fn tick(&mut self, now: u64) -> Option<PresenceEffect> {
        match self.state {
            PresenceState::Connecting => {
                if now.saturating_sub(self.connecting_since)
                    >= PRESENCE_CONNECTING_TIMEOUT_SECS {
                    self.state = PresenceState::Disconnected;
                    Some(PresenceEffect::WelcomeTimedOut)
                } else { None }
            }
            PresenceState::Online => {
                if let Some(deadline) = self.probe_deadline {
                    if now >= deadline {
                        self.state = PresenceState::Disconnected;
                        return Some(PresenceEffect::DeclareDead);
                    }
                    return None;
                }
                if let Some(ping_at) = self.last_ping_at {
                    if self.last_frame_at <= ping_at
                        && now.saturating_sub(ping_at) >= PRESENCE_PONG_TIMEOUT_SECS {
                        self.state = PresenceState::Disconnected;
                        return Some(PresenceEffect::DeclareDead);
                    }
                }
                if now.saturating_sub(self.last_frame_at) >= PRESENCE_IDLE_PING_SECS
                    && self.last_ping_at.map_or(true, |p| p <= self.last_frame_at) {
                    self.last_ping_at = Some(now);
                    return Some(PresenceEffect::SendPing);
                }
                None
            }
            _ => None,
        }
    }
}
impl Default for PresenceMachine { fn default() -> Self { Self::new() } }

// ---------------------------------------------------------------------
// Relay control frames (02 §2.2, host side text frames)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlFrame {
    Hello { host: HostInfo, features: Vec<String> },
    Welcome { host_id: String, name: String, account: Account },
    ChannelOpen { channel: u32 },
    ChannelClosed { channel: u32 },
    CloseChannel { channel: u32 },
    /// Unknown `type`: forward-compatible, must be ignored.
    Unknown { frame_type: String },
}

pub fn build_control_hello(host: &HostInfo) -> Value {
    json!({"type": "hello", "host": host.to_json(), "features": ["channels"]})
}
pub fn build_control_close_channel(channel: u32) -> Value {
    json!({"type": "closeChannel", "channel": channel})
}

pub fn parse_control_frame(text: &str) -> HubResult<ControlFrame> {
    if text.len() > MAX_CONTROL_BYTES {
        return Err(HubError::MessageTooLarge(text.len()));
    }
    let v: Value = serde_json::from_str(text)
        .map_err(|e| HubError::InvalidMessage(e.to_string()))?;
    let frame_type = opt_str(&v, "type").unwrap_or_default().to_string();
    let channel = |v: &Value| -> HubResult<u32> {
        let n = opt_u64(v, "channel").ok_or(HubError::MissingField("channel"))?;
        if n == 0 || n > u32::MAX as u64 {
            return Err(HubError::InvalidField("channel"));
        }
        Ok(n as u32)
    };
    Ok(match frame_type.as_str() {
        "hello" => ControlFrame::Hello {
            host: HostInfo::from_json(
                v.get("host").ok_or(HubError::MissingField("host"))?)?,
            features: v.get("features").and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string))
                    .collect())
                .unwrap_or_default(),
        },
        "welcome" => ControlFrame::Welcome {
            host_id: req_str(&v, "hostId")?.to_string(),
            name: opt_str(&v, "name").unwrap_or_default().to_string(),
            account: Account::from_json(
                v.get("account").ok_or(HubError::MissingField("account"))?)?,
        },
        "channelOpen" => ControlFrame::ChannelOpen { channel: channel(&v)? },
        "channelClosed" => ControlFrame::ChannelClosed { channel: channel(&v)? },
        "closeChannel" => ControlFrame::CloseChannel { channel: channel(&v)? },
        other => ControlFrame::Unknown { frame_type: other.to_string() },
    })
}

/// Relay binary framing on the host socket: 4-byte big-endian
/// channel number (non-zero) + channel frame.
pub fn wrap_relay_frame(channel: u32, frame: &[u8]) -> HubResult<Vec<u8>> {
    if channel == 0 { return Err(HubError::InvalidField("channel")); }
    if frame.len() > MAX_FRAME_BYTES {
        return Err(HubError::MessageTooLarge(frame.len()));
    }
    let mut out = Vec::with_capacity(4 + frame.len());
    out.extend_from_slice(&channel.to_be_bytes());
    out.extend_from_slice(frame);
    Ok(out)
}
pub fn unwrap_relay_frame(data: &[u8]) -> HubResult<(u32, &[u8])> {
    if data.len() < 4 || data.len() > MAX_RELAY_HOST_FRAME_BYTES {
        return Err(HubError::InvalidMessage("relay frame size".into()));
    }
    let channel = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if channel == 0 { return Err(HubError::InvalidField("channel")); }
    Ok((channel, &data[4..]))
}

/// Client relay close-code mapping (02 §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayClientClose {
    Unauthenticated, NotFound, Offline, ChannelsUnsupported,
    TooManyChannels, RouteClosed,
}
pub fn relay_client_close(code: u16) -> RelayClientClose {
    match code {
        4401 => RelayClientClose::Unauthenticated,
        4404 => RelayClientClose::NotFound,
        4409 => RelayClientClose::Offline,
        4426 => RelayClientClose::ChannelsUnsupported,
        4429 => RelayClientClose::TooManyChannels,
        _ => RelayClientClose::RouteClosed,
    }
}

// ---------------------------------------------------------------------
// ListAccountHosts directory (02 §4.2)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub address: String,
    pub port: u16,
}
impl Endpoint {
    pub fn new(address: impl Into<String>, port: u16) -> HubResult<Endpoint> {
        let address = address.into();
        if address.is_empty() || address.contains("://")
            || address.contains(char::is_whitespace) {
            return Err(HubError::InvalidField("address"));
        }
        if port == 0 { return Err(HubError::InvalidField("port")); }
        Ok(Endpoint { address, port })
    }
    pub fn from_json(v: &Value) -> HubResult<Endpoint> {
        Endpoint::new(req_str(v, "address")?.to_string(),
                      opt_u64(v, "port").unwrap_or(DEFAULT_DIRECT_PORT as u64)
                          .try_into().map_err(|_| HubError::InvalidField("port"))?)
    }
    pub fn to_json(&self) -> Value {
        json!({"address": self.address, "port": self.port})
    }
}

/// One directory row. `id` is always the fingerprint; the hub's
/// numeric id survives only as `relay_host_id` (+ aliases).
/// Local-only fields (`paired`, endpoints, route policy) are
/// never populated from hub data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Computer {
    pub id: Fingerprint,
    pub relay_host_id: Option<u64>,
    pub relay_host_aliases: Vec<u64>,
    pub name: String,
    pub info: Option<HostInfo>,
    pub online: bool,
    pub connected_at: Option<String>,
    pub last_seen_at: Option<String>,
    pub is_self: bool,
    // Local-only below; hub parsing leaves these at defaults.
    pub paired: bool,
    pub lan_endpoint: Option<Endpoint>,
    pub tailscale_endpoint: Option<Endpoint>,
}

/// Parse `Computers{hosts:[…]}`. Any invalid row fails the
/// whole table; hub-supplied local fields are stripped by
/// construction (never read).
pub fn parse_list_account_hosts(v: &Value) -> HubResult<Vec<Computer>> {
    let hosts = v.get("hosts").and_then(Value::as_array)
        .ok_or(HubError::MissingField("hosts"))?;
    let mut out = Vec::with_capacity(hosts.len());
    for row in hosts {
        let numeric_id = req_str(row, "id")?;
        let relay_host_id: u64 = numeric_id.parse()
            .map_err(|_| HubError::InvalidField("id"))?;
        let fingerprint = Fingerprint::parse(req_str(row, "fingerprint")?)?;
        out.push(Computer {
            id: fingerprint,
            relay_host_id: Some(relay_host_id),
            relay_host_aliases: Vec::new(),
            name: opt_str(row, "name").unwrap_or_default().to_string(),
            info: match row.get("info") {
                Some(info) if !info.is_null() => Some(HostInfo::from_json(info)?),
                _ => None,
            },
            online: opt_bool(row, "online").unwrap_or(false),
            connected_at: opt_str(row, "connectedAt").map(str::to_string),
            last_seen_at: opt_str(row, "lastSeenAt").map(str::to_string),
            is_self: opt_bool(row, "self").unwrap_or(false),
            paired: false,
            lan_endpoint: None,
            tailscale_endpoint: None,
        });
    }
    Ok(out)
}

/// Merge hub rows with local knowledge: dedupe by fingerprint
/// (self > online > most recent timestamp > numeric id, other
/// numeric ids become aliases), mark `paired` from the local
/// client-key set, and keep local-only computers (e.g. pure
/// direct pairings) that the hub does not list.
pub fn merge_directory(hub_rows: Vec<Computer>,
                       paired: &BTreeSet<Fingerprint>,
                       local_only: Vec<Computer>) -> Vec<Computer> {
    fn rank(c: &Computer) -> (bool, bool, String, u64) {
        let recent = c.connected_at.clone().into_iter()
            .chain(c.last_seen_at.clone()).max().unwrap_or_default();
        (c.is_self, c.online, recent, c.relay_host_id.unwrap_or(0))
    }
    let mut by_id: BTreeMap<Fingerprint, Computer> = BTreeMap::new();
    for row in hub_rows {
        match by_id.get_mut(&row.id) {
            None => { by_id.insert(row.id.clone(), row); }
            Some(existing) => {
                let (winner, loser) = if rank(&row) > rank(existing) {
                    (row, existing.clone())
                } else {
                    (existing.clone(), row)
                };
                let mut merged = winner;
                let mut aliases = merged.relay_host_aliases.clone();
                aliases.extend(loser.relay_host_aliases.iter().copied());
                if let Some(id) = loser.relay_host_id {
                    if Some(id) != merged.relay_host_id { aliases.push(id); }
                }
                aliases.sort_unstable();
                aliases.dedup();
                merged.relay_host_aliases = aliases;
                *existing = merged;
            }
        }
    }
    for local in local_only {
        by_id.entry(local.id.clone()).or_insert(local);
    }
    let mut out: Vec<Computer> = by_id.into_values().collect();
    for computer in &mut out {
        if paired.contains(&computer.id) { computer.paired = true; }
    }
    // Self first, then online, then name — a presentation
    // choice of this skeleton, not a protocol rule.
    out.sort_by(|a, b| b.is_self.cmp(&a.is_self)
        .then(b.online.cmp(&a.online))
        .then(a.name.cmp(&b.name)));
    out
}

/// Directory cache policy: 5 s, or 60 s after a 429 (02 §4.2).
pub fn directory_cache_ttl_secs(rate_limited: bool) -> u64 {
    if rate_limited { DIRECTORY_CACHE_RATE_LIMITED_SECS } else { DIRECTORY_CACHE_SECS }
}

// ---------------------------------------------------------------------
// Companion v1: version + features negotiation (02 §8.1)
// ---------------------------------------------------------------------

/// Negotiate against the host's supported range {1}: highest
/// common version, or `None` (host replies
/// `error{unsupportedVersion}` and closes).
pub fn negotiate_version(client_versions: &[u64]) -> Option<u64> {
    client_versions.iter().copied()
        .filter(|v| *v == COMPANION_VERSION).max()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Feature {
    Overview, Feed, Follow, Unfollow, Answer, Post, Role, Crew,
    CreateRole, UpdateRole, DeleteRole, CreateCrew, UpdateCrew,
    DeleteCrew, AddSlot, UpdateSlot, RemoveSlot, ReorderSlots,
    RuntimeTaskStart, RuntimeTask, Catalog, Usage, Folders,
    StartChat, StartShell, Stop, MarkViewed, Resume, Restart,
    Fork, Close, Rename, Archive, Layout, Pin, Move,
    ReorderPinned, CreateProject, OptionalProjectPath,
    UpdateProject, DeleteProject, KeepProjectMembers,
    StartMission, StopMission, ResumeMission, LinkMission,
    UnlinkMission, AddMissionRole, RemoveMissionRole,
    Attach, Input, TakeControl, Viewport, Detach, Ping,
    TerminalResume,
    /// Preserved verbatim for forward compatibility.
    Unknown(String),
}

impl Feature {
    pub fn parse(s: &str) -> Feature {
        use Feature::*;
        match s {
            "overview" => Overview, "feed" => Feed, "follow" => Follow,
            "unfollow" => Unfollow, "answer" => Answer, "post" => Post,
            "role" => Role, "crew" => Crew, "createRole" => CreateRole,
            "updateRole" => UpdateRole, "deleteRole" => DeleteRole,
            "createCrew" => CreateCrew, "updateCrew" => UpdateCrew,
            "deleteCrew" => DeleteCrew, "addSlot" => AddSlot,
            "updateSlot" => UpdateSlot, "removeSlot" => RemoveSlot,
            "reorderSlots" => ReorderSlots,
            "runtimeTaskStart" => RuntimeTaskStart,
            "runtimeTask" => RuntimeTask, "catalog" => Catalog,
            "usage" => Usage, "folders" => Folders,
            "startChat" => StartChat, "startShell" => StartShell,
            "stop" => Stop, "markViewed" => MarkViewed,
            "resume" => Resume, "restart" => Restart, "fork" => Fork,
            "close" => Close, "rename" => Rename, "archive" => Archive,
            "layout" => Layout, "pin" => Pin, "move" => Move,
            "reorderPinned" => ReorderPinned,
            "createProject" => CreateProject,
            "optionalProjectPath" => OptionalProjectPath,
            "updateProject" => UpdateProject,
            "deleteProject" => DeleteProject,
            "keepProjectMembers" => KeepProjectMembers,
            "startMission" => StartMission, "stopMission" => StopMission,
            "resumeMission" => ResumeMission, "linkMission" => LinkMission,
            "unlinkMission" => UnlinkMission,
            "addMissionRole" => AddMissionRole,
            "removeMissionRole" => RemoveMissionRole,
            "attach" => Attach, "input" => Input,
            "takeControl" => TakeControl, "viewport" => Viewport,
            "detach" => Detach, "ping" => Ping,
            "terminalResume" => TerminalResume,
            other => Unknown(other.to_string()),
        }
    }
    pub fn as_str(&self) -> &str {
        use Feature::*;
        match self {
            Overview => "overview", Feed => "feed", Follow => "follow",
            Unfollow => "unfollow", Answer => "answer", Post => "post",
            Role => "role", Crew => "crew", CreateRole => "createRole",
            UpdateRole => "updateRole", DeleteRole => "deleteRole",
            CreateCrew => "createCrew", UpdateCrew => "updateCrew",
            DeleteCrew => "deleteCrew", AddSlot => "addSlot",
            UpdateSlot => "updateSlot", RemoveSlot => "removeSlot",
            ReorderSlots => "reorderSlots",
            RuntimeTaskStart => "runtimeTaskStart",
            RuntimeTask => "runtimeTask", Catalog => "catalog",
            Usage => "usage", Folders => "folders",
            StartChat => "startChat", StartShell => "startShell",
            Stop => "stop", MarkViewed => "markViewed",
            Resume => "resume", Restart => "restart", Fork => "fork",
            Close => "close", Rename => "rename", Archive => "archive",
            Layout => "layout", Pin => "pin", Move => "move",
            ReorderPinned => "reorderPinned",
            CreateProject => "createProject",
            OptionalProjectPath => "optionalProjectPath",
            UpdateProject => "updateProject",
            DeleteProject => "deleteProject",
            KeepProjectMembers => "keepProjectMembers",
            StartMission => "startMission", StopMission => "stopMission",
            ResumeMission => "resumeMission", LinkMission => "linkMission",
            UnlinkMission => "unlinkMission",
            AddMissionRole => "addMissionRole",
            RemoveMissionRole => "removeMissionRole",
            Attach => "attach", Input => "input",
            TakeControl => "takeControl", Viewport => "viewport",
            Detach => "detach", Ping => "ping",
            TerminalResume => "terminalResume",
            Unknown(s) => s,
        }
    }
}

/// Full feature list a current host advertises (02 §8.1).
pub fn host_features() -> Vec<Feature> {
    use Feature::*;
    vec![Overview, Feed, Follow, Unfollow, Answer, Post, Role, Crew,
         CreateRole, UpdateRole, DeleteRole, CreateCrew, UpdateCrew,
         DeleteCrew, AddSlot, UpdateSlot, RemoveSlot, ReorderSlots,
         RuntimeTaskStart, RuntimeTask, Catalog, Usage, Folders,
         StartChat, StartShell, Stop, MarkViewed, Resume, Restart,
         Fork, Close, Rename, Archive, Layout, Pin, Move,
         ReorderPinned, CreateProject, OptionalProjectPath,
         UpdateProject, DeleteProject, KeepProjectMembers,
         StartMission, StopMission, ResumeMission, LinkMission,
         UnlinkMission, AddMissionRole, RemoveMissionRole,
         Attach, Input, TakeControl, Viewport, Detach, Ping,
         TerminalResume]
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FeatureSet(pub BTreeSet<Feature>);
impl FeatureSet {
    pub fn from_json(v: Option<&Value>) -> FeatureSet {
        let mut set = BTreeSet::new();
        if let Some(items) = v.and_then(Value::as_array) {
            for item in items {
                if let Some(s) = item.as_str() { set.insert(Feature::parse(s)); }
            }
        }
        FeatureSet(set)
    }
    pub fn has(&self, f: &Feature) -> bool { self.0.contains(f) }
    pub fn require(&self, f: &Feature) -> HubResult<()> {
        if self.has(f) { Ok(()) } else {
            Err(HubError::InvalidMessage(format!(
                "host does not advertise feature {}", f.as_str())))
        }
    }
    pub fn to_json(&self) -> Value {
        Value::Array(self.0.iter().map(|f| json!(f.as_str())).collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind { Runner, Ios, Unknown }
impl ClientKind {
    pub fn parse(s: &str) -> ClientKind {
        match s { "runner" => ClientKind::Runner, "ios" => ClientKind::Ios,
                  _ => ClientKind::Unknown }
    }
    pub fn as_str(&self) -> &str {
        match self { ClientKind::Runner => "runner",
                     ClientKind::Ios => "ios",
                     ClientKind::Unknown => "unknown" }
    }
    /// Trust-table device-kind display only; no permission effect.
    pub fn device_kind(&self) -> &'static str {
        match self { ClientKind::Runner => "computer",
                     ClientKind::Ios => "phone",
                     ClientKind::Unknown => "unknown" }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub versions: Vec<u64>,
    pub client: ClientKind,
    pub build: String,
}
impl Hello {
    /// Runner15 speaks exactly this hello (seamless v1 subset).
    pub fn runner15(build: impl Into<String>) -> Hello {
        Hello { versions: vec![COMPANION_VERSION],
                client: ClientKind::Ios, build: build.into() }
    }
    pub fn to_json(&self) -> Value {
        json!({"type": "hello", "versions": self.versions,
               "client": self.client.as_str(), "build": self.build})
    }
    pub fn from_json(v: &Value) -> HubResult<Hello> {
        if opt_str(v, "type") != Some("hello") {
            return Err(HubError::InvalidMessage("expected hello".into()));
        }
        let versions = v.get("versions").and_then(Value::as_array)
            .ok_or(HubError::MissingField("versions"))?
            .iter().filter_map(Value::as_u64).collect();
        Ok(Hello {
            versions,
            client: ClientKind::parse(opt_str(v, "client").unwrap_or("")),
            build: opt_str(v, "build").unwrap_or_default().to_string(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub version: u64,
    pub name: String,
    pub runner_version: String,
    pub platform: String,
    pub features: FeatureSet,
    pub lan: Option<Endpoint>,
    pub tailscale: Option<Endpoint>,
}
impl Welcome {
    pub fn from_json(v: &Value) -> HubResult<Welcome> {
        if opt_str(v, "type") != Some("welcome") {
            return Err(HubError::InvalidMessage("expected welcome".into()));
        }
        let version = opt_u64(v, "version").ok_or(HubError::MissingField("version"))?;
        if version != COMPANION_VERSION {
            return Err(HubError::UnsupportedVersion);
        }
        let endpoint = |key: &str| -> HubResult<Option<Endpoint>> {
            match v.get(key) {
                Some(e) if !e.is_null() => Ok(Some(Endpoint::from_json(e)?)),
                _ => Ok(None),
            }
        };
        Ok(Welcome {
            version,
            name: opt_str(v, "name").unwrap_or_default().to_string(),
            runner_version: opt_str(v, "runnerVersion")
                .unwrap_or_default().to_string(),
            platform: opt_str(v, "platform").unwrap_or_default().to_string(),
            features: FeatureSet::from_json(v.get("features")),
            lan: endpoint("lan")?,
            tailscale: endpoint("tailscale")?,
        })
    }
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!("welcome"));
        m.insert("version".into(), json!(self.version));
        m.insert("name".into(), json!(self.name));
        m.insert("runnerVersion".into(), json!(self.runner_version));
        m.insert("platform".into(), json!(self.platform));
        m.insert("features".into(), self.features.to_json());
        if let Some(lan) = &self.lan { m.insert("lan".into(), lan.to_json()); }
        if let Some(ts) = &self.tailscale {
            m.insert("tailscale".into(), ts.to_json());
        }
        Value::Object(m)
    }
}

/// Features Runner15 cannot work without (overview + terminal).
pub fn runner15_required_features() -> Vec<Feature> {
    use Feature::*;
    vec![Overview, Attach, Input, Detach, Viewport, TakeControl]
}
/// Features Runner15 uses when advertised, degrading without.
pub fn runner15_optional_features() -> Vec<Feature> {
    use Feature::*;
    vec![Ping, TerminalResume, Feed, Follow, Unfollow, Answer, Post,
         StartChat, StartShell, Stop, MarkViewed, Resume, Restart,
         Fork, Close, Rename, Archive, Catalog, Usage]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runner15Compat {
    pub version_ok: bool,
    pub missing_required: Vec<Feature>,
    pub missing_optional: Vec<Feature>,
    /// `terminalResume` advertised ⇒ attach may carry `resume`.
    pub can_resume_terminal: bool,
    /// No `ping` feature ⇒ fall back to WebSocket ping (02 §8.1).
    pub use_companion_ping: bool,
}
impl Runner15Compat {
    pub fn usable(&self) -> bool {
        self.version_ok && self.missing_required.is_empty()
    }
}

pub fn assess_runner15(welcome: &Welcome) -> Runner15Compat {
    let missing = |list: Vec<Feature>| list.into_iter()
        .filter(|f| !welcome.features.has(f)).collect::<Vec<_>>();
    Runner15Compat {
        version_ok: welcome.version == COMPANION_VERSION,
        missing_required: missing(runner15_required_features()),
        missing_optional: missing(runner15_optional_features()),
        can_resume_terminal: welcome.features.has(&Feature::TerminalResume),
        use_companion_ping: welcome.features.has(&Feature::Ping),
    }
}

/// Host-side companion session gate: first frame must be
/// `hello`, a second hello (or any pre-hello message) closes
/// the channel (02 §8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionGate { AwaitingHello, Ready, Closed }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// Reply with this welcome JSON.
    SendWelcome(Value),
    /// Reply `error{unsupportedVersion,…}` then close.
    UnsupportedVersion { min: u64, max: u64 },
    Proceed,
    CloseChannel,
}

pub struct CompanionGateMachine {
    pub gate: CompanionGate,
    pub client: Option<ClientKind>,
}
impl CompanionGateMachine {
    pub fn new() -> CompanionGateMachine {
        CompanionGateMachine { gate: CompanionGate::AwaitingHello, client: None }
    }
    pub fn on_message(&mut self, v: &Value, welcome: &Welcome) -> GateOutcome {
        match self.gate {
            CompanionGate::Closed => GateOutcome::CloseChannel,
            CompanionGate::AwaitingHello => {
                match Hello::from_json(v) {
                    Ok(hello) => {
                        self.client = Some(hello.client);
                        match negotiate_version(&hello.versions) {
                            Some(_) => {
                                self.gate = CompanionGate::Ready;
                                GateOutcome::SendWelcome(welcome.to_json())
                            }
                            None => {
                                self.gate = CompanionGate::Closed;
                                GateOutcome::UnsupportedVersion {
                                    min: COMPANION_VERSION, max: COMPANION_VERSION }
                            }
                        }
                    }
                    Err(_) => {
                        self.gate = CompanionGate::Closed;
                        GateOutcome::CloseChannel
                    }
                }
            }
            CompanionGate::Ready => {
                if opt_str(v, "type") == Some("hello") {
                    self.gate = CompanionGate::Closed;
                    GateOutcome::CloseChannel
                } else {
                    GateOutcome::Proceed
                }
            }
        }
    }
}
impl Default for CompanionGateMachine {
    fn default() -> Self { Self::new() }
}

pub fn build_unsupported_version_error() -> Value {
    json!({"type": "error", "code": "unsupportedVersion",
           "versions": {"min": COMPANION_VERSION, "max": COMPANION_VERSION}})
}

// ---------------------------------------------------------------------
// Companion requests: id allocation + builders (02 §8.2–8.5)
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct IdAllocator { next: u64 }
impl IdAllocator {
    pub fn new() -> IdAllocator { IdAllocator { next: 1 } }
    pub fn next_id(&mut self) -> u64 {
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        id
    }
}
impl Default for IdAllocator { fn default() -> Self { Self::new() } }

pub fn clamp_cols(cols: u64) -> u64 { cols.clamp(20, 512) }
pub fn clamp_rows(rows: u64) -> u64 { rows.clamp(8, 256) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachControl { Take, IfFree }
impl AttachControl {
    pub fn parse(s: &str) -> AttachControl {
        // Unknown values behave as ifFree (02 §8.4).
        if s == "take" { AttachControl::Take } else { AttachControl::IfFree }
    }
    pub fn as_str(&self) -> &str {
        match self { AttachControl::Take => "take", AttachControl::IfFree => "ifFree" }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachRequest {
    pub session: String,
    pub cols: u64,
    pub rows: u64,
    pub cell_width: Option<u64>,
    pub cell_height: Option<u64>,
    pub control: AttachControl,
    /// Scrollback lines; `None` = host default (1000).
    pub history: Option<u64>,
    /// Last applied seq; only sent when the host advertised
    /// `terminalResume` (enforced in `to_json`).
    pub resume: Option<u64>,
}
impl AttachRequest {
    pub fn to_json(&self, id: u64, features: &FeatureSet) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!("attach"));
        m.insert("id".into(), json!(id));
        m.insert("session".into(), json!(self.session));
        m.insert("cols".into(), json!(clamp_cols(self.cols)));
        m.insert("rows".into(), json!(clamp_rows(self.rows)));
        if let Some(w) = self.cell_width { m.insert("cellWidth".into(), json!(w)); }
        if let Some(h) = self.cell_height { m.insert("cellHeight".into(), json!(h)); }
        m.insert("control".into(), json!(self.control.as_str()));
        m.insert("history".into(), match self.history {
            Some(h) => json!(h), None => Value::Null,
        });
        if let Some(resume) = self.resume {
            if features.has(&Feature::TerminalResume) {
                m.insert("resume".into(), json!(resume));
            }
        }
        Value::Object(m)
    }
}

pub fn build_overview_request(id: u64) -> Value {
    json!({"type": "overview", "id": id})
}
pub fn build_input_request(id: u64, session: &str, data: &[u8]) -> Value {
    json!({"type": "input", "id": id, "session": session,
           "data": b64_encode(data)})
}
pub fn build_viewport_request(id: u64, session: &str, cols: u64, rows: u64,
                              take_control: bool) -> Value {
    json!({"type": if take_control { "takeControl" } else { "viewport" },
           "id": id, "session": session,
           "cols": clamp_cols(cols), "rows": clamp_rows(rows)})
}
pub fn build_detach_request(id: u64, session: &str) -> Value {
    json!({"type": "detach", "id": id, "session": session})
}
pub fn build_ping(id: u64) -> Value { json!({"type": "ping", "id": id}) }

/// Typed subset of action requests Runner15 / runner-qt use,
/// plus a validated generic escape hatch for the rest of
/// 02 §8.5. Note `startShell` intentionally has no
/// shell/command/args fields (host default shell only).
#[derive(Debug, Clone, PartialEq)]
pub enum ActionRequest {
    StartChat { role: Option<String>, runtime: Option<String>,
                model: Option<String>, effort: Option<String>,
                speed: Option<String>, project: Option<String>,
                cwd: Option<String>, cols: u64, rows: u64 },
    StartShell { project: Option<String>, cwd: Option<String>,
                 cols: u64, rows: u64 },
    Stop { session: String },
    MarkViewed { session: String },
    Close { session: String },
    Resume { session: String, cols: u64, rows: u64 },
    Restart { session: String, cols: u64, rows: u64 },
    Fork { session: String, title: Option<String>, cols: u64, rows: u64 },
    Rename { target_kind: String, target_id: String, name: String },
    Archive { target_kind: String, target_id: String,
              with_missions: Option<bool> },
    Feed { mission: String, before: Option<Value>, limit: Option<u64> },
    Follow { mission: String },
    Unfollow { mission: String },
    Answer { mission: String, question: String, text: String },
    Post { mission: String, to: Vec<String>, text: String },
    Catalog,
    Usage { popover: bool },
    Folders { path: String },
    /// Any other documented action type; validated against the
    /// known list, fields passed through untouched.
    Generic { action_type: String, fields: Map<String, Value> },
}

/// All action `type` names from 02 §8.5.
pub fn known_action_types() -> &'static [&'static str] {
    &["catalog", "usage", "folders", "role", "crew", "runtimeTask",
      "runtimeTaskStart", "startChat", "startShell", "stop",
      "markViewed", "close", "resume", "restart", "fork", "rename",
      "archive", "layout", "pin", "move", "reorderPinned",
      "createProject", "updateProject", "deleteProject",
      "createRole", "updateRole", "deleteRole", "createCrew",
      "updateCrew", "deleteCrew", "addSlot", "updateSlot",
      "removeSlot", "reorderSlots", "startMission", "stopMission",
      "resumeMission", "linkMission", "unlinkMission",
      "addMissionRole", "removeMissionRole"]
}

impl ActionRequest {
    pub fn action_type(&self) -> &str {
        use ActionRequest::*;
        match self {
            StartChat { .. } => "startChat", StartShell { .. } => "startShell",
            Stop { .. } => "stop", MarkViewed { .. } => "markViewed",
            Close { .. } => "close", Resume { .. } => "resume",
            Restart { .. } => "restart", Fork { .. } => "fork",
            Rename { .. } => "rename", Archive { .. } => "archive",
            Feed { .. } => "feed", Follow { .. } => "follow",
            Unfollow { .. } => "unfollow", Answer { .. } => "answer",
            Post { .. } => "post", Catalog => "catalog",
            Usage { .. } => "usage", Folders { .. } => "folders",
            Generic { action_type, .. } => action_type,
        }
    }

    pub fn to_json(&self, id: u64) -> HubResult<Value> {
        use ActionRequest::*;
        let mut m = Map::new();
        m.insert("type".into(), json!(self.action_type()));
        m.insert("id".into(), json!(id));
        let opt = |m: &mut Map<String, Value>, k: &str, v: &Option<String>| {
            if let Some(v) = v { m.insert(k.into(), json!(v)); }
        };
        match self {
            StartChat { role, runtime, model, effort, speed, project,
                        cwd, cols, rows } => {
                opt(&mut m, "role", role); opt(&mut m, "runtime", runtime);
                opt(&mut m, "model", model); opt(&mut m, "effort", effort);
                opt(&mut m, "speed", speed); opt(&mut m, "project", project);
                opt(&mut m, "cwd", cwd);
                m.insert("cols".into(), json!(clamp_cols(*cols)));
                m.insert("rows".into(), json!(clamp_rows(*rows)));
            }
            StartShell { project, cwd, cols, rows } => {
                opt(&mut m, "project", project); opt(&mut m, "cwd", cwd);
                m.insert("cols".into(), json!(clamp_cols(*cols)));
                m.insert("rows".into(), json!(clamp_rows(*rows)));
            }
            Stop { session } | MarkViewed { session } | Close { session } => {
                m.insert("session".into(), json!(session));
            }
            Resume { session, cols, rows } | Restart { session, cols, rows } => {
                m.insert("session".into(), json!(session));
                m.insert("cols".into(), json!(clamp_cols(*cols)));
                m.insert("rows".into(), json!(clamp_rows(*rows)));
            }
            Fork { session, title, cols, rows } => {
                m.insert("session".into(), json!(session));
                m.insert("title".into(), match title {
                    Some(t) => json!(t), None => Value::Null });
                m.insert("cols".into(), json!(clamp_cols(*cols)));
                m.insert("rows".into(), json!(clamp_rows(*rows)));
            }
            Rename { target_kind, target_id, name } => {
                m.insert("target".into(),
                         json!({"kind": target_kind, "id": target_id}));
                m.insert("name".into(), json!(name));
            }
            Archive { target_kind, target_id, with_missions } => {
                m.insert("target".into(),
                         json!({"kind": target_kind, "id": target_id}));
                if let Some(w) = with_missions {
                    m.insert("withMissions".into(), json!(w));
                }
            }
            Feed { mission, before, limit } => {
                m.insert("mission".into(), json!(mission));
                if let Some(b) = before { m.insert("before".into(), b.clone()); }
                if let Some(l) = limit { m.insert("limit".into(), json!(l)); }
            }
            Follow { mission } | Unfollow { mission } => {
                m.insert("mission".into(), json!(mission));
            }
            Answer { mission, question, text } => {
                m.insert("mission".into(), json!(mission));
                m.insert("question".into(), json!(question));
                m.insert("text".into(), json!(text));
            }
            Post { mission, to, text } => {
                m.insert("mission".into(), json!(mission));
                m.insert("to".into(), json!(to));
                m.insert("text".into(), json!(text));
            }
            Catalog => {}
            Usage { popover } => { m.insert("popover".into(), json!(popover)); }
            Folders { path } => { m.insert("path".into(), json!(path)); }
            Generic { action_type, fields } => {
                if !known_action_types().contains(&action_type.as_str()) {
                    return Err(HubError::UnknownRequest(action_type.clone()));
                }
                for (k, v) in fields {
                    if k != "type" && k != "id" { m.insert(k.clone(), v.clone()); }
                }
            }
        }
        Ok(Value::Object(m))
    }
}

// ---------------------------------------------------------------------
// Companion inbound messages (02 §8.2–8.4)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionErrorCode {
    UnsupportedVersion, BadRequest, UnknownRequest, NotFound,
    NotRunning, Failed,
}
impl CompanionErrorCode {
    /// Unknown codes normalise to `failed` (02 §8.2).
    pub fn parse(s: &str) -> CompanionErrorCode {
        match s {
            "unsupportedVersion" => CompanionErrorCode::UnsupportedVersion,
            "badRequest" => CompanionErrorCode::BadRequest,
            "unknownRequest" => CompanionErrorCode::UnknownRequest,
            "notFound" => CompanionErrorCode::NotFound,
            "notRunning" => CompanionErrorCode::NotRunning,
            _ => CompanionErrorCode::Failed,
        }
    }
    pub fn as_str(&self) -> &str {
        match self {
            CompanionErrorCode::UnsupportedVersion => "unsupportedVersion",
            CompanionErrorCode::BadRequest => "badRequest",
            CompanionErrorCode::UnknownRequest => "unknownRequest",
            CompanionErrorCode::NotFound => "notFound",
            CompanionErrorCode::NotRunning => "notRunning",
            CompanionErrorCode::Failed => "failed",
        }
    }
}

pub fn build_result(id: u64, result: Value) -> Value {
    json!({"type": "result", "id": id, "result": result})
}
pub fn build_error(id: Option<u64>, code: CompanionErrorCode,
                   message: &str) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!("error"));
    if let Some(id) = id { m.insert("id".into(), json!(id)); }
    m.insert("code".into(), json!(code.as_str()));
    m.insert("message".into(), json!(message));
    Value::Object(m)
}

/// Session status (02 §8.3 / 03): unknown values preserved,
/// `effective()` gives the documented fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    NeedsYou, Working, Idle, Starting, Stopped, Error, Unknown(String),
}
impl SessionStatus {
    pub fn parse(s: &str) -> SessionStatus {
        match s {
            "needsYou" => SessionStatus::NeedsYou,
            "working" => SessionStatus::Working,
            "idle" => SessionStatus::Idle,
            "starting" => SessionStatus::Starting,
            "stopped" => SessionStatus::Stopped,
            "error" => SessionStatus::Error,
            other => SessionStatus::Unknown(other.to_string()),
        }
    }
    pub fn effective(&self) -> SessionStatus {
        match self {
            SessionStatus::Unknown(_) => SessionStatus::Idle,
            other => other.clone(),
        }
    }
    pub fn as_str(&self) -> &str {
        match self {
            SessionStatus::NeedsYou => "needsYou",
            SessionStatus::Working => "working",
            SessionStatus::Idle => "idle",
            SessionStatus::Starting => "starting",
            SessionStatus::Stopped => "stopped",
            SessionStatus::Error => "error",
            SessionStatus::Unknown(s) => s,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub kind: String, // chat | agent | shell | (unknown preserved)
    pub title: String,
    pub runtime: String,
    pub cwd: Option<String>,
    pub status: SessionStatus,
    pub reason: Option<String>,
    pub unread: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissionSummary {
    pub id: String,
    pub project: Option<String>,
    pub title: String,
    pub state: String,
    pub pinned: bool,
    pub member_handles: Vec<String>,
    pub ask_count: usize,
}

/// Overview snapshot: typed summaries plus the raw object, so
/// fields this skeleton does not model (panes tree, sidebar,
/// terminalPalette, …) survive untouched for the UI layer.
#[derive(Debug, Clone, PartialEq)]
pub struct Overview {
    pub raw: Value,
    pub project_ids: Vec<String>,
    pub tab_ids: Vec<String>,
    pub sessions: BTreeMap<String, SessionSummary>,
    pub missions: Vec<MissionSummary>,
    pub has_terminal_palette: bool,
}

impl Overview {
    pub fn from_json(v: &Value) -> HubResult<Overview> {
        let ids = |key: &str| -> Vec<String> {
            v.get(key).and_then(Value::as_array).map(|a| a.iter()
                .filter_map(|x| opt_str(x, "id").map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let mut sessions = BTreeMap::new();
        if let Some(map) = v.get("sessions").and_then(Value::as_object) {
            for (id, s) in map {
                sessions.insert(id.clone(), SessionSummary {
                    id: id.clone(),
                    kind: opt_str(s, "kind").unwrap_or_default().to_string(),
                    title: opt_str(s, "title").unwrap_or_default().to_string(),
                    runtime: opt_str(s, "runtime").unwrap_or_default().to_string(),
                    cwd: opt_str(s, "cwd").map(str::to_string),
                    status: SessionStatus::parse(
                        opt_str(s, "status").unwrap_or("idle")),
                    reason: opt_str(s, "reason").map(str::to_string),
                    unread: opt_bool(s, "unread").unwrap_or(false),
                });
            }
        }
        let missions = v.get("missions").and_then(Value::as_array)
            .map(|a| a.iter().map(|m| MissionSummary {
                id: opt_str(m, "id").unwrap_or_default().to_string(),
                project: opt_str(m, "project").map(str::to_string),
                title: opt_str(m, "title").unwrap_or_default().to_string(),
                state: opt_str(m, "state").unwrap_or_default().to_string(),
                pinned: opt_bool(m, "pinned").unwrap_or(false),
                member_handles: m.get("members").and_then(Value::as_array)
                    .map(|ms| ms.iter()
                        .filter_map(|x| opt_str(x, "handle").map(str::to_string))
                        .collect()).unwrap_or_default(),
                ask_count: m.get("asks").and_then(Value::as_array)
                    .map(|a| a.len()).unwrap_or(0),
            }).collect()).unwrap_or_default();
        Ok(Overview {
            raw: v.clone(),
            project_ids: ids("projects"),
            tab_ids: ids("tabs"),
            sessions,
            missions,
            has_terminal_palette: v.get("terminalPalette")
                .map(|p| !p.is_null()).unwrap_or(false),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerKind { You, Desktop, Browser, None }
impl ControllerKind {
    pub fn parse(s: &str) -> ControllerKind {
        // Unknown kinds behave as none (02 §8.4).
        match s {
            "you" => ControllerKind::You,
            "desktop" => ControllerKind::Desktop,
            "browser" => ControllerKind::Browser,
            _ => ControllerKind::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    Result { id: u64, result: Value },
    Error { id: Option<u64>, code: CompanionErrorCode, message: String },
    Welcome(Welcome),
    Overview(Overview),
    Status { session: String, status: SessionStatus,
             reason: Option<String>, unread: bool },
    Snapshot { session: String, seq: u64, cols: u64, rows: u64,
               data: Vec<u8>, more: bool },
    Output { session: String, seq: u64, data: Vec<u8> },
    Resized { session: String, seq: u64, cols: u64, rows: u64,
              controller: ControllerKind, controller_name: Option<String> },
    Closed { session: String, reason: String },
    Clipboard { session: String, target: String, text: String,
                offset: u64, more: bool },
    Closing { reason: String },
    FeedAppended { mission: String, entries: Value },
    Pong { id: u64 },
    /// Unknown push type: client must ignore it (02 §8.2).
    Unknown { message_type: String },
}

/// Parse one companion JSON text message (≤1 MiB). Malformed
/// JSON / non-object / missing `type` is an error the caller
/// maps to `badRequest` (host side) or a dropped frame
/// (client side); unknown types are *not* errors.
pub fn parse_inbound(text: &str) -> HubResult<Inbound> {
    if text.len() > MAX_COMPANION_MESSAGE_BYTES {
        return Err(HubError::MessageTooLarge(text.len()));
    }
    let v: Value = serde_json::from_str(text)
        .map_err(|e| HubError::InvalidMessage(e.to_string()))?;
    if !v.is_object() {
        return Err(HubError::InvalidMessage("message is not an object".into()));
    }
    parse_inbound_value(&v)
}

pub fn parse_inbound_value(v: &Value) -> HubResult<Inbound> {
    let message_type = opt_str(v, "type")
        .ok_or(HubError::MissingField("type"))?.to_string();
    let session = |v: &Value| req_str(v, "session").map(str::to_string);
    let data = |v: &Value| -> HubResult<Vec<u8>> {
        b64_decode(opt_str(v, "data").unwrap_or(""))
    };
    Ok(match message_type.as_str() {
        "result" => Inbound::Result {
            id: opt_u64(v, "id").ok_or(HubError::MissingField("id"))?,
            result: v.get("result").cloned().unwrap_or(Value::Null),
        },
        "error" => Inbound::Error {
            id: opt_u64(v, "id"),
            code: CompanionErrorCode::parse(opt_str(v, "code").unwrap_or("")),
            message: opt_str(v, "message").unwrap_or_default().to_string(),
        },
        "welcome" => Inbound::Welcome(Welcome::from_json(v)?),
        "overview" => Inbound::Overview(Overview::from_json(v)?),
        "status" => Inbound::Status {
            session: session(v)?,
            status: SessionStatus::parse(opt_str(v, "status").unwrap_or("idle")),
            reason: opt_str(v, "reason").map(str::to_string),
            unread: opt_bool(v, "unread").unwrap_or(false),
        },
        "snapshot" => Inbound::Snapshot {
            session: session(v)?,
            seq: opt_u64(v, "seq").unwrap_or(0),
            cols: opt_u64(v, "cols").unwrap_or(0),
            rows: opt_u64(v, "rows").unwrap_or(0),
            data: data(v)?,
            more: opt_bool(v, "more").unwrap_or(false),
        },
        "output" => Inbound::Output {
            session: session(v)?,
            seq: opt_u64(v, "seq").unwrap_or(0),
            data: data(v)?,
        },
        "resized" => {
            let controller = v.get("controller");
            Inbound::Resized {
                session: session(v)?,
                seq: opt_u64(v, "seq").unwrap_or(0),
                cols: opt_u64(v, "cols").unwrap_or(0),
                rows: opt_u64(v, "rows").unwrap_or(0),
                controller: ControllerKind::parse(controller
                    .and_then(|c| opt_str(c, "kind")).unwrap_or("none")),
                controller_name: controller
                    .and_then(|c| opt_str(c, "name")).map(str::to_string),
            }
        }
        "closed" => Inbound::Closed {
            session: session(v)?,
            reason: opt_str(v, "reason").unwrap_or("unknown").to_string(),
        },
        "clipboard" => Inbound::Clipboard {
            session: session(v)?,
            target: opt_str(v, "target").unwrap_or("clipboard").to_string(),
            text: opt_str(v, "text").unwrap_or_default().to_string(),
            offset: opt_u64(v, "offset").unwrap_or(0),
            more: opt_bool(v, "more").unwrap_or(false),
        },
        "closing" => Inbound::Closing {
            reason: opt_str(v, "reason").unwrap_or_default().to_string(),
        },
        "feedAppended" => Inbound::FeedAppended {
            mission: opt_str(v, "mission").unwrap_or_default().to_string(),
            entries: v.get("entries").cloned().unwrap_or(json!([])),
        },
        "pong" => Inbound::Pong {
            id: opt_u64(v, "id").ok_or(HubError::MissingField("id"))?,
        },
        other => Inbound::Unknown { message_type: other.to_string() },
    })
}

/// Host-side request validation (02 §8.2): known type + numeric
/// id proceeds; unknown type answers `unknownRequest` without
/// closing; missing id/type answers `badRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestVerdict {
    Proceed { request_type: String, id: u64 },
    ReplyError(Value),
}

pub fn validate_client_request(v: &Value) -> RequestVerdict {
    let id = opt_u64(v, "id");
    let Some(request_type) = opt_str(v, "type") else {
        return RequestVerdict::ReplyError(build_error(
            id, CompanionErrorCode::BadRequest, "missing type"));
    };
    let known = known_action_types().contains(&request_type)
        || matches!(request_type,
            "overview" | "attach" | "input" | "viewport"
            | "takeControl" | "detach" | "ping" | "feed"
            | "follow" | "unfollow" | "answer" | "post");
    if !known {
        return RequestVerdict::ReplyError(build_error(
            id, CompanionErrorCode::UnknownRequest,
            &format!("unknown request {request_type}")));
    }
    match id {
        Some(id) => RequestVerdict::Proceed {
            request_type: request_type.to_string(), id },
        None => RequestVerdict::ReplyError(build_error(
            None, CompanionErrorCode::BadRequest, "missing id")),
    }
}

// ---------------------------------------------------------------------
// Attach tracking (client side, 02 §8.4)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedSession {
    pub session: String,
    pub cols: u64,
    pub rows: u64,
    pub controller: ControllerKind,
    /// Last applied seq; the `resume` value for re-attach.
    /// Seq is only known to be monotonic (02 §8.4), so this
    /// tracker rejects regressions but cannot detect gaps.
    pub last_seq: Option<u64>,
    pub snapshot_in_progress: bool,
}

#[derive(Debug, Default)]
pub struct AttachTracker {
    sessions: BTreeMap<String, AttachedSession>,
}

impl AttachTracker {
    pub fn new() -> AttachTracker { AttachTracker::default() }
    pub fn is_attached(&self, session: &str) -> bool {
        self.sessions.contains_key(session)
    }
    pub fn get(&self, session: &str) -> Option<&AttachedSession> {
        self.sessions.get(session)
    }
    pub fn resume_seq(&self, session: &str) -> Option<u64> {
        self.sessions.get(session).and_then(|s| s.last_seq)
    }

    pub fn note_attach_sent(&mut self, session: &str, cols: u64, rows: u64) {
        self.sessions.entry(session.to_string()).or_insert(AttachedSession {
            session: session.to_string(),
            cols: clamp_cols(cols), rows: clamp_rows(rows),
            controller: ControllerKind::None,
            last_seq: None, snapshot_in_progress: false,
        });
    }

    /// Input/viewport/takeControl all require a prior attach.
    pub fn require_attached(&self, session: &str) -> HubResult<()> {
        if self.is_attached(session) { Ok(()) } else {
            Err(HubError::NotAttached(session.to_string()))
        }
    }

    fn note_seq(&mut self, session: &str, seq: u64) -> HubResult<()> {
        if let Some(s) = self.sessions.get_mut(session) {
            if let Some(last) = s.last_seq {
                if seq < last {
                    return Err(HubError::InvalidMessage(format!(
                        "seq regression for {session}: {seq} < {last}")));
                }
            }
            s.last_seq = Some(seq);
        }
        Ok(())
    }

    /// Apply a terminal push; returns false for non-terminal
    /// messages the caller handles elsewhere.
    pub fn apply(&mut self, msg: &Inbound) -> HubResult<bool> {
        match msg {
            Inbound::Snapshot { session, seq, cols, rows, more, .. } => {
                self.note_attach_sent(session, *cols, *rows);
                if let Some(s) = self.sessions.get_mut(session) {
                    s.cols = *cols; s.rows = *rows;
                    s.snapshot_in_progress = *more;
                }
                self.note_seq(session, *seq)?;
                Ok(true)
            }
            Inbound::Output { session, seq, .. } => {
                self.note_seq(session, *seq)?;
                Ok(true)
            }
            Inbound::Resized { session, seq, cols, rows, controller, .. } => {
                if let Some(s) = self.sessions.get_mut(session) {
                    s.cols = *cols; s.rows = *rows; s.controller = *controller;
                }
                self.note_seq(session, *seq)?;
                Ok(true)
            }
            Inbound::Closed { session, .. } => {
                self.sessions.remove(session);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn detach(&mut self, session: &str) {
        self.sessions.remove(session);
    }
    /// Channel loss: attachments die, but resume seqs are kept
    /// by the caller via `resume_seq` before calling this.
    pub fn clear(&mut self) { self.sessions.clear(); }
}

// ---------------------------------------------------------------------
// Channel frames + reject reasons (02 §6.1)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelFrameKind {
    Connect,     // 1 client→host, Noise IK msg1, body 96 B
    Accept,      // 2 host→client, Noise IK msg2, body 48 B
    Pair,        // 3 client→host, PIN opener, body 96 B (relay only)
    PairReply,   // 4 host→client, body 128 B
    PairFinish,  // 5 client→host, body ≥64 B
    Data,        // 6 both, Noise transport record
    Reject,      // 7 host→client, ASCII reason, then close
    PairLink,    // 8 client→host, link opener, body 96 B (any route)
}

impl ChannelFrameKind {
    pub fn byte(&self) -> u8 {
        match self {
            ChannelFrameKind::Connect => 1, ChannelFrameKind::Accept => 2,
            ChannelFrameKind::Pair => 3, ChannelFrameKind::PairReply => 4,
            ChannelFrameKind::PairFinish => 5, ChannelFrameKind::Data => 6,
            ChannelFrameKind::Reject => 7, ChannelFrameKind::PairLink => 8,
        }
    }
    pub fn parse(b: u8) -> HubResult<ChannelFrameKind> {
        Ok(match b {
            1 => ChannelFrameKind::Connect, 2 => ChannelFrameKind::Accept,
            3 => ChannelFrameKind::Pair, 4 => ChannelFrameKind::PairReply,
            5 => ChannelFrameKind::PairFinish, 6 => ChannelFrameKind::Data,
            7 => ChannelFrameKind::Reject, 8 => ChannelFrameKind::PairLink,
            _ => return Err(HubError::InvalidMessage(
                format!("unknown channel frame kind {b}"))),
        })
    }
    /// Exact/minimum body length for handshake kinds.
    pub fn validate_body_len(&self, len: usize) -> HubResult<()> {
        let ok = match self {
            ChannelFrameKind::Connect | ChannelFrameKind::Pair
            | ChannelFrameKind::PairLink => len == 96,
            ChannelFrameKind::Accept => len == 48,
            ChannelFrameKind::PairReply => len == 128,
            ChannelFrameKind::PairFinish => len >= 64,
            ChannelFrameKind::Data | ChannelFrameKind::Reject => len > 0,
        };
        if ok { Ok(()) } else {
            Err(HubError::InvalidMessage(format!(
                "bad body length {len} for frame kind {}", self.byte())))
        }
    }
}

pub fn encode_channel_frame(kind: ChannelFrameKind, body: &[u8])
    -> HubResult<Vec<u8>> {
    kind.validate_body_len(body.len())?;
    if body.len() + 1 > MAX_FRAME_BYTES {
        return Err(HubError::MessageTooLarge(body.len() + 1));
    }
    let mut out = Vec::with_capacity(body.len() + 1);
    out.push(kind.byte());
    out.extend_from_slice(body);
    Ok(out)
}

pub fn decode_channel_frame(data: &[u8]) -> HubResult<(ChannelFrameKind, &[u8])> {
    if data.is_empty() || data.len() > MAX_FRAME_BYTES {
        return Err(HubError::InvalidMessage("channel frame size".into()));
    }
    let kind = ChannelFrameKind::parse(data[0])?;
    kind.validate_body_len(data.len() - 1)?;
    Ok((kind, &data[1..]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    NoPin, PinLocked, WrongPin, UnknownDevice, Busy, BadHandshake,
}
impl RejectReason {
    pub fn as_str(&self) -> &str {
        match self {
            RejectReason::NoPin => "noPin",
            RejectReason::PinLocked => "pinLocked",
            RejectReason::WrongPin => "wrongPin",
            RejectReason::UnknownDevice => "unknownDevice",
            RejectReason::Busy => "busy",
            RejectReason::BadHandshake => "badHandshake",
        }
    }
    pub fn parse(s: &str) -> RejectReason {
        match s {
            "noPin" => RejectReason::NoPin,
            "pinLocked" => RejectReason::PinLocked,
            "wrongPin" => RejectReason::WrongPin,
            "unknownDevice" => RejectReason::UnknownDevice,
            "busy" => RejectReason::Busy,
            _ => RejectReason::BadHandshake,
        }
    }
}

// ---------------------------------------------------------------------
// Records layer: fragmentation + credit flow control (02 §6.4)
// Pure framing/accounting only — records are sealed by the
// (future) Noise transport before they hit the wire.
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind { Part, End, Credit }
impl RecordKind {
    pub fn byte(&self) -> u8 {
        match self { RecordKind::Part => 0, RecordKind::End => 1,
                     RecordKind::Credit => 2 }
    }
}

pub fn encode_record(kind: RecordKind, body: &[u8]) -> HubResult<Vec<u8>> {
    if body.len() > MAX_RECORD_BODY_BYTES {
        return Err(HubError::MessageTooLarge(body.len()));
    }
    let mut out = Vec::with_capacity(body.len() + 1);
    out.push(kind.byte());
    out.extend_from_slice(body);
    Ok(out)
}

pub fn encode_credit_record(delta: u64) -> Vec<u8> {
    let mut out = vec![RecordKind::Credit.byte()];
    out.extend_from_slice(&(delta.min(u32::MAX as u64) as u32).to_be_bytes());
    out
}

/// Split one companion message into plaintext records.
pub fn fragment_message(message: &[u8]) -> HubResult<Vec<Vec<u8>>> {
    if message.len() > MAX_COMPANION_MESSAGE_BYTES {
        return Err(HubError::MessageTooLarge(message.len()));
    }
    if message.is_empty() {
        return Ok(vec![encode_record(RecordKind::End, &[])?]);
    }
    let chunks: Vec<&[u8]> = message.chunks(MAX_RECORD_BODY_BYTES).collect();
    let last = chunks.len() - 1;
    chunks.iter().enumerate().map(|(i, chunk)| {
        encode_record(if i == last { RecordKind::End } else { RecordKind::Part },
                      chunk)
    }).collect()
}

#[derive(Debug, Default)]
pub struct RecordReassembler {
    buffer: Vec<u8>,
}
impl RecordReassembler {
    pub fn new() -> RecordReassembler { RecordReassembler::default() }
    /// Feed one decrypted record; `Ok(Some(msg))` on End,
    /// `Ok(None)` on Part/Credit (credit handled by caller via
    /// [`RecordReassembler::credit_delta`]).
    pub fn feed(&mut self, record: &[u8]) -> HubResult<Option<Vec<u8>>> {
        if record.is_empty() || record.len() - 1 > MAX_RECORD_BODY_BYTES {
            return Err(HubError::InvalidMessage("record size".into()));
        }
        match record[0] {
            0 | 1 => {
                if self.buffer.len() + record.len() - 1
                    > MAX_COMPANION_MESSAGE_BYTES {
                    self.buffer.clear();
                    return Err(HubError::MessageTooLarge(
                        MAX_COMPANION_MESSAGE_BYTES + 1));
                }
                self.buffer.extend_from_slice(&record[1..]);
                if record[0] == 1 {
                    Ok(Some(std::mem::take(&mut self.buffer)))
                } else { Ok(None) }
            }
            2 => Ok(None),
            other => Err(HubError::InvalidMessage(
                format!("unknown record kind {other}"))),
        }
    }
    pub fn credit_delta(record: &[u8]) -> Option<u64> {
        if record.len() == 5 && record[0] == 2 {
            Some(u32::from_be_bytes(
                [record[1], record[2], record[3], record[4]]) as u64)
        } else { None }
    }
}

/// Credit accounting for one direction pair (02 §6.4).
#[derive(Debug, Clone)]
pub struct CreditWindow {
    pub send_credit: u64,
    pub in_flight_cost: u64,
    owed_return: u64,
}
impl CreditWindow {
    pub fn new() -> CreditWindow {
        CreditWindow { send_credit: RECORD_INITIAL_CREDIT,
                       in_flight_cost: 0, owed_return: 0 }
    }
    /// Per-record overhead estimate used by upstream accounting.
    pub const RECORD_OVERHEAD: u64 = 82;
    pub fn try_send(&mut self, record_body_len: usize) -> HubResult<()> {
        let cost = record_body_len as u64 + Self::RECORD_OVERHEAD;
        if cost > self.send_credit
            || self.in_flight_cost + cost > RECORD_MAX_IN_FLIGHT {
            return Err(HubError::RouteUnavailable("record credit exhausted"));
        }
        self.send_credit -= cost;
        self.in_flight_cost += cost;
        Ok(())
    }
    pub fn on_credit_received(&mut self, delta: u64) {
        self.send_credit = self.send_credit.saturating_add(delta);
        self.in_flight_cost = self.in_flight_cost.saturating_sub(delta);
    }
    /// Note a processed inbound message; returns a credit delta
    /// to send once accumulated debt reaches the threshold.
    pub fn note_received_processed(&mut self, bytes: u64) -> Option<u64> {
        self.owed_return = self.owed_return.saturating_add(bytes);
        if self.owed_return >= RECORD_CREDIT_RETURN_THRESHOLD {
            Some(std::mem::take(&mut self.owed_return))
        } else { None }
    }
}
impl Default for CreditWindow { fn default() -> Self { Self::new() } }

// ---------------------------------------------------------------------
// Noise / CPace interfaces — traits only, NO implementation.
// A future implementation must pass the upstream test vectors
// (channel/vectors/{channel,cpace-b3}.json) before use.
// ---------------------------------------------------------------------

/// Opaque handle to CPace output (ISK). The raw bytes must
/// never be exposed to non-crypto code; only the Noise layer
/// consumes the first 32 bytes as the XXpsk3 PSK.
pub struct IskHandle(#[allow(dead_code)] Vec<u8>);
impl fmt::Debug for IskHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IskHandle(<redacted>)")
    }
}

/// CPace over ristretto255 (02 §6.2): `G = HashToGroup(DSI,
/// PRS=secret, CI=prologue, SID=sid)`; each side sends its
/// blinded element, both derive the same ISK.
pub trait CPace {
    type State;
    /// Returns (state, Ya 32 B). `sid` is 16 random bytes
    /// chosen by the client; randomness is the caller's job.
    fn start(&self, secret: &[u8], prologue: &str, sid: &[u8; 16])
        -> HubResult<(Self::State, [u8; 32])>;
    /// Consume the peer element Yb, derive the ISK.
    fn finish(&self, state: Self::State, peer_element: &[u8; 32])
        -> HubResult<IskHandle>;
}

/// One Noise handshake (IK for reconnect, XXpsk3 for pairing).
pub trait NoiseHandshake {
    fn pattern(&self) -> &'static str;
    fn prologue(&self) -> &'static str;
    fn write_message(&mut self, payload: &[u8]) -> HubResult<Vec<u8>>;
    fn read_message(&mut self, message: &[u8]) -> HubResult<Vec<u8>>;
    /// Remote static public key, once the pattern reveals it.
    fn remote_static(&self) -> Option<PublicKey32>;
    fn is_complete(&self) -> bool;
}

/// Post-handshake transport cipher (ChaCha20-Poly1305 in the
/// real protocol; nonce management is internal to impls).
pub trait TransportCipher {
    fn seal(&mut self, plaintext_record: &[u8]) -> HubResult<Vec<u8>>;
    fn open(&mut self, ciphertext: &[u8]) -> HubResult<Vec<u8>>;
}

/// The only crypto "implementation" in this skeleton: it
/// refuses everything, loudly. It provides no security and
/// exists so call sites fail closed instead of silently
/// falling back to plaintext.
pub struct UnimplementedCrypto;
impl CPace for UnimplementedCrypto {
    type State = ();
    fn start(&self, _secret: &[u8], _prologue: &str, _sid: &[u8; 16])
        -> HubResult<((), [u8; 32])> {
        Err(HubError::CryptoNotImplemented("CPace"))
    }
    fn finish(&self, _state: (), _peer: &[u8; 32]) -> HubResult<IskHandle> {
        Err(HubError::CryptoNotImplemented("CPace"))
    }
}
impl NoiseHandshake for UnimplementedCrypto {
    fn pattern(&self) -> &'static str { NOISE_PATTERN_IK }
    fn prologue(&self) -> &'static str { PROLOGUE_CONNECT_IK }
    fn write_message(&mut self, _payload: &[u8]) -> HubResult<Vec<u8>> {
        Err(HubError::CryptoNotImplemented("Noise handshake"))
    }
    fn read_message(&mut self, _message: &[u8]) -> HubResult<Vec<u8>> {
        Err(HubError::CryptoNotImplemented("Noise handshake"))
    }
    fn remote_static(&self) -> Option<PublicKey32> { None }
    fn is_complete(&self) -> bool { false }
}
impl TransportCipher for UnimplementedCrypto {
    fn seal(&mut self, _plaintext: &[u8]) -> HubResult<Vec<u8>> {
        Err(HubError::CryptoNotImplemented("Noise transport"))
    }
    fn open(&mut self, _ciphertext: &[u8]) -> HubResult<Vec<u8>> {
        Err(HubError::CryptoNotImplemented("Noise transport"))
    }
}

// ---------------------------------------------------------------------
// Pairing + IK connect state machines (02 §6.2, §6.3)
// Frame-sequence/route/counter logic only; all byte-level
// crypto is delegated to the traits above by the driver.
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind { Lan, Tailscale, Relay }
impl RouteKind {
    pub fn as_str(&self) -> &str {
        match self { RouteKind::Lan => "lan",
                     RouteKind::Tailscale => "tailscale",
                     RouteKind::Relay => "relay" }
    }
    pub fn default_priority() -> [RouteKind; 3] {
        [RouteKind::Lan, RouteKind::Tailscale, RouteKind::Relay]
    }
    pub fn dial_timeout_secs(&self) -> Option<u64> {
        match self {
            RouteKind::Lan => Some(LAN_DIAL_TIMEOUT_SECS),
            RouteKind::Tailscale => Some(TAILSCALE_DIAL_TIMEOUT_SECS),
            RouteKind::Relay => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairMode { Pin, Link }
impl PairMode {
    pub fn opener_kind(&self) -> ChannelFrameKind {
        match self { PairMode::Pin => ChannelFrameKind::Pair,
                     PairMode::Link => ChannelFrameKind::PairLink }
    }
    pub fn prologue(&self) -> &'static str {
        match self { PairMode::Pin => PROLOGUE_PAIR_PIN,
                     PairMode::Link => PROLOGUE_PAIR_LINK }
    }
    /// PIN pairing is relay-only; link pairing works anywhere
    /// while the window is open. Modes never cross-try.
    pub fn allowed_on(&self, route: RouteKind) -> bool {
        match self {
            PairMode::Pin => route == RouteKind::Relay,
            PairMode::Link => true,
        }
    }
}

pub fn valid_pin(pin: &str) -> bool {
    pin.len() == PIN_LENGTH && pin.bytes().all(|b| b.is_ascii_digit())
}
/// Weak PINs warn but are not rejected (02 §6.2); exact
/// upstream weak-list is not in the doc, so this covers the
/// obvious sequences/repeats only.
pub fn is_weak_pin(pin: &str) -> bool {
    if !valid_pin(pin) { return false; }
    let b = pin.as_bytes();
    let all_same = b.iter().all(|&c| c == b[0]);
    let ascending = b.windows(2).all(|w| w[1] == w[0] + 1);
    let descending = b.windows(2).all(|w| w[0] == w[1] + 1);
    all_same || ascending || descending
}

/// Device name in PairFinish payload: non-empty, ≤64 B, no
/// control characters.
pub fn valid_device_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64
        && !name.chars().any(|c| c.is_control())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairClientState {
    Idle,
    /// Opener sent; awaiting PairReply.
    AwaitingReply,
    /// Host static key seen; fingerprint must be checked
    /// before PairFinish may be sent.
    AwaitingFingerprintCheck,
    /// PairFinish sent; trust is persisted only after the
    /// first Data frame decrypts successfully.
    AwaitingFirstData,
    Trusted,
    Failed,
}

pub struct PairClientMachine {
    pub state: PairClientState,
    pub mode: PairMode,
    pub route: RouteKind,
    pub expected_fingerprint: Fingerprint,
}

impl PairClientMachine {
    pub fn new(mode: PairMode, route: RouteKind,
               expected_fingerprint: Fingerprint)
        -> HubResult<PairClientMachine> {
        if !mode.allowed_on(route) {
            return Err(HubError::RouteUnavailable(
                "PIN pairing is relay-only"));
        }
        Ok(PairClientMachine {
            state: PairClientState::Idle, mode, route, expected_fingerprint })
    }
    pub fn opener_sent(&mut self) -> HubResult<()> {
        self.expect(PairClientState::Idle)?;
        self.state = PairClientState::AwaitingReply;
        Ok(())
    }
    pub fn on_pair_reply(&mut self, body_len: usize) -> HubResult<()> {
        self.expect(PairClientState::AwaitingReply)?;
        ChannelFrameKind::PairReply.validate_body_len(body_len)?;
        self.state = PairClientState::AwaitingFingerprintCheck;
        Ok(())
    }
    /// Mandatory gate: host fingerprint from msg2 must match
    /// the expected one before the secret is proven.
    pub fn on_fingerprint_checked(&mut self, seen: &Fingerprint)
        -> HubResult<()> {
        self.expect(PairClientState::AwaitingFingerprintCheck)?;
        if seen != &self.expected_fingerprint {
            self.state = PairClientState::Failed;
            return Err(HubError::InvalidMessage(
                "host fingerprint mismatch during pairing".into()));
        }
        self.state = PairClientState::AwaitingFirstData;
        Ok(())
    }
    pub fn on_first_data_decrypted(&mut self) -> HubResult<()> {
        self.expect(PairClientState::AwaitingFirstData)?;
        self.state = PairClientState::Trusted;
        Ok(())
    }
    pub fn on_reject(&mut self, _reason: RejectReason) {
        self.state = PairClientState::Failed;
    }
    fn expect(&self, want: PairClientState) -> HubResult<()> {
        if self.state == want { Ok(()) } else {
            Err(HubError::InvalidTransition("pairing frame out of order"))
        }
    }
}

/// Host-side pairing counters: PIN failures lock at 5 (local
/// unlock required); link-window failures burn the window at
/// 5 without touching PIN state. Window TTL 300 s, single use.
#[derive(Debug, Clone, Default)]
pub struct PairHostGuard {
    pub failed_pins: u32,
    pub pin_locked: bool,
    pub window_expires_at: Option<u64>,
    pub window_failures: u32,
}
impl PairHostGuard {
    pub fn open_window(&mut self, now_secs: u64) {
        self.window_expires_at = Some(now_secs + PAIRING_WINDOW_TTL_SECS);
        self.window_failures = 0;
    }
    pub fn window_open(&self, now_secs: u64) -> bool {
        self.window_expires_at.map_or(false, |e| now_secs < e)
    }
    pub fn note_pin_failure(&mut self) -> RejectReason {
        self.failed_pins += 1;
        if self.failed_pins >= PIN_MAX_FAILURES {
            self.pin_locked = true;
            RejectReason::PinLocked
        } else { RejectReason::WrongPin }
    }
    pub fn note_pin_success(&mut self) { self.failed_pins = 0; }
    pub fn unlock_pin(&mut self) {
        self.pin_locked = false;
        self.failed_pins = 0;
    }
    /// Returns true when the window is burned by this failure.
    pub fn note_link_failure(&mut self) -> bool {
        self.window_failures += 1;
        if self.window_failures >= PAIRING_WINDOW_MAX_FAILURES {
            self.window_expires_at = None;
            true
        } else { false }
    }
    pub fn note_link_success(&mut self) {
        self.window_expires_at = None; // single use
        self.window_failures = 0;
    }
    /// Gate an incoming opener before any CPace work.
    pub fn admit_opener(&self, mode: PairMode, route: RouteKind,
                        pin_set: bool, now_secs: u64)
        -> Result<(), RejectReason> {
        match mode {
            PairMode::Pin => {
                if route != RouteKind::Relay {
                    return Err(RejectReason::BadHandshake);
                }
                if self.pin_locked { return Err(RejectReason::PinLocked); }
                if !pin_set { return Err(RejectReason::NoPin); }
                Ok(())
            }
            PairMode::Link => {
                if self.window_open(now_secs) { Ok(()) }
                else { Err(RejectReason::BadHandshake) }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IkClientState { Idle, AwaitingAccept, Established, Failed }

pub struct IkClientMachine {
    pub state: IkClientState,
    pub route: RouteKind,
}
impl IkClientMachine {
    pub fn new(route: RouteKind) -> IkClientMachine {
        IkClientMachine { state: IkClientState::Idle, route }
    }
    pub fn connect_sent(&mut self, body_len: usize) -> HubResult<()> {
        ChannelFrameKind::Connect.validate_body_len(body_len)?;
        self.state = IkClientState::AwaitingAccept;
        Ok(())
    }
    pub fn on_accept(&mut self, body_len: usize) -> HubResult<()> {
        ChannelFrameKind::Accept.validate_body_len(body_len)?;
        self.state = IkClientState::Established;
        Ok(())
    }
    /// `unknownDevice` handling differs by route (02 §6.3):
    /// relay = surface error, keep local pairing; direct =
    /// silently skip this route (may be another machine).
    pub fn on_reject(&mut self, reason: RejectReason) -> IkRejectAction {
        self.state = IkClientState::Failed;
        match (reason, self.route) {
            (RejectReason::UnknownDevice, RouteKind::Relay) =>
                IkRejectAction::SurfaceErrorKeepPairing,
            (RejectReason::UnknownDevice, _) =>
                IkRejectAction::SkipRouteKeepPairing,
            _ => IkRejectAction::SurfaceErrorKeepPairing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IkRejectAction { SurfaceErrorKeepPairing, SkipRouteKeepPairing }

// ---------------------------------------------------------------------
// Route selection: direct vs relay (02 §5)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePolicy {
    pub order: Vec<RouteKind>,
    pub disabled: BTreeSet<RouteKind>,
}
impl RoutePolicy {
    pub fn default_policy() -> RoutePolicy {
        RoutePolicy { order: RouteKind::default_priority().to_vec(),
                      disabled: BTreeSet::new() }
    }
    /// At least one route must remain enabled.
    pub fn validate(&self) -> HubResult<()> {
        if self.enabled_in_order().is_empty() {
            return Err(HubError::RouteUnavailable(
                "route policy disables every route"));
        }
        Ok(())
    }
    pub fn enabled_in_order(&self) -> Vec<RouteKind> {
        let mut seen = BTreeSet::new();
        self.order.iter().copied()
            .filter(|r| !self.disabled.contains(r) && seen.insert(*r as u8))
            .collect()
    }
}
// RouteKind needs Ord for BTreeSet; order by declaration.
impl PartialOrd for RouteKind {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for RouteKind {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (*self as u8).cmp(&(*other as u8))
    }
}

/// Per-computer override (`ComputerRoutePolicy`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputerRoutePolicy {
    pub use_default: bool,
    pub order: Vec<RouteKind>,
    pub disabled: BTreeSet<RouteKind>,
}
impl ComputerRoutePolicy {
    pub fn effective(&self, global: &RoutePolicy) -> RoutePolicy {
        if self.use_default { global.clone() } else {
            RoutePolicy { order: self.order.clone(),
                          disabled: self.disabled.clone() }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RouteCandidates {
    pub lan: Option<Endpoint>,
    pub tailscale: Option<Endpoint>,
    pub relay_host_id: Option<u64>,
    pub relay_online: bool,
}
impl RouteCandidates {
    pub fn from_computer(c: &Computer) -> RouteCandidates {
        RouteCandidates {
            lan: c.lan_endpoint.clone(),
            tailscale: c.tailscale_endpoint.clone(),
            relay_host_id: c.relay_host_id,
            relay_online: c.online,
        }
    }
    pub fn available(&self, route: RouteKind) -> bool {
        match route {
            RouteKind::Lan => self.lan.is_some(),
            RouteKind::Tailscale => self.tailscale.is_some(),
            RouteKind::Relay => self.relay_host_id.is_some() && self.relay_online,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RacePlan {
    /// Routes dialed immediately, concurrently.
    pub immediate: Vec<RouteKind>,
    /// Relay joins after this delay if direct routes ahead of
    /// it have not won yet (500 ms head-start, 02 §5.2).
    pub relay_delay_ms: Option<u64>,
}

/// Plan the dial race: direct routes ranked before relay race
/// concurrently; relay is delayed 500 ms behind them, dialed
/// immediately when it outranks every available direct route
/// (or none is available), and skipped when unavailable.
pub fn plan_route_race(candidates: &RouteCandidates, policy: &RoutePolicy)
    -> HubResult<RacePlan> {
    policy.validate()?;
    let ranked: Vec<RouteKind> = policy.enabled_in_order().into_iter()
        .filter(|r| candidates.available(*r)).collect();
    if ranked.is_empty() {
        return Err(HubError::RouteUnavailable("no available route"));
    }
    match ranked.iter().position(|r| *r == RouteKind::Relay) {
        None => Ok(RacePlan { immediate: ranked, relay_delay_ms: None }),
        Some(0) => Ok(RacePlan {
            immediate: vec![RouteKind::Relay], relay_delay_ms: None }),
        Some(pos) => Ok(RacePlan {
            immediate: ranked[..pos].to_vec(),
            relay_delay_ms: Some(RELAY_HEAD_START_MS),
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RaceDecision {
    Wait,
    DialRelayNow,
    Winner(RouteKind),
    AllFailed,
}

/// Race state machine over a [`RacePlan`]. A route "succeeds"
/// only after IK + companion welcome (driver's definition).
pub struct RouteRace {
    plan: RacePlan,
    pending: BTreeSet<RouteKind>,
    relay_dialed: bool,
    decided: bool,
}
impl RouteRace {
    pub fn new(plan: RacePlan) -> RouteRace {
        let relay_dialed = plan.immediate.contains(&RouteKind::Relay);
        RouteRace {
            pending: plan.immediate.iter().copied().collect(),
            plan, relay_dialed, decided: false,
        }
    }
    pub fn on_success(&mut self, route: RouteKind) -> RaceDecision {
        if self.decided { return RaceDecision::Wait; }
        self.decided = true;
        RaceDecision::Winner(route)
    }
    pub fn on_failure(&mut self, route: RouteKind) -> RaceDecision {
        if self.decided { return RaceDecision::Wait; }
        self.pending.remove(&route);
        if !self.pending.is_empty() { return RaceDecision::Wait; }
        if self.plan.relay_delay_ms.is_some() && !self.relay_dialed {
            // Direct routes all failed: dial relay immediately,
            // do not wait out the head-start.
            self.relay_dialed = true;
            self.pending.insert(RouteKind::Relay);
            return RaceDecision::DialRelayNow;
        }
        self.decided = true;
        RaceDecision::AllFailed
    }
    pub fn on_relay_delay_elapsed(&mut self) -> RaceDecision {
        if self.decided || self.relay_dialed
            || self.plan.relay_delay_ms.is_none() {
            return RaceDecision::Wait;
        }
        self.relay_dialed = true;
        self.pending.insert(RouteKind::Relay);
        RaceDecision::DialRelayNow
    }
}

/// While connected on a lower-priority route, probe higher
/// ones with 30/60/120 s backoff (02 §5.2).
pub fn probe_backoff_secs(attempt: u32) -> u64 {
    match attempt { 0 => 30, 1 => 60, _ => 120 }
}
pub fn higher_priority_available(current: RouteKind,
                                 candidates: &RouteCandidates,
                                 policy: &RoutePolicy) -> Vec<RouteKind> {
    let order = policy.enabled_in_order();
    let pos = order.iter().position(|r| *r == current)
        .unwrap_or(order.len());
    order[..pos].iter().copied()
        .filter(|r| candidates.available(*r)).collect()
}

/// Learn direct endpoints from an authenticated welcome:
/// auto-learned entries are overwritten, user-entered ones
/// (`auto_learned == false`) are left alone (02 §5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnedEndpoint {
    pub endpoint: Option<Endpoint>,
    pub auto_learned: bool,
}
pub fn apply_welcome_endpoints(lan: &mut LearnedEndpoint,
                               tailscale: &mut LearnedEndpoint,
                               welcome: &Welcome) {
    let apply = |slot: &mut LearnedEndpoint, learned: &Option<Endpoint>| {
        if slot.auto_learned || slot.endpoint.is_none() {
            if learned.is_some() {
                slot.endpoint = learned.clone();
                slot.auto_learned = true;
            }
        }
    };
    apply(lan, &welcome.lan);
    apply(tailscale, &welcome.tailscale);
}

/// Host-side direct-upgrade gate (02 §5.2), evaluated before
/// allocating handshake state.
pub fn validate_direct_upgrade(path: &str, has_origin_header: bool,
                               open_for_ip: usize,
                               handshaking_for_ip: usize)
    -> HubResult<()> {
    if path != DIRECT_CHANNEL_PATH {
        return Err(HubError::RouteUnavailable("bad direct path"));
    }
    if has_origin_header {
        return Err(HubError::RouteUnavailable(
            "Origin header on direct channel (browser cross-site)"));
    }
    if open_for_ip >= 8 {
        return Err(HubError::RouteUnavailable("too many direct connections"));
    }
    if handshaking_for_ip >= 2 {
        return Err(HubError::RouteUnavailable("too many direct handshakes"));
    }
    Ok(())
}

/// Private LAN IPv4 ranges the direct listener may bind:
/// 10/8, 172.16/12, 192.168/16 (loopback/link-local/CGNAT
/// excluded by construction).
pub fn is_private_lan_ipv4(addr: &str) -> bool {
    let parts: Vec<&str> = addr.split('.').collect();
    if parts.len() != 4 { return false; }
    let octets: Option<Vec<u8>> = parts.iter().map(|p| p.parse().ok()).collect();
    match octets.as_deref() {
        Some([10, ..]) => true,
        Some([172, b, ..]) => (16..=31).contains(b),
        Some([192, 168, ..]) => true,
        _ => false,
    }
}

/// Tailscale addresses: 100.64/10 or fd7a:115c:a1e0::/48.
/// (Textual IPv6 prefix check; full parsing is driver work.)
pub fn is_tailscale_addr(addr: &str) -> bool {
    if let Some(rest) = addr.strip_prefix("fd7a:115c:a1e0:") {
        return !rest.is_empty();
    }
    let parts: Vec<&str> = addr.split('.').collect();
    if parts.len() != 4 { return false; }
    let octets: Option<Vec<u8>> = parts.iter().map(|p| p.parse().ok()).collect();
    matches!(octets.as_deref(), Some([100, b, ..]) if (64..=127).contains(b))
}

// ---------------------------------------------------------------------
// Pairing link `runner://pair?…` (02 §6.2)
// ---------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
pub struct PairingLink {
    pub fingerprint: Fingerprint,
    /// One-time secret (16–64 B decoded). Redacted in Debug;
    /// drivers must zeroize/drop promptly (skeleton note).
    pub secret: Vec<u8>,
    pub name: Option<String>,
    pub lan: Option<String>,
    pub tailscale: Option<String>,
    pub port: Option<u16>,
    pub relay_host_id: Option<u64>,
    pub origin: Option<Origin>,
}
impl fmt::Debug for PairingLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingLink")
            .field("fingerprint", &self.fingerprint)
            .field("secret", &"<redacted>")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

pub fn parse_pairing_link(uri: &str) -> HubResult<PairingLink> {
    let query = uri.strip_prefix("runner://pair?")
        .ok_or_else(|| HubError::InvalidMessage("not a pairing link".into()))?;
    let mut seen = BTreeSet::new();
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() { continue; }
        let (key, value) = pair.split_once('=')
            .ok_or_else(|| HubError::InvalidMessage(
                "pairing link parameter without value".into()))?;
        if !seen.insert(key.to_string()) {
            return Err(HubError::InvalidMessage(
                format!("duplicate pairing parameter {key}")));
        }
        params.insert(key.to_string(), percent_decode(value)?);
    }
    if params.get("v").map(String::as_str) != Some("1") {
        return Err(HubError::UnsupportedVersion);
    }
    let fingerprint = Fingerprint::from_compact_hex(
        params.get("fp").ok_or(HubError::MissingField("fp"))?)?;
    let secret = b64url_decode(
        params.get("k").ok_or(HubError::MissingField("k"))?)?;
    if !(16..=64).contains(&secret.len()) {
        return Err(HubError::InvalidField("k"));
    }
    let port = match params.get("p") {
        Some(p) => Some(p.parse::<u16>()
            .map_err(|_| HubError::InvalidField("p"))?),
        None => None,
    };
    let relay_host_id = match params.get("r") {
        Some(r) => Some(r.parse::<u64>()
            .map_err(|_| HubError::InvalidField("r"))?),
        None => None,
    };
    let origin = match params.get("o") {
        Some(o) => Some(Origin::parse(o)?),
        None => None,
    };
    // Unknown parameters are ignored (forward compatibility).
    Ok(PairingLink {
        fingerprint, secret,
        name: params.get("n").cloned(),
        lan: params.get("lan").cloned(),
        tailscale: params.get("ts").cloned(),
        port, relay_host_id, origin,
    })
}

pub fn build_pairing_link(link: &PairingLink) -> String {
    let mut out = format!("runner://pair?v=1&fp={}&k={}",
        link.fingerprint.compact_hex(), b64url_encode(&link.secret));
    if let Some(name) = &link.name {
        out.push_str(&format!("&n={}", percent_encode(name)));
    }
    if let Some(lan) = &link.lan {
        out.push_str(&format!("&lan={}", percent_encode(lan)));
    }
    if let Some(ts) = &link.tailscale {
        out.push_str(&format!("&ts={}", percent_encode(ts)));
    }
    if let Some(port) = link.port {
        if port != DEFAULT_DIRECT_PORT {
            out.push_str(&format!("&p={port}"));
        }
    }
    if let Some(r) = link.relay_host_id {
        out.push_str(&format!("&r={r}"));
    }
    if let Some(origin) = &link.origin {
        if origin.as_str() != DEFAULT_ORIGIN {
            out.push_str(&format!("&o={}", percent_encode(&origin.as_str())));
        }
    }
    out
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn fp() -> Fingerprint {
        Fingerprint::parse("300c 9c96 03b9 2a4b 39ed").unwrap()
    }
    fn host_info() -> HostInfo {
        HostInfo { hostname: "HP".into(), platform: "windows".into(),
                   arch: "x86_64".into(), os_version: "10".into(),
                   runner_version: "0.23.0".into() }
    }
    fn welcome_json(features: &[&str]) -> Value {
        json!({"type": "welcome", "version": 1, "name": "HP",
               "runnerVersion": "0.23.0", "platform": "windows",
               "features": features,
               "lan": {"address": "192.168.1.5", "port": 41920}})
    }

    #[test]
    fn origin_rules() {
        assert_eq!(Origin::default_hub().as_str(), DEFAULT_ORIGIN);
        assert!(Origin::parse("http://example.com").is_err());
        assert!(Origin::parse("http://localhost:8080").is_ok());
        assert!(Origin::parse("https://example.com/path").is_err());
        assert!(Origin::parse("https://user@example.com").is_err());
        assert!(Origin::parse("https://example.com?x=1").is_err());
        let o = Origin::default_hub();
        assert!(o.validate_relay_host_url(
            "wss://runner.yeelinks.com.cn/relay/host").is_ok());
        assert!(o.validate_relay_host_url(
            "wss://runner.yeelinks.com.cn/relay/client").is_err());
        assert!(o.validate_relay_host_url(
            "wss://evil.example/relay/host").is_err());
        assert!(o.validate_relay_host_url(
            "ws://runner.yeelinks.com.cn/relay/host").is_err());
        assert_eq!(o.relay_client_url(42),
                   "wss://runner.yeelinks.com.cn/relay/client?host=42");
        assert!(o.validate_same_origin_uri(
            "https://runner.yeelinks.com.cn/hosts/add?code=BCDF-GHJK").is_ok());
        assert!(o.validate_same_origin_uri(
            "https://runner.yeelinks.com.cn.evil.example/").is_err());
    }

    #[test]
    fn fingerprint_and_credential_formats() {
        assert_eq!(fp().compact_hex(), "300c9c9603b92a4b39ed");
        assert_eq!(Fingerprint::from_compact_hex("300C9C9603B92A4B39ED")
                   .unwrap(), fp());
        assert!(Fingerprint::parse("300C 9c96 03b9 2a4b 39ed").is_err());
        assert!(Fingerprint::parse("300c9c96").is_err());
        let cred = format!("rhc_{}", "a".repeat(43));
        assert!(valid_credential_format(&cred));
        assert!(!valid_credential_format("rhc_short"));
        assert!(!valid_credential_format(&format!("rhc_{}!", "a".repeat(42))));
        let redacted = redact(&format!("token {cred} runner://pair?v=1&k=secret123&n=x"));
        assert!(!redacted.contains(&cred) && !redacted.contains("secret123"));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn base64_roundtrip() {
        for data in [&b""[..], b"a", b"ab", b"abc", b"\x00\xff\x1b[A"] {
            assert_eq!(b64_decode(&b64_encode(data)).unwrap(), data);
        }
        assert_eq!(b64_encode(b"hello"), "aGVsbG8=");
        assert!(b64_decode("!!!").is_err());
        assert_eq!(b64url_decode(&b64url_encode(&[251, 255, 254])).unwrap(),
                   vec![251, 255, 254]);
    }

    #[test]
    fn host_info_normalized_never_empty() {
        // Regression (boss HP 2027-01-02): osVersion ""
        // reached StartEnrollment and the hub answered
        // invalid_argument. Upstream normalisation makes
        // every field non-empty ("unknown" fallback).
        let info = HostInfo::normalized(
            "HP", "windows", "x86_64", "", "0.23.59");
        assert_eq!(info.os_version, "unknown");
        assert_eq!(info.hostname, "HP");
        assert_eq!(info.platform, "windows");
        assert_eq!(info.arch, "x86_64");
        info.validate().unwrap();
        let info = HostInfo::normalized(
            "", "plan9", "aarch64", "Windows 10 22H2", "");
        assert_eq!(info.hostname, "unknown");
        assert_eq!(info.platform, "linux");
        assert_eq!(info.arch, "arm64");
        assert_eq!(info.runner_version, "unknown");
        // Byte caps match upstream (255/16/64/32).
        let info = HostInfo::normalized(
            &"主".repeat(200), "windows", "x86_64",
            &"版".repeat(50), &"9".repeat(40));
        assert!(info.hostname.len() <= 255);
        assert!(info.os_version.len() <= 64);
        assert_eq!(info.runner_version.len(), 32);
        info.validate().unwrap();
        // validate refuses any empty field outright.
        let mut bad = host_info();
        bad.os_version = String::new();
        assert!(bad.validate().is_err());
        let origin = Origin::default_hub();
        assert!(start_enrollment_request(
            &origin, &bad, &PublicKey32([7; 32])).is_err());
        // Exact StartEnrollment body shape.
        let req = start_enrollment_request(
            &origin,
            &HostInfo::normalized("HP", "windows", "x86_64",
                                  "Windows 10 22H2", "0.23.59"),
            &PublicKey32([7; 32])).unwrap();
        assert_eq!(req.body, json!({
            "host": {
                "hostname": "HP",
                "platform": "windows",
                "arch": "x86_64",
                "osVersion": "Windows 10 22H2",
                "runnerVersion": "0.23.59",
            },
            "hostKey": PublicKey32([7; 32]).to_b64(),
        }));
    }

    #[test]
    fn rpc_shapes_and_parsers() {
        let origin = Origin::default_hub();
        let req = start_enrollment_request(
            &origin, &host_info(), &PublicKey32([7; 32])).unwrap();
        assert_eq!(req.url, "https://runner.yeelinks.com.cn/api/\
            runner_server.v1.HostEnrollmentService/StartEnrollment");
        assert!(req.auth.is_none());
        assert_eq!(req.body["host"]["hostname"], "HP");
        assert_eq!(PublicKey32::from_b64(req.body["hostKey"].as_str().unwrap())
                   .unwrap(), PublicKey32([7; 32]));

        let start = parse_start_enrollment_response(&origin, &json!({
            "deviceCode": "dev", "userCode": "BCDF-GHJK",
            "verificationUri": "https://runner.yeelinks.com.cn/hosts/add",
            "verificationUriComplete":
                "https://runner.yeelinks.com.cn/hosts/add?code=BCDF-GHJK",
            "expiresIn": 600, "interval": 5})).unwrap();
        assert_eq!(start.interval_secs, 5);
        assert!(!format!("{start:?}").contains("dev\""));
        // Cross-origin verification URI is rejected.
        assert!(parse_start_enrollment_response(&origin, &json!({
            "deviceCode": "d", "userCode": "u",
            "verificationUri": "https://evil.example/",
            "verificationUriComplete": "https://evil.example/",
            "expiresIn": 600, "interval": 5})).is_err());

        let cred = format!("rhc_{}", "b".repeat(43));
        match parse_poll_enrollment_response(&origin, &json!({
            "state": "ENROLLMENT_STATE_APPROVED", "hostId": "123",
            "credential": cred,
            "relayUrl": "wss://runner.yeelinks.com.cn/relay/host",
            "account": {"username": "boss", "displayName": "Boss"},
            "claimExpiresAt": "2027-01-02T00:00:00Z"})).unwrap() {
            PollParse::Approved { approved, credential_value } => {
                assert_eq!(approved.host_id, "123");
                assert!(valid_credential_format(&credential_value));
            }
            other => panic!("expected approved, got {other:?}"),
        }
        // Unknown state = pending; bad credential = hard error.
        assert_eq!(parse_poll_enrollment_response(&origin,
            &json!({"state": "ENROLLMENT_STATE_UNSPECIFIED"})).unwrap(),
            PollParse::Pending);
        assert!(parse_poll_enrollment_response(&origin, &json!({
            "state": "ENROLLMENT_STATE_APPROVED", "hostId": "1",
            "credential": "nope",
            "relayUrl": "wss://runner.yeelinks.com.cn/relay/host",
            "account": {"username": "b", "displayName": ""},
            "claimExpiresAt": "x"})).is_err());
        assert_eq!(parse_rpc_error(&json!({"code": "weird", "message": "m"})).0,
                   RpcErrorCode::Unknown);
    }

    #[test]
    fn enrollment_machine_happy_and_stopped_paths() {
        let mut m = EnrollmentMachine::new(true);
        assert_eq!(m.handle(EnrollmentEvent::StartRequested, 0).unwrap(),
                   vec![EnrollmentEffect::SendStartEnrollment]);
        let resp = StartEnrollmentResponse {
            device_code: "d".into(), user_code: "BCDF-GHJK".into(),
            verification_uri: "https://runner.yeelinks.com.cn/hosts/add".into(),
            verification_uri_complete:
                "https://runner.yeelinks.com.cn/hosts/add?code=BCDF-GHJK".into(),
            expires_in_secs: 600, interval_secs: 5,
        };
        let fx = m.handle(EnrollmentEvent::StartSucceeded(resp), 100).unwrap();
        assert!(matches!(fx[1], EnrollmentEffect::SchedulePoll { after_secs: 5 }));
        // Poll past expiresIn+5min window => Expired stop.
        let fx = m.handle(EnrollmentEvent::PollPending, 100 + 600 + 301).unwrap();
        assert_eq!(fx, vec![EnrollmentEffect::ReportStopped {
            reason: StoppedReason::Expired }]);

        // Full path with account confirmation.
        let mut m = EnrollmentMachine::new(true);
        m.handle(EnrollmentEvent::StartRequested, 0).unwrap();
        m.handle(EnrollmentEvent::StartSucceeded(StartEnrollmentResponse {
            device_code: "d".into(), user_code: "u".into(),
            verification_uri: "https://x".into(),
            verification_uri_complete: "https://x".into(),
            expires_in_secs: 600, interval_secs: 5 }), 0).unwrap();
        let approved = ApprovedEnrollment {
            host_id: "42".into(),
            relay_url: "wss://runner.yeelinks.com.cn/relay/host".into(),
            account: Account { username: "boss".into(),
                               display_name: "Boss".into() },
            claim_expires_at: "2027-01-02T00:00:00Z".into(),
        };
        let fx = m.handle(
            EnrollmentEvent::PollApproved(approved), 10).unwrap();
        assert!(fx.contains(&EnrollmentEffect::PersistEnrollment {
            activated: false }));
        assert!(matches!(m.state, EnrollmentState::ConfirmingAccount { .. }));
        m.handle(EnrollmentEvent::AccountConfirmed, 11).unwrap();
        // Welcome with wrong hostId stops as UpdateRequired.
        let fx = m.handle(EnrollmentEvent::RelayWelcome {
            host_id: "999".into(), name: "HP".into(),
            account: Account { username: "boss".into(),
                               display_name: "Boss".into() } }, 12).unwrap();
        assert_eq!(fx, vec![EnrollmentEffect::ReportStopped {
            reason: StoppedReason::UpdateRequired }]);
        // Retry from stopped is allowed; reset needs confirmation.
        assert!(m.handle(EnrollmentEvent::ResetIdentityRequested {
            confirmed: false }, 13).is_err());
        m.handle(EnrollmentEvent::RetryRequested, 13).unwrap();
    }

    #[test]
    fn backoff_and_close_mappings() {
        assert_eq!(reconnect_backoff_cap_ms(0), 1000);
        assert_eq!(reconnect_backoff_cap_ms(6), 60_000);
        assert_eq!(reconnect_backoff_cap_ms(99), 60_000);
        assert!(reconnect_delay_ms(3, u64::MAX) < 8000);
        assert_eq!(relay_client_close(4409), RelayClientClose::Offline);
        assert_eq!(relay_client_close(1000), RelayClientClose::RouteClosed);
    }

    #[test]
    fn presence_heartbeat() {
        let mut p = PresenceMachine::new();
        p.begin_connect(0);
        assert_eq!(p.tick(9), None);
        assert_eq!(p.tick(10), Some(PresenceEffect::WelcomeTimedOut));
        p.begin_connect(0);
        p.on_welcome(1);
        assert_eq!(p.tick(10), None);
        assert_eq!(p.tick(11), Some(PresenceEffect::SendPing));
        // No frame within 5 s of the ping => dead.
        assert_eq!(p.tick(16), Some(PresenceEffect::DeclareDead));
        p.begin_connect(20);
        p.on_welcome(20);
        assert_eq!(p.probe(25), Some(PresenceEffect::SendPing));
        p.on_frame(27);
        assert_eq!(p.tick(29), None);
        assert_eq!(p.probe(30), Some(PresenceEffect::SendPing));
        assert_eq!(p.tick(33), Some(PresenceEffect::DeclareDead));
    }

    #[test]
    fn control_frames_and_relay_wrap() {
        let hello = build_control_hello(&host_info());
        match parse_control_frame(&hello.to_string()).unwrap() {
            ControlFrame::Hello { host, features } => {
                assert_eq!(host.hostname, "HP");
                assert_eq!(features, vec!["channels".to_string()]);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse_control_frame(r#"{"type":"futureThing","x":1}"#).unwrap(),
            ControlFrame::Unknown { .. }));
        assert!(parse_control_frame(r#"{"type":"channelOpen","channel":0}"#)
                .is_err());
        let wrapped = wrap_relay_frame(17, &[6, 1, 2]).unwrap();
        assert_eq!(unwrap_relay_frame(&wrapped).unwrap(), (17, &[6, 1, 2][..]));
        assert!(wrap_relay_frame(0, &[6]).is_err());
    }

    #[test]
    fn directory_parse_strips_local_fields_and_merges() {
        let rows = parse_list_account_hosts(&json!({"hosts": [
            {"id": "7383920468475904", "name": "Mac Studio",
             "info": host_info().to_json(),
             "fingerprint": "300c 9c96 03b9 2a4b 39ed",
             "online": true, "connectedAt": "2026-10-23T00:00:00Z",
             "self": false,
             // Hub must not be able to inject local fields:
             "paired": true,
             "lanEndpoint": {"address": "10.0.0.9", "port": 41920}},
            {"id": "999", "name": "Mac Studio (dup)",
             "fingerprint": "300c 9c96 03b9 2a4b 39ed",
             "online": false, "lastSeenAt": "2026-10-22T00:00:00Z",
             "self": false},
        ]})).unwrap();
        assert_eq!(rows[0].id, fp());
        assert_eq!(rows[0].relay_host_id, Some(7383920468475904));
        assert!(!rows[0].paired && rows[0].lan_endpoint.is_none());
        // One bad row fails the whole table.
        assert!(parse_list_account_hosts(&json!({"hosts": [
            {"id": "not-numeric", "fingerprint": "300c 9c96 03b9 2a4b 39ed"}
        ]})).is_err());

        let paired: BTreeSet<Fingerprint> = [fp()].into_iter().collect();
        let merged = merge_directory(rows, &paired, vec![]);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].online && merged[0].paired);
        assert_eq!(merged[0].relay_host_aliases, vec![999]);
        assert_eq!(directory_cache_ttl_secs(true), 60);
    }

    #[test]
    fn companion_negotiation_runner15() {
        assert_eq!(negotiate_version(&[1]), Some(1));
        assert_eq!(negotiate_version(&[2, 3]), None);
        let hello = Hello::runner15("1.0.7");
        assert_eq!(hello.to_json(), json!({
            "type": "hello", "versions": [1],
            "client": "ios", "build": "1.0.7"}));
        assert_eq!(hello.client.device_kind(), "phone");

        let all = host_features();
        let full: Vec<&str> = all.iter().map(|f| f.as_str()).collect();
        let welcome = Welcome::from_json(&welcome_json(&full)).unwrap();
        let compat = assess_runner15(&welcome);
        assert!(compat.usable() && compat.can_resume_terminal
                && compat.use_companion_ping && compat.missing_optional.is_empty());
        assert_eq!(welcome.lan.as_ref().unwrap().address, "192.168.1.5");

        // Old host: no ping/terminalResume => degraded, still usable.
        let old = Welcome::from_json(&welcome_json(
            &["overview", "attach", "input", "detach", "viewport",
              "takeControl", "futureFeature"])).unwrap();
        let compat = assess_runner15(&old);
        assert!(compat.usable() && !compat.can_resume_terminal
                && !compat.use_companion_ping);
        assert!(old.features.has(&Feature::Unknown("futureFeature".into())));
        // Missing a required feature => not usable.
        let bare = Welcome::from_json(&welcome_json(&["overview"])).unwrap();
        assert!(!assess_runner15(&bare).usable());
        assert!(Welcome::from_json(&json!({
            "type": "welcome", "version": 2})).is_err());
    }

    #[test]
    fn companion_gate() {
        let welcome = Welcome::from_json(&welcome_json(&["overview"])).unwrap();
        let mut gate = CompanionGateMachine::new();
        // Pre-hello request closes the channel.
        assert_eq!(gate.on_message(&build_overview_request(1), &welcome),
                   GateOutcome::CloseChannel);
        let mut gate = CompanionGateMachine::new();
        assert!(matches!(gate.on_message(
            &Hello::runner15("1.0.7").to_json(), &welcome),
            GateOutcome::SendWelcome(_)));
        assert_eq!(gate.on_message(&build_overview_request(1), &welcome),
                   GateOutcome::Proceed);
        // Second hello closes.
        assert_eq!(gate.on_message(
            &Hello::runner15("1.0.7").to_json(), &welcome),
            GateOutcome::CloseChannel);
        let mut gate = CompanionGateMachine::new();
        assert!(matches!(gate.on_message(&json!({
            "type": "hello", "versions": [9], "client": "ios",
            "build": "x"}), &welcome),
            GateOutcome::UnsupportedVersion { min: 1, max: 1 }));
    }

    #[test]
    fn request_builders() {
        let mut ids = IdAllocator::new();
        assert_eq!((ids.next_id(), ids.next_id()), (1, 2));
        let features = FeatureSet::from_json(Some(&json!(["attach"])));
        let attach = AttachRequest {
            session: "s1".into(), cols: 1000, rows: 1,
            cell_width: None, cell_height: None,
            control: AttachControl::parse("bogus"),
            history: None, resume: Some(77),
        };
        let v = attach.to_json(5, &features);
        assert_eq!(v["cols"], 512); // clamped
        assert_eq!(v["rows"], 8);
        assert_eq!(v["control"], "ifFree"); // unknown => ifFree
        assert!(v["history"].is_null());
        assert!(v.get("resume").is_none()); // no terminalResume feature
        let features = FeatureSet::from_json(
            Some(&json!(["attach", "terminalResume"])));
        assert_eq!(attach.to_json(5, &features)["resume"], 77);

        assert_eq!(build_input_request(6, "s1", b"hi")["data"], "aGk=");
        assert_eq!(build_viewport_request(7, "s1", 80, 24, true)["type"],
                   "takeControl");
        let shell = ActionRequest::StartShell {
            project: None, cwd: Some("/tmp".into()), cols: 80, rows: 24,
        }.to_json(8).unwrap();
        assert_eq!(shell, json!({"type": "startShell", "id": 8,
                                 "cwd": "/tmp", "cols": 80, "rows": 24}));
        let archive = ActionRequest::Archive {
            target_kind: "session".into(), target_id: "s1".into(),
            with_missions: None }.to_json(9).unwrap();
        assert_eq!(archive["target"], json!({"kind": "session", "id": "s1"}));
        assert!(ActionRequest::Generic {
            action_type: "dropTables".into(), fields: Map::new(),
        }.to_json(10).is_err());
        assert!(ActionRequest::Generic {
            action_type: "pin".into(),
            fields: json!({"target": {"kind": "tab", "id": "t"},
                           "pinned": true, "id": 999})
                .as_object().unwrap().clone(),
        }.to_json(10).map(|v| v["id"] == 10).unwrap_or(false));
    }

    #[test]
    fn inbound_parsing_and_overview() {
        let overview = parse_inbound(&json!({
            "type": "overview",
            "projects": [{"id": "p1", "name": "P"}],
            "tabs": [{"id": "t1"}],
            "missions": [{"id": "m1", "title": "M", "state": "running",
                          "pinned": false,
                          "members": [{"handle": "lead", "session": "s1"}],
                          "asks": [{"question": "q1"}]}],
            "sessions": {"s1": {"kind": "agent", "title": "pi",
                                "runtime": "pi", "cwd": "/tmp",
                                "status": "needsYou", "reason": "approval",
                                "unread": true}},
            "terminalPalette": {"background": "#000"},
        }).to_string()).unwrap();
        match overview {
            Inbound::Overview(o) => {
                assert_eq!(o.project_ids, vec!["p1"]);
                assert_eq!(o.sessions["s1"].status, SessionStatus::NeedsYou);
                assert!(o.sessions["s1"].unread && o.has_terminal_palette);
                assert_eq!(o.missions[0].ask_count, 1);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(SessionStatus::parse("weird").effective(),
                   SessionStatus::Idle);
        match parse_inbound(r#"{"type":"error","id":3,"code":"nope",
                                "message":"x"}"#).unwrap() {
            Inbound::Error { code, .. } =>
                assert_eq!(code, CompanionErrorCode::Failed),
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse_inbound(r#"{"type":"futurePush"}"#).unwrap(),
                         Inbound::Unknown { .. }));
        assert!(parse_inbound("not json").is_err());
        assert!(parse_inbound(r#"{"id":1}"#).is_err());
        // Host-side request verdicts.
        assert!(matches!(validate_client_request(
            &json!({"type": "overview", "id": 1})),
            RequestVerdict::Proceed { .. }));
        match validate_client_request(&json!({"type": "nope", "id": 2})) {
            RequestVerdict::ReplyError(v) =>
                assert_eq!(v["code"], "unknownRequest"),
            other => panic!("{other:?}"),
        }
        match validate_client_request(&json!({"type": "overview"})) {
            RequestVerdict::ReplyError(v) =>
                assert_eq!(v["code"], "badRequest"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn attach_tracker_seq_and_input_gate() {
        let mut tracker = AttachTracker::new();
        assert!(tracker.require_attached("s1").is_err());
        tracker.note_attach_sent("s1", 80, 24);
        assert!(tracker.require_attached("s1").is_ok());
        let snapshot = parse_inbound(&json!({
            "type": "snapshot", "session": "s1", "seq": 10,
            "cols": 80, "rows": 24, "data": b64_encode(b"screen"),
            "more": false}).to_string()).unwrap();
        assert!(tracker.apply(&snapshot).unwrap());
        assert_eq!(tracker.resume_seq("s1"), Some(10));
        let output = parse_inbound(&json!({
            "type": "output", "session": "s1", "seq": 9,
            "data": b64_encode(b"x")}).to_string()).unwrap();
        assert!(tracker.apply(&output).is_err()); // seq regression
        let resized = parse_inbound(&json!({
            "type": "resized", "session": "s1", "seq": 11,
            "cols": 100, "rows": 30,
            "controller": {"kind": "desktop", "name": "HP"}})
            .to_string()).unwrap();
        tracker.apply(&resized).unwrap();
        assert_eq!(tracker.get("s1").unwrap().controller,
                   ControllerKind::Desktop);
        let closed = parse_inbound(
            r#"{"type":"closed","session":"s1","reason":"exited"}"#).unwrap();
        tracker.apply(&closed).unwrap();
        assert!(!tracker.is_attached("s1"));
    }

    #[test]
    fn channel_frames_records_credit() {
        let frame = encode_channel_frame(
            ChannelFrameKind::Connect, &[0u8; 96]).unwrap();
        assert_eq!(decode_channel_frame(&frame).unwrap().0,
                   ChannelFrameKind::Connect);
        assert!(encode_channel_frame(
            ChannelFrameKind::Connect, &[0u8; 95]).is_err());
        assert_eq!(RejectReason::parse("unknownDevice"),
                   RejectReason::UnknownDevice);
        assert_eq!(RejectReason::parse("???"), RejectReason::BadHandshake);

        let message = vec![b'x'; MAX_RECORD_BODY_BYTES * 2 + 5];
        let records = fragment_message(&message).unwrap();
        assert_eq!(records.len(), 3);
        let mut reassembler = RecordReassembler::new();
        assert!(reassembler.feed(&records[0]).unwrap().is_none());
        assert!(reassembler.feed(&records[1]).unwrap().is_none());
        assert_eq!(reassembler.feed(&records[2]).unwrap().unwrap(), message);
        assert!(fragment_message(&vec![0; MAX_COMPANION_MESSAGE_BYTES + 1])
                .is_err());
        assert_eq!(RecordReassembler::credit_delta(
            &encode_credit_record(12345)), Some(12345));

        let mut credit = CreditWindow::new();
        credit.try_send(1000).unwrap();
        assert!(credit.try_send(RECORD_INITIAL_CREDIT as usize).is_err());
        credit.on_credit_received(1082);
        assert_eq!(credit.send_credit, RECORD_INITIAL_CREDIT);
        assert!(credit.note_received_processed(1000).is_none());
        assert_eq!(credit.note_received_processed(64 * 1024),
                   Some(64 * 1024 + 1000));
    }

    #[test]
    fn crypto_is_explicitly_unimplemented() {
        let mut crypto = UnimplementedCrypto;
        assert!(matches!(crypto.seal(b"x"),
            Err(HubError::CryptoNotImplemented(_))));
        assert!(matches!(crypto.open(b"x"),
            Err(HubError::CryptoNotImplemented(_))));
        assert!(matches!(crypto.write_message(b""),
            Err(HubError::CryptoNotImplemented(_))));
        assert!(matches!(CPace::start(&crypto, b"123456",
                                      PROLOGUE_PAIR_PIN, &[0; 16]),
            Err(HubError::CryptoNotImplemented(_))));
        assert!(!crypto.is_complete());
    }

    #[test]
    fn pairing_machines_and_guard() {
        // PIN pairing off-relay is refused before any crypto.
        assert!(PairClientMachine::new(
            PairMode::Pin, RouteKind::Lan, fp()).is_err());
        let mut pair = PairClientMachine::new(
            PairMode::Link, RouteKind::Lan, fp()).unwrap();
        pair.opener_sent().unwrap();
        pair.on_pair_reply(128).unwrap();
        // Wrong fingerprint fails closed before PairFinish.
        let other = Fingerprint::parse("aaaa bbbb cccc dddd eeee").unwrap();
        assert!(pair.on_fingerprint_checked(&other).is_err());
        assert_eq!(pair.state, PairClientState::Failed);

        let mut pair = PairClientMachine::new(
            PairMode::Pin, RouteKind::Relay, fp()).unwrap();
        pair.opener_sent().unwrap();
        pair.on_pair_reply(128).unwrap();
        pair.on_fingerprint_checked(&fp()).unwrap();
        assert_eq!(pair.state, PairClientState::AwaitingFirstData);
        pair.on_first_data_decrypted().unwrap();
        assert_eq!(pair.state, PairClientState::Trusted);

        assert!(valid_pin("123456") && is_weak_pin("123456"));
        assert!(!valid_pin("12345a"));
        assert!(valid_device_name("boss-iPhone"));
        assert!(!valid_device_name("bad\nname"));

        let mut guard = PairHostGuard::default();
        assert_eq!(guard.admit_opener(
            PairMode::Pin, RouteKind::Lan, true, 0),
            Err(RejectReason::BadHandshake));
        assert_eq!(guard.admit_opener(
            PairMode::Pin, RouteKind::Relay, false, 0),
            Err(RejectReason::NoPin));
        for _ in 0..4 {
            assert_eq!(guard.note_pin_failure(), RejectReason::WrongPin);
        }
        assert_eq!(guard.note_pin_failure(), RejectReason::PinLocked);
        guard.unlock_pin();
        guard.open_window(1000);
        assert!(guard.window_open(1000 + 299));
        assert!(!guard.window_open(1000 + 300));
        for _ in 0..4 { assert!(!guard.note_link_failure()); }
        assert!(guard.note_link_failure()); // window burned
        assert!(!guard.window_open(1000));
        assert!(!guard.pin_locked); // link failures don't lock PIN

        let mut ik = IkClientMachine::new(RouteKind::Lan);
        ik.connect_sent(96).unwrap();
        assert_eq!(ik.on_reject(RejectReason::UnknownDevice),
                   IkRejectAction::SkipRouteKeepPairing);
        let mut ik = IkClientMachine::new(RouteKind::Relay);
        ik.connect_sent(96).unwrap();
        assert_eq!(ik.on_reject(RejectReason::UnknownDevice),
                   IkRejectAction::SurfaceErrorKeepPairing);
    }

    #[test]
    fn route_race_planning() {
        let policy = RoutePolicy::default_policy();
        let candidates = RouteCandidates {
            lan: Some(Endpoint::new("192.168.1.5", 41920).unwrap()),
            tailscale: None,
            relay_host_id: Some(42), relay_online: true,
        };
        let plan = plan_route_race(&candidates, &policy).unwrap();
        assert_eq!(plan.immediate, vec![RouteKind::Lan]);
        assert_eq!(plan.relay_delay_ms, Some(500));

        // Direct fails fast => relay dialed without waiting.
        let mut race = RouteRace::new(plan.clone());
        assert_eq!(race.on_failure(RouteKind::Lan),
                   RaceDecision::DialRelayNow);
        assert_eq!(race.on_success(RouteKind::Relay),
                   RaceDecision::Winner(RouteKind::Relay));

        // Direct wins inside the head-start => relay never dialed.
        let mut race = RouteRace::new(plan);
        assert_eq!(race.on_success(RouteKind::Lan),
                   RaceDecision::Winner(RouteKind::Lan));
        assert_eq!(race.on_relay_delay_elapsed(), RaceDecision::Wait);

        // Relay-first policy dials relay immediately.
        let relay_first = RoutePolicy {
            order: vec![RouteKind::Relay, RouteKind::Lan],
            disabled: BTreeSet::new(),
        };
        let plan = plan_route_race(&candidates, &relay_first).unwrap();
        assert_eq!(plan.immediate, vec![RouteKind::Relay]);
        assert_eq!(plan.relay_delay_ms, None);

        // Offline relay + no direct endpoint => no route.
        let none = RouteCandidates {
            relay_host_id: Some(42), relay_online: false,
            ..Default::default()
        };
        assert!(plan_route_race(&none, &policy).is_err());
        // Disabling everything is invalid.
        let mut disabled = RoutePolicy::default_policy();
        disabled.disabled = [RouteKind::Lan, RouteKind::Tailscale,
                             RouteKind::Relay].into_iter().collect();
        assert!(disabled.validate().is_err());
        assert_eq!(probe_backoff_secs(0), 30);
        assert_eq!(probe_backoff_secs(5), 120);
        assert_eq!(higher_priority_available(
            RouteKind::Relay, &candidates, &policy), vec![RouteKind::Lan]);
    }

    #[test]
    fn direct_gate_and_address_classes() {
        assert!(validate_direct_upgrade(
            "/runner/v1/channel", false, 0, 0).is_ok());
        assert!(validate_direct_upgrade(
            "/runner/v1/channel", true, 0, 0).is_err()); // Origin header
        assert!(validate_direct_upgrade("/other", false, 0, 0).is_err());
        assert!(validate_direct_upgrade(
            "/runner/v1/channel", false, 8, 0).is_err());
        assert!(is_private_lan_ipv4("192.168.1.5"));
        assert!(is_private_lan_ipv4("172.20.0.1"));
        assert!(!is_private_lan_ipv4("172.32.0.1"));
        assert!(!is_private_lan_ipv4("100.64.0.1")); // CGNAT, not LAN
        assert!(!is_private_lan_ipv4("127.0.0.1"));
        assert!(is_tailscale_addr("100.100.1.2"));
        assert!(is_tailscale_addr("fd7a:115c:a1e0::1"));
        assert!(!is_tailscale_addr("192.168.1.5"));
    }

    #[test]
    fn endpoint_learning_respects_user_entries() {
        let welcome = Welcome::from_json(&welcome_json(&["overview"])).unwrap();
        let mut lan = LearnedEndpoint { endpoint: None, auto_learned: true };
        let mut ts = LearnedEndpoint {
            endpoint: Some(Endpoint::new("my-ts-name", 41920).unwrap()),
            auto_learned: false,
        };
        apply_welcome_endpoints(&mut lan, &mut ts, &welcome);
        assert_eq!(lan.endpoint.unwrap().address, "192.168.1.5");
        assert_eq!(ts.endpoint.unwrap().address, "my-ts-name");
    }

    #[test]
    fn pairing_link_roundtrip_and_rejections() {
        let link = PairingLink {
            fingerprint: fp(),
            secret: vec![9u8; 16],
            name: Some("HP".into()),
            lan: Some("192.168.1.5".into()),
            tailscale: None,
            port: Some(DEFAULT_DIRECT_PORT), // omitted on build
            relay_host_id: Some(42),
            origin: None,
        };
        let uri = build_pairing_link(&link);
        assert!(!uri.contains("&p="));
        let parsed = parse_pairing_link(&uri).unwrap();
        assert_eq!(parsed.fingerprint, fp());
        assert_eq!(parsed.secret, vec![9u8; 16]);
        assert_eq!(parsed.relay_host_id, Some(42));
        assert!(!format!("{parsed:?}").contains("CQk"));
        // Duplicate parameter rejected; unknown ignored.
        assert!(parse_pairing_link(&format!("{uri}&n=again")).is_err());
        assert!(parse_pairing_link(&format!("{uri}&future=1")).is_ok());
        assert!(parse_pairing_link(
            "runner://pair?v=2&fp=300c9c9603b92a4b39ed&k=AAAAAAAAAAAAAAAAAAAAAA")
            .is_err());
    }
}
