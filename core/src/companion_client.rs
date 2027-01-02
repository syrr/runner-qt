//! P2 companion client driver: runner-qt as a hub/companion
//! client in its own right (02 §4.2, §5, §6, §8, §9), instead
//! of delegating remote nodes through the official local
//! `runnerd`.
//!
//! This module is the *driver* layer over the three existing
//! layers; it reimplements none of them:
//! * [`crate::hub`] — wire shapes, directory merge, route-race
//!   plan/state machine, records framing/credit, pairing/IK
//!   state machines, companion builders/parsers.
//! * [`crate::crypto`] — Noise IK / XXpsk3 (`NoiseSession`),
//!   CPace ristretto255 (`RistrettoCpace`), static keypairs,
//!   fingerprints.
//! * [`crate::transport`] — hub RPC (`execute_rpc`), relay and
//!   direct WebSocket dials (`connect_relay_client`,
//!   `connect_direct`), blocking `WsConnection`.
//!
//! Shape: one manager thread owns the account directory
//! (merge + 5 s/60 s cache, 02 §4.2) and one worker thread per
//! host owns that host's channel (route race, Noise handshake,
//! companion v1 session, reconnect/latency). All I/O is
//! blocking on those threads; the UI talks to
//! [`CompanionClient`] (commands in) and receives
//! [`ClientEvent`]s through a [`CompanionEventSink`]
//! (callback out). [`ClientEvent::to_json`] mirrors the JSON
//! event shapes `local.rs` already emits to Qt (`nodes`,
//! `hostState`, `welcome`, `overview`, `status`, `snapshot`,
//! `output`, `resized`, `closed`, `result`, `error`, …) so the
//! Qt side can consume this driver with minimal changes.
//!
//! Persistence and secrets are *not* owned here: the caller
//! supplies a [`ClientStore`] (enrollment credential, per-host
//! client keys, local directory rows with learned/manual
//! endpoints and route policy). This module never reads the
//! official Runner's secret store or data directory; a store
//! implementation must use runner-qt's own namespace
//! (02 §7 is the official layout, for reference only).
//! [`MemoryClientStore`] is provided for tests/prototyping and
//! persists nothing.
//!
//! Behaviour notes (all values from 02 unless stated):
//! * Directory: hub rows are stripped of local fields by
//!   `hub::parse_list_account_hosts`; local endpoints/policy
//!   are overlaid after `hub::merge_directory` (which alone
//!   would drop them for hub-listed hosts). Cache TTL 5 s,
//!   60 s after a 429/`resource_exhausted`. No periodic polling
//!   by default (`directory_poll: None`): refresh is manual,
//!   on connect when stale, or after pairing/learning — hub
//!   traffic stays at or below the official client's.
//! * Route race (IK reconnect): direct routes ranked before
//!   relay dial concurrently (LAN 2 s, Tailscale 3 s), relay
//!   joins after the 500 ms head-start or immediately when
//!   every direct route has failed. A route only "wins" after
//!   IK + companion `hello`/`welcome`; losers are cancelled
//!   (checked between handshake frames) and dropped. While
//!   connected on a lower-priority route, higher routes are
//!   probed with 30/60/120 s backoff and the channel switches
//!   on probe success (old channel closed first so the host
//!   parks terminal streams in linger; re-attach carries
//!   `resume` when the host advertises `terminalResume`).
//! * Pairing is deliberately *sequential* over routes, unlike
//!   the IK race: a raced `PairFinish` could burn the
//!   one-time link window / count extra PIN failures on the
//!   losing routes. PIN pairing is relay-only and stops at
//!   the first reject; link pairing tries the next route only
//!   for route-local failures (dial error, fingerprint
//!   mismatch on a direct route, `unknownDevice`-style
//!   skips), never after a secret verdict (`wrongPin`,
//!   `pinLocked`, `noPin`). Modes never cross-try: the
//!   prologue comes from `PairMode` alone. The new client key
//!   is persisted only after the first Data frame decrypts
//!   (02 §6.2); a failed re-pair leaves the old key intact.
//! * Companion session: `hello{versions:[1],client:"runner"}`
//!   → `welcome` (endpoints learned, respecting manual
//!   entries), then overview + re-attach of desired sessions.
//!   Requests carry locally allocated ids; overview/attach/
//!   action requests time out after `request_timeout`
//!   (30 s default, 02 §9). Records credit flow control is
//!   enforced both ways; outbound records queue (bounded)
//!   while credit is exhausted. Output pacing
//!   (128 KiB/500 ms, 02 §6.4) is not implemented client-side;
//!   credit + the 768 KiB in-flight cap bound the burst.
//! * Liveness/latency: 15 s without a frame sends a companion
//!   `ping` (or a WebSocket ping when the host does not
//!   advertise the feature); 3 s more without any frame
//!   declares the channel dead and reconnects. Pong RTT feeds
//!   an EWMA latency tracker and a [`ClientEvent::Latency`].
//! * Reconnect: full-jitter backoff (`hub::reconnect_delay_ms`,
//!   cap 60 s), attempt counter reset after a connection
//!   survives ≥ 60 s. Terminal conditions park instead of
//!   hammering: relay `unknownDevice` (pairing kept, surface
//!   `needsPin`), relay close 4401 (credential rejected),
//!   unsupported companion version, missing client key /
//!   credential. A manual connect, directory update, or
//!   pairing un-parks.
//!
//! Not wired in yet: `lib.rs` does not declare this module
//! (integration — backend selection, Qt command routing, a
//! persistent [`ClientStore`] — is a separate reviewed step),
//! so nothing here runs in the shipped client and delegate
//! behaviour is unchanged.

#![allow(dead_code)]

use crate::crypto::{
    fingerprint_of, generate_static_keypair, public_from_private, random_sid,
    NoiseSession, NoiseTransport, RistrettoCpace,
};
use crate::hub::{
    self, ActionRequest, AttachControl, AttachRequest, AttachTracker,
    ChannelFrameKind, ClientKind, CompanionErrorCode, Computer,
    ComputerRoutePolicy, CredentialRef, Endpoint, Feature, Fingerprint, Hello,
    HubError, IdAllocator, IkClientMachine, IkRejectAction, Inbound,
    LearnedEndpoint, NoiseHandshake, Origin, Overview, PairClientMachine,
    PairMode, PublicKey32, RaceDecision, RecordReassembler,
    RejectReason, RelayClientClose, RouteCandidates, RouteKind, RoutePolicy,
    TransportCipher, Welcome,
};
use crate::transport::{
    connect_direct, connect_relay_client, execute_rpc, TransportConfig,
    TransportError, WsConnection, WsEvent,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

// ---------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------

#[derive(Debug)]
pub enum ClientError {
    Hub(HubError),
    Transport(TransportError),
    /// Caller-supplied store failed; message is the store's.
    Store(String),
    /// Peer violated companion/channel protocol.
    Protocol(String),
    /// Host rejected the handshake frame (02 §6.1).
    Reject { route: RouteKind, reason: RejectReason },
    /// Relay closed the client socket with an application code
    /// (02 §2.2); `close` is the hub mapping of `code`.
    RelayClose { code: Option<u16>, close: RelayClientClose },
    Timeout(&'static str),
    /// No client key for this host: pair first.
    NotPaired(Fingerprint),
    /// No enrollment credential in the store (relay/directory
    /// need one; pure direct pairing/connect does not).
    NoCredential,
    /// Enrollment exists but the credential has not been
    /// activated by a first relay-host welcome yet. Hub
    /// rejects directory RPCs with 401 in this state
    /// (boss真机 2027-01-02), and upstream gates its
    /// directory on signed_in (Connected/Connecting/
    /// Reconnecting/Paused), so never spend the credential
    /// before activation.
    NotActivated,
    /// Hub answered the directory RPC with 401 although a
    /// (supposedly activated) credential was presented:
    /// credential revoked/expired server-side. Carries the
    /// redacted hub detail.
    DirectoryUnauthorized(String),
    NotConnected(Fingerprint),
    FeatureMissing(Feature),
    QueueFull(&'static str),
    Cancelled,
    /// Fingerprint seen in pairing msg2 != expected. Carries
    /// the seen fingerprint for the UI; never a secret.
    FingerprintMismatch { expected: Fingerprint, seen: Fingerprint },
    InvalidConfig(String),
}

impl ClientError {
    /// Stable machine-readable code for UI events.
    pub fn code(&self) -> &'static str {
        match self {
            ClientError::Hub(_) => "hub",
            ClientError::Transport(e) => match e {
                TransportError::Timeout(_) => "timeout",
                TransportError::UpgradeRejected { status: 401, .. } => {
                    "unauthenticated"
                }
                TransportError::HttpStatus { status: 429, .. } => {
                    "rateLimited"
                }
                TransportError::HttpStatus { .. } => "hubHttp",
                _ => "transport",
            },
            ClientError::Store(_) => "store",
            ClientError::Protocol(_) => "protocol",
            ClientError::Reject { reason, .. } => match reason {
                RejectReason::NoPin => "noPin",
                RejectReason::PinLocked => "pinLocked",
                RejectReason::WrongPin => "wrongPin",
                RejectReason::UnknownDevice => "unknownDevice",
                RejectReason::Busy => "busy",
                RejectReason::BadHandshake => "badHandshake",
            },
            ClientError::RelayClose { close, .. } => match close {
                RelayClientClose::Unauthenticated => "unauthenticated",
                RelayClientClose::NotFound => "notFound",
                RelayClientClose::Offline => "offline",
                RelayClientClose::ChannelsUnsupported => {
                    "channelsUnsupported"
                }
                RelayClientClose::TooManyChannels => "tooManyChannels",
                RelayClientClose::RouteClosed => "routeClosed",
            },
            ClientError::Timeout(_) => "timeout",
            ClientError::NotPaired(_) => "notPaired",
            ClientError::NoCredential => "noCredential",
            ClientError::NotActivated => "notActivated",
            ClientError::DirectoryUnauthorized(_) => {
                "unauthenticated"
            }
            ClientError::NotConnected(_) => "notConnected",
            ClientError::FeatureMissing(_) => "featureMissing",
            ClientError::QueueFull(_) => "queueFull",
            ClientError::Cancelled => "cancelled",
            ClientError::FingerprintMismatch { .. } => {
                "fingerprintMismatch"
            }
            ClientError::InvalidConfig(_) => "invalidConfig",
        }
    }

    /// True for a 429 / `resource_exhausted` directory answer,
    /// which stretches the directory cache TTL to 60 s.
    pub fn is_rate_limited(&self) -> bool {
        match self {
            ClientError::Transport(TransportError::HttpStatus {
                status,
                code,
                ..
            }) => {
                *status == 429
                    || *code == hub::RpcErrorCode::ResourceExhausted
            }
            ClientError::Transport(TransportError::UpgradeRejected {
                status: 429,
                ..
            }) => true,
            _ => false,
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Hub(e) => write!(f, "{e}"),
            ClientError::Transport(e) => write!(f, "{e}"),
            ClientError::Store(m) => write!(f, "client store: {m}"),
            ClientError::Protocol(m) => {
                write!(f, "companion protocol: {}", hub::redact(m))
            }
            ClientError::Reject { route, reason } => write!(
                f,
                "host rejected {} handshake: {}",
                route.as_str(),
                reason.as_str()
            ),
            ClientError::RelayClose { code, close } => {
                write!(f, "relay closed channel ({code:?}): {close:?}")
            }
            ClientError::Timeout(what) => write!(f, "timeout: {what}"),
            ClientError::NotPaired(fp) => {
                write!(f, "host {fp} is not paired")
            }
            ClientError::NoCredential => {
                // Fresh machine in builtin mode before
                // enrollment (boss, second machine
                // 2027-01-02): guidance, not raw English.
                write!(
                    f,
                    "尚未注册自有身份，远程节点不可用；\
                     本机不受影响。请到设置 → 账户 → \
                     开始注册，注册并激活后即可看到远程节点"
                )
            }
            ClientError::NotActivated => {
                write!(
                    f,
                    "自有身份已注册但未激活：等待首次 relay \
                     连接激活后再查远程节点；长时间未激活\
                     请在设置 → 账户注销后重新注册"
                )
            }
            ClientError::DirectoryUnauthorized(detail) => {
                write!(
                    f,
                    "hub 拒绝账号目录查询 ListAccountHosts\
                     （HTTP 401）：自有身份凭据未激活或已失效。\
                     请在设置 → 账户确认注册状态；仍失败\
                     请注销后重新注册。（{}）",
                    hub::redact(detail)
                )
            }
            ClientError::NotConnected(fp) => {
                write!(f, "host {fp} is not connected")
            }
            ClientError::FeatureMissing(feature) => write!(
                f,
                "host does not advertise feature {}",
                feature.as_str()
            ),
            ClientError::QueueFull(what) => write!(f, "queue full: {what}"),
            ClientError::Cancelled => write!(f, "cancelled"),
            ClientError::FingerprintMismatch { expected, seen } => write!(
                f,
                "host fingerprint mismatch: expected {expected}, saw {seen}"
            ),
            ClientError::InvalidConfig(m) => {
                write!(f, "invalid companion client config: {m}")
            }
        }
    }
}
impl std::error::Error for ClientError {}
impl From<HubError> for ClientError {
    fn from(e: HubError) -> Self {
        ClientError::Hub(e)
    }
}
impl From<TransportError> for ClientError {
    fn from(e: TransportError) -> Self {
        ClientError::Transport(e)
    }
}

pub type ClientResult<T> = Result<T, ClientError>;

// ---------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------

pub struct CompanionClientConfig {
    pub origin: Origin,
    pub transport: TransportConfig,
    /// `hello.build` (client kind is always `"runner"`: this
    /// is a desktop client, 02 §8.1).
    pub build: String,
    /// Device name sent in the PairFinish payload; shown in
    /// the host's trust table. Must satisfy
    /// `hub::valid_device_name`.
    pub device_name: String,
    /// Global route priority; per-computer overrides come from
    /// the store's local rows.
    pub route_policy: RoutePolicy,
    /// This machine's own host fingerprint, when enrolled:
    /// marks the self row and refuses channels to self.
    pub self_fingerprint: Option<Fingerprint>,
    /// Handshake + hello budget (02 §6.1: 30 s).
    pub handshake_timeout: Duration,
    /// Relay dial budget (direct routes use their 2 s/3 s).
    pub relay_dial_timeout: Duration,
    /// Overview/attach/action request budget (02 §9: 30 s).
    pub request_timeout: Duration,
    /// Idle time before a liveness ping. Upstream client
    /// pings every 5 s (route.rs PING_INTERVAL); pinging
    /// only after 15 s idle risks hub/host idle reaping
    /// on relay (boss真机 disconnect, 2027-01-02).
    pub idle_ping: Duration,
    /// Silence after a liveness ping before declaring the
    /// channel dead (upstream PING_TIMEOUT: 10 s; 3 s was
    /// tight enough for relay jitter to false-positive).
    pub liveness_timeout: Duration,
    /// Cap on queued outbound record bytes while credit is
    /// exhausted.
    pub outbound_queue_cap: usize,
    /// Cap on terminal input buffered per session while its
    /// attach is not yet established.
    pub input_queue_cap: usize,
    /// Optional directory poll; `None` (default) never polls.
    pub directory_poll: Option<Duration>,
    /// Dial override (tests); default is the real transport.
    pub dialer: Option<Arc<dyn RouteDialer>>,
    /// Directory fetch override (tests); default is hub RPC.
    pub directory_fetcher: Option<Arc<dyn DirectoryFetcher>>,
}

impl Default for CompanionClientConfig {
    fn default() -> Self {
        CompanionClientConfig {
            origin: Origin::default_hub(),
            transport: TransportConfig::default(),
            build: env!("CARGO_PKG_VERSION").to_string(),
            device_name: "RunnerQt".to_string(),
            route_policy: RoutePolicy::default_policy(),
            self_fingerprint: None,
            handshake_timeout: Duration::from_secs(
                hub::HANDSHAKE_TIMEOUT_SECS,
            ),
            relay_dial_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
            idle_ping: Duration::from_secs(5),
            liveness_timeout: Duration::from_secs(10),
            outbound_queue_cap: 4 * 1024 * 1024,
            input_queue_cap: 256 * 1024,
            directory_poll: None,
            dialer: None,
            directory_fetcher: None,
        }
    }
}

impl fmt::Debug for CompanionClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompanionClientConfig")
            .field("origin", &self.origin.as_str())
            .field("build", &self.build)
            .field("device_name", &self.device_name)
            .field("route_policy", &self.route_policy)
            .field("self_fingerprint", &self.self_fingerprint)
            .finish_non_exhaustive()
    }
}

impl CompanionClientConfig {
    pub fn validate(&self) -> ClientResult<()> {
        if self.build.is_empty() {
            return Err(ClientError::InvalidConfig(
                "build must not be empty".into(),
            ));
        }
        if !hub::valid_device_name(&self.device_name) {
            return Err(ClientError::InvalidConfig(
                "device_name must be non-empty, <= 64 bytes, \
                 no control characters"
                    .into(),
            ));
        }
        self.route_policy.validate()?;
        if self.handshake_timeout.is_zero()
            || self.request_timeout.is_zero()
        {
            return Err(ClientError::InvalidConfig(
                "timeouts must be non-zero".into(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------
// Store boundary (caller-owned persistence + secrets)
// ---------------------------------------------------------------------

/// Per-host client key (02 §3.1): our static keypair for one
/// host, with the host public key pinned at pairing time.
/// The private key is held zeroizing and never logged.
#[derive(Clone)]
pub struct StoredClientKey {
    pub host_fingerprint: Fingerprint,
    pub pinned_host_public_key: PublicKey32,
    pub private_key: Zeroizing<[u8; 32]>,
    /// Device name presented at pairing time.
    pub device_name: String,
    /// RFC 3339-ish timestamp string, caller-formatted; opaque
    /// to this driver.
    pub paired_at: Option<String>,
}
impl fmt::Debug for StoredClientKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredClientKey")
            .field("host_fingerprint", &self.host_fingerprint)
            .field("device_name", &self.device_name)
            .field("private_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}
impl StoredClientKey {
    pub fn public_key(&self) -> PublicKey32 {
        public_from_private(&self.private_key)
    }
}

/// One local directory row (`remote-computers.json` analogue,
/// 02 §7): everything about a computer that only this client
/// knows — learned/manual direct endpoints, relay addressing
/// for pure-direct pairings, per-computer route policy.
/// Hub data never writes these fields (02 §4.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalComputer {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub info: Option<hub::HostInfo>,
    pub lan: LearnedEndpoint,
    pub tailscale: LearnedEndpoint,
    pub relay_host_id: Option<u64>,
    /// Origin the relay id belongs to; `None` = config origin.
    pub relay_origin: Option<Origin>,
    pub route_override: Option<ComputerRoutePolicy>,
    pub paired_at: Option<String>,
    pub last_seen_at: Option<String>,
}
impl LocalComputer {
    pub fn new(fingerprint: Fingerprint) -> LocalComputer {
        LocalComputer {
            fingerprint,
            name: String::new(),
            info: None,
            lan: LearnedEndpoint { endpoint: None, auto_learned: true },
            tailscale: LearnedEndpoint {
                endpoint: None,
                auto_learned: true,
            },
            relay_host_id: None,
            relay_origin: None,
            route_override: None,
            paired_at: None,
            last_seen_at: None,
        }
    }

    /// The hub-shaped row for a local-only computer (not in
    /// the account list): offline in hub terms, reachable by
    /// direct route when paired.
    pub fn to_computer(&self, paired: bool) -> Computer {
        Computer {
            id: self.fingerprint.clone(),
            relay_host_id: self.relay_host_id,
            relay_host_aliases: Vec::new(),
            name: self.name.clone(),
            info: self.info.clone(),
            online: false,
            connected_at: None,
            last_seen_at: self.last_seen_at.clone(),
            is_self: false,
            paired,
            lan_endpoint: self.lan.endpoint.clone(),
            tailscale_endpoint: self.tailscale.endpoint.clone(),
        }
    }

    pub fn candidates(&self) -> RouteCandidates {
        RouteCandidates {
            lan: self.lan.endpoint.clone(),
            tailscale: self.tailscale.endpoint.clone(),
            relay_host_id: self.relay_host_id,
            relay_online: false,
        }
    }
}

/// Persistence + secret boundary. Implementations must use
/// runner-qt's own storage namespace (OS secret store for the
/// credential and client private keys, atomic JSON for local
/// rows — 02 §7 describes the official layout to mirror, not
/// to share). All methods take `&self`; use interior
/// mutability. Errors are plain messages, already redacted.
pub trait ClientStore: Send + Sync {
    /// Enrollment credential for `origin`, if enrolled.
    fn credential(
        &self,
        origin: &Origin,
    ) -> ClientResult<Option<Zeroizing<String>>>;
    fn client_key(
        &self,
        host: &Fingerprint,
    ) -> ClientResult<Option<StoredClientKey>>;
    /// Persist (insert or replace) a client key. Called only
    /// after pairing's first Data frame decrypts.
    fn store_client_key(&self, key: &StoredClientKey) -> ClientResult<()>;
    fn remove_client_key(&self, host: &Fingerprint) -> ClientResult<()>;
    fn paired_fingerprints(
        &self,
    ) -> ClientResult<BTreeSet<Fingerprint>>;
    fn local_computers(&self) -> ClientResult<Vec<LocalComputer>>;
    /// Insert or replace one local row, keyed by fingerprint.
    fn save_local_computer(
        &self,
        computer: &LocalComputer,
    ) -> ClientResult<()>;
    fn remove_local_computer(
        &self,
        host: &Fingerprint,
    ) -> ClientResult<()>;
}

/// In-memory [`ClientStore`] for tests and UI prototyping.
/// Persists nothing; secrets die with the process.
#[derive(Default)]
pub struct MemoryClientStore {
    credential: Mutex<Option<Zeroizing<String>>>,
    keys: Mutex<BTreeMap<Fingerprint, StoredClientKey>>,
    locals: Mutex<BTreeMap<Fingerprint, LocalComputer>>,
}
impl MemoryClientStore {
    pub fn new() -> MemoryClientStore {
        MemoryClientStore::default()
    }
    pub fn with_credential(
        self,
        credential: impl Into<String>,
    ) -> MemoryClientStore {
        *self.credential.lock().unwrap() =
            Some(Zeroizing::new(credential.into()));
        self
    }
}
impl ClientStore for MemoryClientStore {
    fn credential(
        &self,
        _origin: &Origin,
    ) -> ClientResult<Option<Zeroizing<String>>> {
        Ok(self
            .credential
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| Zeroizing::new(c.to_string())))
    }
    fn client_key(
        &self,
        host: &Fingerprint,
    ) -> ClientResult<Option<StoredClientKey>> {
        Ok(self.keys.lock().unwrap().get(host).cloned())
    }
    fn store_client_key(&self, key: &StoredClientKey) -> ClientResult<()> {
        self.keys
            .lock()
            .unwrap()
            .insert(key.host_fingerprint.clone(), key.clone());
        Ok(())
    }
    fn remove_client_key(&self, host: &Fingerprint) -> ClientResult<()> {
        self.keys.lock().unwrap().remove(host);
        Ok(())
    }
    fn paired_fingerprints(&self) -> ClientResult<BTreeSet<Fingerprint>> {
        Ok(self.keys.lock().unwrap().keys().cloned().collect())
    }
    fn local_computers(&self) -> ClientResult<Vec<LocalComputer>> {
        Ok(self.locals.lock().unwrap().values().cloned().collect())
    }
    fn save_local_computer(
        &self,
        computer: &LocalComputer,
    ) -> ClientResult<()> {
        self.locals
            .lock()
            .unwrap()
            .insert(computer.fingerprint.clone(), computer.clone());
        Ok(())
    }
    fn remove_local_computer(
        &self,
        host: &Fingerprint,
    ) -> ClientResult<()> {
        self.locals.lock().unwrap().remove(host);
        Ok(())
    }
}

// ---------------------------------------------------------------------
// Events out (UI callback surface)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    /// No usable pairing (never paired, or relay said
    /// `unknownDevice`): UI should offer PIN/link pairing.
    NeedsPairing,
    /// Terminal failure parked until manual connect /
    /// directory update / pairing (bad credential, unsupported
    /// version, …). Message carries the reason.
    Parked,
}
impl HostConnectionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            HostConnectionState::Disconnected => "disconnected",
            HostConnectionState::Connecting => "connecting",
            HostConnectionState::Connected => "connected",
            HostConnectionState::Reconnecting => "reconnecting",
            HostConnectionState::NeedsPairing => "needsPairing",
            HostConnectionState::Parked => "parked",
        }
    }
    /// The state string Qt already understands (`local.rs`
    /// delegate states): `needsPairing` maps to `needsPin`,
    /// `parked` to `error`.
    pub fn ui_state_str(&self) -> &'static str {
        match self {
            HostConnectionState::NeedsPairing => "needsPin",
            HostConnectionState::Parked => "error",
            other => other.as_str(),
        }
    }
}

/// Everything the driver reports to the UI. Host ids are
/// fingerprints (the directory identity, 02 §3.1); the Qt
/// layer uses the same string as its host id for delegate
/// nodes, so tabs keyed by host keep working.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// Merged directory (hub + local overlay). `hosts_json`
    /// is the per-host JSON the `nodes` event carries
    /// (including `activeRoute`/`connectionState`/
    /// `latencyMs`/`availableRoutes`); `stale` means the hub
    /// fetch failed and this is the previous/local view.
    Nodes {
        hosts: Vec<Computer>,
        hosts_json: Vec<Value>,
        self_id: Option<Fingerprint>,
        stale: bool,
    },
    HostState {
        host: Fingerprint,
        state: HostConnectionState,
        message: String,
        route: Option<RouteKind>,
        latency_ms: Option<u64>,
    },
    Welcome {
        host: Fingerprint,
        welcome: Welcome,
        route: RouteKind,
        connect_ms: u64,
    },
    Overview {
        host: Fingerprint,
        overview: Overview,
    },
    Status {
        host: Fingerprint,
        session: String,
        status: hub::SessionStatus,
        reason: Option<String>,
        unread: bool,
    },
    Snapshot {
        host: Fingerprint,
        session: String,
        seq: u64,
        cols: u64,
        rows: u64,
        data: Vec<u8>,
        more: bool,
        /// Raw push object (cell size, precedingChar, … that
        /// the typed parse drops).
        raw: Value,
    },
    Output {
        host: Fingerprint,
        session: String,
        seq: u64,
        data: Vec<u8>,
    },
    Resized {
        host: Fingerprint,
        session: String,
        seq: u64,
        cols: u64,
        rows: u64,
        controller: hub::ControllerKind,
        controller_name: Option<String>,
        raw: Value,
    },
    Closed {
        host: Fingerprint,
        session: String,
        reason: String,
    },
    Clipboard {
        host: Fingerprint,
        session: String,
        target: String,
        text: String,
        offset: u64,
        more: bool,
    },
    Closing {
        host: Fingerprint,
        reason: String,
    },
    FeedAppended {
        host: Fingerprint,
        mission: String,
        entries: Value,
    },
    /// Result of an action/attach/input request. `tag` is the
    /// caller-supplied tag (default: the action type).
    Result {
        host: Fingerprint,
        tag: String,
        session: Option<String>,
        result: Value,
    },
    Error {
        host: Option<Fingerprint>,
        tag: String,
        code: String,
        message: String,
        session: Option<String>,
    },
    Warning {
        host: Option<Fingerprint>,
        tag: String,
        code: String,
        message: String,
    },
    Paired {
        host: Fingerprint,
        route: RouteKind,
    },
    Latency {
        host: Fingerprint,
        route: RouteKind,
        rtt_ms: u64,
        ewma_ms: u64,
    },
}

impl ClientEvent {
    pub fn error(
        host: Option<Fingerprint>,
        tag: impl Into<String>,
        err: &ClientError,
    ) -> ClientEvent {
        ClientEvent::Error {
            host,
            tag: tag.into(),
            code: err.code().to_string(),
            message: hub::redact(&err.to_string()),
            session: None,
        }
    }

    /// JSON shape mirroring the events `local.rs` emits to Qt.
    /// Terminal bytes are base64, as on the companion wire.
    pub fn to_json(&self) -> Value {
        match self {
            ClientEvent::Nodes { hosts_json, self_id, stale, .. } => {
                let paired: Vec<Value> = hosts_json
                    .iter()
                    .filter(|h| h["paired"].as_bool() == Some(true))
                    .filter_map(|h| h["id"].as_str().map(|id| json!(id)))
                    .collect();
                json!({"event": "nodes", "hosts": hosts_json,
                       "selfId": self_id.as_ref().map(|f| f.as_str())
                           .unwrap_or(""),
                       "paired": paired, "stale": stale,
                       "source": "companion"})
            }
            ClientEvent::HostState {
                host,
                state,
                message,
                route,
                latency_ms,
            } => json!({"event": "hostState", "host": host.as_str(),
                        "state": state.ui_state_str(),
                        "connectionState": state.as_str(),
                        "message": message,
                        "route": route.map(route_str)
                            .unwrap_or(""),
                        "latencyMs": latency_ms}),
            ClientEvent::Welcome {
                host,
                welcome,
                route,
                connect_ms,
            } => json!({"event": "welcome", "host": host.as_str(),
                        "name": welcome.name,
                        "runnerVersion": welcome.runner_version,
                        "platform": welcome.platform,
                        "features": welcome.features.to_json(),
                        "route": route_str(*route),
                        "connectMs": connect_ms}),
            ClientEvent::Overview { host, overview } => {
                json!({"event": "overview", "host": host.as_str(),
                       "overview": overview.raw})
            }
            ClientEvent::Status {
                host,
                session,
                status,
                reason,
                unread,
            } => json!({"event": "status", "host": host.as_str(),
                        "session": session,
                        "status": status.as_str(),
                        "reason": reason, "unread": unread}),
            ClientEvent::Snapshot {
                host,
                session,
                seq,
                cols,
                rows,
                data,
                more,
                raw,
            } => {
                let mut ev = raw.clone();
                if let Some(obj) = ev.as_object_mut() {
                    obj.insert("event".into(), json!("snapshot"));
                    obj.insert("host".into(), json!(host.as_str()));
                    obj.remove("type");
                }
                // Typed fields win over any raw duplication.
                ev["session"] = json!(session);
                ev["seq"] = json!(seq);
                ev["cols"] = json!(cols);
                ev["rows"] = json!(rows);
                ev["data"] = json!(hub::b64_encode(data));
                ev["more"] = json!(more);
                ev
            }
            ClientEvent::Output { host, session, seq, data } => {
                json!({"event": "output", "host": host.as_str(),
                       "session": session, "seq": seq,
                       "data": hub::b64_encode(data)})
            }
            ClientEvent::Resized {
                host,
                session,
                seq,
                cols,
                rows,
                controller,
                controller_name,
                raw,
            } => {
                let mut ev = raw.clone();
                if let Some(obj) = ev.as_object_mut() {
                    obj.insert("event".into(), json!("resized"));
                    obj.insert("host".into(), json!(host.as_str()));
                    obj.remove("type");
                }
                ev["session"] = json!(session);
                ev["seq"] = json!(seq);
                ev["cols"] = json!(cols);
                ev["rows"] = json!(rows);
                ev["controller"] = json!({
                    "kind": controller_kind_str(*controller),
                    "name": controller_name});
                ev
            }
            ClientEvent::Closed { host, session, reason } => {
                json!({"event": "closed", "host": host.as_str(),
                       "session": session, "reason": reason})
            }
            ClientEvent::Clipboard {
                host,
                session,
                target,
                text,
                offset,
                more,
            } => json!({"event": "clipboard", "host": host.as_str(),
                        "session": session, "target": target,
                        "text": text, "offset": offset, "more": more}),
            ClientEvent::Closing { host, reason } => {
                json!({"event": "closing", "host": host.as_str(),
                       "reason": reason})
            }
            ClientEvent::FeedAppended { host, mission, entries } => {
                json!({"event": "feedAppended", "host": host.as_str(),
                       "mission": mission, "entries": entries})
            }
            ClientEvent::Result { host, tag, session, result } => {
                json!({"event": "result", "host": host.as_str(),
                       "tag": tag, "session": session,
                       "result": result})
            }
            ClientEvent::Error {
                host,
                tag,
                code,
                message,
                session,
            } => json!({"event": "error",
                        "host": host.as_ref().map(|f| f.as_str())
                            .unwrap_or(""),
                        "tag": tag, "code": code,
                        "message": message, "session": session}),
            ClientEvent::Warning { host, tag, code, message } => {
                json!({"event": "warning",
                       "host": host.as_ref().map(|f| f.as_str())
                           .unwrap_or(""),
                       "tag": tag, "code": code, "message": message})
            }
            ClientEvent::Paired { host, route } => {
                json!({"event": "paired", "host": host.as_str(),
                       "route": route_str(*route)})
            }
            ClientEvent::Latency { host, route, rtt_ms, ewma_ms } => {
                json!({"event": "latency", "host": host.as_str(),
                       "route": route_str(*route), "rttMs": rtt_ms,
                       "latencyMs": ewma_ms})
            }
        }
    }
}

/// `RouteKind::as_str` borrows from `&self`; JSON needs a
/// `'static` string.
pub fn route_str(route: RouteKind) -> &'static str {
    match route {
        RouteKind::Lan => "lan",
        RouteKind::Tailscale => "tailscale",
        RouteKind::Relay => "relay",
    }
}

fn controller_kind_str(kind: hub::ControllerKind) -> &'static str {
    match kind {
        hub::ControllerKind::You => "you",
        hub::ControllerKind::Desktop => "desktop",
        hub::ControllerKind::Browser => "browser",
        hub::ControllerKind::None => "none",
    }
}

/// UI callback. Called from manager/worker threads — never
/// the UI thread — so implementations must marshal (the Qt
/// integration would forward `event.to_json()` through the
/// existing `crate::emit` callback). Must not block: a slow
/// sink stalls that host's channel.
pub trait CompanionEventSink: Send + Sync {
    fn on_event(&self, event: ClientEvent);
}
impl<F> CompanionEventSink for F
where
    F: Fn(ClientEvent) + Send + Sync,
{
    fn on_event(&self, event: ClientEvent) {
        self(event)
    }
}

// ---------------------------------------------------------------------
// Pure logic: directory merge/cache, candidates, latency,
// reconnect classification, pairing secrets
// ---------------------------------------------------------------------

/// Merge hub rows with local knowledge and overlay the local
/// fields `hub::merge_directory` cannot carry: learned/manual
/// endpoints and relay addressing for hub-listed hosts, name
/// fallback, and the paired flag from the client-key set.
/// Local-only computers (pure direct pairings) are kept.
pub fn merge_and_overlay_directory(
    hub_rows: Vec<Computer>,
    paired: &BTreeSet<Fingerprint>,
    locals: &[LocalComputer],
) -> Vec<Computer> {
    let local_only: Vec<Computer> = locals
        .iter()
        .map(|l| l.to_computer(paired.contains(&l.fingerprint)))
        .collect();
    let mut merged = hub::merge_directory(hub_rows, paired, local_only);
    let by_fp: BTreeMap<&Fingerprint, &LocalComputer> =
        locals.iter().map(|l| (&l.fingerprint, l)).collect();
    for computer in &mut merged {
        computer.paired = paired.contains(&computer.id);
        if let Some(local) = by_fp.get(&computer.id) {
            if computer.lan_endpoint.is_none() {
                computer.lan_endpoint = local.lan.endpoint.clone();
            }
            if computer.tailscale_endpoint.is_none() {
                computer.tailscale_endpoint =
                    local.tailscale.endpoint.clone();
            }
            if computer.relay_host_id.is_none() {
                computer.relay_host_id = local.relay_host_id;
            }
            if computer.name.is_empty() {
                computer.name = local.name.clone();
            }
            if computer.info.is_none() {
                computer.info = local.info.clone();
            }
        }
    }
    merged
}

/// Directory cache policy (02 §4.2): 5 s TTL, 60 s after a
/// rate-limited answer. Clocks are injected for tests.
#[derive(Debug, Clone, Default)]
pub struct DirectoryCache {
    pub rows: Vec<Computer>,
    fetched_at: Option<Instant>,
    ttl: Duration,
    pub last_error: Option<String>,
}
impl DirectoryCache {
    pub fn new() -> DirectoryCache {
        DirectoryCache {
            rows: Vec::new(),
            fetched_at: None,
            ttl: Duration::from_secs(hub::DIRECTORY_CACHE_SECS),
            last_error: None,
        }
    }
    pub fn is_fresh(&self, now: Instant) -> bool {
        self.fetched_at
            .map(|at| now.duration_since(at) < self.ttl)
            .unwrap_or(false)
    }
    pub fn should_fetch(&self, now: Instant, force: bool) -> bool {
        force || !self.is_fresh(now)
    }
    pub fn note_success(&mut self, rows: Vec<Computer>, now: Instant) {
        self.rows = rows;
        self.fetched_at = Some(now);
        self.ttl = Duration::from_secs(hub::directory_cache_ttl_secs(false));
        self.last_error = None;
    }
    /// A failed fetch keeps the stale rows; a rate-limited
    /// failure also stretches the TTL so the next non-forced
    /// refresh waits (02 §4.2).
    pub fn note_failure(
        &mut self,
        err: &ClientError,
        now: Instant,
    ) {
        self.last_error = Some(hub::redact(&err.to_string()));
        if err.is_rate_limited() {
            self.fetched_at = Some(now);
            self.ttl = Duration::from_secs(
                hub::directory_cache_ttl_secs(true),
            );
        }
    }
    pub fn row(&self, host: &Fingerprint) -> Option<&Computer> {
        self.rows.iter().find(|c| &c.id == host)
    }
}

/// Effective route candidates for one computer. Relay counts
/// as available when the directory says online, or when no
/// direct route exists at all (presence may be stale; the
/// relay close code 4409 then gives the real answer).
pub fn effective_candidates(computer: &Computer) -> RouteCandidates {
    let mut candidates = RouteCandidates::from_computer(computer);
    if candidates.relay_host_id.is_some()
        && candidates.lan.is_none()
        && candidates.tailscale.is_none()
    {
        candidates.relay_online = true;
    }
    candidates
}

/// Relay ids to try in order: primary, then duplicate-
/// enrollment aliases (02 §4.2). Rotation advances on
/// relay `notFound`/`offline` answers.
pub fn relay_id_rotation(computer: &Computer) -> Vec<u64> {
    let mut ids: Vec<u64> = computer.relay_host_id.into_iter().collect();
    for alias in &computer.relay_host_aliases {
        if !ids.contains(alias) {
            ids.push(*alias);
        }
    }
    ids
}

/// JSON for one directory row, delegate-compatible field
/// names plus driver state.
pub fn computer_to_json(
    computer: &Computer,
    available_routes: &[RouteKind],
    active_route: Option<RouteKind>,
    state: Option<HostConnectionState>,
    latency_ms: Option<u64>,
) -> Value {
    json!({
        "id": computer.id.as_str(),
        "fingerprint": computer.id.as_str(),
        "name": computer.name,
        "info": computer.info.as_ref().map(|i| i.to_json()),
        "online": computer.online,
        "connectedAt": computer.connected_at,
        "lastSeenAt": computer.last_seen_at,
        "self": computer.is_self,
        "paired": computer.paired,
        "relayHostId": computer.relay_host_id,
        "lanEndpoint": computer.lan_endpoint.as_ref()
            .map(|e| e.to_json()),
        "tailscaleEndpoint": computer.tailscale_endpoint.as_ref()
            .map(|e| e.to_json()),
        "availableRoutes": available_routes.iter()
            .map(|r| route_str(*r)).collect::<Vec<_>>(),
        "activeRoute": active_route.map(route_str),
        "connectionState": state.map(|s| s.as_str()),
        "latencyMs": latency_ms,
    })
}

/// Routes a computer could be reached on under `policy`
/// (enabled, in priority order, endpoint/id present).
pub fn available_routes(
    computer: &Computer,
    policy: &RoutePolicy,
) -> Vec<RouteKind> {
    let candidates = effective_candidates(computer);
    policy
        .enabled_in_order()
        .into_iter()
        .filter(|r| candidates.available(*r))
        .collect()
}

/// EWMA round-trip latency (alpha 1/4), integer ms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LatencyTracker {
    pub last_ms: Option<u64>,
    pub ewma_ms: Option<u64>,
    pub samples: u64,
}
impl LatencyTracker {
    pub fn new() -> LatencyTracker {
        LatencyTracker::default()
    }
    pub fn note_rtt(&mut self, rtt: Duration) -> (u64, u64) {
        let ms = rtt.as_millis().min(u64::MAX as u128) as u64;
        self.last_ms = Some(ms);
        self.samples += 1;
        let ewma = match self.ewma_ms {
            None => ms,
            Some(prev) => (prev * 3 + ms) / 4,
        };
        self.ewma_ms = Some(ewma);
        (ms, ewma)
    }
    pub fn reset(&mut self) {
        *self = LatencyTracker::default();
    }
}

/// What the worker does after a connect/channel failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectDecision {
    /// Backoff and race again.
    Retry,
    /// Stop until manual connect / directory update / pairing.
    Park(HostConnectionState),
}

/// Classify a failure for reconnect policy. Pure so the
/// park-vs-retry table is unit-testable.
pub fn reconnect_decision(err: &ClientError) -> ReconnectDecision {
    use HostConnectionState::*;
    match err {
        // Pairing problems never fix themselves by retrying.
        ClientError::NotPaired(_) => {
            ReconnectDecision::Park(NeedsPairing)
        }
        ClientError::Reject {
            reason: RejectReason::UnknownDevice,
            ..
        } => ReconnectDecision::Park(NeedsPairing),
        ClientError::Reject {
            reason:
                RejectReason::WrongPin
                | RejectReason::PinLocked
                | RejectReason::NoPin,
            ..
        } => ReconnectDecision::Park(NeedsPairing),
        // Credential/account problems: retrying hammers hub.
        ClientError::NoCredential => ReconnectDecision::Park(Parked),
        ClientError::NotActivated => ReconnectDecision::Park(Parked),
        ClientError::DirectoryUnauthorized(_) => {
            ReconnectDecision::Park(Parked)
        }
        ClientError::RelayClose {
            close: RelayClientClose::Unauthenticated,
            ..
        } => ReconnectDecision::Park(Parked),
        ClientError::Transport(TransportError::UpgradeRejected {
            status: 401 | 403 | 400,
            ..
        }) => ReconnectDecision::Park(Parked),
        ClientError::Hub(HubError::UnsupportedVersion) => {
            ReconnectDecision::Park(Parked)
        }
        ClientError::FingerprintMismatch { .. } => {
            ReconnectDecision::Park(Parked)
        }
        ClientError::InvalidConfig(_) => {
            ReconnectDecision::Park(Parked)
        }
        ClientError::Cancelled => ReconnectDecision::Park(Disconnected),
        // Offline host, busy host, timeouts, transport drops,
        // protocol errors: backoff and retry. (A protocol
        // error loop is still bounded by the 60 s cap.)
        _ => ReconnectDecision::Retry,
    }
}

/// Backoff before reconnect attempt `attempt` (0-based),
/// full jitter under the hub cap (02 §3.2 shape, reused for
/// the client channel). `jitter` is caller randomness.
pub fn reconnect_backoff(attempt: u32, jitter: u64) -> Duration {
    Duration::from_millis(hub::reconnect_delay_ms(attempt, jitter))
}

fn jitter_u64() -> u64 {
    match random_sid() {
        Ok(bytes) => u64::from_le_bytes(bytes[..8].try_into().unwrap()),
        // RNG failure must not break reconnect; fall back to
        // a time-derived value (jitter quality only).
        Err(_) => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15),
    }
}

/// CPace PRS bytes for a pairing secret. PIN: the 6 ASCII
/// digits. Link: the base64url secret *string* as sent in the
/// pairing link (crypto.rs protocol choice), re-encoded
/// canonically from the decoded bytes `PairingLink` carries.
pub fn pair_secret_bytes(mode: PairMode, secret: &[u8]) -> Vec<u8> {
    match mode {
        PairMode::Pin => secret.to_vec(),
        PairMode::Link => hub::b64url_encode(secret).into_bytes(),
    }
}

/// After a pairing attempt fails on one route, may the next
/// route be tried? Secret verdicts and relay fingerprint
/// mismatches are terminal (trying more routes would count
/// more failures / prove the secret to the wrong host);
/// route-local failures (dial error, direct-route
/// fingerprint mismatch — possibly another machine at that
/// address) may continue.
pub fn pair_failure_allows_next_route(
    route: RouteKind,
    err: &ClientError,
) -> bool {
    match err {
        ClientError::Reject { reason, .. } => matches!(
            reason,
            RejectReason::Busy | RejectReason::BadHandshake
        ),
        ClientError::FingerprintMismatch { .. } => {
            route != RouteKind::Relay
        }
        ClientError::Transport(_)
        | ClientError::Timeout(_)
        | ClientError::RelayClose { .. } => true,
        _ => false,
    }
}

/// What a companion `closing` push means for reconnect
/// (02 §5.2): `routeDisabled` switches route immediately,
/// `paused` waits (host paused everything), anything else
/// is a plain drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosingAction {
    SwitchRouteNow,
    WaitForHost,
    Reconnect,
}
pub fn closing_action(reason: &str) -> ClosingAction {
    match reason {
        "routeDisabled" => ClosingAction::SwitchRouteNow,
        "paused" => ClosingAction::WaitForHost,
        _ => ClosingAction::Reconnect,
    }
}

/// Desired attach for one session, kept across channel loss
/// so reconnect replays it (with `resume` when allowed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredAttach {
    pub session: String,
    pub cols: u64,
    pub rows: u64,
    pub cell_width: Option<u64>,
    pub cell_height: Option<u64>,
    pub control: AttachControl,
    pub history: Option<u64>,
    /// Last applied seq from the previous channel.
    pub resume_seq: Option<u64>,
}
impl DesiredAttach {
    pub fn new(session: impl Into<String>, cols: u64, rows: u64) -> Self {
        DesiredAttach {
            session: session.into(),
            cols: hub::clamp_cols(cols),
            rows: hub::clamp_rows(rows),
            cell_width: None,
            cell_height: None,
            control: AttachControl::Take,
            history: None,
            resume_seq: None,
        }
    }
    pub fn to_request(&self) -> AttachRequest {
        AttachRequest {
            session: self.session.clone(),
            cols: self.cols,
            rows: self.rows,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
            control: self.control,
            history: self.history,
            resume: self.resume_seq,
        }
    }
}

/// Feature an action type needs advertised, when the type is
/// a known feature name (most are, 02 §8.1/§8.5).
pub fn action_feature(action_type: &str) -> Option<Feature> {
    let feature = Feature::parse(action_type);
    match feature {
        Feature::Unknown(_) => None,
        known => Some(known),
    }
}

// ---------------------------------------------------------------------
// Channel I/O + dial/fetch boundaries (real transport by default)
// ---------------------------------------------------------------------

/// One binary-frame channel socket. The real implementation
/// is [`WsConnection`]; tests substitute an in-memory host.
/// Blocking, one owner thread, `recv_timeout` is the polling
/// primitive (same contract as transport.rs).
pub trait ChannelIo: Send {
    fn send_binary(&mut self, data: &[u8]) -> ClientResult<()>;
    fn recv_timeout(
        &mut self,
        timeout: Duration,
    ) -> ClientResult<Option<WsEvent>>;
    fn send_ping(&mut self, payload: &[u8]) -> ClientResult<()>;
    fn close(&mut self, code: u16, reason: &str);
    fn shutdown(&self);
}
impl ChannelIo for WsConnection {
    fn send_binary(&mut self, data: &[u8]) -> ClientResult<()> {
        Ok(WsConnection::send_binary(self, data)?)
    }
    fn recv_timeout(
        &mut self,
        timeout: Duration,
    ) -> ClientResult<Option<WsEvent>> {
        Ok(WsConnection::recv_timeout(self, timeout)?)
    }
    fn send_ping(&mut self, payload: &[u8]) -> ClientResult<()> {
        Ok(WsConnection::send_ping(self, payload)?)
    }
    fn close(&mut self, code: u16, reason: &str) {
        let _ = WsConnection::close(self, code, reason);
    }
    fn shutdown(&self) {
        WsConnection::shutdown(self)
    }
}

/// Where one route dials to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    Direct(Endpoint),
    Relay { host_id: u64, origin: Origin },
}

/// Dials one route's WebSocket (no Noise yet). The default
/// implementation resolves direct endpoints (hostname or IP;
/// MagicDNS names included) and attaches the enrollment
/// credential for relay.
pub trait RouteDialer: Send + Sync {
    fn dial(
        &self,
        route: RouteKind,
        target: &RouteTarget,
        timeout: Duration,
    ) -> ClientResult<Box<dyn ChannelIo>>;
}

pub struct TransportDialer {
    pub transport: TransportConfig,
    pub store: Arc<dyn ClientStore>,
}
impl RouteDialer for TransportDialer {
    fn dial(
        &self,
        route: RouteKind,
        target: &RouteTarget,
        timeout: Duration,
    ) -> ClientResult<Box<dyn ChannelIo>> {
        match target {
            RouteTarget::Direct(endpoint) => {
                let addrs = resolve_endpoint(endpoint)?;
                let started = Instant::now();
                let mut last_err: Option<ClientError> = None;
                for addr in addrs {
                    let remaining =
                        timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        break;
                    }
                    match connect_direct(
                        &self.transport,
                        addr,
                        remaining,
                    ) {
                        Ok(conn) => {
                            return Ok(Box::new(conn)
                                as Box<dyn ChannelIo>)
                        }
                        Err(e) => last_err = Some(e.into()),
                    }
                }
                let _ = route;
                Err(last_err.unwrap_or(ClientError::Timeout(
                    "direct dial",
                )))
            }
            RouteTarget::Relay { host_id, origin } => {
                let credential = self
                    .store
                    .credential(origin)?
                    .ok_or(ClientError::NoCredential)?;
                let conn = connect_relay_client(
                    &self.transport,
                    origin,
                    *host_id,
                    &credential,
                    timeout,
                )?;
                Ok(Box::new(conn) as Box<dyn ChannelIo>)
            }
        }
    }
}

/// Resolve a direct endpoint to socket addresses. Blocking
/// std DNS (not covered by the dial deadline — transport.rs
/// has the same boundary); IP literals skip DNS.
pub fn resolve_endpoint(
    endpoint: &Endpoint,
) -> ClientResult<Vec<SocketAddr>> {
    use std::net::ToSocketAddrs;
    if let Ok(ip) = endpoint.address.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, endpoint.port)]);
    }
    let authority = format!("{}:{}", endpoint.address, endpoint.port);
    let addrs: Vec<SocketAddr> = authority
        .to_socket_addrs()
        .map_err(|e| {
            ClientError::Transport(TransportError::Dns(format!(
                "{}: {e}",
                endpoint.address
            )))
        })?
        .collect();
    if addrs.is_empty() {
        return Err(ClientError::Transport(TransportError::Dns(
            endpoint.address.clone(),
        )));
    }
    Ok(addrs)
}

/// Fetches the account directory (hub rows, local fields
/// already stripped by the hub parser).
pub trait DirectoryFetcher: Send + Sync {
    fn fetch(&self, origin: &Origin) -> ClientResult<Vec<Computer>>;
}

pub struct HubDirectoryFetcher {
    pub transport: TransportConfig,
    pub store: Arc<dyn ClientStore>,
}
impl DirectoryFetcher for HubDirectoryFetcher {
    fn fetch(&self, origin: &Origin) -> ClientResult<Vec<Computer>> {
        let credential = self
            .store
            .credential(origin)?
            .ok_or(ClientError::NoCredential)?;
        let request = hub::list_account_hosts_request(
            origin,
            CredentialRef::new(origin.as_str()),
        );
        let body = execute_rpc(&self.transport, &request, Some(&credential))
            .map_err(|e| match &e {
                // Name the RPC/stage and next action instead
                // of surfacing the raw hub line (boss真机
                // 2027-01-02: bare "hub rpc HTTP 401 ...").
                TransportError::HttpStatus { status: 401, .. } => {
                    ClientError::DirectoryUnauthorized(
                        hub::redact(&e.to_string()),
                    )
                }
                _ => ClientError::Transport(e),
            })?;
        Ok(hub::parse_list_account_hosts(&body)?)
    }
}

// ---------------------------------------------------------------------
// Established channel: Noise transport + records + companion
// ---------------------------------------------------------------------

#[derive(Clone)]
struct ClientContext {
    config: Arc<CompanionClientConfig>,
    store: Arc<dyn ClientStore>,
    sink: Arc<dyn CompanionEventSink>,
    dialer: Arc<dyn RouteDialer>,
    fetcher: Arc<dyn DirectoryFetcher>,
}
impl ClientContext {
    fn new(
        config: CompanionClientConfig,
        store: Arc<dyn ClientStore>,
        sink: Arc<dyn CompanionEventSink>,
    ) -> ClientContext {
        let dialer: Arc<dyn RouteDialer> =
            match &config.dialer {
                Some(d) => d.clone(),
                None => Arc::new(TransportDialer {
                    transport: config.transport.clone(),
                    store: store.clone(),
                }),
            };
        let fetcher: Arc<dyn DirectoryFetcher> =
            match &config.directory_fetcher {
                Some(f) => f.clone(),
                None => Arc::new(HubDirectoryFetcher {
                    transport: config.transport.clone(),
                    store: store.clone(),
                }),
            };
        ClientContext {
            config: Arc::new(config),
            store,
            sink,
            dialer,
            fetcher,
        }
    }
    fn emit(&self, event: ClientEvent) {
        self.sink.on_event(event);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Overview,
    Attach,
    Action,
    Input,
    Ping,
    Generic,
}
struct Pending {
    kind: PendingKind,
    tag: String,
    session: Option<String>,
    deadline: Option<Instant>,
    sent_at: Instant,
}

struct PingState {
    id: u64,
    sent_at: Instant,
    companion: bool,
}

/// One established companion channel. Owns the socket, the
/// Noise transport, records reassembly/credit, request ids,
/// pending requests and attach tracking for one host.
struct Channel {
    io: Box<dyn ChannelIo>,
    cipher: NoiseTransport,
    route: RouteKind,
    welcome: Option<Welcome>,
    reassembler: RecordReassembler,
    credit: hub::CreditWindow,
    outbound: VecDeque<Vec<u8>>, // plaintext records
    outbound_bytes: usize,
    ids: IdAllocator,
    attach: AttachTracker,
    pending: BTreeMap<u64, Pending>,
    last_frame_at: Instant,
    last_ping_at: Option<Instant>,
    input_stall_warned: bool,
    ping: Option<PingState>,
    latency: LatencyTracker,
    connected_since: Instant,
    inbound_cost: u64,
    first_data_seen: bool,
}

enum RecvOutcome {
    Message { raw: Value, msg: Inbound },
    Latency { rtt_ms: u64, ewma_ms: u64 },
    /// A frame arrived (ping/pong/credit/fragment) but no
    /// complete companion message yet.
    FrameOnly,
}

impl Channel {
    fn new(
        io: Box<dyn ChannelIo>,
        cipher: NoiseTransport,
        route: RouteKind,
    ) -> Channel {
        Channel {
            io,
            cipher,
            route,
            welcome: None,
            reassembler: RecordReassembler::new(),
            credit: hub::CreditWindow::new(),
            outbound: VecDeque::new(),
            outbound_bytes: 0,
            ids: IdAllocator::new(),
            attach: AttachTracker::new(),
            pending: BTreeMap::new(),
            last_frame_at: Instant::now(),
            last_ping_at: None,
            input_stall_warned: false,
            ping: None,
            latency: LatencyTracker::new(),
            connected_since: Instant::now(),
            inbound_cost: 0,
            first_data_seen: false,
        }
    }

    fn features(&self) -> hub::FeatureSet {
        self.welcome
            .as_ref()
            .map(|w| w.features.clone())
            .unwrap_or_default()
    }

    /// Queue one companion JSON message as records and pump
    /// what credit allows. Bounded by `queue_cap`.
    fn send_value(
        &mut self,
        value: &Value,
        queue_cap: usize,
    ) -> ClientResult<()> {
        let bytes = serde_json::to_vec(value)
            .map_err(|e| ClientError::Protocol(e.to_string()))?;
        let records = hub::fragment_message(&bytes)?;
        let added: usize = records.iter().map(|r| r.len()).sum();
        if self.outbound_bytes + added > queue_cap {
            return Err(ClientError::QueueFull("outbound records"));
        }
        for record in records {
            self.outbound_bytes += record.len();
            self.outbound.push_back(record);
        }
        self.pump()
    }

    fn pump(&mut self) -> ClientResult<()> {
        while let Some(record) = self.outbound.front() {
            let body_len = record.len() - 1;
            if self.credit.try_send(body_len).is_err() {
                break; // wait for a credit record
            }
            let record = self.outbound.pop_front().unwrap();
            self.outbound_bytes -= record.len();
            let sealed = self.cipher.seal(&record)?;
            let frame =
                hub::encode_channel_frame(ChannelFrameKind::Data, &sealed)?;
            self.io.send_binary(&frame)?;
        }
        Ok(())
    }

    /// Allocate an id, register the pending request, queue
    /// the message built with that id.
    fn request(
        &mut self,
        kind: PendingKind,
        tag: String,
        session: Option<String>,
        timeout: Option<Duration>,
        queue_cap: usize,
        build: impl FnOnce(u64) -> Value,
    ) -> ClientResult<u64> {
        let id = self.ids.next_id();
        let value = build(id);
        self.pending.insert(
            id,
            Pending {
                kind,
                tag,
                session,
                deadline: timeout.map(|t| Instant::now() + t),
                sent_at: Instant::now(),
            },
        );
        if let Err(e) = self.send_value(&value, queue_cap) {
            self.pending.remove(&id);
            return Err(e);
        }
        Ok(id)
    }

    fn send_credit(&mut self, delta: u64) -> ClientResult<()> {
        // Credit records are not charged against credit
        // (charging them could deadlock a full window).
        let record = hub::encode_credit_record(delta);
        let sealed = self.cipher.seal(&record)?;
        let frame =
            hub::encode_channel_frame(ChannelFrameKind::Data, &sealed)?;
        self.io.send_binary(&frame)
    }

    /// After the worker processed a complete inbound message:
    /// return accumulated record credit past the threshold.
    fn note_processed(&mut self) -> ClientResult<()> {
        let cost = std::mem::take(&mut self.inbound_cost);
        if cost > 0 {
            if let Some(delta) =
                self.credit.note_received_processed(cost)
            {
                self.send_credit(delta)?;
            }
        }
        Ok(())
    }

    /// Process one decrypted record; `Ok(Some(..))` on a
    /// complete companion message.
    fn process_record(
        &mut self,
        record: &[u8],
    ) -> ClientResult<Option<(Value, Inbound)>> {
        if let Some(delta) = RecordReassembler::credit_delta(record) {
            self.credit.on_credit_received(delta);
            self.pump()?;
            return Ok(None);
        }
        self.inbound_cost += (record.len() - 1) as u64
            + hub::CreditWindow::RECORD_OVERHEAD;
        match self.reassembler.feed(record)? {
            None => Ok(None),
            Some(bytes) => {
                let text = String::from_utf8(bytes).map_err(|_| {
                    ClientError::Protocol(
                        "companion message is not UTF-8".into(),
                    )
                })?;
                if text.len() > hub::MAX_COMPANION_MESSAGE_BYTES {
                    return Err(HubError::MessageTooLarge(text.len())
                        .into());
                }
                let raw: Value =
                    serde_json::from_str(&text).map_err(|e| {
                        ClientError::Protocol(format!(
                            "companion message is not JSON: {e}"
                        ))
                    })?;
                let msg = hub::parse_inbound_value(&raw)?;
                Ok(Some((raw, msg)))
            }
        }
    }

    fn close_error(&self, code: Option<u16>) -> ClientError {
        if self.route == RouteKind::Relay {
            ClientError::RelayClose {
                code,
                close: hub::relay_client_close(code.unwrap_or(0)),
            }
        } else {
            ClientError::Protocol(format!(
                "direct channel closed by host ({code:?})"
            ))
        }
    }

    /// One polling receive slice. `Ok(None)` = slice expired
    /// with no frame. Errors mean the channel is dead.
    fn recv_slice(
        &mut self,
        timeout: Duration,
    ) -> ClientResult<Option<RecvOutcome>> {
        let Some(event) = self.io.recv_timeout(timeout)? else {
            return Ok(None);
        };
        self.last_frame_at = Instant::now();
        match event {
            WsEvent::Binary(data) => {
                let (kind, body) = hub::decode_channel_frame(&data)?;
                match kind {
                    ChannelFrameKind::Data => {
                        let record = self.cipher.open(body)?;
                        self.first_data_seen = true;
                        match self.process_record(&record)? {
                            Some((raw, msg)) => Ok(Some(
                                RecvOutcome::Message { raw, msg },
                            )),
                            None => Ok(Some(RecvOutcome::FrameOnly)),
                        }
                    }
                    ChannelFrameKind::Reject => Err(ClientError::Reject {
                        route: self.route,
                        reason: RejectReason::parse(
                            &String::from_utf8_lossy(body),
                        ),
                    }),
                    other => Err(ClientError::Protocol(format!(
                        "unexpected channel frame kind {} after \
                         handshake",
                        other.byte()
                    ))),
                }
            }
            WsEvent::Text(_) => Err(ClientError::Protocol(
                "text frame on companion channel".into(),
            )),
            WsEvent::Ping(_) => Ok(Some(RecvOutcome::FrameOnly)),
            WsEvent::Pong(payload) => {
                if let Some(ping) = &self.ping {
                    if !ping.companion
                        && payload == ping.id.to_be_bytes()
                    {
                        let sent = ping.sent_at;
                        self.ping = None;
                        let (rtt_ms, ewma_ms) =
                            self.latency.note_rtt(sent.elapsed());
                        return Ok(Some(RecvOutcome::Latency {
                            rtt_ms,
                            ewma_ms,
                        }));
                    }
                }
                Ok(Some(RecvOutcome::FrameOnly))
            }
            WsEvent::Close { code, .. } => Err(self.close_error(code)),
        }
    }

    /// Blocking receive of the next complete companion
    /// message, for the handshake phase. `on_first_data`
    /// fires exactly once, right after the first Data frame
    /// decrypts and before the message is processed (pairing
    /// trust persistence point, 02 §6.2).
    fn recv_message_deadline(
        &mut self,
        deadline: Instant,
        cancel: &AtomicBool,
        mut on_first_data: Option<
            &mut dyn FnMut(&PublicKey32) -> ClientResult<()>,
        >,
    ) -> ClientResult<(Value, Inbound)> {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(ClientError::Cancelled);
            }
            let remaining =
                deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ClientError::Timeout("companion hello"));
            }
            let slice = remaining.min(Duration::from_millis(50));
            let Some(event) = self.io.recv_timeout(slice)? else {
                continue;
            };
            self.last_frame_at = Instant::now();
            match event {
                WsEvent::Binary(data) => {
                    let (kind, body) =
                        hub::decode_channel_frame(&data)?;
                    match kind {
                        ChannelFrameKind::Data => {
                            let record = self.cipher.open(body)?;
                            if !self.first_data_seen {
                                self.first_data_seen = true;
                                if let Some(hook) =
                                    on_first_data.as_deref_mut()
                                {
                                    let remote = self
                                        .cipher
                                        .remote_static()
                                        .ok_or(HubError::CryptoFailed(
                                            "remote static missing",
                                        ))?;
                                    hook(&remote)?;
                                }
                            }
                            if let Some(message) =
                                self.process_record(&record)?
                            {
                                return Ok(message);
                            }
                        }
                        ChannelFrameKind::Reject => {
                            return Err(ClientError::Reject {
                                route: self.route,
                                reason: RejectReason::parse(
                                    &String::from_utf8_lossy(body),
                                ),
                            })
                        }
                        other => {
                            return Err(ClientError::Protocol(format!(
                                "unexpected channel frame kind {} \
                                 during hello",
                                other.byte()
                            )))
                        }
                    }
                }
                WsEvent::Ping(_) | WsEvent::Pong(_) => {}
                WsEvent::Text(_) => {
                    return Err(ClientError::Protocol(
                        "text frame on companion channel".into(),
                    ))
                }
                WsEvent::Close { code, .. } => {
                    return Err(self.close_error(code))
                }
            }
        }
    }

    fn shutdown(&mut self) {
        self.io.close(1000, "");
        self.io.shutdown();
    }
}

struct Established {
    channel: Channel,
    welcome: Welcome,
    route: RouteKind,
    connect_ms: u64,
}

/// Authentication material for one establishment attempt.
#[derive(Clone)]
enum AuthMaterial {
    Ik {
        private_key: Zeroizing<[u8; 32]>,
        pinned_host_public_key: PublicKey32,
    },
    Pair {
        mode: PairMode,
        /// Raw secret: PIN ASCII, or decoded link secret.
        secret: Zeroizing<Vec<u8>>,
        expected_fingerprint: Fingerprint,
        private_key: Zeroizing<[u8; 32]>,
        public_key: PublicKey32,
        device_name: String,
    },
}

/// Receive one handshake frame before `deadline`, honouring
/// cancellation in 50 ms slices.
fn recv_handshake_frame(
    io: &mut dyn ChannelIo,
    route: RouteKind,
    deadline: Instant,
    cancel: &AtomicBool,
) -> ClientResult<(ChannelFrameKind, Vec<u8>)> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ClientError::Cancelled);
        }
        let remaining =
            deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout("noise handshake"));
        }
        let slice = remaining.min(Duration::from_millis(50));
        let Some(event) = io.recv_timeout(slice)? else {
            continue;
        };
        match event {
            WsEvent::Binary(data) => {
                let (kind, body) = hub::decode_channel_frame(&data)?;
                return Ok((kind, body.to_vec()));
            }
            WsEvent::Ping(_) | WsEvent::Pong(_) => {}
            WsEvent::Text(_) => {
                return Err(ClientError::Protocol(
                    "text frame during handshake".into(),
                ))
            }
            WsEvent::Close { code, .. } => {
                return Err(if route == RouteKind::Relay {
                    ClientError::RelayClose {
                        code,
                        close: hub::relay_client_close(
                            code.unwrap_or(0),
                        ),
                    }
                } else {
                    ClientError::Protocol(format!(
                        "direct channel closed during handshake \
                         ({code:?})"
                    ))
                })
            }
        }
    }
}

fn reject_error(route: RouteKind, body: &[u8]) -> ClientError {
    ClientError::Reject {
        route,
        reason: RejectReason::parse(&String::from_utf8_lossy(body)),
    }
}

/// Dial one route and run it to companion `welcome`:
/// Noise IK or CPace + XXpsk3, then hello/welcome.
/// `on_first_data` is the pairing persistence hook (see
/// [`Channel::recv_message_deadline`]); IK passes `None`.
fn establish_route(
    ctx: &ClientContext,
    host: &Fingerprint,
    route: RouteKind,
    target: &RouteTarget,
    auth: &AuthMaterial,
    cancel: &AtomicBool,
    on_first_data: Option<
        &mut dyn FnMut(&PublicKey32) -> ClientResult<()>,
    >,
) -> ClientResult<Established> {
    let started = Instant::now();
    let deadline = started + ctx.config.handshake_timeout;
    let dial_timeout = route
        .dial_timeout_secs()
        .map(Duration::from_secs)
        .unwrap_or(ctx.config.relay_dial_timeout)
        .min(ctx.config.handshake_timeout);
    let mut io = ctx.dialer.dial(route, target, dial_timeout)?;
    if cancel.load(Ordering::Relaxed) {
        io.shutdown();
        return Err(ClientError::Cancelled);
    }

    let cipher: NoiseTransport = match auth {
        AuthMaterial::Ik {
            private_key,
            pinned_host_public_key,
        } => {
            let mut machine = IkClientMachine::new(route);
            let mut session = NoiseSession::ik_initiator(
                private_key,
                pinned_host_public_key,
            )?;
            let msg1 = session.write_message(&[])?;
            machine.connect_sent(msg1.len())?;
            io.send_binary(&hub::encode_channel_frame(
                ChannelFrameKind::Connect,
                &msg1,
            )?)?;
            let (kind, body) =
                recv_handshake_frame(&mut *io, route, deadline, cancel)?;
            match kind {
                ChannelFrameKind::Accept => {
                    machine.on_accept(body.len())?;
                }
                ChannelFrameKind::Reject => {
                    let err = reject_error(route, &body);
                    if let ClientError::Reject { reason, .. } = err {
                        // unknownDevice on direct = skip this
                        // route (maybe another machine); on
                        // relay it surfaces. Either way the
                        // local pairing is kept (02 §6.3).
                        let _action: IkRejectAction =
                            machine.on_reject(reason);
                    }
                    return Err(err);
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "expected Accept, got frame kind {}",
                        other.byte()
                    )))
                }
            }
            session.read_message(&body)?;
            let remote = session.remote_static().ok_or(
                HubError::CryptoFailed("ik remote static missing"),
            )?;
            if fingerprint_of(&remote) != *host {
                return Err(ClientError::FingerprintMismatch {
                    expected: host.clone(),
                    seen: fingerprint_of(&remote),
                });
            }
            session.into_transport()?
        }
        AuthMaterial::Pair {
            mode,
            secret,
            expected_fingerprint,
            private_key,
            device_name,
            ..
        } => {
            let mut machine = PairClientMachine::new(
                *mode,
                route,
                expected_fingerprint.clone(),
            )?;
            let sid = random_sid()?;
            let cpace = RistrettoCpace::initiator();
            let (party, ya) = cpace.start(
                &pair_secret_bytes(*mode, secret),
                mode.prologue(),
                &sid,
            )?;
            let mut session =
                NoiseSession::xxpsk3_initiator(private_key, *mode)?;
            let msg1 = session.write_message(&[])?;
            let mut opener = Vec::with_capacity(96);
            opener.extend_from_slice(&sid);
            opener.extend_from_slice(&ya);
            opener.extend_from_slice(&msg1);
            io.send_binary(&hub::encode_channel_frame(
                mode.opener_kind(),
                &opener,
            )?)?;
            machine.opener_sent()?;
            let (kind, body) =
                recv_handshake_frame(&mut *io, route, deadline, cancel)?;
            match kind {
                ChannelFrameKind::PairReply => {
                    machine.on_pair_reply(body.len())?;
                }
                ChannelFrameKind::Reject => {
                    let err = reject_error(route, &body);
                    if let ClientError::Reject { reason, .. } = err {
                        machine.on_reject(reason);
                    }
                    return Err(err);
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "expected PairReply, got frame kind {}",
                        other.byte()
                    )))
                }
            }
            let yb: [u8; 32] = body[..32].try_into().unwrap();
            session.read_message(&body[32..])?;
            let remote = session.remote_static().ok_or(
                HubError::CryptoFailed("xxpsk3 remote static missing"),
            )?;
            let seen = fingerprint_of(&remote);
            // Mandatory fingerprint gate before proving the
            // secret in PairFinish (02 §6.2).
            let gate = machine.on_fingerprint_checked(&seen);
            if seen != *expected_fingerprint {
                return Err(ClientError::FingerprintMismatch {
                    expected: expected_fingerprint.clone(),
                    seen,
                });
            }
            gate?;
            let isk = cpace.finish(party, &yb)?;
            session.set_psk_from_isk(&isk)?;
            let payload =
                serde_json::to_vec(&json!({"name": device_name}))
                    .unwrap();
            let msg3 = session.write_message(&payload)?;
            io.send_binary(&hub::encode_channel_frame(
                ChannelFrameKind::PairFinish,
                &msg3,
            )?)?;
            // Trust persists only after the first Data frame
            // decrypts; the hook runs in the hello exchange
            // below and the machine transition is recorded
            // there via the same point. (Machine state is
            // local to this attempt; the durable effect is
            // the store write in the hook.)
            let _ = machine.state;
            session.into_transport()?
        }
    };

    let mut channel = Channel::new(io, cipher, route);
    let hello = Hello {
        versions: vec![hub::COMPANION_VERSION],
        client: ClientKind::Runner,
        build: ctx.config.build.clone(),
    };
    channel.send_value(&hello.to_json(), ctx.config.outbound_queue_cap)?;
    let (_raw, msg) =
        channel.recv_message_deadline(deadline, cancel, on_first_data)?;
    let welcome = match msg {
        Inbound::Welcome(welcome) => welcome,
        Inbound::Error { code, message, .. } => {
            if code == CompanionErrorCode::UnsupportedVersion {
                return Err(HubError::UnsupportedVersion.into());
            }
            return Err(ClientError::Protocol(format!(
                "host error during hello: {} {message}",
                code.as_str()
            )));
        }
        _ => {
            return Err(ClientError::Protocol(
                "first companion message was not welcome".into(),
            ))
        }
    };
    channel.welcome = Some(welcome.clone());
    channel.connected_since = Instant::now();
    channel.last_frame_at = Instant::now();
    let _ = channel.note_processed();
    Ok(Established {
        channel,
        welcome,
        route,
        connect_ms: started.elapsed().as_millis() as u64,
    })
}

// ---------------------------------------------------------------------
// Commands in (UI surface)
// ---------------------------------------------------------------------

/// One UI command. `host` is the directory fingerprint.
pub enum ClientCommand {
    RefreshDirectory { force: bool },
    Connect { host: Fingerprint },
    Disconnect { host: Fingerprint },
    /// PIN pairing (relay only, 02 §6.2). The PIN is never
    /// logged; `Debug` redacts it.
    PairPin { host: Fingerprint, pin: String },
    /// Link pairing from a `runner://pair?…` URI (any route).
    PairLink { uri: String },
    /// Attach (open) a terminal session; remembered across
    /// reconnects until `Detach`/`Closed`.
    Attach { host: Fingerprint, attach: DesiredAttach },
    Input { host: Fingerprint, session: String, data: Vec<u8> },
    Viewport {
        host: Fingerprint,
        session: String,
        cols: u64,
        rows: u64,
        take_control: bool,
    },
    Detach { host: Fingerprint, session: String },
    Overview { host: Fingerprint },
    Action {
        host: Fingerprint,
        action: ActionRequest,
        /// Result tag; defaults to the action type.
        tag: Option<String>,
    },
    Ping { host: Fingerprint },
    /// Set/clear a manual direct endpoint (`None` clears back
    /// to auto-learned). Manual entries are never overwritten
    /// by welcome learning.
    SetManualEndpoint {
        host: Fingerprint,
        route: RouteKind,
        endpoint: Option<Endpoint>,
    },
    SetRoutePolicy {
        host: Fingerprint,
        policy: Option<ComputerRoutePolicy>,
    },
    /// Forget pairing + local row for a host (disconnects
    /// first). Caller confirms with the user beforehand.
    ForgetHost { host: Fingerprint },
    Shutdown,
}
impl fmt::Debug for ClientCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientCommand::PairPin { host, .. } => f
                .debug_struct("PairPin")
                .field("host", host)
                .field("pin", &"<redacted>")
                .finish(),
            ClientCommand::PairLink { .. } => {
                write!(f, "PairLink(<redacted>)")
            }
            ClientCommand::Input { host, session, data } => f
                .debug_struct("Input")
                .field("host", host)
                .field("session", session)
                .field("bytes", &data.len())
                .finish(),
            other => write!(f, "{}", other.name()),
        }
    }
}
impl ClientCommand {
    pub fn name(&self) -> &'static str {
        match self {
            ClientCommand::RefreshDirectory { .. } => "refreshDirectory",
            ClientCommand::Connect { .. } => "connect",
            ClientCommand::Disconnect { .. } => "disconnect",
            ClientCommand::PairPin { .. } => "pairPin",
            ClientCommand::PairLink { .. } => "pairLink",
            ClientCommand::Attach { .. } => "attach",
            ClientCommand::Input { .. } => "input",
            ClientCommand::Viewport { take_control: true, .. } => {
                "takeControl"
            }
            ClientCommand::Viewport { .. } => "viewport",
            ClientCommand::Detach { .. } => "detach",
            ClientCommand::Overview { .. } => "overview",
            ClientCommand::Action { .. } => "action",
            ClientCommand::Ping { .. } => "ping",
            ClientCommand::SetManualEndpoint { .. } => {
                "setManualEndpoint"
            }
            ClientCommand::SetRoutePolicy { .. } => "setRoutePolicy",
            ClientCommand::ForgetHost { .. } => "forgetHost",
            ClientCommand::Shutdown => "shutdown",
        }
    }
    pub fn host(&self) -> Option<&Fingerprint> {
        match self {
            ClientCommand::RefreshDirectory { .. }
            | ClientCommand::PairLink { .. }
            | ClientCommand::Shutdown => None,
            ClientCommand::Connect { host }
            | ClientCommand::Disconnect { host }
            | ClientCommand::PairPin { host, .. }
            | ClientCommand::Attach { host, .. }
            | ClientCommand::Input { host, .. }
            | ClientCommand::Viewport { host, .. }
            | ClientCommand::Detach { host, .. }
            | ClientCommand::Overview { host }
            | ClientCommand::Action { host, .. }
            | ClientCommand::Ping { host }
            | ClientCommand::SetManualEndpoint { host, .. }
            | ClientCommand::SetRoutePolicy { host, .. }
            | ClientCommand::ForgetHost { host } => Some(host),
        }
    }
}

/// Internal per-host worker commands (host already routed).
enum HostCmd {
    Connect,
    Disconnect,
    Pair(PairRequest),
    Attach(DesiredAttach),
    Input { session: String, data: Vec<u8> },
    Viewport { session: String, cols: u64, rows: u64, take_control: bool },
    Detach { session: String },
    Overview,
    Action { action: ActionRequest, tag: Option<String> },
    Ping,
    SetManualEndpoint { route: RouteKind, endpoint: Option<Endpoint> },
    SetRoutePolicy { policy: Option<ComputerRoutePolicy> },
    Forget,
    UpdateDirectory {
        computer: Option<Computer>,
        local: Option<LocalComputer>,
    },
    Shutdown,
}

struct PairRequest {
    mode: PairMode,
    secret: Zeroizing<Vec<u8>>,
    expected: Fingerprint,
    /// Link-supplied addressing/name; `None` for PIN (directory
    /// addressing only).
    link: Option<LinkTarget>,
}
#[derive(Clone)]
struct LinkTarget {
    lan: Option<Endpoint>,
    tailscale: Option<Endpoint>,
    relay_host_id: Option<u64>,
    origin: Option<Origin>,
    name: Option<String>,
}

enum ManagerMsg {
    Command(ClientCommand),
    DirectoryDone {
        result: ClientResult<Vec<Computer>>,
        manual: bool,
    },
    HostUpdate {
        host: Fingerprint,
        state: HostConnectionState,
        route: Option<RouteKind>,
        latency_ms: Option<u64>,
    },
    Learned { host: Fingerprint },
    Paired { host: Fingerprint },
    Forgotten { host: Fingerprint },
    RequestDirectoryRefresh,
}

/// Pick the error to surface from a failed race: pairing and
/// credential verdicts first (they park), then relay answers,
/// then the last route failure.
fn representative_error(
    errors: Vec<(RouteKind, ClientError)>,
) -> ClientError {
    let mut fallback: Option<ClientError> = None;
    for (_route, err) in errors {
        match reconnect_decision(&err) {
            ReconnectDecision::Park(_) => return err,
            ReconnectDecision::Retry => fallback = Some(err),
        }
    }
    fallback.unwrap_or(ClientError::Protocol(
        "no route attempted".into(),
    ))
}

fn route_target(
    route: RouteKind,
    candidates: &RouteCandidates,
    relay_origin: &Origin,
) -> Option<RouteTarget> {
    match route {
        RouteKind::Lan => {
            candidates.lan.clone().map(RouteTarget::Direct)
        }
        RouteKind::Tailscale => {
            candidates.tailscale.clone().map(RouteTarget::Direct)
        }
        RouteKind::Relay => candidates.relay_host_id.map(|host_id| {
            RouteTarget::Relay {
                host_id,
                origin: relay_origin.clone(),
            }
        }),
    }
}

fn effective_policy(
    global: &RoutePolicy,
    local: Option<&LocalComputer>,
    excluded: &BTreeSet<RouteKind>,
) -> RoutePolicy {
    let mut policy = match local.and_then(|l| l.route_override.as_ref()) {
        Some(override_policy) => override_policy.effective(global),
        None => global.clone(),
    };
    policy.disabled.extend(excluded.iter().copied());
    policy
}

// ---------------------------------------------------------------------
// Per-host worker
// ---------------------------------------------------------------------

struct ProbeState {
    rx: Receiver<(RouteKind, ClientResult<Established>)>,
    remaining: usize,
    cancel: Arc<AtomicBool>,
}

struct HostWorker {
    ctx: ClientContext,
    host: Fingerprint,
    manager_tx: Sender<ManagerMsg>,
    computer: Option<Computer>,
    local: Option<LocalComputer>,
    desired: bool,
    parked: bool,
    state: HostConnectionState,
    channel: Option<Channel>,
    desired_attaches: BTreeMap<String, DesiredAttach>,
    queued_input: BTreeMap<String, VecDeque<Vec<u8>>>,
    queued_input_bytes: BTreeMap<String, usize>,
    attempt: u32,
    next_attempt_at: Option<Instant>,
    excluded: BTreeSet<RouteKind>,
    relay_rotation: usize,
    probe: Option<ProbeState>,
    probe_attempt: u32,
    next_probe_at: Option<Instant>,
    stash: VecDeque<HostCmd>,
}

impl HostWorker {
    fn new(
        ctx: ClientContext,
        host: Fingerprint,
        manager_tx: Sender<ManagerMsg>,
        computer: Option<Computer>,
        local: Option<LocalComputer>,
    ) -> HostWorker {
        HostWorker {
            ctx,
            host,
            manager_tx,
            computer,
            local,
            desired: false,
            parked: false,
            state: HostConnectionState::Disconnected,
            channel: None,
            desired_attaches: BTreeMap::new(),
            queued_input: BTreeMap::new(),
            queued_input_bytes: BTreeMap::new(),
            attempt: 0,
            next_attempt_at: None,
            excluded: BTreeSet::new(),
            relay_rotation: 0,
            probe: None,
            probe_attempt: 0,
            next_probe_at: None,
            stash: VecDeque::new(),
        }
    }

    fn emit_state(
        &mut self,
        state: HostConnectionState,
        message: impl Into<String>,
    ) {
        self.state = state;
        let (route, latency_ms) = match &self.channel {
            Some(channel) => {
                (Some(channel.route), channel.latency.ewma_ms)
            }
            None => (None, None),
        };
        self.ctx.emit(ClientEvent::HostState {
            host: self.host.clone(),
            state,
            message: hub::redact(&message.into()),
            route,
            latency_ms,
        });
        let _ = self.manager_tx.send(ManagerMsg::HostUpdate {
            host: self.host.clone(),
            state,
            route,
            latency_ms,
        });
    }

    fn emit_error(&self, tag: &str, err: &ClientError) {
        self.ctx.emit(ClientEvent::error(
            Some(self.host.clone()),
            tag,
            err,
        ));
    }

    fn relay_origin(&self) -> Origin {
        self.local
            .as_ref()
            .and_then(|l| l.relay_origin.clone())
            .unwrap_or_else(|| self.ctx.config.origin.clone())
    }

    fn candidates(&self) -> Option<RouteCandidates> {
        match &self.computer {
            Some(computer) => {
                let mut candidates = effective_candidates(computer);
                // Rotate duplicate-enrollment relay ids.
                let rotation = relay_id_rotation(computer);
                if !rotation.is_empty() {
                    candidates.relay_host_id = Some(
                        rotation[self.relay_rotation % rotation.len()],
                    );
                }
                Some(candidates)
            }
            None => self.local.as_ref().map(|l| {
                let mut candidates = l.candidates();
                if candidates.relay_host_id.is_some()
                    && candidates.lan.is_none()
                    && candidates.tailscale.is_none()
                {
                    candidates.relay_online = true;
                }
                candidates
            }),
        }
    }

    fn policy(&self) -> RoutePolicy {
        effective_policy(
            &self.ctx.config.route_policy,
            self.local.as_ref(),
            &self.excluded,
        )
    }

    fn run(mut self, rx: Receiver<HostCmd>) {
        loop {
            // Connected: poll channel + timers, drain commands.
            if self.channel.is_some() {
                match self
                    .channel
                    .as_mut()
                    .unwrap()
                    .recv_slice(Duration::from_millis(10))
                {
                    Ok(Some(outcome)) => {
                        if let Err(e) = self.handle_outcome(outcome) {
                            self.channel_lost(e, None);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => self.channel_lost(e, None),
                }
                if self.channel.is_some() {
                    self.tick_connected();
                }
                if self.drain_cmds(&rx) {
                    return;
                }
                continue;
            }
            // Desired + due: race routes (polls commands).
            if self.desired
                && !self.parked
                && self
                    .next_attempt_at
                    .map(|at| Instant::now() >= at)
                    .unwrap_or(true)
            {
                self.attempt_connect(&rx);
                if self.drain_cmds(&rx) {
                    return;
                }
                continue;
            }
            // Parked/idle/backing off: block for a command or
            // the next attempt time.
            let timeout = match (self.desired, self.next_attempt_at) {
                (true, Some(at)) if !self.parked => {
                    at.saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1))
                }
                _ => Duration::from_secs(3600),
            };
            let cmd = if let Some(cmd) = self.stash.pop_front() {
                Some(cmd)
            } else {
                match rx.recv_timeout(timeout) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            };
            if let Some(cmd) = cmd {
                if self.handle_cmd(cmd, &rx) {
                    return;
                }
            }
            if self.drain_cmds(&rx) {
                return;
            }
        }
    }

    /// Drain queued commands (stash first), merging adjacent
    /// input for the same session (no timer: a lone key is
    /// never delayed). Returns true on shutdown.
    fn drain_cmds(&mut self, rx: &Receiver<HostCmd>) -> bool {
        let mut cmds: Vec<HostCmd> = Vec::new();
        while let Some(cmd) = self.stash.pop_front() {
            cmds.push(cmd);
        }
        while let Ok(cmd) = rx.try_recv() {
            cmds.push(cmd);
        }
        let mut merged: Vec<HostCmd> = Vec::with_capacity(cmds.len());
        for cmd in cmds {
            match (merged.last_mut(), cmd) {
                (
                    Some(HostCmd::Input { session, data }),
                    HostCmd::Input { session: s2, data: d2 },
                ) if *session == s2
                    && data.len() + d2.len() <= 256 * 1024 =>
                {
                    data.extend_from_slice(&d2);
                }
                (_, cmd) => merged.push(cmd),
            }
        }
        for cmd in merged {
            if self.handle_cmd(cmd, rx) {
                return true;
            }
        }
        false
    }

    /// Poll commands during a blocking establish; cancel
    /// commands are stashed and reported. Returns true when
    /// the establish should abort.
    fn poll_cancel_cmds(&mut self, rx: &Receiver<HostCmd>) -> bool {
        let mut abort = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(
                cmd,
                HostCmd::Disconnect
                    | HostCmd::Shutdown
                    | HostCmd::Forget
                    | HostCmd::Pair(_)
            ) {
                abort = true;
            }
            self.stash.push_back(cmd);
        }
        abort
    }

    fn handle_cmd(
        &mut self,
        cmd: HostCmd,
        rx: &Receiver<HostCmd>,
    ) -> bool {
        match cmd {
            HostCmd::Shutdown => {
                self.close_channel();
                true
            }
            HostCmd::Connect => {
                if self.ctx.config.self_fingerprint.as_ref()
                    == Some(&self.host)
                    || self
                        .computer
                        .as_ref()
                        .map(|c| c.is_self)
                        .unwrap_or(false)
                {
                    self.emit_error(
                        "connect",
                        &ClientError::Protocol(
                            "cannot open a channel to self".into(),
                        ),
                    );
                    return false;
                }
                self.desired = true;
                self.parked = false;
                self.excluded.clear();
                if self.channel.is_none() {
                    self.next_attempt_at = Some(Instant::now());
                }
                false
            }
            HostCmd::Disconnect => {
                self.desired = false;
                self.parked = false;
                self.next_attempt_at = None;
                self.cancel_probe();
                self.close_channel();
                self.emit_state(
                    HostConnectionState::Disconnected,
                    "已断开",
                );
                false
            }
            HostCmd::Pair(request) => {
                self.do_pair(request, rx);
                false
            }
            HostCmd::Attach(attach) => {
                let session = attach.session.clone();
                let resume = self
                    .desired_attaches
                    .get(&session)
                    .and_then(|a| a.resume_seq);
                let mut attach = attach;
                if attach.resume_seq.is_none() {
                    attach.resume_seq = resume;
                }
                self.desired_attaches.insert(session.clone(), attach);
                if self.channel.is_some() {
                    self.send_attach(&session);
                } else {
                    self.desired = true;
                    if !self.parked {
                        self.next_attempt_at = Some(Instant::now());
                    }
                }
                false
            }
            HostCmd::Input { session, data } => {
                self.handle_input(session, data);
                false
            }
            HostCmd::Viewport {
                session,
                cols,
                rows,
                take_control,
            } => {
                if let Some(desired) =
                    self.desired_attaches.get_mut(&session)
                {
                    desired.cols = hub::clamp_cols(cols);
                    desired.rows = hub::clamp_rows(rows);
                    if take_control {
                        desired.control = AttachControl::Take;
                    }
                }
                let attached = self
                    .channel
                    .as_ref()
                    .map(|c| c.attach.is_attached(&session))
                    .unwrap_or(false);
                if attached {
                    let feature = if take_control {
                        Feature::TakeControl
                    } else {
                        Feature::Viewport
                    };
                    if let Err(e) = self.require_feature(&feature) {
                        self.emit_error(
                            if take_control {
                                "takeControl"
                            } else {
                                "viewport"
                            },
                            &e,
                        );
                    } else if let Some(channel) = &mut self.channel {
                        let cap = self.ctx.config.outbound_queue_cap;
                        let timeout =
                            Some(self.ctx.config.request_timeout);
                        let result = channel.request(
                            PendingKind::Generic,
                            if take_control {
                                "takeControl".into()
                            } else {
                                "viewport".into()
                            },
                            Some(session.clone()),
                            timeout,
                            cap,
                            |id| {
                                hub::build_viewport_request(
                                    id, &session, cols, rows,
                                    take_control,
                                )
                            },
                        );
                        if let Err(e) = result {
                            self.emit_error("viewport", &e);
                        }
                    }
                }
                false
            }
            HostCmd::Detach { session } => {
                self.desired_attaches.remove(&session);
                self.queued_input.remove(&session);
                self.queued_input_bytes.remove(&session);
                if let Some(channel) = &mut self.channel {
                    channel.attach.detach(&session);
                    let cap = self.ctx.config.outbound_queue_cap;
                    let _ = channel.request(
                        PendingKind::Generic,
                        "detach".into(),
                        Some(session.clone()),
                        Some(self.ctx.config.request_timeout),
                        cap,
                        |id| hub::build_detach_request(id, &session),
                    );
                }
                false
            }
            HostCmd::Overview => {
                if self.channel.is_some() {
                    self.send_overview();
                } else {
                    self.desired = true;
                    if !self.parked {
                        self.next_attempt_at = Some(Instant::now());
                    }
                }
                false
            }
            HostCmd::Action { action, tag } => {
                self.handle_action(action, tag);
                false
            }
            HostCmd::Ping => {
                if self.channel.is_some() {
                    self.send_ping();
                } else {
                    self.emit_error(
                        "ping",
                        &ClientError::NotConnected(self.host.clone()),
                    );
                }
                false
            }
            HostCmd::SetManualEndpoint { route, endpoint } => {
                self.set_manual_endpoint(route, endpoint);
                false
            }
            HostCmd::SetRoutePolicy { policy } => {
                self.set_route_policy(policy);
                false
            }
            HostCmd::Forget => {
                self.desired = false;
                self.parked = false;
                self.next_attempt_at = None;
                self.cancel_probe();
                self.close_channel();
                self.desired_attaches.clear();
                self.queued_input.clear();
                self.queued_input_bytes.clear();
                if let Err(e) =
                    self.ctx.store.remove_client_key(&self.host)
                {
                    self.emit_error("forget", &e);
                }
                if let Err(e) =
                    self.ctx.store.remove_local_computer(&self.host)
                {
                    self.emit_error("forget", &e);
                }
                self.local = None;
                if let Some(computer) = &mut self.computer {
                    computer.paired = false;
                    computer.lan_endpoint = None;
                    computer.tailscale_endpoint = None;
                }
                self.emit_state(
                    HostConnectionState::Disconnected,
                    "已忘记此节点",
                );
                let _ = self.manager_tx.send(ManagerMsg::Forgotten {
                    host: self.host.clone(),
                });
                false
            }
            HostCmd::UpdateDirectory { computer, local } => {
                if computer.is_some() {
                    self.computer = computer;
                }
                if local.is_some() {
                    self.local = local;
                }
                // Fresh directory data can un-park (host came
                // online, endpoints learned, pairing appeared).
                if self.desired && self.channel.is_none() {
                    if self.parked {
                        self.parked = false;
                    }
                    self.next_attempt_at = Some(Instant::now());
                }
                false
            }
        }
    }

    fn require_feature(
        &self,
        feature: &Feature,
    ) -> ClientResult<()> {
        match &self.channel {
            Some(channel)
                if channel.features().has(feature) =>
            {
                Ok(())
            }
            Some(_) => {
                Err(ClientError::FeatureMissing(feature.clone()))
            }
            None => {
                Err(ClientError::NotConnected(self.host.clone()))
            }
        }
    }

    fn handle_input(&mut self, session: String, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        let attached = self
            .channel
            .as_ref()
            .map(|c| c.attach.is_attached(&session))
            .unwrap_or(false);
        if attached {
            if let Err(e) = self.require_feature(&Feature::Input) {
                self.emit_error("input", &e);
                return;
            }
            if let Some(channel) = &mut self.channel {
                let cap = self.ctx.config.outbound_queue_cap;
                let timeout = Some(self.ctx.config.request_timeout);
                let result = channel.request(
                    PendingKind::Input,
                    "input".into(),
                    Some(session.clone()),
                    timeout,
                    cap,
                    |id| hub::build_input_request(id, &session, &data),
                );
                if let Err(e) = result {
                    self.emit_error("input", &e);
                }
            }
            return;
        }
        // Not attached (yet): buffer only for sessions the UI
        // asked to attach; anything else is dropped silently
        // rather than erroring per keystroke.
        if !self.desired_attaches.contains_key(&session) {
            return;
        }
        let bytes = self
            .queued_input_bytes
            .entry(session.clone())
            .or_insert(0);
        if *bytes + data.len() > self.ctx.config.input_queue_cap {
            self.emit_error(
                "input",
                &ClientError::QueueFull("queued terminal input"),
            );
            return;
        }
        *bytes += data.len();
        self.queued_input.entry(session).or_default().push_back(data);
    }

    fn flush_queued_input(&mut self, session: &str) {
        let Some(queue) = self.queued_input.remove(session) else {
            return;
        };
        self.queued_input_bytes.remove(session);
        for data in queue {
            self.handle_input(session.to_string(), data);
        }
    }

    fn handle_action(
        &mut self,
        action: ActionRequest,
        tag: Option<String>,
    ) {
        let action_type = action.action_type().to_string();
        let tag = tag.unwrap_or_else(|| action_type.clone());
        if self.channel.is_none() {
            self.emit_error(
                &tag,
                &ClientError::NotConnected(self.host.clone()),
            );
            return;
        }
        if let Some(feature) = action_feature(&action_type) {
            if let Err(e) = self.require_feature(&feature) {
                self.emit_error(&tag, &e);
                return;
            }
        }
        // Validate first: a Generic action with an unknown
        // type must never reach the wire.
        if let Err(e) = action.to_json(0) {
            self.emit_error(&tag, &ClientError::Hub(e));
            return;
        }
        if let Some(channel) = &mut self.channel {
            let cap = self.ctx.config.outbound_queue_cap;
            let timeout = Some(self.ctx.config.request_timeout);
            let result = channel.request(
                PendingKind::Action,
                tag.clone(),
                None,
                timeout,
                cap,
                |id| action.to_json(id).expect("validated above"),
            );
            if let Err(e) = result {
                self.emit_error(&tag, &e);
            }
        }
    }

    fn send_overview(&mut self) {
        if let Err(e) = self.require_feature(&Feature::Overview) {
            self.emit_error("overview", &e);
            return;
        }
        if let Some(channel) = &mut self.channel {
            let cap = self.ctx.config.outbound_queue_cap;
            let timeout = Some(self.ctx.config.request_timeout);
            let result = channel.request(
                PendingKind::Overview,
                "overview".into(),
                None,
                timeout,
                cap,
                hub::build_overview_request,
            );
            if let Err(e) = result {
                self.emit_error("overview", &e);
            }
        }
    }

    fn send_attach(&mut self, session: &str) {
        let Some(desired) =
            self.desired_attaches.get(session).cloned()
        else {
            return;
        };
        if let Err(e) = self.require_feature(&Feature::Attach) {
            self.emit_error("attach", &e);
            return;
        }
        if let Some(channel) = &mut self.channel {
            channel
                .attach
                .note_attach_sent(session, desired.cols, desired.rows);
            let features = channel.features();
            let request = desired.to_request();
            let cap = self.ctx.config.outbound_queue_cap;
            let timeout = Some(self.ctx.config.request_timeout);
            let result = channel.request(
                PendingKind::Attach,
                "attach".into(),
                Some(session.to_string()),
                timeout,
                cap,
                |id| request.to_json(id, &features),
            );
            if let Err(e) = result {
                self.emit_error("attach", &e);
            }
        }
    }

    fn send_ping(&mut self) {
        let Some(channel) = &mut self.channel else {
            return;
        };
        if channel.ping.is_some() {
            return; // only the latest ping is kept (02 §8.2)
        }
        let companion = channel.features().has(&Feature::Ping);
        let id = channel.ids.next_id();
        let sent_at = Instant::now();
        let result = if companion {
            channel.pending.insert(
                id,
                Pending {
                    kind: PendingKind::Ping,
                    tag: "ping".into(),
                    session: None,
                    deadline: None,
                    sent_at,
                },
            );
            channel.send_value(
                &hub::build_ping(id),
                self.ctx.config.outbound_queue_cap,
            )
        } else {
            channel.io.send_ping(&id.to_be_bytes())
        };
        match result {
            Ok(()) => {
                if let Some(channel) = &mut self.channel {
                    channel.last_ping_at = Some(sent_at);
                    channel.ping =
                        Some(PingState { id, sent_at, companion });
                }
            }
            Err(e) => self.channel_lost(e, None),
        }
    }

    fn set_manual_endpoint(
        &mut self,
        route: RouteKind,
        endpoint: Option<Endpoint>,
    ) {
        if route == RouteKind::Relay {
            self.emit_error(
                "setManualEndpoint",
                &ClientError::InvalidConfig(
                    "manual endpoint applies to lan/tailscale only"
                        .into(),
                ),
            );
            return;
        }
        let mut local = self
            .local
            .clone()
            .unwrap_or_else(|| LocalComputer::new(self.host.clone()));
        let slot = match route {
            RouteKind::Lan => &mut local.lan,
            _ => &mut local.tailscale,
        };
        match endpoint {
            Some(endpoint) => {
                slot.endpoint = Some(endpoint);
                slot.auto_learned = false;
            }
            None => {
                slot.endpoint = None;
                slot.auto_learned = true;
            }
        }
        if let Err(e) = self.ctx.store.save_local_computer(&local) {
            self.emit_error("setManualEndpoint", &e);
            return;
        }
        self.local = Some(local);
        if let Some(computer) = &mut self.computer {
            match route {
                RouteKind::Lan => {
                    computer.lan_endpoint = self
                        .local
                        .as_ref()
                        .and_then(|l| l.lan.endpoint.clone())
                }
                _ => {
                    computer.tailscale_endpoint = self
                        .local
                        .as_ref()
                        .and_then(|l| l.tailscale.endpoint.clone())
                }
            }
        }
        self.excluded.remove(&route);
        let _ = self.manager_tx.send(ManagerMsg::Learned {
            host: self.host.clone(),
        });
        if self.channel.is_some() {
            // Probe the (possibly better) route promptly.
            self.next_probe_at = Some(Instant::now());
        } else if self.desired && !self.parked {
            self.next_attempt_at = Some(Instant::now());
        }
    }

    fn set_route_policy(
        &mut self,
        policy: Option<ComputerRoutePolicy>,
    ) {
        if let Some(policy) = &policy {
            let effective =
                policy.effective(&self.ctx.config.route_policy);
            if let Err(e) = effective.validate() {
                self.emit_error(
                    "setRoutePolicy",
                    &ClientError::Hub(e),
                );
                return;
            }
        }
        let mut local = self
            .local
            .clone()
            .unwrap_or_else(|| LocalComputer::new(self.host.clone()));
        local.route_override = policy;
        if let Err(e) = self.ctx.store.save_local_computer(&local) {
            self.emit_error("setRoutePolicy", &e);
            return;
        }
        self.local = Some(local);
        let current_disabled = self.channel.as_ref().map(|c| {
            !self.policy().enabled_in_order().contains(&c.route)
        });
        if current_disabled == Some(true) {
            // Current route just got disabled: reconnect now
            // on an allowed route.
            self.close_channel();
            if self.desired {
                self.next_attempt_at = Some(Instant::now());
                self.emit_state(
                    HostConnectionState::Reconnecting,
                    "路由策略变更，重新连接",
                );
            }
        } else if self.channel.is_some() {
            self.next_probe_at = Some(Instant::now());
        } else if self.desired && !self.parked {
            self.next_attempt_at = Some(Instant::now());
        }
    }
}

impl HostWorker {
    fn close_channel(&mut self) {
        self.cancel_probe();
        if let Some(mut channel) = self.channel.take() {
            // Preserve resume seqs for re-attach.
            for (session, desired) in &mut self.desired_attaches {
                if let Some(seq) = channel.attach.resume_seq(session) {
                    desired.resume_seq = Some(seq);
                }
            }
            channel.shutdown();
        }
        self.next_probe_at = None;
    }

    fn cancel_probe(&mut self) {
        if let Some(probe) = self.probe.take() {
            probe.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Channel died (or a connect attempt failed with
    /// `closing_reason` from a `closing` push). Applies
    /// reconnect policy; emits hostState, and an error event
    /// only for parked/needs-pairing outcomes.
    fn channel_lost(
        &mut self,
        err: ClientError,
        closing_reason: Option<&str>,
    ) {
        let survived = self
            .channel
            .as_ref()
            .map(|c| c.connected_since.elapsed())
            .unwrap_or_default();
        let lost_route = self.channel.as_ref().map(|c| c.route);
        // Fail pending requests that were in flight.
        let pending: Vec<Pending> = self
            .channel
            .as_mut()
            .map(|c| {
                std::mem::take(&mut c.pending)
                    .into_values()
                    .collect()
            })
            .unwrap_or_default();
        // Diagnostic: boss真机 "连接已断开" with no reason
        // visible (2027-01-02). Record why the channel died
        // so local-attach.log tail identifies it (close
        // code / liveness / protocol / route).
        if lost_route.is_some() || !pending.is_empty() {
            let kinds: Vec<&str> = pending
                .iter()
                .map(|p| match p.kind {
                    PendingKind::Overview => "overview",
                    PendingKind::Attach => "attach",
                    PendingKind::Action => "action",
                    PendingKind::Input => "input",
                    PendingKind::Ping => "ping",
                    PendingKind::Generic => "generic",
                })
                .collect();
            crate::local::diag(&format!(
                "companion channel_lost host={} route={} \
                 survived={}s desired={} closing={:?} \
                 pending=[{}] code={} err={}",
                self.host,
                match lost_route {
                    Some(RouteKind::Relay) => "relay",
                    Some(RouteKind::Lan) => "lan",
                    Some(RouteKind::Tailscale) => "tailscale",
                    None => "-",
                },
                survived.as_secs(),
                self.desired,
                closing_reason,
                kinds.join(","),
                err.code(),
                hub::redact(&err.to_string()),
            ));
        }
        // Overview/attach are replayed on reconnect
        // (on_established resends both), so a transient
        // drop that will retry must not surface as a
        // user-facing "连接已断开" error. Actions are
        // not replayed and still error; parked outcomes
        // still error via emit_error below.
        let will_retry = self.desired
            && (closing_reason.is_some()
                || matches!(
                    reconnect_decision(&err),
                    ReconnectDecision::Retry
                ));
        self.close_channel();
        for pending in pending {
            if matches!(pending.kind, PendingKind::Action)
                || (!will_retry
                    && matches!(
                        pending.kind,
                        PendingKind::Overview
                            | PendingKind::Attach
                    ))
            {
                self.ctx.emit(ClientEvent::Error {
                    host: Some(self.host.clone()),
                    tag: pending.tag,
                    code: "disconnected".into(),
                    message: "连接已断开".into(),
                    session: pending.session,
                });
            }
        }
        if survived >= Duration::from_secs(60) {
            self.attempt = 0;
        }
        if !self.desired {
            self.emit_state(
                HostConnectionState::Disconnected,
                err.to_string(),
            );
            return;
        }
        // closing{routeDisabled}: switch immediately, excluding
        // the disabled route until the next welcome/manual
        // connect (02 §5.2).
        if let Some(reason) = closing_reason {
            match closing_action(reason) {
                ClosingAction::SwitchRouteNow => {
                    if let Some(route) = lost_route {
                        self.excluded.insert(route);
                    }
                    self.next_attempt_at = Some(Instant::now());
                    self.emit_state(
                        HostConnectionState::Reconnecting,
                        "当前路由已被主机关闭，切换路由",
                    );
                    return;
                }
                ClosingAction::WaitForHost => {
                    let backoff =
                        reconnect_backoff(self.attempt, jitter_u64());
                    self.attempt = self.attempt.saturating_add(1);
                    self.next_attempt_at = Some(
                        Instant::now()
                            + backoff.max(Duration::from_secs(30)),
                    );
                    self.emit_state(
                        HostConnectionState::Reconnecting,
                        "主机已暂停远程访问，稍后重试",
                    );
                    return;
                }
                ClosingAction::Reconnect => {}
            }
        }
        match reconnect_decision(&err) {
            ReconnectDecision::Park(state) => {
                self.parked = true;
                self.next_attempt_at = None;
                self.emit_error("connection", &err);
                self.emit_state(state, err.to_string());
            }
            ReconnectDecision::Retry => {
                // Relay notFound/offline may be a stale
                // duplicate-enrollment id: rotate aliases.
                if matches!(
                    err,
                    ClientError::RelayClose {
                        close: RelayClientClose::NotFound
                            | RelayClientClose::Offline,
                        ..
                    }
                ) {
                    self.relay_rotation =
                        self.relay_rotation.saturating_add(1);
                    let _ = self
                        .manager_tx
                        .send(ManagerMsg::RequestDirectoryRefresh);
                }
                let backoff =
                    reconnect_backoff(self.attempt, jitter_u64());
                self.attempt = self.attempt.saturating_add(1);
                self.next_attempt_at = Some(Instant::now() + backoff);
                self.emit_state(
                    HostConnectionState::Reconnecting,
                    err.to_string(),
                );
            }
        }
    }

    /// Install a freshly established channel: learn
    /// endpoints, announce, overview + re-attach replay.
    fn on_established(
        &mut self,
        established: Established,
        paired_now: bool,
    ) {
        let Established { channel, welcome, route, connect_ms } =
            established;
        self.excluded.clear();
        self.parked = false;
        self.next_attempt_at = None;
        self.probe_attempt = 0;
        // Learn direct endpoints from the authenticated
        // welcome; manual entries win (02 §5.2).
        let mut local = self
            .local
            .clone()
            .unwrap_or_else(|| LocalComputer::new(self.host.clone()));
        let before = (local.lan.clone(), local.tailscale.clone());
        hub::apply_welcome_endpoints(
            &mut local.lan,
            &mut local.tailscale,
            &welcome,
        );
        if local.name.is_empty() {
            local.name = welcome.name.clone();
        }
        if let Some(computer) = &self.computer {
            if local.relay_host_id.is_none() {
                local.relay_host_id = computer.relay_host_id;
            }
        }
        let learned = before != (local.lan.clone(), local.tailscale.clone());
        if let Err(e) = self.ctx.store.save_local_computer(&local) {
            self.emit_error("directory", &e);
        }
        self.local = Some(local);
        if let Some(computer) = &mut self.computer {
            computer.paired = true;
            if computer.lan_endpoint.is_none() {
                computer.lan_endpoint = self
                    .local
                    .as_ref()
                    .and_then(|l| l.lan.endpoint.clone());
            }
            if computer.tailscale_endpoint.is_none() {
                computer.tailscale_endpoint = self
                    .local
                    .as_ref()
                    .and_then(|l| l.tailscale.endpoint.clone());
            }
        }
        self.channel = Some(channel);
        if paired_now {
            self.ctx.emit(ClientEvent::Paired {
                host: self.host.clone(),
                route,
            });
            let _ = self.manager_tx.send(ManagerMsg::Paired {
                host: self.host.clone(),
            });
        }
        if learned {
            let _ = self.manager_tx.send(ManagerMsg::Learned {
                host: self.host.clone(),
            });
        }
        self.ctx.emit(ClientEvent::Welcome {
            host: self.host.clone(),
            welcome,
            route,
            connect_ms,
        });
        self.emit_state(
            HostConnectionState::Connected,
            format!("已连接（{}）", route.as_str()),
        );
        self.schedule_probe();
        self.send_overview();
        let sessions: Vec<String> =
            self.desired_attaches.keys().cloned().collect();
        for session in sessions {
            self.send_attach(&session);
        }
    }

    fn schedule_probe(&mut self) {
        let Some(channel) = &self.channel else {
            self.next_probe_at = None;
            return;
        };
        let Some(candidates) = self.candidates() else {
            self.next_probe_at = None;
            return;
        };
        let higher = hub::higher_priority_available(
            channel.route,
            &candidates,
            &self.policy(),
        );
        self.next_probe_at = if higher.is_empty() {
            None
        } else {
            Some(
                Instant::now()
                    + Duration::from_secs(hub::probe_backoff_secs(
                        self.probe_attempt,
                    )),
            )
        };
    }

    fn ik_material(&self) -> ClientResult<AuthMaterial> {
        let key = self
            .ctx
            .store
            .client_key(&self.host)?
            .ok_or_else(|| ClientError::NotPaired(self.host.clone()))?;
        if fingerprint_of(&key.pinned_host_public_key) != self.host {
            return Err(ClientError::Store(
                "pinned host key fingerprint mismatch".into(),
            ));
        }
        Ok(AuthMaterial::Ik {
            private_key: key.private_key,
            pinned_host_public_key: key.pinned_host_public_key,
        })
    }

    /// One IK connect attempt: route race direct-first with
    /// relay head-start (02 §5.2). Blocks the worker (polling
    /// commands for cancellation) until a route wins or all
    /// fail; failures go through `channel_lost` policy.
    fn attempt_connect(&mut self, rx: &Receiver<HostCmd>) {
        let material = match self.ik_material() {
            Ok(material) => material,
            Err(e) => {
                self.channel_lost(e, None);
                return;
            }
        };
        let Some(candidates) = self.candidates() else {
            let _ = self
                .manager_tx
                .send(ManagerMsg::RequestDirectoryRefresh);
            self.channel_lost(
                ClientError::Protocol(
                    "host not in directory yet".into(),
                ),
                None,
            );
            return;
        };
        let policy = self.policy();
        let plan = match hub::plan_route_race(&candidates, &policy) {
            Ok(plan) => plan,
            Err(e) => {
                let _ = self
                    .manager_tx
                    .send(ManagerMsg::RequestDirectoryRefresh);
                self.channel_lost(ClientError::Hub(e), None);
                return;
            }
        };
        self.emit_state(
            HostConnectionState::Connecting,
            "连接中…",
        );
        let relay_origin = self.relay_origin();
        let cancel = Arc::new(AtomicBool::new(false));
        let (result_tx, result_rx) =
            mpsc::channel::<(RouteKind, ClientResult<Established>)>();
        let mut race = hub::RouteRace::new(plan.clone());
        let mut spawned: BTreeSet<RouteKind> = BTreeSet::new();
        // Captures are clones, not `self`: the race loop polls
        // commands mutably while this spawner is alive.
        let spawn_ctx = self.ctx.clone();
        let spawn_host = self.host.clone();
        let spawn_route = |route: RouteKind,
                           spawned: &mut BTreeSet<RouteKind>| {
            if !spawned.insert(route) {
                return;
            }
            let Some(target) =
                route_target(route, &candidates, &relay_origin)
            else {
                let _ = result_tx.send((
                    route,
                    Err(ClientError::Protocol(
                        "route has no target".into(),
                    )),
                ));
                return;
            };
            let ctx = spawn_ctx.clone();
            let host = spawn_host.clone();
            let material = material.clone();
            let cancel = cancel.clone();
            let result_tx = result_tx.clone();
            std::thread::spawn(move || {
                let result = establish_route(
                    &ctx, &host, route, &target, &material, &cancel,
                    None,
                );
                let _ = result_tx.send((route, result));
            });
        };
        for route in &plan.immediate {
            spawn_route(*route, &mut spawned);
        }
        let relay_deadline = plan
            .relay_delay_ms
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut errors: Vec<(RouteKind, ClientError)> = Vec::new();
        loop {
            if self.poll_cancel_cmds(rx) {
                cancel.store(true, Ordering::Relaxed);
                return;
            }
            if let Some(deadline) = relay_deadline {
                if Instant::now() >= deadline
                    && !spawned.contains(&RouteKind::Relay)
                {
                    if let RaceDecision::DialRelayNow =
                        race.on_relay_delay_elapsed()
                    {
                        spawn_route(RouteKind::Relay, &mut spawned);
                    }
                }
            }
            match result_rx.recv_timeout(Duration::from_millis(20)) {
                Ok((route, Ok(established))) => {
                    let _ = race.on_success(route);
                    cancel.store(true, Ordering::Relaxed);
                    self.on_established(established, false);
                    return;
                }
                Ok((route, Err(e))) => {
                    if matches!(e, ClientError::Cancelled) {
                        continue;
                    }
                    errors.push((route, e));
                    match race.on_failure(route) {
                        RaceDecision::DialRelayNow => {
                            spawn_route(RouteKind::Relay, &mut spawned)
                        }
                        RaceDecision::AllFailed => {
                            cancel.store(true, Ordering::Relaxed);
                            self.channel_lost(
                                representative_error(errors),
                                None,
                            );
                            return;
                        }
                        _ => {}
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.channel_lost(
                        representative_error(errors),
                        None,
                    );
                    return;
                }
            }
        }
    }

    /// Pairing: sequential routes (see module docs), fresh
    /// client keypair, persist only on first Data decrypt.
    fn do_pair(&mut self, request: PairRequest, rx: &Receiver<HostCmd>) {
        let PairRequest { mode, secret, expected, link } = request;
        if mode == PairMode::Pin {
            let pin = String::from_utf8_lossy(&secret).into_owned();
            if !hub::valid_pin(&pin) {
                self.emit_error(
                    "pair",
                    &ClientError::InvalidConfig(
                        "PIN must be 6 digits".into(),
                    ),
                );
                return;
            }
            if hub::is_weak_pin(&pin) {
                self.ctx.emit(ClientEvent::Warning {
                    host: Some(self.host.clone()),
                    tag: "pair".into(),
                    code: "weakPin".into(),
                    message: "该 PIN 过于简单，建议在主机上更换"
                        .into(),
                });
            }
        }
        let was_paired = self
            .ctx
            .store
            .client_key(&self.host)
            .map(|k| k.is_some())
            .unwrap_or(false);
        self.desired = true;
        self.parked = false;
        self.excluded.clear();
        self.close_channel();
        self.emit_state(HostConnectionState::Connecting, "配对中…");

        // Candidates: link addressing overrides directory
        // addressing field by field.
        let mut candidates = self.candidates().unwrap_or_default();
        let mut relay_origin = self.relay_origin();
        if let Some(link) = &link {
            if link.lan.is_some() {
                candidates.lan = link.lan.clone();
            }
            if link.tailscale.is_some() {
                candidates.tailscale = link.tailscale.clone();
            }
            if link.relay_host_id.is_some() {
                candidates.relay_host_id = link.relay_host_id;
                candidates.relay_online = true;
            }
            if let Some(origin) = &link.origin {
                relay_origin = origin.clone();
            }
        }
        if candidates.relay_host_id.is_some()
            && candidates.lan.is_none()
            && candidates.tailscale.is_none()
        {
            candidates.relay_online = true;
        }
        let policy = self.policy();
        let routes: Vec<RouteKind> = policy
            .enabled_in_order()
            .into_iter()
            .filter(|r| mode.allowed_on(*r) && candidates.available(*r))
            .collect();
        if routes.is_empty() {
            self.desired = was_paired;
            self.emit_error(
                "pair",
                &ClientError::Hub(HubError::RouteUnavailable(
                    "no route available for pairing",
                )),
            );
            self.emit_state(
                HostConnectionState::NeedsPairing,
                "无可用配对路由",
            );
            return;
        }
        let keypair = match generate_static_keypair() {
            Ok(keypair) => keypair,
            Err(e) => {
                self.desired = was_paired;
                self.emit_error("pair", &ClientError::Hub(e));
                return;
            }
        };
        let mut errors: Vec<(RouteKind, ClientError)> = Vec::new();
        for route in routes {
            let Some(target) =
                route_target(route, &candidates, &relay_origin)
            else {
                continue;
            };
            let material = AuthMaterial::Pair {
                mode,
                secret: Zeroizing::new(secret.to_vec()),
                expected_fingerprint: expected.clone(),
                private_key: Zeroizing::new(*keypair.private),
                public_key: keypair.public,
                device_name: self.ctx.config.device_name.clone(),
            };
            // Persistence hook: runs in the establish thread
            // on first Data decrypt, with the pinned host key.
            let store = self.ctx.store.clone();
            let host = self.host.clone();
            let private_key = Zeroizing::new(*keypair.private);
            let device_name = self.ctx.config.device_name.clone();
            let mut hook = move |remote: &PublicKey32| {
                store.store_client_key(&StoredClientKey {
                    host_fingerprint: host.clone(),
                    pinned_host_public_key: *remote,
                    private_key: Zeroizing::new(*private_key),
                    device_name: device_name.clone(),
                    paired_at: None,
                })
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let (result_tx, result_rx) =
                mpsc::channel::<ClientResult<Established>>();
            {
                let ctx = self.ctx.clone();
                let host = self.host.clone();
                let cancel = cancel.clone();
                std::thread::spawn(move || {
                    let result = establish_route(
                        &ctx,
                        &host,
                        route,
                        &target,
                        &material,
                        &cancel,
                        Some(&mut hook),
                    );
                    let _ = result_tx.send(result);
                });
            }
            // Poll result + cancellation commands.
            let outcome = loop {
                if self.poll_cancel_cmds(rx) {
                    cancel.store(true, Ordering::Relaxed);
                    return;
                }
                match result_rx
                    .recv_timeout(Duration::from_millis(20))
                {
                    Ok(result) => break result,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        break Err(ClientError::Protocol(
                            "pairing thread died".into(),
                        ))
                    }
                }
            };
            match outcome {
                Ok(established) => {
                    // Record link addressing/name locally.
                    if let Some(link) = &link {
                        let mut local = self.local.clone().unwrap_or_else(
                            || LocalComputer::new(self.host.clone()),
                        );
                        if local.name.is_empty() {
                            if let Some(name) = &link.name {
                                local.name = name.clone();
                            }
                        }
                        if link.relay_host_id.is_some() {
                            local.relay_host_id = link.relay_host_id;
                            local.relay_origin = link.origin.clone();
                        }
                        if local.lan.endpoint.is_none() {
                            local.lan.endpoint = link.lan.clone();
                        }
                        if local.tailscale.endpoint.is_none() {
                            local.tailscale.endpoint =
                                link.tailscale.clone();
                        }
                        let _ = self
                            .ctx
                            .store
                            .save_local_computer(&local);
                        self.local = Some(local);
                    }
                    self.on_established(established, true);
                    return;
                }
                Err(e) => {
                    let allow_next =
                        pair_failure_allows_next_route(route, &e);
                    errors.push((route, e));
                    if !allow_next {
                        break;
                    }
                }
            }
        }
        let err = representative_error(errors);
        self.emit_error("pair", &err);
        if was_paired {
            // Old key intact: resume normal reconnect.
            self.desired = true;
            self.next_attempt_at = Some(Instant::now());
            self.emit_state(
                HostConnectionState::Reconnecting,
                "配对失败，保留原配对",
            );
        } else {
            self.desired = false;
            self.emit_state(
                HostConnectionState::NeedsPairing,
                err.to_string(),
            );
        }
    }
}

impl HostWorker {
    fn handle_outcome(
        &mut self,
        outcome: RecvOutcome,
    ) -> ClientResult<()> {
        match outcome {
            // Fragment/credit/ping frame: still return
            // record credit for consumed fragments. A
            // snapshot larger than the initial credit
            // window deadlocks otherwise: host stops
            // mid-message, message never completes, credit
            // never returns, pong queues behind exhausted
            // credit and liveness kills the channel —
            // reconnect replays attach and repeats every
            // few seconds (boss真机 2027-01-02).
            RecvOutcome::FrameOnly => {
                if let Some(channel) = &mut self.channel {
                    channel.note_processed()?;
                }
                Ok(())
            }
            RecvOutcome::Latency { rtt_ms, ewma_ms } => {
                let route = self
                    .channel
                    .as_ref()
                    .map(|c| c.route)
                    .unwrap_or(RouteKind::Relay);
                crate::local::diag(&format!(
                    "companion latency host={} route={} rtt={}ms ewma={}ms",
                    self.host,
                    route_str(route),
                    rtt_ms,
                    ewma_ms
                ));
                self.ctx.emit(ClientEvent::Latency {
                    host: self.host.clone(),
                    route,
                    rtt_ms,
                    ewma_ms,
                });
                Ok(())
            }
            RecvOutcome::Message { raw, msg } => {
                let result = self.handle_inbound(raw, msg);
                if let Some(channel) = &mut self.channel {
                    channel.note_processed()?;
                }
                result
            }
        }
    }

    fn handle_inbound(
        &mut self,
        raw: Value,
        msg: Inbound,
    ) -> ClientResult<()> {
        let host = self.host.clone();
        match msg {
            Inbound::Result { id, result } => {
                let pending = self
                    .channel
                    .as_mut()
                    .and_then(|c| c.pending.remove(&id));
                match pending {
                    Some(pending) => match pending.kind {
                        PendingKind::Overview => {
                            match Overview::from_json(&result) {
                                Ok(overview) => {
                                    self.ctx.emit(
                                        ClientEvent::Overview {
                                            host,
                                            overview,
                                        },
                                    );
                                }
                                Err(e) => self.emit_error(
                                    "overview",
                                    &ClientError::Hub(e),
                                ),
                            }
                        }
                        PendingKind::Attach => {
                            self.ctx.emit(ClientEvent::Result {
                                host,
                                tag: pending.tag,
                                session: pending.session.clone(),
                                result,
                            });
                            if let Some(session) = pending.session {
                                self.flush_queued_input(&session);
                            }
                        }
                        PendingKind::Input | PendingKind::Ping => {}
                        PendingKind::Action | PendingKind::Generic => {
                            self.ctx.emit(ClientEvent::Result {
                                host,
                                tag: pending.tag,
                                session: pending.session,
                                result,
                            });
                        }
                    },
                    None => {
                        // Unsolicited/late result: surface it
                        // rather than dropping silently.
                        self.ctx.emit(ClientEvent::Result {
                            host,
                            tag: String::new(),
                            session: None,
                            result,
                        });
                    }
                }
                Ok(())
            }
            Inbound::Error { id, code, message } => {
                let pending = id.and_then(|id| {
                    self.channel
                        .as_mut()
                        .and_then(|c| c.pending.remove(&id))
                });
                let (tag, session, kind) = match &pending {
                    Some(p) => {
                        (p.tag.clone(), p.session.clone(), Some(p.kind))
                    }
                    None => ("companion".into(), None, None),
                };
                if kind == Some(PendingKind::Attach) {
                    if let Some(session) = &session {
                        if let Some(channel) = &mut self.channel {
                            channel.attach.detach(session);
                        }
                        // Session gone: stop replaying it.
                        if code == CompanionErrorCode::NotFound {
                            self.desired_attaches.remove(session);
                            self.queued_input.remove(session);
                            self.queued_input_bytes.remove(session);
                        }
                    }
                }
                if kind != Some(PendingKind::Input) {
                    self.ctx.emit(ClientEvent::Error {
                        host: Some(host),
                        tag,
                        code: code.as_str().to_string(),
                        message: hub::redact(&message),
                        session,
                    });
                }
                Ok(())
            }
            Inbound::Welcome(_) => Err(ClientError::Protocol(
                "duplicate welcome".into(),
            )),
            Inbound::Overview(overview) => {
                self.ctx.emit(ClientEvent::Overview { host, overview });
                Ok(())
            }
            Inbound::Status { session, status, reason, unread } => {
                self.ctx.emit(ClientEvent::Status {
                    host,
                    session,
                    status,
                    reason,
                    unread,
                });
                Ok(())
            }
            Inbound::Snapshot {
                session,
                seq,
                cols,
                rows,
                data,
                more,
            } => {
                if let Some(channel) = &mut self.channel {
                    let _ = channel.attach.apply(&Inbound::Snapshot {
                        session: session.clone(),
                        seq,
                        cols,
                        rows,
                        data: Vec::new(),
                        more,
                    });
                }
                self.ctx.emit(ClientEvent::Snapshot {
                    host,
                    session,
                    seq,
                    cols,
                    rows,
                    data,
                    more,
                    raw,
                });
                Ok(())
            }
            Inbound::Output { session, seq, data } => {
                if let Some(channel) = &mut self.channel {
                    let _ = channel.attach.apply(&Inbound::Output {
                        session: session.clone(),
                        seq,
                        data: Vec::new(),
                    });
                }
                self.ctx.emit(ClientEvent::Output {
                    host,
                    session,
                    seq,
                    data,
                });
                Ok(())
            }
            Inbound::Resized {
                session,
                seq,
                cols,
                rows,
                controller,
                controller_name,
            } => {
                if let Some(channel) = &mut self.channel {
                    let _ = channel.attach.apply(&Inbound::Resized {
                        session: session.clone(),
                        seq,
                        cols,
                        rows,
                        controller,
                        controller_name: controller_name.clone(),
                    });
                }
                self.ctx.emit(ClientEvent::Resized {
                    host,
                    session,
                    seq,
                    cols,
                    rows,
                    controller,
                    controller_name,
                    raw,
                });
                Ok(())
            }
            Inbound::Closed { session, reason } => {
                if let Some(channel) = &mut self.channel {
                    let _ = channel.attach.apply(&Inbound::Closed {
                        session: session.clone(),
                        reason: reason.clone(),
                    });
                }
                self.desired_attaches.remove(&session);
                self.queued_input.remove(&session);
                self.queued_input_bytes.remove(&session);
                self.ctx.emit(ClientEvent::Closed {
                    host,
                    session,
                    reason,
                });
                Ok(())
            }
            Inbound::Clipboard {
                session,
                target,
                text,
                offset,
                more,
            } => {
                self.ctx.emit(ClientEvent::Clipboard {
                    host,
                    session,
                    target,
                    text,
                    offset,
                    more,
                });
                Ok(())
            }
            Inbound::Closing { reason } => {
                self.ctx.emit(ClientEvent::Closing {
                    host,
                    reason: reason.clone(),
                });
                // Host is closing this channel; reconnect per
                // the closing semantics. (Returned as an
                // error-shaped flow through channel_lost.)
                self.channel_lost(
                    ClientError::Protocol(format!(
                        "host closing channel: {reason}"
                    )),
                    Some(&reason),
                );
                Ok(())
            }
            Inbound::FeedAppended { mission, entries } => {
                self.ctx.emit(ClientEvent::FeedAppended {
                    host,
                    mission,
                    entries,
                });
                Ok(())
            }
            Inbound::Pong { id } => {
                let mut latency = None;
                if let Some(channel) = &mut self.channel {
                    channel.pending.remove(&id);
                    if let Some(ping) = &channel.ping {
                        if ping.companion && ping.id == id {
                            let sent = ping.sent_at;
                            channel.ping = None;
                            latency = Some(
                                channel
                                    .latency
                                    .note_rtt(sent.elapsed()),
                            );
                        }
                    }
                }
                if let Some((rtt_ms, ewma_ms)) = latency {
                    let route = self
                        .channel
                        .as_ref()
                        .map(|c| c.route)
                        .unwrap_or(RouteKind::Relay);
                    self.ctx.emit(ClientEvent::Latency {
                        host,
                        route,
                        rtt_ms,
                        ewma_ms,
                    });
                }
                Ok(())
            }
            Inbound::Unknown { .. } => Ok(()), // ignore (02 §8.2)
        }
    }

    /// Timers while connected: request timeouts, liveness
    /// ping/deadline, higher-route probe.
    fn tick_connected(&mut self) {
        let now = Instant::now();
        // Request timeouts.
        let mut timed_out: Vec<Pending> = Vec::new();
        if let Some(channel) = &mut self.channel {
            let ids: Vec<u64> = channel
                .pending
                .iter()
                .filter(|(_, p)| {
                    p.deadline.map(|d| now >= d).unwrap_or(false)
                })
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                if let Some(pending) = channel.pending.remove(&id) {
                    timed_out.push(pending);
                }
            }
        }
        for pending in timed_out {
            if pending.kind == PendingKind::Attach {
                if let (Some(channel), Some(session)) =
                    (&mut self.channel, &pending.session)
                {
                    channel.attach.detach(session);
                }
            }
            if !matches!(
                pending.kind,
                PendingKind::Input | PendingKind::Ping
            ) {
                self.ctx.emit(ClientEvent::Error {
                    host: Some(self.host.clone()),
                    tag: pending.tag,
                    code: "timeout".into(),
                    message: "请求超时".into(),
                    session: pending.session,
                });
            }
        }
        // Liveness.
        let (ping_sent, last_frame) = match &self.channel {
            Some(channel) => (
                channel.ping.as_ref().map(|p| p.sent_at),
                channel.last_frame_at,
            ),
            None => return,
        };
        if let Some(sent) = ping_sent {
            if last_frame <= sent
                && now.duration_since(sent)
                    >= self.ctx.config.liveness_timeout
            {
                self.channel_lost(
                    ClientError::Timeout("companion liveness"),
                    None,
                );
                return;
            }
        } else if now.duration_since(last_frame)
            >= self.ctx.config.idle_ping
            || self
                .channel
                .as_ref()
                .map(|c| {
                    c.last_ping_at
                        .map(|at| {
                            now.duration_since(at)
                                >= self.ctx.config.idle_ping
                        })
                        .unwrap_or(true)
                })
                .unwrap_or(false)
        {
            // Ping every idle_ping even under traffic
            // (upstream 5 s interval): RTT samples in
            // local-attach.log distinguish relay RTT from
            // local queueing, and a fake-dead channel is
            // detected while output is flowing too.
            self.send_ping();
            if self.channel.is_none() {
                return;
            }
        }
        // Input stall visibility: an input ack pending
        // >3 s means the host/relay is not answering;
        // warn once per episode instead of silent
        // no-response (boss真机 2027-01-02).
        if let Some(channel) = &mut self.channel {
            if !channel
                .pending
                .values()
                .any(|p| p.kind == PendingKind::Input)
            {
                channel.input_stall_warned = false;
            }
        }
        let stalled = self.channel.as_ref().map(|c| {
            !c.input_stall_warned
                && c.pending.values().any(|p| {
                    p.kind == PendingKind::Input
                        && now.duration_since(p.sent_at)
                            >= Duration::from_secs(3)
                })
        }).unwrap_or(false);
        if stalled {
            if let Some(channel) = &mut self.channel {
                channel.input_stall_warned = true;
            }
            crate::local::diag(&format!(
                "companion input_stall host={} pending_input_age>=3s",
                self.host
            ));
            self.ctx.emit(ClientEvent::Warning {
                host: Some(self.host.clone()),
                tag: "input".into(),
                code: "inputStall".into(),
                message: "远端无响应，正在等待连接恢复".into(),
            });
        }
        // Higher-route probe.
        self.tick_probe(now);
    }

    fn tick_probe(&mut self, now: Instant) {
        // Collect probe results.
        if let Some(probe) = &mut self.probe {
            loop {
                match probe.rx.try_recv() {
                    Ok((_route, Ok(established))) => {
                        let cancel = probe.cancel.clone();
                        cancel.store(true, Ordering::Relaxed);
                        self.probe = None;
                        // Switch: close old first so the host
                        // parks terminal streams in linger,
                        // then install + replay with resume.
                        let pending: Vec<Pending> = self
                            .channel
                            .as_mut()
                            .map(|c| {
                                std::mem::take(&mut c.pending)
                                    .into_values()
                                    .collect()
                            })
                            .unwrap_or_default();
                        self.close_channel();
                        for pending in pending {
                            if pending.kind == PendingKind::Action {
                                self.ctx.emit(ClientEvent::Error {
                                    host: Some(self.host.clone()),
                                    tag: pending.tag,
                                    code: "routeSwitch".into(),
                                    message: "路由切换，请求未完成"
                                        .into(),
                                    session: pending.session,
                                });
                            }
                        }
                        self.on_established(established, false);
                        return;
                    }
                    Ok((_route, Err(_))) => {
                        probe.remaining =
                            probe.remaining.saturating_sub(1);
                        if probe.remaining == 0 {
                            self.probe = None;
                            self.probe_attempt =
                                self.probe_attempt.saturating_add(1);
                            self.schedule_probe();
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        if self.probe.is_some() {
            return;
        }
        let Some(due) = self.next_probe_at else {
            return;
        };
        if now < due {
            return;
        }
        let Some(channel) = &self.channel else {
            return;
        };
        let Some(candidates) = self.candidates() else {
            return;
        };
        let higher = hub::higher_priority_available(
            channel.route,
            &candidates,
            &self.policy(),
        );
        if higher.is_empty() {
            self.next_probe_at = None;
            return;
        }
        let material = match self.ik_material() {
            Ok(material) => material,
            Err(_) => {
                self.next_probe_at = None;
                return;
            }
        };
        let relay_origin = self.relay_origin();
        let cancel = Arc::new(AtomicBool::new(false));
        let (result_tx, result_rx) =
            mpsc::channel::<(RouteKind, ClientResult<Established>)>();
        let mut spawned = 0usize;
        for route in higher {
            let Some(target) =
                route_target(route, &candidates, &relay_origin)
            else {
                continue;
            };
            spawned += 1;
            let ctx = self.ctx.clone();
            let host = self.host.clone();
            let material = material.clone();
            let cancel = cancel.clone();
            let result_tx = result_tx.clone();
            std::thread::spawn(move || {
                let result = establish_route(
                    &ctx, &host, route, &target, &material, &cancel,
                    None,
                );
                let _ = result_tx.send((route, result));
            });
        }
        if spawned == 0 {
            self.next_probe_at = None;
            return;
        }
        self.probe = Some(ProbeState {
            rx: result_rx,
            remaining: spawned,
            cancel,
        });
    }
}

// ---------------------------------------------------------------------
// Manager: directory merge/cache + worker routing
// ---------------------------------------------------------------------

struct Manager {
    ctx: ClientContext,
    cache: DirectoryCache,
    locals: BTreeMap<Fingerprint, LocalComputer>,
    workers: BTreeMap<Fingerprint, Sender<HostCmd>>,
    host_states: BTreeMap<
        Fingerprint,
        (HostConnectionState, Option<RouteKind>, Option<u64>),
    >,
    fetching: bool,
    pending_manual_refresh: bool,
    self_id: Option<Fingerprint>,
    last_poll: Instant,
}

impl Manager {
    fn new(ctx: ClientContext) -> Manager {
        let self_id = ctx.config.self_fingerprint.clone();
        Manager {
            ctx,
            cache: DirectoryCache::new(),
            locals: BTreeMap::new(),
            workers: BTreeMap::new(),
            host_states: BTreeMap::new(),
            fetching: false,
            pending_manual_refresh: false,
            self_id,
            last_poll: Instant::now(),
        }
    }

    fn run(mut self, rx: Receiver<ManagerMsg>, tx: Sender<ManagerMsg>) {
        // Initial directory: local rows immediately, hub fetch
        // in the background (cache starts empty/stale).
        self.reload_locals();
        self.refresh(&tx, false, false);
        loop {
            let timeout = match self.ctx.config.directory_poll {
                Some(poll) => poll
                    .saturating_sub(self.last_poll.elapsed())
                    .max(Duration::from_millis(50)),
                None => Duration::from_secs(3600),
            };
            match rx.recv_timeout(timeout) {
                Ok(ManagerMsg::Command(ClientCommand::Shutdown)) => {
                    for worker in self.workers.values() {
                        let _ = worker.send(HostCmd::Shutdown);
                    }
                    return;
                }
                Ok(msg) => self.handle(msg, &tx),
                Err(RecvTimeoutError::Timeout) => {
                    if self.ctx.config.directory_poll.is_some() {
                        self.last_poll = Instant::now();
                        self.refresh(&tx, false, false);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    for worker in self.workers.values() {
                        let _ = worker.send(HostCmd::Shutdown);
                    }
                    return;
                }
            }
        }
    }

    fn reload_locals(&mut self) {
        match self.ctx.store.local_computers() {
            Ok(locals) => {
                self.locals = locals
                    .into_iter()
                    .map(|l| (l.fingerprint.clone(), l))
                    .collect();
            }
            Err(e) => {
                self.ctx.emit(ClientEvent::error(None, "directory", &e));
            }
        }
    }

    fn paired_set(&self) -> BTreeSet<Fingerprint> {
        self.ctx.store.paired_fingerprints().unwrap_or_default()
    }

    fn emit_nodes(&self, stale: bool) {
        let hosts_json: Vec<Value> = self
            .cache
            .rows
            .iter()
            .map(|computer| {
                let policy = effective_policy(
                    &self.ctx.config.route_policy,
                    self.locals.get(&computer.id),
                    &BTreeSet::new(),
                );
                let (state, route, latency) = self
                    .host_states
                    .get(&computer.id)
                    .copied()
                    .map(|(s, r, l)| (Some(s), r, l))
                    .unwrap_or((None, None, None));
                computer_to_json(
                    computer,
                    &available_routes(computer, &policy),
                    route,
                    state,
                    latency,
                )
            })
            .collect();
        self.ctx.emit(ClientEvent::Nodes {
            hosts: self.cache.rows.clone(),
            hosts_json,
            self_id: self.self_id.clone(),
            stale,
        });
    }

    fn refresh(
        &mut self,
        tx: &Sender<ManagerMsg>,
        force: bool,
        manual: bool,
    ) {
        if self.fetching {
            if manual {
                self.pending_manual_refresh = true;
            }
            return;
        }
        if !self.cache.should_fetch(Instant::now(), force) {
            if manual {
                self.emit_nodes(false);
            }
            return;
        }
        self.fetching = true;
        let fetcher = self.ctx.fetcher.clone();
        let origin = self.ctx.config.origin.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let result = fetcher.fetch(&origin);
            let _ = tx.send(ManagerMsg::DirectoryDone { result, manual });
        });
    }

    fn push_directory_to_workers(&self) {
        for (host, worker) in &self.workers {
            let _ = worker.send(HostCmd::UpdateDirectory {
                computer: self.cache.row(host).cloned(),
                local: self.locals.get(host).cloned(),
            });
        }
    }

    fn ensure_worker(
        &mut self,
        host: &Fingerprint,
        tx: &Sender<ManagerMsg>,
    ) -> Sender<HostCmd> {
        if let Some(worker) = self.workers.get(host) {
            return worker.clone();
        }
        let (worker_tx, worker_rx) = mpsc::channel::<HostCmd>();
        let worker = HostWorker::new(
            self.ctx.clone(),
            host.clone(),
            tx.clone(),
            self.cache.row(host).cloned(),
            self.locals.get(host).cloned(),
        );
        std::thread::spawn(move || worker.run(worker_rx));
        self.workers.insert(host.clone(), worker_tx.clone());
        worker_tx
    }

    fn handle(&mut self, msg: ManagerMsg, tx: &Sender<ManagerMsg>) {
        match msg {
            ManagerMsg::DirectoryDone { result, manual } => {
                self.fetching = false;
                self.reload_locals();
                let paired = self.paired_set();
                let locals: Vec<LocalComputer> =
                    self.locals.values().cloned().collect();
                match result {
                    Ok(rows) => {
                        if let Some(self_row) =
                            rows.iter().find(|c| c.is_self)
                        {
                            self.self_id = Some(self_row.id.clone());
                        }
                        let merged = merge_and_overlay_directory(
                            rows, &paired, &locals,
                        );
                        self.cache.note_success(merged, Instant::now());
                        self.push_directory_to_workers();
                        self.emit_nodes(false);
                    }
                    Err(e) => {
                        let had_rows = !self.cache.rows.is_empty();
                        self.cache.note_failure(&e, Instant::now());
                        if !had_rows {
                            // Local-only view (pure direct
                            // pairings still usable offline).
                            self.cache.rows =
                                merge_and_overlay_directory(
                                    Vec::new(),
                                    &paired,
                                    &locals,
                                );
                            self.push_directory_to_workers();
                        }
                        self.emit_nodes(true);
                        if manual || !had_rows {
                            self.ctx.emit(ClientEvent::error(
                                None,
                                "nodes",
                                &e,
                            ));
                        }
                    }
                }
                if self.pending_manual_refresh {
                    self.pending_manual_refresh = false;
                    self.refresh(tx, true, true);
                }
            }
            ManagerMsg::HostUpdate {
                host,
                state,
                route,
                latency_ms,
            } => {
                self.host_states
                    .insert(host, (state, route, latency_ms));
            }
            ManagerMsg::Learned { host } => {
                self.reload_locals();
                if let Some(local) = self.locals.get(&host).cloned() {
                    if let Some(row) = self
                        .cache
                        .rows
                        .iter_mut()
                        .find(|c| c.id == host)
                    {
                        row.lan_endpoint = local.lan.endpoint.clone();
                        row.tailscale_endpoint =
                            local.tailscale.endpoint.clone();
                    }
                }
                self.emit_nodes(false);
            }
            ManagerMsg::Paired { host } => {
                if let Some(row) =
                    self.cache.rows.iter_mut().find(|c| c.id == host)
                {
                    row.paired = true;
                }
                self.reload_locals();
                self.emit_nodes(false);
                self.refresh(tx, false, false);
            }
            ManagerMsg::Forgotten { host } => {
                self.locals.remove(&host);
                if let Some(row) =
                    self.cache.rows.iter_mut().find(|c| c.id == host)
                {
                    row.paired = false;
                    row.lan_endpoint = None;
                    row.tailscale_endpoint = None;
                }
                self.emit_nodes(false);
            }
            ManagerMsg::RequestDirectoryRefresh => {
                self.refresh(tx, false, false);
            }
            ManagerMsg::Command(command) => {
                self.handle_command(command, tx)
            }
        }
    }

    fn handle_command(
        &mut self,
        command: ClientCommand,
        tx: &Sender<ManagerMsg>,
    ) {
        match command {
            ClientCommand::Shutdown => {}
            ClientCommand::RefreshDirectory { force } => {
                self.refresh(tx, force, true);
            }
            ClientCommand::PairLink { uri } => {
                match hub::parse_pairing_link(&uri) {
                    Ok(link) => {
                        let host = link.fingerprint.clone();
                        let port = link
                            .port
                            .unwrap_or(hub::DEFAULT_DIRECT_PORT);
                        let endpoint = |addr: &Option<String>| {
                            addr.as_ref().and_then(|a| {
                                Endpoint::new(a.clone(), port).ok()
                            })
                        };
                        let request = PairRequest {
                            mode: PairMode::Link,
                            secret: Zeroizing::new(link.secret.clone()),
                            expected: host.clone(),
                            link: Some(LinkTarget {
                                lan: endpoint(&link.lan),
                                tailscale: endpoint(&link.tailscale),
                                relay_host_id: link.relay_host_id,
                                origin: link.origin.clone(),
                                name: link.name.clone(),
                            }),
                        };
                        let worker = self.ensure_worker(&host, tx);
                        let _ = worker.send(HostCmd::Pair(request));
                    }
                    Err(e) => {
                        self.ctx.emit(ClientEvent::error(
                            None,
                            "pair",
                            &ClientError::Hub(e),
                        ));
                    }
                }
            }
            command => {
                let Some(host) = command.host().cloned() else {
                    return;
                };
                let worker = self.ensure_worker(&host, tx);
                let host_cmd = match command {
                    ClientCommand::Connect { .. } => HostCmd::Connect,
                    ClientCommand::Disconnect { .. } => {
                        HostCmd::Disconnect
                    }
                    ClientCommand::PairPin { pin, .. } => {
                        HostCmd::Pair(PairRequest {
                            mode: PairMode::Pin,
                            secret: Zeroizing::new(
                                pin.into_bytes(),
                            ),
                            expected: host.clone(),
                            link: None,
                        })
                    }
                    ClientCommand::Attach { attach, .. } => {
                        HostCmd::Attach(attach)
                    }
                    ClientCommand::Input { session, data, .. } => {
                        HostCmd::Input { session, data }
                    }
                    ClientCommand::Viewport {
                        session,
                        cols,
                        rows,
                        take_control,
                        ..
                    } => HostCmd::Viewport {
                        session,
                        cols,
                        rows,
                        take_control,
                    },
                    ClientCommand::Detach { session, .. } => {
                        HostCmd::Detach { session }
                    }
                    ClientCommand::Overview { .. } => HostCmd::Overview,
                    ClientCommand::Action { action, tag, .. } => {
                        HostCmd::Action { action, tag }
                    }
                    ClientCommand::Ping { .. } => HostCmd::Ping,
                    ClientCommand::SetManualEndpoint {
                        route,
                        endpoint,
                        ..
                    } => HostCmd::SetManualEndpoint { route, endpoint },
                    ClientCommand::SetRoutePolicy { policy, .. } => {
                        HostCmd::SetRoutePolicy { policy }
                    }
                    ClientCommand::ForgetHost { .. } => HostCmd::Forget,
                    _ => return,
                };
                let _ = worker.send(host_cmd);
            }
        }
    }
}

// ---------------------------------------------------------------------
// Client handle
// ---------------------------------------------------------------------

/// Handle to the running driver. Commands are fire-and-forget
/// (results arrive as [`ClientEvent`]s); the `Err` case is
/// only a dead manager thread. Dropping the handle shuts the
/// driver down.
pub struct CompanionClient {
    tx: Sender<ManagerMsg>,
    join: Option<std::thread::JoinHandle<()>>,
}
impl CompanionClient {
    pub fn spawn(
        config: CompanionClientConfig,
        store: Arc<dyn ClientStore>,
        sink: Arc<dyn CompanionEventSink>,
    ) -> ClientResult<CompanionClient> {
        config.validate()?;
        let ctx = ClientContext::new(config, store, sink);
        let (tx, rx) = mpsc::channel::<ManagerMsg>();
        let manager_tx = tx.clone();
        let join = std::thread::spawn(move || {
            Manager::new(ctx).run(rx, manager_tx)
        });
        Ok(CompanionClient { tx, join: Some(join) })
    }

    pub fn send_command(
        &self,
        command: ClientCommand,
    ) -> ClientResult<()> {
        self.tx
            .send(ManagerMsg::Command(command))
            .map_err(|_| ClientError::Cancelled)
    }
    pub fn refresh_directory(&self, force: bool) -> ClientResult<()> {
        self.send_command(ClientCommand::RefreshDirectory { force })
    }
    pub fn connect(&self, host: &Fingerprint) -> ClientResult<()> {
        self.send_command(ClientCommand::Connect { host: host.clone() })
    }
    pub fn disconnect(&self, host: &Fingerprint) -> ClientResult<()> {
        self.send_command(ClientCommand::Disconnect {
            host: host.clone(),
        })
    }
    pub fn pair_pin(
        &self,
        host: &Fingerprint,
        pin: impl Into<String>,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::PairPin {
            host: host.clone(),
            pin: pin.into(),
        })
    }
    pub fn pair_link(&self, uri: impl Into<String>) -> ClientResult<()> {
        self.send_command(ClientCommand::PairLink { uri: uri.into() })
    }
    pub fn attach(
        &self,
        host: &Fingerprint,
        attach: DesiredAttach,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::Attach {
            host: host.clone(),
            attach,
        })
    }
    pub fn input(
        &self,
        host: &Fingerprint,
        session: impl Into<String>,
        data: Vec<u8>,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::Input {
            host: host.clone(),
            session: session.into(),
            data,
        })
    }
    pub fn resize(
        &self,
        host: &Fingerprint,
        session: impl Into<String>,
        cols: u64,
        rows: u64,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::Viewport {
            host: host.clone(),
            session: session.into(),
            cols,
            rows,
            take_control: false,
        })
    }
    pub fn take_control(
        &self,
        host: &Fingerprint,
        session: impl Into<String>,
        cols: u64,
        rows: u64,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::Viewport {
            host: host.clone(),
            session: session.into(),
            cols,
            rows,
            take_control: true,
        })
    }
    pub fn detach(
        &self,
        host: &Fingerprint,
        session: impl Into<String>,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::Detach {
            host: host.clone(),
            session: session.into(),
        })
    }
    pub fn overview(&self, host: &Fingerprint) -> ClientResult<()> {
        self.send_command(ClientCommand::Overview {
            host: host.clone(),
        })
    }
    pub fn action(
        &self,
        host: &Fingerprint,
        action: ActionRequest,
        tag: Option<String>,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::Action {
            host: host.clone(),
            action,
            tag,
        })
    }
    pub fn ping(&self, host: &Fingerprint) -> ClientResult<()> {
        self.send_command(ClientCommand::Ping { host: host.clone() })
    }
    pub fn set_manual_endpoint(
        &self,
        host: &Fingerprint,
        route: RouteKind,
        endpoint: Option<Endpoint>,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::SetManualEndpoint {
            host: host.clone(),
            route,
            endpoint,
        })
    }
    pub fn set_route_policy(
        &self,
        host: &Fingerprint,
        policy: Option<ComputerRoutePolicy>,
    ) -> ClientResult<()> {
        self.send_command(ClientCommand::SetRoutePolicy {
            host: host.clone(),
            policy,
        })
    }
    pub fn forget_host(&self, host: &Fingerprint) -> ClientResult<()> {
        self.send_command(ClientCommand::ForgetHost {
            host: host.clone(),
        })
    }
    pub fn shutdown(mut self) {
        let _ = self.send_command(ClientCommand::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
impl Drop for CompanionClient {
    fn drop(&mut self) {
        let _ = self.send_command(ClientCommand::Shutdown);
    }
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::RistrettoCpace as CpaceImpl;

    fn fp() -> Fingerprint {
        Fingerprint::parse("300c 9c96 03b9 2a4b 39ed").unwrap()
    }
    fn computer(id: Fingerprint) -> Computer {
        Computer {
            id,
            relay_host_id: Some(42),
            relay_host_aliases: vec![43, 42],
            name: "HP".into(),
            info: None,
            online: true,
            connected_at: None,
            last_seen_at: None,
            is_self: false,
            paired: false,
            lan_endpoint: None,
            tailscale_endpoint: None,
        }
    }

    #[test]
    fn directory_overlay_keeps_local_fields() {
        let mut local = LocalComputer::new(fp());
        local.lan.endpoint =
            Some(Endpoint::new("192.168.1.5", 41920).unwrap());
        local.lan.auto_learned = false;
        let other = Fingerprint::parse("aaaa bbbb cccc dddd eeee")
            .unwrap();
        let mut local_only = LocalComputer::new(other.clone());
        local_only.name = "direct-only".into();
        local_only.tailscale.endpoint =
            Some(Endpoint::new("100.64.0.2", 41920).unwrap());
        let paired: BTreeSet<Fingerprint> =
            [fp(), other.clone()].into_iter().collect();
        let merged = merge_and_overlay_directory(
            vec![computer(fp())],
            &paired,
            &[local, local_only],
        );
        assert_eq!(merged.len(), 2);
        let hp = merged.iter().find(|c| c.id == fp()).unwrap();
        assert!(hp.paired && hp.online);
        assert_eq!(
            hp.lan_endpoint.as_ref().unwrap().address,
            "192.168.1.5"
        );
        let direct = merged.iter().find(|c| c.id == other).unwrap();
        assert!(direct.paired && !direct.online);
        assert!(direct.tailscale_endpoint.is_some());
    }

    #[test]
    fn directory_cache_ttl_and_rate_limit() {
        let t0 = Instant::now();
        let mut cache = DirectoryCache::new();
        assert!(cache.should_fetch(t0, false));
        cache.note_success(vec![computer(fp())], t0);
        assert!(!cache.should_fetch(t0 + Duration::from_secs(4), false));
        assert!(cache.should_fetch(t0 + Duration::from_secs(6), false));
        assert!(cache.should_fetch(t0, true));
        // 429 stretches TTL to 60 s and keeps stale rows.
        let err = ClientError::Transport(TransportError::HttpStatus {
            status: 429,
            retry_after_secs: None,
            code: hub::RpcErrorCode::ResourceExhausted,
            message: "slow down".into(),
        });
        assert!(err.is_rate_limited());
        cache.note_failure(&err, t0 + Duration::from_secs(10));
        assert_eq!(cache.rows.len(), 1);
        assert!(!cache
            .should_fetch(t0 + Duration::from_secs(30), false));
        assert!(cache
            .should_fetch(t0 + Duration::from_secs(71), false));
    }

    #[test]
    fn candidates_and_relay_rotation() {
        let mut row = computer(fp());
        assert_eq!(relay_id_rotation(&row), vec![42, 43]);
        row.online = false;
        // No direct route: relay still attempted (stale
        // presence), aliases rotate after offline answers.
        assert!(effective_candidates(&row).available(RouteKind::Relay));
        row.lan_endpoint =
            Some(Endpoint::new("192.168.1.5", 41920).unwrap());
        let candidates = effective_candidates(&row);
        assert!(candidates.available(RouteKind::Lan));
        assert!(!candidates.available(RouteKind::Relay));
        let routes =
            available_routes(&row, &RoutePolicy::default_policy());
        assert_eq!(routes, vec![RouteKind::Lan]);
    }

    #[test]
    fn latency_ewma() {
        let mut tracker = LatencyTracker::new();
        assert_eq!(tracker.note_rtt(Duration::from_millis(100)), (100, 100));
        assert_eq!(tracker.note_rtt(Duration::from_millis(20)), (20, 80));
        assert_eq!(tracker.samples, 2);
        tracker.reset();
        assert_eq!(tracker.ewma_ms, None);
    }

    #[test]
    fn liveness_defaults_match_upstream_ping_cadence() {
        // Upstream route.rs: PING_INTERVAL 5 s,
        // PING_TIMEOUT 10 s. 15 s idle + 3 s death was
        // tight enough to false-positive on relay.
        let config = CompanionClientConfig::default();
        assert_eq!(config.idle_ping, Duration::from_secs(5));
        assert_eq!(
            config.liveness_timeout,
            Duration::from_secs(10)
        );
    }

    #[test]
    fn reconnect_classification() {
        use HostConnectionState::*;
        let park = |e: &ClientError| reconnect_decision(e);
        assert_eq!(
            park(&ClientError::NotPaired(fp())),
            ReconnectDecision::Park(NeedsPairing)
        );
        assert_eq!(
            park(&ClientError::Reject {
                route: RouteKind::Relay,
                reason: RejectReason::UnknownDevice,
            }),
            ReconnectDecision::Park(NeedsPairing)
        );
        assert_eq!(
            park(&ClientError::RelayClose {
                code: Some(4401),
                close: RelayClientClose::Unauthenticated,
            }),
            ReconnectDecision::Park(Parked)
        );
        assert_eq!(
            park(&ClientError::RelayClose {
                code: Some(4409),
                close: RelayClientClose::Offline,
            }),
            ReconnectDecision::Retry
        );
        assert_eq!(
            park(&ClientError::Timeout("x")),
            ReconnectDecision::Retry
        );
        // Unactivated / directory-401 credentials park
        // instead of hammering hub; text names the RPC
        // stage and next action (boss HP 2027-01-02).
        assert_eq!(
            park(&ClientError::NotActivated),
            ReconnectDecision::Park(Parked)
        );
        let unauthorized = ClientError::DirectoryUnauthorized(
            "hub rpc HTTP 401 (Unauthenticated): sign-in".into(),
        );
        assert_eq!(park(&unauthorized), ReconnectDecision::Park(Parked));
        assert_eq!(unauthorized.code(), "unauthenticated");
        let text = unauthorized.to_string();
        assert!(text.contains("ListAccountHosts"), "{text}");
        assert!(text.contains("重新注册"), "{text}");
        assert!(ClientError::NotActivated
            .to_string()
            .contains("未激活"));
        // Fresh machine, builtin mode, never enrolled:
        // Chinese guidance naming the next step, no raw
        // English (boss second machine 2027-01-02).
        let no_cred = ClientError::NoCredential.to_string();
        assert!(no_cred.contains("开始注册"), "{no_cred}");
        assert!(no_cred.contains("本机不受影响"), "{no_cred}");
        assert!(!no_cred.contains("credential"), "{no_cred}");
        // Representative error prefers the parking verdict.
        let err = representative_error(vec![
            (RouteKind::Lan, ClientError::Timeout("lan")),
            (
                RouteKind::Relay,
                ClientError::Reject {
                    route: RouteKind::Relay,
                    reason: RejectReason::UnknownDevice,
                },
            ),
        ]);
        assert_eq!(err.code(), "unknownDevice");
        assert!(reconnect_backoff(0, u64::MAX) < Duration::from_secs(1));
        assert!(reconnect_backoff(99, u64::MAX)
            < Duration::from_secs(60));
    }

    #[test]
    fn pairing_pure_rules() {
        assert_eq!(pair_secret_bytes(PairMode::Pin, b"012345"), b"012345");
        assert_eq!(
            pair_secret_bytes(PairMode::Link, &[9u8; 16]),
            hub::b64url_encode(&[9u8; 16]).into_bytes()
        );
        let wrong_pin = ClientError::Reject {
            route: RouteKind::Relay,
            reason: RejectReason::WrongPin,
        };
        assert!(!pair_failure_allows_next_route(
            RouteKind::Relay,
            &wrong_pin
        ));
        let mismatch = ClientError::FingerprintMismatch {
            expected: fp(),
            seen: Fingerprint::parse("aaaa bbbb cccc dddd eeee")
                .unwrap(),
        };
        assert!(pair_failure_allows_next_route(
            RouteKind::Lan,
            &mismatch
        ));
        assert!(!pair_failure_allows_next_route(
            RouteKind::Relay,
            &mismatch
        ));
        assert_eq!(
            closing_action("routeDisabled"),
            ClosingAction::SwitchRouteNow
        );
        assert_eq!(closing_action("paused"), ClosingAction::WaitForHost);
        assert_eq!(closing_action("whatever"), ClosingAction::Reconnect);
    }

    #[test]
    fn event_json_shapes() {
        let state = ClientEvent::HostState {
            host: fp(),
            state: HostConnectionState::NeedsPairing,
            message: "pair".into(),
            route: None,
            latency_ms: None,
        }
        .to_json();
        assert_eq!(state["event"], "hostState");
        assert_eq!(state["state"], "needsPin"); // Qt spelling
        assert_eq!(state["connectionState"], "needsPairing");
        let output = ClientEvent::Output {
            host: fp(),
            session: "s1".into(),
            seq: 7,
            data: b"hi".to_vec(),
        }
        .to_json();
        assert_eq!(output["data"], hub::b64_encode(b"hi"));
        let row = computer_to_json(
            &computer(fp()),
            &[RouteKind::Relay],
            Some(RouteKind::Relay),
            Some(HostConnectionState::Connected),
            Some(12),
        );
        assert_eq!(row["id"], fp().as_str());
        assert_eq!(row["availableRoutes"], json!(["relay"]));
        assert_eq!(row["activeRoute"], "relay");
        assert_eq!(row["latencyMs"], 12);
    }

    #[test]
    fn config_and_attach_resume_gating() {
        let mut config = CompanionClientConfig::default();
        assert!(config.validate().is_ok());
        config.device_name = "bad\nname".into();
        assert!(config.validate().is_err());

        let mut attach = DesiredAttach::new("s1", 100, 30);
        attach.resume_seq = Some(99);
        let with = hub::FeatureSet::from_json(Some(&json!(
            ["attach", "terminalResume"]
        )));
        let without =
            hub::FeatureSet::from_json(Some(&json!(["attach"])));
        assert_eq!(
            attach.to_request().to_json(1, &with)["resume"],
            json!(99)
        );
        assert!(attach
            .to_request()
            .to_json(1, &without)
            .get("resume")
            .is_none());
        assert_eq!(
            action_feature("startChat"),
            Some(Feature::StartChat)
        );
        assert_eq!(action_feature("futureThing"), None);
        let addrs = resolve_endpoint(
            &Endpoint::new("192.168.1.5", 41920).unwrap(),
        )
        .unwrap();
        assert_eq!(addrs[0].port(), 41920);
    }

    #[test]
    fn command_debug_redacts_secrets() {
        let pin = format!(
            "{:?}",
            ClientCommand::PairPin { host: fp(), pin: "012345".into() }
        );
        assert!(!pin.contains("012345"));
        let link = format!(
            "{:?}",
            ClientCommand::PairLink {
                uri: "runner://pair?v=1&k=secret".into()
            }
        );
        assert!(!link.contains("secret"));
    }

    // --- in-memory fake host -----------------------------------

    enum WireMsg {
        Binary(Vec<u8>),
        Ping(Vec<u8>),
        Pong(Vec<u8>),
        Close,
    }

    struct MemoryIo {
        tx: Option<Sender<WireMsg>>,
        rx: Receiver<WireMsg>,
    }
    impl ChannelIo for MemoryIo {
        fn send_binary(&mut self, data: &[u8]) -> ClientResult<()> {
            self.tx
                .as_ref()
                .ok_or(ClientError::Cancelled)?
                .send(WireMsg::Binary(data.to_vec()))
                .map_err(|_| ClientError::Cancelled)
        }
        fn recv_timeout(
            &mut self,
            timeout: Duration,
        ) -> ClientResult<Option<WsEvent>> {
            match self.rx.recv_timeout(timeout) {
                Ok(WireMsg::Binary(data)) => {
                    Ok(Some(WsEvent::Binary(data)))
                }
                Ok(WireMsg::Ping(p)) => Ok(Some(WsEvent::Ping(p))),
                Ok(WireMsg::Pong(p)) => Ok(Some(WsEvent::Pong(p))),
                Ok(WireMsg::Close) => Ok(Some(WsEvent::Close {
                    code: Some(1000),
                    reason: String::new(),
                })),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    Ok(Some(WsEvent::Close {
                        code: None,
                        reason: String::new(),
                    }))
                }
            }
        }
        fn send_ping(&mut self, payload: &[u8]) -> ClientResult<()> {
            if let Some(tx) = &self.tx {
                let _ = tx.send(WireMsg::Ping(payload.to_vec()));
            }
            Ok(())
        }
        fn close(&mut self, _code: u16, _reason: &str) {
            if let Some(tx) = &self.tx {
                let _ = tx.send(WireMsg::Close);
            }
        }
        fn shutdown(&self) {}
    }

    struct FakeHost {
        private_key: [u8; 32],
        public_key: PublicKey32,
        trusted: Mutex<Option<PublicKey32>>,
        pin: Option<String>,
        link_secret: Option<Vec<u8>>,
        received: Mutex<Vec<Value>>,
        fail_routes: BTreeSet<RouteKind>,
        dialed: Mutex<Vec<RouteKind>>,
    }
    impl FakeHost {
        fn new() -> Arc<FakeHost> {
            let keypair = generate_static_keypair().unwrap();
            Arc::new(FakeHost {
                private_key: *keypair.private,
                public_key: keypair.public,
                trusted: Mutex::new(None),
                pin: None,
                link_secret: None,
                received: Mutex::new(Vec::new()),
                fail_routes: BTreeSet::new(),
                dialed: Mutex::new(Vec::new()),
            })
        }
        fn fingerprint(&self) -> Fingerprint {
            fingerprint_of(&self.public_key)
        }
    }

    struct FakeDialer {
        host: Arc<FakeHost>,
    }
    impl RouteDialer for FakeDialer {
        fn dial(
            &self,
            route: RouteKind,
            _target: &RouteTarget,
            _timeout: Duration,
        ) -> ClientResult<Box<dyn ChannelIo>> {
            self.host.dialed.lock().unwrap().push(route);
            if self.host.fail_routes.contains(&route) {
                return Err(ClientError::Transport(
                    TransportError::Connect {
                        addr: "fake".into(),
                        message: "refused".into(),
                    },
                ));
            }
            let (client_tx, host_rx) = mpsc::channel::<WireMsg>();
            let (host_tx, client_rx) = mpsc::channel::<WireMsg>();
            let host = self.host.clone();
            std::thread::spawn(move || {
                serve_fake_host(host, host_rx, host_tx)
            });
            Ok(Box::new(MemoryIo {
                tx: Some(client_tx),
                rx: client_rx,
            }))
        }
    }

    struct FakeFetcher(Vec<Computer>);
    impl DirectoryFetcher for FakeFetcher {
        fn fetch(
            &self,
            _origin: &Origin,
        ) -> ClientResult<Vec<Computer>> {
            Ok(self.0.clone())
        }
    }

    fn host_send(
        tx: &Sender<WireMsg>,
        cipher: &mut NoiseTransport,
        value: &Value,
    ) -> bool {
        let bytes = serde_json::to_vec(value).unwrap();
        for record in hub::fragment_message(&bytes).unwrap() {
            let sealed = cipher.seal(&record).unwrap();
            let frame = hub::encode_channel_frame(
                ChannelFrameKind::Data,
                &sealed,
            )
            .unwrap();
            if tx.send(WireMsg::Binary(frame)).is_err() {
                return false;
            }
        }
        true
    }

    fn serve_fake_host(
        host: Arc<FakeHost>,
        rx: Receiver<WireMsg>,
        tx: Sender<WireMsg>,
    ) {
        let recv_frame = |rx: &Receiver<WireMsg>| {
            loop {
                match rx.recv() {
                    Ok(WireMsg::Binary(data)) => {
                        return hub::decode_channel_frame(&data)
                            .map(|(k, b)| (k, b.to_vec()))
                            .ok();
                    }
                    Ok(WireMsg::Ping(p)) => {
                        let _ = tx.send(WireMsg::Pong(p));
                    }
                    _ => return None,
                }
            }
        };
        let Some((kind, body)) = recv_frame(&rx) else {
            return;
        };
        let mut cipher = match kind {
            ChannelFrameKind::Connect => {
                let mut session =
                    NoiseSession::ik_responder(&host.private_key)
                        .unwrap();
                if session.read_message(&body).is_err() {
                    return;
                }
                let remote = session.remote_static();
                let trusted = *host.trusted.lock().unwrap();
                if trusted.is_some() && trusted != remote {
                    let frame = hub::encode_channel_frame(
                        ChannelFrameKind::Reject,
                        b"unknownDevice",
                    )
                    .unwrap();
                    let _ = tx.send(WireMsg::Binary(frame));
                    return;
                }
                let msg2 = session.write_message(&[]).unwrap();
                let frame = hub::encode_channel_frame(
                    ChannelFrameKind::Accept,
                    &msg2,
                )
                .unwrap();
                if tx.send(WireMsg::Binary(frame)).is_err() {
                    return;
                }
                session.into_transport().unwrap()
            }
            ChannelFrameKind::Pair | ChannelFrameKind::PairLink => {
                let mode = if kind == ChannelFrameKind::Pair {
                    PairMode::Pin
                } else {
                    PairMode::Link
                };
                let secret: Vec<u8> = match mode {
                    PairMode::Pin => host
                        .pin
                        .clone()
                        .unwrap_or_default()
                        .into_bytes(),
                    PairMode::Link => {
                        host.link_secret.clone().unwrap_or_default()
                    }
                };
                let sid: [u8; 16] = body[..16].try_into().unwrap();
                let ya: [u8; 32] = body[16..48].try_into().unwrap();
                let cpace = CpaceImpl::responder();
                let (party, yb) = cpace
                    .start(
                        &pair_secret_bytes(mode, &secret),
                        mode.prologue(),
                        &sid,
                    )
                    .unwrap();
                let mut session = NoiseSession::xxpsk3_responder(
                    &host.private_key,
                    mode,
                )
                .unwrap();
                if session.read_message(&body[48..]).is_err() {
                    return;
                }
                let msg2 = session.write_message(&[]).unwrap();
                let mut reply = yb.to_vec();
                reply.extend_from_slice(&msg2);
                let frame = hub::encode_channel_frame(
                    ChannelFrameKind::PairReply,
                    &reply,
                )
                .unwrap();
                if tx.send(WireMsg::Binary(frame)).is_err() {
                    return;
                }
                let Some((kind3, body3)) = recv_frame(&rx) else {
                    return;
                };
                if kind3 != ChannelFrameKind::PairFinish {
                    return;
                }
                let isk = cpace.finish(party, &ya).unwrap();
                session.set_psk_from_isk(&isk).unwrap();
                if session.read_message(&body3).is_err() {
                    let reason: &[u8] = match mode {
                        PairMode::Pin => b"wrongPin",
                        PairMode::Link => b"badHandshake",
                    };
                    let frame = hub::encode_channel_frame(
                        ChannelFrameKind::Reject,
                        reason,
                    )
                    .unwrap();
                    let _ = tx.send(WireMsg::Binary(frame));
                    return;
                }
                *host.trusted.lock().unwrap() =
                    session.remote_static();
                session.into_transport().unwrap()
            }
            _ => return,
        };
        // Companion loop.
        let mut reassembler = RecordReassembler::new();
        loop {
            let Some((kind, body)) = recv_frame(&rx) else {
                return;
            };
            if kind != ChannelFrameKind::Data {
                return;
            }
            let Ok(record) = cipher.open(&body) else {
                return;
            };
            if RecordReassembler::credit_delta(&record).is_some() {
                continue;
            }
            let Ok(Some(bytes)) = reassembler.feed(&record) else {
                continue;
            };
            let Ok(value) = serde_json::from_slice::<Value>(&bytes)
            else {
                return;
            };
            host.received.lock().unwrap().push(value.clone());
            let id = value["id"].as_u64().unwrap_or(0);
            let reply: Vec<Value> =
                match value["type"].as_str().unwrap_or("") {
                    "hello" => {
                        let features: Vec<Value> = hub::host_features()
                            .iter()
                            .map(|f| json!(f.as_str()))
                            .collect();
                        vec![json!({
                            "type": "welcome", "version": 1,
                            "name": "HP", "runnerVersion": "0.23.0",
                            "platform": "windows",
                            "features": features,
                            "lan": {"address": "192.168.1.5",
                                    "port": 41920}})]
                    }
                    "overview" => vec![hub::build_result(
                        id,
                        json!({"projects": [], "tabs": [],
                               "missions": [],
                               "sessions": {"s1": {
                                   "kind": "chat", "title": "pi",
                                   "runtime": "pi",
                                   "status": "idle",
                                   "unread": false}}}),
                    )],
                    "attach" => vec![
                        hub::build_result(id, json!({})),
                        json!({"type": "snapshot",
                               "session": value["session"],
                               "seq": 1, "cols": value["cols"],
                               "rows": value["rows"],
                               "data": hub::b64_encode(b"ready\r\n"),
                               "more": false}),
                        json!({"type": "resized",
                               "session": value["session"],
                               "seq": 2, "cols": value["cols"],
                               "rows": value["rows"],
                               "controller": {"kind": "you"}}),
                    ],
                    "input" => vec![
                        hub::build_result(id, json!({})),
                        json!({"type": "output",
                               "session": value["session"],
                               "seq": 3,
                               "data": value["data"]}),
                    ],
                    "ping" => vec![json!({"type": "pong", "id": id})],
                    "startChat" => {
                        vec![hub::build_result(id, json!({"id": "s2"}))]
                    }
                    _ => vec![hub::build_result(id, json!({}))],
                };
            for value in &reply {
                if !host_send(&tx, &mut cipher, value) {
                    return;
                }
            }
        }
    }

    fn event_sink() -> (
        Arc<dyn CompanionEventSink>,
        Receiver<ClientEvent>,
    ) {
        let (tx, rx) = mpsc::channel::<ClientEvent>();
        let sink = move |event: ClientEvent| {
            let _ = tx.send(event);
        };
        (Arc::new(sink), rx)
    }

    fn wait_event(
        rx: &Receiver<ClientEvent>,
        what: &str,
        mut pred: impl FnMut(&ClientEvent) -> bool,
    ) -> ClientEvent {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let remaining =
                deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting {what}");
            match rx.recv_timeout(remaining) {
                Ok(event) => {
                    if pred(&event) {
                        return event;
                    }
                }
                Err(_) => panic!("timed out waiting {what}"),
            }
        }
    }

    fn test_config(
        host: &Arc<FakeHost>,
        rows: Vec<Computer>,
    ) -> CompanionClientConfig {
        CompanionClientConfig {
            dialer: Some(Arc::new(FakeDialer { host: host.clone() })),
            directory_fetcher: Some(Arc::new(FakeFetcher(rows))),
            idle_ping: Duration::from_secs(60),
            ..CompanionClientConfig::default()
        }
    }

    fn paired_store(
        host: &Arc<FakeHost>,
    ) -> Arc<MemoryClientStore> {
        let client_key = generate_static_keypair().unwrap();
        *host.trusted.lock().unwrap() = Some(client_key.public);
        let store = Arc::new(MemoryClientStore::new());
        store
            .store_client_key(&StoredClientKey {
                host_fingerprint: host.fingerprint(),
                pinned_host_public_key: host.public_key,
                private_key: Zeroizing::new(*client_key.private),
                device_name: "RunnerQt".into(),
                paired_at: None,
            })
            .unwrap();
        let mut local = LocalComputer::new(host.fingerprint());
        local.lan.endpoint =
            Some(Endpoint::new("192.168.1.5", 41920).unwrap());
        store.save_local_computer(&local).unwrap();
        store
    }

    #[test]
    fn ik_connect_overview_attach_input_action_ping() {
        let host = FakeHost::new();
        let store = paired_store(&host);
        let mut row = computer(host.fingerprint());
        row.lan_endpoint = None; // overlay must supply it
        let (sink, events) = event_sink();
        let client = CompanionClient::spawn(
            test_config(&host, vec![row]),
            store,
            sink,
        )
        .unwrap();
        let nodes = wait_event(&events, "nodes", |e| {
            matches!(e, ClientEvent::Nodes { .. })
        });
        if let ClientEvent::Nodes { hosts, .. } = nodes {
            assert_eq!(hosts.len(), 1);
            assert!(hosts[0].paired);
            assert!(hosts[0].lan_endpoint.is_some());
        }
        client.connect(&host.fingerprint()).unwrap();
        let welcome = wait_event(&events, "welcome", |e| {
            matches!(e, ClientEvent::Welcome { .. })
        });
        assert!(matches!(
            welcome,
            ClientEvent::Welcome { route: RouteKind::Lan, .. }
        ));
        wait_event(&events, "overview", |e| {
            matches!(e, ClientEvent::Overview { .. })
        });
        client
            .attach(
                &host.fingerprint(),
                DesiredAttach::new("s1", 100, 30),
            )
            .unwrap();
        wait_event(&events, "snapshot", |e| {
            matches!(e, ClientEvent::Snapshot { .. })
        });
        client
            .input(&host.fingerprint(), "s1", b"ls\r".to_vec())
            .unwrap();
        let output = wait_event(&events, "output", |e| {
            matches!(e, ClientEvent::Output { .. })
        });
        assert!(matches!(
            output,
            ClientEvent::Output { ref data, .. } if data == b"ls\r"
        ));
        client
            .action(
                &host.fingerprint(),
                ActionRequest::StartChat {
                    role: None,
                    runtime: Some("pi".into()),
                    model: None,
                    effort: None,
                    speed: None,
                    project: None,
                    cwd: None,
                    cols: 100,
                    rows: 30,
                },
                None,
            )
            .unwrap();
        let result = wait_event(&events, "action result", |e| {
            matches!(e, ClientEvent::Result { tag, .. }
                     if tag == "startChat")
        });
        assert!(matches!(
            result,
            ClientEvent::Result { ref result, .. }
                if result["id"] == "s2"
        ));
        client.ping(&host.fingerprint()).unwrap();
        wait_event(&events, "latency", |e| {
            matches!(e, ClientEvent::Latency { .. })
        });
        client.disconnect(&host.fingerprint()).unwrap();
        wait_event(&events, "disconnected", |e| {
            matches!(
                e,
                ClientEvent::HostState {
                    state: HostConnectionState::Disconnected,
                    ..
                }
            )
        });
        client.shutdown();
    }

    #[test]
    fn route_race_falls_back_to_relay() {
        // Host with LAN dial failing.
        let keypair = generate_static_keypair().unwrap();
        let host_inner = Arc::new(FakeHost {
            private_key: *keypair.private,
            public_key: keypair.public,
            trusted: Mutex::new(None),
            pin: None,
            link_secret: None,
            received: Mutex::new(Vec::new()),
            fail_routes: [RouteKind::Lan].into_iter().collect(),
            dialed: Mutex::new(Vec::new()),
        });
        let host = host_inner;
        let store = paired_store(&host);
        let row = computer(host.fingerprint());
        let (sink, events) = event_sink();
        let client = CompanionClient::spawn(
            test_config(&host, vec![row]),
            store,
            sink,
        )
        .unwrap();
        wait_event(&events, "nodes", |e| {
            matches!(e, ClientEvent::Nodes { .. })
        });
        client.connect(&host.fingerprint()).unwrap();
        let welcome = wait_event(&events, "welcome", |e| {
            matches!(e, ClientEvent::Welcome { .. })
        });
        assert!(matches!(
            welcome,
            ClientEvent::Welcome { route: RouteKind::Relay, .. }
        ));
        let dialed = host.dialed.lock().unwrap().clone();
        assert!(dialed.contains(&RouteKind::Lan));
        assert!(dialed.contains(&RouteKind::Relay));
        client.shutdown();
    }

    #[test]
    fn pin_pairing_wrong_then_right_then_ik() {
        let keypair = generate_static_keypair().unwrap();
        let host = Arc::new(FakeHost {
            private_key: *keypair.private,
            public_key: keypair.public,
            trusted: Mutex::new(None),
            pin: Some("012345".into()),
            link_secret: None,
            received: Mutex::new(Vec::new()),
            fail_routes: BTreeSet::new(),
            dialed: Mutex::new(Vec::new()),
        });
        let credential = format!("rhc_{}", "a".repeat(43));
        let store = Arc::new(
            MemoryClientStore::new().with_credential(credential),
        );
        let row = computer(host.fingerprint());
        let (sink, events) = event_sink();
        let client = CompanionClient::spawn(
            test_config(&host, vec![row]),
            store.clone(),
            sink,
        )
        .unwrap();
        wait_event(&events, "nodes", |e| {
            matches!(e, ClientEvent::Nodes { .. })
        });
        client.pair_pin(&host.fingerprint(), "999999").unwrap();
        let err = wait_event(&events, "wrong pin error", |e| {
            matches!(e, ClientEvent::Error { tag, .. } if tag == "pair")
        });
        assert!(matches!(
            err,
            ClientEvent::Error { ref code, .. } if code == "wrongPin"
        ));
        assert!(store
            .client_key(&host.fingerprint())
            .unwrap()
            .is_none());
        client.pair_pin(&host.fingerprint(), "012345").unwrap();
        wait_event(&events, "paired", |e| {
            matches!(e, ClientEvent::Paired { .. })
        });
        let stored = store
            .client_key(&host.fingerprint())
            .unwrap()
            .expect("key persisted after first data");
        assert_eq!(stored.pinned_host_public_key, host.public_key);
        // PIN pairing is relay-only.
        assert!(host
            .dialed
            .lock()
            .unwrap()
            .iter()
            .all(|r| *r == RouteKind::Relay));
        client.disconnect(&host.fingerprint()).unwrap();
        wait_event(&events, "disconnected", |e| {
            matches!(
                e,
                ClientEvent::HostState {
                    state: HostConnectionState::Disconnected,
                    ..
                }
            )
        });
        client.connect(&host.fingerprint()).unwrap();
        wait_event(&events, "ik welcome", |e| {
            matches!(e, ClientEvent::Welcome { .. })
        });
        client.shutdown();
    }

    #[test]
    fn link_pairing_over_direct() {
        let keypair = generate_static_keypair().unwrap();
        let secret = vec![9u8; 16];
        let host = Arc::new(FakeHost {
            private_key: *keypair.private,
            public_key: keypair.public,
            trusted: Mutex::new(None),
            pin: None,
            link_secret: Some(secret.clone()),
            received: Mutex::new(Vec::new()),
            fail_routes: BTreeSet::new(),
            dialed: Mutex::new(Vec::new()),
        });
        let store = Arc::new(MemoryClientStore::new());
        let (sink, events) = event_sink();
        let client = CompanionClient::spawn(
            test_config(&host, vec![]),
            store.clone(),
            sink,
        )
        .unwrap();
        let uri = hub::build_pairing_link(&hub::PairingLink {
            fingerprint: host.fingerprint(),
            secret,
            name: Some("HP".into()),
            lan: Some("192.168.1.5".into()),
            tailscale: None,
            port: None,
            relay_host_id: None,
            origin: None,
        });
        client.pair_link(uri).unwrap();
        let paired = wait_event(&events, "paired", |e| {
            matches!(e, ClientEvent::Paired { .. })
        });
        assert!(matches!(
            paired,
            ClientEvent::Paired { route: RouteKind::Lan, .. }
        ));
        assert!(store
            .client_key(&host.fingerprint())
            .unwrap()
            .is_some());
        client.shutdown();
    }
}
