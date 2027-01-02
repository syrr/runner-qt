//! P1/P2 wiring: adapt daemon Runtime + IdentityStore to
//! the companion_host driver (direct listener, then relay
//! host loop with reconnect) and to the companion_client
//! driver (own_remote.rs) serving remote hosts.
//!
//! The daemon is the identity store's single owner: host
//! and client share one `Arc<Mutex<IdentityStore>>`, and
//! the GUI never opens it. Companion host is opt-in via
//! persisted settings (state companion_enabled /
//! companion_direct, Settings -> 账户, default off); env
//! still overrides: RQ_COMPANION=1 forces on, =0 forces
//! off, RQ_COMPANION_DIRECT=ip:port overrides the direct
//! address (empty clears it), RQ_IDENTITY_DIR overrides
//! store dir. The remote client starts when the persisted
//! remote_backend is `own`, and at runtime via the
//! `setRemoteBackend` daemon command (controller installed
//! here unconditionally, so a later switch works even
//! when both were off at daemon start; the store itself
//! opens lazily on first use).
//!
//! Enrollment (P1): the `enrollment*` daemon commands
//! (Settings -> 账户 -> 自有身份注册） drive the hub
//! device-code flow here, in the daemon, because it owns
//! the identity store. Nothing enrolls automatically:
//! identity creation, StartEnrollment and polling happen
//! only after an explicit `enrollmentStart`. State
//! changes broadcast as `enrollment` events carrying the
//! user code / verification URL / account metadata --
//! never the device code or the credential, which stay
//! inside this process (device code) and the identity
//! store (credential). The approved enrollment persists
//! paused until the user confirms the account, so the
//! relay host loop cannot come online pre-confirmation.
use crate::companion_host::*;
use crate::daemon_runtime::Runtime;
use crate::hub::*;
use crate::identity_store::{EnrollmentView, IdentityStore};
use crate::own_remote::{start_remote_client, OwnRemoteClient};
use crate::transport::*;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc::Receiver, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

/// Parse an RFC 3339 timestamp (`2027-01-02T15:24:00Z`,
/// optional fractional seconds / numeric offset) to Unix
/// seconds. `None` on anything malformed -- callers must
/// not expire an enrollment on an unparseable claim.
fn parse_rfc3339_secs(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b't')
        || b[13] != b':' || b[16] != b':'
    {
        return None;
    }
    let num = |from: usize, len: usize| -> Option<i64> {
        let part = s.get(from..from + len)?;
        if !part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let (year, month, day) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (hour, min, sec) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day)
        || hour > 23 || min > 59 || sec > 60
    {
        return None;
    }
    // Offset: Z, or ±HH:MM after optional fractional secs.
    let rest = &s[19..];
    let rest = match rest.strip_prefix('.') {
        Some(frac) => {
            let digits = frac.bytes()
                .take_while(|c| c.is_ascii_digit()).count();
            if digits == 0 { return None; }
            &frac[digits..]
        }
        None => rest,
    };
    let offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else if rest.len() == 6
        && (rest.starts_with('+') || rest.starts_with('-'))
        && rest.as_bytes()[3] == b':'
    {
        let oh: i64 = rest[1..3].parse().ok()?;
        let om: i64 = rest[4..6].parse().ok()?;
        if oh > 23 || om > 59 { return None; }
        let v = oh * 3600 + om * 60;
        if rest.starts_with('-') { -v } else { v }
    } else {
        return None;
    };
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days * 86400 + hour * 3600 + min * 60 + sec
        - offset_secs;
    u64::try_from(secs).ok()
}

/// Upstream expire semantics (02 §3.2, machine.rs
/// `expire`): an enrollment that never activated by
/// `claimExpiresAt` is dead -- hub deletes the host, the
/// local record must go too. Activated enrollments never
/// expire this way; unparseable claims never expire.
fn claim_expired(view: &EnrollmentView, now: u64) -> bool {
    !view.activated
        && parse_rfc3339_secs(&view.claim_expires_at)
            .is_some_and(|claim| now >= claim)
}

const CLAIM_EXPIRED_NOTICE: &str =
    "注册未在期限内激活，hub 已删除这台电脑，本地注册已清除。请重新注册（确认账号后会自动连接 relay 激活，不要等重启）";

struct RuntimeChannel { runtime: Arc<Runtime>, id: u64, rx: Receiver<Arc<Vec<u8>>> }
impl HostChannel for RuntimeChannel {
    fn overview(&mut self) -> Result<Value, BackendError> { Ok(self.runtime.overview_value()) }
    fn catalog(&mut self) -> Result<Value, BackendError> { Ok(self.runtime.catalog_value()) }
    fn command(&mut self, cmd: &Value) -> Result<Vec<Value>, BackendError> {
        self.runtime.clone().handle_command(Some(self.id), cmd);
        Ok(self.poll_events())
    }
    fn input(&mut self, session: &str, data: &[u8]) -> Result<(), BackendError> {
        // A paired peer addresses local sessions only: the
        // `host\u{1f}session` remote encoding is reserved
        // for pipe GUI clients (daemon_runtime handle_input).
        if session.contains('\u{1f}') {
            return Err(BackendError::failed("invalid session id"));
        }
        self.runtime.handle_input(session, data.to_vec()); Ok(())
    }
    fn poll_events(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(bytes) = self.rx.try_recv() {
            if let Some(v) = decode_runtime_event_frame(&bytes) { out.push(v); }
        }
        out
    }
    fn close(&mut self) { self.runtime.remove_external_client(self.id); }
}
struct RuntimeBackend { runtime: Arc<Runtime> }
impl HostBackend for RuntimeBackend {
    fn open_channel(&self, peer: &PeerInfo) -> Result<Box<dyn HostChannel>, BackendError> {
        let (id, rx) = self.runtime.register_external_client(format!("companion-{}", peer.fingerprint))
            .ok_or_else(|| BackendError::failed("too many clients"))?;
        Ok(Box::new(RuntimeChannel { runtime: self.runtime.clone(), id, rx }))
    }
}

/// Link-pairing window (02 §6.2): one-time secret, 300 s
/// TTL, single use, 5 wrong-secret attempts burn it
/// without touching PIN state. In-memory only, like
/// upstream's PairingWindow: a daemon restart closes the
/// window and the secret is never persisted. The GUI
/// opens it via `pairingLinkOpen` (Settings -> 账户）;
/// the secret string is the base64url form carried in
/// the `runner://pair?…&k=` link, exactly the CPace PRS
/// the client derives from the link.
#[derive(Default)]
pub struct LinkWindow {
    secret: Option<zeroize::Zeroizing<String>>,
    expires_at_secs: u64,
    failures: u32,
    generation: u64,
    routes: Vec<String>,
}

impl LinkWindow {
    /// Open (or replace) the window; returns expiry.
    fn open(&mut self, secret: String, routes: Vec<String>, now: u64) -> u64 {
        self.secret = Some(zeroize::Zeroizing::new(secret));
        self.expires_at_secs = now + PAIRING_WINDOW_TTL_SECS;
        self.failures = 0;
        self.generation += 1;
        self.routes = routes;
        self.expires_at_secs
    }
    fn close(&mut self) {
        if self.secret.take().is_some() {
            self.generation += 1;
        }
        self.routes.clear();
        self.failures = 0;
    }
    fn is_open(&mut self, now: u64) -> bool {
        if self.secret.is_some() && now >= self.expires_at_secs {
            self.close();
        }
        self.secret.is_some()
    }
    fn admission(&mut self, now: u64) -> Result<PairingAdmission, RejectReason> {
        if !self.is_open(now) {
            return Err(RejectReason::BadHandshake);
        }
        Ok(PairingAdmission {
            secret: zeroize::Zeroizing::new(
                self.secret.as_ref().unwrap().to_string(),
            ),
            generation: self.generation,
        })
    }
    fn note_failure(&mut self) {
        self.failures += 1;
        if self.failures >= PAIRING_WINDOW_MAX_FAILURES {
            self.close();
        }
    }
    fn note_success(&mut self) {
        self.close(); // single use
    }
}

pub struct StoreTrust {
    store: Arc<Mutex<IdentityStore>>,
    link: Arc<Mutex<LinkWindow>>,
}
impl TrustStore for StoreTrust {
    fn is_trusted(&self, public: &PublicKey32) -> bool { self.store.lock().unwrap().is_trusted_public_key(public) }
    fn pairing_admission(&self, mode: PairMode, route: RouteKind, now: u64) -> Result<PairingAdmission, RejectReason> {
        if mode == PairMode::Link {
            // Link pairing works on any route while the
            // window is open (02 §6.2).
            return self.link.lock().unwrap().admission(now);
        }
        if route != RouteKind::Relay { return Err(RejectReason::BadHandshake); }
        let s = self.store.lock().unwrap();
        if s.pin_guard().pin_locked { return Err(RejectReason::PinLocked); }
        match s.pin() {
            Some(pin) => Ok(PairingAdmission { secret: zeroize::Zeroizing::new(pin.to_string()), generation: 0 }),
            None => Err(RejectReason::NoPin),
        }
    }
    fn pairing_generation(&self, mode: PairMode) -> u64 {
        match mode {
            PairMode::Link => self.link.lock().unwrap().generation,
            PairMode::Pin => 0,
        }
    }
    fn record_pairing(&self, public: &PublicKey32, name: &str) -> Result<(), String> {
        self.store.lock().unwrap().trust_paired_device(*public, name, ClientKind::Unknown, now_secs())
            .map(|_| ()).map_err(|e| e.to_string())
    }
    fn note_pair_failure(&self, mode: PairMode) -> RejectReason {
        match mode {
            // Link failures burn the window only; PIN
            // state is untouched (02 §6.2).
            PairMode::Link => {
                self.link.lock().unwrap().note_failure();
                RejectReason::WrongPin
            }
            PairMode::Pin => self.store.lock().unwrap().record_pin_failure().unwrap_or(RejectReason::WrongPin),
        }
    }
    fn note_pair_success(&self, mode: PairMode) {
        match mode {
            PairMode::Link => self.link.lock().unwrap().note_success(),
            PairMode::Pin => { let _ = self.store.lock().unwrap().record_pin_success(); }
        }
    }
    fn note_seen(&self, public: &PublicKey32, _k: ClientKind, _b: &str) {
        if let Some(d) = self.store.lock().unwrap().paired_device_by_public_key(public) {
            let fp = d.fingerprint.clone();
            let _ = self.store.lock().unwrap().touch_paired_device(&fp, now_secs());
        }
    }
}

fn store_dir() -> PathBuf {
    if let Ok(d) = std::env::var("RQ_IDENTITY_DIR") { return PathBuf::from(d); }
    #[cfg(windows)]
    if let Ok(d) = std::env::var("APPDATA") { return PathBuf::from(d).join("RunnerQt"); }
    std::env::temp_dir().join("RunnerQt")
}

/// Resolve (enabled, direct) from persisted state with env
/// overrides: RQ_COMPANION=1 forces on, =0 forces off (any
/// other value falls back to state); RQ_COMPANION_DIRECT,
/// when present, overrides the direct address (empty
/// clears it). Empty/whitespace direct means relay only.
fn resolve_config(state_enabled: bool, state_direct: &str,
                  env_enabled: Option<&str>,
                  env_direct: Option<&str>)
    -> (bool, Option<String>) {
    let enabled = match env_enabled {
        Some("1") => true,
        Some("0") => false,
        _ => state_enabled,
    };
    let direct = env_direct.unwrap_or(state_direct).trim();
    let direct = if direct.is_empty() { None }
                 else { Some(direct.to_string()) };
    (enabled, direct)
}

/// OS version string in upstream's shape
/// ("Windows 10 22H2", /etc/os-release PRETTY_NAME);
/// "" when undetectable -- HostInfo::normalized turns
/// that into "unknown", upstream's own fallback. Never
/// send an empty osVersion: the hub rejected
/// StartEnrollment with invalid_argument on boss's HP
/// (2027-01-02) when this was hard-coded empty.
/// Cached: host_info() is called on several paths and
/// the Windows probe spawns reg.exe.
fn os_version() -> &'static str {
    static CACHE: std::sync::OnceLock<String> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        #[cfg(windows)]
        {
            windows_os_version().unwrap_or_default()
        }
        #[cfg(not(windows))]
        {
            std::fs::read_to_string("/etc/os-release")
                .ok()
                .and_then(|s| {
                    s.lines().find_map(|l| {
                        l.strip_prefix("PRETTY_NAME=")
                            .map(|v| v.trim_matches('"')
                                .to_owned())
                    })
                })
                .unwrap_or_default()
        }
    })
}

/// Registry CurrentVersion probe via reg.exe (no new
/// dependency); same values upstream reads with winreg.
#[cfg(windows)]
fn windows_os_version() -> Option<String> {
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("reg")
        .args(["query",
               r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
               "/v", "CurrentBuildNumber"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output().ok()?;
    let build = parse_reg_sz(
        &String::from_utf8_lossy(&output.stdout),
        "CurrentBuildNumber")?;
    let output = std::process::Command::new("reg")
        .args(["query",
               r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
               "/v", "DisplayVersion"])
        .creation_flags(0x0800_0000)
        .output().ok()?;
    let display = parse_reg_sz(
        &String::from_utf8_lossy(&output.stdout),
        "DisplayVersion")?;
    windows_version(&build, &display)
}

#[cfg(any(windows, test))]
fn parse_reg_sz(output: &str, name: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        if parts.next() == Some(name)
            && parts.next() == Some("REG_SZ")
        {
            parts.next().map(str::to_owned)
        } else {
            None
        }
    })
}

/// Upstream windows_version: build >= 22000 is 11.
#[cfg(any(windows, test))]
fn windows_version(build: &str, display: &str)
    -> Option<String>
{
    let build: u32 = build.trim().parse().ok()?;
    let display = display.trim();
    if display.is_empty() {
        return None;
    }
    Some(format!("Windows {} {}",
                 if build >= 22000 { "11" } else { "10" },
                 display))
}

fn host_info() -> HostInfo {
    HostInfo::normalized(
        &std::env::var("COMPUTERNAME")
            .unwrap_or_else(|_| "runner-qt".into()),
        std::env::consts::OS,
        std::env::consts::ARCH,
        os_version(),
        env!("CARGO_PKG_VERSION"),
    )
}

/// GUI-facing StartEnrollment failure text. Always
/// carries the hub's HTTP status, error code and
/// (redacted, capped) message when present, so a
/// rejection is diagnosable from the GUI text alone --
/// the 2027-01-02 HP failure showed only a generic
/// "可能需要更新" with the hub detail discarded.
fn enrollment_start_error(status: u16, code: RpcErrorCode,
                          hub_message: &str) -> String {
    let detail = redact(hub_message.trim());
    let detail: String = detail.chars().take(200).collect();
    let suffix = if detail.is_empty() {
        format!("（HTTP {status} {}）", code.as_str())
    } else {
        format!("（HTTP {status} {}：{detail}）",
                code.as_str())
    };
    match code {
        RpcErrorCode::ResourceExhausted =>
            format!("hub 繁忙，请稍后再试{suffix}"),
        RpcErrorCode::InvalidArgument => format!(
            "hub 拒绝注册请求，可能需要更新 RunnerQt{suffix}"),
        _ => format!("注册请求失败{suffix}"),
    }
}

// ---- enrollment event shaping (pure; no secrets) ----
//
// Every event is {"event":"enrollment","host":"",
// "state":...}. The device code and credential have no
// field here by construction: shaping inputs are the
// user code / verification URI (meant for display) and
// EnrollmentView metadata (never the credential).

fn enrollment_event(state: &str) -> Value {
    json!({"event": "enrollment", "host": "", "state": state})
}

fn enrollment_idle_event(fingerprint: Option<&str>,
                         error: Option<&str>) -> Value {
    let mut ev = enrollment_event("idle");
    ev["fingerprint"] = json!(fingerprint);
    if let Some(error) = error {
        ev["error"] = json!(error);
    }
    ev
}

fn enrollment_error_event(error: &str) -> Value {
    let mut ev = enrollment_event("error");
    ev["error"] = json!(error);
    ev
}

fn enrollment_awaiting_event(user_code: &str,
                             verification_uri: &str,
                             verification_uri_complete: &str,
                             expires_at_secs: u64) -> Value {
    let mut ev = enrollment_event("awaitingApproval");
    ev["userCode"] = json!(user_code);
    ev["verificationUri"] = json!(verification_uri);
    ev["verificationUriComplete"] =
        json!(verification_uri_complete);
    ev["expiresAtSecs"] = json!(expires_at_secs);
    ev
}

fn enrollment_confirming_event(account: &Account,
                               host_id: &str,
                               origin: &Origin) -> Value {
    let mut ev = enrollment_event("confirmingAccount");
    // Hub-supplied display strings are redacted before
    // display, same as before persisting (identity_store).
    let account = Account {
        username: account.username.clone(),
        display_name: redact(&account.display_name),
    };
    ev["account"] = account.to_json();
    ev["hostId"] = json!(host_id);
    ev["origin"] = json!(origin.as_str());
    ev
}

fn enrollment_enrolled_event(view: &EnrollmentView,
                             error: Option<&str>) -> Value {
    let mut ev = enrollment_event("enrolled");
    ev["account"] = view.account.to_json();
    ev["hostId"] = json!(view.host_id);
    ev["hostName"] = json!(view.host_name);
    ev["origin"] = json!(view.origin.as_str());
    ev["fingerprint"] = json!(view.fingerprint.as_str());
    ev["activated"] = json!(view.activated);
    ev["paused"] = json!(view.paused);
    if let Some(error) = error {
        ev["error"] = json!(error);
    }
    ev
}

/// One in-flight enrollment attempt (or a sign-out
/// cleanup). `snapshot` is the last broadcast event,
/// replayed for `enrollmentStatus` and idempotent
/// `enrollmentStart` while the attempt runs.
struct EnrollAttempt {
    generation: u64,
    machine: EnrollmentMachine,
    origin: Origin,
    cancel: Arc<AtomicBool>,
    snapshot: Value,
}

#[derive(Default)]
struct EnrollState {
    generation: u64,
    attempt: Option<EnrollAttempt>,
    /// Sign-out/reject cleanup in flight (RPC + delete);
    /// start/status report `signingOut` until it lands.
    signing_out: Option<u64>,
}

/// Shared daemon-side companion state: one identity
/// store for host + remote client, opened lazily so a
/// daemon with both backends off never touches it.
/// `op` serialises start/stop so concurrent
/// setRemoteBackend commands cannot interleave a client
/// shutdown with a fresh start over the same store.
struct Shared {
    runtime: Arc<Runtime>,
    stop: Arc<AtomicBool>,
    dir: PathBuf,
    direct: Option<String>,
    op: Mutex<()>,
    inner: Mutex<SharedInner>,
    /// Set while enrollment is paused / signing out:
    /// ends the live relay-host connection (the loop
    /// also re-checks the persisted paused flag before
    /// reconnecting). Cleared on confirm/resume/start.
    relay_stop: Arc<AtomicBool>,
    enroll: Mutex<EnrollState>,
    /// Link-pairing window shared with StoreTrust.
    link: Arc<Mutex<LinkWindow>>,
    /// Last relay/activation failure notice. Kept so an
    /// `enrollmentStatus` re-query (Settings page show)
    /// replays it instead of overwriting the one-shot
    /// broadcast with a clean status -- that overwrite is
    /// how the 2027-01-02 activation failure stayed
    /// invisible. Cleared on activation / fresh start.
    last_notice: Mutex<Option<String>>,
}

#[derive(Default)]
struct SharedInner {
    store: Option<Arc<Mutex<IdentityStore>>>,
    host_started: bool,
    client: Option<Arc<OwnRemoteClient>>,
}

impl Shared {
    fn store(&self) -> Result<Arc<Mutex<IdentityStore>>, String> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(store) = &inner.store {
            return Ok(store.clone());
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let store = IdentityStore::open_in_dir(&self.dir)
            .map_err(|e| e.to_string())?;
        let store = Arc::new(Mutex::new(store));
        inner.store = Some(store.clone());
        Ok(store)
    }

    /// Start the companion host loop (direct + relay) on
    /// its own thread. Creates the host identity if none
    /// exists yet, as before; a later remote-client start
    /// then sees it as self_fingerprint.
    fn ensure_host(self: &Arc<Self>) -> Result<(), String> {
        if self.inner.lock().unwrap().host_started {
            return Ok(());
        }
        let store = self.store()?;
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.host_started {
                return Ok(());
            }
            inner.host_started = true;
        }
        let runtime = self.runtime.clone();
        let stop = self.stop.clone();
        let direct = self.direct.clone();
        let relay_stop = self.relay_stop.clone();
        let link = self.link.clone();
        let shared = self.clone();
        std::thread::spawn(move || {
            // First relay welcome marks the enrollment
            // activated in the store; push the fresh
            // state so an open Settings page flips from
            // 未激活 to 已激活 without a manual refresh.
            let shared2 = shared.clone();
            let shared3 = shared.clone();
            let on_activated: Arc<dyn Fn() + Send + Sync> =
                Arc::new(move || {
                    *shared.last_notice.lock().unwrap() = None;
                    shared.broadcast_enrollment_status();
                    shared.runtime.refresh_remote_directory();
                });
            // Relay connect failures were eprintln-only
            // (invisible in GUI; hub stayed offline with
            // no reason). Persist as last_notice so status
            // re-queries replay it; run_host dedupes
            // repeats so reconnect backoff cannot spam.
            // `detail` carries its own next action.
            let on_relay_error: Arc<dyn Fn(String) + Send + Sync> =
                Arc::new(move |detail| {
                    *shared2.last_notice.lock().unwrap() =
                        Some(format!(
                            "companion host relay 连接失败：{detail}"));
                    shared2.broadcast_enrollment_status();
                });
            if let Err(e) = run_host(
                runtime, stop, relay_stop, direct, store, link,
                on_activated, on_relay_error)
            {
                eprintln!("[runner-qt companion] {e}");
            }
            // Relay loop parked (401/403/4001/4003): allow
            // a later confirm/resume to start it again
            // instead of ensure_host no-opping forever.
            shared3.inner.lock().unwrap().host_started = false;
        });
        Ok(())
    }

    /// Remote-backend controller: start/stop the companion
    /// client over the shared store. Idempotent both ways.
    /// Stopping uninstalls from the runtime first (no new
    /// dispatch), then shuts the driver down and joins it.
    fn set_remote(&self, own: bool) -> Result<(), String> {
        let _op = self.op.lock().unwrap();
        if own {
            if self.inner.lock().unwrap().client.is_some() {
                return Ok(());
            }
            let store = self.store()?;
            let client =
                start_remote_client(&self.runtime, store, self.dir.clone())?;
            self.inner.lock().unwrap().client = Some(client);
            Ok(())
        } else {
            let client = self.inner.lock().unwrap().client.take();
            self.runtime.install_remote_client(None);
            if let Some(client) = client {
                client.stop();
                eprintln!("[runner-qt remote] companion client stopped");
            }
            Ok(())
        }
    }

    // ---- enrollment (P1 device-code registration) ----

    fn broadcast_enrollment(&self, event: Value) {
        self.runtime.broadcast_event(event);
    }

    /// Current enrollment state as an event: in-flight
    /// attempt snapshot wins, then sign-out cleanup,
    /// then the persisted store (enrolled / idle).
    /// Reading status never creates an identity and
    /// never contacts the hub.
    fn enrollment_status_event(&self) -> Value {
        {
            let enroll = self.enroll.lock().unwrap();
            if let Some(attempt) = &enroll.attempt {
                return attempt.snapshot.clone();
            }
            if enroll.signing_out.is_some() {
                return enrollment_event("signingOut");
            }
        }
        let mut expired_notice = false;
        let mut event = match self.store() {
            Ok(store) => {
                let mut store = store.lock().unwrap();
                match store.enrollment() {
                    // Claim window passed without activation:
                    // hub already deleted the host (upstream
                    // `expire`, 02 §3.2). Clear the stale
                    // local record so status prompts
                    // re-register instead of "已注册（未激活）"
                    // forever (boss HP, 2027-01-02).
                    Some(view) if claim_expired(&view, now_secs()) => {
                        let _ = store.delete_enrollment();
                        expired_notice = true;
                        enrollment_idle_event(
                            store.host_identity()
                                .map(|id| id.fingerprint)
                                .as_ref()
                                .map(|fp| fp.as_str()),
                            None)
                    }
                    Some(view) => {
                        enrollment_enrolled_event(&view, None)
                    }
                    None => enrollment_idle_event(
                        store.host_identity()
                            .map(|id| id.fingerprint)
                            .as_ref()
                            .map(|fp| fp.as_str()),
                        None),
                }
            }
            Err(e) => enrollment_error_event(&format!(
                "读取自有身份失败：{}", redact(&e))),
        };
        if expired_notice {
            *self.last_notice.lock().unwrap() =
                Some(CLAIM_EXPIRED_NOTICE.to_string());
        }
        // Replay the last relay/activation failure: a
        // status re-query must not erase it.
        if event.get("error").is_none() {
            if let Some(notice) =
                self.last_notice.lock().unwrap().clone()
            {
                event["error"] = json!(notice);
            }
        }
        event
    }

    fn broadcast_enrollment_status(&self) {
        let event = self.enrollment_status_event();
        self.broadcast_enrollment(event);
    }

    /// `enrollment*` command entry (daemon_runtime
    /// dispatch; external peers already refused there).
    /// All outcomes broadcast as `enrollment` events,
    /// including failures, so the Settings page is the
    /// single surface; `Err` only for unknown commands.
    fn handle_enrollment(
        self: &Arc<Self>,
        cmd: &Value,
    ) -> Result<(), String> {
        match cmd["cmd"].as_str().unwrap_or("") {
            "enrollmentStatus" => {
                self.broadcast_enrollment_status();
                Ok(())
            }
            "enrollmentStart" => {
                self.start_enrollment(cmd["origin"].as_str());
                Ok(())
            }
            "enrollmentCancel" => {
                self.cancel_enrollment();
                Ok(())
            }
            "enrollmentConfirm" => {
                self.confirm_enrollment(
                    cmd["accept"].as_bool().unwrap_or(false));
                Ok(())
            }
            "enrollmentPause" => {
                self.pause_enrollment(
                    cmd["paused"].as_bool().unwrap_or(true));
                Ok(())
            }
            "enrollmentSignOut" => {
                self.sign_out_enrollment();
                Ok(())
            }
            "pairingLinkOpen" => {
                self.open_pairing_link();
                Ok(())
            }
            "pairingLinkClose" => {
                self.link.lock().unwrap().close();
                self.broadcast_pairing_link_status();
                Ok(())
            }
            "pairingLinkStatus" => {
                self.broadcast_pairing_link_status();
                Ok(())
            }
            "pairingPinStatus" => {
                self.broadcast_pairing_pin(None);
                Ok(())
            }
            "pairingPinSet" => {
                self.set_pairing_pin(
                    cmd["pin"].as_str().unwrap_or(""));
                Ok(())
            }
            "pairingPinUnlock" => {
                self.unlock_pairing_pin();
                Ok(())
            }
            other => Err(format!("未知注册命令：{other}")),
        }
    }

    /// `pairingLink` event broadcast (pipe GUI clients
    /// only -- broadcast_event excludes external peers, so
    /// a paired device never sees the link secret). The
    /// link itself is included only in the open reply;
    /// status reports state/expiry/routes without it, so
    /// a lost link means regenerate, not re-read.
    fn broadcast_pairing_link(&self, event: Value) {
        self.runtime.broadcast_event(event);
    }

    fn broadcast_pairing_link_status(&self) {
        let now = now_secs();
        let mut link = self.link.lock().unwrap();
        let event = if link.is_open(now) {
            json!({"event": "pairingLink", "host": "",
                   "state": "open",
                   "expiresAtSecs": link.expires_at_secs,
                   "routes": link.routes})
        } else {
            json!({"event": "pairingLink", "host": "",
                   "state": "closed", "routes": []})
        };
        drop(link);
        self.broadcast_pairing_link(event);
    }

    /// Host pairing PIN state for Settings. The PIN
    /// itself is never in the event -- only whether one
    /// is set and whether failures locked it.
    fn broadcast_pairing_pin(&self, error: Option<String>) {
        let (has_pin, locked) = match self.store() {
            Ok(store) => {
                let store = store.lock().unwrap();
                (store.has_pin(), store.pin_guard().pin_locked)
            }
            Err(_) => (false, false),
        };
        let mut event = json!({
            "event": "pairingPin", "host": "",
            "hasPin": has_pin, "locked": locked});
        if let Some(error) = error {
            event["error"] = json!(error);
        }
        // Pipe GUI clients only (broadcast_event excludes
        // external peers, like the pairing link).
        self.runtime.broadcast_event(event);
    }

    /// Set/replace the host PIN (Runner15 pairs by PIN
    /// only -- it has no runner:// link handling, so
    /// without this iOS cannot pair the own host at
    /// all; boss 2027-01-02). StoreTrust reads the PIN
    /// from the store on every admission, so it takes
    /// effect immediately, no daemon restart. Setting
    /// also resets the failure lock (store semantics).
    fn set_pairing_pin(&self, pin: &str) {
        if !valid_pin(pin) {
            return self.broadcast_pairing_pin(Some(
                "PIN 必须是 6 位数字".into()));
        }
        if is_weak_pin(pin) {
            return self.broadcast_pairing_pin(Some(
                "PIN 太简单（连续或重复数字），请换一个".into()));
        }
        let store = match self.store() {
            Ok(store) => store,
            Err(e) => {
                return self.broadcast_pairing_pin(Some(
                    format!("读取自有身份失败：{}",
                            redact(&e))));
            }
        };
        let result = {
            let mut store = store.lock().unwrap();
            // PIN lives on the host identity record;
            // provision it like pairing-link open does.
            store
                .load_or_create_host_identity(now_secs())
                .map_err(|e| e.to_string())
                .and_then(|_| {
                    store.set_pin(pin)
                        .map_err(|e| e.to_string())
                })
        };
        match result {
            Ok(_) => self.broadcast_pairing_pin(None),
            Err(e) => self.broadcast_pairing_pin(Some(
                format!("设置 PIN 失败：{}", redact(&e)))),
        }
    }

    fn unlock_pairing_pin(&self) {
        let result = self.store().and_then(|store| {
            store.lock().unwrap().unlock_pin()
                .map_err(|e| e.to_string())
        });
        match result {
            Ok(()) => self.broadcast_pairing_pin(None),
            Err(e) => self.broadcast_pairing_pin(Some(
                format!("解锁 PIN 失败：{}", redact(&e)))),
        }
    }

    fn open_pairing_link(&self) {
        let error = |message: String| {
            self.broadcast_pairing_link(json!({
                "event": "pairingLink", "host": "",
                "state": "error", "routes": [],
                "error": message}));
        };
        if !self.inner.lock().unwrap().host_started {
            error("companion host 未启用：先在设置 → 账户启用「自有 companion host」并重启自有 daemon，再生成配对链接".into());
            return;
        }
        let store = match self.store() {
            Ok(store) => store,
            Err(e) => return error(format!("读取自有身份失败：{}", redact(&e))),
        };
        let (fingerprint, enrollment) = {
            let mut store = store.lock().unwrap();
            match store.load_or_create_host_identity(now_secs()) {
                Ok(view) => (view.fingerprint, store.enrollment()),
                Err(e) => {
                    return error(format!("生成本机身份失败：{e}"));
                }
            }
        };
        let mut secret_bytes = [0u8; 16];
        if getrandom::fill(&mut secret_bytes).is_err() {
            return error("生成配对 secret 失败（随机数不可用）".into());
        }
        // Routes the link can honestly advertise: a
        // concrete direct listen address (0.0.0.0 is a
        // bind wildcard, not a dial target) and/or the
        // enrolled relay host id.
        let mut routes: Vec<String> = Vec::new();
        let (lan, port) = match self
            .direct
            .as_deref()
            .and_then(|addr| addr.parse::<SocketAddr>().ok())
        {
            Some(sa) if !sa.ip().is_unspecified() => {
                routes.push("lan".into());
                (Some(sa.ip().to_string()), Some(sa.port()))
            }
            _ => (None, None),
        };
        let (relay_host_id, origin) = match &enrollment {
            Some(enr) => match enr.host_id.parse::<u64>() {
                Ok(id) => {
                    routes.push("relay".into());
                    (Some(id), Some(enr.origin.clone()))
                }
                Err(_) => (None, None),
            },
            None => (None, None),
        };
        let secret = b64url_encode(&secret_bytes);
        let expires = self
            .link
            .lock()
            .unwrap()
            .open(secret, routes.clone(), now_secs());
        let uri = build_pairing_link(&PairingLink {
            fingerprint: fingerprint.clone(),
            secret: secret_bytes.to_vec(),
            name: Some(host_info().hostname),
            lan,
            tailscale: None,
            port,
            relay_host_id,
            origin,
        });
        self.broadcast_pairing_link(json!({
            "event": "pairingLink", "host": "",
            "state": "open", "link": uri,
            "fingerprint": fingerprint.as_str(),
            "expiresAtSecs": expires, "routes": routes}));
    }

    fn start_enrollment(self: &Arc<Self>, origin_raw: Option<&str>) {
        // Expire a stale unactivated enrollment first so
        // re-registering is not blocked by its record.
        let _ = self.enrollment_status_event();
        let origin = match origin_raw {
            Some(raw) if !raw.trim().is_empty() => {
                match Origin::parse(raw.trim()) {
                    Ok(origin) => origin,
                    Err(e) => {
                        self.broadcast_enrollment(
                            enrollment_error_event(&format!(
                                "hub 地址无效：{e}")));
                        return;
                    }
                }
            }
            _ => Origin::default_hub(),
        };
        let (generation, cancel) = {
            let mut enroll = self.enroll.lock().unwrap();
            if let Some(attempt) = &enroll.attempt {
                // Idempotent: re-show the user code.
                let snapshot = attempt.snapshot.clone();
                drop(enroll);
                self.broadcast_enrollment(snapshot);
                return;
            }
            if enroll.signing_out.is_some() {
                drop(enroll);
                self.broadcast_enrollment(
                    enrollment_event("signingOut"));
                return;
            }
            // Already enrolled: report, never re-enroll
            // over the existing credential.
            match self.store() {
                Ok(store) => {
                    if let Some(view) =
                        store.lock().unwrap().enrollment()
                    {
                        drop(enroll);
                        self.broadcast_enrollment(
                            enrollment_enrolled_event(&view, None));
                        return;
                    }
                }
                Err(e) => {
                    drop(enroll);
                    self.broadcast_enrollment(
                        enrollment_error_event(&format!(
                            "读取自有身份失败：{}", redact(&e))));
                    return;
                }
            }
            enroll.generation += 1;
            let generation = enroll.generation;
            let cancel = Arc::new(AtomicBool::new(false));
            let mut machine = EnrollmentMachine::new(true);
            let _ = machine.handle(
                EnrollmentEvent::StartRequested, now_secs());
            enroll.attempt = Some(EnrollAttempt {
                generation,
                machine,
                origin: origin.clone(),
                cancel: cancel.clone(),
                snapshot: enrollment_event("starting"),
            });
            (generation, cancel)
        };
        self.relay_stop.store(false, Ordering::SeqCst);
        *self.last_notice.lock().unwrap() = None;
        self.broadcast_enrollment(enrollment_event("starting"));
        let shared = self.clone();
        std::thread::spawn(move || {
            shared.run_enrollment_attempt(
                generation, origin, cancel);
        });
    }

    /// Cancel the in-flight attempt. Awaiting/starting:
    /// nothing persisted yet, just stop polling (the
    /// attempt thread discards any late RPC result).
    /// Confirming: the enrollment already persisted, so
    /// cancel means reject (sign out + delete).
    fn cancel_enrollment(self: &Arc<Self>) {
        enum Action { None, Cancelled, Reject(u64) }
        let action = {
            let mut enroll = self.enroll.lock().unwrap();
            match enroll.attempt.take() {
                None => Action::None,
                Some(mut attempt) => {
                    if matches!(
                        attempt.machine.state,
                        EnrollmentState::ConfirmingAccount { .. })
                    {
                        let _ = attempt.machine.handle(
                            EnrollmentEvent::AccountRejected,
                            now_secs());
                        enroll.signing_out =
                            Some(attempt.generation);
                        Action::Reject(attempt.generation)
                    } else {
                        attempt.cancel
                            .store(true, Ordering::SeqCst);
                        Action::Cancelled
                    }
                }
            }
        };
        match action {
            Action::None => self.broadcast_enrollment_status(),
            Action::Cancelled => {
                self.broadcast_enrollment_status()
            }
            Action::Reject(generation) => {
                self.spawn_sign_out_cleanup(generation)
            }
        }
    }

    fn confirm_enrollment(self: &Arc<Self>, accept: bool) {
        if !accept {
            // Reject only applies to the confirming
            // state; cancel_enrollment handles exactly
            // that (and is a no-op status otherwise --
            // but a stray reject must not cancel an
            // awaiting attempt the user still wants).
            let confirming = {
                let enroll = self.enroll.lock().unwrap();
                matches!(
                    enroll.attempt.as_ref().map(|a| &a.machine.state),
                    Some(EnrollmentState::ConfirmingAccount { .. }))
            };
            if confirming {
                self.cancel_enrollment();
            } else {
                self.broadcast_enrollment_status();
            }
            return;
        }
        let confirmed = {
            let mut enroll = self.enroll.lock().unwrap();
            let is_confirming = matches!(
                enroll.attempt.as_ref().map(|a| &a.machine.state),
                Some(EnrollmentState::ConfirmingAccount { .. }));
            if is_confirming {
                let mut attempt = enroll.attempt.take().unwrap();
                let _ = attempt.machine.handle(
                    EnrollmentEvent::AccountConfirmed, now_secs());
                true
            } else {
                false
            }
        };
        if !confirmed {
            self.broadcast_enrollment_status();
            return;
        }
        // Unpause AND start the relay host loop now:
        // claimExpiresAt is a short window (upstream test
        // fixture: 12 min), so activation must not wait
        // for a daemon restart / companion toggle --
        // that wait is what let boss's claim lapse
        // (2027-01-02). First welcome marks activated.
        *self.last_notice.lock().unwrap() = None;
        let mut error = None;
        if let Err(e) = self.ensure_host() {
            error = Some(format!(
                "确认账号后启动 relay 失败：{}", redact(&e)));
        }
        match self.store() {
            Ok(store) => {
                if let Err(e) = store.lock().unwrap()
                    .set_enrollment_paused(false)
                {
                    error = Some(format!(
                        "确认账号后恢复 relay 失败：{e}"));
                }
            }
            Err(e) => {
                error = Some(format!(
                    "确认账号后读取自有身份失败：{}", redact(&e)));
            }
        }
        self.relay_stop.store(false, Ordering::SeqCst);
        match error {
            Some(message) => {
                let event = self.enrollment_status_event();
                let mut event = event;
                event["error"] = json!(message);
                self.broadcast_enrollment(event);
            }
            None => self.broadcast_enrollment_status(),
        }
        self.runtime.refresh_remote_directory();
    }

    fn pause_enrollment(&self, paused: bool) {
        {
            let enroll = self.enroll.lock().unwrap();
            if let Some(attempt) = &enroll.attempt {
                // Pausing/unpausing mid-attempt would
                // bypass account confirmation.
                let mut snapshot = attempt.snapshot.clone();
                snapshot["error"] = json!(
                    "注册进行中，不能暂停/恢复 relay");
                drop(enroll);
                self.broadcast_enrollment(snapshot);
                return;
            }
            if enroll.signing_out.is_some() {
                drop(enroll);
                self.broadcast_enrollment(
                    enrollment_event("signingOut"));
                return;
            }
        }
        match self.store() {
            Ok(store) => {
                let mut store = store.lock().unwrap();
                match store.enrollment() {
                    Some(_) => {
                        match store.set_enrollment_paused(paused) {
                            Ok(()) => {
                                self.relay_stop.store(
                                    paused, Ordering::SeqCst);
                                let view =
                                    store.enrollment().unwrap();
                                drop(store);
                                self.broadcast_enrollment(
                                    enrollment_enrolled_event(
                                        &view, None));
                            }
                            Err(e) => {
                                drop(store);
                                self.broadcast_enrollment(
                                    enrollment_error_event(
                                        &format!(
                                            "暂停/恢复 relay 失败：{e}")));
                            }
                        }
                    }
                    None => {
                        drop(store);
                        self.broadcast_enrollment(
                            enrollment_idle_event(
                                None, Some("尚未注册")));
                    }
                }
            }
            Err(e) => self.broadcast_enrollment(
                enrollment_error_event(&format!(
                    "读取自有身份失败：{}", redact(&e)))),
        }
    }

    fn sign_out_enrollment(self: &Arc<Self>) {
        enum Action { Status, Cancelled, Cleanup(u64) }
        let action = {
            let mut enroll = self.enroll.lock().unwrap();
            if enroll.signing_out.is_some() {
                Action::Status
            } else if let Some(mut attempt) =
                enroll.attempt.take()
            {
                if matches!(
                    attempt.machine.state,
                    EnrollmentState::ConfirmingAccount { .. })
                {
                    let _ = attempt.machine.handle(
                        EnrollmentEvent::LogoutRequested,
                        now_secs());
                    enroll.signing_out = Some(attempt.generation);
                    Action::Cleanup(attempt.generation)
                } else {
                    // Nothing persisted yet.
                    attempt.cancel.store(true, Ordering::SeqCst);
                    Action::Cancelled
                }
            } else {
                match self.store() {
                    Ok(store)
                        if store.lock().unwrap()
                            .enrollment().is_some() =>
                    {
                        enroll.generation += 1;
                        let generation = enroll.generation;
                        enroll.signing_out = Some(generation);
                        Action::Cleanup(generation)
                    }
                    _ => Action::Status,
                }
            }
        };
        match action {
            Action::Status | Action::Cancelled => {
                self.broadcast_enrollment_status()
            }
            Action::Cleanup(generation) => {
                self.spawn_sign_out_cleanup(generation)
            }
        }
    }

    fn spawn_sign_out_cleanup(self: &Arc<Self>, generation: u64) {
        self.relay_stop.store(true, Ordering::SeqCst);
        self.broadcast_enrollment(enrollment_event("signingOut"));
        let shared = self.clone();
        std::thread::spawn(move || {
            shared.run_sign_out_cleanup(generation);
        });
    }

    /// SignOutHost RPC (best effort) + local delete.
    /// Local identity/trust/client keys survive, so a
    /// later re-enrollment keeps the fingerprint.
    fn run_sign_out_cleanup(&self, generation: u64) {
        let mut note: Option<String> = None;
        match self.store() {
            Ok(store) => {
                let (enrollment, credential) = {
                    let store = store.lock().unwrap();
                    let enrollment = store.enrollment();
                    let credential = enrollment.as_ref()
                        .and_then(|view| {
                            store.credential_for_origin(
                                &view.origin)
                        });
                    (enrollment, credential)
                };
                if let (Some(view), Some(credential)) =
                    (&enrollment, &credential)
                {
                    let req = sign_out_host_request(
                        &view.origin,
                        CredentialRef::new(view.origin.as_str()));
                    let cfg = TransportConfig::default();
                    if let Err(e) = execute_rpc(
                        &cfg, &req, Some(credential.as_str()))
                    {
                        note = Some(format!(
                            "本地注册已删除，但 hub 注销失败，\
                             可能仍在账号列表中，需在网页移除（{}）",
                            redact(&e.to_string())));
                    }
                }
                if let Err(e) =
                    store.lock().unwrap().delete_enrollment()
                {
                    note = Some(format!(
                        "删除本地注册失败：{e}"));
                }
            }
            Err(e) => {
                note = Some(format!(
                    "读取自有身份失败：{}", redact(&e)));
            }
        }
        {
            let mut enroll = self.enroll.lock().unwrap();
            if enroll.signing_out == Some(generation) {
                enroll.signing_out = None;
            }
        }
        let mut event = self.enrollment_status_event();
        if let Some(note) = note {
            event["error"] = json!(note);
        }
        self.broadcast_enrollment(event);
        self.runtime.refresh_remote_directory();
    }

    /// Terminal failure of an attempt: clear it (only
    /// if still current) and broadcast idle + error.
    /// No automatic retry: starting again is the user's
    /// explicit action.
    fn finish_enrollment_error(&self, generation: u64,
                               message: &str) {
        {
            let mut enroll = self.enroll.lock().unwrap();
            match &enroll.attempt {
                Some(attempt)
                    if attempt.generation == generation =>
                {
                    enroll.attempt = None;
                }
                _ => return, // cancelled/superseded
            }
        }
        let mut event = self.enrollment_status_event();
        event["error"] = json!(message);
        self.broadcast_enrollment(event);
    }

    /// Device-code driver thread: identity -> Start ->
    /// show user code -> poll -> persist paused ->
    /// confirming. The device code lives only in this
    /// thread's stack; the credential transits from the
    /// poll response straight into the identity store.
    fn run_enrollment_attempt(
        &self,
        generation: u64,
        origin: Origin,
        cancel: Arc<AtomicBool>,
    ) {
        let cancelled = |cancel: &AtomicBool| {
            cancel.load(Ordering::SeqCst)
                || self.stop.load(Ordering::SeqCst)
        };
        let store = match self.store() {
            Ok(store) => store,
            Err(e) => {
                self.finish_enrollment_error(generation,
                    &format!("读取自有身份失败：{}", redact(&e)));
                return;
            }
        };
        // Identity is created only here, on explicit
        // start (02 §3.2 step 1: load or create, never
        // overwrite a corrupt store -- open already
        // refused in that case).
        let public = {
            let mut store = store.lock().unwrap();
            match store.load_or_create_host_identity(now_secs()) {
                Ok(view) => view.public_key,
                Err(e) => {
                    drop(store);
                    self.finish_enrollment_error(generation,
                        &format!("创建自有身份失败：{e}"));
                    return;
                }
            }
        };
        if cancelled(&cancel) {
            return;
        }
        let cfg = TransportConfig::default();
        let req = match start_enrollment_request(
            &origin, &host_info(), &public)
        {
            Ok(req) => req,
            Err(e) => {
                self.finish_enrollment_error(generation,
                    &format!("注册请求无效：{e}"));
                return;
            }
        };
        let body = match execute_rpc(&cfg, &req, None) {
            Ok(body) => body,
            Err(e) => {
                if cancelled(&cancel) {
                    return;
                }
                let message = match &e {
                    TransportError::HttpStatus {
                        status, code, message: hub_message, ..
                    } => {
                        let mut enroll =
                            self.enroll.lock().unwrap();
                        if let Some(attempt) =
                            enroll.attempt.as_mut()
                        {
                            if attempt.generation == generation {
                                let _ = attempt.machine.handle(
                                    EnrollmentEvent::StartFailed(
                                        *code),
                                    now_secs());
                            }
                        }
                        enrollment_start_error(
                            *status, *code, hub_message)
                    }
                    _ => format!(
                        "注册请求失败：{}",
                        redact(&e.to_string())),
                };
                self.finish_enrollment_error(
                    generation, &message);
                return;
            }
        };
        if cancelled(&cancel) {
            return;
        }
        let start = match parse_start_enrollment_response(
            &origin, &body)
        {
            Ok(start) => start,
            Err(e) => {
                self.finish_enrollment_error(generation,
                    &format!(
                        "hub 返回的注册数据校验失败，已停止\
                         （可能需要更新 RunnerQt）：{e}"));
                return;
            }
        };
        let expires_at = now_secs() + start.expires_in_secs;
        let deadline = std::time::Instant::now()
            + Duration::from_secs(start.expires_in_secs + 300);
        {
            let mut enroll = self.enroll.lock().unwrap();
            match enroll.attempt.as_mut() {
                Some(attempt)
                    if attempt.generation == generation
                        && !cancelled(&cancel) =>
                {
                    let _ = attempt.machine.handle(
                        EnrollmentEvent::StartSucceeded(
                            start.clone()),
                        now_secs());
                    attempt.snapshot =
                        enrollment_awaiting_event(
                            &start.user_code,
                            &start.verification_uri,
                            &start.verification_uri_complete,
                            expires_at);
                }
                _ => return,
            }
        }
        self.broadcast_enrollment_status();
        let interval =
            Duration::from_secs(start.interval_secs.max(1));
        loop {
            // Interruptible poll-interval sleep.
            let wake = std::time::Instant::now() + interval;
            while std::time::Instant::now() < wake {
                if cancelled(&cancel) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if std::time::Instant::now() > deadline {
                self.finish_enrollment_error(generation,
                    "注册已过期，请重新开始");
                return;
            }
            let req = poll_enrollment_request(
                &origin, &start.device_code);
            let body = match execute_rpc(&cfg, &req, None) {
                Ok(body) => body,
                Err(_) => {
                    // Polling tolerates network failure
                    // until the recovery deadline.
                    let mut enroll = self.enroll.lock().unwrap();
                    if let Some(attempt) =
                        enroll.attempt.as_mut()
                    {
                        if attempt.generation == generation {
                            let _ = attempt.machine.handle(
                                EnrollmentEvent::PollNetworkFailed,
                                now_secs());
                        }
                    }
                    continue;
                }
            };
            if cancelled(&cancel) {
                // Late approval after cancel: discard,
                // persist nothing.
                return;
            }
            match parse_poll_enrollment_response(&origin, &body) {
                Ok(PollParse::Pending) => {
                    let expired = {
                        let mut enroll =
                            self.enroll.lock().unwrap();
                        match enroll.attempt.as_mut() {
                            Some(attempt)
                                if attempt.generation
                                    == generation =>
                            {
                                let _ = attempt.machine.handle(
                                    EnrollmentEvent::PollPending,
                                    now_secs());
                                matches!(
                                    attempt.machine.state,
                                    EnrollmentState::Stopped {
                                        reason:
                                            StoppedReason::Expired
                                    })
                            }
                            _ => return,
                        }
                    };
                    if expired {
                        self.finish_enrollment_error(
                            generation,
                            "注册已过期，请重新开始");
                        return;
                    }
                }
                Ok(PollParse::Denied) => {
                    self.finish_enrollment_error(generation,
                        "注册已被拒绝（网页端未批准）");
                    return;
                }
                Ok(PollParse::Expired) => {
                    self.finish_enrollment_error(generation,
                        "注册已过期，请重新开始");
                    return;
                }
                Ok(PollParse::Approved {
                    approved,
                    credential_value,
                }) => {
                    // Persist paused + transition to
                    // confirming under the enroll lock,
                    // serialised against cancel: either
                    // cancel won first (persist nothing)
                    // or the attempt is confirming and
                    // cancel becomes reject-cleanup.
                    let snapshot = {
                        let mut enroll =
                            self.enroll.lock().unwrap();
                        match enroll.attempt.as_mut() {
                            Some(attempt)
                                if attempt.generation
                                    == generation
                                    && !cancelled(&cancel) =>
                            {
                                let stored = store
                                    .lock().unwrap()
                                    .store_enrollment_paused(
                                        &origin,
                                        &approved,
                                        &credential_value,
                                        false,
                                        true);
                                if let Err(e) = stored {
                                    drop(enroll);
                                    self.finish_enrollment_error(
                                        generation,
                                        &format!(
                                            "保存注册凭据失败：{e}"));
                                    return;
                                }
                                let _ = attempt.machine.handle(
                                    EnrollmentEvent::PollApproved(
                                        approved.clone()),
                                    now_secs());
                                attempt.snapshot =
                                    enrollment_confirming_event(
                                        &approved.account,
                                        &approved.host_id,
                                        &origin);
                                attempt.snapshot.clone()
                            }
                            _ => return,
                        }
                    };
                    self.broadcast_enrollment(snapshot);
                    return;
                }
                Err(e) => {
                    self.finish_enrollment_error(generation,
                        &format!(
                            "hub 返回的注册数据校验失败，已停止\
                             （可能需要更新 RunnerQt）：{e}"));
                    return;
                }
            }
        }
    }
}

/// Daemon-start wiring, called before serve: always
/// install the remote-backend controller (runtime
/// setRemoteBackend must work even when everything was
/// off at start), start the companion host if enabled in
/// persisted state (companion_enabled, default off = no
/// listener) or forced by RQ_COMPANION=1 (=0 forces off;
/// direct first, relay loop if enrolled), and start the
/// remote companion client when the persisted
/// remote_backend is `own`. Host starts first so its
/// identity exists for the client's self_fingerprint.
/// Companion settings changes take effect on daemon
/// restart; remote_backend also switches at runtime.
pub fn maybe_start(runtime: Arc<Runtime>, stop: Arc<AtomicBool>) {
    let state = crate::state::State::load();
    let env_enabled = std::env::var("RQ_COMPANION").ok();
    let env_direct = std::env::var("RQ_COMPANION_DIRECT").ok();
    let (enabled, direct) = resolve_config(
        state.companion_enabled, &state.companion_direct,
        env_enabled.as_deref(), env_direct.as_deref());
    let remote_own =
        state.remote_backend == crate::state::Backend::Own;
    let shared = Arc::new(Shared {
        runtime: runtime.clone(),
        stop,
        dir: store_dir(),
        direct,
        op: Mutex::new(()),
        inner: Mutex::new(SharedInner::default()),
        relay_stop: Arc::new(AtomicBool::new(false)),
        enroll: Mutex::new(EnrollState::default()),
        link: Arc::new(Mutex::new(LinkWindow::default())),
        last_notice: Mutex::new(None),
    });
    {
        let shared = shared.clone();
        runtime.install_remote_controller(Arc::new(move |own| {
            shared.set_remote(own)
        }));
    }
    {
        // Enrollment commands work even when companion
        // host and remote client are both off (default):
        // registering is an explicit Settings action,
        // and the store opens lazily on first command.
        let shared = shared.clone();
        runtime.install_enrollment_controller(Arc::new(
            move |cmd| shared.handle_enrollment(cmd),
        ));
    }
    if enabled {
        if let Err(e) = shared.ensure_host() {
            eprintln!("[runner-qt companion] {e}");
        }
    }
    if remote_own {
        if let Err(e) = shared.set_remote(true) {
            eprintln!("[runner-qt remote] companion client start: {e}");
        }
    }
}

fn run_host(runtime: Arc<Runtime>, stop: Arc<AtomicBool>,
            relay_stop: Arc<AtomicBool>,
            direct: Option<String>,
            store: Arc<Mutex<IdentityStore>>,
            link: Arc<Mutex<LinkWindow>>,
            on_activated: Arc<dyn Fn() + Send + Sync>,
            on_relay_error: Arc<dyn Fn(String) + Send + Sync>)
    -> Result<(), String> {
    let private = {
        let mut store = store.lock().unwrap();
        store.load_or_create_host_identity(now_secs()).map_err(|e| e.to_string())?;
        *store.host_private_key().ok_or("no identity")?
    };
    let hostname = host_info().hostname;
    let mut config = HostConfig::new(private, hostname.clone());
    // A malformed persisted/env direct address must not
    // brick the relay loop: log it and serve relay only.
    let direct_addr = direct.as_deref().and_then(|addr| {
        match addr.parse::<SocketAddr>() {
            Ok(sa) => Some(sa),
            Err(e) => {
                eprintln!("[runner-qt companion] bad direct {addr}: {e}");
                None
            }
        }
    });
    if let Some(sa) = direct_addr {
        config.lan_endpoint = Some(Endpoint { address: sa.ip().to_string(), port: sa.port() });
    }
    let driver = HostDriver::new(config, Arc::new(RuntimeBackend { runtime }),
        Arc::new(StoreTrust { store: store.clone(), link }), stop.clone());
    if let Some(sa) = direct_addr {
        spawn_direct_listener(sa, driver.clone(), stop.clone()).map_err(|e| e.to_string())?;
        eprintln!("[runner-qt companion] direct {sa}");
    }
    // Relay loop with reconnect backoff. The 1 s idle
    // cadence bounds how long a fresh enrollment /
    // confirm / resume waits before connecting.
    let host_info = host_info();
    let mut attempt = 0u32;
    let mut last_relay_error: Option<String> = None;
    while !stop.load(Ordering::SeqCst) {
        let enrollment = { store.lock().unwrap().enrollment() };
        let Some(enr) = enrollment else {
            std::thread::sleep(Duration::from_secs(1)); continue;
        };
        if claim_expired(&enr, now_secs()) {
            // Upstream expire: delete local record, prompt
            // re-register. Checked before paused: a paused
            // (unconfirmed) claim lapses too.
            let _ = store.lock().unwrap().delete_enrollment();
            on_relay_error(CLAIM_EXPIRED_NOTICE.to_string());
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        if enr.paused || relay_stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(1)); continue;
        }
        let credential = { store.lock().unwrap().credential_for_origin(&enr.origin) };
        let Some(credential) = credential else { std::thread::sleep(Duration::from_secs(1)); continue; };
        let cfg = TransportConfig::default();
        match connect_relay_host(&cfg, &enr.origin, &enr.relay_url, &credential, Duration::from_secs(15)) {
            Ok(mut ws) => { ws.set_write_timeout(Some(Duration::from_secs(10)));
                attempt = 0;
                last_relay_error = None;
                let (tx, rx) = std::sync::mpsc::channel::<RelayWelcome>();
                let store2 = store.clone();
                let on_activated = on_activated.clone();
                std::thread::spawn(move || {
                    if let Ok(w) = rx.recv() {
                        let _ = store2.lock().unwrap().mark_enrollment_activated(Some(&w.name));
                        on_activated();
                    }
                });
                // relay_stop ends this connection on
                // pause/sign-out; daemon stop also ends
                // it via driver.stop inside serve.
                let end = serve_relay_host(ws, driver.clone(), &host_info, Some(&enr.host_id), relay_stop.clone(), Some(tx));
                eprintln!("[runner-qt companion] relay ended {end:?}");
                if matches!(end, RelayEnd::Closed { code: Some(4001|4003), .. }) { break; }
            }
            Err(e) => {
                eprintln!("[runner-qt companion] relay connect {e}");
                // Upgrade 401/403 = credential dead (upstream
                // Stopped Removed/UpdateRequired): never
                // silent-retry. Unactivated means the claim
                // lapsed / hub deleted the host: clear the
                // record and prompt re-register. Activated:
                // keep the record, park the loop (manual
                // retry via confirm/resume/restart).
                if let TransportError::UpgradeRejected {
                    status: status @ (401 | 403), ..
                } = e {
                    if enr.activated {
                        on_relay_error(format!(
                            "hub 拒绝 relay 连接（HTTP {status}），\
                             注册可能已被移除或需要更新 RunnerQt；\
                             已停止重试，处理后重启内置 daemon"));
                    } else {
                        let _ = store.lock().unwrap()
                            .delete_enrollment();
                        on_relay_error(format!(
                            "hub 拒绝 relay 连接（HTTP {status}）：\
                             {CLAIM_EXPIRED_NOTICE}"));
                    }
                    break;
                }
                let detail = format!(
                    "{}。未激活前 hub 显示 offline；检查网络，\
                     仍失败请注销后重新注册",
                    redact(&e.to_string()));
                if last_relay_error.as_deref() != Some(&detail) {
                    last_relay_error = Some(detail.clone());
                    on_relay_error(detail);
                }
            }
        }
        if relay_stop.load(Ordering::SeqCst) {
            // Paused/signing out: no reconnect backoff,
            // the loop top re-checks the paused flag.
            attempt = 0;
            continue;
        }
        attempt += 1;
        let delay = reconnect_delay_ms(attempt, now_secs().wrapping_mul(2654435761));
        std::thread::sleep(Duration::from_millis(delay.max(1000)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::resolve_config;
    use super::{
        enrollment_awaiting_event, enrollment_confirming_event,
        enrollment_enrolled_event, enrollment_idle_event,
        claim_expired, enrollment_start_error, host_info,
        parse_reg_sz, parse_rfc3339_secs,
        windows_version, EnrollState, LinkWindow, Shared,
        SharedInner, StoreTrust,
    };
    use crate::hub::RpcErrorCode;
    use crate::companion_host::TrustStore;
    use crate::hub::{PairMode, RejectReason, RouteKind};
    use crate::daemon_runtime::{DaemonConfig, Runtime};
    use crate::hub::{Account, ApprovedEnrollment, Origin};
    use crate::identity_store::EnrollmentView;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn test_shared(tag: &str) -> (Arc<Shared>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "runner-qt-own-host-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime = Runtime::new(
            DaemonConfig::default().with_sessions_file(None),
        )
        .unwrap();
        let shared = Arc::new(Shared {
            runtime,
            stop: Arc::new(AtomicBool::new(false)),
            dir: dir.clone(),
            direct: None,
            op: Mutex::new(()),
            inner: Mutex::new(SharedInner::default()),
            relay_stop: Arc::new(AtomicBool::new(false)),
            enroll: Mutex::new(EnrollState::default()),
            link: Arc::new(Mutex::new(LinkWindow::default())),
            last_notice: Mutex::new(None),
        });
        (shared, dir)
    }

    /// Pre-enroll the temp store at a loopback origin
    /// nothing listens on (sign-out RPC fails fast,
    /// local delete still lands).
    fn pre_enroll(shared: &Shared) {
        let origin = Origin::parse("http://127.0.0.1:1").unwrap();
        let store = shared.store().unwrap();
        let mut store = store.lock().unwrap();
        store.load_or_create_host_identity(1).unwrap();
        let approved = ApprovedEnrollment {
            host_id: "host-1".into(),
            relay_url: origin.relay_host_url(),
            account: Account {
                username: "boss".into(),
                display_name: "Boss".into(),
            },
            claim_expires_at: "2099-01-01T00:00:00Z".into(),
        };
        // rhc_ + 43 chars, format-valid test credential.
        let credential = format!("rhc_{}", "a".repeat(43));
        store
            .store_enrollment_paused(
                &origin, &approved, &credential, false, true)
            .unwrap();
    }

    #[test]
    fn shared_remote_start_stop_idempotent() {
        // No enrollment in the temp store: directory fetch
        // fails locally (no credential), no network.
        let dir = std::env::temp_dir().join(format!(
            "runner-qt-own-host-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime = Runtime::new(
            DaemonConfig::default().with_sessions_file(None),
        )
        .unwrap();
        let shared = Shared {
            runtime: runtime.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            dir: dir.clone(),
            direct: None,
            op: Mutex::new(()),
            inner: Mutex::new(SharedInner::default()),
            relay_stop: Arc::new(AtomicBool::new(false)),
            enroll: Mutex::new(EnrollState::default()),
            link: Arc::new(Mutex::new(LinkWindow::default())),
            last_notice: Mutex::new(None),
        };
        // One store Arc shared by every caller (host +
        // client), opened lazily.
        let store_a = shared.store().unwrap();
        let store_b = shared.store().unwrap();
        assert!(Arc::ptr_eq(&store_a, &store_b));
        shared.set_remote(true).unwrap();
        shared.set_remote(true).unwrap();
        shared.set_remote(false).unwrap();
        shared.set_remote(false).unwrap();
        // Restart after stop works over the same store.
        shared.set_remote(true).unwrap();
        shared.set_remote(false).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_defaults_off_env_overrides() {
        // Default persisted state: off, no direct.
        assert_eq!(resolve_config(false, "", None, None),
                   (false, None));
        // Persisted on + direct.
        assert_eq!(
            resolve_config(true, "0.0.0.0:41920", None, None),
            (true, Some("0.0.0.0:41920".to_string())));
        // Env forces on/off regardless of state.
        assert_eq!(resolve_config(false, "", Some("1"), None),
                   (true, None));
        assert_eq!(
            resolve_config(true, "0.0.0.0:41920", Some("0"), None),
            (false, Some("0.0.0.0:41920".to_string())));
        // Unknown env value falls back to state.
        assert_eq!(resolve_config(true, "", Some("yes"), None),
                   (true, None));
        // Env direct overrides state; empty env clears it.
        assert_eq!(
            resolve_config(true, "0.0.0.0:41920", None,
                           Some("127.0.0.1:1")),
            (true, Some("127.0.0.1:1".to_string())));
        assert_eq!(
            resolve_config(true, "0.0.0.0:41920", None, Some("")),
            (true, None));
    }

    #[test]
    fn enrollment_event_shaping_has_no_secrets() {
        let awaiting = enrollment_awaiting_event(
            "BCDF-GHJK",
            "https://runner.yeelinks.com.cn/hosts/add",
            "https://runner.yeelinks.com.cn/hosts/add?code=BCDF-GHJK",
            1_900_000_000);
        assert_eq!(awaiting["event"], "enrollment");
        assert_eq!(awaiting["state"], "awaitingApproval");
        assert_eq!(awaiting["userCode"], "BCDF-GHJK");
        assert_eq!(awaiting["expiresAtSecs"], 1_900_000_000u64);
        let origin = Origin::default_hub();
        let account = Account {
            username: "boss".into(),
            display_name: "Boss".into(),
        };
        let confirming = enrollment_confirming_event(
            &account, "host-1", &origin);
        assert_eq!(confirming["state"], "confirmingAccount");
        assert_eq!(confirming["account"]["username"], "boss");
        let view = EnrollmentView {
            origin: origin.clone(),
            host_id: "host-1".into(),
            relay_url: origin.relay_host_url(),
            account,
            host_name: Some("HP".into()),
            fingerprint:
                crate::hub::Fingerprint::parse(
                    "300c 9c96 03b9 2a4b 39ed").unwrap(),
            activated: true,
            claim_expires_at: "2099-01-01T00:00:00Z".into(),
            paused: false,
            has_credential: true,
        };
        let enrolled = enrollment_enrolled_event(&view, None);
        assert_eq!(enrolled["state"], "enrolled");
        assert_eq!(enrolled["hostName"], "HP");
        assert_eq!(enrolled["activated"], true);
        assert_eq!(enrolled["paused"], false);
        let idle = enrollment_idle_event(None, Some("x"));
        assert_eq!(idle["state"], "idle");
        assert!(idle["fingerprint"].is_null());
        // No shaping output may carry secret material.
        for event in [awaiting, confirming, enrolled, idle] {
            let text = event.to_string();
            for secret in ["deviceCode", "credential", "rhc_"] {
                assert!(!text.contains(secret),
                        "{secret} in {text}");
            }
        }
    }

    #[test]
    fn pairing_pin_set_weak_rejected_and_unlock() {
        // Boss 2027-01-02: Runner15 pairs by PIN only,
        // own host had no way to set one. Weak/invalid
        // PINs are refused without touching the store;
        // a good PIN persists (StoreTrust reads it live)
        // and setting/unlocking clears the lock.
        let (shared, dir) = test_shared("pairing-pin");
        for bad in ["123456", "111111", "654321",
                    "12345", "12345a", ""] {
            shared.set_pairing_pin(bad);
            let store = shared.store().unwrap();
            let store = store.lock().unwrap();
            assert!(!store.has_pin(), "{bad}");
            // Rejected before identity provisioning.
            assert!(store.host_identity().is_none(), "{bad}");
        }
        shared.set_pairing_pin("135790");
        {
            let store = shared.store().unwrap();
            let store = store.lock().unwrap();
            assert!(store.has_pin());
            assert_eq!(
                store.pin().unwrap().as_str(), "135790");
            assert!(!store.pin_guard().pin_locked);
        }
        // Lock it with failures, then unlock locally.
        {
            let store = shared.store().unwrap();
            let mut store = store.lock().unwrap();
            for _ in 0..crate::hub::PIN_MAX_FAILURES {
                store.record_pin_failure().unwrap();
            }
            assert!(store.pin_guard().pin_locked);
        }
        shared.unlock_pairing_pin();
        let store = shared.store().unwrap();
        let store = store.lock().unwrap();
        assert!(!store.pin_guard().pin_locked);
        assert!(store.has_pin());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enrollment_status_idle_creates_no_identity() {
        let (shared, dir) = test_shared("idle");
        let event = shared.enrollment_status_event();
        assert_eq!(event["state"], "idle");
        assert!(event["fingerprint"].is_null());
        // Status is read-only: no identity provisioned,
        // no hub contact (default off / no auto enroll).
        let store = shared.store().unwrap();
        assert!(store.lock().unwrap().host_identity().is_none());
        drop(store);
        // Pause/confirm/cancel with nothing enrolled are
        // harmless status reports.
        shared.pause_enrollment(true);
        shared.confirm_enrollment(true);
        shared.cancel_enrollment();
        assert_eq!(
            shared.enrollment_status_event()["state"], "idle");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enrollment_pause_resume_and_start_when_enrolled() {
        let (shared, dir) = test_shared("pause");
        pre_enroll(&shared);
        let event = shared.enrollment_status_event();
        assert_eq!(event["state"], "enrolled");
        assert_eq!(event["paused"], true);
        assert_eq!(event["activated"], false);
        assert_eq!(event["account"]["username"], "boss");
        // Start while enrolled: report, no new attempt.
        shared.start_enrollment(None);
        assert!(shared.enroll.lock().unwrap().attempt.is_none());
        assert_eq!(
            shared.enrollment_status_event()["state"], "enrolled");
        // Resume clears paused + relay_stop; pause sets both.
        shared.pause_enrollment(false);
        assert!(!shared.relay_stop.load(Ordering::SeqCst));
        assert_eq!(
            shared.enrollment_status_event()["paused"], false);
        shared.pause_enrollment(true);
        assert!(shared.relay_stop.load(Ordering::SeqCst));
        assert_eq!(
            shared.enrollment_status_event()["paused"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enrollment_sign_out_deletes_local_when_hub_down() {
        let (shared, dir) = test_shared("signout");
        pre_enroll(&shared);
        shared
            .handle_enrollment(
                &json!({"cmd": "enrollmentSignOut", "host": ""}))
            .unwrap();
        // Cleanup thread: SignOutHost to 127.0.0.1:1
        // fails, local enrollment still deleted.
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(10);
        loop {
            let event = shared.enrollment_status_event();
            if event["state"] == "idle" {
                // Identity survives (fingerprint stable).
                assert!(event["fingerprint"].is_string());
                break;
            }
            assert!(std::time::Instant::now() < deadline,
                    "sign-out stuck at {event}");
            std::thread::sleep(
                std::time::Duration::from_millis(50));
        }
        let store = shared.store().unwrap();
        let store = store.lock().unwrap();
        assert!(store.enrollment().is_none());
        assert!(store.host_identity().is_some());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// End-to-end enrollment driver against a loopback
    #[test]
    fn host_info_fields_never_empty() {
        // Regression (boss HP 2027-01-02): os_version was
        // hard-coded "" and StartEnrollment was rejected
        // invalid_argument. Every field must be non-empty
        // on any platform the tests run on.
        let info = host_info();
        for value in [&info.hostname, &info.platform,
                      &info.arch, &info.os_version,
                      &info.runner_version] {
            assert!(!value.trim().is_empty(), "{info:?}");
        }
        info.validate().unwrap();
        assert_eq!(windows_version("19045", "22H2").unwrap(),
                   "Windows 10 22H2");
        assert_eq!(windows_version("22631", "24H2").unwrap(),
                   "Windows 11 24H2");
        assert!(windows_version("bad", "").is_none());
        let reg = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\x\r\n    \
                   CurrentBuildNumber    REG_SZ    19045\r\n";
        assert_eq!(parse_reg_sz(reg, "CurrentBuildNumber")
                   .unwrap(), "19045");
        assert!(parse_reg_sz(reg, "DisplayVersion").is_none());
    }

    #[test]
    fn claim_expiry_clears_stale_enrollment() {
        // RFC 3339 parsing: Z, offset, fractional, junk.
        assert_eq!(parse_rfc3339_secs("1970-01-01T00:00:00Z"),
                   Some(0));
        assert_eq!(
            parse_rfc3339_secs("2027-01-02T15:24:00+08:00"),
            parse_rfc3339_secs("2027-01-02T07:24:00Z"));
        assert_eq!(
            parse_rfc3339_secs("2027-01-02T07:24:00.500Z"),
            parse_rfc3339_secs("2027-01-02T07:24:00Z"));
        assert_eq!(parse_rfc3339_secs("x"), None);
        assert_eq!(parse_rfc3339_secs("2027-13-02T07:24:00Z"),
                   None);

        // Boss HP 2027-01-02: registered, never activated,
        // claim lapsed, hub deleted the node, local status
        // stayed 已注册（未激活）. Status must expire it.
        let (shared, dir) = test_shared("claim-expired");
        let origin = Origin::parse("http://127.0.0.1:1").unwrap();
        {
            let store = shared.store().unwrap();
            let mut store = store.lock().unwrap();
            store.load_or_create_host_identity(1).unwrap();
            let approved = ApprovedEnrollment {
                host_id: "host-1".into(),
                relay_url: origin.relay_host_url(),
                account: Account {
                    username: "boss".into(),
                    display_name: "Boss".into(),
                },
                claim_expires_at: "2020-01-01T00:00:00Z".into(),
            };
            let credential = format!("rhc_{}", "a".repeat(43));
            store.store_enrollment_paused(
                &origin, &approved, &credential, false, false)
                .unwrap();
            let view = store.enrollment().unwrap();
            assert!(claim_expired(&view, super::now_secs()));
        }
        let event = shared.enrollment_status_event();
        assert_eq!(event["state"], "idle", "{event}");
        assert!(event["error"].as_str().unwrap()
            .contains("重新注册"), "{event}");
        // Notice replays on re-query, record stays gone.
        let event = shared.enrollment_status_event();
        assert_eq!(event["state"], "idle");
        assert!(event["error"].as_str().unwrap()
            .contains("重新注册"));
        let store = shared.store().unwrap();
        assert!(store.lock().unwrap().enrollment().is_none());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enrollment_start_error_carries_hub_detail() {
        let msg = enrollment_start_error(
            400, RpcErrorCode::InvalidArgument,
            "host.os_version is required");
        assert!(msg.contains("HTTP 400 invalid_argument"));
        assert!(msg.contains("host.os_version is required"));
        // Empty hub message still shows status + code.
        let msg = enrollment_start_error(
            429, RpcErrorCode::ResourceExhausted, "  ");
        assert!(msg.contains("HTTP 429 resource_exhausted"));
        // Secrets in a hub message are redacted.
        let cred = format!("rhc_{}", "a".repeat(43));
        let msg = enrollment_start_error(
            400, RpcErrorCode::InvalidArgument,
            &format!("bad {cred}"));
        assert!(!msg.contains(&cred), "{msg}");
    }

    /// fake hub: start -> awaiting (user code shown,
    /// device code never in the event) -> approved ->
    /// confirming (persisted paused) -> confirm ->
    /// enrolled unpaused -> sign out -> idle.
    #[test]
    fn enrollment_driver_against_fake_hub() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let credential = format!("rhc_{}", "b".repeat(43));
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let server = {
            let seen = seen.clone();
            let origin = origin.clone();
            let credential = credential.clone();
            std::thread::spawn(move || {
                let mut polls = 0;
                // start + 2 polls + sign-out
                for _ in 0..4 {
                    let (stream, _) = listener.accept().unwrap();
                    let mut reader =
                        BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    reader.read_line(&mut request_line).unwrap();
                    let mut content_length = 0usize;
                    let mut auth = String::new();
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" || line.is_empty() {
                            break;
                        }
                        let lower = line.to_ascii_lowercase();
                        if let Some(v) =
                            lower.strip_prefix("content-length:")
                        {
                            content_length =
                                v.trim().parse().unwrap_or(0);
                        }
                        if lower.starts_with("authorization:") {
                            auth = line.trim().to_string();
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    reader.read_exact(&mut body).unwrap();
                    let path = request_line
                        .split_whitespace().nth(1)
                        .unwrap_or("").to_string();
                    seen.lock().unwrap().push(format!(
                        "{path} auth={} body={}",
                        if auth.is_empty() { "none" }
                        else { "bearer" },
                        String::from_utf8_lossy(&body)));
                    let response = if path.ends_with(
                        "StartEnrollment")
                    {
                        json!({
                            "deviceCode": "secret-device-code",
                            "userCode": "BCDF-GHJK",
                            "verificationUri":
                                format!("{origin}/hosts/add"),
                            "verificationUriComplete": format!(
                                "{origin}/hosts/add?code=BCDF-GHJK"),
                            "expiresIn": 600,
                            "interval": 1,
                        })
                    } else if path.ends_with("PollEnrollment") {
                        polls += 1;
                        if polls == 1 {
                            json!({"state":
                                "ENROLLMENT_STATE_PENDING"})
                        } else {
                            json!({
                                "state":
                                    "ENROLLMENT_STATE_APPROVED",
                                "hostId": "host-9",
                                "credential": credential,
                                "relayUrl": format!(
                                    "ws://127.0.0.1:{port}/relay/host"),
                                "account": {
                                    "username": "boss",
                                    "displayName": "Boss"},
                                "claimExpiresAt":
                                    "2099-01-01T00:00:00Z",
                            })
                        }
                    } else {
                        json!({})
                    };
                    let payload = response.to_string();
                    let mut stream = stream;
                    write!(stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: \
                         application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{}",
                        payload.len(), payload).unwrap();
                }
            })
        };
        let (shared, dir) = test_shared("fakehub");
        let wait_state = |want: &str| {
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs(15);
            loop {
                let event = shared.enrollment_status_event();
                if event["state"] == want {
                    return event;
                }
                assert!(std::time::Instant::now() < deadline,
                        "stuck waiting {want}: {event}");
                std::thread::sleep(
                    std::time::Duration::from_millis(50));
            }
        };
        shared.start_enrollment(Some(&origin));
        let awaiting = wait_state("awaitingApproval");
        assert_eq!(awaiting["userCode"], "BCDF-GHJK");
        assert!(!awaiting.to_string()
            .contains("secret-device-code"));
        assert!(!awaiting.to_string().contains("deviceCode"));
        let confirming = wait_state("confirmingAccount");
        assert_eq!(confirming["account"]["username"], "boss");
        assert_eq!(confirming["hostId"], "host-9");
        assert!(!confirming.to_string().contains(&credential));
        // Persisted paused until confirmation.
        {
            let store = shared.store().unwrap();
            let view = store.lock().unwrap()
                .enrollment().unwrap();
            assert!(view.paused && !view.activated);
        }
        shared.confirm_enrollment(true);
        let enrolled = wait_state("enrolled");
        assert_eq!(enrolled["paused"], false);
        assert_eq!(enrolled["hostId"], "host-9");
        shared.sign_out_enrollment();
        let idle = wait_state("idle");
        assert!(idle["fingerprint"].is_string());
        server.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert!(seen[0].contains("StartEnrollment"));
        assert!(seen[0].contains("hostKey"));
        // Exact StartEnrollment body: host fields all
        // present and non-empty (empty osVersion was
        // rejected by the real hub, 2027-01-02).
        let body: serde_json::Value = serde_json::from_str(
            seen[0].split("body=").nth(1).unwrap()).unwrap();
        let host = body["host"].as_object().unwrap();
        let mut keys: Vec<&str> =
            host.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["arch", "hostname", "osVersion",
                          "platform", "runnerVersion"]);
        for (k, v) in host {
            assert!(!v.as_str().unwrap_or("").trim().is_empty(),
                    "{k} empty in {body}");
        }
        assert_eq!(body["host"]["runnerVersion"],
                   env!("CARGO_PKG_VERSION"));
        assert!(body["hostKey"].as_str()
                .is_some_and(|k| !k.is_empty()));
        assert!(seen[1].contains("PollEnrollment"));
        assert!(seen[1].contains("secret-device-code"));
        assert!(seen[3].contains("SignOutHost"));
        assert!(seen[3].contains("auth=bearer"));
        // Credential itself never in recorded request
        // bodies (Bearer header only, redacted above).
        assert!(!seen.join("\n").contains(&credential));
        drop(seen);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancel while awaiting approval: polling stops,
    /// nothing persists, status returns to idle.
    #[test]
    fn enrollment_cancel_while_awaiting_persists_nothing() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let server_origin = origin.clone();
        std::thread::spawn(move || loop {
            let origin = &server_origin;
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader =
                BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err()
                    || line == "\r\n" || line.is_empty()
                {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
            let response = if request_line
                .contains("StartEnrollment")
            {
                json!({
                    "deviceCode": "secret-device-code",
                    "userCode": "BCDF-GHJK",
                    "verificationUri":
                        format!("{origin}/hosts/add"),
                    "verificationUriComplete": format!(
                        "{origin}/hosts/add?code=BCDF-GHJK"),
                    "expiresIn": 600,
                    "interval": 1,
                })
            } else {
                json!({"state": "ENROLLMENT_STATE_PENDING"})
            };
            let payload = response.to_string();
            let mut stream = stream;
            let _ = write!(stream,
                "HTTP/1.1 200 OK\r\nContent-Type: \
                 application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                payload.len(), payload);
        });
        let (shared, dir) = test_shared("cancel");
        shared.start_enrollment(Some(&origin));
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(15);
        while shared.enrollment_status_event()["state"]
            != "awaitingApproval"
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(
                std::time::Duration::from_millis(50));
        }
        shared.cancel_enrollment();
        assert_eq!(
            shared.enrollment_status_event()["state"], "idle");
        let store = shared.store().unwrap();
        assert!(store.lock().unwrap().enrollment().is_none());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_window_single_use_expiry_and_burn() {
        let mut window = LinkWindow::default();
        // Closed window refuses admission.
        assert_eq!(
            window.admission(100).unwrap_err(),
            RejectReason::BadHandshake
        );
        let expires = window.open("secret-a".into(), vec!["lan".into()], 100);
        assert_eq!(expires, 100 + 300);
        let admission = window.admission(399).unwrap();
        assert_eq!(&*admission.secret, "secret-a");
        // Expiry closes it.
        assert_eq!(
            window.admission(400).unwrap_err(),
            RejectReason::BadHandshake
        );
        // Success consumes (single use).
        window.open("secret-b".into(), vec![], 100);
        window.note_success();
        assert!(window.admission(101).is_err());
        // Five failures burn; four do not.
        window.open("secret-c".into(), vec![], 100);
        for _ in 0..4 {
            window.note_failure();
        }
        assert!(window.admission(101).is_ok());
        window.note_failure();
        assert!(window.admission(101).is_err());
    }

    #[test]
    fn store_trust_link_admission_any_route_pin_untouched() {
        let (shared, dir) = test_shared("link-trust");
        let store = shared.store().unwrap();
        let trust = StoreTrust {
            store: store.clone(),
            link: shared.link.clone(),
        };
        // No window open: link refused on every route.
        for route in [RouteKind::Lan, RouteKind::Relay] {
            assert_eq!(
                trust
                    .pairing_admission(PairMode::Link, route, 100)
                    .unwrap_err(),
                RejectReason::BadHandshake
            );
        }
        shared
            .link
            .lock()
            .unwrap()
            .open("link-secret".into(), vec!["lan".into()], 100);
        // Open window admits direct and relay alike.
        for route in [RouteKind::Lan, RouteKind::Relay] {
            let admission = trust
                .pairing_admission(PairMode::Link, route, 101)
                .unwrap();
            assert_eq!(&*admission.secret, "link-secret");
        }
        // Link failure/success never touch PIN guard.
        trust.note_pair_failure(PairMode::Link);
        assert_eq!(store.lock().unwrap().pin_guard().failed_pins, 0);
        trust.note_pair_success(PairMode::Link);
        assert_eq!(store.lock().unwrap().pin_guard().failed_pins, 0);
        // Consumed: next link attempt refused.
        assert!(trust
            .pairing_admission(PairMode::Link, RouteKind::Lan, 102)
            .is_err());
        drop(trust);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
