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
}

static CORE: OnceLock<Mutex<Core>> = OnceLock::new();

fn core() -> &'static Mutex<Core> {
    CORE.get_or_init(|| Mutex::new(Core {
        state: state::State::load(),
        callback: None,
        pending_events: std::collections::VecDeque::new(),
        local_tx: None,
    }))
}

pub fn with_state<R>(f: impl FnOnce(&mut state::State) -> R) -> R {
    let mut guard = core().lock().unwrap();
    f(&mut guard.state)
}

pub fn emit(event: Value) {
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
}

fn ensure_local() {
    let (tx, rx, enabled) = {
        let mut guard = core().lock().unwrap();
        if guard.local_tx.is_some() { return; }
        let (tx, rx) = std::sync::mpsc::channel();
        guard.local_tx = Some(tx.clone());
        (tx, rx, guard.state.local_enabled)
    };
    // The sender clone lets the pipe reader thread post frames
    // into the same channel as UI commands (one blocking wait,
    // no 250 ms command-drain poll on the input path). The pipe
    // always runs: delegate remote access needs it even when
    // the 本机 node itself is toggled off.
    std::thread::spawn(move || local::local_thread(rx, tx, enabled));
}

fn send_local(cmd: Value) {
    ensure_local();
    let tx = { core().lock().unwrap().local_tx.clone() };
    if let Some(tx) = tx { let _ = tx.send(local::LocalCmd::Cmd(cmd)); }
}

fn emit_settings() {
    let local_enabled = with_state(|s| s.local_enabled);
    emit(json!({"event":"settings","localEnabled":local_enabled}));
}

/// Input fast path: raw bytes end to end over the local pipe;
/// local sessions write the daemon INPUT frame directly,
/// delegate sessions use the remote:<computer>:<session>
/// address (see local.rs). Adjacent queued frames coalesce in
/// the local thread.
fn send_input(host_id: &str, session: String, data: Vec<u8>) {
    if data.is_empty() { return; }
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
    send_local(json!({"cmd":"refreshNodes","host":""}));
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
/// setLocalPalette{palette}
/// Host "local" is the 本机 node; any other host is a delegate
/// computer id from the nodes event. Legacy companion commands
/// (enroll / setDelegateEnabled / setDirectEnabled /
/// setManualEndpoint) are refused explicitly.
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
            emit_settings();
        }
        "enroll" | "setDelegateEnabled" | "setDirectEnabled"
        | "setManualEndpoint" => {
            // Companion mode is gone: no second identity to
            // register, no delegate toggle to flip, no direct
            // endpoints of our own. Account/route management
            // lives in the official Runner.
            emit(json!({"event":"error","host":host,
                        "tag":"command","code":"delegateOnly",
                        "message":"RunnerQt 已委托本机 Runner 连接远程节点，账户与连接方式请在官方 Runner 中管理"}));
            emit_settings(); // UI reverts any stale toggle
        }
        _ => send_local(cmd.clone()),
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
