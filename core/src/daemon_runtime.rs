//! Own-daemon runtime glue (P0, see
//! `docs/protocol/04-p0-plan.md` §3.1/§3.3): the blocking
//! main loop that wires the platform-independent session
//! registry ([`crate::daemon::Registry`]) to the OS layer
//! ([`crate::daemon_platform::PipeServer`] /
//! [`crate::daemon_platform::PtyChild`]).
//!
//! Shape of the loop:
//!
//! * [`serve`] / [`run_daemon`] accept pipe clients on the
//!   calling thread (one reader thread + one writer thread
//!   per client) until the stop flag is set -- by the
//!   `shutdown` CMD (the `--daemon-stop` path,
//!   [`request_shutdown`]), by [`Runtime::request_stop`], or
//!   by an accept failure before the first client (the pipe
//!   first-instance flag makes that the single-daemon
//!   check: a second daemon fails to bind and exits).
//! * Handshake: the first frame must be `HELLO` (JSON
//!   `{client?, version?, protocol?}`, all optional); the
//!   daemon replies `WELCOME` (`{protocol, version, pid,
//!   exe, host, versionMismatch}`) followed by one
//!   `overview` EVENT so a reattaching GUI sees the live
//!   sessions immediately. A `protocol` other than
//!   [`PROTOCOL_VERSION`] is refused with an `error` EVENT
//!   and a disconnect; a mere version difference is only
//!   flagged in WELCOME (`versionMismatch`) -- whether to
//!   proceed is the client's call, and the daemon is never
//!   auto-killed over it (plan §3.1.5, sessions live here).
//! * After HELLO: `CMD` frames carry the existing rq JSON
//!   commands verbatim into `Registry::handle_command`;
//!   `INPUT` frames carry raw terminal bytes
//!   (`daemon_platform::parse_input_payload`) straight to
//!   the session's input queue. Two CMDs are intercepted
//!   before the registry: `ping` (probe; `result` tag
//!   `ping`) and `shutdown` (reply `result` tag `shutdown`,
//!   then stop accepting, kill every session tree and
//!   disconnect every client). Everything else, including
//!   unknown commands, is the registry's business.
//! * [`crate::daemon::Effect`]s execute in order on the
//!   requesting client's reader thread -- spawn / kill /
//!   resize are quick, and input goes through a per-session
//!   bounded queue drained by a writer thread, because
//!   `PtyChild::write_input` blocks while the child is not
//!   reading and a stuck paste must not block that client's
//!   `stopSession`. Effects run *before* the outcome's
//!   events are routed, so a `result` reaching the GUI
//!   implies the process really spawned (input sent in
//!   reply finds its child); a spawn failure's
//!   `spawn_failed` outcome is routed right after the
//!   original events, preserving the registry's optimistic
//!   `result` -> `error` -> `overview` order. The one
//!   exception is `openSession`: the snapshot routes first
//!   and the attach resize (the registry emits no Resize
//!   effect for attach, so the runtime synthesizes one)
//!   runs after, so the TUI redraw it triggers arrives as
//!   `output` after the snapshot, not before it.
//! * Per spawn: a reader thread drains the ConPTY output
//!   into `Registry::push_output` (OSC 7501 status works
//!   for unattached sessions) and a watcher thread blocks
//!   in `PtyChild::wait`, joins the reader (so final output
//!   is pushed before `closed`), then reports
//!   `Registry::on_exit`. Both threads are generation-
//!   guarded: they only act while the children table
//!   still holds *their* child, so a stop/delete (which
//!   already emitted `closed`) is not reported twice and
//!   a restart's old reader/watcher cannot pollute or
//!   stop the new generation.
//! * Session metadata persists to a JSON file
//!   (`DaemonConfig::sessions_file`, default
//!   `sessions.json` beside the identity store, env
//!   `RQ_SESSIONS_FILE` overrides): loaded at
//!   [`Runtime`] start as stopped/resumable rows and
//!   rewritten atomically (tmp + rename) after every
//!   session mutation, so a daemon restart keeps the
//!   session list (title/kind/preset/launch spec/
//!   archived/unread/size; no replay ring). A corrupt
//!   file is quarantined aside, never silently
//!   overwritten, and never blocks startup.
//! * Remote hosts (P2): commands whose `host` is neither
//!   empty nor the local host dispatch to the installed
//!   [`RemoteBackend`] (the daemon-hosted companion
//!   client, own_remote.rs) instead of the registry;
//!   `refreshNodes` also refreshes its directory, and
//!   `setRemoteBackend{backend}` starts/stops it through
//!   the installed controller (own_host). Remote `INPUT`
//!   frames encode the session as `host\u{1f}session`.
//!   Companion-host (external) clients never see remote
//!   commands or events: a paired peer only reaches the
//!   local host. Remote events broadcast to pipe (GUI)
//!   clients only via [`Runtime::broadcast_event`].
//! * Events: `overview` / `status` / `closed` / `resized`
//!   broadcast to every connected client; `output` goes
//!   to the clients attached to that session;
//!   `snapshot` / `result` / `error` go to the requesting
//!   client only (async outcomes with no requester
//!   broadcast as a fallback). Each client has a bounded
//!   writer queue; a client that stops reading is
//!   disconnected once the queue fills (it can reattach
//!   and replay the snapshot ring) rather than buffering
//!   unbounded output in the daemon. Disconnecting a
//!   client detaches exactly the sessions it attached
//!   (`closeSession` per counted `openSession`), so the
//!   registry's attach count and viewed flag cannot leak
//!   when a GUI exits; sessions themselves keep running.
//!
//! Non-Windows: [`serve`] returns
//! `io::ErrorKind::Unsupported` (plan §3.2: no Unix PTY).
//! The registry glue itself is platform-independent and
//! unit-tested off Windows against fake clients/streams;
//! only the pipe/ConPTY ends are stubs there.
//!
//! Wiring (not in this file): `lib.rs` needs
//! `pub mod daemon_runtime;` -- the `rq_daemon_main` /
//! `rq_daemon_stop` C entry points below then export from
//! the staticlib -- and `app/main.cpp` branches on
//! `--daemon` / `--daemon-stop` before `QApplication`.

use crate::daemon::{Effect, Outcome, PersistedSession, Preset, Registry, DEFAULT_RING_CAP};
#[cfg(windows)]
use crate::daemon_platform::PipeServer;
use crate::daemon_platform::{
    connect_pipe, default_pipe_name, parse_input_payload, Frame, PipeStream, PtyChild, FRAME_CMD,
    FRAME_EVENT, FRAME_HELLO, FRAME_INPUT, FRAME_WELCOME,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Wire protocol version spoken in HELLO/WELCOME. Bump
/// only on an incompatible frame/CMD change; rq JSON
/// command/event shapes evolve additively without it.
pub const PROTOCOL_VERSION: u64 = 1;

/// Pipe instances are capped at 8 in the platform layer
/// (GUI + `--daemon-stop` + probes); mirror that here so
/// an excess client is disconnected instead of failing
/// the next accept.
const MAX_CLIENTS: usize = 64;
/// Per-client outbound queue, in encoded frames. Output
/// frames are at most one 64 KiB PTY read (base64 in
/// JSON), so this bounds a stalled client to a few tens
/// of MiB before it is disconnected.
const CLIENT_QUEUE_CAP: usize = 512;
/// Per-session input queue, in chunks. A paste larger
/// than the queue drains as the child reads; chunks past
/// the cap are dropped (see `enqueue_input`).
const INPUT_QUEUE_CAP: usize = 256;
/// ConPTY read chunk; also the output-event coalescing
/// unit (plan §3.3: <= 64 KiB). There is no timer merge:
/// `PtyReader` is blocking-only, so a time-based coalesce
/// would need a pollable reader in the platform layer.
const PTY_READ_CHUNK: usize = 64 * 1024;
/// Grace for writer threads to flush queued frames
/// (notably the `shutdown` result) before clients are
/// force-disconnected during daemon shutdown.
const SHUTDOWN_FLUSH_GRACE: Duration = Duration::from_millis(150);
/// Consecutive accept failures tolerated after the first
/// client before the daemon gives up and exits (a daemon
/// that can no longer accept is worse than none: the GUI
/// would keep finding a live pipe with dead sessions
/// behind it). Failures before the first client -- the
/// single-instance bind failure -- return immediately.
const MAX_ACCEPT_ERRORS: u32 = 10;

/// Daemon configuration. Defaults: per-user pipe name,
/// host `local`, registry ring cap, no extra presets
/// (the registry pre-registers `pi` and `cmd`), crate
/// version, session metadata persisted to
/// [`default_sessions_file`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub pipe_name: String,
    pub host: String,
    pub ring_cap: usize,
    pub presets: Vec<Preset>,
    pub version: String,
    /// Session-metadata JSON file loaded at [`Runtime`]
    /// start and rewritten after session mutations.
    /// `None` disables persistence (tests, embedders
    /// that keep sessions purely in memory).
    pub sessions_file: Option<PathBuf>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            pipe_name: default_pipe_name(),
            host: "local".to_string(),
            ring_cap: DEFAULT_RING_CAP,
            presets: Vec::new(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            sessions_file: Some(default_sessions_file()),
        }
    }
}

impl DaemonConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_pipe_name(mut self, pipe_name: impl Into<String>) -> Self {
        self.pipe_name = pipe_name.into();
        self
    }

    pub fn with_sessions_file(mut self, sessions_file: Option<PathBuf>) -> Self {
        self.sessions_file = sessions_file;
        self
    }
}

/// Default session-metadata file: `RQ_SESSIONS_FILE`
/// when set (non-empty), else `sessions.json` in the
/// identity-store directory -- `RQ_IDENTITY_DIR`, else
/// `%APPDATA%\RunnerQt` on Windows, else
/// `<temp>\RunnerQt` -- mirroring `own_host::store_dir`.
pub fn default_sessions_file() -> PathBuf {
    resolve_sessions_file(
        std::env::var("RQ_SESSIONS_FILE").ok(),
        std::env::var("RQ_IDENTITY_DIR").ok(),
        std::env::var("APPDATA").ok(),
    )
}

fn resolve_sessions_file(
    file_override: Option<String>,
    identity_dir: Option<String>,
    appdata: Option<String>,
) -> PathBuf {
    if let Some(file) = file_override.filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(file);
    }
    if let Some(dir) = identity_dir.filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(dir).join("sessions.json");
    }
    let _ = &appdata; // only consulted on Windows below
    #[cfg(windows)]
    if let Some(dir) = appdata.filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(dir).join("RunnerQt").join("sessions.json");
    }
    std::env::temp_dir().join("RunnerQt").join("sessions.json")
}

// ---- session metadata file ----

const SESSIONS_FORMAT: &str = "runner-qt-sessions";
const SESSIONS_VERSION: u64 = 1;

struct SessionStore {
    path: PathBuf,
    /// The existing file could not be read or quarantined;
    /// saves are skipped rather than overwriting data we
    /// could not parse (it may be recoverable by hand).
    blocked: bool,
}

/// Load persisted sessions. Missing file = empty list.
/// Anything unreadable/corrupt is logged and either
/// quarantined aside (`sessions.json.corrupt-<ts>`,
/// after which saves may create a fresh file) or, when
/// quarantine itself fails, left untouched with saves
/// blocked. Never fails startup.
fn load_sessions(path: &Path) -> (Vec<PersistedSession>, bool) {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Vec::new(), false),
        Err(e) => {
            eprintln!(
                "[runner-qt daemon] cannot read sessions file {}: {e}; \
                 persistence disabled for this run",
                path.display()
            );
            return (Vec::new(), true);
        }
    };
    match parse_sessions(&data) {
        Ok(records) => (records, false),
        Err(reason) => {
            eprintln!(
                "[runner-qt daemon] sessions file {} is corrupt ({reason})",
                path.display()
            );
            let quarantine = PathBuf::from(format!(
                "{}.corrupt-{}",
                path.display(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            ));
            match std::fs::rename(path, &quarantine) {
                Ok(()) => {
                    eprintln!(
                        "[runner-qt daemon] quarantined corrupt sessions \
                         file to {}",
                        quarantine.display()
                    );
                    (Vec::new(), false)
                }
                Err(e) => {
                    eprintln!(
                        "[runner-qt daemon] cannot quarantine sessions \
                         file ({e}); persistence disabled for this run"
                    );
                    (Vec::new(), true)
                }
            }
        }
    }
}

fn parse_sessions(data: &[u8]) -> Result<Vec<PersistedSession>, String> {
    let value: Value =
        serde_json::from_slice(data).map_err(|e| format!("invalid JSON: {e}"))?;
    // Envelope {"format","version","sessions":[...]}; a
    // bare array is accepted too (hand-written files).
    let sessions = match &value {
        Value::Array(_) => value.clone(),
        Value::Object(map) => {
            if let Some(format) = map.get("format").and_then(Value::as_str) {
                if format != SESSIONS_FORMAT {
                    return Err(format!("unknown format {format:?}"));
                }
            }
            if let Some(version) = map.get("version").and_then(Value::as_u64) {
                if version > SESSIONS_VERSION {
                    return Err(format!("unsupported version {version}"));
                }
            }
            map.get("sessions")
                .cloned()
                .ok_or_else(|| "missing sessions array".to_string())?
        }
        _ => return Err("top level is not an object or array".to_string()),
    };
    serde_json::from_value(sessions).map_err(|e| format!("invalid session record: {e}"))
}

/// Rewrite the sessions file atomically: write a temp
/// file in the same directory, fsync, rename over the
/// target (std rename replaces on Windows too), so a
/// crash mid-save leaves either the old or the new
/// complete file, never a torn one.
fn save_sessions(path: &Path, records: &[PersistedSession]) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(&json!({
        "format": SESSIONS_FORMAT,
        "version": SESSIONS_VERSION,
        "sessions": records,
    }))
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    text.push('\n');
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = PathBuf::from(format!(
        "{}.tmp-{}-{}",
        path.display(),
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let write_tmp = || -> io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    };
    if let Err(e) = write_tmp().and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// One connected client's identity inside the runtime.
pub type ClientId = u64;

/// Parsed HELLO. Every field is optional on the wire;
/// an empty payload is accepted as an all-default HELLO
/// (probe clients), a non-object payload is not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hello {
    pub client: String,
    pub version: String,
    pub protocol: Option<u64>,
}

fn parse_hello(payload: &[u8]) -> Result<Hello, String> {
    if payload.is_empty() {
        return Ok(Hello::default());
    }
    let value: Value =
        serde_json::from_slice(payload).map_err(|e| format!("HELLO 不是合法 JSON：{e}"))?;
    let Some(object) = value.as_object() else {
        return Err("HELLO 必须是 JSON 对象".to_string());
    };
    Ok(Hello {
        client: object
            .get("client")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        version: object
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        protocol: object.get("protocol").and_then(Value::as_u64),
    })
}

fn welcome_value(config: &DaemonConfig, hello: &Hello, client_pid: Option<u32>) -> Value {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    json!({
        "protocol": PROTOCOL_VERSION,
        "version": config.version,
        "pid": std::process::id(),
        "exe": exe,
        "host": config.host,
        "pipe": config.pipe_name,
        "clientPid": client_pid,
        // Empty client version = unversioned probe, not a
        // mismatch; the GUI always sends its version.
        "versionMismatch": !hello.version.is_empty()
            && hello.version != config.version,
    })
}

fn error_event(host: &str, tag: &str, code: &str, message: &str) -> Value {
    json!({"event": "error", "host": host, "tag": tag,
           "session": "", "code": code, "message": message})
}

/// Where one outcome event goes. Request-scoped events
/// (`snapshot`/`result`/`error`) belong to the client
/// that asked -- another client's pending-create table
/// must not consume them, and its user must not see the
/// toast. `output` belongs to the clients attached to
/// that session. State events broadcast so every GUI
/// stays in sync. Async request-scoped outcomes (no
/// origin) broadcast as a fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Origin,
    Attached,
    Broadcast,
}

fn route_for(event: &Value, has_origin: bool) -> Route {
    match event["event"].as_str().unwrap_or("") {
        "output" => Route::Attached,
        "snapshot" | "result" | "error" if has_origin => Route::Origin,
        _ => Route::Broadcast,
    }
}

fn is_shutdown_cmd(cmd: &Value) -> bool {
    cmd["cmd"].as_str() == Some("shutdown")
}

type DisconnectHook = Arc<dyn Fn() + Send + Sync>;

/// Daemon-hosted remote backend (P2 companion client,
/// own_remote.rs): serves rq commands addressed to a
/// remote host fingerprint. Results arrive asynchronously
/// as events the backend broadcasts itself
/// ([`Runtime::broadcast_event`]); `Err` here is only a
/// synchronous refusal (unknown command, bad host id,
/// client stopped) surfaced as an `error` event.
pub trait RemoteBackend: Send + Sync {
    fn handle_command(&self, cmd: &Value) -> Result<(), String>;
    fn handle_input(&self, host: &str, session: &str, data: Vec<u8>);
    /// Refresh the account directory and broadcast a
    /// `nodes` event. `force` bypasses the directory
    /// cache TTL (explicit `refreshNodes`); a fresh pipe
    /// client resyncs with `force = false` so probes do
    /// not turn into hub traffic.
    fn refresh_directory(&self, force: bool);
}

/// Start/stop hook for the remote backend, installed by
/// own_host (which owns the identity store the client
/// shares with the companion host). `true` starts the
/// client and installs it via
/// [`Runtime::install_remote_client`]; `false` uninstalls
/// and stops it. Runtime only: persisting the backend
/// choice is the GUI/state layer's job, so daemon
/// shutdown can stop the client without flipping the
/// persisted setting.
pub type RemoteController =
    Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>;

/// Enrollment command hook (own_host): the daemon owns
/// the identity store, so `enrollment*` commands from a
/// pipe (GUI) client dispatch here instead of the
/// registry. The handler broadcasts `enrollment` events
/// itself (state changes are async: device-code polling,
/// account confirmation); `Err` is a synchronous refusal
/// surfaced as an `error` event. Companion-host
/// (external) peers are refused before dispatch: a paired
/// device must never enroll/sign out this machine.
pub type EnrollmentController =
    Arc<dyn Fn(&Value) -> Result<(), String> + Send + Sync>;

/// The enrollment command names, shared by dispatch here
/// and routing in lib.rs / own_client.rs.
pub fn is_enrollment_cmd(name: &str) -> bool {
    matches!(
        name,
        "enrollmentStatus"
            | "enrollmentStart"
            | "enrollmentCancel"
            | "enrollmentConfirm"
            | "enrollmentPause"
            | "enrollmentSignOut"
    )
}

/// Local-admin commands served by own_host (identity
/// store owner): enrollment plus link-pairing window
/// management. Pipe (GUI) clients only; companion-host
/// external peers are refused in dispatch, and the GUI
/// core routes these to the own daemon whatever the
/// backend settings (lib.rs / own_client.rs gate).
pub fn is_local_admin_cmd(name: &str) -> bool {
    is_enrollment_cmd(name)
        || matches!(
            name,
            "pairingLinkOpen" | "pairingLinkClose" | "pairingLinkStatus"
                | "pairingPinStatus" | "pairingPinSet"
                | "pairingPinUnlock"
        )
}

struct ClientHandle {
    name: String,
    tx: SyncSender<Arc<Vec<u8>>>,
    /// In-process companion-host peer (register_external_client),
    /// not a pipe GUI client: local host only, never sees
    /// remote-backend commands/events.
    external: bool,
    /// Sessions this client attached, counted: split
    /// panes can `openSession` the same session twice and
    /// close once, mirroring the registry's attach count.
    attached: HashMap<String, usize>,
    disconnect: Option<DisconnectHook>,
}

struct ChildEntry {
    child: Arc<PtyChild>,
    input_tx: SyncSender<Vec<u8>>,
}

struct Inner {
    registry: Registry,
    children: HashMap<String, ChildEntry>,
    clients: HashMap<ClientId, ClientHandle>,
    next_client: ClientId,
    shutting_down: bool,
}

/// The daemon runtime: registry + children + clients
/// behind one mutex. The lock is only ever held for
/// registry work and non-blocking queue sends -- never
/// across spawn, pipe I/O or input writes -- so a slow
/// client or child cannot stall the others. Always used
/// through `Arc` (reader/watcher/writer threads hold
/// clones).
pub struct Runtime {
    config: DaemonConfig,
    inner: Mutex<Inner>,
    stop: Arc<AtomicBool>,
    store: Option<SessionStore>,
    /// Serializes snapshot+write so concurrent mutations
    /// (client threads, exit watchers) cannot land an
    /// older snapshot over a newer one. Always taken
    /// before `inner`, never while holding it.
    save_lock: Mutex<()>,
    /// This runtime has saved at least once (i.e. it
    /// mutated sessions). Gates the final shutdown
    /// snapshot: a second daemon that loaded the file,
    /// failed to bind and exits through `shutdown` must
    /// not overwrite the running daemon's newer file
    /// with its stale load.
    sessions_dirty: AtomicBool,
    /// Installed remote backend (companion client), if
    /// running. Cloned out before dispatch so command
    /// handling never holds this lock.
    remote: Mutex<Option<Arc<dyn RemoteBackend>>>,
    /// Start/stop hook for `remote` (own_host); absent in
    /// embedders/tests that never host a companion client.
    remote_controller: Mutex<Option<RemoteController>>,
    /// Enrollment command hook (own_host); absent in
    /// embedders/tests that never enroll.
    enrollment_controller: Mutex<Option<EnrollmentController>>,
}

impl Runtime {
    pub fn new(config: DaemonConfig) -> io::Result<Arc<Self>> {
        Self::with_stop_flag(config, Arc::new(AtomicBool::new(false)))
    }

    /// `stop` is the flag the accept loop polls (via
    /// `PipeServer::accept`); embedders that already own
    /// a stop flag share it here. The `shutdown` CMD and
    /// [`Runtime::request_stop`] set the same flag.
    pub fn with_stop_flag(config: DaemonConfig, stop: Arc<AtomicBool>) -> io::Result<Arc<Self>> {
        if config.host.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "daemon host 不能为空",
            ));
        }
        let mut registry = Registry::new(config.host.clone()).with_ring_cap(config.ring_cap);
        for preset in &config.presets {
            registry
                .register_preset(preset.clone())
                .map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;
        }
        // Restore persisted sessions as stopped/resumable
        // rows. After validation above, so a rejected
        // config never touches (or quarantines) the file.
        let store = config.sessions_file.clone().map(|path| {
            let (records, blocked) = load_sessions(&path);
            let restored = registry.restore_persisted(records);
            if restored > 0 {
                eprintln!(
                    "[runner-qt daemon] restored {restored} session(s) from {}",
                    path.display()
                );
            }
            SessionStore { path, blocked }
        });
        Ok(Arc::new(Self {
            config,
            inner: Mutex::new(Inner {
                registry,
                children: HashMap::new(),
                clients: HashMap::new(),
                next_client: 1,
                shutting_down: false,
            }),
            stop,
            store,
            save_lock: Mutex::new(()),
            sessions_dirty: AtomicBool::new(false),
            remote: Mutex::new(None),
            remote_controller: Mutex::new(None),
            enrollment_controller: Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    /// Ask the accept loop to exit; [`serve`] then kills
    /// every session and disconnects every client. Safe
    /// to call when no loop is running (sets the flag).
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.inner.lock().unwrap().shutting_down || self.stop.load(Ordering::Relaxed)
    }

    pub fn client_count(&self) -> usize {
        self.inner.lock().unwrap().clients.len()
    }

    /// HELLO `client` names of connected clients, for
    /// diagnostics / settings-page status.
    pub fn client_names(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap()
            .clients
            .values()
            .map(|c| c.name.clone())
            .collect()
    }

    pub fn session_count(&self) -> usize {
        self.inner.lock().unwrap().registry.sessions().count()
    }

    /// Sessions actually running (working/idle/needsYou):
    /// stopped and archived rows restored from
    /// sessions.json do not count. The tray status and
    /// stop-confirm text use this -- counting restored
    /// stopped rows told the user sessions were running
    /// when the GUI showed none (boss 2027-01-02).
    pub fn running_session_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .registry
            .sessions()
            .filter(|s| {
                !s.is_archived()
                    && s.status() != crate::daemon::Status::Stopped
            })
            .count()
    }

    /// Persist current session metadata, if a sessions
    /// file is configured and not blocked by a corrupt
    /// load. Best-effort: a save failure is logged, never
    /// fails the command that triggered it (the in-memory
    /// registry stays authoritative for this run). Must
    /// not be called while holding `inner`.
    fn persist_sessions(&self) {
        let Some(store) = &self.store else { return };
        if store.blocked {
            return;
        }
        let _guard = self.save_lock.lock().unwrap();
        let records = self.inner.lock().unwrap().registry.persisted_sessions();
        match save_sessions(&store.path, &records) {
            Ok(()) => self.sessions_dirty.store(true, Ordering::Relaxed),
            Err(e) => eprintln!(
                "[runner-qt daemon] cannot save sessions file {}: {e}",
                store.path.display()
            ),
        }
    }

    /// Final snapshot on shutdown, only when this
    /// runtime actually mutated sessions (see
    /// `sessions_dirty`); catches hook-less changes
    /// such as resize cols/rows since the last save.
    fn persist_sessions_on_shutdown(&self) {
        if self.sessions_dirty.load(Ordering::Relaxed) {
            self.persist_sessions();
        }
    }

    // ---- client registration ----

    fn insert_client_locked(
        inner: &mut Inner,
        name: String,
        disconnect: Option<DisconnectHook>,
        external: bool,
    ) -> Option<(ClientId, Receiver<Arc<Vec<u8>>>)> {
        if inner.clients.len() >= MAX_CLIENTS {
            return None;
        }
        let (tx, rx) = sync_channel(CLIENT_QUEUE_CAP);
        let id = inner.next_client;
        inner.next_client += 1;
        inner.clients.insert(
            id,
            ClientHandle {
                name,
                tx,
                external,
                attached: HashMap::new(),
                disconnect,
            },
        );
        Some((id, rx))
    }

    /// Register a client without a handshake (tests;
    /// pipe clients go through `register_with_welcome`).
    #[cfg(test)]
    fn register_client(
        &self,
        name: impl Into<String>,
        disconnect: Option<DisconnectHook>,
    ) -> Option<(ClientId, Receiver<Arc<Vec<u8>>>)> {
        let mut inner = self.inner.lock().unwrap();
        Self::insert_client_locked(&mut inner, name.into(), disconnect, false)
    }

    /// Register an in-process companion client (P1 host
    /// driver): receives the same encoded EVENT frames as
    /// pipe clients; commands go through handle_command
    /// with this id as origin, input via handle_input.
    pub fn register_external_client(
        &self,
        name: impl Into<String>,
    ) -> Option<(ClientId, Receiver<Arc<Vec<u8>>>)> {
        let mut inner = self.inner.lock().unwrap();
        Self::insert_client_locked(&mut inner, name.into(), None, true)
    }
    pub fn remove_external_client(&self, id: ClientId) { self.remove_client(id); }
    pub fn overview_value(&self) -> Value {
        self.inner.lock().unwrap().registry.overview()
    }

    /// Companion `catalog` result for this host (own_host
    /// RuntimeChannel). Availability probing touches the
    /// filesystem/PATH, so preset launch specs are cloned
    /// out and probed without holding the registry lock.
    pub fn catalog_value(&self) -> Value {
        let presets: Vec<Preset> = {
            let inner = self.inner.lock().unwrap();
            inner.registry.presets().cloned().collect()
        };
        let available: std::collections::HashMap<String, bool> = presets
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    crate::daemon_platform::program_available(&p.launch),
                )
            })
            .collect();
        self.inner
            .lock()
            .unwrap()
            .registry
            .catalog(|p| available.get(&p.name).copied().unwrap_or(false))
    }

    // ---- remote backend (P2 companion client) ----

    /// Install (or clear, with `None`) the remote backend
    /// serving non-local hosts. Called by the controller
    /// on start/stop; dispatch clones the handle out, so
    /// clearing never blocks an in-flight command.
    pub fn install_remote_client(
        &self,
        remote: Option<Arc<dyn RemoteBackend>>,
    ) {
        *self.remote.lock().unwrap() = remote;
    }

    /// Install the start/stop hook behind the
    /// `setRemoteBackend` command (own_host::maybe_start).
    pub fn install_remote_controller(&self, controller: RemoteController) {
        *self.remote_controller.lock().unwrap() = Some(controller);
    }

    fn remote_client(&self) -> Option<Arc<dyn RemoteBackend>> {
        self.remote.lock().unwrap().clone()
    }

    fn remote_controller(&self) -> Option<RemoteController> {
        self.remote_controller.lock().unwrap().clone()
    }

    /// Install the hook behind the `enrollment*`
    /// commands (own_host::maybe_start).
    pub fn install_enrollment_controller(
        &self,
        controller: EnrollmentController,
    ) {
        *self.enrollment_controller.lock().unwrap() = Some(controller);
    }

    fn enrollment_controller(&self) -> Option<EnrollmentController> {
        self.enrollment_controller.lock().unwrap().clone()
    }

    /// Refresh the remote directory if the companion
    /// client is running (enrollment confirm/sign-out
    /// changes what the directory should show). No-op
    /// when the client is off; never starts it.
    pub fn refresh_remote_directory(&self) {
        if let Some(remote) = self.remote_client() {
            remote.refresh_directory(true);
        }
    }

    /// The running remote backend, lazily starting it via
    /// the controller when the persisted remote backend is
    /// `own` but the client is not up yet (GUI activation
    /// replays attaches/refreshNodes before its
    /// `setRemoteBackend` lands; a daemon restart races
    /// the same way). Never starts when the persisted
    /// backend is official: a stray remote command must
    /// not resurrect a client the user switched off.
    fn ensure_remote_client(&self) -> Option<Arc<dyn RemoteBackend>> {
        if let Some(remote) = self.remote_client() {
            return Some(remote);
        }
        let controller = self.remote_controller()?;
        if crate::state::State::load().remote_backend
            != crate::state::Backend::Own
        {
            return None;
        }
        match controller(true) {
            Ok(()) => self.remote_client(),
            Err(e) => {
                eprintln!("[runner-qt daemon] remote client start: {e}");
                None
            }
        }
    }

    fn is_external_client(&self, id: ClientId) -> bool {
        self.inner
            .lock()
            .unwrap()
            .clients
            .get(&id)
            .is_some_and(|c| c.external)
    }

    /// Broadcast one event to every pipe (GUI) client.
    /// External companion-host peers are excluded: remote
    /// directory/session events are this machine's client
    /// view, not something a paired peer may observe.
    /// Stalled clients are disconnected, as in routing.
    pub fn broadcast_event(&self, event: Value) {
        let dead = {
            let inner = self.inner.lock().unwrap();
            let Ok(bytes) = Frame::json(FRAME_EVENT, &event).encode()
            else {
                return; // > MAX_FRAME: cannot happen for rq events
            };
            let bytes = Arc::new(bytes);
            let mut dead: Vec<ClientId> = Vec::new();
            for (id, client) in &inner.clients {
                if client.external {
                    continue;
                }
                match client.tx.try_send(bytes.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_))
                    | Err(TrySendError::Disconnected(_)) => dead.push(*id),
                }
            }
            dead
        };
        for id in dead {
            eprintln!("[runner-qt daemon] disconnecting stalled client {id}");
            self.remove_client(id);
        }
    }

    /// Register a pipe client and queue WELCOME + the
    /// initial overview atomically under the lock, so no
    /// broadcast can overtake the WELCOME on this
    /// client's wire.
    fn register_with_welcome(
        &self,
        hello: &Hello,
        client_pid: Option<u32>,
        disconnect: Option<DisconnectHook>,
    ) -> Option<(ClientId, Receiver<Arc<Vec<u8>>>)> {
        let registered = {
            let mut inner = self.inner.lock().unwrap();
            let (id, rx) = Self::insert_client_locked(&mut inner, hello.client.clone(), disconnect, false)?;
            let welcome = Frame::json(
                FRAME_WELCOME,
                &welcome_value(&self.config, hello, client_pid),
            );
            let overview = Frame::json(FRAME_EVENT, &inner.registry.overview_event());
            if let Some(client) = inner.clients.get(&id) {
                for frame in [welcome, overview] {
                    if let Ok(bytes) = frame.encode() {
                        // Fresh queue, cap >> 2: cannot be full.
                        let _ = client.tx.try_send(Arc::new(bytes));
                    }
                }
            }
            (id, rx)
        };
        // Remote directory resync for the new GUI client
        // (daemon restart / GUI reconnect): cached nodes
        // broadcast right after WELCOME + overview. Lazy
        // start covers a persisted-own backend whose
        // client is not up yet; official never starts here.
        if let Some(remote) = self.ensure_remote_client() {
            remote.refresh_directory(false);
        }
        Some(registered)
    }

    /// Remove a client: detach its sessions in the
    /// registry (sessions keep running), then run its
    /// disconnect hook outside the lock. Idempotent --
    /// reader EOF, writer failure and queue overflow can
    /// all race here.
    fn remove_client(&self, id: ClientId) {
        let (hook, detach_outcomes) = {
            let mut inner = self.inner.lock().unwrap();
            let Some(client) = inner.clients.remove(&id) else {
                return;
            };
            let mut outcomes = Vec::new();
            for (session, count) in &client.attached {
                for _ in 0..*count {
                    outcomes.push(inner.registry.handle_command(&json!({
                        "cmd": "closeSession",
                        "host": self.config.host,
                        "session": session,
                    })));
                }
            }
            (client.disconnect, outcomes)
        };
        if let Some(hook) = hook {
            hook();
        }
        for outcome in detach_outcomes {
            self.route_outcome(None, outcome.events);
        }
    }

    // ---- event routing ----

    /// Route events, then remove any client whose queue
    /// was full or disconnected. Removal happens after
    /// the lock is released (it re-enters routing for
    /// detach outcomes).
    fn route_outcome(&self, origin: Option<ClientId>, events: Vec<Value>) {
        if events.is_empty() {
            return;
        }
        let dead = {
            let inner = self.inner.lock().unwrap();
            let mut dead: Vec<ClientId> = Vec::new();
            for event in &events {
                let Ok(bytes) = Frame::json(FRAME_EVENT, event).encode() else {
                    continue; // > MAX_FRAME: cannot happen for registry events
                };
                let bytes = Arc::new(bytes);
                let targets: Vec<ClientId> = match (route_for(event, origin.is_some()), origin) {
                    (Route::Origin, Some(id)) if inner.clients.contains_key(&id) => {
                        vec![id]
                    }
                    (Route::Attached, _) => {
                        let session = event["session"].as_str().unwrap_or("");
                        let attached: Vec<ClientId> = inner
                            .clients
                            .iter()
                            .filter(|(_, c)| c.attached.contains_key(session))
                            .map(|(id, _)| *id)
                            .collect();
                        // Nobody tracked as attached (the
                        // attach came from an in-process
                        // caller): fall back to broadcast
                        // rather than dropping output the
                        // registry chose to emit.
                        if attached.is_empty() {
                            inner.clients.keys().copied().collect()
                        } else {
                            attached
                        }
                    }
                    // Origin already gone: an async
                    // error still deserves an audience.
                    _ => inner.clients.keys().copied().collect(),
                };
                for id in targets {
                    if dead.contains(&id) {
                        continue;
                    }
                    if let Some(client) = inner.clients.get(&id) {
                        match client.tx.try_send(bytes.clone()) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                                dead.push(id)
                            }
                        }
                    }
                }
            }
            dead
        };
        for id in dead {
            eprintln!("[runner-qt daemon] disconnecting stalled client {id}");
            self.remove_client(id);
        }
    }

    fn send_error(&self, origin: Option<ClientId>, tag: &str, code: &str, message: &str) {
        self.send_error_host(origin, &self.config.host.clone(), tag, code, message);
    }

    fn send_error_host(
        &self,
        origin: Option<ClientId>,
        host: &str,
        tag: &str,
        code: &str,
        message: &str,
    ) {
        self.route_outcome(
            origin,
            vec![error_event(host, tag, code, message)],
        );
    }

    // ---- command dispatch ----

    /// Handle one rq JSON command from `origin` (`None`
    /// for in-process callers). Returns true when the
    /// command was `shutdown` and the daemon is stopping.
    pub fn handle_command(self: &Arc<Self>, origin: Option<ClientId>, cmd: &Value) -> bool {
        // A companion-host peer (external client) reaches
        // the local registry only: no daemon shutdown, no
        // remote-backend control, no remote hosts.
        let external_origin =
            origin.is_some_and(|id| self.is_external_client(id));
        if is_shutdown_cmd(cmd) && external_origin {
            self.send_error(origin, "command", "forbidden",
                            "远程配对设备不能关闭 daemon");
            return false;
        }
        if is_shutdown_cmd(cmd) {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.shutting_down = true;
            }
            // Final metadata snapshot before stopping, so
            // the next daemon start lists these sessions
            // (stopped/resumable) instead of losing them.
            self.persist_sessions_on_shutdown();
            // Queue the reply *before* setting the stop
            // flag: the accept loop wakes on the flag and
            // its shutdown drains the client table, which
            // would leave this result with no target. The
            // flush grace in `shutdown` then covers the
            // writer thread.
            self.route_outcome(
                origin,
                vec![json!({"event": "result", "host": self.config.host,
                             "tag": "shutdown", "result": {}})],
            );
            self.request_stop();
            return true;
        }
        if cmd["cmd"].as_str() == Some("ping") {
            self.route_outcome(
                origin,
                vec![json!({"event": "result", "host": self.config.host,
                             "tag": "ping",
                             "result": {"pid": std::process::id(),
                                        "version": self.config.version,
                                        "sessions": self.session_count()}})],
            );
            return false;
        }
        if self.inner.lock().unwrap().shutting_down {
            self.send_error(origin, "command", "shuttingDown", "daemon 正在关闭");
            return false;
        }

        let name = cmd["cmd"].as_str().unwrap_or("").to_string();
        // Remote-backend control (GUI forwards its
        // persisted remote_backend choice): start/stop the
        // daemon-hosted companion client. Pipe clients
        // only; the controller owns the identity store.
        if name == "setRemoteBackend" {
            if external_origin {
                self.send_error(origin, "setRemoteBackend", "forbidden",
                                "远程配对设备不能切换远程后端");
                return false;
            }
            let backend = cmd["backend"].as_str().unwrap_or("");
            let own = match backend {
                "own" => true,
                "official" => false,
                _ => {
                    self.send_error(origin, "setRemoteBackend",
                                    "badBackend",
                                    "backend 必须是 own 或 official");
                    return false;
                }
            };
            match self.remote_controller() {
                Some(controller) => match controller(own) {
                    Ok(()) => {
                        self.route_outcome(
                            origin,
                            vec![json!({"event": "result", "host": "",
                                         "tag": "setRemoteBackend",
                                         "result": {"backend": backend}})],
                        );
                        if own {
                            if let Some(remote) = self.remote_client() {
                                remote.refresh_directory(true);
                            }
                        }
                    }
                    Err(message) => self.send_error(
                        origin, "setRemoteBackend", "remoteBackend",
                        &message),
                },
                None => self.send_error(
                    origin, "setRemoteBackend", "remoteBackend",
                    "自有 daemon 未启用远程 companion client"),
            }
            return false;
        }
        // Enrollment (own identity registration): pipe
        // clients only, handled by own_host which owns
        // the identity store. Async state arrives as
        // broadcast `enrollment` events; only a
        // synchronous refusal errors here.
        if is_local_admin_cmd(&name) {
            if external_origin {
                self.send_error_host(origin, "", &name, "forbidden",
                                     "远程配对设备不能管理本机注册/配对");
                return false;
            }
            match self.enrollment_controller() {
                Some(controller) => {
                    if let Err(message) = controller(cmd) {
                        self.send_error_host(
                            origin, "", &name, "enrollment",
                            &message);
                    }
                }
                None => self.send_error_host(
                    origin, "", &name, "enrollment",
                    "自有 daemon 未启用注册管理"),
            }
            return false;
        }
        // Directory refresh rides along with the local
        // overview below: GUI refreshNodes means both.
        // External peers only ever see the local overview.
        if name == "refreshNodes" && !external_origin {
            if let Some(remote) = self.ensure_remote_client() {
                remote.refresh_directory(true);
            }
        }
        // Non-local host: the remote backend's command,
        // never the local registry's (a fingerprint host
        // must not create local sessions by accident).
        let host = cmd["host"].as_str().unwrap_or("");
        if !host.is_empty() && host != self.config.host && host != "local" {
            if external_origin {
                self.send_error_host(origin, host, "command", "forbidden",
                                     "远程配对设备只能访问本机节点");
                return false;
            }
            match self.ensure_remote_client() {
                Some(remote) => {
                    if let Err(message) = remote.handle_command(cmd) {
                        self.send_error_host(
                            origin, host, &name, "remoteCommand",
                            &message);
                    }
                }
                None => self.send_error_host(
                    origin, host, &name, "remoteBackendOff",
                    "内置 daemon 模式未启用：companion client 未运行（设置 → 账户切到内置 daemon）"),
            }
            return false;
        }
        let session = cmd["session"].as_str().unwrap_or("").to_string();
        let outcome = {
            let mut inner = self.inner.lock().unwrap();
            // Per-client guards the registry cannot express
            // (its attach/viewed state is global): a client
            // may only detach / mark viewed a session it
            // attached itself, otherwise one GUI closing a
            // pane could detach another's, and a stray
            // markViewed would pin `viewed` with no attach
            // to ever clear it.
            if let Some(id) = origin {
                let attached_here = inner
                    .clients
                    .get(&id)
                    .is_some_and(|c| c.attached.contains_key(&session));
                if (name == "closeSession" || name == "markViewed") && !attached_here {
                    return false;
                }
            }
            let outcome = inner.registry.handle_command(cmd);
            if let Some(id) = origin {
                match name.as_str() {
                    "openSession" => {
                        // Track only a successful attach
                        // (snapshot emitted); a failed one
                        // must not decrement on disconnect.
                        let attached = outcome.events.iter().any(|e| e["event"] == "snapshot");
                        if attached {
                            if let Some(client) = inner.clients.get_mut(&id) {
                                *client.attached.entry(session.clone()).or_insert(0) += 1;
                            }
                        }
                    }
                    "closeSession" => {
                        if let Some(client) = inner.clients.get_mut(&id) {
                            if let Some(count) = client.attached.get_mut(&session) {
                                *count = count.saturating_sub(1);
                                if *count == 0 {
                                    client.attached.remove(&session);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            outcome
        };

        if name == "openSession" {
            // Snapshot first, attach resize after (see the
            // module doc). The registry emits no Resize
            // effect for attach, so synthesize one when
            // the command carried a size.
            let effects = outcome.effects;
            self.route_outcome(origin, outcome.events);
            let deferred = self.execute_effects(effects);
            for outcome in deferred {
                self.route_outcome(origin, outcome.events);
            }
            if let (Some(cols), Some(rows)) = (cmd["cols"].as_u64(), cmd["rows"].as_u64()) {
                self.resize_child(&session, cols, rows);
            }
            return false;
        }

        // Session mutations persist before their events
        // route, so an overview/result the GUI acts on
        // implies the file already matches. An errored
        // command changed nothing and does not rewrite
        // the file; a spawn failure in `deferred` still
        // persists (the row exists, stopped/resumable).
        let mutating = matches!(
            name.as_str(),
            "createChat"
                | "createShell"
                | "stopSession"
                | "resumeSession"
                | "restartSession"
                | "deleteChat"
                | "archiveSession"
                | "unarchiveSession"
                | "deleteArchivedSession"
                | "deleteArchived"
                | "renameChat"
                | "renameSession"
                | "markViewed"
        );
        let errored = outcome.events.iter().any(|e| e["event"] == "error");
        let deferred = self.execute_effects(outcome.effects);
        if mutating && !errored {
            self.persist_sessions();
        }
        self.route_outcome(origin, outcome.events);
        for outcome in deferred {
            self.route_outcome(origin, outcome.events);
        }
        false
    }

    /// Raw terminal input (`INPUT` frame). Dropped
    /// silently when the session has no live child
    /// (stopped, deleted, or spawn still in flight on
    /// another client's thread) -- erroring per keystroke
    /// is worse, matching the registry's JSON input rule.
    pub fn handle_input(&self, session: &str, data: Vec<u8>) {
        if data.is_empty() || self.inner.lock().unwrap().shutting_down {
            return;
        }
        // Remote input encodes the session as
        // `host\u{1f}session` (own_client input_key); the
        // companion-host channel rejects that encoding
        // before calling here (own_host), so only pipe
        // GUI clients can address remote sessions. The
        // unit separator cannot appear in a fingerprint or
        // a session id, so the split is unambiguous. A
        // local/empty host part falls through to the local
        // session named after the separator.
        if let Some((host, remote_session)) = session.split_once('\u{1f}') {
            if !host.is_empty() && host != self.config.host && host != "local" {
                if let Some(remote) = self.ensure_remote_client() {
                    remote.handle_input(host, remote_session, data);
                }
                return;
            }
            self.enqueue_input(remote_session, data);
            return;
        }
        self.enqueue_input(session, data);
    }

    fn enqueue_input(&self, session: &str, data: Vec<u8>) {
        let tx = {
            let inner = self.inner.lock().unwrap();
            inner.children.get(session).map(|e| e.input_tx.clone())
        };
        if let Some(tx) = tx {
            // Full queue: drop the chunk rather than block
            // the client's reader thread (which would also
            // block its stopSession). The cap is deep
            // enough that this means the child has stopped
            // reading entirely.
            let _ = tx.try_send(data);
        }
    }

    fn resize_child(&self, session: &str, cols: u64, rows: u64) {
        let child = {
            let inner = self.inner.lock().unwrap();
            inner.children.get(session).map(|e| e.child.clone())
        };
        if let Some(child) = child {
            // Best-effort: the registry already emitted
            // `resized`; a failure here is a stop/exit race.
            let _ = child.resize(cols, rows);
        }
    }

    // ---- effect execution ----

    /// Execute effects in order, returning deferred
    /// outcomes (spawn failures) for the caller to route
    /// after the original outcome's events.
    fn execute_effects(self: &Arc<Self>, effects: Vec<Effect>) -> Vec<Outcome> {
        let mut deferred = Vec::new();
        for effect in effects {
            match effect {
                Effect::Spawn {
                    session,
                    launch,
                    cols,
                    rows,
                } => {
                    if let Some(outcome) = self.spawn_child(&session, &launch, cols, rows) {
                        deferred.push(outcome);
                    }
                }
                Effect::Kill { session } => self.kill_child(&session),
                Effect::Resize {
                    session,
                    cols,
                    rows,
                } => self.resize_child(&session, cols, rows),
                Effect::WriteInput { session, data } => self.enqueue_input(&session, data),
            }
        }
        deferred
    }

    /// Spawn one session process and its reader / watcher
    /// / input-writer threads. On failure, report through
    /// the registry so the error carries the spawn tag
    /// (`startChat`/`resume`/...) the UI expects.
    fn spawn_child(
        self: &Arc<Self>,
        session: &str,
        launch: &crate::daemon::LaunchSpec,
        cols: u64,
        rows: u64,
    ) -> Option<Outcome> {
        let child = match PtyChild::spawn(launch, cols, rows) {
            Ok(child) => Arc::new(child),
            Err(e) => {
                let outcome = {
                    let mut inner = self.inner.lock().unwrap();
                    inner.registry.spawn_failed(session, &e.to_string())
                };
                // Exit-like transition (row now stopped):
                // persist even if a future caller spawns
                // outside handle_command's mutation hook.
                self.persist_sessions();
                return Some(outcome);
            }
        };
        let (input_tx, input_rx) = sync_channel::<Vec<u8>>(INPUT_QUEUE_CAP);
        {
            let mut inner = self.inner.lock().unwrap();
            // Defensive: a spawn over a live entry (the
            // registry pairs restart's Kill first, so this
            // should not happen) kills the old generation;
            // its watcher then suppresses its exit report.
            if let Some(old) = inner.children.insert(
                session.to_string(),
                ChildEntry {
                    child: child.clone(),
                    input_tx,
                },
            ) {
                old.child.kill();
            }
        }

        // Input writer: serializes writes to this child
        // generation. Ends when the entry is removed
        // (queue closed) or a write fails (child gone).
        {
            let child = child.clone();
            std::thread::spawn(move || {
                while let Ok(data) = input_rx.recv() {
                    if child.write_input(&data).is_err() {
                        break;
                    }
                }
            });
        }

        // Reader: drains ConPTY output into the registry
        // whether or not anyone is attached. The
        // generation guard drops output from a superseded
        // child: after a restart the old reader may still
        // drain its final bytes, and they must not land
        // in the new generation's cleared ring. A natural
        // exit keeps its entry until the watcher joins
        // this reader, so final output is not lost.
        let reader_handle = child.take_reader().map(|mut reader| {
            let runtime = self.clone();
            let session = session.to_string();
            let generation = child.clone();
            std::thread::spawn(move || {
                let mut buffer = vec![0u8; PTY_READ_CHUNK];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let outcome = {
                                let mut inner = runtime.inner.lock().unwrap();
                                let is_current = inner
                                    .children
                                    .get(&session)
                                    .is_some_and(|e| Arc::ptr_eq(&e.child, &generation));
                                if is_current {
                                    inner.registry.push_output(&session, &buffer[..n])
                                } else {
                                    Outcome::default()
                                }
                            };
                            // Status/unread transitions only
                            // (overview/status events), never
                            // per output chunk: an unseen
                            // completion's unread flag must
                            // survive a daemon restart too.
                            if outcome
                                .events
                                .iter()
                                .any(|e| matches!(e["event"].as_str(), Some("status" | "overview")))
                            {
                                runtime.persist_sessions();
                            }
                            runtime.route_outcome(None, outcome.events);
                        }
                    }
                }
            })
        });

        // Exit watcher: wait() closes the pseudoconsole,
        // which EOFs the reader; joining the reader before
        // on_exit keeps final output ahead of `closed`.
        {
            let runtime = self.clone();
            let session = session.to_string();
            let watched = child.clone();
            std::thread::spawn(move || {
                let exit_code = match watched.wait() {
                    Ok(code) => Some(code),
                    Err(_) => {
                        // wait itself failed: kill so the
                        // reader can EOF instead of joining
                        // it forever.
                        watched.kill();
                        None
                    }
                };
                if let Some(reader) = reader_handle {
                    let _ = reader.join();
                }
                let outcome = {
                    let mut inner = runtime.inner.lock().unwrap();
                    // Generation guard: only the generation
                    // still in the table reports its exit.
                    // Stop/delete removed it (closed already
                    // emitted); restart replaced it (the new
                    // generation must stay running).
                    let is_current = inner
                        .children
                        .get(&session)
                        .is_some_and(|e| Arc::ptr_eq(&e.child, &watched));
                    if is_current {
                        inner.children.remove(&session);
                        Some(inner.registry.on_exit(&session, exit_code))
                    } else {
                        None
                    }
                };
                if let Some(outcome) = outcome {
                    // Process exit: stopped (+ maybe unread)
                    // is durable before clients see `closed`.
                    runtime.persist_sessions();
                    runtime.route_outcome(None, outcome.events);
                }
            });
        }
        None
    }

    fn kill_child(&self, session: &str) {
        let entry = {
            let mut inner = self.inner.lock().unwrap();
            inner.children.remove(session)
        };
        if let Some(entry) = entry {
            // Removing the entry first is what makes the
            // watcher suppress its exit report; kill()
            // terminates the job tree and EOFs the reader.
            entry.child.kill();
        }
    }

    /// Kill every session tree and disconnect every
    /// client. Idempotent and terminal: the runtime
    /// refuses further commands afterwards, so build a
    /// fresh one to serve again. Reader/watcher threads are
    /// detached: killed children EOF their readers and
    /// the watchers suppress their reports (entries are
    /// gone), so nothing outlives the process exit that
    /// normally follows.
    pub fn shutdown(&self) {
        // Stop the remote companion client (detach remote
        // channels cleanly); the persisted backend choice
        // is untouched, so the next daemon start brings it
        // back when it is `own`.
        if self.remote_client().is_some() {
            if let Some(controller) = self.remote_controller() {
                if let Err(e) = controller(false) {
                    eprintln!("[runner-qt daemon] remote client stop: {e}");
                }
            }
            self.install_remote_client(None);
        }
        // Snapshot before killing: sessions list again
        // (stopped/resumable) on the next daemon start.
        self.persist_sessions_on_shutdown();
        let (children, clients) = {
            let mut inner = self.inner.lock().unwrap();
            inner.shutting_down = true;
            let children: Vec<ChildEntry> = inner.children.drain().map(|(_, e)| e).collect();
            let clients: Vec<ClientHandle> = inner.clients.drain().map(|(_, c)| c).collect();
            (children, clients)
        };
        self.request_stop();
        for entry in &children {
            entry.child.kill();
        }
        if !clients.is_empty() {
            // Let writer threads flush what is already
            // queued (the shutdown result above all)
            // before the disconnect hooks cut the pipes.
            // Dropping the handles first closes the queues
            // so writers exit after draining.
            let hooks: Vec<DisconnectHook> =
                clients.into_iter().filter_map(|c| c.disconnect).collect();
            std::thread::sleep(SHUTDOWN_FLUSH_GRACE);
            for hook in hooks {
                hook();
            }
        }
    }

    // ---- pipe client handling ----

    /// Serve one connected client until EOF, protocol
    /// failure or daemon shutdown disconnects it. Runs
    /// on its own thread; `writer` is a clone of the same
    /// pipe driven by a dedicated writer thread, and
    /// `disconnect` force-closes the pipe from another
    /// thread (queue overflow, shutdown, writer failure).
    fn handle_client<R, W>(
        self: &Arc<Self>,
        mut reader: R,
        mut writer: W,
        client_pid: Option<u32>,
        disconnect: Option<DisconnectHook>,
    ) where
        R: Read,
        W: Write + Send + 'static,
    {
        // Handshake first, before registration, so an
        // unidentified client receives no broadcasts.
        let first = match Frame::read(&mut reader) {
            Ok(frame) => frame,
            Err(_) => return, // connected and went away
        };
        if first.kind != FRAME_HELLO {
            let _ = Frame::json(
                FRAME_EVENT,
                &error_event(
                    &self.config.host,
                    "hello",
                    "protocolMismatch",
                    "第一帧必须是 HELLO",
                ),
            )
            .write_to(&mut writer);
            return;
        }
        let hello = match parse_hello(&first.payload) {
            Ok(hello) => hello,
            Err(message) => {
                let _ = Frame::json(
                    FRAME_EVENT,
                    &error_event(&self.config.host, "hello", "protocolMismatch", &message),
                )
                .write_to(&mut writer);
                return;
            }
        };
        if let Some(protocol) = hello.protocol {
            if protocol != PROTOCOL_VERSION {
                let _ = Frame::json(
                    FRAME_EVENT,
                    &error_event(
                        &self.config.host,
                        "hello",
                        "protocolMismatch",
                        &format!("daemon 协议版本 {PROTOCOL_VERSION}，客户端 {protocol}"),
                    ),
                )
                .write_to(&mut writer);
                return;
            }
        }
        let Some((id, rx)) = self.register_with_welcome(&hello, client_pid, disconnect) else {
            eprintln!("[runner-qt daemon] client limit reached, refusing");
            let _ = Frame::json(
                FRAME_EVENT,
                &error_event(
                    &self.config.host,
                    "hello",
                    "tooManyClients",
                    "daemon 客户端数已达上限",
                ),
            )
            .write_to(&mut writer);
            return;
        };

        // Writer thread: the only writer to this pipe
        // from here on. A write failure removes the
        // client, whose disconnect hook unblocks the
        // reader below.
        let writer_handle = {
            let runtime = self.clone();
            std::thread::spawn(move || {
                while let Ok(bytes) = rx.recv() {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                }
                runtime.remove_client(id);
            })
        };

        // EOF / broken pipe / bad length ends the loop.
        while let Ok(frame) = Frame::read(&mut reader) {
            match frame.kind {
                FRAME_CMD => match frame.decode_json() {
                    Some(cmd) if cmd.is_object() => {
                        // A shutdown reply is already queued
                        // by handle_command; keep reading
                        // until shutdown disconnects us or
                        // the client hangs up, so the reply
                        // is not cut off by our own cleanup.
                        self.handle_command(Some(id), &cmd);
                    }
                    _ => self.send_error(Some(id), "command", "badCommand", "CMD 必须是 JSON 对象"),
                },
                FRAME_INPUT => {
                    if let Ok((session, data)) = parse_input_payload(&frame.payload) {
                        self.handle_input(&session, data);
                    }
                }
                FRAME_HELLO => self.send_error(
                    Some(id),
                    "hello",
                    "protocolMismatch",
                    "HELLO 只能作为第一帧",
                ),
                other => self.send_error(
                    Some(id),
                    "command",
                    "unknownFrame",
                    &format!("未知帧类型：{other}"),
                ),
            }
        }
        // Reader ended: detach sessions, disconnect the
        // pipe (unblocks a writer stuck on a client that
        // stopped reading), then reap the writer thread.
        self.remove_client(id);
        let _ = writer_handle.join();
    }

    fn handle_pipe_client(self: &Arc<Self>, stream: PipeStream) {
        let client_pid = stream.client_pid();
        let (Ok(writer), Ok(disconnect_stream)) = (stream.try_clone(), stream.try_clone()) else {
            stream.disconnect();
            return;
        };
        let hook: DisconnectHook = Arc::new(move || disconnect_stream.disconnect());
        self.handle_client(stream, writer, client_pid, Some(hook));
    }
}

/// Run the daemon accept loop on the calling thread
/// until shutdown. On return every session tree has been
/// killed and every client disconnected.
///
/// A bind/accept failure before the first client (pipe
/// name already owned = another daemon, or the DACL
/// could not be built) returns `Err` immediately; later
/// accept failures are retried a bounded number of times
/// before giving up.
#[cfg(windows)]
pub fn serve(runtime: &Arc<Runtime>) -> io::Result<()> {
    let mut server = PipeServer::new(runtime.config.pipe_name.clone());
    let mut accepted_any = false;
    let mut consecutive_errors = 0u32;
    let result = loop {
        match server.accept(&runtime.stop) {
            Ok(Some(stream)) => {
                accepted_any = true;
                consecutive_errors = 0;
                let runtime = runtime.clone();
                std::thread::spawn(move || runtime.handle_pipe_client(stream));
            }
            Ok(None) => break Ok(()), // stop flag set
            Err(e) => {
                if runtime.stop.load(Ordering::Relaxed) {
                    break Ok(());
                }
                if !accepted_any {
                    break Err(e);
                }
                consecutive_errors += 1;
                eprintln!(
                    "[runner-qt daemon] accept failed \
                     ({consecutive_errors}/{MAX_ACCEPT_ERRORS}): {e}"
                );
                if consecutive_errors >= MAX_ACCEPT_ERRORS {
                    break Err(e);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    runtime.shutdown();
    result
}

/// Non-Windows stub (plan §3.2): the own daemon is
/// ConPTY + named pipes; there is no Unix PTY path.
#[cfg(not(windows))]
pub fn serve(_runtime: &Arc<Runtime>) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "自有 daemon 仅支持 Windows",
    ))
}

/// Build a runtime from `config` and serve until
/// shutdown. This is the `--daemon` process body.
pub fn run_daemon_with(config: DaemonConfig) -> io::Result<()> {
    let runtime = Runtime::new(config)?;
    crate::own_host::maybe_start(runtime.clone(), runtime.stop_flag());
    // Tray icon lives in the daemon (boss 2027-01-02):
    // status / 打开主界面 / 停止 daemon, surviving GUI
    // close. Removed when serve returns (shutdown or
    // bind failure), so a stopped daemon leaves no icon.
    let tray = crate::tray::spawn(runtime.clone());
    let result = serve(&runtime);
    tray.stop();
    result
}

/// [`run_daemon_with`] with the default configuration.
pub fn run_daemon() -> io::Result<()> {
    run_daemon_with(DaemonConfig::default())
}

// ---- client side (probe / --daemon-stop) ----

fn client_hello(client: &str) -> Frame {
    Frame::json(
        FRAME_HELLO,
        &json!({"client": client,
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": PROTOCOL_VERSION}),
    )
}

fn expect_welcome(stream: &mut PipeStream) -> io::Result<Value> {
    let frame = Frame::read(stream)?;
    if frame.kind != FRAME_WELCOME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "daemon 未回 WELCOME",
        ));
    }
    frame
        .decode_json()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "WELCOME 不是合法 JSON"))
}

/// Connect, HELLO, and return the daemon's WELCOME
/// (version/pid/exe/host/versionMismatch), then hang up.
/// For settings-page status and connect-or-spawn checks;
/// the daemon treats the disconnect as a normal client
/// exit and sessions are unaffected.
pub fn hello_probe(pipe_name: &str, timeout: Duration) -> io::Result<Value> {
    let mut stream = connect_pipe(pipe_name, timeout)?;
    client_hello("probe").write_to(&mut stream)?;
    let welcome = expect_welcome(&mut stream)?;
    // Returning drops the stream: client-side hangup
    // (disconnect() is the server-side operation).
    Ok(welcome)
}

/// Connect and ask the daemon to shut down (the
/// `--daemon-stop` path): HELLO, then CMD `shutdown`,
/// waiting for its `result` before returning the
/// WELCOME. Sessions are killed by the daemon as it
/// exits -- callers confirm with the user first when
/// sessions may be live. Note the pipe has no read
/// timeout in the platform layer, so a wedged daemon
/// blocks this call after connecting.
pub fn request_shutdown(pipe_name: &str, timeout: Duration) -> io::Result<Value> {
    let mut stream = connect_pipe(pipe_name, timeout)?;
    client_hello("daemon-stop").write_to(&mut stream)?;
    let welcome = expect_welcome(&mut stream)?;
    Frame::json(FRAME_CMD, &json!({"cmd": "shutdown", "host": "local"})).write_to(&mut stream)?;
    loop {
        // The initial overview (and any broadcast racing
        // the shutdown) precedes the result; skip to it.
        let frame = Frame::read(&mut stream)?;
        if frame.kind == FRAME_EVENT {
            if let Some(event) = frame.decode_json() {
                if event["event"] == "result" && event["tag"] == "shutdown" {
                    break;
                }
            }
        }
    }
    Ok(welcome)
}

// ---- C ABI (exported once lib.rs declares the module) ----

/// `--daemon` entry point: serve with the default
/// configuration until shutdown. Returns 0 on a clean
/// shutdown, 1 when the daemon could not start (pipe
/// already owned by another daemon, unsupported
/// platform, ...) or the accept loop failed.
#[no_mangle]
pub extern "C" fn rq_daemon_main() -> i32 {
    match run_daemon() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[runner-qt daemon] {e}");
            1
        }
    }
}

/// `--daemon-stop` entry point: ask the running daemon
/// (default pipe) to shut down. Returns 0 when it
/// acknowledged, 1 when no daemon answered.
#[no_mangle]
pub extern "C" fn rq_daemon_stop() -> i32 {
    match request_shutdown(&default_pipe_name(), Duration::from_secs(2)) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("[runner-qt daemon] stop failed: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Condvar;

    fn test_runtime() -> Arc<Runtime> {
        // Persistence off: unit tests must not read or
        // rewrite the developer's real sessions.json.
        Runtime::new(
            DaemonConfig::default()
                .with_pipe_name(r"\\.\pipe\syrr.RunnerQt.daemon.test")
                .with_sessions_file(None),
        )
        .unwrap()
    }

    fn sessions_test_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "runner-qt-sessions-test-{}-{tag}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn runtime_with_sessions(path: &Path) -> Arc<Runtime> {
        Runtime::new(
            DaemonConfig::default()
                .with_pipe_name(r"\\.\pipe\syrr.RunnerQt.daemon.test")
                .with_sessions_file(Some(path.to_path_buf())),
        )
        .unwrap()
    }

    fn read_sessions_file(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn drain(rx: &Receiver<Arc<Vec<u8>>>) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            let mut cursor = io::Cursor::new(bytes.as_slice());
            let frame = Frame::read(&mut cursor).unwrap();
            assert_eq!(frame.kind, FRAME_EVENT);
            events.push(frame.decode_json().unwrap());
        }
        events
    }

    fn event_names(events: &[Value]) -> Vec<&str> {
        events
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn hello_parsing_and_welcome() {
        assert_eq!(parse_hello(b"").unwrap(), Hello::default());
        let hello =
            parse_hello(br#"{"client":"runner-qt","version":"0.23.59","protocol":1}"#).unwrap();
        assert_eq!(hello.client, "runner-qt");
        assert_eq!(hello.protocol, Some(1));
        assert!(parse_hello(b"not json").is_err());
        assert!(parse_hello(b"[1,2]").is_err());
        // Unknown fields and wrong types degrade to
        // defaults instead of failing the handshake.
        let hello = parse_hello(br#"{"client":7,"extra":true}"#).unwrap();
        assert_eq!(hello, Hello::default());

        let config = DaemonConfig::default();
        let welcome = welcome_value(&config, &hello, Some(42));
        assert_eq!(welcome["protocol"], PROTOCOL_VERSION);
        assert_eq!(welcome["host"], "local");
        assert_eq!(welcome["clientPid"], 42);
        assert_eq!(welcome["versionMismatch"], false);
        let old = Hello {
            version: "0.0.1".into(),
            ..Hello::default()
        };
        assert_eq!(welcome_value(&config, &old, None)["versionMismatch"], true);
    }

    #[test]
    fn event_routing_classification() {
        for name in ["snapshot", "result", "error"] {
            assert_eq!(route_for(&json!({"event": name}), true), Route::Origin);
            assert_eq!(route_for(&json!({"event": name}), false), Route::Broadcast);
        }
        for name in ["overview", "status", "closed", "resized"] {
            assert_eq!(route_for(&json!({"event": name}), true), Route::Broadcast);
        }
        assert_eq!(
            route_for(&json!({"event": "output", "session": "s"}), false),
            Route::Attached
        );
        assert!(is_shutdown_cmd(&json!({"cmd": "shutdown"})));
        assert!(!is_shutdown_cmd(&json!({"cmd": "stopSession"})));
    }

    #[test]
    fn invalid_preset_and_host_rejected() {
        let mut config = DaemonConfig::default();
        config.presets.push(Preset::custom_terminal("", "cmd", ""));
        assert!(Runtime::new(config).is_err());
        let config = DaemonConfig {
            host: " ".into(),
            ..DaemonConfig::default()
        };
        assert!(Runtime::new(config).is_err());
    }

    #[test]
    fn ping_result_goes_to_origin_only() {
        let runtime = test_runtime();
        let (a, rx_a) = runtime.register_client("a", None).unwrap();
        let (_b, rx_b) = runtime.register_client("b", None).unwrap();
        assert!(!runtime.handle_command(Some(a), &json!({"cmd": "ping"})));
        let events = drain(&rx_a);
        assert_eq!(event_names(&events), ["result"]);
        assert_eq!(events[0]["tag"], "ping");
        assert!(drain(&rx_b).is_empty());
        // Overview broadcasts to everyone.
        runtime.handle_command(Some(a), &json!({"cmd": "refreshNodes", "host": "local"}));
        assert_eq!(event_names(&drain(&rx_a)), ["overview"]);
        assert_eq!(event_names(&drain(&rx_b)), ["overview"]);
    }

    #[test]
    fn spawn_failure_errors_with_spawn_tag_after_result() {
        let runtime = test_runtime();
        let (a, rx_a) = runtime.register_client("a", None).unwrap();
        let (_b, rx_b) = runtime.register_client("b", None).unwrap();
        // Nonexistent program: spawn fails on every
        // platform (resolve error on Windows, unsupported
        // stub elsewhere).
        runtime.handle_command(
            Some(a),
            &json!({"cmd": "createShell", "host": "local",
                    "program": "runner-qt-nonexistent-xyz-123",
                    "cols": 80, "rows": 24}),
        );
        let events = drain(&rx_a);
        assert_eq!(
            event_names(&events),
            ["result", "overview", "error", "overview"]
        );
        assert_eq!(events[0]["tag"], "startShell");
        assert_eq!(events[2]["tag"], "startShell");
        // The other client only sees the state changes.
        assert_eq!(event_names(&drain(&rx_b)), ["overview", "overview"]);
        assert_eq!(runtime.session_count(), 1);
    }

    #[test]
    fn attach_detaches_on_client_disconnect() {
        let runtime = test_runtime();
        let (a, rx_a) = runtime.register_client("a", None).unwrap();
        let (_b, rx_b) = runtime.register_client("b", None).unwrap();
        runtime.handle_command(
            Some(a),
            &json!({"cmd": "createShell", "host": "local",
                    "program": "runner-qt-nonexistent-xyz-123",
                    "cols": 80, "rows": 24}),
        );
        let created = drain(&rx_a);
        let session = created[0]["result"]["session"]
            .as_str()
            .unwrap()
            .to_string();
        drain(&rx_b);

        // A client that never attached cannot detach or
        // mark viewed (both silently dropped).
        runtime.handle_command(
            Some(_b),
            &json!({"cmd": "closeSession", "host": "local",
                    "session": session}),
        );
        runtime.handle_command(
            Some(a),
            &json!({"cmd": "openSession", "host": "local",
                    "session": session, "cols": 100, "rows": 30}),
        );
        let events = drain(&rx_a);
        assert_eq!(event_names(&events), ["snapshot"]);
        assert!(drain(&rx_b).is_empty(), "snapshot is origin-only");

        // Output goes to attached clients only...
        {
            let mut inner = runtime.inner.lock().unwrap();
            let outcome = inner.registry.push_output(&session, b"hello");
            drop(inner);
            runtime.route_outcome(None, outcome.events);
        }
        assert_eq!(event_names(&drain(&rx_a)), ["output"]);
        assert!(drain(&rx_b).is_empty(), "b never attached");

        // ...and stops once the attaching client is gone
        // (its disconnect detached the session).
        runtime.remove_client(a);
        {
            let mut inner = runtime.inner.lock().unwrap();
            let outcome = inner.registry.push_output(&session, b"again");
            drop(inner);
            runtime.route_outcome(None, outcome.events);
        }
        assert!(drain(&rx_b).is_empty());
    }

    #[test]
    fn input_to_unknown_session_is_dropped() {
        let runtime = test_runtime();
        runtime.handle_input("own-404", b"ls\r".to_vec());
        runtime.handle_command(
            None,
            &json!({"cmd": "input", "host": "local",
                    "session": "own-404", "data": "bHM="}),
        );
    }

    #[test]
    fn shutdown_cmd_sets_stop_and_replies() {
        let runtime = test_runtime();
        let (a, rx_a) = runtime.register_client("a", None).unwrap();
        assert!(runtime.handle_command(Some(a), &json!({"cmd": "shutdown", "host": "local"})));
        assert!(runtime.stop_flag().load(Ordering::Relaxed));
        assert!(runtime.is_shutting_down());
        let events = drain(&rx_a);
        assert_eq!(event_names(&events), ["result"]);
        assert_eq!(events[0]["tag"], "shutdown");
        // Further commands are refused, ping still answers.
        runtime.handle_command(Some(a), &json!({"cmd": "createShell", "host": "local"}));
        let events = drain(&rx_a);
        assert_eq!(event_names(&events), ["error"]);
        assert_eq!(events[0]["code"], "shuttingDown");
        runtime.shutdown();
        assert_eq!(runtime.client_count(), 0);
    }

    #[test]
    fn sessions_file_path_resolution() {
        // Env override wins verbatim; empty means unset.
        assert_eq!(
            resolve_sessions_file(
                Some("/tmp/x/s.json".into()),
                Some("/tmp/id".into()),
                Some("/tmp/app".into())
            ),
            PathBuf::from("/tmp/x/s.json")
        );
        assert_eq!(
            resolve_sessions_file(Some("  ".into()), Some("/tmp/id".into()), None),
            PathBuf::from("/tmp/id").join("sessions.json")
        );
        // No override/identity dir: RunnerQt dir under
        // APPDATA (Windows) or temp (elsewhere).
        let fallback = resolve_sessions_file(None, None, Some("/tmp/app".into()));
        assert!(fallback.ends_with("sessions.json"));
        assert!(fallback
            .parent()
            .unwrap()
            .ends_with("RunnerQt"));
    }

    #[test]
    fn sessions_persist_and_restore_across_runtimes() {
        let dir = sessions_test_dir("round-trip");
        // Parent dir does not exist yet: first save creates it.
        let path = dir.join("nested").join("sessions.json");
        let session_id;
        {
            let runtime = runtime_with_sessions(&path);
            assert_eq!(runtime.session_count(), 0);
            assert!(!path.exists(), "load must not create the file");
            let (a, rx_a) = runtime.register_client("a", None).unwrap();
            runtime.handle_command(
                Some(a),
                &json!({"cmd": "createShell", "host": "local",
                        "program": "cmd", "args": "/k init.bat",
                        "label": "init",
                        "cwd": dir.to_string_lossy(),
                        "env": {"FOO": "bar"},
                        "cols": 120, "rows": 40}),
            );
            let events = drain(&rx_a);
            session_id = events[0]["result"]["session"]
                .as_str()
                .unwrap()
                .to_string();
            // Create already persisted (spawn outcome --
            // success on Windows, failure elsewhere -- does
            // not matter: the row is durable either way).
            let file = read_sessions_file(&path);
            assert_eq!(file["format"], SESSIONS_FORMAT);
            assert_eq!(file["version"], SESSIONS_VERSION);
            let row = &file["sessions"][0];
            assert_eq!(row["id"], session_id);
            assert_eq!(row["title"], "init");
            assert_eq!(row["kind"], "shell");
            assert_eq!(row["runtime"], "shell");
            assert_eq!(row["launch"]["program"], "cmd");
            assert_eq!(row["launch"]["args_tail"], "/k init.bat");
            assert_eq!(row["launch"]["env"]["FOO"], "bar");
            assert_eq!(row["archived"], false);
            assert_eq!((row["cols"].as_u64(), row["rows"].as_u64()), (Some(120), Some(40)));

            runtime.handle_command(
                Some(a),
                &json!({"cmd": "renameSession", "host": "local",
                        "session": session_id, "name": "init2"}),
            );
            runtime.handle_command(
                Some(a),
                &json!({"cmd": "archiveSession", "host": "local",
                        "session": session_id}),
            );
            drain(&rx_a);
            let row = &read_sessions_file(&path)["sessions"][0];
            assert_eq!(row["title"], "init2");
            assert_eq!(row["archived"], true);
            runtime.shutdown();
        }
        // "Daemon restart": a fresh runtime lists the
        // session again, archived and stopped.
        {
            let runtime = runtime_with_sessions(&path);
            assert_eq!(runtime.session_count(), 1);
            let overview = runtime.overview_value();
            assert_eq!(overview["archived"][0]["session"], session_id);
            assert_eq!(overview["archived"][0]["title"], "init2");
            {
                let inner = runtime.inner.lock().unwrap();
                let session = inner.registry.session(&session_id).unwrap();
                assert_eq!(
                    session.lifecycle(),
                    crate::daemon::Lifecycle::Stopped
                );
                assert_eq!(
                    session.launch().windows_command_line(),
                    "cmd /k init.bat"
                );
            }
            let (a, rx_a) = runtime.register_client("a", None).unwrap();
            runtime.handle_command(
                Some(a),
                &json!({"cmd": "unarchiveSession", "host": "local",
                        "session": session_id}),
            );
            assert_eq!(
                read_sessions_file(&path)["sessions"][0]["archived"],
                false
            );
            let overview = runtime.overview_value();
            assert_eq!(
                overview["sessions"][&session_id]["status"],
                "stopped"
            );
            assert_eq!(
                overview["sessions"][&session_id]["resumable"],
                true
            );
            // Resume re-runs the launch spec (spawns on
            // Windows, spawn-fails elsewhere), stop, then
            // deleteChat removes the shell row for good.
            runtime.handle_command(
                Some(a),
                &json!({"cmd": "resumeSession", "host": "local",
                        "session": session_id, "cols": 120, "rows": 40}),
            );
            runtime.handle_command(
                Some(a),
                &json!({"cmd": "stopSession", "host": "local",
                        "session": session_id}),
            );
            runtime.handle_command(
                Some(a),
                &json!({"cmd": "deleteChat", "host": "local",
                        "session": session_id, "kind": "shell"}),
            );
            drain(&rx_a);
            assert_eq!(runtime.session_count(), 0);
            assert_eq!(read_sessions_file(&path)["sessions"], json!([]));
            runtime.shutdown();
        }
        // No temp files left behind by atomic saves.
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_sessions_file_quarantined_not_overwritten() {
        let dir = sessions_test_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        std::fs::write(&path, b"{not json").unwrap();
        let runtime = runtime_with_sessions(&path);
        // Startup survives, list empty, original moved aside
        // byte-for-byte instead of being overwritten.
        assert_eq!(runtime.session_count(), 0);
        assert!(!path.exists());
        let quarantined: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains(".corrupt-")
            })
            .collect();
        assert_eq!(quarantined.len(), 1);
        assert_eq!(std::fs::read(&quarantined[0]).unwrap(), b"{not json");
        // First successful mutation writes a fresh valid file.
        runtime.handle_command(
            None,
            &json!({"cmd": "createShell", "host": "local",
                    "program": "runner-qt-nonexistent-xyz-123"}),
        );
        let file = read_sessions_file(&path);
        assert_eq!(file["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(std::fs::read(&quarantined[0]).unwrap(), b"{not json");
        runtime.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handwritten_sessions_file_restores_archived_unread_stopped() {
        let dir = sessions_test_dir("handwritten");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        std::fs::write(
            &path,
            serde_json::to_string(&json!({
                "format": SESSIONS_FORMAT, "version": 1,
                "sessions": [
                    {"id": "own-3", "title": "init", "kind": "shell",
                     "runtime": "shell", "preset_name": "cmd",
                     "launch": {"program": "cmd", "args": [],
                                "args_tail": "/k init.bat",
                                "cwd": "D:\\Code", "env": {}},
                     "archived": true, "unread": true,
                     "unread_since": 1234, "cols": 100, "rows": 30},
                    {"id": "own-4", "title": "pi", "kind": "chat",
                     "runtime": "pi", "preset_name": "pi",
                     "launch": {"program": "pi"},
                     "archived": false, "unread": true,
                     "unread_since": 5678, "cols": 80, "rows": 24},
                    // Invalid row is skipped, not fatal.
                    {"id": "", "title": "bad", "kind": "shell",
                     "runtime": "shell", "preset_name": "cmd",
                     "launch": {"program": "cmd"}},
                ],
            }))
            .unwrap(),
        )
        .unwrap();
        let runtime = runtime_with_sessions(&path);
        assert_eq!(runtime.session_count(), 2);
        // Restored stopped/archived rows are not running:
        // the tray must not report them as live sessions.
        assert_eq!(runtime.running_session_count(), 0);
        let overview = runtime.overview_value();
        assert_eq!(overview["archived"][0]["session"], "own-3");
        let row = &overview["sessions"]["own-4"];
        assert_eq!(row["status"], "stopped");
        assert_eq!(row["resumable"], true);
        assert_eq!(row["unread"], true);
        assert_eq!(row["unreadSince"], 5678);
        // Loading alone does not rewrite the file.
        assert_eq!(
            read_sessions_file(&path)["sessions"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        runtime.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn serve_is_unsupported_off_windows() {
        let runtime = test_runtime();
        let err = serve(&runtime).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    // In-memory duplex byte stream for the end-to-end
    // client-handling test (no UnixStream: tests must
    // also run on Windows CI).
    #[derive(Clone)]
    struct Duplex {
        inbox: Arc<(Mutex<VecDeque<u8>>, Condvar)>,
        peer: Arc<(Mutex<VecDeque<u8>>, Condvar)>,
        closed: Arc<AtomicBool>,
    }

    fn duplex_pair() -> (Duplex, Duplex) {
        let a = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let b = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let closed = Arc::new(AtomicBool::new(false));
        (
            Duplex {
                inbox: a.clone(),
                peer: b.clone(),
                closed: closed.clone(),
            },
            Duplex {
                inbox: b,
                peer: a,
                closed,
            },
        )
    }

    impl Read for Duplex {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let (lock, ready) = &*self.inbox;
            let mut queue = lock.lock().unwrap();
            loop {
                if !queue.is_empty() {
                    let n = buffer.len().min(queue.len());
                    for slot in &mut buffer[..n] {
                        *slot = queue.pop_front().unwrap();
                    }
                    return Ok(n);
                }
                if self.closed.load(Ordering::Relaxed) {
                    return Ok(0);
                }
                queue = ready.wait(queue).unwrap();
            }
        }
    }

    impl Write for Duplex {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            let (lock, ready) = &*self.peer;
            lock.lock().unwrap().extend(buffer.iter().copied());
            ready.notify_all();
            Ok(buffer.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn client_handshake_ping_and_shutdown_over_stream() {
        let runtime = test_runtime();
        let (mut client, server) = duplex_pair();
        let server_writer = server.clone();
        let closed = server.closed.clone();
        let hook: DisconnectHook = Arc::new(move || {
            closed.store(true, Ordering::Relaxed);
            // Wake any blocked reader.
            server_writer.inbox.1.notify_all();
            server_writer.peer.1.notify_all();
        });
        let thread = {
            let runtime = runtime.clone();
            std::thread::spawn(move || {
                runtime.handle_client(server.clone(), server, Some(7), Some(hook))
            })
        };

        // First frame must be HELLO; then WELCOME and the
        // initial overview arrive in that order.
        client_hello("test").write_to(&mut client).unwrap();
        let welcome = Frame::read(&mut client).unwrap();
        assert_eq!(welcome.kind, FRAME_WELCOME);
        let welcome = welcome.decode_json().unwrap();
        assert_eq!(welcome["protocol"], PROTOCOL_VERSION);
        assert_eq!(welcome["clientPid"], 7);
        let overview = Frame::read(&mut client).unwrap();
        assert_eq!(overview.kind, FRAME_EVENT);
        assert_eq!(overview.decode_json().unwrap()["event"], "overview");

        Frame::json(FRAME_CMD, &json!({"cmd": "ping"}))
            .write_to(&mut client)
            .unwrap();
        let pong = Frame::read(&mut client).unwrap();
        let pong = pong.decode_json().unwrap();
        assert_eq!(pong["event"], "result");
        assert_eq!(pong["tag"], "ping");

        // Malformed CMD errors but keeps the connection.
        Frame {
            kind: FRAME_CMD,
            payload: b"[1]".to_vec(),
        }
        .write_to(&mut client)
        .unwrap();
        let err = Frame::read(&mut client).unwrap().decode_json().unwrap();
        assert_eq!(err["code"], "badCommand");

        Frame::json(FRAME_CMD, &json!({"cmd": "shutdown", "host": "local"}))
            .write_to(&mut client)
            .unwrap();
        let result = Frame::read(&mut client).unwrap().decode_json().unwrap();
        assert_eq!(result["tag"], "shutdown");
        // By design the result is queued before the stop
        // flag is set (handle_command), so poll briefly
        // instead of asserting the flag is already up.
        let deadline = std::time::Instant::now()
            + Duration::from_secs(2);
        while !runtime.stop_flag().load(Ordering::Relaxed) {
            assert!(std::time::Instant::now() < deadline,
                    "stop flag never set after shutdown result");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Client hangs up; the handler thread ends and
        // the client is unregistered.
        client.closed.store(true, Ordering::Relaxed);
        client.inbox.1.notify_all();
        client.peer.1.notify_all();
        thread.join().unwrap();
        assert_eq!(runtime.client_count(), 0);
    }

    #[derive(Default)]
    struct FakeRemote {
        commands: Mutex<Vec<Value>>,
        inputs: Mutex<Vec<(String, String, Vec<u8>)>>,
        refreshes: Mutex<Vec<bool>>,
    }

    impl RemoteBackend for FakeRemote {
        fn handle_command(&self, cmd: &Value) -> Result<(), String> {
            if cmd["cmd"].as_str() == Some("bogus") {
                return Err("未知命令：bogus".into());
            }
            self.commands.lock().unwrap().push(cmd.clone());
            Ok(())
        }
        fn handle_input(&self, host: &str, session: &str, data: Vec<u8>) {
            self.inputs
                .lock()
                .unwrap()
                .push((host.into(), session.into(), data));
        }
        fn refresh_directory(&self, force: bool) {
            self.refreshes.lock().unwrap().push(force);
        }
    }

    const REMOTE_HOST: &str = "300c 9c96 03b9 2a4b 39ed";

    #[test]
    fn remote_host_commands_dispatch_to_backend() {
        let runtime = test_runtime();
        let (gui, rx_gui) = runtime.register_client("gui", None).unwrap();
        let fake = Arc::new(FakeRemote::default());
        runtime.install_remote_client(Some(fake.clone()));

        // Remote host: backend, not the local registry.
        runtime.handle_command(
            Some(gui),
            &json!({"cmd": "createChat", "host": REMOTE_HOST,
                    "cols": 100, "rows": 30}),
        );
        assert_eq!(fake.commands.lock().unwrap().len(), 1);
        assert!(drain(&rx_gui).is_empty());
        // Local host stays local (overview via refreshNodes).
        runtime.handle_command(
            Some(gui),
            &json!({"cmd": "refreshNodes", "host": ""}),
        );
        assert_eq!(event_names(&drain(&rx_gui)), ["overview"]);
        // refreshNodes also refreshes the remote directory.
        assert_eq!(*fake.refreshes.lock().unwrap(), [true]);
        // Backend refusal surfaces as an error for that host.
        runtime.handle_command(
            Some(gui),
            &json!({"cmd": "bogus", "host": REMOTE_HOST}),
        );
        let events = drain(&rx_gui);
        assert_eq!(event_names(&events), ["error"]);
        assert_eq!(events[0]["host"], REMOTE_HOST);
        assert_eq!(events[0]["code"], "remoteCommand");
        // Encoded remote input reaches the backend; plain
        // input stays local (dropped: no such session).
        runtime.handle_input(
            &format!("{REMOTE_HOST}\u{1f}s1"),
            b"ls\r".to_vec(),
        );
        runtime.handle_input("s1", b"ls\r".to_vec());
        assert_eq!(
            *fake.inputs.lock().unwrap(),
            [(REMOTE_HOST.to_string(), "s1".to_string(), b"ls\r".to_vec())]
        );
    }

    #[test]
    fn remote_command_without_backend_errors() {
        let runtime = test_runtime();
        let (gui, rx_gui) = runtime.register_client("gui", None).unwrap();
        runtime.handle_command(
            Some(gui),
            &json!({"cmd": "connect", "host": REMOTE_HOST}),
        );
        let events = drain(&rx_gui);
        assert_eq!(event_names(&events), ["error"]);
        assert_eq!(events[0]["host"], REMOTE_HOST);
        assert_eq!(events[0]["code"], "remoteBackendOff");
    }

    #[test]
    fn set_remote_backend_drives_controller() {
        let runtime = test_runtime();
        let (gui, rx_gui) = runtime.register_client("gui", None).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        {
            let calls = calls.clone();
            let runtime2 = runtime.clone();
            runtime.install_remote_controller(Arc::new(move |own| {
                calls.lock().unwrap().push(own);
                if own {
                    runtime2.install_remote_client(Some(
                        Arc::new(FakeRemote::default()),
                    ));
                } else {
                    runtime2.install_remote_client(None);
                }
                Ok(())
            }));
        }
        runtime.handle_command(
            Some(gui),
            &json!({"cmd": "setRemoteBackend", "backend": "own"}),
        );
        let events = drain(&rx_gui);
        assert_eq!(event_names(&events), ["result"]);
        assert_eq!(events[0]["tag"], "setRemoteBackend");
        assert_eq!(events[0]["result"]["backend"], "own");
        assert!(runtime.remote_client().is_some());
        runtime.handle_command(
            Some(gui),
            &json!({"cmd": "setRemoteBackend", "backend": "official"}),
        );
        assert_eq!(event_names(&drain(&rx_gui)), ["result"]);
        assert!(runtime.remote_client().is_none());
        assert_eq!(*calls.lock().unwrap(), [true, false]);
        // Bad backend value: error, controller untouched.
        runtime.handle_command(
            Some(gui),
            &json!({"cmd": "setRemoteBackend", "backend": "bogus"}),
        );
        let events = drain(&rx_gui);
        assert_eq!(events[0]["code"], "badBackend");
        assert_eq!(*calls.lock().unwrap(), [true, false]);
    }

    #[test]
    fn external_clients_never_see_remote() {
        let runtime = test_runtime();
        let (gui, rx_gui) = runtime.register_client("gui", None).unwrap();
        let (peer, rx_peer) =
            runtime.register_external_client("companion-x").unwrap();
        let fake = Arc::new(FakeRemote::default());
        runtime.install_remote_client(Some(fake.clone()));

        // Broadcast events go to pipe clients only.
        runtime.broadcast_event(
            json!({"event": "nodes", "hosts": [], "selfId": ""}),
        );
        assert_eq!(event_names(&drain(&rx_gui)), ["nodes"]);
        assert!(drain(&rx_peer).is_empty());
        // A paired peer cannot drive remote hosts, switch
        // the backend, or shut the daemon down.
        for cmd in [
            json!({"cmd": "connect", "host": REMOTE_HOST}),
            json!({"cmd": "setRemoteBackend", "backend": "own"}),
            json!({"cmd": "shutdown", "host": "local"}),
        ] {
            assert!(!runtime.handle_command(Some(peer), &cmd));
            let events = drain(&rx_peer);
            assert_eq!(event_names(&events), ["error"], "{cmd}");
            assert_eq!(events[0]["code"], "forbidden", "{cmd}");
        }
        assert!(fake.commands.lock().unwrap().is_empty());
        assert!(!runtime.is_shutting_down());
        // Peer refreshNodes is local overview only: no
        // remote directory refresh.
        runtime.handle_command(
            Some(peer),
            &json!({"cmd": "refreshNodes", "host": "local"}),
        );
        assert_eq!(event_names(&drain(&rx_peer)), ["overview"]);
        assert!(fake.refreshes.lock().unwrap().is_empty());
        let _ = gui;
    }

    #[test]
    fn enrollment_commands_dispatch_and_external_forbidden() {
        let runtime = test_runtime();
        let (gui, rx_gui) = runtime.register_client("gui", None).unwrap();
        let (peer, rx_peer) =
            runtime.register_external_client("companion-x").unwrap();
        // No controller installed: synchronous error, host
        // "" so the GUI enrollment gate lets it through.
        runtime.handle_command(
            Some(gui),
            &json!({"cmd": "enrollmentStatus", "host": ""}),
        );
        let events = drain(&rx_gui);
        assert_eq!(event_names(&events), ["error"]);
        assert_eq!(events[0]["host"], "");
        assert_eq!(events[0]["code"], "enrollment");
        // With a controller: GUI commands reach it verbatim
        // (it broadcasts `enrollment` events itself).
        let calls = Arc::new(Mutex::new(Vec::new()));
        {
            let calls = calls.clone();
            runtime.install_enrollment_controller(Arc::new(
                move |cmd: &Value| {
                    calls.lock().unwrap().push(
                        cmd["cmd"].as_str().unwrap_or("").to_string());
                    Ok(())
                },
            ));
        }
        for name in ["enrollmentStatus", "enrollmentStart",
                     "enrollmentCancel", "enrollmentConfirm",
                     "enrollmentPause", "enrollmentSignOut",
                     "pairingLinkOpen", "pairingLinkClose",
                     "pairingLinkStatus", "pairingPinStatus",
                     "pairingPinSet", "pairingPinUnlock"] {
            assert!(is_local_admin_cmd(name));
            runtime.handle_command(
                Some(gui), &json!({"cmd": name, "host": ""}));
        }
        assert_eq!(calls.lock().unwrap().len(), 12);
        assert!(drain(&rx_gui).is_empty());
        // A paired peer can never enroll/sign out this
        // machine, even with a controller installed.
        runtime.handle_command(
            Some(peer),
            &json!({"cmd": "enrollmentSignOut", "host": ""}),
        );
        runtime.handle_command(
            Some(peer),
            &json!({"cmd": "pairingLinkOpen", "host": ""}),
        );
        // Nor set/unlock the host pairing PIN.
        runtime.handle_command(
            Some(peer),
            &json!({"cmd": "pairingPinSet", "host": "",
                    "pin": "135790"}),
        );
        let events = drain(&rx_peer);
        assert_eq!(event_names(&events),
                   ["error", "error", "error"]);
        assert_eq!(events[0]["code"], "forbidden");
        assert_eq!(events[1]["code"], "forbidden");
        assert_eq!(events[2]["code"], "forbidden");
        assert_eq!(calls.lock().unwrap().len(), 12);
        assert!(!is_enrollment_cmd("enroll"));
        assert!(!is_enrollment_cmd("createChat"));
    }

    #[test]
    fn client_without_hello_is_refused() {
        let runtime = test_runtime();
        let (mut client, server) = duplex_pair();
        let thread = {
            let runtime = runtime.clone();
            std::thread::spawn(move || runtime.handle_client(server.clone(), server, None, None))
        };
        Frame::json(FRAME_CMD, &json!({"cmd": "ping"}))
            .write_to(&mut client)
            .unwrap();
        let err = Frame::read(&mut client).unwrap().decode_json().unwrap();
        assert_eq!(err["code"], "protocolMismatch");
        thread.join().unwrap();
        assert_eq!(runtime.client_count(), 0);
    }
}
