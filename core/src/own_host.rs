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
use crate::companion_host::*;
use crate::daemon_runtime::Runtime;
use crate::hub::*;
use crate::identity_store::IdentityStore;
use crate::own_remote::{start_remote_client, OwnRemoteClient};
use crate::transport::*;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc::Receiver, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

struct RuntimeChannel { runtime: Arc<Runtime>, id: u64, rx: Receiver<Arc<Vec<u8>>> }
impl HostChannel for RuntimeChannel {
    fn overview(&mut self) -> Result<Value, BackendError> { Ok(self.runtime.overview_value()) }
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

pub struct StoreTrust { store: Arc<Mutex<IdentityStore>> }
impl TrustStore for StoreTrust {
    fn is_trusted(&self, public: &PublicKey32) -> bool { self.store.lock().unwrap().is_trusted_public_key(public) }
    fn pairing_admission(&self, mode: PairMode, route: RouteKind, _now: u64) -> Result<PairingAdmission, RejectReason> {
        if mode == PairMode::Link { return Err(RejectReason::BadHandshake); }
        if route != RouteKind::Relay { return Err(RejectReason::BadHandshake); }
        let s = self.store.lock().unwrap();
        match s.pin() {
            Some(pin) => Ok(PairingAdmission { secret: zeroize::Zeroizing::new(pin.to_string()), generation: 0 }),
            None => Err(RejectReason::NoPin),
        }
    }
    fn record_pairing(&self, public: &PublicKey32, name: &str) -> Result<(), String> {
        self.store.lock().unwrap().trust_paired_device(*public, name, ClientKind::Unknown, now_secs())
            .map(|_| ()).map_err(|e| e.to_string())
    }
    fn note_pair_failure(&self, _mode: PairMode) -> RejectReason {
        self.store.lock().unwrap().record_pin_failure().unwrap_or(RejectReason::WrongPin)
    }
    fn note_pair_success(&self, _mode: PairMode) { let _ = self.store.lock().unwrap().record_pin_success(); }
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
    fn ensure_host(&self) -> Result<(), String> {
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
        std::thread::spawn(move || {
            if let Err(e) = run_host(runtime, stop, direct, store) {
                eprintln!("[runner-qt companion] {e}");
            }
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
    });
    {
        let shared = shared.clone();
        runtime.install_remote_controller(Arc::new(move |own| {
            shared.set_remote(own)
        }));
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
            direct: Option<String>,
            store: Arc<Mutex<IdentityStore>>) -> Result<(), String> {
    let private = {
        let mut store = store.lock().unwrap();
        store.load_or_create_host_identity(now_secs()).map_err(|e| e.to_string())?;
        *store.host_private_key().ok_or("no identity")?
    };
    let hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "runner-qt".into());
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
        Arc::new(StoreTrust { store: store.clone() }), stop.clone());
    if let Some(sa) = direct_addr {
        spawn_direct_listener(sa, driver.clone(), stop.clone()).map_err(|e| e.to_string())?;
        eprintln!("[runner-qt companion] direct {sa}");
    }
    // Relay loop with reconnect backoff.
    let host_info = HostInfo { hostname, platform: if cfg!(windows) {"windows".into()} else {"linux".into()},
        arch: std::env::consts::ARCH.into(), os_version: String::new(),
        runner_version: env!("CARGO_PKG_VERSION").into() };
    let mut attempt = 0u32;
    while !stop.load(Ordering::SeqCst) {
        let enrollment = { store.lock().unwrap().enrollment() };
        let Some(enr) = enrollment else {
            std::thread::sleep(Duration::from_secs(5)); continue;
        };
        if enr.paused { std::thread::sleep(Duration::from_secs(5)); continue; }
        let credential = { store.lock().unwrap().credential_for_origin(&enr.origin) };
        let Some(credential) = credential else { std::thread::sleep(Duration::from_secs(5)); continue; };
        let cfg = TransportConfig::default();
        match connect_relay_host(&cfg, &enr.origin, &enr.relay_url, &credential, Duration::from_secs(15)) {
            Ok(mut ws) => { ws.set_write_timeout(Some(Duration::from_secs(10)));
                attempt = 0;
                let (tx, rx) = std::sync::mpsc::channel::<RelayWelcome>();
                let store2 = store.clone();
                std::thread::spawn(move || {
                    if let Ok(w) = rx.recv() {
                        let _ = store2.lock().unwrap().mark_enrollment_activated(Some(&w.name));
                    }
                });
                let end = serve_relay_host(ws, driver.clone(), &host_info, Some(&enr.host_id), stop.clone(), Some(tx));
                eprintln!("[runner-qt companion] relay ended {end:?}");
                if matches!(end, RelayEnd::Closed { code: Some(4001|4003), .. }) { break; }
            }
            Err(e) => eprintln!("[runner-qt companion] relay connect {e}"),
        }
        attempt += 1;
        let delay = reconnect_delay_ms(attempt, now_secs().wrapping_mul(2654435761));
        std::thread::sleep(Duration::from_millis(delay.max(1000)));
    }
    Ok(())
}

/// Enrollment driver: start + poll until approved/denied/
/// expired, persist credential atomically via store.
pub fn enroll(store: &mut IdentityStore, origin: &Origin, host: &HostInfo,
              on_code: &dyn Fn(&str, &str), stop: &AtomicBool) -> Result<ApprovedEnrollment, String> {
    store.load_or_create_host_identity(now_secs()).map_err(|e| e.to_string())?;
    let public = store.host_identity().ok_or("no identity")?.public_key;
    let cfg = TransportConfig::default();
    let req = start_enrollment_request(origin, host, &public).map_err(|e| e.to_string())?;
    let body = execute_rpc(&cfg, &req, None).map_err(|e| e.to_string())?;
    let start = parse_start_enrollment_response(origin, &body).map_err(|e| e.to_string())?;
    on_code(&start.user_code, &start.verification_uri_complete);
    let deadline = std::time::Instant::now() + Duration::from_secs(start.expires_in_secs + 300);
    while std::time::Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_secs(start.interval_secs.max(1)));
        let req = poll_enrollment_request(origin, &start.device_code);
        let body = match execute_rpc(&cfg, &req, None) { Ok(b) => b, Err(_) => continue };
        match parse_poll_enrollment_response(origin, &body).map_err(|e| e.to_string())? {
            PollParse::Pending => continue,
            PollParse::Denied => return Err("enrollment denied".into()),
            PollParse::Expired => return Err("enrollment expired".into()),
            PollParse::Approved { approved, credential_value } => {
                store.store_enrollment(origin, &approved, &credential_value, false).map_err(|e| e.to_string())?;
                return Ok(approved);
            }
        }
    }
    Err("enrollment timed out".into())
}

#[cfg(test)]
mod tests {
    use super::resolve_config;
    use super::{Shared, SharedInner};
    use crate::daemon_runtime::{DaemonConfig, Runtime};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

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
}
