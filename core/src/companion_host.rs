//! P1 companion host driver (02 §5–§8, roadmap P1a/P1b):
//! the server side of the Noise channel + companion v1
//! protocol for runner-qt's own daemon.
//!
//! What lives here:
//! * direct-route accept loop ([`serve_direct_listener`] /
//!   [`spawn_direct_listener`]) over `transport::accept_direct`,
//!   with the per-IP open/handshake caps of 02 §5.2;
//! * relay-host channel multiplexing ([`serve_relay_host`]):
//!   control `hello`/`welcome`, `channelOpen`/`channelClosed`
//!   dispatch onto per-channel threads, outbound frame
//!   funneling back onto the one `/relay/host` socket,
//!   presence ping/pong/probe timing (02 §4.1);
//! * per-channel handshake: Noise IK responder for paired
//!   devices (02 §6.3) and CPace + Noise XXpsk3 pairing in
//!   both PIN (relay-only) and link (any route) modes
//!   (02 §6.2), using `crypto.rs` as-is — modes are chosen
//!   by the opener frame kind and never cross-tried;
//! * records layer: fragmentation, credit flow control and
//!   output pacing (02 §6.4) over `hub.rs` accounting;
//! * companion v1 session: `hello`/`welcome` gate, then
//!   `overview`, `attach`/`input`/`viewport`/`takeControl`/
//!   `detach`, `ping`, and the action subset this daemon can
//!   honestly serve (see [`advertised_features`]), mapped to
//!   `daemon::Registry` rq commands/events through the
//!   [`HostBackend`]/[`HostChannel`] trait boundary.
//!
//! Threading model: blocking I/O, one thread per channel
//! (the transport layer's model). A channel thread polls its
//! socket with a short timeout and, between polls, drains
//! backend push events, flushes credit-blocked output, and
//! checks closing/revocation/controller changes. There is
//! no async runtime.
//!
//! Honest subset / known gaps (do not advertise past this):
//! * No mission/crew/role/project/feed/usage/folders
//!   handlers; those request types answer `unknownRequest`.
//!   `catalog` is served (registry presets as runtimes;
//!   roles/accounts/crews/projects empty).
//!   `fork` likewise (the registry has no fork semantics).
//! * No linger/`terminalResume`: an attach `resume` field is
//!   ignored and always answered with a full snapshot and
//!   `result {}`, never `{"resumed":true}`.
//! * Snapshot data is the registry's VT ring replay,
//!   truncated to the last [`HostConfig::snapshot_max_bytes`]
//!   (cut at a newline when possible) and chunked at 32 KiB;
//!   alt-screen sessions may replay imperfectly (roadmap
//!   §3.2 snapshot-quality item, unresolved here).
//! * `startChat` model/effort/speed/project fields are
//!   accepted and dropped — the registry preset model has
//!   nowhere to put them yet. `startShell` starts the
//!   default shell preset only (companion has no
//!   shell/command/args fields, 02 §8.5).
//! * Controller arbitration is among companion channels of
//!   this driver only. The local GUI (desktop controller in
//!   upstream terms) is invisible here until the runtime
//!   adapter reports it; a companion `take` therefore does
//!   not fight the GUI yet.
//! * Pairing failure reject reason is `wrongPin` for both
//!   PIN and link modes (02 §6.1 lists no link-specific
//!   reason; unverified against upstream server code).
//! * Enrollment itself (Start/Poll, credential storage,
//!   reconnect policy) is the runtime's job; this module
//!   starts from an already-connected relay socket
//!   (`transport::connect_relay_host`) and an identity key
//!   the runtime loaded from its secret store.
//!
//! Runtime adapter contract ([`HostChannel`]): commands are
//! rq JSON (`createChat`, `openSession`, …) and must return
//! the rq events correlated with that command synchronously
//! (buffering unrelated pushes for `poll_events`). For
//! `daemon_runtime::Runtime` that means: register one
//! external client per channel
//! (`register_external_client`), call
//! `handle_command(Some(id), cmd)` / `handle_input`, decode
//! the queued EVENT frames ([`decode_runtime_event_frame`]),
//! and collect until the command's `result`/`error`/
//! `snapshot` arrives (with an adapter-chosen timeout).
//! `overview` is `Runtime::overview_value`. On channel
//! close the adapter must `remove_external_client` so
//! registry attach counts are released. Note the runtime
//! drops `markViewed`/`closeSession` from clients that
//! did not attach the session; companion `markViewed`
//! legitimately targets unattached sessions (notification
//! tap), so the adapter must handle that case itself
//! rather than waiting for a correlated event that will
//! never come.

use crate::crypto::{
    fingerprint_of, NoiseReadError, NoiseSession, NoiseTransport, RistrettoCpace,
};
use crate::hub::{
    b64_decode, b64_encode, build_control_close_channel, build_control_hello,
    build_error, build_result, build_unsupported_version_error, clamp_cols,
    clamp_rows, decode_channel_frame, encode_channel_frame, encode_credit_record,
    fragment_message, is_tailscale_addr, known_action_types, parse_control_frame,
    valid_device_name, AttachControl, ChannelFrameKind, ClientKind,
    CompanionErrorCode, CompanionGateMachine, ControlFrame, CreditWindow,
    Endpoint, Feature, FeatureSet, GateOutcome, HostInfo, NoiseHandshake,
    PairHostGuard, PairMode, PublicKey32, RecordReassembler, RejectReason,
    RequestVerdict, RouteKind, TransportCipher, Welcome,
    HANDSHAKE_TIMEOUT_SECS, MAX_CHANNELS_PER_POOL, MAX_COMPANION_MESSAGE_BYTES,
    PRESENCE_CONNECTING_TIMEOUT_SECS, PRESENCE_IDLE_PING_SECS,
    PRESENCE_PONG_TIMEOUT_SECS, PRESENCE_PROBE_TIMEOUT_SECS,
};
use crate::transport::{
    accept_direct, bind_direct, RelayHostEvent, TransportError, WsConnection,
    WsEvent,
};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Terminal snapshot/output chunk size (02 §8.4: snapshot
/// data fragments are at most 32 KiB).
pub const TERMINAL_CHUNK_BYTES: usize = 32 * 1024;
/// Per-IP direct-route caps (02 §5.2).
pub const DIRECT_MAX_OPEN_PER_IP: usize = 8;
pub const DIRECT_MAX_HANDSHAKING_PER_IP: usize = 2;
/// Records pacing window (02 §6.4).
pub const PACING_WINDOW_BYTES: usize = 128 * 1024;
pub const PACING_WINDOW: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------
// Configuration and peer identity
// ---------------------------------------------------------------------

/// Host driver configuration. The identity private key is
/// the own daemon's own X25519 static key (never the
/// official runnerd identity); the runtime loads it from
/// its secret store and hands it over per process start.
pub struct HostConfig {
    pub identity_private: [u8; 32],
    /// Display name in companion `welcome` (account host
    /// name when enrolled, else hostname; runtime decides).
    pub host_name: String,
    pub runner_version: String,
    /// `windows` | `macos` | `linux` (welcome `platform`).
    pub platform: String,
    /// Direct endpoints advertised in `welcome` for client
    /// learning (02 §5.2); `None` when that route is off.
    pub lan_endpoint: Option<Endpoint>,
    pub tailscale_endpoint: Option<Endpoint>,
    /// `host` field stamped on rq commands to the backend
    /// (the registry's host name; `local` by default).
    pub rq_host: String,
    /// Handshake + companion hello total budget (02 §6.1).
    pub handshake_timeout: Duration,
    /// Idle interval before a WebSocket ping is sent on a
    /// direct channel / the relay socket (02 §4.1, §5.2).
    pub idle_ping: Duration,
    /// No frame within this long after a ping = dead.
    pub pong_timeout: Duration,
    /// Relay probe answer budget (02 §4.1).
    pub probe_timeout: Duration,
    /// Relay welcome budget after connect (02 §4.1).
    pub welcome_timeout: Duration,
    /// Channel-thread poll cadence (backend pushes,
    /// controller changes, closing/revocation checks).
    pub tick: Duration,
    pub max_channels_per_pool: usize,
    /// Snapshot replay cap; see module docs.
    pub snapshot_max_bytes: usize,
    /// Outbound queued-record cap per channel; a client
    /// that lets the queue grow past this is disconnected
    /// rather than buffering unbounded terminal output.
    pub outbound_queue_max_bytes: usize,
    pub pacing_window_bytes: usize,
    pub pacing_window: Duration,
}

impl HostConfig {
    pub fn new(identity_private: [u8; 32], host_name: impl Into<String>) -> Self {
        HostConfig {
            identity_private,
            host_name: host_name.into(),
            runner_version: env!("CARGO_PKG_VERSION").to_string(),
            platform: if cfg!(target_os = "windows") {
                "windows".to_string()
            } else if cfg!(target_os = "macos") {
                "macos".to_string()
            } else {
                "linux".to_string()
            },
            lan_endpoint: None,
            tailscale_endpoint: None,
            rq_host: "local".to_string(),
            handshake_timeout: Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
            idle_ping: Duration::from_secs(PRESENCE_IDLE_PING_SECS),
            pong_timeout: Duration::from_secs(PRESENCE_PONG_TIMEOUT_SECS),
            probe_timeout: Duration::from_secs(PRESENCE_PROBE_TIMEOUT_SECS),
            welcome_timeout: Duration::from_secs(
                PRESENCE_CONNECTING_TIMEOUT_SECS,
            ),
            tick: Duration::from_millis(50),
            max_channels_per_pool: MAX_CHANNELS_PER_POOL,
            snapshot_max_bytes: 256 * 1024,
            outbound_queue_max_bytes: 4 * 1024 * 1024,
            pacing_window_bytes: PACING_WINDOW_BYTES,
            pacing_window: PACING_WINDOW,
        }
    }

    pub fn identity_public(&self) -> PublicKey32 {
        crate::crypto::public_from_private(&self.identity_private)
    }
}

impl fmt::Debug for HostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostConfig")
            .field("identity_private", &"<redacted>")
            .field("host_name", &self.host_name)
            .field("runner_version", &self.runner_version)
            .field("platform", &self.platform)
            .finish_non_exhaustive()
    }
}

/// Who is on the other end of an established channel, as
/// known after handshake + hello. Handed to
/// [`HostBackend::open_channel`].
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub route: RouteKind,
    pub public_key: PublicKey32,
    pub fingerprint: crate::hub::Fingerprint,
    /// Device name from the pairing payload; `None` on IK
    /// reconnect (the trust store has the recorded name).
    pub device_name: Option<String>,
    /// True when this channel paired just now (XXpsk3),
    /// false on IK reconnect.
    pub freshly_paired: bool,
    pub client_kind: ClientKind,
    pub client_build: String,
}

/// Features this driver actually implements. The welcome
/// advertisement is exactly this list — keep handler and
/// advertisement in lockstep (roadmap §3.4).
pub fn advertised_features() -> Vec<Feature> {
    use Feature::*;
    vec![
        Overview, Attach, Input, Viewport, TakeControl, Detach, Ping,
        Catalog, StartChat, StartShell, Stop, MarkViewed, Resume, Restart,
        Close, Rename, Archive,
    ]
}

pub fn welcome_value(config: &HostConfig) -> Value {
    Welcome {
        version: crate::hub::COMPANION_VERSION,
        name: config.host_name.clone(),
        runner_version: config.runner_version.clone(),
        platform: config.platform.clone(),
        features: FeatureSet(advertised_features().into_iter().collect()),
        lan: config.lan_endpoint.clone(),
        tailscale: config.tailscale_endpoint.clone(),
    }
    .to_json()
}

// ---------------------------------------------------------------------
// Backend and trust boundaries
// ---------------------------------------------------------------------

/// A companion-visible backend failure: `code` goes on the
/// wire verbatim in the `error` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError {
    pub code: CompanionErrorCode,
    pub message: String,
}

impl BackendError {
    pub fn failed(message: impl Into<String>) -> Self {
        BackendError { code: CompanionErrorCode::Failed, message: message.into() }
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        BackendError {
            code: CompanionErrorCode::NotFound,
            message: message.into(),
        }
    }
    pub fn bad_request(message: impl Into<String>) -> Self {
        BackendError {
            code: CompanionErrorCode::BadRequest,
            message: message.into(),
        }
    }
}
impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}
impl std::error::Error for BackendError {}
impl From<String> for BackendError {
    fn from(message: String) -> Self {
        BackendError::failed(message)
    }
}
impl From<&str> for BackendError {
    fn from(message: &str) -> Self {
        BackendError::failed(message)
    }
}

/// One companion channel's view of the session registry.
/// See the module docs for the runtime adapter contract.
///
/// Event shapes are the rq event JSON the registry/runtime
/// already emit (`{"event":"overview"|"status"|"output"|
/// "snapshot"|"resized"|"closed"|"result"|"error", …}`);
/// this driver translates them to companion pushes.
pub trait HostChannel: Send {
    /// Companion overview object (registry `overview()`
    /// shape: projects/sessions/tabs/missions).
    fn overview(&mut self) -> Result<Value, BackendError>;
    /// Companion `catalog` result (official Catalog
    /// shape). Default refuses so a backend that cannot
    /// answer honestly never advertises empty runtimes;
    /// the runtime adapter overrides it.
    fn catalog(&mut self) -> Result<Value, BackendError> {
        Err(BackendError {
            code: CompanionErrorCode::UnknownRequest,
            message: "host does not support catalog".into(),
        })
    }
    /// Run one rq command and return the rq events
    /// correlated with it, in emission order. Unrelated
    /// pushes must be buffered for [`Self::poll_events`],
    /// not returned here (a stray `result` would be
    /// mistaken for this command's reply).
    fn command(&mut self, cmd: &Value) -> Result<Vec<Value>, BackendError>;
    /// Raw terminal input bytes for an attached session.
    /// Fire-and-forget, matching the registry rule that
    /// input to a stopped session drops silently.
    fn input(&mut self, session: &str, data: &[u8]) -> Result<(), BackendError>;
    /// Drain asynchronous rq push events (output, status,
    /// overview, closed, async errors). Non-blocking.
    fn poll_events(&mut self) -> Vec<Value>;
    /// Channel is going away: detach everything this
    /// channel attached. Sessions keep running.
    fn close(&mut self) {}
}

/// Factory the driver calls once per established channel
/// (after handshake + hello, so unauthenticated peers
/// never reach the backend).
pub trait HostBackend: Send + Sync {
    fn open_channel(
        &self,
        peer: &PeerInfo,
    ) -> Result<Box<dyn HostChannel>, BackendError>;
}

/// What a pairing attempt is allowed to try: the shared
/// secret plus a generation stamp. If the generation
/// changes mid-handshake (PIN rotated, window closed),
/// the attempt is invalidated before trust is recorded
/// (02 §6.2).
pub struct PairingAdmission {
    /// PIN as ASCII digits, or the link secret string as
    /// it appears in the pairing URI — these exact bytes
    /// are the CPace PRS.
    pub secret: zeroize::Zeroizing<String>,
    pub generation: u64,
}
impl fmt::Debug for PairingAdmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingAdmission")
            .field("secret", &"<redacted>")
            .field("generation", &self.generation)
            .finish()
    }
}

/// Trust table + pairing-secret boundary. The runtime
/// owns persistence (02 §7 shapes, own namespace); this
/// driver only asks questions and reports outcomes.
/// Implementations must persist a pairing inside
/// `record_pairing` before returning `Ok` — the channel
/// enters transport immediately after (02 §6.2: 先落盘后放行).
pub trait TrustStore: Send + Sync {
    /// Confirmed trust only: a paired-but-unconfirmed
    /// device must answer false (02 §6.3).
    fn is_trusted(&self, public: &PublicKey32) -> bool;
    /// Gate a pairing opener before any CPace work:
    /// `Err(reason)` is sent as the channel reject.
    /// PIN mode must refuse non-relay routes with
    /// `BadHandshake` (the driver also enforces this),
    /// a locked PIN with `PinLocked`, an unset PIN with
    /// `NoPin`; link mode refuses a closed/expired window
    /// with `BadHandshake`.
    fn pairing_admission(
        &self,
        mode: PairMode,
        route: RouteKind,
        now_secs: u64,
    ) -> Result<PairingAdmission, RejectReason>;
    fn pairing_generation(&self, _mode: PairMode) -> u64 {
        0
    }
    fn record_pairing(
        &self,
        public: &PublicKey32,
        name: &str,
    ) -> Result<(), String>;
    /// One wrong-secret attempt; returns the reject reason
    /// to send (`wrongPin`, or `pinLocked` when this
    /// failure trips the PIN lock). Link failures burn
    /// the window at the cap without touching PIN state.
    fn note_pair_failure(&self, mode: PairMode) -> RejectReason;
    /// Successful pairing: clears PIN failures, or
    /// consumes the link window (single use).
    fn note_pair_success(&self, mode: PairMode);
    /// Hello received from a trusted device (kind/build
    /// are display metadata only, 02 §8.1).
    fn note_seen(&self, _public: &PublicKey32, _kind: ClientKind, _build: &str) {}
}

/// In-memory [`TrustStore`] built on `hub::PairHostGuard`.
/// For tests and loopback development only: nothing is
/// persisted, so a restart forgets every pairing and the
/// PIN lock count. The runtime must provide a persistent
/// store before this carries real devices.
pub struct MemoryTrustStore {
    inner: Mutex<MemoryTrustInner>,
}

struct MemoryTrustInner {
    devices: HashMap<[u8; 32], String>,
    pin: Option<String>,
    link_secret: Option<String>,
    guard: PairHostGuard,
    generations: [u64; 2],
}

impl MemoryTrustStore {
    pub fn new() -> Self {
        MemoryTrustStore {
            inner: Mutex::new(MemoryTrustInner {
                devices: HashMap::new(),
                pin: None,
                link_secret: None,
                guard: PairHostGuard::default(),
                generations: [0, 0],
            }),
        }
    }
    pub fn set_pin(&self, pin: Option<String>) {
        let mut inner = self.inner.lock().unwrap();
        inner.pin = pin;
        inner.generations[0] += 1;
    }
    pub fn unlock_pin(&self) {
        self.inner.lock().unwrap().guard.unlock_pin();
    }
    /// Open the link pairing window with a caller-generated
    /// secret (16 random bytes, base64url in the URI).
    pub fn open_pairing_window(&self, secret: String, now_secs: u64) {
        let mut inner = self.inner.lock().unwrap();
        inner.link_secret = Some(secret);
        inner.guard.open_window(now_secs);
        inner.generations[1] += 1;
    }
    pub fn close_pairing_window(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.link_secret = None;
        inner.guard.window_expires_at = None;
        inner.generations[1] += 1;
    }
    pub fn revoke(&self, public: &PublicKey32) {
        self.inner.lock().unwrap().devices.remove(&public.0);
    }
    pub fn trust(&self, public: PublicKey32, name: impl Into<String>) {
        self.inner.lock().unwrap().devices.insert(public.0, name.into());
    }
    pub fn device_name(&self, public: &PublicKey32) -> Option<String> {
        self.inner.lock().unwrap().devices.get(&public.0).cloned()
    }
}

impl Default for MemoryTrustStore {
    fn default() -> Self {
        Self::new()
    }
}

fn mode_index(mode: PairMode) -> usize {
    match mode {
        PairMode::Pin => 0,
        PairMode::Link => 1,
    }
}

impl TrustStore for MemoryTrustStore {
    fn is_trusted(&self, public: &PublicKey32) -> bool {
        self.inner.lock().unwrap().devices.contains_key(&public.0)
    }
    fn pairing_admission(
        &self,
        mode: PairMode,
        route: RouteKind,
        now_secs: u64,
    ) -> Result<PairingAdmission, RejectReason> {
        let inner = self.inner.lock().unwrap();
        inner.guard.admit_opener(mode, route, inner.pin.is_some(), now_secs)?;
        let secret = match mode {
            PairMode::Pin => inner.pin.clone().ok_or(RejectReason::NoPin)?,
            PairMode::Link => inner
                .link_secret
                .clone()
                .ok_or(RejectReason::BadHandshake)?,
        };
        Ok(PairingAdmission {
            secret: zeroize::Zeroizing::new(secret),
            generation: inner.generations[mode_index(mode)],
        })
    }
    fn pairing_generation(&self, mode: PairMode) -> u64 {
        self.inner.lock().unwrap().generations[mode_index(mode)]
    }
    fn record_pairing(&self, public: &PublicKey32, name: &str) -> Result<(), String> {
        self.inner
            .lock()
            .unwrap()
            .devices
            .insert(public.0, name.to_string());
        Ok(())
    }
    fn note_pair_failure(&self, mode: PairMode) -> RejectReason {
        let mut inner = self.inner.lock().unwrap();
        match mode {
            PairMode::Pin => inner.guard.note_pin_failure(),
            PairMode::Link => {
                if inner.guard.note_link_failure() {
                    inner.link_secret = None;
                }
                RejectReason::WrongPin
            }
        }
    }
    fn note_pair_success(&self, mode: PairMode) {
        let mut inner = self.inner.lock().unwrap();
        match mode {
            PairMode::Pin => inner.guard.note_pin_success(),
            PairMode::Link => {
                inner.guard.note_link_success();
                inner.link_secret = None;
            }
        }
    }
}

// ---------------------------------------------------------------------
// Channel I/O abstraction
// ---------------------------------------------------------------------

#[derive(Debug)]
pub enum HostError {
    Transport(TransportError),
    Protocol(String),
    Io(io::Error),
}
impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostError::Transport(e) => write!(f, "{e}"),
            HostError::Protocol(m) => write!(f, "protocol: {m}"),
            HostError::Io(e) => write!(f, "io: {e}"),
        }
    }
}
impl std::error::Error for HostError {}
impl From<TransportError> for HostError {
    fn from(e: TransportError) -> Self {
        HostError::Transport(e)
    }
}
impl From<io::Error> for HostError {
    fn from(e: io::Error) -> Self {
        HostError::Io(e)
    }
}

/// One inbound unit from a channel socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoEvent {
    /// One channel frame (kind byte + body, 02 §6.1).
    Frame(Vec<u8>),
    /// Ping/pong or other liveness traffic, no frame.
    Activity,
    Timeout,
    Closed,
}

/// A single companion channel's frame pipe: a direct
/// WebSocket, one relay-multiplexed channel, or a test
/// fake. Frames are whole channel frames; WebSocket
/// framing is below this trait.
pub trait ChannelIo: Send {
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), HostError>;
    fn recv_timeout(&mut self, timeout: Duration) -> Result<IoEvent, HostError>;
    fn send_ping(&mut self) -> Result<(), HostError> {
        Ok(())
    }
    fn close(&mut self) {}
}

impl ChannelIo for WsConnection {
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), HostError> {
        self.send_binary(frame)?;
        Ok(())
    }
    fn recv_timeout(&mut self, timeout: Duration) -> Result<IoEvent, HostError> {
        match self.recv_timeout(timeout)? {
            None => Ok(IoEvent::Timeout),
            Some(WsEvent::Binary(data)) => Ok(IoEvent::Frame(data)),
            Some(WsEvent::Ping(_)) | Some(WsEvent::Pong(_)) => {
                Ok(IoEvent::Activity)
            }
            Some(WsEvent::Close { .. }) => Ok(IoEvent::Closed),
            Some(WsEvent::Text(_)) => Err(HostError::Protocol(
                "text frame on direct channel".into(),
            )),
        }
    }
    fn send_ping(&mut self) -> Result<(), HostError> {
        self.send_ping(&[])?;
        Ok(())
    }
    fn close(&mut self) {
        let _ = self.close(1000, "");
        let _ = self.flush();
    }
}

/// How a channel session ended. Returned by
/// [`HostDriver::serve_channel`] for logging/accounting;
/// every variant is a normal outcome, not a panic path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEnd {
    ClosedByPeer,
    Rejected(RejectReason),
    HandshakeTimeout,
    UnsupportedVersion,
    /// `closing` push sent at the runtime's request.
    ClosingSent,
    /// Trust revoked mid-channel.
    Revoked,
    Stopped,
    Backend(String),
    Protocol(String),
}

// ---------------------------------------------------------------------
// Driver: shared state across channels
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosingReason {
    Paused,
    RouteDisabled,
}
impl ClosingReason {
    fn as_str(&self) -> &'static str {
        match self {
            ClosingReason::Paused => "paused",
            ClosingReason::RouteDisabled => "routeDisabled",
        }
    }
}

#[derive(Clone)]
struct ControllerEntry {
    owner: u64,
    owner_name: String,
    cols: u64,
    rows: u64,
    generation: u64,
}

/// Single size-controller per session across this driver's
/// companion channels (02 §8.4). Generation bumps let
/// other attached channels notice and push `resized`.
#[derive(Default)]
struct ControllerTable {
    map: HashMap<String, ControllerEntry>,
    next_generation: u64,
}

impl ControllerTable {
    /// Claim control. `force` is attach `take` /
    /// `takeControl`; without it the claim only succeeds
    /// when free or already ours (attach `ifFree`).
    /// Returns the entry after the attempt.
    fn claim(
        &mut self,
        session: &str,
        owner: u64,
        owner_name: &str,
        cols: u64,
        rows: u64,
        force: bool,
    ) -> ControllerEntry {
        let current = self.map.get(session);
        let may_claim = force
            || current.map_or(true, |entry| entry.owner == owner);
        if may_claim {
            self.next_generation += 1;
            let entry = ControllerEntry {
                owner,
                owner_name: owner_name.to_string(),
                cols,
                rows,
                generation: self.next_generation,
            };
            self.map.insert(session.to_string(), entry.clone());
            entry
        } else {
            current.expect("occupied").clone()
        }
    }
    fn update_size(
        &mut self,
        session: &str,
        owner: u64,
        cols: u64,
        rows: u64,
    ) -> Option<ControllerEntry> {
        let entry = self.map.get_mut(session)?;
        if entry.owner != owner {
            return Some(entry.clone());
        }
        if entry.cols != cols || entry.rows != rows {
            entry.cols = cols;
            entry.rows = rows;
            self.next_generation += 1;
            entry.generation = self.next_generation;
        }
        Some(entry.clone())
    }
    fn get(&self, session: &str) -> Option<ControllerEntry> {
        self.map.get(session).cloned()
    }
    fn release(&mut self, session: &str, owner: u64) {
        if self.map.get(session).map_or(false, |e| e.owner == owner) {
            self.map.remove(session);
        }
    }
    fn release_all(&mut self, owner: u64) {
        self.map.retain(|_, entry| entry.owner != owner);
    }
}

struct PoolGuard {
    counter: Arc<AtomicUsize>,
}
impl Drop for PoolGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The host driver: config + backend + trust + cross-
/// channel state. Share one `Arc<HostDriver>` between the
/// direct accept loop and the relay loop.
pub struct HostDriver {
    config: HostConfig,
    backend: Arc<dyn HostBackend>,
    trust: Arc<dyn TrustStore>,
    stop: Arc<AtomicBool>,
    controllers: Mutex<ControllerTable>,
    direct_active: Arc<AtomicUsize>,
    relay_active: Arc<AtomicUsize>,
    next_channel_id: AtomicU64,
    /// 0 = none, else ClosingReason discriminant + 1,
    /// per route class (direct routes share one flag).
    closing_direct: AtomicUsize,
    closing_relay: AtomicUsize,
    probe_requested: AtomicBool,
}

impl HostDriver {
    pub fn new(
        config: HostConfig,
        backend: Arc<dyn HostBackend>,
        trust: Arc<dyn TrustStore>,
        stop: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(HostDriver {
            config,
            backend,
            trust,
            stop,
            controllers: Mutex::new(ControllerTable::default()),
            direct_active: Arc::new(AtomicUsize::new(0)),
            relay_active: Arc::new(AtomicUsize::new(0)),
            next_channel_id: AtomicU64::new(1),
            closing_direct: AtomicUsize::new(0),
            closing_relay: AtomicUsize::new(0),
            probe_requested: AtomicBool::new(false),
        })
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }
    pub fn trust(&self) -> &Arc<dyn TrustStore> {
        &self.trust
    }
    pub fn active_channels(&self, route: RouteKind) -> usize {
        match route {
            RouteKind::Relay => self.relay_active.load(Ordering::SeqCst),
            _ => self.direct_active.load(Ordering::SeqCst),
        }
    }
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
    /// Ask the relay loop to probe presence now (network
    /// change / wake, 02 §4.1). No-op without a relay loop.
    pub fn request_probe(&self) {
        self.probe_requested.store(true, Ordering::SeqCst);
    }
    /// Send `closing{reason}` to channels on `route`
    /// (`None` = all routes) and close them (02 §5.2).
    /// Latching: channels opened afterwards on a closing
    /// route are closed the same way until
    /// [`Self::clear_closing`].
    pub fn request_close(&self, route: Option<RouteKind>, reason: ClosingReason) {
        let value = match reason {
            ClosingReason::Paused => 1,
            ClosingReason::RouteDisabled => 2,
        };
        match route {
            Some(RouteKind::Relay) => {
                self.closing_relay.store(value, Ordering::SeqCst)
            }
            Some(_) => self.closing_direct.store(value, Ordering::SeqCst),
            None => {
                self.closing_relay.store(value, Ordering::SeqCst);
                self.closing_direct.store(value, Ordering::SeqCst);
            }
        }
    }
    pub fn clear_closing(&self, route: Option<RouteKind>) {
        match route {
            Some(RouteKind::Relay) => {
                self.closing_relay.store(0, Ordering::SeqCst)
            }
            Some(_) => self.closing_direct.store(0, Ordering::SeqCst),
            None => {
                self.closing_relay.store(0, Ordering::SeqCst);
                self.closing_direct.store(0, Ordering::SeqCst);
            }
        }
    }
    fn closing_for(&self, route: RouteKind) -> Option<ClosingReason> {
        let value = match route {
            RouteKind::Relay => self.closing_relay.load(Ordering::SeqCst),
            _ => self.closing_direct.load(Ordering::SeqCst),
        };
        match value {
            1 => Some(ClosingReason::Paused),
            2 => Some(ClosingReason::RouteDisabled),
            _ => None,
        }
    }

    fn acquire_pool(&self, route: RouteKind) -> Option<PoolGuard> {
        let counter = match route {
            RouteKind::Relay => self.relay_active.clone(),
            _ => self.direct_active.clone(),
        };
        loop {
            let current = counter.load(Ordering::SeqCst);
            if current >= self.config.max_channels_per_pool {
                return None;
            }
            if counter
                .compare_exchange(
                    current,
                    current + 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                return Some(PoolGuard { counter });
            }
        }
    }

    /// Serve one channel end to end on the calling thread:
    /// pool admission, handshake, hello gate, then the
    /// companion session until either side closes.
    pub fn serve_channel(
        self: &Arc<Self>,
        mut io: Box<dyn ChannelIo>,
        route: RouteKind,
    ) -> SessionEnd {
        let channel_id = self.next_channel_id.fetch_add(1, Ordering::SeqCst);
        let Some(_pool) = self.acquire_pool(route) else {
            return reject(&mut io, RejectReason::Busy);
        };
        let deadline = Instant::now() + self.config.handshake_timeout;
        let established = match self.handshake(&mut io, route, deadline) {
            Ok(established) => established,
            Err(end) => {
                io.close();
                return end;
            }
        };
        let Established {
            mut cipher,
            public_key,
            device_name,
            freshly_paired,
        } = established;
        // Companion hello gate, still inside the handshake
        // deadline (02 §6.1: handshake includes hello).
        let mut sender = RecordSender::new(&self.config);
        let mut reassembler = RecordReassembler::new();
        let hello = match self.read_hello(
            &mut io,
            &mut cipher,
            &mut sender,
            &mut reassembler,
            deadline,
        ) {
            Ok(hello) => hello,
            Err(end) => {
                io.close();
                return end;
            }
        };
        let peer = PeerInfo {
            route,
            public_key,
            fingerprint: fingerprint_of(&public_key),
            device_name,
            freshly_paired,
            client_kind: hello.0,
            client_build: hello.1,
        };
        self.trust
            .note_seen(&peer.public_key, peer.client_kind, &peer.client_build);
        let mut backend = match self.backend.open_channel(&peer) {
            Ok(backend) => backend,
            Err(error) => {
                let _ = sender.queue_message(&build_error(
                    None,
                    error.code,
                    &error.message,
                ));
                let _ = sender.flush(&mut io, &mut cipher);
                io.close();
                return SessionEnd::Backend(error.message);
            }
        };
        let mut session = Session {
            driver: self.clone(),
            channel_id,
            route,
            peer,
            backend: backend.as_mut(),
            sender,
            reassembler,
            attached: HashMap::new(),
            last_seq: HashMap::new(),
            resized_seen: HashMap::new(),
            inbound_cost: 0,
            last_inbound: Instant::now(),
            ping_sent_at: None,
            last_trust_check: Instant::now(),
            closed_by_hello: false,
        };
        let end = session.run(&mut io, &mut cipher);
        session.detach_all();
        backend.close();
        io.close();
        end
    }

    /// Noise handshake dispatch on the first frame kind.
    fn handshake(
        &self,
        io: &mut Box<dyn ChannelIo>,
        route: RouteKind,
        deadline: Instant,
    ) -> Result<Established, SessionEnd> {
        let frame = recv_frame_before(io, deadline, &self.stop)?;
        let (kind, body) = decode_channel_frame(&frame)
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        match kind {
            ChannelFrameKind::Connect => self.handshake_ik(io, body),
            ChannelFrameKind::Pair => {
                self.handshake_pair(io, route, PairMode::Pin, body, deadline)
            }
            ChannelFrameKind::PairLink => {
                self.handshake_pair(io, route, PairMode::Link, body, deadline)
            }
            _ => Err(reject_end(io, RejectReason::BadHandshake)),
        }
    }

    fn handshake_ik(
        &self,
        io: &mut Box<dyn ChannelIo>,
        body: &[u8],
    ) -> Result<Established, SessionEnd> {
        let mut noise =
            NoiseSession::ik_responder(&self.config.identity_private)
                .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        let payload = noise
            .read_message(body)
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        if !payload.is_empty() {
            return Err(reject_end(io, RejectReason::BadHandshake));
        }
        let public_key = noise
            .remote_static()
            .ok_or_else(|| reject_end(io, RejectReason::BadHandshake))?;
        // Trust check before message 2 (02 §6.3).
        if !self.trust.is_trusted(&public_key) {
            return Err(reject_end(io, RejectReason::UnknownDevice));
        }
        let msg2 = noise
            .write_message(&[])
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        send_channel_frame(io, ChannelFrameKind::Accept, &msg2)?;
        let cipher = noise
            .into_transport()
            .map_err(|_| SessionEnd::Protocol("noise transport".into()))?;
        Ok(Established {
            cipher,
            public_key,
            device_name: None,
            freshly_paired: false,
        })
    }

    fn handshake_pair(
        &self,
        io: &mut Box<dyn ChannelIo>,
        route: RouteKind,
        mode: PairMode,
        body: &[u8],
        deadline: Instant,
    ) -> Result<Established, SessionEnd> {
        // PIN pairing is relay-only; a direct PIN opener is
        // refused before CPace and before any failure
        // counting (02 §6.2).
        if !mode.allowed_on(route) {
            return Err(reject_end(io, RejectReason::BadHandshake));
        }
        let admission = self
            .trust
            .pairing_admission(mode, route, now_secs())
            .map_err(|reason| reject_end(io, reason))?;
        // body = sid(16) ‖ Ya(32) ‖ Noise msg1(48); the
        // frame layer already enforced the 96-byte length.
        let sid: [u8; 16] = body[..16].try_into().expect("sid length");
        let ya: [u8; 32] = body[16..48].try_into().expect("Ya length");
        let msg1 = &body[48..];
        let cpace = RistrettoCpace::responder();
        let (party, yb) = cpace
            .start(admission.secret.as_bytes(), mode.prologue(), &sid)
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        let isk = cpace
            .finish(party, &ya)
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        let mut noise = NoiseSession::xxpsk3_responder(
            &self.config.identity_private,
            mode,
        )
        .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        let payload = noise
            .read_message(msg1)
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        if !payload.is_empty() {
            return Err(reject_end(io, RejectReason::BadHandshake));
        }
        let msg2 = noise
            .write_message(&[])
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        noise
            .set_psk_from_isk(&isk)
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        let mut reply = Vec::with_capacity(128);
        reply.extend_from_slice(&yb);
        reply.extend_from_slice(&msg2);
        send_channel_frame(io, ChannelFrameKind::PairReply, &reply)?;

        let frame = recv_frame_before(io, deadline, &self.stop)?;
        let (kind, finish_body) = decode_channel_frame(&frame)
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        if kind != ChannelFrameKind::PairFinish {
            return Err(reject_end(io, RejectReason::BadHandshake));
        }
        let payload = match noise.read_message_classified(finish_body) {
            Ok(payload) => payload,
            Err(NoiseReadError::Decrypt) => {
                // Wrong secret: the one online guess this
                // attempt gets (02 §6.2).
                let reason = self.trust.note_pair_failure(mode);
                return Err(reject_end(io, reason));
            }
            Err(NoiseReadError::Other(_)) => {
                return Err(reject_end(io, RejectReason::BadHandshake));
            }
        };
        let name = parse_pair_finish_name(&payload)
            .ok_or_else(|| reject_end(io, RejectReason::BadHandshake))?;
        let public_key = noise
            .remote_static()
            .ok_or_else(|| reject_end(io, RejectReason::BadHandshake))?;
        // PIN/window changed under us: in-flight pairing is
        // invalid even though the old secret proved out.
        if self.trust.pairing_generation(mode) != admission.generation {
            return Err(reject_end(io, RejectReason::BadHandshake));
        }
        // Persist trust before entering transport.
        self.trust
            .record_pairing(&public_key, &name)
            .map_err(|_| reject_end(io, RejectReason::BadHandshake))?;
        self.trust.note_pair_success(mode);
        let cipher = noise
            .into_transport()
            .map_err(|_| SessionEnd::Protocol("noise transport".into()))?;
        Ok(Established {
            cipher,
            public_key,
            device_name: Some(name),
            freshly_paired: true,
        })
    }

    /// Read companion messages until the hello gate opens
    /// (welcome queued) or refuses.
    fn read_hello(
        &self,
        io: &mut Box<dyn ChannelIo>,
        cipher: &mut NoiseTransport,
        sender: &mut RecordSender,
        reassembler: &mut RecordReassembler,
        deadline: Instant,
    ) -> Result<(ClientKind, String), SessionEnd> {
        let welcome = Welcome::from_json(&welcome_value(&self.config))
            .expect("own welcome parses");
        let mut gate = CompanionGateMachine::new();
        loop {
            let message = recv_companion_message(
                io,
                cipher,
                sender,
                reassembler,
                deadline,
                &self.stop,
            )?;
            let Ok(value) = serde_json::from_slice::<Value>(&message) else {
                return Err(SessionEnd::Protocol("pre-hello non-json".into()));
            };
            match gate.on_message(&value, &welcome) {
                GateOutcome::SendWelcome(welcome_json) => {
                    sender.queue_message(&welcome_json);
                    sender
                        .flush(io, cipher)
                        .map_err(SessionEnd::Protocol)?;
                    let kind = gate.client.unwrap_or(ClientKind::Unknown);
                    let build = value
                        .get("build")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    return Ok((kind, build));
                }
                GateOutcome::UnsupportedVersion { .. } => {
                    sender.queue_message(&build_unsupported_version_error());
                    let _ = sender.flush(io, cipher);
                    return Err(SessionEnd::UnsupportedVersion);
                }
                GateOutcome::Proceed | GateOutcome::CloseChannel => {
                    return Err(SessionEnd::Protocol(
                        "message before hello".into(),
                    ));
                }
            }
        }
    }
}

struct Established {
    cipher: NoiseTransport,
    public_key: PublicKey32,
    device_name: Option<String>,
    freshly_paired: bool,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_pair_finish_name(payload: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(payload).ok()?;
    let name = value.get("name")?.as_str()?.trim().to_string();
    valid_device_name(&name).then_some(name)
}

fn send_channel_frame(
    io: &mut Box<dyn ChannelIo>,
    kind: ChannelFrameKind,
    body: &[u8],
) -> Result<(), SessionEnd> {
    let frame = encode_channel_frame(kind, body)
        .map_err(|e| SessionEnd::Protocol(e.to_string()))?;
    io.send_frame(&frame)
        .map_err(|e| SessionEnd::Protocol(e.to_string()))
}

/// Send a reject frame (best effort) and report the end.
fn reject(io: &mut Box<dyn ChannelIo>, reason: RejectReason) -> SessionEnd {
    let _ = send_channel_frame(
        io,
        ChannelFrameKind::Reject,
        reason.as_str().as_bytes(),
    );
    io.close();
    SessionEnd::Rejected(reason)
}
fn reject_end(io: &mut Box<dyn ChannelIo>, reason: RejectReason) -> SessionEnd {
    reject(io, reason)
}

/// Receive one channel frame before `deadline`, polling so
/// a stop request is honoured during handshakes.
fn recv_frame_before(
    io: &mut Box<dyn ChannelIo>,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<u8>, SessionEnd> {
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err(SessionEnd::Stopped);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(SessionEnd::HandshakeTimeout);
        }
        match io.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(IoEvent::Frame(frame)) => return Ok(frame),
            Ok(IoEvent::Activity) | Ok(IoEvent::Timeout) => continue,
            Ok(IoEvent::Closed) => return Err(SessionEnd::ClosedByPeer),
            Err(e) => return Err(SessionEnd::Protocol(e.to_string())),
        }
    }
}

/// Receive one whole companion message (records
/// reassembled) before `deadline`. Credit records are
/// applied to `sender`; credit owed for the completed
/// message is returned immediately.
fn recv_companion_message(
    io: &mut Box<dyn ChannelIo>,
    cipher: &mut NoiseTransport,
    sender: &mut RecordSender,
    reassembler: &mut RecordReassembler,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<u8>, SessionEnd> {
    let mut cost: u64 = 0;
    loop {
        let frame = recv_frame_before(io, deadline, stop)?;
        let (kind, body) = decode_channel_frame(&frame)
            .map_err(|_| SessionEnd::Protocol("bad frame in data phase".into()))?;
        if kind != ChannelFrameKind::Data {
            return Err(SessionEnd::Protocol(
                "non-data frame after handshake".into(),
            ));
        }
        let record = cipher
            .open(body)
            .map_err(|_| SessionEnd::Protocol("record decrypt failed".into()))?;
        if let Some(delta) = RecordReassembler::credit_delta(&record) {
            sender.on_credit(delta);
            continue;
        }
        cost += record.len().saturating_sub(1) as u64
            + CreditWindow::RECORD_OVERHEAD;
        match reassembler.feed(&record) {
            Ok(Some(message)) => {
                if let Some(delta) = sender.note_received(cost) {
                    let _ = sender.send_credit(io, cipher, delta);
                }
                return Ok(message);
            }
            Ok(None) => continue,
            Err(e) => return Err(SessionEnd::Protocol(e.to_string())),
        }
    }
}

// ---------------------------------------------------------------------
// Records sender: fragmentation + credit + pacing
// ---------------------------------------------------------------------

struct RecordSender {
    queue: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    queue_max_bytes: usize,
    credit: CreditWindow,
    pacing_window_bytes: usize,
    pacing_window: Duration,
    window_start: Instant,
    window_sent: usize,
}

impl RecordSender {
    fn new(config: &HostConfig) -> Self {
        RecordSender {
            queue: VecDeque::new(),
            queued_bytes: 0,
            queue_max_bytes: config.outbound_queue_max_bytes,
            credit: CreditWindow::new(),
            pacing_window_bytes: config.pacing_window_bytes,
            pacing_window: config.pacing_window,
            window_start: Instant::now(),
            window_sent: 0,
        }
    }

    /// Queue one companion JSON message. False when the
    /// message exceeds the 1 MiB companion cap or the
    /// outbound queue cap (caller decides drop vs close).
    fn queue_message(&mut self, value: &Value) -> bool {
        let Ok(bytes) = serde_json::to_vec(value) else {
            return false;
        };
        if bytes.len() > MAX_COMPANION_MESSAGE_BYTES {
            return false;
        }
        let Ok(records) = fragment_message(&bytes) else {
            return false;
        };
        let total: usize = records.iter().map(|r| r.len()).sum();
        if self.queued_bytes + total > self.queue_max_bytes {
            return false;
        }
        self.queued_bytes += total;
        self.queue.extend(records);
        true
    }

    fn on_credit(&mut self, delta: u64) {
        self.credit.on_credit_received(delta);
    }
    fn note_received(&mut self, cost: u64) -> Option<u64> {
        self.credit.note_received_processed(cost)
    }
    fn send_credit(
        &mut self,
        io: &mut Box<dyn ChannelIo>,
        cipher: &mut NoiseTransport,
        delta: u64,
    ) -> Result<(), String> {
        // Credit records bypass credit/pacing (they are how
        // the peer earns the right to send more).
        let record = encode_credit_record(delta);
        let sealed = cipher
            .seal(&record)
            .map_err(|e| e.to_string())?;
        let frame = encode_channel_frame(ChannelFrameKind::Data, &sealed)
            .map_err(|e| e.to_string())?;
        io.send_frame(&frame).map_err(|e| e.to_string())
    }

    /// Send queued records while credit and pacing allow.
    /// Returns with records still queued when either budget
    /// is exhausted; the session loop retries each tick and
    /// inbound credit records unblock it.
    fn flush(
        &mut self,
        io: &mut Box<dyn ChannelIo>,
        cipher: &mut NoiseTransport,
    ) -> Result<(), String> {
        loop {
            let Some(record) = self.queue.front() else {
                return Ok(());
            };
            if self.window_start.elapsed() >= self.pacing_window {
                self.window_start = Instant::now();
                self.window_sent = 0;
            }
            if self.window_sent > 0
                && self.window_sent + record.len() > self.pacing_window_bytes
            {
                return Ok(());
            }
            let body_len = record.len() - 1;
            if self.credit.try_send(body_len).is_err() {
                return Ok(());
            }
            let record = self.queue.pop_front().expect("front checked");
            self.queued_bytes -= record.len();
            self.window_sent += record.len();
            let sealed = cipher.seal(&record).map_err(|e| e.to_string())?;
            let frame = encode_channel_frame(ChannelFrameKind::Data, &sealed)
                .map_err(|e| e.to_string())?;
            io.send_frame(&frame).map_err(|e| e.to_string())?;
        }
    }

    fn queued_bytes(&self) -> usize {
        self.queued_bytes
    }
}

// ---------------------------------------------------------------------
// Companion session
// ---------------------------------------------------------------------

#[derive(Clone, Copy)]
struct AttachInfo {
    cols: u64,
    rows: u64,
    cell_width: Option<u64>,
    cell_height: Option<u64>,
}

struct Session<'a> {
    driver: Arc<HostDriver>,
    channel_id: u64,
    route: RouteKind,
    peer: PeerInfo,
    backend: &'a mut dyn HostChannel,
    sender: RecordSender,
    reassembler: RecordReassembler,
    attached: HashMap<String, AttachInfo>,
    last_seq: HashMap<String, u64>,
    resized_seen: HashMap<String, u64>,
    inbound_cost: u64,
    last_inbound: Instant,
    ping_sent_at: Option<Instant>,
    last_trust_check: Instant,
    closed_by_hello: bool,
}

impl Session<'_> {
    fn run(
        &mut self,
        io: &mut Box<dyn ChannelIo>,
        cipher: &mut NoiseTransport,
    ) -> SessionEnd {
        loop {
            if self.closed_by_hello {
                return SessionEnd::Protocol("duplicate hello".into());
            }
            if self.driver.stop.load(Ordering::SeqCst) {
                return SessionEnd::Stopped;
            }
            if let Some(reason) = self.driver.closing_for(self.route) {
                self.sender.queue_message(
                    &json!({"type": "closing", "reason": reason.as_str()}),
                );
                let _ = self.sender.flush(io, cipher);
                return SessionEnd::ClosingSent;
            }
            // Revocation disconnects live channels
            // (roadmap §3.2); check at most once a second.
            if self.last_trust_check.elapsed() >= Duration::from_secs(1) {
                self.last_trust_check = Instant::now();
                if !self.driver.trust.is_trusted(&self.peer.public_key) {
                    return SessionEnd::Revoked;
                }
            }
            // Backend pushes + controller-change resized.
            for event in self.backend.poll_events() {
                self.push_rq_event(&event);
            }
            self.push_controller_changes();
            if let Err(e) = self.sender.flush(io, cipher) {
                return SessionEnd::Protocol(e);
            }
            if self.sender.queued_bytes()
                > self.driver.config.outbound_queue_max_bytes
            {
                return SessionEnd::Protocol("outbound queue full".into());
            }
            // Idle ping / pong death (direct channels;
            // relay io send_ping is a no-op and the relay
            // loop owns presence, but inbound frames still
            // refresh last_inbound here).
            if self.route != RouteKind::Relay {
                if let Some(sent) = self.ping_sent_at {
                    if sent.elapsed() > self.driver.config.pong_timeout {
                        return SessionEnd::Protocol("pong timeout".into());
                    }
                } else if self.last_inbound.elapsed()
                    >= self.driver.config.idle_ping
                {
                    if io.send_ping().is_err() {
                        return SessionEnd::Protocol("ping failed".into());
                    }
                    self.ping_sent_at = Some(Instant::now());
                }
            }
            match io.recv_timeout(self.driver.config.tick) {
                Ok(IoEvent::Frame(frame)) => {
                    self.last_inbound = Instant::now();
                    self.ping_sent_at = None;
                    if let Err(end) = self.on_frame(io, cipher, &frame) {
                        return end;
                    }
                }
                Ok(IoEvent::Activity) => {
                    self.last_inbound = Instant::now();
                    self.ping_sent_at = None;
                }
                Ok(IoEvent::Timeout) => {}
                Ok(IoEvent::Closed) => return SessionEnd::ClosedByPeer,
                Err(e) => return SessionEnd::Protocol(e.to_string()),
            }
        }
    }

    fn on_frame(
        &mut self,
        io: &mut Box<dyn ChannelIo>,
        cipher: &mut NoiseTransport,
        frame: &[u8],
    ) -> Result<(), SessionEnd> {
        let (kind, body) = decode_channel_frame(frame)
            .map_err(|_| SessionEnd::Protocol("bad channel frame".into()))?;
        if kind != ChannelFrameKind::Data {
            return Err(SessionEnd::Protocol(
                "non-data frame after handshake".into(),
            ));
        }
        let record = cipher
            .open(body)
            .map_err(|_| SessionEnd::Protocol("record decrypt failed".into()))?;
        if let Some(delta) = RecordReassembler::credit_delta(&record) {
            self.sender.on_credit(delta);
            return Ok(());
        }
        self.inbound_cost += record.len().saturating_sub(1) as u64
            + CreditWindow::RECORD_OVERHEAD;
        let message = match self.reassembler.feed(&record) {
            Ok(Some(message)) => message,
            Ok(None) => {
                // Return credit for consumed fragments of
                // an incomplete message; otherwise a
                // message larger than the credit window
                // deadlocks mid-fragment (same class as
                // companion_client FrameOnly fix).
                let cost = std::mem::take(&mut self.inbound_cost);
                if let Some(delta) = self.sender.note_received(cost)
                {
                    let _ = self.sender.send_credit(io, cipher, delta);
                }
                return Ok(());
            }
            Err(e) => return Err(SessionEnd::Protocol(e.to_string())),
        };
        if let Some(delta) = self.sender.note_received(self.inbound_cost) {
            let _ = self.sender.send_credit(io, cipher, delta);
        }
        self.inbound_cost = 0;
        self.on_message(&message);
        self.sender
            .flush(io, cipher)
            .map_err(SessionEnd::Protocol)
    }

    fn on_message(&mut self, message: &[u8]) {
        let value: Value = match serde_json::from_slice::<Value>(message) {
            Ok(value) if value.is_object() => value,
            _ => {
                self.sender.queue_message(&build_error(
                    None,
                    CompanionErrorCode::BadRequest,
                    "message is not a JSON object",
                ));
                return;
            }
        };
        if value.get("type").and_then(Value::as_str) == Some("hello") {
            // Second hello closes the channel (02 §8.1).
            self.sender.queue_message(&build_error(
                None,
                CompanionErrorCode::BadRequest,
                "duplicate hello",
            ));
            self.driver
                .controllers
                .lock()
                .unwrap()
                .release_all(self.channel_id);
            self.closed_by_hello = true;
            return;
        }
        let (request_type, id) = match crate::hub::validate_client_request(&value)
        {
            RequestVerdict::Proceed { request_type, id } => (request_type, id),
            RequestVerdict::ReplyError(error) => {
                self.sender.queue_message(&error);
                return;
            }
        };
        self.dispatch(&request_type, id, &value);
    }

    fn reply_result(&mut self, id: u64, result: Value) {
        self.sender.queue_message(&build_result(id, result));
    }
    fn reply_error(&mut self, id: u64, error: &BackendError) {
        self.sender
            .queue_message(&build_error(Some(id), error.code, &error.message));
    }

    fn dispatch(&mut self, request_type: &str, id: u64, req: &Value) {
        match request_type {
            "ping" => {
                self.sender
                    .queue_message(&json!({"type": "pong", "id": id}));
            }
            "overview" => match self.backend.overview() {
                Ok(overview) => self.reply_result(id, overview),
                Err(error) => self.reply_error(id, &error),
            },
            "catalog" => match self.backend.catalog() {
                Ok(catalog) => self.reply_result(id, catalog),
                Err(error) => self.reply_error(id, &error),
            },
            "attach" => self.handle_attach(id, req),
            "input" => self.handle_input(id, req),
            "viewport" => self.handle_viewport(id, req, false),
            "takeControl" => self.handle_viewport(id, req, true),
            "detach" => self.handle_detach(id, req),
            _ => self.handle_action(request_type, id, req),
        }
    }

    fn owner_name(&self) -> String {
        self.peer
            .device_name
            .clone()
            .unwrap_or_else(|| self.peer.fingerprint.as_str().to_string())
    }

    fn handle_attach(&mut self, id: u64, req: &Value) {
        let Some(session) = req.get("session").and_then(Value::as_str) else {
            return self.reply_error(
                id,
                &BackendError::bad_request("missing session"),
            );
        };
        let session = session.to_string();
        let cols = clamp_cols(req.get("cols").and_then(Value::as_u64).unwrap_or(80));
        let rows = clamp_rows(req.get("rows").and_then(Value::as_u64).unwrap_or(24));
        let control = AttachControl::parse(
            req.get("control").and_then(Value::as_str).unwrap_or("ifFree"),
        );
        let info = AttachInfo {
            cols,
            rows,
            cell_width: req.get("cellWidth").and_then(Value::as_u64),
            cell_height: req.get("cellHeight").and_then(Value::as_u64),
        };
        // Re-attach on the same channel replaces the old
        // attach (registry count stays balanced); a failed
        // re-attach leaves the session detached, not stale.
        if self.attached.contains_key(&session) {
            self.detach_session(&session);
        }
        let events = match self.backend.command(&json!({
            "cmd": "openSession",
            "host": self.driver.config.rq_host,
            "session": session,
            "cols": cols,
            "rows": rows,
        })) {
            Ok(events) => events,
            Err(error) => return self.reply_error(id, &error),
        };
        let mut snapshot: Option<Value> = None;
        let mut failure: Option<BackendError> = None;
        let mut other_events = Vec::new();
        for event in events {
            match event.get("event").and_then(Value::as_str) {
                Some("snapshot")
                    if event.get("session").and_then(Value::as_str)
                        == Some(session.as_str()) =>
                {
                    snapshot = Some(event);
                }
                Some("error") => {
                    failure = Some(rq_error_to_backend(&event));
                }
                _ => other_events.push(event),
            }
        }
        let Some(snapshot) = snapshot else {
            let error = failure.unwrap_or_else(|| {
                BackendError::failed("attach produced no snapshot")
            });
            return self.reply_error(id, &error);
        };
        self.attached.insert(session.clone(), info);
        let snap_cols = snapshot
            .get("cols")
            .and_then(Value::as_u64)
            .unwrap_or(cols);
        let snap_rows = snapshot
            .get("rows")
            .and_then(Value::as_u64)
            .unwrap_or(rows);
        let entry = self.driver.controllers.lock().unwrap().claim(
            &session,
            self.channel_id,
            &self.owner_name(),
            cols,
            rows,
            control == AttachControl::Take,
        );
        let mine = entry.owner == self.channel_id;
        if mine && (snap_cols != cols || snap_rows != rows) {
            // We control size: make the PTY match the
            // viewport we just claimed with.
            let _ = self.backend.command(&json!({
                "cmd": "takeControl",
                "host": self.driver.config.rq_host,
                "session": session,
                "cols": cols,
                "rows": rows,
            }));
        }
        for message in snapshot_messages(
            &snapshot,
            self.driver.config.snapshot_max_bytes,
            info.cell_width,
            info.cell_height,
        ) {
            self.sender.queue_message(&message);
        }
        if let Some(seq) = snapshot.get("seq").and_then(Value::as_u64) {
            self.last_seq.insert(session.clone(), seq);
        }
        self.queue_resized(&session, &entry);
        self.resized_seen.insert(session.clone(), entry.generation);
        self.reply_result(id, json!({}));
        for event in &other_events {
            self.push_rq_event(event);
        }
    }

    fn handle_input(&mut self, id: u64, req: &Value) {
        let Some(session) = req.get("session").and_then(Value::as_str) else {
            return self.reply_error(
                id,
                &BackendError::bad_request("missing session"),
            );
        };
        let session = session.to_string();
        if !self.attached.contains_key(&session) {
            return self.reply_error(
                id,
                &BackendError::failed(
                    "Attach the terminal before sending input.",
                ),
            );
        }
        // Input gate (roadmap §3.4): while another channel
        // controls the terminal size, this channel's input
        // is refused with a clear error.
        let controller = self.driver.controllers.lock().unwrap().get(&session);
        if let Some(entry) = controller {
            if entry.owner != self.channel_id {
                return self.reply_error(
                    id,
                    &BackendError::failed(
                        "terminal is controlled elsewhere",
                    ),
                );
            }
        }
        let Some(data) = req
            .get("data")
            .and_then(Value::as_str)
            .and_then(|text| b64_decode(text).ok())
        else {
            return self.reply_error(
                id,
                &BackendError::bad_request("missing or invalid data"),
            );
        };
        match self.backend.input(&session, &data) {
            Ok(()) => self.reply_result(id, json!({})),
            Err(error) => self.reply_error(id, &error),
        }
    }

    fn handle_viewport(&mut self, id: u64, req: &Value, take: bool) {
        let Some(session) = req.get("session").and_then(Value::as_str) else {
            return self.reply_error(
                id,
                &BackendError::bad_request("missing session"),
            );
        };
        let session = session.to_string();
        let Some(info) = self.attached.get_mut(&session) else {
            return self.reply_error(
                id,
                &BackendError::failed(
                    "Attach the terminal before sending viewport.",
                ),
            );
        };
        let cols = clamp_cols(req.get("cols").and_then(Value::as_u64).unwrap_or(info.cols));
        let rows = clamp_rows(req.get("rows").and_then(Value::as_u64).unwrap_or(info.rows));
        info.cols = cols;
        info.rows = rows;
        if let Some(w) = req.get("cellWidth").and_then(Value::as_u64) {
            info.cell_width = Some(w);
        }
        if let Some(h) = req.get("cellHeight").and_then(Value::as_u64) {
            info.cell_height = Some(h);
        }
        let entry = {
            let mut table = self.driver.controllers.lock().unwrap();
            if take {
                table.claim(
                    &session,
                    self.channel_id,
                    &self.owner_name(),
                    cols,
                    rows,
                    true,
                )
            } else {
                match table.get(&session) {
                    Some(entry) if entry.owner == self.channel_id => table
                        .update_size(&session, self.channel_id, cols, rows)
                        .expect("entry exists"),
                    Some(entry) => entry,
                    None => {
                        // Nobody controls: viewport alone does
                        // not seize control (roadmap §3.4);
                        // report current size as uncontrolled.
                        ControllerEntry {
                            owner: 0,
                            owner_name: String::new(),
                            cols,
                            rows,
                            generation: 0,
                        }
                    }
                }
            }
        };
        if entry.owner == self.channel_id {
            let _ = self.backend.command(&json!({
                "cmd": if take { "takeControl" } else { "resize" },
                "host": self.driver.config.rq_host,
                "session": session,
                "cols": cols,
                "rows": rows,
            }));
        }
        self.queue_resized(&session, &entry);
        if entry.generation != 0 {
            self.resized_seen.insert(session.clone(), entry.generation);
        }
        self.reply_result(id, json!({}));
    }

    fn handle_detach(&mut self, id: u64, req: &Value) {
        let Some(session) = req.get("session").and_then(Value::as_str) else {
            return self.reply_error(
                id,
                &BackendError::bad_request("missing session"),
            );
        };
        let session = session.to_string();
        self.detach_session(&session);
        self.reply_result(id, json!({}));
    }

    fn detach_session(&mut self, session: &str) {
        if self.attached.remove(session).is_some() {
            let _ = self.backend.command(&json!({
                "cmd": "closeSession",
                "host": self.driver.config.rq_host,
                "session": session,
            }));
        }
        self.driver
            .controllers
            .lock()
            .unwrap()
            .release(session, self.channel_id);
        self.resized_seen.remove(session);
    }

    fn detach_all(&mut self) {
        let sessions: Vec<String> = self.attached.keys().cloned().collect();
        for session in sessions {
            self.detach_session(&session);
        }
        self.driver
            .controllers
            .lock()
            .unwrap()
            .release_all(self.channel_id);
    }

    fn handle_action(&mut self, request_type: &str, id: u64, req: &Value) {
        let mapped = match companion_action_to_rq(
            req,
            &self.driver.config.rq_host,
        ) {
            Ok(Some(mapped)) => mapped,
            Ok(None) => {
                return self.reply_error(
                    id,
                    &BackendError {
                        code: CompanionErrorCode::UnknownRequest,
                        message: format!(
                            "host does not support {request_type}"
                        ),
                    },
                );
            }
            Err(error) => return self.reply_error(id, &error),
        };
        let (cmd, _tag) = mapped;
        let events = match self.backend.command(&cmd) {
            Ok(events) => events,
            Err(error) => return self.reply_error(id, &error),
        };
        let mut result: Option<Value> = None;
        let mut failure: Option<BackendError> = None;
        let mut pushes = Vec::new();
        for event in events {
            match event.get("event").and_then(Value::as_str) {
                Some("result") if result.is_none() && failure.is_none() => {
                    result = Some(
                        event
                            .get("result")
                            .cloned()
                            .unwrap_or_else(|| json!({})),
                    );
                }
                Some("error") if failure.is_none() && result.is_none() => {
                    failure = Some(rq_error_to_backend(&event));
                }
                _ => pushes.push(event),
            }
        }
        let succeeded = failure.is_none();
        if let Some(error) = failure {
            self.reply_error(id, &error);
        } else {
            self.reply_result(id, result.unwrap_or_else(|| json!({})));
        }
        if succeeded
            && matches!(
                cmd.get("cmd").and_then(Value::as_str),
                Some("archiveSession") | Some("deleteChat")
            )
        {
            if let Some(session) =
                cmd.get("session").and_then(Value::as_str).map(str::to_string)
            {
                // Session archived/removed: no more output
                // routing or control for it on this channel.
                // (Backend closeSession is a no-op balance
                // for the runtime's per-client attach table.)
                self.detach_session(&session);
            }
        }
        for event in &pushes {
            self.push_rq_event(event);
        }
    }

    /// Translate one asynchronous rq event to companion
    /// pushes. Output/snapshot/resized/closed are filtered
    /// to sessions this channel attached; overview/status
    /// broadcast to every channel.
    fn push_rq_event(&mut self, event: &Value) {
        let Some(kind) = event.get("event").and_then(Value::as_str) else {
            return;
        };
        match kind {
            "overview" => {
                if let Some(overview) = event.get("overview") {
                    let mut push = overview.clone();
                    if let Some(object) = push.as_object_mut() {
                        object.insert("type".into(), json!("overview"));
                    }
                    self.sender.queue_message(&push);
                }
            }
            "status" => {
                self.sender.queue_message(&json!({
                    "type": "status",
                    "session": event.get("session").cloned().unwrap_or(Value::Null),
                    "status": event.get("status").cloned().unwrap_or(json!("idle")),
                    "reason": event.get("reason").cloned().unwrap_or(Value::Null),
                    "unread": event.get("unread").cloned().unwrap_or(json!(false)),
                }));
            }
            "output" => {
                let Some(session) =
                    event.get("session").and_then(Value::as_str)
                else {
                    return;
                };
                if !self.attached.contains_key(session) {
                    return;
                }
                let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
                self.last_seq.insert(session.to_string(), seq);
                for message in output_messages(event) {
                    self.sender.queue_message(&message);
                }
            }
            "closed" => {
                let Some(session) =
                    event.get("session").and_then(Value::as_str)
                else {
                    return;
                };
                if !self.attached.contains_key(session) {
                    return;
                }
                let session = session.to_string();
                let reason = closed_reason(
                    event.get("reason").and_then(Value::as_str).unwrap_or(""),
                );
                self.sender.queue_message(&json!({
                    "type": "closed",
                    "session": session,
                    "reason": reason,
                }));
                // The session ended under us: balance the
                // registry attach count and drop control.
                self.detach_session(&session);
            }
            "error" => {
                // Async failure with no request to attach to
                // (e.g. spawn failure after startChat's
                // result): surface as an id-less error.
                let error = rq_error_to_backend(event);
                self.sender.queue_message(&build_error(
                    None,
                    error.code,
                    &error.message,
                ));
            }
            // snapshot/resized/result are request-scoped and
            // handled by their dispatchers; anything else is
            // not part of the companion push vocabulary.
            _ => {}
        }
    }

    fn queue_resized(&mut self, session: &str, entry: &ControllerEntry) {
        let controller = if entry.owner == self.channel_id {
            json!({"kind": "you"})
        } else if entry.owner == 0 {
            json!({"kind": "none"})
        } else {
            json!({"kind": "browser", "name": entry.owner_name})
        };
        let info = self.attached.get(session).copied();
        let mut message = json!({
            "type": "resized",
            "session": session,
            "seq": self.last_seq.get(session).copied().unwrap_or(0),
            "cols": entry.cols,
            "rows": entry.rows,
            "controller": controller,
        });
        if let Some(info) = info {
            if let Some(w) = info.cell_width {
                message["cellWidth"] = json!(w);
            }
            if let Some(h) = info.cell_height {
                message["cellHeight"] = json!(h);
            }
        }
        self.sender.queue_message(&message);
    }

    /// Push `resized` for attached sessions whose
    /// controller/size changed under another channel.
    fn push_controller_changes(&mut self) {
        let sessions: Vec<String> = self.attached.keys().cloned().collect();
        for session in sessions {
            let entry = self.driver.controllers.lock().unwrap().get(&session);
            let seen = self.resized_seen.get(&session).copied().unwrap_or(0);
            match entry {
                Some(entry) if entry.generation != seen => {
                    self.queue_resized(&session, &entry);
                    self.resized_seen.insert(session, entry.generation);
                }
                None if seen != 0 => {
                    let info = self.attached.get(&session).copied();
                    let entry = ControllerEntry {
                        owner: 0,
                        owner_name: String::new(),
                        cols: info.map(|i| i.cols).unwrap_or(80),
                        rows: info.map(|i| i.rows).unwrap_or(24),
                        generation: 0,
                    };
                    self.queue_resized(&session, &entry);
                    self.resized_seen.insert(session, 0);
                }
                _ => {}
            }
        }
    }
}

fn rq_error_to_backend(event: &Value) -> BackendError {
    let message = event
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("host could not complete the request")
        .to_string();
    if message.contains("不存在") {
        BackendError::not_found(message)
    } else {
        BackendError::failed(message)
    }
}

fn closed_reason(rq_reason: &str) -> &'static str {
    match rq_reason {
        "exited" | "stopped" | "archived" | "unknown" => {
            // Leak-free: return the matching static string.
            match rq_reason {
                "exited" => "exited",
                "stopped" => "stopped",
                "archived" => "archived",
                _ => "unknown",
            }
        }
        text if text.contains("停止") => "stopped",
        text if text.contains("归档") => "archived",
        text if text.contains("退出") => "exited",
        _ => "unknown",
    }
}

/// Chunk an rq snapshot event into companion snapshot
/// messages (32 KiB data fragments, `more` flags).
pub fn snapshot_messages(
    snapshot: &Value,
    max_bytes: usize,
    cell_width: Option<u64>,
    cell_height: Option<u64>,
) -> Vec<Value> {
    let session = snapshot
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let seq = snapshot.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let cols = snapshot.get("cols").and_then(Value::as_u64).unwrap_or(80);
    let rows = snapshot.get("rows").and_then(Value::as_u64).unwrap_or(24);
    let mut data = snapshot
        .get("data")
        .and_then(Value::as_str)
        .and_then(|text| b64_decode(text).ok())
        .unwrap_or_default();
    if data.len() > max_bytes {
        let cut = data.len() - max_bytes;
        // Prefer starting at a line boundary so the replay
        // does not begin mid-escape-sequence more than the
        // ring already risks.
        let start = data[cut..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|offset| cut + offset + 1)
            .filter(|start| *start < data.len())
            .unwrap_or(cut);
        data = data[start..].to_vec();
    }
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(TERMINAL_CHUNK_BYTES).collect()
    };
    let last = chunks.len() - 1;
    chunks
        .iter()
        .enumerate()
        .map(|(index, chunk)| {
            let mut message = json!({
                "type": "snapshot",
                "session": session,
                "seq": seq,
                "cols": cols,
                "rows": rows,
                "data": b64_encode(chunk),
                "more": index != last,
                "precedingChar": snapshot
                    .get("precedingChar")
                    .cloned()
                    .unwrap_or(json!("")),
                "unfinishedLen": snapshot
                    .get("unfinishedLen")
                    .cloned()
                    .unwrap_or(json!(0)),
            });
            if let Some(w) = cell_width {
                message["cellWidth"] = json!(w);
            }
            if let Some(h) = cell_height {
                message["cellHeight"] = json!(h);
            }
            message
        })
        .collect()
}

/// Chunk an rq output event into companion output
/// messages. Split chunks share the registry seq (it
/// increments per PTY read, not per companion chunk).
pub fn output_messages(event: &Value) -> Vec<Value> {
    let session = event
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let data = event
        .get("data")
        .and_then(Value::as_str)
        .and_then(|text| b64_decode(text).ok())
        .unwrap_or_default();
    if data.is_empty() {
        return Vec::new();
    }
    data.chunks(TERMINAL_CHUNK_BYTES)
        .map(|chunk| {
            json!({
                "type": "output",
                "session": session,
                "seq": seq,
                "data": b64_encode(chunk),
            })
        })
        .collect()
}

/// Map one companion action request to an rq command.
/// `Ok(None)` = known companion type this host does not
/// support (answer `unknownRequest`); `Err` = malformed
/// fields (answer `badRequest`). Returns the command and
/// the rq result tag to expect.
pub fn companion_action_to_rq(
    req: &Value,
    rq_host: &str,
) -> Result<Option<(Value, &'static str)>, BackendError> {
    let request_type = req.get("type").and_then(Value::as_str).unwrap_or("");
    let session = |req: &Value| -> Result<String, BackendError> {
        req.get("session")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| BackendError::bad_request("missing session"))
    };
    let cols = clamp_cols(req.get("cols").and_then(Value::as_u64).unwrap_or(80));
    let rows = clamp_rows(req.get("rows").and_then(Value::as_u64).unwrap_or(24));
    let opt_str = |key: &str| {
        req.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let mapped = match request_type {
        "startChat" => {
            let mut cmd = json!({
                "cmd": "createChat", "host": rq_host,
                "cols": cols, "rows": rows,
                "runtime": opt_str("runtime").unwrap_or_else(|| "pi".into()),
            });
            if let Some(cwd) = opt_str("cwd") {
                cmd["cwd"] = json!(cwd);
            }
            (cmd, "startChat")
        }
        "startShell" => {
            let mut cmd = json!({
                "cmd": "createShell", "host": rq_host,
                "cols": cols, "rows": rows,
            });
            if let Some(cwd) = opt_str("cwd") {
                cmd["cwd"] = json!(cwd);
            }
            (cmd, "startShell")
        }
        "stop" => (
            json!({"cmd": "stopSession", "host": rq_host,
                   "session": session(req)?}),
            "stop",
        ),
        "markViewed" => (
            json!({"cmd": "markViewed", "host": rq_host,
                   "session": session(req)?}),
            "markViewed",
        ),
        "resume" => (
            json!({"cmd": "resumeSession", "host": rq_host,
                   "session": session(req)?, "cols": cols, "rows": rows}),
            "resume",
        ),
        "restart" => (
            json!({"cmd": "restartSession", "host": rq_host,
                   "session": session(req)?, "cols": cols, "rows": rows}),
            "restart",
        ),
        "close" => {
            // Registry deleteChat with kind=shell is the
            // remove-row-entirely path for any session kind.
            (
                json!({"cmd": "deleteChat", "host": rq_host,
                       "session": session(req)?, "kind": "shell"}),
                "archive",
            )
        }
        "rename" => {
            let target = target_session(req)?;
            let name = opt_str("name")
                .ok_or_else(|| BackendError::bad_request("missing name"))?;
            (
                json!({"cmd": "renameSession", "host": rq_host,
                       "session": target, "name": name}),
                "rename",
            )
        }
        "archive" => {
            let target = target_session(req)?;
            (
                json!({"cmd": "archiveSession", "host": rq_host,
                       "session": target}),
                "archive",
            )
        }
        other if known_action_types().contains(&other)
            || matches!(
                other,
                "feed" | "follow" | "unfollow" | "answer" | "post"
            ) =>
        {
            return Ok(None);
        }
        _ => return Ok(None),
    };
    Ok(Some(mapped))
}

/// `target:{kind,id}` for rename/archive. Tab ids equal
/// session ids in this daemon's synthesized overview, so
/// both kinds map; project/mission targets do not exist.
fn target_session(req: &Value) -> Result<String, BackendError> {
    let target = req
        .get("target")
        .ok_or_else(|| BackendError::bad_request("missing target"))?;
    let kind = target.get("kind").and_then(Value::as_str).unwrap_or("");
    let id = target
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BackendError::bad_request("missing target id"))?;
    match kind {
        "session" | "tab" => Ok(id.to_string()),
        _ => Err(BackendError::bad_request(format!(
            "unsupported target kind {kind}"
        ))),
    }
}

/// Decode one queued runtime EVENT frame
/// (`daemon_platform::Frame` encoding:
/// `[len u32 LE][kind][payload]`, kind 7 = EVENT) back to
/// its JSON value. Adapter helper for
/// `register_external_client` receivers.
pub fn decode_runtime_event_frame(bytes: &[u8]) -> Option<Value> {
    if bytes.len() < 5 {
        return None;
    }
    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        as usize;
    if len == 0 || bytes.len() < 4 + len {
        return None;
    }
    if bytes[4] != 7 {
        return None;
    }
    serde_json::from_slice(&bytes[5..4 + len]).ok()
}

// ---------------------------------------------------------------------
// Direct-route accept loop
// ---------------------------------------------------------------------

#[derive(Default, Clone, Copy)]
struct IpCounts {
    open: usize,
    handshaking: usize,
}

/// Accept direct-route channels on an already-bound
/// listener until `stop` is set. The caller binds only
/// filtered LAN/Tailscale addresses (never unspecified —
/// `transport::bind_direct` enforces that); route kind is
/// derived per peer address. Each connection gets its own
/// thread; upgrade gating (path, no Origin, 10 s) is
/// `transport::accept_direct`, per-IP caps are enforced
/// here before any handshake state is allocated.
pub fn serve_direct_listener(
    listener: TcpListener,
    driver: Arc<HostDriver>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    let counts: Arc<Mutex<HashMap<IpAddr, IpCounts>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut consecutive_errors = 0u32;
    loop {
        if stop.load(Ordering::SeqCst) || driver.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (stream, peer) = match listener.accept() {
            Ok(pair) => {
                consecutive_errors = 0;
                pair
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => {
                consecutive_errors += 1;
                if consecutive_errors > 10 {
                    return Err(error);
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let ip = peer.ip();
        {
            let mut map = counts.lock().unwrap();
            let entry = map.entry(ip).or_default();
            if entry.open >= DIRECT_MAX_OPEN_PER_IP
                || entry.handshaking >= DIRECT_MAX_HANDSHAKING_PER_IP
            {
                // Zero bytes back, matching upstream's gate.
                drop(stream);
                continue;
            }
            entry.open += 1;
            entry.handshaking += 1;
        }
        let driver = driver.clone();
        let counts = counts.clone();
        std::thread::spawn(move || {
            let _ = stream.set_nonblocking(false);
            let route = if is_tailscale_addr(&ip.to_string()) {
                RouteKind::Tailscale
            } else {
                RouteKind::Lan
            };
            match accept_direct(stream, Duration::from_secs(10)) {
                Ok(ws) => {
                    {
                        let mut map = counts.lock().unwrap();
                        if let Some(entry) = map.get_mut(&ip) {
                            entry.handshaking =
                                entry.handshaking.saturating_sub(1);
                        }
                    }
                    driver.serve_channel(Box::new(ws), route);
                }
                Err(_) => {
                    let mut map = counts.lock().unwrap();
                    if let Some(entry) = map.get_mut(&ip) {
                        entry.handshaking =
                            entry.handshaking.saturating_sub(1);
                    }
                }
            }
            let mut map = counts.lock().unwrap();
            if let Some(entry) = map.get_mut(&ip) {
                entry.open = entry.open.saturating_sub(1);
                if entry.open == 0 && entry.handshaking == 0 {
                    map.remove(&ip);
                }
            }
        });
    }
}

/// Bind one direct listener (specific address only) and
/// spawn its accept loop.
pub fn spawn_direct_listener(
    addr: SocketAddr,
    driver: Arc<HostDriver>,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<io::Result<()>>, HostError> {
    let listener = bind_direct(addr)?;
    Ok(std::thread::spawn(move || {
        serve_direct_listener(listener, driver, stop)
    }))
}

// ---------------------------------------------------------------------
// Relay-host multiplexing
// ---------------------------------------------------------------------

/// The relay-host socket as the mux loop needs it.
/// Implemented for `transport::WsConnection`; fakes in
/// tests implement it over queues.
pub trait RelayIo: Send {
    fn send_control(&mut self, value: &Value) -> Result<(), HostError>;
    fn send_channel(
        &mut self,
        channel: u32,
        frame: &[u8],
    ) -> Result<(), HostError>;
    fn send_ping(&mut self) -> Result<(), HostError>;
    fn recv_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<RelayHostEvent>, HostError>;
    fn close(&mut self, code: u16, reason: &str);
}

impl RelayIo for WsConnection {
    fn send_control(&mut self, value: &Value) -> Result<(), HostError> {
        WsConnection::send_control(self, value)?;
        Ok(())
    }
    fn send_channel(
        &mut self,
        channel: u32,
        frame: &[u8],
    ) -> Result<(), HostError> {
        self.send_relay_channel(channel, frame)?;
        Ok(())
    }
    fn send_ping(&mut self) -> Result<(), HostError> {
        WsConnection::send_ping(self, &[])?;
        Ok(())
    }
    fn recv_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<RelayHostEvent>, HostError> {
        Ok(self.recv_relay_host_timeout(timeout)?)
    }
    fn close(&mut self, code: u16, reason: &str) {
        let _ = WsConnection::close(self, code, reason);
        let _ = self.flush();
    }
}

/// Hub `welcome` control frame contents, forwarded to the
/// runtime so it can mark enrollment activated and record
/// the account host name (02 §3.2 step 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayWelcome {
    pub host_id: String,
    pub name: String,
    pub account: crate::hub::Account,
}

/// How a relay-host connection ended; the runtime's
/// enrollment/presence machine maps close codes
/// (4001 in-use-elsewhere, 4003 removed, 1012 restart —
/// 02 §3.2) and decides whether to reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayEnd {
    Closed { code: Option<u16>, reason: String },
    Stopped,
    PresenceDead,
    WelcomeTimeout,
    HostIdMismatch { expected: String, got: String },
    Transport(String),
}

enum RelayInternal {
    Outbound { channel: u32, generation: u64, frame: Vec<u8> },
    Done { channel: u32, generation: u64 },
}

/// ChannelIo over the relay mux: inbound frames arrive on
/// a bounded queue from the mux loop, outbound frames go
/// back through it (generation-stamped so a reused channel
/// number never receives a previous session's frames).
struct RelayChannelIo {
    inbound: Receiver<Vec<u8>>,
    internal: SyncSender<RelayInternal>,
    channel: u32,
    generation: u64,
    stop: Arc<AtomicBool>,
}

impl ChannelIo for RelayChannelIo {
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), HostError> {
        let message = RelayInternal::Outbound {
            channel: self.channel,
            generation: self.generation,
            frame: frame.to_vec(),
        };
        // Bounded queue backpressure without wedging the
        // channel thread past a stop request.
        let mut message = message;
        loop {
            match self.internal.try_send(message) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(returned)) => {
                    if self.stop.load(Ordering::SeqCst) {
                        return Err(HostError::Protocol(
                            "relay outbound stopped".into(),
                        ));
                    }
                    message = returned;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(HostError::Protocol("relay loop gone".into()));
                }
            }
        }
    }
    fn recv_timeout(&mut self, timeout: Duration) -> Result<IoEvent, HostError> {
        match self.inbound.recv_timeout(timeout) {
            Ok(frame) => Ok(IoEvent::Frame(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(IoEvent::Timeout),
            Err(RecvTimeoutError::Disconnected) => Ok(IoEvent::Closed),
        }
    }
    fn close(&mut self) {
        // Deliver Done reliably (the mux turns it into
        // closeChannel); the mux either drains its queue
        // or has exited and dropped the receiver.
        let mut message = RelayInternal::Done {
            channel: self.channel,
            generation: self.generation,
        };
        loop {
            match self.internal.try_send(message) {
                Ok(()) => return,
                Err(mpsc::TrySendError::Full(returned)) => {
                    message = returned;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return,
            }
        }
    }
}

struct RelayChannelEntry {
    generation: u64,
    inbound: SyncSender<Vec<u8>>,
}

/// Run one `/relay/host` connection: send control
/// `hello`, await `welcome` (checked against
/// `expected_host_id` when given), then multiplex
/// channels until close/stop/presence death. Channel
/// threads are spawned per `channelOpen`; when a channel
/// ends locally the mux sends `closeChannel`, when the
/// hub closes it the session thread sees its inbound
/// queue disconnect. Presence: idle ping, pong death,
/// and [`HostDriver::request_probe`] handling per 02 §4.1.
pub fn serve_relay_host<R: RelayIo>(
    mut io: R,
    driver: Arc<HostDriver>,
    host_info: &HostInfo,
    expected_host_id: Option<&str>,
    stop: Arc<AtomicBool>,
    welcome_tx: Option<Sender<RelayWelcome>>,
) -> RelayEnd {
    if let Err(error) = io.send_control(&build_control_hello(host_info)) {
        return RelayEnd::Transport(error.to_string());
    }
    let started = Instant::now();
    let mut welcomed = false;
    let mut last_inbound = Instant::now();
    let mut ping_sent_at: Option<Instant> = None;
    let mut probe_deadline: Option<Instant> = None;
    let (internal_tx, internal_rx) =
        mpsc::sync_channel::<RelayInternal>(512);
    let mut channels: HashMap<u32, RelayChannelEntry> = HashMap::new();
    let mut next_generation: u64 = 1;

    let end = loop {
        if stop.load(Ordering::SeqCst) || driver.stop.load(Ordering::SeqCst) {
            break RelayEnd::Stopped;
        }
        if !welcomed && started.elapsed() > driver.config.welcome_timeout {
            break RelayEnd::WelcomeTimeout;
        }
        if driver.probe_requested.swap(false, Ordering::SeqCst) {
            if io.send_ping().is_err() {
                break RelayEnd::PresenceDead;
            }
            ping_sent_at = Some(Instant::now());
            probe_deadline =
                Some(Instant::now() + driver.config.probe_timeout);
        }
        if let Some(deadline) = probe_deadline {
            if Instant::now() > deadline {
                break RelayEnd::PresenceDead;
            }
        } else if let Some(sent) = ping_sent_at {
            if sent.elapsed() > driver.config.pong_timeout {
                break RelayEnd::PresenceDead;
            }
        } else if last_inbound.elapsed() >= driver.config.idle_ping {
            if io.send_ping().is_err() {
                break RelayEnd::PresenceDead;
            }
            ping_sent_at = Some(Instant::now());
        }

        // Drain channel-thread outbound first so terminal
        // output is not stuck behind the recv poll.
        let mut transport_failed: Option<String> = None;
        while let Ok(message) = internal_rx.try_recv() {
            match message {
                RelayInternal::Outbound { channel, generation, frame } => {
                    let current = channels
                        .get(&channel)
                        .map_or(false, |entry| entry.generation == generation);
                    if current {
                        if let Err(error) = io.send_channel(channel, &frame) {
                            transport_failed = Some(error.to_string());
                            break;
                        }
                    }
                }
                RelayInternal::Done { channel, generation } => {
                    let current = channels
                        .get(&channel)
                        .map_or(false, |entry| entry.generation == generation);
                    if current {
                        channels.remove(&channel);
                        let _ = io.send_control(
                            &build_control_close_channel(channel),
                        );
                    }
                }
            }
        }
        if let Some(message) = transport_failed {
            break RelayEnd::Transport(message);
        }

        let event = match io.recv_timeout(Duration::from_millis(5)) {
            Ok(event) => event,
            Err(error) => break RelayEnd::Transport(error.to_string()),
        };
        let Some(event) = event else {
            continue;
        };
        last_inbound = Instant::now();
        ping_sent_at = None;
        probe_deadline = None;
        match event {
            RelayHostEvent::Ping(_) | RelayHostEvent::Pong(_) => {}
            RelayHostEvent::Close { code, reason } => {
                break RelayEnd::Closed { code, reason };
            }
            RelayHostEvent::Control(text) => {
                let Ok(control) = parse_control_frame(&text) else {
                    continue;
                };
                match control {
                    ControlFrame::Welcome { host_id, name, account } => {
                        if let Some(expected) = expected_host_id {
                            if expected != host_id {
                                break RelayEnd::HostIdMismatch {
                                    expected: expected.to_string(),
                                    got: host_id,
                                };
                            }
                        }
                        welcomed = true;
                        if let Some(tx) = &welcome_tx {
                            let _ = tx.send(RelayWelcome {
                                host_id,
                                name,
                                account,
                            });
                        }
                    }
                    ControlFrame::ChannelOpen { channel } => {
                        if channels.contains_key(&channel) {
                            // Duplicate open for a live
                            // channel: keep the existing
                            // session (idempotent) rather
                            // than injecting a reject into
                            // its stream.
                            continue;
                        }
                        if driver.active_channels(RouteKind::Relay)
                            >= driver.config.max_channels_per_pool
                        {
                            let reject = encode_channel_frame(
                                ChannelFrameKind::Reject,
                                RejectReason::Busy.as_str().as_bytes(),
                            )
                            .expect("reject frame");
                            let _ = io.send_channel(channel, &reject);
                            let _ = io.send_control(
                                &build_control_close_channel(channel),
                            );
                            continue;
                        }
                        let generation = next_generation;
                        next_generation += 1;
                        let (inbound_tx, inbound_rx) =
                            mpsc::sync_channel::<Vec<u8>>(256);
                        channels.insert(
                            channel,
                            RelayChannelEntry {
                                generation,
                                inbound: inbound_tx,
                            },
                        );
                        let channel_io = RelayChannelIo {
                            inbound: inbound_rx,
                            internal: internal_tx.clone(),
                            channel,
                            generation,
                            stop: driver.stop.clone(),
                        };
                        let channel_driver = driver.clone();
                        std::thread::spawn(move || {
                            channel_driver.serve_channel(
                                Box::new(channel_io),
                                RouteKind::Relay,
                            );
                        });
                    }
                    ControlFrame::ChannelClosed { channel } => {
                        // Dropping the sender disconnects the
                        // session thread's inbound queue; its
                        // Done then finds no entry and does
                        // not echo closeChannel.
                        channels.remove(&channel);
                    }
                    ControlFrame::Hello { .. }
                    | ControlFrame::CloseChannel { .. }
                    | ControlFrame::Unknown { .. } => {}
                }
            }
            RelayHostEvent::Channel { channel, frame } => {
                match channels.get(&channel) {
                    Some(entry) => {
                        if entry.inbound.try_send(frame).is_err() {
                            // Stalled/full channel queue:
                            // close just this channel.
                            channels.remove(&channel);
                            let _ = io.send_control(
                                &build_control_close_channel(channel),
                            );
                        }
                    }
                    None => {
                        let _ = io.send_control(
                            &build_control_close_channel(channel),
                        );
                    }
                }
            }
        }
    };

    // Dropping inbound senders ends every channel thread.
    drop(channels);
    match &end {
        RelayEnd::Stopped => io.close(1001, "going away"),
        RelayEnd::Closed { .. } => {}
        _ => io.close(1000, ""),
    }
    end
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{
        generate_static_keypair, random_sid, StaticKeypair,
    };
    use crate::daemon::{Preset, Registry};
    use crate::hub::Hello;
    use crate::transport::{connect_direct, TransportConfig};

    // ---- fake backend over a real Registry ----

    struct FakeState {
        registry: Registry,
        effects: Vec<String>,
        inputs: Vec<(String, Vec<u8>)>,
        commands: Vec<String>,
        queued_events: VecDeque<Value>,
        opened: usize,
    }

    struct FakeBackend {
        state: Arc<Mutex<FakeState>>,
    }
    struct FakeChannel {
        state: Arc<Mutex<FakeState>>,
    }

    impl HostBackend for FakeBackend {
        fn open_channel(
            &self,
            _peer: &PeerInfo,
        ) -> Result<Box<dyn HostChannel>, BackendError> {
            self.state.lock().unwrap().opened += 1;
            Ok(Box::new(FakeChannel { state: self.state.clone() }))
        }
    }

    impl HostChannel for FakeChannel {
        fn overview(&mut self) -> Result<Value, BackendError> {
            Ok(self.state.lock().unwrap().registry.overview())
        }
        fn catalog(&mut self) -> Result<Value, BackendError> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .registry
                .catalog(|preset| preset.name != "pi"))
        }
        fn command(&mut self, cmd: &Value) -> Result<Vec<Value>, BackendError> {
            let mut state = self.state.lock().unwrap();
            state
                .commands
                .push(cmd["cmd"].as_str().unwrap_or("").to_string());
            let outcome = state.registry.handle_command(cmd);
            for effect in &outcome.effects {
                state.effects.push(format!("{effect:?}"));
            }
            Ok(outcome.events)
        }
        fn input(
            &mut self,
            session: &str,
            data: &[u8],
        ) -> Result<(), BackendError> {
            self.state
                .lock()
                .unwrap()
                .inputs
                .push((session.to_string(), data.to_vec()));
            Ok(())
        }
        fn poll_events(&mut self) -> Vec<Value> {
            self.state
                .lock()
                .unwrap()
                .queued_events
                .drain(..)
                .collect()
        }
    }

    fn fake_state() -> Arc<Mutex<FakeState>> {
        let mut registry = Registry::new("local");
        let preset = Preset::cmd();
        registry
            .create_session_with_id(
                "s1".into(),
                &preset,
                Some("shell one"),
                80,
                24,
            )
            .unwrap();
        registry.push_output("s1", b"hello terminal\r\n");
        Arc::new(Mutex::new(FakeState {
            registry,
            effects: Vec::new(),
            inputs: Vec::new(),
            commands: Vec::new(),
            queued_events: VecDeque::new(),
            opened: 0,
        }))
    }

    // ---- in-memory channel transport ----

    struct FakeIo {
        inbound: Receiver<Vec<u8>>,
        outbound: SyncSender<Vec<u8>>,
    }
    impl ChannelIo for FakeIo {
        fn send_frame(&mut self, frame: &[u8]) -> Result<(), HostError> {
            self.outbound
                .send(frame.to_vec())
                .map_err(|_| HostError::Protocol("fake closed".into()))
        }
        fn recv_timeout(
            &mut self,
            timeout: Duration,
        ) -> Result<IoEvent, HostError> {
            match self.inbound.recv_timeout(timeout) {
                Ok(frame) => Ok(IoEvent::Frame(frame)),
                Err(RecvTimeoutError::Timeout) => Ok(IoEvent::Timeout),
                Err(RecvTimeoutError::Disconnected) => Ok(IoEvent::Closed),
            }
        }
    }

    struct Harness {
        driver: Arc<HostDriver>,
        trust: Arc<MemoryTrustStore>,
        state: Arc<Mutex<FakeState>>,
        host_key: StaticKeypair,
        stop: Arc<AtomicBool>,
    }

    fn harness() -> Harness {
        let host_key = generate_static_keypair().unwrap();
        let mut config =
            HostConfig::new(*host_key.private, "test-host");
        config.tick = Duration::from_millis(5);
        config.pacing_window_bytes = 16 * 1024 * 1024;
        config.idle_ping = Duration::from_secs(60);
        let trust = Arc::new(MemoryTrustStore::new());
        let state = fake_state();
        let backend = Arc::new(FakeBackend { state: state.clone() });
        let stop = Arc::new(AtomicBool::new(false));
        let driver = HostDriver::new(
            config,
            backend,
            trust.clone(),
            stop.clone(),
        );
        Harness { driver, trust, state, host_key, stop }
    }

    /// Spawn serve_channel on a fake pipe; returns the
    /// client ends (send frames, receive frames).
    fn spawn_channel(
        harness: &Harness,
        route: RouteKind,
    ) -> (SyncSender<Vec<u8>>, Receiver<Vec<u8>>) {
        let (to_host_tx, to_host_rx) = mpsc::sync_channel(256);
        let (to_client_tx, to_client_rx) = mpsc::sync_channel(256);
        let driver = harness.driver.clone();
        std::thread::spawn(move || {
            driver.serve_channel(
                Box::new(FakeIo {
                    inbound: to_host_rx,
                    outbound: to_client_tx,
                }),
                route,
            );
        });
        (to_host_tx, to_client_rx)
    }

    fn recv_frame(rx: &Receiver<Vec<u8>>) -> Vec<u8> {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("frame within 5s")
    }

    /// Minimal companion client over frame queues.
    struct Client {
        tx: SyncSender<Vec<u8>>,
        rx: Receiver<Vec<u8>>,
        cipher: NoiseTransport,
        reassembler: RecordReassembler,
        pending: VecDeque<Value>,
        next_id: u64,
    }

    impl Client {
        fn send_message(&mut self, value: &Value) {
            let bytes = serde_json::to_vec(value).unwrap();
            for record in fragment_message(&bytes).unwrap() {
                let sealed = self.cipher.seal(&record).unwrap();
                let frame =
                    encode_channel_frame(ChannelFrameKind::Data, &sealed)
                        .unwrap();
                self.tx.send(frame).unwrap();
            }
        }
        #[allow(dead_code)]
        fn recv_message(&mut self) -> Value {
            if let Some(value) = self.pending.pop_front() {
                return value;
            }
            self.recv_wire_message()
        }
        fn recv_wire_message(&mut self) -> Value {
            loop {
                let frame = recv_frame(&self.rx);
                let (kind, body) = decode_channel_frame(&frame).unwrap();
                assert_eq!(kind, ChannelFrameKind::Data, "expected data");
                let record = self.cipher.open(body).unwrap();
                if RecordReassembler::credit_delta(&record).is_some() {
                    continue;
                }
                if let Some(message) =
                    self.reassembler.feed(&record).unwrap()
                {
                    return serde_json::from_slice(&message).unwrap();
                }
            }
        }
        /// Receive until a message of `want_type` (and id,
        /// when given) arrives; earlier pushes are queued.
        fn recv_until(&mut self, want_type: &str, id: Option<u64>) -> Value {
            if let Some(index) = self.pending.iter().position(|message| {
                message["type"].as_str() == Some(want_type)
                    && id.map_or(true, |want| {
                        message["id"].as_u64() == Some(want)
                    })
            }) {
                return self.pending.remove(index).expect("index checked");
            }
            for _ in 0..64 {
                let message = self.recv_wire_message();
                let matches = message["type"].as_str() == Some(want_type)
                    && id.map_or(true, |want| {
                        message["id"].as_u64() == Some(want)
                    });
                if matches {
                    return message;
                }
                self.pending.push_back(message);
            }
            panic!("no {want_type} message arrived");
        }
        fn request(&mut self, mut value: Value) -> (u64, Value) {
            self.next_id += 1;
            let id = self.next_id;
            value["id"] = json!(id);
            self.send_message(&value);
            (id, value)
        }
        fn hello(&mut self) -> Value {
            self.send_message(&Hello::runner15("test").to_json());
            self.recv_until("welcome", None)
        }
    }

    fn ik_client(
        harness: &Harness,
        route: RouteKind,
        client_key: &StaticKeypair,
    ) -> Client {
        let (tx, rx) = spawn_channel(harness, route);
        let mut noise = NoiseSession::ik_initiator(
            &client_key.private,
            &harness.host_key.public,
        )
        .unwrap();
        let msg1 = noise.write_message(&[]).unwrap();
        tx.send(
            encode_channel_frame(ChannelFrameKind::Connect, &msg1).unwrap(),
        )
        .unwrap();
        let frame = recv_frame(&rx);
        let (kind, body) = decode_channel_frame(&frame).unwrap();
        assert_eq!(kind, ChannelFrameKind::Accept);
        noise.read_message(body).unwrap();
        let cipher = noise.into_transport().unwrap();
        Client {
            tx,
            rx,
            cipher,
            reassembler: RecordReassembler::new(),
            pending: VecDeque::new(),
            next_id: 0,
        }
    }

    #[test]
    fn ik_session_overview_attach_input_actions() {
        let harness = harness();
        let client_key = generate_static_keypair().unwrap();
        harness.trust.trust(client_key.public, "phone");
        let mut client = ik_client(&harness, RouteKind::Lan, &client_key);
        let welcome = client.hello();
        assert_eq!(welcome["version"], json!(1));
        assert_eq!(welcome["name"], json!("test-host"));
        let features: Vec<&str> = welcome["features"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(features.contains(&"attach"));
        assert!(features.contains(&"catalog"));
        assert!(!features.contains(&"terminalResume"));
        assert!(!features.contains(&"feed"));

        // Catalog: official shape, pi/cmd runtimes with
        // the fake availability probe (pi unavailable).
        let (id, _) = client.request(json!({"type": "catalog"}));
        let result = client.recv_until("result", Some(id));
        let catalog = &result["result"];
        assert_eq!(catalog["roles"], json!([]));
        assert_eq!(catalog["accounts"], json!([]));
        assert_eq!(catalog["activeAccount"], json!(""));
        assert_eq!(catalog["crews"], json!([]));
        assert_eq!(catalog["projects"], json!([]));
        assert_eq!(catalog["recentFolders"], json!([]));
        let runtimes = catalog["runtimes"].as_array().unwrap();
        let by_name = |name: &str| {
            runtimes
                .iter()
                .find(|r| r["name"] == json!(name))
                .unwrap_or_else(|| panic!("runtime {name} in catalog"))
        };
        assert_eq!(by_name("pi")["available"], json!(false));
        assert_eq!(by_name("pi")["enabled"], json!(true));
        assert_eq!(by_name("pi")["nativeFork"], json!(false));
        assert_eq!(by_name("pi")["models"], json!([]));
        assert_eq!(by_name("cmd")["available"], json!(true));
        assert_eq!(by_name("cmd")["enabled"], json!(true));

        let (id, _) = client.request(json!({"type": "overview"}));
        let result = client.recv_until("result", Some(id));
        assert!(result["result"]["sessions"].get("s1").is_some());

        let (id, _) = client.request(json!({
            "type": "attach", "session": "s1", "cols": 100, "rows": 30,
            "control": "take", "history": null,
        }));
        let snapshot = client.recv_until("snapshot", None);
        let data = b64_decode(snapshot["data"].as_str().unwrap()).unwrap();
        assert_eq!(data, b"hello terminal\r\n");
        let resized = client.recv_until("resized", None);
        assert_eq!(resized["controller"]["kind"], json!("you"));
        assert_eq!(resized["cols"], json!(100));
        client.recv_until("result", Some(id));

        let (id, _) = client.request(json!({
            "type": "input", "session": "s1",
            "data": b64_encode(b"ls\r"),
        }));
        client.recv_until("result", Some(id));
        assert_eq!(
            harness.state.lock().unwrap().inputs,
            vec![("s1".to_string(), b"ls\r".to_vec())]
        );

        // Async output push reaches the attached channel.
        harness.state.lock().unwrap().queued_events.push_back(json!({
            "event": "output", "host": "local", "session": "s1",
            "seq": 9, "data": b64_encode(b"out!"),
        }));
        let output = client.recv_until("output", None);
        assert_eq!(
            b64_decode(output["data"].as_str().unwrap()).unwrap(),
            b"out!"
        );

        let (id, _) = client.request(json!({
            "type": "startShell", "cols": 80, "rows": 24,
        }));
        let result = client.recv_until("result", Some(id));
        assert!(result["result"]["session"].as_str().is_some());
        // Overview push follows the action.
        client.recv_until("overview", None);

        let (id, _) = client.request(json!({"type": "ping"}));
        client.recv_until("pong", Some(id));

        let (id, _) = client.request(json!({"type": "feed", "mission": "m"}));
        let error = client.recv_until("error", Some(id));
        assert_eq!(error["code"], json!("unknownRequest"));

        let (id, _) = client.request(json!({
            "type": "input", "session": "nope", "data": b64_encode(b"x"),
        }));
        let error = client.recv_until("error", Some(id));
        assert_eq!(error["code"], json!("failed"));

        harness.stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn ik_untrusted_device_rejected() {
        let harness = harness();
        let client_key = generate_static_keypair().unwrap();
        let (tx, rx) = spawn_channel(&harness, RouteKind::Relay);
        let mut noise = NoiseSession::ik_initiator(
            &client_key.private,
            &harness.host_key.public,
        )
        .unwrap();
        let msg1 = noise.write_message(&[]).unwrap();
        tx.send(
            encode_channel_frame(ChannelFrameKind::Connect, &msg1).unwrap(),
        )
        .unwrap();
        let frame = recv_frame(&rx);
        let (kind, body) = decode_channel_frame(&frame).unwrap();
        assert_eq!(kind, ChannelFrameKind::Reject);
        assert_eq!(body, b"unknownDevice");
        assert_eq!(harness.state.lock().unwrap().opened, 0);
    }

    /// Run the client half of XXpsk3 pairing; returns the
    /// transport cipher or the reject reason body.
    fn pair_client(
        harness: &Harness,
        route: RouteKind,
        mode: PairMode,
        secret: &str,
        client_key: &StaticKeypair,
    ) -> Result<Client, String> {
        let (tx, rx) = spawn_channel(harness, route);
        let sid = random_sid().unwrap();
        let cpace = RistrettoCpace::initiator();
        let (party, ya) =
            cpace.start(secret.as_bytes(), mode.prologue(), &sid).unwrap();
        let mut noise =
            NoiseSession::xxpsk3_initiator(&client_key.private, mode)
                .unwrap();
        let msg1 = noise.write_message(&[]).unwrap();
        let mut opener = Vec::new();
        opener.extend_from_slice(&sid);
        opener.extend_from_slice(&ya);
        opener.extend_from_slice(&msg1);
        tx.send(
            encode_channel_frame(mode.opener_kind(), &opener).unwrap(),
        )
        .unwrap();
        let frame = recv_frame(&rx);
        let (kind, body) = decode_channel_frame(&frame).unwrap();
        if kind == ChannelFrameKind::Reject {
            return Err(String::from_utf8_lossy(body).into_owned());
        }
        assert_eq!(kind, ChannelFrameKind::PairReply);
        let yb: [u8; 32] = body[..32].try_into().unwrap();
        noise.read_message(&body[32..]).unwrap();
        // Fingerprint gate before proving the secret.
        assert_eq!(
            fingerprint_of(&noise.remote_static().unwrap()),
            fingerprint_of(&harness.host_key.public)
        );
        let isk = cpace.finish(party, &yb).unwrap();
        noise.set_psk_from_isk(&isk).unwrap();
        let payload = serde_json::to_vec(&json!({"name": "boss phone"}))
            .unwrap();
        let msg3 = noise.write_message(&payload).unwrap();
        tx.send(
            encode_channel_frame(ChannelFrameKind::PairFinish, &msg3)
                .unwrap(),
        )
        .unwrap();
        // A reject may still arrive instead of transport
        // (wrong secret); callers that expect one read it
        // from the client queue directly.
        let cipher = noise.into_transport().unwrap();
        Ok(Client {
            tx,
            rx,
            cipher,
            reassembler: RecordReassembler::new(),
            pending: VecDeque::new(),
            next_id: 0,
        })
    }

    #[test]
    fn link_pairing_direct_then_hello() {
        let harness = harness();
        harness
            .trust
            .open_pairing_window("link-secret-0123456789".into(), now_secs());
        let client_key = generate_static_keypair().unwrap();
        let mut client = pair_client(
            &harness,
            RouteKind::Lan,
            PairMode::Link,
            "link-secret-0123456789",
            &client_key,
        )
        .unwrap();
        let welcome = client.hello();
        assert_eq!(welcome["name"], json!("test-host"));
        assert!(harness.trust.is_trusted(&client_key.public));
        assert_eq!(
            harness.trust.device_name(&client_key.public).as_deref(),
            Some("boss phone")
        );
        // Window consumed: a second link attempt is refused.
        let other_key = generate_static_keypair().unwrap();
        let rejected = pair_client(
            &harness,
            RouteKind::Lan,
            PairMode::Link,
            "link-secret-0123456789",
            &other_key,
        );
        assert_eq!(rejected.err().as_deref(), Some("badHandshake"));
        harness.stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn wrong_link_secret_rejected_and_counted() {
        let harness = harness();
        harness
            .trust
            .open_pairing_window("right-secret".into(), now_secs());
        let client_key = generate_static_keypair().unwrap();
        let mut client = pair_client(
            &harness,
            RouteKind::Lan,
            PairMode::Link,
            "wrong-secret",
            &client_key,
        )
        .unwrap();
        let frame = recv_frame(&client.rx);
        let (kind, body) = decode_channel_frame(&frame).unwrap();
        assert_eq!(kind, ChannelFrameKind::Reject);
        assert_eq!(body, b"wrongPin");
        assert!(!harness.trust.is_trusted(&client_key.public));
        let _ = &mut client;
    }

    #[test]
    fn pin_pairing_relay_only() {
        let harness = harness();
        harness.trust.set_pin(Some("123456".into()));
        let client_key = generate_static_keypair().unwrap();
        // Direct PIN opener: badHandshake, no failure counted.
        let rejected = pair_client(
            &harness,
            RouteKind::Lan,
            PairMode::Pin,
            "123456",
            &client_key,
        );
        assert_eq!(rejected.err().as_deref(), Some("badHandshake"));
        // Same PIN over relay pairs fine (proving the direct
        // attempt did not lock or consume anything).
        let mut client = pair_client(
            &harness,
            RouteKind::Relay,
            PairMode::Pin,
            "123456",
            &client_key,
        )
        .unwrap();
        client.hello();
        assert!(harness.trust.is_trusted(&client_key.public));
        harness.stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn controller_arbitration_between_channels() {
        let harness = harness();
        let key_a = generate_static_keypair().unwrap();
        let key_b = generate_static_keypair().unwrap();
        harness.trust.trust(key_a.public, "a");
        harness.trust.trust(key_b.public, "b");
        let mut a = ik_client(&harness, RouteKind::Lan, &key_a);
        let mut b = ik_client(&harness, RouteKind::Lan, &key_b);
        a.hello();
        b.hello();
        let (id, _) = a.request(json!({
            "type": "attach", "session": "s1", "cols": 100, "rows": 30,
            "control": "take", "history": null,
        }));
        a.recv_until("snapshot", None);
        let resized = a.recv_until("resized", None);
        assert_eq!(resized["controller"]["kind"], json!("you"));
        a.recv_until("result", Some(id));
        let (id, _) = b.request(json!({
            "type": "attach", "session": "s1", "cols": 60, "rows": 20,
            "control": "ifFree", "history": null,
        }));
        let resized = b.recv_until("resized", None);
        assert_eq!(resized["controller"]["kind"], json!("browser"));
        assert_eq!(resized["cols"], json!(100));
        b.recv_until("result", Some(id));

        // Non-controller input and viewport do not apply.
        let (id, _) = b.request(json!({
            "type": "input", "session": "s1", "data": b64_encode(b"x"),
        }));
        let error = b.recv_until("error", Some(id));
        assert_eq!(error["code"], json!("failed"));
        let resizes_before = harness
            .state
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|cmd| *cmd == "resize" || *cmd == "takeControl")
            .count();
        let (id, _) = b.request(json!({
            "type": "viewport", "session": "s1", "cols": 60, "rows": 20,
        }));
        b.recv_until("result", Some(id));
        let resizes_after = harness
            .state
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|cmd| *cmd == "resize" || *cmd == "takeControl")
            .count();
        assert_eq!(resizes_before, resizes_after);

        // B takes control; A is notified and loses input.
        let (id, _) = b.request(json!({
            "type": "takeControl", "session": "s1", "cols": 60, "rows": 20,
        }));
        b.recv_until("result", Some(id));
        let resized = a.recv_until("resized", None);
        assert_eq!(resized["controller"]["kind"], json!("browser"));
        assert_eq!(resized["cols"], json!(60));
        let (id, _) = a.request(json!({
            "type": "input", "session": "s1", "data": b64_encode(b"y"),
        }));
        let error = a.recv_until("error", Some(id));
        assert_eq!(error["code"], json!("failed"));

        // B detaches; A sees control released, then can
        // take control again.
        let (id, _) = b.request(json!({"type": "detach", "session": "s1"}));
        b.recv_until("result", Some(id));
        let resized = a.recv_until("resized", None);
        assert_eq!(resized["controller"]["kind"], json!("none"));
        let (id, _) = a.request(json!({
            "type": "takeControl", "session": "s1", "cols": 100, "rows": 30,
        }));
        let resized = a.recv_until("resized", None);
        assert_eq!(resized["controller"]["kind"], json!("you"));
        a.recv_until("result", Some(id));
        harness.stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn unsupported_version_hello() {
        let harness = harness();
        let client_key = generate_static_keypair().unwrap();
        harness.trust.trust(client_key.public, "phone");
        let mut client = ik_client(&harness, RouteKind::Lan, &client_key);
        client.send_message(&json!({
            "type": "hello", "versions": [2],
            "client": "ios", "build": "x",
        }));
        let error = client.recv_until("error", None);
        assert_eq!(error["code"], json!("unsupportedVersion"));
        assert_eq!(harness.state.lock().unwrap().opened, 0);
    }

    #[test]
    fn action_mapping_shapes() {
        let (cmd, tag) = companion_action_to_rq(
            &json!({"type": "startChat", "runtime": "pi", "cwd": "C:/work",
                    "cols": 100, "rows": 30}),
            "local",
        )
        .unwrap()
        .unwrap();
        assert_eq!(tag, "startChat");
        assert_eq!(cmd["cmd"], json!("createChat"));
        assert_eq!(cmd["cwd"], json!("C:/work"));

        let (cmd, _) = companion_action_to_rq(
            &json!({"type": "archive",
                    "target": {"kind": "session", "id": "s1"}}),
            "local",
        )
        .unwrap()
        .unwrap();
        assert_eq!(cmd["cmd"], json!("archiveSession"));

        assert!(companion_action_to_rq(
            &json!({"type": "fork", "session": "s1", "cols": 80, "rows": 24}),
            "local",
        )
        .unwrap()
        .is_none());
        assert!(companion_action_to_rq(
            &json!({"type": "rename",
                    "target": {"kind": "project", "id": "p"}, "name": "x"}),
            "local",
        )
        .is_err());
    }

    #[test]
    fn snapshot_chunking_and_truncation() {
        let big = vec![b'x'; TERMINAL_CHUNK_BYTES * 2 + 10];
        let snapshot = json!({
            "event": "snapshot", "session": "s1", "seq": 3,
            "cols": 80, "rows": 24, "data": b64_encode(&big),
        });
        let messages = snapshot_messages(&snapshot, 1024 * 1024, None, None);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["more"], json!(true));
        assert_eq!(messages[2]["more"], json!(false));
        let total: usize = messages
            .iter()
            .map(|m| b64_decode(m["data"].as_str().unwrap()).unwrap().len())
            .sum();
        assert_eq!(total, big.len());

        let truncated = snapshot_messages(&snapshot, 1000, None, None);
        let total: usize = truncated
            .iter()
            .map(|m| b64_decode(m["data"].as_str().unwrap()).unwrap().len())
            .sum();
        assert!(total <= 1000);
    }

    #[test]
    fn runtime_event_frame_decode() {
        let payload = serde_json::to_vec(&json!({"event": "overview"}))
            .unwrap();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&((payload.len() + 1) as u32).to_le_bytes());
        bytes.push(7);
        bytes.extend_from_slice(&payload);
        assert_eq!(
            decode_runtime_event_frame(&bytes),
            Some(json!({"event": "overview"}))
        );
        assert_eq!(decode_runtime_event_frame(&bytes[..4]), None);
    }

    // ---- relay mux over a fake RelayIo ----

    struct FakeRelayIo {
        inbound: Receiver<RelayHostEvent>,
        outbound: SyncSender<FakeRelayOut>,
    }
    #[derive(Debug)]
    enum FakeRelayOut {
        Control(Value),
        Channel(u32, Vec<u8>),
        Ping,
        Close(#[allow(dead_code)] u16),
    }
    impl RelayIo for FakeRelayIo {
        fn send_control(&mut self, value: &Value) -> Result<(), HostError> {
            self.outbound
                .send(FakeRelayOut::Control(value.clone()))
                .map_err(|_| HostError::Protocol("fake relay closed".into()))
        }
        fn send_channel(
            &mut self,
            channel: u32,
            frame: &[u8],
        ) -> Result<(), HostError> {
            self.outbound
                .send(FakeRelayOut::Channel(channel, frame.to_vec()))
                .map_err(|_| HostError::Protocol("fake relay closed".into()))
        }
        fn send_ping(&mut self) -> Result<(), HostError> {
            self.outbound
                .send(FakeRelayOut::Ping)
                .map_err(|_| HostError::Protocol("fake relay closed".into()))
        }
        fn recv_timeout(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<RelayHostEvent>, HostError> {
            match self.inbound.recv_timeout(timeout) {
                Ok(event) => Ok(Some(event)),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    Ok(Some(RelayHostEvent::Close {
                        code: None,
                        reason: String::new(),
                    }))
                }
            }
        }
        fn close(&mut self, code: u16, _reason: &str) {
            let _ = self.outbound.send(FakeRelayOut::Close(code));
        }
    }

    #[test]
    fn relay_mux_open_dispatch_close() {
        let harness = harness();
        let client_key = generate_static_keypair().unwrap();
        harness.trust.trust(client_key.public, "phone");
        let (inbound_tx, inbound_rx) = mpsc::channel();
        let (outbound_tx, outbound_rx) = mpsc::sync_channel(256);
        let (welcome_tx, welcome_rx) = mpsc::channel();
        let relay_stop = Arc::new(AtomicBool::new(false));
        let driver = harness.driver.clone();
        let host_info = HostInfo {
            hostname: "test-host".into(),
            platform: "windows".into(),
            arch: "x86_64".into(),
            os_version: "10".into(),
            runner_version: "0.0.0".into(),
        };
        let relay_thread = {
            let relay_stop = relay_stop.clone();
            std::thread::spawn(move || {
                serve_relay_host(
                    FakeRelayIo {
                        inbound: inbound_rx,
                        outbound: outbound_tx,
                    },
                    driver,
                    &host_info,
                    Some("42"),
                    relay_stop,
                    Some(welcome_tx),
                )
            })
        };
        // Control hello first.
        match outbound_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            FakeRelayOut::Control(value) => {
                assert_eq!(value["type"], json!("hello"));
                assert_eq!(value["features"], json!(["channels"]));
            }
            other => panic!("expected control hello, got {other:?}"),
        }
        inbound_tx
            .send(RelayHostEvent::Control(
                json!({
                    "type": "welcome", "hostId": "42", "name": "test-host",
                    "account": {"username": "boss", "displayName": "boss"},
                })
                .to_string(),
            ))
            .unwrap();
        let welcome = welcome_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(welcome.host_id, "42");

        inbound_tx
            .send(RelayHostEvent::Control(
                json!({"type": "channelOpen", "channel": 7}).to_string(),
            ))
            .unwrap();
        // Client IK over channel 7.
        let mut noise = NoiseSession::ik_initiator(
            &client_key.private,
            &harness.host_key.public,
        )
        .unwrap();
        let msg1 = noise.write_message(&[]).unwrap();
        inbound_tx
            .send(RelayHostEvent::Channel {
                channel: 7,
                frame: encode_channel_frame(ChannelFrameKind::Connect, &msg1)
                    .unwrap(),
            })
            .unwrap();
        let accept = loop {
            match outbound_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                FakeRelayOut::Channel(7, frame) => break frame,
                other => panic!("expected channel frame, got {other:?}"),
            }
        };
        let (kind, body) = decode_channel_frame(&accept).unwrap();
        assert_eq!(kind, ChannelFrameKind::Accept);
        noise.read_message(body).unwrap();
        let cipher = noise.into_transport().unwrap();

        // Bridge the relay queues into a Client.
        let (client_tx, client_rx) = mpsc::sync_channel::<Vec<u8>>(256);
        let inbound_bridge = inbound_tx.clone();
        std::thread::spawn(move || {
            while let Ok(frame) = client_rx.recv() {
                if inbound_bridge
                    .send(RelayHostEvent::Channel { channel: 7, frame })
                    .is_err()
                {
                    break;
                }
            }
        });
        let (frames_tx, frames_rx) = mpsc::sync_channel::<Vec<u8>>(256);
        std::thread::spawn(move || {
            while let Ok(out) = outbound_rx.recv() {
                if let FakeRelayOut::Channel(7, frame) = out {
                    if frames_tx.send(frame).is_err() {
                        break;
                    }
                }
            }
        });
        let mut client = Client {
            tx: client_tx,
            rx: frames_rx,
            cipher,
            reassembler: RecordReassembler::new(),
            pending: VecDeque::new(),
            next_id: 0,
        };
        client.hello();
        let (id, _) = client.request(json!({"type": "overview"}));
        let result = client.recv_until("result", Some(id));
        assert!(result["result"]["sessions"].get("s1").is_some());

        // Hub closes the channel; relay stops cleanly.
        inbound_tx
            .send(RelayHostEvent::Control(
                json!({"type": "channelClosed", "channel": 7}).to_string(),
            ))
            .unwrap();
        relay_stop.store(true, Ordering::SeqCst);
        assert_eq!(relay_thread.join().unwrap(), RelayEnd::Stopped);
        harness.stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn direct_listener_loopback_end_to_end() {
        let harness = harness();
        let client_key = generate_static_keypair().unwrap();
        harness.trust.trust(client_key.public, "phone");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let direct_stop = Arc::new(AtomicBool::new(false));
        let driver = harness.driver.clone();
        let thread = {
            let direct_stop = direct_stop.clone();
            std::thread::spawn(move || {
                serve_direct_listener(listener, driver, direct_stop)
            })
        };
        let ws = connect_direct(
            &TransportConfig::default(),
            addr,
            Duration::from_secs(5),
        )
        .unwrap();
        // Drive the client over the real socket via queues.
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
        let (frames_tx, frames_rx) = mpsc::sync_channel::<Vec<u8>>(256);
        std::thread::spawn(move || {
            let mut ws = ws;
            loop {
                match ws.recv_timeout(Duration::from_millis(20)) {
                    Ok(Some(WsEvent::Binary(frame))) => {
                        if frames_tx.send(frame).is_err() {
                            break;
                        }
                    }
                    Ok(Some(WsEvent::Close { .. })) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                while let Ok(frame) = rx.try_recv() {
                    if ws.send_binary(&frame).is_err() {
                        return;
                    }
                }
            }
        });
        let mut noise = NoiseSession::ik_initiator(
            &client_key.private,
            &harness.host_key.public,
        )
        .unwrap();
        let msg1 = noise.write_message(&[]).unwrap();
        tx.send(
            encode_channel_frame(ChannelFrameKind::Connect, &msg1).unwrap(),
        )
        .unwrap();
        let frame = recv_frame(&frames_rx);
        let (kind, body) = decode_channel_frame(&frame).unwrap();
        assert_eq!(kind, ChannelFrameKind::Accept);
        noise.read_message(body).unwrap();
        let mut client = Client {
            tx,
            rx: frames_rx,
            cipher: noise.into_transport().unwrap(),
            reassembler: RecordReassembler::new(),
            pending: VecDeque::new(),
            next_id: 0,
        };
        client.hello();
        let (id, _) = client.request(json!({"type": "overview"}));
        client.recv_until("result", Some(id));
        direct_stop.store(true, Ordering::SeqCst);
        harness.stop.store(true, Ordering::SeqCst);
        thread.join().unwrap().unwrap();
    }
}
