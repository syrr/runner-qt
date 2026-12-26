//! Protocol core for the Qt Runner client.
//!
//! Owns hub enrollment, presence, per-host companion channels
//! (CPace pairing + Noise + records) and exposes a small C ABI:
//! JSON events out via callback, JSON/plain commands in.
//!
//! Delegate mode (scheme A, state.delegate_enabled): no own
//! enrollment/presence/companion channels; remote nodes are
//! delegated to the local runnerd's remote_* client over the
//! same named pipe (see local.rs, strict allowlist there).
mod api;
mod channel;
mod conn;
mod local;
pub use local::term;
mod cpace;
mod records;
mod route;
mod state;

pub use state::Pairing;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub fn random_bytes(n: usize) -> Vec<u8> {
    use rand::RngCore;
    let mut buf = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut buf);
    buf
}

pub fn x25519_public(private: &[u8]) -> Vec<u8> {
    // Via snow's keypair generation from a fixed private key is not
    // exposed; derive with curve25519-dalek Montgomery form.
    use curve25519_dalek::montgomery::MontgomeryPoint;
    if private.len() != 32 { return vec![0u8; 32]; }
    let mut clamped = [0u8; 32];
    clamped.copy_from_slice(private);
    MontgomeryPoint::mul_base_clamped(clamped).to_bytes().to_vec()
}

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

// Allocation counter for the input-path bench (tests only; the
// bench is #[ignore]d and run single-threaded, see conn::tests).
#[cfg(test)]
pub(crate) mod counting_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering};
    pub static ALLOCS: AtomicUsize = AtomicUsize::new(0);
    pub static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
    pub struct Counting;
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            System.alloc(layout)
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            System.dealloc(ptr, layout)
        }
    }
    #[global_allocator]
    static GLOBAL: Counting = Counting;
    pub fn reset() {
        ALLOCS.store(0, Ordering::Relaxed);
        ALLOC_BYTES.store(0, Ordering::Relaxed);
    }
    pub fn snapshot() -> (usize, usize) {
        (ALLOCS.load(Ordering::Relaxed),
         ALLOC_BYTES.load(Ordering::Relaxed))
    }
}

pub fn device_name() -> String {
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "RunnerQt".into());
    name.chars().take(21).collect()
}

/// Delegate flag cached for the input fast path (no state lock
/// per keystroke). Synced from persisted state at core init and
/// on setDelegateEnabled.
static DELEGATE_ON: AtomicBool = AtomicBool::new(false);
pub fn delegate_enabled() -> bool {
    DELEGATE_ON.load(Ordering::SeqCst)
}

/// Companion ClientMessage for the session-mutating commands,
/// shared by the companion host path and delegate remote_request
/// (identical wire shape either way). Returns (message, tag).
/// Attach/viewport/detach are transport-level and excluded.
pub(crate) fn companion_message(cmd: &Value) -> Option<(Value, &'static str)> {
    let session = cmd["session"].as_str().unwrap_or("");
    let cols = cmd["cols"].as_u64().unwrap_or(80).clamp(20, 512);
    let rows = cmd["rows"].as_u64().unwrap_or(24).clamp(8, 256);
    Some(match cmd["cmd"].as_str().unwrap_or("") {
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
    })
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
    hosts: HashMap<String, std::sync::mpsc::Sender<conn::HostCmd>>,
    local_tx: Option<std::sync::mpsc::Sender<local::LocalCmd>>,
    presence_started: bool,
}

static CORE: OnceLock<Mutex<Core>> = OnceLock::new();

fn core() -> &'static Mutex<Core> {
    CORE.get_or_init(|| {
        let state = state::State::load();
        DELEGATE_ON.store(state.delegate_enabled, Ordering::SeqCst);
        Mutex::new(Core {
        state,
        callback: None,
        pending_events: std::collections::VecDeque::new(),
        hosts: HashMap::new(),
        local_tx: None,
        presence_started: false,
        })
    })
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

fn ensure_presence() {
    if delegate_enabled() { return; } // delegate: runnerd owns presence
    let (credential, start) = {
        let mut guard = core().lock().unwrap();
        let start = !guard.presence_started && guard.state.credential.is_some();
        if start { guard.presence_started = true; }
        (guard.state.credential.clone(), start)
    };
    if start {
        if let Some(credential) = credential {
            let welcomed = Arc::new(AtomicBool::new(false));
            std::thread::spawn(move || conn::presence_thread(credential, welcomed));
        }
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
    let delegate = delegate_enabled();
    // The sender clone lets the pipe reader thread post frames
    // into the same channel as UI commands (one blocking wait,
    // no 250 ms command-drain poll on the input path).
    std::thread::spawn(move || local::local_thread(rx, tx, enabled, delegate));
}

fn send_local(cmd: Value) {
    ensure_local();
    let tx = { core().lock().unwrap().local_tx.clone() };
    if let Some(tx) = tx { let _ = tx.send(local::LocalCmd::Cmd(cmd)); }
}

fn refresh_nodes() {
    if delegate_enabled() {
        // Local thread fetches remote_status + remote_computers
        // and emits the nodes event (host list = computers).
        send_local(json!({"cmd":"refreshNodes","host":""}));
        return;
    }
    let credential = with_state(|s| s.credential.clone());
    let Some(credential) = credential else {
        emit(json!({"event":"enrollment","state":"none"}));
        return;
    };
    std::thread::spawn(move || match api::list_hosts(&credential) {
        Ok(v) => {
            let hosts = v["hosts"].clone();
            let (self_id, paired, direct_enabled, local_enabled, endpoints, username) =
                with_state(|s| (
                    s.host_id.clone(),
                    s.pairings.keys().cloned().collect::<Vec<_>>(),
                    s.direct_enabled,
                    s.local_enabled,
                    endpoints_json(s),
                    s.account_username.clone(),
                ));
            emit(json!({"event":"nodes","hosts":hosts,"selfId":self_id,"paired":paired,
                        "directEnabled":direct_enabled,"localEnabled":local_enabled,
                        "delegateEnabled":false,
                        "endpoints":endpoints,"username":username}));
        }
        Err(e) => emit(json!({"event":"error","host":"","tag":"nodes","code":"api","message":e})),
    });
}

fn enroll() {
    if delegate_enabled() {
        emit(json!({"event":"error","host":"","tag":"enroll",
                    "code":"delegate",
                    "message":"委托模式下请在官方 Runner 中管理账户与注册"}));
        return;
    }
    let identity_public = with_state(|s| s.identity_public());
    std::thread::spawn(move || {
        let start = match api::start_enrollment(&identity_public) {
            Ok(v) => v,
            Err(e) => {
                emit(json!({"event":"enrollment","state":"failed","message":e}));
                return;
            }
        };
        let device_code = start["deviceCode"].as_str().unwrap_or("").to_string();
        let interval = start["interval"].as_u64().unwrap_or(5).max(1);
        let expires = start["expiresIn"].as_u64().unwrap_or(600);
        emit(json!({"event":"enrollment","state":"waiting",
                    "userCode":start["userCode"],
                    "url":start["verificationUriComplete"],
                    "expiresIn":expires}));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(expires);
        while std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_secs(interval));
            let poll = match api::poll_enrollment(&device_code) {
                Ok(v) => v,
                Err(_) => continue,
            };
            match poll["state"].as_str().unwrap_or("") {
                "ENROLLMENT_STATE_PENDING" => continue,
                "ENROLLMENT_STATE_DENIED" => {
                    emit(json!({"event":"enrollment","state":"failed","message":"注册被拒绝"}));
                    return;
                }
                "ENROLLMENT_STATE_EXPIRED" => {
                    emit(json!({"event":"enrollment","state":"failed","message":"验证码已过期，请重试"}));
                    return;
                }
                "ENROLLMENT_STATE_APPROVED" => {
                    let (Some(host_id), Some(credential)) =
                        (poll["hostId"].as_str(), poll["credential"].as_str()) else {
                        emit(json!({"event":"enrollment","state":"failed","message":"批准响应不完整"}));
                        return;
                    };
                    // Activate: first /relay/host welcome before claim deadline.
                    let welcomed = Arc::new(AtomicBool::new(false));
                    {
                        let cred = credential.to_string();
                        let w = welcomed.clone();
                        std::thread::spawn(move || conn::presence_thread(cred, w));
                        core().lock().unwrap().presence_started = true;
                    }
                    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                    while !welcomed.load(Ordering::SeqCst) && std::time::Instant::now() < wait_deadline {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    if !welcomed.load(Ordering::SeqCst) {
                        emit(json!({"event":"enrollment","state":"failed","message":"激活超时，请重试"}));
                        return;
                    }
                    with_state(|s| {
                        s.host_id = Some(host_id.to_string());
                        s.credential = Some(credential.to_string());
                        s.account_username = poll["account"]["username"].as_str().map(String::from);
                        s.account_display_name = poll["account"]["displayName"].as_str().map(String::from);
                        s.save();
                    });
                    emit(json!({"event":"enrollment","state":"done",
                                "username":poll["account"]["username"]}));
                    refresh_nodes();
                    return;
                }
                _ => continue,
            }
        }
        emit(json!({"event":"enrollment","state":"failed","message":"验证码已过期，请重试"}));
    });
}

fn ensure_host(host_id: &str, host_name: &str) -> Option<std::sync::mpsc::Sender<conn::HostCmd>> {
    let mut guard = core().lock().unwrap();
    if let Some(tx) = guard.hosts.get(host_id) { return Some(tx.clone()); }
    let credential = guard.state.credential.clone()?;
    let (tx, rx) = std::sync::mpsc::channel();
    guard.hosts.insert(host_id.to_string(), tx.clone());
    let (id, name) = (host_id.to_string(), host_name.to_string());
    std::thread::spawn(move || conn::host_thread(id, name, credential, rx));
    Some(tx)
}

/// Per-node direct endpoints for the UI (Settings -> 连接 table).
fn endpoints_json(state: &state::State) -> Value {
    let mut map = serde_json::Map::new();
    for (host, routes) in &state.routes {
        map.insert(host.clone(), routes.to_json());
    }
    Value::Object(map)
}

fn emit_endpoints() {
    let (direct_enabled, local_enabled, delegate, endpoints) =
        with_state(|s| (s.direct_enabled, s.local_enabled,
                        s.delegate_enabled, endpoints_json(s)));
    emit(json!({"event":"endpoints","directEnabled":direct_enabled,
                "localEnabled":local_enabled,"delegateEnabled":delegate,
                "endpoints":endpoints}));
}

fn send_to_host(host_id: &str, msg: Value, tag: &str) {
    let tx = { core().lock().unwrap().hosts.get(host_id).cloned() };
    if let Some(tx) = tx {
        let _ = tx.send(conn::HostCmd::Send(msg, tag.to_string()));
    }
}

/// Input fast path: raw bytes end to end. Local sessions write
/// the daemon INPUT frame directly; remote sessions base64-encode
/// once in the channel thread (the companion wire format), with
/// adjacent queued frames coalesced there.
fn send_input(host_id: &str, session: String, data: Vec<u8>) {
    if data.is_empty() { return; }
    if host_id == local::LOCAL_HOST || delegate_enabled() {
        ensure_local();
        let tx = { core().lock().unwrap().local_tx.clone() };
        if let Some(tx) = tx {
            let _ = tx.send(local::LocalCmd::Input(
                host_id.to_string(), session, data));
        }
        return;
    }
    let tx = { core().lock().unwrap().hosts.get(host_id).cloned() };
    if let Some(tx) = tx {
        let _ = tx.send(conn::HostCmd::Input(session, data));
    }
}

// ---- C ABI ----

#[no_mangle]
pub extern "C" fn rq_abi_version() -> u32 { 3 }

#[no_mangle]
pub extern "C" fn rq_core_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// Register the JSON event callback and start presence if enrolled.
/// Events: enrollment, nodes, hostState (with route/endpoint),
/// welcome (with route/endpoint), endpoints, overview, status,
/// snapshot, output, resized, closed, closing, result, error, presence.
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
    if delegate_enabled() {
        // Delegate: no presence, no hub directory, no enrollment
        // gate. The local thread emits nodes from
        // remote_status/remote_computers once the pipe connects
        // (and on refreshNodes / remote/status events). Our old
        // enrolled device is left registered untouched.
        emit_endpoints();
        return;
    }
    let enrolled = with_state(|s| s.credential.is_some());
    if enrolled {
        ensure_presence();
        refresh_nodes();
        // Node directory auto-refresh: hub has no directory push to
        // clients, so re-list at low frequency (60s, desktop scope).
        std::thread::spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            if !delegate_enabled()
                && with_state(|s| s.credential.is_some()) { refresh_nodes(); }
        });
    } else {
        emit(json!({"event":"enrollment","state":"none"}));
    }
}

/// Command entry point. `json` is {"cmd": "...", ...}:
/// enroll | refreshNodes | connect{host,name} | pair{host,name,pin} |
/// openSession{host,session,cols,rows} | input{host,session,data(base64)} |
/// resize{host,session,cols,rows} | closeSession{host,session} |
/// createChat{host,project?,runtime?,cwd?,model?,cols,rows} |
/// createShell{host,project?,cwd?,cols,rows} |
/// deleteChat{host,session,kind?} (chat archives by session, shell closes) | resumeSession{host,session,cols,rows} |
/// forkSession{host,session,title?,cols,rows} |
/// restartSession{host,session,cols,rows} | stopSession{host,session} |
/// unarchiveSession{host,session} (local only: companion has no
/// unarchive action or archived listing) |
/// deleteArchivedSession{host,session} (local only: daemon
/// session_delete, archived direct rows only; companion has no
/// delete-session action) |
/// markViewed{host,session} | setDirectEnabled{enabled} |
/// setManualEndpoint{host,route,address} |
/// setDelegateEnabled{enabled} (scheme A; restart recommended,
/// see "delegate" event)
#[no_mangle]
pub extern "C" fn rq_command(json_ptr: *const c_char) {
    if json_ptr.is_null() { return; }
    let text = unsafe { CStr::from_ptr(json_ptr) }.to_string_lossy();
    let Ok(cmd) = serde_json::from_str::<Value>(&text) else { return };
    let host = cmd["host"].as_str().unwrap_or("");
    let session = cmd["session"].as_str().unwrap_or("");
    let cols = cmd["cols"].as_u64().unwrap_or(80).clamp(20, 512);
    let rows = cmd["rows"].as_u64().unwrap_or(24).clamp(8, 256);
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
    if cmd["cmd"].as_str() == Some("setDelegateEnabled") {
        let enabled = cmd["enabled"].as_bool().unwrap_or(false);
        with_state(|s| { s.delegate_enabled = enabled; s.save(); });
        DELEGATE_ON.store(enabled, Ordering::SeqCst);
        ensure_local();
        let tx = { core().lock().unwrap().local_tx.clone() };
        if let Some(tx) = tx {
            let _ = tx.send(local::LocalCmd::SetDelegate(enabled));
        }
        emit_endpoints();
        // Presence/host threads already running cannot be
        // stopped (and a delegate-start process has none to
        // resume cleanly): Qt prompts for a restart.
        emit(json!({"event":"delegate","enabled":enabled,
                    "restartRecommended":true}));
        if enabled {
            refresh_nodes(); // delegate nodes via local thread
        } else if with_state(|s| s.credential.is_some()) {
            ensure_presence();
            refresh_nodes();
        } else {
            emit(json!({"event":"enrollment","state":"none"}));
        }
        return;
    }
    if delegate_enabled() && host != local::LOCAL_HOST {
        // Remote hosts are the local runnerd's computers.
        match cmd["cmd"].as_str().unwrap_or("") {
            "connect" | "pair" | "unpair" | "openSession" | "resize"
            | "takeControl"
            | "closeSession" | "createChat" | "createShell"
            | "deleteChat" | "resumeSession" | "forkSession"
            | "restartSession" | "stopSession" | "markViewed"
            | "unarchiveSession" | "deleteArchivedSession" => {
                if host.is_empty() {
                    // hostless commands fall through below
                } else {
                    send_local(cmd.clone());
                    return;
                }
            }
            "setManualEndpoint" | "setDirectEnabled" => {
                emit(json!({"event":"error","host":host,"tag":"direct",
                            "code":"delegate",
                            "message":"委托模式下请在官方 Runner 设置中管理连接方式"}));
                emit_endpoints(); // UI reverts the cell/toggle
                return;
            }
            _ => {}
        }
    }
    if host == local::LOCAL_HOST
        && !matches!(cmd["cmd"].as_str().unwrap_or(""),
                     "connect" | "pair" | "unpair" | "setManualEndpoint") {
        send_local(cmd.clone());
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
            emit_endpoints();
        }
        "enroll" => enroll(),
        "refreshNodes" => refresh_nodes(),
        "connect" => { ensure_host(host, cmd["name"].as_str().unwrap_or(host)); }
        "pair" => {
            if let Some(tx) = ensure_host(host, cmd["name"].as_str().unwrap_or(host)) {
                let _ = tx.send(conn::HostCmd::Pair(cmd["pin"].as_str().unwrap_or("").into()));
            }
        }
        "openSession" => {
            // Attach is NOT viewing: background tabs attach at
            // startup/reconnect. markViewed is sent by the UI only
            // when the tab is actually focused/viewed, so unread
            // (orange/bold) survives until then.
            // Attach history follows the user's scrollback
            // setting (Qt passes it in openSession); the old
            // fixed 1000 capped visible history regardless
            // of the 回溯行数 setting.
            let history = cmd["history"].as_u64()
                .unwrap_or(1000).clamp(100, 200_000);
            send_to_host(host, json!({"type":"attach","session":session,
                "cols":cols,"rows":rows,"control":"take",
                "history":history}), "attach");
        }
        "resize" => send_to_host(host, json!({"type":"viewport","session":session,
            "cols":cols,"rows":rows}), ""),
        "takeControl" => send_to_host(host,
            json!({"type":"takeControl","session":session,
            "cols":cols,"rows":rows}), ""),
        "closeSession" => send_to_host(host, json!({"type":"detach","session":session}), ""),
        "createChat" | "createShell" | "deleteChat" | "resumeSession"
        | "forkSession" | "restartSession" | "stopSession"
        | "markViewed" => {
            if let Some((msg, tag)) = companion_message(&cmd) {
                send_to_host(host, msg, tag);
            }
        }
        "unpair" => {
            // Disconnect the live channel now, not at next
            // reconnect: drop the sender and tell the host
            // thread to exit (audit v0.23.28).
            if let Some(tx) = core().lock().unwrap().hosts.remove(host) {
                let _ = tx.send(conn::HostCmd::Shutdown);
            }
            with_state(|s| {
                s.pairings.remove(host);
                s.routes.remove(host);
                s.save();
            });
            refresh_nodes();
        }
        "setDirectEnabled" => {
            // Instant save; live channels whose route no longer
            // matches the policy reconnect and re-race.
            let enabled = cmd["enabled"].as_bool().unwrap_or(true);
            with_state(|s| { s.direct_enabled = enabled; s.save(); });
            let senders: Vec<_> = core().lock().unwrap()
                .hosts.values().cloned().collect();
            for tx in senders {
                let _ = tx.send(conn::HostCmd::RoutePolicyChanged(enabled));
            }
            emit_endpoints();
        }
        "setManualEndpoint" => {
            // {host, route: "lan"|"tailscale", address: "ip[:port]"};
            // empty address clears the manual endpoint (learning
            // resumes from the next welcome).
            let route_kind = match cmd["route"].as_str() {
                Some("lan") => route::RouteKind::Lan,
                Some("tailscale") => route::RouteKind::Tailscale,
                _ => return,
            };
            match route::parse_manual_endpoint(cmd["address"].as_str().unwrap_or("")) {
                Ok(endpoint) => {
                    with_state(|s| {
                        let entry = s.routes.entry(host.to_string()).or_default();
                        match route_kind {
                            route::RouteKind::Lan => entry.lan = endpoint,
                            _ => entry.tailscale = endpoint,
                        }
                        s.save();
                    });
                    let tx = { core().lock().unwrap().hosts.get(host).cloned() };
                    if let Some(tx) = tx {
                        let _ = tx.send(conn::HostCmd::EndpointsChanged);
                    }
                    emit_endpoints();
                }
                Err(message) => {
                    emit(json!({"event":"error","host":host,"tag":"direct",
                                "code":"badEndpoint","message":message}));
                    emit_endpoints(); // UI reverts the cell
                }
            }
        }
        "unarchiveSession" | "deleteArchivedSession" => {
            // Companion protocol has no unarchive/delete-session
            // action (and no archived listing); only the local
            // daemon path above supports it. Surface, don't fake.
            let delete = cmd["cmd"].as_str() == Some("deleteArchivedSession");
            emit(json!({"event":"error","host":host,
                        "tag":if delete {"deleteArchived"} else {"unarchive"},
                        "code":"unsupported",
                        "message":if delete {"远程节点协议不支持删除已归档会话"}
                                  else {"远程节点协议不支持恢复归档会话"}}));
        }
        other => {
            // Unknown commands used to vanish silently; surface
            // them so UI/core drift is visible immediately.
            emit(json!({"event":"error","host":host,"tag":"command",
                        "code":"unknownCommand",
                        "message":format!("未知命令：{other}")}));
        }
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
mod companion_message_tests {
    use super::*;

    #[test]
    fn delegate_remote_request_shapes() {
        let (msg, tag) = companion_message(&json!({
            "cmd":"createChat","host":"fp","project":"p1",
            "cols":100,"rows":30})).unwrap();
        assert_eq!(tag, "startChat");
        assert_eq!(msg, json!({"type":"startChat","cols":100,"rows":30,
                               "project":"p1","runtime":"pi"}));
        // Archive targets the session even when a tab id is
        // present (tab target = empty-tab-node delete, host
        // rejects tabs that still have sessions).
        let (msg, tag) = companion_message(&json!({
            "cmd":"deleteChat","tab":"t1","session":"s1",
            "kind":"chat"})).unwrap();
        assert_eq!(tag, "archive");
        assert_eq!(msg, json!({"type":"archive","target":
            {"kind":"session","id":"s1"}}));
        // Shells close, they do not archive.
        let (msg, tag) = companion_message(&json!({
            "cmd":"deleteChat","tab":"t1","session":"s2",
            "kind":"shell"})).unwrap();
        assert_eq!(tag, "archive");
        assert_eq!(msg, json!({"type":"close","session":"s2"}));
        assert!(companion_message(&json!({"cmd":"openSession"})).is_none());
        assert!(companion_message(&json!({"cmd":"unpair"})).is_none());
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
