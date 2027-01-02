//! GUI-side client for runner-qt's own daemon (P3): the
//! counterpart of `daemon_runtime::serve`. When the 本机
//! backend setting is `own` (state::Backend), lib.rs routes
//! every host-"local" command and input frame here instead
//! of the official runnerd pipe (local.rs); remote nodes
//! keep delegating through the official pipe until the
//! companion driver lands.
//!
//! Wire shape is the daemon's own (daemon_runtime.rs):
//! HELLO {client,version,protocol} -> WELCOME
//! {protocol,version,pid,host,versionMismatch} + one
//! `overview` EVENT, then CMD frames carrying the existing
//! rq JSON commands verbatim, INPUT frames carrying
//! u16-session + raw bytes, EVENT frames carrying the same
//! rq JSON events local.rs synthesizes (overview / status /
//! snapshot / output / resized / closed / result / error),
//! forwarded to Qt unchanged. No UI fork: the 本机 node
//! looks identical, only the process behind it differs.
//!
//! Lifecycle: connect-or-spawn. If the pipe does not answer
//! while this backend is active, start `current_exe
//! --daemon` detached (throttled; a second daemon fails its
//! first-instance bind and exits, so racing spawns are
//! harmless) and keep retrying -- sessions live in the
//! daemon and survive GUI exit / backend switches. This
//! client never sends `shutdown`: stopping the daemon
//! (which kills its sessions) is an explicit Settings
//! action (`--daemon-stop`), never a side effect of
//! switching backend or quitting the GUI.
//!
//! Non-Windows: connect_pipe is Unsupported and no spawn is
//! attempted; the thread just reports 本机 disconnected
//! (the own daemon is ConPTY + named pipes, plan §3.2).

use crate::daemon_platform::{
    connect_pipe, default_pipe_name, input_payload, Frame, PipeStream,
    FRAME_CMD, FRAME_EVENT, FRAME_HELLO, FRAME_INPUT, FRAME_WELCOME,
};
use crate::daemon_runtime::PROTOCOL_VERSION;
use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub enum OwnCmd {
    /// One Qt command object for host "local".
    Cmd(Value),
    /// Raw terminal input: host + session + bytes.
    Input(String, String, Vec<u8>),
    /// Backend/local-enabled/enrollment gate. `local` =
    /// backend is own AND 本机 enabled; `remote` = remote
    /// backend own; `enrollment` = an enrollment command
    /// was sent this session (Settings account page), so
    /// the pipe stays up for `enrollment` events even
    /// when both backends are official. Deactivation keeps the pipe
    /// open but suppresses events/commands (closing only
    /// the writer half would leave the reader handle -- and
    /// the daemon's attach count -- alive anyway; draining
    /// and discarding also keeps the daemon's writer queue
    /// from filling). Reactivation replays queued attaches
    /// and refreshNodes-resyncs the overview. Sessions keep
    /// running either way. `down_message` is emitted as the 本机
    /// hostState only when the caller wants this client to
    /// own that announcement (local toggled off) -- on a
    /// switch back to official the official thread owns it
    /// and a racing "disconnected" here would overwrite its
    /// "connected".
    SetActive { local: bool, remote: bool, enrollment: bool,
                down_message: Option<String> },
    /// One daemon frame from the reader thread, generation
    /// tagged like local.rs so a dead connection's frames
    /// never leak into the next one.
    Frame(u64, io::Result<Frame>),
}

/// A stream the client can split into reader + writer
/// halves. PipeStream in production; an in-memory duplex
/// in tests.
pub trait ClientStream: Read + Write + Send + 'static {
    fn clone_stream(&self) -> io::Result<Self>
    where
        Self: Sized;
}

impl ClientStream for PipeStream {
    fn clone_stream(&self) -> io::Result<Self> {
        self.try_clone()
    }
}

pub fn hello_frame() -> Frame {
    Frame::json(
        FRAME_HELLO,
        &json!({"client": "runner-qt",
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": PROTOCOL_VERSION}),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub pid: u64,
    pub version: String,
    pub version_mismatch: bool,
}

/// Validate a WELCOME payload. A protocol mismatch is
/// fatal (frames may not mean what we think); a mere
/// version mismatch is not -- the daemon may be an older
/// build still holding live sessions after an exe update,
/// and refusing would strand them. The caller surfaces it
/// and proceeds (daemon_runtime plan §3.1.5).
pub fn validate_welcome(value: &Value) -> Result<Welcome, String> {
    let protocol = value["protocol"].as_u64().unwrap_or(0);
    if protocol != PROTOCOL_VERSION {
        return Err(format!(
            "自有 daemon 协议不匹配（daemon protocol {protocol}，\
             本程序 {PROTOCOL_VERSION}），请在设置 → 账户停止并重启自有 daemon"));
    }
    Ok(Welcome {
        pid: value["pid"].as_u64().unwrap_or(0),
        version: value["version"].as_str().unwrap_or("").to_string(),
        version_mismatch: value["versionMismatch"].as_bool()
            .unwrap_or(false),
    })
}

pub fn input_frame(session: &str, data: &[u8]) -> io::Result<Frame> {
    Ok(Frame { kind: FRAME_INPUT, payload: input_payload(session, data)? })
}

/// What to do with a command that arrives while the daemon
/// pipe is down (startup spawn race / daemon restart).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownAction {
    /// openSession / enrollment*: replay on connect
    /// (restored tabs open before the daemon answers;
    /// an enrollment Start click during daemon spawn
    /// must not be lost or error).
    QueueAttach,
    /// closeSession: cancels a queued attach.
    CancelAttach,
    /// refreshNodes / setLocalPalette: the connect-time
    /// overview supersedes them; palette is the official
    /// daemon's business and never routed here.
    Drop,
    /// Everything else: fail visibly instead of queueing a
    /// create/stop that would fire minutes later.
    Error,
}

pub fn down_action(cmd: &Value) -> DownAction {
    if crate::daemon_runtime::is_local_admin_cmd(
        cmd["cmd"].as_str().unwrap_or(""))
    {
        return DownAction::QueueAttach;
    }
    match cmd["cmd"].as_str().unwrap_or("") {
        "openSession" => DownAction::QueueAttach,
        "closeSession" => DownAction::CancelAttach,
        "refreshNodes" | "setLocalPalette" | "connect" => {
            DownAction::Drop
        }
        _ => DownAction::Error,
    }
}

fn cmd_host(cmd: &Value) -> &str {
    cmd["host"].as_str().unwrap_or("local")
}
/// Gate triple: (local, remote, enrollment).
type Active = (bool, bool, bool);

fn host_active(host: &str, local: bool, remote: bool) -> bool {
    if host == "local" || host.is_empty() { local } else { remote }
}
fn cmd_active(cmd: &Value, active: Active) -> bool {
    if crate::daemon_runtime::is_local_admin_cmd(
        cmd["cmd"].as_str().unwrap_or(""))
    {
        return active.2;
    }
    host_active(cmd_host(cmd), active.0, active.1)
}
fn event_active(event: &Value, active: Active) -> bool {
    // Enrollment state (and its synchronous errors) ride
    // the enrollment gate, not the 本机 host gate: the
    // account page must update while 本机 is official.
    if event["event"].as_str() == Some("enrollment")
        || event["event"].as_str() == Some("pairingLink")
        || event["event"].as_str() == Some("pairingPin")
        || crate::daemon_runtime::is_local_admin_cmd(
            event["tag"].as_str().unwrap_or(""))
    {
        return active.2;
    }
    if event["event"].as_str() == Some("nodes") {
        return active.1;
    }
    host_active(event["host"].as_str().unwrap_or("local"),
                active.0, active.1)
}
fn any_active(active: Active) -> bool {
    active.0 || active.1 || active.2
}

/// Queue a command for replay on connect. Attaches
/// dedupe by (host, session); enrollment commands keep
/// their order (start then cancel must both replay).
fn queue_replay(pending: &mut Vec<Value>, cmd: Value) {
    if cmd["cmd"].as_str() == Some("openSession") {
        let session = cmd["session"].as_str().unwrap_or("");
        let host = cmd_host(&cmd);
        pending.retain(|c| !(cmd_host(c) == host
            && c["session"].as_str() == Some(session)
            && c["cmd"].as_str() == Some("openSession")));
    }
    if pending.len() >= 128 {
        pending.remove(0);
    }
    pending.push(cmd);
}
fn input_key(host: &str, session: &str) -> String {
    if host == "local" { session.to_string() }
    else { format!("{host}\u{1f}{session}") }
}

fn emit_host_state(state: &str, message: &str) {
    crate::emit(json!({"event": "hostState", "host": "local",
                       "state": state, "message": message,
                       "route": "own",
                       "endpoint": default_pipe_name()}));
}

fn emit_error(tag: &str, session: &str, message: &str) {
    crate::emit(json!({"event": "error", "host": "local",
                       "tag": tag, "session": session,
                       "code": "ownDaemon", "message": message}));
}

/// Start `current_exe --daemon` detached, at most once per
/// throttle window. Returns true when a spawn was
/// attempted. Windows only; elsewhere the daemon cannot
/// run at all.
fn maybe_spawn_daemon(last_spawn: &mut Option<Instant>) -> bool {
    const THROTTLE: Duration = Duration::from_secs(10);
    if let Some(at) = *last_spawn {
        if at.elapsed() < THROTTLE {
            return false;
        }
    }
    *last_spawn = Some(Instant::now());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | DETACHED_PROCESS: no console
        // flash, and the daemon outlives the GUI (sessions
        // are retained after GUI exit, boss 2027-01-01).
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .arg("--daemon")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
                .spawn();
            return true;
        }
        false
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// One connected session; Err when the pipe drops (caller
/// reconnects if still active). `active` is the gate,
/// carried in/out so a drop while inactive does not
/// announce 本机 disconnected over the official backend.
fn run_connected<S: ClientStream>(
    stream: S,
    cmd_rx: &Receiver<OwnCmd>,
    cmd_tx: &Sender<OwnCmd>,
    generation: u64,
    pending_attaches: &mut Vec<Value>,
    active: &mut Active,
) -> io::Result<()> {
    let writer = Arc::new(Mutex::new(stream.clone_stream()?));
    let write_frame = |frame: &Frame| -> io::Result<()> {
        let mut w = writer.lock().unwrap();
        frame.write_to(&mut *w)?;
        w.flush()
    };
    write_frame(&hello_frame())?;
    {
        let mut reader = stream;
        let frame_tx = cmd_tx.clone();
        std::thread::spawn(move || loop {
            match Frame::read(&mut reader) {
                Ok(frame) => {
                    if frame_tx
                        .send(OwnCmd::Frame(generation, Ok(frame)))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    let _ = frame_tx
                        .send(OwnCmd::Frame(generation, Err(e)));
                    break;
                }
            }
        });
    }
    // WELCOME must be the first frame; commands arriving
    // during the handshake are queued, not dropped.
    let mut queued: Vec<OwnCmd> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let welcome = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut, "own daemon welcome timeout"));
        }
        match cmd_rx.recv_timeout(remaining) {
            Ok(OwnCmd::Frame(gen, frame)) if gen == generation => {
                let frame = frame?;
                if frame.kind != FRAME_WELCOME {
                    // Protocol refusal arrives as an error
                    // EVENT then disconnect (daemon_runtime).
                    let message = frame
                        .decode_json()
                        .and_then(|v| {
                            v["message"].as_str().map(str::to_string)
                        })
                        .unwrap_or_else(|| {
                            "自有 daemon 未回 WELCOME".to_string()
                        });
                    emit_error("daemon", "", &message);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData, message));
                }
                let value = frame.decode_json().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "WELCOME 不是合法 JSON")
                })?;
                match validate_welcome(&value) {
                    Ok(welcome) => break welcome,
                    Err(message) => {
                        emit_error("daemon", "", &message);
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData, message));
                    }
                }
            }
            Ok(OwnCmd::Frame(_, _)) => {} // stale generation
            Ok(OwnCmd::SetActive { local, remote, enrollment, down_message }) => {
                *active = (local, remote, enrollment);
                if !local {
                    if let Some(message) = down_message {
                        emit_host_state("disconnected", &message);
                    }
                }
            }
            Ok(cmd) => queued.push(cmd),
            Err(RecvTimeoutError::Timeout) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "own daemon welcome timeout"));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted, "reader closed"));
            }
        }
    };
    if active.0 {
        crate::emit(json!({"event": "welcome", "host": "local",
                           "route": "own",
                           "endpoint": default_pipe_name(),
                           "pid": welcome.pid}));
    }
    if any_active(*active) && welcome.version_mismatch {
        emit_error(
            "daemon",
            "",
            &format!(
                "自有 daemon 版本（{}）与本程序（{}）不一致，\
                 会话保留继续使用；如需更新请在设置 → 账户停止自有 daemon 后重新连接（会结束其会话）",
                if welcome.version.is_empty() { "未知" } else { &welcome.version },
                env!("CARGO_PKG_VERSION")));
    }
    if active.0 {
        emit_host_state("connected", "自有 daemon");
    }
    if any_active(*active) {
        for cmd in pending_attaches.drain(..) {
            if cmd_active(&cmd, *active) {
                write_frame(&Frame::json(FRAME_CMD, &cmd))?;
            }
        }
    }
    let mut coalescer = crate::InputCoalescer::new();
    for cmd in queued {
        handle_cmd(cmd, &mut coalescer, active,
                   pending_attaches, &write_frame)?;
    }
    if let Some((s, d)) = coalescer.flush() {
        write_frame(&input_frame(&s, &d)?)?;
    }
    loop {
        // One blocking wait; drain everything already queued
        // so adjacent inputs coalesce into one INPUT frame
        // (same shape as local.rs).
        let first = match cmd_rx.recv() {
            Ok(cmd) => cmd,
            Err(_) => return Ok(()),
        };
        let mut next = Some(first);
        while let Some(cmd) = next.take() {
            match cmd {
                OwnCmd::Frame(gen, frame) if gen == generation => {
                    if any_active(*active) {
                        if let Some((s, d)) = coalescer.flush() {
                            write_frame(&input_frame(&s, &d)?)?;
                        }
                    }
                    let frame = frame?;
                    // Inactive: drain and discard (see
                    // SetActive doc); the overview resyncs
                    // on reactivation.
                    if frame.kind == FRAME_EVENT {
                        if let Some(event) = frame.decode_json() {
                            if event_active(&event, *active) {
                                crate::emit(event);
                            }
                        }
                    }
                    // Non-EVENT frames after WELCOME are not
                    // part of the protocol; ignore rather
                    // than drop the connection.
                }
                OwnCmd::Frame(_, _) => {} // stale generation
                cmd => handle_cmd(cmd, &mut coalescer, active,
                                  pending_attaches, &write_frame)?,
            }
            next = cmd_rx.try_recv().ok();
        }
        if any_active(*active) {
            if let Some((s, d)) = coalescer.flush() {
                write_frame(&input_frame(&s, &d)?)?;
            }
        }
    }
}

/// One non-frame command on a connected session. Input
/// coalesces; every other command flushes pending input
/// first (ordering preserved). While inactive, commands
/// drop except open/closeSession attach bookkeeping for
/// the next activation.
fn handle_cmd(
    cmd: OwnCmd,
    coalescer: &mut crate::InputCoalescer,
    active: &mut Active,
    pending_attaches: &mut Vec<Value>,
    write_frame: &dyn Fn(&Frame) -> io::Result<()>,
) -> io::Result<()> {
    match cmd {
        OwnCmd::Input(host, session, data) => {
            if host_active(&host, active.0, active.1) {
                if let Some((s, d)) = coalescer.push(input_key(&host, &session), data) {
                    write_frame(&input_frame(&s, &d)?)?;
                }
            }
            Ok(())
        }
        OwnCmd::Cmd(cmd) => {
            if !cmd_active(&cmd, *active)
                && cmd["cmd"].as_str() != Some("setRemoteBackend") {
                match down_action(&cmd) {
                    DownAction::QueueAttach => {
                        queue_replay(pending_attaches, cmd);
                    }
                    DownAction::CancelAttach => {
                        let session = cmd["session"]
                            .as_str().unwrap_or("").to_string();
                        let host = cmd_host(&cmd).to_string();
                        pending_attaches.retain(|c| !(cmd_host(c) == host
                            && c["session"].as_str() == Some(&session)
                            && c["cmd"].as_str()
                                == Some("openSession")));
                    }
                    _ => {}
                }
                return Ok(());
            }
            if let Some((s, d)) = coalescer.flush() {
                write_frame(&input_frame(&s, &d)?)?;
            }
            write_frame(&Frame::json(FRAME_CMD, &cmd))
        }
        OwnCmd::SetActive { local, remote, enrollment,
                            down_message } => {
            let was = *active;
            *active = (local, remote, enrollment);
            if local && !was.0 {
                emit_host_state("connected", "自有 daemon");
            }
            if (local && !was.0) || (remote && !was.1)
                || (enrollment && !was.2) {
                let mut keep = Vec::new();
                for cmd in pending_attaches.drain(..) {
                    if cmd_active(&cmd, *active) {
                        write_frame(&Frame::json(FRAME_CMD, &cmd))?;
                    } else { keep.push(cmd); }
                }
                *pending_attaches = keep;
                // Enrollment-only activation does not
                // resync nodes/overview (both backends
                // may be official).
                if (local && !was.0) || (remote && !was.1) {
                    write_frame(&Frame::json(FRAME_CMD,
                        &json!({"cmd": "refreshNodes",
                                "host": ""})))?;
                }
            }
            if !local && was.0 {
                let _ = coalescer.flush();
                if let Some(message) = down_message {
                    emit_host_state("disconnected", &message);
                }
            }
            Ok(())
        }
        OwnCmd::Frame(_, _) => Ok(()), // caller handles
    }
}

/// Own-daemon client thread. Spawned lazily by lib.rs the
/// first time the backend is (or becomes) own; parks while
/// inactive so switching back to official costs nothing
/// and the daemon (with its sessions) keeps running.
pub fn own_thread(
    cmd_rx: Receiver<OwnCmd>,
    cmd_tx: Sender<OwnCmd>,
    local: bool,
    remote: bool,
    enrollment: bool,
) {
    let mut active = (local, remote, enrollment);
    let mut generation: u64 = 0;
    let mut announced_down = false;
    let mut pending_attaches: Vec<Value> = Vec::new();
    let mut last_spawn: Option<Instant> = None;
    loop {
        if !any_active(active) {
            match cmd_rx.recv() {
                Ok(OwnCmd::SetActive { local, remote, enrollment, down_message }) => {
                    active = (local, remote, enrollment);
                    announced_down = false;
                    if !local {
                        if let Some(message) = down_message {
                            emit_host_state("disconnected", &message);
                        }
                    }
                }
                Ok(_) => {} // routed here by a switch race; drop
                Err(_) => return,
            }
            continue;
        }
        match connect_pipe(&default_pipe_name(), Duration::from_millis(500)) {
            Ok(stream) => {
                announced_down = false;
                generation += 1;
                match run_connected(
                    stream, &cmd_rx, &cmd_tx, generation,
                    &mut pending_attaches, &mut active,
                ) {
                    Ok(()) => return, // command channel closed
                    Err(_) => {
                        if active.0 {
                            emit_host_state(
                                "disconnected",
                                "自有 daemon 已断开，正在重连…");
                            announced_down = true;
                        }
                    }
                }
            }
            Err(_) => {
                let spawned = maybe_spawn_daemon(&mut last_spawn);
                if !announced_down && active.0 {
                    announced_down = true;
                    emit_host_state(
                        "disconnected",
                        if spawned {
                            "自有 daemon 未运行，正在启动…"
                        } else if cfg!(windows) {
                            "自有 daemon 未运行，等待启动…"
                        } else {
                            "自有 daemon 仅支持 Windows"
                        });
                }
            }
        }
        // Retry cadence, still responsive to the gate and
        // to commands that must queue/fail while down.
        let deadline = Instant::now() + Duration::from_secs(2);
        while any_active(active) && Instant::now() < deadline {
            match cmd_rx.recv_timeout(
                deadline.saturating_duration_since(Instant::now()))
            {
                Ok(OwnCmd::SetActive { local, remote, enrollment, down_message }) => {
                    active = (local, remote, enrollment);
                    announced_down = false;
                    if !local {
                        if let Some(message) = down_message {
                            emit_host_state("disconnected", &message);
                        }
                    }
                    break;
                }
                Ok(OwnCmd::Cmd(cmd)) => match down_action(&cmd) {
                    DownAction::QueueAttach => {
                        queue_replay(&mut pending_attaches, cmd);
                    }
                    DownAction::CancelAttach => {
                        let session = cmd["session"]
                            .as_str().unwrap_or("").to_string();
                        pending_attaches.retain(|c| {
                            !(c["session"].as_str() == Some(&session)
                              && c["cmd"].as_str()
                                  == Some("openSession"))
                        });
                    }
                    DownAction::Drop => {}
                    DownAction::Error => emit_error(
                        "command",
                        cmd["session"].as_str().unwrap_or(""),
                        "自有 daemon 未运行，正在启动，请稍后重试"),
                },
                Ok(OwnCmd::Input(_, _, _)) => {}
                Ok(OwnCmd::Frame(_, _)) => {} // stale reader
                Err(_) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Condvar;

    #[test]
    fn welcome_validation() {
        let ok = validate_welcome(&json!({
            "protocol": PROTOCOL_VERSION, "version": "0.23.59",
            "pid": 42, "host": "local", "versionMismatch": false,
        })).unwrap();
        assert_eq!(ok.pid, 42);
        assert!(!ok.version_mismatch);
        // Version mismatch proceeds; protocol mismatch refuses.
        let old = validate_welcome(&json!({
            "protocol": PROTOCOL_VERSION, "version": "0.0.1",
            "pid": 1, "versionMismatch": true,
        })).unwrap();
        assert!(old.version_mismatch);
        assert!(validate_welcome(&json!({"protocol": 99})).is_err());
        assert!(validate_welcome(&json!({})).is_err());
    }

    #[test]
    fn hello_and_input_frames_match_daemon_wire() {
        let hello = hello_frame();
        assert_eq!(hello.kind, FRAME_HELLO);
        let value = hello.decode_json().unwrap();
        assert_eq!(value["client"], "runner-qt");
        assert_eq!(value["protocol"], PROTOCOL_VERSION);
        // INPUT payload is exactly what the daemon parses.
        let frame = input_frame("own-1", b"ls\r").unwrap();
        assert_eq!(frame.kind, FRAME_INPUT);
        let (session, data) =
            crate::daemon_platform::parse_input_payload(&frame.payload)
                .unwrap();
        assert_eq!(session, "own-1");
        assert_eq!(data, b"ls\r");
    }

    #[test]
    fn down_actions() {
        let action = |cmd: &str| {
            down_action(&json!({"cmd": cmd, "host": "local"}))
        };
        assert_eq!(action("openSession"), DownAction::QueueAttach);
        assert_eq!(action("closeSession"), DownAction::CancelAttach);
        assert_eq!(action("refreshNodes"), DownAction::Drop);
        assert_eq!(action("createChat"), DownAction::Error);
        assert_eq!(action("stopSession"), DownAction::Error);
        // Enrollment commands queue for replay while the
        // daemon spawns instead of erroring the click.
        for name in ["enrollmentStatus", "enrollmentStart",
                     "enrollmentCancel", "enrollmentConfirm",
                     "enrollmentPause", "enrollmentSignOut"] {
            assert_eq!(action(name), DownAction::QueueAttach,
                       "{name}");
        }
    }

    #[test]
    fn enrollment_gate_filters_events_and_commands() {
        // Enrollment-only gate (both backends official):
        // enrollment events/commands pass, local/remote
        // traffic stays suppressed.
        let active = (false, false, true);
        assert!(event_active(
            &json!({"event": "enrollment", "host": "",
                    "state": "idle"}), active));
        assert!(event_active(
            &json!({"event": "error", "host": "",
                    "tag": "enrollmentStart"}), active));
        assert!(!event_active(
            &json!({"event": "overview", "host": "local"}),
            active));
        assert!(!event_active(
            &json!({"event": "nodes", "host": ""}), active));
        assert!(cmd_active(
            &json!({"cmd": "enrollmentStart", "host": ""}),
            active));
        assert!(!cmd_active(
            &json!({"cmd": "createChat", "host": "local"}),
            active));
        // Queue replay keeps enrollment order and does
        // not let an attach dedupe drop them.
        let mut pending = Vec::new();
        queue_replay(&mut pending,
            json!({"cmd": "enrollmentStart", "host": ""}));
        queue_replay(&mut pending,
            json!({"cmd": "enrollmentCancel", "host": ""}));
        queue_replay(&mut pending,
            json!({"cmd": "openSession", "host": "local",
                   "session": "s1"}));
        queue_replay(&mut pending,
            json!({"cmd": "openSession", "host": "local",
                   "session": "s1"}));
        let names: Vec<&str> = pending.iter()
            .map(|c| c["cmd"].as_str().unwrap()).collect();
        assert_eq!(names, ["enrollmentStart",
                           "enrollmentCancel", "openSession"]);
    }

    // In-memory duplex (same shape as daemon_runtime tests;
    // no UnixStream so Windows CI runs it too).
    #[derive(Clone)]
    struct Duplex {
        inbox: Arc<(Mutex<VecDeque<u8>>, Condvar)>,
        peer: Arc<(Mutex<VecDeque<u8>>, Condvar)>,
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    fn duplex_pair() -> (Duplex, Duplex) {
        let a = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let b = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let closed =
            Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            Duplex { inbox: a.clone(), peer: b.clone(), closed: closed.clone() },
            Duplex { inbox: b, peer: a, closed },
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
                if self.closed.load(std::sync::atomic::Ordering::Relaxed) {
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
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    impl ClientStream for Duplex {
        fn clone_stream(&self) -> io::Result<Self> {
            Ok(self.clone())
        }
    }

    #[test]
    fn client_handshake_cmd_input_and_deactivate_over_stream() {
        let (client, mut daemon) = duplex_pair();
        let (tx, rx) = std::sync::mpsc::channel::<OwnCmd>();
        let thread_tx = tx.clone();
        let mut pending = vec![json!({
            "cmd": "openSession", "host": "local",
            "session": "own-1", "cols": 80, "rows": 24})];
        // Detached: channel sender clones keep it parked
        // after the assertions; process exit reaps it.
        let _thread = std::thread::spawn(move || {
            let mut active = (true, false, false);
            run_connected(client, &rx, &thread_tx, 1,
                          &mut pending, &mut active)
        });
        // HELLO first, then our WELCOME + overview EVENT.
        let hello = Frame::read(&mut daemon).unwrap();
        assert_eq!(hello.kind, FRAME_HELLO);
        Frame::json(FRAME_WELCOME, &json!({
            "protocol": PROTOCOL_VERSION,
            "version": env!("CARGO_PKG_VERSION"),
            "pid": 7, "host": "local", "versionMismatch": false,
        })).write_to(&mut daemon).unwrap();
        Frame::json(FRAME_EVENT, &json!({
            "event": "overview", "host": "local",
            "overview": {"sessions": {}, "tabs": []},
        })).write_to(&mut daemon).unwrap();
        // Queued attach replays right after the handshake.
        let replay = Frame::read(&mut daemon).unwrap();
        assert_eq!(replay.kind, FRAME_CMD);
        assert_eq!(replay.decode_json().unwrap()["cmd"], "openSession");
        // Live command + raw input frames.
        tx.send(OwnCmd::Cmd(json!({
            "cmd": "createShell", "host": "local",
            "cols": 80, "rows": 24}))).unwrap();
        let cmd = Frame::read(&mut daemon).unwrap();
        assert_eq!(cmd.kind, FRAME_CMD);
        assert_eq!(cmd.decode_json().unwrap()["cmd"], "createShell");
        tx.send(OwnCmd::Input("local".into(), "own-1".into(), b"ls\r".to_vec()))
            .unwrap();
        tx.send(OwnCmd::Cmd(json!({
            "cmd": "resize", "host": "local", "session": "own-1",
            "cols": 100, "rows": 30}))).unwrap();
        let input = Frame::read(&mut daemon).unwrap();
        assert_eq!(input.kind, FRAME_INPUT);
        let (session, data) =
            crate::daemon_platform::parse_input_payload(&input.payload)
                .unwrap();
        assert_eq!((session.as_str(), data.as_slice()), ("own-1", b"ls\r".as_slice()));
        let resize = Frame::read(&mut daemon).unwrap();
        assert_eq!(resize.decode_json().unwrap()["cmd"], "resize");
        // Deactivate: commands drop, no shutdown frame;
        // reactivate: refreshNodes resync goes out.
        tx.send(OwnCmd::SetActive { local: false, remote: false, enrollment: false, down_message: None })
            .unwrap();
        tx.send(OwnCmd::Cmd(json!({
            "cmd": "createShell", "host": "local"}))).unwrap();
        tx.send(OwnCmd::SetActive { local: true, remote: false, enrollment: false, down_message: None })
            .unwrap();
        let resync = Frame::read(&mut daemon).unwrap();
        assert_eq!(resync.kind, FRAME_CMD);
        assert_eq!(resync.decode_json().unwrap()["cmd"],
                   "refreshNodes");
        drop(tx);
    }

    #[test]
    fn client_refuses_protocol_mismatch_welcome() {
        let (client, mut daemon) = duplex_pair();
        let (tx, rx) = std::sync::mpsc::channel::<OwnCmd>();
        let thread_tx = tx.clone();
        let thread = std::thread::spawn(move || {
            let mut pending = Vec::new();
            let mut active = (true, false, false);
            run_connected(client, &rx, &thread_tx, 1,
                          &mut pending, &mut active)
        });
        let _hello = Frame::read(&mut daemon).unwrap();
        Frame::json(FRAME_WELCOME, &json!({
            "protocol": 99, "version": "9.9.9", "pid": 1,
        })).write_to(&mut daemon).unwrap();
        assert!(thread.join().unwrap().is_err());
    }
}
