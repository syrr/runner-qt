//! Protocol core for the Qt Runner client.
//!
//! Delegate-only (boss 2026-12-29): RunnerQt has no hub
//! identity of its own -- no enrollment, presence, credential,
//! pairing keys or per-host companion channels. The 本机 node
//! and every remote node are served by the already-running
//! official local runnerd over its named pipe (see local.rs):
//! local sessions directly, remote nodes through the daemon's
//! own remote_* client under a strict allowlist. Hub account,
//! sign-in (including 401s) and trust management therefore
//! belong to the official Runner, never to this process.
//!
//! Own-daemon backend (boss 2027-01-01, P3): the 本机 backend
//! setting (state::Backend, default official = the above,
//! unchanged) can switch host "local" to runner-qt's own
//! `--daemon` (own_client.rs, connect-or-spawn). Remote
//! nodes still delegate through the official pipe until the
//! companion host/client driver lands; switching backend
//! never stops either daemon or its sessions.
//!
//! Own enrollment (P1): the own daemon can register its
//! own identity with the hub (device-code flow,
//! own_host.rs) when the user explicitly starts it in
//! Settings -> 账户. The GUI process still holds no
//! credential: `enrollment*` commands route to the own
//! daemon (connect-or-spawn, independent of both backend
//! settings) and `enrollment` events carry only the user
//! code / verification URL / account metadata. Nothing
//! enrolls automatically; companion host stays default
//! off.
#[allow(dead_code)]
pub mod daemon;
#[allow(dead_code)]
pub mod hub;
#[allow(dead_code)]
pub mod crypto;
#[allow(dead_code)]
pub mod daemon_platform;
#[allow(dead_code)]
pub mod transport;
#[allow(dead_code)]
pub mod daemon_runtime;
#[allow(dead_code)]
pub mod identity_store;
#[allow(dead_code)]
pub mod companion_host;
#[allow(dead_code)]
pub mod companion_client;
#[allow(dead_code)]
pub mod own_host;
pub mod own_remote;
pub mod tray;
mod own_client;
mod local;
pub use local::term;
mod state;

use serde_json::{json, Value};
use std::ffi::{c_char, c_void, CStr};
use std::sync::{Mutex, OnceLock};

/// Adjacent-input coalescer (v0.18.0 input fast path): key/mouse
/// frames already queued back-to-back for the same session merge
/// into one wire message. No timer is involved, so a lone key is
/// never delayed; the caller flushes before any non-input command
/// (ordering vs resize/attach/detach is preserved) and at the end
/// of each drain. The cap keeps a merged remote message well
/// under the records layer's 1 MiB limit once base64-encoded.
pub(crate) struct InputCoalescer {
    pending: Option<(String, Vec<u8>)>,
}
pub(crate) const INPUT_COALESCE_CAP: usize = 256 * 1024;
impl InputCoalescer {
    pub fn new() -> Self { Self { pending: None } }
    /// Queue one input chunk; returns a chunk to send now when the
    /// session changed or the cap would be exceeded.
    pub fn push(&mut self, session: String, data: Vec<u8>)
        -> Option<(String, Vec<u8>)> {
        match &mut self.pending {
            Some((s, buf)) if *s == session
                && buf.len() + data.len() <= INPUT_COALESCE_CAP => {
                buf.extend_from_slice(&data);
                None
            }
            _ => self.pending.replace((session, data)),
        }
    }
    pub fn flush(&mut self) -> Option<(String, Vec<u8>)> {
        self.pending.take()
    }
}


/// Remote ClientMessage for session-mutating commands, sent
/// to the target host by the local runnerd via remote_request.
/// Returns (message, tag).
/// Attach/viewport/detach are transport-level and excluded.
pub(crate) fn remote_message(cmd: &Value) -> Option<(Value, &'static str)> {
    let session = cmd["session"].as_str().unwrap_or("");
    let cols = cmd["cols"].as_u64().unwrap_or(80).clamp(20, 512);
    let rows = cmd["rows"].as_u64().unwrap_or(24).clamp(8, 256);
    let (mut msg, tag) = match cmd["cmd"].as_str().unwrap_or("") {
        "createChat" => {
            // StartChat requires a runtime.
            let mut msg = json!({"type":"startChat","cols":cols,"rows":rows});
            for key in ["project","cwd","runtime","model","effort","speed"] {
                if let Some(v) = cmd[key].as_str() {
                    if !v.is_empty() { msg[key] = json!(v); }
                }
            }
            if msg.get("runtime").is_none() {
                msg["runtime"] = json!("pi");
            }
            (msg, "startChat")
        }
        "createShell" => {
            let mut msg = json!({"type":"startShell","cols":cols,"rows":rows});
            if let Some(p) = cmd["project"].as_str() { msg["project"] = json!(p); }
            if let Some(c) = cmd["cwd"].as_str() { msg["cwd"] = json!(c); }
            (msg, "startShell")
        }
        "deleteChat" => {
            // Archive by session, never by tab: the host's
            // tab target only deletes an empty tab node and
            // rejects a tab that still has sessions ("The
            // host could not complete the request."). Shells
            // close instead of archiving (host rejects
            // archiving terminals), matching the official
            // client. UI passes kind; absent kind = chat.
            if cmd["kind"].as_str() == Some("shell") {
                (json!({"type":"close","session":session}), "archive")
            } else {
                (json!({"type":"archive","target":
                    {"kind":"session","id":session}}), "archive")
            }
        }
        "resumeSession" => (json!({"type":"resume","session":session,
            "cols":cols,"rows":rows}), "resume"),
        "forkSession" => {
            let mut msg = json!({"type":"fork","session":session,
                "title":Value::Null,"cols":cols,"rows":rows});
            if let Some(title) = cmd["title"].as_str().filter(|t| !t.is_empty()) {
                msg["title"] = json!(title);
            }
            (msg, "fork")
        }
        "restartSession" => (json!({"type":"restart",
            "session":session,"cols":cols,"rows":rows}), "restart"),
        "stopSession" => (json!({"type":"stop",
            "session":session}), "stop"),
        "markViewed" => (json!({"type":"markViewed","session":session}), ""),
        _ => return None,
    };
    // Every ActionRequest variant requires `id` (no serde
    // default): without it the local daemon cannot decode
    // the remote_request Call at all and replies
    // PROTOCOL_MISMATCH (boss Ctrl+Shift+X on a remote
    // session, 2026-12-29). 0 is a placeholder -- the daemon
    // rewrites it via set_id before forwarding to the host.
    msg["id"] = json!(0);
    Some((msg, tag))
}


struct Core {
    state: state::State,
    callback: Option<(usize, usize)>, // fn ptr, ctx as usize (Send)
    // Events emitted before rq_init registers the callback
    // (#5: applyTheme/restoreLayout can start the local
    // connection during MainWindow construction, and the
    // welcome/connected events raced ahead of rq_init and
    // were dropped, leaving 本机 stuck at 未运行). Queued
    // in order and flushed by rq_init; bounded, oldest
    // dropped past the cap.
    pending_events: std::collections::VecDeque<Value>,
    local_tx: Option<std::sync::mpsc::Sender<local::LocalCmd>>,
    own_tx: Option<std::sync::mpsc::Sender<own_client::OwnCmd>>,
    /// An enrollment command was sent this GUI session:
    /// the own-daemon pipe stays connected for
    /// `enrollment` events even when both backends are
    /// official. Set only by an explicit enrollment
    /// command (Settings account page), never at startup.
    enrollment_active: bool,
}

static CORE: OnceLock<Mutex<Core>> = OnceLock::new();

fn core() -> &'static Mutex<Core> {
    CORE.get_or_init(|| Mutex::new(Core {
        state: state::State::load(),
        callback: None,
        pending_events: std::collections::VecDeque::new(),
        local_tx: None,
        own_tx: None,
        enrollment_active: false,
    }))
}

pub fn with_state<R>(f: impl FnOnce(&mut state::State) -> R) -> R {
    let mut guard = core().lock().unwrap();
    f(&mut guard.state)
}

/// Enrollment states after which the enrollment gate
/// can close: nothing is in flight, so the own-daemon
/// pipe need not stay up (and a later explicit daemon
/// stop must not be undone by respawn). Enrolled but
/// unactivated+unpaused stays open: the first relay
/// welcome (activated) is still coming. Any later
/// enrollment command reopens the gate.
fn enrollment_gate_terminal(event: &Value) -> bool {
    if event["event"].as_str() != Some("enrollment") {
        return false;
    }
    match event["state"].as_str().unwrap_or("") {
        "idle" | "error" => true,
        "enrolled" => event["activated"].as_bool().unwrap_or(false)
            || event["paused"].as_bool().unwrap_or(false),
        _ => false,
    }
}

pub fn emit(event: Value) {
    let close_enrollment_gate = enrollment_gate_terminal(&event);
    let cb = {
        let mut guard = core().lock().unwrap();
        match guard.callback {
            Some(cb) => Some(cb),
            None => {
                if guard.pending_events.len() >= 512 {
                    guard.pending_events.pop_front();
                }
                guard.pending_events.push_back(event);
                return;
            }
        }
    };
    if let Some((func, ctx)) = cb {
        let text = std::ffi::CString::new(event.to_string()).unwrap();
        let f: extern "C" fn(*const c_char, *mut c_void) =
            unsafe { std::mem::transmute(func) };
        f(text.as_ptr(), ctx as *mut c_void);
    }
    if close_enrollment_gate {
        let was_active = {
            let mut guard = core().lock().unwrap();
            std::mem::replace(&mut guard.enrollment_active, false)
        };
        if was_active {
            sync_backend_gate();
        }
    }
}

fn ensure_local() {
    let (tx, rx, enabled, suppressed, remote_suppressed) = {
        let mut guard = core().lock().unwrap();
        if guard.local_tx.is_some() { return; }
        let (tx, rx) = std::sync::mpsc::channel();
        guard.local_tx = Some(tx.clone());
        (tx, rx, guard.state.local_enabled,
         guard.state.backend == state::Backend::Own,
         guard.state.remote_backend == state::Backend::Own)
    };
    // The sender clone lets the pipe reader thread post frames
    // into the same channel as UI commands (one blocking wait,
    // no 250 ms command-drain poll on the input path). The pipe
    // always runs: delegate remote access needs it even when
    // the 本机 node itself is toggled off.
    std::thread::spawn(move ||
        local::local_thread(rx, tx, enabled, suppressed,
                            remote_suppressed));
}

/// Spawn the own-daemon client thread on first use (backend
/// own at startup or switched to later). It parks while
/// inactive, so spawning once and gating via SetActive is
/// the whole lifecycle.
fn ensure_own() {
    let (tx, rx, active) = {
        let mut guard = core().lock().unwrap();
        if guard.own_tx.is_some() { return; }
        let (tx, rx) = std::sync::mpsc::channel();
        guard.own_tx = Some(tx.clone());
        let local = guard.state.backend == state::Backend::Own
            && guard.state.local_enabled;
        let remote = guard.state.remote_backend == state::Backend::Own;
        (tx, rx, (local, remote, guard.enrollment_active))
    };
    std::thread::spawn(move ||
        own_client::own_thread(rx, tx, active.0, active.1, active.2));
}

/// Pure routing decision for one rq command: which backend
/// serves it. Host "local" (or absent host, the local
/// default in local.rs) goes to the own daemon when that
/// backend is selected, except setLocalPalette, which
/// always writes the official daemon (theme-sync ruling;
/// keeps switch-back consistent). refreshNodes goes to
/// both: delegate directory from the official pipe, 本机
/// overview from whichever backend serves it. Remote hosts
/// always delegate (companion driver not landed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Official,
    Own,
    Both,
    /// Handled in this process (rq_command), never
    /// forwarded to either daemon.
    Local,
}

pub(crate) fn route_command(backend: state::Backend,
                            remote_backend: state::Backend,
                            cmd: &Value) -> Route {
    if matches!(cmd["cmd"].as_str(), Some("setCompanion")) {
        return Route::Local;
    }
    // Enrollment always goes to the own daemon (it owns
    // the identity store), whatever the backend settings.
    if daemon_runtime::is_local_admin_cmd(
        cmd["cmd"].as_str().unwrap_or(""))
    {
        return Route::Own;
    }
    match cmd["cmd"].as_str().unwrap_or("") {
        "refreshNodes" => {
            let local_own = backend == state::Backend::Own;
            let remote_own = remote_backend == state::Backend::Own;
            match (local_own, remote_own) {
                (true, true) => Route::Own,
                (false, false) => Route::Official,
                _ => Route::Both,
            }
        }
        "setLocalPalette" => Route::Official,
        "setRemoteBackend" => Route::Own,
        _ => {
            let host = cmd["host"].as_str().unwrap_or("local");
            if host == "local" || host.is_empty() {
                if backend == state::Backend::Own { Route::Own } else { Route::Official }
            } else if remote_backend == state::Backend::Own {
                Route::Own
            } else {
                Route::Official
            }
        }
    }
}

fn send_own(cmd: Value) {
    ensure_own();
    let tx = { core().lock().unwrap().own_tx.clone() };
    if let Some(tx) = tx { let _ = tx.send(own_client::OwnCmd::Cmd(cmd)); }
}

/// Push the current backend/local-enabled gate to both
/// threads after either setting changes. The own client
/// announces 本机 disconnected only when 本机 itself is
/// off; on a switch back to official the official thread
/// announces connected and a racing own "disconnected"
/// would overwrite it.
fn sync_backend_gate() {
    let (backend, remote_backend, local_enabled) =
        with_state(|s| (s.backend, s.remote_backend, s.local_enabled));
    let enrollment_active =
        core().lock().unwrap().enrollment_active;
    ensure_local();
    if backend == state::Backend::Own
        || remote_backend == state::Backend::Own
        || enrollment_active {
        ensure_own();
    }
    let local_tx = { core().lock().unwrap().local_tx.clone() };
    if let Some(tx) = local_tx {
        let _ = tx.send(local::LocalCmd::SetSuppressed(
            backend == state::Backend::Own));
        let _ = tx.send(local::LocalCmd::SetRemoteSuppressed(
            remote_backend == state::Backend::Own));
    }
    let own_tx = { core().lock().unwrap().own_tx.clone() };
    if let Some(tx) = own_tx {
        let local_active = backend == state::Backend::Own && local_enabled;
        let remote_active = remote_backend == state::Backend::Own;
        let down_message = if !local_active && !local_enabled {
            Some("本机节点已关闭".to_string())
        } else {
            None
        };
        let _ = tx.send(own_client::OwnCmd::SetActive {
            local: local_active, remote: remote_active,
            enrollment: enrollment_active, down_message });
    }
}

/// Send one enrollment command to the own daemon,
/// activating the enrollment gate first (connect-or-
/// spawn even when both backends are official). The
/// command queues in own_client while the daemon
/// starts, so a Start click during spawn is not lost.
fn send_enrollment(cmd: Value) {
    {
        let mut guard = core().lock().unwrap();
        guard.enrollment_active = true;
    }
    ensure_own();
    sync_backend_gate();
    send_own(cmd);
}

fn send_local(cmd: Value) {
    ensure_local();
    let tx = { core().lock().unwrap().local_tx.clone() };
    if let Some(tx) = tx { let _ = tx.send(local::LocalCmd::Cmd(cmd)); }
}

/// Route one command per route_command (see its doc).
fn send_routed(cmd: Value) {
    let (backend, remote_backend) = with_state(|s| (s.backend, s.remote_backend));
    match route_command(backend, remote_backend, &cmd) {
        Route::Official => send_local(cmd),
        Route::Own => send_own(cmd),
        Route::Both => {
            send_local(cmd.clone());
            send_own(cmd);
        }
        // setCompanion is intercepted in rq_command before
        // routing; reaching here is a no-op by design.
        Route::Local => {}
    }
}

fn emit_settings() {
    let (local_enabled, backend, remote_backend, companion_enabled,
         companion_direct) = with_state(|s| {
        (s.local_enabled, s.backend, s.remote_backend, s.companion_enabled,
         s.companion_direct.clone())
    });
    emit(json!({"event":"settings","localEnabled":local_enabled,
                "backend":backend.as_str(),
                "remoteBackend":remote_backend.as_str(),
                "companionEnabled":companion_enabled,
                "companionDirect":companion_direct}));
}

/// Input fast path: raw bytes end to end over the local pipe;
/// local sessions write the daemon INPUT frame directly,
/// delegate sessions use the remote:<computer>:<session>
/// address (see local.rs). Adjacent queued frames coalesce in
/// the local thread.
fn send_input(host_id: &str, session: String, data: Vec<u8>) {
    if data.is_empty() { return; }
    let own = if host_id == "local" {
        with_state(|s| s.backend) == state::Backend::Own
    } else {
        with_state(|s| s.remote_backend) == state::Backend::Own
    };
    if own {
        ensure_own();
        let tx = { core().lock().unwrap().own_tx.clone() };
        if let Some(tx) = tx {
            let _ = tx.send(own_client::OwnCmd::Input(
                host_id.to_string(), session, data));
        }
        return;
    }
    ensure_local();
    let tx = { core().lock().unwrap().local_tx.clone() };
    if let Some(tx) = tx {
        let _ = tx.send(local::LocalCmd::Input(
            host_id.to_string(), session, data));
    }
}

// ---- C ABI ----

#[no_mangle]
pub extern "C" fn rq_abi_version() -> u32 { 3 }

#[no_mangle]
pub extern "C" fn rq_core_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// Register the JSON event callback and start the local pipe
/// (本机 node + delegate remote directory). Events are single
/// JSON objects: settings, nodes, hostState, welcome, overview,
/// status, snapshot, output, resized, closed, closing, result,
/// error. There is no enrollment/presence event any more.
#[no_mangle]
pub extern "C" fn rq_init(
    callback: extern "C" fn(*const c_char, *mut c_void),
    ctx: *mut c_void,
) {
    let queued: Vec<Value> = {
        let mut guard = core().lock().unwrap();
        guard.callback = Some((callback as usize, ctx as usize));
        guard.pending_events.drain(..).collect()
    };
    // Replay pre-init events in order (#5) before anything
    // new is emitted, so connected/overview land first.
    for event in queued { emit(event); }
    ensure_local();
    if with_state(|s| s.backend == state::Backend::Own
        || s.remote_backend == state::Backend::Own) {
        ensure_own();
        sync_backend_gate();
    }
    // State load failure (#1): original file preserved, saves
    // blocked this run; surface it once the callback exists.
    if let Some(message) = with_state(|s| s.load_error.clone()) {
        emit(json!({"event":"error","host":"","tag":"state",
                    "message":message}));
    }
    emit_settings();
    // Node directory comes from the local thread
    // (remote_status + remote_computers) once the pipe
    // connects, and on refreshNodes / remote/status pushes.
    // Own backend: refreshNodes also fetches the own 本机
    // overview (route_command Both).
    send_routed(json!({"cmd":"refreshNodes","host":""}));
}

/// Command entry point. `json` is {"cmd": "...", ...}:
/// refreshNodes | connect{host,name} | pair{host,name,pin}
/// (PIN use via delegate remote_pair) | unpair{host} (refused:
/// official Runner manages trust) |
/// openSession{host,session,cols,rows} |
/// input{host,session,data(base64)} |
/// resize/takeControl{host,session,cols,rows} |
/// closeSession{host,session} |
/// createChat{host,project?,runtime?,cwd?,model?,cols,rows} |
/// createShell{host,project?,cwd?,cols,rows} |
/// deleteChat{host,session,kind?} (chat archives by session,
/// shell closes) | resumeSession{host,session,cols,rows} |
/// forkSession{host,session,title?,cols,rows} |
/// restartSession{host,session,cols,rows} |
/// stopSession{host,session} |
/// unarchiveSession{host,session} (local only) |
/// deleteArchivedSession{host,session} (local only) |
/// markViewed{host,session} | setLocalEnabled{enabled} |
/// setBackend{backend:"official"|"own"} |
/// setCompanion{enabled,direct} (own companion host,
/// persisted here, read by the own daemon at start) |
/// setLocalPalette{palette} |
/// enrollmentStatus | enrollmentStart{origin?} |
/// enrollmentCancel | enrollmentConfirm{accept} |
/// enrollmentPause{paused} | enrollmentSignOut
/// (own identity registration in the own daemon;
/// state arrives as `enrollment` events, never with
/// device code/credential)
/// Host "local" is the 本机 node; any other host is a delegate
/// computer id from the nodes event. Legacy companion commands
/// (setDelegateEnabled / setDirectEnabled /
/// setManualEndpoint) are refused explicitly; legacy
/// `enroll` aliases enrollmentStart.
#[no_mangle]
pub extern "C" fn rq_command(json_ptr: *const c_char) {
    if json_ptr.is_null() { return; }
    let text = unsafe { CStr::from_ptr(json_ptr) }.to_string_lossy();
    let Ok(cmd) = serde_json::from_str::<Value>(&text) else { return };
    let host = cmd["host"].as_str().unwrap_or("");
    let session = cmd["session"].as_str().unwrap_or("");
    // Legacy JSON input command: decode once and take the same
    // fast path as rq_input (the Qt side no longer sends this).
    if cmd["cmd"].as_str() == Some("input") {
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        if let Some(data) = cmd["data"].as_str()
            .and_then(|d| B64.decode(d).ok()) {
            send_input(host, session.to_string(), data);
        }
        return;
    }
    match cmd["cmd"].as_str().unwrap_or("") {
        "setLocalEnabled" => {
            let enabled = cmd["enabled"].as_bool().unwrap_or(true);
            with_state(|s| { s.local_enabled = enabled; s.save(); });
            ensure_local();
            let tx = { core().lock().unwrap().local_tx.clone() };
            if let Some(tx) = tx {
                let _ = tx.send(local::LocalCmd::SetEnabled(enabled));
            }
            // Own backend: the own client gates on the same
            // toggle (and owns the disconnected announcement).
            sync_backend_gate();
            emit_settings();
        }
        "setBackend" => {
            // 本机 backend switch (Settings -> 账户):
            // "official" (default) | "own". Persisted in
            // core state (authoritative at startup) and
            // mirrored to QSettings by Qt. Neither daemon
            // is stopped; sessions on both keep running.
            let backend = state::Backend::parse(
                cmd["backend"].as_str().unwrap_or("official"));
            with_state(|s| { s.backend = backend; s.save(); });
            sync_backend_gate();
            emit_settings();
            // Fresh overview from the newly serving backend
            // (+ delegate directory, unchanged).
            send_routed(json!({"cmd":"refreshNodes","host":""}));
        }
        "setRemoteBackend" => {
            let backend = state::Backend::parse(
                cmd["backend"].as_str().unwrap_or("official"));
            with_state(|s| { s.remote_backend = backend; s.save(); });
            ensure_own();
            sync_backend_gate();
            // Daemon-hosted companion client starts/stops
            // there (identity store single-owner).
            send_own(cmd.clone());
            emit_settings();
            send_routed(json!({"cmd":"refreshNodes","host":""}));
        }
        "setCompanion" => {
            // Own companion host (Settings -> 账户): persist
            // enabled + direct listen address in core state
            // (authoritative for the own daemon, which reads
            // them in own_host::maybe_start) and mirror to
            // QSettings companion/* by Qt. Takes effect on
            // daemon restart; nothing is started/stopped or
            // forwarded here. Partial updates keep the
            // absent field.
            with_state(|s| {
                if let Some(enabled) = cmd["enabled"].as_bool() {
                    s.companion_enabled = enabled;
                }
                if let Some(direct) = cmd["direct"].as_str() {
                    s.companion_direct =
                        direct.trim().to_string();
                }
                s.save();
            });
            emit_settings();
        }
        "enroll" => {
            // Legacy alias for enrollmentStart.
            send_enrollment(json!({"cmd": "enrollmentStart",
                                   "host": ""}));
        }
        name if daemon_runtime::is_local_admin_cmd(name) => {
            send_enrollment(cmd.clone());
        }
        "setDelegateEnabled" | "setDirectEnabled"
        | "setManualEndpoint" => {
            // No delegate toggle / direct endpoints of
            // our own to flip here; delegate account and
            // route management lives in the official
            // Runner. (Own enrollment is separate:
            // enrollment* above.)
            emit(json!({"event":"error","host":host,
                        "tag":"command","code":"delegateOnly",
                        "message":"RunnerQt 已委托本机 Runner 连接远程节点，账户与连接方式请在官方 Runner 中管理"}));
            emit_settings(); // UI reverts any stale toggle
        }
        _ => send_routed(cmd.clone()),
    }
}

/// Input fast path (ABI 3): raw terminal input bytes for one
/// session, no JSON/base64 bridge. `host`/`session` are
/// NUL-terminated UTF-8; `data` is `len` raw bytes (may contain
/// NULs: bracketed paste, Kitty sequences, IME commits).
#[no_mangle]
pub extern "C" fn rq_input(host_ptr: *const c_char,
                           session_ptr: *const c_char,
                           data_ptr: *const u8, len: usize) {
    if host_ptr.is_null() || session_ptr.is_null()
        || data_ptr.is_null() || len == 0 {
        return;
    }
    let host = unsafe { CStr::from_ptr(host_ptr) }.to_string_lossy();
    let session = unsafe { CStr::from_ptr(session_ptr) }
        .to_string_lossy().into_owned();
    let data = unsafe { std::slice::from_raw_parts(data_ptr, len) }
        .to_vec();
    send_input(&host, session, data);
}

#[cfg(test)]
mod remote_message_tests {
    use super::*;

    #[test]
    fn delegate_remote_request_shapes() {
        let (msg, tag) = remote_message(&json!({
            "cmd":"createChat","host":"fp","project":"p1",
            "cols":100,"rows":30})).unwrap();
        assert_eq!(tag, "startChat");
        assert_eq!(msg, json!({"type":"startChat","id":0,"cols":100,
                               "rows":30,"project":"p1","runtime":"pi"}));
        // Archive targets the session even when a tab id is
        // present (tab target = empty-tab-node delete, host
        // rejects tabs that still have sessions).
        let (msg, tag) = remote_message(&json!({
            "cmd":"deleteChat","tab":"t1","session":"s1",
            "kind":"chat"})).unwrap();
        assert_eq!(tag, "archive");
        assert_eq!(msg, json!({"type":"archive","id":0,"target":
            {"kind":"session","id":"s1"}}));
        // Shells close, they do not archive.
        let (msg, tag) = remote_message(&json!({
            "cmd":"deleteChat","tab":"t1","session":"s2",
            "kind":"shell"})).unwrap();
        assert_eq!(tag, "archive");
        assert_eq!(msg, json!({"type":"close","id":0,"session":"s2"}));
        // Stop/resume (Ctrl+Shift+X/R): id placeholder present,
        // else daemon decode fails with PROTOCOL_MISMATCH.
        let (msg, tag) = remote_message(&json!({
            "cmd":"stopSession","session":"s3"})).unwrap();
        assert_eq!(tag, "stop");
        assert_eq!(msg, json!({"type":"stop","id":0,"session":"s3"}));
        let (msg, _) = remote_message(&json!({
            "cmd":"resumeSession","session":"s3",
            "cols":90,"rows":28})).unwrap();
        assert_eq!(msg, json!({"type":"resume","id":0,"session":"s3",
                               "cols":90,"rows":28}));
        assert!(remote_message(&json!({"cmd":"openSession"})).is_none());
        assert!(remote_message(&json!({"cmd":"unpair"})).is_none());
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use state::Backend;

    #[test]
    fn official_backend_routes_everything_official() {
        for cmd in [
            json!({"cmd":"createChat","host":"local"}),
            json!({"cmd":"refreshNodes","host":""}),
            json!({"cmd":"openSession","host":"local","session":"s"}),
        ] {
            assert_eq!(route_command(Backend::Official, Backend::Official, &cmd),
                       Route::Official);
        }
    }

    #[test]
    fn own_backend_routes_local_own_remote_delegate() {
        let route = |cmd: Value| route_command(Backend::Own, Backend::Official, &cmd);
        assert_eq!(route(json!({"cmd":"createChat","host":"local"})),
                   Route::Own);
        assert_eq!(route(json!({"cmd":"createShell","host":"local"})),
                   Route::Own);
        assert_eq!(route(json!({"cmd":"openSession","host":"local",
                                "session":"own-1"})),
                   Route::Own);
        assert_eq!(route(json!({"cmd":"stopSession","host":"local",
                                "session":"own-1"})),
                   Route::Own);
        // Absent host is the local default.
        assert_eq!(route(json!({"cmd":"createChat"})), Route::Own);
        // Remote hosts still delegate via official pipe.
        assert_eq!(route(json!({"cmd":"createChat","host":"fp123"})),
                   Route::Official);
        assert_eq!(route(json!({"cmd":"connect","host":"fp123"})),
                   Route::Official);
        // Palette always writes the official daemon;
        // refreshNodes fetches both directory and overview.
        assert_eq!(route(json!({"cmd":"setLocalPalette",
                                "host":"local","palette":{}})),
                   Route::Official);
        assert_eq!(route(json!({"cmd":"refreshNodes","host":""})),
                   Route::Both);
    }

    #[test]
    fn remote_own_routes_remote_own_local_official() {
        let route = |cmd: Value| route_command(
            Backend::Official, Backend::Own, &cmd);
        assert_eq!(route(json!({"cmd":"connect","host":"fp"})),
                   Route::Own);
        assert_eq!(route(json!({"cmd":"createChat","host":"local"})),
                   Route::Official);
        assert_eq!(route(json!({"cmd":"refreshNodes","host":""})),
                   Route::Both);
        assert_eq!(route_command(Backend::Own, Backend::Own,
            &json!({"cmd":"refreshNodes","host":""})), Route::Own);
    }

    #[test]
    fn enrollment_always_routes_own() {
        // The own daemon owns the identity store, so
        // enrollment commands go there even when both
        // backends are official (default).
        for name in ["enrollmentStatus", "enrollmentStart",
                     "enrollmentCancel", "enrollmentConfirm",
                     "enrollmentPause", "enrollmentSignOut"] {
            for backend in [Backend::Official, Backend::Own] {
                assert_eq!(
                    route_command(backend, backend, &json!(
                        {"cmd": name, "host": ""})),
                    Route::Own, "{name}");
            }
        }
    }

    #[test]
    fn enrollment_gate_closes_on_terminal_states() {
        let ev = |state: &str| json!({
            "event": "enrollment", "state": state});
        assert!(enrollment_gate_terminal(&ev("idle")));
        assert!(enrollment_gate_terminal(&ev("error")));
        for state in ["starting", "awaitingApproval",
                      "confirmingAccount", "signingOut"] {
            assert!(!enrollment_gate_terminal(&ev(state)),
                    "{state}");
        }
        // Enrolled awaiting first relay activation keeps
        // the gate; activated or paused closes it.
        assert!(!enrollment_gate_terminal(&json!({
            "event": "enrollment", "state": "enrolled",
            "activated": false, "paused": false})));
        assert!(enrollment_gate_terminal(&json!({
            "event": "enrollment", "state": "enrolled",
            "activated": true, "paused": false})));
        assert!(enrollment_gate_terminal(&json!({
            "event": "enrollment", "state": "enrolled",
            "activated": false, "paused": true})));
        assert!(!enrollment_gate_terminal(
            &json!({"event": "overview", "state": "idle"})));
    }

    #[test]
    fn set_companion_is_local_on_both_backends() {
        // Handled in lib (persist + emit_settings), never
        // forwarded to official or own daemon.
        for backend in [Backend::Official, Backend::Own] {
            assert_eq!(
                route_command(backend, backend, &json!(
                    {"cmd":"setCompanion","enabled":true,
                     "direct":"0.0.0.0:41920"})),
                Route::Local);
        }
    }
}

#[cfg(test)]
mod coalescer_tests {
    use super::*;

    #[test]
    fn merges_adjacent_same_session() {
        let mut c = InputCoalescer::new();
        assert!(c.push("s1".into(), b"a".to_vec()).is_none());
        assert!(c.push("s1".into(), b"b".to_vec()).is_none());
        assert!(c.push("s1".into(), b"\x1b[A".to_vec()).is_none());
        assert_eq!(c.flush(), Some(("s1".to_string(), b"ab\x1b[A".to_vec())));
        assert_eq!(c.flush(), None);
    }

    #[test]
    fn session_change_flushes_in_order() {
        let mut c = InputCoalescer::new();
        assert!(c.push("s1".into(), b"a".to_vec()).is_none());
        assert_eq!(c.push("s2".into(), b"b".to_vec()),
                   Some(("s1".to_string(), b"a".to_vec())));
        assert_eq!(c.flush(), Some(("s2".to_string(), b"b".to_vec())));
    }

    #[test]
    fn cap_flushes_before_overflow() {
        let mut c = InputCoalescer::new();
        let big = vec![b'x'; INPUT_COALESCE_CAP - 1];
        assert!(c.push("s1".into(), big).is_none());
        let flushed = c.push("s1".into(), b"yz".to_vec()).unwrap();
        assert_eq!(flushed.1.len(), INPUT_COALESCE_CAP - 1);
        assert_eq!(c.flush().unwrap().1, b"yz".to_vec());
        // A single oversized chunk passes through untouched
        // (paste): chunking is the transport's job.
        let huge = vec![b'x'; INPUT_COALESCE_CAP * 2];
        assert!(c.push("s1".into(), huge.clone()).is_none());
        assert_eq!(c.flush().unwrap().1.len(), huge.len());
    }
}
