//! P1 wiring: adapt daemon Runtime + IdentityStore to
//! companion_host driver; direct listener then relay host
//! loop with reconnect. Opt-in via env until settings UI:
//! RQ_COMPANION=1 enables, RQ_COMPANION_DIRECT=ip:port
//! binds direct, RQ_IDENTITY_DIR overrides store dir.
use crate::companion_host::*;
use crate::daemon_runtime::Runtime;
use crate::hub::*;
use crate::identity_store::IdentityStore;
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

/// Start companion host if RQ_COMPANION=1. Direct first
/// (RQ_COMPANION_DIRECT), relay loop if enrolled.
pub fn maybe_start(runtime: Arc<Runtime>, stop: Arc<AtomicBool>) {
    if std::env::var("RQ_COMPANION").ok().as_deref() != Some("1") { return; }
    std::thread::spawn(move || {
        if let Err(e) = run(runtime, stop) { eprintln!("[runner-qt companion] {e}"); }
    });
}

fn run(runtime: Arc<Runtime>, stop: Arc<AtomicBool>) -> Result<(), String> {
    let dir = store_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut store = IdentityStore::open_in_dir(&dir).map_err(|e| e.to_string())?;
    store.load_or_create_host_identity(now_secs()).map_err(|e| e.to_string())?;
    let private = *store.host_private_key().ok_or("no identity")?;
    let hostname = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "runner-qt".into());
    let mut config = HostConfig::new(private, hostname.clone());
    if let Ok(addr) = std::env::var("RQ_COMPANION_DIRECT") {
        if let Ok(sa) = addr.parse::<SocketAddr>() {
            config.lan_endpoint = Some(Endpoint { address: sa.ip().to_string(), port: sa.port() });
        }
    }
    let store = Arc::new(Mutex::new(store));
    let driver = HostDriver::new(config, Arc::new(RuntimeBackend { runtime }),
        Arc::new(StoreTrust { store: store.clone() }), stop.clone());
    if let Ok(addr) = std::env::var("RQ_COMPANION_DIRECT") {
        let sa: SocketAddr = addr.parse().map_err(|e| format!("{e}"))?;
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
